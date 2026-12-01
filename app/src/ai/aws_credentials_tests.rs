use std::sync::Arc;
use std::time::{Duration, SystemTime};

use aws_credential_types::provider::error::CredentialsError;
use settings::{PrivatePreferences, PublicPreferences};
use warpui::{AddSingletonModel, App};
use warpui_extras::user_preferences;

use super::*;
use crate::ai::agent_sdk::driver::AgentDriverError;
use crate::ai::llms::LLMModelHost;
use crate::server::server_api::ServerApiProvider;
use crate::server::server_api::team::MockTeamClient;
use crate::server::server_api::workspace::MockWorkspaceClient;
use crate::workspaces::team::{Team, TeamVisibility};
use crate::workspaces::workspace::{HostEnablementSetting, LlmHostSettings, Workspace};

#[test]
fn bedrock_mint_error_preserves_safe_server_message_in_run_failure() {
    let message = "Cannot issue a team-scoped identity token: you belong to multiple teams. Select a team using the X-Warp-Team-Uid request header.";
    let error = anyhow::Error::new(IdentityTokenUserFacingError(message.to_string()));
    let error = bedrock_identity_token_error(error);
    let run_error = AgentDriverError::AwsBedrockCredentialsFailed(error.to_string());
    assert_eq!(
        run_error.to_string(),
        format!(
            "Failed to initialize AWS Bedrock credentials: Failed to mint AWS Bedrock task identity token: {message}"
        )
    );
}

#[test]
fn bedrock_mint_error_does_not_surface_untrusted_error_details() {
    let error = anyhow::anyhow!("untrusted response with sensitive material")
        .context("HTTP request failed");
    assert_eq!(
        bedrock_identity_token_error(error).to_string(),
        "Failed to mint AWS Bedrock task identity token"
    );
}

#[test]
fn maps_credentials_not_loaded_to_user_message() {
    let message = user_facing_aws_credentials_error_message(
        &CredentialsError::not_loaded_no_source(),
        "sandbox",
    );

    assert_eq!(
        message,
        "AWS credentials were not found for the AWS profile `sandbox`. Log in with the AWS CLI or update your AWS credentials configuration, then refresh."
    );
}

#[test]
fn maps_invalid_configuration_to_user_message() {
    let message = user_facing_aws_credentials_error_message(
        &CredentialsError::invalid_configuration(std::io::Error::other("bad config")),
        "readonly",
    );

    assert_eq!(
        message,
        "The AWS profile `readonly` is invalid or incomplete in your local AWS configuration. Update your AWS profile settings and credentials, then refresh."
    );
}

#[test]
fn maps_provider_timeout_to_user_message() {
    let message = user_facing_aws_credentials_error_message(
        &CredentialsError::provider_timed_out(Duration::from_secs(5)),
        "sandbox",
    );

    assert_eq!(
        message,
        "Timed out while loading AWS credentials. Refresh and try again."
    );
}

#[test]
fn maps_provider_error_to_user_message() {
    let message = user_facing_aws_credentials_error_message(
        &CredentialsError::provider_error(std::io::Error::other("provider error")),
        "sandbox",
    );

    assert_eq!(
        message,
        "Unable to load AWS credentials from your configured provider. Refresh your AWS login and try again."
    );
}

#[test]
fn maps_unhandled_error_to_user_message() {
    let message = user_facing_aws_credentials_error_message(
        &CredentialsError::unhandled(std::io::Error::other("unexpected")),
        "sandbox",
    );

    assert_eq!(
        message,
        "Unexpected error while loading AWS credentials. Refresh your AWS login and try again."
    );
}

#[test]
fn refresh_delay_fires_lead_time_before_expiry() {
    let now = SystemTime::now();
    assert_eq!(
        local_chain_refresh_delay(now + Duration::from_secs(3600), now),
        Duration::from_secs(3600) - LOCAL_CHAIN_REFRESH_LEAD_TIME
    );
}

#[test]
fn refresh_delay_clamps_to_floor_near_or_past_expiry() {
    let now = SystemTime::now();
    assert_eq!(
        local_chain_refresh_delay(now + Duration::from_secs(30), now),
        LOCAL_CHAIN_MIN_REFRESH_DELAY
    );
    assert_eq!(
        local_chain_refresh_delay(now - Duration::from_secs(30), now),
        LOCAL_CHAIN_MIN_REFRESH_DELAY
    );
}

#[test]
fn retry_delay_doubles_up_to_cap() {
    let minutes = |m: u64| Duration::from_secs(m * 60);
    assert_eq!(local_chain_retry_delay(1), minutes(5));
    assert_eq!(local_chain_retry_delay(2), minutes(10));
    assert_eq!(local_chain_retry_delay(3), minutes(20));
    assert_eq!(local_chain_retry_delay(4), minutes(40));
    assert_eq!(local_chain_retry_delay(5), LOCAL_CHAIN_MAX_RETRY_DELAY);
    assert_eq!(
        local_chain_retry_delay(u32::MAX),
        LOCAL_CHAIN_MAX_RETRY_DELAY
    );
}

fn loaded_credentials_state() -> AwsCredentialsState {
    AwsCredentialsState::Loaded {
        credentials: AwsCredentials::new(
            "access-key".into(),
            "secret-key".into(),
            Some("session-token".into()),
            Some(SystemTime::now() + Duration::from_secs(3600)),
        ),
        loaded_at: SystemTime::now(),
    }
}

#[test]
fn load_needed_only_when_nothing_is_loaded_loading_or_scheduled() {
    let failed = AwsCredentialsState::Failed {
        message: "helper timed out".into(),
    };
    assert!(local_chain_load_needed(
        &AwsCredentialsState::Missing,
        false
    ));
    assert!(local_chain_load_needed(
        &AwsCredentialsState::Disabled,
        false
    ));
    assert!(local_chain_load_needed(&failed, false));
    assert!(!local_chain_load_needed(
        &AwsCredentialsState::Refreshing,
        false
    ));
    assert!(!local_chain_load_needed(&loaded_credentials_state(), false));

    for state in [
        AwsCredentialsState::Missing,
        AwsCredentialsState::Disabled,
        failed,
        AwsCredentialsState::Refreshing,
        loaded_credentials_state(),
    ] {
        assert!(!local_chain_load_needed(&state, true));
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

fn initialize_app(app: &mut App, workspaces: Vec<Workspace>) {
    app.add_singleton_model(|_| {
        PublicPreferences::new(Box::<user_preferences::in_memory::InMemoryPreferences>::default())
    });
    app.add_singleton_model(|_| {
        PrivatePreferences::new(Box::<user_preferences::in_memory::InMemoryPreferences>::default())
    });
    app.add_singleton_model(|_| ServerApiProvider::new_for_test());
    app.add_singleton_model(|_| crate::auth::AuthStateProvider::new_for_test());
    app.add_singleton_model(crate::settings::AISettings::new_with_defaults);
    app.add_singleton_model(|ctx| {
        UserWorkspaces::mock(
            Arc::new(MockTeamClient::new()),
            Arc::new(MockWorkspaceClient::new()),
            workspaces,
            ctx,
        )
    });
    app.update(|ctx| {
        warpui_extras::secure_storage::register_noop("test", ctx);
        ctx.add_singleton_model(ApiKeyManager::new);
    });
}

fn arm_pending_reload(manager: &mut ApiKeyManager, ctx: &mut ModelContext<ApiKeyManager>) {
    let timer = ctx.spawn(
        async { Timer::after(Duration::from_secs(3600)).await },
        |_, _, _| {},
    );
    manager.set_local_aws_reload_timer(Some(timer));
}

#[test]
fn poll_disables_and_cancels_pending_reload_when_bedrock_is_off() {
    let workspace = workspace_with_bedrock_host(false);
    App::test((), |mut app| async move {
        initialize_app(&mut app, vec![workspace]);
        ApiKeyManager::handle(&app).update(&mut app, |manager, ctx| {
            manager.set_aws_credentials_state(loaded_credentials_state(), ctx);
            manager.set_local_aws_load_failures(3);
            arm_pending_reload(manager, ctx);

            refresh_local_chain_aws_credentials_if_needed(manager, ctx);

            assert_eq!(
                *manager.aws_credentials_state(),
                AwsCredentialsState::Disabled
            );
            assert!(!manager.has_local_aws_reload_timer());
            assert_eq!(manager.local_aws_load_failures(), 0);
        });
    })
}

#[test]
fn poll_keeps_loaded_credentials_without_reloading() {
    let workspace = workspace_with_bedrock_host(true);
    App::test((), |mut app| async move {
        initialize_app(&mut app, vec![workspace]);
        ApiKeyManager::handle(&app).update(&mut app, |manager, ctx| {
            let loaded = loaded_credentials_state();
            manager.set_aws_credentials_state(loaded.clone(), ctx);
            arm_pending_reload(manager, ctx);

            refresh_local_chain_aws_credentials_if_needed(manager, ctx);

            assert_eq!(*manager.aws_credentials_state(), loaded);
            assert!(manager.has_local_aws_reload_timer());
        });
    })
}

#[test]
fn poll_does_not_retry_a_failed_load_before_its_backoff_elapses() {
    let workspace = workspace_with_bedrock_host(true);
    App::test((), |mut app| async move {
        initialize_app(&mut app, vec![workspace]);
        ApiKeyManager::handle(&app).update(&mut app, |manager, ctx| {
            let failed = AwsCredentialsState::Failed {
                message: "helper timed out".into(),
            };
            manager.set_aws_credentials_state(failed.clone(), ctx);
            manager.set_local_aws_load_failures(2);
            arm_pending_reload(manager, ctx);

            refresh_local_chain_aws_credentials_if_needed(manager, ctx);

            assert_eq!(*manager.aws_credentials_state(), failed);
            assert_eq!(manager.local_aws_load_failures(), 2);
            assert!(manager.has_local_aws_reload_timer());
        });
    })
}
