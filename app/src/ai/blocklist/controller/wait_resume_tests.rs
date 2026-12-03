use std::io;
use std::time::Duration;

use async_channel::{Receiver, Sender};
use mockito::{Matcher, Mock};
use serde_json::json;
use warp_core::channel::ChannelState;
use warpui::r#async::FutureExt as _;
use warpui::{App, EntityId, ModelHandle, SingletonEntity};

use super::{BlocklistAIController, RecoveryBudget, RequestInput, ResponseStreamId};
use crate::ai::agent::conversation::{AIConversation, AIConversationId, ConversationStatus};
use crate::ai::agent::task::TaskId;
use crate::ai::agent::{
    AIAgentActionId, AIAgentActionResult, AIAgentActionResultType, AIAgentInput,
    CancellationReason, WaitForEventsResult,
};
use crate::ai::ambient_agents::AmbientAgentTaskId;
use crate::ai::blocklist::local_agent_task_sync_model::LocalAgentTaskSyncModel;
use crate::ai::blocklist::{BlocklistAIHistoryEvent, BlocklistAIHistoryModel};
use crate::server::server_api::ServerApiProvider;
use crate::test_util::terminal::{add_window_with_terminal, initialize_app_for_terminal_view};

const PROGRESS_OK: &[u8] = br#"{"data":{"updateAgentTask":{"__typename":"UpdateAgentTaskOutput","responseContext":{"serverVersion":null}}}}"#;
const PROGRESS_ERROR: &[u8] = br#"{"errors":[{"message":"execution is no longer active"}]}"#;

struct WaitingRun {
    controller: ModelHandle<BlocklistAIController>,
    conversation_id: AIConversationId,
    terminal_id: EntityId,
    task_id: AmbientAgentTaskId,
}

impl WaitingRun {
    async fn new(app: &mut App) -> Self {
        initialize_app_for_terminal_view(app);
        let terminal = add_window_with_terminal(app, None);
        let controller = terminal.read(app, |view, _| view.ai_controller().clone());
        ServerApiProvider::handle(app).read(app, |provider, _| {
            provider
                .get()
                .set_ambient_workload_token_for_test("test-workload-token".to_string(), None);
        });
        let task_id = "550e8400-e29b-41d4-a716-446655440000".parse().unwrap();
        let mut conversation = AIConversation::new(false, false);
        conversation.set_run_id(format!("{task_id}"));
        let run = Self {
            conversation_id: conversation.id(),
            terminal_id: controller.read(app, |controller, _| controller.terminal_surface_id),
            controller,
            task_id,
        };
        BlocklistAIHistoryModel::handle(app).update(app, |history, ctx| {
            history.restore_conversations(run.terminal_id, vec![conversation], ctx);
        });
        let initial_progress = progress_mock().with_body(PROGRESS_OK).expect(1).create();
        LocalAgentTaskSyncModel::handle(app).update(app, |model, ctx| {
            model.on_prompt_submitted(task_id, ctx);
        });
        run.drain_updates(app).await;
        initial_progress.assert();
        initial_progress.remove();
        run.set_status(ConversationStatus::WaitingForEvents, app);
        run.drain_updates(app).await;
        run
    }

    fn set_status(&self, status: ConversationStatus, app: &mut App) {
        BlocklistAIHistoryModel::handle(app).update(app, |history, ctx| {
            history.update_conversation_status(self.terminal_id, self.conversation_id, status, ctx);
        });
    }

    async fn drain_updates(&self, app: &mut App) {
        LocalAgentTaskSyncModel::handle(app)
            .update(app, |model, _| model.wait_for_idle(self.task_id))
            .with_timeout(Duration::from_secs(5))
            .await
            .expect("task updates must finish");
    }

    fn resume(&self, input: AIAgentInput, app: &mut App) -> ResponseStreamId {
        self.controller.update(app, |controller, ctx| {
            let task_id = BlocklistAIHistoryModel::as_ref(ctx)
                .conversation(&self.conversation_id)
                .unwrap()
                .get_root_task_id()
                .clone();
            let request = RequestInput::for_task(
                vec![input],
                task_id,
                &controller.active_session,
                None,
                self.conversation_id,
                self.terminal_id,
                &controller.team_context(ctx),
                ctx,
            );
            controller
                .send_request_input(request, None, RecoveryBudget::fresh(), false, ctx)
                .unwrap()
                .1
        })
    }

    fn cancel(&self, stream_id: &ResponseStreamId, reason: CancellationReason, app: &mut App) {
        self.controller.update(app, |controller, ctx| {
            controller.try_cancel_pending_response_stream(stream_id, reason, ctx);
        });
    }
}

fn progress_mock() -> Mock {
    ChannelState::mock_server()
        .mock("POST", "/graphql/v2")
        .match_query(Matcher::UrlEncoded("op".into(), "UpdateAgentTask".into()))
        .match_body(Matcher::PartialJson(json!({
            "variables": {"input": {
                "taskId": "550e8400-e29b-41d4-a716-446655440000",
                "taskState": "IN_PROGRESS"
            }}
        })))
}

fn hold_progress(events: Sender<&'static str>) -> (Mock, Sender<&'static [u8]>) {
    let (tx, rx) = async_channel::bounded(1);
    let mock = progress_mock()
        .with_chunked_body(move |writer| {
            events.try_send("progress").unwrap();
            let body = rx.recv_blocking().map_err(io::Error::other)?;
            writer.write_all(body)
        })
        .expect(1)
        .create();
    (mock, tx)
}

fn maa_mock(events: Sender<&'static str>, count: usize) -> Mock {
    ChannelState::mock_server()
        .mock("POST", "/ai/multi-agent")
        .with_header("content-type", "text/event-stream")
        .with_body_from_request(move |_| {
            events.try_send("request").unwrap();
            b"data: OgA=\n\n".to_vec()
        })
        .expect(count)
        .create()
}

async fn next_event(events: &Receiver<&'static str>) -> &'static str {
    events
        .recv()
        .with_timeout(Duration::from_secs(5))
        .await
        .expect("the next lifecycle operation must run")
        .unwrap()
}

#[test]
fn native_wait_resume_acknowledges_progress_before_each_request() {
    App::test((), |mut app| async move {
        let run = WaitingRun::new(&mut app).await;
        let (events, observed) = async_channel::unbounded();
        let maa = maa_mock(events.clone(), 2);
        let (progress, acknowledge) = hold_progress(events.clone());

        let first = run.resume(AIAgentInput::AgentWake, &mut app);
        assert_eq!(next_event(&observed).await, "progress");
        assert!(
            observed
                .recv()
                .with_timeout(Duration::from_millis(100))
                .await
                .is_err()
        );
        acknowledge.send(PROGRESS_OK).await.unwrap();
        assert_eq!(next_event(&observed).await, "request");
        run.drain_updates(&mut app).await;
        progress.assert();
        progress.remove();

        run.cancel(
            &first,
            CancellationReason::FollowUpSubmitted {
                is_for_same_conversation: true,
            },
            &mut app,
        );
        run.set_status(ConversationStatus::WaitingForEvents, &mut app);
        run.drain_updates(&mut app).await;
        let (progress, acknowledge) = hold_progress(events);
        let _second = run.resume(
            AIAgentInput::ActionResult {
                result: AIAgentActionResult {
                    id: AIAgentActionId::from("wait-action".to_string()),
                    task_id: TaskId::new("root-task".to_string()),
                    result: AIAgentActionResultType::WaitForEvents(WaitForEventsResult::Completed),
                },
                context: Default::default(),
            },
            &mut app,
        );
        assert_eq!(next_event(&observed).await, "progress");
        acknowledge.send(PROGRESS_OK).await.unwrap();
        assert_eq!(next_event(&observed).await, "request");
        progress.assert();
        maa.assert();
    });
}

#[test]
fn native_wait_resume_does_not_dispatch_after_supersession() {
    App::test((), |mut app| async move {
        let run = WaitingRun::new(&mut app).await;
        let (events, observed) = async_channel::unbounded();
        let maa = maa_mock(events.clone(), 1);
        let (progress, acknowledge) = hold_progress(events.clone());
        let first = run.resume(AIAgentInput::AgentWake, &mut app);
        assert_eq!(next_event(&observed).await, "progress");

        run.cancel(
            &first,
            CancellationReason::FollowUpSubmitted {
                is_for_same_conversation: true,
            },
            &mut app,
        );
        let _replacement = run.resume(AIAgentInput::AgentWake, &mut app);
        assert!(
            observed
                .recv()
                .with_timeout(Duration::from_millis(100))
                .await
                .is_err()
        );
        let (replacement_progress, acknowledge_replacement) = hold_progress(events);
        acknowledge.send(PROGRESS_OK).await.unwrap();
        assert_eq!(next_event(&observed).await, "progress");
        progress.assert();
        progress.remove();
        assert_eq!(
            BlocklistAIHistoryModel::handle(&app).read(&app, |history, _| {
                history
                    .conversation(&run.conversation_id)
                    .unwrap()
                    .status()
                    .clone()
            }),
            ConversationStatus::WaitingForEvents
        );
        assert!(
            observed
                .recv()
                .with_timeout(Duration::from_millis(100))
                .await
                .is_err()
        );
        acknowledge_replacement.send(PROGRESS_OK).await.unwrap();
        assert_eq!(next_event(&observed).await, "request");
        run.drain_updates(&mut app).await;

        assert!(
            observed
                .recv()
                .with_timeout(Duration::from_millis(100))
                .await
                .is_err()
        );
        replacement_progress.assert();
        maa.assert();
    });
}

#[test]
fn native_wait_resume_does_not_dispatch_when_progress_fails() {
    App::test((), |mut app| async move {
        let run = WaitingRun::new(&mut app).await;
        let (events, observed) = async_channel::unbounded();
        let maa = maa_mock(events.clone(), 0);
        let (progress, acknowledge) = hold_progress(events.clone());
        let first = run.resume(AIAgentInput::AgentWake, &mut app);
        assert_eq!(next_event(&observed).await, "progress");
        run.cancel(
            &first,
            CancellationReason::FollowUpSubmitted {
                is_for_same_conversation: true,
            },
            &mut app,
        );
        let _replacement = run.resume(AIAgentInput::AgentWake, &mut app);
        let (replacement_progress, acknowledge_replacement) = hold_progress(events);
        acknowledge.send(PROGRESS_OK).await.unwrap();
        assert_eq!(next_event(&observed).await, "progress");
        progress.assert();
        progress.remove();
        let (finished, completion) = async_channel::bounded(1);
        app.update(|ctx| {
            ctx.subscribe_to_model(
                &BlocklistAIHistoryModel::handle(ctx),
                move |_, event, ctx| {
                    if matches!(event, BlocklistAIHistoryEvent::UpdatedConversationStatus {
                    conversation_id, ..
                } if *conversation_id == run.conversation_id)
                        && matches!(
                            BlocklistAIHistoryModel::as_ref(ctx)
                                .conversation(&run.conversation_id)
                                .unwrap()
                                .status(),
                            ConversationStatus::Error
                        )
                    {
                        finished.try_send("finished").unwrap();
                    }
                },
            );
        });
        acknowledge_replacement.send(PROGRESS_ERROR).await.unwrap();
        assert_eq!(next_event(&completion).await, "finished");

        assert!(
            observed
                .recv()
                .with_timeout(Duration::from_millis(100))
                .await
                .is_err()
        );
        replacement_progress.assert();
        maa.assert();
    });
}

#[test]
fn native_wait_resume_does_not_dispatch_after_cancellation() {
    App::test((), |mut app| async move {
        let run = WaitingRun::new(&mut app).await;
        let (events, observed) = async_channel::unbounded();
        let maa = maa_mock(events.clone(), 0);
        let (progress, acknowledge) = hold_progress(events);
        let stream = run.resume(AIAgentInput::AgentWake, &mut app);
        assert_eq!(next_event(&observed).await, "progress");
        run.cancel(&stream, CancellationReason::ManuallyCancelled, &mut app);
        run.set_status(ConversationStatus::Cancelled, &mut app);

        acknowledge.send(PROGRESS_OK).await.unwrap();
        run.drain_updates(&mut app).await;

        assert!(!run.controller.read(&app, |controller, ctx| {
            controller.has_active_stream_for_conversation(run.conversation_id, ctx)
        }));
        assert!(
            observed
                .recv()
                .with_timeout(Duration::from_millis(100))
                .await
                .is_err()
        );
        progress.assert();
        maa.assert();
    });
}
