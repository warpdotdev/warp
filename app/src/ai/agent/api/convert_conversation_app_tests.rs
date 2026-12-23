use ai_types::{AIConversationId, AmbientAgentTaskId};
use chrono::Utc;
use cloud_objects::cloud_object::{Revision, ServerMetadata, ServerPermissions};
use cloud_objects::ids::ServerId;
use persistence::model::ConversationUsageMetadata;
use warp_multi_agent_api as api;

use super::{RestorationMode, convert_conversation_data_to_ai_conversation};
use crate::ai::agent::api::ServerConversationToken;
use crate::ai::agent::conversation::{AIAgentHarness, ServerAIConversationMetadata};

fn test_server_metadata(
    server_token: &str,
    ambient_agent_task_id: Option<AmbientAgentTaskId>,
) -> ServerAIConversationMetadata {
    ServerAIConversationMetadata {
        title: "test conversation".to_string(),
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
        ambient_agent_task_id,
        server_conversation_token: ServerConversationToken::new(server_token.to_string()),
        artifacts: vec![],
    }
}
#[test]
#[allow(deprecated)]
fn test_convert_conversation_data_to_ai_conversation_sets_restored_run_id() {
    let conversation_id = AIConversationId::new();
    let ambient_agent_task_id: AmbientAgentTaskId =
        "550e8400-e29b-41d4-a716-446655440000".parse().unwrap();
    let conversation_data = api::ConversationData {
        tasks: vec![api::Task {
            id: "root".to_string(),
            messages: vec![],
            dependencies: None,
            description: String::new(),
            summary: String::new(),
            server_data: String::new(),
        }],
        ordered_message_ids: vec![],
    };

    let mut server_metadata = test_server_metadata("server-token", Some(ambient_agent_task_id));
    server_metadata.usage.total_billed_cost_in_cents = Some(3.2);
    let conversation = convert_conversation_data_to_ai_conversation(
        conversation_id,
        &conversation_data,
        server_metadata,
        RestorationMode::Continue,
    )
    .expect("conversation should restore");

    assert_eq!(conversation.id(), conversation_id);
    assert_eq!(conversation.task_id(), Some(ambient_agent_task_id));
    assert_eq!(
        conversation.run_id(),
        Some(ambient_agent_task_id.to_string())
    );
    assert_eq!(
        conversation.usage_metadata().billed_cost_in_cents(),
        Some(3.2)
    );
    assert!(conversation.usage_totals().has_usage);
}

/// Asynchronous GraphQL metadata snapshots can be stale relative to live stream accounting: a
/// snapshot may seed or advance the billed total, an absent field keeps the known baseline, and
/// a stale snapshot never regresses it.
#[test]
#[allow(deprecated)]
fn server_metadata_snapshot_seeds_billed_total_without_regressing_it() {
    let conversation_data = api::ConversationData {
        tasks: vec![api::Task {
            id: "root".to_string(),
            messages: vec![],
            dependencies: None,
            description: String::new(),
            summary: String::new(),
            server_data: String::new(),
        }],
        ordered_message_ids: vec![],
    };
    let mut conversation = convert_conversation_data_to_ai_conversation(
        AIConversationId::new(),
        &conversation_data,
        test_server_metadata("server-token", None),
        RestorationMode::Continue,
    )
    .expect("conversation should restore");
    assert_eq!(conversation.usage_metadata().billed_cost_in_cents(), None);

    let mut billed_snapshot = test_server_metadata("server-token", None);
    billed_snapshot.usage.total_billed_cost_in_cents = Some(6.5);
    conversation.set_server_metadata(billed_snapshot);
    assert_eq!(
        conversation.usage_metadata().billed_cost_in_cents(),
        Some(6.5)
    );

    let mut legacy_snapshot = test_server_metadata("server-token", None);
    legacy_snapshot.usage.total_billed_cost_in_cents = None;
    conversation.set_server_metadata(legacy_snapshot);
    assert_eq!(
        conversation.usage_metadata().billed_cost_in_cents(),
        Some(6.5),
        "an absent field must not erase a known billed total"
    );

    let mut stale_snapshot = test_server_metadata("server-token", None);
    stale_snapshot.usage.total_billed_cost_in_cents = Some(5.0);
    conversation.set_server_metadata(stale_snapshot);
    assert_eq!(
        conversation.usage_metadata().billed_cost_in_cents(),
        Some(6.5),
        "a stale snapshot must never regress the billed total"
    );
}

/// A server-metadata snapshot whose usage contents are all-default carries no
/// usage evidence, so the footer's usage entry stays hidden.
#[test]
#[allow(deprecated)]
fn set_server_metadata_with_zero_usage_keeps_footer_usage_hidden() {
    let conversation_data = api::ConversationData {
        tasks: vec![api::Task {
            id: "root".to_string(),
            messages: vec![],
            dependencies: None,
            description: String::new(),
            summary: String::new(),
            server_data: String::new(),
        }],
        ordered_message_ids: vec![],
    };
    let conversation = convert_conversation_data_to_ai_conversation(
        AIConversationId::new(),
        &conversation_data,
        test_server_metadata("server-token", None),
        RestorationMode::Continue,
    )
    .expect("conversation should restore");

    let totals = conversation.usage_totals();
    assert!(!totals.has_usage);
    assert_eq!(totals.total_cost_in_cents(), None);
}
