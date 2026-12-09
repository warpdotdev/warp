use std::time::Duration;

use ai::agent::action::AIAgentActionType;
use chrono::Local;

use crate::ai::agent::conversation::AIConversation;
use crate::ai::agent::{
    AIAgentAction, AIAgentExchangeId, AIAgentOutputMessage, AIAgentOutputMessageType, AIAgentText,
    AIAgentTextSection,
};
use crate::ai::blocklist::BlocklistAIActionModel;
use crate::ai::blocklist::block::view_impl::output::are_all_text_sections_empty;

/// Summarized metadata for a turn's collapsible work section.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TurnWorkSummary {
    pub(crate) turn_root_exchange_id: AIAgentExchangeId,
    pub(crate) is_turn_root: bool,
    pub(crate) is_last_exchange_in_turn: bool,
    pub(crate) has_work: bool,
    pub(crate) is_working: bool,
    pub(crate) duration: Duration,
}

/// Returns `true` if `message` is an action currently blocked waiting on user confirmation.
pub(crate) fn is_message_action_blocked(
    message: &AIAgentOutputMessage,
    action_model: &BlocklistAIActionModel,
) -> bool {
    match &message.message {
        AIAgentOutputMessageType::Action(action) => action_model
            .get_action_status(&action.id)
            .is_some_and(|status| status.is_blocked()),
        _ => false,
    }
}

/// Advances section indices for a skipped `AIAgentText` so link-detection offsets stay in sync.
pub(crate) fn advance_skipped_text_sections(
    sections: &[AIAgentTextSection],
    text_section_index: &mut usize,
    code_section_index: &mut usize,
    table_section_index: &mut usize,
    image_section_index: &mut usize,
) {
    for section in sections {
        match section {
            AIAgentTextSection::PlainText { .. } => *text_section_index += 1,
            AIAgentTextSection::Code { .. } => *code_section_index += 1,
            AIAgentTextSection::Table { .. } => *table_section_index += 1,
            AIAgentTextSection::Image { .. } | AIAgentTextSection::MermaidDiagram { .. } => {
                *image_section_index += 1;
            }
        }
    }
}

/// Returns `true` if `action` is a background/investigation tool action that folds into the
/// collapsible turn-work section when it is not blocked waiting for user confirmation.
pub(crate) fn is_collapsible_tool_action(action: &AIAgentActionType) -> bool {
    match action {
        AIAgentActionType::RequestCommandOutput { .. }
        | AIAgentActionType::WriteToLongRunningShellCommand { .. }
        | AIAgentActionType::ReadShellCommandOutput { .. }
        | AIAgentActionType::ReadFiles(_)
        | AIAgentActionType::Grep { .. }
        | AIAgentActionType::FileGlob { .. }
        | AIAgentActionType::FileGlobV2 { .. }
        | AIAgentActionType::SearchCodebase(_)
        | AIAgentActionType::CallMCPTool { .. }
        | AIAgentActionType::ReadMCPResource { .. }
        | AIAgentActionType::ReadDocuments(_)
        | AIAgentActionType::ReadSkill(_)
        | AIAgentActionType::UseComputer(_)
        | AIAgentActionType::StartRecording { .. }
        | AIAgentActionType::StopRecording { .. }
        | AIAgentActionType::UploadArtifact(_)
        | AIAgentActionType::RequestComputerUse(_)
        | AIAgentActionType::FetchConversation { .. }
        | AIAgentActionType::WaitForEvents { .. } => true,

        // Deliverables, interactive prompts, and user-facing cards stay visible outside the
        // collapsed work block.
        AIAgentActionType::RequestFileEdits { .. }
        | AIAgentActionType::CreateDocuments(_)
        | AIAgentActionType::EditDocuments(_)
        | AIAgentActionType::AskUserQuestion { .. }
        | AIAgentActionType::RunAgents(_)
        | AIAgentActionType::SendMessageToAgent { .. }
        | AIAgentActionType::SuggestNewConversation { .. }
        | AIAgentActionType::SuggestPrompt(_)
        | AIAgentActionType::InitProject
        | AIAgentActionType::OpenCodeReview
        | AIAgentActionType::InsertCodeReviewComments { .. }
        | AIAgentActionType::TransferShellCommandControlToUser { .. } => false,
    }
}

fn is_collapsible_tool_message(message: &AIAgentOutputMessage, is_action_blocked: bool) -> bool {
    match &message.message {
        AIAgentOutputMessageType::Action(AIAgentAction { action, .. }) => {
            !is_action_blocked && is_collapsible_tool_action(action)
        }
        AIAgentOutputMessageType::TodoOperation(_)
        | AIAgentOutputMessageType::WebSearch(_)
        | AIAgentOutputMessageType::WebFetch(_)
        | AIAgentOutputMessageType::Subagent(_)
        | AIAgentOutputMessageType::SkillInvoked(_) => true,

        AIAgentOutputMessageType::Text(_)
        | AIAgentOutputMessageType::Reasoning { .. }
        | AIAgentOutputMessageType::Summarization { .. }
        | AIAgentOutputMessageType::CommentsAddressed { .. }
        | AIAgentOutputMessageType::DebugOutput { .. }
        | AIAgentOutputMessageType::ArtifactCreated(_)
        | AIAgentOutputMessageType::MessagesReceivedFromAgents { .. }
        | AIAgentOutputMessageType::EventsFromAgents { .. } => false,
    }
}

/// Returns `true` if `message` belongs to the collapsible turn-work section (either reasoning or a
/// collapsible tool message).
pub(crate) fn is_collapsible_work_message(
    message: &AIAgentOutputMessage,
    is_action_blocked: bool,
) -> bool {
    match &message.message {
        AIAgentOutputMessageType::Reasoning {
            text: AIAgentText { sections },
            ..
        } => !are_all_text_sections_empty(sections),
        _ => is_collapsible_tool_message(message, is_action_blocked),
    }
}

/// Returns `true` if a `Text` message is an intermediate status update rather than the turn's
/// final response (either it belongs to a non-final exchange in the turn, or a collapsible tool
/// call follows it in the same exchange).
pub(crate) fn is_intermediate_text_message(
    is_last_exchange_in_turn: bool,
    following_messages: &[AIAgentOutputMessage],
) -> bool {
    !is_last_exchange_in_turn
        || following_messages
            .iter()
            .any(|msg| is_collapsible_tool_message(msg, false))
}

/// Formats a work duration compactly (e.g., `12s`, `2m 51s`, `1h 3m`).
pub(crate) fn format_worked_duration(duration: Duration) -> String {
    let total_secs = duration.as_secs();
    if total_secs < 60 {
        format!("{total_secs}s")
    } else if total_secs < 3600 {
        let mins = total_secs / 60;
        let secs = total_secs % 60;
        if secs == 0 {
            format!("{mins}m")
        } else {
            format!("{mins}m {secs}s")
        }
    } else {
        let hours = total_secs / 3600;
        let mins = (total_secs % 3600) / 60;
        if mins == 0 {
            format!("{hours}h")
        } else {
            format!("{hours}h {mins}m")
        }
    }
}

/// Formats the header label for the turn-work collapsible row.
pub(crate) fn format_turn_work_header(is_working: bool, duration: Duration) -> String {
    if is_working {
        if duration.as_secs() == 0 {
            "Working...".to_string()
        } else {
            format!("Working for {}", format_worked_duration(duration))
        }
    } else {
        format!(
            "Worked for {}",
            format_worked_duration(duration.max(Duration::from_secs(1)))
        )
    }
}

/// Computes the turn-level work summary for `exchange_id` within `conversation`.
pub(crate) fn compute_turn_work_summary(
    conversation: &AIConversation,
    exchange_id: AIAgentExchangeId,
    action_model: &BlocklistAIActionModel,
) -> TurnWorkSummary {
    let turn_exchange_ids = conversation.turn_exchange_ids(exchange_id);
    let turn_root_exchange_id = *turn_exchange_ids.first().unwrap_or(&exchange_id);
    let is_turn_root = turn_root_exchange_id == exchange_id;
    let is_last_exchange_in_turn = turn_exchange_ids.last() == Some(&exchange_id);

    let is_latest_turn = conversation
        .root_task_exchanges()
        .last()
        .is_some_and(|latest| turn_exchange_ids.contains(&latest.id));
    let is_working = is_latest_turn && conversation.status().is_in_progress();

    let mut has_work = false;
    let mut start_time = None;
    let mut end_time = None;

    for id in &turn_exchange_ids {
        let Some(exchange) = conversation.exchange_with_id(*id) else {
            continue;
        };
        if start_time.is_none() {
            start_time = Some(exchange.start_time);
        }
        if let Some(ft) = exchange.finish_time {
            end_time = Some(ft);
        }

        if !has_work && let Some(output) = exchange.output_status.output() {
            let output = output.get();
            has_work = output.messages.iter().any(|msg| {
                is_collapsible_work_message(msg, is_message_action_blocked(msg, action_model))
            });
        }
    }

    let duration = match start_time {
        Some(start) => {
            let end = if is_working {
                Local::now()
            } else {
                end_time.unwrap_or(start)
            };
            (end - start).to_std().unwrap_or(Duration::ZERO)
        }
        None => Duration::ZERO,
    };

    TurnWorkSummary {
        turn_root_exchange_id,
        is_turn_root,
        is_last_exchange_in_turn,
        has_work,
        is_working,
        duration,
    }
}

#[cfg(test)]
#[path = "turn_work_tests.rs"]
mod tests;
