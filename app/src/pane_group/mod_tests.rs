use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use ai::agent::action::StartAgentExecutionMode;
use ai::index::full_source_code_embedding::manager::CodebaseIndexManager;
use ai::llm_id::LLMId;
use ai::project_context::model::ProjectContextModel;
use ai_types::{AIConversationId, AmbientAgentTaskId};
use chrono::Utc;
use cloud_objects::cloud_object::{Owner, Revision, ServerMetadata, ServerPermissions};
use cloud_objects::ids::ServerId;
use instant::Instant;
use mockito::Matcher;
use pathfinder_geometry::rect::RectF;
use persistence::model::{AgentConversation, ConversationUsageMetadata};
#[cfg(feature = "local_fs")]
use repo_metadata::RepoMetadataModel;
use repo_metadata::repositories::DetectedRepositories;
use repo_metadata::watcher::DirectoryWatcher;
use session_sharing_protocol::common::SessionId;
use shared_session::permissions_manager::SessionPermissionsManager;
use uuid::Uuid;
use warp_core::execution_mode::{AppExecutionMode, ExecutionMode};
use warp_features::FeatureFlag;
use warp_server_auth::user::TEST_USER_UID;
use warp_server_client::HttpStatusError;
use warp_server_client::base_client::TEAM_UID_HEADER;
use warp_server_client::iap::IapManager;
use warp_terminal::local_tty::spawner::PtySpawner;
use warpui::platform::{WindowBounds, WindowStyle};
use warpui::windowing::WindowManager;
use warpui::windowing::state::ApplicationStage;
use warpui::{App, ModelHandle};
use watcher::HomeDirectoryWatcher;

use super::child_agent::restoration::is_stale_ancestor_list_completion;
use super::child_agent::{
    HiddenChildAgentConversationRequest, HiddenChildAgentTaskContext,
    create_hidden_child_agent_conversation,
};
use super::*;
use crate::ai::AIRequestUsageModel;
use crate::ai::active_agent_views_model::ActiveAgentViewsModel;
use crate::ai::agent::api::ServerConversationToken;
use crate::ai::agent::conversation::{
    AIAgentHarness, AIConversation, ConversationStatus, ServerAIConversationMetadata,
};
use crate::ai::agent_conversations_model::AgentConversationsModel;
use crate::ai::ambient_agents::github_auth_notifier::GitHubAuthNotifier;
use crate::ai::ambient_agents::task::TaskPrincipalInfo;
use crate::ai::ambient_agents::{AgentSource, AmbientAgentTask, AmbientAgentTaskState};
use crate::ai::blocklist::agent_view::AgentViewEntryOrigin;
use crate::ai::blocklist::history_model::CloudConversationData;
use crate::ai::blocklist::local_agent_task_sync_model::LocalAgentTaskSyncModel;
use crate::ai::blocklist::orchestration_event_streamer::LocalChildRestorationTarget;
use crate::ai::blocklist::orchestration_events::OrchestrationEventService;
use crate::ai::blocklist::orchestration_topology::descendant_conversation_ids_in_spawn_order;
use crate::ai::blocklist::{
    BlocklistAIHistoryModel, QueuedQueryModel, StartAgentRequest,
    TEAM_CHANGED_DURING_CHILD_LAUNCH_ERROR,
};
use crate::ai::cloud_environments::CloudEnvironmentCatalog;
use crate::ai::document::ai_document_model::AIDocumentModel;
use crate::ai::execution_profiles::profiles::AIExecutionProfilesModel;
use crate::ai::harness_availability::HarnessAvailabilityModel;
use crate::ai::llms::{AvailableLLMs, LLMInfo, LLMPreferences, ModelsByFeature};
use crate::ai::mcp::templatable_manager::TemplatableMCPServerManager;
use crate::ai::mcp::{FileBasedMCPManager, FileMCPWatcher};
use crate::ai::outline::RepoOutlines;
use crate::ai::persisted_workspace::PersistedWorkspace;
use crate::ai::restored_conversations::RestoredAgentConversations;
use crate::ai::skills::SkillManager;
use crate::auth::auth_manager::AuthManager;
use crate::changelog_model::ChangelogModel;
use crate::cloud_object::model::persistence::CloudModel;
use crate::context_chips::prompt::Prompt;
use crate::network::NetworkStatus;
use crate::notebooks::editor::keys::NotebookKeybindings;
use crate::notebooks::manager::NotebookManager;
use crate::notebooks::notebook::NotebookView;
use crate::pricing::PricingInfoModel;
use crate::resource_center::TipsCompleted;
use crate::search::files::model::FileSearchModel;
use crate::server::cloud_objects::listener::Listener;
use crate::server::cloud_objects::update_manager::UpdateManager;
use crate::server::server_api::ServerApiProvider;
use crate::server::sync_queue::SyncQueue;
use crate::server::team_scope::RequestTeamScope;
use crate::server::telemetry::context_provider::AppTelemetryContextProvider;
use crate::settings::PrivacySettings;
use crate::settings_view::keybindings::KeybindingChangedNotifier;
use crate::suggestions::ignored_suggestions_model::IgnoredSuggestionsModel;
use crate::system::SystemStats;
use crate::terminal::alt_screen_reporting::AltScreenReporting;
use crate::terminal::cli_agent_sessions::CLIAgentSessionsModel;
use crate::terminal::history::History;
use crate::terminal::keys::TerminalKeybindings;
use crate::terminal::local_tty::TerminalManager;
use crate::terminal::model::session::SessionInfo;
use crate::terminal::model::terminal_model::ConversationTranscriptViewerStatus;
use crate::terminal::resizable_data::ResizableData;
use crate::terminal::shared_session::{
    IsSharedSessionCreator, SharedSessionActionSource, SharedSessionScrollbackType,
    SharedSessionSource, SharedSessionStatus,
};
use crate::terminal::view::Event as TerminalViewEvent;
use crate::test_util::assert_eventually;
use crate::test_util::settings::initialize_settings_for_tests;
use crate::undo_close::UndoCloseStack;
use crate::warp_managed_paths_watcher::WarpManagedPathsWatcher;
use crate::workflows::local_workflows::LocalWorkflows;
use crate::workspace::sync_inputs::SyncedInputState;
use crate::workspace::{ActiveSession, OneTimeModalModel, WorkspaceRegistry};
use crate::workspaces::team::Team;
use crate::workspaces::team_tester::TeamTesterStatus;
use crate::workspaces::update_manager::TeamUpdateManager;
use crate::workspaces::user_profiles::UserProfiles;
use crate::workspaces::user_workspaces::UserWorkspaces;
use crate::workspaces::workspace::Workspace;
use crate::{
    AgentNotificationsModel, GlobalResourceHandles, GlobalResourceHandlesProvider, experiments,
};

fn initialize_app(app: &mut App) {
    initialize_app_with_history(app, Vec::new());
}

#[test]
fn restored_local_child_placeholder_promotion_is_idempotent() {
    App::test((), |mut app| async move {
        initialize_app(&mut app);
        let panes = mock_pane_group(&mut app, Default::default());
        panes.update(&mut app, |panes, ctx| {
            let parent_pane = panes.focused_pane_id(ctx);
            let parent_terminal = panes.terminal_view_from_pane_id(parent_pane, ctx).unwrap();
            let parent_id = start_parent_conversation(panes, parent_pane, ctx);
            let parent_task = new_ambient_agent_task_id();
            BlocklistAIHistoryModel::handle(ctx).update(ctx, |history, _| {
                history
                    .conversation_mut(&parent_id)
                    .unwrap()
                    .set_task_id(parent_task);
            });
            let mut task = ambient_agent_task_for_current_user(new_ambient_agent_task_id());
            task.conversation_id = Some("existing-child-token".into());
            task.last_event_sequence = Some(19);
            let placeholder =
                restore_remote_child_conversation(panes, parent_pane, parent_id, task.task_id, ctx);
            let (owner_id, owner) = panes.prepare_restored_local_child(
                parent_id,
                parent_terminal.id(),
                &task,
                HashMap::new(),
                ctx,
            );
            let terminal = owner.unwrap().unwrap();
            assert_eq!(owner_id, placeholder);
            assert_ne!(terminal.id(), parent_terminal.id());
            let pane_count = panes.pane_ids().count();
            let (again_id, again) = panes.prepare_restored_local_child(
                parent_id,
                parent_terminal.id(),
                &task,
                HashMap::new(),
                ctx,
            );
            assert_eq!(again_id, owner_id);
            assert!(again.unwrap().is_none());
            assert_eq!(panes.pane_ids().count(), pane_count);
            let history = BlocklistAIHistoryModel::as_ref(ctx);
            let owner = history.conversation(&owner_id).unwrap();
            assert!(!owner.is_remote_child());
            assert_eq!(owner.task_id(), Some(task.task_id));
            assert_eq!(owner.parent_conversation_id(), Some(parent_id));
            assert_eq!(
                owner.server_conversation_token().unwrap().as_str(),
                "existing-child-token"
            );
            assert_eq!(owner.last_event_sequence(), Some(19));
            assert_eq!(
                history.terminal_surface_id_for_conversation(&owner_id),
                Some(terminal.id())
            );
            assert_eq!(history.child_conversation_ids_of(&parent_id), &[owner_id]);
        });
    });
}

#[test]
fn restored_local_child_deferred_seed_preserves_execution_state() {
    use crate::ai::agent::RenderableAIError;
    use crate::ai::agent::conversation::LocalChildRestorationStatus;

    App::test((), |mut app| async move {
        initialize_app(&mut app);
        let panes = mock_pane_group(&mut app, Default::default());
        panes.update(&mut app, |panes, ctx| {
            let parent_pane = panes.focused_pane_id(ctx);
            let parent_terminal = panes.terminal_view_from_pane_id(parent_pane, ctx).unwrap();
            let parent_id = start_parent_conversation(panes, parent_pane, ctx);
            let parent_run = new_ambient_agent_task_id();
            let mut busy_task = ambient_agent_task_for_current_user(new_ambient_agent_task_id());
            busy_task.conversation_id = Some("child-token".into());
            let (busy_id, terminal) = panes.prepare_restored_local_child(
                parent_id,
                parent_terminal.id(),
                &busy_task,
                HashMap::new(),
                ctx,
            );
            let terminal = terminal.unwrap().unwrap();
            let failed_task = ambient_agent_task_for_current_user(new_ambient_agent_task_id());
            let (failed_id, result) = panes.prepare_restored_local_child(
                parent_id,
                parent_terminal.id(),
                &failed_task,
                HashMap::new(),
                ctx,
            );
            assert!(result.is_err());
            let mut sibling = ambient_agent_task_for_current_user(new_ambient_agent_task_id());
            sibling.state = AmbientAgentTaskState::InProgress;
            let sibling_id = restore_remote_child_conversation(
                panes,
                parent_pane,
                parent_id,
                sibling.task_id,
                ctx,
            );
            let previous_update = chrono::DateTime::parse_from_rfc3339("2026-10-01T00:00:00Z")
                .unwrap()
                .with_timezone(&Utc);
            sibling.updated_at = chrono::DateTime::parse_from_rfc3339("2026-10-02T00:00:00Z")
                .unwrap()
                .with_timezone(&Utc);
            BlocklistAIHistoryModel::handle(ctx).update(ctx, |history, ctx| {
                history
                    .conversation_mut(&busy_id)
                    .unwrap()
                    .set_local_child_restoration_status(LocalChildRestorationStatus::Restored);
                history.update_conversation_status(
                    terminal.id(),
                    busy_id,
                    ConversationStatus::InProgress,
                    ctx,
                );
                let failed = history.conversation_mut(&failed_id).unwrap();
                failed.set_local_child_restoration_status(LocalChildRestorationStatus::Error);
                failed.update_status_with_error(
                    ConversationStatus::Error,
                    Some(RenderableAIError::other("missing token", false)),
                    parent_terminal.id(),
                    ctx,
                );
                history
                    .conversation_mut(&sibling_id)
                    .unwrap()
                    .set_remote_run_updated_at(previous_update.with_timezone(&chrono::Local));
                history.update_conversation_status(
                    parent_terminal.id(),
                    sibling_id,
                    ConversationStatus::Success,
                    ctx,
                );
            });
            AgentConversationsModel::handle(ctx).update(ctx, |model, _| {
                model.insert_task_for_test(busy_task.clone());
                model.insert_task_for_test(failed_task.clone());
                model.insert_task_for_test(sibling.clone());
            });

            panes.finish_seed_child_conversations_from_task(
                parent_id,
                parent_run,
                Ok(vec![busy_task, failed_task, sibling.clone()]),
                ctx,
            );

            let history = BlocklistAIHistoryModel::as_ref(ctx);
            let busy = history.conversation(&busy_id).unwrap();
            assert_eq!(busy.status(), &ConversationStatus::InProgress);
            assert_eq!(
                busy.local_child_restoration_status(),
                Some(LocalChildRestorationStatus::Restored)
            );
            assert_eq!(
                history.terminal_surface_id_for_conversation(&busy_id),
                Some(terminal.id())
            );
            assert_eq!(busy.parent_conversation_id(), Some(parent_id));
            let failed = history.conversation(&failed_id).unwrap();
            assert_eq!(failed.status(), &ConversationStatus::Error);
            assert_eq!(
                failed.status_error_message().as_deref(),
                Some("missing token")
            );
            assert_eq!(
                failed.local_child_restoration_status(),
                Some(LocalChildRestorationStatus::Error)
            );
            assert!(!failed.is_local_child_execution_ready());
            assert_eq!(failed.parent_conversation_id(), Some(parent_id));
            let passive = history.conversation(&sibling_id).unwrap();
            assert!(passive.is_remote_child());
            assert_eq!(passive.status(), &ConversationStatus::InProgress);
            assert_eq!(
                passive.remote_run_updated_at(),
                Some(sibling.updated_at.with_timezone(&chrono::Local))
            );
        });
    });
}

#[test]
fn restored_local_child_subtree_setup_failure() {
    use std::sync::atomic::{AtomicBool, Ordering};

    use crate::ai::agent::conversation::LocalChildRestorationStatus;
    use crate::server::server_api::ai::MockAIClient;

    App::test((), |mut app| async move {
        initialize_app(&mut app);
        let mut client = MockAIClient::new();
        let reported = Arc::new(AtomicBool::new(false));
        client.expect_update_agent_task().times(1).returning({
            let reported = reported.clone();
            move |_, state, _, _, _, status, _, _| {
                assert_eq!(state, Some(warp_graphql::ai::AgentTaskState::Error));
                assert!(status.is_some());
                reported.store(true, Ordering::SeqCst);
                Ok(())
            }
        });
        let server = ServerApiProvider::new_for_test().get();
        let streamer = app.add_model(|ctx| {
            OrchestrationEventStreamer::new_with_clients_for_test(Arc::new(client), server, ctx)
        });
        let panes = mock_pane_group(&mut app, Default::default());
        panes.update(&mut app, |panes, ctx| {
            panes.passive_child_seeding_released = false;
            let pane = panes.focused_pane_id(ctx);
            let root_terminal = panes.terminal_view_from_pane_id(pane, ctx).unwrap();
            let root_id = start_parent_conversation(panes, pane, ctx);
            let root_run = new_ambient_agent_task_id();
            BlocklistAIHistoryModel::handle(ctx).update(ctx, |history, _| {
                history
                    .conversation_mut(&root_id)
                    .unwrap()
                    .set_task_id(root_run);
            });
            let mut child = ambient_agent_task_for_current_user(new_ambient_agent_task_id());
            let (child_id, failure) = panes.prepare_restored_local_child(
                root_id,
                root_terminal.id(),
                &child,
                HashMap::new(),
                ctx,
            );
            assert!(failure.is_err());
            streamer.update(ctx, |streamer, ctx| {
                streamer.fail_local_child_restoration(child_id, "missing token".into(), ctx)
            });
            child.conversation_id = Some("later-token".into());
            let (again_id, retry) = panes.prepare_restored_local_child(
                root_id,
                root_terminal.id(),
                &child,
                HashMap::new(),
                ctx,
            );
            assert_eq!(again_id, child_id);
            assert!(retry.unwrap().is_none());
            assert!(!panes.child_agent_panes.contains_key(&child_id));
            let mut grandchild = ambient_agent_task_for_current_user(new_ambient_agent_task_id());
            grandchild.conversation_id = Some("grandchild-token".into());
            let (grandchild_id, grandchild_terminal) = panes.prepare_restored_local_child(
                child_id,
                root_terminal.id(),
                &grandchild,
                HashMap::new(),
                ctx,
            );
            let grandchild_terminal = grandchild_terminal.unwrap().unwrap();
            let mut sibling = ambient_agent_task_for_current_user(new_ambient_agent_task_id());
            sibling.conversation_id = Some("sibling-token".into());
            let (sibling_id, sibling_terminal) = panes.prepare_restored_local_child(
                root_id,
                root_terminal.id(),
                &sibling,
                HashMap::new(),
                ctx,
            );
            let sibling_terminal = sibling_terminal.unwrap().unwrap();
            let pane_group_id = ctx.view_id();
            streamer.update(ctx, |streamer, ctx| {
                streamer.register_restored_local_child(
                    grandchild_id,
                    LocalChildRestorationTarget {
                        pane_group_id,
                        terminal_id: grandchild_terminal.id(),
                    },
                    ctx,
                );
                streamer.register_restored_local_child(
                    sibling_id,
                    LocalChildRestorationTarget {
                        pane_group_id,
                        terminal_id: sibling_terminal.id(),
                    },
                    ctx,
                );
                streamer.release_local_subtree_startup(&[child_id, grandchild_id, sibling_id], ctx);
            });
            panes.release_passive_child_seeding(ctx);

            let history = BlocklistAIHistoryModel::as_ref(ctx);
            let grandchild = history.conversation(&grandchild_id).unwrap();
            assert_eq!(grandchild.parent_conversation_id(), Some(child_id));
            assert_eq!(
                grandchild.parent_agent_id(),
                Some(child.task_id.to_string().as_str())
            );
            assert_eq!(
                grandchild.local_child_restoration_status(),
                Some(LocalChildRestorationStatus::Pending)
            );
            assert_eq!(
                history.conversation(&sibling_id).unwrap().status(),
                &ConversationStatus::Success
            );
            assert_eq!(
                history.conversation(&child_id).unwrap().status(),
                &ConversationStatus::Error
            );
            assert!(
                history
                    .conversation(&child_id)
                    .unwrap()
                    .status_error_message()
                    .unwrap()
                    .contains("missing token")
            );
            assert!(
                !history
                    .conversation(&child_id)
                    .unwrap()
                    .is_local_child_execution_ready()
            );
            assert!(!panes.child_agent_panes.contains_key(&child_id));
            assert!(panes.child_agent_panes.contains_key(&grandchild_id));
            assert!(panes.passive_child_seeding_released);
        });
        assert_eventually!(
            reported.load(Ordering::SeqCst),
            "intermediate setup Error was not reported"
        );
    });
}

#[test]
fn restored_local_child_subtree_message() {
    use crate::ai::agent::conversation::LocalChildRestorationStatus;
    use crate::server::server_api::ai::{
        AIClient, MockAIClient, ReadAgentMessageResponse, SendAgentMessageRequest,
    };

    App::test((), |mut app| async move {
        let child_run = new_ambient_agent_task_id();
        let grandchild_run = new_ambient_agent_task_id();
        let mut client = MockAIClient::new();
        client
            .expect_get_ai_conversation()
            .times(2)
            .returning(move |token| {
                let task_id = if token.as_str() == "child-token" {
                    child_run
                } else {
                    assert_eq!(token.as_str(), "grandchild-token");
                    grandchild_run
                };
                let mut metadata = test_server_conversation_metadata(Some(task_id));
                metadata.server_conversation_token = token;
                Ok((
                    warp_multi_agent_api::ConversationData {
                        tasks: vec![warp_multi_agent_api::Task {
                            id: "existing-root".into(),
                            ..Default::default()
                        }],
                        ..Default::default()
                    },
                    metadata,
                ))
            });
        client
            .expect_update_event_sequence_on_server()
            .returning(|_, _| Ok(()));
        initialize_app_with_streamer(&mut app, Vec::new(), Some(Arc::new(client)));
        let server_api = ServerApiProvider::new_for_test().get();
        let streamer = OrchestrationEventStreamer::handle(&app);
        let panes = mock_pane_group(&mut app, Default::default());
        let (child_id, child_terminal, grandchild_id, grandchild_terminal) =
            panes.update(&mut app, |panes, ctx| {
                panes.passive_child_seeding_released = false;
                let root_pane = panes.focused_pane_id(ctx);
                let root_terminal = panes.terminal_view_from_pane_id(root_pane, ctx).unwrap();
                let root_id = start_parent_conversation(panes, root_pane, ctx);
                BlocklistAIHistoryModel::handle(ctx).update(ctx, |history, _| {
                    history
                        .conversation_mut(&root_id)
                        .unwrap()
                        .set_task_id(new_ambient_agent_task_id());
                });
                let mut child = ambient_agent_task_for_current_user(child_run);
                child.conversation_id = Some("child-token".into());
                let (child_id, child_terminal) = panes.prepare_restored_local_child(
                    root_id,
                    root_terminal.id(),
                    &child,
                    HashMap::new(),
                    ctx,
                );
                let child_terminal = child_terminal.unwrap().unwrap();
                let mut grandchild = ambient_agent_task_for_current_user(grandchild_run);
                grandchild.conversation_id = Some("grandchild-token".into());
                grandchild.last_event_sequence = Some(23);
                let env = crate::ai::agent_sdk::task_env_vars(
                    Some(&grandchild_run),
                    Some(&child_run.to_string()),
                    warp_cli::agent::Harness::Oz,
                );
                let (grandchild_id, grandchild_terminal) = panes.prepare_restored_local_child(
                    child_id,
                    root_terminal.id(),
                    &grandchild,
                    env,
                    ctx,
                );
                let grandchild_terminal = grandchild_terminal.unwrap().unwrap();
                let pane_group_id = ctx.view_id();
                streamer.update(ctx, |streamer, ctx| {
                    streamer.register_restored_local_child(
                        child_id,
                        LocalChildRestorationTarget {
                            pane_group_id,
                            terminal_id: child_terminal.id(),
                        },
                        ctx,
                    );
                    streamer.register_restored_local_child(
                        grandchild_id,
                        LocalChildRestorationTarget {
                            pane_group_id,
                            terminal_id: grandchild_terminal.id(),
                        },
                        ctx,
                    );
                    streamer.release_local_subtree_startup(&[child_id, grandchild_id], ctx);
                    streamer.restore_local_child(child_id, ctx);
                });
                (child_id, child_terminal, grandchild_id, grandchild_terminal)
            });
        assert_eventually!(
            BlocklistAIHistoryModel::handle(&app).read(&app, |history, _| history
                .conversation(&child_id)
                .unwrap()
                .local_child_restoration_status()
                == Some(LocalChildRestorationStatus::Restored)),
            "intermediate parent did not hydrate"
        );
        BlocklistAIHistoryModel::handle(&app).read(&app, |history, _| {
            assert_eq!(
                history
                    .conversation(&grandchild_id)
                    .unwrap()
                    .local_child_restoration_status(),
                Some(LocalChildRestorationStatus::Pending)
            );
            assert_eq!(
                history.child_conversation_ids_of(&child_id),
                &[grandchild_id]
            );
        });
        let send = ChannelState::mock_server()
            .mock("POST", "/api/v1/agent/messages")
            .match_body(Matcher::PartialJson(serde_json::json!({
                "sender_run_id": child_run.to_string(), "to": [grandchild_run.to_string()]
            })))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"message_ids":["nested-message"]}"#)
            .expect(1)
            .create();
        server_api
            .send_agent_message(SendAgentMessageRequest {
                delegated_github_coauthor_user_uid: None,
                to: vec![grandchild_run.to_string()],
                subject: "continue".into(),
                body: "use your previous work".into(),
                sender_run_id: child_run.to_string(),
            })
            .await
            .unwrap();
        send.assert();
        let event = serde_json::json!({
            "event_type": "new_message", "run_id": grandchild_run.to_string(),
            "ref_id": "nested-message", "sequence": 24,
            "occurred_at": "2026-10-01T00:00:00Z"
        });
        let _task = ChannelState::mock_server()
            .mock(
                "GET",
                format!("/api/v1/agent/runs/{grandchild_run}").as_str(),
            )
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                serde_json::to_string(&ambient_agent_task_for_current_user(grandchild_run))
                    .unwrap(),
            )
            .create();
        let message = ChannelState::mock_server()
            .mock("POST", "/api/v1/agent/messages/nested-message/read")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                serde_json::to_string(&ReadAgentMessageResponse {
                    message_id: "nested-message".into(),
                    sender_run_id: child_run.to_string(),
                    subject: "continue".into(),
                    body: "use your previous work".into(),
                    sent_at: "2026-10-01T00:00:00Z".into(),
                    delivered_at: None,
                    read_at: None,
                })
                .unwrap(),
            )
            .expect(1)
            .create();
        let events = ChannelState::mock_server()
            .mock("GET", "/api/v1/agent/events/stream")
            .match_query(Matcher::Regex(format!(
                "run_ids.*{grandchild_run}.*since=23"
            )))
            .with_status(200)
            .with_header("content-type", "text/event-stream")
            .with_body(format!("data: {event}\n\n"))
            .expect_at_least(2)
            .create();

        assert_eventually!(1000 =>
            grandchild_terminal.read(&app, |terminal, ctx| terminal.ai_controller().as_ref(ctx).has_active_stream_for_conversation(grandchild_id, ctx)),
            "grandchild did not wake, hydrate, replay, and start its next request"
        );
        events.assert();
        message.assert();
        panes.update(&mut app, |panes, ctx| {
            let history = BlocklistAIHistoryModel::as_ref(ctx);
            let grandchild = history.conversation(&grandchild_id).unwrap();
            assert_eq!(grandchild.task_id(), Some(grandchild_run));
            assert_eq!(grandchild.parent_conversation_id(), Some(child_id));
            assert_eq!(grandchild.parent_agent_id(), Some(child_run.to_string().as_str()));
            assert_eq!(grandchild.server_conversation_token().unwrap().as_str(), "grandchild-token");
            assert_eq!(grandchild.local_child_restoration_status(), Some(LocalChildRestorationStatus::Restored));
            assert_eq!(grandchild.last_event_sequence(), Some(24));
            assert_eq!(grandchild.get_root_task_id().to_string(), "existing-root");
            let exchange = grandchild.root_task_exchanges().last().unwrap();
            assert!(exchange.input.iter().any(|input| matches!(input, crate::ai::agent::AIAgentInput::MessagesReceivedFromAgents { messages } if messages[0].sender_agent_id == child_run.to_string())));
            assert_eq!(history.conversation_id_for_agent_id(&child_run.to_string()), Some(child_id));
            assert_eq!(history.conversation_id_for_agent_id(&grandchild_run.to_string()), Some(grandchild_id));
            assert_eq!(history.child_conversation_ids_of(&child_id), &[grandchild_id]);
            assert_eq!(panes.child_agent_panes.len(), 2);
            assert_eq!(grandchild_terminal.as_ref(ctx).ai_controller().as_ref(ctx).get_ambient_agent_task_id(), Some(grandchild_run));
            assert_ne!(grandchild_terminal.id(), child_terminal.id());
        });
    });
}

fn initialize_app_with_history(app: &mut App, conversations: Vec<AgentConversation>) {
    initialize_app_with_streamer(app, conversations, None);
}

fn initialize_app_with_streamer(
    app: &mut App,
    conversations: Vec<AgentConversation>,
    ai_client: Option<Arc<dyn crate::server::server_api::ai::AIClient>>,
) {
    initialize_settings_for_tests(app);

    app.add_singleton_model(|_ctx| ServerApiProvider::new_for_test());
    // Disabled (`None`) IapManager so shared-session viewer code that reads the
    // singleton doesn't panic in tests; it is an inert no-op.
    app.add_singleton_model(|ctx| {
        IapManager::new(
            None,
            Box::new(|_| futures::FutureExt::boxed(futures::future::ready(None::<String>))),
            None,
            ctx,
        )
    });
    app.add_singleton_model(|ctx| ChangelogModel::new(ServerApiProvider::as_ref(ctx).get()));
    app.add_singleton_model(|_| AuthStateProvider::new_for_test());
    app.add_singleton_model(AppTelemetryContextProvider::new_context_provider);
    app.add_singleton_model(AuthManager::new_for_test);
    app.add_singleton_model(|_ctx| PtySpawner::new_for_test());
    app.add_singleton_model(|_| NetworkStatus::new());
    app.add_singleton_model(|_| SystemStats::new());
    app.add_singleton_model(SyncQueue::mock);
    app.add_singleton_model(CloudModel::mock);
    app.add_singleton_model(CloudEnvironmentCatalog::new);
    app.add_singleton_model(UserWorkspaces::default_mock);
    app.add_singleton_model(TeamTesterStatus::mock);
    app.add_singleton_model(TeamUpdateManager::mock);
    app.add_singleton_model(Listener::mock);
    app.add_singleton_model(UpdateManager::mock);

    // Initialize file-based MCP dependencies.
    app.add_singleton_model(|_| DetectedRepositories::default());
    app.add_singleton_model(HomeDirectoryWatcher::new_for_test);
    app.add_singleton_model(DirectoryWatcher::new);
    app.add_singleton_model(WarpManagedPathsWatcher::new_for_testing);
    app.add_singleton_model(FileMCPWatcher::new);
    app.add_singleton_model(|_| FileBasedMCPManager::default());

    app.add_singleton_model(|_| TemplatableMCPServerManager::default());
    app.add_singleton_model(|_ctx| UserProfiles::new(Vec::new()));
    app.add_singleton_model(|_| Appearance::mock());
    app.add_singleton_model(PrivacySettings::mock);
    app.add_singleton_model(|_ctx| SyncedInputState::mock());
    app.add_singleton_model(LocalWorkflows::new);
    app.add_singleton_model(|_| Prompt::mock());
    app.add_singleton_model(|_| ResizableData::default());
    app.add_singleton_model(NotebookManager::mock);
    app.add_singleton_model(shared_session::manager::Manager::new);
    app.add_singleton_model(|_| ActiveSession::default());
    let global_resources = GlobalResourceHandles::mock(app);
    app.add_singleton_model(|_| GlobalResourceHandlesProvider::new(global_resources.clone()));
    app.add_singleton_model(|_| KeybindingChangedNotifier::new());
    app.add_singleton_model(NotebookKeybindings::new);
    app.add_singleton_model(TerminalKeybindings::new);
    app.add_singleton_model(move |_| BlocklistAIHistoryModel::new(vec![], vec![], &conversations));
    // QueuedQueryModel subscribes to history events; register after the
    // history model is in place.
    app.add_singleton_model(QueuedQueryModel::new);
    // Pill bar model subscribes to history events; register after the
    // history model is in place.
    app.add_singleton_model(|ctx| {
        crate::ai::blocklist::agent_view::orchestration_pill_bar_model::OrchestrationPillBarModel::new(
            Default::default(),
            ctx,
        )
    });
    app.add_singleton_model(|_| CLIAgentSessionsModel::new());
    app.add_singleton_model(OrchestrationEventService::new);
    app.add_singleton_model(
        crate::terminal::view::inline_banner::ByoLlmAuthBannerSessionState::new,
    );
    app.add_singleton_model(LocalAgentTaskSyncModel::new);
    app.add_singleton_model(
        crate::ai::blocklist::pending_cli_harness_prompt_queue::PendingCliHarnessPromptQueue::new,
    );
    app.add_singleton_model(|ctx| match ai_client {
        Some(client) => OrchestrationEventStreamer::new_with_clients_for_test(
            client,
            ServerApiProvider::as_ref(ctx).get(),
            ctx,
        ),
        None => OrchestrationEventStreamer::new(ctx),
    });
    app.add_singleton_model(|_| ActiveAgentViewsModel::new());
    app.add_singleton_model(crate::ai::blocklist::BlocklistAIPermissions::new);
    app.add_singleton_model(AgentNotificationsModel::new);
    app.add_singleton_model(|ctx| {
        AIExecutionProfilesModel::new(&crate::LaunchMode::new_for_unit_test(), ctx)
    });
    app.add_singleton_model(|ctx| {
        AIRequestUsageModel::new_for_test(ServerApiProvider::as_ref(ctx).get_ai_client(), ctx)
    });
    app.add_singleton_model(SessionPermissionsManager::new);
    app.add_singleton_model(LLMPreferences::new);
    app.add_singleton_model(HarnessAvailabilityModel::new);
    #[cfg(feature = "voice_input")]
    app.add_singleton_model(voice_input::VoiceInput::new);
    #[cfg(feature = "local_fs")]
    app.add_singleton_model(RepoMetadataModel::new);
    app.add_singleton_model(SkillManager::new);
    app.add_singleton_model(FileSearchModel::new);
    app.add_singleton_model(|_| crate::code_review::git_repo_model::GitRepoModels::new());
    app.add_singleton_model(RepoOutlines::new_for_test);
    crate::terminal::available_shells::register(app);
    app.update(experiments::init);
    AltScreenReporting::register(app);
    app.add_singleton_model(|ctx| {
        CodebaseIndexManager::new_for_test(ServerApiProvider::as_ref(ctx).get(), ctx)
    });
    app.add_singleton_model(|ctx| PersistedWorkspace::new(vec![], HashMap::new(), None, ctx));
    app.add_singleton_model(|_| ProjectContextModel::default());
    app.add_singleton_model(|ctx| crate::ai::agent_tips::AITipModel::new_for_agent_tips(ctx));
    app.add_singleton_model(|_| RestoredAgentConversations::new_seeded(vec![]));
    app.add_singleton_model(OneTimeModalModel::new);
    app.add_singleton_model(|_| WorkspaceRegistry::new());
    app.add_singleton_model(UndoCloseStack::new);
    app.add_singleton_model(|_| IgnoredSuggestionsModel::new(vec![]));
    app.add_singleton_model(|_| PricingInfoModel::new());
    app.add_singleton_model(crate::ai::pricing_promotion::PricingPromotionState::new);
    app.add_singleton_model(AIDocumentModel::new);
    app.add_singleton_model(|_| History::new(vec![]));
    app.add_singleton_model(|_| GitHubAuthNotifier::new());
    app.add_singleton_model(AgentConversationsModel::new);
    app.add_singleton_model(::remote_server::manager::RemoteServerManager::new);
}

struct MockOptions {
    layout: PanesLayout,
    window_bounds: WindowBounds,
}

impl Default for MockOptions {
    fn default() -> Self {
        Self {
            layout: Default::default(),
            window_bounds: WindowBounds::ExactPosition(RectF::new(
                Vector2F::zero(),
                Vector2F::new(1024., 768.),
            )),
        }
    }
}

fn mock_pane_group(app: &mut App, options: MockOptions) -> ViewHandle<PaneGroup> {
    let tips_model = app.add_model(|_| TipsCompleted::default());
    let (_, pane_group) =
        app.add_window_with_bounds(WindowStyle::NotStealFocus, options.window_bounds, |ctx| {
            let user_default_shell_changed_banner_dismissal_model_handle =
                ctx.add_model(|_| BannerState::default());
            let block_lists = Arc::new(HashMap::new());
            PaneGroup::new_with_panes_layout(
                tips_model,
                user_default_shell_changed_banner_dismissal_model_handle,
                ServerApiProvider::as_ref(ctx).get(),
                options.layout,
                block_lists,
                None,
                ctx,
            )
        });
    pane_group
}

fn get_newly_created_pane_id(panes: &PaneGroup, existing_ids: &[PaneId]) -> PaneId {
    panes
        .pane_ids()
        .find(|id| !existing_ids.contains(id))
        .unwrap()
}

fn split_pane_state(panes: &PaneGroup, pane_id: PaneId, ctx: &AppContext) -> SplitPaneState {
    panes
        .focus_state_handle()
        .as_ref(ctx)
        .split_pane_state_for(pane_id)
}

fn is_active_session(panes: &PaneGroup, pane_id: PaneId, ctx: &AppContext) -> bool {
    panes.active_session_id(ctx).map(Into::into) == Some(pane_id)
}

fn new_notebook(ctx: &mut ViewContext<PaneGroup>) -> ViewHandle<NotebookView> {
    ctx.add_typed_action_view(NotebookView::new)
}

fn new_ambient_agent_task_id() -> AmbientAgentTaskId {
    Uuid::new_v4().to_string().parse().unwrap()
}
#[test]
fn local_child_dispatch_fails_after_window_team_change() {
    App::test((), |mut app| async move {
        initialize_app(&mut app);
        app.read(|ctx| {
            ServerApiProvider::as_ref(ctx)
                .get()
                .set_ambient_workload_token_for_test("test-workload-token".to_string(), None);
        });
        let team_a_uid: ServerId = 7.into();
        let team_b_uid: ServerId = 8.into();
        let team_a_default_model_id = "team-a-default";
        let team_a_profile_model_id = "team-a-profile";
        let mut team_a =
            Team::from_local_cache(team_a_uid, "team-a".to_string(), None, None, None, None);
        team_a.feature_model_choice = ModelsByFeature {
            agent_mode: AvailableLLMs::new(
                team_a_default_model_id.into(),
                vec![
                    LLMInfo::new_for_test(team_a_default_model_id),
                    LLMInfo::new_for_test(team_a_profile_model_id),
                ],
                None,
            )
            .unwrap(),
            ..Default::default()
        };
        let mut team_b =
            Team::from_local_cache(team_b_uid, "team-b".to_string(), None, None, None, None);
        team_b.feature_model_choice = ModelsByFeature {
            agent_mode: AvailableLLMs::new(
                "team-b-only".into(),
                vec![LLMInfo::new_for_test("team-b-only")],
                None,
            )
            .unwrap(),
            ..Default::default()
        };
        let workspace = Workspace::from_local_cache(
            "workspace_uid123456789".to_string().into(),
            "workspace".to_string(),
            Some(vec![team_a, team_b]),
            None,
        );
        let workspace_uid = workspace.uid;
        UserWorkspaces::handle(&app).update(&mut app, |workspaces, ctx| {
            workspaces.update_workspaces(vec![workspace], ctx);
            workspaces.set_current_workspace_uid(workspace_uid, ctx);
        });

        let pane_group = mock_pane_group(&mut app, Default::default());
        let window_id = app.read(|ctx| pane_group.window_id(ctx));
        UserWorkspaces::handle(&app).update(&mut app, |workspaces, ctx| {
            workspaces.set_team_for_window(window_id, team_a_uid, ctx);
        });
        let request_team_scope = app.read(|ctx| {
            RequestTeamScope::from_scope(
                &UserWorkspaces::as_ref(ctx).team_context_for_window(window_id),
            )
        });
        let (terminal_view, parent_conversation_id) = pane_group.update(&mut app, |panes, ctx| {
            let parent_pane_id = panes.focused_pane_id(ctx);
            let terminal_view = panes
                .terminal_view_from_pane_id(parent_pane_id, ctx)
                .unwrap();
            let team_a_scope = UserWorkspaces::as_ref(ctx).team_context_for_operation(ctx);
            LLMPreferences::handle(ctx).update(ctx, |preferences, ctx| {
                assert!(preferences.update_active_profile_base_model(
                    &LLMId::from(team_a_profile_model_id),
                    Some(terminal_view.id()),
                    ctx,
                ));
                preferences.set_agent_mode_llm_override(
                    &team_a_scope,
                    terminal_view.id(),
                    LLMId::from(team_a_default_model_id),
                    ctx,
                );
            });
            (
                terminal_view,
                start_parent_conversation(panes, parent_pane_id, ctx),
            )
        });

        let team_a_header = team_a_uid.to_string();
        let request_mock = {
            let mut server = warp_core::channel::ChannelState::mock_server();
            server
                .mock("POST", "/graphql/v2")
                .match_query(Matcher::UrlEncoded(
                    "op".to_string(),
                    "CreateAgentTask".to_string(),
                ))
                .match_header(TEAM_UID_HEADER, team_a_header.as_str())
                .with_status(200)
                .with_body(
                    r#"{"data":{"createAgentTask":{"__typename":"CreateAgentTaskOutput","responseContext":{"serverVersion":null},"taskId":"550e8400-e29b-41d4-a716-446655440000"}}}"#,
                )
                .expect(0)
                .create()
        };
        app.update(|ctx| {
            UserWorkspaces::handle(ctx).update(ctx, |workspaces, ctx| {
                workspaces.switch_window_to_team(window_id, team_b_uid, ctx);
            });
        });

        pane_group.update(&mut app, |_, ctx| {
            terminal_view.update(ctx, |_, ctx| {
                ctx.emit(TerminalViewEvent::StartAgentConversation(
                    StartAgentRequest {
                        delegated_github_coauthor_user_uid: None,
                        metadata: Default::default(),
                        id: Default::default(),
                        name: "local-child".to_string(),
                        prompt: "work".to_string(),
                        execution_mode: StartAgentExecutionMode::Local {
                            harness_type: None,
                            model_id: None,
                        },
                        lifecycle_subscription: None,
                        parent_conversation_id,
                        parent_run_id: Some("parent-run".to_string()),
                        request_team_scope,
                    },
                ));
            });
        });
        request_mock.assert();
        pane_group.read(&app, |_, ctx| {
            let history = BlocklistAIHistoryModel::as_ref(ctx);
            let [child_conversation_id] =
                history.child_conversation_ids_of(&parent_conversation_id)
            else {
                panic!("expected one failed child conversation");
            };
            let child = history
                .conversation(child_conversation_id)
                .expect("failed child conversation should exist");
            assert_eq!(child.status(), &ConversationStatus::Error);
            assert_eq!(
                child.status_error_message().as_deref(),
                Some(TEAM_CHANGED_DURING_CHILD_LAUNCH_ERROR)
            );
        });
    });
}

fn ambient_agent_task_for_current_user(task_id: AmbientAgentTaskId) -> AmbientAgentTask {
    let now = Utc::now();
    AmbientAgentTask {
        task_id,
        parent_run_id: None,
        title: "Owned task".to_string(),
        state: AmbientAgentTaskState::Succeeded,
        prompt: "test".to_string(),
        created_at: now,
        started_at: Some(now),
        updated_at: now,
        run_time: Some("PT1S".parse().unwrap()),
        status_message: None,
        source: Some(AgentSource::CloudMode),
        execution_location: None,
        session_id: None,
        session_link: None,
        executor: None,
        creator: Some(TaskPrincipalInfo {
            creator_type: "USER".to_string(),
            uid: TEST_USER_UID.to_string(),
            display_name: None,
        }),
        conversation_id: None,
        request_usage: None,
        is_sandbox_running: false,
        agent_config_snapshot: None,
        artifacts: vec![],
        last_event_sequence: None,
        children: vec![],
        debug_agent_available: false,
        scope: None,
    }
}

/// Builds an *attachable* ambient task (InProgress + running sandbox +
/// parseable session id) so the unified child-pane dispatch resolves to
/// `AttachLive`.
fn attachable_ambient_agent_task(task_id: AmbientAgentTaskId) -> AmbientAgentTask {
    let mut task = ambient_agent_task_for_current_user(task_id);
    task.state = AmbientAgentTaskState::InProgress;
    task.is_sandbox_running = true;
    task.session_id = Some("22222222-2222-2222-2222-222222222222".to_string());
    task
}

fn mock_server_metadata() -> ServerMetadata {
    ServerMetadata {
        uid: ServerId::default(),
        revision: Revision::now(),
        metadata_last_updated_ts: Utc::now().into(),
        trashed_ts: None,
        folder_id: None,
        is_welcome_object: false,
        creator_uid: None,
        last_editor_uid: None,
        current_editor_uid: None,
    }
}

fn mock_server_permissions() -> ServerPermissions {
    ServerPermissions {
        space: Owner::mock_current_user(),
        guests: Vec::new(),
        anyone_link_sharing: None,
        permissions_last_updated_ts: Utc::now().into(),
    }
}

fn test_server_conversation_metadata(
    task_id: Option<AmbientAgentTaskId>,
) -> ServerAIConversationMetadata {
    ServerAIConversationMetadata {
        title: "Restored cloud conversation".to_string(),
        working_directory: None,
        harness: AIAgentHarness::Oz,
        usage: ConversationUsageMetadata {
            was_summarized: false,
            context_window_usage: 0.0,
            credits_spent: 0.0,
            platform_credits_spent: 0.0,
            total_billed_cost_in_cents: None,
            credits_spent_for_last_block: None,
            charged_usage_for_last_block: None,
            total_charged_usage: None,
            token_usage: vec![],
            tool_usage_metadata: Default::default(),
            context_window_segments: Vec::new(),
        },
        metadata: mock_server_metadata(),
        creator: None,
        permissions: mock_server_permissions(),
        ambient_agent_task_id: task_id,
        server_conversation_token: ServerConversationToken::new("test-server-token".to_string()),
        artifacts: Vec::new(),
    }
}

fn cloud_conversation_with_ambient_task(task_id: AmbientAgentTaskId) -> CloudConversationData {
    let mut conversation = AIConversation::new(false, false);
    conversation.set_task_id(task_id);
    conversation.set_server_metadata(test_server_conversation_metadata(Some(task_id)));
    CloudConversationData::Oz(Box::new(conversation))
}

fn start_parent_conversation(
    panes: &PaneGroup,
    parent_pane_id: PaneId,
    ctx: &mut ViewContext<PaneGroup>,
) -> AIConversationId {
    let parent_terminal_view_id = panes
        .terminal_view_from_pane_id(parent_pane_id, ctx)
        .expect("parent pane should have a terminal view")
        .id();
    start_parent_conversation_for_terminal_view(parent_terminal_view_id, ctx)
}

fn start_parent_conversation_for_terminal_view(
    terminal_view_id: EntityId,
    ctx: &mut ViewContext<PaneGroup>,
) -> AIConversationId {
    BlocklistAIHistoryModel::handle(ctx).update(ctx, |history_model, ctx| {
        history_model.start_new_conversation(terminal_view_id, false, false, false, ctx)
    })
}
fn restore_conversation_for_terminal_view(
    terminal_view_id: EntityId,
    conversation: AIConversation,
    ctx: &mut ViewContext<PaneGroup>,
) -> AIConversationId {
    let conversation_id = conversation.id();

    BlocklistAIHistoryModel::handle(ctx).update(ctx, |history_model, ctx| {
        history_model.restore_conversations(terminal_view_id, vec![conversation], ctx);
    });

    conversation_id
}

fn restore_child_conversation_for_terminal_view(
    terminal_view_id: EntityId,
    parent_conversation_id: AIConversationId,
    ctx: &mut ViewContext<PaneGroup>,
) -> AIConversationId {
    let mut child_conversation = AIConversation::new(false, false);
    child_conversation.set_parent_conversation_id(parent_conversation_id);
    restore_conversation_for_terminal_view(terminal_view_id, child_conversation, ctx)
}

fn restore_child_conversation_with_task_context_for_terminal_view(
    terminal_view_id: EntityId,
    parent_conversation_id: AIConversationId,
    task_id: AmbientAgentTaskId,
    ctx: &mut ViewContext<PaneGroup>,
) -> AIConversationId {
    let mut child_conversation = AIConversation::new(false, false);
    child_conversation.set_parent_conversation_id(parent_conversation_id);
    child_conversation.set_task_id(task_id);
    restore_conversation_for_terminal_view(terminal_view_id, child_conversation, ctx)
}

fn restore_remote_child_conversation_for_terminal_view(
    terminal_view_id: EntityId,
    parent_conversation_id: AIConversationId,
    task_id: AmbientAgentTaskId,
    ctx: &mut ViewContext<PaneGroup>,
) -> AIConversationId {
    let mut child_conversation = AIConversation::new(false, false);
    child_conversation.set_parent_conversation_id(parent_conversation_id);
    child_conversation.set_task_id(task_id);
    child_conversation.mark_as_remote_child();
    restore_conversation_for_terminal_view(terminal_view_id, child_conversation, ctx)
}
fn restore_child_conversation(
    panes: &PaneGroup,
    pane_id: PaneId,
    parent_conversation_id: AIConversationId,
    ctx: &mut ViewContext<PaneGroup>,
) -> AIConversationId {
    let terminal_view_id = panes
        .terminal_view_from_pane_id(pane_id, ctx)
        .expect("child pane should have a terminal view")
        .id();
    restore_child_conversation_for_terminal_view(terminal_view_id, parent_conversation_id, ctx)
}

fn restore_child_conversation_with_task_context(
    panes: &PaneGroup,
    pane_id: PaneId,
    parent_conversation_id: AIConversationId,
    task_id: AmbientAgentTaskId,
    ctx: &mut ViewContext<PaneGroup>,
) -> AIConversationId {
    let terminal_view_id = panes
        .terminal_view_from_pane_id(pane_id, ctx)
        .expect("child pane should have a terminal view")
        .id();
    restore_child_conversation_with_task_context_for_terminal_view(
        terminal_view_id,
        parent_conversation_id,
        task_id,
        ctx,
    )
}

fn restore_remote_child_conversation(
    panes: &PaneGroup,
    pane_id: PaneId,
    parent_conversation_id: AIConversationId,
    task_id: AmbientAgentTaskId,
    ctx: &mut ViewContext<PaneGroup>,
) -> AIConversationId {
    let terminal_view_id = panes
        .terminal_view_from_pane_id(pane_id, ctx)
        .expect("child pane should have a terminal view")
        .id();
    restore_remote_child_conversation_for_terminal_view(
        terminal_view_id,
        parent_conversation_id,
        task_id,
        ctx,
    )
}

fn enter_agent_view_for_conversation(
    panes: &PaneGroup,
    pane_id: PaneId,
    conversation_id: AIConversationId,
    ctx: &mut ViewContext<PaneGroup>,
) {
    panes
        .terminal_view_from_pane_id(pane_id, ctx)
        .expect("pane should have a terminal view")
        .update(ctx, |terminal_view, ctx| {
            terminal_view.enter_agent_view_for_conversation(
                None,
                AgentViewEntryOrigin::RestoreExistingConversation,
                conversation_id,
                ctx,
            );
        });
}

fn create_already_fullscreen_parent_pane_data(
    panes: &PaneGroup,
    ctx: &mut ViewContext<PaneGroup>,
) -> (TerminalPane, PaneId, AIConversationId) {
    let (pane_data, terminal_view) = panes.create_terminal_pane_data(
        None,
        HashMap::new(),
        IsSharedSessionCreator::No,
        None,
        None,
        ctx,
    );
    let pane_id = pane_data.terminal_pane_id().into();
    let parent_conversation_id =
        start_parent_conversation_for_terminal_view(terminal_view.id(), ctx);
    let child_conversation_id = restore_child_conversation_for_terminal_view(
        terminal_view.id(),
        parent_conversation_id,
        ctx,
    );

    terminal_view.update(ctx, |terminal_view, ctx| {
        terminal_view.enter_agent_view_for_conversation(
            None,
            AgentViewEntryOrigin::RestoreExistingConversation,
            parent_conversation_id,
            ctx,
        );
    });

    (pane_data, pane_id, child_conversation_id)
}

fn request_ambient_agent_task_id_for_hidden_child(
    panes: &PaneGroup,
    child_pane_id: PaneId,
    ctx: &mut ViewContext<PaneGroup>,
) -> Option<AmbientAgentTaskId> {
    let terminal_view = panes
        .terminal_view_from_pane_id(child_pane_id, ctx)
        .expect("child pane should have a terminal view");
    let ai_controller = terminal_view.as_ref(ctx).ai_controller().clone();

    ai_controller.update(ctx, |controller, _| controller.get_ambient_agent_task_id())
}

fn ambient_child_session_state(
    panes: &PaneGroup,
    child_pane_id: PaneId,
    ctx: &mut ViewContext<PaneGroup>,
) -> (Option<AmbientAgentTaskId>, bool, Option<AIConversationId>) {
    let terminal_view = panes
        .terminal_view_from_pane_id(child_pane_id, ctx)
        .expect("child pane should have a terminal view");
    let terminal_view_ref = terminal_view.as_ref(ctx);
    let active_conversation_id = terminal_view_ref.active_conversation_id(ctx);
    let ambient_model = terminal_view_ref
        .ambient_agent_view_model()
        .expect("child pane should have an ambient agent model")
        .as_ref(ctx);

    (
        ambient_model.task_id(),
        ambient_model.is_agent_running(),
        active_conversation_id,
    )
}

struct PreAttachReturnsFalsePane {
    pane_id: PaneId,
    pane_configuration: ModelHandle<PaneConfiguration>,
}

impl PreAttachReturnsFalsePane {
    fn new(ctx: &mut ViewContext<PaneGroup>) -> Self {
        Self {
            pane_id: PaneId::dummy_pane_id(),
            pane_configuration: ctx.add_model(|_ctx| PaneConfiguration::new("")),
        }
    }
}

impl pane::PaneContent for PreAttachReturnsFalsePane {
    fn id(&self) -> PaneId {
        self.pane_id
    }

    fn pre_attach(&self, _group: &PaneGroup, _ctx: &mut ViewContext<PaneGroup>) -> bool {
        false
    }

    fn attach(
        &self,
        _group: &PaneGroup,
        _focus_handle: focus_state::PaneFocusHandle,
        _ctx: &mut ViewContext<PaneGroup>,
    ) {
    }

    fn detach(
        &self,
        _group: &PaneGroup,
        _detach_type: pane::DetachType,
        _ctx: &mut ViewContext<PaneGroup>,
    ) {
    }

    fn snapshot(&self, _app: &AppContext) -> LeafContents {
        LeafContents::GetStarted
    }

    fn has_application_focus(&self, _ctx: &mut ViewContext<PaneGroup>) -> bool {
        false
    }

    fn focus(&self, _ctx: &mut ViewContext<PaneGroup>) {}

    fn shareable_link(
        &self,
        _ctx: &mut ViewContext<PaneGroup>,
    ) -> Result<pane::ShareableLink, pane::ShareableLinkError> {
        Ok(pane::ShareableLink::Base)
    }

    fn pane_configuration(&self) -> ModelHandle<PaneConfiguration> {
        self.pane_configuration.clone()
    }

    fn is_pane_being_dragged(&self, _ctx: &AppContext) -> bool {
        false
    }
}

// TODO: This test is commented out for now until we can fix it. It is flaky and sometimes hangs, causing the CI to cancel.
// #[test]
// #[allow(clippy::clone_on_copy)]
// fn test_pane_history() {
//     App::test((), |mut app| async move {
//         let pane_group = mock_pane_group(&mut app, platform);

//         pane_group.update(&mut app, |panes, ctx| {
//             let mut entity_ids: Vec<EntityId> =
//                 panes.view_id_to_session_data.keys().cloned().collect();

//             let first_entity_id = entity_ids.get(0).unwrap().clone();

//             // Add pane Left.
//             panes.add_pane(Direction::Left, ctx);
//             entity_ids = panes.view_id_to_session_data.keys().cloned().collect();
//             entity_ids.retain(|x| *x != first_entity_id);
//             let second_entity_id = entity_ids.get(0).unwrap().clone();
//             // Add pane Up.
//             panes.add_pane(Direction::Up, ctx);
//             entity_ids = panes.view_id_to_session_data.keys().cloned().collect();
//             entity_ids.retain(|x| *x != first_entity_id && *x != second_entity_id);
//             let third_entity_id = entity_ids.get(0).unwrap().clone();

//             assert!(panes.prev_session_id(third_entity_id).unwrap() == second_entity_id);
//         })
//     });
// }

#[test]
#[allow(clippy::clone_on_copy)]
fn test_pane_focus_on_close() {
    App::test((), |mut app| async move {
        initialize_app(&mut app);
        let pane_group = mock_pane_group(&mut app, Default::default());

        pane_group.update(&mut app, |panes, ctx| {
            let first_pane_id = get_newly_created_pane_id(panes, &[]);

            // Add pane Left.
            panes.add_terminal_pane(Direction::Left, None, ctx);
            let second_pane_id = get_newly_created_pane_id(panes, &[first_pane_id]);

            assert!(panes.prev_pane_id(second_pane_id).unwrap() == first_pane_id);

            // Add pane Up.
            panes.add_terminal_pane(Direction::Up, None, ctx);
            let third_pane_id = get_newly_created_pane_id(panes, &[first_pane_id, second_pane_id]);

            // Close the third pane and check that the second pane opened is now focused.
            panes.close_pane(third_pane_id, ctx);
            assert_eq!(second_pane_id, panes.focused_pane_id(ctx));
        })
    });
}

#[test]
fn test_insert_hidden_child_agent_pane_keeps_focus_and_active_session() {
    App::test((), |mut app| async move {
        initialize_app(&mut app);
        let pane_group = mock_pane_group(&mut app, Default::default());

        pane_group.update(&mut app, |panes, ctx| {
            let parent_pane_id = get_newly_created_pane_id(panes, &[]);
            let initial_tree_pane_count = panes.pane_count();
            let initial_content_pane_count = panes.pane_ids().count();
            let initial_visible_count = panes.visible_pane_count();
            let initial_active_session = panes.active_session_id(ctx);

            let child_pane_id = panes.insert_terminal_pane_hidden_for_child_agent(
                parent_pane_id,
                HashMap::new(),
                IsSharedSessionCreator::No,
                ctx,
            );

            assert_eq!(panes.pane_count(), initial_tree_pane_count);
            assert_eq!(panes.pane_ids().count(), initial_content_pane_count + 1);
            assert_eq!(panes.terminal_pane_ids().count(), 2);
            assert_eq!(panes.visible_pane_count(), initial_visible_count);
            assert!(panes.has_pane_id(child_pane_id.into()));
            assert!(!panes.panes.is_pane_in_tree(child_pane_id.into()));

            // The new child pane should remain off-tree and not affect visible ordering.
            assert_eq!(panes.pane_id_by_index(0), Some(parent_pane_id));
            assert_eq!(panes.pane_id_by_index(1), None);
            let visible_terminal_views = panes.visible_terminal_views(ctx);
            assert_eq!(visible_terminal_views.len(), 1);
            assert_eq!(
                visible_terminal_views[0].id(),
                panes
                    .terminal_view_from_pane_id(parent_pane_id, ctx)
                    .unwrap()
                    .id()
            );

            // Creating a hidden child pane should not steal focus or active session.
            assert_eq!(panes.focused_pane_id(ctx), parent_pane_id);
            assert_eq!(panes.active_session_id(ctx), initial_active_session);
        });
    });
}

#[test]
fn test_swapping_to_child_agent_from_maximized_pane_keeps_maximized_state() {
    App::test((), |mut app| async move {
        initialize_app(&mut app);
        let pane_group = mock_pane_group(&mut app, Default::default());

        pane_group.update(&mut app, |panes, ctx| {
            let parent_pane_id = get_newly_created_pane_id(panes, &[]);
            panes.add_terminal_pane(Direction::Right, None, ctx);
            panes.focus_pane(parent_pane_id, true, ctx);

            let parent_conversation_id = start_parent_conversation(panes, parent_pane_id, ctx);
            let team_context = UserWorkspaces::as_ref(ctx).team_context_for_operation(ctx);
            let child = create_hidden_child_agent_conversation(
                panes,
                HiddenChildAgentConversationRequest {
                    parent_pane_id,
                    name: "Agent 1".to_string(),
                    parent_conversation_id,
                    orchestration_harness: None,
                    env_vars: HashMap::new(),
                    task_context: None,
                    is_shared_session_creator: IsSharedSessionCreator::No,
                },
                &team_context,
                ctx,
            )
            .expect("fresh hidden child conversation should be created");
            let child_pane_id = panes
                .child_agent_panes
                .get(&child.conversation_id)
                .copied()
                .expect("fresh hidden child pane should be tracked");

            panes.toggle_maximize_pane(ctx);
            assert!(panes.is_focused_pane_maximized(ctx));

            panes.swap_active_pane_to_conversation(parent_pane_id, child.conversation_id, ctx);

            assert_eq!(panes.focused_pane_id(ctx), child_pane_id);
            assert!(panes.is_focused_pane_maximized(ctx));
            assert_eq!(
                split_pane_state(panes, child_pane_id, ctx),
                SplitPaneState::InSplitPane(PaneState::Maximized),
            );
        });
    });
}
#[test]
fn test_insert_hidden_ambient_child_agent_pane_suppresses_details_auto_open() {
    App::test((), |mut app| async move {
        initialize_app(&mut app);
        let pane_group = mock_pane_group(&mut app, Default::default());

        pane_group.update(&mut app, |panes, ctx| {
            let parent_pane_id = get_newly_created_pane_id(panes, &[]);
            let child_pane_id =
                panes.insert_ambient_agent_pane_hidden_for_child_agent(parent_pane_id, ctx);

            let terminal_view = panes
                .terminal_view_from_pane_id(child_pane_id, ctx)
                .expect("hidden ambient child pane should have a terminal view");
            assert!(
                terminal_view
                    .as_ref(ctx)
                    .is_initial_conversation_details_panel_auto_open_suppressed_for_test(),
                "hidden ambient child panes opened from the parent orchestration UI should not \
                 auto-open details during environment setup or session readiness"
            );
        });
    });
}
#[test]
fn test_hidden_child_creation_applies_ambient_task_id_to_controller() {
    App::test((), |mut app| async move {
        initialize_app(&mut app);
        let pane_group = mock_pane_group(&mut app, Default::default());

        pane_group.update(&mut app, |panes, ctx| {
            let parent_pane_id = get_newly_created_pane_id(panes, &[]);
            let parent_conversation_id = start_parent_conversation(panes, parent_pane_id, ctx);
            let task_id = new_ambient_agent_task_id();
            let team_context = UserWorkspaces::as_ref(ctx).team_context_for_operation(ctx);

            let child = create_hidden_child_agent_conversation(
                panes,
                HiddenChildAgentConversationRequest {
                    parent_pane_id,
                    name: "Agent 1".to_string(),
                    parent_conversation_id,
                    orchestration_harness: None,
                    env_vars: HashMap::new(),
                    task_context: Some(HiddenChildAgentTaskContext {
                        task_id,
                        working_dir: None,
                    }),
                    is_shared_session_creator: IsSharedSessionCreator::No,
                },
                &team_context,
                ctx,
            )
            .expect("fresh hidden child conversation should be created");

            let child_pane_id = panes
                .child_agent_panes
                .get(&child.conversation_id)
                .copied()
                .expect("fresh hidden child pane should be tracked");

            assert_eq!(
                request_ambient_agent_task_id_for_hidden_child(panes, child_pane_id, ctx,),
                Some(task_id)
            );
        });
    });
}

#[test]
fn test_restored_hidden_child_pane_reapplies_ambient_task_id_to_controller() {
    App::test((), |mut app| async move {
        initialize_app(&mut app);
        let pane_group = mock_pane_group(&mut app, Default::default());

        pane_group.update(&mut app, |panes, ctx| {
            let parent_pane_id = get_newly_created_pane_id(panes, &[]);
            let parent_conversation_id = start_parent_conversation(panes, parent_pane_id, ctx);
            let task_id = new_ambient_agent_task_id();

            let mut child_conversation = AIConversation::new(false, false);
            child_conversation.set_parent_conversation_id(parent_conversation_id);
            child_conversation.set_task_id(task_id);
            let child_conversation_id = child_conversation.id();

            panes.create_hidden_child_agent_pane(child_conversation, parent_pane_id, ctx);

            let child_pane_id = panes
                .child_agent_panes
                .get(&child_conversation_id)
                .copied()
                .expect("restored hidden child pane should be tracked");

            assert_eq!(
                request_ambient_agent_task_id_for_hidden_child(panes, child_pane_id, ctx,),
                Some(task_id)
            );
        });
    });
}

#[test]
fn test_restored_remote_hidden_child_pane_enters_existing_ambient_session() {
    App::test((), |mut app| async move {
        initialize_app(&mut app);
        let pane_group = mock_pane_group(&mut app, Default::default());

        pane_group.update(&mut app, |panes, ctx| {
            let parent_pane_id = get_newly_created_pane_id(panes, &[]);
            let parent_conversation_id = start_parent_conversation(panes, parent_pane_id, ctx);
            let task_id = new_ambient_agent_task_id();

            // Inject an *attachable* task (InProgress + running sandbox +
            // parseable session id) so the unified dispatch resolves to
            // `AttachLive` and routes through
            // `attach_ambient_orchestration_child_session`, joining the live
            // ambient session in place.
            AgentConversationsModel::handle(ctx).update(ctx, |model, _| {
                model.insert_task_for_test(attachable_ambient_agent_task(task_id));
            });

            let child_conversation_id = restore_remote_child_conversation(
                panes,
                parent_pane_id,
                parent_conversation_id,
                task_id,
                ctx,
            );
            let child_conversation = BlocklistAIHistoryModel::as_ref(ctx)
                .conversation(&child_conversation_id)
                .cloned()
                .expect("restored remote child conversation should be loaded");

            panes.create_hidden_child_agent_pane(child_conversation, parent_pane_id, ctx);

            let child_pane_id = panes
                .child_agent_panes
                .get(&child_conversation_id)
                .copied()
                .expect("restored remote hidden child pane should be tracked");

            let (ambient_task_id, is_agent_running, active_conversation_id) =
                ambient_child_session_state(panes, child_pane_id, ctx);

            assert_eq!(ambient_task_id, Some(task_id));
            assert!(
                is_agent_running,
                "remote child restore should view the existing ambient session"
            );
            assert_eq!(active_conversation_id, Some(child_conversation_id));

            // Fix B: the placeholder's local AIConversationId must remain the
            // canonical key in `child_agent_panes`. Any in-place hydration
            // (live attach, transcript merge, or fallback) must preserve this
            // key so the orchestration pill bar and topology indexes can
            // still find the pane.
            assert!(
                panes.child_agent_panes.contains_key(&child_conversation_id),
                "placeholder AIConversationId must stay the child_agent_panes key after Fix B \
                 hydration",
            );

            let terminal_view = panes
                .terminal_view_from_pane_id(child_pane_id, ctx)
                .expect("remote child pane should have a terminal view");
            assert!(
                terminal_view
                    .as_ref(ctx)
                    .is_initial_conversation_details_panel_auto_open_suppressed_for_test(),
                "remote child panes opened from the parent orchestration UI should not auto-open \
                 details when the ambient session becomes ready"
            );
        });
    });
}

/// When task data for a restored remote child is NOT yet cached at
/// `create_hidden_child_agent_pane` time, the unified dispatch resolves to
/// `Pending`: the hidden pane is still created and registered in
/// `child_agent_panes` keyed by its local AIConversationId (so the pill can
/// reveal it), using a passive loading transcript vehicle with no live attach.
/// The tracker re-drives materialization on the next lifecycle /
/// session-linked event.
#[test]
fn test_restored_remote_hidden_child_pane_pending_when_task_data_unavailable() {
    App::test((), |mut app| async move {
        initialize_app(&mut app);
        let pane_group = mock_pane_group(&mut app, Default::default());

        pane_group.update(&mut app, |panes, ctx| {
            let parent_pane_id = get_newly_created_pane_id(panes, &[]);
            let parent_conversation_id = start_parent_conversation(panes, parent_pane_id, ctx);
            let task_id = new_ambient_agent_task_id();

            // Deliberately do NOT inject a task into AgentConversationsModel.
            // `get_or_async_fetch_task_data` returns `None`, so the unified
            // dispatch resolves to `Pending`: the hidden passive loading pane
            // is created and tracked so the pill can reveal it.
            // A later TasksUpdated re-drives the retained pending hydration.

            let mut child_conversation = AIConversation::new(false, false);
            child_conversation.set_parent_conversation_id(parent_conversation_id);
            child_conversation.set_task_id(task_id);
            child_conversation.mark_as_remote_child();
            let child_conversation_id = child_conversation.id();

            panes.create_hidden_child_agent_pane(child_conversation, parent_pane_id, ctx);

            let child_pane_id = panes
                .child_agent_panes
                .get(&child_conversation_id)
                .copied()
                .expect("remote child pane must be registered even when task data unavailable");

            // The placeholder local AIConversationId remains the canonical key.
            assert!(
                panes.child_agent_panes.contains_key(&child_conversation_id),
                "placeholder AIConversationId must stay the child_agent_panes key in fallback path",
            );

            // Pending uses the passive loading presentation: no ambient
            // composer is exposed before task metadata can select live or
            // transcript materialization.
            let terminal_view = panes
                .terminal_view_from_pane_id(child_pane_id, ctx)
                .expect("pending child pane has a terminal view");
            let view = terminal_view.as_ref(ctx);
            assert!(view.ambient_agent_view_model().is_none());
            assert!(
                !view.has_agent_view_zero_state_for_test(),
                "pending child must not expose the cloud composition zero state",
            );
            assert_eq!(
                view.active_conversation_id(ctx),
                Some(child_conversation_id)
            );
            let model = view.model.lock();
            assert!(model.is_conversation_transcript_viewer());
            assert!(model.is_read_only());
            assert_eq!(
                model.conversation_transcript_viewer_status(),
                Some(&ConversationTranscriptViewerStatus::Loading),
            );
        });
    });
}

/// A terminal owner remote child (`Succeeded` run with a server
/// `conversation_id`, no live session) resolves to `LoadTranscript`: the
/// unified dispatch materializes a hidden loading pane keyed by the
/// placeholder's local id, into which the cloud transcript merges
/// asynchronously.
#[test]
fn test_restored_remote_hidden_child_pane_terminal_owner_loads_transcript() {
    App::test((), |mut app| async move {
        initialize_app(&mut app);
        let pane_group = mock_pane_group(&mut app, Default::default());

        pane_group.update(&mut app, |panes, ctx| {
            let parent_pane_id = get_newly_created_pane_id(panes, &[]);
            let parent_conversation_id = start_parent_conversation(panes, parent_pane_id, ctx);
            let task_id = new_ambient_agent_task_id();

            // Terminal task + server conversation id -> LoadTranscript.
            let mut task = ambient_agent_task_for_current_user(task_id);
            task.state = AmbientAgentTaskState::Succeeded;
            task.is_sandbox_running = false;
            task.conversation_id = Some("owner-child-server-token".to_string());
            AgentConversationsModel::handle(ctx).update(ctx, |model, _| {
                model.insert_task_for_test(task);
            });

            let mut child_conversation = AIConversation::new(false, false);
            child_conversation.set_parent_conversation_id(parent_conversation_id);
            child_conversation.set_task_id(task_id);
            child_conversation.mark_as_remote_child();
            let child_conversation_id = child_conversation.id();

            panes.create_hidden_child_agent_pane(child_conversation, parent_pane_id, ctx);

            let child_pane_id = panes
                .child_agent_panes
                .get(&child_conversation_id)
                .copied()
                .expect("terminal owner remote child must materialize a transcript loading pane");
            let terminal_view = panes
                .terminal_view_from_pane_id(child_pane_id, ctx)
                .expect("terminal owner remote child pane should have a terminal view");
            let view = terminal_view.as_ref(ctx);
            assert_eq!(
                view.active_conversation_id(ctx),
                Some(child_conversation_id)
            );
            assert!(view.ambient_agent_view_model().is_none());
            let model = view.model.lock();
            assert!(model.is_conversation_transcript_viewer());
            assert!(model.is_read_only());
            assert_eq!(
                model.conversation_transcript_viewer_status(),
                Some(&ConversationTranscriptViewerStatus::Loading),
            );
        });
    });
}

/// A terminal *viewer* child (`is_viewing_shared_session`, `Succeeded` run
/// with a server `conversation_id`, no live session) resolves to
/// `LoadTranscript` in a passive transcript pane. It must not expose the
/// ambient cloud-composition model or its new-conversation zero state while
/// the transcript fetch is in flight.
#[test]
fn test_restored_viewer_hidden_child_pane_terminal_loads_transcript() {
    App::test((), |mut app| async move {
        initialize_app(&mut app);
        let pane_group = mock_pane_group(&mut app, Default::default());

        pane_group.update(&mut app, |panes, ctx| {
            let parent_pane_id = get_newly_created_pane_id(panes, &[]);
            let parent_conversation_id = start_parent_conversation(panes, parent_pane_id, ctx);
            let task_id = new_ambient_agent_task_id();

            let mut task = ambient_agent_task_for_current_user(task_id);
            task.state = AmbientAgentTaskState::Succeeded;
            task.is_sandbox_running = false;
            task.conversation_id = Some("viewer-child-server-token".to_string());
            AgentConversationsModel::handle(ctx).update(ctx, |model, _| {
                model.insert_task_for_test(task);
            });

            let mut child_conversation = AIConversation::new(false, false);
            child_conversation.set_parent_conversation_id(parent_conversation_id);
            child_conversation.set_task_id(task_id);
            child_conversation.set_is_viewing_shared_session(true);
            let child_conversation_id = child_conversation.id();

            panes.create_hidden_child_agent_pane(child_conversation, parent_pane_id, ctx);

            let child_pane_id = panes
                .child_agent_panes
                .get(&child_conversation_id)
                .copied()
                .expect("terminal viewer child must materialize a transcript pane");
            let terminal_view = panes
                .terminal_view_from_pane_id(child_pane_id, ctx)
                .expect("terminal viewer child pane has a terminal view");
            let view = terminal_view.as_ref(ctx);
            assert_eq!(
                view.active_conversation_id(ctx),
                Some(child_conversation_id),
            );
            assert!(
                view.ambient_agent_view_model().is_none(),
                "passive viewer transcripts must not retain a configuring cloud-agent model",
            );
            assert!(
                !view.has_agent_view_zero_state_for_test(),
                "viewer child placeholders must not insert new-cloud composition zero state",
            );
            let model = view.model.lock();
            assert!(model.is_conversation_transcript_viewer());
            assert!(model.is_read_only());
            assert_eq!(
                model.conversation_transcript_viewer_status(),
                Some(&ConversationTranscriptViewerStatus::Loading),
            );
        });
    });
}

#[test]
fn completed_shared_session_child_with_edit_access_uses_continuation_pane() {
    let _handoff = FeatureFlag::HandoffCloudCloud.override_enabled(true);
    let _cloud_mode = FeatureFlag::CloudMode.override_enabled(true);
    let _setup_v2 = FeatureFlag::CloudModeSetupV2.override_enabled(true);
    App::test((), |mut app| async move {
        initialize_app(&mut app);
        let pane_group = mock_pane_group(&mut app, Default::default());

        pane_group.update(&mut app, |panes, ctx| {
            let task_id = new_ambient_agent_task_id();
            let mut task = ambient_agent_task_for_current_user(task_id);
            task.creator = Some(TaskPrincipalInfo {
                creator_type: "USER".to_string(),
                uid: "other-user".to_string(),
                display_name: None,
            });
            task.conversation_id = Some("test-server-token".to_string());
            AgentConversationsModel::handle(ctx).update(ctx, |model, _| {
                model.insert_task_for_test(task);
            });

            let mut child = AIConversation::new(true, false);
            child.set_task_id(task_id);
            let child_id = child.id();
            let mut merged = child.clone();
            merged.set_server_metadata(test_server_conversation_metadata(Some(task_id)));

            let loading_pane_id = panes
                .create_child_loading_placeholder(
                    child,
                    AgentViewEntryOrigin::SharedSessionSelection,
                    ctx,
                )
                .expect("viewer child loading pane");
            panes.replace_child_loading_with_continuation_pane(
                loading_pane_id,
                child_id,
                task_id,
                merged,
                ctx,
            );

            let pane_id = panes.child_agent_panes[&child_id];
            assert_ne!(pane_id, loading_pane_id);
            let view = panes
                .terminal_view_from_pane_id(pane_id, ctx)
                .expect("continuation pane");
            assert!(view.as_ref(ctx).ambient_agent_view_model().is_some());
            let model = view.as_ref(ctx).model.lock();
            assert!(!model.is_conversation_transcript_viewer());
            assert!(!model.is_read_only());
            assert!(matches!(
                model.shared_session_status(),
                SharedSessionStatus::NotShared
            ));
        });
    });
}

#[test]
fn failed_viewer_child_session_stays_unavailable_without_retrying_same_session() {
    App::test((), |mut app| async move {
        initialize_app(&mut app);
        let pane_group = mock_pane_group(&mut app, Default::default());
        let task_id = new_ambient_agent_task_id();
        let failed_session_id = SessionId::new();

        pane_group.update(&mut app, |panes, ctx| {
            let parent_pane_id = get_newly_created_pane_id(panes, &[]);
            let parent_conversation_id = start_parent_conversation(panes, parent_pane_id, ctx);

            let mut pending_task = ambient_agent_task_for_current_user(task_id);
            pending_task.state = AmbientAgentTaskState::Pending;
            pending_task.is_sandbox_running = false;
            pending_task.session_id = None;
            AgentConversationsModel::handle(ctx).update(ctx, |model, _| {
                model.insert_task_for_test(pending_task);
            });

            let mut child_conversation = AIConversation::new(false, false);
            child_conversation.set_parent_conversation_id(parent_conversation_id);
            child_conversation.set_task_id(task_id);
            child_conversation.set_is_viewing_shared_session(true);
            let child_id = child_conversation.id();
            panes.create_hidden_child_agent_pane(child_conversation, parent_pane_id, ctx);
            let pane_id = panes.child_agent_panes[&child_id];

            panes.recover_viewer_child_join_failure(pane_id, child_id, failed_session_id, ctx);

            let mut running_task = ambient_agent_task_for_current_user(task_id);
            running_task.state = AmbientAgentTaskState::InProgress;
            running_task.is_sandbox_running = true;
            running_task.session_id = Some(failed_session_id.to_string());
            AgentConversationsModel::handle(ctx).update(ctx, |model, _| {
                model.insert_task_for_test(running_task);
            });
            panes.process_pending_child_hydrations(ctx);

            assert_eq!(panes.child_agent_panes[&child_id], pane_id);
            assert_eq!(
                panes.failed_viewer_child_sessions.get(&child_id),
                Some(&failed_session_id),
            );
            assert_eq!(
                panes.pending_child_hydrations.get(&task_id),
                Some(&child_id),
            );
            let view = panes
                .terminal_view_from_pane_id(pane_id, ctx)
                .expect("pending child pane remains available");
            assert!(
                view.as_ref(ctx)
                    .is_orchestration_child_live_unavailable_for_test(),
                "failed child join should leave bounded non-error unavailable UI",
            );
        });
    });
}

/// Phase 1 integration coverage: validates that after `BlocklistAIHistoryModel`
/// restoration (the same code path the disk-load Fix C unblocks), the
/// orchestration topology is fully wired BEFORE the parent's fullscreen
/// agent view is entered, AND that entering fullscreen lazily materializes
/// the hidden child pane keyed by the placeholder local AIConversationId.
///
/// This is the integration boundary the user-visible bug lives at:
///   * pill bar / transcript name resolution must succeed before the
///     parent fullscreen entry (Fix C eagerly hydrates `conversations_by_id`
///     so this works on disk-load; this test exercises the equivalent
///     restore-into-history-model + lazy pane materialization flow).
///   * the hidden child pane must materialize in `child_agent_panes` keyed
///     by the placeholder conversation id after parent fullscreen.
///
/// The disk-load construction path (`BlocklistAIHistoryModel::new(_, _, &conversations)`
/// invoking `initialize_historical_conversations`) is covered by
/// `test_initialize_historical_conversations_eagerly_hydrates_orchestration_children`
/// in `app/src/ai/blocklist/history_model_tests.rs`. `agent_display_name_from_id`
/// resolution for restored children is covered by
/// `participant_for_restored_child_run_id_resolves_to_agent_name` in
/// `app/src/ai/blocklist/block/view_impl/orchestration_tests.rs`. The pill
/// bar data-layer coverage is in
/// `pill_bar_data_layer_finds_restored_children_before_pane_creation` in
/// `app/src/ai/blocklist/agent_view/orchestration_pill_bar_tests.rs`. This
/// test ties those three boundaries together at the PaneGroup integration
/// layer.
#[test]
fn test_pane_group_restore_loop_keeps_orchestration_topology_and_materializes_child_pane() {
    let _agent_view = FeatureFlag::AgentView.override_enabled(true);

    App::test((), |mut app| async move {
        initialize_app(&mut app);
        let pane_group = mock_pane_group(&mut app, Default::default());

        let (
            parent_pane_id,
            parent_conversation_id,
            parent_run_id,
            child_conversation_id,
            child_run_id,
            child_agent_name,
        ) = pane_group.update(&mut app, |panes, ctx| {
            let parent_pane_id = get_newly_created_pane_id(panes, &[]);
            let parent_terminal_view_id = panes
                .terminal_view_from_pane_id(parent_pane_id, ctx)
                .expect("parent pane should have a terminal view")
                .id();

            let parent_conversation_id = start_parent_conversation(panes, parent_pane_id, ctx);
            let parent_run_id = new_ambient_agent_task_id().to_string();
            let child_run_id = new_ambient_agent_task_id().to_string();
            let child_agent_name = "Agent 1".to_string();

            // Restore a child conversation into the parent's terminal view. This
            // is the same code path `RestoredAgentConversations::take_conversations`
            // feeds into during pane restoration. Fix C ensures the equivalent
            // wiring happens earlier (at history-model construction) so the data
            // is also available before any terminal view materializes the parent.
            let mut child_conversation = AIConversation::new(false, false);
            child_conversation.set_parent_conversation_id(parent_conversation_id);
            child_conversation.set_agent_name(child_agent_name.clone());
            let child_conversation_id = child_conversation.id();
            BlocklistAIHistoryModel::handle(ctx).update(ctx, |history, ctx| {
                history.restore_conversations(
                    parent_terminal_view_id,
                    vec![child_conversation],
                    ctx,
                );
                // Stamp run_ids so orchestration agent_id lookups resolve.
                history.assign_run_id_for_conversation(
                    parent_conversation_id,
                    parent_run_id.clone(),
                    None,
                    parent_terminal_view_id,
                    ctx,
                );
                history.assign_run_id_for_conversation(
                    child_conversation_id,
                    child_run_id.clone(),
                    None,
                    parent_terminal_view_id,
                    ctx,
                );
            });

            (
                parent_pane_id,
                parent_conversation_id,
                parent_run_id,
                child_conversation_id,
                child_run_id,
                child_agent_name,
            )
        });

        // BEFORE the parent's fullscreen agent view is entered, the
        // orchestration data layer must already know:
        //   (a) the parent → child topology (pill bar source),
        //   (b) the child's local conversation (with agent name set), and
        //   (c) the child's run_id → conversation id (transcript name
        //       resolution source via `conversation_id_for_agent_id`).
        pane_group.read(&app, |panes, ctx| {
            let history = BlocklistAIHistoryModel::as_ref(ctx);

            // (a) Topology — direct children index and the transitive walker
            // used by `OrchestrationPillBar::pill_specs` must both find the
            // child immediately, even though the hidden child pane has not
            // been created yet.
            assert_eq!(
                history.child_conversation_ids_of(&parent_conversation_id),
                &[child_conversation_id],
                "orchestration topology must list the restored child under its parent before any pane materializes",
            );
            assert_eq!(
                descendant_conversation_ids_in_spawn_order(history, parent_conversation_id),
                vec![child_conversation_id],
                "pill bar pre-order walker must reach the restored child before any pane materializes",
            );

            // (b) The child must be hydrated into `conversations_by_id`
            // with its agent name preserved — this is the data Fix C
            // eagerly populates on disk-load so the transcript name
            // resolver finds the display name instead of falling back to
            // "Unknown agent".
            let child_conversation = history
                .conversation(&child_conversation_id)
                .expect("restored child must be in conversations_by_id before parent fullscreen");
            assert_eq!(
                child_conversation.agent_name(),
                Some(child_agent_name.as_str()),
                "restored child must retain its display name for transcript / pill bar rendering",
            );

            // (c) Run-id → conversation lookups (used by `participant_for_agent_id`).
            assert_eq!(
                history.conversation_id_for_agent_id(&child_run_id),
                Some(child_conversation_id),
                "child run_id must resolve to the restored child conversation",
            );
            assert_eq!(
                history.conversation_id_for_agent_id(&parent_run_id),
                Some(parent_conversation_id),
                "parent run_id must resolve to the parent conversation",
            );

            // Hidden child pane must NOT exist yet — restoration is lazy and
            // only materializes when the parent's agent view is entered.
            assert!(
                !panes.child_agent_panes.contains_key(&child_conversation_id),
                "hidden child pane must not exist before parent fullscreen entry",
            );
        });

        // Enter the parent's fullscreen agent view. This is the trigger for
        // `restore_child_agents_for_parent`, which is the
        // PaneGroup-side of the user-visible restart-loop bug.
        pane_group.update(&mut app, |panes, ctx| {
            enter_agent_view_for_conversation(panes, parent_pane_id, parent_conversation_id, ctx);
        });

        // AFTER fullscreen entry, the hidden child pane must materialize in
        // `child_agent_panes` keyed by the placeholder local AIConversationId.
        pane_group.read(&app, |panes, _ctx| {
            let child_pane_id = panes
                .child_agent_panes
                .get(&child_conversation_id)
                .copied()
                .expect("parent fullscreen entry must materialize the hidden child pane");
            assert!(
                panes.has_pane_id(child_pane_id),
                "materialized child pane must be tracked by the pane group",
            );
            assert!(
                !panes.panes.is_pane_in_tree(child_pane_id),
                "materialized child pane must remain off-tree (hidden)",
            );
        });
    });
}

/// A concurrent seed call racing a re-drive must not dispatch a second
/// `?ancestor_run_id=` request for the same parent while the first is
/// still in flight.
#[test]
fn seed_child_conversations_from_task_coalesces_concurrent_ancestor_list_fetches() {
    App::test((), |mut app| async move {
        initialize_app(&mut app);
        let pane_group = mock_pane_group(&mut app, Default::default());

        pane_group.update(&mut app, |panes, ctx| {
            let parent_pane_id = get_newly_created_pane_id(panes, &[]);
            let parent_conversation_id = start_parent_conversation(panes, parent_pane_id, ctx);
            let parent_task_id = new_ambient_agent_task_id();

            // Simulate multiple entry points trying to seed the same parent
            // before its first ancestor-list fetch has resolved: a direct
            // re-entrant call, plus two `TasksUpdated` re-drives.
            panes.seed_child_conversations_from_task(parent_conversation_id, parent_task_id, ctx);
            panes.seed_child_conversations_from_task(parent_conversation_id, parent_task_id, ctx);
            panes.process_pending_parent_child_seeds(ctx);
            panes.process_pending_parent_child_seeds(ctx);

            assert_eq!(
                panes.parent_child_seed_fetch_dispatch_count, 1,
                "a parent with an ancestor-list fetch already in flight must not get a second \
                 request dispatched by a concurrent seed call or TasksUpdated re-drive",
            );
            assert!(
                panes
                    .pending_parent_child_seeds
                    .contains_key(&parent_task_id),
                "the parent should remain pending until the in-flight fetch resolves",
            );
        });
    });
}

/// Drives the real completion handler with a synthetic successful response
/// whose only child is already cached. Both the child link and the
/// pending-entry removal must happen with zero additional network dispatches.
#[test]
fn finish_seed_child_conversations_from_task_links_children_and_clears_pending_once_resolved() {
    App::test((), |mut app| async move {
        initialize_app(&mut app);
        let pane_group = mock_pane_group(&mut app, Default::default());

        pane_group.update(&mut app, |panes, ctx| {
            let parent_pane_id = get_newly_created_pane_id(panes, &[]);
            let parent_conversation_id = start_parent_conversation(panes, parent_pane_id, ctx);
            let parent_task_id = new_ambient_agent_task_id();
            let child_task_id = new_ambient_agent_task_id();

            // Seed the child's task data directly so `get_or_async_fetch_task_data`
            // resolves from cache instead of issuing a network call.
            AgentConversationsModel::handle(ctx).update(ctx, |model, _| {
                model.insert_task_for_test(ambient_agent_task_for_current_user(child_task_id));
            });

            // Mark pending the way `seed_child_conversations_from_task` does,
            // then drive the completion handler directly with a synthetic
            // response reporting one direct child.
            panes.seed_child_conversations_from_task(parent_conversation_id, parent_task_id, ctx);
            // The real completion callback clears `fetch_in_flight` before
            // calling `finish_seed_child_conversations_from_task`; mirror
            // that here since this test drives the completion handler
            // directly, bypassing the wrapper.
            panes
                .pending_parent_child_seeds
                .get_mut(&parent_task_id)
                .unwrap()
                .fetch_in_flight = false;
            let response = vec![ambient_agent_task_for_current_user(child_task_id)];
            panes.finish_seed_child_conversations_from_task(
                parent_conversation_id,
                parent_task_id,
                Ok(response),
                ctx,
            );

            assert!(
                !panes
                    .pending_parent_child_seeds
                    .contains_key(&parent_task_id),
                "the parent must be cleared once its only known child has resolved locally",
            );

            let history = BlocklistAIHistoryModel::as_ref(ctx);
            assert_eq!(
                history
                    .child_conversation_ids_of(&parent_conversation_id)
                    .len(),
                1,
                "the known child must be linked under the parent",
            );
            let child_id = history.child_conversation_ids_of(&parent_conversation_id)[0];
            assert!(history.conversation(&child_id).unwrap().is_remote_child());
            assert!(!panes.child_agent_panes.contains_key(&child_id));
            assert!(panes.pending_child_hydrations.is_empty());
        });
    });
}

/// While any reported child hasn't resolved from the local task cache yet,
/// the parent must stay pending (not be dropped) so a subsequent re-drive
/// still re-lists and can pick up a child spawned in the interim; clearing
/// early would stop discovering such children. Only once every currently
/// reported child resolves does the parent clear.
#[test]
fn finish_seed_child_conversations_from_task_stays_pending_while_a_child_is_unresolved() {
    App::test((), |mut app| async move {
        initialize_app(&mut app);
        let pane_group = mock_pane_group(&mut app, Default::default());

        pane_group.update(&mut app, |panes, ctx| {
            let parent_pane_id = get_newly_created_pane_id(panes, &[]);
            let parent_conversation_id = start_parent_conversation(panes, parent_pane_id, ctx);
            let parent_task_id = new_ambient_agent_task_id();
            let unresolved_child_task_id = new_ambient_agent_task_id();

            // Deliberately do NOT insert the child's task data, so
            // `get_or_async_fetch_task_data` returns `None` for it.
            panes.seed_child_conversations_from_task(parent_conversation_id, parent_task_id, ctx);
            let response = vec![ambient_agent_task_for_current_user(
                unresolved_child_task_id,
            )];
            panes.finish_seed_child_conversations_from_task(
                parent_conversation_id,
                parent_task_id,
                Ok(response),
                ctx,
            );

            assert!(
                panes
                    .pending_parent_child_seeds
                    .contains_key(&parent_task_id),
                "the parent must remain pending while a reported child hasn't resolved yet, so \
                 the next TasksUpdated re-drive still re-lists",
            );

            // The real completion callback (in `spawn_ancestor_list_fetch_if_needed`)
            // clears `fetch_in_flight` before calling
            // `finish_seed_child_conversations_from_task`; mirror that here
            // since this test drives the completion handler directly.
            panes
                .pending_parent_child_seeds
                .get_mut(&parent_task_id)
                .unwrap()
                .fetch_in_flight = false;

            // A subsequent TasksUpdated re-drive must actually re-list (not
            // silently no-op) now that the previous fetch has completed.
            let dispatch_count_before = panes.parent_child_seed_fetch_dispatch_count;
            panes.process_pending_parent_child_seeds(ctx);
            assert_eq!(
                panes.parent_child_seed_fetch_dispatch_count,
                dispatch_count_before + 1,
                "an unresolved parent must be re-listed on the next TasksUpdated re-drive",
            );
        });
    });
}

/// A transient ancestor-list failure (e.g. a network blip) must not leave
/// the parent stranded waiting on an incidental external event that may
/// never come (e.g. an idle completed conversation) — a one-shot retry
/// must be scheduled so the fetch is retried on its own.
#[test]
fn finish_seed_child_conversations_from_task_schedules_retry_on_transient_failure() {
    App::test((), |mut app| async move {
        initialize_app(&mut app);
        let pane_group = mock_pane_group(&mut app, Default::default());

        pane_group.update(&mut app, |panes, ctx| {
            let parent_pane_id = get_newly_created_pane_id(panes, &[]);
            let parent_conversation_id = start_parent_conversation(panes, parent_pane_id, ctx);
            let parent_task_id = new_ambient_agent_task_id();

            panes.seed_child_conversations_from_task(parent_conversation_id, parent_task_id, ctx);
            // Mirror the real completion callback's `fetch_in_flight` reset,
            // since this test drives the completion handler directly.
            panes
                .pending_parent_child_seeds
                .get_mut(&parent_task_id)
                .unwrap()
                .fetch_in_flight = false;
            // No `HttpStatusError` in the chain => classified as transient by
            // `is_transient_http_error` (network-level failure).
            panes.finish_seed_child_conversations_from_task(
                parent_conversation_id,
                parent_task_id,
                Err(anyhow::anyhow!("connection reset")),
                ctx,
            );

            let seed = panes
                .pending_parent_child_seeds
                .get(&parent_task_id)
                .expect("a transient failure must leave the parent pending for a retry");
            assert!(
                !seed.fetch_in_flight,
                "the completion path must not leave fetch_in_flight stuck true after handling \
                 a transient failure",
            );
            assert!(
                seed.retry_handle.is_some(),
                "a transient failure must schedule a guaranteed one-shot retry instead of \
                 relying on an incidental TasksUpdated, so no subsequent external event is \
                 needed for the parent to eventually link its children",
            );
        });
    });
}

/// If a pending seed is removed (e.g. its pane closes) and a new one
/// created for the same `parent_task_id` while the old fetch is still in
/// flight (e.g. the same parent conversation is reopened), the old
/// completion must be recognized as stale so it can't clobber the new
/// seed's in-flight state or feed it stale results.
#[test]
fn stale_ancestor_list_completion_is_detected_when_seed_removed_or_recreated() {
    let dispatched_at = Instant::now();
    let live_seed = PendingParentChildSeed {
        parent_conversation_id: AIConversationId::new(),
        fetch_in_flight: true,
        in_flight_fetch_started_at: Some(dispatched_at),
        retry_handle: None,
    };
    assert!(
        !is_stale_ancestor_list_completion(Some(&live_seed), dispatched_at),
        "a completion matching the seed's own in-flight dispatch marker must not be stale",
    );

    assert!(
        is_stale_ancestor_list_completion(None, dispatched_at),
        "a completion for a seed that was removed entirely (e.g. pane closed) must be stale",
    );

    // A later dispatch on a recreated seed (e.g. the same parent conversation
    // reopened while the old fetch was still in flight) has a distinct
    // dispatch marker.
    let recreated_seed = PendingParentChildSeed {
        parent_conversation_id: AIConversationId::new(),
        fetch_in_flight: true,
        in_flight_fetch_started_at: Some(dispatched_at + Duration::from_secs(1)),
        retry_handle: None,
    };
    assert!(
        is_stale_ancestor_list_completion(Some(&recreated_seed), dispatched_at),
        "a completion whose dispatch marker doesn't match the current seed's must be stale, \
         since a newer fetch has since been dispatched for the same parent_task_id",
    );
}

/// A permanent (non-transient) ancestor-list failure such as a 404/403
/// can't succeed by retrying blindly, so the parent must be dropped
/// instead of staying pending forever.
#[test]
fn finish_seed_child_conversations_from_task_gives_up_on_permanent_failure() {
    App::test((), |mut app| async move {
        initialize_app(&mut app);
        let pane_group = mock_pane_group(&mut app, Default::default());

        pane_group.update(&mut app, |panes, ctx| {
            let parent_pane_id = get_newly_created_pane_id(panes, &[]);
            let parent_conversation_id = start_parent_conversation(panes, parent_pane_id, ctx);
            let parent_task_id = new_ambient_agent_task_id();

            panes.seed_child_conversations_from_task(parent_conversation_id, parent_task_id, ctx);
            let err = anyhow::Error::new(HttpStatusError::new(404, String::new()));
            panes.finish_seed_child_conversations_from_task(
                parent_conversation_id,
                parent_task_id,
                Err(err),
                ctx,
            );

            assert!(
                !panes
                    .pending_parent_child_seeds
                    .contains_key(&parent_task_id),
                "a permanent failure can't succeed by retrying blindly, so the parent must be \
                 dropped instead of staying pending forever",
            );
        });
    });
}

/// A parent with no terminal surface to seed into (e.g. a background
/// ancestor several levels above the conversation the user actually
/// opened) must not stay pending forever, since that would re-list it on
/// every future re-drive indefinitely.
#[test]
fn finish_seed_child_conversations_from_task_gives_up_when_parent_has_no_terminal_surface() {
    App::test((), |mut app| async move {
        initialize_app(&mut app);
        let pane_group = mock_pane_group(&mut app, Default::default());

        pane_group.update(&mut app, |panes, ctx| {
            // Never attached via `start_new_conversation` / `restore_conversations`,
            // so it has no terminal surface.
            let orphan_parent_conversation_id = AIConversationId::new();
            let parent_task_id = new_ambient_agent_task_id();
            let child_task_id = new_ambient_agent_task_id();

            // Mark pending directly (bypassing `seed_child_conversations_from_task`,
            // which would spawn a real network fetch) then drive the real
            // completion handler, so the test exercises the actual
            // no-terminal-surface early return instead of asserting against
            // fabricated state.
            panes.pending_parent_child_seeds.insert(
                parent_task_id,
                PendingParentChildSeed {
                    parent_conversation_id: orphan_parent_conversation_id,
                    fetch_in_flight: true,
                    in_flight_fetch_started_at: None,
                    retry_handle: None,
                },
            );

            let response = vec![ambient_agent_task_for_current_user(child_task_id)];
            panes.finish_seed_child_conversations_from_task(
                orphan_parent_conversation_id,
                parent_task_id,
                Ok(response),
                ctx,
            );

            assert!(
                !panes
                    .pending_parent_child_seeds
                    .contains_key(&parent_task_id),
                "a parent with no terminal surface to seed into must not stay pending forever \
                 and be re-listed on every future re-drive",
            );
        });
    });
}

#[test]
fn test_parent_restoration_leaves_remote_children_without_panes() {
    App::test((), |mut app| async move {
        initialize_app(&mut app);
        let pane_group = mock_pane_group(&mut app, Default::default());

        pane_group.update(&mut app, |panes, ctx| {
            let parent_pane_id = get_newly_created_pane_id(panes, &[]);
            let parent_terminal_view_id = panes
                .terminal_view_from_pane_id(parent_pane_id, ctx)
                .expect("parent pane should have a terminal view")
                .id();
            let parent_conversation_id = start_parent_conversation(panes, parent_pane_id, ctx);
            let task_id = new_ambient_agent_task_id();
            let child_conversation_id =
                BlocklistAIHistoryModel::handle(ctx).update(ctx, |history_model, ctx| {
                    history_model.ensure_remote_child_conversation(
                        parent_terminal_view_id,
                        parent_conversation_id,
                        task_id.to_string(),
                        task_id,
                        "Remote child".to_string(),
                        String::new(),
                        None,
                        ctx,
                    )
                });

            assert!(
                !panes.child_agent_panes.contains_key(&child_conversation_id),
                "child pane should not exist before startup restoration runs",
            );

            AgentConversationsModel::handle(ctx).update(ctx, |model, _| {
                model.insert_task_for_test(attachable_ambient_agent_task(task_id));
            });

            panes.restore_child_agents_for_parent(parent_conversation_id, parent_pane_id, ctx);

            assert!(!panes.child_agent_panes.contains_key(&child_conversation_id));
            assert!(panes.pending_child_hydrations.is_empty());
            assert_eq!(panes.focused_pane_id(ctx), parent_pane_id);
        });
    });
}

#[test]
fn test_ambient_transcript_restore_creates_cloud_mode_pane_when_handoff_enabled() {
    let _agent_view = FeatureFlag::AgentView.override_enabled(true);
    let _cloud_mode = FeatureFlag::CloudMode.override_enabled(true);
    let _setup_v2 = FeatureFlag::CloudModeSetupV2.override_enabled(true);
    let _handoff = FeatureFlag::HandoffCloudCloud.override_enabled(true);

    App::test((), |mut app| async move {
        initialize_app(&mut app);
        let pane_group = mock_pane_group(&mut app, Default::default());
        let task_id = new_ambient_agent_task_id();

        pane_group.update(&mut app, |panes, ctx| {
            AgentConversationsModel::handle(ctx).update(ctx, |model, _| {
                model.insert_task_for_test(ambient_agent_task_for_current_user(task_id));
            });
            panes.load_data_into_conversation_transcript_viewer(
                cloud_conversation_with_ambient_task(task_id),
                Some(task_id),
                ctx,
            );
        });

        pane_group.read(&app, |panes, ctx| {
            let terminal_view = panes
                .active_session_view(ctx)
                .expect("restored pane should have an active terminal view");
            let view = terminal_view.as_ref(ctx);
            let ambient_model = view
                .ambient_agent_view_model()
                .expect("ambient restore should create a Cloud Mode view")
                .as_ref(ctx);

            assert_eq!(ambient_model.task_id(), Some(task_id));
            assert!(ambient_model.is_agent_running());
            assert_eq!(
                view.ambient_agent_task_id_for_details_panel(ctx),
                Some(task_id)
            );
            assert!(view.active_conversation_id(ctx).is_some());

            let model = view.model.lock();
            assert!(!model.is_conversation_transcript_viewer());
            assert!(!model.is_read_only());
            assert!(matches!(
                model.shared_session_status(),
                SharedSessionStatus::NotShared
            ));
        });
    });
}

#[test]
fn test_ambient_transcript_restore_uses_generic_viewer_when_handoff_disabled() {
    let _handoff = FeatureFlag::HandoffCloudCloud.override_enabled(false);
    let _setup_v2 = FeatureFlag::CloudModeSetupV2.override_enabled(true);

    App::test((), |mut app| async move {
        initialize_app(&mut app);
        let pane_group = mock_pane_group(&mut app, Default::default());
        let task_id = new_ambient_agent_task_id();

        pane_group.update(&mut app, |panes, ctx| {
            panes.load_data_into_conversation_transcript_viewer(
                cloud_conversation_with_ambient_task(task_id),
                Some(task_id),
                ctx,
            );
        });

        pane_group.read(&app, |panes, ctx| {
            let terminal_view = panes
                .active_session_view(ctx)
                .expect("fallback viewer should have an active terminal view");
            let view = terminal_view.as_ref(ctx);
            assert!(view.ambient_agent_view_model().is_none());

            let model = view.model.lock();
            assert!(model.is_conversation_transcript_viewer());
            assert!(model.is_read_only());
            assert_eq!(
                model.conversation_transcript_viewer_status(),
                Some(&ConversationTranscriptViewerStatus::ViewingAmbientConversation(task_id))
            );
        });
    });
}

/// REMOTE-2208: attaching a live execution session to a read-only conversation transcript
/// viewer is impossible (it is backed by a mock manager with no network), so the attach must
/// report failure. Reporting success left the caller focused on a transcript with no input box
/// — the "session opens but the terminal is not interactive" symptom — instead of falling back
/// to opening a fresh, writable shared-session tab.
#[test]
fn attach_execution_session_refuses_read_only_transcript_viewer_pane() {
    let _handoff = FeatureFlag::HandoffCloudCloud.override_enabled(false);
    let _setup_v2 = FeatureFlag::CloudModeSetupV2.override_enabled(true);

    App::test((), |mut app| async move {
        initialize_app(&mut app);
        let pane_group = mock_pane_group(&mut app, Default::default());
        let task_id = new_ambient_agent_task_id();

        pane_group.update(&mut app, |panes, ctx| {
            panes.load_data_into_conversation_transcript_viewer(
                cloud_conversation_with_ambient_task(task_id),
                Some(task_id),
                ctx,
            );
        });

        pane_group.update(&mut app, |panes, ctx| {
            let terminal_view = panes
                .active_session_view(ctx)
                .expect("transcript viewer should have an active terminal view");
            let pane_id = panes
                .find_pane_id_for_terminal_view(terminal_view.id(), ctx)
                .expect("transcript viewer pane should be found");
            assert!(
                terminal_view.as_ref(ctx).model.lock().is_read_only(),
                "precondition: the transcript viewer pane is read-only",
            );

            assert!(
                !panes.attach_execution_session_to_ambient_pane(pane_id, SessionId::new(), ctx),
                "a read-only transcript viewer must not report a successful live-session attach",
            );
        });
    });
}

/// REMOTE-2208: the read-only state is cleared as part of reattaching, so it must only be
/// cleared when a join actually starts. A caller that gets `false` opens a fresh pane instead,
/// and clearing eagerly would leave this pane looking writable while attached to nothing.
#[test]
fn attach_execution_session_keeps_read_only_state_when_the_attach_fails() {
    App::test((), |mut app| async move {
        initialize_app(&mut app);
        let pane_group = mock_pane_group(&mut app, Default::default());

        pane_group.update(&mut app, |panes, ctx| {
            let terminal_view = panes
                .active_session_view(ctx)
                .expect("mock pane group should have an active terminal view");
            let pane_id = panes
                .find_pane_id_for_terminal_view(terminal_view.id(), ctx)
                .expect("active terminal view should have a pane");

            // A plain terminal pane's manager is not a shared-session viewer, so the attach below
            // fails at the downcast — the same shape as a manager that is already connecting.
            terminal_view.update(ctx, |view, _| {
                view.model
                    .lock()
                    .set_shared_session_status(SharedSessionStatus::FinishedViewer);
            });
            assert!(
                terminal_view.as_ref(ctx).model.lock().is_read_only(),
                "precondition: the pane is in a finished, read-only state",
            );

            assert!(
                !panes.attach_execution_session_to_ambient_pane(pane_id, SessionId::new(), ctx),
                "precondition: this attach cannot succeed",
            );
            assert!(
                terminal_view.as_ref(ctx).model.lock().is_read_only(),
                "a failed attach must leave the pane read-only so the caller's fresh-tab fallback \
                 is not shadowed by a pane that looks writable but joined nothing",
            );
        });
    });
}

/// Pins the contract that cloud-mode shared-session viewers (the local pane
/// of a remote orchestration parent) get an `ambient_agent_view_model` so
/// the snapshot path in `TerminalPane::snapshot` can emit
/// `LeafContents::AmbientAgent` with the task id preserved. Without this,
/// the snapshot falls through to an empty `LeafContents::Terminal` and the
/// pane restores as a stray local terminal on the next launch.
#[test]
fn create_shared_session_viewer_with_cloud_mode_populates_ambient_agent_view_model() {
    App::test((), |mut app| async move {
        initialize_app(&mut app);
        let pane_group = mock_pane_group(&mut app, Default::default());

        pane_group.update(&mut app, |panes, ctx| {
            let resources = TerminalViewResources {
                tips_completed: panes.tips_completed.clone(),
                server_api: panes.server_api.clone(),
                model_event_sender: panes.model_event_sender.clone(),
            };
            let (terminal_view, _terminal_manager) = PaneGroup::create_shared_session_viewer(
                SessionId::new(),
                resources,
                Vector2F::new(800., 600.),
                false, // enable_orchestration_polling
                true,  // is_cloud_mode
                ctx,
            );
            assert!(
                terminal_view.as_ref(ctx).ambient_agent_view_model().is_some(),
                "cloud-mode shared-session viewer must construct an ambient_agent_view_model so the snapshot path emits LeafContents::AmbientAgent on restart",
            );
        });
    });
}

/// Pins the existing behavior of the non-cloud-mode branch so callers that
/// rely on it (e.g. `new_for_shared_session_viewer`, the per-child viewer
/// path) keep getting a `TerminalView` without an `ambient_agent_view_model`.
/// Future changes that would flip this default are loud.
#[test]
fn create_shared_session_viewer_without_cloud_mode_does_not_populate_ambient_agent_view_model() {
    App::test((), |mut app| async move {
        initialize_app(&mut app);
        let pane_group = mock_pane_group(&mut app, Default::default());

        pane_group.update(&mut app, |panes, ctx| {
            let resources = TerminalViewResources {
                tips_completed: panes.tips_completed.clone(),
                server_api: panes.server_api.clone(),
                model_event_sender: panes.model_event_sender.clone(),
            };
            let (terminal_view, _terminal_manager) = PaneGroup::create_shared_session_viewer(
                SessionId::new(),
                resources,
                Vector2F::new(800., 600.),
                false, // enable_orchestration_polling
                false, // is_cloud_mode
                ctx,
            );
            assert!(
                terminal_view.as_ref(ctx).ambient_agent_view_model().is_none(),
                "non-cloud-mode shared-session viewer must not construct an ambient_agent_view_model; existing callers depend on this",
            );
        });
    });
}

#[test]
fn test_entering_parent_agent_view_eagerly_restores_local_hidden_child_pane() {
    let _agent_view = FeatureFlag::AgentView.override_enabled(true);

    App::test((), |mut app| async move {
        initialize_app(&mut app);
        let pane_group = mock_pane_group(&mut app, Default::default());
        let (child_conversation_id, initial_pane_count, initial_visible_pane_count) = pane_group
            .update(&mut app, |panes, ctx| {
                let parent_pane_id = get_newly_created_pane_id(panes, &[]);
                let parent_conversation_id = start_parent_conversation(panes, parent_pane_id, ctx);
                let child_conversation_id =
                    restore_child_conversation(panes, parent_pane_id, parent_conversation_id, ctx);
                let initial_pane_count = panes.pane_count();
                let initial_visible_pane_count = panes.visible_pane_count();

                assert!(!panes.child_agent_panes.contains_key(&child_conversation_id));

                enter_agent_view_for_conversation(
                    panes,
                    parent_pane_id,
                    parent_conversation_id,
                    ctx,
                );
                (
                    child_conversation_id,
                    initial_pane_count,
                    initial_visible_pane_count,
                )
            });

        pane_group.update(&mut app, |panes, _ctx| {
            let child_pane_id = panes
                .child_agent_panes
                .get(&child_conversation_id)
                .copied()
                .expect("parent fullscreen restore should materialize the missing child pane");

            assert!(panes.has_pane_id(child_pane_id));
            assert_eq!(panes.pane_count(), initial_pane_count);
            assert_eq!(panes.visible_pane_count(), initial_visible_pane_count);
            assert!(!panes.panes.is_pane_in_tree(child_pane_id));
        });
    });
}

#[test]
fn test_entering_remote_parent_agent_view_eagerly_restores_local_hidden_child_pane() {
    let _agent_view = FeatureFlag::AgentView.override_enabled(true);

    App::test((), |mut app| async move {
        initialize_app(&mut app);
        let pane_group = mock_pane_group(&mut app, Default::default());
        let (
            parent_pane_id,
            local_child_conversation_id,
            local_child_task_id,
            initial_pane_count,
            initial_visible_pane_count,
        ) = pane_group.update(&mut app, |panes, ctx| {
            let parent_pane_id = get_newly_created_pane_id(panes, &[]);
            let root_conversation_id = start_parent_conversation(panes, parent_pane_id, ctx);
            let remote_parent_task_id = new_ambient_agent_task_id();
            let remote_parent_conversation_id = restore_remote_child_conversation(
                panes,
                parent_pane_id,
                root_conversation_id,
                remote_parent_task_id,
                ctx,
            );
            let local_child_task_id = new_ambient_agent_task_id();
            let local_child_conversation_id = restore_child_conversation_with_task_context(
                panes,
                parent_pane_id,
                remote_parent_conversation_id,
                local_child_task_id,
                ctx,
            );
            let initial_pane_count = panes.pane_count();
            let initial_visible_pane_count = panes.visible_pane_count();

            assert!(
                !panes
                    .child_agent_panes
                    .contains_key(&local_child_conversation_id)
            );

            enter_agent_view_for_conversation(
                panes,
                parent_pane_id,
                remote_parent_conversation_id,
                ctx,
            );
            (
                parent_pane_id,
                local_child_conversation_id,
                local_child_task_id,
                initial_pane_count,
                initial_visible_pane_count,
            )
        });

        pane_group.update(&mut app, |panes, ctx| {
            let child_pane_id = panes
                .child_agent_panes
                .get(&local_child_conversation_id)
                .copied()
                .expect(
                    "remote parent fullscreen restore should materialize the missing local child pane",
                );

            assert!(panes.has_pane_id(child_pane_id));
            assert_eq!(panes.pane_count(), initial_pane_count);
            assert_eq!(panes.visible_pane_count(), initial_visible_pane_count);
            assert!(!panes.panes.is_pane_in_tree(child_pane_id));
            assert_eq!(panes.focused_pane_id(ctx), parent_pane_id);
            assert_eq!(
                request_ambient_agent_task_id_for_hidden_child(
                    panes,
                    child_pane_id,
                    ctx,
                ),
                Some(local_child_task_id)
            );
        });
    });
}

#[test]
fn test_entering_remote_parent_agent_view_does_not_restore_viewer_hidden_child_pane() {
    let _agent_view = FeatureFlag::AgentView.override_enabled(true);

    App::test((), |mut app| async move {
        initialize_app(&mut app);
        let pane_group = mock_pane_group(&mut app, Default::default());
        let (
            parent_pane_id,
            remote_child_conversation_id,
            initial_pane_count,
            initial_visible_pane_count,
        ) = pane_group.update(&mut app, |panes, ctx| {
            let parent_pane_id = get_newly_created_pane_id(panes, &[]);
            let root_conversation_id = start_parent_conversation(panes, parent_pane_id, ctx);
            let remote_parent_task_id = new_ambient_agent_task_id();
            let remote_parent_conversation_id = restore_remote_child_conversation(
                panes,
                parent_pane_id,
                root_conversation_id,
                remote_parent_task_id,
                ctx,
            );
            let remote_child_task_id = new_ambient_agent_task_id();
            let remote_child_conversation_id = restore_child_conversation_with_task_context(
                panes,
                parent_pane_id,
                remote_parent_conversation_id,
                remote_child_task_id,
                ctx,
            );
            BlocklistAIHistoryModel::handle(ctx).update(ctx, |history, _| {
                history.set_viewing_shared_session_for_conversation(
                    remote_child_conversation_id,
                    true,
                );
            });
            let initial_pane_count = panes.pane_count();
            let initial_visible_pane_count = panes.visible_pane_count();

            assert!(
                !panes
                    .child_agent_panes
                    .contains_key(&remote_child_conversation_id)
            );

            AgentConversationsModel::handle(ctx).update(ctx, |model, _| {
                model.insert_task_for_test(attachable_ambient_agent_task(remote_child_task_id));
            });

            enter_agent_view_for_conversation(
                panes,
                parent_pane_id,
                remote_parent_conversation_id,
                ctx,
            );
            (
                parent_pane_id,
                remote_child_conversation_id,
                initial_pane_count,
                initial_visible_pane_count,
            )
        });

        pane_group.update(&mut app, |panes, ctx| {
            assert!(
                !panes
                    .child_agent_panes
                    .contains_key(&remote_child_conversation_id)
            );
            assert!(panes.pending_child_hydrations.is_empty());
            assert_eq!(panes.pane_count(), initial_pane_count);
            assert_eq!(panes.visible_pane_count(), initial_visible_pane_count);
            assert_eq!(panes.focused_pane_id(ctx), parent_pane_id);
        });
    });
}

#[test]
fn test_add_pane_restores_hidden_child_when_parent_is_already_fullscreen() {
    let _agent_view = FeatureFlag::AgentView.override_enabled(true);

    App::test((), |mut app| async move {
        initialize_app(&mut app);
        let pane_group = mock_pane_group(&mut app, Default::default());

        pane_group.update(&mut app, |panes, ctx| {
            let initial_pane_count = panes.pane_count();
            let initial_visible_pane_count = panes.visible_pane_count();
            let (pane_data, parent_pane_id, child_conversation_id) =
                create_already_fullscreen_parent_pane_data(panes, ctx);

            panes.add_pane_with_direction(Direction::Right, pane_data, true, ctx);

            let child_pane_id = panes
                .child_agent_panes
                .get(&child_conversation_id)
                .copied()
                .expect("adding an already-fullscreen parent should materialize the child pane");

            assert!(panes.has_pane_id(parent_pane_id));
            assert!(panes.has_pane_id(child_pane_id));
            assert_eq!(panes.pane_count(), initial_pane_count + 1);
            assert_eq!(panes.visible_pane_count(), initial_visible_pane_count + 1);
            assert!(!panes.panes.is_pane_in_tree(child_pane_id));
            assert_eq!(panes.focused_pane_id(ctx), parent_pane_id);
            assert_eq!(
                panes.pane_id_for_owned_conversation(child_conversation_id, ctx),
                Some(child_pane_id)
            );
        });
    });
}

#[test]
fn test_reattach_panes_restores_hidden_child_when_parent_is_already_fullscreen() {
    let _agent_view = FeatureFlag::AgentView.override_enabled(true);

    App::test((), |mut app| async move {
        initialize_app(&mut app);
        let pane_group = mock_pane_group(&mut app, Default::default());

        pane_group.update(&mut app, |panes, ctx| {
            let parent_pane_id = get_newly_created_pane_id(panes, &[]);
            let parent_conversation_id = start_parent_conversation(panes, parent_pane_id, ctx);
            let child_conversation_id =
                restore_child_conversation(panes, parent_pane_id, parent_conversation_id, ctx);
            let initial_pane_count = panes.pane_count();
            let initial_visible_pane_count = panes.visible_pane_count();

            panes.detach_panes(ctx);
            enter_agent_view_for_conversation(panes, parent_pane_id, parent_conversation_id, ctx);
            assert!(!panes.child_agent_panes.contains_key(&child_conversation_id));

            panes.reattach_panes(ctx);

            let child_pane_id = panes
                .child_agent_panes
                .get(&child_conversation_id)
                .copied()
                .expect(
                    "reattaching an already-fullscreen parent should materialize the child pane",
                );

            assert!(panes.has_pane_id(child_pane_id));
            assert_eq!(panes.pane_count(), initial_pane_count);
            assert_eq!(panes.visible_pane_count(), initial_visible_pane_count);
            assert!(!panes.panes.is_pane_in_tree(child_pane_id));
            assert_eq!(
                panes.pane_id_for_owned_conversation(child_conversation_id, ctx),
                Some(child_pane_id)
            );
        });
    });
}

#[test]
fn test_restore_closed_pane_restores_hidden_child_when_parent_is_already_fullscreen() {
    let _agent_view = FeatureFlag::AgentView.override_enabled(true);
    let _undo_closed_panes = FeatureFlag::UndoClosedPanes.override_enabled(true);

    App::test((), |mut app| async move {
        initialize_app(&mut app);
        let pane_group = mock_pane_group(&mut app, Default::default());

        pane_group.update(&mut app, |panes, ctx| {
            let parent_pane_id = get_newly_created_pane_id(panes, &[]);
            panes.add_pane_with_direction(
                Direction::Right,
                NotebookPane::new(new_notebook(ctx), ctx),
                false,
                ctx,
            );

            let parent_conversation_id = start_parent_conversation(panes, parent_pane_id, ctx);
            let child_conversation_id =
                restore_child_conversation(panes, parent_pane_id, parent_conversation_id, ctx);
            let initial_pane_count = panes.pane_count();
            let initial_visible_pane_count = panes.visible_pane_count();

            panes.close_pane(parent_pane_id, ctx);
            assert!(panes.is_pane_hidden_for_close(parent_pane_id));

            enter_agent_view_for_conversation(panes, parent_pane_id, parent_conversation_id, ctx);
            assert!(!panes.child_agent_panes.contains_key(&child_conversation_id));

            assert!(panes.restore_closed_pane(parent_pane_id, ctx));

            let child_pane_id = panes
                .child_agent_panes
                .get(&child_conversation_id)
                .copied()
                .expect(
                    "restoring an already-fullscreen closed parent should materialize the child pane",
                );

            assert!(panes.has_pane_id(child_pane_id));
            assert_eq!(panes.pane_count(), initial_pane_count);
            assert_eq!(panes.visible_pane_count(), initial_visible_pane_count);
            assert!(!panes.panes.is_pane_in_tree(child_pane_id));
            assert_eq!(panes.focused_pane_id(ctx), parent_pane_id);
            assert_eq!(
                panes.pane_id_for_owned_conversation(child_conversation_id, ctx),
                Some(child_pane_id)
            );
        });
    });
}

#[test]
fn test_replace_pane_restores_hidden_child_when_replacement_is_already_fullscreen() {
    let _agent_view = FeatureFlag::AgentView.override_enabled(true);

    App::test((), |mut app| async move {
        initialize_app(&mut app);
        let pane_group = mock_pane_group(&mut app, Default::default());

        pane_group.update(&mut app, |panes, ctx| {
            let original_pane_id = get_newly_created_pane_id(panes, &[]);
            let initial_pane_count = panes.pane_count();
            let initial_visible_pane_count = panes.visible_pane_count();
            let (replacement_pane, replacement_pane_id, child_conversation_id) =
                create_already_fullscreen_parent_pane_data(panes, ctx);

            assert!(panes.replace_pane(original_pane_id, replacement_pane, false, ctx));

            let child_pane_id = panes
                .child_agent_panes
                .get(&child_conversation_id)
                .copied()
                .expect(
                    "replacing with an already-fullscreen parent should materialize the child pane",
                );

            assert!(!panes.has_pane_id(original_pane_id));
            assert!(panes.has_pane_id(replacement_pane_id));
            assert!(panes.has_pane_id(child_pane_id));
            assert_eq!(panes.pane_count(), initial_pane_count);
            assert_eq!(panes.visible_pane_count(), initial_visible_pane_count);
            assert!(!panes.panes.is_pane_in_tree(child_pane_id));
            assert_eq!(panes.focused_pane_id(ctx), replacement_pane_id);
            assert_eq!(
                panes.pane_id_for_owned_conversation(child_conversation_id, ctx),
                Some(child_pane_id)
            );
        });
    });
}

#[test]
fn test_ensure_hidden_child_agent_pane_materializes_missing_child_pane() {
    let _agent_view = FeatureFlag::AgentView.override_enabled(true);

    App::test((), |mut app| async move {
        initialize_app(&mut app);
        let pane_group = mock_pane_group(&mut app, Default::default());

        pane_group.update(&mut app, |panes, ctx| {
            let parent_pane_id = get_newly_created_pane_id(panes, &[]);
            let parent_conversation_id = start_parent_conversation(panes, parent_pane_id, ctx);
            let child_conversation_id =
                restore_child_conversation(panes, parent_pane_id, parent_conversation_id, ctx);
            let initial_pane_count = panes.pane_count();

            assert!(!panes.child_agent_panes.contains_key(&child_conversation_id));
            assert!(
                panes.ensure_hidden_child_agent_pane_for_conversation(child_conversation_id, ctx),
                "navigation fallback should materialize the missing child pane on demand"
            );

            let child_pane_id = panes
                .child_agent_panes
                .get(&child_conversation_id)
                .copied()
                .expect("on-demand ensure should track the restored child pane");
            assert!(panes.has_pane_id(child_pane_id));
            assert_eq!(panes.pane_count(), initial_pane_count);
            assert!(!panes.panes.is_pane_in_tree(child_pane_id));
        });
    });
}

#[test]
fn test_reveal_remote_child_materializes_only_the_requested_pane() {
    let _agent_view = FeatureFlag::AgentView.override_enabled(true);

    App::test((), |mut app| async move {
        initialize_app(&mut app);
        let pane_group = mock_pane_group(&mut app, Default::default());
        let (child_id, task_id) = pane_group.update(&mut app, |panes, ctx| {
            let parent_pane_id = get_newly_created_pane_id(panes, &[]);
            let parent_id = start_parent_conversation(panes, parent_pane_id, ctx);
            let task_id = new_ambient_agent_task_id();
            let child_id =
                restore_remote_child_conversation(panes, parent_pane_id, parent_id, task_id, ctx);
            restore_remote_child_conversation(
                panes,
                parent_pane_id,
                parent_id,
                new_ambient_agent_task_id(),
                ctx,
            );
            restore_child_conversation(panes, parent_pane_id, parent_id, ctx);
            AgentConversationsModel::handle(ctx).update(ctx, |model, _| {
                model.insert_task_for_test(attachable_ambient_agent_task(task_id));
            });
            assert!(panes.child_agent_panes.is_empty());

            panes
                .terminal_view_from_pane_id(parent_pane_id, ctx)
                .unwrap()
                .update(ctx, |_, ctx| {
                    ctx.emit(TerminalViewEvent::RevealChildAgent {
                        conversation_id: child_id,
                    });
                });
            (child_id, task_id)
        });

        pane_group.update(&mut app, |panes, ctx| {
            assert_eq!(panes.child_agent_panes.len(), 1);
            let child_pane_id = panes.child_agent_panes[&child_id];
            assert_eq!(panes.focused_pane_id(ctx), child_pane_id);
            let (ambient_task_id, is_agent_running, active_conversation_id) =
                ambient_child_session_state(panes, child_pane_id, ctx);
            assert_eq!(ambient_task_id, Some(task_id));
            assert!(is_agent_running);
            assert_eq!(active_conversation_id, Some(child_id));
        });
    });
}

#[test]
fn test_entering_parent_agent_view_skips_child_owned_by_another_pane() {
    let _agent_view = FeatureFlag::AgentView.override_enabled(true);

    App::test((), |mut app| async move {
        initialize_app(&mut app);
        let pane_group = mock_pane_group(&mut app, Default::default());
        let (child_conversation_id, initial_pane_count) =
            pane_group.update(&mut app, |panes, ctx| {
                let parent_pane_id = get_newly_created_pane_id(panes, &[]);
                let parent_conversation_id = start_parent_conversation(panes, parent_pane_id, ctx);

                panes.add_terminal_pane(Direction::Right, None, ctx);
                let sibling_pane_id = get_newly_created_pane_id(panes, &[parent_pane_id]);
                let child_conversation_id =
                    restore_child_conversation(panes, sibling_pane_id, parent_conversation_id, ctx);
                let initial_pane_count = panes.pane_count();

                enter_agent_view_for_conversation(
                    panes,
                    sibling_pane_id,
                    child_conversation_id,
                    ctx,
                );
                assert_eq!(
                    panes.pane_id_for_owned_conversation(child_conversation_id, ctx),
                    Some(sibling_pane_id)
                );

                enter_agent_view_for_conversation(
                    panes,
                    parent_pane_id,
                    parent_conversation_id,
                    ctx,
                );
                (child_conversation_id, initial_pane_count)
            });

        pane_group.update(&mut app, |panes, _ctx| {
            assert!(!panes.child_agent_panes.contains_key(&child_conversation_id));
            assert_eq!(panes.pane_count(), initial_pane_count);
        });
    });
}

#[test]
fn test_ensure_hidden_child_agent_pane_skips_child_owned_by_another_pane_group() {
    let _agent_view = FeatureFlag::AgentView.override_enabled(true);

    App::test((), |mut app| async move {
        initialize_app(&mut app);
        let parent_pane_group = mock_pane_group(&mut app, Default::default());
        let other_pane_group = mock_pane_group(&mut app, Default::default());

        let parent_conversation_id = parent_pane_group.update(&mut app, |panes, ctx| {
            let parent_pane_id = get_newly_created_pane_id(panes, &[]);
            start_parent_conversation(panes, parent_pane_id, ctx)
        });
        let (child_conversation_id, child_owner_terminal_view_id) =
            other_pane_group.update(&mut app, |panes, ctx| {
                let child_pane_id = get_newly_created_pane_id(panes, &[]);
                let child_conversation_id =
                    restore_child_conversation(panes, child_pane_id, parent_conversation_id, ctx);
                let initial_owner_terminal_view_id = panes
                    .terminal_view_from_pane_id(child_pane_id, ctx)
                    .expect("child pane should have a terminal view")
                    .id();

                enter_agent_view_for_conversation(panes, child_pane_id, child_conversation_id, ctx);
                (child_conversation_id, initial_owner_terminal_view_id)
            });

        parent_pane_group.update(&mut app, |panes, ctx| {
            let initial_pane_count = panes.pane_count();

            assert!(
                panes.ensure_hidden_child_agent_pane_for_conversation(child_conversation_id, ctx),
                "cross-tab child ownership should be treated as already reachable"
            );
            assert!(!panes.child_agent_panes.contains_key(&child_conversation_id));
            assert_eq!(panes.pane_count(), initial_pane_count);
            assert_eq!(
                BlocklistAIHistoryModel::as_ref(ctx)
                    .terminal_surface_id_for_conversation(&child_conversation_id),
                Some(child_owner_terminal_view_id)
            );
        });
    });
}

#[test]
fn test_ensure_hidden_child_agent_pane_restores_child_from_detached_group() {
    let _agent_view = FeatureFlag::AgentView.override_enabled(true);

    App::test((), |mut app| async move {
        initialize_app(&mut app);
        let closed_pane_group = mock_pane_group(&mut app, Default::default());
        let reopened_pane_group = mock_pane_group(&mut app, Default::default());

        let (parent_conversation, child_conversation_id, previous_owner) = closed_pane_group
            .update(&mut app, |panes, ctx| {
                let parent_pane_id = panes.focused_pane_id(ctx);
                let parent_conversation_id = start_parent_conversation(panes, parent_pane_id, ctx);
                let mut child = AIConversation::new(false, false);
                child.set_parent_conversation_id(parent_conversation_id);
                child.set_agent_name("architect".to_string());
                let child_conversation_id = child.id();
                panes.create_hidden_child_agent_pane(child, parent_pane_id, ctx);

                let previous_owner = panes
                    .terminal_view_from_pane_id(
                        panes.child_agent_panes[&child_conversation_id],
                        ctx,
                    )
                    .unwrap();
                let parent_conversation = BlocklistAIHistoryModel::as_ref(ctx)
                    .conversation(&parent_conversation_id)
                    .unwrap()
                    .clone();
                panes.swap_active_pane_to_conversation(parent_pane_id, child_conversation_id, ctx);
                panes.detach_panes(ctx);

                (parent_conversation, child_conversation_id, previous_owner)
            });

        let restored_child = reopened_pane_group.update(&mut app, |panes, ctx| {
            let parent_pane_id = panes.focused_pane_id(ctx);
            let parent_view = panes
                .terminal_view_from_pane_id(parent_pane_id, ctx)
                .unwrap();
            let parent_conversation_id =
                restore_conversation_for_terminal_view(parent_view.id(), parent_conversation, ctx);
            BlocklistAIHistoryModel::handle(ctx).update(ctx, |history, ctx| {
                history.set_active_conversation_id(parent_conversation_id, parent_view.id(), ctx);
            });

            assert!(
                panes.ensure_hidden_child_agent_pane_for_conversation(child_conversation_id, ctx)
            );
            let child_pane_id = *panes
                .child_agent_panes
                .get(&child_conversation_id)
                .expect("an undo-retained owner must not prevent restoring the child");
            panes.swap_active_pane_to_conversation(parent_pane_id, child_conversation_id, ctx);

            assert_eq!(panes.focused_pane_id(ctx), child_pane_id);
            let child_view = panes
                .terminal_view_from_pane_id(child_pane_id, ctx)
                .unwrap();
            assert_eq!(
                child_view.as_ref(ctx).active_conversation_id(ctx),
                Some(child_conversation_id)
            );
            child_view
        });

        assert_ne!(restored_child.id(), previous_owner.id());
        closed_pane_group.update(&mut app, |panes, ctx| {
            panes.reattach_panes(ctx);
            assert!(!panes.child_agent_panes.contains_key(&child_conversation_id));
            assert_eq!(
                panes.find_pane_id_for_terminal_view(previous_owner.id(), ctx),
                None
            );
            assert_eq!(panes.visible_pane_count(), 1);
            assert!(
                panes.ensure_hidden_child_agent_pane_for_conversation(child_conversation_id, ctx)
            );
        });
        closed_pane_group.update(&mut app, |panes, ctx| {
            panes.clean_up_panes(ctx);
        });
        app.read(|ctx| {
            assert_eq!(
                BlocklistAIHistoryModel::as_ref(ctx)
                    .terminal_surface_id_for_conversation(&child_conversation_id),
                Some(restored_child.id())
            );
            assert_eq!(
                restored_child.as_ref(ctx).active_conversation_id(ctx),
                Some(child_conversation_id)
            );
        });
    });
}

#[test]
fn test_entering_parent_agent_view_skips_child_owned_by_another_pane_group() {
    let _agent_view = FeatureFlag::AgentView.override_enabled(true);

    App::test((), |mut app| async move {
        initialize_app(&mut app);
        let parent_pane_group = mock_pane_group(&mut app, Default::default());
        let other_pane_group = mock_pane_group(&mut app, Default::default());

        let (parent_conversation_id, parent_pane_id) =
            parent_pane_group.update(&mut app, |panes, ctx| {
                let parent_pane_id = get_newly_created_pane_id(panes, &[]);
                let parent_conversation_id = start_parent_conversation(panes, parent_pane_id, ctx);
                (parent_conversation_id, parent_pane_id)
            });
        let (child_conversation_id, child_owner_terminal_view_id) =
            other_pane_group.update(&mut app, |panes, ctx| {
                let child_pane_id = get_newly_created_pane_id(panes, &[]);
                let child_conversation_id =
                    restore_child_conversation(panes, child_pane_id, parent_conversation_id, ctx);
                let initial_owner_terminal_view_id = panes
                    .terminal_view_from_pane_id(child_pane_id, ctx)
                    .expect("child pane should have a terminal view")
                    .id();

                enter_agent_view_for_conversation(panes, child_pane_id, child_conversation_id, ctx);
                (child_conversation_id, initial_owner_terminal_view_id)
            });
        let initial_pane_count = parent_pane_group.update(&mut app, |panes, ctx| {
            let initial_pane_count = panes.pane_count();
            enter_agent_view_for_conversation(panes, parent_pane_id, parent_conversation_id, ctx);
            initial_pane_count
        });

        parent_pane_group.update(&mut app, |panes, ctx| {
            assert!(!panes.child_agent_panes.contains_key(&child_conversation_id));
            assert_eq!(panes.pane_count(), initial_pane_count);
            assert_eq!(
                BlocklistAIHistoryModel::as_ref(ctx)
                    .terminal_surface_id_for_conversation(&child_conversation_id),
                Some(child_owner_terminal_view_id)
            );
        });
    });
}

/// Regression test for QUALITY-925: dragging an orchestrator pane out of a
/// split into its own tab must carry its off-tree child agent panes (and
/// their `child_agent_panes` registrations) into the destination group, so
/// chip navigation keeps resolving locally there instead of falling back to
/// `FocusTerminalViewInWorkspace` (which jumped focus back to the original
/// tab and rendered a blank pane).
#[test]
fn test_moving_orchestrator_pane_to_new_group_migrates_child_agent_panes() {
    let _agent_view = FeatureFlag::AgentView.override_enabled(true);

    App::test((), |mut app| async move {
        initialize_app(&mut app);
        let source_pane_group = mock_pane_group(&mut app, Default::default());
        let destination_pane_group = mock_pane_group(&mut app, Default::default());

        // Build the source group: an orchestrator parent pane that owns two
        // off-tree hidden child agent panes.
        let (parent_pane_id, parent_terminal_view_id, child_a, child_b, child_a_pane, child_b_pane) =
            source_pane_group.update(&mut app, |panes, ctx| {
                let parent_pane_id = get_newly_created_pane_id(panes, &[]);
                let parent_terminal_view_id = panes
                    .terminal_view_from_pane_id(parent_pane_id, ctx)
                    .expect("parent pane should have a terminal view")
                    .id();
                let parent_conversation_id = start_parent_conversation(panes, parent_pane_id, ctx);

                let child_a = create_hidden_child_agent_conversation(
                    panes,
                    HiddenChildAgentConversationRequest {
                        parent_pane_id,
                        name: "Agent 1".to_string(),
                        parent_conversation_id,
                        orchestration_harness: None,
                        env_vars: HashMap::new(),
                        task_context: None,
                        is_shared_session_creator: IsSharedSessionCreator::No,
                    },
                    ctx,
                )
                .expect("first hidden child conversation should be created")
                .conversation_id;
                let child_b = create_hidden_child_agent_conversation(
                    panes,
                    HiddenChildAgentConversationRequest {
                        parent_pane_id,
                        name: "Agent 2".to_string(),
                        parent_conversation_id,
                        orchestration_harness: None,
                        env_vars: HashMap::new(),
                        task_context: None,
                        is_shared_session_creator: IsSharedSessionCreator::No,
                    },
                    ctx,
                )
                .expect("second hidden child conversation should be created")
                .conversation_id;

                let child_a_pane = *panes
                    .child_agent_panes
                    .get(&child_a)
                    .expect("first hidden child pane should be tracked");
                let child_b_pane = *panes
                    .child_agent_panes
                    .get(&child_b)
                    .expect("second hidden child pane should be tracked");
                (
                    parent_pane_id,
                    parent_terminal_view_id,
                    child_a,
                    child_b,
                    child_a_pane,
                    child_b_pane,
                )
            });

        // The destination group's own initial pane stands in for the
        // orchestrator's new home and acts as the swap anchor.
        let destination_anchor_pane =
            destination_pane_group.update(&mut app, |panes, ctx| panes.focused_pane_id(ctx));

        // Simulate the single-pane move: pull the parent's visible content
        // out (as `add_tab_from_existing_pane` would), then take its
        // off-tree children for migration.
        let migrated = source_pane_group.update(&mut app, |source, ctx| {
            let _parent_content = source.remove_pane_for_move(&parent_pane_id, ctx);
            source.take_child_agent_panes_for_parent_move(parent_terminal_view_id, ctx)
        });
        assert_eq!(
            migrated.len(),
            2,
            "both child agent panes should be taken for migration"
        );

        // The source group no longer tracks or owns the children.
        source_pane_group.read(&app, |source, _| {
            assert!(
                !source.child_agent_panes.contains_key(&child_a),
                "source must drop the first child's registration"
            );
            assert!(
                !source.child_agent_panes.contains_key(&child_b),
                "source must drop the second child's registration"
            );
            assert!(
                !source.has_pane_id(child_a_pane),
                "source must no longer own the first child's pane contents"
            );
            assert!(
                !source.has_pane_id(child_b_pane),
                "source must no longer own the second child's pane contents"
            );
        });

        // Adopt the migrated children into the destination group.
        destination_pane_group.update(&mut app, |destination, ctx| {
            destination.adopt_migrated_child_agent_panes(migrated, ctx);
        });

        // The destination group now tracks and owns every child conversation.
        destination_pane_group.read(&app, |destination, _| {
            assert_eq!(
                destination.child_agent_panes.get(&child_a),
                Some(&child_a_pane),
                "destination must register the first child to its original pane id"
            );
            assert_eq!(
                destination.child_agent_panes.get(&child_b),
                Some(&child_b_pane),
                "destination must register the second child to its original pane id"
            );
            assert!(
                destination.has_pane_id(child_a_pane),
                "destination must own the first child's pane contents"
            );
            assert!(
                destination.has_pane_id(child_b_pane),
                "destination must own the second child's pane contents"
            );
        });

        // Revealing a child in the destination resolves a LOCAL pane: the
        // child becomes the focused pane in the destination group. Before
        // the fix the child lived off-tree in the source group, so this
        // swap hit the no-local-pane fallback that dispatched
        // `FocusTerminalViewInWorkspace` and never focused a destination
        // pane.
        destination_pane_group.update(&mut app, |destination, ctx| {
            destination.swap_active_pane_to_conversation(destination_anchor_pane, child_a, ctx);
            assert_eq!(
                destination.focused_pane_id(ctx),
                child_a_pane,
                "revealing the migrated child must focus its pane locally in the destination group"
            );
        });
    });
}

#[test]
fn test_active_session_id_reset_on_last_pane_close() {
    App::test((), |mut app| async move {
        initialize_app(&mut app);
        let pane_group = mock_pane_group(&mut app, Default::default());

        pane_group.update(&mut app, |panes, ctx| {
            let terminal_id = get_newly_created_pane_id(panes, &[]);
            assert_eq!(
                panes.active_session_id(ctx),
                terminal_id.as_terminal_pane_id()
            );

            // Add a non-terminal pane (Notebook) so the pane group remains alive when terminal is closed.
            panes.add_pane_with_direction(
                Direction::Right,
                NotebookPane::new(new_notebook(ctx), ctx),
                false, /* focus_new_pane */
                ctx,
            );

            // Close the terminal.
            panes.close_pane(terminal_id, ctx);

            // active_session_id should be None after closing the last pane.
            assert_eq!(
                panes.active_session_id(ctx),
                None,
                "active_session_id should be None after closing the last pane"
            );
        });
    });
}

#[test]
fn test_close_last_pane_clears_share_modal_state() {
    let _undo_closed_panes = FeatureFlag::UndoClosedPanes.override_enabled(false);

    App::test((), |mut app| async move {
        initialize_app(&mut app);
        let pane_group = mock_pane_group(&mut app, Default::default());

        pane_group.update(&mut app, |panes, ctx| {
            let pane_id = get_newly_created_pane_id(panes, &[]);
            panes.terminal_with_open_share_block_modal = Some(
                pane_id
                    .as_terminal_pane_id()
                    .expect("newly created pane should be a terminal"),
            );

            panes.close_pane(pane_id, ctx);

            assert_eq!(panes.terminal_with_open_share_block_modal, None);
        });
    });
}

#[test]
fn test_add_pane_aborts_cleanly_when_pre_attach_returns_false() {
    App::test((), |mut app| async move {
        initialize_app(&mut app);
        let pane_group = mock_pane_group(&mut app, Default::default());

        pane_group.update(&mut app, |panes, ctx| {
            let before_snapshot = panes.snapshot(ctx);
            let before_count = panes.pane_count();

            panes.add_pane_with_direction(
                Direction::Right,
                PreAttachReturnsFalsePane::new(ctx),
                true, /* focus_new_pane */
                ctx,
            );

            assert_eq!(panes.pane_count(), before_count);
            assert_eq!(panes.snapshot(ctx), before_snapshot);
        });
    });
}

#[test]
fn test_focus_notebook() {
    App::test((), |mut app| async move {
        initialize_app(&mut app);
        let pane_group = mock_pane_group(&mut app, Default::default());

        pane_group.update(&mut app, |panes, ctx| {
            let first_terminal_id = get_newly_created_pane_id(panes, &[]);

            // Add a notebook to the left.
            panes.add_pane_with_direction(
                Direction::Left,
                NotebookPane::new(new_notebook(ctx), ctx),
                true, /* focus_new_pane */
                ctx,
            );
            let notebook_id = get_newly_created_pane_id(panes, &[first_terminal_id]);

            // The new pane should be focused, but the terminal is still the active session.
            assert_eq!(panes.focused_pane_id(ctx), notebook_id);
            assert_eq!(
                panes.active_session_id(ctx).map(Into::into),
                Some(first_terminal_id)
            );
            assert_eq!(
                split_pane_state(panes, first_terminal_id, ctx),
                SplitPaneState::InSplitPane(PaneState::Unfocused)
            );
            assert!(is_active_session(panes, first_terminal_id, ctx));
            assert_eq!(
                split_pane_state(panes, notebook_id, ctx),
                SplitPaneState::InSplitPane(PaneState::Focused)
            );

            // Add a terminal below.
            panes.add_terminal_pane(Direction::Down, None, ctx);
            let second_terminal_id =
                get_newly_created_pane_id(panes, &[first_terminal_id, notebook_id]);

            // The new terminal should be both focused and the active session.
            assert_eq!(panes.focused_pane_id(ctx), second_terminal_id);
            assert_eq!(
                panes.active_session_id(ctx).map(Into::into),
                Some(second_terminal_id)
            );
            assert_eq!(
                split_pane_state(panes, first_terminal_id, ctx),
                SplitPaneState::InSplitPane(PaneState::Unfocused)
            );
            assert!(!is_active_session(panes, first_terminal_id, ctx));
            assert_eq!(
                split_pane_state(panes, second_terminal_id, ctx),
                SplitPaneState::InSplitPane(PaneState::Focused)
            );
            assert!(is_active_session(panes, second_terminal_id, ctx));
            assert_eq!(
                split_pane_state(panes, notebook_id, ctx),
                SplitPaneState::InSplitPane(PaneState::Unfocused)
            );

            // Close the new terminal. Focus should switch to the notebook, and the first terminal
            // session will activate.
            panes.close_pane(second_terminal_id, ctx);
            assert_eq!(panes.focused_pane_id(ctx), notebook_id);
            assert_eq!(
                panes.active_session_id(ctx).map(Into::into),
                Some(first_terminal_id)
            );
            assert_eq!(
                split_pane_state(panes, first_terminal_id, ctx),
                SplitPaneState::InSplitPane(PaneState::Unfocused)
            );
            assert_eq!(
                split_pane_state(panes, notebook_id, ctx),
                SplitPaneState::InSplitPane(PaneState::Focused)
            );
            assert!(is_active_session(panes, first_terminal_id, ctx));
        })
    });
}

#[test]
fn test_group_without_terminals() {
    App::test((), |mut app| async move {
        initialize_app(&mut app);
        let pane_group = mock_pane_group(&mut app, Default::default());

        pane_group.update(&mut app, |panes, ctx| {
            let terminal_id = get_newly_created_pane_id(panes, &[]);

            // Add a notebook to the left.
            panes.add_pane_with_direction(
                Direction::Left,
                NotebookPane::new(new_notebook(ctx), ctx),
                true, /* focus_new_pane */
                ctx,
            );
            let notebook_id = get_newly_created_pane_id(panes, &[terminal_id]);

            // Close the terminal, which should leave the group without an active session.
            panes.close_pane(terminal_id, ctx);
            assert_eq!(panes.focused_pane_id(ctx), notebook_id);
            assert_eq!(panes.active_session_id(ctx), None);
            assert_eq!(
                split_pane_state(panes, notebook_id, ctx),
                SplitPaneState::NotInSplitPane
            );
        });
    });
}

#[test]
fn test_close_active_session() {
    App::test((), |mut app| async move {
        initialize_app(&mut app);
        let pane_group = mock_pane_group(&mut app, Default::default());

        pane_group.update(&mut app, |panes, ctx| {
            // Add two terminal sessions.
            let first_terminal_id = get_newly_created_pane_id(panes, &[]);
            panes.add_terminal_pane(Direction::Up, None, ctx);
            let second_terminal_id = get_newly_created_pane_id(panes, &[first_terminal_id]);

            // Add a notebook to the left.
            panes.add_pane_with_direction(
                Direction::Left,
                NotebookPane::new(new_notebook(ctx), ctx),
                true, /* focus_new_pane */
                ctx,
            );
            let notebook_id =
                get_newly_created_pane_id(panes, &[first_terminal_id, second_terminal_id]);
            assert_eq!(panes.focused_pane_id(ctx), notebook_id);
            assert_eq!(
                panes.active_session_id(ctx).map(Into::into),
                Some(second_terminal_id)
            );

            // Close the active session, which should leave the notebook focused and activate the
            // remaining session.
            panes.close_pane(second_terminal_id, ctx);
            assert_eq!(panes.focused_pane_id(ctx), notebook_id);
            assert_eq!(
                panes.active_session_id(ctx).map(Into::into),
                Some(first_terminal_id)
            );
            assert_eq!(
                split_pane_state(panes, first_terminal_id, ctx),
                SplitPaneState::InSplitPane(PaneState::Unfocused)
            );
            assert!(is_active_session(panes, first_terminal_id, ctx));

            // Now, focus the remaining session, which should keep it activated.
            panes.focus_pane_by_id(first_terminal_id, ctx);
            assert_eq!(panes.focused_pane_id(ctx), first_terminal_id);
            assert_eq!(
                panes.active_session_id(ctx).map(Into::into),
                Some(first_terminal_id)
            );
            assert_eq!(
                split_pane_state(panes, first_terminal_id, ctx),
                SplitPaneState::InSplitPane(PaneState::Focused)
            );
            assert_eq!(
                split_pane_state(panes, notebook_id, ctx),
                SplitPaneState::InSplitPane(PaneState::Unfocused)
            );
            assert!(is_active_session(panes, first_terminal_id, ctx));
        });
    });
}

#[test]
fn test_update_session_visibility() {
    App::test((), |mut app| async move {
        initialize_app(&mut app);

        let pane_group = mock_pane_group(&mut app, Default::default());
        pane_group.update(&mut app, |panes, ctx| {
            // Assert that there is no active window.
            WindowManager::handle(ctx).read(ctx, |state, _| {
                assert_eq!(state.stage(), ApplicationStage::Starting);
                assert!(state.active_window().is_none());
            });

            fn visibility_matches(panes: &PaneGroup, expected: bool, ctx: &ViewContext<PaneGroup>) {
                for data in panes.panes_of::<TerminalPane>() {
                    let view = data.terminal_view(ctx).as_ref(ctx);
                    assert_eq!(
                        view.was_ever_visible(),
                        expected,
                        "View {} visibility was {}, expected {}",
                        data.terminal_view(ctx).id(),
                        view.was_ever_visible(),
                        expected
                    );
                }
            }

            // Add pane Left.
            panes.add_terminal_pane(Direction::Left, None, ctx);

            // Assert that neither of the panes are marked as visible (due
            // to the fact that the window is not active).
            visibility_matches(panes, false, ctx);

            let window_id = ctx.window_id();
            WindowManager::handle(ctx).update(ctx, |state, ctx| {
                state.overwrite_for_test(ApplicationStage::Active, Some(window_id));
                ctx.notify();
            });

            // Assert that both of the panes are still not marked as
            // visible, given the fact that the pane group is not focused.
            visibility_matches(panes, false, ctx);

            panes.focus(ctx);

            // Assert that both of the panes are now visible.
            visibility_matches(panes, true, ctx);
        })
    });
}

#[test]
fn test_initial_widths_are_computed_correctly() {
    use launch_config::PaneTemplateType::*;

    App::test((), |mut app| async move {
        initialize_app(&mut app);

        // Define a simple macro to help us create new leaf panes.
        macro_rules! leaf_pane {
            () => {
                PaneTemplate {
                    is_focused: None,
                    cwd: "".into(),
                    commands: vec![],
                    pane_mode: PaneMode::Terminal,
                    shell: None,
                }
            };
        }

        // Pick an arbitrary initial window that isn't the same as the
        // fallback value.
        let window_width = 864.;
        let window_height = 636.;
        assert_ne!(window_width, FALLBACK_INITIAL_WINDOW_SIZE.x());
        assert_ne!(window_height, FALLBACK_INITIAL_WINDOW_SIZE.y());

        // Create a template that looks like the following, with each pane
        // numbered by its index in the pane group:
        //
        //  ---------------------
        //  |         0         |
        //  | __________________|
        //  |     1   |____2____|
        //  | ________|____3____|
        //  |   4  |   5  |  6  |
        //  |      |      |     |
        //  ---------------------
        let template = PaneBranchTemplate {
            split_direction: launch_config::SplitDirection::Vertical,
            panes: vec![
                leaf_pane!(),
                PaneBranchTemplate {
                    split_direction: launch_config::SplitDirection::Horizontal,
                    panes: vec![
                        leaf_pane!(),
                        PaneBranchTemplate {
                            split_direction: launch_config::SplitDirection::Vertical,
                            panes: vec![leaf_pane!(), leaf_pane!()],
                        },
                    ],
                },
                PaneBranchTemplate {
                    split_direction: launch_config::SplitDirection::Horizontal,
                    panes: vec![leaf_pane!(), leaf_pane!(), leaf_pane!()],
                },
            ],
        };

        let window_size = Vector2F::new(window_width, window_height);
        let pane_group = mock_pane_group(
            &mut app,
            MockOptions {
                layout: PanesLayout::Template(template),
                window_bounds: WindowBounds::ExactPosition(RectF::new(
                    Vector2F::zero(),
                    window_size,
                )),
            },
        );

        // Assert that the window created by the call to `mock_pane_group`
        // has the expected bounds.
        let window_id = app.read(|ctx| pane_group.window_id(ctx));
        app.update(|ctx| {
            assert_eq!(
                Some(window_size),
                ctx.window_bounds(&window_id).map(|rect| rect.size())
            );
        });

        let pane_group_width = window_width - 2.0 * workspace::WORKSPACE_PADDING;
        let pane_group_height =
            window_height - workspace::TOTAL_TAB_BAR_HEIGHT - 2.0 * workspace::WORKSPACE_PADDING;

        pane_group.read(&app, |pane_group, ctx| {
            // Make assertions about the expected widths of the various
            // panes.
            assert_eq!(
                pane_group
                    .terminal_view_at_pane_index(0, ctx)
                    .unwrap()
                    .as_ref(ctx)
                    .size_info()
                    .pane_width_px()
                    .as_f32(),
                pane_group_width,
                "Pane with index 0 had unexpected width!"
            );
            let half_width = (pane_group_width - tree::get_divider_thickness()) / 2.;
            for i in 1..=3 {
                assert_eq!(
                    pane_group
                        .terminal_view_at_pane_index(i, ctx)
                        .unwrap()
                        .as_ref(ctx)
                        .size_info()
                        .pane_width_px()
                        .as_f32(),
                    half_width,
                    "Pane with index {i} had unexpected width!"
                );
            }
            let one_third_width = (pane_group_width - (2. * tree::get_divider_thickness())) / 3.;
            for i in 4..=6 {
                assert_eq!(
                    pane_group
                        .terminal_view_at_pane_index(i, ctx)
                        .unwrap()
                        .as_ref(ctx)
                        .size_info()
                        .pane_width_px()
                        .as_f32(),
                    one_third_width,
                    "Pane with index {i} had unexpected width!"
                );
            }

            // Make assertions about the expected heights of the various
            // panes.
            let one_third_height = (pane_group_height - (2. * tree::get_divider_thickness())) / 3.;
            for i in (0..=1).chain(4..=6) {
                assert_eq!(
                    pane_group
                        .terminal_view_at_pane_index(i, ctx)
                        .unwrap()
                        .as_ref(ctx)
                        .size_info()
                        .pane_height_px()
                        .as_f32(),
                    one_third_height,
                    "Pane with index {i} had unexpected height!"
                );
            }
            let one_sixth_height = (pane_group_height - (5. * tree::get_divider_thickness())) / 6.;
            for i in 2..=3 {
                assert_eq!(
                    pane_group
                        .terminal_view_at_pane_index(i, ctx)
                        .unwrap()
                        .as_ref(ctx)
                        .size_info()
                        .pane_height_px()
                        .as_f32(),
                    one_sixth_height,
                    "Pane with index {i} had unexpected height!"
                );
            }
        });
    });
}

#[test]
fn test_is_terminal_pane_being_shared() {
    App::test((), |mut app| async move {
        initialize_app(&mut app);

        let pane_group = mock_pane_group(&mut app, Default::default());
        pane_group.update(&mut app, |panes, ctx| {
            assert!(!panes.is_terminal_pane_being_shared(ctx));

            // Add another pane; the pane group should still be "unshared".
            panes.add_terminal_pane(Direction::Left, None, ctx);
            assert!(!panes.is_terminal_pane_being_shared(ctx));

            // Make one of the terminal panes shared. There is now at least one terminal pane being shared.
            panes
                .terminal_session_by_pane_index(0)
                .expect("terminal pane exists")
                .terminal_manager(ctx)
                .as_ref(ctx)
                .model()
                .lock()
                .set_shared_session_status(SharedSessionStatus::ActiveSharer);
            assert!(panes.is_terminal_pane_being_shared(ctx));
        });
    });
}

#[test]
fn test_number_of_shared_panes() {
    App::test((), |mut app| async move {
        initialize_app(&mut app);
        let pane_group = mock_pane_group(&mut app, Default::default());

        pane_group.update(&mut app, |panes, ctx| {
            // We have two terminal sessions. Neither is shared
            let first_pane_id = get_newly_created_pane_id(panes, &[]);
            panes.add_terminal_pane(Direction::Up, None, ctx);
            assert_eq!(panes.number_of_shared_sessions(ctx), 0);

            // Make one pane shared
            panes
                .terminal_manager(0, ctx)
                .unwrap()
                .as_ref(ctx)
                .model()
                .lock()
                .set_shared_session_status(SharedSessionStatus::ActiveSharer);
            assert_eq!(panes.number_of_shared_sessions(ctx), 1);

            // Make both panes shared
            panes
                .terminal_manager(1, ctx)
                .unwrap()
                .as_ref(ctx)
                .model()
                .lock()
                .set_shared_session_status(SharedSessionStatus::ActiveSharer);
            assert_eq!(panes.number_of_shared_sessions(ctx), 2);

            // Close a pane
            panes.close_pane(first_pane_id, ctx);
            assert_eq!(panes.number_of_shared_sessions(ctx), 1);
        });
    });
}

#[test]
fn test_start_shared_session_from_modal() {
    let _guard = FeatureFlag::CreatingSharedSessions.override_enabled(true);
    App::test((), |mut app| async move {
        initialize_app(&mut app);
        let pane_group = mock_pane_group(&mut app, Default::default());

        pane_group.update(&mut app, |pane_group, ctx| {
            let terminal_pane = pane_group.terminal_session_by_pane_index(0).unwrap();
            let terminal_pane_id = terminal_pane.terminal_pane_id();
            let terminal_model = terminal_pane.terminal_manager(ctx).as_ref(ctx).model();

            assert!(matches!(
                terminal_model.lock().shared_session_status(),
                SharedSessionStatus::NotShared
            ));

            pane_group.open_share_session_modal(
                terminal_pane_id,
                SharedSessionActionSource::PaneHeader,
                ctx,
            );
            assert!(pane_group.terminal_with_open_share_session_modal.is_some());
            assert_eq!(
                pane_group
                    .share_session_modal
                    .as_ref(ctx)
                    .terminal_pane_id(),
                Some(terminal_pane_id)
            );

            pane_group.handle_share_session_modal_event(
                &ShareSessionModalEvent::StartSharing {
                    terminal_pane_id,
                    scrollback_type: SharedSessionScrollbackType::None,
                    source: SharedSessionActionSource::PaneHeader,
                },
                ctx,
            );
            assert!(pane_group.terminal_with_open_share_session_modal.is_none());
            assert!(matches!(
                terminal_model.lock().shared_session_status(),
                SharedSessionStatus::SharePending
            ));
        });

        // Wait for one tick of the event loop for the share to be started.
        pane_group.read(&app, |pane_group, ctx| {
            let terminal_view = pane_group
                .terminal_view_at_pane_index(0, ctx)
                .unwrap()
                .to_owned();
            let model = terminal_view.as_ref(ctx).model.lock();
            assert!(matches!(
                model.shared_session_status(),
                SharedSessionStatus::ActiveSharer
            ));

            let manager = shared_session::manager::Manager::as_ref(ctx);
            let shared_views = manager.shared_views(ctx).collect_vec();
            assert_eq!(shared_views.len(), 1);
            assert_eq!(shared_views[0].id(), terminal_view.id());

            let terminal_pane = pane_group.terminal_session_by_pane_index(0).unwrap();
            assert!(
                terminal_pane
                    .pane_view()
                    .as_ref(ctx)
                    .header()
                    .as_ref(ctx)
                    .has_shareable_object(ctx)
            );
        });
    });
}

/// TODO: look into moving this test somewhere more suitable.
/// Currently, the pane group is responsible for creating and owning
/// the terminal manager, which in turn owns the Network model for the share.
#[test]
fn test_stop_shared_session() {
    let _guard = FeatureFlag::CreatingSharedSessions.override_enabled(true);

    App::test((), |mut app| async move {
        initialize_app(&mut app);
        let pane_group = mock_pane_group(&mut app, Default::default());

        // Start the shared session.
        pane_group.update(&mut app, |pane_group, ctx| {
            let terminal_pane = pane_group.terminal_session_by_pane_index(0).unwrap();
            let terminal_view = terminal_pane.terminal_view(ctx);
            terminal_view.update(ctx, |terminal_view, ctx| {
                terminal_view.attempt_to_share_session(
                    SharedSessionScrollbackType::None,
                    None,
                    SharedSessionSource::user(None),
                    false,
                    ctx,
                );
            });
        });

        // Wait for one tick of the event loop for the share to be started.
        pane_group.read(&app, |pane_group, ctx| {
            let terminal_model = pane_group
                .terminal_session_by_pane_index(0)
                .unwrap()
                .to_owned()
                .terminal_manager(ctx)
                .as_ref(ctx)
                .model();
            assert!(matches!(
                terminal_model.lock().shared_session_status(),
                SharedSessionStatus::ActiveSharer
            ));
        });

        // Stop the shared session.
        pane_group.update(&mut app, |pane_group, ctx| {
            let terminal_pane = pane_group.terminal_session_by_pane_index(0).unwrap();
            let terminal_view = terminal_pane.terminal_view(ctx);
            terminal_view.update(ctx, |terminal_view, ctx| {
                terminal_view.stop_sharing_session(SharedSessionActionSource::PaneHeader, ctx);
            });
        });

        // Ensure the state is correct after stopping.
        pane_group.update(&mut app, |pane_group, ctx| {
            let terminal_pane = pane_group.terminal_session_by_pane_index(0).unwrap();
            let terminal_manager = terminal_pane
                .terminal_manager(ctx)
                .as_ref(ctx)
                .as_any()
                .downcast_ref::<TerminalManager<TerminalView>>()
                .unwrap();
            let terminal_model = terminal_pane.terminal_manager(ctx).as_ref(ctx).model();

            assert!(terminal_manager.session_sharer().borrow().is_none());
            assert!(matches!(
                terminal_model.lock().shared_session_status(),
                SharedSessionStatus::NotShared
            ));

            let manager = shared_session::manager::Manager::as_ref(ctx);
            let shared_views = manager.shared_views(ctx).collect_vec();
            assert!(shared_views.is_empty());

            assert!(
                !terminal_pane
                    .pane_view()
                    .as_ref(ctx)
                    .header()
                    .as_ref(ctx)
                    .has_shareable_object(ctx)
            );
        });
    });
}

#[test]
fn test_navigation_skips_hidden_closed_panes() {
    let _guard = FeatureFlag::UndoClosedPanes.override_enabled(true);
    App::test((), |mut app| async move {
        initialize_app(&mut app);
        let pane_group = mock_pane_group(&mut app, Default::default());

        pane_group.update(&mut app, |panes, ctx| {
            // Add second terminal to the right to create a horizontal pair
            panes.add_terminal_pane(Direction::Right, None, ctx);

            // Add third terminal; place it to the right of current focus
            panes.add_terminal_pane(Direction::Right, None, ctx);

            // Determine ordered visible panes by index 0..2
            let a = panes.pane_id_by_index(0).expect("pane 0 exists");
            let b = panes.pane_id_by_index(1).expect("pane 1 exists");
            let c = panes.pane_id_by_index(2).expect("pane 2 exists");

            // Focus C and confirm prev would be B when all are visible
            panes.focus_pane_by_id(c, ctx);
            assert_eq!(panes.prev_pane_id_navigation(c), Some(b));

            // Close B (it will be hidden for undo and excluded from visible navigation)
            panes.close_pane(b, ctx);

            // Now prev from C should skip B and go to A
            assert_eq!(panes.prev_pane_id_navigation(c), Some(a));

            // And next from A should skip B and go to C
            assert_eq!(panes.next_pane_id(a), Some(c));
        })
    });
}

/// Regression test: closing a host pane on the non-undo `close_pane` branch
/// must clear its entry from `transitively_shared_child_panes`. The undo
/// branch relies on `cleanup_closed_pane` to call
/// `forget_transitively_shared_pane`, but the non-undo branch destroys the
/// pane directly and previously skipped that cleanup, leaking stale entries.
#[test]
fn test_close_pane_clears_transitively_shared_child_entry_on_non_undo_branch() {
    let _undo_closed_panes = FeatureFlag::UndoClosedPanes.override_enabled(false);

    App::test((), |mut app| async move {
        initialize_app(&mut app);
        let pane_group = mock_pane_group(&mut app, Default::default());

        pane_group.update(&mut app, |panes, ctx| {
            let host_pane_id = get_newly_created_pane_id(panes, &[]);

            // Add a sibling terminal so the host close does not trip the
            // `pane_count() == 1` early return in `close_pane`'s non-undo
            // branch.
            panes.add_terminal_pane(Direction::Right, None, ctx);

            // Cascade an off-tree transitively-shared child onto the host
            // pane id; this populates `transitively_shared_child_panes`.
            let child_pane_id = panes.insert_terminal_pane_hidden_for_child_agent(
                host_pane_id,
                HashMap::new(),
                IsSharedSessionCreator::Yes {
                    source: SharedSessionSource::user(Some("host-task".to_string())),
                },
                ctx,
            );

            assert!(
                panes
                    .transitively_shared_child_panes
                    .get(&host_pane_id)
                    .is_some_and(|children| children.contains(&child_pane_id.into())),
                "setup precondition: host should track its transitively-shared child"
            );

            // Close the host via the non-undo branch.
            panes.close_pane(host_pane_id, ctx);

            assert!(
                !panes
                    .transitively_shared_child_panes
                    .contains_key(&host_pane_id),
                "host entry must be cleared after close_pane on the non-undo branch"
            );
        })
    });
}

// Ensures that we always show the pane header for terminal panes, regardless of split state.
#[test]
fn test_terminal_pane_headers() {
    App::test((), |mut app| async move {
        initialize_app(&mut app);
        let pane_group = mock_pane_group(&mut app, Default::default());

        // There should be a single terminal pane to start and the pane header should not be shown.
        pane_group.read(&app, |pane_group, ctx| {
            assert_eq!(pane_group.pane_contents.len(), 1);

            let terminal_panes = pane_group.panes_of::<TerminalPane>().collect_vec();
            assert_eq!(terminal_panes.len(), 1);

            let pane_view = terminal_panes[0].pane_view();
            let header_visible = pane_view
                .as_ref(ctx)
                .header()
                .as_ref(ctx)
                .is_visible_in_pane_group();
            assert!(header_visible);
        });

        // Create a terminal split pane.
        pane_group.update(&mut app, |pane_group, ctx| {
            pane_group.add_terminal_pane(Direction::Left, None, ctx);
        });

        // There should be two terminal panes and they should both have the pane header.
        pane_group.read(&app, |pane_group, ctx| {
            assert_eq!(pane_group.pane_contents.len(), 2);

            let terminal_panes = pane_group.panes_of::<TerminalPane>().collect_vec();
            assert_eq!(terminal_panes.len(), 2);

            for terminal_pane in terminal_panes {
                let pane_view = terminal_pane.pane_view();
                assert!(
                    pane_view
                        .as_ref(ctx)
                        .header()
                        .as_ref(ctx)
                        .is_visible_in_pane_group()
                );
            }
        });

        // Close one of the panes; the remaining pane should still have a header.
        pane_group.update(&mut app, |pane_group, ctx| {
            pane_group.close_pane(pane_group.focused_pane_id(ctx), ctx);
        });

        pane_group.read(&app, |pane_group, ctx| {
            assert_eq!(pane_group.pane_contents.len(), 1);

            let terminal_panes = pane_group.panes_of::<TerminalPane>().collect_vec();
            assert_eq!(terminal_panes.len(), 1);

            let pane_view = terminal_panes[0].pane_view();
            assert!(
                pane_view
                    .as_ref(ctx)
                    .header()
                    .as_ref(ctx)
                    .is_visible_in_pane_group()
            );
        });

        // Create a non-terminal split pane. Terminal pane header remains visible.
        pane_group.update(&mut app, |pane_group, ctx| {
            pane_group.add_pane_with_direction(
                Direction::Left,
                NotebookPane::new(new_notebook(ctx), ctx),
                true, /* focus_new_pane */
                ctx,
            );
        });

        pane_group.read(&app, |pane_group, ctx| {
            assert_eq!(pane_group.pane_contents.len(), 2);

            let terminal_panes = pane_group.panes_of::<TerminalPane>().collect_vec();
            assert_eq!(terminal_panes.len(), 1);

            let pane_view = terminal_panes[0].pane_view();
            assert!(
                pane_view
                    .as_ref(ctx)
                    .header()
                    .as_ref(ctx)
                    .is_visible_in_pane_group()
            );
        });
    });
}

/// Tests that focusing two different panes in quick succession does not cause
/// an infinite loop of focus changes, as outlined in this PR's description:
/// https://github.com/warpdotdev/warp-internal/pull/8990
#[cfg_attr(windows, ignore = "TODO(CORE-3626)")]
#[test]
fn test_pane_focus_does_not_have_an_infinite_event_loop() {
    App::test((), |mut app| async move {
        initialize_app(&mut app);

        // Create a pane group with two terminal panes that will fight for
        // focus.
        let mock_options = MockOptions {
            layout: PanesLayout::Template(PaneTemplateType::PaneBranchTemplate {
                split_direction: crate::launch_configs::launch_config::SplitDirection::Horizontal,
                panes: vec![
                    PaneTemplateType::PaneTemplate {
                        is_focused: Some(true),
                        cwd: "/".into(),
                        commands: vec![],
                        pane_mode: PaneMode::Terminal,
                        shell: None,
                    },
                    PaneTemplateType::PaneTemplate {
                        is_focused: None,
                        cwd: "/".into(),
                        commands: vec![],
                        pane_mode: PaneMode::Terminal,
                        shell: None,
                    },
                ],
            }),
            ..Default::default()
        };
        let pane_group = mock_pane_group(&mut app, mock_options);

        // The cycle requires that we are constantly trying to focus the input.
        // An active and long-running block causes focus to move to the
        // terminal instead of the input, so we need to wait until we've
        // finished bootstrapping to ensure no such block will exist.
        assert_eventually!(
            2000 => {
                let mut all_terminals_bootstrapped = true;
                pane_group.update(&mut app, |pane_group, ctx| {
                    pane_group.for_all_terminal_panes(|terminal_view, _ctx| {
                        let model = terminal_view.model.lock();
                        let active_block = model.block_list().active_block();
                        if active_block.bootstrap_stage() != crate::terminal::model::bootstrap::BootstrapStage::PostBootstrapPrecmd ||
                            active_block.is_active_and_long_running() {
                            all_terminals_bootstrapped = false;
                        }
                    }, ctx);
                });
                all_terminals_bootstrapped
            },
            "timed out after ~10s waiting for terminals to finish bootstrapping"
        );

        pane_group.update(&mut app, |pane_group, ctx| {
            // Switch panes twice in quick succession.  We want to make
            // sure the test terminates and doesn't get into an infinite
            // loop.
            pane_group.navigate_next_pane(ctx);
            pane_group.navigate_next_pane(ctx);
        });
    });
}

/// A view to help us react to focus changes and know that they were processed
/// synchronously, not asynchronously (via an Effect::Event).
struct FocusDetectionView {
    pane_group: ViewHandle<PaneGroup>,
    new_focused_pane_id: Option<PaneId>,
}

impl FocusDetectionView {
    fn new(pane_group: ViewHandle<PaneGroup>, ctx: &mut ViewContext<Self>) -> Self {
        ctx.subscribe_to_view(&pane_group, |me, pane_group, event, ctx| {
            let Event::OpenPromptEditor = event else {
                return;
            };
            // This event is enqueued by us after the `Focus` effect, and so
            // by the time we receive it, application focus will have been
            // moved to the second pane, and (crucially) the pane group should
            // have updated its internal state accordingly (which is what we're
            // asserting here).

            let new_focused_pane_id = me
                .new_focused_pane_id
                .expect("should have set this already");
            pane_group.read(ctx, |pane_group, ctx| {
                assert_eq!(pane_group.focused_pane_id(ctx), new_focused_pane_id);
                assert_eq!(
                    pane_group.active_session_id(ctx),
                    new_focused_pane_id.as_terminal_pane_id()
                );
            });
        });
        Self {
            pane_group,
            new_focused_pane_id: None,
        }
    }
}

impl Entity for FocusDetectionView {
    type Event = ();
}

impl View for FocusDetectionView {
    fn ui_name() -> &'static str {
        "FocusDetectionView"
    }

    fn render(&self, _app: &AppContext) -> Box<dyn Element> {
        ChildView::new(&self.pane_group).finish()
    }
}

impl TypedActionView for FocusDetectionView {
    type Action = ();
}

/// This test ensures that a change in application focus causes the pane group
/// focused pane to update synchronously, without needing to wait for effect
/// flushing to occur.
///
/// The goal is to avoid situations where a delayed response to application
/// focus changes leads to an infinite loop of focusing and re-focusing two
/// different panes.
#[test]
fn test_focused_pane_is_synchronized_with_application_focus() {
    App::test((), |mut app| async move {
        initialize_app(&mut app);

        // Create a pane group with two terminal panes, so that we can move
        // focus and observe the effects.
        let panes_layout = PanesLayout::Template(PaneTemplateType::PaneBranchTemplate {
            split_direction: crate::launch_configs::launch_config::SplitDirection::Horizontal,
            panes: vec![
                PaneTemplateType::PaneTemplate {
                    is_focused: Some(true),
                    cwd: "/".into(),
                    commands: vec![],
                    pane_mode: PaneMode::Terminal,
                    shell: None,
                },
                PaneTemplateType::PaneTemplate {
                    is_focused: None,
                    cwd: "/".into(),
                    commands: vec![],
                    pane_mode: PaneMode::Terminal,
                    shell: None,
                },
            ],
        });

        let tips_model = app.add_model(|_| TipsCompleted::default());
        let (_, root_view) =
            app.add_window_with_bounds(WindowStyle::NotStealFocus, WindowBounds::Default, |ctx| {
                let user_default_shell_changed_banner_dismissal_model_handle =
                    ctx.add_model(|_| BannerState::default());
                let block_lists = Arc::new(HashMap::new());
                let pane_group = ctx.add_typed_action_view(|ctx| {
                    PaneGroup::new_with_panes_layout(
                        tips_model,
                        user_default_shell_changed_banner_dismissal_model_handle,
                        ServerApiProvider::as_ref(ctx).get(),
                        panes_layout,
                        block_lists,
                        None,
                        ctx,
                    )
                });

                FocusDetectionView::new(pane_group, ctx)
            });
        let pane_group = root_view.read(&app, |root_view, _ctx| root_view.pane_group.clone());

        let (focused_pane_id, active_session_id) = pane_group.read(&app, |pane_group, ctx| {
            (
                pane_group.focused_pane_id(ctx),
                pane_group.active_session_id(ctx),
            )
        });

        let second_pane_id = pane_group.read(&app, |pane_group, _ctx| {
            pane_group
                .pane_ids()
                .find(|pane_id| *pane_id != focused_pane_id)
                .expect("should have more than one pane")
        });

        // Verify that the "second" pane is not focused or active.
        assert_ne!(focused_pane_id, second_pane_id);
        assert_ne!(active_session_id, second_pane_id.as_terminal_pane_id());

        root_view.update(&mut app, |root_view, _ctx| {
            root_view.new_focused_pane_id = Some(second_pane_id);
        });

        pane_group.update(&mut app, |pane_group, ctx| {
            // First, request a change of application focus to the second
            // pane's terminal view.
            pane_group
                .terminal_view_from_pane_id(second_pane_id, ctx)
                .expect("second pane is a terminal pane")
                .update(ctx, |_terminal_view, ctx| {
                    ctx.focus_self();
                });

            // Second, emit an event on the pane group to trigger assertion
            // logic in the FocusDetectionView.  This event effect is enqueued after
            // the focus effect but before the focus effect is processed, meaning
            // it will observe any changes that occurred synchronously as part
            // of the focus effect but will _not_ observe any changes that result
            // from events dispatched during focus handling.
            //
            // We use `OpenPromptEditor` because we can be confident that
            // nothing else above may have emitted this event.
            //
            // IMPORTANT: This MUST be emitted in the same pane group update
            // during which we focus the terminal view, to ensure that the
            // effect queue doesn't get processed or further modified before we
            // enqueue this event on the effect queue.
            ctx.emit(Event::OpenPromptEditor);
        });
    });
}

/// APP-5243: closing a file pane only hides it while undo-close is available, and the same view is
/// reattached without reopening its file. Releasing the file on close would therefore leave a
/// restored pane rendering content that can never update again. The file is released only once the
/// pane is permanently discarded.
#[cfg(feature = "local_fs")]
#[test]
fn test_undo_close_keeps_a_file_pane_watching_its_file() {
    use warp_files::FileModel;

    let _undo_closed_panes = FeatureFlag::UndoClosedPanes.override_enabled(true);

    App::test((), |mut app| async move {
        initialize_app(&mut app);
        app.add_singleton_model(FileModel::new);
        let pane_group = mock_pane_group(&mut app, Default::default());

        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("notes.md");
        std::fs::write(&path, "# before").expect("write file");

        pane_group.update(&mut app, |panes, ctx| {
            let pane = FilePane::new(
                Some(LocalOrRemotePath::Local(path.clone())),
                None,
                None,
                ctx,
            );
            panes.add_pane_with_direction(Direction::Right, pane, true, ctx);
        });

        let (file_pane_id, file_view) = pane_group.read(&app, |panes, ctx| {
            panes
                .file_notebook_panes(ctx)
                .next()
                .expect("the file pane should exist")
        });

        // Let the read settle so the pane is fully loaded and watching.
        let loaded = file_view.update(&mut app, |view, ctx| {
            let file_id = view.file_id_for_test().expect("the file should be open");
            let future_handle = FileModel::as_ref(ctx)
                .get_future_handle(file_id)
                .expect("Loading future should be present");
            ctx.await_spawned_future(future_handle.future_id())
        });
        loaded.await;

        // Close the way the pane header's close button does, which is the path that reaches
        // `BackingView::close` before the pane group hides the pane.
        file_view.update(&mut app, BackingView::close);
        pane_group.update(&mut app, |panes, ctx| {
            assert!(
                panes.is_pane_hidden_for_close(file_pane_id),
                "closing should hide the pane for undo rather than discard it"
            );
            assert!(
                panes.restore_closed_pane(file_pane_id, ctx),
                "the closed pane should be restorable"
            );
        });

        app.read(|ctx| {
            let file_id = file_view
                .as_ref(ctx)
                .file_id_for_test()
                .expect("a restored pane should still hold its file open");
            assert!(
                FileModel::as_ref(ctx).file_path(file_id).is_some(),
                "a restored pane should still be tracked by the file model"
            );
        });

        // Permanently discarding the pane does release it.
        pane_group.update(&mut app, |panes, ctx| {
            panes.close_pane(file_pane_id, ctx);
            panes.cleanup_closed_pane(file_pane_id, ctx);
        });

        app.read(|ctx| {
            assert!(
                file_view.as_ref(ctx).file_id_for_test().is_none(),
                "a permanently discarded pane should release its file"
            );
        });
    });
}

struct PaneGroupExitObserver {
    exited: bool,
}

impl Entity for PaneGroupExitObserver {
    type Event = ();
}

fn setup_bootstrapped_terminal_pane_group(
    app: &mut App,
    mode: ExecutionMode,
) -> (
    ViewHandle<PaneGroup>,
    PaneId,
    ViewHandle<TerminalView>,
    ModelHandle<PaneGroupExitObserver>,
) {
    initialize_app(app);
    #[cfg(not(target_family = "wasm"))]
    app.add_singleton_model(crate::system::SystemInfo::new);
    let execution_mode = app.add_model(|ctx| AppExecutionMode::new(mode, false, ctx));
    AppExecutionMode::handle(app).update(app, |current, ctx| {
        *current = execution_mode.as_ref(ctx).clone();
    });

    let pane_group = mock_pane_group(app, Default::default());
    let exit_observer = app.add_model(|ctx| {
        ctx.subscribe_to_view(
            &pane_group,
            |observer: &mut PaneGroupExitObserver, _, event, _| {
                if matches!(event, Event::Exited { .. }) {
                    observer.exited = true;
                }
            },
        );
        PaneGroupExitObserver { exited: false }
    });

    let (pane_id, terminal_view) = pane_group.read(app, |panes, ctx| {
        let pane_id = get_newly_created_pane_id(panes, &[]);
        let terminal_view = panes
            .terminal_view_from_pane_id(pane_id, ctx)
            .expect("newly created pane should be a terminal");
        (pane_id, terminal_view)
    });

    terminal_view.update(app, |terminal, ctx| {
        let session_info = SessionInfo::new_for_test();
        terminal.sessions_model().update(ctx, |sessions, ctx| {
            sessions.initialize_bootstrapped_session(
                session_info,
                String::new(),
                vec![],
                None,
                ctx,
            );
        });
    });
    terminal_view.read(app, |terminal, _| {
        assert!(
            terminal.is_login_shell_bootstrapped(),
            "terminal view should be bootstrapped before emitting Event::Exited"
        );
    });

    (pane_group, pane_id, terminal_view, exit_observer)
}

#[test]
fn autonomous_mode_keeps_bootstrapped_terminal_pane_open_on_shell_exit() {
    App::test((), |mut app| async move {
        let (pane_group, pane_id, terminal_view, exit_observer) =
            setup_bootstrapped_terminal_pane_group(&mut app, ExecutionMode::Sdk);

        terminal_view.update(&mut app, |_, ctx| {
            ctx.emit(crate::terminal::view::Event::Exited);
        });

        pane_group.read(&app, |panes, ctx| {
            assert_eq!(panes.pane_count(), 1);
            assert!(panes.terminal_view_from_pane_id(pane_id, ctx).is_some());
        });
        assert!(!exit_observer.read(&app, |observer, _| observer.exited));
    });
}

#[test]
fn app_mode_closes_bootstrapped_terminal_pane_on_shell_exit() {
    App::test((), |mut app| async move {
        let (_pane_group, _pane_id, terminal_view, exit_observer) =
            setup_bootstrapped_terminal_pane_group(&mut app, ExecutionMode::App);

        terminal_view.update(&mut app, |_, ctx| {
            ctx.emit(crate::terminal::view::Event::Exited);
        });

        assert!(exit_observer.read(&app, |observer, _| observer.exited));
    });
}

#[path = "local_child_restoration_tests.rs"]
mod local_child_restoration;
