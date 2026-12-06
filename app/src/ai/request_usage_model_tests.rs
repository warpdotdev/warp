use std::sync::Arc;
use std::time::SystemTime;

use ai::LLMProvider;
use ai::api_keys::{
    ApiKeyManager, AwsCredentials, AwsCredentialsState, CustomEndpoint, CustomEndpointDefinitions,
    CustomEndpointModel, GrokTokens,
};
use chrono::{Duration, TimeZone};
use cloud_objects::ids::ServerId;
use warp_core::telemetry::testing::MockTelemetryContextProvider;
use warp_features::FeatureFlag;
use warp_graphql::billing::{AddonCreditsOption, OveragesPricing, PricingInfo};
use warp_server_auth::auth_state::AuthStateProvider;
use warpui::{App, ModelHandle};

use super::*;
use crate::ai::credit_availability::{AICreditAvailability, AICreditDenialReason, AICreditSource};
use crate::pricing::PricingInfoModel;
use crate::server::server_api::ServerApiProvider;
use crate::server::server_api::ai::MockAIClient;
use crate::server::server_api::team::MockTeamClient;
use crate::server::server_api::workspace::MockWorkspaceClient;
use crate::workspaces::team::{Team, TeamVisibility};
use crate::workspaces::user_workspaces::{
    TeamContextForOperation, TeamlessScopeForTest, UserWorkspaces,
};
use crate::workspaces::workspace::{
    AiOverages, ByoApiKeyPolicy, ByoEndpointPolicy, CustomerType,
    EnterpriseCreditsAutoReloadPolicy, EnterprisePayAsYouGoPolicy, HostEnablementSetting,
    LlmHostSettings, ManagedByokByoePolicy, PurchaseAddOnCreditsPolicy, TeamByoSettings, Workspace,
    WorkspaceUid,
};

fn create_test_workspace() -> (WorkspaceUid, Workspace) {
    let server_id: cloud_objects::ids::ServerId = 1_i64.into();
    let uid = WorkspaceUid::from(server_id);
    let workspace = Workspace::from_local_cache(uid, "Test Workspace".to_string(), None, None);
    (uid, workspace)
}

fn create_test_team(uid: i64) -> Team {
    Team {
        uid: uid.into(),
        name: format!("Team {uid}"),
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
    }
}

fn add_user_workspaces_with_workspace(app: &mut App, workspace: Workspace) {
    app.add_singleton_model(|ctx| {
        UserWorkspaces::mock(
            Arc::new(MockTeamClient::new()),
            Arc::new(MockWorkspaceClient::new()),
            vec![workspace],
            ctx,
        )
    });
}

fn add_request_usage_model(app: &mut App) -> ModelHandle<AIRequestUsageModel> {
    app.add_singleton_model(|_| AuthStateProvider::new_for_test());
    add_request_usage_model_without_auth(app)
}

fn add_request_usage_model_for_anonymous_users(app: &mut App) -> ModelHandle<AIRequestUsageModel> {
    app.add_singleton_model(|_| AuthStateProvider::new_anonymous_for_test());
    add_request_usage_model_without_auth(app)
}

fn add_request_usage_model_for_logged_out_users(app: &mut App) -> ModelHandle<AIRequestUsageModel> {
    app.add_singleton_model(|_| AuthStateProvider::new_logged_out_for_test());
    add_request_usage_model_without_auth(app)
}
fn register_user_preferences_for_tests(app: &mut App) {
    if app
        .models_of_type::<settings::PrivatePreferences>()
        .is_empty()
    {
        app.update(crate::settings::init_and_register_user_preferences);
    }
}

fn add_request_usage_model_without_auth(app: &mut App) -> ModelHandle<AIRequestUsageModel> {
    app.add_singleton_model(|_| ServerApiProvider::new_for_test());
    register_user_preferences_for_tests(app);
    app.update(|ctx| {
        warpui_extras::secure_storage::register_noop("test", ctx);
        MockTelemetryContextProvider::register(ctx);
        ctx.add_singleton_model(ApiKeyManager::new);
    });
    app.add_singleton_model(|_| PricingInfoModel::new());
    app.add_singleton_model(|ctx| {
        AIRequestUsageModel::new_for_test(ServerApiProvider::as_ref(ctx).get_ai_client(), ctx)
    })
}

/// Current-format endpoint: definition and secret are stored separately, and the secret is written
/// only through `persist_custom_endpoint_keys`. `add_custom_endpoint` would also fill the legacy
/// `keys.custom_endpoints` vector, which is the list the credit gate used to read.
fn install_current_format_custom_endpoint(app: &mut App, secret: Option<&str>) {
    let legacy = vec![CustomEndpoint {
        name: "Endpoint".to_string(),
        url: "https://api.example.com/v1".to_string(),
        api_key: "endpoint-secret".to_string(),
        schema: Default::default(),
        models: vec![CustomEndpointModel {
            name: "model".to_string(),
            alias: None,
            config_key: "config-key".to_string(),
        }],
    }];
    let (definitions, mut keys) = CustomEndpointDefinitions::from_legacy(&legacy)
        .expect("legacy endpoint should convert to a current-format definition");
    let id = definitions.id_at(0).expect("one endpoint").clone();
    match secret {
        Some(secret) => {
            keys.insert(id, secret.to_string());
        }
        None => {
            keys.remove(&id);
        }
    }
    ApiKeyManager::handle(app)
        .update(app, |manager, ctx| {
            manager.set_custom_endpoint_definitions(definitions, ctx);
            manager.persist_custom_endpoint_keys(keys, ctx)
        })
        .expect("noop secure storage should persist the endpoint secret");
}

/// Registers the request usage model backed by an explicit AI client so tests
/// can control the availability fetch behavior.
fn add_request_usage_model_with_client(
    app: &mut App,
    ai_client: Arc<dyn AIClient>,
) -> ModelHandle<AIRequestUsageModel> {
    register_user_preferences_for_tests(app);
    app.add_singleton_model(|ctx| AIRequestUsageModel::new_for_test(ai_client, ctx))
}

fn set_addon_credits_pricing_info(app: &mut App) {
    PricingInfoModel::handle(app).update(app, |model, ctx| {
        model.update_pricing_info(
            PricingInfo {
                plans: vec![],
                overages: OveragesPricing {
                    price_per_request_usd_cents: 1,
                },
                addon_credits_options: vec![AddonCreditsOption {
                    credits: 1000,
                    price_usd_cents: 1000,
                    usage_cents: None,
                }],
                promotion_message: None,
            },
            ctx,
        );
    });
}

fn standard_purchase_policy() -> PurchaseAddOnCreditsPolicy {
    PurchaseAddOnCreditsPolicy {
        enabled: true,
        premium_enabled: false,
        price_premium_bps: 0,
    }
}

fn premium_purchase_policy() -> PurchaseAddOnCreditsPolicy {
    PurchaseAddOnCreditsPolicy {
        enabled: false,
        premium_enabled: true,
        price_premium_bps: 1000,
    }
}

fn enable_auto_reload(workspace: &mut Workspace) {
    workspace
        .settings
        .addon_credits_settings
        .auto_reload_enabled = true;
    workspace
        .settings
        .addon_credits_settings
        .selected_auto_reload_credit_denomination = Some(1000);
}

#[test]
fn refresh_request_usage_returns_no_fresh_limit_when_logged_out() {
    App::test((), |mut app| async move {
        let request_usage_model = add_request_usage_model_for_logged_out_users(&mut app);
        let refresh =
            request_usage_model.update(&mut app, |model, ctx| model.refresh_request_usage(ctx));

        assert_eq!(refresh.await.unwrap(), None);
    });
}
#[test]
fn test_request_limit_info() {
    App::test((), |mut app| async move {
        let request_usage_model = add_request_usage_model(&mut app);
        request_usage_model.update(&mut app, |request_usage_model, _ctx| {
            request_usage_model.request_limit_info = RequestLimitInfo {
                limit: 200,
                num_requests_used_since_refresh: 39,
                included_usage_cents: None,
                usage_cents_used_since_last_refresh: None,
                next_refresh_time: ServerTimestamp::new(Utc::now() + Duration::days(1)),
                is_unlimited: false,
                request_limit_refresh_duration: RequestLimitRefreshDuration::Monthly,
                is_unlimited_voice: false,
                voice_request_limit: 100,
                voice_requests_used_since_last_refresh: 0,
                is_unlimited_codebase_indices: false,
                max_codebase_indices: 3,
                max_files_per_repo: 5000,
                embedding_generation_batch_size: 100,
            };
            assert_eq!(200, request_usage_model.request_limit());
            assert_eq!(39, request_usage_model.requests_used());
            assert_eq!(161, request_usage_model.requests_remaining());
        })
    });
}

#[test]
fn test_cached_request_limit_info_without_usage_cents_deserializes() {
    let mut cached = serde_json::to_value(RequestLimitInfo::default()).unwrap();
    let cached_object = cached.as_object_mut().unwrap();
    cached_object.remove("included_usage_cents");
    cached_object.remove("usage_cents_used_since_last_refresh");

    let request_limit_info: RequestLimitInfo = serde_json::from_value(cached).unwrap();

    assert_eq!(request_limit_info.included_usage_cents, None);
    assert_eq!(request_limit_info.usage_cents_used_since_last_refresh, None);
}

#[test]
fn test_request_limit_info_round_trips_usage_cents() {
    let request_limit_info = RequestLimitInfo {
        included_usage_cents: Some(1800.0),
        usage_cents_used_since_last_refresh: Some(70.2),
        ..RequestLimitInfo::default()
    };

    let serialized = serde_json::to_string(&request_limit_info).unwrap();
    let deserialized: RequestLimitInfo = serde_json::from_str(&serialized).unwrap();

    assert_eq!(deserialized.included_usage_cents, Some(1800.0));
    assert_eq!(deserialized.usage_cents_used_since_last_refresh, Some(70.2));
}

#[test]
fn test_dollar_accessors_expose_the_server_supplied_cents() {
    App::test((), |mut app| async move {
        let request_usage_model = add_request_usage_model(&mut app);
        request_usage_model.update(&mut app, |model, _ctx| {
            model.request_limit_info = RequestLimitInfo {
                included_usage_cents: Some(1800.0),
                usage_cents_used_since_last_refresh: Some(70.2),
                next_refresh_time: ServerTimestamp::new(Utc::now() + Duration::days(1)),
                ..RequestLimitInfo::default()
            };
            assert_eq!(model.included_usage_cents(), Some(1800.0));
            assert_eq!(model.usage_cents_used(), Some(70.2));
        })
    });
}

#[test]
fn test_usage_cents_used_is_zero_past_refresh_time() {
    App::test((), |mut app| async move {
        let request_usage_model = add_request_usage_model(&mut app);
        request_usage_model.update(&mut app, |model, _ctx| {
            model.request_limit_info = RequestLimitInfo {
                included_usage_cents: Some(1800.0),
                usage_cents_used_since_last_refresh: Some(70.2),
                next_refresh_time: ServerTimestamp::new(Utc::now() - Duration::seconds(1)),
                ..RequestLimitInfo::default()
            };
            assert_eq!(model.usage_cents_used(), Some(0.));
            assert_eq!(model.included_usage_cents(), Some(1800.0));
        })
    });
}

#[test]
fn test_dollar_accessors_are_none_without_server_supplied_cents() {
    App::test((), |mut app| async move {
        let request_usage_model = add_request_usage_model(&mut app);
        request_usage_model.update(&mut app, |model, _ctx| {
            model.request_limit_info = RequestLimitInfo::new_for_test(200, 39);
            assert_eq!(model.included_usage_cents(), None);
            assert_eq!(model.usage_cents_used(), None);
        })
    });
}

#[test]
fn test_request_limit_info_with_limit() {
    App::test((), |mut app| async move {
        let request_usage_model = add_request_usage_model(&mut app);
        request_usage_model.update(&mut app, |request_usage_model, _ctx| {
            request_usage_model.request_limit_info = RequestLimitInfo {
                limit: 999999999,
                num_requests_used_since_refresh: 39,
                included_usage_cents: None,
                usage_cents_used_since_last_refresh: None,
                next_refresh_time: ServerTimestamp::new(Utc::now() + Duration::minutes(1)),
                is_unlimited: false,
                request_limit_refresh_duration: RequestLimitRefreshDuration::Monthly,
                is_unlimited_voice: false,
                voice_request_limit: 100,
                voice_requests_used_since_last_refresh: 0,
                is_unlimited_codebase_indices: false,
                max_codebase_indices: 3,
                max_files_per_repo: 5000,
                embedding_generation_batch_size: 100,
            };
            assert_eq!(999999999, request_usage_model.request_limit());
            assert_eq!(39, request_usage_model.requests_used());
            assert_eq!(999999960, request_usage_model.requests_remaining());
        })
    });
}

#[test]
fn test_request_limit_info_past_refresh_time() {
    App::test((), |mut app| async move {
        let request_usage_model = add_request_usage_model(&mut app);
        request_usage_model.update(&mut app, |request_usage_model, _ctx| {
            request_usage_model.request_limit_info = RequestLimitInfo {
                limit: 200,
                num_requests_used_since_refresh: 39,
                included_usage_cents: None,
                usage_cents_used_since_last_refresh: None,
                next_refresh_time: ServerTimestamp::new(Utc::now() - Duration::seconds(1)),
                is_unlimited: false,
                request_limit_refresh_duration: RequestLimitRefreshDuration::Monthly,
                is_unlimited_voice: false,
                voice_request_limit: 100,
                voice_requests_used_since_last_refresh: 0,
                is_unlimited_codebase_indices: false,
                max_codebase_indices: 3,
                max_files_per_repo: 5000,
                embedding_generation_batch_size: 100,
            };
            assert_eq!(200, request_usage_model.request_limit());
            assert_eq!(0, request_usage_model.requests_used());
            assert_eq!(200, request_usage_model.requests_remaining());
        })
    });
}

#[test]
fn test_request_limit_info_is_unlimited_true() {
    App::test((), |mut app| async move {
        let request_usage_model = add_request_usage_model(&mut app);
        request_usage_model.update(&mut app, |request_usage_model, _ctx| {
            request_usage_model.request_limit_info = RequestLimitInfo {
                limit: 999999999,
                num_requests_used_since_refresh: 39,
                included_usage_cents: None,
                usage_cents_used_since_last_refresh: None,
                next_refresh_time: ServerTimestamp::new(Utc::now() + Duration::minutes(1)),
                is_unlimited: true,
                request_limit_refresh_duration: RequestLimitRefreshDuration::Monthly,
                is_unlimited_voice: false,
                voice_request_limit: 100,
                voice_requests_used_since_last_refresh: 0,
                is_unlimited_codebase_indices: false,
                max_codebase_indices: 3,
                max_files_per_repo: 5000,
                embedding_generation_batch_size: 100,
            };
            assert_eq!(999999999, request_usage_model.request_limit());
            assert_eq!(39, request_usage_model.requests_used());
            assert_eq!(999999999, request_usage_model.requests_remaining());
        })
    });
}

#[test]
fn test_has_any_ai_remaining_true_with_remaining_requests() {
    App::test((), |mut app| async move {
        app.add_singleton_model(UserWorkspaces::default_mock);
        let request_usage_model = add_request_usage_model(&mut app);

        request_usage_model.update(&mut app, |model, ctx| {
            // Some requests remaining, no bonus or overages needed.
            model.request_limit_info = RequestLimitInfo::new_for_test(10, 5);
            assert!(model.has_any_ai_remaining(&TeamlessScopeForTest, ctx));
        });
    });
}

#[test]
fn test_buy_credits_banner_shows_with_only_ambient_bonus_credits() {
    App::test((), |mut app| async move {
        let (_uid, mut workspace) = create_test_workspace();
        workspace
            .billing_metadata
            .tier
            .purchase_add_on_credits_policy = Some(standard_purchase_policy());

        add_user_workspaces_with_workspace(&mut app, workspace);
        let request_usage_model = add_request_usage_model(&mut app);

        request_usage_model.update(&mut app, |model, ctx| {
            model.request_limit_info = RequestLimitInfo::new_for_test(10, 10);
            model.bonus_grants = vec![BonusGrant {
                created_at: Utc::now(),
                cost_cents: 0,
                expiration: Some(Utc::now() + chrono::Duration::days(7)),
                grant_type: BonusGrantType::AmbientOnly,
                reason: "ambient trial credits".to_string(),
                user_facing_message: None,
                request_credits_granted: 1000,
                request_credits_remaining: 1000,
                usage_cents_granted: None,
                usage_cents_remaining: None,
                scope: BonusGrantScope::User,
            }];

            assert_eq!(
                model.compute_buy_addon_credits_banner_display_state(&TeamlessScopeForTest, ctx),
                BuyCreditsBannerDisplayState::OutOfCredits,
            );
        });
    });
}

#[test]
fn test_buy_credits_banner_shows_for_premium_enabled_plan_out_of_credits() {
    App::test((), |mut app| async move {
        // The test workspace has no teams: this covers the teamless fresh
        // free user, whose purchase policy lives on the workspace billing
        // metadata until their first purchase creates a team server-side.
        let (_uid, mut workspace) = create_test_workspace();
        workspace
            .billing_metadata
            .tier
            .purchase_add_on_credits_policy = Some(premium_purchase_policy());

        add_user_workspaces_with_workspace(&mut app, workspace);
        let request_usage_model = add_request_usage_model(&mut app);

        request_usage_model.update(&mut app, |model, ctx| {
            assert!(
                !UserWorkspaces::as_ref(ctx).has_teams(),
                "this test covers the teamless case"
            );
            model.request_limit_info = RequestLimitInfo::new_for_test(10, 10);
            model.bonus_grants.clear();

            assert_eq!(
                model.compute_buy_addon_credits_banner_display_state(&TeamlessScopeForTest, ctx),
                BuyCreditsBannerDisplayState::OutOfCredits,
            );
        });
    });
}

#[test]
fn test_buy_credits_banner_hidden_when_policy_fully_disabled() {
    App::test((), |mut app| async move {
        // Also a teamless workspace: without premiumEnabled the purchase
        // surfaces must stay hidden for fresh free users.
        let (_uid, mut workspace) = create_test_workspace();
        workspace
            .billing_metadata
            .tier
            .purchase_add_on_credits_policy = Some(PurchaseAddOnCreditsPolicy {
            enabled: false,
            premium_enabled: false,
            price_premium_bps: 0,
        });

        add_user_workspaces_with_workspace(&mut app, workspace);
        let request_usage_model = add_request_usage_model(&mut app);

        request_usage_model.update(&mut app, |model, ctx| {
            model.request_limit_info = RequestLimitInfo::new_for_test(10, 10);
            model.bonus_grants.clear();

            assert_eq!(
                model.compute_buy_addon_credits_banner_display_state(&TeamlessScopeForTest, ctx),
                BuyCreditsBannerDisplayState::Hidden,
            );
        });
    });
}

#[test]
fn test_buy_credits_banner_hidden_with_non_ambient_bonus_credits() {
    App::test((), |mut app| async move {
        let (_uid, mut workspace) = create_test_workspace();
        workspace
            .billing_metadata
            .tier
            .purchase_add_on_credits_policy = Some(standard_purchase_policy());

        add_user_workspaces_with_workspace(&mut app, workspace);
        let request_usage_model = add_request_usage_model(&mut app);

        request_usage_model.update(&mut app, |model, ctx| {
            model.request_limit_info = RequestLimitInfo::new_for_test(10, 10);
            model.bonus_grants = vec![BonusGrant {
                created_at: Utc::now(),
                cost_cents: 0,
                expiration: Some(Utc::now() + chrono::Duration::days(7)),
                grant_type: BonusGrantType::Any,
                reason: "standard bonus credits".to_string(),
                user_facing_message: None,
                request_credits_granted: 100,
                request_credits_remaining: 100,
                usage_cents_granted: None,
                usage_cents_remaining: None,
                scope: BonusGrantScope::User,
            }];

            assert_eq!(
                model.compute_buy_addon_credits_banner_display_state(&TeamlessScopeForTest, ctx),
                BuyCreditsBannerDisplayState::Hidden,
            );
        });
    });
}

#[test]
fn test_buy_credits_banner_shows_when_non_ambient_bonus_credits_are_depleted() {
    App::test((), |mut app| async move {
        let (_uid, mut workspace) = create_test_workspace();
        workspace
            .billing_metadata
            .tier
            .purchase_add_on_credits_policy = Some(standard_purchase_policy());

        add_user_workspaces_with_workspace(&mut app, workspace);
        let request_usage_model = add_request_usage_model(&mut app);

        request_usage_model.update(&mut app, |model, ctx| {
            model.request_limit_info = RequestLimitInfo::new_for_test(10, 10);
            model.bonus_grants = vec![BonusGrant {
                created_at: Utc::now(),
                cost_cents: 0,
                expiration: Some(Utc::now() + chrono::Duration::days(7)),
                grant_type: BonusGrantType::Any,
                reason: "depleted standard bonus credits".to_string(),
                user_facing_message: None,
                request_credits_granted: 100,
                request_credits_remaining: 0,
                usage_cents_granted: None,
                usage_cents_remaining: None,
                scope: BonusGrantScope::User,
            }];

            assert_eq!(
                model.compute_buy_addon_credits_banner_display_state(&TeamlessScopeForTest, ctx),
                BuyCreditsBannerDisplayState::OutOfCredits,
            );
        });
    });
}

#[test]
fn test_buy_credits_banner_hidden_when_server_reports_available() {
    App::test((), |mut app| async move {
        let (_uid, mut workspace) = create_test_workspace();
        workspace
            .billing_metadata
            .tier
            .purchase_add_on_credits_policy = Some(standard_purchase_policy());

        add_user_workspaces_with_workspace(&mut app, workspace);
        let request_usage_model = add_request_usage_model(&mut app);

        request_usage_model.update(&mut app, |model, ctx| {
            // Local base quota is exhausted; without server availability the
            // banner would show. A non-ambient server source must hide it.
            model.request_limit_info = RequestLimitInfo::new_for_test(10, 10);
            model.bonus_grants.clear();
            model.apply_server_availability(
                Ok(AICreditAvailability::available_with_source(Some(
                    AICreditSource::BonusGrant,
                ))),
                ctx,
            );

            assert_eq!(
                model.compute_buy_addon_credits_banner_display_state(&TeamlessScopeForTest, ctx),
                BuyCreditsBannerDisplayState::Hidden,
            );
        });
    });
}

#[test]
fn test_buy_credits_banner_shows_when_server_reports_out_of_credits() {
    App::test((), |mut app| async move {
        let (_uid, mut workspace) = create_test_workspace();
        workspace
            .billing_metadata
            .tier
            .purchase_add_on_credits_policy = Some(standard_purchase_policy());

        add_user_workspaces_with_workspace(&mut app, workspace);
        let request_usage_model = add_request_usage_model(&mut app);

        request_usage_model.update(&mut app, |model, ctx| {
            // Stale local base quota must not suppress the banner once the
            // server has denied interactive AI.
            model.request_limit_info = RequestLimitInfo::new_for_test(10, 5);
            model.bonus_grants.clear();
            model.apply_server_availability(
                Ok(AICreditAvailability::unavailable(
                    AICreditDenialReason::OutOfCredits,
                )),
                ctx,
            );

            assert_eq!(
                model.compute_buy_addon_credits_banner_display_state(&TeamlessScopeForTest, ctx),
                BuyCreditsBannerDisplayState::OutOfCredits,
            );
        });
    });
}

#[test]
fn test_buy_credits_banner_shows_when_server_source_is_ambient_only() {
    App::test((), |mut app| async move {
        let (_uid, mut workspace) = create_test_workspace();
        workspace
            .billing_metadata
            .tier
            .purchase_add_on_credits_policy = Some(standard_purchase_policy());

        add_user_workspaces_with_workspace(&mut app, workspace);
        let request_usage_model = add_request_usage_model(&mut app);

        request_usage_model.update(&mut app, |model, ctx| {
            model.request_limit_info = RequestLimitInfo::new_for_test(10, 10);
            model.bonus_grants.clear();
            model.apply_server_availability(
                Ok(AICreditAvailability::available_with_source(Some(
                    AICreditSource::AmbientBonusGrant,
                ))),
                ctx,
            );

            assert_eq!(
                model.compute_buy_addon_credits_banner_display_state(&TeamlessScopeForTest, ctx),
                BuyCreditsBannerDisplayState::OutOfCredits,
            );
        });
    });
}

#[test]
fn test_buy_credits_banner_hidden_when_out_of_credits_refined_by_local_byo() {
    App::test((), |mut app| async move {
        let (_uid, mut workspace) = create_test_workspace();
        workspace
            .billing_metadata
            .tier
            .purchase_add_on_credits_policy = Some(standard_purchase_policy());
        workspace.billing_metadata.tier.byo_api_key_policy =
            Some(ByoApiKeyPolicy { enabled: true });

        add_user_workspaces_with_workspace(&mut app, workspace);
        let request_usage_model = add_request_usage_model(&mut app);

        ApiKeyManager::handle(&app).update(&mut app, |manager, ctx| {
            manager.set_provider_key(LLMProvider::OpenAI, Some("test-key".to_string()), ctx);
        });

        request_usage_model.update(&mut app, |model, ctx| {
            model.request_limit_info = RequestLimitInfo::new_for_test(10, 10);
            model.bonus_grants.clear();
            model.apply_server_availability(
                Ok(AICreditAvailability::unavailable(
                    AICreditDenialReason::OutOfCredits,
                )),
                ctx,
            );

            assert!(
                model.has_any_ai_remaining(&TeamlessScopeForTest, ctx),
                "local BYO should refine OutOfCredits into available AI"
            );
            assert_eq!(
                model.compute_buy_addon_credits_banner_display_state(&TeamlessScopeForTest, ctx),
                BuyCreditsBannerDisplayState::Hidden,
            );
        });
    });
}

#[test]
fn test_buy_credits_banner_respects_monthly_limit_under_server_out_of_credits() {
    App::test((), |mut app| async move {
        let (_uid, mut workspace) = create_test_workspace();
        workspace
            .billing_metadata
            .tier
            .purchase_add_on_credits_policy = Some(standard_purchase_policy());
        enable_auto_reload(&mut workspace);
        // Zero monthly spend limit means any auto-reload is blocked.
        workspace
            .settings
            .addon_credits_settings
            .max_monthly_spend_cents = Some(0);

        add_user_workspaces_with_workspace(&mut app, workspace);
        let request_usage_model = add_request_usage_model(&mut app);
        set_addon_credits_pricing_info(&mut app);

        request_usage_model.update(&mut app, |model, ctx| {
            model.request_limit_info = RequestLimitInfo::new_for_test(10, 10);
            model.bonus_grants.clear();
            model.apply_server_availability(
                Ok(AICreditAvailability::unavailable(
                    AICreditDenialReason::OutOfCredits,
                )),
                ctx,
            );

            assert_eq!(
                model.compute_buy_addon_credits_banner_display_state(&TeamlessScopeForTest, ctx),
                BuyCreditsBannerDisplayState::MonthlyLimitReached,
            );
        });
    });
}

#[test]
fn test_ambient_credits_banner_dismissal_is_persisted() {
    App::test((), |mut app| async move {
        let request_usage_model = add_request_usage_model(&mut app);

        request_usage_model.update(&mut app, |model, ctx| {
            assert!(!model.is_ambient_credits_banner_dismissed());
            model.dismiss_ambient_credits_banner(ctx);
            assert!(model.is_ambient_credits_banner_dismissed());
        });

        app.update(|ctx| {
            let stored_value = ctx
                .private_user_preferences()
                .read_value(AMBIENT_CREDITS_BANNER_DISMISSED_KEY)
                .unwrap();
            assert_eq!(stored_value, Some("true".to_owned()));
        });
    });
}

#[test]
fn test_ambient_credits_banner_dismissal_loads_from_preferences() {
    App::test((), |mut app| async move {
        register_user_preferences_for_tests(&mut app);
        app.update(|ctx| {
            ctx.private_user_preferences()
                .write_value(AMBIENT_CREDITS_BANNER_DISMISSED_KEY, "true".to_owned())
                .unwrap();
        });

        let request_usage_model = add_request_usage_model(&mut app);

        request_usage_model.update(&mut app, |model, _ctx| {
            assert!(model.is_ambient_credits_banner_dismissed());
        });
    });
}
#[test]
fn test_has_any_ai_remaining_false_when_no_requests_or_bonus() {
    App::test((), |mut app| async move {
        app.add_singleton_model(UserWorkspaces::default_mock);
        let request_usage_model = add_request_usage_model(&mut app);

        request_usage_model.update(&mut app, |model, ctx| {
            // At limit, no bonus credits and no overages.
            model.request_limit_info = RequestLimitInfo::new_for_test(10, 10);
            assert!(!model.has_any_ai_remaining(&TeamlessScopeForTest, ctx));
        });
    });
}

#[test]
fn test_has_any_ai_remaining_true_with_user_bonus_credits() {
    App::test((), |mut app| async move {
        app.add_singleton_model(UserWorkspaces::default_mock);
        let request_usage_model = add_request_usage_model(&mut app);

        request_usage_model.update(&mut app, |model, ctx| {
            // No standard requests remaining.
            model.request_limit_info = RequestLimitInfo::new_for_test(10, 10);

            // User-level bonus credits remaining.
            model.bonus_grants = vec![BonusGrant {
                created_at: Utc::now(),
                cost_cents: 0,
                expiration: Some(Utc::now() + chrono::Duration::days(7)),
                grant_type: BonusGrantType::Any,
                reason: "test user bonus".to_string(),
                user_facing_message: None,
                request_credits_granted: 5,
                request_credits_remaining: 5,
                usage_cents_granted: None,
                usage_cents_remaining: None,
                scope: BonusGrantScope::User,
            }];

            assert!(
                model.has_any_ai_remaining(&TeamlessScopeForTest, ctx),
                "expected has_any_ai_remaining to be true when user bonus credits exist",
            );
        });
    });
}

#[test]
fn test_has_any_ai_remaining_true_with_workspace_overages() {
    App::test((), |mut app| async move {
        // Create a workspace with overages enabled and remaining.
        let (_uid, mut workspace) = create_test_workspace();
        workspace.settings.usage_based_pricing_settings.enabled = true;
        workspace
            .settings
            .usage_based_pricing_settings
            .max_monthly_spend_cents = Some(1_000);
        workspace.billing_metadata.ai_overages = Some(AiOverages {
            current_monthly_request_cost_cents: 100,
            current_monthly_requests_used: 100,
            current_period_end: Utc::now() + chrono::Duration::days(7),
        });

        add_user_workspaces_with_workspace(&mut app, workspace);
        let request_usage_model = add_request_usage_model(&mut app);

        request_usage_model.update(&mut app, |model, ctx| {
            // No standard requests left and no bonus credits.
            model.request_limit_info = RequestLimitInfo::new_for_test(10, 10);
            model.bonus_grants.clear();

            assert!(
                model.has_any_ai_remaining(&TeamlessScopeForTest, ctx),
                "expected overages to count as remaining AI when standard requests are exhausted",
            );
        });
    });
}

#[test]
fn test_has_any_ai_remaining_true_with_workspace_bonus_credits() {
    App::test((), |mut app| async move {
        let (uid, workspace) = create_test_workspace();
        add_user_workspaces_with_workspace(&mut app, workspace);
        let request_usage_model = add_request_usage_model(&mut app);

        request_usage_model.update(&mut app, |model, ctx| {
            // No standard requests remaining.
            model.request_limit_info = RequestLimitInfo::new_for_test(10, 10);

            // Workspace-level bonus credits remaining.
            model.bonus_grants = vec![BonusGrant {
                created_at: Utc::now(),
                cost_cents: 0,
                expiration: Some(Utc::now() + chrono::Duration::days(7)),
                grant_type: BonusGrantType::Any,
                reason: "test workspace bonus".to_string(),
                user_facing_message: None,
                request_credits_granted: 5,
                request_credits_remaining: 5,
                usage_cents_granted: None,
                usage_cents_remaining: None,
                scope: BonusGrantScope::Workspace(uid),
            }];

            assert!(
                model.has_any_ai_remaining(&TeamlessScopeForTest, ctx),
                "expected has_any_ai_remaining to be true when workspace bonus credits exist",
            );
        });
    });
}

#[test]
fn test_total_workspace_and_team_bonus_credits_counts_both_scopes() {
    App::test((), |mut app| async move {
        let (uid, workspace) = create_test_workspace();
        let other_uid = WorkspaceUid::from(cloud_objects::ids::ServerId::from(2_i64));
        add_user_workspaces_with_workspace(&mut app, workspace);
        let request_usage_model = add_request_usage_model(&mut app);

        request_usage_model.update(&mut app, |model, _ctx| {
            let make = |scope, remaining| BonusGrant {
                created_at: Utc::now(),
                cost_cents: 0,
                expiration: None,
                grant_type: BonusGrantType::Any,
                reason: "test".to_string(),
                user_facing_message: None,
                request_credits_granted: remaining,
                request_credits_remaining: remaining,
                usage_cents_granted: None,
                usage_cents_remaining: None,
                scope,
            };
            model.bonus_grants = vec![
                make(BonusGrantScope::User, 5),
                make(BonusGrantScope::Team(uid), 7),
                make(BonusGrantScope::Workspace(uid), 11),
                make(BonusGrantScope::Team(other_uid), 13),
            ];

            assert_eq!(
                model.total_workspace_and_team_bonus_credits_remaining(uid),
                18
            );
            assert_eq!(model.total_user_interactive_bonus_credits_remaining(), 5);
        });
    });
}

#[test]
fn test_bonus_usage_cents_remaining_sums_grants_with_dollar_values() {
    App::test((), |mut app| async move {
        let (uid, workspace) = create_test_workspace();
        add_user_workspaces_with_workspace(&mut app, workspace);
        let request_usage_model = add_request_usage_model(&mut app);

        request_usage_model.update(&mut app, |model, _ctx| {
            let make = |scope, grant_type, remaining, usage_cents_remaining| BonusGrant {
                created_at: Utc::now(),
                cost_cents: 0,
                expiration: None,
                grant_type,
                reason: "test".to_string(),
                user_facing_message: None,
                request_credits_granted: remaining,
                request_credits_remaining: remaining,
                usage_cents_granted: usage_cents_remaining,
                usage_cents_remaining,
                scope,
            };
            // The sums report the server-supplied cents regardless of the billing unit; the
            // tier decides whether a surface shows them.
            model.request_limit_info = RequestLimitInfo::new_for_test(10, 0);
            model.bonus_grants = vec![
                make(BonusGrantScope::User, BonusGrantType::Any, 5, Some(9.0)),
                make(
                    BonusGrantScope::User,
                    BonusGrantType::AmbientOnly,
                    100,
                    Some(180.0),
                ),
                make(
                    BonusGrantScope::Team(uid),
                    BonusGrantType::Any,
                    7,
                    Some(12.5),
                ),
                make(
                    BonusGrantScope::Workspace(uid),
                    BonusGrantType::Any,
                    11,
                    Some(19.75),
                ),
            ];

            assert_eq!(
                model.total_workspace_and_team_bonus_usage_cents_remaining(uid),
                Some(32.25)
            );
            assert_eq!(
                model.total_user_interactive_bonus_usage_cents_remaining(),
                Some(9.0)
            );
            assert_eq!(model.ambient_only_usage_cents_remaining(), Some(180.0));

            // A grant without a dollar value makes its total fall back to credits.
            model.bonus_grants.push(make(
                BonusGrantScope::Team(uid),
                BonusGrantType::Any,
                3,
                None,
            ));
            model.bonus_grants.push(make(
                BonusGrantScope::User,
                BonusGrantType::AmbientOnly,
                3,
                None,
            ));
            assert_eq!(
                model.total_workspace_and_team_bonus_usage_cents_remaining(uid),
                None
            );
            assert_eq!(
                model.total_workspace_and_team_bonus_credits_remaining(uid),
                21
            );
            assert_eq!(model.ambient_only_usage_cents_remaining(), None);
            assert_eq!(model.ambient_only_credits_remaining(), Some(103));
        });
    });
}

#[test]
fn test_bonus_usage_cents_remaining_without_grants() {
    App::test((), |mut app| async move {
        let (uid, workspace) = create_test_workspace();
        add_user_workspaces_with_workspace(&mut app, workspace);
        let request_usage_model = add_request_usage_model(&mut app);

        request_usage_model.update(&mut app, |model, _ctx| {
            model.bonus_grants.clear();

            // An empty pool is a known zero-dollar balance, while "no ambient grants" stays
            // unknown like its credit counterpart.
            assert_eq!(
                model.total_workspace_and_team_bonus_usage_cents_remaining(uid),
                Some(0.0)
            );
            assert_eq!(
                model.total_user_interactive_bonus_usage_cents_remaining(),
                Some(0.0)
            );
            assert_eq!(model.ambient_only_usage_cents_remaining(), None);
            assert_eq!(model.ambient_only_credits_remaining(), None);
        });
    });
}

#[test]
fn test_has_any_ai_remaining_true_with_payg_enabled() {
    App::test((), |mut app| async move {
        // Create a workspace with pay-as-you-go enabled.
        let (_uid, mut workspace) = create_test_workspace();
        workspace.billing_metadata.customer_type = CustomerType::Enterprise;
        workspace
            .billing_metadata
            .tier
            .enterprise_pay_as_you_go_policy = Some(EnterprisePayAsYouGoPolicy { enabled: true });

        add_user_workspaces_with_workspace(&mut app, workspace);
        let request_usage_model = add_request_usage_model(&mut app);

        request_usage_model.update(&mut app, |model, ctx| {
            // No standard requests remaining, no bonus credits.
            model.request_limit_info = RequestLimitInfo::new_for_test(10, 10);
            model.bonus_grants.clear();

            assert!(
                model.has_any_ai_remaining(&TeamlessScopeForTest, ctx),
                "expected has_any_ai_remaining to be true when pay-as-you-go is enabled",
            );
        });
    });
}

#[test]
fn test_has_any_ai_remaining_true_with_enterprise_auto_reload() {
    App::test((), |mut app| async move {
        // Create a workspace with enterprise auto-reload enabled.
        let (_uid, mut workspace) = create_test_workspace();
        workspace.billing_metadata.customer_type = CustomerType::Enterprise;
        workspace
            .billing_metadata
            .tier
            .enterprise_credits_auto_reload_policy =
            Some(EnterpriseCreditsAutoReloadPolicy { enabled: true });

        add_user_workspaces_with_workspace(&mut app, workspace);
        let request_usage_model = add_request_usage_model(&mut app);

        request_usage_model.update(&mut app, |model, ctx| {
            // No standard requests remaining, no bonus credits.
            model.request_limit_info = RequestLimitInfo::new_for_test(10, 10);
            model.bonus_grants.clear();

            assert!(
                model.has_any_ai_remaining(&TeamlessScopeForTest, ctx),
                "expected has_any_ai_remaining to be true when enterprise auto-reload is enabled",
            );
        });
    });
}

#[test]
fn test_has_any_ai_remaining_false_with_enterprise_auto_reload_policy_on_non_enterprise() {
    App::test((), |mut app| async move {
        let (_uid, mut workspace) = create_test_workspace();
        workspace
            .billing_metadata
            .tier
            .enterprise_credits_auto_reload_policy =
            Some(EnterpriseCreditsAutoReloadPolicy { enabled: true });

        add_user_workspaces_with_workspace(&mut app, workspace);
        let request_usage_model = add_request_usage_model(&mut app);

        request_usage_model.update(&mut app, |model, ctx| {
            model.request_limit_info = RequestLimitInfo::new_for_test(10, 10);
            model.bonus_grants.clear();

            assert!(
                !model.has_any_ai_remaining(&TeamlessScopeForTest, ctx),
                "expected has_any_ai_remaining to be false when enterprise auto-reload policy is enabled for a non-enterprise workspace",
            );
        });
    });
}

#[test]
fn test_has_any_ai_remaining_true_with_self_serve_auto_reload() {
    App::test((), |mut app| async move {
        let (_uid, mut workspace) = create_test_workspace();
        workspace
            .billing_metadata
            .tier
            .purchase_add_on_credits_policy = Some(standard_purchase_policy());
        enable_auto_reload(&mut workspace);

        add_user_workspaces_with_workspace(&mut app, workspace);
        let request_usage_model = add_request_usage_model(&mut app);
        set_addon_credits_pricing_info(&mut app);

        request_usage_model.update(&mut app, |model, ctx| {
            model.request_limit_info = RequestLimitInfo::new_for_test(10, 10);
            model.bonus_grants.clear();

            assert!(
                model.has_any_ai_remaining(&TeamlessScopeForTest, ctx),
                "expected has_any_ai_remaining to be true when self-serve auto-reload is enabled",
            );
        });
    });
}

#[test]
fn test_has_any_ai_remaining_true_with_premium_auto_reload() {
    App::test((), |mut app| async move {
        let (_uid, mut workspace) = create_test_workspace();
        workspace
            .billing_metadata
            .tier
            .purchase_add_on_credits_policy = Some(premium_purchase_policy());
        enable_auto_reload(&mut workspace);

        add_user_workspaces_with_workspace(&mut app, workspace);
        let request_usage_model = add_request_usage_model(&mut app);
        set_addon_credits_pricing_info(&mut app);

        request_usage_model.update(&mut app, |model, ctx| {
            model.request_limit_info = RequestLimitInfo::new_for_test(10, 10);
            model.bonus_grants.clear();

            assert!(
                model.has_any_ai_remaining(&TeamlessScopeForTest, ctx),
                "expected has_any_ai_remaining to be true when premium-plan auto-reload is enabled",
            );
        });
    });
}

#[test]
fn test_has_any_ai_remaining_false_when_premium_auto_reload_would_exceed_limit() {
    App::test((), |mut app| async move {
        let (_uid, mut workspace) = create_test_workspace();
        workspace
            .billing_metadata
            .tier
            .purchase_add_on_credits_policy = Some(premium_purchase_policy());
        enable_auto_reload(&mut workspace);
        // The reload's list price is $10.00 but the premium price is $11.00;
        // a $10.50 monthly limit only blocks the reload when the premium
        // surcharge is included in the check.
        workspace
            .settings
            .addon_credits_settings
            .max_monthly_spend_cents = Some(1050);

        add_user_workspaces_with_workspace(&mut app, workspace);
        let request_usage_model = add_request_usage_model(&mut app);
        set_addon_credits_pricing_info(&mut app);

        request_usage_model.update(&mut app, |model, ctx| {
            model.request_limit_info = RequestLimitInfo::new_for_test(10, 10);
            model.bonus_grants.clear();

            assert!(
                !model.has_any_ai_remaining(&TeamlessScopeForTest, ctx),
                "expected has_any_ai_remaining to be false when the premium-priced reload would exceed the monthly spend limit",
            );
        });
    });
}

#[test]
fn test_has_any_ai_remaining_true_with_self_serve_auto_reload_and_billing_v2_disabled() {
    App::test((), |mut app| async move {
        let _guard = FeatureFlag::BillingAndUsagePageV2.override_enabled(false);

        let (_uid, mut workspace) = create_test_workspace();
        workspace
            .billing_metadata
            .tier
            .purchase_add_on_credits_policy = Some(standard_purchase_policy());
        enable_auto_reload(&mut workspace);

        add_user_workspaces_with_workspace(&mut app, workspace);
        let request_usage_model = add_request_usage_model(&mut app);
        set_addon_credits_pricing_info(&mut app);

        request_usage_model.update(&mut app, |model, ctx| {
            model.request_limit_info = RequestLimitInfo::new_for_test(10, 10);
            model.bonus_grants.clear();

            assert!(
                model.has_any_ai_remaining(&TeamlessScopeForTest, ctx),
                "expected has_any_ai_remaining to be true when self-serve auto-reload is enabled without Billing and Usage V2",
            );
        });
    });
}

#[test]
fn test_has_any_ai_remaining_false_with_add_on_credits_policy_when_purchase_would_exceed_limit() {
    App::test((), |mut app| async move {
        let (_uid, mut workspace) = create_test_workspace();
        workspace
            .billing_metadata
            .tier
            .purchase_add_on_credits_policy = Some(standard_purchase_policy());
        enable_auto_reload(&mut workspace);
        workspace
            .settings
            .addon_credits_settings
            .max_monthly_spend_cents = Some(1000);
        workspace.bonus_grants_purchased_this_month.cents_spent = 500;

        add_user_workspaces_with_workspace(&mut app, workspace);
        let request_usage_model = add_request_usage_model(&mut app);
        set_addon_credits_pricing_info(&mut app);

        request_usage_model.update(&mut app, |model, ctx| {
            model.request_limit_info = RequestLimitInfo::new_for_test(10, 10);
            model.bonus_grants.clear();

            assert!(
                !model.has_any_ai_remaining(&TeamlessScopeForTest, ctx),
                "expected has_any_ai_remaining to be false when add-on credit purchase would exceed the monthly spend limit",
            );
        });
    });
}

#[test]
fn test_has_any_ai_remaining_false_with_workspace_no_pricing_no_overages_no_credits() {
    App::test((), |mut app| async move {
        // Create a workspace with no tier pricing (default).
        let (_uid, workspace) = create_test_workspace();

        add_user_workspaces_with_workspace(&mut app, workspace);
        let request_usage_model = add_request_usage_model(&mut app);

        request_usage_model.update(&mut app, |model, ctx| {
            // No standard requests remaining, no bonus credits.
            model.request_limit_info = RequestLimitInfo::new_for_test(10, 10);
            model.bonus_grants.clear();

            assert!(
                !model.has_any_ai_remaining(&TeamlessScopeForTest, ctx),
                "expected has_any_ai_remaining to be false with no pricing, no overages, no credits",
            );
        });
    });
}

#[test]
fn test_has_any_ai_remaining_false_both_payg_and_autoreload_disabled() {
    App::test((), |mut app| async move {
        // Create a workspace with policies but payg disabled and auto-reload disabled.
        let (_uid, mut workspace) = create_test_workspace();
        workspace
            .billing_metadata
            .tier
            .enterprise_pay_as_you_go_policy = Some(EnterprisePayAsYouGoPolicy { enabled: false });
        workspace
            .billing_metadata
            .tier
            .enterprise_credits_auto_reload_policy =
            Some(EnterpriseCreditsAutoReloadPolicy { enabled: false });

        add_user_workspaces_with_workspace(&mut app, workspace);
        let request_usage_model = add_request_usage_model(&mut app);

        request_usage_model.update(&mut app, |model, ctx| {
            // No standard requests remaining, no bonus credits.
            model.request_limit_info = RequestLimitInfo::new_for_test(10, 10);
            model.bonus_grants.clear();

            assert!(
                !model.has_any_ai_remaining(&TeamlessScopeForTest, ctx),
                "expected has_any_ai_remaining to be false with policies but payg and auto-reload disabled",
            );
        });
    });
}

#[test]
fn test_has_any_ai_remaining_true_with_byok_enabled_and_key_provided() {
    App::test((), |mut app| async move {
        // Create a workspace with BYOK (Bring Your Own Key) enabled.
        let (_uid, mut workspace) = create_test_workspace();
        workspace.billing_metadata.tier.byo_api_key_policy =
            Some(ByoApiKeyPolicy { enabled: true });

        add_user_workspaces_with_workspace(&mut app, workspace);
        let request_usage_model = add_request_usage_model(&mut app);

        ApiKeyManager::handle(&app).update(&mut app, |manager, ctx| {
            manager.set_provider_key(LLMProvider::OpenAI, Some("test-key".to_string()), ctx);
        });

        request_usage_model.update(&mut app, |model, ctx| {
            // No standard requests remaining, no bonus credits.
            model.request_limit_info = RequestLimitInfo::new_for_test(10, 10);
            model.bonus_grants.clear();

            assert!(
                model.has_any_ai_remaining(&TeamlessScopeForTest, ctx),
                "expected has_any_ai_remaining to be true when BYOK is enabled and a key is provided",
            );
        });
    });
}

#[test]
fn test_has_any_ai_remaining_false_with_byok_enabled_but_no_key() {
    App::test((), |mut app| async move {
        // Create a workspace with BYOK enabled but no key provided.
        let (_uid, mut workspace) = create_test_workspace();
        workspace.billing_metadata.tier.byo_api_key_policy =
            Some(ByoApiKeyPolicy { enabled: true });

        add_user_workspaces_with_workspace(&mut app, workspace);
        let request_usage_model = add_request_usage_model(&mut app);

        request_usage_model.update(&mut app, |model, ctx| {
            // No standard requests remaining, no bonus credits.
            model.request_limit_info = RequestLimitInfo::new_for_test(10, 10);
            model.bonus_grants.clear();

            assert!(
                !model.has_any_ai_remaining(&TeamlessScopeForTest, ctx),
                "expected has_any_ai_remaining to be false when BYOK is enabled but no key is provided",
            );
        });
    });
}

#[test]
fn test_has_any_ai_remaining_true_with_grok_subscription_connected() {
    App::test((), |mut app| async move {
        // Workspace with BYO enabled — the policy a connected Grok
        // subscription's OAuth token rides on.
        let (_uid, mut workspace) = create_test_workspace();
        workspace.billing_metadata.tier.byo_api_key_policy =
            Some(ByoApiKeyPolicy { enabled: true });

        add_user_workspaces_with_workspace(&mut app, workspace);
        let request_usage_model = add_request_usage_model(&mut app);

        // Connect a Grok subscription but provide no pasted API key.
        ApiKeyManager::handle(&app).update(&mut app, |manager, ctx| {
            manager.set_grok_tokens(
                Some(GrokTokens {
                    access_token: "grok-test-token".to_string(),
                    ..Default::default()
                }),
                ctx,
            );
        });

        request_usage_model.update(&mut app, |model, ctx| {
            // No standard requests remaining, no bonus credits.
            model.request_limit_info = RequestLimitInfo::new_for_test(10, 10);
            model.bonus_grants.clear();

            assert!(
                model.has_any_ai_remaining(&TeamlessScopeForTest, ctx),
                "expected has_any_ai_remaining to be true when a Grok subscription is connected and BYO is enabled",
            );
        });
    });
}

#[test]
fn test_has_any_ai_remaining_false_with_grok_subscription_but_byo_disabled() {
    App::test((), |mut app| async move {
        // No BYO policy: the Grok token can't be sent, so it must not count as
        // available AI.
        let (_uid, workspace) = create_test_workspace();

        add_user_workspaces_with_workspace(&mut app, workspace);
        let request_usage_model = add_request_usage_model(&mut app);

        ApiKeyManager::handle(&app).update(&mut app, |manager, ctx| {
            manager.set_grok_tokens(
                Some(GrokTokens {
                    access_token: "grok-test-token".to_string(),
                    ..Default::default()
                }),
                ctx,
            );
        });

        request_usage_model.update(&mut app, |model, ctx| {
            model.request_limit_info = RequestLimitInfo::new_for_test(10, 10);
            model.bonus_grants.clear();

            assert!(
                !model.has_any_ai_remaining(&TeamlessScopeForTest, ctx),
                "expected has_any_ai_remaining to be false when a Grok subscription is connected but BYO is disabled",
            );
        });
    });
}

#[test]
fn test_has_any_ai_remaining_true_with_byo_key_and_no_workspace() {
    App::test((), |mut app| async move {
        let _guard = FeatureFlag::SoloUserByok.override_enabled(true);

        // No workspace — user is not on a team.
        app.add_singleton_model(UserWorkspaces::default_mock);
        let request_usage_model = add_request_usage_model(&mut app);

        ApiKeyManager::handle(&app).update(&mut app, |manager, ctx| {
            manager.set_provider_key(LLMProvider::OpenAI, Some("test-key".to_string()), ctx);
        });

        request_usage_model.update(&mut app, |model, ctx| {
            // No standard requests remaining, no bonus credits.
            model.request_limit_info = RequestLimitInfo::new_for_test(10, 10);
            model.bonus_grants.clear();

            assert!(
                model.has_any_ai_remaining(&TeamlessScopeForTest, ctx),
                "expected has_any_ai_remaining to be true when user has a BYO key but no workspace",
            );
        });
    });
}

#[test]
fn test_byo_api_key_disabled_for_anonymous_firebase_user() {
    App::test((), |mut app| async move {
        let _guard = FeatureFlag::SoloUserByok.override_enabled(true);

        app.add_singleton_model(UserWorkspaces::default_mock);
        let request_usage_model = add_request_usage_model_for_anonymous_users(&mut app);

        ApiKeyManager::handle(&app).update(&mut app, |manager, ctx| {
            manager.set_provider_key(LLMProvider::OpenAI, Some("test-key".to_string()), ctx);
        });

        app.read(|ctx| {
            assert!(
                !UserWorkspaces::as_ref(ctx).is_byo_api_key_enabled(ctx),
                "expected is_byo_api_key_enabled to be false for anonymous Firebase users even with SoloUserByok enabled",
            );
        });

        request_usage_model.update(&mut app, |model, ctx| {
            model.request_limit_info = RequestLimitInfo::new_for_test(10, 10);
            model.bonus_grants.clear();

            assert!(
                !model.has_any_ai_remaining(&TeamlessScopeForTest, ctx),
                "expected has_any_ai_remaining to be false for anonymous Firebase user even with BYO key and SoloUserByok enabled",
            );
        });
    });
}

#[test]
fn test_has_any_ai_remaining_false_with_only_ambient_bonus_credits() {
    App::test((), |mut app| async move {
        app.add_singleton_model(UserWorkspaces::default_mock);
        let request_usage_model = add_request_usage_model(&mut app);

        request_usage_model.update(&mut app, |model, ctx| {
            // No standard requests remaining.
            model.request_limit_info = RequestLimitInfo::new_for_test(10, 10);

            // Only ambient-only bonus credits.
            model.bonus_grants = vec![BonusGrant {
                created_at: Utc::now(),
                cost_cents: 0,
                expiration: Some(Utc::now() + chrono::Duration::days(7)),
                grant_type: BonusGrantType::AmbientOnly,
                reason: "ambient trial credits".to_string(),
                user_facing_message: None,
                request_credits_granted: 1000,
                request_credits_remaining: 1000,
                usage_cents_granted: None,
                usage_cents_remaining: None,
                scope: BonusGrantScope::User,
            }];

            assert!(
                !model.has_any_ai_remaining(&TeamlessScopeForTest, ctx),
                "expected has_any_ai_remaining to be false when only ambient-only bonus credits exist",
            );
        });
    });
}

#[test]
fn test_server_availability_overrides_locally_derived_state() {
    App::test((), |mut app| async move {
        app.add_singleton_model(UserWorkspaces::default_mock);
        let request_usage_model = add_request_usage_model(&mut app);

        request_usage_model.update(&mut app, |model, ctx| {
            // Local state says AI is available.
            model.request_limit_info = RequestLimitInfo::new_for_test(10, 5);
            assert!(model.has_any_ai_remaining(&TeamlessScopeForTest, ctx));

            // The server-authoritative decision wins over local state.
            model.apply_server_availability(
                Ok(AICreditAvailability::unavailable(
                    AICreditDenialReason::OutOfCredits,
                )),
                ctx,
            );
            assert!(!model.has_any_ai_remaining(&TeamlessScopeForTest, ctx));

            // And in the other direction: local state is exhausted, but the
            // server reports a usable fallback source.
            model.request_limit_info = RequestLimitInfo::new_for_test(10, 10);
            model.apply_server_availability(
                Ok(AICreditAvailability::available_with_source(Some(
                    AICreditSource::BonusGrant,
                ))),
                ctx,
            );
            assert!(model.has_any_ai_remaining(&TeamlessScopeForTest, ctx));
        });
    });
}

#[test]
fn test_availability_refresh_failure_keeps_last_known_good() {
    App::test((), |mut app| async move {
        app.add_singleton_model(UserWorkspaces::default_mock);
        let request_usage_model = add_request_usage_model(&mut app);

        request_usage_model.update(&mut app, |model, ctx| {
            // Local state says AI is available, so the pre-server-decision fallback would
            // report `true`.
            model.request_limit_info = RequestLimitInfo::new_for_test(10, 5);

            let denied = AICreditAvailability::unavailable(AICreditDenialReason::Delinquent);
            model.apply_server_availability(Ok(denied), ctx);
            model.apply_server_availability(Err(anyhow::anyhow!("transient failure")), ctx);

            // The last-known-good server decision is retained: the error is
            // recorded but neither flips availability nor re-enables the
            // pre-server-decision fallback.
            assert_eq!(model.server_availability(), Some(denied));
            assert!(!model.has_any_ai_remaining(&TeamlessScopeForTest, ctx));
            assert_eq!(
                model.server_availability.last_error.as_deref(),
                Some("transient failure")
            );
        });
    });
}

#[test]
fn test_availability_refresh_failure_before_first_success_uses_prefetch_fallback() {
    App::test((), |mut app| async move {
        app.add_singleton_model(UserWorkspaces::default_mock);
        let request_usage_model = add_request_usage_model(&mut app);

        request_usage_model.update(&mut app, |model, ctx| {
            model.request_limit_info = RequestLimitInfo::new_for_test(10, 5);
            model.apply_server_availability(Err(anyhow::anyhow!("unsupported operation")), ctx);

            // Without any successful fetch (e.g. server doesn't support the
            // field yet), the pre-server-decision fallback still applies.
            assert_eq!(model.server_availability(), None);
            assert!(model.has_any_ai_remaining(&TeamlessScopeForTest, ctx));
        });
    });
}

#[test]
fn test_reset_server_availability_restores_prefetch_fallback() {
    App::test((), |mut app| async move {
        app.add_singleton_model(UserWorkspaces::default_mock);
        let request_usage_model = add_request_usage_model(&mut app);

        request_usage_model.update(&mut app, |model, ctx| {
            model.request_limit_info = RequestLimitInfo::new_for_test(10, 5);
            model.apply_server_availability(
                Ok(AICreditAvailability::unavailable(
                    AICreditDenialReason::OutOfCredits,
                )),
                ctx,
            );
            assert!(!model.has_any_ai_remaining(&TeamlessScopeForTest, ctx));

            // On logout the server decision is cleared and the pre-server-decision
            // fallback is restored for the next principal.
            model.reset_server_availability(ctx);
            assert_eq!(model.server_availability(), None);
            assert!(model.has_any_ai_remaining(&TeamlessScopeForTest, ctx));
        });
    });
}

#[test]
fn test_out_of_credits_refined_by_local_byo_key() {
    App::test((), |mut app| async move {
        // BYOK is allowed by policy, but no key has been stored locally.
        let (_uid, mut workspace) = create_test_workspace();
        workspace.billing_metadata.tier.byo_api_key_policy =
            Some(ByoApiKeyPolicy { enabled: true });
        add_user_workspaces_with_workspace(&mut app, workspace);
        let request_usage_model = add_request_usage_model(&mut app);

        // OUT_OF_CREDITS means the server found no path it can see; locally
        // stored keys are request-level parameters invisible to it.
        request_usage_model.update(&mut app, |model, ctx| {
            model.request_limit_info = RequestLimitInfo::new_for_test(10, 10);
            model.apply_server_availability(
                Ok(AICreditAvailability::unavailable(
                    AICreditDenialReason::OutOfCredits,
                )),
                ctx,
            );
            assert!(
                !model.has_any_ai_remaining(&TeamlessScopeForTest, ctx),
                "out of credits without a stored key should gate AI",
            );
        });

        // Storing a key supplies the one fact the server cannot know.
        ApiKeyManager::handle(&app).update(&mut app, |manager, ctx| {
            manager.set_provider_key(LLMProvider::OpenAI, Some("test-key".to_string()), ctx);
        });
        request_usage_model.read(&app, |model, ctx| {
            assert!(
                model.has_any_ai_remaining(&TeamlessScopeForTest, ctx),
                "out of credits with a stored key should permit AI",
            );
        });
    });
}

#[test]
fn test_out_of_credits_with_local_byo_key_respects_each_teams_policy() {
    App::test((), |mut app| async move {
        let (_uid, mut workspace) = create_test_workspace();
        workspace.billing_metadata.tier.byo_api_key_policy =
            Some(ByoApiKeyPolicy { enabled: true });
        workspace.billing_metadata.tier.managed_byok_byoe_policy =
            Some(ManagedByokByoePolicy { enabled: true });
        let mut permissive_team = create_test_team(1);
        permissive_team.settings.team_byo = Some(TeamByoSettings {
            first_party_enabled: true,
            allow_user_keys: true,
            ..Default::default()
        });
        let mut restrictive_team = create_test_team(2);
        restrictive_team.settings.team_byo = Some(TeamByoSettings {
            first_party_enabled: true,
            allow_user_keys: false,
            ..Default::default()
        });
        workspace.teams = vec![permissive_team.clone(), restrictive_team.clone()];
        add_user_workspaces_with_workspace(&mut app, workspace);
        let request_usage_model = add_request_usage_model(&mut app);

        ApiKeyManager::handle(&app).update(&mut app, |manager, ctx| {
            manager.set_provider_key(LLMProvider::OpenAI, Some("test-key".to_string()), ctx);
        });
        request_usage_model.update(&mut app, |model, ctx| {
            model.apply_server_availability(
                Ok(AICreditAvailability::unavailable(
                    AICreditDenialReason::OutOfCredits,
                )),
                ctx,
            );
        });

        request_usage_model.read(&app, |model, ctx| {
            let permissive_scope = TeamContextForOperation::new_for_test(permissive_team.uid);
            let restrictive_scope = TeamContextForOperation::new_for_test(restrictive_team.uid);
            assert!(model.has_any_ai_remaining(&permissive_scope, ctx));
            assert!(!model.has_any_ai_remaining(&restrictive_scope, ctx));
        });
    });
}
#[test]
fn test_out_of_credits_refined_by_local_bedrock_credentials() {
    App::test((), |mut app| async move {
        // Bedrock via the local AWS chain: the org enables the host, but the
        // credentials live on this machine.
        let (_uid, mut workspace) = create_test_workspace();
        workspace.settings.llm_settings.enabled = true;
        workspace.settings.llm_settings.host_configs.insert(
            crate::ai::llms::LLMModelHost::AwsBedrock,
            crate::workspaces::workspace::LlmHostSettings {
                enabled: true,
                enablement_setting: crate::workspaces::workspace::HostEnablementSetting::Enforce,
                ..Default::default()
            },
        );
        add_user_workspaces_with_workspace(&mut app, workspace);
        let request_usage_model = add_request_usage_model(&mut app);

        request_usage_model.update(&mut app, |model, ctx| {
            model.request_limit_info = RequestLimitInfo::new_for_test(10, 10);
            model.apply_server_availability(
                Ok(AICreditAvailability::unavailable(
                    AICreditDenialReason::OutOfCredits,
                )),
                ctx,
            );
            assert!(!model.has_any_ai_remaining(&TeamlessScopeForTest, ctx));
        });

        ApiKeyManager::handle(&app).update(&mut app, |manager, ctx| {
            manager.set_aws_credentials_state(
                AwsCredentialsState::Loaded {
                    credentials: AwsCredentials::new(
                        "access".to_string(),
                        "secret".to_string(),
                        None,
                        None,
                    ),
                    loaded_at: SystemTime::now(),
                },
                ctx,
            );
        });
        request_usage_model.read(&app, |model, ctx| {
            assert!(model.has_any_ai_remaining(&TeamlessScopeForTest, ctx));
        });
    });
}

#[test]
fn test_out_of_credits_with_loaded_bedrock_credentials_respects_each_teams_policy() {
    App::test((), |mut app| async move {
        let (_uid, mut workspace) = create_test_workspace();
        let mut enabled_team = create_test_team(1);
        enabled_team.settings.llm_settings.enabled = true;
        enabled_team.settings.llm_settings.host_configs.insert(
            crate::ai::llms::LLMModelHost::AwsBedrock,
            LlmHostSettings {
                enabled: true,
                enablement_setting: HostEnablementSetting::Enforce,
                ..Default::default()
            },
        );
        let disabled_team = create_test_team(2);
        workspace.teams = vec![enabled_team.clone(), disabled_team.clone()];
        add_user_workspaces_with_workspace(&mut app, workspace);
        let request_usage_model = add_request_usage_model(&mut app);

        ApiKeyManager::handle(&app).update(&mut app, |manager, ctx| {
            manager.set_aws_credentials_state(
                AwsCredentialsState::Loaded {
                    credentials: AwsCredentials::new(
                        "access".to_string(),
                        "secret".to_string(),
                        None,
                        None,
                    ),
                    loaded_at: SystemTime::now(),
                },
                ctx,
            );
        });
        request_usage_model.update(&mut app, |model, ctx| {
            model.apply_server_availability(
                Ok(AICreditAvailability::unavailable(
                    AICreditDenialReason::OutOfCredits,
                )),
                ctx,
            );
        });

        request_usage_model.read(&app, |model, ctx| {
            let enabled_scope = TeamContextForOperation::new_for_test(enabled_team.uid);
            let disabled_scope = TeamContextForOperation::new_for_test(disabled_team.uid);
            assert!(model.has_any_ai_remaining(&enabled_scope, ctx));
            assert!(!model.has_any_ai_remaining(&disabled_scope, ctx));
        });
    });
}
#[test]
fn test_server_managed_availability_trusted_without_local_keys() {
    App::test((), |mut app| async move {
        // `available` with no credit source now means a server-managed BYO
        // path (team keys/endpoints or enterprise custom LLM) is configured;
        // the server knows this for a fact, so no local key is required.
        app.add_singleton_model(UserWorkspaces::default_mock);
        let request_usage_model = add_request_usage_model(&mut app);

        request_usage_model.update(&mut app, |model, ctx| {
            model.request_limit_info = RequestLimitInfo::new_for_test(10, 10);
            model.apply_server_availability(
                Ok(AICreditAvailability::available_with_source(None)),
                ctx,
            );
            assert!(model.has_any_ai_remaining(&TeamlessScopeForTest, ctx));
        });
    });
}

#[test]
fn test_server_unavailable_overrides_local_byo_key() {
    App::test((), |mut app| async move {
        // A locally stored key never overrides a hard server denial — the
        // local refinement applies only to OUT_OF_CREDITS.
        let (_uid, mut workspace) = create_test_workspace();
        workspace.billing_metadata.tier.byo_api_key_policy =
            Some(ByoApiKeyPolicy { enabled: true });
        add_user_workspaces_with_workspace(&mut app, workspace);
        let request_usage_model = add_request_usage_model(&mut app);

        ApiKeyManager::handle(&app).update(&mut app, |manager, ctx| {
            manager.set_provider_key(LLMProvider::OpenAI, Some("test-key".to_string()), ctx);
        });

        request_usage_model.update(&mut app, |model, ctx| {
            model.apply_server_availability(
                Ok(AICreditAvailability::unavailable(
                    AICreditDenialReason::Delinquent,
                )),
                ctx,
            );
            assert!(!model.has_any_ai_remaining(&TeamlessScopeForTest, ctx));
        });
    });
}

#[test]
fn test_out_of_credits_refined_by_current_format_custom_endpoint() {
    App::test((), |mut app| async move {
        // The secret is stored only via `persist_custom_endpoint_keys`, so
        // `keys.custom_endpoints` stays empty while requests already send the resolved endpoint.
        let (_uid, mut workspace) = create_test_workspace();
        workspace.billing_metadata.tier.byo_endpoint_policy =
            Some(ByoEndpointPolicy { enabled: true });
        add_user_workspaces_with_workspace(&mut app, workspace);
        let request_usage_model = add_request_usage_model(&mut app);
        install_current_format_custom_endpoint(&mut app, Some("endpoint-secret"));

        request_usage_model.update(&mut app, |model, ctx| {
            model.apply_server_availability(
                Ok(AICreditAvailability::unavailable(
                    AICreditDenialReason::OutOfCredits,
                )),
                ctx,
            );
            let manager = ApiKeyManager::as_ref(ctx);
            assert!(
                manager.keys().custom_endpoints.is_empty(),
                "current-format secrets must not land on the legacy endpoint vector",
            );
            assert_eq!(manager.custom_endpoints()[0].api_key, "endpoint-secret");
            assert!(
                model.has_any_ai_remaining(&TeamlessScopeForTest, ctx),
                "resolved custom endpoint secrets should refine out-of-credits",
            );
        });
    });
}

#[test]
fn test_availability_refresh_coalesces_concurrent_fetches() {
    App::test((), |mut app| async move {
        app.add_singleton_model(|_| AuthStateProvider::new_for_test());

        let mut ai_client = MockAIClient::new();
        // Exactly one fetch may go out even though two triggers fire while the
        // first request is still in flight.
        ai_client
            .expect_get_ai_credit_availability()
            .times(1)
            .returning(|| {
                Ok(AICreditAvailability::available_with_source(Some(
                    AICreditSource::BaseLimit,
                )))
            });
        let request_usage_model =
            add_request_usage_model_with_client(&mut app, Arc::new(ai_client));

        request_usage_model.update(&mut app, |model, ctx| {
            model.request_availability_refresh(ctx);
            model.request_availability_refresh(ctx);
            assert!(model.server_availability.refresh_in_flight);
        });

        // Let the spawned fetch complete.
        warpui::r#async::Timer::after(std::time::Duration::from_millis(100)).await;

        request_usage_model.read(&app, |model, _| {
            assert!(!model.server_availability.refresh_in_flight);
            assert_eq!(
                model.server_availability(),
                Some(AICreditAvailability::available_with_source(Some(
                    AICreditSource::BaseLimit,
                )))
            );
        });
    });
}

#[test]
fn test_availability_refresh_skipped_when_logged_out() {
    App::test((), |mut app| async move {
        app.add_singleton_model(|_| AuthStateProvider::new_logged_out_for_test());

        // No expectations: any fetch would panic the test.
        let ai_client = MockAIClient::new();
        let request_usage_model =
            add_request_usage_model_with_client(&mut app, Arc::new(ai_client));

        request_usage_model.update(&mut app, |model, ctx| {
            model.request_availability_refresh(ctx);
            assert!(!model.server_availability.refresh_in_flight);
        });

        request_usage_model.read(&app, |model, _| {
            assert_eq!(model.server_availability(), None);
        });
    });
}

fn workspace_uid(workspace: i64) -> WorkspaceUid {
    WorkspaceUid::from(ServerId::from(workspace))
}

fn allowances() -> Vec<WorkspaceIncludedUsage> {
    let mut second = pool();
    second.included_usage_credits = 2000.0;
    vec![
        WorkspaceIncludedUsage {
            workspace_uid: workspace_uid(1),
            info: pool(),
        },
        WorkspaceIncludedUsage {
            workspace_uid: workspace_uid(2),
            info: second,
        },
    ]
}

fn pool() -> WorkspaceIncludedUsageInfo {
    WorkspaceIncludedUsageInfo {
        included_usage_credits: 1234.75,
        usage_credits_used_since_last_refresh: 250.125,
        included_usage_cents: 10_000.0,
        usage_cents_used_since_last_refresh: 1250.25,
        next_refresh_time: (Utc.with_ymd_and_hms(2026, 11, 6, 0, 0, 0).unwrap()
            + Duration::days(1))
        .into(),
    }
}

#[test]
fn included_usage_refreshes_with_grants_and_selects_cached_workspaces() {
    App::test((), |mut app| async move {
        app.update(crate::settings::init_and_register_user_preferences);
        app.add_singleton_model(crate::settings::PrivacySettings::mock);
        app.add_singleton_model(crate::settings::AISettings::new_with_defaults);
        app.add_singleton_model(|_| AuthStateProvider::new_for_test());
        app.add_singleton_model(|ctx| {
            let workspaces = [1, 2, 3]
                .into_iter()
                .map(|id| {
                    let mut workspace = Workspace::from_local_cache(
                        workspace_uid(id),
                        format!("Scale {id}"),
                        None,
                        None,
                    );
                    workspace.billing_metadata.customer_type = if id == 2 {
                        CustomerType::Business
                    } else {
                        CustomerType::Scale
                    };
                    workspace
                })
                .collect();
            UserWorkspaces::mock(
                Arc::new(MockTeamClient::new()),
                Arc::new(MockWorkspaceClient::new()),
                workspaces,
                ctx,
            )
        });
        let mut client = MockAIClient::new();
        let mut sequence = mockall::Sequence::new();
        client
            .expect_get_request_limit_info()
            .times(1)
            .in_sequence(&mut sequence)
            .returning(|| {
                Ok(RequestUsageInfo {
                    request_limit_info: RequestLimitInfo::default(),
                    bonus_grants: vec![],
                    workspace_allowances: allowances(),
                })
            });
        client
            .expect_get_request_limit_info()
            .times(1)
            .in_sequence(&mut sequence)
            .returning(|| Err(anyhow::anyhow!("Refresh failed")));
        client
            .expect_get_request_limit_info()
            .times(1)
            .in_sequence(&mut sequence)
            .returning(|| {
                Ok(RequestUsageInfo {
                    request_limit_info: RequestLimitInfo::default(),
                    bonus_grants: vec![],
                    workspace_allowances: Vec::new(),
                })
            });
        let model =
            app.add_singleton_model(|ctx| AIRequestUsageModel::new_for_test(Arc::new(client), ctx));
        assert!(
            model
                .update(&mut app, |model, ctx| model.refresh_request_usage(ctx))
                .await
                .unwrap()
                .is_some()
        );
        for (id, expected) in [(2, Some(2000.0)), (1, Some(1234.75)), (3, None)] {
            UserWorkspaces::handle(&app).update(&mut app, |workspaces, ctx| {
                workspaces.set_current_workspace_uid(workspace_uid(id), ctx);
            });
            model.read(&app, |model, ctx| {
                match (model.workspace_included_usage(ctx), expected) {
                    (Some(info), Some(expected)) => {
                        assert_eq!(info.included_usage_credits, expected);
                    }
                    (None, None) => {}
                    _ => panic!("Workspace selection should read the cached allowance"),
                }
            });
        }
        assert!(
            model
                .update(&mut app, |model, ctx| model.refresh_request_usage(ctx))
                .await
                .unwrap()
                .is_none()
        );
        model.read(&app, |model, _| {
            assert_eq!(model.workspace_allowances.len(), 2)
        });
        assert!(
            model
                .update(&mut app, |model, ctx| model.refresh_request_usage(ctx))
                .await
                .unwrap()
                .is_some()
        );
        model.read(&app, |model, _| {
            assert!(model.workspace_allowances.is_empty())
        });
    });
}
