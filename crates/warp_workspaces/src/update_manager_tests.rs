use ai::credit_availability::{AICreditAvailability, AICreditDenialReason};
use ai::llm_id::LLMId;
use ai::llms::{AvailableLLMs, LLMInfo, ModelsByFeature};
use warpui::{AddSingletonModel, App};

use super::*;
use crate::client::{MockTeamClient, MockWorkspaceClient, WorkspaceClient};
use crate::host::WorkspacesHostProvider;
use crate::host::test_host::TestWorkspacesHost;
use crate::team::Team;
use crate::user_profiles::UserProfiles;
use crate::user_workspaces::UserWorkspacesEvent;
use crate::workspace::{ChargeUnit, PurchaseAddOnCreditsPolicy, UserTier, Workspace, WorkspaceUid};

fn initialize_app(
    team_client: Arc<dyn TeamClient>,
    workspace_client: Arc<dyn WorkspaceClient>,
    workspaces: Vec<Workspace>,
    app: &mut App,
) -> Arc<TestWorkspacesHost> {
    let host = Arc::new(TestWorkspacesHost::default());
    let host_for_provider = host.clone();
    app.add_singleton_model(move |_| WorkspacesHostProvider::new(host_for_provider));
    app.add_singleton_model(TeamTesterStatus::new);
    app.add_singleton_model(|ctx| {
        UserWorkspaces::mock(
            team_client.clone(),
            workspace_client.clone(),
            workspaces,
            ctx,
        )
    });
    app.add_singleton_model(|_| UserProfiles::new(vec![]));
    app.add_singleton_model(|_| AuthStateProvider::new_for_test());
    host
}

#[test]
fn out_of_band_metadata_refresh_applies_metadata_without_waiting_for_the_receiver() {
    App::test((), |mut app| async move {
        let mut attempts = 0;
        let mut team_client = MockTeamClient::new();
        team_client
            .expect_workspaces_metadata()
            .times(2)
            .returning(move || {
                attempts += 1;
                if attempts == 1 {
                    return Err(anyhow::anyhow!("workspace metadata unavailable"));
                }
                Ok(WorkspacesMetadataWithPricing {
                    metadata: WorkspacesMetadataResponse {
                        workspaces: vec![],
                        joinable_teams: vec![],
                        experiments: None,
                        ai_credit_availability: None,
                        user_tier: UserTier {
                            charge_unit: ChargeUnit::Cents,
                            ..Default::default()
                        },
                    },
                    pricing_info: None,
                })
            });
        let team_client = Arc::new(team_client);
        initialize_app(
            team_client.clone(),
            Arc::new(MockWorkspaceClient::new()),
            vec![],
            &mut app,
        );
        let manager = app.add_singleton_model(|ctx| TeamUpdateManager::new(team_client, ctx));
        let (sender, applied) = oneshot::channel();
        app.update(|ctx| {
            let mut sender = Some(sender);
            ctx.subscribe_to_model(&UserWorkspaces::handle(ctx), move |_, event, _| {
                if matches!(event, UserWorkspacesEvent::TeamsChanged)
                    && let Some(sender) = sender.take()
                {
                    let _ = sender.send(());
                }
            });
        });

        manager.update(&mut app, |manager, ctx| {
            drop(manager.refresh_workspace_metadata(ctx));
        });
        applied.await.unwrap();

        app.read(|ctx| {
            assert_eq!(UserWorkspaces::as_ref(ctx).charge_unit(), ChargeUnit::Cents);
        });
    });
}

#[test]
fn test_leaving_team_removes_objects() {
    App::test((), |mut app| async move {
        let workspace_uid: WorkspaceUid = WorkspaceUid::from(ServerId::from(987));
        let team_uid: ServerId = ServerId::from(123);

        let mut team_client = MockTeamClient::new();
        team_client.expect_workspaces_metadata().returning(|| {
            Ok(WorkspacesMetadataWithPricing {
                metadata: WorkspacesMetadataResponse {
                    workspaces: vec![],
                    joinable_teams: vec![],
                    experiments: None,
                    ai_credit_availability: None,
                    user_tier: Default::default(),
                },
                pricing_info: None,
            })
        });

        let workspace_client = MockWorkspaceClient::new();
        let team_client = Arc::new(team_client);
        let workspace_client = Arc::new(workspace_client);
        let host = initialize_app(
            team_client.clone(),
            workspace_client.clone(),
            vec![Workspace::from_local_cache(
                workspace_uid,
                "Test Workspace".to_owned(),
                Some(vec![Team::from_local_cache(
                    team_uid,
                    "Test Team".to_owned(),
                    None,
                    None,
                    None,
                    None,
                )]),
                None,
            )],
            &mut app,
        );

        let team_update_manager =
            app.add_singleton_model(|ctx| TeamUpdateManager::new(team_client, ctx));

        // Simulate leaving the team.
        team_update_manager.update(&mut app, |team_manager, ctx| {
            team_manager.on_team_left(
                team_uid,
                Ok(WorkspacesMetadataWithPricing {
                    metadata: WorkspacesMetadataResponse {
                        workspaces: vec![],
                        joinable_teams: vec![],
                        experiments: None,
                        ai_credit_availability: None,
                        user_tier: Default::default(),
                    },
                    pricing_info: None,
                }),
                ctx,
            );
        });

        app.read(|ctx| {
            assert!(!UserWorkspaces::as_ref(ctx).has_teams());
        });
        assert_eq!(*host.left_teams.lock().unwrap(), vec![team_uid]);
    });
}

#[test]
fn test_workspace_metadata_piggyback_feeds_ai_credit_availability() {
    App::test((), |mut app| async move {
        let team_client = Arc::new(MockTeamClient::new());
        let host = initialize_app(
            team_client.clone(),
            Arc::new(MockWorkspaceClient::new()),
            vec![],
            &mut app,
        );
        let team_update_manager =
            app.add_singleton_model(|ctx| TeamUpdateManager::new(team_client, ctx));

        let availability = AICreditAvailability::unavailable(AICreditDenialReason::OutOfCredits);
        team_update_manager.update(&mut app, |manager, ctx| {
            manager.on_workspaces_updated(
                Ok(WorkspacesMetadataResponse {
                    workspaces: vec![],
                    joinable_teams: vec![],
                    experiments: None,
                    ai_credit_availability: Some(availability),
                    user_tier: Default::default(),
                }),
                ctx,
            );
        });

        assert_eq!(
            *host.last_credit_availability.lock().unwrap(),
            Some(availability)
        );
    });
}

#[test]
fn test_poll_path_apply_refreshes_user_tier() {
    App::test((), |mut app| async move {
        let team_client = Arc::new(MockTeamClient::new());
        let workspace_client = Arc::new(MockWorkspaceClient::new());
        initialize_app(team_client.clone(), workspace_client, vec![], &mut app);

        let team_update_manager =
            app.add_singleton_model(|ctx| TeamUpdateManager::new(team_client, ctx));

        // The periodic poll applies metadata through TeamUpdateManager's
        // own on_workspaces_updated; it must refresh the stored user-level
        // tier.
        let response_with_tier = WorkspacesMetadataResponse {
            workspaces: vec![],
            joinable_teams: vec![],
            experiments: None,
            ai_credit_availability: None,
            user_tier: UserTier {
                purchase_policy: Some(PurchaseAddOnCreditsPolicy {
                    enabled: false,
                    premium_enabled: true,
                    price_premium_bps: 1000,
                }),
                charge_unit: ChargeUnit::Cents,
            },
        };
        team_update_manager.update(&mut app, |manager, ctx| {
            manager.on_workspaces_updated(Ok(response_with_tier), ctx);
        });
        app.read(|ctx| {
            let user_workspaces = UserWorkspaces::as_ref(ctx);
            assert!(
                user_workspaces
                    .purchase_policy()
                    .is_some_and(|policy| policy.allows_purchases()),
                "a poll-path apply should store the user-level policy"
            );
            assert_eq!(
                user_workspaces.charge_unit(),
                ChargeUnit::Cents,
                "a poll-path apply should store the user-level charge unit"
            );
        });

        // A later poll without the tier terms must clear the stored fallback
        // so it can't go stale.
        let response_without_tier = WorkspacesMetadataResponse {
            workspaces: vec![],
            joinable_teams: vec![],
            experiments: None,
            ai_credit_availability: None,
            user_tier: Default::default(),
        };
        team_update_manager.update(&mut app, |manager, ctx| {
            manager.on_workspaces_updated(Ok(response_without_tier), ctx);
        });
        app.read(|ctx| {
            let user_workspaces = UserWorkspaces::as_ref(ctx);
            assert!(
                user_workspaces.purchase_policy().is_none(),
                "a poll-path apply without the policy should clear the stored fallback"
            );
            assert_eq!(
                user_workspaces.charge_unit(),
                ChargeUnit::Credits,
                "a poll-path apply without the tier should fall back to credits"
            );
        });
    });
}

fn models_by_feature_with_model(model_id: &str) -> ModelsByFeature {
    let available =
        AvailableLLMs::new(model_id.into(), vec![LLMInfo::new_for_test(model_id)], None)
            .expect("choices are non-empty");
    ModelsByFeature {
        agent_mode: available.clone(),
        coding: available.clone(),
        cli_agent: Some(available.clone()),
        computer_use: Some(available),
    }
}

#[test]
fn on_workspaces_updated_keeps_teams_distinct_and_prunes_a_team_the_response_omits() {
    App::test((), |mut app| async move {
        let team_client = Arc::new(MockTeamClient::new());
        initialize_app(
            team_client.clone(),
            Arc::new(MockWorkspaceClient::new()),
            vec![],
            &mut app,
        );
        let team_update_manager =
            app.add_singleton_model(|ctx| TeamUpdateManager::new(team_client, ctx));

        let workspace_uid = WorkspaceUid::from(ServerId::from(999));
        let team_a = ServerId::from(1);
        let team_b = ServerId::from(2);
        let model_a = LLMId::from("team-a-only");
        let model_b = LLMId::from("team-b-only");

        let workspace_with_teams = |teams: Vec<Team>| {
            Workspace::from_local_cache(
                workspace_uid,
                "Test Workspace".to_owned(),
                Some(teams),
                None,
            )
        };
        let team_with_model = |uid: ServerId, model_id: &str| {
            Team::from_local_cache(
                uid,
                format!("Team {uid}"),
                None,
                None,
                None,
                Some(models_by_feature_with_model(model_id)),
            )
        };

        team_update_manager.update(&mut app, |manager, ctx| {
            manager.on_workspaces_updated(
                Ok(WorkspacesMetadataResponse {
                    workspaces: vec![workspace_with_teams(vec![
                        team_with_model(team_a, model_a.as_str()),
                        team_with_model(team_b, model_b.as_str()),
                    ])],
                    joinable_teams: vec![],
                    experiments: None,
                    ai_credit_availability: None,
                    user_tier: Default::default(),
                }),
                ctx,
            );
        });

        app.read(|ctx| {
            let workspaces = UserWorkspaces::as_ref(ctx);
            assert!(
                workspaces
                    .team_from_uid(team_a)
                    .is_some_and(|team| team.feature_model_choice.info_for_id(&model_a).is_some()),
                "team A's own model should be visible in its own bucket"
            );
            assert!(
                workspaces
                    .team_from_uid(team_b)
                    .is_some_and(|team| team.feature_model_choice.info_for_id(&model_b).is_some()),
                "team B's own model should be visible in its own bucket"
            );
            assert!(
                workspaces
                    .team_from_uid(team_a)
                    .is_some_and(|team| team.feature_model_choice.info_for_id(&model_b).is_none()),
                "team A's bucket must not contain team B's model"
            );
            assert!(
                workspaces
                    .team_from_uid(team_b)
                    .is_some_and(|team| team.feature_model_choice.info_for_id(&model_a).is_none()),
                "team B's bucket must not contain team A's model"
            );
        });

        team_update_manager.update(&mut app, |manager, ctx| {
            manager.on_workspaces_updated(
                Ok(WorkspacesMetadataResponse {
                    workspaces: vec![workspace_with_teams(vec![team_with_model(
                        team_b,
                        model_b.as_str(),
                    )])],
                    joinable_teams: vec![],
                    experiments: None,
                    ai_credit_availability: None,
                    user_tier: Default::default(),
                }),
                ctx,
            );
        });

        app.read(|ctx| {
            let workspaces = UserWorkspaces::as_ref(ctx);
            assert!(
                workspaces.team_from_uid(team_a).is_none(),
                "team A's catalog bucket should have been evicted once the response stopped \
                 naming it, not left stale"
            );
            assert!(
                workspaces
                    .team_from_uid(team_b)
                    .is_some_and(|team| team.feature_model_choice.info_for_id(&model_b).is_some()),
                "team B's catalog should remain"
            );
        });

        team_update_manager.update(&mut app, |manager, ctx| {
            manager.on_workspaces_updated(
                Ok(WorkspacesMetadataResponse {
                    workspaces: vec![workspace_with_teams(vec![])],
                    joinable_teams: vec![],
                    experiments: None,
                    ai_credit_availability: None,
                    user_tier: Default::default(),
                }),
                ctx,
            );
        });

        app.read(|ctx| {
            let workspaces = UserWorkspaces::as_ref(ctx);
            assert!(
                workspaces.team_from_uid(team_b).is_none(),
                "an authoritative empty catalog must prune every remaining bucket, not be \
                 skipped as a no-op"
            );
        });
    });
}
