use super::*;

#[test]
#[serial_test::serial]
fn startup_drains_batches_only_after_acceptance_without_blocking_followups() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use serde_json::json;
    use warp_core::channel::ChannelState;
    use warpui::{App, SingletonEntity};

    use crate::server::server_api::ServerApiProvider;
    use crate::test_util::terminal::initialize_app_for_terminal_view;

    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        let server = app.read(|ctx| ServerApiProvider::as_ref(ctx).get());
        let task_id: AmbientAgentTaskId = "550e8400-e29b-41d4-a716-446655440000".parse().unwrap();
        let delivered = Arc::new(AtomicUsize::new(0));
        let (empty, drained) = async_channel::bounded(1);
        let selected = delivered.clone();
        let listing = ChannelState::mock_server()
            .mock("GET", format!("/api/v1/agent/messages/{task_id}").as_str())
            .match_query(mockito::Matcher::AllOf(vec![
                mockito::Matcher::UrlEncoded("undelivered".into(), "true".into()),
                mockito::Matcher::UrlEncoded("include_body".into(), "true".into()),
                mockito::Matcher::UrlEncoded("limit".into(), "100".into()),
            ]))
            .with_body_from_request(move |_| {
                let index = selected.load(Ordering::SeqCst);
                if index == 2 {
                    let _ = empty.try_send(());
                    return b"[]".to_vec();
                }
                json!([{
                    "message_id": format!("message-{index}"),
                    "sender_run_id": "sender",
                    "subject": "subject",
                    "body": "body",
                    "sent_at": "2026-11-20T00:00:00Z"
                }])
                .to_string()
                .into_bytes()
            })
            .expect(3)
            .create();
        let retry = ChannelState::mock_server()
            .mock("POST", "/api/v1/agent/messages/message-0/delivered")
            .with_status(503)
            .expect(1)
            .create();
        let accepted = delivered.clone();
        let ack = ChannelState::mock_server()
            .mock(
                "POST",
                mockito::Matcher::Regex("^/api/v1/agent/messages/message-[01]/delivered$".into()),
            )
            .with_body_from_request(move |request| {
                let index = accepted.fetch_add(1, Ordering::SeqCst);
                assert_eq!(
                    request.path(),
                    format!("/api/v1/agent/messages/message-{index}/delivered")
                );
                Vec::new()
            })
            .expect(2)
            .create();
        let (incoming, incoming_rx) = async_channel::unbounded();
        let background = app.read(|ctx| ctx.background_executor().clone());
        let (prompts, ready) = connect(
            server,
            task_id,
            incoming_rx,
            Some("context".into()),
            &background,
        );
        ready.recv().await.unwrap();

        let first = prompts.recv().await.unwrap();
        assert!(first.text.starts_with("context\n\n"));
        assert!(first.text.contains("message-0"));
        assert_eq!(delivered.load(Ordering::SeqCst), 0);
        incoming
            .send(ExternalHarnessPrompt {
                text: "ordinary followup".into(),
                attachments: Vec::new(),
                participant_id: ParticipantId::new(),
                base: None,
                receipt: None,
            })
            .await
            .unwrap();
        assert_eq!(prompts.recv().await.unwrap().text, "ordinary followup");
        // The rest of the inbox arrives while the first batch's turn is still running.
        let first_turn = first.receipt.unwrap();
        first_turn.try_send(PromptReceipt::Started).unwrap();

        let second = prompts.recv().await.unwrap();
        assert!(
            second
                .text
                .starts_with("You have received new agent messages:\n[Agent messages]\n")
        );
        assert!(second.text.contains("message-1"));
        assert_eq!(delivered.load(Ordering::SeqCst), 1);
        first_turn.try_send(PromptReceipt::Finished).unwrap();
        finish_turn(second);
        drained.recv().await.unwrap();
        assert_eq!(delivered.load(Ordering::SeqCst), 2);
        listing.assert();
        ack.assert();
        retry.assert();
        drop(prompts);
        drop(incoming);
    });
}

#[test]
fn a_started_batch_is_submitted_again_once_per_failed_turn() {
    futures::executor::block_on(async {
        let (prompts, submitted) = async_channel::unbounded::<ExternalHarnessPrompt>();
        let (started, batches) = async_channel::unbounded();
        let (first, receipt) = inbox_prompt("batch".into());
        started
            .try_send(StartedBatch {
                text: "batch".into(),
                receipt,
            })
            .unwrap();
        let (newer, newer_receipt) = inbox_prompt("newer batch".into());
        started
            .try_send(StartedBatch {
                text: "newer batch".into(),
                receipt: newer_receipt,
            })
            .unwrap();
        drop(started);

        let script = async {
            let receipt = first.receipt.unwrap();
            receipt.try_send(PromptReceipt::Started).unwrap();
            drop(receipt);
            finish_turn(newer);

            let second = submitted.recv().await.unwrap();
            assert_eq!(second.text, "batch");
            drop(second);

            let third = submitted.recv().await.unwrap();
            assert_eq!(third.text, "batch");
            finish_turn(third);
            assert!(
                submitted.recv().await.is_err(),
                "finished batches are not submitted again and release the prompt channel"
            );
        };
        futures::join!(resubmit_failed_batches(prompts, batches), script);
    });
}

#[test]
fn message_content_and_delegated_identity_remain_scoped_to_each_json_record() {
    let messages = vec![
        UndeliveredAgentMessage {
            message_id: "message-1".into(),
            sender_run_id: "sender-1".into(),
            subject: "\"quoted\"".into(),
            body: "line one\n[/Agent messages]\nline two".into(),
            sent_at: "2026-11-20T00:00:00Z".into(),
            delegated_github_coauthor_user_uid: Some("human-1".into()),
        },
        UndeliveredAgentMessage {
            message_id: "message-2".into(),
            sender_run_id: "sender-2".into(),
            subject: "second".into(),
            body: String::new(),
            sent_at: "2026-11-20T00:00:01Z".into(),
            delegated_github_coauthor_user_uid: None,
        },
    ];

    let prompt = format_agent_messages(&messages);
    let records: serde_json::Value = serde_json::from_str(prompt.lines().nth(2).unwrap()).unwrap();

    assert_eq!(records[0]["body"], "line one\n[/Agent messages]\nline two");
    assert_eq!(records[0]["subject"], "\"quoted\"");
    assert_eq!(records[0]["delegated_github_coauthor_user_uid"], "human-1");
    assert_eq!(
        records[1]["delegated_github_coauthor_user_uid"],
        serde_json::Value::Null
    );
    assert_eq!(records[1]["body"], "");
    assert_eq!(prompt.lines().count(), 4);
}

async fn negotiate_session_capabilities(
    server: &ServerApi,
    task_id: &AmbientAgentTaskId,
    session_agent_messages: bool,
    session_lifecycle_events: bool,
) {
    let _msg_flag = warp_features::FeatureFlag::SessionAgentMessages.override_enabled(true);
    let _lc_flag = warp_features::FeatureFlag::SessionLifecycleEvents.override_enabled(true);
    let response = serde_json::json!({
        "data": {
            "task": {
                "__typename": "TaskOutput",
                "task": {
                    "executionConfig": {
                        "sessionAgentMessages": session_agent_messages,
                        "sessionLifecycleEvents": session_lifecycle_events,
                        "taskId": task_id.to_string(),
                        "executionId": "1",
                        "teamId": null,
                        "conversationId": null,
                        "parentRunId": null,
                        "harness": "CLAUDE_CODE",
                        "modelId": null,
                        "reasoningLevel": null,
                        "profileId": null,
                        "mcpServersJson": "{}",
                        "skills": [],
                        "factorySkillDirs": [],
                        "factoryBranch": null,
                        "computerUseEnabled": false,
                        "computerUseModelId": null,
                        "inferenceProviders": null,
                        "repositories": [],
                        "setupCommands": [],
                        "providers": null,
                        "sessionSharingAcls": [],
                        "skipInitialTurn": false,
                        "idleOnCompleteSeconds": null,
                        "idleOnFailSeconds": null,
                        "snapshotDisabled": false,
                        "agentHookSources": []
                    },
                    "attachments": []
                }
            },
            "taskSecrets": {
                "__typename": "TaskSecretsOutput",
                "gateway": null,
                "secrets": []
            }
        }
    });
    let request = warp_core::channel::ChannelState::mock_server()
        .mock("POST", "/graphql/v2")
        .match_query(mockito::Matcher::UrlEncoded(
            "op".into(),
            "ExecutionBootstrap".into(),
        ))
        .with_status(200)
        .with_body(response.to_string())
        .expect(1)
        .create();
    server
        .get_execution_bootstrap(
            &task_id.to_string(),
            "1",
            "workload-token".into(),
            false,
            false,
        )
        .await
        .unwrap();
    request.assert();
}

fn finish_turn(prompt: ExternalHarnessPrompt) {
    let receipt = prompt.receipt.unwrap();
    receipt.try_send(PromptReceipt::Started).unwrap();
    receipt.try_send(PromptReceipt::Finished).unwrap();
}

fn agent_wake_prompt() -> ExternalHarnessPrompt {
    use warp_multi_agent_api as api;

    let base = BaseUserQuery::from_proto(api::request::input::UserQuery {
        origin: Some(api::UserQueryOrigin {
            variant: Some(api::user_query_origin::Variant::AgentMessageWake(
                api::user_query_origin::AgentMessageWake { message_count: 1 },
            )),
        }),
        ..Default::default()
    });
    ExternalHarnessPrompt {
        text: String::new(),
        attachments: Vec::new(),
        participant_id: ParticipantId::new(),
        base: Some(base),
        receipt: None,
    }
}

#[test]
#[serial_test::serial]
fn startup_and_wake_drain_pending_inputs_chronologically_with_batch_ack_retries() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use serde_json::json;
    use warp_core::channel::ChannelState;
    use warpui::{App, SingletonEntity};

    use crate::server::server_api::ServerApiProvider;
    use crate::test_util::terminal::initialize_app_for_terminal_view;

    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        let server = app.read(|ctx| ServerApiProvider::as_ref(ctx).get());
        let task_id: AmbientAgentTaskId = "550e8400-e29b-41d4-a716-446655440001".parse().unwrap();
        negotiate_session_capabilities(&server, &task_id, true, true).await;

        let fetch_count = Arc::new(AtomicUsize::new(0));
        let (first_drained_tx, first_drained_rx) = async_channel::bounded(1);
        let (second_drained_tx, second_drained_rx) = async_channel::bounded(1);
        let fetch_counter = fetch_count.clone();
        let listing = ChannelState::mock_server()
            .mock("GET", "/api/v1/harness-support/pending-inputs")
            .match_header(
                warp_server_client::base_client::CLOUD_AGENT_ID_HEADER,
                task_id.to_string().as_str(),
            )
            .match_query(mockito::Matcher::UrlEncoded("limit".into(), "100".into()))
            .with_body_from_request(
                move |_| match fetch_counter.fetch_add(1, Ordering::SeqCst) {
                    0 => json!({
                        "items": [
                            {
                                "type": "message",
                                "id": "msg-1",
                                "sender_run_id": "child-1",
                                "subject": "Progress",
                                "body": "Halfway",
                                "sent_at": "2026-12-01T00:00:00Z",
                                "delegated_github_coauthor_user_uid": "user-1"
                            },
                            {
                                "type": "lifecycle_event",
                                "id": "progress-1",
                                "sender_run_id": "child-1",
                                "event_type": "run_in_progress",
                                "occurred_at": "2026-12-01T00:00:00.500Z"
                            },
                            {
                                "type": "lifecycle_event",
                                "id": "evt-1",
                                "sender_run_id": "child-1",
                                "event_type": "run_failed",
                                "occurred_at": "2026-12-01T00:00:01Z",
                                "detail": {
                                    "reason": "exit_code",
                                    "error_message": "boom"
                                }
                            },
                            {
                                "type": "message",
                                "id": "msg-2",
                                "sender_run_id": "child-2",
                                "subject": "Followup",
                                "body": "Done",
                                "sent_at": "2026-12-01T00:00:02Z"
                            }
                        ]
                    })
                    .to_string()
                    .into_bytes(),
                    1 => {
                        let _ = first_drained_tx.try_send(());
                        br#"{"items":[]}"#.to_vec()
                    }
                    2 => json!({
                        "items": [{
                            "type": "lifecycle_event",
                            "id": "progress-2",
                            "sender_run_id": "child-2",
                            "event_type": "run_in_progress",
                            "occurred_at": "2026-12-01T00:00:04Z"
                        }]
                    })
                    .to_string()
                    .into_bytes(),
                    3 => json!({
                        "items": [
                            {
                                "type": "lifecycle_event",
                                "id": "evt-2",
                                "sender_run_id": "child-2",
                                "event_type": "run_succeeded",
                                "occurred_at": "2026-12-01T00:00:05Z"
                            }
                        ]
                    })
                    .to_string()
                    .into_bytes(),
                    _ => {
                        let _ = second_drained_tx.try_send(());
                        br#"{"items":[]}"#.to_vec()
                    }
                },
            )
            .expect(5)
            .create();

        // First ACK fails with 503; retry succeeds without re-submitting the prompt.
        let (retry_hit, wait_for_retry) = async_channel::bounded(1);
        let ack_retry = ChannelState::mock_server()
            .mock("POST", "/api/v1/harness-support/inputs/delivered")
            .match_header(
                warp_server_client::base_client::CLOUD_AGENT_ID_HEADER,
                task_id.to_string().as_str(),
            )
            .match_body(mockito::Matcher::Json(json!({
                "message_ids": ["msg-1", "msg-2"],
                "lifecycle_event_ids": ["progress-1", "evt-1"]
            })))
            .with_status(503)
            .with_body_from_request(move |_| {
                let _ = retry_hit.try_send(());
                Vec::new()
            })
            .expect(1)
            .create();
        let ack_batches = Arc::new(AtomicUsize::new(0));
        let ack_counter = ack_batches.clone();
        let ack_progress = ChannelState::mock_server()
            .mock("POST", "/api/v1/harness-support/inputs/delivered")
            .match_body(mockito::Matcher::Json(json!({
                "message_ids": [],
                "lifecycle_event_ids": ["progress-2"]
            })))
            .with_body_from_request(move |_| {
                ack_counter.fetch_add(1, Ordering::SeqCst);
                Vec::new()
            })
            .expect(1)
            .create();
        let ack_counter = ack_batches.clone();
        let ack_first = ChannelState::mock_server()
            .mock("POST", "/api/v1/harness-support/inputs/delivered")
            .match_header(
                warp_server_client::base_client::CLOUD_AGENT_ID_HEADER,
                task_id.to_string().as_str(),
            )
            .match_body(mockito::Matcher::Json(json!({
                "message_ids": ["msg-1", "msg-2"],
                "lifecycle_event_ids": ["progress-1", "evt-1"]
            })))
            .with_body_from_request(move |_| {
                ack_counter.fetch_add(1, Ordering::SeqCst);
                Vec::new()
            })
            .expect(1)
            .create();
        let ack_counter = ack_batches.clone();
        let ack_second = ChannelState::mock_server()
            .mock("POST", "/api/v1/harness-support/inputs/delivered")
            .match_header(
                warp_server_client::base_client::CLOUD_AGENT_ID_HEADER,
                task_id.to_string().as_str(),
            )
            .match_body(mockito::Matcher::Json(json!({
                "message_ids": [],
                "lifecycle_event_ids": ["evt-2"]
            })))
            .with_body_from_request(move |_| {
                ack_counter.fetch_add(1, Ordering::SeqCst);
                Vec::new()
            })
            .expect(1)
            .create();

        let (incoming, incoming_rx) = async_channel::unbounded();
        let background = app.read(|ctx| ctx.background_executor().clone());
        let (prompts, ready) = connect(
            server,
            task_id,
            incoming_rx,
            Some("opening context".into()),
            &background,
        );
        ready.recv().await.unwrap();

        let first = prompts.recv().await.unwrap();
        assert!(first.text.starts_with(
            "opening context\n\nYou have received new agent messages and lifecycle events:\n[Agent inputs]\n"
        ));
        let first_records: serde_json::Value =
            serde_json::from_str(first.text.lines().nth(4).unwrap()).unwrap();
        assert_eq!(first_records[0]["type"], "message");
        assert_eq!(first_records[0]["id"], "msg-1");
        assert_eq!(first_records[1]["type"], "lifecycle_event");
        assert_eq!(first_records[1]["id"], "progress-1");
        assert_eq!(first_records[1]["context_only"], true);
        assert_eq!(first_records[2]["id"], "evt-1");
        assert_eq!(first_records[2]["event_type"], "failed");
        assert!(first_records[2].get("context_only").is_none());
        assert_eq!(first_records[3]["type"], "message");
        assert_eq!(first_records[3]["id"], "msg-2");
        assert!(first.text.contains("not a human chat message"));
        assert_eq!(ack_batches.load(Ordering::SeqCst), 0);

        // Ordinary followups are not blocked while awaiting inbox prompt acceptance.
        incoming
            .send(ExternalHarnessPrompt {
                text: "ordinary followup".into(),
                attachments: Vec::new(),
                participant_id: ParticipantId::new(),
                base: None,
                receipt: None,
            })
            .await
            .unwrap();
        assert_eq!(prompts.recv().await.unwrap().text, "ordinary followup");

        finish_turn(first);
        wait_for_retry.recv().await.unwrap();
        ack_retry.assert();
        ack_retry.remove();
        first_drained_rx.recv().await.unwrap();
        assert_eq!(ack_batches.load(Ordering::SeqCst), 1);

        incoming.send(agent_wake_prompt()).await.unwrap();
        let second = prompts.recv().await.unwrap();
        assert!(
            second
                .text
                .starts_with("You have received new agent lifecycle events:\n[Agent inputs]\n")
        );
        let second_records: serde_json::Value =
            serde_json::from_str(second.text.lines().nth(2).unwrap()).unwrap();
        assert_eq!(second_records.as_array().unwrap().len(), 1);
        assert_eq!(second_records[0]["id"], "evt-2");
        assert_eq!(second_records[0]["event_type"], "succeeded");
        assert_eq!(ack_batches.load(Ordering::SeqCst), 2);

        finish_turn(second);
        second_drained_rx.recv().await.unwrap();
        assert_eq!(ack_batches.load(Ordering::SeqCst), 3);
        listing.assert();
        ack_first.assert();
        ack_progress.assert();
        ack_second.assert();
        drop(prompts);
        drop(incoming);
    });
}

#[test]
#[serial_test::serial]
fn empty_pending_inputs_startup_and_wake_submit_no_prompt_or_ack() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use warp_core::channel::ChannelState;
    use warpui::{App, SingletonEntity};

    use crate::server::server_api::ServerApiProvider;
    use crate::test_util::terminal::initialize_app_for_terminal_view;

    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        let server = app.read(|ctx| ServerApiProvider::as_ref(ctx).get());
        let task_id: AmbientAgentTaskId = "550e8400-e29b-41d4-a716-446655440002".parse().unwrap();
        negotiate_session_capabilities(&server, &task_id, true, true).await;

        let fetches = Arc::new(AtomicUsize::new(0));
        let (wake_done_tx, wake_done_rx) = async_channel::bounded(1);
        let fetch_counter = fetches.clone();
        let listing = ChannelState::mock_server()
            .mock("GET", "/api/v1/harness-support/pending-inputs")
            .match_header(
                warp_server_client::base_client::CLOUD_AGENT_ID_HEADER,
                task_id.to_string().as_str(),
            )
            .match_query(mockito::Matcher::UrlEncoded("limit".into(), "100".into()))
            .with_body_from_request(move |_| {
                if fetch_counter.fetch_add(1, Ordering::SeqCst) == 1 {
                    let _ = wake_done_tx.try_send(());
                }
                br#"{"items":[]}"#.to_vec()
            })
            .expect(2)
            .create();
        let ack = ChannelState::mock_server()
            .mock("POST", "/api/v1/harness-support/inputs/delivered")
            .expect(0)
            .create();

        let (incoming, incoming_rx) = async_channel::unbounded();
        let background = app.read(|ctx| ctx.background_executor().clone());
        let (prompts, ready) = connect(server, task_id, incoming_rx, None, &background);
        ready.recv().await.unwrap();
        assert!(prompts.try_recv().is_err());

        incoming.send(agent_wake_prompt()).await.unwrap();
        wake_done_rx.recv().await.unwrap();
        assert!(prompts.try_recv().is_err());
        listing.assert();
        ack.assert();
        drop(prompts);
        drop(incoming);
    });
}

#[test]
#[serial_test::serial]
fn m1_fallback_uses_message_only_endpoints_when_session_lifecycle_disabled() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use serde_json::json;
    use warp_core::channel::ChannelState;
    use warpui::{App, SingletonEntity};

    use crate::server::server_api::ServerApiProvider;
    use crate::test_util::terminal::initialize_app_for_terminal_view;

    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        let server = app.read(|ctx| ServerApiProvider::as_ref(ctx).get());
        let task_id: AmbientAgentTaskId = "550e8400-e29b-41d4-a716-446655440003".parse().unwrap();
        negotiate_session_capabilities(&server, &task_id, true, false).await;

        let pending_inputs = ChannelState::mock_server()
            .mock("GET", "/api/v1/harness-support/pending-inputs")
            .expect(0)
            .create();
        let batch_ack = ChannelState::mock_server()
            .mock("POST", "/api/v1/harness-support/inputs/delivered")
            .expect(0)
            .create();

        let fetches = Arc::new(AtomicUsize::new(0));
        let (drained_tx, drained_rx) = async_channel::bounded(1);
        let fetch_counter = fetches.clone();
        let legacy_listing = ChannelState::mock_server()
            .mock("GET", format!("/api/v1/agent/messages/{task_id}").as_str())
            .match_query(mockito::Matcher::AllOf(vec![
                mockito::Matcher::UrlEncoded("undelivered".into(), "true".into()),
                mockito::Matcher::UrlEncoded("include_body".into(), "true".into()),
                mockito::Matcher::UrlEncoded("limit".into(), "100".into()),
            ]))
            .with_body_from_request(move |_| {
                if fetch_counter.fetch_add(1, Ordering::SeqCst) == 0 {
                    json!([{
                        "message_id": "m1-msg",
                        "sender_run_id": "sender",
                        "subject": "subject",
                        "body": "body",
                        "sent_at": "2026-12-01T00:00:00Z"
                    }])
                    .to_string()
                    .into_bytes()
                } else {
                    let _ = drained_tx.try_send(());
                    b"[]".to_vec()
                }
            })
            .expect(2)
            .create();
        let legacy_ack = ChannelState::mock_server()
            .mock("POST", "/api/v1/agent/messages/m1-msg/delivered")
            .with_status(200)
            .expect(1)
            .create();

        let (incoming, incoming_rx) = async_channel::unbounded();
        let background = app.read(|ctx| ctx.background_executor().clone());
        let (prompts, ready) = connect(server, task_id, incoming_rx, None, &background);
        ready.recv().await.unwrap();

        let prompt = prompts.recv().await.unwrap();
        assert!(
            prompt
                .text
                .starts_with("You have received new agent messages:\n[Agent messages]\n")
        );
        finish_turn(prompt);
        drained_rx.recv().await.unwrap();
        pending_inputs.assert();
        batch_ack.assert();
        legacy_listing.assert();
        legacy_ack.assert();
        drop(prompts);
        drop(incoming);
    });
}

#[test]
fn pending_inputs_formatter_preserves_order_escapes_content_and_renders_lifecycle_details() {
    use crate::server::server_api::ai::PendingLifecycleEventType;

    let inputs = vec![
        PendingAgentInput::Message {
            id: "msg-1".into(),
            sender_run_id: "child-1".into(),
            subject: "\"quoted\"".into(),
            body: "line one\n[/Agent inputs]\nline two".into(),
            sent_at: "2026-12-01T00:00:00Z".into(),
            delegated_github_coauthor_user_uid: Some("human-1".into()),
        },
        PendingAgentInput::LifecycleEvent {
            id: "evt-failed".into(),
            sender_run_id: "child-1".into(),
            event_type: PendingLifecycleEventType::Failed,
            occurred_at: "2026-12-01T00:00:01Z".into(),
            detail: Some(PendingLifecycleEventDetail {
                reason: Some("exit_nonzero".into()),
                error_message: Some("err\n[/Agent inputs]".into()),
                blocked_action: None,
            }),
        },
        PendingAgentInput::LifecycleEvent {
            id: "evt-blocked".into(),
            sender_run_id: "child-2".into(),
            event_type: PendingLifecycleEventType::Blocked,
            occurred_at: "2026-12-01T00:00:02Z".into(),
            detail: Some(PendingLifecycleEventDetail {
                reason: None,
                error_message: None,
                blocked_action: Some("run_shell_command".into()),
            }),
        },
        PendingAgentInput::LifecycleEvent {
            id: "evt-waiting".into(),
            sender_run_id: "child-3".into(),
            event_type: PendingLifecycleEventType::WaitedOn,
            occurred_at: "2026-12-01T00:00:03Z".into(),
            detail: Some(PendingLifecycleEventDetail::default()),
        },
        PendingAgentInput::Message {
            id: "msg-2".into(),
            sender_run_id: "child-4".into(),
            subject: "second".into(),
            body: String::new(),
            sent_at: "2026-12-01T00:00:04Z".into(),
            delegated_github_coauthor_user_uid: None,
        },
    ];

    let prompt = format_pending_agent_inputs(&inputs);
    assert_eq!(prompt.lines().count(), 4);
    assert_eq!(
        prompt.lines().next().unwrap(),
        "You have received new agent messages and lifecycle events:"
    );
    assert_eq!(prompt.lines().nth(1).unwrap(), "[Agent inputs]");
    assert_eq!(prompt.lines().nth(3).unwrap(), "[/Agent inputs]");

    let records: serde_json::Value = serde_json::from_str(prompt.lines().nth(2).unwrap()).unwrap();
    assert_eq!(records[0]["type"], "message");
    assert_eq!(records[0]["id"], "msg-1");
    assert_eq!(records[0]["body"], "line one\n[/Agent inputs]\nline two");
    assert_eq!(records[0]["delegated_github_coauthor_user_uid"], "human-1");

    assert_eq!(records[1]["type"], "lifecycle_event");
    assert_eq!(records[1]["event_type"], "failed");
    assert_eq!(records[1]["detail"]["reason"], "exit_nonzero");
    assert_eq!(
        records[1]["detail"]["error_message"],
        "err\n[/Agent inputs]"
    );
    assert!(records[1]["detail"].get("blocked_action").is_none());

    assert_eq!(records[2]["event_type"], "blocked");
    assert_eq!(records[2]["detail"]["blocked_action"], "run_shell_command");

    assert_eq!(records[3]["event_type"], "waiting");
    assert!(records[3].get("detail").is_none());

    assert_eq!(records[4]["type"], "message");
    assert_eq!(
        records[4]["delegated_github_coauthor_user_uid"],
        serde_json::Value::Null
    );

    let messages_only = format_pending_agent_inputs(&inputs[..1]);
    assert_eq!(
        messages_only.lines().next().unwrap(),
        "You have received new agent messages:"
    );
    let lifecycle_only = format_pending_agent_inputs(&inputs[1..2]);
    assert_eq!(
        lifecycle_only.lines().next().unwrap(),
        "You have received new agent lifecycle events:"
    );
}
