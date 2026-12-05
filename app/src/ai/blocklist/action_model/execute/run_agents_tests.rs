use std::collections::HashMap;

use ai::agent::action::{RunAgentsAgentRunConfig, RunAgentsExecutionMode, RunAgentsRequest};
use ai::agent::orchestration_config::{
    OrchestrationConfig, OrchestrationConfigStatus, OrchestrationExecutionMode,
};
use cloud_objects::ids::{ServerId, SyncId};
use settings::Setting;
use warp_cli::agent::Harness;
use warp_core::execution_mode::ExecutionMode;
use warp_core::ui::appearance::Appearance;
use warp_features::FeatureFlag;
use warpui::{App, Entity, EntityId, ModelHandle};

use super::*;
use crate::ai::active_agent_views_model::ActiveAgentViewsModel;
use crate::ai::blocklist::hooks::test_utils::mock_active_session;
use crate::ai::blocklist::{
    BlocklistAIHistoryModel, BlocklistAIPermissions, StartAgentExecutorEvent, StartAgentRequest,
};
use crate::ai::cloud_agent_settings::{AuthSecretPreference, CloudAgentSettings};
use crate::ai::document::ai_document_model::{AIDocumentModel, AIDocumentSaveStatus};
use crate::ai::execution_profiles::RunAgentsPermission;
use crate::ai::execution_profiles::profiles::AIExecutionProfilesModel;
use crate::ai::mcp::templatable_manager::TemplatableMCPServerManager;
use crate::ai::orchestration::populate_default_auth_secret_for_execution;
use crate::auth::AuthStateProvider;
use crate::cloud_object::model::persistence::CloudModel;
use crate::network::NetworkStatus;
use crate::server::cloud_objects::update_manager::UpdateManager;
use crate::server::sync_queue::SyncQueue;
use crate::settings::PrivacySettings;
use crate::terminal::cli_agent_sessions::CLIAgentSessionsModel;
use crate::test_util::settings::initialize_settings_for_tests_with_mode;
use crate::workspaces::team_tester::TeamTesterStatus;
use crate::workspaces::user_workspaces::{
    TeamContextForOperation, TeamScope, TeamlessScopeForTest, UserWorkspaces,
};
use crate::{
    AgentNotificationsModel, GlobalResourceHandles, GlobalResourceHandlesProvider, LaunchMode,
};
use ai_types::TaskId;
use warp_core::ui::appearance::Appearance;

struct RunAgentsTestState {
    conversation_id: AIConversationId,
    executor: ModelHandle<RunAgentsExecutor>,
    start_agent_executor: ModelHandle<StartAgentExecutor>,
}

#[derive(Default)]
struct CapturedStartAgentRequests(Vec<StartAgentRequest>);

impl Entity for CapturedStartAgentRequests {
    type Event = ();
}
fn with_plan_id(mut action: AIAgentAction, plan_id: &str) -> AIAgentAction {
    let AIAgentActionType::RunAgents(request) = &mut action.action else {
        panic!("expected run_agents action");
    };
    request.plan_id = plan_id.to_string();
    action
}

fn persist_plan_config(
    app: &mut App,
    conversation_id: AIConversationId,
    plan_id: &str,
    status: OrchestrationConfigStatus,
) {
    persist_plan_config_with_harness(app, conversation_id, plan_id, "oz", status);
}

fn persist_plan_config_with_harness(
    app: &mut App,
    conversation_id: AIConversationId,
    plan_id: &str,
    harness_type: &str,
    status: OrchestrationConfigStatus,
) {
    BlocklistAIHistoryModel::handle(app).update(app, |history, _ctx| {
        history
            .conversation_mut(&conversation_id)
            .expect("conversation should exist")
            .set_orchestration_config_for_plan(
                plan_id.to_string(),
                OrchestrationConfig {
                    model_id: "auto".to_string(),
                    harness_type: harness_type.to_string(),
                    execution_mode: OrchestrationExecutionMode::Remote {
                        environment_id: "env-1".to_string(),
                        worker_host: "warp".to_string(),
                        runner_id: String::new(),
                    },
                },
                status,
            );
    });
}

fn team_scope_for_team(team_uid: i64) -> TeamContextForOperation {
    TeamContextForOperation::new_for_test(ServerId::from(team_uid))
}

fn persist_scoped_default_auth_secret<S: TeamScope + ?Sized>(
    app: &mut App,
    team_scope: &S,
    harness: Harness,
    secret_name: &str,
) {
    CloudAgentSettings::handle(app).update(app, |settings, ctx| {
        settings.persist_auth_secret_preference(
            team_scope,
            harness,
            Some(AuthSecretPreference::Named(secret_name.to_string())),
            ctx,
        );
    });
}

#[test]
fn scoped_auth_secret_default_overrides_legacy_fallback_for_its_team() {
    App::test((), |mut app| async move {
        let state = initialize_run_agents_test(&mut app, ExecutionMode::App);
        let team_a_scope = team_scope_for_team(7);
        let team_b_scope = team_scope_for_team(8);
        persist_default_auth_secret(&mut app, "claude", "legacy-personal-key");
        persist_scoped_default_auth_secret(
            &mut app,
            &team_a_scope,
            Harness::Claude,
            "team-a-anthropic-key",
        );
        let AIAgentActionType::RunAgents(mut team_b_request) =
            remote_run_agents_action("claude").action
        else {
            panic!("expected run_agents action");
        };
        let mut team_a_request = team_b_request.clone();
        let mut personal_request = team_b_request.clone();

        state.executor.update(&mut app, |_, ctx| {
            populate_default_auth_secret_for_execution(&mut team_b_request, &team_b_scope, ctx);
            populate_default_auth_secret_for_execution(&mut team_a_request, &team_a_scope, ctx);
            populate_default_auth_secret_for_execution(
                &mut personal_request,
                &TeamlessScopeForTest,
                ctx,
            );
        });

        assert_eq!(
            team_b_request.harness_auth_secret_name.as_deref(),
            Some("legacy-personal-key")
        );
        assert_eq!(
            team_a_request.harness_auth_secret_name.as_deref(),
            Some("team-a-anthropic-key")
        );
        assert_eq!(
            personal_request.harness_auth_secret_name.as_deref(),
            Some("legacy-personal-key")
        );
    });
}

#[test]
fn should_autoexecute_duplicate_launched_agent_denial() {
    App::test((), |mut app| async move {
        let state = initialize_run_agents_test(&mut app, ExecutionMode::App);
        state.executor.update(&mut app, |executor, _ctx| {
            executor.record_launched_agents(
                state.conversation_id,
                &[RunAgentsAgentOutcome {
                    name: "child".to_string(),
                    resolved_model_id: String::new(),
                    kind: RunAgentsAgentOutcomeKind::Launched {
                        agent_id: "agent-123".to_string(),
                    },
                }],
            );
        });
        let action = remote_run_agents_action("oz");

        let should_autoexecute = state.executor.update(&mut app, |executor, ctx| {
            executor.should_autoexecute(
                ExecuteActionInput {
                    action: &action,
                    conversation_id: state.conversation_id,
                },
                ctx,
            )
        });

        assert!(should_autoexecute);
    });
}

#[test]
fn execute_denies_duplicate_launched_agent() {
    App::test((), |mut app| async move {
        let state = initialize_run_agents_test(&mut app, ExecutionMode::App);
        state.executor.update(&mut app, |executor, _ctx| {
            executor.record_launched_agents(
                state.conversation_id,
                &[RunAgentsAgentOutcome {
                    name: "child".to_string(),
                    resolved_model_id: String::new(),
                    kind: RunAgentsAgentOutcomeKind::Launched {
                        agent_id: "agent-123".to_string(),
                    },
                }],
            );
        });
        let action = with_agent_name(remote_run_agents_action("oz"), "Child");

        let execution = state.executor.update(&mut app, |executor, ctx| {
            executor
                .execute(
                    ExecuteActionInput {
                        action: &action,
                        conversation_id: state.conversation_id,
                    },
                    ctx,
                )
                .into()
        });

        let AnyActionExecution::Sync(AIAgentActionResultType::RunAgents(RunAgentsResult::Denied {
            reason,
        })) = execution
        else {
            panic!("expected synchronous run_agents denial");
        };
        assert!(reason.contains("child (agent-123)"));
        assert!(reason.contains("send_message_to_agent"));
    });
}

fn initialize_run_agents_test(app: &mut App, mode: ExecutionMode) -> RunAgentsTestState {
    initialize_settings_for_tests_with_mode(app, mode, false);
    app.update(warp_core::telemetry::testing::MockTelemetryContextProvider::register);
    let global_resource_handles = GlobalResourceHandles::mock(app);
    app.add_singleton_model(|_| GlobalResourceHandlesProvider::new(global_resource_handles));
    let history = app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));
    app.add_singleton_model(|_| CLIAgentSessionsModel::new());
    app.add_singleton_model(|_| ActiveAgentViewsModel::new());
    app.add_singleton_model(AgentNotificationsModel::new);
    app.add_singleton_model(BlocklistAIPermissions::new);
    let terminal_view_id = EntityId::new();
    app.add_singleton_model(|_| AuthStateProvider::new_for_test());
    app.add_singleton_model(SyncQueue::mock);
    app.add_singleton_model(|_| NetworkStatus::new());
    app.add_singleton_model(TeamTesterStatus::mock);
    app.add_singleton_model(UpdateManager::mock);
    app.add_singleton_model(CloudModel::mock);
    app.add_singleton_model(|_| Appearance::mock());
    app.add_singleton_model(|_| AIDocumentModel::new_for_test());
    app.add_singleton_model(|_| TemplatableMCPServerManager::default());
    app.add_singleton_model(|ctx| {
        AIExecutionProfilesModel::new(&LaunchMode::new_for_unit_test(), ctx)
    });
    app.add_singleton_model(PrivacySettings::mock);
    app.add_singleton_model(UserWorkspaces::default_mock);
    let conversation_id = history.update(app, |history_model, ctx| {
        history_model.start_new_conversation(terminal_view_id, false, false, false, ctx)
    });
    let start_agent_executor = app.add_model(StartAgentExecutor::new);
    let active_session = mock_active_session(app);
    let executor = app.add_model(|_| {
        RunAgentsExecutor::new(
            start_agent_executor.clone(),
            active_session,
            terminal_view_id,
            UserWorkspaces::teamless_context_resolver_for_test(),
        )
    });

    RunAgentsTestState {
        conversation_id,
        executor,
        start_agent_executor,
    }
}

fn subscribe_to_start_agent_requests(
    app: &mut App,
    start_agent_executor: &ModelHandle<StartAgentExecutor>,
) -> ModelHandle<CapturedStartAgentRequests> {
    let captured = app.add_model(|_| CapturedStartAgentRequests::default());
    captured.update(app, |_, ctx| {
        ctx.subscribe_to_model(start_agent_executor, |captured, _, event, _ctx| {
            if let StartAgentExecutorEvent::CreateAgent(request) = event {
                captured.0.push(request.as_ref().clone());
            }
        });
    });
    captured
}

#[test]
fn dispatch_merges_batch_metadata_with_independent_child_overrides() {
    App::test((), |mut app| async move {
        let state = initialize_run_agents_test(&mut app, ExecutionMode::Sdk);
        BlocklistAIHistoryModel::handle(&app).update(&mut app, |history, ctx| {
            history.assign_run_id_for_conversation(
                state.conversation_id,
                "00000000-0000-0000-0000-000000000001".to_string(),
                None,
                EntityId::new(),
                ctx,
            );
        });
        let captured = subscribe_to_start_agent_requests(&mut app, &state.start_agent_executor);
        let mut action = remote_run_agents_action("oz");
        let AIAgentActionType::RunAgents(request) = &mut action.action else {
            panic!("expected run_agents action");
        };
        request.delegated_github_coauthor_user_uid = Some("delegated-human".to_string());
        request.metadata = [
            ("ticket_id".to_string(), "ENG-42".to_string()),
            ("stage".to_string(), "batch".to_string()),
        ]
        .into();
        let mut sibling = request.agent_run_configs[0].clone();
        sibling.name = "sibling".to_string();
        request.agent_run_configs[0].metadata = [
            ("stage".to_string(), String::new()),
            ("child_only".to_string(), "yes".to_string()),
        ]
        .into();
        request.agent_run_configs.push(sibling);
        let request = request.as_ref().clone();
        let (sender, _receiver) = async_channel::bounded(1);

        state.executor.update(&mut app, |executor, ctx| {
            executor.dispatch_children_for_prepared_request(
                action.id,
                request,
                state.conversation_id,
                RequestTeamScope::from_scope(&TeamlessScopeForTest),
                sender,
                ctx,
            );
        });
        captured.read(&app, |captured, _| {
            assert_eq!(captured.0.len(), 2);
            assert!(captured.0.iter().all(|request| {
                request.delegated_github_coauthor_user_uid.as_deref() == Some("delegated-human")
            }));
            assert_eq!(
                captured.0[0].metadata,
                [
                    ("ticket_id".to_string(), "ENG-42".to_string()),
                    ("stage".to_string(), String::new()),
                    ("child_only".to_string(), "yes".to_string()),
                ]
                .into()
            );
            assert_eq!(
                captured.0[1].metadata,
                [
                    ("ticket_id".to_string(), "ENG-42".to_string()),
                    ("stage".to_string(), "batch".to_string()),
                ]
                .into()
            );
        });
    });
}

mod subagent_start {
    use ai::hooks::test_util::{ScriptedRunner, test_binding, test_source_id};
    use ai::hooks::{HookBoundary, HookNoticeKind, HookPayload, SubagentExecutionMode};

    use super::*;
    use crate::ai::blocklist::hooks::test_utils::{install_test_hooks, settle};

    /// A two-child remote batch on a parent that has a run id, so both children could launch.
    fn two_child_request(
        app: &mut App,
        state: &RunAgentsTestState,
    ) -> (AIAgentAction, RunAgentsRequest) {
        BlocklistAIHistoryModel::handle(app).update(app, |history, ctx| {
            history.assign_run_id_for_conversation(
                state.conversation_id,
                "00000000-0000-0000-0000-000000000001".to_string(),
                None,
                EntityId::new(),
                ctx,
            );
        });
        let mut action = remote_run_agents_action("oz");
        let AIAgentActionType::RunAgents(request) = &mut action.action else {
            panic!("expected run_agents action");
        };
        let mut sibling = request.agent_run_configs[0].clone();
        sibling.name = "sibling".to_string();
        sibling.prompt = "Review the tests".to_string();
        sibling.model_id = "claude-opus".to_string();
        request.agent_run_configs.push(sibling);
        let request = request.as_ref().clone();
        (action, request)
    }

    fn launches(
        hooks: &crate::ai::blocklist::hooks::test_utils::TestHooks,
    ) -> Vec<ai::hooks::SubagentLaunch> {
        hooks
            .adapter
            .encoded_envelopes()
            .into_iter()
            .filter_map(|envelope| match envelope.payload {
                HookPayload::SubagentStart { launch } => Some(launch),
                HookPayload::SessionStart { .. }
                | HookPayload::PromptSubmit { .. }
                | HookPayload::ToolPre { .. }
                | HookPayload::ToolResult { .. }
                | HookPayload::ToolFailure { .. }
                | HookPayload::TurnStop { .. }
                | HookPayload::ResponseComplete { .. }
                | HookPayload::ReasoningComplete { .. } => None,
            })
            .collect()
    }

    #[test]
    fn a_denied_child_is_kept_back_and_its_siblings_launch() {
        App::test((), |mut app| async move {
            let state = initialize_run_agents_test(&mut app, ExecutionMode::Sdk);
            let hooks = app.update(install_test_hooks);
            let source = test_source_id("s");
            let no_siblings = test_binding(
                source.clone(),
                HookBoundary::SubagentStart,
                0,
                Some("sibling"),
            );
            hooks.runner.script(
                no_siblings.id.clone(),
                ScriptedRunner::deny_with("no siblings"),
            );
            let sees_everything = test_binding(source, HookBoundary::SubagentStart, 1, None);
            app.update(|ctx| hooks.install_bindings(vec![no_siblings, sees_everything], ctx));
            let captured = subscribe_to_start_agent_requests(&mut app, &state.start_agent_executor);
            let (action, request) = two_child_request(&mut app, &state);
            let (sender, _receiver) = async_channel::bounded(1);

            state.executor.update(&mut app, |executor, ctx| {
                executor.dispatch_children_for_prepared_request(
                    action.id.clone(),
                    request,
                    state.conversation_id,
                    RequestTeamScope::from_scope(&TeamlessScopeForTest),
                    sender,
                    ctx,
                );
            });
            settle(&mut app, |app| {
                captured.read(app, |captured, _| !captured.0.is_empty())
            })
            .await;

            captured.read(&app, |captured, _| {
                assert_eq!(captured.0.len(), 1, "only the allowed child was launched");
                assert_eq!(captured.0[0].name, "child");
            });
            let notices = hooks.messenger.notices();
            assert_eq!(notices.len(), 1);
            assert_eq!(notices[0].kind, HookNoticeKind::Denied);
            assert_eq!(notices[0].text, "no siblings");
            assert_eq!(notices[0].action_id, Some(action.id.clone()));

            let seen = launches(&hooks);
            let sibling = seen
                .iter()
                .find(|launch| launch.name == "sibling")
                .expect("the hooks saw the sibling");
            assert_eq!(sibling.task, "Help\n\nReview the tests");
            assert_eq!(sibling.model_id.as_deref(), Some("claude-opus"));
            assert_eq!(sibling.harness, "oz");
            assert_eq!(sibling.execution_mode, SubagentExecutionMode::Remote);
            assert!(sibling.is_parallel_worker);
            let child = seen
                .iter()
                .find(|launch| launch.name == "child")
                .expect("the hooks saw the child");
            assert_eq!(
                child.model_id, None,
                "neither the child nor the batch named a model"
            );
            assert_ne!(child.subagent_id, sibling.subagent_id);
            assert!(
                hooks
                    .adapter
                    .encoded_envelopes()
                    .iter()
                    .all(|envelope| envelope.action_id.as_ref() == Some(&action.id)
                        && envelope.conversation_id == state.conversation_id),
                "every child's event belongs to the call and its parent"
            );
        });
    }

    #[test]
    fn a_call_whose_children_are_all_denied_reports_each_as_failed() {
        App::test((), |mut app| async move {
            let state = initialize_run_agents_test(&mut app, ExecutionMode::Sdk);
            let hooks = app.update(install_test_hooks);
            let binding = test_binding(test_source_id("s"), HookBoundary::SubagentStart, 0, None);
            hooks.runner.script(
                binding.id.clone(),
                ScriptedRunner::deny_with("no children here"),
            );
            app.update(|ctx| hooks.install_bindings(vec![binding], ctx));
            let captured = subscribe_to_start_agent_requests(&mut app, &state.start_agent_executor);
            let (action, request) = two_child_request(&mut app, &state);
            let (sender, receiver) = async_channel::bounded(1);

            state.executor.update(&mut app, |executor, ctx| {
                executor.dispatch_children_for_prepared_request(
                    action.id.clone(),
                    request,
                    state.conversation_id,
                    RequestTeamScope::from_scope(&TeamlessScopeForTest),
                    sender,
                    ctx,
                );
            });
            let result = receiver.recv().await.expect("the call completes");

            let RunAgentsResult::Launched { agents, .. } = result else {
                panic!("expected a launched result, got {result:?}");
            };
            let outcomes = agents
                .iter()
                .map(|agent| (agent.name.as_str(), agent.kind.clone()))
                .collect::<Vec<_>>();
            assert_eq!(
                outcomes,
                vec![
                    (
                        "child",
                        RunAgentsAgentOutcomeKind::Failed {
                            error: "no children here".to_string()
                        }
                    ),
                    (
                        "sibling",
                        RunAgentsAgentOutcomeKind::Failed {
                            error: "no children here".to_string()
                        }
                    ),
                ]
            );
            captured.read(&app, |captured, _| assert!(captured.0.is_empty()));
            assert!(
                !state
                    .executor
                    .read(&app, |executor, _| executor.is_pending(&action.id))
            );
            assert_eq!(hooks.messenger.notices().len(), 2);
        });
    }

    #[test]
    fn cancelling_while_the_hooks_run_launches_nothing() {
        App::test((), |mut app| async move {
            let state = initialize_run_agents_test(&mut app, ExecutionMode::Sdk);
            let hooks = app.update(install_test_hooks);
            let binding = test_binding(test_source_id("s"), HookBoundary::SubagentStart, 0, None);
            app.update(|ctx| hooks.install_bindings(vec![binding], ctx));
            let hold = hooks.runner.hold();
            let captured = subscribe_to_start_agent_requests(&mut app, &state.start_agent_executor);
            let (action, request) = two_child_request(&mut app, &state);
            let (sender, receiver) = async_channel::bounded(1);

            state.executor.update(&mut app, |executor, ctx| {
                executor.dispatch_children_for_prepared_request(
                    action.id.clone(),
                    request,
                    state.conversation_id,
                    RequestTeamScope::from_scope(&TeamlessScopeForTest),
                    sender,
                    ctx,
                );
            });
            settle(&mut app, |_| hooks.runner.invocation_count() == 2).await;
            assert!(
                state
                    .executor
                    .read(&app, |executor, _| executor.is_pending(&action.id))
            );
            state.executor.update(&mut app, |executor, ctx| {
                executor.cancel_execution(&action.id, ctx);
            });
            assert!(
                !state
                    .executor
                    .read(&app, |executor, _| executor.is_pending(&action.id))
            );

            hold.release();
            crate::ai::blocklist::hooks::test_utils::let_background_work_settle(&mut app).await;
            captured.read(&app, |captured, _| assert!(captured.0.is_empty()));
            assert!(
                receiver.try_recv().is_err(),
                "a cancelled call reports no result here"
            );
        });
    }
}

fn remote_run_agents_action(harness_type: &str) -> AIAgentAction {
    AIAgentAction {
        id: AIAgentActionId::from("run-agents-action".to_string()),
        task_id: TaskId::new("run-agents-task".to_string()),
        requires_result: true,
        action: AIAgentActionType::RunAgents(Box::new(RunAgentsRequest {
            delegated_github_coauthor_user_uid: None,
            metadata: Default::default(),
            summary: "Run child agent".to_string(),
            base_prompt: "Help".to_string(),
            skills: vec![],
            model_id: String::new(),
            harness_type: harness_type.to_string(),
            execution_mode: RunAgentsExecutionMode::Remote {
                environment_id: "env-1".to_string(),
                worker_host: "warp".to_string(),
                computer_use_enabled: false,
                runner_id: String::new(),
            },
            agent_run_configs: vec![RunAgentsAgentRunConfig {
                metadata: Default::default(),
                name: "child".to_string(),
                prompt: "Help".to_string(),
                title: String::new(),
                agent_identity_uid: String::new(),
                model_id: String::new(),
            }],
            plan_id: String::new(),
            harness_auth_secret_name: None,
        })),
    }
}

fn with_agent_name(mut action: AIAgentAction, name: &str) -> AIAgentAction {
    let AIAgentActionType::RunAgents(request) = &mut action.action else {
        panic!("expected run_agents action");
    };
    request.agent_run_configs[0].name = name.to_string();
    action
}

#[test]
fn local_codex_run_agents_maps_to_local_harness_mode_when_flag_enabled() {
    let _local_codex = FeatureFlag::LocalClaudeCodexChildHarnesses.override_enabled(true);
    let cfg = RunAgentsAgentRunConfig {
        metadata: Default::default(),
        name: "child".to_string(),
        prompt: "Investigate the failure".to_string(),
        title: String::new(),
        agent_identity_uid: String::new(),
        model_id: String::new(),
    };

    let mode = run_agents_to_start_agent_mode(
        &RunAgentsExecutionMode::Local,
        "codex",
        "",
        &[],
        None,
        &cfg,
    )
    .expect("local Codex should be accepted when the feature flag is enabled");

    assert_eq!(
        mode,
        StartAgentExecutionMode::Local {
            harness_type: Some("codex".to_string()),
            model_id: None,
        }
    );
}

fn persist_default_auth_secret(app: &mut App, harness_config_name: &str, secret_name: &str) {
    CloudAgentSettings::handle(app).update(app, |settings, ctx| {
        let mut secrets = settings.last_selected_auth_secret.value().clone();
        secrets.insert(harness_config_name.to_string(), secret_name.to_string());
        settings
            .last_selected_auth_secret
            .set_value(secrets, ctx)
            .unwrap();
        settings
            .inherit_auth_secret_harnesses
            .set_value(HashMap::new(), ctx)
            .unwrap();
    });
}

#[test]
fn should_autoexecute_when_plan_has_approved_orchestration_config() {
    App::test((), |mut app| async move {
        let state = initialize_run_agents_test(&mut app, ExecutionMode::App);
        persist_plan_config(
            &mut app,
            state.conversation_id,
            "plan-1",
            OrchestrationConfigStatus::Approved,
        );
        let action = with_plan_id(remote_run_agents_action("oz"), "plan-1");

        let should_autoexecute = state.executor.update(&mut app, |executor, ctx| {
            executor.should_autoexecute(
                ExecuteActionInput {
                    action: &action,
                    conversation_id: state.conversation_id,
                },
                ctx,
            )
        });

        assert!(should_autoexecute);
    });
}

#[test]
fn should_not_autoexecute_approved_remote_non_warp_plan_without_default_auth_secret() {
    App::test((), |mut app| async move {
        let state = initialize_run_agents_test(&mut app, ExecutionMode::App);
        persist_plan_config_with_harness(
            &mut app,
            state.conversation_id,
            "plan-1",
            "codex",
            OrchestrationConfigStatus::Approved,
        );
        let action = with_plan_id(remote_run_agents_action("oz"), "plan-1");

        let should_autoexecute = state.executor.update(&mut app, |executor, ctx| {
            executor.should_autoexecute(
                ExecuteActionInput {
                    action: &action,
                    conversation_id: state.conversation_id,
                },
                ctx,
            )
        });

        assert!(!should_autoexecute);
    });
}

#[test]
fn execute_denies_disapproved_plan_config() {
    App::test((), |mut app| async move {
        let state = initialize_run_agents_test(&mut app, ExecutionMode::App);
        persist_plan_config(
            &mut app,
            state.conversation_id,
            "plan-1",
            OrchestrationConfigStatus::Disapproved,
        );
        let action = with_plan_id(remote_run_agents_action("oz"), "plan-1");

        let execution = state.executor.update(&mut app, |executor, ctx| {
            executor
                .execute(
                    ExecuteActionInput {
                        action: &action,
                        conversation_id: state.conversation_id,
                    },
                    ctx,
                )
                .into()
        });

        let AnyActionExecution::Sync(AIAgentActionResultType::RunAgents(RunAgentsResult::Denied {
            reason,
        })) = execution
        else {
            panic!("expected synchronous run_agents denial");
        };
        assert_eq!(reason, "Orchestration config was disapproved");
    });
}

#[test]
fn execute_denies_never_allow_profile_setting() {
    App::test((), |mut app| async move {
        let state = initialize_run_agents_test(&mut app, ExecutionMode::App);
        set_run_agents_permission(&mut app, RunAgentsPermission::NeverAllow);
        let action = remote_run_agents_action("oz");

        let execution = state.executor.update(&mut app, |executor, ctx| {
            executor
                .execute(
                    ExecuteActionInput {
                        action: &action,
                        conversation_id: state.conversation_id,
                    },
                    ctx,
                )
                .into()
        });

        let AnyActionExecution::Sync(AIAgentActionResultType::RunAgents(RunAgentsResult::Denied {
            reason,
        })) = execution
        else {
            panic!("expected synchronous run_agents denial");
        };
        assert_eq!(
            reason,
            "Running child agents is disabled by the active execution profile."
        );
    });
}

#[test]
fn autonomous_mode_autoexecutes_and_does_not_deny_missing_api_key() {
    App::test((), |mut app| async move {
        let state = initialize_run_agents_test(&mut app, ExecutionMode::Sdk);
        set_run_agents_permission(&mut app, RunAgentsPermission::NeverAllow);
        let action = remote_run_agents_action("codex");

        let should_autoexecute = state.executor.update(&mut app, |executor, ctx| {
            executor.should_autoexecute(
                ExecuteActionInput {
                    action: &action,
                    conversation_id: state.conversation_id,
                },
                ctx,
            )
        });
        assert!(should_autoexecute);

        let execution = state.executor.update(&mut app, |executor, ctx| {
            executor
                .execute(
                    ExecuteActionInput {
                        action: &action,
                        conversation_id: state.conversation_id,
                    },
                    ctx,
                )
                .into()
        });
        assert!(matches!(execution, AnyActionExecution::Async { .. }));
    });
}

#[test]
fn execute_publishes_every_parent_owned_plan_before_dispatch() {
    App::test((), |mut app| async move {
        let state = initialize_run_agents_test(&mut app, ExecutionMode::Sdk);
        BlocklistAIHistoryModel::handle(&app).update(&mut app, |model, ctx| {
            model.assign_run_id_for_conversation(
                state.conversation_id,
                "00000000-0000-0000-0000-000000000001".to_string(),
                None,
                EntityId::new(),
                ctx,
            );
        });
        let unrelated_conversation_id = AIConversationId::new();
        let (first_plan_id, second_plan_id, unrelated_plan_id) = AIDocumentModel::handle(&app)
            .update(&mut app, |model, ctx| {
                (
                    model.create_document(
                        "First plan",
                        "# First",
                        state.conversation_id,
                        None,
                        ctx,
                    ),
                    model.create_document(
                        "Second plan",
                        "# Second",
                        state.conversation_id,
                        None,
                        ctx,
                    ),
                    model.create_document(
                        "Unrelated plan",
                        "# Unrelated",
                        unrelated_conversation_id,
                        None,
                        ctx,
                    ),
                )
            });
        let captured = subscribe_to_start_agent_requests(&mut app, &state.start_agent_executor);
        let action = remote_run_agents_action("oz");

        let execution = state.executor.update(&mut app, |executor, ctx| {
            executor
                .execute(
                    ExecuteActionInput {
                        action: &action,
                        conversation_id: state.conversation_id,
                    },
                    ctx,
                )
                .into()
        });

        assert!(matches!(execution, AnyActionExecution::Async { .. }));
        captured.read(&app, |captured, _ctx| {
            assert!(captured.0.is_empty());
        });
        AIDocumentModel::handle(&app).read(&app, |model, _ctx| {
            assert!(matches!(
                model.get_document_save_status(&first_plan_id),
                AIDocumentSaveStatus::Saving
            ));
            assert!(matches!(
                model.get_document_save_status(&second_plan_id),
                AIDocumentSaveStatus::Saving
            ));
            assert!(matches!(
                model.get_document_save_status(&unrelated_plan_id),
                AIDocumentSaveStatus::NotSaved
            ));
        });
    });
}

/// A run_agents call holds in the `Publishing` state while it waits for the parent's
/// plans to become server-backed, then dispatches children. This verifies that
/// cancelling mid-publication prevents fan-out: even when the plan finishes publishing
/// afterwards (resolving the wait), the post-wait dispatch is skipped because
/// `cancel_execution` cleared the pending marker that `is_pending` guards on.
#[test]
fn cancel_during_plan_publication_does_not_dispatch_children() {
    App::test((), |mut app| async move {
        let state = initialize_run_agents_test(&mut app, ExecutionMode::Sdk);
        BlocklistAIHistoryModel::handle(&app).update(&mut app, |model, ctx| {
            model.assign_run_id_for_conversation(
                state.conversation_id,
                "00000000-0000-0000-0000-000000000001".to_string(),
                None,
                EntityId::new(),
                ctx,
            );
        });
        let plan_id = AIDocumentModel::handle(&app).update(&mut app, |model, ctx| {
            model.create_document("Plan", "# Plan", state.conversation_id, None, ctx)
        });
        let captured = subscribe_to_start_agent_requests(&mut app, &state.start_agent_executor);
        let action = remote_run_agents_action("oz");
        let action_id = action.id.clone();

        let execution = state.executor.update(&mut app, |executor, ctx| {
            executor
                .execute(
                    ExecuteActionInput {
                        action: &action,
                        conversation_id: state.conversation_id,
                    },
                    ctx,
                )
                .into()
        });
        // The action is awaiting plan publication, so it's pending but no children dispatched yet.
        assert!(matches!(execution, AnyActionExecution::Async { .. }));
        state.executor.update(&mut app, |executor, ctx| {
            assert!(executor.is_pending(&action_id));
            executor.cancel_execution(&action_id, ctx);
            assert!(!executor.is_pending(&action_id));
        });

        // Finish publishing the plan, which resolves the wait the dispatch was blocked on.
        AIDocumentModel::handle(&app).update(&mut app, |model, ctx| {
            model.create_document_from_notebook(
                plan_id,
                SyncId::ServerId(123.into()),
                "Plan",
                "# Plan",
                state.conversation_id,
                None,
                ctx,
            );
        });
        for _ in 0..3 {
            futures_lite::future::yield_now().await;
        }

        // Cancellation won the race: the resolved wait does not fan out children.
        captured.read(&app, |captured, _ctx| {
            assert!(captured.0.is_empty());
        });
    });
}

fn set_run_agents_permission(app: &mut App, permission: RunAgentsPermission) {
    AIExecutionProfilesModel::handle(app).update(app, |profiles, ctx| {
        let profile_id = profiles.active_profile(None, ctx).id().clone();
        profiles.set_run_agents(&profile_id, permission, ctx);
    });
}

#[test]
fn should_not_autoexecute_without_approved_plan_or_always_allow_profile() {
    App::test((), |mut app| async move {
        let state = initialize_run_agents_test(&mut app, ExecutionMode::App);
        let action = remote_run_agents_action("oz");

        let should_autoexecute = state.executor.update(&mut app, |executor, ctx| {
            executor.should_autoexecute(
                ExecuteActionInput {
                    action: &action,
                    conversation_id: state.conversation_id,
                },
                ctx,
            )
        });

        assert!(!should_autoexecute);
    });
}

#[test]
fn should_autoexecute_for_child_conversation_without_plan_or_profile() {
    // A child conversation lives in a hidden pane where a confirmation card
    // would be invisible, so its run_agents must auto-execute even without an
    // approved plan config or an always-allow profile.
    App::test((), |mut app| async move {
        let state = initialize_run_agents_test(&mut app, ExecutionMode::App);
        let child_conversation_id =
            BlocklistAIHistoryModel::handle(&app).update(&mut app, |history, ctx| {
                history.start_new_child_conversation(
                    EntityId::new(),
                    "mid-tree".to_string(),
                    state.conversation_id,
                    None,
                    false,
                    ctx,
                )
            });
        let action = remote_run_agents_action("oz");

        let should_autoexecute = state.executor.update(&mut app, |executor, ctx| {
            executor.should_autoexecute(
                ExecuteActionInput {
                    action: &action,
                    conversation_id: child_conversation_id,
                },
                ctx,
            )
        });

        assert!(should_autoexecute);
    });
}

#[test]
fn child_run_agents_executes_when_multi_level_orchestration_enabled() {
    let _flag = FeatureFlag::MultiLevelOrchestration.override_enabled(true);
    App::test((), |mut app| async move {
        let state = initialize_run_agents_test(&mut app, ExecutionMode::App);
        let child_conversation_id =
            BlocklistAIHistoryModel::handle(&app).update(&mut app, |history, ctx| {
                history.start_new_child_conversation(
                    EntityId::new(),
                    "mid-tree".to_string(),
                    state.conversation_id,
                    None,
                    false,
                    ctx,
                )
            });
        let action = remote_run_agents_action("oz");

        let should_autoexecute = state.executor.update(&mut app, |executor, ctx| {
            executor.should_autoexecute(
                ExecuteActionInput {
                    action: &action,
                    conversation_id: child_conversation_id,
                },
                ctx,
            )
        });
        assert!(should_autoexecute);

        let execution = state.executor.update(&mut app, |executor, ctx| {
            executor
                .execute(
                    ExecuteActionInput {
                        action: &action,
                        conversation_id: child_conversation_id,
                    },
                    ctx,
                )
                .into()
        });
        assert!(matches!(execution, AnyActionExecution::Async { .. }));
    });
}

#[test]
fn execute_denies_child_run_agents_when_multi_level_orchestration_disabled() {
    let _flag = FeatureFlag::MultiLevelOrchestration.override_enabled(false);
    App::test((), |mut app| async move {
        let state = initialize_run_agents_test(&mut app, ExecutionMode::App);
        let child_conversation_id =
            BlocklistAIHistoryModel::handle(&app).update(&mut app, |history, ctx| {
                history.start_new_child_conversation(
                    EntityId::new(),
                    "mid-tree".to_string(),
                    state.conversation_id,
                    None,
                    false,
                    ctx,
                )
            });
        let action = remote_run_agents_action("oz");

        // Auto-execution still bypasses the confirmation card (invisible in a
        // hidden pane) so the denial below renders instead of hanging the run.
        let should_autoexecute = state.executor.update(&mut app, |executor, ctx| {
            executor.should_autoexecute(
                ExecuteActionInput {
                    action: &action,
                    conversation_id: child_conversation_id,
                },
                ctx,
            )
        });
        assert!(should_autoexecute);

        let execution = state.executor.update(&mut app, |executor, ctx| {
            executor
                .execute(
                    ExecuteActionInput {
                        action: &action,
                        conversation_id: child_conversation_id,
                    },
                    ctx,
                )
                .into()
        });
        let AnyActionExecution::Sync(AIAgentActionResultType::RunAgents(RunAgentsResult::Denied {
            reason,
        })) = execution
        else {
            panic!("expected synchronous run_agents denial");
        };
        assert_eq!(
            reason,
            "Multi-level orchestration is not enabled on this client."
        );
    });
}

#[test]
fn execute_denies_remote_non_warp_harness_without_default_auth_secret() {
    App::test((), |mut app| async move {
        let state = initialize_run_agents_test(&mut app, ExecutionMode::App);
        let action = remote_run_agents_action("codex");

        let execution = state.executor.update(&mut app, |executor, ctx| {
            executor
                .execute(
                    ExecuteActionInput {
                        action: &action,
                        conversation_id: state.conversation_id,
                    },
                    ctx,
                )
                .into()
        });

        let AnyActionExecution::Sync(AIAgentActionResultType::RunAgents(RunAgentsResult::Denied {
            reason,
        })) = execution
        else {
            panic!("expected synchronous run_agents denial");
        };
        assert_eq!(
            reason,
            "Cloud child agents using this harness require an API key before they can run."
        );
    });
}

#[test]
fn should_autoexecute_remote_non_warp_harness_with_always_allow_even_without_default_auth_secret() {
    App::test((), |mut app| async move {
        let state = initialize_run_agents_test(&mut app, ExecutionMode::App);
        set_run_agents_permission(&mut app, RunAgentsPermission::AlwaysAllow);
        let action = remote_run_agents_action("codex");

        let should_autoexecute = state.executor.update(&mut app, |executor, ctx| {
            executor.should_autoexecute(
                ExecuteActionInput {
                    action: &action,
                    conversation_id: state.conversation_id,
                },
                ctx,
            )
        });

        assert!(should_autoexecute);
    });
}

#[test]
fn should_autoexecute_remote_non_warp_harness_with_default_auth_secret() {
    App::test((), |mut app| async move {
        let state = initialize_run_agents_test(&mut app, ExecutionMode::App);
        set_run_agents_permission(&mut app, RunAgentsPermission::AlwaysAllow);
        persist_default_auth_secret(&mut app, "codex", "default-openai-key");
        let action = remote_run_agents_action("codex");

        let should_autoexecute = state.executor.update(&mut app, |executor, ctx| {
            executor.should_autoexecute(
                ExecuteActionInput {
                    action: &action,
                    conversation_id: state.conversation_id,
                },
                ctx,
            )
        });

        assert!(should_autoexecute);
    });
}

#[test]
fn should_autoexecute_remote_warp_harness_without_default_auth_secret() {
    App::test((), |mut app| async move {
        let state = initialize_run_agents_test(&mut app, ExecutionMode::App);
        set_run_agents_permission(&mut app, RunAgentsPermission::AlwaysAllow);
        let action = remote_run_agents_action("oz");

        let should_autoexecute = state.executor.update(&mut app, |executor, ctx| {
            executor.should_autoexecute(
                ExecuteActionInput {
                    action: &action,
                    conversation_id: state.conversation_id,
                },
                ctx,
            )
        });

        assert!(should_autoexecute);
    });
}

#[test]
fn populate_default_auth_secret_for_autoexecute_uses_persisted_secret() {
    App::test((), |mut app| async move {
        let state = initialize_run_agents_test(&mut app, ExecutionMode::App);
        persist_default_auth_secret(&mut app, "claude", "default-anthropic-key");
        let AIAgentActionType::RunAgents(mut request) = remote_run_agents_action("claude").action
        else {
            panic!("expected run_agents action");
        };

        state.executor.update(&mut app, |_, ctx| {
            populate_default_auth_secret_for_execution(&mut request, &TeamlessScopeForTest, ctx);
        });

        assert_eq!(
            request.harness_auth_secret_name.as_deref(),
            Some("default-anthropic-key")
        );
    });
}
