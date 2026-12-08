use std::collections::HashMap;

use warp_multi_agent_api as api;

use super::{
    AgentConversation, AgentConversationData, AgentConversationSummary, ChargedUsageTotals,
    ConversationUsageMetadata, ModelTokenUsage,
};

fn parentless_task(id: &str, message_count: usize) -> api::Task {
    api::Task {
        id: id.to_string(),
        messages: (0..message_count)
            .map(|i| api::Message {
                id: format!("{id}-msg-{i}"),
                task_id: id.to_string(),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    }
}

fn child_task(id: &str, parent_id: &str) -> api::Task {
    api::Task {
        id: id.to_string(),
        dependencies: Some(api::task::Dependencies {
            parent_task_id: parent_id.to_string(),
        }),
        ..Default::default()
    }
}

fn conversation_with_tasks(tasks: Vec<api::Task>) -> AgentConversation {
    AgentConversation {
        conversation: Default::default(),
        tasks,
    }
}

/// Legacy [stub + real] root shape produced by the pre-QUALITY-774
/// optimistic-root writer bug must be considered restorable so the
/// restore-side dedupe in `AIConversation::new_restored` can pick the
/// real root.
#[test]
fn is_restorable_accepts_legacy_stub_plus_real_root_shape() {
    let conversation = conversation_with_tasks(vec![
        parentless_task("optimistic-stub-uuid", 0),
        parentless_task("server-root-id", 2),
        child_task("child-1", "server-root-id"),
    ]);
    assert!(conversation.is_restorable());
}

/// Multi-root with multiple real roots (each non-empty) is genuinely
/// ambiguous and must remain rejected — the dedupe heuristic cannot
/// disambiguate between two real roots.
#[test]
fn is_restorable_rejects_multi_root_with_multiple_real_roots() {
    let conversation = conversation_with_tasks(vec![
        parentless_task("root-a", 1),
        parentless_task("root-b", 1),
    ]);
    assert!(!conversation.is_restorable());
}

/// Multi-root where every candidate is empty has nothing to anchor
/// restore on and must remain rejected.
#[test]
fn is_restorable_rejects_multi_root_with_no_real_root() {
    let conversation = conversation_with_tasks(vec![
        parentless_task("stub-1", 0),
        parentless_task("stub-2", 0),
    ]);
    assert!(!conversation.is_restorable());
}

/// Normal happy path: a single parentless root plus well-formed child
/// tasks remains restorable.
#[test]
fn is_restorable_accepts_single_root_plus_subtasks() {
    let conversation = conversation_with_tasks(vec![
        parentless_task("root", 1),
        child_task("child-1", "root"),
        child_task("child-2", "root"),
    ]);
    assert!(conversation.is_restorable());
}

/// Empty or single-task conversations are trivially restorable.
#[test]
fn is_restorable_accepts_empty_and_single_task_conversations() {
    assert!(conversation_with_tasks(vec![]).is_restorable());
    assert!(conversation_with_tasks(vec![parentless_task("root", 0)]).is_restorable());
}

/// Conversations persisted before the provider cost was dropped still carry it; the blob must
/// keep deserializing and the stale key must not be written back.
#[test]
fn conversation_usage_metadata_ignores_a_persisted_provider_cost() {
    let metadata: ConversationUsageMetadata = serde_json::from_str(
        r#"{"was_summarized":false,"context_window_usage":0.0,"credits_spent":1.5,"total_provider_cost_in_cents":3.2}"#,
    )
    .unwrap();

    assert_eq!(metadata.credits_spent, 1.5);
    assert_eq!(metadata.total_billed_cost_in_cents, None);
    assert!(
        !serde_json::to_string(&metadata)
            .unwrap()
            .contains("total_provider_cost_in_cents")
    );
}

#[test]
fn conversation_usage_metadata_defaults_missing_billed_cost_to_unknown() {
    let metadata: ConversationUsageMetadata = serde_json::from_str(
        r#"{"was_summarized":false,"context_window_usage":0.0,"credits_spent":0.0}"#,
    )
    .unwrap();

    assert_eq!(metadata.total_billed_cost_in_cents, None);
    assert_eq!(metadata.billed_cost_in_cents(), None);
    assert!(
        !serde_json::to_string(&metadata)
            .unwrap()
            .contains("total_billed_cost_in_cents")
    );
}

#[test]
fn billed_cost_prefers_summed_charges_over_graphql_total() {
    let metadata = ConversationUsageMetadata {
        total_billed_cost_in_cents: Some(12.0),
        total_charged_usage: Some(ChargedUsageTotals {
            input_cost_in_cents: 3.0,
            output_cost_in_cents: 4.0,
            platform_cost_in_cents: 1.0,
            web_search_cost_in_cents: 0.5,
            ..Default::default()
        }),
        ..Default::default()
    };

    assert_eq!(metadata.billed_cost_in_cents(), Some(8.5));
}

#[test]
fn billed_cost_falls_back_to_graphql_total_without_summed_charges() {
    let metadata = ConversationUsageMetadata {
        total_billed_cost_in_cents: Some(12.0),
        ..Default::default()
    };

    assert_eq!(metadata.billed_cost_in_cents(), Some(12.0));
}

fn inference_usage_with_web_search(
    input: u64,
    output: u64,
    input_cost_in_cents: f32,
    output_cost_in_cents: f32,
    web_search_count: u32,
    web_search_cost_in_cents: f32,
) -> api::InferenceUsage {
    api::InferenceUsage {
        token_count: Some(api::TokenCount {
            input,
            output,
            ..Default::default()
        }),
        cost: Some(api::inference_usage::Cost::TokenCost(api::TokenCost {
            input_cost_in_cents,
            output_cost_in_cents,
            ..Default::default()
        })),
        web_search_count,
        web_search_cost_in_cents,
        ..Default::default()
    }
}

#[test]
fn charged_usage_totals_excludes_estimated_token_cost() {
    let mut usage = inference_usage_with_web_search(1000, 200, 0.0, 0.0, 1, 0.5);
    usage.cost = Some(api::inference_usage::Cost::EstimatedTokenCost(
        api::TokenCost {
            input_cost_in_cents: 10.0,
            input_cost_in_credits: 5.0,
            ..Default::default()
        },
    ));
    usage.web_search_cost_in_credits = 0.25;
    let charges = api::RequestCharges {
        usage_by_category: HashMap::from([(
            "primary_agent".to_string(),
            api::ChargedUsage {
                byok_inference_usage: HashMap::from([("model".to_string(), usage)]),
                ..Default::default()
            },
        )]),
    };

    let totals = ChargedUsageTotals::from(&charges);

    assert_eq!(totals.total_tokens(), 1200);
    assert_eq!(totals.total_cost_in_cents(), 0.5);
    assert_eq!(totals.total_cost_in_credits(), 0.25);
}

#[test]
fn charged_usage_totals_sums_web_search_fields_across_categories_and_models() {
    let mut usage_by_category = HashMap::new();
    usage_by_category.insert(
        "primary_agent".to_string(),
        api::ChargedUsage {
            direct_api_inference_usage: HashMap::from([(
                "claude-4.5".to_string(),
                inference_usage_with_web_search(1000, 200, 3.0, 6.0, 2, 5.0),
            )]),
            platform_usage_in_cents: 1.0,
            ..Default::default()
        },
    );
    usage_by_category.insert(
        "compaction".to_string(),
        api::ChargedUsage {
            direct_api_inference_usage: HashMap::from([(
                "claude-4.5".to_string(),
                inference_usage_with_web_search(500, 100, 1.5, 3.0, 1, 2.5),
            )]),
            platform_usage_in_cents: 0.0,
            ..Default::default()
        },
    );
    let charges = api::RequestCharges { usage_by_category };

    let totals = ChargedUsageTotals::from(&charges);

    assert_eq!(totals.web_search_count, 3);
    assert!((totals.web_search_cost_in_cents - 7.5).abs() < 1e-6);
    // Total cost must include web search cost alongside the token + platform costs.
    assert!((totals.total_cost_in_cents() - (3.0 + 6.0 + 1.5 + 3.0 + 1.0 + 7.5)).abs() < 1e-6);
}

#[test]
fn charged_usage_totals_add_assign_sums_web_search_fields() {
    let mut a = ChargedUsageTotals {
        web_search_count: 2,
        web_search_cost_in_cents: 4.0,
        ..Default::default()
    };
    let b = ChargedUsageTotals {
        web_search_count: 3,
        web_search_cost_in_cents: 6.0,
        ..Default::default()
    };

    a += b;

    assert_eq!(a.web_search_count, 5);
    assert!((a.web_search_cost_in_cents - 10.0).abs() < 1e-6);
}

#[test]
fn charged_usage_totals_sums_credit_fields() {
    let charges = api::RequestCharges {
        usage_by_category: HashMap::from([(
            "primary_agent".to_string(),
            api::ChargedUsage {
                direct_api_inference_usage: HashMap::from([(
                    "claude-4.5".to_string(),
                    api::InferenceUsage {
                        token_count: None,
                        cost: Some(api::inference_usage::Cost::TokenCost(api::TokenCost {
                            input_cost_in_credits: 1.0,
                            output_cost_in_credits: 2.0,
                            input_cache_read_cost_in_credits: 3.0,
                            input_cache_write_cost_in_credits: 4.0,
                            ..Default::default()
                        })),
                        web_search_cost_in_credits: 5.0,
                        ..Default::default()
                    },
                )]),
                platform_usage_in_credits: 6.0,
                ..Default::default()
            },
        )]),
    };

    let totals = ChargedUsageTotals::from(&charges);

    assert_eq!(totals.input_cost_in_credits, 1.0);
    assert_eq!(totals.output_cost_in_credits, 2.0);
    assert_eq!(totals.input_cache_read_cost_in_credits, 3.0);
    assert_eq!(totals.input_cache_write_cost_in_credits, 4.0);
    assert_eq!(totals.web_search_cost_in_credits, 5.0);
    assert_eq!(totals.platform_cost_in_credits, 6.0);
    assert_eq!(totals.total_cost_in_credits(), 21.0);
}

#[test]
fn charged_usage_totals_deserializes_legacy_payload_without_web_search_fields() {
    let totals: ChargedUsageTotals = serde_json::from_str(
        r#"{"input_cost_in_cents":1.0,"output_cost_in_cents":2.0,"input_cache_read_cost_in_cents":0.0,"input_cache_write_cost_in_cents":0.0,"platform_cost_in_cents":0.0,"input_tokens":10,"output_tokens":5,"input_cache_read_tokens":0,"input_cache_write_tokens":0}"#,
    )
    .unwrap();

    assert_eq!(totals.web_search_count, 0);
    assert_eq!(totals.web_search_cost_in_cents, 0.0);
    assert_eq!(totals.total_cost_in_credits(), 0.0);
    assert!((totals.total_cost_in_cents() - 3.0).abs() < 1e-6);
}

fn user_query_message(task_id: &str, query: &str, pwd: Option<&str>) -> api::Message {
    let context = pwd.map(|pwd| api::InputContext {
        directory: Some(api::input_context::Directory {
            pwd: pwd.to_string(),
            ..Default::default()
        }),
        ..Default::default()
    });
    api::Message {
        id: format!("{task_id}-user-query"),
        task_id: task_id.to_string(),
        message: Some(api::message::Message::UserQuery(api::message::UserQuery {
            query: query.to_string(),
            context,
            ..Default::default()
        })),
        ..Default::default()
    }
}

fn auto_code_diff_message(task_id: &str) -> api::Message {
    api::Message {
        id: format!("{task_id}-auto-code-diff"),
        task_id: task_id.to_string(),
        message: Some(api::message::Message::SystemQuery(
            api::message::SystemQuery {
                r#type: Some(api::message::system_query::Type::AutoCodeDiff(
                    api::message::AutoCodeDiff {
                        query: "diff".to_string(),
                    },
                )),
                ..Default::default()
            },
        )),
        ..Default::default()
    }
}

#[test]
fn summary_from_tasks_derives_query_title_and_working_directory() {
    let mut root = parentless_task("root", 0);
    root.description = "Root title".to_string();
    root.messages = vec![user_query_message(
        "root",
        "Initial query",
        Some("/tmp/repo"),
    )];

    let summary = AgentConversationSummary::from_tasks([&root]);

    assert_eq!(summary.initial_query, "Initial query");
    assert_eq!(summary.title, "Root title");
    assert_eq!(
        summary.initial_working_directory.as_deref(),
        Some("/tmp/repo")
    );
    assert!(summary.is_restorable);
    assert!(!summary.is_unlisted_auto_code_diff);
}

#[test]
fn summary_from_tasks_falls_back_to_initial_query_when_description_is_empty() {
    let mut root = parentless_task("root", 0);
    root.messages = vec![user_query_message("root", "Initial query", None)];

    let summary = AgentConversationSummary::from_tasks([&root]);

    assert_eq!(summary.title, "Initial query");
    assert_eq!(summary.initial_working_directory, None);
}

#[test]
fn summary_from_tasks_flags_auto_code_diff_only_conversations_as_unlisted() {
    let mut root = parentless_task("root", 0);
    root.messages = vec![auto_code_diff_message("root")];

    let summary = AgentConversationSummary::from_tasks([&root]);
    assert!(summary.is_unlisted_auto_code_diff);

    // A user query alongside the passive diff keeps the conversation listed.
    let mut interacted_root = parentless_task("root", 0);
    interacted_root.messages = vec![
        auto_code_diff_message("root"),
        user_query_message("root", "Follow-up", None),
    ];

    let summary = AgentConversationSummary::from_tasks([&interacted_root]);
    assert!(!summary.is_unlisted_auto_code_diff);
}

#[test]
fn summary_from_tasks_mirrors_restorability() {
    // Two real roots is the genuinely ambiguous, non-restorable shape.
    let summary = AgentConversationSummary::from_tasks([
        &parentless_task("root-a", 1),
        &parentless_task("root-b", 1),
    ]);
    assert!(!summary.is_restorable);

    let summary = AgentConversationSummary::from_tasks([&parentless_task("root", 1)]);
    assert!(summary.is_restorable);
}

#[test]
fn summary_roundtrips_through_json() {
    let mut root = parentless_task("root", 0);
    root.description = "Root title".to_string();
    root.messages = vec![user_query_message(
        "root",
        "Initial query",
        Some("/tmp/repo"),
    )];

    let summary = AgentConversationSummary::from_tasks([&root]);
    let json = serde_json::to_string(&summary).expect("summary should serialize");
    let roundtripped: AgentConversationSummary =
        serde_json::from_str(&json).expect("summary should deserialize");
    assert_eq!(roundtripped, summary);
}

#[test]
fn agent_conversation_data_roundtrips_last_event_sequence() {
    let data = AgentConversationData {
        orchestration_harness_type: Some("claude".to_string()),
        last_event_sequence: Some(42),
        ..Default::default()
    };
    let json = serde_json::to_string(&data).expect("serialize");
    let roundtripped: AgentConversationData = serde_json::from_str(&json).expect("deserialize");
    assert_eq!(roundtripped.last_event_sequence, Some(42));
    assert_eq!(
        roundtripped.orchestration_harness_type.as_deref(),
        Some("claude")
    );
}

#[test]
fn agent_conversation_data_accepts_legacy_orchestration_avatar_id() {
    let legacy_json = r#"{"orchestration_avatar_id":"orbit"}"#;
    let data: AgentConversationData =
        serde_json::from_str(legacy_json).expect("legacy rows must deserialize");

    assert_eq!(data.orchestration_harness_type.as_deref(), Some("orbit"));
}

#[test]
fn agent_conversation_data_roundtrips_remote_child_marker() {
    let data = AgentConversationData {
        is_remote_child: true,
        ..Default::default()
    };
    let json = serde_json::to_string(&data).expect("serialize");
    let roundtripped: AgentConversationData = serde_json::from_str(&json).expect("deserialize");
    assert!(roundtripped.is_remote_child);
}

#[test]
fn agent_conversation_data_roundtrips_optimistic_root_marker() {
    let data = AgentConversationData {
        root_task_is_optimistic: Some(true),
        ..Default::default()
    };
    let json = serde_json::to_string(&data).expect("serialize");
    let roundtripped: AgentConversationData = serde_json::from_str(&json).expect("deserialize");
    assert_eq!(roundtripped.root_task_is_optimistic, Some(true));
}

#[test]
fn agent_conversation_data_deserializes_legacy_payload_without_last_event_sequence() {
    // Legacy rows persisted before this feature landed omit the field
    // entirely. `#[serde(default)]` must accept them as `None`.
    let legacy_json = r#"{"server_conversation_token":null}"#;
    let data: AgentConversationData =
        serde_json::from_str(legacy_json).expect("legacy rows must deserialize");
    assert_eq!(data.last_event_sequence, None);
    assert_eq!(data.orchestration_harness_type, None);
    assert!(!data.is_remote_child);
}

#[test]
fn agent_conversation_data_skips_serializing_none_last_event_sequence() {
    let data = AgentConversationData::default();
    let json = serde_json::to_string(&data).expect("serialize");
    assert!(
        !json.contains("last_event_sequence"),
        "None should be skipped in serialized output: {json}"
    );
}

#[test]
fn agent_conversation_data_roundtrips_use_warp_credits_instead_of_chatgpt() {
    let data = AgentConversationData {
        use_warp_credits_instead_of_chatgpt: true,
        ..Default::default()
    };
    let json = serde_json::to_string(&data).expect("serialize");
    let roundtripped: AgentConversationData = serde_json::from_str(&json).expect("deserialize");
    assert!(roundtripped.use_warp_credits_instead_of_chatgpt);

    let legacy_json = r#"{"server_conversation_token":null}"#;
    let legacy: AgentConversationData =
        serde_json::from_str(legacy_json).expect("legacy rows must deserialize");
    assert!(!legacy.use_warp_credits_instead_of_chatgpt);
}

#[test]
fn agent_conversation_data_roundtrips_pinned() {
    let data = AgentConversationData {
        pinned: true,
        ..Default::default()
    };
    let json = serde_json::to_string(&data).expect("serialize");
    let roundtripped: AgentConversationData = serde_json::from_str(&json).expect("deserialize");
    assert!(roundtripped.pinned);
}

#[test]
fn agent_conversation_data_skips_serializing_unpinned() {
    let data = AgentConversationData::default();
    let json = serde_json::to_string(&data).expect("serialize");
    assert!(
        !json.contains("pinned"),
        "Unpinned default should be skipped: {json}"
    );
}

#[test]
fn agent_conversation_data_legacy_rows_default_to_unpinned() {
    let legacy_json = r#"{"server_conversation_token":null}"#;
    let data: AgentConversationData =
        serde_json::from_str(legacy_json).expect("legacy rows must deserialize");
    assert!(!data.pinned);
}

#[allow(deprecated)]
#[test]
fn model_token_usage_replays_custom_endpoint_usage_by_model_id() {
    let usage = ModelTokenUsage {
        model_id: "Friendly alias".to_string(),
        custom_endpoint_tokens: 6,
        custom_endpoint_token_usage_by_category: HashMap::from([("primary_agent".to_string(), 6)]),
        ..Default::default()
    };

    let (key, proto) = usage
        .to_proto_custom_endpoint_usage()
        .expect("custom endpoint usage should serialize for replay");

    assert_eq!(key, "Friendly alias");
    assert_eq!(proto.model_id, "Friendly alias");
    assert_eq!(proto.total_tokens, 6);
    assert_eq!(proto.token_usage_by_category.get("primary_agent"), Some(&6));
}

#[allow(deprecated)]
#[test]
fn model_token_usage_replay_skips_non_custom_endpoint_entries() {
    let warp_only = ModelTokenUsage {
        model_id: "warp-model".to_string(),
        warp_tokens: 4,
        ..Default::default()
    };
    assert!(warp_only.to_proto_custom_endpoint_usage().is_none());
}

#[test]
fn charged_usage_totals_saturates_wide_wire_counts_and_cumulative_totals() {
    let charges = api::RequestCharges {
        usage_by_category: HashMap::from([(
            "primary_agent".to_string(),
            api::ChargedUsage {
                direct_api_inference_usage: HashMap::from([(
                    "model".to_string(),
                    api::InferenceUsage {
                        token_count: Some(api::TokenCount {
                            input: u64::MAX,
                            output: u64::from(u32::MAX) + 1,
                            input_cache_read: u64::from(u32::MAX),
                            input_cache_write: 1,
                        }),
                        ..Default::default()
                    },
                )]),
                ..Default::default()
            },
        )]),
    };

    let mut totals = ChargedUsageTotals::from(&charges);
    assert_eq!(totals.input_tokens, u32::MAX);
    assert_eq!(totals.output_tokens, u32::MAX);
    assert_eq!(totals.input_cache_read_tokens, u32::MAX);
    assert_eq!(totals.input_cache_write_tokens, 1);
    assert_eq!(totals.total_tokens(), u32::MAX);

    totals += totals;
    assert_eq!(totals.input_tokens, u32::MAX);
    assert_eq!(totals.output_tokens, u32::MAX);
    assert_eq!(totals.input_cache_read_tokens, u32::MAX);
    assert_eq!(totals.input_cache_write_tokens, 2);
    assert_eq!(totals.total_tokens(), u32::MAX);
}
