use std::collections::HashMap;
use std::sync::Arc;

use clap::Parser;
use warp_cli::agent::{AgentCommand, Harness, RunAgentArgs};
use warp_cli::environment::EnvironmentCreateArgs;
use warp_cli::{Args, CliCommand, Command};
use warpui::App;

use super::{
    EnvironmentChoice, classify_agent_mode_base_model_id, parse_ambient_task_id,
    validate_agent_mode_base_model_id, validate_agent_mode_base_model_id_for_scope,
    validate_execution_model_id,
};
use crate::LaunchMode;
use crate::ai::cloud_environments::{
    AmbientAgentEnvironment, CloudAmbientAgentEnvironment, CloudAmbientAgentEnvironmentModel,
    environment_matches_scope,
};
use crate::ai::execution_profiles::profiles::AIExecutionProfilesModel;
use crate::ai::llms::{
    AvailableLLMs, LLMContextWindow, LLMId, LLMInfo, LLMPreferences, LLMProvider, LLMUsageMetadata,
    ModelsByFeature,
};
use crate::ai::mcp::TemplatableMCPServerManager;
use crate::auth::AuthStateProvider;
use crate::auth::auth_manager::AuthManager;
use crate::cloud_object::model::persistence::CloudModel;
use crate::cloud_object::{CloudObjectMetadata, CloudObjectPermissions, Owner};
use crate::network::NetworkStatus;
use crate::server::cloud_objects::update_manager::UpdateManager;
use crate::server::ids::{ServerId, SyncId};
use crate::server::server_api::ServerApiProvider;
use crate::server::server_api::team::MockTeamClient;
use crate::server::server_api::workspace::MockWorkspaceClient;
use crate::server::sync_queue::SyncQueue;
use crate::test_util::settings::initialize_settings_for_tests;
use crate::workspaces::team::{Team, TeamVisibility};
use crate::workspaces::team_tester::TeamTesterStatus;
use crate::workspaces::user_workspaces::{
    HeadlessTeamScope, TeamContextForOperation, TeamlessScopeForTest, UserWorkspaces,
};
use crate::workspaces::workspace::{Workspace, WorkspaceUid};
fn environment_with_owner(
    sync_id: SyncId,
    name: &str,
    owner: Owner,
) -> CloudAmbientAgentEnvironment {
    let environment = AmbientAgentEnvironment::new(
        name.to_string(),
        None,
        Vec::new(),
        "ubuntu:latest".to_string(),
        Vec::new(),
    );
    let mut permissions = CloudObjectPermissions::mock_personal();
    permissions.owner = owner;
    CloudAmbientAgentEnvironment::new(
        sync_id,
        CloudAmbientAgentEnvironmentModel::new(environment),
        CloudObjectMetadata::mock(),
        permissions,
    )
}

#[test]
fn environment_matching_respects_user_owned_policy() {
    let selected_team_uid = ServerId::from(123);
    let other_team_uid = ServerId::from(456);
    let selected_scope = TeamContextForOperation::new_for_test(selected_team_uid);
    let personal_environment = environment_with_owner(
        SyncId::ServerId(ServerId::from(1)),
        "Personal",
        Owner::mock_current_user(),
    );
    let selected_team_environment = environment_with_owner(
        SyncId::ServerId(ServerId::from(2)),
        "Selected team",
        Owner::Team {
            team_uid: selected_team_uid,
        },
    );
    let other_team_environment = environment_with_owner(
        SyncId::ServerId(ServerId::from(3)),
        "Other team",
        Owner::Team {
            team_uid: other_team_uid,
        },
    );

    assert!(environment_matches_scope(
        &personal_environment,
        &selected_scope,
        true
    ));
    assert!(environment_matches_scope(
        &selected_team_environment,
        &selected_scope,
        true
    ));
    assert!(!environment_matches_scope(
        &other_team_environment,
        &selected_scope,
        true
    ));

    assert!(environment_matches_scope(
        &personal_environment,
        &TeamlessScopeForTest,
        false
    ));
    assert!(!environment_matches_scope(
        &selected_team_environment,
        &TeamlessScopeForTest,
        false
    ));
    assert!(!environment_matches_scope(
        &personal_environment,
        &selected_scope,
        false
    ));
    assert!(environment_matches_scope(
        &selected_team_environment,
        &selected_scope,
        false
    ));
    assert!(!environment_matches_scope(
        &other_team_environment,
        &selected_scope,
        false
    ));
}
#[test]
fn explicit_environment_id_remains_resource_authoritative() {
    App::test((), |mut app| async move {
        let cloud_model = app.add_singleton_model(CloudModel::mock);
        let server_id = ServerId::from(123);
        let sync_id = SyncId::ServerId(server_id);
        let team_environment = environment_with_owner(
            sync_id,
            "Other team",
            Owner::Team {
                team_uid: ServerId::from(456),
            },
        );
        cloud_model.update(&mut app, |model, ctx| {
            model.create_object(sync_id, team_environment, ctx);
        });

        let choice = app.update(|ctx| {
            EnvironmentChoice::resolve_for_create(
                EnvironmentCreateArgs {
                    environment: Some(server_id.to_string()),
                    no_environment: false,
                },
                &TeamlessScopeForTest,
                ctx,
            )
        });

        assert_eq!(
            choice.unwrap(),
            EnvironmentChoice::Environment {
                id: server_id.to_string(),
                name: "Other team".to_string(),
            }
        );
    });
}

#[test]
fn parse_ambient_task_id_accepts_valid_ids() {
    let task_id =
        parse_ambient_task_id("550e8400-e29b-41d4-a716-446655440000", "Invalid run ID").unwrap();

    assert_eq!(task_id.to_string(), "550e8400-e29b-41d4-a716-446655440000");
}

#[test]
fn parse_ambient_task_id_preserves_error_prefix() {
    let err = parse_ambient_task_id("not-a-run-id", "Invalid run ID").unwrap_err();

    assert!(err.to_string().contains("Invalid run ID 'not-a-run-id'"));
}

#[test]
fn classify_returns_server_unavailable_error_when_list_unavailable() {
    // Simulates an unhealthy server: the authed model-list fetch failed, so the
    // list is unavailable. The cached/default list is still non-empty (e.g.
    // "auto"), which is exactly the case that previously produced the
    // misleading "Unknown model id" error for any id not in the list.
    let valid_ids = vec![LLMId::from("auto")];
    let err = classify_agent_mode_base_model_id("claude-sonnet-4-5", &valid_ids, true)
        .expect_err("unavailable list should error");
    let msg = format!("{err:#}");
    assert!(
        !msg.contains("Unknown model id"),
        "should not blame the model id when the list is unavailable: {msg}"
    );
    assert!(
        msg.contains("Could not retrieve"),
        "should surface a model-list retrieval failure error: {msg}"
    );
}

#[test]
fn classify_returns_unknown_id_error_when_list_available_and_id_genuinely_invalid() {
    // A non-empty, available list that does not contain the id still produces
    // the existing "Unknown model id" error (with suggestions).
    let valid_ids = vec![LLMId::from("auto"), LLMId::from("gpt-x")];
    let err = classify_agent_mode_base_model_id("claude-sonnet-4-5", &valid_ids, false)
        .expect_err("genuinely invalid id should error");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("Unknown model id"),
        "should preserve the existing 'Unknown model id' error: {msg}"
    );
    assert!(
        msg.contains("auto") && msg.contains("gpt-x"),
        "should list the available model suggestions: {msg}"
    );
}

#[test]
fn classify_accepts_id_in_choices_even_when_list_unavailable() {
    // A custom-endpoint (local) id that is among the choices should still
    // validate even when the server list is unavailable, because custom
    // endpoints are independent of server health (the validator chains custom
    // choices alongside the server list).
    let valid_ids = vec![LLMId::from("custom-config-key")];
    let id = classify_agent_mode_base_model_id("custom-config-key", &valid_ids, true)
        .expect("an id present in the choices should validate");
    assert_eq!(id.as_str(), "custom-config-key");
}

// -- agent_mode_models_unavailable flag lifecycle (set on failed fetch,
// cleared via the shared on_server_update path) --

fn server_llm(id: &str) -> LLMInfo {
    LLMInfo {
        display_name: id.to_string(),
        base_model_name: id.to_string(),
        id: id.into(),
        reasoning_level: None,
        usage_metadata: LLMUsageMetadata {
            request_multiplier: 1,
            credit_multiplier: None,
        },
        description: None,
        disable_reason: None,
        vision_supported: false,
        spec: None,
        provider: LLMProvider::Unknown,
        host_configs: HashMap::new(),
        discount_percentage: None,
        context_window: LLMContextWindow::default(),
    }
}

fn available(default_id: &str, choices: Vec<LLMInfo>) -> AvailableLLMs {
    AvailableLLMs::new(default_id.into(), choices, None).expect("choices are non-empty")
}

fn models_with_agent_model(id: &str) -> ModelsByFeature {
    ModelsByFeature {
        agent_mode: available(id, vec![server_llm(id)]),
        coding: available("coding", vec![server_llm("coding")]),
        cli_agent: None,
        computer_use: None,
    }
}

fn team_with_agent_model(uid: ServerId, agent_model_id: &str) -> Team {
    Team {
        uid,
        name: format!("Team {uid}"),
        color: None,
        invite_link: None,
        members: vec![],
        pending_email_invites: vec![],
        invite_link_domain_restrictions: vec![],
        billing_metadata: Default::default(),
        stripe_customer_id: None,
        settings: Default::default(),
        feature_model_choice: models_with_agent_model(agent_model_id),
        is_eligible_for_discovery: false,
        has_billing_history: false,
        visibility: TeamVisibility::Open,
    }
}

/// Registers the singletons model validation depends on, with one workspace whose personal agent
/// model is `personal-model` and whose teams are `teams`, in order.
fn add_model_validation_models(app: &mut App, teams: Vec<Team>) {
    initialize_settings_for_tests(app);
    app.add_singleton_model(|_| ServerApiProvider::new_for_test());
    app.add_singleton_model(|_| AuthStateProvider::new_for_test());
    app.add_singleton_model(AuthManager::new_for_test);
    app.add_singleton_model(|_| NetworkStatus::new());

    let mut workspace = Workspace::from_local_cache(
        WorkspaceUid::from(ServerId::from(1)),
        "Workspace".to_string(),
        None,
        None,
    );
    workspace.feature_model_choice = models_with_agent_model("personal-model");
    workspace.teams = teams;
    app.add_singleton_model(|ctx| {
        UserWorkspaces::mock(
            Arc::new(MockTeamClient::new()),
            Arc::new(MockWorkspaceClient::new()),
            vec![workspace],
            ctx,
        )
    });
    app.add_singleton_model(CloudModel::mock);
    app.add_singleton_model(TeamTesterStatus::mock);
    app.add_singleton_model(SyncQueue::mock);
    app.add_singleton_model(UpdateManager::mock);
    app.add_singleton_model(|_| TemplatableMCPServerManager::default());
    app.add_singleton_model(|ctx| {
        AIExecutionProfilesModel::new(&LaunchMode::new_for_unit_test(), ctx)
    });
    app.add_singleton_model(LLMPreferences::new);
}

fn local_run_args() -> RunAgentArgs {
    let parsed = Args::try_parse_from(["oz", "agent", "run", "--prompt", "test"]).unwrap();
    let Some(Command::CommandLine(command)) = parsed.command() else {
        panic!("expected CLI command");
    };
    let CliCommand::Agent(AgentCommand::Run(args)) = command.as_ref() else {
        panic!("expected agent run");
    };
    args.clone()
}

#[test]
fn local_run_resolves_retired_model_from_cli() {
    App::test((), |mut app| async move {
        let team_uid = ServerId::from(7);
        add_model_validation_models(
            &mut app,
            vec![team_with_agent_model(team_uid, "claude-5-5-sonnet-high")],
        );
        let mut args = local_run_args();
        args.model.model = Some("claude-4-5-sonnet".into());

        let (config, task) = app.update(|ctx| {
            super::super::build_merged_config_and_task(
                &args,
                &None,
                &args.prompt_arg.to_prompt(),
                Some(&HeadlessTeamScope::Team(team_uid)),
                ctx,
            )
            .unwrap()
        });

        assert_eq!(task.model.unwrap().as_str(), "claude-5-5-sonnet-high");
        assert_eq!(config.model_id.as_deref(), Some("claude-5-5-sonnet-high"));
        assert_eq!(args.model.model.as_deref(), Some("claude-4-5-sonnet"));
    });
}

#[test]
fn local_run_resolves_retired_thinking_model_without_rewriting_config_file() {
    App::test((), |mut app| async move {
        let team_uid = ServerId::from(7);
        add_model_validation_models(
            &mut app,
            vec![team_with_agent_model(team_uid, "claude-5-5-sonnet-max")],
        );
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("agent.json");
        let contents = r#"{"model_id":"claude-4-5-sonnet-thinking"}"#;
        std::fs::write(&path, contents).unwrap();
        let mut args = local_run_args();
        args.config_file.file = Some(path.clone());

        let (config, task) = app.update(|ctx| {
            super::super::build_merged_config_and_task(
                &args,
                &None,
                &args.prompt_arg.to_prompt(),
                Some(&HeadlessTeamScope::Team(team_uid)),
                ctx,
            )
            .unwrap()
        });

        assert_eq!(task.model.unwrap().as_str(), "claude-5-5-sonnet-max");
        assert_eq!(config.model_id.as_deref(), Some("claude-5-5-sonnet-max"));
        assert_eq!(std::fs::read_to_string(path).unwrap(), contents);
    });
}

#[test]
fn local_run_rejects_retired_model_when_replacement_is_not_in_selected_team() {
    App::test((), |mut app| async move {
        let team_uid = ServerId::from(7);
        add_model_validation_models(
            &mut app,
            vec![
                team_with_agent_model(team_uid, "team-model"),
                team_with_agent_model(ServerId::from(8), "claude-5-5-sonnet-high"),
            ],
        );
        let mut args = local_run_args();
        args.model.model = Some("claude-4-5-sonnet".into());

        let result = app.update(|ctx| {
            super::super::build_merged_config_and_task(
                &args,
                &None,
                &args.prompt_arg.to_prompt(),
                Some(&HeadlessTeamScope::Team(team_uid)),
                ctx,
            )
        });

        assert!(result.is_err());
    });
}

#[test]
fn local_run_preserves_third_party_harness_model() {
    App::test((), |mut app| async move {
        add_model_validation_models(&mut app, vec![]);
        let mut args = local_run_args();
        args.harness = Harness::Claude;
        args.model.model = Some("claude-4-5-sonnet".into());

        let (config, task) = app.update(|ctx| {
            super::super::build_merged_config_and_task(
                &args,
                &None,
                &args.prompt_arg.to_prompt(),
                None,
                ctx,
            )
            .unwrap()
        });

        assert!(task.model.is_none());
        assert_eq!(
            config.harness.unwrap().model_id.as_deref(),
            Some("claude-4-5-sonnet")
        );
    });
}

#[test]
fn model_validation_reads_the_selected_team_catalog() {
    App::test((), |mut app| async move {
        let team_uid = ServerId::from(7);
        add_model_validation_models(
            &mut app,
            vec![team_with_agent_model(team_uid, "team-model")],
        );

        app.read(|ctx| {
            let team_scope = TeamContextForOperation::new_for_test(team_uid);
            assert!(
                validate_agent_mode_base_model_id_for_scope("team-model", &team_scope, ctx).is_ok()
            );
            assert!(
                validate_agent_mode_base_model_id_for_scope("personal-model", &team_scope, ctx)
                    .is_err()
            );
            assert!(
                validate_agent_mode_base_model_id_for_scope(
                    "personal-model",
                    &TeamlessScopeForTest,
                    ctx
                )
                .is_ok()
            );
            assert!(
                validate_agent_mode_base_model_id_for_scope(
                    "team-model",
                    &TeamlessScopeForTest,
                    ctx
                )
                .is_err()
            );
        });
    });
}

#[test]
fn execution_model_validation_reads_the_run_team_catalog() {
    App::test((), |mut app| async move {
        let default_team_uid = ServerId::from(7);
        let run_team_uid = ServerId::from(8);
        add_model_validation_models(
            &mut app,
            vec![
                team_with_agent_model(default_team_uid, "default-team-model"),
                team_with_agent_model(run_team_uid, "run-team-model"),
            ],
        );

        app.read(|ctx| {
            let run_team = HeadlessTeamScope::Team(run_team_uid);
            assert!(validate_execution_model_id("run-team-model", &run_team, ctx).is_ok());
            assert!(validate_execution_model_id("default-team-model", &run_team, ctx).is_err());

            let personal = HeadlessTeamScope::Personal;
            assert!(validate_execution_model_id("default-team-model", &personal, ctx).is_ok());
            assert!(validate_execution_model_id("run-team-model", &personal, ctx).is_err());
        });
    });
}

#[test]
fn update_feature_model_choices_clears_unavailable_flag_after_failed_fetch() {
    App::test((), |mut app| async move {
        initialize_settings_for_tests(&mut app);
        app.add_singleton_model(|_| ServerApiProvider::new_for_test());
        app.add_singleton_model(|_| AuthStateProvider::new_for_test());
        app.add_singleton_model(AuthManager::new_for_test);
        app.add_singleton_model(|_| NetworkStatus::new());
        app.add_singleton_model(UserWorkspaces::default_mock);
        app.add_singleton_model(CloudModel::mock);
        app.add_singleton_model(TeamTesterStatus::mock);
        app.add_singleton_model(SyncQueue::mock);
        app.add_singleton_model(UpdateManager::mock);
        app.add_singleton_model(|_| TemplatableMCPServerManager::default());
        app.add_singleton_model(|ctx| {
            AIExecutionProfilesModel::new(&LaunchMode::new_for_unit_test(), ctx)
        });
        let llm_preferences = app.add_singleton_model(LLMPreferences::new);

        // Simulate a failed authed fetch: the server was unhealthy, so the
        // agent-mode model list is marked unavailable.
        llm_preferences.update(&mut app, |preferences, _| {
            preferences.set_agent_mode_models_unavailable_for_team_uid(None, true);
        });
        assert!(
            llm_preferences.read(&app, |preferences, _| {
                preferences.agent_mode_models_unavailable(&TeamlessScopeForTest)
            }),
            "flag should be set after a failed fetch"
        );

        // While the flag is set, a genuinely-invalid id is reported as a
        // server/model-list availability error rather than "Unknown model id".
        llm_preferences.read(&app, |_, app| {
            let err = validate_agent_mode_base_model_id("claude-sonnet-4-5", app)
                .expect_err("unavailable list should error");
            let msg = format!("{err:#}");
            assert!(
                !msg.contains("Unknown model id"),
                "should not blame the model id while the list is unavailable: {msg}"
            );
            assert!(
                msg.contains("Could not retrieve"),
                "should surface a model-list retrieval failure error: {msg}"
            );
        });

        // A later successful model-list update arrives through the login /
        // workspace-metadata path (`update_feature_model_choices(Ok(..))`),
        // which goes straight to `on_server_update` and previously bypassed
        // the flag clear.
        let models = ModelsByFeature {
            agent_mode: available("auto", vec![server_llm("auto"), server_llm("gpt-x")]),
            coding: available("auto", vec![server_llm("auto")]),
            cli_agent: Some(available(
                "cli-agent-auto",
                vec![server_llm("cli-agent-auto")],
            )),
            computer_use: None,
        };
        llm_preferences.update(&mut app, |preferences, ctx| {
            preferences.update_feature_model_choices(Ok(models), ctx);
        });

        // The successful update must have cleared the unavailable flag ...
        assert!(
            !llm_preferences.read(&app, |preferences, _| {
                preferences.agent_mode_models_unavailable(&TeamlessScopeForTest)
            }),
            "a successful model-list update through update_feature_model_choices must clear the unavailable flag"
        );

        // ... so a genuinely-invalid id is now reported as "Unknown model id"
        // (with suggestions) rather than "model list unavailable".
        llm_preferences.read(&app, |_, app| {
            let err = validate_agent_mode_base_model_id("claude-sonnet-4-5", app)
                .expect_err("genuinely invalid id should still error");
            let msg = format!("{err:#}");
            assert!(
                msg.contains("Unknown model id"),
                "after the list is available again, a genuinely-invalid id should report 'Unknown model id': {msg}"
            );
        });
    });
}
