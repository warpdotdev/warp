use std::sync::Arc;
use std::time::{Duration, SystemTime};

pub use ai::api_keys::AwsCredentials;
use ai::api_keys::{ApiKeyManager, AwsCredentialsRefreshStrategy, AwsCredentialsState};
use anyhow::Context;
use aws_credential_types::provider::ProvideCredentials;
use aws_credential_types::provider::error::CredentialsError;
use futures::channel::oneshot::channel;
use futures::future::BoxFuture;
use parking_lot::FairMutex;
use tokio::sync::Mutex;
use vec1::vec1;
use warp_errors::report_error;
use warp_managed_secrets::client::IdentityTokenOptions;
use warpui::r#async::Timer;
use warpui::{AppContext, ModelContext, ModelHandle, SingletonEntity};

use crate::server::server_api::managed_secrets::{
    AppManagedSecretManager as ManagedSecretManager, IdentityTokenUserFacingError,
};
use crate::server::team_scope::RequestTeamScope;
use crate::settings::{AISettings, AISettingsChangedEvent};
use crate::terminal::event::{AfterBlockCompletedEvent, BlockType};
use crate::terminal::model::terminal_model::TerminalModel;
use crate::terminal::model_events::{ModelEvent, ModelEventDispatcher};
use crate::workspaces::user_workspaces::{UserWorkspaces, UserWorkspacesEvent};

/// Errors that can occur when loading AWS credentials.
#[derive(Debug, Clone)]
pub enum LoadAwsCredentialsError {
    /// No AWS credentials are configured on this machine.
    /// The user needs to configure credentials via environment variables,
    /// shared credentials file (~/.aws/credentials), or other AWS credential sources.
    NotConfigured,
    /// AWS credentials are configured but could not be loaded.
    /// This can happen when credentials are expired, invalid, or the
    /// credential source (e.g., SSO session) needs to be refreshed.
    CredentialsLoadFailed(String),
}

impl std::fmt::Display for LoadAwsCredentialsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotConfigured => write!(f, "No AWS credentials configured"),
            Self::CredentialsLoadFailed(msg) => {
                write!(f, "Failed to load AWS credentials: {msg}")
            }
        }
    }
}

fn aws_profile_reference_for_message(profile: &str, capitalize_first_word: bool) -> String {
    let profile = profile.trim();
    if profile.is_empty() {
        if capitalize_first_word {
            "The default AWS profile".to_string()
        } else {
            "the default AWS profile".to_string()
        }
    } else {
        let article = if capitalize_first_word { "The" } else { "the" };
        format!("{article} AWS profile `{profile}`")
    }
}

fn user_facing_aws_credentials_error_message(err: &CredentialsError, profile: &str) -> String {
    match err {
        CredentialsError::CredentialsNotLoaded(_) => format!(
            "AWS credentials were not found for {}. Log in with the AWS CLI or update your AWS credentials configuration, then refresh.",
            aws_profile_reference_for_message(profile, false)
        ),
        CredentialsError::ProviderTimedOut(_) => {
            "Timed out while loading AWS credentials. Refresh and try again.".to_string()
        }
        CredentialsError::InvalidConfiguration(_) => format!(
            "{} is invalid or incomplete in your local AWS configuration. Update your AWS profile settings and credentials, then refresh.",
            aws_profile_reference_for_message(profile, true)
        ),
        CredentialsError::ProviderError(_) => {
            "Unable to load AWS credentials from your configured provider. Refresh your AWS login and try again."
                .to_string()
        }
        CredentialsError::Unhandled(_) => {
            "Unexpected error while loading AWS credentials. Refresh your AWS login and try again."
                .to_string()
        }
        _ => "Unable to load AWS credentials. Refresh your AWS login and try again."
            .to_string(),
    }
}

impl std::error::Error for LoadAwsCredentialsError {}

pub(crate) const AWS_BEDROCK_STS_AUDIENCE: &str = "sts.amazonaws.com";
pub(crate) const BEDROCK_IDENTITY_TOKEN_DURATION: Duration = Duration::from_secs(60 * 60);

/// How long before loaded local-chain credentials expire to reload them.
const LOCAL_CHAIN_REFRESH_LEAD_TIME: Duration = Duration::from_secs(5 * 60);
/// Floor on the pre-expiry reload delay, so credentials that arrive near or past expiry cannot
/// cause a tight reload loop.
const LOCAL_CHAIN_MIN_REFRESH_DELAY: Duration = Duration::from_secs(60);
const LOCAL_CHAIN_INITIAL_RETRY_DELAY: Duration = Duration::from_secs(5 * 60);
const LOCAL_CHAIN_MAX_RETRY_DELAY: Duration = Duration::from_secs(60 * 60);

#[derive(Clone)]
pub(crate) struct BedrockOidcCredentialsConfig {
    pub task_id: String,
    pub role_arn: String,
    pub region: String,
}

pub(crate) fn bedrock_identity_token_error(error: anyhow::Error) -> anyhow::Error {
    const MESSAGE: &str = "Failed to mint AWS Bedrock task identity token";
    let message = match error.downcast_ref::<IdentityTokenUserFacingError>() {
        Some(detail) => format!("{MESSAGE}: {detail}"),
        None => MESSAGE.to_string(),
    };
    error.context(message)
}

pub(crate) fn aws_role_session_name(run_id: &str) -> String {
    format!("Oz_Run_{run_id}")
}

/// Cached STS client for OIDC credential refreshes -- cached on the last region used.
/// (in practice, there should only ever be 1 region used per warp app lifetime)
///
/// `AssumeRoleWithWebIdentity` is unauthenticated (the web identity token is the
/// credential), so we skip the default credentials chain via `no_credentials()`
/// and reuse a single client across refreshes.
static STS_CLIENT_CACHE: Mutex<Option<(String, aws_sdk_sts::Client)>> = Mutex::const_new(None);

pub(crate) async fn sts_client(region: &str) -> aws_sdk_sts::Client {
    let mut cache = STS_CLIENT_CACHE.lock().await;
    if let Some((cached_region, client)) = cache.as_ref()
        && cached_region == region
    {
        return client.clone();
    }

    let config = aws_config::defaults(aws_config::BehaviorVersion::latest())
        .no_credentials()
        .region(aws_config::Region::new(region.to_string()))
        .load()
        .await;
    let client = aws_sdk_sts::Client::new(&config);
    *cache = Some((region.to_string(), client.clone()));
    client
}

fn aws_credentials_state_for_error(err: LoadAwsCredentialsError) -> AwsCredentialsState {
    match err {
        LoadAwsCredentialsError::NotConfigured => AwsCredentialsState::Missing,
        LoadAwsCredentialsError::CredentialsLoadFailed(message) => {
            AwsCredentialsState::Failed { message }
        }
    }
}

/// Loads AWS credentials from the AWS SDK.
///
/// # Arguments
/// * `profile` - AWS profile name. If empty, uses the default AWS SDK behavior
///   (checks AWS_PROFILE env var, then uses "default").
pub async fn load_aws_credentials_from_sdk(
    profile: &str,
) -> Result<AwsCredentials, LoadAwsCredentialsError> {
    let region_provider = aws_config::meta::region::RegionProviderChain::default_provider();
    let loader =
        aws_config::defaults(aws_config::BehaviorVersion::latest()).region(region_provider);
    let loader = if profile.trim().is_empty() {
        loader // Let AWS SDK use its default behavior
    } else {
        loader.profile_name(profile)
    };
    let config = loader.load().await;

    let provider = config
        .credentials_provider()
        .ok_or(LoadAwsCredentialsError::NotConfigured)?;

    let creds = provider.provide_credentials().await.map_err(|e| {
        let message = user_facing_aws_credentials_error_message(&e, profile);
        log::warn!("{e}");
        // TODO(isaiah): turn this full SDK dump back down to debug once we've resolved
        // the current customer-facing AWS credential issue and no longer need prod-visible
        // provider internals for support debugging.
        log::warn!("{e:#?}");
        log::info!("AWS credential load failure message shown to user: {message}");
        LoadAwsCredentialsError::CredentialsLoadFailed(message)
    })?;

    Ok(AwsCredentials::new(
        creds.access_key_id().to_string(),
        creds.secret_access_key().to_string(),
        creds.session_token().map(|s| s.to_string()),
        creds.expiry(),
    ))
}

/// Extension trait for `ApiKeyManager` to handle AWS credential refresh.
pub trait AwsCredentialRefresher {
    /// Registers a `ModelEventDispatcher` to listen for block completion events.
    /// When a user executes a command matching the AWS auth refresh command,
    /// this will automatically refresh AWS credentials.
    fn register_model_event_dispatcher(
        &mut self,
        model_events: &ModelHandle<ModelEventDispatcher>,
        terminal_model: Arc<FairMutex<TerminalModel>>,
        ctx: &mut ModelContext<Self>,
    ) where
        Self: Sized;

    /// Sets up subscriptions to `UserWorkspaces` and `AISettings` to refresh AWS credentials
    /// when workspace settings or AWS Bedrock settings change.
    fn subscribe_to_settings_changes(&mut self, ctx: &mut ModelContext<Self>)
    where
        Self: Sized;
}

impl AwsCredentialRefresher for ApiKeyManager {
    fn register_model_event_dispatcher(
        &mut self,
        model_events: &ModelHandle<ModelEventDispatcher>,
        terminal_model: Arc<FairMutex<TerminalModel>>,
        ctx: &mut ModelContext<Self>,
    ) {
        // we cannot simply capture the strong references, or we risk having a reference cycle.
        let terminal_model_weak = Arc::downgrade(&terminal_model);
        ctx.subscribe_to_model(model_events, move |manager, _, event, ctx| {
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
                    refresh_local_chain_aws_credentials(manager, ctx);
                }
            }
        });
    }

    fn subscribe_to_settings_changes(&mut self, ctx: &mut ModelContext<Self>) {
        // `TeamsChanged` fires on every team metadata poll, not only on real changes, and also
        // performs the initial load on app startup.
        ctx.subscribe_to_model(&UserWorkspaces::handle(ctx), |manager, _, event, ctx| {
            if matches!(
                event,
                UserWorkspacesEvent::UpdateWorkspaceSettingsSuccess
                    | UserWorkspacesEvent::TeamsChanged
            ) {
                refresh_local_chain_aws_credentials_if_needed(manager, ctx);
            }
        });

        // Subscribe to AISettings changes to refresh AWS credentials when AWS Bedrock settings change
        ctx.subscribe_to_model(&AISettings::handle(ctx), |manager, _, event, ctx| {
            if matches!(
                event,
                AISettingsChangedEvent::AwsBedrockProfile { .. }
                    | AISettingsChangedEvent::AwsBedrockAuthRefreshCommand { .. }
                    | AISettingsChangedEvent::AwsBedrockCredentialsEnabled { .. }
            ) {
                refresh_local_chain_aws_credentials(manager, ctx);
            }
        });
    }
}

/// Reloads AWS credentials from the local AWS SDK credential chain (~/.aws) now, resetting any
/// pending reload and retry backoff. For explicit triggers: Bedrock settings changes, the Refresh
/// button, and the auth-command detector.
///
/// No-op under [`AwsCredentialsRefreshStrategy::OidcManaged`]: those credentials are minted and
/// refreshed by the agent driver, which holds the role, region, task id, and request scope. The
/// local chain must not overwrite a live STS session with its answer.
pub(crate) fn refresh_local_chain_aws_credentials(
    manager: &mut ApiKeyManager,
    ctx: &mut ModelContext<ApiKeyManager>,
) {
    if manager.aws_credentials_refresh_strategy() == AwsCredentialsRefreshStrategy::OidcManaged {
        return;
    }
    manager.set_local_aws_reload_timer(None);
    manager.set_local_aws_load_failures(0);
    start_local_chain_aws_credentials_load(manager, ctx);
}

/// Loads local-chain AWS credentials only when nothing is loaded, loading, or scheduled to
/// reload. Loading can run the user's credential provider (e.g. a `credential_process` helper
/// that prompts for approval), so team metadata polls must not repeat it; loaded credentials
/// are instead kept fresh by the reload scheduled ahead of their expiry.
fn refresh_local_chain_aws_credentials_if_needed(
    manager: &mut ApiKeyManager,
    ctx: &mut ModelContext<ApiKeyManager>,
) {
    if manager.aws_credentials_refresh_strategy() == AwsCredentialsRefreshStrategy::OidcManaged {
        return;
    }
    if !is_local_chain_available(ctx) {
        disable_local_chain_aws_credentials(manager, ctx);
        return;
    }
    if local_chain_load_needed(
        manager.aws_credentials_state(),
        manager.has_local_aws_reload_timer(),
    ) {
        start_local_chain_aws_credentials_load(manager, ctx);
    }
}

fn local_chain_load_needed(state: &AwsCredentialsState, has_pending_reload: bool) -> bool {
    if has_pending_reload {
        return false;
    }
    match state {
        AwsCredentialsState::Missing
        | AwsCredentialsState::Disabled
        | AwsCredentialsState::Failed { .. } => true,
        AwsCredentialsState::Refreshing | AwsCredentialsState::Loaded { .. } => false,
    }
}

/// Credential loading is a background `ApiKeyManager` job with no window behind it, and there
/// is one local AWS credential store, so it runs if any of the user's teams enables Bedrock.
/// Whether a given request may then carry those credentials is decided separately.
fn is_local_chain_available(ctx: &AppContext) -> bool {
    UserWorkspaces::as_ref(ctx).is_aws_bedrock_credentials_enabled_for_any_team(ctx)
}

fn disable_local_chain_aws_credentials(
    manager: &mut ApiKeyManager,
    ctx: &mut ModelContext<ApiKeyManager>,
) {
    manager.set_local_aws_reload_timer(None);
    manager.set_local_aws_load_failures(0);
    if *manager.aws_credentials_state() != AwsCredentialsState::Disabled {
        manager.set_aws_credentials_state(AwsCredentialsState::Disabled, ctx);
    }
}

fn start_local_chain_aws_credentials_load(
    manager: &mut ApiKeyManager,
    ctx: &mut ModelContext<ApiKeyManager>,
) {
    if manager.aws_credentials_refresh_strategy() != AwsCredentialsRefreshStrategy::LocalChain {
        return;
    }
    if !is_local_chain_available(ctx) {
        disable_local_chain_aws_credentials(manager, ctx);
        return;
    }

    let profile = (*AISettings::as_ref(ctx).aws_bedrock_profile).clone();
    manager.set_aws_credentials_state(AwsCredentialsState::Refreshing, ctx);
    let _ = ctx.spawn(
        async move { load_aws_credentials_from_sdk(&profile).await },
        apply_local_chain_load_result,
    );
}

fn apply_local_chain_load_result(
    manager: &mut ApiKeyManager,
    result: Result<AwsCredentials, LoadAwsCredentialsError>,
    ctx: &mut ModelContext<ApiKeyManager>,
) {
    // Ignore a local-chain result that completed after the agent driver switched to OIDC.
    if manager.aws_credentials_refresh_strategy() != AwsCredentialsRefreshStrategy::LocalChain {
        return;
    }
    if !is_local_chain_available(ctx) {
        disable_local_chain_aws_credentials(manager, ctx);
        return;
    }

    match result {
        Ok(credentials) => {
            manager.set_local_aws_load_failures(0);
            let reload_delay = credentials
                .expires_at()
                .map(|expires_at| local_chain_refresh_delay(expires_at, SystemTime::now()));
            manager.set_aws_credentials_state(
                AwsCredentialsState::Loaded {
                    credentials,
                    loaded_at: SystemTime::now(),
                },
                ctx,
            );
            match reload_delay {
                Some(delay) => schedule_local_chain_reload(delay, manager, ctx),
                None => manager.set_local_aws_reload_timer(None),
            }
        }
        Err(err) => {
            let failures = manager.local_aws_load_failures().saturating_add(1);
            manager.set_local_aws_load_failures(failures);
            let delay = local_chain_retry_delay(failures);
            log::info!(
                "Local AWS credential load failed ({failures} consecutive); retrying in {}s",
                delay.as_secs()
            );
            manager.set_aws_credentials_state(aws_credentials_state_for_error(err), ctx);
            schedule_local_chain_reload(delay, manager, ctx);
        }
    }
}

fn schedule_local_chain_reload(
    delay: Duration,
    manager: &mut ApiKeyManager,
    ctx: &mut ModelContext<ApiKeyManager>,
) {
    let timer = ctx.spawn(
        async move { Timer::after(delay).await },
        |manager, _, ctx| {
            manager.set_local_aws_reload_timer(None);
            start_local_chain_aws_credentials_load(manager, ctx);
        },
    );
    manager.set_local_aws_reload_timer(Some(timer));
}

fn local_chain_refresh_delay(expires_at: SystemTime, now: SystemTime) -> Duration {
    expires_at
        .checked_sub(LOCAL_CHAIN_REFRESH_LEAD_TIME)
        .and_then(|fire_at| fire_at.duration_since(now).ok())
        .unwrap_or(Duration::ZERO)
        .max(LOCAL_CHAIN_MIN_REFRESH_DELAY)
}

fn local_chain_retry_delay(consecutive_failures: u32) -> Duration {
    let doublings = consecutive_failures.saturating_sub(1).min(16);
    LOCAL_CHAIN_INITIAL_RETRY_DELAY
        .saturating_mul(1 << doublings)
        .min(LOCAL_CHAIN_MAX_RETRY_DELAY)
}

/// Refreshes credentials via OIDC identity token + STS AssumeRoleWithWebIdentity.
pub(crate) fn refresh_aws_credentials_oidc(
    config: BedrockOidcCredentialsConfig,
    request_scope: Option<RequestTeamScope>,
    manager: &mut ApiKeyManager,
    ctx: &mut ModelContext<ApiKeyManager>,
) -> BoxFuture<'static, Result<(), String>> {
    // Skip if credentials are already loaded and have not yet expired.
    if let AwsCredentialsState::Loaded { credentials, .. } = manager.aws_credentials_state() {
        let still_valid = credentials
            .expires_at()
            .and_then(|exp| exp.duration_since(SystemTime::now()).ok())
            .is_some();
        if still_valid {
            log::info!("Bedrock OIDC: credentials still valid, skipping refresh");
            return Box::pin(async { Ok(()) });
        }
    }

    log::info!(
        "Bedrock OIDC: preparing token mint for task {:?}",
        config.task_id
    );
    manager.set_aws_credentials_state(AwsCredentialsState::Refreshing, ctx);
    let token_future = ManagedSecretManager::handle(ctx)
        .as_ref(ctx)
        .issue_task_identity_token(
            request_scope,
            IdentityTokenOptions {
                audience: AWS_BEDROCK_STS_AUDIENCE.to_string(),
                requested_duration: BEDROCK_IDENTITY_TOKEN_DURATION,
                subject_template: vec1!["scoped_principal".to_string()],
            },
        );

    let (tx, rx) = channel();
    let _ = ctx.spawn(
        async move {
            let token = token_future.await.map_err(bedrock_identity_token_error)?;

            let client = sts_client(&config.region).await;
            let session_name = aws_role_session_name(&config.task_id);
            let credentials = client
                .assume_role_with_web_identity()
                .role_arn(&config.role_arn)
                .role_session_name(session_name)
                .web_identity_token(token.token)
                .send()
                .await
                .map_err(|err| {
                    // Surface the AWS service error message for a user-friendly error.
                    let detail = err
                        .as_service_error()
                        .map(|e| e.to_string())
                        .unwrap_or_else(|| err.to_string());
                    report_error!(
                        anyhow::Error::new(err)
                            .context("Bedrock OIDC: STS AssumeRoleWithWebIdentity SDK error")
                    );
                    anyhow::anyhow!("STS AssumeRoleWithWebIdentity failed: {detail}")
                })?
                .credentials
                .context("STS response did not include credentials")?;

            anyhow::Ok(AwsCredentials::new(
                credentials.access_key_id().to_string(),
                credentials.secret_access_key().to_string(),
                Some(credentials.session_token().to_string()),
                SystemTime::try_from(*credentials.expiration()).ok(),
            ))
        },
        move |manager, result, ctx| {
            let loaded_successfully = result.is_ok();
            let (new_state, tx_result) = match result {
                Ok(credentials) => (
                    AwsCredentialsState::Loaded {
                        credentials,
                        loaded_at: SystemTime::now(),
                    },
                    Ok(()),
                ),
                Err(e) => {
                    let message = e.to_string();
                    report_error!(e.context("Bedrock OIDC: failed to load credentials"));
                    (
                        AwsCredentialsState::Failed {
                            message: message.clone(),
                        },
                        Err(message),
                    )
                }
            };
            manager.set_aws_credentials_state(new_state, ctx);
            if loaded_successfully {
                log::info!("Bedrock OIDC: credentials loaded successfully");
            }
            let _ = tx.send(tx_result);
        },
    );
    Box::pin(async move {
        rx.await
            .unwrap_or_else(|_| Err("Credential refresh was interrupted".to_string()))
    })
}

#[cfg(test)]
#[path = "aws_credentials_tests.rs"]
mod tests;
