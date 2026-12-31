use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use ai::llm_id::LLMId;
use ai_types::{AIConversationId, AmbientAgentTaskId};
use anyhow::anyhow;
use session_sharing_protocol::common::SessionId;
use warp_graphql::ai::{AgentTaskState, PlatformErrorCode};
use warpui::r#async::FutureExt as _;
use warpui::{App, EntityId, SingletonEntity};

use super::super::history_model::{BlocklistAIHistoryEvent, BlocklistAIHistoryModel};
use super::{
    LocalAgentTaskSyncModel, classify_renderable_error, map_cli_session_status,
    map_conversation_status,
};
use crate::ai::agent::conversation::{AIConversation, ConversationStatus, TaskSyncMode};
use crate::ai::agent::{
    AIAgentExchange, AIAgentExchangeId, AIAgentOutputStatus, FinishedAIAgentOutput,
    RenderableAIError, TransientNetworkErrorKind,
};
use crate::server::server_api::ai::{AIClient, MockAIClient, TaskStatusUpdate};
use crate::terminal::CLIAgent;
use crate::terminal::cli_agent_sessions::event::parse_event;
use crate::terminal::cli_agent_sessions::{
    BlockedSource, CLIAgentInputState, CLIAgentSession, CLIAgentSessionStatus,
    CLIAgentSessionsModel, CLIAgentSessionsModelEvent,
};

/// Helper to assert a (state, Option<TaskStatusUpdate>) tuple.
fn assert_update(
    (state, update): (AgentTaskState, Option<TaskStatusUpdate>),
    expected_state: AgentTaskState,
    expected_code: Option<PlatformErrorCode>,
    message_contains: Option<&str>,
) {
    assert_eq!(state, expected_state, "unexpected AgentTaskState");
    match (update, expected_code, message_contains) {
        (Some(u), code, msg) => {
            assert_eq!(u.error_code, code, "unexpected PlatformErrorCode");
            if let Some(code) = code {
                let platform_error = u
                    .platform_error
                    .as_ref()
                    .expect("error codes must include structured platform error information");
                assert_eq!(platform_error.code, code);
                assert!(!platform_error.retryable);
            }
            if let Some(substr) = msg {
                assert!(
                    u.message.contains(substr),
                    "message {:?} does not contain {:?}",
                    u.message,
                    substr
                );
            }
        }
        (None, None, None) => {}
        (None, _, _) => panic!("expected a TaskStatusUpdate, got None"),
    }
}

// --- classify_renderable_error ---

#[test]
fn quota_limit_is_failed_with_insufficient_credits() {
    assert_update(
        classify_renderable_error(&RenderableAIError::QuotaLimit {
            user_display_message: None,
        }),
        AgentTaskState::Failed,
        Some(PlatformErrorCode::InsufficientCredits),
        Some("credits"),
    );
}

#[test]
fn server_overloaded_is_error_with_resource_unavailable() {
    assert_update(
        classify_renderable_error(&RenderableAIError::ServerOverloaded),
        AgentTaskState::Error,
        Some(PlatformErrorCode::ResourceUnavailable),
        Some("overloaded"),
    );
}

#[test]
fn harness_auth_failed_is_failed_with_auth_required_and_acp_metrics_category() {
    let (state, update) = classify_renderable_error(&RenderableAIError::HarnessAuthFailed {
        message: "Harness 'claude' authentication failed: Authentication required.".to_string(),
    });
    assert_eq!(state, AgentTaskState::Failed);
    let update = update.expect("expected TaskStatusUpdate");
    assert_eq!(
        update.error_code,
        Some(PlatformErrorCode::AuthenticationRequired)
    );
    assert_eq!(
        update
            .platform_error
            .as_ref()
            .and_then(|err| err.metrics_category.as_deref()),
        Some("acp_auth_failed")
    );
    assert!(
        update
            .message
            .contains("Harness 'claude' authentication failed")
    );
}

#[test]
fn provider_usage_limit_is_failed_with_budget_exceeded() {
    assert_update(
        classify_renderable_error(&RenderableAIError::ProviderUsageLimit {
            message: "Provider API usage limit reached for harness 'claude'.".to_string(),
        }),
        AgentTaskState::Failed,
        Some(PlatformErrorCode::BudgetExceeded),
        Some("Provider API usage limit reached"),
    );
}

#[test]
fn internal_warp_error_is_error() {
    assert_update(
        classify_renderable_error(&RenderableAIError::InternalWarpError),
        AgentTaskState::Error,
        Some(PlatformErrorCode::InternalError),
        Some("internal error"),
    );
}

#[test]
fn context_window_exceeded_is_failed() {
    assert_update(
        classify_renderable_error(&RenderableAIError::ContextWindowExceeded("too big".into())),
        AgentTaskState::Failed,
        Some(PlatformErrorCode::InternalError),
        Some("Context window exceeded"),
    );
}

#[test]
fn invalid_api_key_is_failed_with_auth_required() {
    assert_update(
        classify_renderable_error(&RenderableAIError::InvalidApiKey {
            provider: "OpenAI".into(),
            model_name: "gpt-4".into(),
        }),
        AgentTaskState::Failed,
        Some(PlatformErrorCode::AuthenticationRequired),
        Some("OpenAI"),
    );
}

#[test]
fn aws_bedrock_credentials_is_failed_with_auth_required() {
    assert_update(
        classify_renderable_error(&RenderableAIError::AwsBedrockCredentialsExpiredOrInvalid {
            model_name: "claude-v2".into(),
        }),
        AgentTaskState::Failed,
        Some(PlatformErrorCode::AuthenticationRequired),
        Some("claude-v2"),
    );
}

#[test]
fn gemini_enterprise_credentials_is_failed_with_auth_required() {
    assert_update(
        classify_renderable_error(&RenderableAIError::GeminiEnterpriseCredentialsExpiredOrInvalid),
        AgentTaskState::Failed,
        Some(PlatformErrorCode::AuthenticationRequired),
        Some("Gemini Enterprise"),
    );
}
#[test]
fn other_error_is_error_with_internal() {
    assert_update(
        classify_renderable_error(&RenderableAIError::Other {
            error_message: "something broke".into(),
            will_attempt_resume: false,
            waiting_for_network: false,
            is_user_error: false,
        }),
        AgentTaskState::Error,
        Some(PlatformErrorCode::InternalError),
        Some("something broke"),
    );
}

#[test]
fn other_user_error_is_failed_with_invalid_request() {
    assert_update(
        classify_renderable_error(&RenderableAIError::Other {
            error_message: "Model not allowed for your current plan.".into(),
            will_attempt_resume: false,
            waiting_for_network: false,
            is_user_error: true,
        }),
        AgentTaskState::Failed,
        Some(PlatformErrorCode::InvalidRequest),
        Some("Model not allowed"),
    )
}

#[test]
fn transient_network_error_has_network_error_code() {
    assert_update(
        classify_renderable_error(&RenderableAIError::transient_network_error(
            false,
            false,
            TransientNetworkErrorKind::UnfinishedExchange,
        )),
        AgentTaskState::Error,
        Some(PlatformErrorCode::AgentStreamNetworkError),
        Some("Debug info: stream completed with an unfinished exchange"),
    );
}

#[test]
fn server_finished_stream_error_has_stream_failure_code() {
    assert_update(
        classify_renderable_error(&RenderableAIError::AgentStreamFailure {
            error_message: "The LLM is currently unavailable.".into(),
        }),
        AgentTaskState::Error,
        Some(PlatformErrorCode::AgentStreamFailure),
        Some("LLM is currently unavailable"),
    );
}

#[test]
fn agent_exited_shell_is_failed_with_invalid_request() {
    assert_update(
        classify_renderable_error(&RenderableAIError::AgentExitedShell {
            command: "exit 1".into(),
        }),
        AgentTaskState::Failed,
        Some(PlatformErrorCode::InvalidRequest),
        // The message must name the command that exited the shell.
        Some("exit 1"),
    );
}

// --- map_conversation_status ---

/// A yielded conversation must report `IN_PROGRESS` to the task service
/// so the task row stays active across the yield. No status message is
/// attached because the yield is an internal state.
#[test]
fn map_conversation_status_waiting_for_events_reports_in_progress_with_no_message() {
    App::test((), |mut app| async move {
        let history_model =
            app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));

        let conversation = AIConversation::new(false, false);
        let conversation_id = conversation.id();
        let terminal_view_id = warpui::EntityId::new();
        history_model.update(&mut app, |model, ctx| {
            model.restore_conversations(terminal_view_id, vec![conversation], ctx);
        });
        history_model.update(&mut app, |model, ctx| {
            let conv = model
                .conversation_mut(&conversation_id)
                .expect("conversation was just restored");
            conv.update_status(ConversationStatus::WaitingForEvents, terminal_view_id, ctx);
        });

        history_model.read(&app, |model, _| {
            let conv = model.conversation(&conversation_id).unwrap();
            assert_eq!(conv.status(), &ConversationStatus::WaitingForEvents);
            let (state, update) = map_conversation_status(conv);
            assert_eq!(state, AgentTaskState::InProgress);
            assert!(
                update.is_none(),
                "WaitingForEvents must not attach a status message"
            );
        });
    });
}

#[test]
fn map_conversation_status_in_progress_reports_in_progress_with_no_message() {
    let conversation = AIConversation::new(false, false);
    assert_eq!(
        conversation.status(),
        &ConversationStatus::InProgress,
        "freshly constructed conversation should start in InProgress"
    );

    let (state, update) = map_conversation_status(&conversation);

    assert_eq!(state, AgentTaskState::InProgress);
    assert!(update.is_none());
}

#[test]
fn transient_error_status_maps_to_in_progress_with_no_message() {
    // Recovery stays IN_PROGRESS with no status message; see the rationale in
    // `map_conversation_status`.
    let mut conversation = AIConversation::new(false, false);
    conversation.set_status_for_test(ConversationStatus::TransientError);
    assert_update(
        map_conversation_status(&conversation),
        AgentTaskState::InProgress,
        None,
        None,
    );
}

// --- map_conversation_status (Error path) ---

/// Builds a finished-with-error root exchange so the `Error` arm of
/// `map_conversation_status` can be exercised end-to-end.
fn error_exchange(error: RenderableAIError) -> AIAgentExchange {
    AIAgentExchange {
        id: AIAgentExchangeId::new(),
        input: vec![],
        output_status: AIAgentOutputStatus::Finished {
            finished_output: FinishedAIAgentOutput::Error {
                output: None,
                error,
            },
        },
        added_message_ids: Default::default(),
        start_time: chrono::Local::now(),
        finish_time: None,
        time_to_first_token_ms: None,
        working_directory: None,
        model_id: LLMId::from("test-model"),
        request_cost: None,
        coding_model_id: LLMId::from("test-model"),
        cli_agent_model_id: LLMId::from("test-model"),
        computer_use_model_id: LLMId::from("test-model"),
        response_initiator: None,
    }
}

/// Drives the production `Error` path end-to-end: `map_conversation_status` must
/// extract the `RenderableAIError` from the last root exchange and classify it.
#[test]
fn map_conversation_status_error_classifies_exchange_error() {
    let mut conversation = AIConversation::new(false, false);
    conversation.append_root_exchange_for_test(error_exchange(RenderableAIError::QuotaLimit {
        user_display_message: None,
    }));
    conversation.set_status_for_test(ConversationStatus::Error);
    assert_update(
        map_conversation_status(&conversation),
        AgentTaskState::Failed,
        Some(PlatformErrorCode::InsufficientCredits),
        Some("credits"),
    );
}

/// The `will_attempt_resume` rendering hint must not affect terminal classification.
#[test]
fn map_conversation_status_error_ignores_will_attempt_resume() {
    let mut conversation = AIConversation::new(false, false);
    conversation.append_root_exchange_for_test(error_exchange(RenderableAIError::Other {
        error_message: "connection reset".into(),
        will_attempt_resume: true,
        waiting_for_network: false,
        is_user_error: false,
    }));
    conversation.set_status_for_test(ConversationStatus::Error);
    assert_update(
        map_conversation_status(&conversation),
        AgentTaskState::Error,
        Some(PlatformErrorCode::InternalError),
        Some("connection reset"),
    );
}

/// An `Error` status with no extractable exchange error falls back to a generic message.
#[test]
fn map_conversation_status_error_without_exchange_error_is_generic() {
    let mut conversation = AIConversation::new(false, false);
    conversation.set_status_for_test(ConversationStatus::Error);
    assert_update(
        map_conversation_status(&conversation),
        AgentTaskState::Error,
        None,
        Some("Agent encountered an error"),
    );
}

/// A shell-exit failure surfaced on the last exchange classifies as FAILED with
/// the shell-exit message — the run must not report "Cancelled by user".
#[test]
fn map_conversation_status_error_classifies_agent_exited_shell() {
    let mut conversation = AIConversation::new(false, false);
    conversation.append_root_exchange_for_test(error_exchange(
        RenderableAIError::AgentExitedShell {
            command: "exit 1".into(),
        },
    ));
    conversation.set_status_for_test(ConversationStatus::Error);
    assert_update(
        map_conversation_status(&conversation),
        AgentTaskState::Failed,
        Some(PlatformErrorCode::InvalidRequest),
        Some("shell exited"),
    );
}

/// Driving the real `update_status_with_error` setter (via the history model)
/// records the structured error so `map_conversation_status` classifies it —
/// here a shell-exit failure reports FAILED with the shell-exit message.
#[test]
fn map_conversation_status_error_classifies_status_error_via_setter() {
    App::test((), |mut app| async move {
        let history_model =
            app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));

        let conversation = AIConversation::new(false, false);
        let conversation_id = conversation.id();
        let terminal_view_id = warpui::EntityId::new();
        history_model.update(&mut app, |model, ctx| {
            model.restore_conversations(terminal_view_id, vec![conversation], ctx);
        });
        history_model.update(&mut app, |model, ctx| {
            let conv = model
                .conversation_mut(&conversation_id)
                .expect("conversation was just restored");
            conv.update_status_with_error(
                ConversationStatus::Error,
                Some(RenderableAIError::AgentExitedShell {
                    command: "exit 1".into(),
                }),
                terminal_view_id,
                ctx,
            );
        });

        history_model.read(&app, |model, _| {
            let conv = model.conversation(&conversation_id).unwrap();
            assert_update(
                map_conversation_status(conv),
                AgentTaskState::Failed,
                Some(PlatformErrorCode::InvalidRequest),
                Some("shell exited"),
            );
        });
    });
}

/// An out-of-band `status_error` with `is_user_error: false` (e.g. a child-launch
/// or skill-resolution failure) classifies as ERROR and surfaces its message.
#[test]
fn map_conversation_status_error_classifies_status_error_other_as_error() {
    let mut conversation = AIConversation::new(false, false);
    conversation.set_status_for_test(ConversationStatus::Error);
    conversation.set_status_error_for_test(Some(RenderableAIError::other(
        "Out of credits. Upgrade your Warp plan to continue running cloud agents.",
        false,
    )));
    assert_update(
        map_conversation_status(&conversation),
        AgentTaskState::Error,
        Some(PlatformErrorCode::InternalError),
        Some("Out of credits"),
    );
}

/// An out-of-band `status_error` with no exchange (the shell-exit-with-no-stream
/// path) classifies via the structured error — FAILED with the shell-exit code —
/// not the generic ERROR fallback.
#[test]
fn map_conversation_status_error_classifies_status_error() {
    let mut conversation = AIConversation::new(false, false);
    conversation.set_status_for_test(ConversationStatus::Error);
    conversation.set_status_error_for_test(Some(RenderableAIError::AgentExitedShell {
        command: "exit 1".into(),
    }));
    assert_update(
        map_conversation_status(&conversation),
        AgentTaskState::Failed,
        Some(PlatformErrorCode::InvalidRequest),
        Some("shell exited"),
    );
}

// --- map_cli_session_status ---

#[test]
fn cli_in_progress_maps_correctly() {
    let (state, update) = map_cli_session_status(&CLIAgentSessionStatus::InProgress);
    assert_eq!(state, AgentTaskState::InProgress);
    assert!(update.is_none());
}

#[test]
fn cli_success_maps_correctly() {
    let (state, update) = map_cli_session_status(&CLIAgentSessionStatus::Success);
    assert_eq!(state, AgentTaskState::Succeeded);
    assert!(update.is_none());
}

#[test]
fn cli_blocked_maps_correctly() {
    let (state, update) = map_cli_session_status(&CLIAgentSessionStatus::Blocked {
        message: Some("needs approval".into()),
        source: BlockedSource::PermissionRequest,
    });
    assert_eq!(state, AgentTaskState::Blocked);
    let update = update.expect("should have status update");
    assert!(update.message.contains("needs approval"));
}

#[test]
fn cli_blocked_without_message() {
    let (state, update) = map_cli_session_status(&CLIAgentSessionStatus::Blocked {
        message: None,
        source: BlockedSource::PermissionRequest,
    });
    assert_eq!(state, AgentTaskState::Blocked);
    assert!(update.is_none());
}

#[test]
fn cli_cancelled_maps_to_cancelled_by_user() {
    let (state, update) = map_cli_session_status(&CLIAgentSessionStatus::Cancelled);
    assert_eq!(state, AgentTaskState::Cancelled);
    let update = update.expect("should have status update");
    assert_eq!(update.message, "Cancelled by user");
}

// --- Model-level tests ---

/// Parses a fixed UUID into an `AmbientAgentTaskId`. Using a constant uuid
/// makes test failures easier to read than `Uuid::new_v4()`.
fn fixed_task_id() -> AmbientAgentTaskId {
    "550e8400-e29b-41d4-a716-446655440a00"
        .parse()
        .expect("valid task id")
}

fn fixed_session_id() -> SessionId {
    "550e8400-e29b-41d4-a716-446655440a01"
        .parse()
        .expect("valid session id")
}

/// Yields back to the executor a few times so any `ctx.spawn`-scheduled
/// fire-and-forget tasks can drive their underlying mock RPC. A short
/// timer (smaller than the test budget) is enough; we just need the
/// background poll to happen at least once.
async fn pump_spawned_tasks() {
    for _ in 0..5 {
        warpui::r#async::Timer::after(Duration::from_millis(2)).await;
    }
}

fn install_model_with_call_counter(
    app: &mut App,
) -> (
    warpui::ModelHandle<LocalAgentTaskSyncModel>,
    Arc<AtomicUsize>,
) {
    register_cli_agent_sessions_model(app);
    let counter = Arc::new(AtomicUsize::new(0));
    let counter_for_mock = counter.clone();
    let mut mock = MockAIClient::new();
    mock.expect_update_agent_task()
        .returning(move |_, _, _, _, _, _, _, _| {
            counter_for_mock.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });
    let ai_client: Arc<dyn AIClient> = Arc::new(mock);
    let model = app.add_singleton_model(|ctx| {
        LocalAgentTaskSyncModel::new_with_ai_client_for_test(ai_client, ctx)
    });
    (model, counter)
}

/// Registers the `CLIAgentSessionsModel` singleton. The merged
/// `LocalAgentTaskSyncModel` subscribes to it during construction, so tests
/// that instantiate the model must register it first.
fn register_cli_agent_sessions_model(app: &mut App) {
    app.add_singleton_model(|_| CLIAgentSessionsModel::new());
}

/// A pane-scoped CLI session can end during setup without ending the driver run,
/// while explicit driver cleanup prevents later status updates.
#[test]
fn cli_task_mapping_survives_cli_session_end() {
    App::test((), |mut app| async move {
        app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));
        let cli_sessions_model = app.add_singleton_model(|_| CLIAgentSessionsModel::new());
        let succeeded_updates = Arc::new(AtomicUsize::new(0));
        let succeeded_updates_for_mock = succeeded_updates.clone();
        let mut mock = MockAIClient::new();
        mock.expect_update_agent_task()
            .returning(move |_, task_state, _, _, _, _, _, _| {
                if task_state == Some(AgentTaskState::Succeeded) {
                    succeeded_updates_for_mock.fetch_add(1, Ordering::SeqCst);
                }
                Ok(())
            });
        let ai_client: Arc<dyn AIClient> = Arc::new(mock);
        let model = app.add_singleton_model(|ctx| {
            LocalAgentTaskSyncModel::new_with_ai_client_for_test(ai_client, ctx)
        });
        let terminal_view_id = warpui::EntityId::new();

        model.update(&mut app, |model, ctx| {
            model.register_cli_session(terminal_view_id, fixed_task_id(), ctx);
        });
        cli_sessions_model.update(&mut app, |_, ctx| {
            ctx.emit(CLIAgentSessionsModelEvent::Ended {
                terminal_view_id,
                agent: CLIAgent::Claude,
            });
        });
        cli_sessions_model.update(&mut app, |_, ctx| {
            ctx.emit(CLIAgentSessionsModelEvent::StatusChanged {
                terminal_view_id,
                agent: CLIAgent::Claude,
                status: CLIAgentSessionStatus::Success,
                is_prompt_submit: false,
                session_context: Box::default(),
            });
        });
        model.update(&mut app, |model, _| {
            model.unregister_cli_session(terminal_view_id);
        });
        cli_sessions_model.update(&mut app, |_, ctx| {
            ctx.emit(CLIAgentSessionsModelEvent::StatusChanged {
                terminal_view_id,
                agent: CLIAgent::Claude,
                status: CLIAgentSessionStatus::Success,
                is_prompt_submit: false,
                session_context: Box::default(),
            });
        });

        pump_spawned_tasks().await;

        assert_eq!(
            succeeded_updates.load(Ordering::SeqCst),
            1,
            "the accepted success must drain, but a status emitted after unregister must be ignored"
        );
    });
}

/// Installs the model with a mock whose `update_agent_task` returns the
/// given result for every call.
fn install_model_with_constant_result(
    app: &mut App,
    succeed: bool,
) -> (
    warpui::ModelHandle<LocalAgentTaskSyncModel>,
    warpui::ModelHandle<CLIAgentSessionsModel>,
) {
    app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));
    let cli_sessions_model = app.add_singleton_model(|_| CLIAgentSessionsModel::new());
    let mut mock = MockAIClient::new();
    mock.expect_update_agent_task()
        .returning(move |_, _, _, _, _, _, _, _| {
            if succeed {
                Ok(())
            } else {
                Err(anyhow!("network error"))
            }
        });
    let ai_client: Arc<dyn AIClient> = Arc::new(mock);
    let model = app.add_singleton_model(|ctx| {
        LocalAgentTaskSyncModel::new_with_ai_client_for_test(ai_client, ctx)
    });
    (model, cli_sessions_model)
}

fn emit_cli_status(
    cli_sessions_model: &warpui::ModelHandle<CLIAgentSessionsModel>,
    app: &mut App,
    terminal_view_id: warpui::EntityId,
    status: CLIAgentSessionStatus,
) {
    cli_sessions_model.update(app, |_, ctx| {
        ctx.emit(CLIAgentSessionsModelEvent::StatusChanged {
            terminal_view_id,
            agent: CLIAgent::Claude,
            status,
            is_prompt_submit: false,
            session_context: Box::default(),
        });
    });
}

#[test]
fn native_wait_resumption_bypasses_cached_progress() {
    App::test((), |mut app| async move {
        let history =
            app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));
        let mut conversation = AIConversation::new(false, false);
        let task_id = fixed_task_id();
        conversation.set_run_id(task_id.to_string());
        let conversation_id = conversation.id();
        let terminal_view_id = EntityId::new();
        history.update(&mut app, |history, ctx| {
            history.restore_conversations(terminal_view_id, vec![conversation], ctx);
        });
        let (model, counter) = install_model_with_call_counter(&mut app);
        history.update(&mut app, |_, ctx| {
            ctx.emit(BlocklistAIHistoryEvent::ConversationServerTokenAssigned {
                conversation_id,
                terminal_surface_id: terminal_view_id,
            });
        });
        model
            .update(&mut app, |model, _| model.wait_for_idle(task_id))
            .with_timeout(Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(counter.load(Ordering::SeqCst), 1);

        history.update(&mut app, |history, ctx| {
            history.update_conversation_status(
                terminal_view_id,
                conversation_id,
                ConversationStatus::WaitingForEvents,
                ctx,
            );
        });
        model
            .update(&mut app, |model, _| model.wait_for_idle(task_id))
            .with_timeout(Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(counter.load(Ordering::SeqCst), 1);

        history.update(&mut app, |history, ctx| {
            history.update_conversation_status(
                terminal_view_id,
                conversation_id,
                ConversationStatus::InProgress,
                ctx,
            );
        });
        model
            .update(&mut app, |model, _| model.wait_for_idle(task_id))
            .with_timeout(Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(counter.load(Ordering::SeqCst), 2);

        history.update(&mut app, |history, ctx| {
            history.update_conversation_status(
                terminal_view_id,
                conversation_id,
                ConversationStatus::TransientError,
                ctx,
            );
            history.update_conversation_status(
                terminal_view_id,
                conversation_id,
                ConversationStatus::InProgress,
                ctx,
            );
        });
        model
            .update(&mut app, |model, _| model.wait_for_idle(task_id))
            .with_timeout(Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(counter.load(Ordering::SeqCst), 2);
    });
}

#[test]
fn prompt_submission_bypasses_cached_progress_without_a_cli_session() {
    App::test((), |mut app| async move {
        app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));
        let (model, counter) = install_model_with_call_counter(&mut app);
        let task_id = fixed_task_id();
        for expected_calls in 1..=3 {
            model.update(&mut app, |model, ctx| {
                model.on_prompt_submitted(task_id, ctx);
            });
            model
                .update(&mut app, |model, _| model.wait_for_idle(task_id))
                .with_timeout(Duration::from_secs(5))
                .await
                .expect("prompt progress update must finish");
            assert_eq!(counter.load(Ordering::SeqCst), expected_calls);
        }
    });
}

#[test]
fn prompt_submission_reporting_failure_does_not_block_the_caller() {
    App::test((), |mut app| async move {
        let (model, _) = install_model_with_constant_result(&mut app, false);
        let task_id = fixed_task_id();
        model.update(&mut app, |model, ctx| {
            model.on_prompt_submitted(task_id, ctx);
        });
        model
            .update(&mut app, |model, _| model.wait_for_idle(task_id))
            .with_timeout(Duration::from_secs(5))
            .await
            .expect("a failed progress update must drain without blocking prompt submission");
    });
}

#[test]
fn cli_prompt_submit_bypasses_cached_in_progress_for_claude_and_codex() {
    for (agent, agent_name) in [(CLIAgent::Claude, "claude"), (CLIAgent::Codex, "codex")] {
        App::test((), move |mut app| async move {
            app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));
            let (model, counter) = install_model_with_call_counter(&mut app);
            let cli_sessions_model = CLIAgentSessionsModel::handle(&app);
            let terminal_view_id = EntityId::new();
            let task_id = fixed_task_id();
            cli_sessions_model.update(&mut app, |sessions, ctx| {
                sessions.set_session(
                    terminal_view_id,
                    CLIAgentSession {
                        agent,
                        status: CLIAgentSessionStatus::InProgress,
                        session_context: Default::default(),
                        input_state: CLIAgentInputState::Closed,
                        should_auto_toggle_input: false,
                        listener: None,
                        plugin_version: None,
                        remote_host: None,
                        draft_text: None,
                        custom_command_prefix: None,
                        received_rich_notification: false,
                    },
                    ctx,
                );
            });
            model.update(&mut app, |model, ctx| {
                model.register_cli_session(terminal_view_id, task_id, ctx);
            });
            model
                .update(&mut app, |model, _| model.wait_for_idle(task_id))
                .with_timeout(Duration::from_secs(5))
                .await
                .expect("initial progress update must finish");
            assert_eq!(counter.load(Ordering::SeqCst), 1, "{agent_name}");

            for expected_calls in 2..=3 {
                let event = parse_event(
                    Some("warp://cli-agent"),
                    &format!(r#"{{"agent":"{agent_name}","event":"prompt_submit"}}"#),
                )
                .unwrap();
                cli_sessions_model.update(&mut app, |sessions, ctx| {
                    sessions.update_from_event(terminal_view_id, &event, ctx);
                });
                model
                    .update(&mut app, |model, _| model.wait_for_idle(task_id))
                    .with_timeout(Duration::from_secs(5))
                    .await
                    .expect("prompt progress update must finish");
                assert_eq!(
                    counter.load(Ordering::SeqCst),
                    expected_calls,
                    "{agent_name}"
                );
            }
        });
    }
}

#[test]
fn wait_for_idle_resolves_immediately_when_task_is_idle() {
    App::test((), |mut app| async move {
        let (model, _cli_sessions_model) = install_model_with_constant_result(&mut app, true);
        let wait = model.update(&mut app, |model, _| model.wait_for_idle(fixed_task_id()));
        wait.with_timeout(Duration::from_secs(5))
            .await
            .expect("wait_for_idle must resolve immediately for an idle task");
    });
}

#[test]
fn wait_for_idle_resolves_after_updates_deliver_and_terminal_state_is_confirmed() {
    App::test((), |mut app| async move {
        let (model, cli_sessions_model) = install_model_with_constant_result(&mut app, true);
        let terminal_view_id = warpui::EntityId::new();
        let task_id = fixed_task_id();

        // `register_cli_session` puts an IN_PROGRESS update in flight, and the
        // status change queues a terminal SUCCEEDED update behind it, so the
        // waiter below is registered against a non-idle queue.
        model.update(&mut app, |model, ctx| {
            model.register_cli_session(terminal_view_id, task_id, ctx);
        });
        emit_cli_status(
            &cli_sessions_model,
            &mut app,
            terminal_view_id,
            CLIAgentSessionStatus::Success,
        );

        let wait = model.update(&mut app, |model, _| model.wait_for_idle(task_id));
        wait.with_timeout(Duration::from_secs(5))
            .await
            .expect("wait_for_idle must resolve once queued updates finish delivering");

        let confirmed = model.update(&mut app, |model, _| {
            model.confirmed_terminal_state(&task_id)
        });
        assert_eq!(confirmed, Some(AgentTaskState::Succeeded));
        assert_eq!(
            model.update(&mut app, |model, _| model
                .latest_delivered_task_state(&task_id)),
            Some(AgentTaskState::Succeeded)
        );

        emit_cli_status(
            &cli_sessions_model,
            &mut app,
            terminal_view_id,
            CLIAgentSessionStatus::InProgress,
        );
        model
            .update(&mut app, |model, _| model.wait_for_idle(task_id))
            .await;
        assert_eq!(
            model.update(&mut app, |model, _| model
                .latest_delivered_task_state(&task_id)),
            Some(AgentTaskState::InProgress)
        );
        assert_eq!(
            model.update(&mut app, |model, _| model
                .confirmed_terminal_state(&task_id)),
            Some(AgentTaskState::Succeeded)
        );
    });
}

/// A non-`Succeeded` terminal state must be remembered too, so the driver's
/// clean-exit fallback cannot clobber e.g. a BLOCKED outcome.
#[test]
fn confirmed_terminal_state_remembers_blocked() {
    App::test((), |mut app| async move {
        let (model, cli_sessions_model) = install_model_with_constant_result(&mut app, true);
        let terminal_view_id = warpui::EntityId::new();
        let task_id = fixed_task_id();

        model.update(&mut app, |model, ctx| {
            model.register_cli_session(terminal_view_id, task_id, ctx);
        });
        emit_cli_status(
            &cli_sessions_model,
            &mut app,
            terminal_view_id,
            CLIAgentSessionStatus::Blocked {
                message: Some("needs approval".into()),
                source: BlockedSource::PermissionRequest,
            },
        );

        let wait = model.update(&mut app, |model, _| model.wait_for_idle(task_id));
        wait.with_timeout(Duration::from_secs(5))
            .await
            .expect("wait_for_idle must resolve once queued updates finish delivering");

        let confirmed = model.update(&mut app, |model, _| {
            model.confirmed_terminal_state(&task_id)
        });
        assert_eq!(confirmed, Some(AgentTaskState::Blocked));
    });
}

/// Delivery failures must not mark a terminal state as confirmed: the
/// driver's exit-time fallback relies on this to know a report is still
/// needed.
#[test]
fn failed_delivery_does_not_confirm_terminal_state() {
    App::test((), |mut app| async move {
        app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));
        let cli_sessions_model = app.add_singleton_model(|_| CLIAgentSessionsModel::new());
        let mut mock = MockAIClient::new();
        mock.expect_update_agent_task()
            .returning(|_, state, _, _, _, _, _, _| {
                if state == Some(AgentTaskState::Succeeded) {
                    Err(anyhow!("network error"))
                } else {
                    Ok(())
                }
            });
        let model = app.add_singleton_model(|ctx| {
            LocalAgentTaskSyncModel::new_with_ai_client_for_test(Arc::new(mock), ctx)
        });
        let terminal_view_id = warpui::EntityId::new();
        let task_id = fixed_task_id();

        model.update(&mut app, |model, ctx| {
            model.register_cli_session(terminal_view_id, task_id, ctx);
        });
        emit_cli_status(
            &cli_sessions_model,
            &mut app,
            terminal_view_id,
            CLIAgentSessionStatus::Success,
        );

        let wait = model.update(&mut app, |model, _| model.wait_for_idle(task_id));
        wait.with_timeout(Duration::from_secs(5))
            .await
            .expect("wait_for_idle must resolve even when deliveries fail");

        let confirmed = model.update(&mut app, |model, _| {
            model.confirmed_terminal_state(&task_id)
        });
        assert_eq!(confirmed, None);
        assert_eq!(
            model.update(&mut app, |model, _| model
                .latest_delivered_task_state(&task_id)),
            Some(AgentTaskState::InProgress)
        );
    });
}

#[test]
fn shared_session_link_fires_update_agent_task_with_session_id() {
    App::test((), |mut app| async move {
        let history_model =
            app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));

        // A local orchestrator conversation owned by this client: not a
        // viewer, not a remote-child placeholder, and has a `task_id`.
        let mut conversation = AIConversation::new(false, false);
        let task_id = fixed_task_id();
        conversation.set_run_id(task_id.to_string());
        let conversation_id = conversation.id();
        let terminal_view_id = warpui::EntityId::new();
        history_model.update(&mut app, |model, ctx| {
            model.restore_conversations(terminal_view_id, vec![conversation], ctx);
        });

        let (_model, counter) = install_model_with_call_counter(&mut app);
        let session_id = fixed_session_id();

        history_model.update(&mut app, |_, ctx| {
            ctx.emit(BlocklistAIHistoryEvent::LocalSharedSessionEstablished {
                conversation_id,
                session_id,
            });
        });

        pump_spawned_tasks().await;

        assert_eq!(
            counter.load(Ordering::SeqCst),
            1,
            "update_agent_task must be invoked exactly once for the new (task_id, session_id) pair"
        );
    });
}

#[test]
fn shared_session_link_uses_correct_argument_order() {
    App::test((), |mut app| async move {
        let history_model =
            app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));

        let mut conversation = AIConversation::new(false, false);
        let task_id = fixed_task_id();
        conversation.set_run_id(task_id.to_string());
        let conversation_id = conversation.id();
        let terminal_view_id = warpui::EntityId::new();
        history_model.update(&mut app, |model, ctx| {
            model.restore_conversations(terminal_view_id, vec![conversation], ctx);
        });

        register_cli_agent_sessions_model(&mut app);
        // Verify the exact argument shape we send to the server:
        //   update_agent_task(task_id, None, Some(session_id), None, None)
        let session_id = fixed_session_id();
        let mut mock = MockAIClient::new();
        mock.expect_update_agent_task()
            .withf(
                move |arg_task_id, task_state, arg_session_id, _, conv_id, status_msg, _, _| {
                    *arg_task_id == task_id
                        && task_state.is_none()
                        && *arg_session_id == Some(session_id)
                        && conv_id.is_none()
                        && status_msg.is_none()
                },
            )
            .times(1)
            .returning(|_, _, _, _, _, _, _, _| Ok(()));
        let ai_client: Arc<dyn AIClient> = Arc::new(mock);
        let _model = app.add_singleton_model(|ctx| {
            LocalAgentTaskSyncModel::new_with_ai_client_for_test(ai_client, ctx)
        });

        history_model.update(&mut app, |_, ctx| {
            ctx.emit(BlocklistAIHistoryEvent::LocalSharedSessionEstablished {
                conversation_id,
                session_id,
            });
        });

        pump_spawned_tasks().await;
        // Mock drop verifies `.times(1)` and `.withf` predicate.
    });
}

#[test]
fn shared_session_link_skips_viewer_conversations() {
    App::test((), |mut app| async move {
        let history_model =
            app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));

        // A viewer-side conversation: even if it carries a task_id, this
        // client does not own the task and must not link.
        let mut conversation =
            AIConversation::new(/* is_viewing_shared_session */ true, false);
        conversation.set_run_id(fixed_task_id().to_string());
        let conversation_id = conversation.id();
        let terminal_view_id = warpui::EntityId::new();
        history_model.update(&mut app, |model, ctx| {
            model.restore_conversations(terminal_view_id, vec![conversation], ctx);
        });

        let (_model, counter) = install_model_with_call_counter(&mut app);

        history_model.update(&mut app, |_, ctx| {
            ctx.emit(BlocklistAIHistoryEvent::LocalSharedSessionEstablished {
                conversation_id,
                session_id: fixed_session_id(),
            });
        });

        pump_spawned_tasks().await;

        assert_eq!(
            counter.load(Ordering::SeqCst),
            0,
            "viewer guard must skip the RPC"
        );
    });
}

#[test]
fn shared_session_link_skips_remote_child_conversations() {
    App::test((), |mut app| async move {
        let history_model =
            app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));

        let mut conversation = AIConversation::new(false, false);
        conversation.set_run_id(fixed_task_id().to_string());
        conversation.mark_as_remote_child();
        let conversation_id = conversation.id();
        let terminal_view_id = warpui::EntityId::new();
        history_model.update(&mut app, |model, ctx| {
            model.restore_conversations(terminal_view_id, vec![conversation], ctx);
        });

        let (_model, counter) = install_model_with_call_counter(&mut app);

        history_model.update(&mut app, |_, ctx| {
            ctx.emit(BlocklistAIHistoryEvent::LocalSharedSessionEstablished {
                conversation_id,
                session_id: fixed_session_id(),
            });
        });

        pump_spawned_tasks().await;

        assert_eq!(
            counter.load(Ordering::SeqCst),
            0,
            "remote-child guard must skip the RPC"
        );
    });
}

#[test]
fn shared_session_link_skips_when_task_id_missing() {
    App::test((), |mut app| async move {
        let history_model =
            app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));

        // No set_run_id call: the conversation has no task_id yet.
        let conversation = AIConversation::new(false, false);
        let conversation_id = conversation.id();
        let terminal_view_id = warpui::EntityId::new();
        history_model.update(&mut app, |model, ctx| {
            model.restore_conversations(terminal_view_id, vec![conversation], ctx);
        });

        let (_model, counter) = install_model_with_call_counter(&mut app);

        history_model.update(&mut app, |_, ctx| {
            ctx.emit(BlocklistAIHistoryEvent::LocalSharedSessionEstablished {
                conversation_id,
                session_id: fixed_session_id(),
            });
        });

        pump_spawned_tasks().await;

        assert_eq!(
            counter.load(Ordering::SeqCst),
            0,
            "missing task_id must skip the RPC"
        );
    });
}

#[test]
fn shared_session_link_skips_unknown_conversation() {
    App::test((), |mut app| async move {
        let history_model =
            app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));

        let (_model, counter) = install_model_with_call_counter(&mut app);

        // Emit for a conversation that was never registered: the subscriber
        // must early-return without firing an RPC.
        let bogus_conversation_id = AIConversationId::new();
        history_model.update(&mut app, |_, ctx| {
            ctx.emit(BlocklistAIHistoryEvent::LocalSharedSessionEstablished {
                conversation_id: bogus_conversation_id,
                session_id: fixed_session_id(),
            });
        });

        pump_spawned_tasks().await;

        assert_eq!(
            counter.load(Ordering::SeqCst),
            0,
            "unknown conversation must skip the RPC"
        );
    });
}

#[test]
fn conversation_server_token_assigned_fires_update_with_conversation_id() {
    App::test((), |mut app| async move {
        let history_model =
            app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));

        let mut conversation = AIConversation::new(false, false);
        let task_id = fixed_task_id();
        conversation.set_run_id(task_id.to_string());
        conversation.set_server_conversation_token("server-conversation-id".to_string());
        let conversation_id = conversation.id();
        let terminal_view_id = warpui::EntityId::new();
        history_model.update(&mut app, |model, ctx| {
            model.restore_conversations(terminal_view_id, vec![conversation], ctx);
        });

        register_cli_agent_sessions_model(&mut app);
        // Verify the exact argument shape we send to the server:
        //   update_agent_task(task_id, Some(state), None, Some(token), None)
        let mut mock = MockAIClient::new();
        mock.expect_update_agent_task()
            .withf(
                move |arg_task_id, task_state, arg_session_id, _, conv_id, status_msg, _, _| {
                    *arg_task_id == task_id
                        && task_state.is_some()
                        && arg_session_id.is_none()
                        && conv_id.as_deref() == Some("server-conversation-id")
                        && status_msg.is_none()
                },
            )
            .times(1)
            .returning(|_, _, _, _, _, _, _, _| Ok(()));
        let ai_client: Arc<dyn AIClient> = Arc::new(mock);
        let _model = app.add_singleton_model(|ctx| {
            LocalAgentTaskSyncModel::new_with_ai_client_for_test(ai_client, ctx)
        });

        history_model.update(&mut app, |_, ctx| {
            ctx.emit(BlocklistAIHistoryEvent::ConversationServerTokenAssigned {
                conversation_id,
                terminal_surface_id: terminal_view_id,
            });
        });

        pump_spawned_tasks().await;
        // Mock drop verifies `.times(1)` and the predicate.
    });
}

#[test]
fn conversation_server_token_assigned_skips_viewer_conversations() {
    App::test((), |mut app| async move {
        let history_model =
            app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));

        let mut conversation =
            AIConversation::new(/* is_viewing_shared_session */ true, false);
        conversation.set_run_id(fixed_task_id().to_string());
        conversation.set_server_conversation_token("server-conversation-id".to_string());
        let conversation_id = conversation.id();
        let terminal_view_id = warpui::EntityId::new();
        history_model.update(&mut app, |model, ctx| {
            model.restore_conversations(terminal_view_id, vec![conversation], ctx);
        });

        let (_model, counter) = install_model_with_call_counter(&mut app);

        history_model.update(&mut app, |_, ctx| {
            ctx.emit(BlocklistAIHistoryEvent::ConversationServerTokenAssigned {
                conversation_id,
                terminal_surface_id: terminal_view_id,
            });
        });

        pump_spawned_tasks().await;

        assert_eq!(
            counter.load(Ordering::SeqCst),
            0,
            "viewer guard must skip the RPC for token-assigned events"
        );
    });
}

#[test]
fn conversation_server_token_assigned_skips_remote_child_conversations() {
    App::test((), |mut app| async move {
        let history_model =
            app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));

        let mut conversation = AIConversation::new(false, false);
        conversation.set_run_id(fixed_task_id().to_string());
        conversation.set_server_conversation_token("server-conversation-id".to_string());
        conversation.mark_as_remote_child();
        let conversation_id = conversation.id();
        let terminal_view_id = warpui::EntityId::new();
        history_model.update(&mut app, |model, ctx| {
            model.restore_conversations(terminal_view_id, vec![conversation], ctx);
        });

        let (_model, counter) = install_model_with_call_counter(&mut app);

        history_model.update(&mut app, |_, ctx| {
            ctx.emit(BlocklistAIHistoryEvent::ConversationServerTokenAssigned {
                conversation_id,
                terminal_surface_id: terminal_view_id,
            });
        });

        pump_spawned_tasks().await;

        assert_eq!(
            counter.load(Ordering::SeqCst),
            0,
            "remote-child guard must skip the RPC for token-assigned events"
        );
    });
}

/// A debug conversation bootstrapped into a retained setup-failure session
/// (`TaskSyncMode::PreserveTerminalSetupFailure`) must keep reporting its conversation ID —
/// live injection and transcript APIs depend on it — but must never drive task state or a
/// status message from its own status, since that would overwrite the original setup-failure
/// record the server is preserving for the retained execution's lifetime.
#[test]
fn preserve_terminal_setup_failure_conversation_reports_token_without_task_state() {
    App::test((), |mut app| async move {
        let history_model =
            app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));

        let mut conversation = AIConversation::new(false, false);
        let task_id = fixed_task_id();
        conversation.set_run_id(task_id.to_string());
        conversation.set_task_sync_mode(TaskSyncMode::PreserveTerminalSetupFailure);
        conversation.set_server_conversation_token("debug-conversation-token".to_string());
        let conversation_id = conversation.id();
        let terminal_view_id = warpui::EntityId::new();
        history_model.update(&mut app, |model, ctx| {
            model.restore_conversations(terminal_view_id, vec![conversation], ctx);
        });

        register_cli_agent_sessions_model(&mut app);
        let mut mock = MockAIClient::new();
        mock.expect_update_agent_task()
            .withf(
                move |arg_task_id, task_state, _, _, conv_id, status_msg, _, _| {
                    *arg_task_id == task_id
                        && task_state.is_none()
                        && conv_id.is_some()
                        && status_msg.is_none()
                },
            )
            .times(1)
            .returning(|_, _, _, _, _, _, _, _| Ok(()));
        let ai_client: Arc<dyn AIClient> = Arc::new(mock);
        let _model = app.add_singleton_model(|ctx| {
            LocalAgentTaskSyncModel::new_with_ai_client_for_test(ai_client, ctx)
        });

        // A debug turn running to a terminal Error status must not construct a task-state
        // update, even though an ordinary conversation would report FAILED/ERROR here.
        history_model.update(&mut app, |model, ctx| {
            let conv = model
                .conversation_mut(&conversation_id)
                .expect("conversation was just restored");
            conv.update_status_with_error(
                ConversationStatus::Error,
                Some(RenderableAIError::other("debug turn failed", false)),
                terminal_view_id,
                ctx,
            );
        });

        pump_spawned_tasks().await;
        // Mock drop verifies `.times(1)` and the predicate: exactly one update, carrying only
        // the conversation token.
    });
}

#[test]
fn conversation_server_token_assigned_skips_without_task_id() {
    App::test((), |mut app| async move {
        let history_model =
            app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));

        let mut conversation = AIConversation::new(false, false);
        conversation.set_server_conversation_token("server-conversation-id".to_string());
        let conversation_id = conversation.id();
        let terminal_view_id = warpui::EntityId::new();
        history_model.update(&mut app, |model, ctx| {
            model.restore_conversations(terminal_view_id, vec![conversation], ctx);
        });

        let (_model, counter) = install_model_with_call_counter(&mut app);

        history_model.update(&mut app, |_, ctx| {
            ctx.emit(BlocklistAIHistoryEvent::ConversationServerTokenAssigned {
                conversation_id,
                terminal_surface_id: terminal_view_id,
            });
        });

        pump_spawned_tasks().await;

        assert_eq!(
            counter.load(Ordering::SeqCst),
            0,
            "missing task_id must skip the RPC for token-assigned events"
        );
    });
}
