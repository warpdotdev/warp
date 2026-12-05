//! Rich TUI rendering for messages received from orchestration participants.

use ai_types::AIConversationId;
use warp::tui_export::{
    BlocklistAIHistoryModel, ConversationStatus, MessageId, OrchestrationParticipantKind,
    ReceivedMessageDisplay, orchestrator_agent_id_for_conversation,
    resolve_orchestration_participant,
};
use warp_features::FeatureFlag;
use warpui::SingletonEntity;
use warpui_core::AppContext;
use warpui_core::elements::tui::{
    Modifier, TuiContainer, TuiElement, TuiStyle, TuiText, tui_collapsible,
};

use crate::agent_block::{CollapsibleSectionStates, TuiAIBlockAction};
use crate::orchestrated_agent_identity_styling::{
    AgentIdentity, assign_agent_identity_indices, stable_hash,
};
use crate::orchestration_model::ORCHESTRATOR_TAB_LABEL;
use crate::tui_builder::TuiUiBuilder;

/// Render-ready identity and lifecycle presentation for a message sender.
struct AgentMessagePresentation {
    name: String,
    status: ConversationStatus,
    identity: AgentIdentity,
}

/// Compact glyph for a conversation's lifecycle status.
pub(crate) fn conversation_status_glyph(status: &ConversationStatus) -> &'static str {
    match status {
        ConversationStatus::InProgress
        | ConversationStatus::TransientError
        | ConversationStatus::WaitingForEvents => "●",
        ConversationStatus::Success => "✓",
        ConversationStatus::Error => "×",
        ConversationStatus::Cancelled | ConversationStatus::Blocked { .. } => "■",
    }
}

/// Semantic theme style for a conversation's lifecycle glyph.
pub(crate) fn conversation_status_glyph_style(
    status: &ConversationStatus,
    builder: &TuiUiBuilder,
) -> TuiStyle {
    match status {
        ConversationStatus::InProgress
        | ConversationStatus::TransientError
        | ConversationStatus::WaitingForEvents
        | ConversationStatus::Blocked { .. } => builder.attention_glyph_style(),
        ConversationStatus::Success => builder.success_glyph_style(),
        ConversationStatus::Error => builder.error_text_style(),
        ConversationStatus::Cancelled => builder.muted_text_style(),
    }
}

/// Returns a child's stable identity index among its siblings.
fn child_identity_index(
    history: &BlocklistAIHistoryModel,
    conversation_id: AIConversationId,
    palette_len: usize,
) -> Option<usize> {
    let conversation = history.conversation(&conversation_id)?;
    let parent_id = history.resolved_parent_conversation_id_for_conversation(conversation)?;
    let siblings = history.child_conversations_of(parent_id);
    let sender_index = siblings
        .iter()
        .position(|sibling| sibling.id() == conversation_id)?;
    assign_agent_identity_indices(
        siblings
            .iter()
            .map(|sibling| sibling.agent_name().unwrap_or("Agent")),
        palette_len,
    )
    .get(sender_index)
    .copied()
}

/// Resolves a sender's name and sibling-stable identity.
fn message_presentation(
    sender_agent_id: &str,
    current_conversation_id: AIConversationId,
    builder: &TuiUiBuilder,
    app: &AppContext,
) -> AgentMessagePresentation {
    let history = BlocklistAIHistoryModel::as_ref(app);
    let palette = builder.agent_identity_palette();
    let orchestrator_agent_id = history
        .conversation(&current_conversation_id)
        .and_then(|conversation| orchestrator_agent_id_for_conversation(history, conversation));
    let participant = resolve_orchestration_participant(
        history,
        sender_agent_id,
        orchestrator_agent_id.as_deref(),
    );
    let sender = participant
        .conversation_id
        .and_then(|conversation_id| history.conversation(&conversation_id));
    let status = sender
        .map(|conversation| conversation.status().clone())
        .unwrap_or(ConversationStatus::InProgress);
    let fallback_identity_index = (!palette.is_empty()).then(|| {
        usize::try_from(stable_hash(sender_agent_id) % palette.len() as u64).unwrap_or_default()
    });
    let (name, identity) = match participant.kind {
        OrchestrationParticipantKind::Orchestrator => {
            ("Orchestrator".to_owned(), AgentIdentity::default())
        }
        OrchestrationParticipantKind::Agent { name } => (
            {
                // Depth signal: a sender that is neither the current
                // conversation's direct child nor its parent/orchestrator is
                // prefixed with its parent's name (`researcher › crawler`).
                let parent_prefix = participant.conversation_id.and_then(|sender_id| {
                    non_direct_sender_parent_label(history, sender_id, current_conversation_id)
                });
                match parent_prefix {
                    Some(parent_name) => format!("{parent_name} › {name}"),
                    None => name,
                }
            },
            participant
                .conversation_id
                .and_then(|conversation_id| {
                    child_identity_index(history, conversation_id, palette.len())
                })
                .or(fallback_identity_index)
                .and_then(|index| palette.get(index))
                .cloned()
                .unwrap_or_default(),
        ),
        OrchestrationParticipantKind::Unknown => (
            "Unknown agent".to_owned(),
            fallback_identity_index
                .and_then(|index| palette.get(index))
                .cloned()
                .unwrap_or_default(),
        ),
    };
    AgentMessagePresentation {
        name,
        status,
        identity,
    }
}

/// Returns the sender's parent name when the sender is neither the current
/// conversation's direct child nor its parent, so the collapsed header can
/// carry the interim depth signal while multi-level orchestration is
/// enabled. Falls back to `None` — the existing unprefixed treatment —
/// whenever the lineage cannot be resolved.
fn non_direct_sender_parent_label(
    history: &BlocklistAIHistoryModel,
    sender_conversation_id: AIConversationId,
    current_conversation_id: AIConversationId,
) -> Option<String> {
    if !FeatureFlag::MultiLevelOrchestration.is_enabled()
        || sender_conversation_id == current_conversation_id
    {
        return None;
    }
    let sender = history.conversation(&sender_conversation_id)?;
    let sender_parent_id = history.resolved_parent_conversation_id_for_conversation(sender)?;
    if sender_parent_id == current_conversation_id {
        return None;
    }
    let current_parent_id = history
        .conversation(&current_conversation_id)
        .and_then(|current| history.resolved_parent_conversation_id_for_conversation(current));
    if current_parent_id == Some(sender_conversation_id) {
        return None;
    }
    let parent = history.conversation(&sender_parent_id)?;
    let parent_label = parent
        .agent_name()
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            // Only the tree root is the orchestrator; an unnamed mid-tree
            // parent keeps the shared agent fallback.
            if history
                .resolved_parent_conversation_id_for_conversation(parent)
                .is_none()
            {
                ORCHESTRATOR_TAB_LABEL.to_owned()
            } else {
                "Agent".to_owned()
            }
        });
    Some(parent_label)
}

/// The persistent collapse-state key for one received message.
pub(crate) fn agent_message_section_id(message: &ReceivedMessageDisplay) -> MessageId {
    MessageId::new(format!("received-agent-message:{}", message.message_id))
}

/// Renders a received child message as a collapsed-by-default disclosure.
pub(crate) fn render_agent_message(
    states: &CollapsibleSectionStates,
    message: &ReceivedMessageDisplay,
    current_conversation_id: AIConversationId,
    app: &AppContext,
) -> Box<dyn TuiElement> {
    let builder = TuiUiBuilder::from_app(app);
    let presentation = message_presentation(
        &message.sender_agent_id,
        current_conversation_id,
        &builder,
        app,
    );
    let header_spans = [
        (
            format!("{} ", conversation_status_glyph(&presentation.status)),
            conversation_status_glyph_style(&presentation.status, &builder),
        ),
        (
            format!("{} ", presentation.identity.glyph),
            presentation.identity.style,
        ),
        (
            presentation.name,
            presentation.identity.style.add_modifier(Modifier::BOLD),
        ),
        // The helper adds another separating space with its chevron.
        (" ".to_owned(), builder.primary_text_style()),
    ];
    let preview = if message.message_body.trim().is_empty() {
        message.subject.as_str()
    } else {
        message.message_body.as_str()
    }
    .to_owned();
    let preview_style = builder.muted_text_style();
    let message_id = agent_message_section_id(message);
    let collapsed = states.is_collapsed(&message_id, true);
    let toggle_message_id = message_id.clone();
    tui_collapsible(
        collapsed,
        header_spans,
        builder.primary_text_style(),
        states.hover_state(&message_id),
        move || {
            TuiContainer::new(
                TuiText::new(preview.clone())
                    .with_style(preview_style)
                    .finish(),
            )
            .with_padding_left(4)
            .finish()
        },
        move |event_ctx, _app| {
            event_ctx.dispatch_typed_action(TuiAIBlockAction::SetSectionCollapsed {
                message_id: toggle_message_id.clone(),
                collapsed: !collapsed,
            });
        },
    )
}

#[cfg(test)]
#[path = "agent_message_tests.rs"]
mod tests;
