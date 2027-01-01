use std::cell::RefCell;
use std::rc::Rc;

use ai::agent::action::AIAgentActionType;
use ai::agent::action_result::{
    AIAgentActionResultType, RequestCommandOutputResult, WaitForEventsResult,
};
use ai::hooks::HookBoundary;
use ai::hooks::test_util::{ScriptedRunner, test_binding, test_source_id};
use ai::llm_id::LLMId;
use ai_types::{AIAgentActionId, AmbientAgentTaskId, TaskId};
use async_channel::unbounded;
use chrono::Utc;
use futures::channel::oneshot;
use futures::executor::block_on;
use futures::future::{Either, pending, ready, select};
use multi_agent_api::request::input::UserQuery as ApiUserQuery;
use multi_agent_api::response_event::{StreamFinished, stream_finished};
use multi_agent_api::user_query_origin::Variant as UserQueryOriginVariant;
use multi_agent_api::{AgentType, ResponseEvent, UserQueryOrigin, response_event};
use serde_json::json;
use uuid::Uuid;
use warp_core::command::ExitCode;
use warp_multi_agent_api as multi_agent_api;
use warp_terminal::model::BlockId;
use warpui::r#async::Timer;
use warpui::{App, AppContext, ModelContext, ModelHandle};

use super::*;
use crate::ai::agent::base_user_query::warp_client_origin;
use crate::ai::agent::conversation::{ConversationStatus, TaskSyncMode};
use crate::ai::agent::{
    AIAgentAction, AIAgentActionResult, AIAgentContext, AIAgentInput, CancellationReason,
};
use crate::ai::agent_conversations_model::AgentConversationsModel;
use crate::ai::ambient_agents::{AmbientAgentTask, AmbientAgentTaskState};
use crate::ai::blocklist::block::FinishReason;
use crate::ai::blocklist::hooks::test_utils::{
    ControllerHarness, controller_harness, conversation_status, exchange_count, settle,
};
use crate::ai::blocklist::hooks::{HookRuntime, prompt};
use crate::ai::blocklist::orchestration_events::{
    OrchestrationEventService, PendingEvent, PendingEventDetail,
};
use crate::ai::blocklist::{
    BlocklistAIActionEvent, BlocklistAIActionModel, BlocklistAIControllerEvent,
    BlocklistAIHistoryEvent, QueuedQueryOrigin, ResponseStream,
};
use crate::terminal::view::Event as TerminalEvent;
use crate::test_util::terminal::{add_window_with_terminal, initialize_app_for_terminal_view};
fn start_injection_command(
    controller: &mut BlocklistAIController,
    ctx: &mut ModelContext<BlocklistAIController>,
) -> (AIConversationId, TaskId, BlockId, AIAgentActionId) {
    let id = controller.bind_native_prompt_conversation(None, ctx);
    controller.send_user_query_in_conversation("initial".into(), id, None, ctx);
    let task_id = BlocklistAIHistoryModel::as_ref(ctx)
        .conversation(&id)
        .unwrap()
        .get_root_task_id()
        .clone();
    let action_id = AIAgentActionId::from("lint".to_owned());
    let block_id = {
        let mut model = controller.terminal_model.lock();
        model.simulate_long_running_block("lint", "working");
        let block = model.block_list_mut().active_block_mut();
        block.set_agent_interaction_mode_for_requested_command(action_id.clone(), None, id);
        block.id().clone()
    };
    (id, task_id, block_id, action_id)
}

#[test]
fn blocked_shared_session_followup_starts_one_new_turn() {
    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        let terminal = add_window_with_terminal(&mut app, None);
        let controller = terminal.read(&app, |view, _| view.ai_controller().clone());
        controller.update(&mut app, |controller, ctx| {
            let id = controller.bind_native_prompt_conversation(None, ctx);
            controller.send_user_query_in_conversation("initial".into(), id, None, ctx);
            settle_native_request(controller, id, ctx);
            BlocklistAIHistoryModel::handle(ctx).update(ctx, |history, _| {
                history.conversation_mut(&id).unwrap().set_status_for_test(
                    ConversationStatus::Blocked {
                        blocked_action: "approval".into(),
                    },
                );
            });
            controller.execute_warp_agent_prompt_from_shared_session_injection(
                "continue".into(),
                None,
                vec![],
                ParticipantId::new(),
                None,
                ctx,
            );
            let history = BlocklistAIHistoryModel::as_ref(ctx);
            assert_eq!(user_queries_in_order(history, id), ["initial", "continue"]);
            assert_eq!(
                history.conversation(&id).unwrap().status(),
                &ConversationStatus::InProgress
            );
            assert_eq!(
                controller
                    .in_flight_response_streams
                    .stream_ids_for_conversation(id, ctx)
                    .len(),
                1
            );
            assert!(!QueuedQueryModel::as_ref(ctx).has_queue(id));
        });
    });
}

#[test]
fn cancelled_shared_session_followup_has_no_admission_side_effects() {
    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        let terminal = add_window_with_terminal(&mut app, None);
        let controller = terminal.read(&app, |view, _| view.ai_controller().clone());
        controller.update(&mut app, |controller, ctx| {
            let id = controller.bind_native_prompt_conversation(None, ctx);
            controller.send_user_query_in_conversation("initial".into(), id, None, ctx);
            settle_native_request(controller, id, ctx);
            BlocklistAIHistoryModel::handle(ctx).update(ctx, |history, _| {
                history
                    .conversation_mut(&id)
                    .unwrap()
                    .set_status_for_test(ConversationStatus::Cancelled);
            });
            let (sink, receiver) = unbounded();
            controller.external_harness_prompt_sink = Some(sink);
            controller.execute_warp_agent_prompt_from_shared_session_injection(
                "late prompt".into(),
                None,
                vec![AgentAttachment::FileReference {
                    attachment_id: "file".into(),
                    file_name: "late.txt".into(),
                }],
                ParticipantId::new(),
                None,
                ctx,
            );
            assert!(receiver.try_recv().is_err());
            assert!(!QueuedQueryModel::as_ref(ctx).has_queue(id));
            let history = BlocklistAIHistoryModel::as_ref(ctx);
            assert_eq!(user_queries_in_order(history, id), ["initial"]);
            assert_eq!(
                history.conversation(&id).unwrap().status(),
                &ConversationStatus::Cancelled
            );
            assert!(!controller.has_active_stream_for_conversation(id, ctx));
        });
    });
}

#[test]
fn queued_prompt_prepared_after_cancellation_does_not_restart_the_run() {
    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        let terminal = add_window_with_terminal(&mut app, None);
        let controller = terminal.read(&app, |view, _| view.ai_controller().clone());
        controller.update(&mut app, |controller, ctx| {
            let id = controller.bind_native_prompt_conversation(None, ctx);
            controller.send_user_query_in_conversation("initial".into(), id, None, ctx);
            let row = QueuedQuery::new_shared_session_prompt(
                "pending".into(),
                ParticipantId::new(),
                vec![AgentAttachment::FileReference {
                    attachment_id: "file".into(),
                    file_name: "pending.txt".into(),
                }],
                None,
            );
            let row_id = row.id();
            QueuedQueryModel::handle(ctx).update(ctx, |queue, ctx| queue.append(id, row, ctx));
            settle_native_request(controller, id, ctx);
            BlocklistAIHistoryModel::handle(ctx).update(ctx, |history, _| {
                history
                    .conversation_mut(&id)
                    .unwrap()
                    .set_status_for_test(ConversationStatus::Cancelled);
            });
            QueuedQueryModel::handle(ctx).update(ctx, |queue, ctx| {
                queue.complete_preparation(id, row_id, HashMap::new(), ctx);
            });
            controller.dispatch_queued_warp_agent_prompt(id, Some(row_id), ctx);
            assert_eq!(
                user_queries_in_order(BlocklistAIHistoryModel::as_ref(ctx), id),
                ["initial"]
            );
            assert!(!controller.has_active_stream_for_conversation(id, ctx));
            assert_eq!(QueuedQueryModel::as_ref(ctx).queue(id).len(), 1);
        });
    });
}

#[test]
fn retained_setup_debug_bootstraps_outside_the_original_setup_barrier() {
    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        let terminal = add_window_with_terminal(&mut app, None);
        let controller = terminal.read(&app, |view, _| view.ai_controller().clone());
        let task_id: AmbientAgentTaskId = "550e8400-e29b-41d4-a716-446655440b00".parse().unwrap();
        let now = Utc::now();
        let task: AmbientAgentTask = serde_json::from_value(json!({
            "task_id": task_id, "title": "setup failure", "state": "FAILED",
            "prompt": "original", "created_at": now, "updated_at": now,
            "is_sandbox_running": true, "debug_agent_available": true,
        }))
        .unwrap();
        AgentConversationsModel::handle(&app)
            .update(&mut app, |model, _| model.insert_task_for_test(task));
        controller.update(&mut app, |controller, ctx| {
            controller.ambient_agent_task_id = Some(task_id);
            let original_id = controller.bind_native_prompt_conversation(None, ctx);
            assert!(QueuedQueryModel::as_ref(ctx).is_dispatch_blocked(original_id));
            BlocklistAIHistoryModel::handle(ctx).update(ctx, |history, _| {
                history
                    .conversation_mut(&original_id)
                    .unwrap()
                    .set_status_for_test(ConversationStatus::Cancelled);
                history.set_server_conversation_token_for_conversation(
                    original_id,
                    task_id.to_string(),
                );
            });
            controller.execute_warp_agent_prompt_from_shared_session_injection(
                "why did setup fail".into(),
                Some(ServerConversationToken::from_uuid(
                    Uuid::parse_str(&task_id.to_string()).unwrap(),
                )),
                vec![],
                ParticipantId::new(),
                None,
                ctx,
            );
            let debug_id = controller.native_prompt_conversation_id().unwrap();
            assert_ne!(debug_id, original_id);
            assert!(!QueuedQueryModel::as_ref(ctx).is_dispatch_blocked(original_id));
            assert_eq!(
                BlocklistAIHistoryModel::as_ref(ctx)
                    .conversation(&original_id)
                    .unwrap()
                    .exchange_count(),
                0
            );
            let history = BlocklistAIHistoryModel::as_ref(ctx);
            assert_eq!(
                history.conversation(&debug_id).unwrap().task_sync_mode(),
                TaskSyncMode::PreserveTerminalSetupFailure
            );
            assert_eq!(
                user_queries_in_order(history, debug_id),
                ["why did setup fail"]
            );
            settle_native_request(controller, debug_id, ctx);
            BlocklistAIHistoryModel::handle(ctx).update(ctx, |history, _| {
                history
                    .conversation_mut(&debug_id)
                    .unwrap()
                    .set_status_for_test(ConversationStatus::Error);
            });
            controller.execute_warp_agent_prompt_from_shared_session_injection(
                "try another diagnostic".into(),
                None,
                vec![],
                ParticipantId::new(),
                None,
                ctx,
            );
            assert_eq!(controller.native_prompt_conversation_id(), Some(debug_id));
            assert_eq!(
                user_queries_in_order(BlocklistAIHistoryModel::as_ref(ctx), debug_id),
                ["why did setup fail", "try another diagnostic"]
            );
            assert_eq!(
                AgentConversationsModel::as_ref(ctx)
                    .get_task_data(&task_id)
                    .unwrap()
                    .state,
                AmbientAgentTaskState::Failed
            );
        });
    });
}

#[test]
fn attachment_preparation_deadline_settles_an_unfinished_download() {
    let downloaded = block_on(await_attachment_preparation(pending(), ready(())));
    assert!(downloaded.is_empty());
}

#[test]
fn local_steering_uses_one_row_per_natural_tool_or_event_request() {
    use crate::ai::agent::ImageContext;
    use crate::ai::blocklist::PendingAttachment;
    for event_boundary in [false, true] {
        App::test((), move |mut app| async move {
            initialize_app_for_terminal_view(&mut app);
            let terminal = add_window_with_terminal(&mut app, None);
            let controller = terminal.read(&app, |view, _| view.ai_controller().clone());
            let id = controller.update(&mut app, |controller, ctx| {
                let id = BlocklistAIHistoryModel::handle(ctx).update(ctx, |history, ctx| {
                    history.start_new_conversation(terminal.id(), false, false, false, ctx)
                });
                controller.send_user_query_in_conversation("initial".into(), id, None, ctx);
                controller.context_model.update(ctx, |context, ctx| {
                    context.append_pending_attachments(
                        vec![PendingAttachment::Image(ImageContext {
                            data: "draft".into(),
                            file_name: "draft.png".into(),
                            mime_type: "image/png".into(),
                            is_figma: false,
                        })],
                        ctx,
                    );
                });
                id
            });
            QueuedQueryModel::handle(&app).update(&mut app, |queue, ctx| {
                queue.append(
                    id,
                    QueuedQuery::new(
                        "after response".into(),
                        QueuedQueryOrigin::QueueSlashCommand,
                    ),
                    ctx,
                );
                for prompt in ["first correction", "second correction"] {
                    queue.append(
                        id,
                        QueuedQuery::new(prompt.into(), QueuedQueryOrigin::LocalSteering),
                        ctx,
                    );
                }
            });
            controller.update(&mut app, |controller, ctx| {
                for stream in controller
                    .in_flight_response_streams
                    .stream_ids_for_conversation(id, ctx)
                {
                    controller
                        .in_flight_response_streams
                        .cleanup_stream(&stream);
                }
                if event_boundary {
                    BlocklistAIHistoryModel::handle(ctx).update(ctx, |history, _| {
                        history
                            .conversation_mut(&id)
                            .unwrap()
                            .set_status_for_test(ConversationStatus::WaitingForEvents);
                    });
                    OrchestrationEventService::handle(ctx).update(ctx, |service, ctx| {
                        service.enqueue_event_batch(
                            id,
                            vec![PendingEvent {
                                event_id: "event".into(),
                                source_agent_id: "child".into(),
                                attempt_count: 0,
                                detail: PendingEventDetail::Message {
                                    message_id: "message".into(),
                                    addresses: vec!["parent".into()],
                                    subject: "result".into(),
                                    message_body: "finished".into(),
                                },
                            }],
                            ctx,
                        );
                    });
                    controller.inject_pending_events_for_request(id, ctx);
                } else {
                    let task_id = BlocklistAIHistoryModel::as_ref(ctx)
                        .conversation(&id)
                        .unwrap()
                        .get_root_task_id()
                        .clone();
                    controller.action_model.update(ctx, |actions, ctx| {
                        actions.apply_finished_action_result(
                            id,
                            AIAgentActionResult {
                                id: "command".to_owned().into(),
                                task_id,
                                result: AIAgentActionResultType::RequestCommandOutput(
                                    RequestCommandOutputResult::Completed {
                                        command: "ls".into(),
                                        block_id: BlockId::new(),
                                        output: "files".into(),
                                        exit_code: ExitCode::from(0),
                                        start_ts: None,
                                        completed_ts: None,
                                    },
                                ),
                            },
                            ctx,
                        );
                    });
                    controller.send_follow_up_for_conversation(id, ctx);
                }
            });
            BlocklistAIHistoryModel::handle(&app).read(&app, |history, _| {
                assert_eq!(
                    user_queries_in_order(history, id),
                    ["initial", "first correction"]
                );
            });
            QueuedQueryModel::handle(&app).read(&app, |queue, _| {
                assert_eq!(
                    queue
                        .queue(id)
                        .iter()
                        .map(QueuedQuery::text)
                        .collect::<Vec<_>>(),
                    ["after response", "second correction"]
                );
            });
            controller.read(&app, |controller, ctx| {
                assert_eq!(
                    controller
                        .context_model
                        .as_ref(ctx)
                        .pending_attachments()
                        .len(),
                    1
                );
            });
        });
    }
}

#[test]
fn local_steering_row_filed_while_idle_dispatches_only_from_a_clean_idle_state() {
    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        let terminal = add_window_with_terminal(&mut app, None);
        let controller = terminal.read(&app, |view, _| view.ai_controller().clone());
        let (id, task_id, streams) = controller.update(&mut app, |controller, ctx| {
            let id = BlocklistAIHistoryModel::handle(ctx).update(ctx, |history, ctx| {
                history.start_new_conversation(terminal.id(), false, false, false, ctx)
            });
            controller.send_user_query_in_conversation("initial".into(), id, None, ctx);
            let task_id = BlocklistAIHistoryModel::as_ref(ctx)
                .conversation(&id)
                .unwrap()
                .get_root_task_id()
                .clone();
            let streams = controller
                .in_flight_response_streams
                .stream_ids_for_conversation(id, ctx);
            (id, task_id, streams)
        });
        let file_steering_row = |app: &mut App| {
            QueuedQueryModel::handle(app).update(app, |queue, ctx| {
                if let Some(row) = queue.pop_front(id, ctx) {
                    queue.append(id, row, ctx);
                } else {
                    queue.append(
                        id,
                        QueuedQuery::new("correction".into(), QueuedQueryOrigin::LocalSteering),
                        ctx,
                    );
                }
            });
        };
        // Mid-turn with a live stream: the row waits for a request boundary.
        file_steering_row(&mut app);
        controller.update(&mut app, |controller, ctx| {
            assert_eq!(
                controller
                    .in_flight_response_streams
                    .stream_ids_for_conversation(id, ctx),
                streams
            );
            assert_eq!(QueuedQueryModel::as_ref(ctx).queue(id).len(), 1);
            for stream in &streams {
                controller.in_flight_response_streams.cleanup_stream(stream);
            }
        });
        for status in [
            ConversationStatus::InProgress,
            ConversationStatus::Error,
            ConversationStatus::TransientError,
            ConversationStatus::Cancelled,
        ] {
            BlocklistAIHistoryModel::handle(&app).update(&mut app, |history, _| {
                history
                    .conversation_mut(&id)
                    .unwrap()
                    .set_status_for_test(status)
            });
            file_steering_row(&mut app);
            QueuedQueryModel::handle(&app).read(&app, |queue, _| {
                assert_eq!(queue.queue(id).len(), 1);
            });
        }
        controller.update(&mut app, |controller, ctx| {
            assert!(
                controller
                    .steer_head_prompt_for_request(id, &task_id, true, ctx)
                    .is_none()
            );
        });
        BlocklistAIHistoryModel::handle(&app).update(&mut app, |history, _| {
            history
                .conversation_mut(&id)
                .unwrap()
                .set_status_for_test(ConversationStatus::Success)
        });
        file_steering_row(&mut app);
        QueuedQueryModel::handle(&app).read(&app, |queue, _| {
            assert!(!queue.has_queue(id));
        });
        BlocklistAIHistoryModel::handle(&app).read(&app, |history, _| {
            assert_eq!(
                user_queries_in_order(history, id),
                ["initial", "correction"]
            );
        });
    });
}

#[test]
fn injection_interrupt_is_checked_again_at_the_next_request_boundary() {
    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        let terminal = add_window_with_terminal(&mut app, None);
        let controller = terminal.read(&app, |view, _| view.ai_controller().clone());
        let (id, task_id, _, action_id) = controller.update(&mut app, start_injection_command);
        controller.update(&mut app, |controller, _| {
            controller.terminal_model.lock().finish_block();
        });
        QueuedQueryModel::handle(&app).update(&mut app, |queue, ctx| {
            queue.append(
                id,
                QueuedQuery::new_shared_session_prompt(
                    "followup".into(),
                    ParticipantId::new(),
                    vec![],
                    None,
                ),
                ctx,
            );
        });
        controller.update(&mut app, |controller, ctx| {
            assert!(
                !controller
                    .commands_interrupted_for_injection
                    .contains_key(&id)
            );
            let block_id = {
                let mut model = controller.terminal_model.lock();
                model.simulate_long_running_block("lint", "working");
                let block = model.block_list_mut().active_block_mut();
                block.set_agent_interaction_mode_for_requested_command(action_id, None, id);
                block.id().clone()
            };
            assert!(
                controller
                    .steer_head_prompt_for_request(id, &task_id, false, ctx)
                    .is_none()
            );
            assert_eq!(
                controller.commands_interrupted_for_injection.get(&id),
                Some(&block_id)
            );
        });
    });
}

#[test]
fn injection_interrupt_waits_for_attachments_and_explicit_stop_clears_override() {
    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        let terminal = add_window_with_terminal(&mut app, None);
        let controller = terminal.read(&app, |view, _| view.ai_controller().clone());
        let (id, _, block_id, _) = controller.update(&mut app, start_injection_command);
        let row_id = QueuedQueryModel::handle(&app).update(&mut app, |queue, ctx| {
            queue.append(id, file_prompt(ParticipantId::new(), None), ctx)
        });
        controller.read(&app, |controller, _| {
            assert!(
                !controller
                    .commands_interrupted_for_injection
                    .contains_key(&id)
            );
        });
        QueuedQueryModel::handle(&app).update(&mut app, |queue, ctx| {
            queue.complete_preparation(id, row_id, prepared_file(), ctx);
        });
        controller.update(&mut app, |controller, ctx| {
            assert_eq!(
                controller.commands_interrupted_for_injection.get(&id),
                Some(&block_id)
            );
            controller.cancel_conversation_progress(id, CancellationReason::ManuallyCancelled, ctx);
            assert!(
                !controller
                    .commands_interrupted_for_injection
                    .contains_key(&id)
            );
        });
    });
}

#[test]
fn injection_interrupt_preserves_local_prompts_cli_wakes_and_other_owners() {
    for case in [
        "local-prompt",
        "cli",
        "wake",
        "command",
        "other-owner",
        "finished",
        "setup",
        "cancelled",
        "user-control",
    ] {
        App::test((), move |mut app| async move {
            initialize_app_for_terminal_view(&mut app);
            let terminal = add_window_with_terminal(&mut app, None);
            let controller = terminal.read(&app, |view, _| view.ai_controller().clone());
            let (id, _, _, _) = controller.update(&mut app, start_injection_command);
            controller.update(&mut app, |controller, ctx| {
                if case == "other-owner" {
                    controller
                        .terminal_model
                        .lock()
                        .block_list_mut()
                        .active_block_mut()
                        .set_agent_interaction_mode_for_requested_command(
                            "other".to_owned().into(),
                            None,
                            AIConversationId::new(),
                        );
                } else if case == "finished" {
                    controller.terminal_model.lock().finish_block();
                } else if case == "user-control" {
                    let mut model = controller.terminal_model.lock();
                    let block = model.block_list_mut().active_block_mut();
                    block
                        .set_agent_interaction_mode_for_agent_monitored_command(
                            &TaskId::new("cli".into()),
                            id,
                        )
                        .unwrap();
                    block.set_user_control_for_teardown();
                } else if case == "cancelled" {
                    BlocklistAIHistoryModel::handle(ctx).update(ctx, |history, ctx| {
                        history.update_conversation_status(
                            controller.terminal_surface_id,
                            id,
                            ConversationStatus::Cancelled,
                            ctx,
                        );
                    });
                }
                let mut base = ApiUserQuery::default();
                if case == "cli" {
                    base.intended_agent = AgentType::Cli.into();
                } else if case == "wake" {
                    base.origin = Some(UserQueryOrigin {
                        variant: Some(UserQueryOriginVariant::AgentMessageWake(Default::default())),
                    });
                }
                QueuedQueryModel::handle(ctx).update(ctx, |queue, ctx| {
                    if case == "setup" {
                        queue.begin_native_setup(id, ctx);
                    }
                    let row = if case == "command" {
                        QueuedQuery::new_command("ls".into(), QueuedQueryOrigin::QueueSlashCommand)
                    } else if case == "local-prompt" {
                        QueuedQuery::new("followup".into(), QueuedQueryOrigin::QueueSlashCommand)
                    } else {
                        QueuedQuery::new_shared_session_prompt(
                            "followup".into(),
                            ParticipantId::new(),
                            vec![],
                            Some(BaseUserQuery::from_proto(base)),
                        )
                    };
                    queue.append(id, row, ctx);
                });
                controller.maybe_interrupt_command_for_injection(id, ctx);
                assert!(
                    !controller
                        .commands_interrupted_for_injection
                        .contains_key(&id),
                    "{case}"
                );
            });
        });
    }
}

#[test]
fn injection_interrupt_falls_back_after_grace_without_waiting_for_command_results() {
    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        let terminal = add_window_with_terminal(&mut app, None);
        let controller = terminal.read(&app, |view, _| view.ai_controller().clone());
        let (id, task_id, block_id, _) = controller.update(&mut app, start_injection_command);
        controller.update(&mut app, |controller, ctx| {
            controller.send_user_query_in_conversation("monitor".into(), id, None, ctx);
        });
        let interrupts = Rc::new(RefCell::new(0));
        let observed_interrupts = interrupts.clone();
        app.update(|ctx| {
            ctx.subscribe_to_view(&terminal, move |_, event, _| {
                if let TerminalEvent::WriteBytesToPty { bytes } = event
                    && bytes.as_ref() == [3]
                {
                    *observed_interrupts.borrow_mut() += 1;
                }
            });
        });
        let streams = controller.read(&app, |controller, ctx| {
            controller
                .in_flight_response_streams
                .stream_ids_for_conversation(id, ctx)
        });
        let (sent, received) = unbounded();
        app.update(|ctx| {
            ctx.subscribe_to_model(&controller, move |_, event, _| {
                if matches!(
                    event,
                    BlocklistAIControllerEvent::SentRequest {
                        contains_user_query: true,
                        ..
                    }
                ) {
                    sent.try_send(()).unwrap();
                }
            });
        });
        QueuedQueryModel::handle(&app).update(&mut app, |queue, ctx| {
            queue.append(
                id,
                QueuedQuery::new_shared_session_prompt(
                    "followup".into(),
                    ParticipantId::new(),
                    vec![],
                    None,
                ),
                ctx,
            );
        });
        assert_eq!(*interrupts.borrow(), 1);
        assert!(received.is_empty());
        controller.read(&app, |controller, ctx| {
            assert_eq!(
                controller
                    .in_flight_response_streams
                    .stream_ids_for_conversation(id, ctx),
                streams
            );
        });
        received.recv().await.unwrap();
        let cli_task_id = controller.read(&app, |controller, _| {
            controller
                .terminal_model
                .lock()
                .block_list()
                .active_block()
                .cli_subagent_task_id()
                .unwrap()
                .clone()
        });
        BlocklistAIHistoryModel::handle(&app).read(&app, |history, _| {
            let exchange = history.conversation(&id).unwrap().get_task(&cli_task_id)
                .unwrap().exchanges().last().unwrap();
            assert!(matches!(exchange.input.as_slice(),
                [AIAgentInput::UserQuery { query, intended_agent: Some(AgentType::Cli), running_command: Some(_), .. }]
                    if query == "Exit the running shell command"));
        });
        controller.update(&mut app, |controller, ctx| {
            controller.maybe_interrupt_command_for_injection(id, ctx);
            assert!(
                controller
                    .steer_head_prompt_for_request(id, &task_id, false, ctx)
                    .is_none()
            );
            assert_ne!(
                controller
                    .in_flight_response_streams
                    .stream_ids_for_conversation(id, ctx),
                streams
            );
            assert_eq!(
                controller.commands_interrupted_for_injection.get(&id),
                Some(&block_id)
            );
            assert_eq!(
                BlocklistAIHistoryModel::as_ref(ctx)
                    .conversation(&id)
                    .unwrap()
                    .status(),
                &ConversationStatus::InProgress
            );
        });
        assert_eq!(
            *interrupts.borrow(),
            1,
            "an ignored interrupt must not be retried"
        );
        controller.update(&mut app, |controller, ctx| {
            controller.terminal_model.lock().finish_block();
            assert!(
                matches!(controller.steer_head_prompt_for_request(id, &task_id, false, ctx),
                Some(AIAgentInput::UserQuery { query, .. }) if query == "followup")
            );
            assert!(
                controller
                    .steer_head_prompt_for_request(id, &task_id, false, ctx)
                    .is_none()
            );
            assert!(
                !controller
                    .commands_interrupted_for_injection
                    .contains_key(&id)
            );
        });
        QueuedQueryModel::handle(&app).update(&mut app, |queue, ctx| {
            queue.append(
                id,
                QueuedQuery::new_shared_session_prompt(
                    "second followup".into(),
                    ParticipantId::new(),
                    vec![],
                    None,
                ),
                ctx,
            );
        });
        controller.update(&mut app, |controller, ctx| {
            assert!(
                matches!(controller.steer_head_prompt_for_request(id, &task_id, false, ctx),
                Some(AIAgentInput::UserQuery { query, .. }) if query == "second followup")
            );
        });
        assert_eq!(*interrupts.borrow(), 1);
    });
}

#[test]
fn injection_interrupt_fallback_starts_cli_before_the_first_command_result() {
    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        let terminal = add_window_with_terminal(&mut app, None);
        let controller = terminal.read(&app, |view, _| view.ai_controller().clone());
        let (id, root_task_id, block_id, action_id) =
            controller.update(&mut app, start_injection_command);
        controller.update(&mut app, |controller, _| {
            controller
                .terminal_model
                .lock()
                .block_list_mut()
                .active_block_mut()
                .set_was_long_running(false.into());
        });
        let (sent, received) = unbounded();
        app.update(|ctx| {
            ctx.subscribe_to_model(&controller, move |_, event, _| {
                if matches!(
                    event,
                    BlocklistAIControllerEvent::SentRequest {
                        contains_user_query: true,
                        ..
                    }
                ) {
                    sent.try_send(()).unwrap();
                }
            });
        });
        QueuedQueryModel::handle(&app).update(&mut app, |queue, ctx| {
            queue.append(
                id,
                QueuedQuery::new_shared_session_prompt(
                    "followup".into(),
                    ParticipantId::new(),
                    vec![],
                    None,
                ),
                ctx,
            );
        });
        assert!(received.is_empty());
        received.recv().await.unwrap();
        let cli_task_id = controller.read(&app, |controller, _| {
            controller
                .terminal_model
                .lock()
                .block_list()
                .active_block()
                .cli_subagent_task_id()
                .unwrap()
                .clone()
        });
        BlocklistAIHistoryModel::handle(&app).read(&app, |history, _| {
            let conversation = history.conversation(&id).unwrap();
            let exchange = conversation
                .get_task(&cli_task_id)
                .unwrap()
                .exchanges()
                .last()
                .unwrap();
            assert!(matches!(exchange.input.as_slice(),
                [AIAgentInput::UserQuery {
                    query, intended_agent: Some(AgentType::Cli), base: Some(base),
                    running_command: Some(command), referenced_attachments, ..
                }] if query == "Exit the running shell command"
                    && command.block_id == block_id
                    && command.requested_command_id.as_ref() == Some(&action_id)
                    && referenced_attachments.is_empty()
                    && matches!(base.to_proto().origin.unwrap().variant,
                        Some(UserQueryOriginVariant::ServerSynthesized(_)))
            ));
            assert_eq!(user_queries_in_order(history, id), vec!["initial"]);
        });
        controller.update(&mut app, |controller, ctx| {
            let exchange_count = BlocklistAIHistoryModel::as_ref(ctx)
                .conversation(&id)
                .unwrap()
                .exchange_count();
            controller.maybe_interrupt_command_for_injection(id, ctx);
            assert_eq!(
                BlocklistAIHistoryModel::as_ref(ctx)
                    .conversation(&id)
                    .unwrap()
                    .exchange_count(),
                exchange_count
            );
            assert_eq!(
                controller.commands_interrupted_for_injection.get(&id),
                Some(&block_id)
            );
            assert_eq!(
                QueuedQueryModel::as_ref(ctx).ready_head(id).unwrap().text(),
                "followup"
            );
            assert!(
                controller
                    .steer_head_prompt_for_request(id, &root_task_id, false, ctx)
                    .is_none()
            );
        });
    });
}

#[test]
fn injection_exit_prompt_is_skipped_when_the_pty_interrupt_finished_the_command() {
    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        let terminal = add_window_with_terminal(&mut app, None);
        let controller = terminal.read(&app, |view, _| view.ai_controller().clone());
        let (id, task_id, block_id, _) = controller.update(&mut app, start_injection_command);
        QueuedQueryModel::handle(&app).update(&mut app, |queue, ctx| {
            queue.append(
                id,
                QueuedQuery::new_shared_session_prompt(
                    "followup".into(),
                    ParticipantId::new(),
                    vec![],
                    None,
                ),
                ctx,
            );
        });
        controller.update(&mut app, |controller, ctx| {
            controller.terminal_model.lock().finish_block();
            let streams = controller
                .in_flight_response_streams
                .stream_ids_for_conversation(id, ctx);
            controller.send_exit_prompt_to_long_running_command(id, &block_id, ctx);
            assert_eq!(
                controller
                    .in_flight_response_streams
                    .stream_ids_for_conversation(id, ctx),
                streams
            );
            let history = BlocklistAIHistoryModel::as_ref(ctx);
            assert_eq!(history.conversation(&id).unwrap().exchange_count(), 1);
            assert_eq!(user_queries_in_order(history, id), vec!["initial"]);
            assert!(matches!(
                controller.steer_head_prompt_for_request(id, &task_id, false, ctx),
                Some(AIAgentInput::UserQuery { query, .. }) if query == "followup"
            ));
        });
    });
}

#[test]
fn injection_exit_prompt_rejects_a_primary_task_in_stale_cli_metadata() {
    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        let terminal = add_window_with_terminal(&mut app, None);
        let controller = terminal.read(&app, |view, _| view.ai_controller().clone());
        let (id, root_task_id, block_id, _) = controller.update(&mut app, start_injection_command);
        QueuedQueryModel::handle(&app).update(&mut app, |queue, ctx| {
            queue.append(
                id,
                QueuedQuery::new_shared_session_prompt(
                    "followup".into(),
                    ParticipantId::new(),
                    vec![],
                    None,
                ),
                ctx,
            );
        });
        controller.update(&mut app, |controller, ctx| {
            controller
                .terminal_model
                .lock()
                .block_list_mut()
                .active_block_mut()
                .set_agent_interaction_mode_for_agent_monitored_command(&root_task_id, id)
                .unwrap();
            controller.send_exit_prompt_to_long_running_command(id, &block_id, ctx);
            let history = BlocklistAIHistoryModel::as_ref(ctx);
            assert_eq!(history.conversation(&id).unwrap().exchange_count(), 1);
            assert_eq!(user_queries_in_order(history, id), vec!["initial"]);
        });
    });
}

#[test]
fn injection_interrupt_initial_exit_130_continues_with_result_and_prompt() {
    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        let terminal = add_window_with_terminal(&mut app, None);
        let controller = terminal.read(&app, |view, _| view.ai_controller().clone());
        let (id, task_id, block_id, action_id) =
            controller.update(&mut app, start_injection_command);
        controller.update(&mut app, |controller, _| {
            controller
                .terminal_model
                .lock()
                .block_list_mut()
                .active_block_mut()
                .set_was_long_running(false.into());
        });
        QueuedQueryModel::handle(&app).update(&mut app, |queue, ctx| {
            queue.set_delivery_mode(id, QueuedPromptDeliveryMode::Queueing);
            queue.append(
                id,
                QueuedQuery::new_shared_session_prompt(
                    "followup".into(),
                    ParticipantId::new(),
                    vec![],
                    None,
                ),
                ctx,
            );
        });
        let result =
            AIAgentActionResultType::RequestCommandOutput(RequestCommandOutputResult::Completed {
                command: "lint".into(),
                block_id,
                output: "partial output".into(),
                exit_code: ExitCode::from(130),
                start_ts: None,
                completed_ts: None,
            });
        let actions = controller.update(&mut app, |controller, ctx| {
            assert!(controller.is_injection_interrupt_completion(id, &result));
            for stream in controller
                .in_flight_response_streams
                .stream_ids_for_conversation(id, ctx)
            {
                controller
                    .in_flight_response_streams
                    .cleanup_stream(&stream);
            }
            controller.terminal_model.lock().finish_block();
            controller.action_model.clone()
        });
        actions.update(&mut app, |actions, ctx| {
            actions.apply_finished_action_result(
                id,
                AIAgentActionResult {
                    id: action_id,
                    task_id,
                    result,
                },
                ctx,
            );
        });
        BlocklistAIHistoryModel::handle(&app).read(&app, |history, _| {
            let conversation = history.conversation(&id).unwrap();
            assert_eq!(conversation.status(), &ConversationStatus::InProgress);
            assert_eq!(
                user_queries_in_order(history, id),
                vec!["initial", "followup"]
            );
            let exchange = conversation.root_task_exchanges().last().unwrap();
            assert!(matches!(exchange.input.as_slice(),
                [AIAgentInput::ActionResult { result, .. }, AIAgentInput::UserQuery { query, .. }]
                    if query == "followup" && matches!(&result.result, AIAgentActionResultType::RequestCommandOutput(
                        RequestCommandOutputResult::Completed { exit_code, output, .. }
                    ) if exit_code.value() == 130 && output == "partial output")));
        });
    });
}

/// The text of every `UserQuery` input across `id`'s root-task exchanges, in the order they
/// were appended to history.
fn user_queries_in_order(history: &BlocklistAIHistoryModel, id: AIConversationId) -> Vec<String> {
    history
        .conversation(&id)
        .unwrap()
        .root_task_exchanges()
        .flat_map(|exchange| exchange.input.iter())
        .filter_map(|input| match input {
            AIAgentInput::UserQuery { query, .. } => Some(query.clone()),
            _ => None,
        })
        .collect()
}

fn settle_native_request(
    controller: &mut BlocklistAIController,
    id: AIConversationId,
    ctx: &mut ModelContext<BlocklistAIController>,
) {
    for stream in controller
        .in_flight_response_streams
        .stream_ids_for_conversation(id, ctx)
    {
        controller
            .in_flight_response_streams
            .cleanup_stream(&stream);
    }
    BlocklistAIHistoryModel::handle(ctx).update(ctx, |history, _| {
        history
            .conversation_mut(&id)
            .unwrap()
            .set_status_for_test(ConversationStatus::Success);
    });
}

fn file_prompt(participant: ParticipantId, base: Option<BaseUserQuery>) -> QueuedQuery {
    QueuedQuery::new_shared_session_prompt(
        "file followup".into(),
        participant,
        vec![AgentAttachment::FileReference {
            attachment_id: "attachment-id".into(),
            file_name: "event-payload.json".into(),
        }],
        base,
    )
}

fn prepared_file() -> HashMap<String, AIAgentAttachment> {
    HashMap::from([(
        "event-payload.json".into(),
        AIAgentAttachment::FilePathReference {
            file_id: "attachment-id".into(),
            file_name: "event-payload.json".into(),
            file_path: "/workspace/.warp/attachments/attachment-id_event-payload.json".into(),
        },
    )])
}

#[test]
fn prepared_file_prompt_steers_without_interrupting_or_redownloading() {
    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        let terminal = add_window_with_terminal(&mut app, None);
        let controller = terminal.read(&app, |terminal, _| terminal.ai_controller().clone());
        let participant = ParticipantId::new();
        let base = BaseUserQuery::from_proto(multi_agent_api::request::input::UserQuery {
            query: "server followup".into(),
            origin: Some(multi_agent_api::UserQueryOrigin::default()),
            ..Default::default()
        });
        let (id, query_id, streams) = controller.update(&mut app, |controller, ctx| {
            let id = controller.bind_native_prompt_conversation(None, ctx);
            controller.send_user_query_in_conversation("initial".into(), id, None, ctx);
            let query_id = QueuedQueryModel::handle(ctx).update(ctx, |queue, ctx| {
                queue.append(
                    id,
                    file_prompt(participant.clone(), Some(base.clone())),
                    ctx,
                )
            });
            let task_id = BlocklistAIHistoryModel::as_ref(ctx)
                .conversation(&id)
                .unwrap()
                .get_root_task_id()
                .clone();
            assert!(
                controller
                    .steer_head_prompt_for_request(id, &task_id, false, ctx)
                    .is_none()
            );
            controller.dispatch_queued_warp_agent_prompt(id, Some(query_id), ctx);
            assert_eq!(QueuedQueryModel::as_ref(ctx).queue(id).len(), 1);
            (
                id,
                query_id,
                controller
                    .in_flight_response_streams
                    .stream_ids_for_conversation(id, ctx),
            )
        });
        QueuedQueryModel::handle(&app).update(&mut app, |queue, ctx| {
            queue.complete_preparation(id, query_id, prepared_file(), ctx);
        });
        controller.update(&mut app, |controller, ctx| {
            assert_eq!(controller.in_flight_response_streams.stream_ids_for_conversation(id, ctx), streams);
            let task_id = BlocklistAIHistoryModel::as_ref(ctx)
                .conversation(&id).unwrap().get_root_task_id().clone();
            let input = controller.steer_head_prompt_for_request(id, &task_id, false, ctx).unwrap();
            let AIAgentInput::UserQuery { query, referenced_attachments, base: input_base, .. } = &input else {
                panic!("expected a user query");
            };
            assert_eq!(query, "server followup");
            assert_eq!(input_base.as_ref(), Some(&base));
            assert!(matches!(
                referenced_attachments.get("event-payload.json"),
                Some(AIAgentAttachment::FilePathReference { file_id, file_path, .. })
                    if file_id == "attachment-id"
                        && file_path == "/workspace/.warp/attachments/attachment-id_event-payload.json"
            ));
            assert_eq!(controller.get_current_response_initiator(), Some(participant));
            assert!(!QueuedQueryModel::as_ref(ctx).has_queue(id));
            assert!(controller.steer_head_prompt_for_request(id, &task_id, false, ctx).is_none());
        });
    });
}

#[test]
fn ready_event_dispatches_only_when_the_conversation_is_idle_after_an_exchange() {
    for status in [
        ConversationStatus::Success,
        ConversationStatus::InProgress,
        ConversationStatus::Cancelled,
    ] {
        App::test((), move |mut app| async move {
            initialize_app_for_terminal_view(&mut app);
            let terminal = add_window_with_terminal(&mut app, None);
            let controller = terminal.read(&app, |terminal, _| terminal.ai_controller().clone());
            let id = controller.update(&mut app, |controller, ctx| {
                let id = controller.bind_native_prompt_conversation(None, ctx);
                controller.send_user_query_in_conversation("initial".into(), id, None, ctx);
                for stream_id in controller
                    .in_flight_response_streams
                    .stream_ids_for_conversation(id, ctx)
                {
                    controller
                        .in_flight_response_streams
                        .cleanup_stream(&stream_id);
                }
                id
            });
            BlocklistAIHistoryModel::handle(&app).update(&mut app, |history, ctx| {
                history.update_conversation_status(terminal.id(), id, status.clone(), ctx);
            });
            let query_id = QueuedQueryModel::handle(&app).update(&mut app, |queue, ctx| {
                queue.finish_native_setup(id, ctx);
                queue.append(id, file_prompt(ParticipantId::new(), None), ctx)
            });
            QueuedQueryModel::handle(&app).update(&mut app, |queue, ctx| {
                queue.complete_preparation(id, query_id, prepared_file(), ctx);
            });
            BlocklistAIHistoryModel::handle(&app).read(&app, |history, _| {
                let queries = user_queries_in_order(history, id);
                if status == ConversationStatus::Success {
                    assert_eq!(queries, vec!["initial", "file followup"]);
                } else {
                    assert_eq!(queries, vec!["initial"]);
                }
            });
        });
    }
}

#[test]
fn delayed_file_prompt_dispatches_after_promptless_startup_setup_finishes() {
    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        let terminal = add_window_with_terminal(&mut app, None);
        let controller = terminal.read(&app, |terminal, _| terminal.ai_controller().clone());
        let (id, query_id) = controller.update(&mut app, |controller, ctx| {
            let id = controller.bind_native_prompt_conversation(None, ctx);
            let query_id = QueuedQueryModel::handle(ctx).update(ctx, |queue, ctx| {
                queue.append(id, file_prompt(ParticipantId::new(), None), ctx)
            });

            QueuedQueryModel::handle(ctx).update(ctx, |queue, ctx| {
                queue.finish_native_setup(id, ctx);
            });
            controller.dispatch_queued_warp_agent_prompt(id, None, ctx);

            let conversation = BlocklistAIHistoryModel::as_ref(ctx)
                .conversation(&id)
                .unwrap();
            assert_eq!(conversation.status(), &ConversationStatus::InProgress);
            assert_eq!(conversation.exchange_count(), 0);
            assert_eq!(QueuedQueryModel::as_ref(ctx).queue(id).len(), 1);
            (id, query_id)
        });

        QueuedQueryModel::handle(&app).update(&mut app, |queue, ctx| {
            queue.complete_preparation(id, query_id, prepared_file(), ctx);
        });

        BlocklistAIHistoryModel::handle(&app).read(&app, |history, _| {
            assert_eq!(user_queries_in_order(history, id), vec!["file followup"]);
        });
        QueuedQueryModel::handle(&app).read(&app, |queue, _| {
            assert!(!queue.has_queue(id));
        });
    });
}

#[test]
fn missing_download_configuration_settles_eagerly_without_waiting_for_dispatch() {
    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        let terminal = add_window_with_terminal(&mut app, None);
        let controller = terminal.read(&app, |terminal, _| terminal.ai_controller().clone());
        controller.update(&mut app, |controller, ctx| {
            let id = controller.bind_native_prompt_conversation(None, ctx);
            controller.execute_warp_agent_prompt_from_shared_session_injection(
                "followup".into(),
                None,
                vec![AgentAttachment::FileReference {
                    attachment_id: "attachment-id".into(),
                    file_name: "event-payload.json".into(),
                }],
                ParticipantId::new(),
                None,
                ctx,
            );
            let row = &QueuedQueryModel::as_ref(ctx).queue(id)[0];
            assert!(row.is_ready());
            assert!(row.text().contains("could not be downloaded"));
            assert!(QueuedQueryModel::as_ref(ctx).ready_head(id).is_none());
        });
    });
}

#[test]
fn startup_injections_preserve_the_initial_stream_until_a_request_boundary() {
    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        let _agent_view = FeatureFlag::AgentView.override_enabled(true);
        let terminal = add_window_with_terminal(&mut app, None);
        let controller = terminal.read(&app, |terminal, _| terminal.ai_controller().clone());
        let participant = ParticipantId::new();
        let id = controller.update(&mut app, |controller, ctx| {
            let id = controller.bind_native_prompt_conversation(None, ctx);
            controller.execute_warp_agent_prompt_from_shared_session_injection(
                "prompt2".into(),
                None,
                vec![],
                participant.clone(),
                None,
                ctx,
            );
            controller.execute_warp_agent_prompt_from_shared_session_injection(
                "prompt3".into(),
                None,
                vec![],
                participant.clone(),
                None,
                ctx,
            );
            assert_eq!(
                QueuedQueryModel::as_ref(ctx)
                    .queue(id)
                    .iter()
                    .map(QueuedQuery::text)
                    .collect::<Vec<_>>(),
                vec!["prompt2", "prompt3"],
                "both should be held behind the not-yet-sent initial prompt"
            );
            id
        });
        terminal.update(&mut app, |terminal, ctx| {
            terminal.enter_agent_view(None, Some(id), AgentViewEntryOrigin::Cli, ctx);
        });

        let initial_streams = controller.update(&mut app, |controller, ctx| {
            controller.send_user_query_in_conversation("prompt1".into(), id, None, ctx);
            let streams = controller
                .in_flight_response_streams
                .stream_ids_for_conversation(id, ctx);
            controller.dispatch_queued_warp_agent_prompt(id, None, ctx);
            assert_eq!(
                controller
                    .in_flight_response_streams
                    .stream_ids_for_conversation(id, ctx),
                streams
            );
            streams
        });
        assert_eq!(initial_streams.len(), 1);

        QueuedQueryModel::handle(&app).read(&app, |queue, _| {
            assert_eq!(
                queue
                    .queue(id)
                    .iter()
                    .map(QueuedQuery::text)
                    .collect::<Vec<_>>(),
                vec!["prompt2", "prompt3"]
            );
        });
        BlocklistAIHistoryModel::handle(&app).read(&app, |history, _| {
            assert_eq!(user_queries_in_order(history, id), vec!["prompt1"]);
        });

        controller.update(&mut app, |controller, ctx| {
            for stream in initial_streams {
                controller
                    .in_flight_response_streams
                    .cleanup_stream(&stream);
            }
            controller.send_follow_up_for_conversation(id, ctx);
        });
        BlocklistAIHistoryModel::handle(&app).read(&app, |history, _| {
            assert_eq!(
                user_queries_in_order(history, id),
                vec!["prompt1", "prompt2"]
            );
        });
        QueuedQueryModel::handle(&app).read(&app, |queue, _| {
            assert_eq!(
                queue
                    .queue(id)
                    .iter()
                    .map(QueuedQuery::text)
                    .collect::<Vec<_>>(),
                vec!["prompt3"]
            );
        });

        controller.update(&mut app, |controller, ctx| {
            settle_native_request(controller, id, ctx);
        });
        terminal.update(&mut app, |terminal, ctx| {
            terminal.drain_queued_prompts(id, FinishReason::Complete, ctx);
        });
        BlocklistAIHistoryModel::handle(&app).read(&app, |history, _| {
            assert_eq!(
                user_queries_in_order(history, id),
                vec!["prompt1", "prompt2", "prompt3"]
            );
        });
        QueuedQueryModel::handle(&app).read(&app, |queue, _| {
            assert!(!queue.has_queue(id));
        });
    });
}

/// The fallback text the server sends with an agent wake.
const WAKE_PROMPT: &str = "You have received new agent messages. Read all unread agent messages.";

/// A base whose origin is the server's agent-message wake.
fn agent_message_wake_base() -> BaseUserQuery {
    BaseUserQuery::from_proto(multi_agent_api::request::input::UserQuery {
        origin: Some(multi_agent_api::UserQueryOrigin {
            variant: Some(
                multi_agent_api::user_query_origin::Variant::AgentMessageWake(
                    multi_agent_api::user_query_origin::AgentMessageWake { message_count: 1 },
                ),
            ),
        }),
        ..Default::default()
    })
}

fn assert_wake_sent_as_input_not_query(history: &BlocklistAIHistoryModel, id: AIConversationId) {
    let inputs: Vec<_> = history
        .conversation(&id)
        .unwrap()
        .root_task_exchanges()
        .flat_map(|exchange| exchange.input.iter())
        .collect();
    assert!(
        inputs
            .iter()
            .any(|input| matches!(input, AIAgentInput::AgentWake)),
        "expected an AgentWake input among: {inputs:?}"
    );
    assert!(
        user_queries_in_order(history, id)
            .iter()
            .all(|query| query != WAKE_PROMPT),
        "the wake's fallback text must never be relayed as literal query text"
    );
}

#[test]
fn agent_message_wake_origin_becomes_an_agent_wake_input_not_a_query() {
    // The wake must be recognized even when it arrives through the startup-injection queue.
    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        let _agent_view = FeatureFlag::AgentView.override_enabled(true);
        let terminal = add_window_with_terminal(&mut app, None);
        let controller = terminal.read(&app, |terminal, _| terminal.ai_controller().clone());
        let participant = ParticipantId::new();
        let id = controller.update(&mut app, |controller, ctx| {
            let id = controller.bind_native_prompt_conversation(None, ctx);
            controller.execute_warp_agent_prompt_from_shared_session_injection(
                WAKE_PROMPT.to_owned(),
                None,
                vec![],
                participant,
                Some(agent_message_wake_base()),
                ctx,
            );
            id
        });
        terminal.update(&mut app, |terminal, ctx| {
            terminal.enter_agent_view(None, Some(id), AgentViewEntryOrigin::Cli, ctx);
        });

        controller.update(&mut app, |controller, ctx| {
            controller.send_user_query_in_conversation("prompt1".into(), id, None, ctx);
            settle_native_request(controller, id, ctx);
            controller.dispatch_queued_warp_agent_prompt(id, None, ctx);
        });

        BlocklistAIHistoryModel::handle(&app).read(&app, |history, _| {
            assert_wake_sent_as_input_not_query(history, id);
        });
    });
}

#[test]
fn agent_message_wake_origin_is_recognized_when_steered_into_a_follow_up() {
    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        let _agent_view = FeatureFlag::AgentView.override_enabled(true);
        let terminal = add_window_with_terminal(&mut app, None);
        let controller = terminal.read(&app, |terminal, _| terminal.ai_controller().clone());
        let participant = ParticipantId::new();
        let id = controller.update(&mut app, |controller, ctx| {
            let id = controller.bind_native_prompt_conversation(None, ctx);
            // Sending the initial prompt first queues the wake behind it instead of dispatching it.
            controller.send_user_query_in_conversation("prompt1".into(), id, None, ctx);
            controller.execute_warp_agent_prompt_from_shared_session_injection(
                WAKE_PROMPT.to_owned(),
                None,
                vec![],
                participant,
                Some(agent_message_wake_base()),
                ctx,
            );
            assert_eq!(
                QueuedQueryModel::as_ref(ctx)
                    .queue(id)
                    .iter()
                    .map(QueuedQuery::text)
                    .collect::<Vec<_>>(),
                vec![WAKE_PROMPT],
                "the wake should be queued behind the active prompt1 turn"
            );
            id
        });
        terminal.update(&mut app, |terminal, ctx| {
            terminal.enter_agent_view(None, Some(id), AgentViewEntryOrigin::Cli, ctx);
        });

        // End prompt1's turn without draining the queue, so the follow-up steers the queued wake.
        controller.update(&mut app, |controller, ctx| {
            controller.cancel_conversation_progress(id, CancellationReason::ManuallyCancelled, ctx);
            assert!(
                !controller.has_active_stream_for_conversation(id, ctx),
                "prompt1's stream must be cleared before steering can run"
            );
            controller.send_follow_up_for_conversation(id, ctx);
        });

        BlocklistAIHistoryModel::handle(&app).read(&app, |history, _| {
            assert_wake_sent_as_input_not_query(history, id);
        });
        QueuedQueryModel::handle(&app).read(&app, |queue, _| {
            assert!(
                !queue.has_queue(id),
                "the steered wake row must leave the queue"
            );
        });
    });
}

#[test]
fn native_wait_rechecks_the_fifo_after_an_older_wake() {
    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        let terminal = add_window_with_terminal(&mut app, None);
        let controller = terminal.read(&app, |terminal, _| terminal.ai_controller().clone());
        let id = controller.update(&mut app, |controller, ctx| {
            let id = controller.bind_native_prompt_conversation(None, ctx);
            controller.send_user_query_in_conversation("initial".into(), id, None, ctx);
            for (prompt, base) in [
                (WAKE_PROMPT, Some(agent_message_wake_base())),
                ("human follow-up", None),
                ("next follow-up", None),
            ] {
                controller.execute_warp_agent_prompt_from_shared_session_injection(
                    prompt.into(),
                    None,
                    vec![],
                    ParticipantId::new(),
                    base,
                    ctx,
                );
            }
            for stream in controller
                .in_flight_response_streams
                .stream_ids_for_conversation(id, ctx)
            {
                controller
                    .in_flight_response_streams
                    .cleanup_stream(&stream);
            }
            controller.send_follow_up_for_conversation(id, ctx);
            let history = BlocklistAIHistoryModel::as_ref(ctx);
            assert_wake_sent_as_input_not_query(history, id);
            assert_eq!(user_queries_in_order(history, id), ["initial"]);
            assert_eq!(QueuedQueryModel::as_ref(ctx).queue(id).len(), 2);
            id
        });
        let (waiting_tx, waiting_rx) = oneshot::channel();
        app.update(|ctx| {
            let mut waiting_tx = Some(waiting_tx);
            ctx.subscribe_to_model(&BlocklistAIHistoryModel::handle(ctx), move |_, event, _| {
                if let BlocklistAIHistoryEvent::UpdatedConversationStatus {
                    conversation_id,
                    new_status: ConversationStatus::WaitingForEvents,
                    ..
                } = event
                    && *conversation_id == id
                    && let Some(tx) = waiting_tx.take()
                {
                    let _ = tx.send(());
                }
            });
        });
        let action_model = controller.update(&mut app, |controller, ctx| {
            for stream in controller
                .in_flight_response_streams
                .stream_ids_for_conversation(id, ctx)
            {
                controller
                    .in_flight_response_streams
                    .cleanup_stream(&stream);
            }
            let task_id = BlocklistAIHistoryModel::as_ref(ctx)
                .conversation(&id)
                .unwrap()
                .get_root_task_id()
                .clone();
            controller.action_model.update(ctx, |actions, ctx| {
                actions.queue_actions(
                    vec![AIAgentAction {
                        id: AIAgentActionId::from("wait-action".to_owned()),
                        task_id,
                        action: AIAgentActionType::WaitForEvents {
                            tool_call_id: "wait-action".into(),
                            idle_timeout_seconds: 600,
                        },
                        requires_result: true,
                    }],
                    id,
                    ctx,
                );
            });
            controller.action_model.clone()
        });

        let result = select(waiting_rx, Box::pin(Timer::after(Duration::from_secs(5)))).await;
        assert!(
            matches!(result, Either::Left((Ok(()), _))),
            "wait did not start"
        );
        BlocklistAIHistoryModel::handle(&app).read(&app, |history, _| {
            assert_eq!(
                user_queries_in_order(history, id),
                ["initial", "human follow-up"]
            );
        });
        QueuedQueryModel::handle(&app).read(&app, |queue, _| {
            assert_eq!(
                queue
                    .queue(id)
                    .iter()
                    .map(QueuedQuery::text)
                    .collect::<Vec<_>>(),
                ["next follow-up"]
            );
        });
        action_model.read(&app, |actions, _| {
            assert!(!actions.has_unfinished_actions_for_conversation(id));
        });
    });
}

#[test]
fn native_idle_rechecks_the_fifo_after_the_stream_closes() {
    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        let terminal = add_window_with_terminal(&mut app, None);
        let controller = terminal.read(&app, |terminal, _| terminal.ai_controller().clone());
        let (id, stream) = controller.update(&mut app, |controller, ctx| {
            let id = controller.bind_native_prompt_conversation(None, ctx);
            assert!(controller.send_user_query_in_conversation("initial".into(), id, None, ctx));
            let stream_id = controller
                .in_flight_response_streams
                .stream_ids_for_conversation(id, ctx)
                .pop()
                .unwrap();
            controller
                .in_flight_response_streams
                .cleanup_stream(&stream_id);
            let stream = ctx.add_model(|_| ResponseStream::new_for_test(stream_id.clone()));
            controller.register_mock_stream_for_test(stream_id, id, stream.clone(), ctx);
            for prompt in ["first follow-up", "second follow-up"] {
                controller.execute_warp_agent_prompt_from_shared_session_injection(
                    prompt.into(),
                    None,
                    vec![],
                    ParticipantId::new(),
                    None,
                    ctx,
                );
            }
            (id, stream)
        });

        stream.update(&mut app, |stream, ctx| {
            stream.emit_response_event_for_test(
                ResponseEvent {
                    r#type: Some(response_event::Type::Init(response_event::StreamInit {
                        request_id: "test-request".into(),
                        conversation_id: "test-conversation".into(),
                        run_id: String::new(),
                    })),
                },
                ctx,
            );
            stream.emit_response_event_for_test(
                ResponseEvent {
                    r#type: Some(response_event::Type::Finished(StreamFinished {
                        reason: Some(stream_finished::Reason::Done(stream_finished::Done {})),
                        ..Default::default()
                    })),
                },
                ctx,
            );
        });
        BlocklistAIHistoryModel::handle(&app).read(&app, |history, _| {
            assert_eq!(
                history.conversation(&id).unwrap().status(),
                &ConversationStatus::Success
            );
            assert_eq!(user_queries_in_order(history, id), ["initial"]);
        });
        stream.update(&mut app, |stream, ctx| {
            stream.emit_after_stream_finished_for_test(ctx);
        });
        BlocklistAIHistoryModel::handle(&app).read(&app, |history, _| {
            assert_eq!(
                user_queries_in_order(history, id),
                ["initial", "first follow-up"]
            );
        });
        QueuedQueryModel::handle(&app).read(&app, |queue, _| {
            assert_eq!(
                queue
                    .queue(id)
                    .iter()
                    .map(QueuedQuery::text)
                    .collect::<Vec<_>>(),
                ["second follow-up"]
            );
        });
    });
}

#[test]
fn wake_text_without_the_wake_origin_stays_a_user_query() {
    for base in [
        None,
        Some(BaseUserQuery::from_proto(
            multi_agent_api::request::input::UserQuery {
                origin: Some(warp_client_origin()),
                ..Default::default()
            },
        )),
    ] {
        App::test((), move |mut app| async move {
            initialize_app_for_terminal_view(&mut app);
            let _agent_view = FeatureFlag::AgentView.override_enabled(true);
            let terminal = add_window_with_terminal(&mut app, None);
            let controller = terminal.read(&app, |terminal, _| terminal.ai_controller().clone());
            let id = controller.update(&mut app, |controller, ctx| {
                let id = controller.bind_native_prompt_conversation(None, ctx);
                controller.execute_warp_agent_prompt_from_shared_session_injection(
                    WAKE_PROMPT.to_owned(),
                    None,
                    vec![],
                    ParticipantId::new(),
                    base,
                    ctx,
                );
                id
            });
            terminal.update(&mut app, |terminal, ctx| {
                terminal.enter_agent_view(None, Some(id), AgentViewEntryOrigin::Cli, ctx);
            });

            controller.update(&mut app, |controller, ctx| {
                controller.send_user_query_in_conversation("prompt1".into(), id, None, ctx);
                settle_native_request(controller, id, ctx);
                controller.dispatch_queued_warp_agent_prompt(id, None, ctx);
            });

            BlocklistAIHistoryModel::handle(&app).read(&app, |history, _| {
                let inputs: Vec<_> = history
                    .conversation(&id)
                    .unwrap()
                    .root_task_exchanges()
                    .flat_map(|exchange| exchange.input.iter())
                    .collect();
                assert!(
                    !inputs
                        .iter()
                        .any(|input| matches!(input, AIAgentInput::AgentWake)),
                    "no AgentWake input expected among: {inputs:?}"
                );
                assert_eq!(
                    user_queries_in_order(history, id),
                    vec!["prompt1", WAKE_PROMPT]
                );
            });
        });
    }
}

#[test]
fn orchestration_events_wait_for_the_native_setup_barrier_before_injecting() {
    // The server folds pending inbox messages into the initial turn itself, so an event that
    // arrives during setup must not become the run's opening turn.
    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        let _agent_view = FeatureFlag::AgentView.override_enabled(true);
        let terminal = add_window_with_terminal(&mut app, None);
        let controller = terminal.read(&app, |terminal, _| terminal.ai_controller().clone());
        let id = controller.update(&mut app, |controller, ctx| {
            controller.bind_native_prompt_conversation(None, ctx)
        });
        terminal.update(&mut app, |terminal, ctx| {
            terminal.enter_agent_view(None, Some(id), AgentViewEntryOrigin::Cli, ctx);
        });

        OrchestrationEventService::handle(&app).update(&mut app, |service, ctx| {
            service.enqueue_event_batch(
                id,
                vec![PendingEvent {
                    event_id: "event-1".to_string(),
                    source_agent_id: "child".to_string(),
                    attempt_count: 0,
                    detail: PendingEventDetail::Message {
                        message_id: "message-1".to_string(),
                        addresses: vec!["parent".to_string()],
                        subject: "subject".to_string(),
                        message_body: "body".to_string(),
                    },
                }],
                ctx,
            );
        });

        controller.read(&app, |controller, ctx| {
            assert!(
                QueuedQueryModel::as_ref(ctx).is_dispatch_blocked(id),
                "precondition: the native setup barrier must still be up"
            );
            assert!(
                !controller.has_active_stream_for_conversation(id, ctx),
                "the event must not have been injected while the barrier is up"
            );
        });
        OrchestrationEventService::handle(&app).read(&app, |service, _| {
            assert!(
                service.has_pending_events(id),
                "the event must still be held, waiting for the barrier to lift"
            );
        });

        controller.update(&mut app, |controller, ctx| {
            controller.send_user_query_in_conversation("initial".into(), id, None, ctx);
            assert!(!QueuedQueryModel::as_ref(ctx).is_dispatch_blocked(id));
        });
        BlocklistAIHistoryModel::handle(&app).read(&app, |history, _| {
            assert_eq!(
                user_queries_in_order(history, id),
                vec!["initial".to_owned()],
                "the initial prompt must be the run's first turn"
            );
        });
        OrchestrationEventService::handle(&app).read(&app, |service, _| {
            assert!(
                service.has_pending_events(id),
                "the event stays held behind the active initial-turn stream"
            );
        });
    });
}

/// Binds the controller's native conversation and settles one external-harness turn on it, as
/// an ACP run does, leaving the native setup barrier held (the harness never releases it).
fn settled_external_harness_conversation(
    controller: &mut BlocklistAIController,
    ctx: &mut ModelContext<BlocklistAIController>,
) -> AIConversationId {
    let id = controller.bind_native_prompt_conversation(None, ctx);
    let turn = controller
        .begin_external_harness_turn(id, Some("run-1".into()), ctx)
        .unwrap();
    controller.apply_external_harness_event(
        &turn.stream_id,
        ResponseEvent {
            r#type: Some(response_event::Type::Finished(StreamFinished {
                reason: Some(stream_finished::Reason::Done(stream_finished::Done {})),
                ..Default::default()
            })),
        },
        ctx,
    );
    assert_eq!(
        BlocklistAIHistoryModel::as_ref(ctx)
            .conversation(&id)
            .unwrap()
            .status(),
        &ConversationStatus::Success
    );
    assert!(QueuedQueryModel::as_ref(ctx).is_dispatch_blocked(id));
    id
}

fn enqueue_child_message(app: &mut App, id: AIConversationId) {
    OrchestrationEventService::handle(app).update(app, |service, ctx| {
        service.enqueue_event_batch(
            id,
            vec![PendingEvent {
                event_id: "event-1".to_string(),
                source_agent_id: "child".to_string(),
                attempt_count: 0,
                detail: PendingEventDetail::Message {
                    message_id: "message-1".to_string(),
                    addresses: vec!["parent".to_string()],
                    subject: "subject".to_string(),
                    message_body: "body".to_string(),
                },
            }],
            ctx,
        );
    });
}

fn bind_native_with_queued_follow_up(
    app: &mut App,
    harness: &ControllerHarness,
) -> AIConversationId {
    let id = harness.update_controller(app, |controller, ctx| {
        let id = controller.bind_native_prompt_conversation(None, ctx);
        assert!(matches!(
            prompt::prepare_turn(
                None,
                LLMId::from("test-model"),
                id,
                &controller.active_session,
                ctx
            ),
            prompt::TurnPreparation::Ready
        ));
        id
    });
    let _stream = harness.mock_request(app, id);
    harness.update_controller(app, |controller, ctx| {
        QueuedQueryModel::handle(ctx).update(ctx, |queue, ctx| queue.finish_native_setup(id, ctx));
        controller.execute_warp_agent_prompt_from_shared_session_injection(
            "follow-up".into(),
            None,
            vec![],
            ParticipantId::new(),
            None,
            ctx,
        );
        settle_native_request(controller, id, ctx);
    });
    id
}

fn queue_native_wait(
    id: AIConversationId,
    idle_timeout_seconds: i32,
    actions: &ModelHandle<BlocklistAIActionModel>,
    ctx: &mut AppContext,
) -> AIAgentActionId {
    let action_id = AIAgentActionId::from("wait-action".to_owned());
    let task_id = BlocklistAIHistoryModel::as_ref(ctx)
        .conversation(&id)
        .unwrap()
        .get_root_task_id()
        .clone();
    actions.update(ctx, |actions, ctx| {
        actions.queue_actions(
            vec![AIAgentAction {
                id: action_id.clone(),
                task_id,
                action: AIAgentActionType::WaitForEvents {
                    tool_call_id: "wait-action".into(),
                    idle_timeout_seconds,
                },
                requires_result: true,
            }],
            id,
            ctx,
        );
    });
    action_id
}

#[test]
fn denied_native_queued_prompt_leaves_the_wait_running() {
    App::test((), |mut app| async move {
        let harness = controller_harness(&mut app);
        let id = bind_native_with_queued_follow_up(&mut app, &harness);
        let binding = test_binding(
            test_source_id("native-queue"),
            HookBoundary::PromptSubmit,
            0,
            None,
        );
        harness
            .hooks
            .runner
            .script(binding.id.clone(), ScriptedRunner::deny_with("blocked"));
        app.update(|ctx| harness.hooks.install_bindings(vec![binding], ctx));
        let hold = harness.hooks.runner.hold();
        let (actions, wait_id) = harness.update_controller(&mut app, |controller, ctx| {
            let wait_id = queue_native_wait(id, 600, &controller.action_model, ctx);
            (controller.action_model.clone(), wait_id)
        });
        settle(&mut app, |_| harness.hooks.runner.invocation_count() == 1).await;
        let wait_is_running = |app: &App| {
            actions.read(app, |actions, _| {
                actions.has_unfinished_actions_for_conversation(id)
                    && actions.get_action_result(&wait_id).is_none()
            })
        };
        assert!(wait_is_running(&app));
        hold.release();
        settle(&mut app, |app| !app.read(|ctx| prompt::is_pending(id, ctx))).await;
        assert!(wait_is_running(&app));
        assert_eq!(
            conversation_status(&app, id),
            Some(ConversationStatus::WaitingForEvents)
        );
        assert_eq!(exchange_count(&app, id), 1);
        assert!(!app.read(|ctx| OrchestrationEventService::as_ref(ctx).has_pending_events(id)));
    });
}

#[test]
fn native_watchdog_expiry_waits_for_the_queued_prompt_verdict() {
    for halt_prompt in [false, true] {
        App::test((), move |mut app| async move {
            let harness = controller_harness(&mut app);
            let tool_result = test_binding(
                test_source_id("native-queue"),
                HookBoundary::ToolResult,
                0,
                None,
            );
            app.update(|ctx| {
                harness
                    .hooks
                    .install_bindings(vec![tool_result.clone()], ctx)
            });
            let id = bind_native_with_queued_follow_up(&mut app, &harness);
            let original_turn = app.read(|ctx| HookRuntime::as_ref(ctx).turn_id_for(id).unwrap());
            let prompt_submit = test_binding(
                test_source_id("native-queue"),
                HookBoundary::PromptSubmit,
                1,
                None,
            );
            if halt_prompt {
                harness.hooks.runner.script(
                    prompt_submit.id.clone(),
                    ScriptedRunner::deny_with("blocked"),
                );
            }
            app.update(|ctx| {
                harness
                    .hooks
                    .install_bindings(vec![tool_result, prompt_submit], ctx)
            });
            let hold = harness.hooks.runner.hold();
            let (finished_tx, finished_rx) = oneshot::channel();
            let mut finished_tx = Some(finished_tx);
            let (actions, wait_id) = harness.update_controller(&mut app, |controller, ctx| {
                let actions = controller.action_model.clone();
                ctx.subscribe_to_model(&actions, move |_, _, event, _| {
                    if matches!(event, BlocklistAIActionEvent::FinishedAction { conversation_id, .. }
                        if *conversation_id == id)
                        && let Some(tx) = finished_tx.take()
                    {
                        let _ = tx.send(());
                    }
                });
                let wait_id = queue_native_wait(id, 35, &actions, ctx);
                (actions, wait_id)
            });

            let result = select(finished_rx, Box::pin(Timer::after(Duration::from_secs(12)))).await;
            assert!(
                matches!(result, Either::Left((Ok(()), _))),
                "watchdog never expired"
            );
            assert!(actions.read(&app, |actions, _| matches!(
                actions.get_action_result(&wait_id).unwrap().result,
                AIAgentActionResultType::WaitForEvents(WaitForEventsResult::Completed)
            )));
            assert!(app.read(|ctx| prompt::is_pending(id, ctx)));
            assert_eq!(exchange_count(&app, id), 1);

            hold.release();
            settle(&mut app, |app| exchange_count(app, id) >= 2).await;
            BlocklistAIHistoryModel::handle(&app).read(&app, |history, _| {
                let conversation = history.conversation(&id).unwrap();
                assert_eq!(conversation.exchange_count(), 2);
                let exchange = conversation.root_task_exchanges().last().unwrap();
                assert!(matches!(exchange.input.first(),
                    Some(AIAgentInput::ActionResult { result, .. })
                        if matches!(result.result, AIAgentActionResultType::WaitForEvents(WaitForEventsResult::Completed))));
                let expected_queries: &[_] = if halt_prompt {
                    &[]
                } else {
                    &["follow-up"]
                };
                assert_eq!(user_queries_in_order(history, id), expected_queries);
            });
            settle(&mut app, |_| harness.hooks.runner.invocation_count() >= 2).await;
            let envelopes = harness.hooks.adapter.encoded_envelopes();
            let completed = envelopes
                .iter()
                .find(|envelope| envelope.boundary() == HookBoundary::ToolResult)
                .unwrap();
            let submitted = envelopes
                .iter()
                .find(|envelope| envelope.boundary() == HookBoundary::PromptSubmit)
                .unwrap();
            assert_eq!(completed.turn_id, Some(original_turn));
            assert_ne!(submitted.turn_id, Some(original_turn));
            assert_eq!(
                app.read(|ctx| HookRuntime::as_ref(ctx).turn_id_for(id)),
                if halt_prompt {
                    Some(original_turn)
                } else {
                    submitted.turn_id
                }
            );
        });
    }
}

#[test]
fn native_events_wait_for_a_queued_prompt_hook() {
    for halt_prompt in [false, true] {
        App::test((), move |mut app| async move {
            let harness = controller_harness(&mut app);
            let id = harness.update_controller(&mut app, |controller, ctx| {
                let id = controller.bind_native_prompt_conversation(None, ctx);
                assert!(controller.send_user_query_in_conversation(
                    "initial".into(),
                    id,
                    None,
                    ctx
                ));
                controller.execute_warp_agent_prompt_from_shared_session_injection(
                    "follow-up".into(),
                    None,
                    vec![],
                    ParticipantId::new(),
                    None,
                    ctx,
                );
                settle_native_request(controller, id, ctx);
                id
            });
            let binding = test_binding(
                test_source_id("native-queue"),
                HookBoundary::PromptSubmit,
                0,
                None,
            );
            if halt_prompt {
                harness
                    .hooks
                    .runner
                    .script(binding.id.clone(), ScriptedRunner::deny_with("blocked"));
            }
            app.update(|ctx| harness.hooks.install_bindings(vec![binding], ctx));
            let hold = harness.hooks.runner.hold();
            harness.update_controller(&mut app, |controller, ctx| {
                controller.maybe_dispatch_native_idle_prompt(id, ctx);
            });
            settle(&mut app, |_| harness.hooks.runner.invocation_count() == 1).await;

            enqueue_child_message(&mut app, id);
            OrchestrationEventService::handle(&app).read(&app, |service, _| {
                assert!(
                    service.has_pending_events(id),
                    "event must wait for the prompt hook"
                );
            });
            assert_no_native_request_was_sent(&app, id, 1);

            hold.release();
            let controller = harness.controller(&app);
            settle(&mut app, |app| {
                controller.read(app, |controller, ctx| {
                    controller.has_active_stream_for_conversation(id, ctx)
                })
            })
            .await;
            BlocklistAIHistoryModel::handle(&app).read(&app, |history, _| {
                let conversation = history.conversation(&id).unwrap();
                assert_eq!(conversation.exchange_count(), 2);
                let exchange = conversation.root_task_exchanges().last().unwrap();
                if halt_prompt {
                    assert!(matches!(exchange.input.as_slice(),
                        [AIAgentInput::MessagesReceivedFromAgents { messages }]
                            if messages.len() == 1 && messages[0].message_id == "message-1"));
                    assert_eq!(user_queries_in_order(history, id), ["initial"]);
                } else {
                    assert_eq!(user_queries_in_order(history, id), ["initial", "follow-up"]);
                }
            });
        });
    }
}

fn assert_no_native_request_was_sent(app: &App, id: AIConversationId, settled_exchanges: usize) {
    BlocklistAIHistoryModel::handle(app).read(app, |history, _| {
        let conversation = history.conversation(&id).unwrap();
        assert_eq!(
            conversation.exchange_count(),
            settled_exchanges,
            "no exchange may be opened for an injected event"
        );
        assert_eq!(conversation.status(), &ConversationStatus::Success);
    });
}

/// Regression for staging run `01a14135-7aca-754d-8abd-6544bd9f336c`: a Pi parent driven over
/// ACP buffered a child's message, and injecting it as a native MAA request failed the run with
/// "Tried to add messages to non-existent task (id=)" because the harness's client-side mapper,
/// not the server, owns the conversation's task tree. The driver gate must hold such events even
/// once the native setup barrier lifts.
#[test]
fn external_harness_conversation_does_not_inject_held_events_when_the_barrier_lifts() {
    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        let _agent_view = FeatureFlag::AgentView.override_enabled(true);
        let terminal = add_window_with_terminal(&mut app, None);
        let controller = terminal.read(&app, |terminal, _| terminal.ai_controller().clone());
        let id = controller.update(&mut app, settled_external_harness_conversation);
        terminal.update(&mut app, |terminal, ctx| {
            terminal.enter_agent_view(None, Some(id), AgentViewEntryOrigin::Cli, ctx);
        });
        let settled_exchanges = BlocklistAIHistoryModel::handle(&app).read(&app, |history, _| {
            history.conversation(&id).unwrap().exchange_count()
        });

        enqueue_child_message(&mut app, id);
        controller.read(&app, |controller, ctx| {
            assert!(!controller.has_active_stream_for_conversation(id, ctx));
        });

        // `DispatchStateChanged` re-checks held events exactly as the barrier lifting on an Oz
        // run would; only the conversation driver stands between them and a native request.
        QueuedQueryModel::handle(&app).update(&mut app, |queue, ctx| {
            queue.finish_native_setup(id, ctx);
        });
        controller.update(&mut app, |controller, ctx| {
            assert!(!controller.has_active_stream_for_conversation(id, ctx));
            controller.handle_pending_events_ready(id, ctx);
            assert!(!controller.has_active_stream_for_conversation(id, ctx));
        });
        assert_no_native_request_was_sent(&app, id, settled_exchanges);
        OrchestrationEventService::handle(&app).read(&app, |service, _| {
            assert!(
                service.has_pending_events(id),
                "the event is held rather than injected"
            );
        });
    });
}

/// Harness exit unbinds the native conversation, which releases the setup barrier that held
/// every orchestration event for the run's lifetime; nothing may be injected in that teardown.
#[test]
fn unbinding_an_external_harness_conversation_drops_held_events_instead_of_injecting_them() {
    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        let _agent_view = FeatureFlag::AgentView.override_enabled(true);
        let terminal = add_window_with_terminal(&mut app, None);
        let controller = terminal.read(&app, |terminal, _| terminal.ai_controller().clone());
        let id = controller.update(&mut app, settled_external_harness_conversation);
        terminal.update(&mut app, |terminal, ctx| {
            terminal.enter_agent_view(None, Some(id), AgentViewEntryOrigin::Cli, ctx);
        });
        let settled_exchanges = BlocklistAIHistoryModel::handle(&app).read(&app, |history, _| {
            history.conversation(&id).unwrap().exchange_count()
        });
        enqueue_child_message(&mut app, id);

        controller.update(&mut app, |controller, ctx| {
            controller.unbind_native_prompt_conversation(ctx);
            assert!(!QueuedQueryModel::as_ref(ctx).is_dispatch_blocked(id));
            assert!(!controller.has_active_stream_for_conversation(id, ctx));
        });
        assert_no_native_request_was_sent(&app, id, settled_exchanges);
        OrchestrationEventService::handle(&app).read(&app, |service, _| {
            assert!(
                !service.has_pending_events(id),
                "events the harness can never receive are dropped at unbind"
            );
        });
    });
}

#[test]
fn live_injection_while_a_turn_is_active_is_queued_instead_of_interrupting_it() {
    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        let _agent_view = FeatureFlag::AgentView.override_enabled(true);
        let terminal = add_window_with_terminal(&mut app, None);
        let controller = terminal.read(&app, |terminal, _| terminal.ai_controller().clone());
        let id = controller.update(&mut app, |controller, ctx| {
            controller.bind_native_prompt_conversation(None, ctx)
        });
        terminal.update(&mut app, |terminal, ctx| {
            terminal.enter_agent_view(None, Some(id), AgentViewEntryOrigin::Cli, ctx);
        });
        let initial_streams = controller.update(&mut app, |controller, ctx| {
            controller.send_user_query_in_conversation("prompt1".into(), id, None, ctx);
            controller.dispatch_queued_warp_agent_prompt(id, None, ctx);
            assert!(!QueuedQueryModel::as_ref(ctx).has_queue(id));
            controller
                .in_flight_response_streams
                .stream_ids_for_conversation(id, ctx)
        });
        assert_eq!(initial_streams.len(), 1);

        // A stream is already active for the conversation, so this must be queued rather than
        // dispatched immediately -- dispatching now would interrupt prompt1's turn before it
        // produced any output, silently dropping it.
        controller.update(&mut app, |controller, ctx| {
            controller.execute_warp_agent_prompt_from_shared_session_injection(
                "prompt2".into(),
                None,
                vec![],
                ParticipantId::new(),
                None,
                ctx,
            );
        });
        controller.read(&app, |controller, ctx| {
            assert_eq!(
                QueuedQueryModel::as_ref(ctx)
                    .queue(id)
                    .iter()
                    .map(QueuedQuery::text)
                    .collect::<Vec<_>>(),
                vec!["prompt2"],
                "prompt2 should be queued, not dispatched, while prompt1's turn is active"
            );
            let after_streams = controller
                .in_flight_response_streams
                .stream_ids_for_conversation(id, ctx);
            assert_eq!(
                after_streams, initial_streams,
                "prompt1's stream should be untouched"
            );
        });
        BlocklistAIHistoryModel::handle(&app).read(&app, |history, _| {
            assert_eq!(
                user_queries_in_order(history, id),
                vec!["prompt1".to_owned()],
                "prompt2 should not have been sent yet"
            );
        });
    });
}

#[test]
fn dispatch_queued_warp_agent_prompt_with_an_explicit_id_targets_that_row_not_the_head() {
    // Regression test: "Send now" on a specific queued row must dispatch that exact row, even
    // when it isn't the head, rather than silently substituting whatever's at the head.
    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        let _agent_view = FeatureFlag::AgentView.override_enabled(true);
        let terminal = add_window_with_terminal(&mut app, None);
        let controller = terminal.read(&app, |terminal, _| terminal.ai_controller().clone());
        let participant = ParticipantId::new();
        let (id, second_row_id) = controller.update(&mut app, |controller, ctx| {
            let id = controller.bind_native_prompt_conversation(None, ctx);
            controller.execute_warp_agent_prompt_from_shared_session_injection(
                "prompt2".into(),
                None,
                vec![],
                participant.clone(),
                None,
                ctx,
            );
            controller.execute_warp_agent_prompt_from_shared_session_injection(
                "prompt3".into(),
                None,
                vec![],
                participant.clone(),
                None,
                ctx,
            );
            let second_row_id = QueuedQueryModel::as_ref(ctx).queue(id)[1].id();
            (id, second_row_id)
        });
        terminal.update(&mut app, |terminal, ctx| {
            terminal.enter_agent_view(None, Some(id), AgentViewEntryOrigin::Cli, ctx);
        });

        controller.update(&mut app, |controller, ctx| {
            controller.send_user_query_in_conversation("prompt1".into(), id, None, ctx);
            let streams = controller
                .in_flight_response_streams
                .stream_ids_for_conversation(id, ctx);
            controller.dispatch_queued_warp_agent_prompt(id, Some(second_row_id), ctx);
            assert_ne!(
                controller
                    .in_flight_response_streams
                    .stream_ids_for_conversation(id, ctx),
                streams
            );
        });

        QueuedQueryModel::handle(&app).read(&app, |queue, _| {
            assert_eq!(
                queue
                    .queue(id)
                    .iter()
                    .map(QueuedQuery::text)
                    .collect::<Vec<_>>(),
                vec!["prompt2"],
                "the targeted row (prompt3) should be dispatched and removed; prompt2 -- the \
                 head -- should be untouched"
            );
        });
        BlocklistAIHistoryModel::handle(&app).read(&app, |history, _| {
            assert_eq!(
                user_queries_in_order(history, id),
                vec!["prompt1", "prompt3"],
                "the explicitly targeted row should have been sent"
            );
        });
    });
}

#[test]
fn dispatch_queued_warp_agent_prompt_respects_fifo_order_across_mixed_row_kinds() {
    // Regression test: the automatic (head-only) dispatch path must not special-case shared-
    // session rows -- a local prompt sitting ahead of a shared-session row in the queue must
    // still be the one dispatched, not silently skipped.
    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        let _agent_view = FeatureFlag::AgentView.override_enabled(true);
        let terminal = add_window_with_terminal(&mut app, None);
        let controller = terminal.read(&app, |terminal, _| terminal.ai_controller().clone());
        let id = controller.update(&mut app, |controller, ctx| {
            let id = controller.bind_native_prompt_conversation(None, ctx);
            QueuedQueryModel::handle(ctx).update(ctx, |queue, ctx| {
                queue.append(
                    id,
                    QueuedQuery::new("local prompt".into(), QueuedQueryOrigin::QueueSlashCommand),
                    ctx,
                );
            });
            controller.execute_warp_agent_prompt_from_shared_session_injection(
                "shared prompt".into(),
                None,
                vec![],
                ParticipantId::new(),
                None,
                ctx,
            );
            id
        });
        terminal.update(&mut app, |terminal, ctx| {
            terminal.enter_agent_view(None, Some(id), AgentViewEntryOrigin::Cli, ctx);
        });

        controller.update(&mut app, |controller, ctx| {
            controller.send_user_query_in_conversation("initial".into(), id, None, ctx);
            settle_native_request(controller, id, ctx);
            controller.dispatch_queued_warp_agent_prompt(id, None, ctx);
        });

        QueuedQueryModel::handle(&app).read(&app, |queue, _| {
            assert_eq!(
                queue
                    .queue(id)
                    .iter()
                    .map(QueuedQuery::text)
                    .collect::<Vec<_>>(),
                vec!["shared prompt"],
                "the local prompt at the head should have been dispatched, in FIFO order; the \
                 shared-session row behind it should still be waiting"
            );
        });
        BlocklistAIHistoryModel::handle(&app).read(&app, |history, _| {
            assert_eq!(
                user_queries_in_order(history, id),
                vec!["initial".to_owned(), "local prompt".to_owned()],
            );
        });
    });
}

#[test]
fn route_native_startup_injection_rejects_a_prompt_targeting_a_different_conversation() {
    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        let terminal = add_window_with_terminal(&mut app, None);
        let other_token_str = "550e8400-e29b-41d4-a716-446655440b00";
        let other_id = terminal.update(&mut app, |terminal, ctx| {
            BlocklistAIHistoryModel::handle(ctx).update(ctx, |history, ctx| {
                let other_id =
                    history.start_new_conversation(terminal.id(), false, false, false, ctx);
                history.set_server_conversation_token_for_conversation(
                    other_id,
                    other_token_str.to_owned(),
                );
                other_id
            })
        });
        let other_token =
            ServerConversationToken::from_uuid(Uuid::parse_str(other_token_str).unwrap());

        terminal.update(&mut app, |terminal, ctx| {
            terminal.ai_controller().update(ctx, |controller, ctx| {
                let id = controller.bind_native_prompt_conversation(None, ctx);
                controller.execute_warp_agent_prompt_from_shared_session_injection(
                    "wrong target".into(),
                    Some(other_token),
                    vec![],
                    ParticipantId::new(),
                    None,
                    ctx,
                );
                assert!(!QueuedQueryModel::as_ref(ctx).has_queue(id));
            });
        });
        BlocklistAIHistoryModel::handle(&app).read(&app, |history, _| {
            assert_eq!(
                history.conversation(&other_id).unwrap().exchange_count(),
                0,
                "the wrongly-targeted conversation must not have received the prompt"
            );
        });
    });
}

#[test]
fn unmapped_token_never_bootstraps_a_new_conversation_when_not_bound() {
    // Regression test: an explicit server token that doesn't resolve to any locally known
    // conversation must never be treated the same as an explicit no-token request. Only the
    // latter is allowed to bootstrap a new conversation; the former names a conversation this
    // client just doesn't know about yet (or at all), so it must be dropped instead of silently
    // duplicated into a brand new conversation.
    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        let terminal = add_window_with_terminal(&mut app, None);
        let unmapped_token_str = "550e8400-e29b-41d4-a716-446655440c00";
        let unmapped_token =
            ServerConversationToken::from_uuid(Uuid::parse_str(unmapped_token_str).unwrap());

        let conversation_count_before = terminal.read(&app, |terminal, ctx| {
            BlocklistAIHistoryModel::as_ref(ctx)
                .all_live_conversations_for_terminal_surface(terminal.id())
                .count()
        });

        terminal.update(&mut app, |terminal, ctx| {
            terminal.ai_controller().update(ctx, |controller, ctx| {
                assert_eq!(controller.native_prompt_conversation_id(), None);
                controller.execute_warp_agent_prompt_from_shared_session_injection(
                    "prompt".into(),
                    Some(unmapped_token),
                    vec![],
                    ParticipantId::new(),
                    None,
                    ctx,
                );
            });
        });

        terminal.read(&app, |terminal, ctx| {
            let conversation_count_after = BlocklistAIHistoryModel::as_ref(ctx)
                .all_live_conversations_for_terminal_surface(terminal.id())
                .count();
            assert_eq!(
                conversation_count_after, conversation_count_before,
                "an unmapped token must never bootstrap a new conversation"
            );
        });
    });
}

#[test]
fn drained_injection_stages_attachments_and_attributes_the_exchange_to_its_participant() {
    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        let _agent_view = FeatureFlag::AgentView.override_enabled(true);
        let terminal = add_window_with_terminal(&mut app, None);
        let controller = terminal.read(&app, |terminal, _| terminal.ai_controller().clone());
        let participant = ParticipantId::new();
        let id = controller.update(&mut app, |controller, ctx| {
            let id = controller.bind_native_prompt_conversation(None, ctx);
            controller.execute_warp_agent_prompt_from_shared_session_injection(
                "prompt2".into(),
                None,
                vec![AgentAttachment::PlainText {
                    content: "remote context".into(),
                }],
                participant.clone(),
                None,
                ctx,
            );
            id
        });
        terminal.update(&mut app, |terminal, ctx| {
            terminal.enter_agent_view(None, Some(id), AgentViewEntryOrigin::Cli, ctx);
        });
        controller.update(&mut app, |controller, ctx| {
            controller.send_user_query_in_conversation("prompt1".into(), id, None, ctx);
            settle_native_request(controller, id, ctx);
            controller.dispatch_queued_warp_agent_prompt(id, None, ctx);
        });

        BlocklistAIHistoryModel::handle(&app).read(&app, |history, _| {
            let conversation = history.conversation(&id).unwrap();
            let exchange = conversation
                .root_task_exchanges()
                .find(|exchange| {
                    exchange.input.iter().any(|input| {
                        matches!(input, AIAgentInput::UserQuery { query, .. } if query == "prompt2")
                    })
                })
                .expect("prompt2's exchange should exist");
            assert_eq!(exchange.response_initiator, Some(participant));
            let context = exchange
                .input
                .iter()
                .find_map(|input| match input {
                    AIAgentInput::UserQuery { context, .. } => Some(context),
                    _ => None,
                })
                .unwrap();
            let selected: Vec<_> = context
                .iter()
                .filter_map(|context| match context {
                    AIAgentContext::SelectedText(text) => Some(text.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(selected, vec!["remote context"]);
        });
    });
}

#[test]
fn startup_injections_reuse_the_restored_conversation() {
    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        let terminal = add_window_with_terminal(&mut app, None);
        terminal.update(&mut app, |terminal, ctx| {
            let restored = BlocklistAIHistoryModel::handle(ctx).update(ctx, |history, ctx| {
                history.start_new_conversation(terminal.id(), false, false, false, ctx)
            });
            terminal.ai_controller().update(ctx, |controller, ctx| {
                assert_eq!(
                    controller.bind_native_prompt_conversation(Some(restored), ctx),
                    restored
                );
                assert_eq!(
                    controller.bind_native_prompt_conversation(None, ctx),
                    restored
                );
                controller.execute_warp_agent_prompt_from_shared_session_injection(
                    "followup".into(),
                    None,
                    vec![],
                    ParticipantId::new(),
                    None,
                    ctx,
                );
                let row = &QueuedQueryModel::as_ref(ctx).queue(restored)[0];
                assert_eq!(row.text(), "followup");
                assert_eq!(row.origin(), QueuedQueryOrigin::SharedSessionInjection);
                assert_eq!(
                    BlocklistAIHistoryModel::as_ref(ctx)
                        .conversation(&restored)
                        .unwrap()
                        .exchange_count(),
                    0
                );
            });
        });
    });
}

#[test]
fn native_initial_prompt_uses_its_bound_conversation_without_agent_view() {
    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        let _agent_view = FeatureFlag::AgentView.override_enabled(false);
        let terminal = add_window_with_terminal(&mut app, None);
        terminal.update(&mut app, |terminal, ctx| {
            terminal.ai_controller().update(ctx, |controller, ctx| {
                let id = controller.bind_native_prompt_conversation(None, ctx);
                controller.execute_warp_agent_prompt_from_shared_session_injection(
                    "followup".into(),
                    None,
                    vec![],
                    ParticipantId::new(),
                    None,
                    ctx,
                );
                controller.send_ai_input_with_context(
                    |context| AIAgentInput::StartFromAmbientRunPrompt {
                        ambient_run_id: "550e8400-e29b-41d4-a716-446655440a00".into(),
                        context,
                        runtime_skill: None,
                        attachments_dir: None,
                        resolved_prompt: None,
                    },
                    ctx,
                );
                let streams = controller
                    .in_flight_response_streams
                    .stream_ids_for_conversation(id, ctx);
                assert_eq!(streams.len(), 1);
                controller.dispatch_queued_warp_agent_prompt(id, None, ctx);
                assert_eq!(
                    controller
                        .in_flight_response_streams
                        .stream_ids_for_conversation(id, ctx),
                    streams
                );
                assert_eq!(
                    BlocklistAIHistoryModel::as_ref(ctx)
                        .conversation(&id)
                        .unwrap()
                        .exchange_count(),
                    1
                );
                assert!(!QueuedQueryModel::as_ref(ctx).is_dispatch_blocked(id));
                assert_eq!(QueuedQueryModel::as_ref(ctx).queue(id).len(), 1);
            });
        });
    });
}

#[test]
fn unbind_native_prompt_conversation_releases_the_setup_barrier() {
    // Regression test: unbinding while setup never finished must not leave the conversation
    // permanently dispatch-blocked, since nothing else would ever release that barrier.
    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        let terminal = add_window_with_terminal(&mut app, None);
        terminal.update(&mut app, |terminal, ctx| {
            terminal.ai_controller().update(ctx, |controller, ctx| {
                let id = controller.bind_native_prompt_conversation(None, ctx);
                assert!(QueuedQueryModel::as_ref(ctx).is_dispatch_blocked(id));

                controller.unbind_native_prompt_conversation(ctx);

                assert!(!QueuedQueryModel::as_ref(ctx).is_dispatch_blocked(id));
                assert!(!QueuedQueryModel::as_ref(ctx).has_pending_native_injections(id));
            });
        });
    });
}

#[test]
fn unbind_native_prompt_conversation_drops_any_prompts_still_queued() {
    // Covers both a shared-session-injected row and a plain local row (e.g. from `/queue`
    // against this same conversation while it's native-bound) -- unbinding must clear the
    // whole queue, not just the shared-session-injected rows within it.
    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        let terminal = add_window_with_terminal(&mut app, None);
        terminal.update(&mut app, |terminal, ctx| {
            terminal.ai_controller().update(ctx, |controller, ctx| {
                let id = controller.bind_native_prompt_conversation(None, ctx);
                controller.execute_warp_agent_prompt_from_shared_session_injection(
                    "pending".into(),
                    None,
                    vec![],
                    ParticipantId::new(),
                    None,
                    ctx,
                );
                QueuedQueryModel::handle(ctx).update(ctx, |queue, ctx| {
                    queue.append(
                        id,
                        QueuedQuery::new(
                            "local pending".into(),
                            QueuedQueryOrigin::QueueSlashCommand,
                        ),
                        ctx,
                    );
                });
                assert_eq!(QueuedQueryModel::as_ref(ctx).queue(id).len(), 2);

                controller.unbind_native_prompt_conversation(ctx);

                assert_eq!(controller.native_prompt_conversation_id(), None);
                assert!(!QueuedQueryModel::as_ref(ctx).has_queue(id));
                assert_eq!(
                    BlocklistAIHistoryModel::as_ref(ctx)
                        .conversation(&id)
                        .unwrap()
                        .exchange_count(),
                    0
                );
            });
        });
    });
}

#[test]
fn in_progress_child_lifecycle_event_does_not_wake_waiting_conversation() {
    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        let _agent_view = FeatureFlag::AgentView.override_enabled(true);
        let terminal = add_window_with_terminal(&mut app, None);
        let controller = terminal.read(&app, |terminal, _| terminal.ai_controller().clone());
        let id = controller.update(&mut app, |controller, ctx| {
            let id = BlocklistAIHistoryModel::handle(ctx).update(ctx, |history, ctx| {
                history.start_new_conversation(terminal.id(), false, false, false, ctx)
            });
            controller.send_user_query_in_conversation("initial".into(), id, None, ctx);
            for stream in controller
                .in_flight_response_streams
                .stream_ids_for_conversation(id, ctx)
            {
                controller
                    .in_flight_response_streams
                    .cleanup_stream(&stream);
            }
            BlocklistAIHistoryModel::handle(ctx).update(ctx, |history, _| {
                history
                    .conversation_mut(&id)
                    .unwrap()
                    .set_status_for_test(ConversationStatus::WaitingForEvents);
            });
            id
        });
        let settled_exchanges = BlocklistAIHistoryModel::handle(&app).read(&app, |history, _| {
            history.conversation(&id).unwrap().exchange_count()
        });

        let in_progress_event = PendingEvent {
            event_id: "evt-child-in-progress".into(),
            source_agent_id: "child-run".into(),
            attempt_count: 0,
            detail: PendingEventDetail::Lifecycle {
                event: multi_agent_api::AgentEvent {
                    event_id: "evt-child-in-progress".into(),
                    event: Some(multi_agent_api::agent_event::Event::LifecycleEvent(
                        multi_agent_api::agent_event::LifecycleEvent {
                            sender_agent_id: "child-run".into(),
                            detail: Some(
                                multi_agent_api::agent_event::lifecycle_event::Detail::InProgress(
                                    (),
                                ),
                            ),
                        },
                    )),
                    ..Default::default()
                },
            },
        };

        OrchestrationEventService::handle(&app).update(&mut app, |service, ctx| {
            service.enqueue_event_batch(id, vec![in_progress_event], ctx);
        });
        controller.update(&mut app, |controller, ctx| {
            controller.handle_pending_events_ready(id, ctx);
            controller.inject_pending_events_for_request(id, ctx);
            assert!(!controller.has_active_stream_for_conversation(id, ctx));
        });

        BlocklistAIHistoryModel::handle(&app).read(&app, |history, _| {
            let conversation = history.conversation(&id).unwrap();
            assert_eq!(conversation.exchange_count(), settled_exchanges);
            assert_eq!(conversation.status(), &ConversationStatus::WaitingForEvents);
        });
        OrchestrationEventService::handle(&app).read(&app, |service, _| {
            assert!(service.has_pending_events(id));
            assert!(!service.has_wakeable_pending_events(id));
        });
    });
}
