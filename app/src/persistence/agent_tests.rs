use chrono::NaiveDate;
use diesel_migrations::MigrationHarness;
use prost::Message as _;
use warp_multi_agent_api::message::messages_received_from_agents::ReceivedMessage;
use warp_multi_agent_api::run_agents::GitHubCommitAttribution;

use super::*;
use crate::ai::agent::conversation::{AIConversation, AIConversationId};

/// Builds an in-memory SQLite database with all migrations applied.
fn test_connection() -> SqliteConnection {
    let mut conn =
        SqliteConnection::establish(":memory:").expect("in-memory sqlite connection should open");
    conn.run_pending_migrations(::persistence::MIGRATIONS)
        .expect("migrations should run");
    conn
}

#[test]
fn conversation_writes_accept_v4_and_v7_and_reject_invalid_ids() {
    let mut conn = test_connection();
    for id in [
        "7d444840-9dc0-4f19-b4c7-527dbe83cf5a",
        "01932b51-d50d-7db0-80ec-845085503088",
    ] {
        let mut data = empty_conversation_data();
        data.server_conversation_token = Some(id.to_owned());
        data.forked_from_server_conversation_token = Some(id.to_owned());
        data.parent_conversation_id = Some(id.to_owned());
        upsert_agent_conversation(&mut conn, id, [], data).unwrap();
        assert!(
            read_agent_conversation_by_id(&mut conn, id)
                .unwrap()
                .is_some()
        );
        let previous_summary = summary_column(&mut conn, id);
        backfill_conversation_summaries(
            &mut conn,
            vec![ConversationSummaryBackfill {
                conversation_id: id.to_owned(),
                summary_json: "{}".to_owned(),
                previous_summary,
                last_modified_at: ts(1),
            }],
        )
        .unwrap();
        delete_agent_conversations(&mut conn, vec![id.to_owned()]).unwrap();
        assert!(
            read_agent_conversation_by_id(&mut conn, id)
                .unwrap()
                .is_none()
        );
    }
    for id in ["", "conv-123"] {
        assert!(matches!(
            upsert_agent_conversation(&mut conn, id, [], empty_conversation_data()),
            Err(UpsertConversationError::InvalidConversationId(_))
        ));
        assert!(delete_agent_conversations(&mut conn, vec![id.to_owned()]).is_err());
        assert!(
            backfill_conversation_summaries(
                &mut conn,
                vec![ConversationSummaryBackfill {
                    conversation_id: id.to_owned(),
                    summary_json: "{}".to_owned(),
                    previous_summary: None,
                    last_modified_at: ts(1),
                }]
            )
            .is_err()
        );
    }
    for field in [
        "server_conversation_token",
        "forked_from_server_conversation_token",
        "parent_conversation_id",
    ] {
        let data = serde_json::from_value(serde_json::json!({
            "server_conversation_token": null,
            (field): "legacy-id"
        }))
        .unwrap();
        assert!(matches!(
            upsert_agent_conversation(&mut conn, "7d444840-9dc0-4f19-b4c7-527dbe83cf5a", [], data),
            Err(UpsertConversationError::InvalidConversationId(_))
        ));
    }
}

#[test]
fn legacy_conversations_remain_readable_without_summary_backfills() {
    let mut conn = test_connection();
    diesel::insert_into(agent_conversations::table)
        .values(NewAgentConversation {
            conversation_id: "legacy-id".to_owned(),
            conversation_data: data_with_parent(None),
            summary: None,
        })
        .execute(&mut conn)
        .unwrap();
    assert!(
        read_agent_conversation_by_id(&mut conn, "legacy-id")
            .unwrap()
            .is_some()
    );
    let (conversations, backfills) = read_agent_conversation_metadata(&mut conn).unwrap();
    assert_eq!(conversations[0].conversation.conversation_id, "legacy-id");
    assert!(backfills.is_empty());
}

fn task_with_user_query(task_id: &str, query: &str, description: &str) -> api::Task {
    api::Task {
        id: task_id.to_string(),
        description: description.to_string(),
        dependencies: None,
        messages: vec![api::Message {
            id: format!("{task_id}-user-query"),
            task_id: task_id.to_string(),
            message: Some(api::message::Message::UserQuery(api::message::UserQuery {
                query: query.to_string(),
                ..Default::default()
            })),
            ..Default::default()
        }],
        summary: String::new(),
        server_data: String::new(),
    }
}

fn empty_conversation_data() -> AgentConversationData {
    serde_json::from_str(r#"{"server_conversation_token":null}"#)
        .expect("minimal conversation data should deserialize")
}

fn summary_column(conn: &mut SqliteConnection, conversation: &str) -> Option<String> {
    use schema::agent_conversations::dsl::*;
    agent_conversations
        .filter(conversation_id.eq(conversation))
        .select(summary)
        .first::<Option<String>>(conn)
        .expect("conversation row should exist")
}

fn last_modified_column(conn: &mut SqliteConnection, conversation: &str) -> NaiveDateTime {
    use schema::agent_conversations::dsl::*;
    agent_conversations
        .filter(conversation_id.eq(conversation))
        .select(last_modified_at)
        .first::<NaiveDateTime>(conn)
        .expect("conversation row should exist")
}

#[test]
fn upsert_writes_summary_and_metadata_read_skips_tasks() {
    let mut conn = test_connection();
    let task = task_with_user_query("task-1", "Initial query", "Root title");
    upsert_agent_conversation(
        &mut conn,
        "71a6a2ae-1779-502a-afee-e9fee5bbd87f",
        [&task],
        empty_conversation_data(),
    )
    .expect("upsert should succeed");

    let (conversations, backfills) =
        read_agent_conversation_metadata(&mut conn).expect("metadata read should succeed");

    assert!(
        backfills.is_empty(),
        "rows written with a summary must not be backfilled"
    );
    assert_eq!(conversations.len(), 1);
    assert!(
        conversations[0].tasks.is_empty(),
        "metadata read must not hydrate task payloads"
    );
    let summary: AgentConversationSummary = serde_json::from_str(
        conversations[0]
            .conversation
            .summary
            .as_deref()
            .expect("summary column should be written at upsert time"),
    )
    .expect("summary column should hold valid summary JSON");
    assert_eq!(summary.initial_query, "Initial query");
    assert_eq!(summary.title, "Root title");
    assert!(summary.is_restorable);
}
#[test]
fn request_metadata_round_trips_through_conversation_and_persistence() {
    let request_metadata = api::message::RequestMetadata {
        timing: Some(api::RequestTiming {
            request_timespan: Some(api::TimeSpan {
                started_at: Some(prost_types::Timestamp {
                    seconds: 1_000,
                    nanos: 100,
                }),
                ended_at: Some(prost_types::Timestamp {
                    seconds: 1_010,
                    nanos: 200,
                }),
            }),
            first_token_at: Some(prost_types::Timestamp {
                seconds: 1_002,
                nanos: 300,
            }),
            llm_generation_timespans: vec![api::TimeSpan {
                started_at: Some(prost_types::Timestamp {
                    seconds: 1_001,
                    nanos: 400,
                }),
                ended_at: Some(prost_types::Timestamp {
                    seconds: 1_009,
                    nanos: 500,
                }),
            }],
        }),
        charges: Some(api::RequestCharges {
            usage_by_category: HashMap::from([(
                "primary_agent".to_string(),
                api::ChargedUsage {
                    direct_api_inference_usage: HashMap::from([(
                        "model".to_string(),
                        api::InferenceUsage {
                            token_count: Some(api::TokenCount {
                                input: 100,
                                output: 20,
                                input_cache_read: 30,
                                input_cache_write: 40,
                            }),
                            token_cost: Some(api::TokenCost {
                                input_cost_in_cents: 1.0,
                                output_cost_in_cents: 2.0,
                                input_cache_read_cost_in_cents: 3.0,
                                input_cache_write_cost_in_cents: 4.0,
                                input_cost_in_credits: 1.5,
                                output_cost_in_credits: 2.5,
                                input_cache_read_cost_in_credits: 3.5,
                                input_cache_write_cost_in_credits: 4.5,
                            }),
                            web_search_count: 2,
                            web_search_cost_in_cents: 5.0,
                            web_search_cost_in_credits: 5.5,
                            ..Default::default()
                        },
                    )]),
                    byok_inference_usage: HashMap::new(),
                    claude_linked_billing_inference_usage: HashMap::new(),
                    custom_endpoint_inference_usage: HashMap::new(),
                    platform_usage_in_cents: 6.0,
                    platform_usage_duration: Some(prost_types::Duration {
                        seconds: 7,
                        nanos: 600,
                    }),
                    platform_usage_in_credits: 6.5,
                },
            )]),
        }),
        incomplete: false,
        outcome: api::message::request_metadata::Outcome::Completed as i32,
        tool_call_summary: Some(api::message::request_metadata::ToolCallSummary {
            tool_calls: 8,
            commands_executed: 9,
            files_changed: 10,
            lines_added: 11,
            lines_removed: 12,
        }),
        context_window: Some(api::message::request_metadata::ContextWindow { usage: 0.75 }),
    };
    let mut task = task_with_user_query("task-metadata", "Inspect metadata", "Root title");
    task.messages.push(api::Message {
        id: "request-metadata".to_string(),
        task_id: task.id.clone(),
        request_id: "request-1".to_string(),
        message: Some(api::message::Message::RequestMetadata(request_metadata)),
        ..Default::default()
    });

    let decoded_task =
        api::Task::decode(task.encode_to_vec().as_slice()).expect("task should decode");
    let conversation =
        AIConversation::new_restored(AIConversationId::new(), vec![decoded_task], None)
            .expect("task should apply to a restored conversation");
    let applied_task = conversation
        .all_tasks()
        .next()
        .and_then(|task| task.source())
        .expect("restored task should retain its API source")
        .clone();
    assert_eq!(applied_task, task);

    let mut conn = test_connection();
    upsert_agent_conversation(
        &mut conn,
        "5f56dfe4-94ed-5d2f-9ffe-cbac9bff29bf",
        [&applied_task],
        empty_conversation_data(),
    )
    .expect("upsert should succeed");
    let restored = read_agent_conversation_by_id(&mut conn, "5f56dfe4-94ed-5d2f-9ffe-cbac9bff29bf")
        .expect("persistence read should succeed")
        .expect("conversation should exist");
    assert_eq!(restored.tasks, vec![task.clone()]);

    let echoed_task = api::Task::decode(restored.tasks[0].encode_to_vec().as_slice())
        .expect("persisted task should encode for the next request");
    assert_eq!(echoed_task, task);
}

#[test]
fn received_github_attribution_survives_conversation_restore_and_persistence() {
    let mut task = task_with_user_query("task-credit", "Continue", "Child task");
    task.messages.push(api::Message {
        id: "received-messages".to_string(),
        task_id: task.id.clone(),
        message: Some(api::message::Message::MessagesReceivedFromAgents(
            api::message::MessagesReceivedFromAgents {
                messages: vec![
                    ReceivedMessage {
                        message_id: "human-credit".to_string(),
                        github_commit_attribution: Some(GitHubCommitAttribution {
                            coauthor_user_uid: "delegated-human".to_string(),
                        }),
                        ..Default::default()
                    },
                    ReceivedMessage {
                        message_id: "empty-credit".to_string(),
                        github_commit_attribution: Some(GitHubCommitAttribution {
                            coauthor_user_uid: String::new(),
                        }),
                        ..Default::default()
                    },
                    ReceivedMessage {
                        message_id: "legacy".to_string(),
                        ..Default::default()
                    },
                ],
            },
        )),
        ..Default::default()
    });
    let conversation =
        AIConversation::new_restored(AIConversationId::new(), vec![task.clone()], None)
            .expect("received messages should restore");
    let applied_task = conversation
        .all_tasks()
        .next()
        .and_then(|task| task.source())
        .expect("restored task should retain its API source");
    assert_eq!(applied_task, &task);

    let mut conn = test_connection();
    upsert_agent_conversation(
        &mut conn,
        "65155e20-7588-5bcd-b3c7-5cd82b353191",
        [applied_task],
        empty_conversation_data(),
    )
    .expect("upsert should succeed");
    let restored = read_agent_conversation_by_id(&mut conn, "65155e20-7588-5bcd-b3c7-5cd82b353191")
        .expect("persistence read should succeed")
        .expect("conversation should exist");
    assert_eq!(restored.tasks, vec![task]);
}

#[test]
fn metadata_read_derives_and_backfill_persists_summary_for_legacy_rows() {
    use schema::agent_conversations::dsl::*;

    let mut conn = test_connection();
    let task = task_with_user_query("task-1", "Initial query", "Root title");
    upsert_agent_conversation(
        &mut conn,
        "71a6a2ae-1779-502a-afee-e9fee5bbd87f",
        [&task],
        empty_conversation_data(),
    )
    .expect("upsert should succeed");

    // Simulate a row written before the summary column existed. Setting
    // `last_modified_at` explicitly keeps the update trigger from bumping it.
    let legacy_ts = ts(1_000);
    diesel::update(
        agent_conversations.filter(conversation_id.eq("71a6a2ae-1779-502a-afee-e9fee5bbd87f")),
    )
    .set((summary.eq(None::<String>), last_modified_at.eq(legacy_ts)))
    .execute(&mut conn)
    .expect("legacy row setup should succeed");

    let (conversations, backfills) =
        read_agent_conversation_metadata(&mut conn).expect("metadata read should succeed");

    // The read derives the summary from the row's own task snapshot.
    assert_eq!(conversations.len(), 1);
    let derived: AgentConversationSummary = serde_json::from_str(
        conversations[0]
            .conversation
            .summary
            .as_deref()
            .expect("legacy rows should get a read-time-derived summary"),
    )
    .expect("derived summary should be valid JSON");
    assert_eq!(derived.initial_query, "Initial query");

    // ... and queues a backfill preserving the original timestamp.
    assert_eq!(backfills.len(), 1);
    assert_eq!(
        backfills[0].conversation_id,
        "71a6a2ae-1779-502a-afee-e9fee5bbd87f"
    );
    assert_eq!(backfills[0].last_modified_at, legacy_ts);

    backfill_conversation_summaries(&mut conn, backfills).expect("backfill should succeed");

    assert!(
        summary_column(&mut conn, "71a6a2ae-1779-502a-afee-e9fee5bbd87f").is_some(),
        "backfill must persist the derived summary"
    );
    assert_eq!(
        last_modified_column(&mut conn, "71a6a2ae-1779-502a-afee-e9fee5bbd87f"),
        legacy_ts,
        "backfill must not reorder history by bumping last_modified_at"
    );

    // Subsequent startups stay metadata-only.
    let (_, backfills) =
        read_agent_conversation_metadata(&mut conn).expect("metadata read should succeed");
    assert!(backfills.is_empty());
}

#[test]
fn backfill_never_overwrites_a_newer_summary() {
    let mut conn = test_connection();
    let task = task_with_user_query("task-1", "Initial query", "Root title");
    upsert_agent_conversation(
        &mut conn,
        "71a6a2ae-1779-502a-afee-e9fee5bbd87f",
        [&task],
        empty_conversation_data(),
    )
    .expect("upsert should succeed");
    let written_summary = summary_column(&mut conn, "71a6a2ae-1779-502a-afee-e9fee5bbd87f");
    let written_ts = last_modified_column(&mut conn, "71a6a2ae-1779-502a-afee-e9fee5bbd87f");

    // Stale backfills (computed before a newer write landed) must not
    // clobber the row's summary or timestamp, regardless of whether the
    // reader observed a NULL or a since-replaced invalid value.
    let stale_from_null = ConversationSummaryBackfill {
        conversation_id: "71a6a2ae-1779-502a-afee-e9fee5bbd87f".to_string(),
        summary_json: "{\"stale\":true}".to_string(),
        previous_summary: None,
        last_modified_at: ts(1),
    };
    let stale_from_invalid = ConversationSummaryBackfill {
        conversation_id: "71a6a2ae-1779-502a-afee-e9fee5bbd87f".to_string(),
        summary_json: "{\"stale\":true}".to_string(),
        previous_summary: Some("{not valid json".to_string()),
        last_modified_at: ts(1),
    };
    backfill_conversation_summaries(&mut conn, vec![stale_from_null, stale_from_invalid])
        .expect("backfill should succeed");

    assert_eq!(
        summary_column(&mut conn, "71a6a2ae-1779-502a-afee-e9fee5bbd87f"),
        written_summary
    );
    assert_eq!(
        last_modified_column(&mut conn, "71a6a2ae-1779-502a-afee-e9fee5bbd87f"),
        written_ts
    );
}

#[test]
fn metadata_read_heals_invalid_non_null_summaries() {
    use schema::agent_conversations::dsl::*;

    let mut conn = test_connection();
    let task = task_with_user_query("task-1", "Initial query", "Root title");
    upsert_agent_conversation(
        &mut conn,
        "71a6a2ae-1779-502a-afee-e9fee5bbd87f",
        [&task],
        empty_conversation_data(),
    )
    .expect("upsert should succeed");

    // Corrupt the summary with unparseable JSON.
    let legacy_ts = ts(1_000);
    diesel::update(
        agent_conversations.filter(conversation_id.eq("71a6a2ae-1779-502a-afee-e9fee5bbd87f")),
    )
    .set((
        summary.eq(Some("{not valid json")),
        last_modified_at.eq(legacy_ts),
    ))
    .execute(&mut conn)
    .expect("corrupt summary setup should succeed");

    let (_, backfills) =
        read_agent_conversation_metadata(&mut conn).expect("metadata read should succeed");
    assert_eq!(backfills.len(), 1);
    assert_eq!(
        backfills[0].previous_summary.as_deref(),
        Some("{not valid json"),
        "the backfill must carry the observed invalid value for its compare-and-set"
    );

    backfill_conversation_summaries(&mut conn, backfills).expect("backfill should succeed");

    // The invalid summary healed in place and history order is preserved.
    let healed: AgentConversationSummary = serde_json::from_str(
        summary_column(&mut conn, "71a6a2ae-1779-502a-afee-e9fee5bbd87f")
            .as_deref()
            .expect("summary should be present after healing"),
    )
    .expect("healed summary should be valid JSON");
    assert_eq!(healed.initial_query, "Initial query");
    assert_eq!(
        last_modified_column(&mut conn, "71a6a2ae-1779-502a-afee-e9fee5bbd87f"),
        legacy_ts
    );

    // Subsequent startups stay metadata-only.
    let (_, backfills) =
        read_agent_conversation_metadata(&mut conn).expect("metadata read should succeed");
    assert!(backfills.is_empty());
}

fn data_with_parent(parent: Option<&str>) -> String {
    match parent {
        Some(p) => {
            format!(r#"{{"server_conversation_token":null,"parent_conversation_id":"{p}"}}"#)
        }
        None => r#"{"server_conversation_token":null}"#.to_string(),
    }
}

fn ts(secs_from_epoch: i64) -> NaiveDateTime {
    // 2026-01-01 baseline keeps failure messages readable.
    NaiveDate::from_ymd_opt(2026, 1, 1)
        .unwrap()
        .and_hms_opt(0, 0, 0)
        .unwrap()
        + chrono::Duration::seconds(secs_from_epoch)
}

fn make_row(
    id: i32,
    conversation_id: &str,
    parent: Option<&str>,
    secs: i64,
) -> AgentConversationRecord {
    AgentConversationRecord {
        id,
        conversation_id: conversation_id.to_string(),
        conversation_data: data_with_parent(parent),
        last_modified_at: ts(secs),
        summary: None,
    }
}

#[test]
fn eviction_preserves_legacy_trees_without_disabling_valid_history_pruning() {
    let child = "00000000-0000-4000-8000-000000000001";
    let stale = "00000000-0000-4000-8000-000000000002";
    let fresh = "00000000-0000-4000-8000-000000000003";
    let rows = vec![
        make_row(1, "legacy-parent", None, 1),
        make_row(2, child, Some("legacy-parent"), 2),
        make_row(3, stale, None, 3),
        make_row(4, fresh, None, 4),
    ];
    assert_eq!(
        select_conversations_to_evict(&rows, 3),
        vec![stale.to_owned()]
    );
}

/// Row count ≤ limit ⇒ no eviction, regardless of tree shape.
#[test]
fn prune_is_no_op_when_under_limit() {
    let rows = vec![
        make_row(1, "00000000-0000-4000-8000-000000000001", None, 100),
        make_row(2, "00000000-0000-4000-8000-000000000002", None, 200),
        make_row(3, "00000000-0000-4000-8000-000000000003", None, 300),
    ];
    assert!(select_conversations_to_evict(&rows, 3).is_empty());
    assert!(select_conversations_to_evict(&rows, 100).is_empty());
}

/// A tree's effective timestamp is the max of its members; older standalone
/// rows get evicted instead of splitting a fresh tree.
#[test]
fn keeps_fresh_tree_atomically_and_evicts_older_singletons() {
    let mut rows = vec![
        make_row(1, "00000000-0000-4000-8000-000000000005", None, 100), // parent, older
        make_row(
            2,
            "00000000-0000-4000-8000-000000000006",
            Some("00000000-0000-4000-8000-000000000005"),
            500,
        ),
        make_row(
            3,
            "00000000-0000-4000-8000-000000000007",
            Some("00000000-0000-4000-8000-000000000005"),
            1000,
        ),
        make_row(
            4,
            "00000000-0000-4000-8000-000000000008",
            Some("00000000-0000-4000-8000-000000000005"),
            1500,
        ),
        make_row(
            5,
            "00000000-0000-4000-8000-000000000009",
            Some("00000000-0000-4000-8000-000000000005"),
            2000,
        ),
    ];
    for i in 0_i32..9 {
        let id = format!("00000000-0000-4000-8000-{:012}", 100 + i);
        rows.push(make_row(100 + i, &id, None, 10 + i64::from(i)));
    }
    let evicted = select_conversations_to_evict(&rows, 13);
    assert_eq!(evicted.len(), 1, "evicted={evicted:?}");
    assert_eq!(
        evicted[0], "00000000-0000-4000-8000-000000000100",
        "must evict the oldest singleton"
    );
    for tree_member in [
        "00000000-0000-4000-8000-000000000005",
        "00000000-0000-4000-8000-000000000006",
        "00000000-0000-4000-8000-000000000007",
        "00000000-0000-4000-8000-000000000008",
        "00000000-0000-4000-8000-000000000009",
    ] {
        assert!(
            !evicted.contains(&tree_member.to_string()),
            "tree member {tree_member} was evicted; evicted={evicted:?}"
        );
    }
}

/// A stale parent is kept when its child is fresh: tree ts = max(members).
#[test]
fn child_kept_drags_parent_along() {
    let mut rows = vec![
        make_row(1, "00000000-0000-4000-8000-000000000011", None, 1), // very old parent
        make_row(
            2,
            "00000000-0000-4000-8000-000000000012",
            Some("00000000-0000-4000-8000-000000000011"),
            9_999,
        ), // very fresh child
    ];
    for i in 0_i32..8 {
        let id = format!("00000000-0000-4000-8000-{:012}", 100 + i);
        rows.push(make_row(100 + i, &id, None, 100 + i64::from(i)));
    }
    let evicted = select_conversations_to_evict(&rows, 9);
    assert_eq!(evicted.len(), 1, "evicted={evicted:?}");
    assert!(!evicted.contains(&"00000000-0000-4000-8000-000000000011".to_string()));
    assert!(!evicted.contains(&"00000000-0000-4000-8000-000000000012".to_string()));
    assert_eq!(evicted[0], "00000000-0000-4000-8000-000000000100");
}

/// Reverse of the previous case: a stale child is kept when its parent is
/// fresh.
#[test]
fn parent_kept_drags_child_along() {
    let mut rows = vec![
        make_row(1, "00000000-0000-4000-8000-000000000011", None, 9_999), // very fresh parent
        make_row(
            2,
            "00000000-0000-4000-8000-000000000012",
            Some("00000000-0000-4000-8000-000000000011"),
            1,
        ), // very old child
    ];
    for i in 0_i32..8 {
        let id = format!("00000000-0000-4000-8000-{:012}", 100 + i);
        rows.push(make_row(100 + i, &id, None, 100 + i64::from(i)));
    }
    let evicted = select_conversations_to_evict(&rows, 9);
    assert_eq!(evicted.len(), 1, "evicted={evicted:?}");
    assert!(!evicted.contains(&"00000000-0000-4000-8000-000000000011".to_string()));
    assert!(
        !evicted.contains(&"00000000-0000-4000-8000-000000000012".to_string()),
        "stale child must not be evicted while its parent is kept; evicted={evicted:?}"
    );
    assert_eq!(evicted[0], "00000000-0000-4000-8000-000000000100");
}

/// Orphans (declared parent missing from row set) are their own root.
#[test]
fn orphan_with_missing_parent_is_its_own_tree() {
    let rows = vec![
        make_row(
            1,
            "00000000-0000-4000-8000-000000000013",
            Some("00000000-0000-4000-8000-000000000014"),
            9_999,
        ), // fresh
        make_row(2, "00000000-0000-4000-8000-000000000001", None, 100),
        make_row(3, "00000000-0000-4000-8000-000000000002", None, 200),
        make_row(4, "00000000-0000-4000-8000-000000000003", None, 300),
    ];
    let evicted = select_conversations_to_evict(&rows, 3);
    assert_eq!(evicted.len(), 1, "evicted={evicted:?}");
    assert_eq!(evicted[0], "00000000-0000-4000-8000-000000000001");
    assert!(!evicted.contains(&"00000000-0000-4000-8000-000000000013".to_string()));
}

/// The freshest tree is retained even when it alone exceeds the cap, so we
/// never split an active orchestration session.
#[test]
fn single_tree_larger_than_limit_is_kept_in_full() {
    let mut rows = vec![make_row(
        1,
        "00000000-0000-4000-8000-000000000015",
        None,
        10_000,
    )];
    for i in 0_i32..199 {
        let cid = format!("00000000-0000-4000-8000-{:012}", 1000 + i);
        rows.push(make_row(
            2 + i,
            &cid,
            Some("00000000-0000-4000-8000-000000000015"),
            100 + i64::from(i),
        ));
    }
    rows.push(make_row(
        9_999,
        "00000000-0000-4000-8000-000000000016",
        None,
        50,
    ));
    let evicted = select_conversations_to_evict(&rows, 50);
    assert_eq!(
        evicted,
        vec!["00000000-0000-4000-8000-000000000016".to_string()]
    );
}

/// A parse-failure row is still a valid parent reference: it just becomes
/// its own root rather than getting quarantined out of the parent index.
#[test]
fn parse_failure_row_is_treated_as_root_and_can_be_referenced_by_others() {
    let mut rows = vec![
        AgentConversationRecord {
            id: 1,
            conversation_id: "00000000-0000-4000-8000-000000000017".to_string(),
            conversation_data: "{not valid json".to_string(),
            last_modified_at: ts(50),
            summary: None,
        },
        make_row(2, "00000000-0000-4000-8000-000000000001", None, 100),
        make_row(3, "00000000-0000-4000-8000-000000000002", None, 200),
        make_row(4, "00000000-0000-4000-8000-000000000003", None, 300),
    ];
    rows.push(make_row(
        5,
        "00000000-0000-4000-8000-000000000018",
        Some("00000000-0000-4000-8000-000000000017"),
        9_999,
    ));
    let evicted = select_conversations_to_evict(&rows, 4);
    assert_eq!(
        evicted,
        vec!["00000000-0000-4000-8000-000000000001".to_string()]
    );
}

/// Same input twice produces the same output. Tie-broken by root_id ASC.
#[test]
fn eviction_is_deterministic() {
    let rows = vec![
        make_row(1, "00000000-0000-4000-8000-000000000001", None, 100),
        make_row(2, "00000000-0000-4000-8000-000000000002", None, 100),
        make_row(3, "00000000-0000-4000-8000-000000000003", None, 100),
        make_row(4, "00000000-0000-4000-8000-000000000004", None, 100),
    ];
    let e1 = select_conversations_to_evict(&rows, 2);
    let e2 = select_conversations_to_evict(&rows, 2);
    assert_eq!(e1, e2);
    assert_eq!(
        e1,
        vec![
            "00000000-0000-4000-8000-000000000003".to_string(),
            "00000000-0000-4000-8000-000000000004".to_string()
        ]
    );
}
