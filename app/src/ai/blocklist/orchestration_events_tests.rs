#![allow(deprecated)]
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use warp_multi_agent_api as api;

use super::*;
use crate::ai::agent::conversation::AIConversation;
// Helper for constructing lifecycle pending events with minimal boilerplate.
// Tests use this to focus on queue/coalescing behavior rather than payload setup.

fn lifecycle_pending_event(
    event_id: &str,
    sender_agent_id: &str,
    event_type: api::LifecycleEventType,
    attempt_count: i32,
) -> PendingEvent {
    let detail = match event_type {
        api::LifecycleEventType::Started => {
            Some(api::agent_event::lifecycle_event::Detail::Started(()))
        }
        api::LifecycleEventType::Idle => Some(api::agent_event::lifecycle_event::Detail::Idle(())),
        api::LifecycleEventType::Restarted => {
            Some(api::agent_event::lifecycle_event::Detail::Restarted(()))
        }
        api::LifecycleEventType::InProgress => {
            Some(api::agent_event::lifecycle_event::Detail::InProgress(()))
        }
        api::LifecycleEventType::Waiting => {
            Some(api::agent_event::lifecycle_event::Detail::Waiting(()))
        }
        api::LifecycleEventType::Succeeded => {
            Some(api::agent_event::lifecycle_event::Detail::Succeeded(()))
        }
        api::LifecycleEventType::Failed => Some(api::agent_event::lifecycle_event::Detail::Failed(
            api::agent_event::lifecycle_event::Failed {
                reason: String::new(),
                error_message: String::new(),
            },
        )),
        api::LifecycleEventType::Cancelled => Some(
            api::agent_event::lifecycle_event::Detail::Cancelled(Default::default()),
        ),
        api::LifecycleEventType::Blocked => {
            Some(api::agent_event::lifecycle_event::Detail::Blocked(
                api::agent_event::lifecycle_event::Blocked {
                    blocked_action: "run command".to_string(),
                },
            ))
        }
        api::LifecycleEventType::Errored => Some(
            api::agent_event::lifecycle_event::Detail::Errored(Default::default()),
        ),
        api::LifecycleEventType::Unspecified => None,
    };
    PendingEvent {
        event_id: event_id.to_string(),
        source_agent_id: sender_agent_id.to_string(),
        attempt_count,
        detail: PendingEventDetail::Lifecycle {
            event: api::AgentEvent {
                event_id: event_id.to_string(),
                occurred_at: None,
                event: Some(api::agent_event::Event::LifecycleEvent(
                    api::agent_event::LifecycleEvent {
                        sender_agent_id: sender_agent_id.to_string(),
                        detail,
                    },
                )),
            },
        },
    }
}

#[test]
fn waited_on_survives_status_coalescing_and_queue_cap() {
    let mut queue = vec![lifecycle_pending_event(
        "wait",
        "waiter",
        api::LifecycleEventType::Waiting,
        0,
    )];
    let next = lifecycle_pending_event("working", "waiter", api::LifecycleEventType::InProgress, 0);
    assert!(coalesce_lifecycle_events(&mut queue, &next).is_empty());
    queue.push(next);
    assert_eq!(enforce_lifecycle_queue_cap(&mut queue, 0), vec!["working"]);
    assert_eq!(queue.len(), 1);
    assert_eq!(queue[0].event_id, "wait");
}

fn message_pending_event(event_id: &str) -> PendingEvent {
    PendingEvent {
        event_id: event_id.to_string(),
        source_agent_id: "sender".to_string(),
        attempt_count: 0,
        detail: PendingEventDetail::Message {
            message_id: "message-1".to_string(),
            addresses: vec!["target".to_string()],
            subject: "subject".to_string(),
            message_body: "body".to_string(),
        },
    }
}

#[test]
fn test_coalesce_lifecycle_events_removes_supersedable_events_for_same_child() {
    let mut queue = vec![
        lifecycle_pending_event(
            "succeeded-a",
            "child-a",
            api::LifecycleEventType::Succeeded,
            0,
        ),
        lifecycle_pending_event(
            "in-progress-a",
            "child-a",
            api::LifecycleEventType::InProgress,
            0,
        ),
        lifecycle_pending_event("errored-a", "child-a", api::LifecycleEventType::Errored, 0),
        lifecycle_pending_event(
            "succeeded-b",
            "child-b",
            api::LifecycleEventType::Succeeded,
            0,
        ),
    ];

    let new_event = lifecycle_pending_event(
        "in-progress-a-new",
        "child-a",
        api::LifecycleEventType::InProgress,
        0,
    );

    let removed = coalesce_lifecycle_events(&mut queue, &new_event);
    // succeeded/in_progress transitions for the same sender are supersedable and should
    // be removed when a newer supersedable event arrives.

    assert_eq!(
        removed,
        vec!["succeeded-a".to_string(), "in-progress-a".to_string()]
    );
    assert_eq!(queue.len(), 2);
    assert_eq!(queue[0].event_id, "errored-a");
    assert_eq!(queue[1].event_id, "succeeded-b");
}

#[test]
fn test_coalesce_lifecycle_events_does_not_coalesce_for_non_supersedable_new_event() {
    let mut queue = vec![lifecycle_pending_event(
        "succeeded-a",
        "child-a",
        api::LifecycleEventType::Succeeded,
        0,
    )];
    let new_event =
        lifecycle_pending_event("errored-a", "child-a", api::LifecycleEventType::Errored, 0);

    let removed = coalesce_lifecycle_events(&mut queue, &new_event);

    assert!(removed.is_empty());
    assert_eq!(queue.len(), 1);
    assert_eq!(queue[0].event_id, "succeeded-a");
}

#[test]
fn test_enforce_lifecycle_queue_cap_drops_oldest_coalescable_events() {
    let mut queue = vec![
        message_pending_event("message"),
        lifecycle_pending_event(
            "cancelled",
            "child-a",
            api::LifecycleEventType::Cancelled,
            0,
        ),
        lifecycle_pending_event(
            "succeeded",
            "child-a",
            api::LifecycleEventType::Succeeded,
            0,
        ),
        lifecycle_pending_event(
            "in-progress",
            "child-b",
            api::LifecycleEventType::InProgress,
            0,
        ),
        lifecycle_pending_event("errored", "child-c", api::LifecycleEventType::Errored, 0),
    ];

    let dropped = enforce_lifecycle_queue_cap(&mut queue, 2);

    assert_eq!(
        dropped,
        vec!["succeeded".to_string(), "in-progress".to_string()]
    );
    assert_eq!(count_pending_lifecycle_events(&queue), 2);
    assert_eq!(queue.len(), 3);
    assert_eq!(queue[0].event_id, "message");
    assert_eq!(queue[1].event_id, "cancelled");
    assert_eq!(queue[2].event_id, "errored");
}

#[test]
fn test_enforce_lifecycle_queue_cap_keeps_critical_events_even_when_over_limit() {
    let mut queue = vec![
        lifecycle_pending_event(
            "cancelled-1",
            "child-a",
            api::LifecycleEventType::Cancelled,
            0,
        ),
        lifecycle_pending_event("errored-1", "child-a", api::LifecycleEventType::Errored, 0),
        lifecycle_pending_event("blocked-1", "child-b", api::LifecycleEventType::Blocked, 0),
    ];

    let dropped = enforce_lifecycle_queue_cap(&mut queue, 1);

    assert!(dropped.is_empty());
    assert_eq!(count_pending_lifecycle_events(&queue), 3);
}

#[test]
fn test_increment_attempt_and_partition_by_retry_limit() {
    let attempted = vec![
        lifecycle_pending_event("retryable", "child-a", api::LifecycleEventType::Started, 0),
        lifecycle_pending_event(
            "exhausted-at-limit",
            "child-b",
            api::LifecycleEventType::Idle,
            2,
        ),
        lifecycle_pending_event(
            "already-exhausted",
            "child-c",
            api::LifecycleEventType::Errored,
            3,
        ),
    ];

    let (retryable, exhausted) = increment_attempt_and_partition_by_retry_limit(attempted, 3);

    assert_eq!(retryable.len(), 1);
    assert_eq!(retryable[0].event_id, "retryable");
    assert_eq!(retryable[0].attempt_count, 1);

    assert_eq!(exhausted.len(), 2);
    assert_eq!(exhausted[0].event_id, "exhausted-at-limit");
    assert_eq!(exhausted[0].attempt_count, 3);
    assert_eq!(exhausted[1].event_id, "already-exhausted");
    assert_eq!(exhausted[1].attempt_count, 4);
}

#[test]
fn test_did_event_round_trip_through_server_matches_message_event_by_message_id() {
    let pending = PendingEvent {
        event_id: "event-1".to_string(),
        source_agent_id: "sender".to_string(),
        attempt_count: 0,
        detail: PendingEventDetail::Message {
            message_id: "message-1".to_string(),
            addresses: vec!["target".to_string()],
            subject: "subject".to_string(),
            message_body: "body".to_string(),
        },
    };

    let echoed_message_ids = HashSet::from(["message-1"]);
    let echoed_lifecycle_event_ids = HashSet::new();
    assert!(did_event_round_trip_through_server(
        &pending,
        &echoed_message_ids,
        &echoed_lifecycle_event_ids
    ));
}

#[test]
fn test_did_event_round_trip_through_server_matches_lifecycle_event_by_event_id() {
    let pending = lifecycle_pending_event(
        "lifecycle-event-1",
        "child-a",
        api::LifecycleEventType::Idle,
        0,
    );

    let echoed_message_ids = HashSet::new();
    let echoed_lifecycle_event_ids = HashSet::from(["lifecycle-event-1"]);
    assert!(did_event_round_trip_through_server(
        &pending,
        &echoed_message_ids,
        &echoed_lifecycle_event_ids
    ));
}

#[test]
fn test_did_event_round_trip_through_server_does_not_match_unrelated_echo() {
    let pending = message_pending_event("event-1");
    let echoed_message_ids = HashSet::from(["different-message-id"]);
    let echoed_lifecycle_event_ids = HashSet::from(["different-event-id"]);
    assert!(!did_event_round_trip_through_server(
        &pending,
        &echoed_message_ids,
        &echoed_lifecycle_event_ids
    ));
}

#[test]
fn test_lifecycle_event_type_from_proto_includes_cancelled_and_blocked() {
    let cancelled = lifecycle_pending_event(
        "cancelled-1",
        "child-a",
        api::LifecycleEventType::Cancelled,
        0,
    );
    let blocked =
        lifecycle_pending_event("blocked-1", "child-a", api::LifecycleEventType::Blocked, 0);

    let PendingEventDetail::Lifecycle {
        event: cancelled_event,
    } = &cancelled.detail
    else {
        panic!("expected lifecycle event");
    };
    let PendingEventDetail::Lifecycle {
        event: blocked_event,
    } = &blocked.detail
    else {
        panic!("expected lifecycle event");
    };

    let Some(api::agent_event::Event::LifecycleEvent(cancelled_lifecycle)) = &cancelled_event.event
    else {
        panic!("expected lifecycle event payload");
    };
    let Some(api::agent_event::Event::LifecycleEvent(blocked_lifecycle)) = &blocked_event.event
    else {
        panic!("expected lifecycle event payload");
    };

    assert_eq!(
        lifecycle_event_type_from_proto(cancelled_lifecycle),
        api::LifecycleEventType::Cancelled
    );
    assert_eq!(
        lifecycle_event_type_from_proto(blocked_lifecycle),
        api::LifecycleEventType::Blocked
    );
}

#[test]
fn test_server_echo_drops_matching_events_from_pending_and_awaiting_queues() {
    // An echoed message may still be pending if another route delivered it first; it must be
    // dropped there too, or it would later be injected as a duplicate turn.
    let conversation_id = ai_types::AIConversationId::new();
    let mut service = OrchestrationEventService::new_without_subscriptions();
    service.pending_events.insert(
        conversation_id,
        vec![
            message_pending_event("pending-delivered-elsewhere"),
            lifecycle_pending_event(
                "pending-lifecycle",
                "child-a",
                api::LifecycleEventType::InProgress,
                0,
            ),
        ],
    );
    service.awaiting_server_echo_events.insert(
        conversation_id,
        vec![message_pending_event("awaiting-echo")],
    );

    // Both message events carry message id `message-1`.
    service.acknowledge_delivery_from_server_echo(conversation_id, &["message-1".to_string()], &[]);

    let remaining_pending = service
        .pending_events
        .get(&conversation_id)
        .expect("the unrelated lifecycle event must survive");
    assert_eq!(remaining_pending.len(), 1);
    assert_eq!(
        remaining_pending[0].event_id, "pending-lifecycle",
        "only the echoed message must be dropped from pending; unrelated events stay queued"
    );
    assert!(
        !service
            .awaiting_server_echo_events
            .contains_key(&conversation_id),
        "the awaiting copy must still be cleared as before"
    );
}

#[test]
fn test_has_pending_events_tracks_any_event_kind() {
    let conversation_id = ai_types::AIConversationId::new();
    let mut service = OrchestrationEventService::new_without_subscriptions();
    assert!(!service.has_pending_events(conversation_id));
    service.pending_events.insert(
        conversation_id,
        vec![
            lifecycle_pending_event(
                "lifecycle-1",
                "child-a",
                api::LifecycleEventType::InProgress,
                0,
            ),
            message_pending_event("message-event-1"),
            lifecycle_pending_event(
                "lifecycle-2",
                "child-b",
                api::LifecycleEventType::Succeeded,
                0,
            ),
            message_pending_event("message-event-2"),
        ],
    );
    assert!(service.has_pending_events(conversation_id));
    service.pending_events.remove(&conversation_id);
    assert!(!service.has_pending_events(conversation_id));
}

#[test]
fn test_has_wakeable_pending_events_excludes_in_progress_only_queue() {
    let conversation_id = ai_types::AIConversationId::new();
    let mut service = OrchestrationEventService::new_without_subscriptions();
    assert!(!service.has_wakeable_pending_events(conversation_id));

    service.pending_events.insert(
        conversation_id,
        vec![lifecycle_pending_event(
            "lifecycle-in-progress",
            "child-a",
            api::LifecycleEventType::InProgress,
            0,
        )],
    );
    assert!(service.has_pending_events(conversation_id));
    assert!(!service.has_wakeable_pending_events(conversation_id));

    for event_type in [
        api::LifecycleEventType::Succeeded,
        api::LifecycleEventType::Failed,
        api::LifecycleEventType::Errored,
        api::LifecycleEventType::Blocked,
        api::LifecycleEventType::Cancelled,
        api::LifecycleEventType::Waiting,
    ] {
        service.pending_events.insert(
            conversation_id,
            vec![lifecycle_pending_event(
                "lifecycle-actionable",
                "child-a",
                event_type,
                0,
            )],
        );
        assert!(
            service.has_wakeable_pending_events(conversation_id),
            "{event_type:?} must be wakeable"
        );
    }

    service.pending_events.insert(
        conversation_id,
        vec![
            lifecycle_pending_event(
                "lifecycle-in-progress",
                "child-a",
                api::LifecycleEventType::InProgress,
                0,
            ),
            message_pending_event("msg-1"),
        ],
    );
    assert!(service.has_wakeable_pending_events(conversation_id));
}

#[test]
fn test_in_progress_lifecycle_event_does_not_emit_events_ready() {
    warpui::App::test((), |mut app| async move {
        let history_model =
            app.add_singleton_model(|_| BlocklistAIHistoryModel::new(vec![], vec![], &[]));
        let service = app.add_singleton_model(OrchestrationEventService::new);
        let conversation = AIConversation::new(false, false);
        let conversation_id = conversation.id();
        let terminal_view_id = warpui::EntityId::new();
        history_model.update(&mut app, |model, ctx| {
            model.restore_conversations(terminal_view_id, vec![conversation], ctx);
        });

        let ready_count = Arc::new(AtomicUsize::new(0));
        let ready_count_clone = ready_count.clone();
        app.update(|ctx| {
            ctx.subscribe_to_model(&service, move |_, event, _| {
                if let OrchestrationEventServiceEvent::EventsReady {
                    conversation_id: id,
                } = event
                    && *id == conversation_id
                {
                    ready_count_clone.fetch_add(1, Ordering::SeqCst);
                }
            })
        });

        service.update(&mut app, |svc, ctx| {
            svc.enqueue_event_batch(
                conversation_id,
                vec![lifecycle_pending_event(
                    "child-in-progress",
                    "child-a",
                    api::LifecycleEventType::InProgress,
                    0,
                )],
                ctx,
            );
        });
        assert_eq!(ready_count.load(Ordering::SeqCst), 0);

        history_model.update(&mut app, |model, ctx| {
            model.update_conversation_status(
                terminal_view_id,
                conversation_id,
                ConversationStatus::WaitingForEvents,
                ctx,
            );
        });
        assert_eq!(ready_count.load(Ordering::SeqCst), 0);

        service.update(&mut app, |svc, ctx| {
            svc.enqueue_event_batch(
                conversation_id,
                vec![lifecycle_pending_event(
                    "child-succeeded",
                    "child-a",
                    api::LifecycleEventType::Succeeded,
                    0,
                )],
                ctx,
            );
        });
        assert_eq!(ready_count.load(Ordering::SeqCst), 1);
    });
}
