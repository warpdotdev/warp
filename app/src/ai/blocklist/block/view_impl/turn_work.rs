use std::collections::{HashMap, HashSet};
use std::time::Duration;

use ai::agent::action::AIAgentActionType;
use ai_types::AIAgentActionId;
use chrono::{DateTime, Local, TimeZone};
use warp_core::channel::ChannelState;
use warp_multi_agent_api as api;

use crate::FeatureFlag;
use crate::ai::agent::conversation::{AIConversation, ConversationStatus};
use crate::ai::agent::{
    AIAgentAction, AIAgentExchange, AIAgentExchangeId, AIAgentOutputMessage,
    AIAgentOutputMessageType, AIAgentOutputStatus, AIAgentText, AIAgentTextSection,
    CancellationOutcome, FinishedAIAgentOutput, SubagentCall, SubagentType, SummarizationType,
    TodoOperation,
};
use crate::ai::blocklist::BlocklistAIActionModel;
use crate::ai::blocklist::block::view_impl::output::are_all_text_sections_empty;
use crate::ai::blocklist::history_model::TurnWorkGroupKey;

/// Classification of an output message for work-run folding, matching Factory chat's `compact.ts`
/// model:
/// - `Hidden`: never renders, never splits a work run, and never creates an empty group.
/// - `Boundary`: user-visible agent output (`Text`); never folded, ends any preceding work run.
/// - `Breakout`: interrupts a work run while staying visible (plans, child launches, blocked
///   actions, interactive prompts, conversation summaries).
/// - `Groupable`: folds into a contiguous "Worked for ..." run with adjacent groupable work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WorkItemClass {
    Hidden,
    Boundary,
    Breakout,
    Groupable,
}

/// One folded run of consecutive groupable work items between visible boundaries/breakouts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorkGroup {
    pub(crate) key: TurnWorkGroupKey,
    pub(crate) anchor: (AIAgentExchangeId, usize),
    pub(crate) is_working: bool,
    pub(crate) duration: Duration,
    start_time: DateTime<Local>,
}

/// Computed work-run folding plan for all exchanges belonging to a single user turn.
#[derive(Debug, Clone, Default)]
pub(crate) struct TurnWorkPlan {
    pub(crate) turn_exchange_ids: Vec<AIAgentExchangeId>,
    pub(crate) groups: Vec<WorkGroup>,
    anchor_by_message: HashMap<(AIAgentExchangeId, usize), usize>,
    group_by_message: HashMap<(AIAgentExchangeId, usize), usize>,
    /// For each exchange that has at least one non-hidden item or terminal banner, records the
    /// group index of its final non-hidden item (`None` if it ended on a boundary, breakout,
    /// standalone singleton, or terminal banner).
    last_non_hidden_group_by_exchange: HashMap<AIAgentExchangeId, Option<usize>>,
}

impl TurnWorkPlan {
    /// Returns the `WorkGroup` whose collapsible toggle header should render immediately before
    /// `(exchange_id, message_index)`.
    pub(crate) fn header_at(
        &self,
        exchange_id: AIAgentExchangeId,
        message_index: usize,
    ) -> Option<&WorkGroup> {
        self.anchor_by_message
            .get(&(exchange_id, message_index))
            .map(|&idx| &self.groups[idx])
    }

    /// Returns the `WorkGroup` containing `(exchange_id, message_index)`, if it belongs to a
    /// folded run.
    pub(crate) fn member_group(
        &self,
        exchange_id: AIAgentExchangeId,
        message_index: usize,
    ) -> Option<&WorkGroup> {
        self.group_by_message
            .get(&(exchange_id, message_index))
            .map(|&idx| &self.groups[idx])
    }

    /// Returns `true` if `exchange_id` hosts the header of a group that is currently ticking as
    /// `Working`.
    pub(crate) fn has_active_work_group_anchored_on(&self, exchange_id: AIAgentExchangeId) -> bool {
        self.groups
            .iter()
            .any(|group| group.is_working && group.anchor.0 == exchange_id)
    }

    /// Returns `true` if `exchange_id` is a continuation exchange whose most recent preceding
    /// non-hidden exchange in the turn ended in a collapsed work group.
    pub(crate) fn is_preceded_by_collapsed_group(
        &self,
        exchange_id: AIAgentExchangeId,
        is_expanded: impl Fn(&TurnWorkGroupKey) -> bool,
    ) -> bool {
        let Some(pos) = self
            .turn_exchange_ids
            .iter()
            .position(|&id| id == exchange_id)
        else {
            return false;
        };
        for &prev_exchange_id in self.turn_exchange_ids[..pos].iter().rev() {
            if let Some(last_group) = self
                .last_non_hidden_group_by_exchange
                .get(&prev_exchange_id)
            {
                return last_group.is_some_and(|idx| !is_expanded(&self.groups[idx].key));
            }
        }
        false
    }

    /// Returns `true` if `action_id` within `exchange` belongs to a currently collapsed work group.
    pub(crate) fn is_action_in_collapsed_group(
        &self,
        exchange: &AIAgentExchange,
        action_id: &AIAgentActionId,
        is_expanded: impl Fn(&TurnWorkGroupKey) -> bool,
    ) -> bool {
        let Some(output) = exchange.output_status.output() else {
            return false;
        };
        let output = output.get();
        output
            .messages
            .iter()
            .enumerate()
            .find_map(|(idx, msg)| match &msg.message {
                AIAgentOutputMessageType::Action(action) if &action.id == action_id => Some(idx),
                _ => None,
            })
            .and_then(|idx| self.member_group(exchange.id, idx))
            .is_some_and(|group| !is_expanded(&group.key))
    }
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

/// Advances section indices for a skipped `AIAgentText` so link-detection and embedded-code-editor
/// offsets stay in sync with `AIAgentOutput::all_text()`.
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

fn classify_action(action: &AIAgentActionType) -> WorkItemClass {
    match action {
        // Plans, child-agent launches, and interactive user prompts always break out and stay
        // visible outside any folded work group.
        AIAgentActionType::CreateDocuments(_)
        | AIAgentActionType::RunAgents(_)
        | AIAgentActionType::SuggestNewConversation { .. }
        | AIAgentActionType::SuggestPrompt(_) => WorkItemClass::Breakout,
        AIAgentActionType::AskUserQuestion { .. } => {
            if FeatureFlag::AskUserQuestion.is_enabled() {
                WorkItemClass::Breakout
            } else {
                WorkItemClass::Hidden
            }
        }

        // Waits and non-rendered client/bookkeeping actions never break a work run and never
        // create an empty "Worked for" row.
        AIAgentActionType::WaitForEvents { .. }
        | AIAgentActionType::WriteToLongRunningShellCommand { .. }
        | AIAgentActionType::ReadShellCommandOutput { .. }
        | AIAgentActionType::ReadDocuments(_)
        | AIAgentActionType::FetchConversation { .. }
        | AIAgentActionType::InitProject
        | AIAgentActionType::OpenCodeReview
        | AIAgentActionType::TransferShellCommandControlToUser { .. } => WorkItemClass::Hidden,

        AIAgentActionType::InsertCodeReviewComments { .. } => {
            if FeatureFlag::PRCommentsV2.is_enabled() {
                WorkItemClass::Groupable
            } else {
                WorkItemClass::Hidden
            }
        }

        // Tool work folded into contiguous "Worked for ..." runs (matching Factory's
        // `GROUPABLE_TOOL_CASES`). Blocked actions are promoted to `Breakout` before reaching
        // this match.
        AIAgentActionType::RequestCommandOutput { .. }
        | AIAgentActionType::ReadFiles(_)
        | AIAgentActionType::RequestFileEdits { .. }
        | AIAgentActionType::Grep { .. }
        | AIAgentActionType::FileGlob { .. }
        | AIAgentActionType::FileGlobV2 { .. }
        | AIAgentActionType::SearchCodebase(_)
        | AIAgentActionType::CallMCPTool { .. }
        | AIAgentActionType::ReadMCPResource { .. }
        | AIAgentActionType::EditDocuments(_)
        | AIAgentActionType::UseComputer(_)
        | AIAgentActionType::StartRecording { .. }
        | AIAgentActionType::StopRecording { .. }
        | AIAgentActionType::RequestComputerUse(_)
        | AIAgentActionType::ReadSkill(_)
        | AIAgentActionType::UploadArtifact(_)
        | AIAgentActionType::SendMessageToAgent { .. } => WorkItemClass::Groupable,
    }
}

fn are_all_text_sections_blank(sections: &[AIAgentTextSection]) -> bool {
    are_all_text_sections_empty(sections)
        || sections.iter().all(|section| match section {
            AIAgentTextSection::PlainText { text } => text.text().trim().is_empty(),
            _ => section.is_empty(),
        })
}

/// Classifies an output message using Factory chat's `compact.ts` rules.
pub(crate) fn classify_message(
    message: &AIAgentOutputMessage,
    is_action_blocked: bool,
) -> WorkItemClass {
    match &message.message {
        AIAgentOutputMessageType::Text(AIAgentText { sections }) => {
            if are_all_text_sections_blank(sections) {
                WorkItemClass::Hidden
            } else {
                WorkItemClass::Boundary
            }
        }
        AIAgentOutputMessageType::Reasoning {
            text: AIAgentText { sections },
            ..
        } => {
            if are_all_text_sections_blank(sections) {
                WorkItemClass::Hidden
            } else {
                WorkItemClass::Groupable
            }
        }
        AIAgentOutputMessageType::Summarization {
            text: AIAgentText { sections },
            summarization_type: SummarizationType::ConversationSummary,
            ..
        } if !are_all_text_sections_blank(sections) => WorkItemClass::Breakout,
        AIAgentOutputMessageType::Summarization { .. } => WorkItemClass::Hidden,
        AIAgentOutputMessageType::Action(AIAgentAction { action, .. }) => {
            if is_action_blocked {
                WorkItemClass::Breakout
            } else {
                classify_action(action)
            }
        }
        AIAgentOutputMessageType::Subagent(SubagentCall {
            subagent_type: SubagentType::ConversationSearch { .. },
            ..
        }) => WorkItemClass::Groupable,
        AIAgentOutputMessageType::Subagent(_) => WorkItemClass::Hidden,
        AIAgentOutputMessageType::TodoOperation(todo) => match todo {
            TodoOperation::UpdateTodos { todos } if !todos.is_empty() => WorkItemClass::Groupable,
            TodoOperation::MarkAsCompleted { .. } => WorkItemClass::Groupable,
            _ => WorkItemClass::Hidden,
        },
        AIAgentOutputMessageType::WebSearch(_) => {
            if FeatureFlag::WebSearchUI.is_enabled() {
                WorkItemClass::Groupable
            } else {
                WorkItemClass::Hidden
            }
        }
        AIAgentOutputMessageType::WebFetch(_) => {
            if FeatureFlag::WebFetchUI.is_enabled() {
                WorkItemClass::Groupable
            } else {
                WorkItemClass::Hidden
            }
        }
        AIAgentOutputMessageType::CommentsAddressed { comments } => {
            if comments.is_empty() {
                WorkItemClass::Hidden
            } else {
                WorkItemClass::Groupable
            }
        }
        AIAgentOutputMessageType::DebugOutput { .. } => {
            if ChannelState::enable_debug_features() {
                WorkItemClass::Groupable
            } else {
                WorkItemClass::Hidden
            }
        }
        AIAgentOutputMessageType::MessagesReceivedFromAgents { messages } => {
            if messages.is_empty() {
                WorkItemClass::Hidden
            } else {
                WorkItemClass::Groupable
            }
        }
        AIAgentOutputMessageType::ArtifactCreated(_)
        | AIAgentOutputMessageType::SkillInvoked(_)
        | AIAgentOutputMessageType::EventsFromAgents { .. } => WorkItemClass::Hidden,
    }
}

/// Returns `true` for groupable items that stay standalone when they are the sole member of a run
/// (matching Factory's `isStandaloneSingleton` for lone reasoning blocks).
fn is_standalone_singleton(message: &AIAgentOutputMessage) -> bool {
    matches!(message.message, AIAgentOutputMessageType::Reasoning { .. })
}

/// Returns `true` when the conversation status indicates the agent is actively executing work
/// (as opposed to finished, waiting for user confirmation, or waiting for agent events).
pub(crate) fn is_conversation_actively_working(status: &ConversationStatus) -> bool {
    status.is_in_progress() || status.is_transient_error()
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

/// Formats the header label for a collapsible work group row.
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

struct PendingMember<'a> {
    exchange_id: AIAgentExchangeId,
    message_index: usize,
    message: &'a AIAgentOutputMessage,
    exchange_start: DateTime<Local>,
    exchange_finish: Option<DateTime<Local>>,
}

struct MessageTimestamps<'a> {
    by_message_id: HashMap<&'a str, DateTime<Local>>,
    tool_result_by_call_id: HashMap<AIAgentActionId, DateTime<Local>>,
}

impl<'a> MessageTimestamps<'a> {
    fn from_turn_exchanges(
        conversation: &'a AIConversation,
        turn_message_ids: &HashSet<&str>,
    ) -> Self {
        let mut by_message_id = HashMap::new();
        let mut tool_result_by_call_id = HashMap::new();
        if turn_message_ids.is_empty() {
            return Self {
                by_message_id,
                tool_result_by_call_id,
            };
        }
        if let Some(source) = conversation.get_root_task().and_then(|task| task.source()) {
            let mut remaining = turn_message_ids.len();
            // Walk in reverse so the active (latest) turn resolves in O(turn_len) instead of
            // scanning the entire conversation history.
            for msg in source.messages.iter().rev() {
                if msg.id.is_empty() || !turn_message_ids.contains(msg.id.as_str()) {
                    continue;
                }
                remaining -= 1;
                if let Some(ts) = msg.timestamp.as_ref().and_then(|ts| {
                    let nanos = if ts.nanos < 0 { 0 } else { ts.nanos as u32 };
                    Local.timestamp_opt(ts.seconds, nanos).single()
                }) {
                    by_message_id.insert(msg.id.as_str(), ts);
                    if let Some(api::message::Message::ToolCallResult(result)) = &msg.message
                        && !result.tool_call_id.is_empty()
                    {
                        tool_result_by_call_id
                            .insert(AIAgentActionId::from(result.tool_call_id.clone()), ts);
                    }
                }
                if remaining == 0 {
                    break;
                }
            }
        }
        Self {
            by_message_id,
            tool_result_by_call_id,
        }
    }

    fn member_start(&self, member: &PendingMember<'_>) -> DateTime<Local> {
        self.by_message_id
            .get(&*member.message.id)
            .copied()
            .unwrap_or(member.exchange_start)
    }

    fn member_end(&self, member: &PendingMember<'_>) -> Option<DateTime<Local>> {
        if let AIAgentOutputMessageType::Action(action) = &member.message.message
            && let Some(&ts) = self.tool_result_by_call_id.get(&action.id)
        {
            return Some(ts);
        }
        self.by_message_id
            .get(&*member.message.id)
            .copied()
            .or(member.exchange_finish)
    }
}

fn exchange_has_terminal_banner(exchange: &AIAgentExchange) -> bool {
    match &exchange.output_status {
        AIAgentOutputStatus::Finished {
            finished_output: FinishedAIAgentOutput::Error { error, .. },
        } => !error.should_suppress_during_recovery(),
        AIAgentOutputStatus::Finished {
            finished_output: FinishedAIAgentOutput::Cancelled { reason, .. },
        } => {
            !FeatureFlag::AgentView.is_enabled()
                && !matches!(
                    reason.conversation_outcome(),
                    CancellationOutcome::KeepInProgress | CancellationOutcome::Succeeded
                )
        }
        _ => false,
    }
}

struct TurnWorkPlanBuilder<'a> {
    timestamps: MessageTimestamps<'a>,
    groups: Vec<WorkGroup>,
    anchor_by_message: HashMap<(AIAgentExchangeId, usize), usize>,
    group_by_message: HashMap<(AIAgentExchangeId, usize), usize>,
    last_non_hidden_group_by_exchange: HashMap<AIAgentExchangeId, Option<usize>>,
    current_run: Vec<PendingMember<'a>>,
    last_entry_is_group: bool,
}

impl<'a> TurnWorkPlanBuilder<'a> {
    fn new(timestamps: MessageTimestamps<'a>) -> Self {
        Self {
            timestamps,
            groups: Vec::new(),
            anchor_by_message: HashMap::new(),
            group_by_message: HashMap::new(),
            last_non_hidden_group_by_exchange: HashMap::new(),
            current_run: Vec::new(),
            last_entry_is_group: false,
        }
    }

    fn flush(&mut self) {
        if self.current_run.is_empty() {
            return;
        }
        if self.current_run.len() == 1 && is_standalone_singleton(self.current_run[0].message) {
            let ex_id = self.current_run[0].exchange_id;
            self.last_non_hidden_group_by_exchange.insert(ex_id, None);
            self.current_run.clear();
            self.last_entry_is_group = false;
            return;
        }

        let first = &self.current_run[0];
        let last = &self.current_run[self.current_run.len() - 1];
        let start_time = self.timestamps.member_start(first);
        let recorded_end = self.timestamps.member_end(last).unwrap_or(start_time);
        let recorded_span = (recorded_end - start_time)
            .to_std()
            .unwrap_or(Duration::ZERO);
        let reasoning_sum: Duration = self
            .current_run
            .iter()
            .filter_map(|member| match &member.message.message {
                AIAgentOutputMessageType::Reasoning {
                    finished_duration: Some(dur),
                    ..
                } => Some(*dur),
                _ => None,
            })
            .sum();

        let group_index = self.groups.len();
        let anchor = (first.exchange_id, first.message_index);
        self.anchor_by_message.insert(anchor, group_index);
        for member in &self.current_run {
            self.group_by_message
                .insert((member.exchange_id, member.message_index), group_index);
            self.last_non_hidden_group_by_exchange
                .insert(member.exchange_id, Some(group_index));
        }

        self.groups.push(WorkGroup {
            key: TurnWorkGroupKey {
                exchange_id: first.exchange_id,
                message_id: first.message.id.clone(),
            },
            anchor,
            is_working: false,
            duration: recorded_span.max(reasoning_sum),
            start_time,
        });
        self.current_run.clear();
        self.last_entry_is_group = true;
    }

    fn record_non_group_item(&mut self, exchange_id: AIAgentExchangeId) {
        self.flush();
        self.last_non_hidden_group_by_exchange
            .insert(exchange_id, None);
        self.last_entry_is_group = false;
    }
}

/// Computes the work-run folding plan for the turn containing `exchange_id`.
pub(crate) fn compute_turn_work_plan(
    conversation: &AIConversation,
    exchange_id: AIAgentExchangeId,
    action_model: &BlocklistAIActionModel,
) -> TurnWorkPlan {
    compute_turn_work_plan_with(conversation, exchange_id, |message| {
        is_message_action_blocked(message, action_model)
    })
}

pub(crate) fn compute_turn_work_plan_with(
    conversation: &AIConversation,
    exchange_id: AIAgentExchangeId,
    is_action_blocked: impl Fn(&AIAgentOutputMessage) -> bool,
) -> TurnWorkPlan {
    let turn_exchange_ids = conversation.turn_exchange_ids(exchange_id);
    let is_latest_turn = conversation
        .root_task_exchanges()
        .last()
        .is_some_and(|latest| turn_exchange_ids.contains(&latest.id));
    let is_actively_working =
        is_latest_turn && is_conversation_actively_working(conversation.status());

    // Collect owned output guards per exchange so references to messages stay valid across the
    // turn scan.
    let exchanges_with_outputs: Vec<_> = turn_exchange_ids
        .iter()
        .filter_map(|&id| {
            let exchange = conversation.exchange_with_id(id)?;
            let output = exchange.output_status.output().map(|o| o.get());
            Some((exchange, output))
        })
        .collect();

    let mut turn_message_ids: HashSet<&str> = HashSet::new();
    for (exchange, output) in &exchanges_with_outputs {
        turn_message_ids.extend(exchange.added_message_ids.iter().map(|id| &**id));
        if let Some(output) = output {
            turn_message_ids.extend(output.messages.iter().map(|msg| &*msg.id));
        }
    }

    let timestamps = MessageTimestamps::from_turn_exchanges(conversation, &turn_message_ids);
    let mut builder = TurnWorkPlanBuilder::new(timestamps);

    for (exchange, output) in &exchanges_with_outputs {
        if let Some(output) = output {
            for (message_index, message) in output.messages.iter().enumerate() {
                let blocked = is_action_blocked(message);
                match classify_message(message, blocked) {
                    WorkItemClass::Hidden => continue,
                    WorkItemClass::Groupable => {
                        builder.current_run.push(PendingMember {
                            exchange_id: exchange.id,
                            message_index,
                            message,
                            exchange_start: exchange.start_time,
                            exchange_finish: exchange.finish_time,
                        });
                    }
                    WorkItemClass::Boundary | WorkItemClass::Breakout => {
                        builder.record_non_group_item(exchange.id);
                    }
                }
            }
        }

        if exchange_has_terminal_banner(exchange) {
            builder.record_non_group_item(exchange.id);
        }
    }

    builder.flush();

    if is_actively_working
        && builder.last_entry_is_group
        && let Some(trailing) = builder.groups.last_mut()
    {
        trailing.is_working = true;
        let live_span = (Local::now() - trailing.start_time)
            .to_std()
            .unwrap_or(Duration::ZERO);
        trailing.duration = trailing.duration.max(live_span);
    }

    TurnWorkPlan {
        turn_exchange_ids,
        groups: builder.groups,
        anchor_by_message: builder.anchor_by_message,
        group_by_message: builder.group_by_message,
        last_non_hidden_group_by_exchange: builder.last_non_hidden_group_by_exchange,
    }
}

#[cfg(test)]
#[path = "turn_work_tests.rs"]
mod tests;
