use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use ai::llm_id::LLMId;
use http::StatusCode;
use mockall::predicate::eq;
use warp_multi_agent_api::agent_event::lifecycle_event::{
    Blocked, Cancelled, Detail, Errored, Failed,
};
use warpui::App;

use super::*;
use crate::ai::agent::conversation::{
    AIAgentHarness, AIConversation, AIConversationAutoexecuteMode, ConversationDriver,
    ConversationStatus,
};
use crate::ai::agent::{
    AIAgentExchange, AIAgentOutput, AIAgentOutputMessage, AIAgentOutputStatus,
    FinishedAIAgentOutput, MessageId, ReceivedMessageDisplay, Shared,
};
use crate::ai::agent_events::{
    AgentEventConsumerControlFlow, DEFAULT_AGENT_EVENT_RECONNECT_BACKOFF_STEPS,
    agent_event_backoff, agent_event_failures_exceeded_threshold,
};
use crate::persistence::ModelEvent;
use crate::server::server_api::ServerApiProvider;
use crate::server::server_api::ai::MockAIClient;
use crate::test_util::settings::initialize_settings_for_tests;
use crate::{GlobalResourceHandles, GlobalResourceHandlesProvider};

#[test]
fn sse_backoff_escalates_then_caps() {
    assert_eq!(
        agent_event_backoff(1, DEFAULT_AGENT_EVENT_RECONNECT_BACKOFF_STEPS),
        Duration::from_secs(1)
    );
    assert_eq!(
        agent_event_backoff(2, DEFAULT_AGENT_EVENT_RECONNECT_BACKOFF_STEPS),
        Duration::from_secs(2)
    );
    assert_eq!(
        agent_event_backoff(3, DEFAULT_AGENT_EVENT_RECONNECT_BACKOFF_STEPS),
        Duration::from_secs(5)
    );
    assert_eq!(
        agent_event_backoff(4, DEFAULT_AGENT_EVENT_RECONNECT_BACKOFF_STEPS),
        Duration::from_secs(10)
    );
    // Caps at 10s for any higher failure count.
    assert_eq!(
        agent_event_backoff(5, DEFAULT_AGENT_EVENT_RECONNECT_BACKOFF_STEPS),
        Duration::from_secs(10)
    );
    assert_eq!(
        agent_event_backoff(100, DEFAULT_AGENT_EVENT_RECONNECT_BACKOFF_STEPS),
        Duration::from_secs(10)
    );
}

#[test]
fn waited_on_notifies_parent_recipient_from_child_sender() {
    let event = AgentRunEvent {
        kind: AgentRunEventKind::WaitedOn,
        run_id: "parent-run".into(),
        ref_id: Some("child-run".into()),
        execution_id: None,
        occurred_at: "2026-01-01T00:00:00Z".into(),
        sequence: 42,
    };
    assert_eq!(
        classify_family_event(&event, "parent-run"),
        FamilyEvent::ParentSelf(event.clone())
    );
    let result = convert_lifecycle_events(&[event], "parent-run");
    assert_eq!(result.len(), 1);
    let Some(api::agent_event::Event::LifecycleEvent(lifecycle)) = &result[0].event else {
        panic!("expected lifecycle event");
    };
    assert_eq!(lifecycle.sender_agent_id, "child-run");
    assert_eq!(lifecycle.detail, Some(Detail::Waiting(())));
}

#[test]
fn waited_on_notifies_child_recipient_from_parent_sender() {
    let event = make_seq_event("run_waited_on", "child-run", Some("parent-run"), 43);
    let result = convert_lifecycle_events(&[event], "child-run");
    assert_eq!(result.len(), 1);
    let Some(api::agent_event::Event::LifecycleEvent(lifecycle)) = &result[0].event else {
        panic!("expected lifecycle event");
    };
    assert_eq!(lifecycle.sender_agent_id, "parent-run");
    assert_eq!(lifecycle.detail, Some(Detail::Waiting(())));
}

#[test]
fn waited_on_does_not_leak_from_child_stream_to_parent() {
    let event = make_seq_event("run_waited_on", "child-run", Some("parent-run"), 43);
    assert_eq!(
        classify_family_event(&event, "parent-run"),
        FamilyEvent::Opaque
    );
    assert!(convert_lifecycle_events(&[event], "parent-run").is_empty());
}

#[test]
fn waited_on_without_waiter_is_not_actionable() {
    let event = make_run_event("run_waited_on", "self-run", None);
    assert_eq!(
        classify_family_event(&event, "self-run"),
        FamilyEvent::Opaque
    );
    assert!(convert_lifecycle_events(&[event], "self-run").is_empty());
    let empty = make_run_event("run_waited_on", "self-run", Some(""));
    assert!(convert_lifecycle_events(&[empty], "self-run").is_empty());
}

#[test]
fn waited_on_projects_as_in_progress() {
    assert_eq!(
        conversation_status_from_lifecycle_event_type(api::LifecycleEventType::Waiting),
        ConversationStatus::InProgress
    );
    assert_eq!(
        AgentRunEventKind::WaitedOn.lifecycle_type(),
        Some(api::LifecycleEventType::Waiting)
    );
}

#[test]
fn restored_local_child_observer_seed_generation() {
    App::test((), |mut app| async move {
        app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));
        let parent = make_parent_task_id_for_test(0xe1);
        let stale = make_parent_task_id_for_test(0xe2);
        let current = make_parent_task_id_for_test(0xe3);
        let mut mock = MockAIClient::new();
        mock.expect_list_agent_runs_page()
            .returning(|_, _| Err(anyhow!("completion is supplied at the production boundary")));
        let server_api = ServerApiProvider::new_for_test().get();
        let streamer = app.add_singleton_model(|ctx| {
            OrchestrationEventStreamer::new_with_clients_for_test(Arc::new(mock), server_api, ctx)
        });
        let consumer = warpui::EntityId::new();
        streamer.update(&mut app, |streamer, ctx| {
            streamer.register_viewer_mode_consumer(parent, AIConversationId::new(), consumer, ctx);
            let old_generation = streamer.viewer_mode_orchestrators[&parent]
                .seed_generation
                .unwrap();
            streamer.unregister_viewer_mode_consumer(parent, consumer);
            streamer.register_viewer_mode_consumer(
                parent,
                AIConversationId::new(),
                warpui::EntityId::new(),
                ctx,
            );
            let entry = streamer.viewer_mode_orchestrators.get_mut(&parent).unwrap();
            entry.event_cursor = 37;
            let generation = entry.seed_generation.unwrap();
            assert_ne!(generation, old_generation);
            assert!(!entry.seeded);
            assert!(entry.sse_connection.is_none());

            streamer.finish_ancestor_seed_fetch(
                parent,
                old_generation,
                Ok(vec![make_ambient_task_with_task_id(stale, Some(999))]),
                ctx,
            );
            let entry = &streamer.viewer_mode_orchestrators[&parent];
            assert!(!entry.seeded);
            assert!(entry.seed_fetch_in_flight);
            assert!(entry.sse_connection.is_none());
            assert!(entry.known_children.is_empty());
            assert_eq!(entry.event_cursor, 37);
            assert_eq!(entry.seed_generation, Some(generation));

            streamer.finish_ancestor_seed_fetch(
                parent,
                generation,
                Ok(vec![make_ambient_task_with_task_id(current, Some(999))]),
                ctx,
            );
            let entry = &streamer.viewer_mode_orchestrators[&parent];
            assert!(entry.seeded);
            assert!(!entry.seed_fetch_in_flight);
            assert_eq!(entry.known_children, HashSet::from([current.to_string()]));
            assert_eq!(entry.event_cursor, 37);
            assert!(entry.sse_connection.is_some());
        });
    });
}

#[test]
fn restored_local_child_transcript_error() {
    use crate::ai::agent::conversation::LocalChildRestorationStatus;
    for failure in [
        "fetch/decode",
        "permanent-fetch",
        "token",
        "harness",
        "conversion",
    ] {
        App::test((), |mut app| async move {
            initialize_settings_for_tests(&mut app);
            let (sender, _receiver) = std::sync::mpsc::sync_channel::<ModelEvent>(16);
            let mut resources = GlobalResourceHandles::mock(&mut app);
            resources.model_event_sender = Some(sender);
            app.add_singleton_model(|_| GlobalResourceHandlesProvider::new(resources));
            let history =
                app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));
            let child_id = AIConversationId::new();
            let task_id = make_parent_task_id_for_test(0xf1);
            let mut child = AIConversation::new_local_child_for_restoration(child_id);
            child.set_task_id(task_id);
            child.set_parent_agent_id(make_parent_task_id_for_test(0xf0).to_string());
            child.set_parent_conversation_id(AIConversationId::new());
            child.set_server_conversation_token("server-token".into());
            child.set_last_event_sequence(13);
            history.update(&mut app, |history, ctx| {
                history.restore_conversations(warpui::EntityId::new(), vec![child], ctx);
            });
            let mut client = MockAIClient::new();
            client
                .expect_get_ai_conversation()
                .times(1)
                .returning(move |_| {
                    if failure == "fetch/decode" {
                        return Err(anyhow::anyhow!("invalid transcript"));
                    }
                    if failure == "permanent-fetch" {
                        return Err(warp_graphql::client::GraphQLError::HttpError {
                            status: StatusCode::NOT_FOUND,
                            body: "missing transcript".into(),
                        }
                        .into());
                    }
                    let mut metadata = make_server_metadata_with_harness(AIAgentHarness::Oz);
                    if failure == "token" {
                        metadata.server_conversation_token =
                            crate::ai::agent::api::ServerConversationToken::new(
                                "wrong-token".into(),
                            );
                    }
                    if failure == "harness" {
                        metadata.harness = AIAgentHarness::ClaudeCode;
                    }
                    Ok((api::ConversationData::default(), metadata))
                });
            let reported_error = Arc::new(std::sync::atomic::AtomicBool::new(false));
            client
                .expect_update_agent_task()
                .times(1)
                .withf(move |id, state, _, _, _, status, _, _| {
                    *id == task_id
                        && *state == Some(warp_graphql::ai::AgentTaskState::Error)
                        && status.is_some()
                })
                .returning({
                    let reported_error = reported_error.clone();
                    move |_, _, _, _, _, _, _, _| {
                        reported_error.store(true, std::sync::atomic::Ordering::SeqCst);
                        Ok(())
                    }
                });
            let server_api = ServerApiProvider::new_for_test().get();
            let streamer = app.add_singleton_model(|ctx| {
                OrchestrationEventStreamer::new_with_clients_for_test(
                    Arc::new(client),
                    server_api,
                    ctx,
                )
            });
            streamer.update(&mut app, |streamer, ctx| {
                assert!(!streamer.is_eligible(child_id, ctx));
                assert!(streamer.restore_local_child(child_id, ctx));
                assert!(streamer.restore_local_child(child_id, ctx));
                assert!(streamer.restore_local_child(child_id, ctx));
                assert_eq!(
                    streamer.local_child_restoration_status(child_id, ctx),
                    Some(LocalChildRestorationStatus::Restoring)
                );
                assert_eq!(
                    BlocklistAIHistoryModel::as_ref(ctx)
                        .conversation(&child_id)
                        .unwrap()
                        .autoexecute_override(),
                    AIConversationAutoexecuteMode::RunToCompletion
                );
                assert!(!streamer.is_eligible(child_id, ctx));
            });
            crate::test_util::assert_eventually!(
                history.read(&app, |history, _| history
                    .conversation(&child_id)
                    .unwrap()
                    .status()
                    == &ConversationStatus::Error)
                    && reported_error.load(std::sync::atomic::Ordering::SeqCst),
                "hydration failure {failure} did not become Error"
            );
            streamer.update(&mut app, |streamer, ctx| {
                assert!(streamer.restore_local_child(child_id, ctx));
                assert!(!streamer.is_eligible(child_id, ctx));
                assert!(
                    streamer
                        .streams
                        .get(&child_id)
                        .unwrap()
                        .sse_connection
                        .is_none()
                );
                let child = BlocklistAIHistoryModel::as_ref(ctx)
                    .conversation(&child_id)
                    .unwrap();
                assert_eq!(
                    child.local_child_restoration_status(),
                    Some(LocalChildRestorationStatus::Error)
                );
                assert_eq!(child.last_event_sequence(), Some(13));
                assert!(
                    child
                        .status_error_message()
                        .unwrap()
                        .contains(&task_id.to_string())
                );
            });
        });
    }
}

#[test]
fn restored_local_child_exhausted_transcript_fetch_retries() {
    App::test((), |mut app| async move {
        initialize_settings_for_tests(&mut app);
        let (sender, _receiver) = std::sync::mpsc::sync_channel::<ModelEvent>(16);
        let mut resources = GlobalResourceHandles::mock(&mut app);
        resources.model_event_sender = Some(sender);
        app.add_singleton_model(|_| GlobalResourceHandlesProvider::new(resources));
        let history =
            app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));
        let child_id = AIConversationId::new();
        let task_id = make_parent_task_id_for_test(0xf4);
        let mut child = AIConversation::new_local_child_for_restoration(child_id);
        child.set_task_id(task_id);
        child.set_parent_agent_id(make_parent_task_id_for_test(0xf5).to_string());
        child.set_parent_conversation_id(AIConversationId::new());
        child.set_server_conversation_token("server-token".into());
        child.set_last_event_sequence(17);
        history.update(&mut app, |history, ctx| {
            history.restore_conversations(warpui::EntityId::new(), vec![child], ctx);
        });

        let mut client = MockAIClient::new();
        client.expect_get_ai_conversation().times(3).returning(|_| {
            Err(warp_graphql::client::GraphQLError::HttpError {
                status: StatusCode::SERVICE_UNAVAILABLE,
                body: "persistent failure".into(),
            }
            .into())
        });
        client
            .expect_update_agent_task()
            .times(1)
            .returning(|_, _, _, _, _, _, _, _| Ok(()));
        let server_api = ServerApiProvider::new_for_test().get();
        let streamer = app.add_singleton_model(|ctx| {
            OrchestrationEventStreamer::new_with_clients_for_test(Arc::new(client), server_api, ctx)
        });

        streamer.update(&mut app, |streamer, ctx| {
            assert!(streamer.restore_local_child(child_id, ctx));
            assert!(streamer.restore_local_child(child_id, ctx));
            assert_eq!(
                streamer.local_child_restoration_status(child_id, ctx),
                Some(LocalChildRestorationStatus::Restoring)
            );
        });
        crate::test_util::assert_eventually!(
            2000 => history.read(&app, |history, _| history
                .conversation(&child_id)
                .unwrap()
                .status()
                == &ConversationStatus::Error),
            "exhausted transcript retries did not fail restoration"
        );
        assert_eq!(
            history.read(&app, |history, _| history
                .conversation(&child_id)
                .unwrap()
                .last_event_sequence()),
            Some(17)
        );
        streamer.update(&mut app, |streamer, ctx| {
            assert!(streamer.restore_local_child(child_id, ctx));
            assert!(!streamer.is_eligible(child_id, ctx));
            assert!(
                streamer
                    .streams
                    .get(&child_id)
                    .is_none_or(|stream| stream.sse_connection.is_none())
            );
        });
    });
}

#[test]
fn mixed_json_events_preserve_cancellation_context_for_parent() {
    let events: Vec<AgentRunEvent> = serde_json::from_value(serde_json::json!([
        {"event_type":"future_event","run_id":"child","sequence":1,"occurred_at":"2026-01-01T00:00:00Z"},
        {"event_type":"new_message","run_id":"self-run","ref_id":"message","sequence":2,"occurred_at":"2026-01-01T00:00:00Z"},
        {"event_type":"run_cancelled","run_id":"child","detail":{"reason":"Requester cancelled"},"sequence":3,"occurred_at":"2026-01-01T00:00:00Z"}
    ])).unwrap();
    let parent_events = api::message::EventsFromAgents {
        agent_events: convert_lifecycle_events(&events, "self-run"),
    };
    assert_eq!(parent_events.agent_events.len(), 1);
    let Some(api::agent_event::Event::LifecycleEvent(lifecycle)) =
        &parent_events.agent_events[0].event
    else {
        panic!("expected lifecycle event");
    };
    assert_eq!(lifecycle.sender_agent_id, "child");
    let Some(api::agent_event::lifecycle_event::Detail::Cancelled(cancelled)) = &lifecycle.detail
    else {
        panic!("expected cancellation");
    };
    assert_eq!(cancelled.reason, "Requester cancelled");
}

#[test]
fn restored_observer_registration_hydrates_local_cursor() {
    App::test((), |mut app| async move {
        let history_model =
            app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));
        let parent_task_id = make_parent_task_id_for_test(0xc8);
        let mut parent = AIConversation::new(true, false);
        parent.set_task_id(parent_task_id);
        parent.set_last_event_sequence(27);
        let parent_id = parent.id();
        let terminal_view_id = warpui::EntityId::new();
        history_model.update(&mut app, |history, ctx| {
            history.restore_conversations(terminal_view_id, vec![parent], ctx);
        });

        let ai_client: Arc<dyn AIClient> = Arc::new(MockAIClient::new());
        let server_api = ServerApiProvider::new_for_test().get();
        let streamer = app.add_singleton_model(|ctx| {
            OrchestrationEventStreamer::new_with_clients_for_test(ai_client, server_api, ctx)
        });
        streamer.update(&mut app, |streamer, ctx| {
            streamer.register_viewer_mode_consumer(
                parent_task_id,
                parent_id,
                warpui::EntityId::new(),
                ctx,
            );
        });

        streamer.read(&app, |streamer, _| {
            let entry = streamer
                .viewer_mode_orchestrators
                .get(&parent_task_id)
                .expect("Observer must re-register");
            assert_eq!(entry.event_cursor, 27);
            assert!(
                entry.tracker.is_none(),
                "tracker is initialized lazily by the family drain"
            );
        });
    });
}

#[test]
fn observer_placeholder_completion_creates_one_named_history_mapping() {
    App::test((), |mut app| async move {
        initialize_settings_for_tests(&mut app);
        let (sender, _receiver) = std::sync::mpsc::sync_channel::<ModelEvent>(16);
        let mut resources = GlobalResourceHandles::mock(&mut app);
        resources.model_event_sender = Some(sender);
        app.add_singleton_model(|_| GlobalResourceHandlesProvider::new(resources));

        let history_model =
            app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));
        let parent_task_id = make_parent_task_id_for_test(0xd1);
        let child_task_id = make_parent_task_id_for_test(0xd2);
        let parent = {
            let mut parent = AIConversation::new(true, false);
            parent.set_task_id(parent_task_id);
            parent
        };
        let parent_id = parent.id();
        let terminal_view_id = warpui::EntityId::new();
        history_model.update(&mut app, |history, ctx| {
            history.restore_conversations(terminal_view_id, vec![parent], ctx);
            history.set_active_conversation_id(parent_id, terminal_view_id, ctx);
        });

        let ai_client: Arc<dyn AIClient> = Arc::new(MockAIClient::new());
        let server_api = ServerApiProvider::new_for_test().get();
        let streamer = app.add_singleton_model(|ctx| {
            OrchestrationEventStreamer::new_with_clients_for_test(ai_client, server_api, ctx)
        });
        let mut child_task = make_ambient_task_with_task_id(child_task_id, Some(9));
        child_task.parent_run_id = Some(parent_task_id.to_string());
        child_task.title = "Research observer mapping".to_string();

        streamer.update(&mut app, |streamer, ctx| {
            let mut tracker = OrchestrationChildTracker::new(parent_task_id);
            tracker.observe_child(
                &child_task_id.to_string(),
                ChildSignal::Started,
                &HashSet::new(),
                ctx,
            );
            streamer
                .viewer_mode_orchestrators
                .entry(parent_task_id)
                .or_default()
                .tracker = Some(tracker);
            streamer.finish_remote_child_placeholder(
                parent_id,
                child_task_id.to_string(),
                FamilyDrainMode::Observer,
                Ok(child_task.clone()),
                ctx,
            );
            streamer.finish_remote_child_placeholder(
                parent_id,
                child_task_id.to_string(),
                FamilyDrainMode::Observer,
                Ok(child_task.clone()),
                ctx,
            );
        });

        history_model.read(&app, |history, _| {
            let child_id = history
                .conversation_id_for_agent_id(&child_task_id.to_string())
                .expect("Observer child run id must resolve for attribution");
            assert_eq!(history.child_conversation_ids_of(&parent_id), &[child_id]);
            let child = history.conversation(&child_id).unwrap();
            assert_eq!(child.agent_name(), Some("Research observer mapping"));
            assert_eq!(child.parent_conversation_id(), Some(parent_id));
            assert!(child.is_remote_child());
            assert!(!child.is_viewing_shared_session());
        });
    });
}

#[test]
fn primary_placeholder_still_created_for_out_of_band_local_children() {
    // A LOCAL child observed on this process's own (Primary) family stream
    // was not necessarily launched by this process: it may have been
    // created out-of-band (CLI/API) and executed on a different device,
    // with no in-band conversation here.
    use crate::ai::ambient_agents::ExecutionLocation;

    App::test((), |mut app| async move {
        initialize_settings_for_tests(&mut app);
        let (sender, _receiver) = std::sync::mpsc::sync_channel::<ModelEvent>(16);
        let mut resources = GlobalResourceHandles::mock(&mut app);
        resources.model_event_sender = Some(sender);
        app.add_singleton_model(|_| GlobalResourceHandlesProvider::new(resources));

        let history_model =
            app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));
        let parent_task_id = make_parent_task_id_for_test(0x38);
        let child_task_id = make_parent_task_id_for_test(0x39);
        let mut parent = AIConversation::new(false, false);
        parent.set_task_id(parent_task_id);
        let parent_id = parent.id();
        let terminal_view_id = warpui::EntityId::new();
        history_model.update(&mut app, |history, ctx| {
            history.restore_conversations(terminal_view_id, vec![parent], ctx);
        });

        let ai_client: Arc<dyn AIClient> = Arc::new(MockAIClient::new());
        let server_api = ServerApiProvider::new_for_test().get();
        let streamer = app.add_singleton_model(|ctx| {
            OrchestrationEventStreamer::new_with_clients_for_test(ai_client, server_api, ctx)
        });

        let mut child_task = make_ambient_task_with_task_id(child_task_id, Some(1));
        child_task.execution_location = Some(ExecutionLocation::Local);
        streamer.update(&mut app, |streamer, ctx| {
            streamer.finish_remote_child_placeholder(
                parent_id,
                child_task_id.to_string(),
                FamilyDrainMode::Primary,
                Ok(child_task),
                ctx,
            );
        });

        history_model.read(&app, |history, _| {
            let child_id = history
                .conversation_id_for_agent_id(&child_task_id.to_string())
                .expect("an out-of-band LOCAL child must still get a placeholder on Primary");
            assert!(history.conversation(&child_id).unwrap().is_remote_child());
        });
    });
}

#[test]
fn local_oz_launch_indexes_run_id_before_child_agent_started_sse() {
    use crate::ai::blocklist::{StartAgentRequestId, finish_local_oz_child_conversation};

    App::test((), |mut app| async move {
        initialize_settings_for_tests(&mut app);
        let (sender, _receiver) = std::sync::mpsc::sync_channel::<ModelEvent>(16);
        let mut resources = GlobalResourceHandles::mock(&mut app);
        resources.model_event_sender = Some(sender);
        app.add_singleton_model(|_| GlobalResourceHandlesProvider::new(resources));

        let history_model =
            app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));
        let parent_task_id = make_parent_task_id_for_test(0x30);
        let child_task_id = make_parent_task_id_for_test(0x31);
        let mut parent = AIConversation::new(false, false);
        parent.set_task_id(parent_task_id);
        let parent_id = parent.id();
        let terminal_view_id = warpui::EntityId::new();
        history_model.update(&mut app, |history, ctx| {
            history.restore_conversations(terminal_view_id, vec![parent], ctx);
        });

        let local_child_id = history_model.update(&mut app, |history, ctx| {
            history.start_new_child_conversation(
                terminal_view_id,
                "local-child".to_string(),
                parent_id,
                Some(Harness::Oz),
                false,
                ctx,
            )
        });
        // Drives the same helper `launch_local_no_harness_child` calls in
        // production, so a regression there fails this test.
        app.update(|ctx| {
            finish_local_oz_child_conversation(
                local_child_id,
                terminal_view_id,
                child_task_id,
                StartAgentRequestId::from_raw_for_test(0),
                ctx,
            );
        });

        history_model.read(&app, |history, _| {
            assert_eq!(
                history.conversation_id_for_agent_id(&child_task_id.to_string()),
                Some(local_child_id),
                "run id must resolve immediately after the local launch"
            );
        });

        let ai_client: Arc<dyn AIClient> = Arc::new(MockAIClient::new());
        let server_api = ServerApiProvider::new_for_test().get();
        let streamer = app.add_singleton_model(|ctx| {
            OrchestrationEventStreamer::new_with_clients_for_test(ai_client, server_api, ctx)
        });
        let child_task = make_ambient_task_with_task_id(child_task_id, Some(1));
        streamer.update(&mut app, |streamer, ctx| {
            streamer.finish_remote_child_placeholder(
                parent_id,
                child_task_id.to_string(),
                FamilyDrainMode::Primary,
                Ok(child_task),
                ctx,
            );
        });

        history_model.read(&app, |history, _| {
            assert_eq!(
                history.child_conversation_ids_of(&parent_id),
                &[local_child_id],
                "a late child_agent_started must not add a second child conversation"
            );
            assert!(
                !history
                    .conversation(&local_child_id)
                    .unwrap()
                    .is_remote_child()
            );
        });
    });
}

#[test]
fn sse_placeholder_then_local_launch_converges_on_one_conversation() {
    // The reverse race: the SSE `child_agent_started` placeholder fetch
    // resolves before the local Oz launch creates its own conversation.
    use crate::ai::ambient_agents::ExecutionLocation;
    use crate::ai::blocklist::{StartAgentRequestId, finish_local_oz_child_conversation};

    App::test((), |mut app| async move {
        initialize_settings_for_tests(&mut app);
        let (sender, _receiver) = std::sync::mpsc::sync_channel::<ModelEvent>(16);
        let mut resources = GlobalResourceHandles::mock(&mut app);
        resources.model_event_sender = Some(sender);
        app.add_singleton_model(|_| GlobalResourceHandlesProvider::new(resources));

        let history_model =
            app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));
        let parent_task_id = make_parent_task_id_for_test(0x32);
        let child_task_id = make_parent_task_id_for_test(0x33);
        let mut parent = AIConversation::new(false, false);
        parent.set_task_id(parent_task_id);
        let parent_id = parent.id();
        let terminal_view_id = warpui::EntityId::new();
        history_model.update(&mut app, |history, ctx| {
            history.restore_conversations(terminal_view_id, vec![parent], ctx);
        });

        let ai_client: Arc<dyn AIClient> = Arc::new(MockAIClient::new());
        let server_api = ServerApiProvider::new_for_test().get();
        let streamer = app.add_singleton_model(|ctx| {
            OrchestrationEventStreamer::new_with_clients_for_test(ai_client, server_api, ctx)
        });

        let mut child_task = make_ambient_task_with_task_id(child_task_id, Some(1));
        child_task.execution_location = Some(ExecutionLocation::Local);
        streamer.update(&mut app, |streamer, ctx| {
            streamer.finish_remote_child_placeholder(
                parent_id,
                child_task_id.to_string(),
                FamilyDrainMode::Primary,
                Ok(child_task),
                ctx,
            );
        });

        let placeholder_id = history_model.read(&app, |history, _| {
            history
                .conversation_id_for_agent_id(&child_task_id.to_string())
                .expect("the SSE placeholder must materialize before the local launch completes")
        });

        // The local Oz launch completes afterwards: its own conversation is
        // created first, then `finish_local_oz_child_conversation` claims
        // the run id, which discards the stale placeholder through the
        // centralized guard in `assign_run_id_for_conversation`.
        let local_child_id = history_model.update(&mut app, |history, ctx| {
            history.start_new_child_conversation(
                terminal_view_id,
                "local-child".to_string(),
                parent_id,
                Some(Harness::Oz),
                false,
                ctx,
            )
        });
        app.update(|ctx| {
            finish_local_oz_child_conversation(
                local_child_id,
                terminal_view_id,
                child_task_id,
                StartAgentRequestId::from_raw_for_test(1),
                ctx,
            );
        });

        history_model.read(&app, |history, _| {
            assert_eq!(
                history.child_conversation_ids_of(&parent_id),
                &[local_child_id],
                "exactly one child conversation must remain after the local launch reclaims the run id"
            );
            assert!(history.conversation(&placeholder_id).is_none());
        });
    });
}

#[test]
fn sse_backoff_zero_failures_uses_first_step() {
    // Defensive: 0 failures should still return a valid backoff.
    assert_eq!(
        agent_event_backoff(0, DEFAULT_AGENT_EVENT_RECONNECT_BACKOFF_STEPS),
        Duration::from_secs(1)
    );
}

#[test]
fn threshold_not_exceeded_below_limit() {
    assert!(!agent_event_failures_exceeded_threshold(0, 5));
    assert!(!agent_event_failures_exceeded_threshold(1, 5));
    assert!(!agent_event_failures_exceeded_threshold(4, 5));
}

#[test]
fn threshold_exceeded_at_and_above_limit() {
    assert!(agent_event_failures_exceeded_threshold(5, 5));
    assert!(agent_event_failures_exceeded_threshold(6, 5));
    assert!(agent_event_failures_exceeded_threshold(100, 5));
}

fn make_run_event(event_type: &str, run_id: &str, ref_id: Option<&str>) -> AgentRunEvent {
    serde_json::from_value(serde_json::json!({
        "event_type": event_type,
        "run_id": run_id,
        "ref_id": ref_id,
        "occurred_at": "2026-01-01T00:00:00Z",
        "sequence": 1
    }))
    .unwrap()
}

fn make_seq_event(
    event_type: &str,
    run_id: &str,
    ref_id: Option<&str>,
    sequence: i64,
) -> AgentRunEvent {
    AgentRunEvent {
        sequence,
        ..make_run_event(event_type, run_id, ref_id)
    }
}

#[test]
fn convert_lifecycle_events_includes_run_blocked() {
    let events = vec![make_run_event("run_blocked", "child-run", None)];
    let result = convert_lifecycle_events(&events, "self-run");
    assert_eq!(result.len(), 1);
    let event = &result[0];
    let Some(api::agent_event::Event::LifecycleEvent(lifecycle)) = &event.event else {
        panic!("expected lifecycle event");
    };
    let Some(api::agent_event::lifecycle_event::Detail::Blocked(blocked)) = &lifecycle.detail
    else {
        panic!("expected blocked detail");
    };
    assert!(blocked.blocked_action.is_empty());
}

#[test]
fn convert_lifecycle_events_maps_typed_context() {
    for (kind, expected) in [
        (
            AgentRunEventKind::Failed {
                reason: Some("environment_setup_failed".into()),
                error_message: Some("Repository unavailable".into()),
            },
            Detail::Failed(Failed {
                reason: "environment_setup_failed".into(),
                error_message: "Repository unavailable".into(),
            }),
        ),
        (
            AgentRunEventKind::Errored {
                reason: Some("internal_error".into()),
                error_message: Some("Child process failed".into()),
            },
            Detail::Errored(Errored {
                stage: String::new(),
                reason: "internal_error".into(),
                error_message: "Child process failed".into(),
            }),
        ),
        (
            AgentRunEventKind::Blocked {
                blocked_action: Some("Approval required".into()),
            },
            Detail::Blocked(Blocked {
                blocked_action: "Approval required".into(),
            }),
        ),
        (
            AgentRunEventKind::Cancelled {
                reason: Some("Requester cancelled".into()),
            },
            Detail::Cancelled(Cancelled {
                reason: "Requester cancelled".into(),
            }),
        ),
    ] {
        let events = [AgentRunEvent {
            kind,
            run_id: "child-run".into(),
            ref_id: None,
            execution_id: None,
            occurred_at: "2026-01-01T00:00:00Z".into(),
            sequence: 1,
        }];
        let result = convert_lifecycle_events(&events, "self-run");
        assert_eq!(result.len(), 1);
        let Some(api::agent_event::Event::LifecycleEvent(lifecycle)) = &result[0].event else {
            panic!("expected lifecycle event");
        };
        assert_eq!(lifecycle.detail.as_ref(), Some(&expected));
    }
}

#[test]
fn convert_lifecycle_events_errored_without_detail_has_no_diagnosis() {
    let events = vec![make_run_event(
        "run_errored",
        "child-run",
        Some("legacy-ref"),
    )];
    let result = convert_lifecycle_events(&events, "self-run");
    assert_eq!(result.len(), 1);
    let Some(api::agent_event::Event::LifecycleEvent(lifecycle)) = &result[0].event else {
        panic!("expected lifecycle event");
    };
    let Some(api::agent_event::lifecycle_event::Detail::Errored(errored)) = &lifecycle.detail
    else {
        panic!("expected errored detail");
    };
    assert!(errored.reason.is_empty());
    assert!(errored.stage.is_empty());
    assert!(errored.error_message.is_empty());
}

#[test]
fn convert_lifecycle_events_filters_self_run_blocked() {
    let events = vec![make_run_event("run_blocked", "self-run", None)];
    let result = convert_lifecycle_events(&events, "self-run");
    assert!(result.is_empty());
}

#[test]
fn convert_lifecycle_events_maps_run_restarted() {
    let events = vec![make_run_event("run_restarted", "child-run", None)];
    let result = convert_lifecycle_events(&events, "self-run");
    assert_eq!(result.len(), 1);
    let event = &result[0];
    let Some(api::agent_event::Event::LifecycleEvent(lifecycle)) = &event.event else {
        panic!("expected lifecycle event");
    };
    assert!(matches!(
        lifecycle.detail,
        Some(api::agent_event::lifecycle_event::Detail::InProgress(..))
    ));
}

#[test]
fn ai_conversation_new_restored_preserves_last_event_sequence() {
    // Guards against regressions that drop the field when wiring the restore
    // path: a conversation restored with `last_event_sequence: Some(N)`
    // should expose it via `conversation.last_event_sequence()`.
    use ai_types::AIConversationId;
    use persistence::model::AgentConversationData;

    use crate::ai::agent::conversation::AIConversation;

    let task = api::Task {
        id: "root".to_string(),
        messages: vec![api::Message {
            fetched_memories: vec![],
            id: "m1".to_string(),
            task_id: "root".to_string(),
            server_message_data: String::new(),
            citations: vec![],
            message: Some(api::message::Message::AgentOutput(
                api::message::AgentOutput {
                    text: "hi".to_string(),
                },
            )),
            request_id: String::new(),
            timestamp: None,
        }],
        dependencies: None,
        description: String::new(),
        summary: String::new(),
        server_data: String::new(),
    };
    let data = AgentConversationData {
        server_conversation_token: None,
        conversation_usage_metadata: None,
        reverted_action_ids: None,
        forked_from_server_conversation_token: None,
        artifacts_json: None,
        parent_agent_id: None,
        agent_name: None,
        orchestration_harness_type: None,
        parent_conversation_id: None,
        is_remote_child: false,
        root_task_is_optimistic: None,
        run_id: None,
        autoexecute_override: None,
        last_event_sequence: Some(42),
        pinned: false,
        use_warp_credits_instead_of_chatgpt: false,
    };
    let conversation =
        AIConversation::new_restored(AIConversationId::new(), vec![task], Some(data))
            .expect("should restore");
    assert_eq!(conversation.last_event_sequence(), Some(42));
}

// ---- Helpers for App-based poller tests ----

fn make_ambient_task_with_children(
    children: Vec<String>,
) -> crate::ai::ambient_agents::AmbientAgentTask {
    let mut task = make_ambient_task_with_event_seq(None);
    task.children = children;
    task
}

fn make_ambient_task_with_event_seq(
    last_event_sequence: Option<i64>,
) -> crate::ai::ambient_agents::AmbientAgentTask {
    use chrono::Utc;
    crate::ai::ambient_agents::AmbientAgentTask {
        task_id: "550e8400-e29b-41d4-a716-446655440000".parse().unwrap(),
        parent_run_id: None,
        title: "test".to_string(),
        state: crate::ai::ambient_agents::AmbientAgentTaskState::Succeeded,
        prompt: "prompt".to_string(),
        created_at: Utc::now(),
        started_at: Some(Utc::now()),
        updated_at: Utc::now(),
        run_time: Some("PT1S".parse().unwrap()),
        status_message: None,
        source: None,
        execution_location: None,
        session_id: None,
        session_link: None,
        creator: None,
        executor: None,
        conversation_id: None,
        request_usage: None,
        agent_config_snapshot: None,
        artifacts: vec![],
        is_sandbox_running: false,
        last_event_sequence,
        children: vec![],
        debug_agent_available: false,
        scope: None,
    }
}

fn make_ambient_task_with_task_id(
    task_id: AmbientAgentTaskId,
    last_event_sequence: Option<i64>,
) -> crate::ai::ambient_agents::AmbientAgentTask {
    let mut task = make_ambient_task_with_event_seq(last_event_sequence);
    task.task_id = task_id;
    task
}

fn make_server_metadata_with_harness(
    harness: AIAgentHarness,
) -> crate::ai::agent::conversation::ServerAIConversationMetadata {
    use chrono::Utc;
    use cloud_objects::cloud_object::{Revision, ServerMetadata, ServerPermissions};
    use cloud_objects::ids::ServerId;
    use persistence::model::ConversationUsageMetadata;

    use crate::ai::agent::api::ServerConversationToken;

    crate::ai::agent::conversation::ServerAIConversationMetadata {
        title: "test".to_string(),
        working_directory: None,
        harness,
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
        metadata: ServerMetadata {
            uid: ServerId::default(),
            revision: Revision::now(),
            metadata_last_updated_ts: Utc::now().into(),
            trashed_ts: None,
            folder_id: None,
            is_welcome_object: false,
            creator_uid: None,
            last_editor_uid: None,
            current_editor_uid: None,
        },
        permissions: ServerPermissions::mock_personal(),
        creator: None,
        ambient_agent_task_id: None,
        server_conversation_token: ServerConversationToken::new("server-token".to_string()),
        artifacts: vec![],
    }
}

#[test]
fn repeated_harness_fetch_attempts_share_one_in_flight_request() {
    App::test((), |mut app| async move {
        let history_model =
            app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));
        let run_id = "550e8400-e29b-41d4-a716-446655440620";
        let mut conversation = AIConversation::new(false, false);
        conversation.set_run_id(run_id.to_string());
        let conversation_id = conversation.id();
        history_model.update(&mut app, |history, ctx| {
            history.restore_conversations(warpui::EntityId::new(), vec![conversation], ctx);
        });

        let mut mock = MockAIClient::new();
        mock.expect_get_ambient_agent_task()
            .times(1)
            .returning(|_| Err(anyhow::anyhow!("fetch observed")));
        let ai_client: Arc<dyn AIClient> = Arc::new(mock);
        let server_api = ServerApiProvider::new_for_test().get();
        let streamer = app.add_singleton_model(|ctx| {
            OrchestrationEventStreamer::new_with_clients_for_test(ai_client, server_api, ctx)
        });

        streamer.update(&mut app, |streamer, ctx| {
            streamer.spawn_task_harness_fetch_if_needed(conversation_id, ctx);
            streamer.spawn_task_harness_fetch_if_needed(conversation_id, ctx);
        });
        for _ in 0..3 {
            futures_lite::future::yield_now().await;
        }
    });
}

#[test]
fn dormant_local_claude_child_skips_generic_sse_but_allows_wake_listener() {
    use std::sync::Arc;

    use warpui::App;

    use crate::ai::agent::conversation::{AIConversation, ConversationStatus};
    use crate::server::server_api::ServerApiProvider;
    use crate::server::server_api::ai::MockAIClient;

    App::test((), |mut app| async move {
        let history_model =
            app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));

        let parent_id = AIConversation::new(false, false).id();
        let mut conversation = AIConversation::new(false, false);
        let run_id = "550e8400-e29b-41d4-a716-446655440610".to_string();
        conversation.set_run_id(run_id.clone());
        conversation.set_parent_conversation_id(parent_id);
        conversation.set_server_metadata(make_server_metadata_with_harness(
            AIAgentHarness::ClaudeCode,
        ));
        let conversation_id = conversation.id();
        let terminal_view_id = warpui::EntityId::new();
        history_model.update(&mut app, |model, ctx| {
            model.restore_conversations(terminal_view_id, vec![conversation], ctx);
            model.update_conversation_status(
                terminal_view_id,
                conversation_id,
                ConversationStatus::Success,
                ctx,
            );
        });

        let mock = MockAIClient::new();
        let ai_client: Arc<dyn AIClient> = Arc::new(mock);
        let server_api = ServerApiProvider::new_for_test().get();

        let streamer = app.add_singleton_model(|ctx| {
            OrchestrationEventStreamer::new_with_clients_for_test(ai_client, server_api, ctx)
        });

        streamer.update(&mut app, |me, _| {
            let stream = me.streams.entry(conversation_id).or_default();
            stream.consumers.insert(warpui::EntityId::new());
            stream.watched_run_ids.insert(run_id);
        });

        streamer.read(&app, |me, ctx| {
            assert!(
                !me.is_eligible(conversation_id, ctx),
                "generic SSE must stay closed for dormant local Claude children"
            );
            assert!(
                me.is_dormant_claude_wake_listener_eligible(conversation_id, ctx),
                "wake-only listener should open for dormant local Claude children"
            );
        });
    });
}

#[test]
fn persist_event_cursor_keeps_the_max_sequence_and_updates_history_model() {
    use std::sync::Arc;

    use ai_types::AIConversationId;
    use warpui::App;

    use crate::ai::agent::conversation::AIConversation;
    use crate::persistence::ModelEvent;
    use crate::server::server_api::ServerApiProvider;
    use crate::server::server_api::ai::MockAIClient;
    use crate::test_util::settings::initialize_settings_for_tests;
    use crate::{GlobalResourceHandles, GlobalResourceHandlesProvider};

    App::test((), |mut app| async move {
        initialize_settings_for_tests(&mut app);
        let (sender, receiver) = std::sync::mpsc::sync_channel::<ModelEvent>(4);
        let mut global_resource_handles = GlobalResourceHandles::mock(&mut app);
        global_resource_handles.model_event_sender = Some(sender);
        app.add_singleton_model(|_| GlobalResourceHandlesProvider::new(global_resource_handles));

        let history_model =
            app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));

        let run_id = "550e8400-e29b-41d4-a716-446655440201".to_string();
        let mut conversation = AIConversation::new(false, false);
        conversation.set_run_id(run_id.clone());
        let conversation_id: AIConversationId = conversation.id();
        let terminal_view_id = warpui::EntityId::new();
        history_model.update(&mut app, |model, ctx| {
            model.restore_conversations(terminal_view_id, vec![conversation], ctx);
        });

        let mut mock = MockAIClient::new();
        mock.expect_update_event_sequence_on_server()
            .with(eq(run_id.clone()), eq(42))
            .times(1)
            .returning(|_, _| Ok(()));
        let ai_client: Arc<dyn AIClient> = Arc::new(mock);
        let server_api = ServerApiProvider::new_for_test().get();

        let streamer = app.add_singleton_model(|ctx| {
            OrchestrationEventStreamer::new_with_clients_for_test(ai_client, server_api, ctx)
        });

        streamer.update(&mut app, |me, ctx| {
            me.streams.entry(conversation_id).or_default().event_cursor = 42;
            me.persist_event_cursor(conversation_id, 17, ctx);
        });

        streamer.read(&app, |me, _| {
            assert_eq!(
                me.streams
                    .get(&conversation_id)
                    .map(|stream| stream.event_cursor),
                Some(42)
            );
        });
        history_model.read(&app, |model, _| {
            assert_eq!(
                model
                    .conversation(&conversation_id)
                    .and_then(|conversation| conversation.last_event_sequence()),
                Some(42)
            );
        });

        let _ = receiver.recv_timeout(std::time::Duration::from_secs(1));
    });
}

#[test]
fn wake_ready_does_not_advance_cursor_before_wake_preparation() {
    use std::sync::Arc;

    use warpui::App;

    use crate::ai::agent::conversation::AIConversation;
    use crate::ai::agent_events::AgentMessageEventMetadata;
    use crate::server::server_api::ServerApiProvider;
    use crate::server::server_api::ai::{AIClient, MockAIClient};

    App::test((), |mut app| async move {
        let history_model =
            app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));

        let mut conversation = AIConversation::new(false, false);
        conversation.set_last_event_sequence(17);
        let conversation_id = conversation.id();
        let terminal_view_id = warpui::EntityId::new();
        history_model.update(&mut app, |model, ctx| {
            model.restore_conversations(terminal_view_id, vec![conversation], ctx);
        });

        let mock = MockAIClient::new();
        let ai_client: Arc<dyn AIClient> = Arc::new(mock);
        let server_api = ServerApiProvider::new_for_test().get();

        let streamer = app.add_singleton_model(|ctx| {
            OrchestrationEventStreamer::new_with_clients_for_test(ai_client, server_api, ctx)
        });

        streamer.update(&mut app, |me, ctx| {
            me.streams.entry(conversation_id).or_default().event_cursor = 17;
            me.finish_dormant_claude_wake_listener(
                conversation_id,
                1,
                Ok(Some(AgentMessageEventMetadata {
                    sequence: 42,
                    message_id: "message-123".to_string(),
                    occurred_at: "2026-01-01T00:00:01Z".to_string(),
                })),
                ctx,
            );
        });

        streamer.read(&app, |me, _| {
            assert_eq!(
                me.streams
                    .get(&conversation_id)
                    .map(|stream| stream.event_cursor),
                Some(17)
            );
        });
        history_model.read(&app, |model, _| {
            assert_eq!(
                model
                    .conversation(&conversation_id)
                    .and_then(|conversation| conversation.last_event_sequence()),
                Some(17)
            );
        });
    });
}

#[test]
fn dormant_local_claude_child_uses_task_harness_when_server_metadata_missing() {
    use std::sync::Arc;

    use warp_cli::agent::Harness;
    use warpui::App;

    use crate::ai::agent::conversation::{AIConversation, ConversationStatus};
    use crate::server::server_api::ServerApiProvider;
    use crate::server::server_api::ai::MockAIClient;

    App::test((), |mut app| async move {
        let history_model =
            app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));

        let parent_id = AIConversation::new(false, false).id();
        let mut conversation = AIConversation::new(false, false);
        let run_id = "550e8400-e29b-41d4-a716-446655440611".to_string();
        conversation.set_run_id(run_id.clone());
        conversation.set_parent_conversation_id(parent_id);
        let conversation_id = conversation.id();
        let terminal_view_id = warpui::EntityId::new();
        history_model.update(&mut app, |model, ctx| {
            model.restore_conversations(terminal_view_id, vec![conversation], ctx);
            model.update_conversation_status(
                terminal_view_id,
                conversation_id,
                ConversationStatus::Success,
                ctx,
            );
        });

        let mock = MockAIClient::new();
        let ai_client: Arc<dyn AIClient> = Arc::new(mock);
        let server_api = ServerApiProvider::new_for_test().get();

        let streamer = app.add_singleton_model(|ctx| {
            OrchestrationEventStreamer::new_with_clients_for_test(ai_client, server_api, ctx)
        });

        streamer.update(&mut app, |me, _| {
            let stream = me.streams.entry(conversation_id).or_default();
            stream.consumers.insert(warpui::EntityId::new());
            stream.watched_run_ids.insert(run_id);
        });

        streamer.read(&app, |me, ctx| {
            assert!(
                me.is_eligible(conversation_id, ctx),
                "generic SSE should remain eligible before the task harness is known"
            );
            assert!(
                !me.is_dormant_claude_wake_listener_eligible(conversation_id, ctx),
                "wake-only listener should wait until the task harness identifies Claude"
            );
        });

        streamer.update(&mut app, |me, _| {
            me.streams
                .get_mut(&conversation_id)
                .expect("stream exists")
                .harness = Some(Harness::Claude);
        });

        streamer.read(&app, |me, ctx| {
            assert!(
                !me.is_eligible(conversation_id, ctx),
                "generic SSE must close after task metadata identifies a dormant local Claude child"
            );
            assert!(
                me.is_dormant_claude_wake_listener_eligible(conversation_id, ctx),
                "wake-only listener should open based on cached task harness even without server metadata"
            );
        });
    });
}
#[tokio::test]
async fn dormant_claude_wake_consumer_stops_on_first_target_event() {
    let mut consumer = DormantClaudeWakeConsumer::new("target-run".to_string());

    let ignored_event = AgentRunEvent {
        kind: AgentRunEventKind::NewMessage,
        run_id: "other-run".to_string(),
        ref_id: Some("message-1".to_string()),
        execution_id: None,
        occurred_at: "2026-01-01T00:00:00Z".to_string(),
        sequence: 7,
    };
    assert_eq!(
        consumer.on_event(ignored_event).await.unwrap(),
        AgentEventConsumerControlFlow::Continue
    );
    assert_eq!(consumer.wake_message, None);

    let ignored_same_run_lifecycle = AgentRunEvent {
        kind: AgentRunEventKind::LegacyRestarted,
        run_id: "target-run".to_string(),
        ref_id: None,
        execution_id: None,
        occurred_at: "2026-01-01T00:00:00Z".to_string(),
        sequence: 7,
    };
    assert_eq!(
        consumer.on_event(ignored_same_run_lifecycle).await.unwrap(),
        AgentEventConsumerControlFlow::Continue
    );
    assert_eq!(consumer.wake_message, None);

    // The wake consumer uses the default no-op cursor persistence hook; it
    // should not persist SQLite or server cursors while waiting to wake Claude.
    consumer.persist_cursor(7).await.unwrap();

    let target_event = AgentRunEvent {
        kind: AgentRunEventKind::NewMessage,
        run_id: "target-run".to_string(),
        ref_id: Some("message-2".to_string()),
        execution_id: None,
        occurred_at: "2026-01-01T00:00:01Z".to_string(),
        sequence: 8,
    };
    assert_eq!(
        consumer.on_event(target_event).await.unwrap(),
        AgentEventConsumerControlFlow::Stop
    );
    let wake_message = consumer.wake_message.expect("wake message");
    assert_eq!(wake_message.sequence, 8);
    assert_eq!(wake_message.message_id, "message-2");
    assert_eq!(wake_message.occurred_at, "2026-01-01T00:00:01Z");
}

#[test]
fn restored_conversations_initialize_v2_streaming_state() {
    use std::sync::Arc;

    use warpui::App;

    use crate::ai::agent::conversation::AIConversation;
    use crate::server::server_api::ServerApiProvider;
    use crate::server::server_api::ai::MockAIClient;

    App::test((), |mut app| async move {
        let history_model =
            app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));

        let mut conversation = AIConversation::new(false, false);
        conversation.set_run_id("550e8400-e29b-41d4-a716-446655440500".to_string());
        let conversation_id = conversation.id();
        let terminal_view_id = warpui::EntityId::new();
        history_model.update(&mut app, |model, ctx| {
            model.restore_conversations(terminal_view_id, vec![conversation], ctx);
        });

        let mock = MockAIClient::new();
        let ai_client: Arc<dyn AIClient> = Arc::new(mock);
        let server_api = ServerApiProvider::new_for_test().get();

        let streamer = app.add_singleton_model(|ctx| {
            OrchestrationEventStreamer::new_with_clients_for_test(ai_client, server_api, ctx)
        });

        streamer.update(&mut app, |me, ctx| {
            me.on_restored_conversations(vec![conversation_id], ctx);
        });

        streamer.read(&app, |me, _| {
            assert!(
                me.streams.contains_key(&conversation_id),
                "restore should initialize stream state"
            );
        });
    });
}

#[test]
fn build_pending_events_preserves_message_payload() {
    let pending = build_pending_events(
        vec![ReceivedMessageInput {
            message_id: "message-123".to_string(),
            sender_agent_id: "sender-agent".to_string(),
            addresses: vec!["recipient-agent".to_string()],
            subject: "subject".to_string(),
            message_body: "body".to_string(),
        }],
        vec![],
    );

    assert_eq!(pending.len(), 1);
    let detail = &pending[0].detail;
    let PendingEventDetail::Message { message_id, .. } = detail else {
        panic!("expected pending message event");
    };
    assert_eq!(message_id, "message-123");
}

#[tokio::test]
async fn sse_forwarding_consumer_skips_message_hydration_when_disabled() {
    use futures::StreamExt;

    let (tx, mut rx) = futures::channel::mpsc::unbounded();
    let mut ai_client = crate::server::server_api::ai::MockAIClient::new();
    ai_client.expect_read_agent_message().times(0);
    let ai_client: Arc<dyn AIClient> = Arc::new(ai_client);
    let hydrator = MessageHydrator::new(ai_client);
    let mut consumer = SseForwardingConsumer {
        tx,
        self_run_id: "child-run".to_string(),
        hydrator,
        hydrate_new_messages: false,
    };
    let event = make_run_event("new_message", "child-run", Some("message-123"));

    consumer.on_event(event).await.unwrap();

    let item = rx.next().await.expect("expected forwarded event");
    assert_eq!(item.event.ref_id.as_deref(), Some("message-123"));
    assert!(item.fetched_message.is_none());
}
#[test]
fn finish_restore_fetch_uses_server_cursor_when_sqlite_is_absent() {
    use std::sync::Arc;

    use warpui::App;

    use crate::ai::agent::conversation::AIConversation;
    use crate::server::server_api::ServerApiProvider;
    use crate::server::server_api::ai::MockAIClient;

    App::test((), |mut app| async move {
        let history_model =
            app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));

        // Restore a conversation with no SQLite cursor (`last_event_sequence:
        // None`). After the server fetch completes with `Some(42)` we expect
        // the in-memory cursor to be 42 (max(0, 42)).
        let conversation = AIConversation::new(false, false);
        let conversation_id = conversation.id();
        let terminal_view_id = warpui::EntityId::new();
        history_model.update(&mut app, |model, ctx| {
            model.restore_conversations(terminal_view_id, vec![conversation], ctx);
        });

        let mock = MockAIClient::new();
        let ai_client: Arc<dyn AIClient> = Arc::new(mock);
        let server_api = ServerApiProvider::new_for_test().get();

        let poller = app.add_singleton_model(|ctx| {
            OrchestrationEventStreamer::new_with_clients_for_test(ai_client, server_api, ctx)
        });

        // Seed a stream entry as on_restored_conversations would before
        // spawning the async fetch. Without this the guard that detects
        // mid-flight conversation deletion would fire and return early.
        poller.update(&mut app, |me, _| {
            me.streams.entry(conversation_id).or_default();
        });

        let task_id: ai_types::AmbientAgentTaskId =
            "550e8400-e29b-41d4-a716-446655440000".parse().unwrap();
        poller.update(&mut app, |me, ctx| {
            me.finish_restore_fetch(
                conversation_id,
                task_id,
                /* sqlite_cursor */ 0,
                Ok(make_ambient_task_with_event_seq(Some(42))),
                ctx,
            );
        });

        poller.read(&app, |me, _| {
            assert_eq!(
                me.streams.get(&conversation_id).map(|s| s.event_cursor),
                Some(42)
            );
        });
    });
}

#[test]
fn handle_event_batch_persists_max_seq_to_history_model() {
    use std::sync::Arc;

    use ai_types::AIConversationId;
    use warpui::App;

    use crate::ai::agent::conversation::AIConversation;
    use crate::persistence::ModelEvent;
    use crate::server::server_api::ServerApiProvider;
    use crate::server::server_api::ai::MockAIClient;
    use crate::test_util::settings::initialize_settings_for_tests;
    use crate::{GlobalResourceHandles, GlobalResourceHandlesProvider};

    App::test((), |mut app| async move {
        // `update_event_sequence` calls `write_updated_conversation_state`,
        // which reads `GeneralSettings`, `AppExecutionMode`, and the global
        // resource sender. Wire all of these up so the SQLite write can run.
        initialize_settings_for_tests(&mut app);
        let (sender, receiver) = std::sync::mpsc::sync_channel::<ModelEvent>(4);
        let mut global_resource_handles = GlobalResourceHandles::mock(&mut app);
        global_resource_handles.model_event_sender = Some(sender);
        app.add_singleton_model(|_| GlobalResourceHandlesProvider::new(global_resource_handles));

        let history_model =
            app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));

        let mut conversation = AIConversation::new(false, false);
        conversation.set_run_id("550e8400-e29b-41d4-a716-446655440200".to_string());
        let conversation_id: AIConversationId = conversation.id();
        let terminal_view_id = warpui::EntityId::new();
        history_model.update(&mut app, |model, ctx| {
            model.restore_conversations(terminal_view_id, vec![conversation], ctx);
        });

        let mut mock = MockAIClient::new();
        // The fire-and-forget server PATCH should be issued; permissive Ok.
        mock.expect_update_event_sequence_on_server()
            .returning(|_, _| Ok(()));
        let ai_client: Arc<dyn AIClient> = Arc::new(mock);
        let server_api = ServerApiProvider::new_for_test().get();

        let poller = app.add_singleton_model(|ctx| {
            OrchestrationEventStreamer::new_with_clients_for_test(ai_client, server_api, ctx)
        });

        // Build a poll batch with max sequence = 42. Use an unrecognized
        // event_type so `convert_lifecycle_events` returns empty and the
        // function early-exits before touching `OrchestrationEventService`
        // (which we did not register in this test App).
        let events = vec![
            AgentRunEvent {
                kind: AgentRunEventKind::Unknown,
                run_id: "some-other-run".to_string(),
                ref_id: None,
                execution_id: None,
                occurred_at: "2026-01-01T00:00:00Z".to_string(),
                sequence: 17,
            },
            AgentRunEvent {
                kind: AgentRunEventKind::Unknown,
                run_id: "some-other-run".to_string(),
                ref_id: None,
                execution_id: None,
                occurred_at: "2026-01-01T00:00:00Z".to_string(),
                sequence: 42,
            },
        ];

        poller.update(&mut app, |me, ctx| {
            me.handle_event_batch(
                conversation_id,
                /* self_run_id */ "some-other-run",
                /* previous_cursor */ 0,
                events,
                /* messages */ vec![],
                ctx,
            );
        });

        history_model.read(&app, |model, _| {
            let last_seq = model
                .conversation(&conversation_id)
                .and_then(|c| c.last_event_sequence());
            assert_eq!(
                last_seq,
                Some(42),
                "BlocklistAIHistoryModel.update_event_sequence must be called with max_seq"
            );
        });

        // Drain at least one persistence event to confirm the SQLite write
        // path was triggered (sanity check for the side effect, not the
        // primary assertion).
        let _ = receiver.recv_timeout(std::time::Duration::from_secs(1));
    });
}

#[test]
fn handle_event_batch_drops_events_for_killed_run_ids_after_persisting_cursor() {
    App::test((), |mut app| async move {
        initialize_settings_for_tests(&mut app);
        let (sender, _receiver) = std::sync::mpsc::sync_channel::<ModelEvent>(4);
        let mut global_resource_handles = GlobalResourceHandles::mock(&mut app);
        global_resource_handles.model_event_sender = Some(sender);
        app.add_singleton_model(|_| GlobalResourceHandlesProvider::new(global_resource_handles));

        let history_model =
            app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));
        let event_service = app.add_singleton_model(|_| OrchestrationEventService::default());

        let parent_run_id = "550e8400-e29b-41d4-a716-446655440700".to_string();
        let killed_run_id = "550e8400-e29b-41d4-a716-446655440701".to_string();
        let mut parent_conversation = AIConversation::new(false, false);
        parent_conversation.set_run_id(parent_run_id.clone());
        let parent_conversation_id = parent_conversation.id();
        let terminal_view_id = warpui::EntityId::new();
        history_model.update(&mut app, |model, ctx| {
            model.restore_conversations(terminal_view_id, vec![parent_conversation], ctx);
        });

        let mut mock = MockAIClient::new();
        mock.expect_update_event_sequence_on_server()
            .returning(|_, _| Ok(()));
        let ai_client: Arc<dyn AIClient> = Arc::new(mock);
        let server_api = ServerApiProvider::new_for_test().get();

        let streamer = app.add_singleton_model(|ctx| {
            OrchestrationEventStreamer::new_with_clients_for_test(ai_client, server_api, ctx)
        });

        streamer.update(&mut app, |me, ctx| {
            me.streams.entry(parent_conversation_id).or_default();
            me.remember_killed_run_id(killed_run_id.clone());
            me.handle_event_batch(
                parent_conversation_id,
                &parent_run_id,
                0,
                vec![
                    AgentRunEvent {
                        kind: AgentRunEventKind::NewMessage,
                        run_id: killed_run_id.clone(),
                        ref_id: Some("message-from-killed-child".to_string()),
                        execution_id: None,
                        occurred_at: "2026-01-01T00:00:00Z".to_string(),
                        sequence: 17,
                    },
                    AgentRunEvent {
                        kind: AgentRunEventKind::Cancelled { reason: None },
                        run_id: killed_run_id.clone(),
                        ref_id: None,
                        execution_id: None,
                        occurred_at: "2026-01-01T00:00:01Z".to_string(),
                        sequence: 18,
                    },
                    AgentRunEvent {
                        kind: AgentRunEventKind::NewMessage,
                        run_id: killed_run_id.clone(),
                        ref_id: None,
                        execution_id: None,
                        occurred_at: "2026-01-01T00:00:02Z".to_string(),
                        sequence: 19,
                    },
                ],
                vec![
                    ReceivedMessageInput {
                        message_id: "message-from-killed-child".to_string(),
                        sender_agent_id: killed_run_id.clone(),
                        addresses: vec![parent_run_id.clone()],
                        subject: "late message".to_string(),
                        message_body: "body".to_string(),
                    },
                    ReceivedMessageInput {
                        message_id: "message-from-killed-child-without-ref".to_string(),
                        sender_agent_id: killed_run_id.clone(),
                        addresses: vec![parent_run_id.clone()],
                        subject: "late message without ref".to_string(),
                        message_body: "body".to_string(),
                    },
                ],
                ctx,
            );
        });

        event_service.read(&app, |service, _| {
            assert!(
                !service.has_pending_events(parent_conversation_id),
                "late events from killed run IDs must not be enqueued"
            );
        });
        history_model.read(&app, |model, _| {
            let last_seq = model
                .conversation(&parent_conversation_id)
                .and_then(|conversation| conversation.last_event_sequence());
            assert_eq!(
                last_seq,
                Some(19),
                "cursor must still advance so dropped killed-run events are not replayed"
            );
        });
    });
}

#[test]
fn killed_run_ids_are_bounded() {
    App::test((), |mut app| async move {
        app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));
        let mock = MockAIClient::new();
        let ai_client: Arc<dyn AIClient> = Arc::new(mock);
        let server_api = ServerApiProvider::new_for_test().get();
        let streamer = app.add_singleton_model(|ctx| {
            OrchestrationEventStreamer::new_with_clients_for_test(ai_client, server_api, ctx)
        });

        streamer.update(&mut app, |me, _| {
            for index in 0..=MAX_KILLED_RUN_IDS {
                me.remember_killed_run_id(format!("killed-run-{index}"));
            }
        });

        streamer.read(&app, |me, _| {
            assert_eq!(me.killed_run_ids.len(), MAX_KILLED_RUN_IDS);
            assert!(!me.killed_run_ids.contains("killed-run-0"));
            assert!(me.killed_run_ids.contains("killed-run-1"));
            assert!(
                me.killed_run_ids
                    .contains(&format!("killed-run-{MAX_KILLED_RUN_IDS}"))
            );
        });
    });
}

#[test]
fn finish_restore_fetch_no_ops_when_conversation_deleted_mid_flight() {
    // If the conversation is removed while the async fetch is in-flight, the
    // RemoveConversation handler removes the streams entry. finish_restore_fetch
    // uses the missing entry as a sentinel and must not re-populate
    // streamer state for the deleted conversation.
    use std::sync::Arc;

    use warpui::App;

    use crate::ai::agent::conversation::AIConversation;
    use crate::server::server_api::ServerApiProvider;
    use crate::server::server_api::ai::MockAIClient;

    App::test((), |mut app| async move {
        let history_model =
            app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));

        let mut conversation = AIConversation::new(false, false);
        conversation.set_run_id("550e8400-e29b-41d4-a716-446655440300".to_string());
        let conversation_id = conversation.id();
        let terminal_view_id = warpui::EntityId::new();
        history_model.update(&mut app, |model, ctx| {
            model.restore_conversations(terminal_view_id, vec![conversation], ctx);
        });

        let mock = MockAIClient::new();
        let ai_client: Arc<dyn AIClient> = Arc::new(mock);
        let server_api = ServerApiProvider::new_for_test().get();

        let poller = app.add_singleton_model(|ctx| {
            OrchestrationEventStreamer::new_with_clients_for_test(ai_client, server_api, ctx)
        });

        // Seed a stream entry as on_restored_conversations would.
        poller.update(&mut app, |me, _| {
            me.streams.entry(conversation_id).or_default();
        });

        // Simulate the RemoveConversation handler firing while the fetch is
        // in-flight: it drops the conversation's streamer state.
        poller.update(&mut app, |me, _| {
            me.streams.remove(&conversation_id);
        });

        // The in-flight fetch now completes — with children.
        let task_id: ai_types::AmbientAgentTaskId =
            "550e8400-e29b-41d4-a716-446655440000".parse().unwrap();
        poller.update(&mut app, |me, ctx| {
            me.finish_restore_fetch(
                conversation_id,
                task_id,
                /* sqlite_cursor */ 0,
                Ok(make_ambient_task_with_children(vec![
                    "child-run-1".to_string(),
                ])),
                ctx,
            );
        });

        poller.read(&app, |me, _| {
            assert!(
                !me.streams.contains_key(&conversation_id),
                "streamer state must not be repopulated for a deleted conversation"
            );
        });
    });
}

#[test]
fn finish_restore_fetch_err_does_not_resurrect_deleted_conversation() {
    // Mirror image of `finish_restore_fetch_no_ops_when_conversation_deleted_mid_flight`
    // but for the Err arm: a transient fetch failure on a conversation that
    // was just removed must not resurrect a streams entry (which would then
    // defeat the deletion sentinel inside the retry timer and cause an
    // indefinite retry loop).
    use std::sync::Arc;

    use warpui::App;

    use crate::ai::agent::conversation::AIConversation;
    use crate::server::server_api::ServerApiProvider;
    use crate::server::server_api::ai::MockAIClient;

    App::test((), |mut app| async move {
        let history_model =
            app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));

        let mut conversation = AIConversation::new(false, false);
        conversation.set_run_id("550e8400-e29b-41d4-a716-446655440500".to_string());
        let conversation_id = conversation.id();
        let terminal_view_id = warpui::EntityId::new();
        history_model.update(&mut app, |model, ctx| {
            model.restore_conversations(terminal_view_id, vec![conversation], ctx);
        });

        let mock = MockAIClient::new();
        let ai_client: Arc<dyn AIClient> = Arc::new(mock);
        let server_api = ServerApiProvider::new_for_test().get();

        let poller = app.add_singleton_model(|ctx| {
            OrchestrationEventStreamer::new_with_clients_for_test(ai_client, server_api, ctx)
        });

        // Seed the entry as on_restored_conversations would, then drop it
        // (simulates the RemoveConversation handler firing while the fetch
        // is in-flight).
        poller.update(&mut app, |me, _| {
            me.streams.entry(conversation_id).or_default();
            me.streams.remove(&conversation_id);
        });

        // The in-flight fetch now completes with an error.
        let task_id: ai_types::AmbientAgentTaskId =
            "550e8400-e29b-41d4-a716-446655440000".parse().unwrap();
        poller.update(&mut app, |me, ctx| {
            me.finish_restore_fetch(
                conversation_id,
                task_id,
                /* sqlite_cursor */ 0,
                Err(anyhow::anyhow!("transient network failure")),
                ctx,
            );
        });

        poller.read(&app, |me, _| {
            assert!(
                !me.streams.contains_key(&conversation_id),
                "Err retry must not resurrect a streams entry for a deleted conversation"
            );
        });
    });
}

#[test]
fn on_conversation_removed_prunes_stale_child_run_id_from_parent() {
    // Regression for the case where a child conversation is deleted: the
    // parent's `watched_run_ids` set must be pruned of that child's run_id
    // so subsequent SSE reconnects do not include the dead run_id in the
    // filter. Previously the streamer looked up the run_id from the history
    // model after the removal, which always returned `None` because the
    // history model emits `RemoveConversation` after dropping the record.
    use std::sync::Arc;

    use warpui::App;

    use crate::ai::agent::conversation::AIConversation;
    use crate::server::server_api::ServerApiProvider;
    use crate::server::server_api::ai::MockAIClient;

    App::test((), |mut app| async move {
        let history_model =
            app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));

        let parent_id = AIConversation::new(false, false).id();
        let mut child_conversation = AIConversation::new(false, false);
        let child_run_id = "550e8400-e29b-41d4-a716-446655440600".to_string();
        child_conversation.set_run_id(child_run_id.clone());
        let child_id = child_conversation.id();
        let terminal_view_id = warpui::EntityId::new();
        history_model.update(&mut app, |model, ctx| {
            model.restore_conversations(terminal_view_id, vec![child_conversation], ctx);
        });

        let mock = MockAIClient::new();
        let ai_client: Arc<dyn AIClient> = Arc::new(mock);
        let server_api = ServerApiProvider::new_for_test().get();

        let poller = app.add_singleton_model(|ctx| {
            OrchestrationEventStreamer::new_with_clients_for_test(ai_client, server_api, ctx)
        });

        // Seed the parent's watched set with the child's run_id, as
        // `register_watched_run_id` would have done after the child got
        // its server token.
        poller.update(&mut app, |me, _| {
            me.streams
                .entry(parent_id)
                .or_default()
                .watched_run_ids
                .insert(child_run_id.clone());
        });

        // Now invoke the removal handler with the run_id (mirroring the
        // event payload that history_model emits with the captured run_id).
        poller.update(&mut app, |me, ctx| {
            me.on_conversation_removed(child_id, Some(child_run_id.clone()), ctx);
        });

        poller.read(&app, |me, _| {
            assert!(
                me.streams
                    .get(&parent_id)
                    .is_some_and(|s| !s.watched_run_ids.contains(&child_run_id)),
                "parent's watched_run_ids must be pruned of the removed child's run_id"
            );
        });
    });
}

#[test]
fn on_conversation_removed_prunes_killed_child_run_id_from_parent_but_keeps_tombstone() {
    use std::sync::Arc;

    use warpui::App;

    use crate::ai::agent::conversation::AIConversation;
    use crate::server::server_api::ServerApiProvider;
    use crate::server::server_api::ai::MockAIClient;

    App::test((), |mut app| async move {
        app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));

        let parent_id = AIConversation::new(false, false).id();
        let child_id = AIConversation::new(false, false).id();
        let child_run_id = "550e8400-e29b-41d4-a716-446655440601".to_string();

        let mock = MockAIClient::new();
        let ai_client: Arc<dyn AIClient> = Arc::new(mock);
        let server_api = ServerApiProvider::new_for_test().get();

        let poller = app.add_singleton_model(|ctx| {
            OrchestrationEventStreamer::new_with_clients_for_test(ai_client, server_api, ctx)
        });

        poller.update(&mut app, |me, ctx| {
            me.streams
                .entry(parent_id)
                .or_default()
                .watched_run_ids
                .insert(child_run_id.clone());
            me.remember_killed_run_id(child_run_id.clone());

            me.on_conversation_removed(child_id, Some(child_run_id.clone()), ctx);
        });

        poller.read(&app, |me, _| {
            assert!(me.killed_run_ids.contains(&child_run_id));
            assert!(
                me.streams
                    .get(&parent_id)
                    .is_some_and(|s| !s.watched_run_ids.contains(&child_run_id)),
                "killed child run_id should be pruned from parent watchers"
            );
        });
    });
}

// ---- Viewer-mode bookkeeping surface ----
//
// The tests below cover the additive surface that supports the
// viewer-mode ancestor SSE path: `conversation_status_from_lifecycle_event_type`,
// `is_known_child`, the `register_viewer_mode_consumer` /
// `unregister_viewer_mode_consumer` refcount, and the
// `is_remote_run_view` eligibility rule. These tests drive the
// bookkeeping directly via pure-function calls or short App fixtures.

#[test]
fn lifecycle_event_type_in_progress_maps_to_in_progress() {
    assert_eq!(
        conversation_status_from_lifecycle_event_type(api::LifecycleEventType::InProgress),
        ConversationStatus::InProgress
    );
}

#[test]
fn lifecycle_event_type_succeeded_maps_to_success() {
    assert_eq!(
        conversation_status_from_lifecycle_event_type(api::LifecycleEventType::Succeeded),
        ConversationStatus::Success
    );
}

#[test]
fn lifecycle_event_type_failed_maps_to_error() {
    assert_eq!(
        conversation_status_from_lifecycle_event_type(api::LifecycleEventType::Failed),
        ConversationStatus::Error
    );
}

#[test]
fn lifecycle_event_type_errored_maps_to_error() {
    assert_eq!(
        conversation_status_from_lifecycle_event_type(api::LifecycleEventType::Errored),
        ConversationStatus::Error
    );
}

#[test]
fn lifecycle_event_type_cancelled_maps_to_cancelled() {
    assert_eq!(
        conversation_status_from_lifecycle_event_type(api::LifecycleEventType::Cancelled),
        ConversationStatus::Cancelled
    );
}

#[test]
fn lifecycle_event_type_blocked_maps_to_blocked_with_empty_action() {
    // Matches the REST path on `AmbientAgentTaskState::Blocked`: empty
    // `blocked_action`. The wire event does not currently carry a
    // `blocked_action` payload.
    assert_eq!(
        conversation_status_from_lifecycle_event_type(api::LifecycleEventType::Blocked),
        ConversationStatus::Blocked {
            blocked_action: String::new(),
        }
    );
}

#[test]
#[allow(deprecated)]
fn lifecycle_event_type_legacy_started_maps_to_in_progress() {
    assert_eq!(
        conversation_status_from_lifecycle_event_type(api::LifecycleEventType::Started),
        ConversationStatus::InProgress
    );
}

#[test]
#[allow(deprecated)]
fn lifecycle_event_type_legacy_restarted_maps_to_in_progress() {
    assert_eq!(
        conversation_status_from_lifecycle_event_type(api::LifecycleEventType::Restarted),
        ConversationStatus::InProgress
    );
}

#[test]
#[allow(deprecated)]
fn lifecycle_event_type_legacy_idle_maps_to_success() {
    assert_eq!(
        conversation_status_from_lifecycle_event_type(api::LifecycleEventType::Idle),
        ConversationStatus::Success
    );
}

#[test]
fn unknown_lifecycle_maps_to_error() {
    // `Unspecified` is the proto's forward-compat catch-all. The viewer's
    // `AmbientAgentTaskState::Unknown` similarly collapses to `Error`;
    // matching that keeps the pill bar in a defined state for any future
    // wire-level variant the client doesn't recognize.
    assert_eq!(
        conversation_status_from_lifecycle_event_type(api::LifecycleEventType::Unspecified),
        ConversationStatus::Error
    );
}

fn make_parent_task_id_for_test(byte: u8) -> AmbientAgentTaskId {
    // Stable, distinct task IDs per byte; the UUID itself is not load-bearing.
    let mut bytes = [0u8; 16];
    bytes[0] = 0x55;
    bytes[1] = 0x0e;
    bytes[2] = 0x84;
    bytes[3] = 0x00;
    bytes[4] = 0xe2;
    bytes[5] = 0x9b;
    bytes[6] = 0x41;
    bytes[7] = 0xd4;
    bytes[8] = 0xa7;
    bytes[9] = 0x16;
    bytes[10] = 0x44;
    bytes[11] = 0x66;
    bytes[12] = 0x55;
    bytes[13] = 0x44;
    bytes[14] = 0x00;
    bytes[15] = byte;
    let uuid = uuid::Uuid::from_bytes(bytes);
    let s = uuid.to_string();
    s.parse().expect("valid task id")
}
#[test]
fn repeated_viewer_registration_starts_one_ancestor_seed_fetch() {
    App::test((), |mut app| async move {
        app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));

        let mut mock = MockAIClient::new();
        mock.expect_list_agent_runs_page()
            .times(1)
            .returning(|_, _| Err(anyhow::anyhow!("fetch observed")));
        let ai_client: Arc<dyn AIClient> = Arc::new(mock);
        let server_api = ServerApiProvider::new_for_test().get();
        let streamer = app.add_singleton_model(|ctx| {
            OrchestrationEventStreamer::new_with_clients_for_test(ai_client, server_api, ctx)
        });
        let parent_task_id = make_parent_task_id_for_test(0xa0);
        let placeholder_id = AIConversation::new(true, false).id();
        let consumer_id = warpui::EntityId::new();

        streamer.update(&mut app, |streamer, ctx| {
            streamer.register_viewer_mode_consumer(
                parent_task_id,
                placeholder_id,
                consumer_id,
                ctx,
            );
            streamer.register_viewer_mode_consumer(
                parent_task_id,
                placeholder_id,
                consumer_id,
                ctx,
            );
        });
        for _ in 0..3 {
            futures_lite::future::yield_now().await;
        }
    });
}

#[test]
fn is_known_child_dedupes_per_parent_after_first_observation() {
    App::test((), |mut app| async move {
        app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));

        let mock = MockAIClient::new();
        let ai_client: Arc<dyn AIClient> = Arc::new(mock);
        let server_api = ServerApiProvider::new_for_test().get();

        let streamer = app.add_singleton_model(|ctx| {
            OrchestrationEventStreamer::new_with_clients_for_test(ai_client, server_api, ctx)
        });

        let parent_task_id = make_parent_task_id_for_test(0xa1);
        let run_id = "child-run-1";

        // Before any registration, the entry doesn't exist and the run is unknown.
        streamer.read(&app, |me, _| {
            assert!(
                !me.is_known_child(parent_task_id, run_id),
                "unknown parent_task_id must report run as not-known"
            );
        });

        // Register a consumer to materialize the entry, then seed the known
        // set (simulating the emission path that populates this on the
        // first lifecycle event observed for a new run_id).
        let consumer_id = warpui::EntityId::new();
        let placeholder_conv_id =
            crate::ai::agent::conversation::AIConversation::new(true, false).id();
        streamer.update(&mut app, |me, ctx| {
            me.register_viewer_mode_consumer(parent_task_id, placeholder_conv_id, consumer_id, ctx);
        });

        streamer.read(&app, |me, _| {
            assert!(
                !me.is_known_child(parent_task_id, run_id),
                "newly-registered viewer-mode entry must report unseen run as not-known"
            );
        });

        // First observation: seed `known_children` (emission path).
        streamer.update(&mut app, |me, _| {
            me.viewer_mode_orchestrators
                .get_mut(&parent_task_id)
                .expect("entry exists")
                .known_children
                .insert(run_id.to_string());
        });

        streamer.read(&app, |me, _| {
            assert!(
                me.is_known_child(parent_task_id, run_id),
                "after first observation the run must be known"
            );
        });
    });
}

#[test]
fn is_known_child_isolated_per_parent() {
    App::test((), |mut app| async move {
        app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));

        let mock = MockAIClient::new();
        let ai_client: Arc<dyn AIClient> = Arc::new(mock);
        let server_api = ServerApiProvider::new_for_test().get();

        let streamer = app.add_singleton_model(|ctx| {
            OrchestrationEventStreamer::new_with_clients_for_test(ai_client, server_api, ctx)
        });

        let parent_a = make_parent_task_id_for_test(0xb1);
        let parent_b = make_parent_task_id_for_test(0xb2);
        let shared_run_id = "child-run-shared";

        let consumer_id = warpui::EntityId::new();
        let placeholder_conv_id =
            crate::ai::agent::conversation::AIConversation::new(true, false).id();
        streamer.update(&mut app, |me, ctx| {
            me.register_viewer_mode_consumer(parent_a, placeholder_conv_id, consumer_id, ctx);
            me.register_viewer_mode_consumer(parent_b, placeholder_conv_id, consumer_id, ctx);
            me.viewer_mode_orchestrators
                .get_mut(&parent_a)
                .expect("entry A")
                .known_children
                .insert(shared_run_id.to_string());
        });

        streamer.read(&app, |me, _| {
            assert!(
                me.is_known_child(parent_a, shared_run_id),
                "run_id seeded under parent A must be known to parent A"
            );
            assert!(
                !me.is_known_child(parent_b, shared_run_id),
                "per-parent isolation: run_id seeded under parent A must NOT be known to parent B"
            );
        });
    });
}

#[test]
fn viewer_mode_consumer_refcount_handles_multiple_panes_and_double_unregister() {
    App::test((), |mut app| async move {
        app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));

        let mock = MockAIClient::new();
        let ai_client: Arc<dyn AIClient> = Arc::new(mock);
        let server_api = ServerApiProvider::new_for_test().get();

        let streamer = app.add_singleton_model(|ctx| {
            OrchestrationEventStreamer::new_with_clients_for_test(ai_client, server_api, ctx)
        });

        let parent_task_id = make_parent_task_id_for_test(0xc1);
        let consumer_a = warpui::EntityId::new();
        let consumer_b = warpui::EntityId::new();
        // Each pane has its own orchestrator-placeholder conversation; the
        // recorded value is used to persist per-pane cursors.
        let placeholder_a = crate::ai::agent::conversation::AIConversation::new(true, false).id();
        let placeholder_b = crate::ai::agent::conversation::AIConversation::new(true, false).id();

        // Register two panes for the same orchestrator. Refcount should be 2
        // and both placeholders should be recorded.
        streamer.update(&mut app, |me, ctx| {
            me.register_viewer_mode_consumer(parent_task_id, placeholder_a, consumer_a, ctx);
            me.register_viewer_mode_consumer(parent_task_id, placeholder_b, consumer_b, ctx);
        });

        streamer.read(&app, |me, _| {
            let entry = me
                .viewer_mode_orchestrators
                .get(&parent_task_id)
                .expect("entry must exist after registration");
            assert_eq!(entry.consumers.len(), 2, "two viewer panes => refcount=2");
            assert_eq!(entry.consumers.get(&consumer_a), Some(&placeholder_a));
            assert_eq!(entry.consumers.get(&consumer_b), Some(&placeholder_b));
        });

        // Unregister pane A. Entry must stay alive (pane B still registered).
        streamer.update(&mut app, |me, _| {
            me.unregister_viewer_mode_consumer(parent_task_id, consumer_a);
        });
        streamer.read(&app, |me, _| {
            let entry = me
                .viewer_mode_orchestrators
                .get(&parent_task_id)
                .expect("entry must remain while at least one consumer is registered");
            assert_eq!(entry.consumers.len(), 1);
            assert!(entry.consumers.contains_key(&consumer_b));
        });

        // Unregister pane B. Entry should now be removed.
        streamer.update(&mut app, |me, _| {
            me.unregister_viewer_mode_consumer(parent_task_id, consumer_b);
        });
        streamer.read(&app, |me, _| {
            assert!(
                !me.viewer_mode_orchestrators.contains_key(&parent_task_id),
                "entry must be removed once the last consumer unregisters"
            );
        });

        // Double-unregister must be a no-op. Covers the `Drop` refcount race
        // where a late `Drop` impl unregisters after the last consumer has
        // already removed the entry.
        streamer.update(&mut app, |me, _| {
            me.unregister_viewer_mode_consumer(parent_task_id, consumer_a);
            me.unregister_viewer_mode_consumer(parent_task_id, consumer_b);
        });
        streamer.read(&app, |me, _| {
            assert!(
                !me.viewer_mode_orchestrators.contains_key(&parent_task_id),
                "entry must stay absent after double-unregister"
            );
        });
    });
}

#[test]
fn is_remote_run_view_excludes_shared_session_viewer() {
    use crate::ai::agent::conversation::AIConversation;

    App::test((), |mut app| async move {
        let history_model =
            app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));

        // Build a shared-session viewer conversation by passing
        // `is_viewing_shared_session = true` to `AIConversation::new`.
        let conversation = AIConversation::new(true, false);
        let conversation_id = conversation.id();
        let terminal_view_id = warpui::EntityId::new();
        history_model.update(&mut app, |model, ctx| {
            model.restore_conversations(terminal_view_id, vec![conversation], ctx);
        });

        let mock = MockAIClient::new();
        let ai_client: Arc<dyn AIClient> = Arc::new(mock);
        let server_api = ServerApiProvider::new_for_test().get();

        let streamer = app.add_singleton_model(|ctx| {
            OrchestrationEventStreamer::new_with_clients_for_test(ai_client, server_api, ctx)
        });

        streamer.read(&app, |me, ctx| {
            assert!(
                me.is_remote_run_view(conversation_id, ctx),
                "shared-session viewer conversations are passive remote-run views"
            );
        });
    });
}

#[test]
fn is_remote_run_view_excludes_remote_child() {
    use crate::ai::agent::conversation::AIConversation;

    App::test((), |mut app| async move {
        let history_model =
            app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));

        let mut conversation = AIConversation::new(false, false);
        conversation.mark_as_remote_child();
        let conversation_id = conversation.id();
        let terminal_view_id = warpui::EntityId::new();
        history_model.update(&mut app, |model, ctx| {
            model.restore_conversations(terminal_view_id, vec![conversation], ctx);
        });

        let mock = MockAIClient::new();
        let ai_client: Arc<dyn AIClient> = Arc::new(mock);
        let server_api = ServerApiProvider::new_for_test().get();

        let streamer = app.add_singleton_model(|ctx| {
            OrchestrationEventStreamer::new_with_clients_for_test(ai_client, server_api, ctx)
        });

        streamer.read(&app, |me, ctx| {
            assert!(
                me.is_remote_run_view(conversation_id, ctx),
                "remote-child conversations represent owner-side runs hosted elsewhere"
            );
        });
    });
}

#[test]
fn reevaluate_eligibility_does_not_reconnect_when_watched_run_ids_unchanged() {
    App::test((), |mut app| async move {
        let history_model =
            app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));

        let own_run_id = "550e8400-e29b-41d4-a716-446655440401";
        let child_run_id = "550e8400-e29b-41d4-a716-446655440402";
        let mut conversation = AIConversation::new(false, false);
        conversation.set_run_id(own_run_id.to_string());
        let conversation_id = conversation.id();
        let terminal_view_id = warpui::EntityId::new();
        history_model.update(&mut app, |model, ctx| {
            model.restore_conversations(terminal_view_id, vec![conversation], ctx);
            model.update_conversation_status(
                terminal_view_id,
                conversation_id,
                ConversationStatus::InProgress,
                ctx,
            );
        });

        let mock = MockAIClient::new();
        let ai_client: Arc<dyn AIClient> = Arc::new(mock);
        let server_api = ServerApiProvider::new_for_test().get();

        let poller = app.add_singleton_model(|ctx| {
            OrchestrationEventStreamer::new_with_clients_for_test(ai_client, server_api, ctx)
        });

        // Open SSE (gen 0) with an ancestor stream, which is what parents
        // always use now. The filter is unchanged by a status transition,
        // so reevaluate_eligibility must not reconnect.
        let (_, rx) = futures::channel::mpsc::unbounded::<SseStreamItem>();
        let consumer_id = warpui::EntityId::new();
        poller.update(&mut app, |me, _| {
            let stream = me.streams.entry(conversation_id).or_default();
            stream.event_cursor = 0;
            stream.watched_run_ids.insert(own_run_id.to_string());
            stream.watched_run_ids.insert(child_run_id.to_string());
            stream.consumers.insert(consumer_id);
            let (abort_handle, _) = futures::future::AbortHandle::new_pair();
            let connected_filter = AgentEventFilter::AncestorRunId {
                ancestor_run_id: own_run_id.to_string(),
                include_self: true,
            };
            stream.sse_connection = Some(SseConnectionState {
                event_receiver: rx,
                generation: 0,
                abort_handle,
                connected_filter,
            });
            me.next_sse_generation = 1;
        });

        // Fire a status transition; should reach `reevaluate_eligibility`
        // (true, true) without changing the run_id set.
        history_model.update(&mut app, |model, ctx| {
            model.update_conversation_status(
                terminal_view_id,
                conversation_id,
                ConversationStatus::Success,
                ctx,
            );
        });

        poller.read(&app, |me, _| {
            let generation = me
                .streams
                .get(&conversation_id)
                .and_then(|s| s.sse_connection.as_ref())
                .map(|c| c.generation);
            assert_eq!(
                generation,
                Some(0),
                "SSE must not reconnect when watched_run_ids is unchanged; got generation={generation:?}"
            );
        });
    });
}

#[test]
fn finish_restore_fetch_reconnects_sse_when_children_added_to_open_connection() {
    // When a status transition races with the restore fetch and opens SSE
    // before children are known, finish_restore_fetch must reconnect SSE
    // with the updated run_id set rather than leaving children unwatched.
    use std::sync::Arc;

    use warpui::App;

    use crate::ai::agent::conversation::{AIConversation, ConversationStatus};
    use crate::server::server_api::ServerApiProvider;
    use crate::server::server_api::ai::MockAIClient;

    App::test((), |mut app| async move {
        let history_model =
            app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));

        let own_run_id = "550e8400-e29b-41d4-a716-446655440400";
        let mut conversation = AIConversation::new(false, false);
        conversation.set_run_id(own_run_id.to_string());
        let conversation_id = conversation.id();
        let terminal_view_id = warpui::EntityId::new();
        history_model.update(&mut app, |model, ctx| {
            model.restore_conversations(terminal_view_id, vec![conversation], ctx);
            model.update_conversation_status(
                terminal_view_id,
                conversation_id,
                ConversationStatus::InProgress,
                ctx,
            );
        });

        let mock = MockAIClient::new();
        let ai_client: Arc<dyn AIClient> = Arc::new(mock);
        let server_api = ServerApiProvider::new_for_test().get();

        let poller = app.add_singleton_model(|ctx| {
            OrchestrationEventStreamer::new_with_clients_for_test(ai_client, server_api, ctx)
        });

        // Seed the state on_restored_conversations would have set up, then
        // inject a fake open SSE connection (generation 0) simulating the
        // race: a consumer registered before the restore fetch completed.
        // The dummy `EntityId` stands in for any local consumer (e.g. an
        // open agent view); without it the eligibility predicate would
        // bail and reconnect_sse would tear the connection down instead
        // of opening a new one.
        let (_, rx) = futures::channel::mpsc::unbounded::<SseStreamItem>();
        let consumer_id = warpui::EntityId::new();
        poller.update(&mut app, |me, _| {
            let stream = me.streams.entry(conversation_id).or_default();
            stream.event_cursor = 0;
            stream.watched_run_ids.insert(own_run_id.to_string());
            stream.consumers.insert(consumer_id);
            let (abort_handle, _) = futures::future::AbortHandle::new_pair();
            let connected_filter = AgentEventFilter::RunIds(vec![own_run_id.to_string()]);
            stream.sse_connection = Some(SseConnectionState {
                event_receiver: rx,
                generation: 0,
                abort_handle,
                connected_filter,
            });
            me.next_sse_generation = 1;
        });

        // The restore fetch returns with a child run_id.
        let task_id: ai_types::AmbientAgentTaskId =
            "550e8400-e29b-41d4-a716-446655440000".parse().unwrap();
        poller.update(&mut app, |me, ctx| {
            me.finish_restore_fetch(
                conversation_id,
                task_id,
                /* sqlite_cursor */ 0,
                Ok(make_ambient_task_with_children(vec![
                    "child-run-1".to_string(),
                ])),
                ctx,
            );
        });

        poller.read(&app, |me, _| {
            assert!(
                me.streams
                    .get(&conversation_id)
                    .is_some_and(|s| s.watched_run_ids.contains("child-run-1")),
                "child run_id must be in watched set"
            );
            // The old generation-0 connection must have been replaced by a
            // new one with a higher generation, proving SSE was reconnected.
            let generation = me
                .streams
                .get(&conversation_id)
                .and_then(|s| s.sse_connection.as_ref())
                .map(|c| c.generation);
            assert!(
                generation.is_some_and(|g| g > 0),
                "SSE must be reconnected (new generation) after children are discovered; got generation={generation:?}"
            );
        });
    });
}

/// Captures `ChildSpawned` events emitted by the streamer so the regression
/// tests below can assert exactly which children were broadcast.
///
/// Subscribes from the app context (mirrors the pattern in
/// `notebooks/link_tests.rs`) so we don't need a real subscriber model.
fn capture_child_spawns(
    app: &mut App,
    streamer: &warpui::ModelHandle<OrchestrationEventStreamer>,
) -> std::sync::Arc<parking_lot::Mutex<Vec<(AmbientAgentTaskId, String)>>> {
    let captured: std::sync::Arc<parking_lot::Mutex<Vec<(AmbientAgentTaskId, String)>>> =
        std::sync::Arc::new(parking_lot::Mutex::new(Vec::new()));
    let captured_for_closure = captured.clone();
    app.update(|ctx| {
        ctx.subscribe_to_model(streamer, move |_, event, _| {
            if let OrchestrationEventStreamerEvent::ChildSpawned {
                parent_task_id,
                run_id,
            } = event
            {
                captured_for_closure
                    .lock()
                    .push((*parent_task_id, run_id.clone()));
            }
        })
    });
    captured
}

#[test]
fn finish_ancestor_seed_fetch_emits_child_spawned_for_each_seeded_child() {
    // Regression test for the orchestration viewer pill bar in the
    // remote-remote case: the cold-start REST seed must broadcast
    // `ChildSpawned` for every seeded child so the viewer model materializes
    // a pill placeholder per child. Previously the seed populated
    // `known_children` and advanced the cursor but did not emit, so
    // the pill bar stayed empty until a new lifecycle event arrived for
    // a child the SSE had not yet replayed.
    App::test((), |mut app| async move {
        app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));

        let mock = MockAIClient::new();
        let ai_client: Arc<dyn AIClient> = Arc::new(mock);
        let server_api = ServerApiProvider::new_for_test().get();

        let streamer = app.add_singleton_model(|ctx| {
            OrchestrationEventStreamer::new_with_clients_for_test(ai_client, server_api, ctx)
        });

        let parent_task_id = make_parent_task_id_for_test(0xd1);
        let child_a = make_parent_task_id_for_test(0xd2);
        let child_b = make_parent_task_id_for_test(0xd3);

        // Register a viewer-mode consumer so the entry exists. The seed
        // fetch is normally kicked off by registration; here we drive
        // `finish_ancestor_seed_fetch` synchronously to control the input.
        let consumer_id = warpui::EntityId::new();
        let placeholder_conv_id =
            crate::ai::agent::conversation::AIConversation::new(true, false).id();
        streamer.update(&mut app, |me, ctx| {
            me.register_viewer_mode_consumer(parent_task_id, placeholder_conv_id, consumer_id, ctx);
        });

        let captured_spawns = capture_child_spawns(&mut app, &streamer);

        // Drive the seed-apply path directly with a parent-and-two-children
        // payload (matching the REST endpoint shape that may include the
        // parent itself in the response).
        streamer.update(&mut app, |me, ctx| {
            me.finish_ancestor_seed_fetch(
                parent_task_id,
                me.viewer_mode_orchestrators[&parent_task_id]
                    .seed_generation
                    .unwrap(),
                Ok(vec![
                    make_ambient_task_with_task_id(parent_task_id, Some(5)),
                    make_ambient_task_with_task_id(child_a, Some(11)),
                    make_ambient_task_with_task_id(child_b, Some(7)),
                ]),
                ctx,
            );
        });

        let spawns = captured_spawns.lock().clone();
        let mut seen: Vec<String> = spawns
            .iter()
            .filter(|(parent, _)| *parent == parent_task_id)
            .map(|(_, run_id)| run_id.clone())
            .collect();
        seen.sort();
        let mut expected = vec![child_a.to_string(), child_b.to_string()];
        expected.sort();
        assert_eq!(
            seen, expected,
            "ChildSpawned must be emitted exactly once per seeded child \
             (parent excluded)"
        );

        streamer.read(&app, |me, _| {
            assert!(
                me.is_known_child(parent_task_id, &child_a.to_string()),
                "child_a should be in known_children after seed"
            );
            assert!(
                me.is_known_child(parent_task_id, &child_b.to_string()),
                "child_b should be in known_children after seed"
            );
            assert!(
                !me.is_known_child(parent_task_id, &parent_task_id.to_string()),
                "the parent's own task_id must NOT be tracked as a child"
            );
            let entry = me
                .viewer_mode_orchestrators
                .get(&parent_task_id)
                .expect("viewer-mode entry exists after seed");
            assert!(entry.seeded, "seeded flag must flip after seed apply");
            assert_eq!(
                entry.event_cursor, 0,
                "listing must not advance the locally processed Observer cursor"
            );
        });
    });
}

#[test]
fn repeated_ancestor_seed_results_do_not_rebroadcast_known_children() {
    App::test((), |mut app| async move {
        app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));

        let ai_client: Arc<dyn AIClient> = Arc::new(MockAIClient::new());
        let server_api = ServerApiProvider::new_for_test().get();
        let streamer = app.add_singleton_model(|ctx| {
            OrchestrationEventStreamer::new_with_clients_for_test(ai_client, server_api, ctx)
        });
        let parent_task_id = make_parent_task_id_for_test(0xd4);
        let child_task_id = make_parent_task_id_for_test(0xd5);
        let generation = Uuid::new_v4();
        streamer.update(&mut app, |streamer, _| {
            streamer
                .viewer_mode_orchestrators
                .entry(parent_task_id)
                .or_default()
                .seed_generation = Some(generation);
        });
        let captured_spawns = capture_child_spawns(&mut app, &streamer);

        streamer.update(&mut app, |streamer, ctx| {
            streamer.finish_ancestor_seed_fetch(
                parent_task_id,
                generation,
                Ok(vec![make_ambient_task_with_task_id(child_task_id, None)]),
                ctx,
            );
            streamer.finish_ancestor_seed_fetch(
                parent_task_id,
                generation,
                Ok(vec![make_ambient_task_with_task_id(child_task_id, None)]),
                ctx,
            );
        });

        assert_eq!(
            captured_spawns.lock().as_slice(),
            &[(parent_task_id, child_task_id.to_string())]
        );
    });
}
#[test]
fn register_viewer_mode_consumer_replays_known_children_for_later_panes() {
    // Regression for the late-arriving-consumer arm of the same bug: the
    // shared-session viewer model often registers its viewer-mode consumer
    // *after* the ancestor seed has already been applied (because the
    // active parent placeholder isn't set on the terminal view at
    // construction time). Without a replay, the new consumer never observes
    // `ChildSpawned` for known children and the pill bar stays empty.
    App::test((), |mut app| async move {
        app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));

        let mock = MockAIClient::new();
        let ai_client: Arc<dyn AIClient> = Arc::new(mock);
        let server_api = ServerApiProvider::new_for_test().get();

        let streamer = app.add_singleton_model(|ctx| {
            OrchestrationEventStreamer::new_with_clients_for_test(ai_client, server_api, ctx)
        });

        let parent_task_id = make_parent_task_id_for_test(0xe1);
        let child_a = make_parent_task_id_for_test(0xe2);
        let consumer_a = warpui::EntityId::new();
        let consumer_b = warpui::EntityId::new();
        let placeholder_a = crate::ai::agent::conversation::AIConversation::new(true, false).id();
        let placeholder_b = crate::ai::agent::conversation::AIConversation::new(true, false).id();

        // Pane A registers first and the seed lands.
        streamer.update(&mut app, |me, ctx| {
            me.register_viewer_mode_consumer(parent_task_id, placeholder_a, consumer_a, ctx);
            me.finish_ancestor_seed_fetch(
                parent_task_id,
                me.viewer_mode_orchestrators[&parent_task_id]
                    .seed_generation
                    .unwrap(),
                Ok(vec![make_ambient_task_with_task_id(child_a, Some(3))]),
                ctx,
            );
        });

        // Subscribe AFTER the seed has been applied so only the replay
        // emissions are captured.
        let captured_spawns = capture_child_spawns(&mut app, &streamer);

        // Pane B registers later — the entry is already seeded. The streamer
        // must replay `ChildSpawned` for the already-known children so
        // pane B materializes pill placeholders identical to pane A.
        streamer.update(&mut app, |me, ctx| {
            me.register_viewer_mode_consumer(parent_task_id, placeholder_b, consumer_b, ctx);
        });

        let spawns = captured_spawns.lock().clone();
        let replayed: Vec<&(AmbientAgentTaskId, String)> = spawns
            .iter()
            .filter(|(parent, run_id)| *parent == parent_task_id && run_id == &child_a.to_string())
            .collect();
        assert_eq!(
            replayed.len(),
            1,
            "second viewer-mode registration must replay ChildSpawned exactly once \
             per known child (captured={spawns:?})"
        );
    });
}

// ---- Owner-side parent-family ancestor streaming -------------------------

/// Reads the connected filter for a conversation's owner-side SSE.
fn connected_filter(
    me: &OrchestrationEventStreamer,
    conversation_id: AIConversationId,
) -> Option<AgentEventFilter> {
    me.streams
        .get(&conversation_id)
        .and_then(|s| s.sse_connection.as_ref())
        .map(|c| c.connected_filter.clone())
}

/// Reads the generation for a conversation's owner-side SSE.
fn sse_generation(
    me: &OrchestrationEventStreamer,
    conversation_id: AIConversationId,
) -> Option<u64> {
    me.streams
        .get(&conversation_id)
        .and_then(|s| s.sse_connection.as_ref())
        .map(|c| c.generation)
}

#[test]
fn parent_with_many_children_opens_one_ancestor_include_self_stream() {
    // A parent always opens a single parent-family ancestor stream regardless
    // of the number of watched children.
    App::test((), |mut app| async move {
        let history_model =
            app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));
        let own_run_id = "550e8400-e29b-41d4-a716-446655440500";
        let mut conversation = AIConversation::new(false, false);
        conversation.set_run_id(own_run_id.to_string());
        let conversation_id = conversation.id();
        let terminal_view_id = warpui::EntityId::new();
        history_model.update(&mut app, |model, ctx| {
            model.restore_conversations(terminal_view_id, vec![conversation], ctx);
            model.update_conversation_status(
                terminal_view_id,
                conversation_id,
                ConversationStatus::InProgress,
                ctx,
            );
        });

        let ai_client: Arc<dyn AIClient> = Arc::new(MockAIClient::new());
        let server_api = ServerApiProvider::new_for_test().get();
        let poller = app.add_singleton_model(|ctx| {
            OrchestrationEventStreamer::new_with_clients_for_test(ai_client, server_api, ctx)
        });

        let consumer_id = warpui::EntityId::new();
        poller.update(&mut app, |me, ctx| {
            let stream = me.streams.entry(conversation_id).or_default();
            stream.consumers.insert(consumer_id);
            stream.watched_run_ids.insert(own_run_id.to_string());
            for i in 0..190 {
                stream.watched_run_ids.insert(format!("child-{i}"));
            }
            me.start_sse_connection(conversation_id, ctx);
        });

        poller.read(&app, |me, _| match connected_filter(me, conversation_id) {
            Some(AgentEventFilter::AncestorRunId {
                ancestor_run_id,
                include_self,
            }) => {
                assert_eq!(ancestor_run_id, own_run_id);
                assert!(
                    include_self,
                    "owner-side parent-family stream must include self"
                );
            }
            other => panic!("expected AncestorRunId include_self filter, got {other:?}"),
        });
    });
}

#[test]
fn registering_additional_child_does_not_reconnect_parent_family_stream() {
    // Once a parent-family ancestor stream is connected, registering more
    // children must not reconnect: the filter shape is unchanged.
    App::test((), |mut app| async move {
        let history_model =
            app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));
        let own_run_id = "550e8400-e29b-41d4-a716-446655440501";
        let mut conversation = AIConversation::new(false, false);
        conversation.set_run_id(own_run_id.to_string());
        let conversation_id = conversation.id();
        let terminal_view_id = warpui::EntityId::new();
        history_model.update(&mut app, |model, ctx| {
            model.restore_conversations(terminal_view_id, vec![conversation], ctx);
            model.update_conversation_status(
                terminal_view_id,
                conversation_id,
                ConversationStatus::InProgress,
                ctx,
            );
        });

        let ai_client: Arc<dyn AIClient> = Arc::new(MockAIClient::new());
        let server_api = ServerApiProvider::new_for_test().get();
        let poller = app.add_singleton_model(|ctx| {
            OrchestrationEventStreamer::new_with_clients_for_test(ai_client, server_api, ctx)
        });

        let consumer_id = warpui::EntityId::new();
        poller.update(&mut app, |me, ctx| {
            let stream = me.streams.entry(conversation_id).or_default();
            stream.consumers.insert(consumer_id);
            stream.watched_run_ids.insert(own_run_id.to_string());
            stream.watched_run_ids.insert("child-1".to_string());
            me.start_sse_connection(conversation_id, ctx);
        });
        poller.read(&app, |me, _| {
            assert_eq!(sse_generation(me, conversation_id), Some(0));
            assert!(matches!(
                connected_filter(me, conversation_id),
                Some(AgentEventFilter::AncestorRunId {
                    include_self: true,
                    ..
                })
            ));
        });

        // Registering another child re-evaluates eligibility but must not
        // reconnect, since the parent-family filter is unchanged.
        poller.update(&mut app, |me, ctx| {
            me.register_watched_run_id(conversation_id, "child-2".to_string(), ctx);
        });
        poller.read(&app, |me, _| {
            assert_eq!(
                sse_generation(me, conversation_id),
                Some(0),
                "parent-family stream must not reconnect when a new child is registered"
            );
        });
    });
}

#[test]
fn child_only_conversation_opens_self_run_id_filter() {
    // A child-only conversation keeps the explicit run-id stream watching
    // only its own run_id (it is not a parent, so the ancestor filter doesn't apply).
    App::test((), |mut app| async move {
        let history_model =
            app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));
        let own_run_id = "550e8400-e29b-41d4-a716-446655440502";
        let mut conversation = AIConversation::new(false, false);
        conversation.set_run_id(own_run_id.to_string());
        conversation.set_parent_agent_id("550e8400-e29b-41d4-a716-4466554405ff".to_string());
        let conversation_id = conversation.id();
        let terminal_view_id = warpui::EntityId::new();
        history_model.update(&mut app, |model, ctx| {
            model.restore_conversations(terminal_view_id, vec![conversation], ctx);
            model.update_conversation_status(
                terminal_view_id,
                conversation_id,
                ConversationStatus::InProgress,
                ctx,
            );
        });

        let ai_client: Arc<dyn AIClient> = Arc::new(MockAIClient::new());
        let server_api = ServerApiProvider::new_for_test().get();
        let poller = app.add_singleton_model(|ctx| {
            OrchestrationEventStreamer::new_with_clients_for_test(ai_client, server_api, ctx)
        });

        let consumer_id = warpui::EntityId::new();
        poller.update(&mut app, |me, ctx| {
            let stream = me.streams.entry(conversation_id).or_default();
            stream.consumers.insert(consumer_id);
            stream.watched_run_ids.insert(own_run_id.to_string());
            me.start_sse_connection(conversation_id, ctx);
        });

        poller.read(&app, |me, _| match connected_filter(me, conversation_id) {
            Some(AgentEventFilter::RunIds(run_ids)) => {
                assert_eq!(run_ids, vec![own_run_id.to_string()]);
            }
            other => panic!("expected RunIds([self]) filter, got {other:?}"),
        });
    });
}

#[test]
fn restored_parent_with_children_opens_ancestor_include_self_stream() {
    // A restored parent whose children come back from the server fetch opens
    // a parent-family ancestor stream using the merged cursor.
    App::test((), |mut app| async move {
        let history_model =
            app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));
        let own_run_id = "550e8400-e29b-41d4-a716-446655440504";
        let mut conversation = AIConversation::new(false, false);
        conversation.set_run_id(own_run_id.to_string());
        let conversation_id = conversation.id();
        let terminal_view_id = warpui::EntityId::new();
        history_model.update(&mut app, |model, ctx| {
            model.restore_conversations(terminal_view_id, vec![conversation], ctx);
            model.update_conversation_status(
                terminal_view_id,
                conversation_id,
                ConversationStatus::InProgress,
                ctx,
            );
        });

        let ai_client: Arc<dyn AIClient> = Arc::new(MockAIClient::new());
        let server_api = ServerApiProvider::new_for_test().get();
        let poller = app.add_singleton_model(|ctx| {
            OrchestrationEventStreamer::new_with_clients_for_test(ai_client, server_api, ctx)
        });

        let consumer_id = warpui::EntityId::new();
        poller.update(&mut app, |me, _| {
            let stream = me.streams.entry(conversation_id).or_default();
            stream.event_cursor = 5;
            stream.watched_run_ids.insert(own_run_id.to_string());
            stream.consumers.insert(consumer_id);
        });

        let task_id: ai_types::AmbientAgentTaskId =
            "550e8400-e29b-41d4-a716-446655440000".parse().unwrap();
        poller.update(&mut app, |me, ctx| {
            me.finish_restore_fetch(
                conversation_id,
                task_id,
                /* sqlite_cursor */ 5,
                Ok(make_ambient_task_with_children(vec![
                    "child-run-1".to_string(),
                ])),
                ctx,
            );
        });

        poller.read(&app, |me, _| {
            match connected_filter(me, conversation_id) {
                Some(AgentEventFilter::AncestorRunId {
                    ancestor_run_id,
                    include_self,
                }) => {
                    assert_eq!(ancestor_run_id, own_run_id);
                    assert!(include_self);
                }
                other => panic!("expected AncestorRunId include_self filter, got {other:?}"),
            }
            assert_eq!(
                me.streams.get(&conversation_id).map(|s| s.event_cursor),
                Some(5),
                "restore must keep the merged cursor"
            );
        });
    });
}

#[test]
fn restored_child_without_children_opens_self_run_id_stream() {
    // A restored child conversation with no children of its own stays on the
    // explicit self run-id stream (it is not a parent, so the ancestor filter doesn't apply).
    App::test((), |mut app| async move {
        let history_model =
            app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));
        let own_run_id = "550e8400-e29b-41d4-a716-446655440505";
        let mut conversation = AIConversation::new(false, false);
        conversation.set_run_id(own_run_id.to_string());
        conversation.set_parent_agent_id("550e8400-e29b-41d4-a716-4466554405fe".to_string());
        let conversation_id = conversation.id();
        let terminal_view_id = warpui::EntityId::new();
        history_model.update(&mut app, |model, ctx| {
            model.restore_conversations(terminal_view_id, vec![conversation], ctx);
            model.update_conversation_status(
                terminal_view_id,
                conversation_id,
                ConversationStatus::InProgress,
                ctx,
            );
        });

        let ai_client: Arc<dyn AIClient> = Arc::new(MockAIClient::new());
        let server_api = ServerApiProvider::new_for_test().get();
        let poller = app.add_singleton_model(|ctx| {
            OrchestrationEventStreamer::new_with_clients_for_test(ai_client, server_api, ctx)
        });

        let consumer_id = warpui::EntityId::new();
        poller.update(&mut app, |me, _| {
            let stream = me.streams.entry(conversation_id).or_default();
            stream.watched_run_ids.insert(own_run_id.to_string());
            stream.consumers.insert(consumer_id);
        });

        let task_id: ai_types::AmbientAgentTaskId =
            "550e8400-e29b-41d4-a716-446655440000".parse().unwrap();
        poller.update(&mut app, |me, ctx| {
            me.finish_restore_fetch(
                conversation_id,
                task_id,
                /* sqlite_cursor */ 0,
                Ok(make_ambient_task_with_children(vec![])),
                ctx,
            );
        });

        poller.read(&app, |me, _| match connected_filter(me, conversation_id) {
            Some(AgentEventFilter::RunIds(run_ids)) => {
                assert_eq!(run_ids, vec![own_run_id.to_string()]);
            }
            other => panic!("expected RunIds([self]) filter, got {other:?}"),
        });
    });
}

// ---- wait_for_events parent registration --------------------------------

/// Builds a streamer wired to a mock `AIClient` whose `get_ambient_agent_task`
/// must never be called. Used by the synchronous short-circuit tests to assert
/// no server fetch is spawned.
fn streamer_with_no_fetch_expected(
    app: &mut warpui::App,
) -> warpui::ModelHandle<OrchestrationEventStreamer> {
    let mut mock = MockAIClient::new();
    mock.expect_get_ambient_agent_task().times(0);
    let ai_client: Arc<dyn AIClient> = Arc::new(mock);
    let server_api = ServerApiProvider::new_for_test().get();
    app.add_singleton_model(|ctx| {
        OrchestrationEventStreamer::new_with_clients_for_test(ai_client, server_api, ctx)
    })
}

#[test]
fn wait_registration_root_with_children_opens_ancestor_include_self_stream() {
    // The completion of the wait-time parent fetch installs server-recorded
    // children, advances the cursor, and opens the parent-family ancestor
    // stream, completing the not-parent -> parent transition.
    App::test((), |mut app| async move {
        let history_model =
            app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));
        let own_run_id = "550e8400-e29b-41d4-a716-446655440520";
        let mut conversation = AIConversation::new(false, false);
        conversation.set_run_id(own_run_id.to_string());
        let conversation_id = conversation.id();
        let terminal_view_id = warpui::EntityId::new();
        history_model.update(&mut app, |model, ctx| {
            model.restore_conversations(terminal_view_id, vec![conversation], ctx);
            model.update_conversation_status(
                terminal_view_id,
                conversation_id,
                ConversationStatus::InProgress,
                ctx,
            );
        });

        let ai_client: Arc<dyn AIClient> = Arc::new(MockAIClient::new());
        let server_api = ServerApiProvider::new_for_test().get();
        let poller = app.add_singleton_model(|ctx| {
            OrchestrationEventStreamer::new_with_clients_for_test(ai_client, server_api, ctx)
        });

        let consumer_id = warpui::EntityId::new();
        poller.update(&mut app, |me, _| {
            let stream = me.streams.entry(conversation_id).or_default();
            stream.event_cursor = 3;
            stream.watched_run_ids.insert(own_run_id.to_string());
            stream.consumers.insert(consumer_id);
        });

        let mut task = make_ambient_task_with_children(vec!["child-run-1".to_string()]);
        task.last_event_sequence = Some(9);
        poller.update(&mut app, |me, ctx| {
            me.finish_register_parent_on_wait(conversation_id, Ok(task), ctx);
        });

        poller.read(&app, |me, _| {
            match connected_filter(me, conversation_id) {
                Some(AgentEventFilter::AncestorRunId {
                    ancestor_run_id,
                    include_self,
                }) => {
                    assert_eq!(ancestor_run_id, own_run_id);
                    assert!(include_self);
                }
                other => panic!("expected AncestorRunId include_self filter, got {other:?}"),
            }
            assert_eq!(
                me.streams.get(&conversation_id).map(|s| s.event_cursor),
                Some(9),
                "cursor must advance to max(local, task.last_event_sequence)"
            );
        });
    });
}

#[test]
fn wait_registration_root_without_children_does_not_register() {
    // An empty children list means the conversation is not an orchestrator:
    // no parent role is taken and no stream opens.
    App::test((), |mut app| async move {
        let history_model =
            app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));
        let own_run_id = "550e8400-e29b-41d4-a716-446655440521";
        let mut conversation = AIConversation::new(false, false);
        conversation.set_run_id(own_run_id.to_string());
        let conversation_id = conversation.id();
        let terminal_view_id = warpui::EntityId::new();
        history_model.update(&mut app, |model, ctx| {
            model.restore_conversations(terminal_view_id, vec![conversation], ctx);
            model.update_conversation_status(
                terminal_view_id,
                conversation_id,
                ConversationStatus::InProgress,
                ctx,
            );
        });

        let ai_client: Arc<dyn AIClient> = Arc::new(MockAIClient::new());
        let server_api = ServerApiProvider::new_for_test().get();
        let poller = app.add_singleton_model(|ctx| {
            OrchestrationEventStreamer::new_with_clients_for_test(ai_client, server_api, ctx)
        });

        let consumer_id = warpui::EntityId::new();
        poller.update(&mut app, |me, _| {
            let stream = me.streams.entry(conversation_id).or_default();
            stream.watched_run_ids.insert(own_run_id.to_string());
            stream.consumers.insert(consumer_id);
        });

        poller.update(&mut app, |me, ctx| {
            me.finish_register_parent_on_wait(
                conversation_id,
                Ok(make_ambient_task_with_children(vec![])),
                ctx,
            );
        });

        poller.read(&app, |me, ctx| {
            assert!(
                connected_filter(me, conversation_id).is_none(),
                "a childless root must not open a stream"
            );
            assert!(
                !me.is_parent_agent_conversation(conversation_id, ctx),
                "a childless root must not take the parent role"
            );
        });
    });
}

#[test]
fn wait_registration_fetch_error_does_not_register() {
    // A failed fetch is a graceful no-op: no parent role, no stream. The next
    // wait re-checks.
    App::test((), |mut app| async move {
        let history_model =
            app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));
        let own_run_id = "550e8400-e29b-41d4-a716-446655440522";
        let mut conversation = AIConversation::new(false, false);
        conversation.set_run_id(own_run_id.to_string());
        let conversation_id = conversation.id();
        let terminal_view_id = warpui::EntityId::new();
        history_model.update(&mut app, |model, ctx| {
            model.restore_conversations(terminal_view_id, vec![conversation], ctx);
            model.update_conversation_status(
                terminal_view_id,
                conversation_id,
                ConversationStatus::InProgress,
                ctx,
            );
        });

        let ai_client: Arc<dyn AIClient> = Arc::new(MockAIClient::new());
        let server_api = ServerApiProvider::new_for_test().get();
        let poller = app.add_singleton_model(|ctx| {
            OrchestrationEventStreamer::new_with_clients_for_test(ai_client, server_api, ctx)
        });

        let consumer_id = warpui::EntityId::new();
        poller.update(&mut app, |me, _| {
            let stream = me.streams.entry(conversation_id).or_default();
            stream.watched_run_ids.insert(own_run_id.to_string());
            stream.consumers.insert(consumer_id);
        });

        poller.update(&mut app, |me, ctx| {
            me.finish_register_parent_on_wait(
                conversation_id,
                Err(anyhow::anyhow!("server unavailable")),
                ctx,
            );
        });

        poller.read(&app, |me, ctx| {
            assert!(connected_filter(me, conversation_id).is_none());
            assert!(!me.is_parent_agent_conversation(conversation_id, ctx));
        });
    });
}

// ---- classify_family_event ----------------------------------------------

#[test]
fn classify_child_agent_started_on_self_is_child_started() {
    let event = make_run_event("child_agent_started", "parent-run", Some("child-run"));
    assert_eq!(
        classify_family_event(&event, "parent-run"),
        FamilyEvent::ChildStarted {
            child_run_id: "child-run".to_string(),
        }
    );
}

#[test]
fn classify_child_agent_started_without_ref_id_is_opaque() {
    // A discovery event with no child run id carries nothing actionable.
    let event = make_run_event("child_agent_started", "parent-run", None);
    assert_eq!(
        classify_family_event(&event, "parent-run"),
        FamilyEvent::Opaque
    );
}

#[test]
fn classify_run_session_linked_on_child_is_session_linked() {
    let event = make_run_event("run_session_linked", "child-run", Some("session-uuid"));
    assert_eq!(
        classify_family_event(&event, "parent-run"),
        FamilyEvent::ChildSessionLinked {
            child_run_id: "child-run".to_string(),
            session_uuid: "session-uuid".to_string(),
        }
    );
}

#[test]
fn classify_run_in_progress_on_child_is_child_lifecycle() {
    let event = make_run_event("run_in_progress", "child-run", None);
    assert_eq!(
        classify_family_event(&event, "parent-run"),
        FamilyEvent::ChildLifecycle {
            child_run_id: "child-run".to_string(),
            kind: api::LifecycleEventType::InProgress,
        }
    );
}

#[test]
fn classify_new_message_on_self_is_parent_self() {
    let event = make_run_event("new_message", "parent-run", Some("msg-1"));
    assert_eq!(
        classify_family_event(&event, "parent-run"),
        FamilyEvent::ParentSelf(event.clone())
    );
}

#[test]
fn classify_lifecycle_on_self_is_parent_self() {
    // The parent's own lifecycle events belong to the parent (ParentSelf),
    // not the child tracker.
    let event = make_run_event("run_in_progress", "parent-run", None);
    assert_eq!(
        classify_family_event(&event, "parent-run"),
        FamilyEvent::ParentSelf(event.clone())
    );
}

#[test]
fn classify_unknown_type_is_opaque() {
    let event = make_run_event("some_unknown_event", "child-run", None);
    assert_eq!(
        classify_family_event(&event, "parent-run"),
        FamilyEvent::Opaque
    );
}

// ---- drain_family_events ------------------------------------------------

#[test]
fn drain_family_events_primary_routes_mixed_batch_and_delivers_inbox() {
    // A mixed family batch under Primary consumption routes discovery and
    // lifecycle events to the tracker, delivers parent-self events through
    // handle_event_batch, and advances the Primary cursor (local + server).
    App::test((), |mut app| async move {
        initialize_settings_for_tests(&mut app);
        let (sender, _receiver) = std::sync::mpsc::sync_channel::<ModelEvent>(4);
        let mut global_resource_handles = GlobalResourceHandles::mock(&mut app);
        global_resource_handles.model_event_sender = Some(sender);
        app.add_singleton_model(|_| GlobalResourceHandlesProvider::new(global_resource_handles));

        let history_model =
            app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));
        let event_service = app.add_singleton_model(|_| OrchestrationEventService::default());

        let parent_task_id = make_parent_task_id_for_test(0xf1);
        let parent_run_id = parent_task_id.to_string();
        let child_a = make_parent_task_id_for_test(0xf2).to_string();
        let child_b = make_parent_task_id_for_test(0xf3).to_string();

        let mut conversation = AIConversation::new(false, false);
        conversation.set_run_id(parent_run_id.clone());
        let conversation_id = conversation.id();
        let terminal_view_id = warpui::EntityId::new();
        history_model.update(&mut app, |model, ctx| {
            model.restore_conversations(terminal_view_id, vec![conversation], ctx);
        });

        let mut mock = MockAIClient::new();
        // Primary consumer is the authoritative server-cursor writer.
        mock.expect_update_event_sequence_on_server()
            .returning(|_, _| Ok(()));
        let ai_client: Arc<dyn AIClient> = Arc::new(mock);
        let server_api = ServerApiProvider::new_for_test().get();
        let streamer = app.add_singleton_model(|ctx| {
            OrchestrationEventStreamer::new_with_clients_for_test(ai_client, server_api, ctx)
        });

        let events = vec![
            make_seq_event("child_agent_started", &parent_run_id, Some(&child_a), 10),
            make_seq_event("run_in_progress", &child_a, None, 11),
            make_seq_event("new_message", &parent_run_id, Some("msg-1"), 12),
            make_seq_event("some_unknown_event", &child_b, None, 13),
        ];
        let messages = vec![ReceivedMessageInput {
            message_id: "msg-1".to_string(),
            sender_agent_id: child_a.clone(),
            addresses: vec![parent_run_id.clone()],
            subject: "hello parent".to_string(),
            message_body: "body".to_string(),
        }];

        streamer.update(&mut app, |me, ctx| {
            let tracker = OrchestrationChildTracker::new(parent_task_id);
            let tracker = me.drain_family_events(
                conversation_id,
                &parent_run_id,
                FamilyDrainMode::Primary,
                tracker,
                0,
                events,
                messages,
                ctx,
            );
            assert!(
                tracker.is_awaiting_metadata(&child_a),
                "ChildStarted / ChildLifecycle must route into the tracker"
            );
            assert_eq!(
                tracker.metadata_fetch_dispatch_count(),
                1,
                "a Started followed by Lifecycle for the same run must fetch once"
            );
            assert!(
                !tracker.is_awaiting_metadata(&child_b),
                "an Opaque event must not touch the tracker"
            );
        });

        event_service.read(&app, |service, _| {
            assert!(
                service.has_pending_events(conversation_id),
                "ParentSelf inbox message must be delivered through handle_event_batch"
            );
        });
        history_model.read(&app, |model, _| {
            assert_eq!(
                model
                    .conversation(&conversation_id)
                    .and_then(|c| c.last_event_sequence()),
                Some(13),
                "Primary cursor must advance to the batch max sequence"
            );
        });
    });
}

#[test]
fn drain_family_events_primary_does_not_queue_delivery_for_an_external_harness_owner() {
    // The owner's turns are authored by an external harness (e.g. an ACP agent), so nothing
    // may be queued for native injection into it; the server wakes such runs itself. Child
    // tracking, watched-run status fan-out, and the Primary cursor all still advance.
    App::test((), |mut app| async move {
        initialize_settings_for_tests(&mut app);
        let (sender, _receiver) = std::sync::mpsc::sync_channel::<ModelEvent>(4);
        let mut global_resource_handles = GlobalResourceHandles::mock(&mut app);
        global_resource_handles.model_event_sender = Some(sender);
        app.add_singleton_model(|_| GlobalResourceHandlesProvider::new(global_resource_handles));

        let history_model =
            app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));
        let event_service = app.add_singleton_model(|_| OrchestrationEventService::default());

        let parent_task_id = make_parent_task_id_for_test(0xf6);
        let parent_run_id = parent_task_id.to_string();
        let child = make_parent_task_id_for_test(0xf7).to_string();

        let mut conversation = AIConversation::new(false, false);
        conversation.set_run_id(parent_run_id.clone());
        conversation.set_driver(ConversationDriver::ExternalHarness);
        let conversation_id = conversation.id();
        let terminal_view_id = warpui::EntityId::new();
        history_model.update(&mut app, |model, ctx| {
            model.restore_conversations(terminal_view_id, vec![conversation], ctx);
        });

        let mut mock = MockAIClient::new();
        mock.expect_update_event_sequence_on_server()
            .returning(|_, _| Ok(()));
        // Child discovery kicks off placeholder / tracker metadata fetches in the background;
        // they are not under test here.
        mock.expect_get_ambient_agent_task()
            .returning(|_| Err(anyhow::anyhow!("not under test")));
        let ai_client: Arc<dyn AIClient> = Arc::new(mock);
        let server_api = ServerApiProvider::new_for_test().get();
        let streamer = app.add_singleton_model(|ctx| {
            OrchestrationEventStreamer::new_with_clients_for_test(ai_client, server_api, ctx)
        });
        let watched_statuses = Rc::new(RefCell::new(Vec::new()));
        app.update(|ctx| {
            let watched_statuses = Rc::clone(&watched_statuses);
            ctx.subscribe_to_model(&streamer, move |_, event, _| {
                if let OrchestrationEventStreamerEvent::WatchedRunStatusChanged {
                    run_id,
                    status,
                    ..
                } = event
                {
                    watched_statuses
                        .borrow_mut()
                        .push((run_id.clone(), status.clone()));
                }
            });
        });

        // Non-terminal child lifecycle events only: a terminal one would also evict the child's
        // cached task through `AgentConversationsModel`, which this fixture does not register.
        let events = vec![
            make_seq_event("child_agent_started", &parent_run_id, Some(&child), 20),
            make_seq_event("run_in_progress", &child, None, 21),
            make_seq_event("new_message", &parent_run_id, Some("msg-1"), 22),
            make_seq_event("run_blocked", &child, None, 23),
        ];
        let messages = vec![ReceivedMessageInput {
            message_id: "msg-1".to_string(),
            sender_agent_id: child.clone(),
            addresses: vec![parent_run_id.clone()],
            subject: "done".to_string(),
            message_body: "body".to_string(),
        }];

        streamer.update(&mut app, |me, ctx| {
            let tracker = OrchestrationChildTracker::new(parent_task_id);
            let tracker = me.drain_family_events(
                conversation_id,
                &parent_run_id,
                FamilyDrainMode::Primary,
                tracker,
                0,
                events,
                messages,
                ctx,
            );
            assert!(
                tracker.is_awaiting_metadata(&child),
                "child discovery must still route into the tracker"
            );
        });

        event_service.read(&app, |service, _| {
            assert!(
                !service.has_pending_events(conversation_id),
                "neither the inbox message nor the child lifecycle may be queued for injection"
            );
        });
        assert_eq!(
            *watched_statuses.borrow(),
            vec![
                (child.clone(), ConversationStatus::InProgress),
                (
                    child.clone(),
                    ConversationStatus::Blocked {
                        blocked_action: String::new(),
                    },
                ),
            ],
            "watched-run status updates still reach the pill bar"
        );
        history_model.read(&app, |model, _| {
            assert_eq!(
                model
                    .conversation(&conversation_id)
                    .and_then(|c| c.last_event_sequence()),
                Some(23),
                "the Primary cursor must still advance past the dropped events"
            );
        });
    });
}

#[test]
fn drain_family_events_observer_advances_cursor_without_server_push() {
    // Observer routes child lifecycle to the tracker and persists the cursor
    // locally, but must never push the server cursor. The mock has no
    // expectation for `update_event_sequence_on_server`, so it panics if the
    // Observer path attempts the push.
    App::test((), |mut app| async move {
        initialize_settings_for_tests(&mut app);
        let (sender, _receiver) = std::sync::mpsc::sync_channel::<ModelEvent>(4);
        let mut global_resource_handles = GlobalResourceHandles::mock(&mut app);
        global_resource_handles.model_event_sender = Some(sender);
        app.add_singleton_model(|_| GlobalResourceHandlesProvider::new(global_resource_handles));

        let history_model =
            app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));

        let parent_task_id = make_parent_task_id_for_test(0xf4);
        let parent_run_id = parent_task_id.to_string();
        let child = make_parent_task_id_for_test(0xf5).to_string();

        // Viewer placeholder: a shared-session view (is_viewing_shared_session).
        let placeholder = AIConversation::new(true, false);
        let placeholder_id = placeholder.id();
        let terminal_view_id = warpui::EntityId::new();
        history_model.update(&mut app, |model, ctx| {
            model.restore_conversations(terminal_view_id, vec![placeholder], ctx);
        });

        let ai_client: Arc<dyn AIClient> = Arc::new(MockAIClient::new());
        let server_api = ServerApiProvider::new_for_test().get();
        let streamer = app.add_singleton_model(|ctx| {
            OrchestrationEventStreamer::new_with_clients_for_test(ai_client, server_api, ctx)
        });

        let events = vec![
            make_seq_event("run_in_progress", &child, None, 7),
            make_seq_event("new_message", &parent_run_id, Some("msg-9"), 8),
        ];

        streamer.update(&mut app, |me, ctx| {
            let tracker = OrchestrationChildTracker::new(parent_task_id);
            let tracker = me.drain_family_events(
                placeholder_id,
                &parent_run_id,
                FamilyDrainMode::Observer,
                tracker,
                0,
                events,
                Vec::new(),
                ctx,
            );
            assert!(
                tracker.is_awaiting_metadata(&child),
                "child lifecycle must route into the Observer tracker"
            );
        });

        history_model.read(&app, |model, _| {
            assert_eq!(
                model
                    .conversation(&placeholder_id)
                    .and_then(|c| c.last_event_sequence()),
                Some(8),
                "Observer cursor must advance locally to the batch max sequence"
            );
        });
    });
}

// ---- should_register_parent_on_wait eligibility ---------------------------

#[test]
fn wait_registration_eligibility_child_conversation_is_eligible() {
    // A child conversation must be eligible: with multi-level orchestration
    // a mid-tree node can have children of its own to discover.
    App::test((), |mut app| async move {
        let history_model =
            app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));
        let mut conversation = AIConversation::new(false, false);
        conversation.set_run_id("550e8400-e29b-41d4-a716-446655440526".to_string());
        conversation.set_parent_agent_id("550e8400-e29b-41d4-a716-4466554405fe".to_string());
        let conversation_id = conversation.id();
        let terminal_view_id = warpui::EntityId::new();
        history_model.update(&mut app, |model, ctx| {
            model.restore_conversations(terminal_view_id, vec![conversation], ctx);
        });

        let poller = streamer_with_no_fetch_expected(&mut app);
        poller.read(&app, |me, ctx| {
            assert!(me.should_register_parent_on_wait(conversation_id, ctx));
        });
    });
}

#[test]
fn wait_registration_eligibility_excludes_remote_run_views() {
    // A remote-child placeholder is a passive view of a run executing in
    // another process; that process owns the inbox and the registration.
    App::test((), |mut app| async move {
        let history_model =
            app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));
        let mut conversation = AIConversation::new(false, false);
        conversation.set_run_id("550e8400-e29b-41d4-a716-446655440528".to_string());
        conversation.mark_as_remote_child();
        let conversation_id = conversation.id();
        let terminal_view_id = warpui::EntityId::new();
        history_model.update(&mut app, |model, ctx| {
            model.restore_conversations(terminal_view_id, vec![conversation], ctx);
        });

        let poller = streamer_with_no_fetch_expected(&mut app);
        poller.read(&app, |me, ctx| {
            assert!(!me.should_register_parent_on_wait(conversation_id, ctx));
        });
    });
}

#[test]
fn wait_registration_eligibility_excludes_established_parents() {
    // Once the parent role exists (a watched child run_id), the live
    // ancestor stream discovers new children; no wait-time re-fetch.
    App::test((), |mut app| async move {
        let history_model =
            app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));
        let own_run_id = "550e8400-e29b-41d4-a716-446655440529";
        let mut conversation = AIConversation::new(false, false);
        conversation.set_run_id(own_run_id.to_string());
        let conversation_id = conversation.id();
        let terminal_view_id = warpui::EntityId::new();
        history_model.update(&mut app, |model, ctx| {
            model.restore_conversations(terminal_view_id, vec![conversation], ctx);
        });

        let poller = streamer_with_no_fetch_expected(&mut app);
        poller.update(&mut app, |me, _| {
            let stream = me.streams.entry(conversation_id).or_default();
            stream.watched_run_ids.insert(own_run_id.to_string());
            stream.watched_run_ids.insert("child-1".to_string());
        });
        poller.read(&app, |me, ctx| {
            assert!(!me.should_register_parent_on_wait(conversation_id, ctx));
        });
    });
}

#[test]
fn wait_registration_mid_tree_child_with_children_registers_as_parent() {
    // Multi-level orchestration: a mid-tree node is both a child and a
    // parent. When its wait-time fetch reports children, it must take the
    // parent role and open the parent-family ancestor stream just like a
    // root orchestrator.
    App::test((), |mut app| async move {
        let history_model =
            app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));
        let own_run_id = "550e8400-e29b-41d4-a716-446655440524";
        let mut conversation = AIConversation::new(false, false);
        conversation.set_run_id(own_run_id.to_string());
        conversation.set_parent_agent_id("550e8400-e29b-41d4-a716-4466554405fd".to_string());
        let conversation_id = conversation.id();
        let terminal_view_id = warpui::EntityId::new();
        history_model.update(&mut app, |model, ctx| {
            model.restore_conversations(terminal_view_id, vec![conversation], ctx);
            model.update_conversation_status(
                terminal_view_id,
                conversation_id,
                ConversationStatus::InProgress,
                ctx,
            );
        });

        let ai_client: Arc<dyn AIClient> = Arc::new(MockAIClient::new());
        let server_api = ServerApiProvider::new_for_test().get();
        let poller = app.add_singleton_model(|ctx| {
            OrchestrationEventStreamer::new_with_clients_for_test(ai_client, server_api, ctx)
        });

        let consumer_id = warpui::EntityId::new();
        poller.update(&mut app, |me, _| {
            let stream = me.streams.entry(conversation_id).or_default();
            stream.watched_run_ids.insert(own_run_id.to_string());
            stream.consumers.insert(consumer_id);
        });

        poller.update(&mut app, |me, ctx| {
            me.finish_register_parent_on_wait(
                conversation_id,
                Ok(make_ambient_task_with_children(vec![
                    "grandchild-run-1".to_string(),
                ])),
                ctx,
            );
        });

        poller.read(&app, |me, ctx| {
            assert!(
                me.is_parent_agent_conversation(conversation_id, ctx),
                "a mid-tree child with children must take the parent role"
            );
            match connected_filter(me, conversation_id) {
                Some(AgentEventFilter::AncestorRunId {
                    ancestor_run_id,
                    include_self,
                }) => {
                    assert_eq!(ancestor_run_id, own_run_id);
                    assert!(include_self);
                }
                other => panic!("expected AncestorRunId include_self filter, got {other:?}"),
            }
        });
    });
}

#[test]
fn register_parent_on_wait_already_parent_is_idempotent() {
    // A second call when the conversation is already a known parent must not
    // re-fetch or churn the open ancestor stream.
    App::test((), |mut app| async move {
        let history_model =
            app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));
        let own_run_id = "550e8400-e29b-41d4-a716-446655440525";
        let mut conversation = AIConversation::new(false, false);
        conversation.set_run_id(own_run_id.to_string());
        let conversation_id = conversation.id();
        let terminal_view_id = warpui::EntityId::new();
        history_model.update(&mut app, |model, ctx| {
            model.restore_conversations(terminal_view_id, vec![conversation], ctx);
            model.update_conversation_status(
                terminal_view_id,
                conversation_id,
                ConversationStatus::InProgress,
                ctx,
            );
        });

        let poller = streamer_with_no_fetch_expected(&mut app);
        let consumer_id = warpui::EntityId::new();
        poller.update(&mut app, |me, ctx| {
            let stream = me.streams.entry(conversation_id).or_default();
            stream.consumers.insert(consumer_id);
            stream.watched_run_ids.insert(own_run_id.to_string());
            stream.watched_run_ids.insert("child-1".to_string());
            me.start_sse_connection(conversation_id, ctx);
        });
        poller.read(&app, |me, _| {
            assert_eq!(sse_generation(me, conversation_id), Some(0));
        });

        poller.update(&mut app, |me, ctx| {
            me.register_parent_on_wait(conversation_id, ctx);
        });
        poller.read(&app, |me, _| {
            assert_eq!(
                sse_generation(me, conversation_id),
                Some(0),
                "an already-parent wait must not churn the open ancestor stream"
            );
        });
    });
}

#[test]
fn register_parent_on_wait_without_self_run_id_is_noop() {
    // No run_id yet means there is nothing to query the server with; the call
    // is a no-op and the next wait re-checks.
    App::test((), |mut app| async move {
        let history_model =
            app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));
        // Intentionally leave run_id unset.
        let conversation = AIConversation::new(false, false);
        let conversation_id = conversation.id();
        let terminal_view_id = warpui::EntityId::new();
        history_model.update(&mut app, |model, ctx| {
            model.restore_conversations(terminal_view_id, vec![conversation], ctx);
            model.update_conversation_status(
                terminal_view_id,
                conversation_id,
                ConversationStatus::InProgress,
                ctx,
            );
        });

        let poller = streamer_with_no_fetch_expected(&mut app);
        poller.update(&mut app, |me, ctx| {
            me.register_parent_on_wait(conversation_id, ctx);
        });
        poller.read(&app, |me, _| {
            assert!(connected_filter(me, conversation_id).is_none());
        });
    });
}

/// A finished exchange whose output echoes `message_id` in a `MessagesReceivedFromAgents` chunk.
fn exchange_echoing_message(message_id: &str) -> AIAgentExchange {
    let output = AIAgentOutput {
        messages: vec![AIAgentOutputMessage::messages_received_from_agents(
            MessageId::new("output-message".to_string()),
            vec![ReceivedMessageDisplay {
                message_id: message_id.to_string(),
                sender_agent_id: "parent-run".to_string(),
                addresses: vec!["child-run".to_string()],
                subject: "subject".to_string(),
                message_body: "body".to_string(),
            }],
        )],
        ..Default::default()
    };
    AIAgentExchange {
        id: AIAgentExchangeId::new(),
        input: vec![],
        output_status: AIAgentOutputStatus::Finished {
            finished_output: FinishedAIAgentOutput::Success {
                output: Shared::new(output),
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

/// Gives `conversation` one exchange that echoes `message_id`, then reports that exchange as
/// updated `updates` times. The returned receiver sees every resulting delivery confirmation.
fn report_echoed_message(
    app: &mut App,
    mut conversation: AIConversation,
    message_id: &'static str,
    updates: usize,
) -> std::sync::mpsc::Receiver<String> {
    let history_model =
        app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));
    let exchange = exchange_echoing_message(message_id);
    let exchange_id = exchange.id;
    conversation.append_root_exchange_for_test(exchange);
    let conversation_id = conversation.id();
    history_model.update(app, |model, ctx| {
        model.restore_conversations(warpui::EntityId::new(), vec![conversation], ctx);
    });

    let (sender, receiver) = std::sync::mpsc::channel::<String>();
    let mut mock = MockAIClient::new();
    mock.expect_mark_message_delivered().returning(move |id| {
        sender.send(id.to_string()).unwrap();
        Ok(())
    });
    let ai_client: Arc<dyn AIClient> = Arc::new(mock);
    let server_api = ServerApiProvider::new_for_test().get();
    let streamer = app.add_singleton_model(|ctx| {
        OrchestrationEventStreamer::new_with_clients_for_test(ai_client, server_api, ctx)
    });

    streamer.update(app, |me, ctx| {
        for _ in 0..updates {
            me.on_streaming_exchange_updated(conversation_id, exchange_id, ctx);
        }
    });
    receiver
}

#[test]
fn echoed_message_is_confirmed_delivered_once_across_repeated_exchange_updates() {
    App::test((), |mut app| async move {
        let receiver =
            report_echoed_message(&mut app, AIConversation::new(false, false), "message-1", 2);

        assert_eq!(
            receiver.recv_timeout(Duration::from_secs(5)),
            Ok("message-1".to_string()),
            "an echoed message must be confirmed delivered even though this streamer never hydrated it"
        );
        assert!(
            receiver.recv_timeout(Duration::from_millis(200)).is_err(),
            "a second update of the same exchange must not confirm the same id again"
        );
    });
}

#[test]
fn shared_session_viewer_does_not_confirm_delivery_for_echoed_messages() {
    App::test((), |mut app| async move {
        let receiver =
            report_echoed_message(&mut app, AIConversation::new(true, false), "message-1", 1);

        assert!(
            receiver.recv_timeout(Duration::from_millis(200)).is_err(),
            "only the recipient's own process confirms delivery, never a viewer"
        );
    });
}

/// Negotiates `sessionLifecycleEvents` on `server_api` for `task_id` through the real GraphQL
/// bootstrap path.
#[cfg(not(target_family = "wasm"))]
async fn negotiate_session_lifecycle_events(server_api: &ServerApi, task_id: &str, selected: bool) {
    let _flag = warp_features::FeatureFlag::SessionLifecycleEvents.override_enabled(true);
    let response = serde_json::json!({
        "data": {
            "task": {
                "__typename": "TaskOutput",
                "task": {
                    "executionConfig": {
                        "sessionLifecycleEvents": selected,
                        "taskId": task_id,
                        "executionId": "1",
                        "teamId": null,
                        "conversationId": null,
                        "parentRunId": null,
                        "harness": "OZ",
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
    let request = {
        let mut server = warp_core::channel::ChannelState::mock_server();
        server
            .mock("POST", "/graphql/v2")
            .match_query(mockito::Matcher::UrlEncoded(
                "op".into(),
                "ExecutionBootstrap".into(),
            ))
            .with_status(200)
            .with_body(response.to_string())
            .expect(1)
            .create()
    };
    server_api
        .get_execution_bootstrap(task_id, "1", "workload-token".into(), false, false)
        .await
        .unwrap();
    request.assert();
}

#[cfg(not(target_family = "wasm"))]
fn exchange_echoing_messages_and_events(
    message_ids: &[&str],
    event_ids: &[&str],
) -> AIAgentExchange {
    let mut messages = Vec::new();
    if !message_ids.is_empty() {
        messages.push(AIAgentOutputMessage::messages_received_from_agents(
            MessageId::new("output-messages".to_string()),
            message_ids
                .iter()
                .map(|message_id| ReceivedMessageDisplay {
                    message_id: (*message_id).to_string(),
                    sender_agent_id: "child-run".to_string(),
                    addresses: vec!["parent-run".to_string()],
                    subject: "subject".to_string(),
                    message_body: "body".to_string(),
                })
                .collect(),
        ));
    }
    if !event_ids.is_empty() {
        messages.push(AIAgentOutputMessage::events_from_agents(
            MessageId::new("output-events".to_string()),
            event_ids.iter().map(|id| (*id).to_string()).collect(),
        ));
    }
    let output = AIAgentOutput {
        messages,
        ..Default::default()
    };
    AIAgentExchange {
        id: AIAgentExchangeId::new(),
        input: vec![],
        output_status: AIAgentOutputStatus::Finished {
            finished_output: FinishedAIAgentOutput::Success {
                output: Shared::new(output),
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

#[cfg(not(target_family = "wasm"))]
#[test]
#[serial_test::serial]
fn echoed_messages_and_lifecycle_events_are_batch_confirmed_once_when_session_lifecycle_enabled() {
    App::test((), |mut app| async move {
        let run_id = "550e8400-e29b-41d4-a716-446655440910";
        let server_api = ServerApiProvider::new_for_test().get();
        negotiate_session_lifecycle_events(&server_api, run_id, true).await;

        let history_model =
            app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));
        let mut conversation = AIConversation::new(false, false);
        conversation.set_run_id(run_id.to_string());
        let exchange =
            exchange_echoing_messages_and_events(&["msg-1", "msg-1"], &["evt-1", "evt-2"]);
        let exchange_id = exchange.id;
        conversation.append_root_exchange_for_test(exchange);
        let conversation_id = conversation.id();
        history_model.update(&mut app, |model, ctx| {
            model.restore_conversations(warpui::EntityId::new(), vec![conversation], ctx);
        });

        let (ack_tx, ack_rx) = async_channel::bounded::<serde_json::Value>(2);
        let batch_ack = {
            let mut server = warp_core::channel::ChannelState::mock_server();
            server
                .mock("POST", "/api/v1/harness-support/inputs/delivered")
                .match_header(
                    warp_server_client::base_client::CLOUD_AGENT_ID_HEADER,
                    run_id,
                )
                .with_status(200)
                .with_body_from_request(move |request| {
                    let body: serde_json::Value =
                        serde_json::from_slice(request.body().unwrap()).unwrap();
                    let _ = ack_tx.try_send(body);
                    Vec::new()
                })
                .expect(1)
                .create()
        };

        let ai_client: Arc<dyn AIClient> = Arc::new(MockAIClient::new());
        let streamer = app.add_singleton_model(|ctx| {
            OrchestrationEventStreamer::new_with_clients_for_test(ai_client, server_api, ctx)
        });

        streamer.update(&mut app, |me, ctx| {
            me.on_streaming_exchange_updated(conversation_id, exchange_id, ctx);
            me.on_streaming_exchange_updated(conversation_id, exchange_id, ctx);
        });

        let payload = ack_rx.recv().await.unwrap();
        assert_eq!(
            payload,
            serde_json::json!({
                "message_ids": ["msg-1"],
                "lifecycle_event_ids": ["evt-1", "evt-2"]
            })
        );
        // Trigger a third update after completion to verify confirmed IDs stay deduplicated.
        streamer.update(&mut app, |me, ctx| {
            me.on_streaming_exchange_updated(conversation_id, exchange_id, ctx);
        });
        warpui::r#async::Timer::after(Duration::from_millis(50)).await;
        assert!(ack_rx.try_recv().is_err());
        batch_ack.assert();
    });
}

#[cfg(not(target_family = "wasm"))]
#[test]
#[serial_test::serial]
fn transiently_failed_delivery_confirmation_retries_without_another_update() {
    App::test((), |mut app| async move {
        let run_id = "550e8400-e29b-41d4-a716-446655440913";
        let server_api = ServerApiProvider::new_for_test().get();
        negotiate_session_lifecycle_events(&server_api, run_id, true).await;

        let history_model =
            app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));
        let mut conversation = AIConversation::new(false, false);
        conversation.set_run_id(run_id.to_string());
        let exchange = exchange_echoing_messages_and_events(&["msg-retry"], &["evt-retry"]);
        let exchange_id = exchange.id;
        conversation.append_root_exchange_for_test(exchange);
        let conversation_id = conversation.id();
        history_model.update(&mut app, |model, ctx| {
            model.restore_conversations(warpui::EntityId::new(), vec![conversation], ctx);
        });

        let (first_tx, first_rx) = async_channel::bounded::<()>(1);
        let first_attempt = {
            let mut server = warp_core::channel::ChannelState::mock_server();
            server
                .mock("POST", "/api/v1/harness-support/inputs/delivered")
                .match_header(
                    warp_server_client::base_client::CLOUD_AGENT_ID_HEADER,
                    run_id,
                )
                .with_status(503)
                .with_body_from_request(move |_| {
                    let _ = first_tx.try_send(());
                    Vec::new()
                })
                .expect(1)
                .create()
        };
        let (second_tx, second_rx) = async_channel::bounded::<serde_json::Value>(1);
        let second_attempt = {
            let mut server = warp_core::channel::ChannelState::mock_server();
            server
                .mock("POST", "/api/v1/harness-support/inputs/delivered")
                .match_header(
                    warp_server_client::base_client::CLOUD_AGENT_ID_HEADER,
                    run_id,
                )
                .with_status(200)
                .with_body_from_request(move |request| {
                    let body: serde_json::Value =
                        serde_json::from_slice(request.body().unwrap()).unwrap();
                    let _ = second_tx.try_send(body);
                    Vec::new()
                })
                .expect(1)
                .create()
        };

        let ai_client: Arc<dyn AIClient> = Arc::new(MockAIClient::new());
        let streamer = app.add_singleton_model(|ctx| {
            OrchestrationEventStreamer::new_with_clients_for_test(ai_client, server_api, ctx)
        });

        streamer.update(&mut app, |me, ctx| {
            me.on_streaming_exchange_updated(conversation_id, exchange_id, ctx);
        });
        first_rx.recv().await.unwrap();
        let retried_payload = second_rx.recv().await.unwrap();
        assert_eq!(
            retried_payload,
            serde_json::json!({
                "message_ids": ["msg-retry"],
                "lifecycle_event_ids": ["evt-retry"]
            })
        );
        first_attempt.assert();
        second_attempt.assert();
    });
}

#[cfg(not(target_family = "wasm"))]
#[test]
#[serial_test::serial]
fn permanently_failed_delivery_confirmation_retries_on_subsequent_exchange_update() {
    App::test((), |mut app| async move {
        let run_id = "550e8400-e29b-41d4-a716-446655440911";
        let server_api = ServerApiProvider::new_for_test().get();
        negotiate_session_lifecycle_events(&server_api, run_id, true).await;

        let history_model =
            app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));
        let mut conversation = AIConversation::new(false, false);
        conversation.set_run_id(run_id.to_string());
        let exchange = exchange_echoing_messages_and_events(&["msg-retry"], &["evt-retry"]);
        let exchange_id = exchange.id;
        conversation.append_root_exchange_for_test(exchange);
        let conversation_id = conversation.id();
        history_model.update(&mut app, |model, ctx| {
            model.restore_conversations(warpui::EntityId::new(), vec![conversation], ctx);
        });

        let (first_tx, first_rx) = async_channel::bounded::<()>(1);
        let first_attempt = {
            let mut server = warp_core::channel::ChannelState::mock_server();
            server
                .mock("POST", "/api/v1/harness-support/inputs/delivered")
                .match_header(
                    warp_server_client::base_client::CLOUD_AGENT_ID_HEADER,
                    run_id,
                )
                .with_status(400)
                .with_body_from_request(move |_| {
                    let _ = first_tx.try_send(());
                    Vec::new()
                })
                .expect(1)
                .create()
        };
        let (second_tx, second_rx) = async_channel::bounded::<serde_json::Value>(1);
        let second_attempt = {
            let mut server = warp_core::channel::ChannelState::mock_server();
            server
                .mock("POST", "/api/v1/harness-support/inputs/delivered")
                .match_header(
                    warp_server_client::base_client::CLOUD_AGENT_ID_HEADER,
                    run_id,
                )
                .with_status(200)
                .with_body_from_request(move |request| {
                    let body: serde_json::Value =
                        serde_json::from_slice(request.body().unwrap()).unwrap();
                    let _ = second_tx.try_send(body);
                    Vec::new()
                })
                .expect(1)
                .create()
        };

        let ai_client: Arc<dyn AIClient> = Arc::new(MockAIClient::new());
        let streamer = app.add_singleton_model(|ctx| {
            OrchestrationEventStreamer::new_with_clients_for_test(ai_client, server_api, ctx)
        });

        streamer.update(&mut app, |me, ctx| {
            me.on_streaming_exchange_updated(conversation_id, exchange_id, ctx);
        });
        first_rx.recv().await.unwrap();
        // Wait for the spawned callback to clear the failed IDs from the dedupe sets.
        let deadline = instant::Instant::now() + Duration::from_secs(2);
        while streamer.read(&app, |me, _| {
            me.streams
                .get(&conversation_id)
                .is_some_and(|s| !s.confirmed_message_ids.is_empty())
        }) {
            assert!(
                instant::Instant::now() < deadline,
                "failed batch confirmation should roll back dedupe sets"
            );
            warpui::r#async::Timer::after(Duration::from_millis(10)).await;
        }

        streamer.update(&mut app, |me, ctx| {
            me.on_streaming_exchange_updated(conversation_id, exchange_id, ctx);
        });
        let retried_payload = second_rx.recv().await.unwrap();
        assert_eq!(
            retried_payload,
            serde_json::json!({
                "message_ids": ["msg-retry"],
                "lifecycle_event_ids": ["evt-retry"]
            })
        );
        first_attempt.assert();
        second_attempt.assert();
    });
}

#[cfg(not(target_family = "wasm"))]
#[test]
#[serial_test::serial]
fn echoed_followups_are_confirmed_once_without_session_lifecycle_events() {
    App::test((), |mut app| async move {
        let run_id = "550e8400-e29b-41d4-a716-446655440914";
        let server_api = ServerApiProvider::new_for_test().get();
        negotiate_session_lifecycle_events(&server_api, run_id, false).await;

        let user_query = |id: &str, followup_id: &str| api::Message {
            id: id.to_string(),
            task_id: "root".to_string(),
            message: Some(api::message::Message::UserQuery(api::message::UserQuery {
                query: "please continue".to_string(),
                followup_ids: vec![followup_id.to_string()],
                ..Default::default()
            })),
            ..Default::default()
        };
        let history_model =
            app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));
        let mut conversation = AIConversation::new_restored(
            AIConversationId::new(),
            vec![api::Task {
                id: "root".to_string(),
                messages: vec![
                    user_query("earlier", "followup-earlier"),
                    user_query("current", "followup-current"),
                ],
                ..Default::default()
            }],
            None,
        )
        .unwrap();
        conversation.set_run_id(run_id.to_string());
        let mut exchange = exchange_echoing_messages_and_events(&[], &[]);
        exchange.added_message_ids = [MessageId::new("current".to_string())].into();
        let exchange_id = exchange.id;
        conversation.append_root_exchange_for_test(exchange);
        let conversation_id = conversation.id();
        history_model.update(&mut app, |model, ctx| {
            model.restore_conversations(warpui::EntityId::new(), vec![conversation], ctx);
        });

        let (ack_tx, ack_rx) = async_channel::bounded::<serde_json::Value>(2);
        let batch_ack = {
            let mut server = warp_core::channel::ChannelState::mock_server();
            server
                .mock("POST", "/api/v1/harness-support/inputs/delivered")
                .match_header(
                    warp_server_client::base_client::CLOUD_AGENT_ID_HEADER,
                    run_id,
                )
                .with_status(200)
                .with_body_from_request(move |request| {
                    let body = serde_json::from_slice(request.body().unwrap()).unwrap();
                    let _ = ack_tx.try_send(body);
                    Vec::new()
                })
                .expect(1)
                .create()
        };

        let ai_client: Arc<dyn AIClient> = Arc::new(MockAIClient::new());
        let streamer = app.add_singleton_model(|ctx| {
            OrchestrationEventStreamer::new_with_clients_for_test(ai_client, server_api, ctx)
        });
        streamer.update(&mut app, |me, ctx| {
            me.on_streaming_exchange_updated(conversation_id, exchange_id, ctx);
            me.on_streaming_exchange_updated(conversation_id, exchange_id, ctx);
        });

        assert_eq!(
            ack_rx.recv().await.unwrap(),
            serde_json::json!({
                "message_ids": [],
                "lifecycle_event_ids": [],
                "followup_ids": ["followup-current"]
            })
        );
        warpui::r#async::Timer::after(Duration::from_millis(50)).await;
        assert!(ack_rx.is_empty());
        batch_ack.assert();
    });
}

#[cfg(not(target_family = "wasm"))]
#[test]
#[serial_test::serial]
fn echoed_lifecycle_events_are_ignored_and_messages_use_legacy_ack_when_session_lifecycle_disabled()
{
    App::test((), |mut app| async move {
        let run_id = "550e8400-e29b-41d4-a716-446655440912";
        let server_api = ServerApiProvider::new_for_test().get();
        negotiate_session_lifecycle_events(&server_api, run_id, false).await;

        let history_model =
            app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));
        let mut conversation = AIConversation::new(false, false);
        conversation.set_run_id(run_id.to_string());
        let exchange = exchange_echoing_messages_and_events(&["msg-legacy"], &["evt-ignored"]);
        let exchange_id = exchange.id;
        conversation.append_root_exchange_for_test(exchange);
        let conversation_id = conversation.id();
        history_model.update(&mut app, |model, ctx| {
            model.restore_conversations(warpui::EntityId::new(), vec![conversation], ctx);
        });

        let (legacy_tx, legacy_rx) = async_channel::bounded::<()>(1);
        let legacy_ack = {
            let mut server = warp_core::channel::ChannelState::mock_server();
            server
                .mock("POST", "/api/v1/agent/messages/msg-legacy/delivered")
                .with_status(200)
                .with_body_from_request(move |_| {
                    let _ = legacy_tx.try_send(());
                    Vec::new()
                })
                .expect(1)
                .create()
        };
        let batch_ack = {
            let mut server = warp_core::channel::ChannelState::mock_server();
            server
                .mock("POST", "/api/v1/harness-support/inputs/delivered")
                .expect(0)
                .create()
        };

        let ai_client: Arc<dyn AIClient> = Arc::new(MockAIClient::new());
        let streamer = app.add_singleton_model(|ctx| {
            OrchestrationEventStreamer::new_with_clients_for_test(ai_client, server_api, ctx)
        });

        streamer.update(&mut app, |me, ctx| {
            me.on_streaming_exchange_updated(conversation_id, exchange_id, ctx);
        });
        legacy_rx.recv().await.unwrap();
        legacy_ack.assert();
        batch_ack.assert();
    });
}

#[cfg(not(target_family = "wasm"))]
#[test]
#[serial_test::serial]
fn handle_event_batch_suppresses_sse_lifecycle_injection_while_preserving_status_updates() {
    for session_lifecycle_enabled in [false, true] {
        App::test((), |mut app| async move {
            initialize_settings_for_tests(&mut app);
            let (sender, _receiver) = std::sync::mpsc::sync_channel::<ModelEvent>(4);
            let mut global_resource_handles = GlobalResourceHandles::mock(&mut app);
            global_resource_handles.model_event_sender = Some(sender);
            app.add_singleton_model(|_| {
                GlobalResourceHandlesProvider::new(global_resource_handles)
            });

            let history_model =
                app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));
            let event_service = app.add_singleton_model(|_| OrchestrationEventService::default());

            let parent_task_id = make_parent_task_id_for_test(0xf8);
            let parent_run_id = parent_task_id.to_string();
            let child_run_id = make_parent_task_id_for_test(0xf9).to_string();

            let mut conversation = AIConversation::new(false, false);
            conversation.set_run_id(parent_run_id.clone());
            let conversation_id = conversation.id();
            history_model.update(&mut app, |model, ctx| {
                model.restore_conversations(warpui::EntityId::new(), vec![conversation], ctx);
            });

            let server_api = ServerApiProvider::new_for_test().get();
            negotiate_session_lifecycle_events(
                &server_api,
                &parent_run_id,
                session_lifecycle_enabled,
            )
            .await;

            let mut mock = MockAIClient::new();
            mock.expect_update_event_sequence_on_server()
                .returning(|_, _| Ok(()));
            let ai_client: Arc<dyn AIClient> = Arc::new(mock);
            let streamer = app.add_singleton_model(|ctx| {
                OrchestrationEventStreamer::new_with_clients_for_test(ai_client, server_api, ctx)
            });
            let watched_statuses = Rc::new(RefCell::new(Vec::new()));
            app.update(|ctx| {
                let watched_statuses = Rc::clone(&watched_statuses);
                ctx.subscribe_to_model(&streamer, move |_, event, _| {
                    if let OrchestrationEventStreamerEvent::WatchedRunStatusChanged {
                        run_id,
                        status,
                        ..
                    } = event
                    {
                        watched_statuses
                            .borrow_mut()
                            .push((run_id.clone(), status.clone()));
                    }
                });
            });

            let events = vec![make_seq_event("run_in_progress", &child_run_id, None, 31)];
            streamer.update(&mut app, |me, ctx| {
                me.handle_event_batch(conversation_id, &parent_run_id, 0, events, vec![], ctx);
            });

            event_service.read(&app, |service, _| {
                assert_eq!(
                    service.has_pending_events(conversation_id),
                    !session_lifecycle_enabled,
                    "SSE lifecycle injection must be suppressed iff session_lifecycle_events is negotiated"
                );
            });
            assert_eq!(
                *watched_statuses.borrow(),
                vec![(child_run_id, ConversationStatus::InProgress)],
                "UI status updates must still emit regardless of session_lifecycle_events"
            );
            history_model.read(&app, |model, _| {
                assert_eq!(
                    model
                        .conversation(&conversation_id)
                        .and_then(|c| c.last_event_sequence()),
                    Some(31),
                );
            });
        });
    }
}
