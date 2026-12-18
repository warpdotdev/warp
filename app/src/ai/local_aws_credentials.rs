use std::sync::Arc;
use std::time::{Duration, SystemTime};

use ai::api_keys::{
    ApiKeyManager, AwsCredentials, AwsCredentialsRefreshStrategy, AwsCredentialsState,
};
use parking_lot::FairMutex;
use warpui::r#async::{SpawnedFutureHandle, Timer};
use warpui::{AppContext, Entity, ModelContext, ModelHandle, SingletonEntity};

use crate::ai::aws_credentials::{
    LoadAwsCredentialsError, aws_credentials_state_for_error, load_aws_credentials_from_sdk,
};
use crate::settings::{AISettings, AISettingsChangedEvent};
use crate::terminal::event::{AfterBlockCompletedEvent, BlockType};
use crate::terminal::model::terminal_model::TerminalModel;
use crate::terminal::model_events::{ModelEvent, ModelEventDispatcher};
use crate::workspaces::user_workspaces::{UserWorkspaces, UserWorkspacesEvent};

/// How long before loaded credentials expire to reload them.
const REFRESH_LEAD_TIME: Duration = Duration::from_secs(5 * 60);
/// Floor on the pre-expiry reload delay, so credentials that arrive near or past expiry cannot
/// cause a tight reload loop.
const MIN_REFRESH_DELAY: Duration = Duration::from_secs(60);
const INITIAL_RETRY_DELAY: Duration = Duration::from_secs(5 * 60);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(60 * 60);

/// Loads AWS credentials from the local AWS SDK credential chain (~/.aws) into [`ApiKeyManager`]
/// and keeps them fresh while AWS Bedrock credentials are enabled for any of the user's teams.
///
/// Loading can run the user's credential provider, such as a `credential_process` helper that
/// prompts for approval. So a load happens only when the policy turns on, ahead of the loaded
/// credentials' expiry, after a failure backoff, or on an explicit user action; never on a
/// routine team metadata poll.
///
/// Does nothing under [`AwsCredentialsRefreshStrategy::OidcManaged`]: the agent driver mints and
/// refreshes those credentials, and the local chain must not overwrite them.
pub struct LocalAwsCredentialsRefresher {
    /// Whether the policy enabled AWS Bedrock credentials at the last check; `None` before the
    /// first check.
    enabled: Option<bool>,
    /// Incremented whenever a load starts or loading stops, so that results and timers from
    /// superseded loads are ignored.
    generation: u64,
    /// The pending one-shot reload: ahead of the loaded credentials' expiry, or a retry after a
    /// failed load.
    reload_timer: Option<SpawnedFutureHandle>,
    /// Consecutive failed loads, which sizes the retry backoff.
    consecutive_failures: u32,
}

impl LocalAwsCredentialsRefresher {
    pub fn new(ctx: &mut ModelContext<Self>) -> Self {
        // `TeamsChanged` fires on every team metadata poll, including polls where nothing
        // changed, and the first one performs the initial load on app startup.
        ctx.subscribe_to_model(&UserWorkspaces::handle(ctx), |me, _, event, ctx| {
            if matches!(
                event,
                UserWorkspacesEvent::UpdateWorkspaceSettingsSuccess
                    | UserWorkspacesEvent::TeamsChanged
            ) {
                me.sync_with_policy(ctx);
            }
        });

        ctx.subscribe_to_model(&AISettings::handle(ctx), |me, _, event, ctx| {
            if matches!(
                event,
                AISettingsChangedEvent::AwsBedrockCredentialsEnabled { .. }
            ) {
                me.sync_with_policy(ctx);
            } else if matches!(
                event,
                AISettingsChangedEvent::AwsBedrockProfile { .. }
                    | AISettingsChangedEvent::AwsBedrockAuthRefreshCommand { .. }
            ) {
                me.refresh(ctx);
            }
        });

        Self {
            enabled: None,
            generation: 0,
            reload_timer: None,
            consecutive_failures: 0,
        }
    }

    /// Reloads credentials now, discarding any pending reload and retry backoff.
    pub fn refresh(&mut self, ctx: &mut ModelContext<Self>) {
        let enabled = is_policy_enabled(ctx);
        self.enabled = Some(enabled);
        self.consecutive_failures = 0;
        if enabled {
            self.start_load(ctx);
        } else {
            self.stop(ctx);
        }
    }

    /// Reloads credentials whenever a command that starts with the configured AWS login command
    /// finishes in `terminal_model`'s session.
    pub fn register_model_event_dispatcher(
        &mut self,
        model_events: &ModelHandle<ModelEventDispatcher>,
        terminal_model: Arc<FairMutex<TerminalModel>>,
        ctx: &mut ModelContext<Self>,
    ) {
        // A strong reference here would create a reference cycle.
        let terminal_model_weak = Arc::downgrade(&terminal_model);
        ctx.subscribe_to_model(model_events, move |me, _, event, ctx| {
            let Some(terminal_model) = terminal_model_weak.upgrade() else {
                return;
            };

            if let ModelEvent::AfterBlockCompleted(AfterBlockCompletedEvent {
                block_type: BlockType::User(user_block_completed),
                ..
            }) = event
            {
                let command = user_block_completed.command.get_with(|compute| {
                    let model = terminal_model.lock();
                    compute(model.block_list())
                });
                let auth_command = &AISettings::as_ref(ctx).aws_bedrock_auth_refresh_command;
                if command.trim().starts_with(auth_command.trim()) {
                    log::debug!("Detected AWS auth command completion, refreshing credentials");
                    me.refresh(ctx);
                }
            }
        });
    }

    fn sync_with_policy(&mut self, ctx: &mut ModelContext<Self>) {
        let enabled = is_policy_enabled(ctx);
        if self.enabled == Some(enabled) {
            return;
        }
        self.enabled = Some(enabled);
        self.consecutive_failures = 0;
        if enabled {
            self.start_load(ctx);
        } else {
            self.stop(ctx);
        }
    }

    fn start_load(&mut self, ctx: &mut ModelContext<Self>) {
        self.cancel_reload_timer();
        self.generation += 1;
        if !is_local_chain_strategy(ctx) {
            return;
        }

        let generation = self.generation;
        let profile = (*AISettings::as_ref(ctx).aws_bedrock_profile).clone();
        ApiKeyManager::handle(ctx).update(ctx, |manager, ctx| {
            manager.set_aws_credentials_state(AwsCredentialsState::Refreshing, ctx);
        });
        let _ = ctx.spawn(
            async move { load_aws_credentials_from_sdk(&profile).await },
            move |me, result, ctx| me.apply_load_result(generation, result, ctx),
        );
    }

    fn stop(&mut self, ctx: &mut ModelContext<Self>) {
        self.cancel_reload_timer();
        self.generation += 1;
        if !is_local_chain_strategy(ctx) {
            return;
        }
        ApiKeyManager::handle(ctx).update(ctx, |manager, ctx| {
            if *manager.aws_credentials_state() != AwsCredentialsState::Disabled {
                manager.set_aws_credentials_state(AwsCredentialsState::Disabled, ctx);
            }
        });
    }

    fn apply_load_result(
        &mut self,
        generation: u64,
        result: Result<AwsCredentials, LoadAwsCredentialsError>,
        ctx: &mut ModelContext<Self>,
    ) {
        if generation != self.generation || !is_local_chain_strategy(ctx) {
            return;
        }

        let (state, reload_delay) = match result {
            Ok(credentials) => {
                self.consecutive_failures = 0;
                let reload_delay = credentials
                    .expires_at()
                    .map(|expires_at| refresh_delay(expires_at, SystemTime::now()));
                let state = AwsCredentialsState::Loaded {
                    credentials,
                    loaded_at: SystemTime::now(),
                };
                (state, reload_delay)
            }
            Err(err) => {
                self.consecutive_failures = self.consecutive_failures.saturating_add(1);
                let delay = retry_delay(self.consecutive_failures);
                log::info!(
                    "Local AWS credential load failed ({} consecutive); retrying in {}s",
                    self.consecutive_failures,
                    delay.as_secs()
                );
                (aws_credentials_state_for_error(err), Some(delay))
            }
        };

        ApiKeyManager::handle(ctx).update(ctx, |manager, ctx| {
            manager.set_aws_credentials_state(state, ctx);
        });
        if let Some(delay) = reload_delay {
            self.schedule_reload(delay, ctx);
        }
    }

    fn schedule_reload(&mut self, delay: Duration, ctx: &mut ModelContext<Self>) {
        self.cancel_reload_timer();
        let generation = self.generation;
        let timer = ctx.spawn(
            async move { Timer::after(delay).await },
            move |me, _, ctx| {
                if me.generation == generation {
                    me.reload_timer = None;
                    me.start_load(ctx);
                }
            },
        );
        self.reload_timer = Some(timer);
    }

    fn cancel_reload_timer(&mut self) {
        if let Some(timer) = self.reload_timer.take() {
            timer.abort();
        }
    }
}

impl Entity for LocalAwsCredentialsRefresher {
    type Event = ();
}

impl SingletonEntity for LocalAwsCredentialsRefresher {}

/// There is one local AWS credential store and loading it has no window behind it, so the policy
/// is on if any of the user's teams enables Bedrock credentials. Whether a given request may carry
/// those credentials is decided separately.
fn is_policy_enabled(ctx: &AppContext) -> bool {
    UserWorkspaces::as_ref(ctx).is_aws_bedrock_credentials_enabled_for_any_team(ctx)
}

fn is_local_chain_strategy(ctx: &AppContext) -> bool {
    ApiKeyManager::as_ref(ctx).aws_credentials_refresh_strategy()
        == AwsCredentialsRefreshStrategy::LocalChain
}

fn refresh_delay(expires_at: SystemTime, now: SystemTime) -> Duration {
    expires_at
        .checked_sub(REFRESH_LEAD_TIME)
        .and_then(|fire_at| fire_at.duration_since(now).ok())
        .unwrap_or(Duration::ZERO)
        .max(MIN_REFRESH_DELAY)
}

fn retry_delay(consecutive_failures: u32) -> Duration {
    let doublings = consecutive_failures.saturating_sub(1).min(16);
    INITIAL_RETRY_DELAY
        .saturating_mul(1 << doublings)
        .min(MAX_RETRY_DELAY)
}

#[cfg(test)]
#[path = "local_aws_credentials_tests.rs"]
mod tests;
