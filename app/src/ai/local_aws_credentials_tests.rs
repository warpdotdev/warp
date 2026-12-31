use std::sync::Arc;
use std::time::{Duration, SystemTime};

use settings::{PrivatePreferences, PublicPreferences};
use warpui::{AddSingletonModel, App};
use warpui_extras::user_preferences;

use super::*;
use crate::ai::llms::LLMModelHost;
use crate::server::server_api::ServerApiProvider;
use crate::server::server_api::team::MockTeamClient;
use crate::server::server_api::workspace::MockWorkspaceClient;
use crate::workspaces::team::{Team, TeamVisibility};
use crate::workspaces::workspace::{HostEnablementSetting, LlmHostSettings, Workspace};

#[test]
fn refresh_delay_fires_lead_time_before_expiry() {
    let now = SystemTime::now();
    assert_eq!(
        refresh_delay(now + Duration::from_secs(3600), now),
        Duration::from_secs(3600) - REFRESH_LEAD_TIME
    );
}

#[test]
fn refresh_delay_clamps_to_floor_near_or_past_expiry() {
    let now = SystemTime::now();
    assert_eq!(
        refresh_delay(now + Duration::from_secs(30), now),
        MIN_REFRESH_DELAY
    );
    assert_eq!(
        refresh_delay(now - Duration::from_secs(30), now),
        MIN_REFRESH_DELAY
    );
}

#[test]
fn retry_delay_doubles_up_to_cap() {
    let minutes = |m: u64| Duration::from_secs(m * 60);
    assert_eq!(retry_delay(1), minutes(5));
    assert_eq!(retry_delay(2), minutes(10));
    assert_eq!(retry_delay(3), minutes(20));
    assert_eq!(retry_delay(4), minutes(40));
    assert_eq!(retry_delay(5), MAX_RETRY_DELAY);
    assert_eq!(retry_delay(u32::MAX), MAX_RETRY_DELAY);
}

fn credentials(expires_in: Option<Duration>) -> AwsCredentials {
    AwsCredentials::new(
        "access-key".into(),
        "secret-key".into(),
        Some("session-token".into()),
        expires_in.map(|expires_in| SystemTime::now() + expires_in),
    )
}

fn loaded_state() -> AwsCredentialsState {
    AwsCredentialsState::Loaded {
        credentials: credentials(Some(Duration::from_secs(3600))),
        loaded_at: SystemTime::now(),
    }
}

fn workspace_with_bedrock_host(enabled: bool) -> Workspace {
    let mut team = Team {
        uid: 123.into(),
        name: "test".to_string(),
        color: None,
        invite_link: None,
        members: vec![],
        pending_email_invites: vec![],
        invite_link_domain_restrictions: vec![],
        billing_metadata: Default::default(),
        stripe_customer_id: None,
        settings: Default::default(),
        feature_model_choice: Default::default(),
        is_eligible_for_discovery: false,
        has_billing_history: false,
        visibility: TeamVisibility::Open,
    };
    team.settings.llm_settings.enabled = true;
    team.settings.llm_settings.host_configs.insert(
        LLMModelHost::AwsBedrock,
        LlmHostSettings {
            enabled,
            enablement_setting: HostEnablementSetting::Enforce,
            gcp_audience: None,
            gcp_sa_email: None,
        },
    );
    Workspace {
        uid: "workspace_uid123456789".to_string().into(),
        name: "test".to_string(),
        stripe_customer_id: None,
        teams: vec![team],
        open_teams: vec![],
        billing_metadata: Default::default(),
        bonus_grants_purchased_this_month: Default::default(),
        billing_cycle_usage: None,
        has_billing_history: false,
        settings: Default::default(),
        feature_model_choice: Default::default(),
        invite_link_domain_restrictions: vec![],
        pending_email_invites: vec![],
        is_eligible_for_discovery: false,
        members: vec![],
        total_requests_used_since_last_refresh: 0,
    }
}

/// Registers the refresher and the models it reads. No test here starts a real load, so none
/// runs the developer's own AWS credential provider.
fn initialize_app(app: &mut App, bedrock_enabled: bool) {
    app.add_singleton_model(|_| {
        PublicPreferences::new(Box::<user_preferences::in_memory::InMemoryPreferences>::default())
    });
    app.add_singleton_model(|_| {
        PrivatePreferences::new(Box::<user_preferences::in_memory::InMemoryPreferences>::default())
    });
    app.add_singleton_model(|_| ServerApiProvider::new_for_test());
    app.add_singleton_model(|_| warp_server_auth::auth_state::AuthStateProvider::new_for_test());
    app.add_singleton_model(crate::settings::AISettings::new_with_defaults);
    app.add_singleton_model(|ctx| {
        UserWorkspaces::mock(
            Arc::new(MockTeamClient::new()),
            Arc::new(MockWorkspaceClient::new()),
            vec![workspace_with_bedrock_host(bedrock_enabled)],
            ctx,
        )
    });
    app.update(|ctx| {
        warpui_extras::secure_storage::register_noop("test", ctx);
        ctx.add_singleton_model(ApiKeyManager::new);
    });
    app.add_singleton_model(LocalAwsCredentialsRefresher::new);
}

fn set_credentials_state(
    state: AwsCredentialsState,
    ctx: &mut ModelContext<LocalAwsCredentialsRefresher>,
) {
    ApiKeyManager::handle(ctx).update(ctx, |manager, ctx| {
        manager.set_aws_credentials_state(state, ctx);
    });
}

fn credentials_state(ctx: &AppContext) -> AwsCredentialsState {
    ApiKeyManager::as_ref(ctx).aws_credentials_state().clone()
}

#[test]
fn first_policy_check_marks_credentials_disabled_when_bedrock_is_off() {
    App::test((), |mut app| async move {
        initialize_app(&mut app, false);
        LocalAwsCredentialsRefresher::handle(&app).update(&mut app, |refresher, ctx| {
            refresher.sync_with_policy(ctx);

            assert_eq!(refresher.enabled, Some(false));
            assert_eq!(credentials_state(ctx), AwsCredentialsState::Disabled);
        });
    })
}

#[test]
fn unchanged_policy_does_not_reload() {
    App::test((), |mut app| async move {
        initialize_app(&mut app, true);
        LocalAwsCredentialsRefresher::handle(&app).update(&mut app, |refresher, ctx| {
            refresher.enabled = Some(true);
            set_credentials_state(loaded_state(), ctx);
            refresher.schedule_reload(Duration::from_secs(3600), ctx);
            let generation = refresher.generation;

            refresher.sync_with_policy(ctx);

            assert_eq!(refresher.generation, generation);
            assert!(refresher.reload_timer.is_some());
            assert!(matches!(
                credentials_state(ctx),
                AwsCredentialsState::Loaded { .. }
            ));
        });
    })
}

#[test]
fn policy_turning_off_stops_reloads() {
    App::test((), |mut app| async move {
        initialize_app(&mut app, false);
        LocalAwsCredentialsRefresher::handle(&app).update(&mut app, |refresher, ctx| {
            refresher.enabled = Some(true);
            refresher.consecutive_failures = 3;
            set_credentials_state(loaded_state(), ctx);
            refresher.schedule_reload(Duration::from_secs(3600), ctx);
            let generation = refresher.generation;

            refresher.sync_with_policy(ctx);

            assert_eq!(refresher.enabled, Some(false));
            assert!(refresher.generation > generation);
            assert!(refresher.reload_timer.is_none());
            assert_eq!(refresher.consecutive_failures, 0);
            assert_eq!(credentials_state(ctx), AwsCredentialsState::Disabled);
        });
    })
}

#[test]
fn superseded_load_result_is_ignored() {
    App::test((), |mut app| async move {
        initialize_app(&mut app, true);
        LocalAwsCredentialsRefresher::handle(&app).update(&mut app, |refresher, ctx| {
            refresher.generation = 2;
            set_credentials_state(AwsCredentialsState::Refreshing, ctx);

            refresher.apply_load_result(1, Ok(credentials(Some(Duration::from_secs(3600)))), ctx);

            assert_eq!(credentials_state(ctx), AwsCredentialsState::Refreshing);
            assert!(refresher.reload_timer.is_none());
        });
    })
}

#[test]
fn successful_load_schedules_reload_only_when_credentials_expire() {
    App::test((), |mut app| async move {
        initialize_app(&mut app, true);
        LocalAwsCredentialsRefresher::handle(&app).update(&mut app, |refresher, ctx| {
            refresher.consecutive_failures = 2;
            let generation = refresher.generation;

            refresher.apply_load_result(
                generation,
                Ok(credentials(Some(Duration::from_secs(3600)))),
                ctx,
            );
            assert!(matches!(
                credentials_state(ctx),
                AwsCredentialsState::Loaded { .. }
            ));
            assert!(refresher.reload_timer.is_some());
            assert_eq!(refresher.consecutive_failures, 0);

            refresher.cancel_reload_timer();
            refresher.apply_load_result(generation, Ok(credentials(None)), ctx);
            assert!(refresher.reload_timer.is_none());
        });
    })
}

#[test]
fn failed_load_backs_off() {
    App::test((), |mut app| async move {
        initialize_app(&mut app, true);
        LocalAwsCredentialsRefresher::handle(&app).update(&mut app, |refresher, ctx| {
            refresher.consecutive_failures = 1;
            let generation = refresher.generation;

            refresher.apply_load_result(
                generation,
                Err(LoadAwsCredentialsError::CredentialsLoadFailed(
                    "helper timed out".into(),
                )),
                ctx,
            );

            assert_eq!(
                credentials_state(ctx),
                AwsCredentialsState::Failed {
                    message: "helper timed out".into()
                }
            );
            assert_eq!(refresher.consecutive_failures, 2);
            assert!(refresher.reload_timer.is_some());
        });
    })
}

#[test]
fn oidc_managed_credentials_are_left_alone() {
    App::test((), |mut app| async move {
        initialize_app(&mut app, false);
        ApiKeyManager::handle(&app).update(&mut app, |manager, ctx| {
            manager.set_aws_credentials_refresh_strategy(
                AwsCredentialsRefreshStrategy::OidcManaged,
                ctx,
            );
            manager.set_aws_credentials_state(loaded_state(), ctx);
        });
        LocalAwsCredentialsRefresher::handle(&app).update(&mut app, |refresher, ctx| {
            refresher.sync_with_policy(ctx);
            let generation = refresher.generation;
            refresher.apply_load_result(
                generation,
                Err(LoadAwsCredentialsError::NotConfigured),
                ctx,
            );

            assert!(matches!(
                credentials_state(ctx),
                AwsCredentialsState::Loaded { .. }
            ));
            assert!(refresher.reload_timer.is_none());
        });
    })
}
