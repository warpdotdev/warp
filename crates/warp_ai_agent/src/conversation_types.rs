use persistence::model::{ChargedUsageTotals, PersistedAutoexecuteMode};
use warp_cli::agent::Harness;
use warp_core::ui::appearance::Appearance;
use warp_core::ui::icons::Icon;
use warp_core::ui::theme::WarpTheme;
use warp_core::ui::theme::color::internal_colors;
use warp_multi_agent_api as api;
use warpui::color::ColorU;

use crate::icons::{
    failed_icon, gray_stop_icon, in_progress_icon, succeeded_icon, yellow_stop_icon,
};
use crate::task::UpdateTaskError;
use crate::todos::AIAgentTodoList;
use crate::{
    AIAgentContext, AIAgentExchange, AIAgentInput, AIAgentOutput, AIAgentOutputStatus,
    ServerOutputId, Shared,
};

/// How a conversation's status should synchronize to the server `ai_tasks` row via
/// `LocalAgentTaskSyncModel` (REMOTE-2661).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TaskSyncMode {
    /// Ordinary conversation: its status drives the task's state and status message.
    #[default]
    Normal,
    /// A debug conversation bootstrapped into a retained setup-failure session. Its
    /// conversation ID is still reported, but its status must never construct a new task
    /// status message — the original failure record is preserved. Defense in depth: the
    /// server independently guards this by comparing the active execution ID.
    PreserveTerminalSetupFailure,
}

impl TaskSyncMode {
    /// Whether conversation status updates should be suppressed from constructing a new task
    /// state or status message for this conversation.
    pub fn suppresses_task_lifecycle_updates(self) -> bool {
        matches!(self, TaskSyncMode::PreserveTerminalSetupFailure)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TodoStatus {
    Pending,
    InProgress,
    Completed,
    Cancelled,
    Stopped,
}

impl TodoStatus {
    pub fn is_cancelled(&self) -> bool {
        matches!(self, TodoStatus::Cancelled)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordingSpanInfo {
    pub recording_id: String,
    pub status: RecordingSpanStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordingSpanStatus {
    Active,
    Captured,
}
/// Conversation usage totals for compact displays (e.g. the TUI footer's
/// usage entry).
///
/// A projection computed on demand from existing conversation state — named
/// so the underlying types don't leak through `tui_export`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ConversationUsageTotals {
    /// Total credits spent (inference + platform), from the server's
    /// cumulative usage metadata — the same number the GUI's usage footer
    /// shows as "Credits spent (total)" and the conversation details panel
    /// shows as "Credits used".
    pub credits_spent: f32,
    /// The server's cumulative snapshot of what the customer was billed, in US
    /// cents. `None` means the server did not establish one; it must not be
    /// rendered as `$0.00`.
    pub billed_cost_in_cents: Option<f32>,
    /// Whether the conversation has reported any usage. Derived from the
    /// contents of the usage metadata (not its mere presence), so a restored
    /// conversation that never ran a request keeps the footer entry hidden,
    /// while a restored legacy conversation with real usage but an unknown
    /// historical cost still shows it.
    pub has_usage: bool,
    /// Cumulative per-category charged-usage breakdown (input/output/
    /// cache-read/cache-write cost + token counts) for the whole
    /// conversation so far, from `ConversationUsageMetadata.total_charges`.
    /// `None` when the server didn't provide it (flag off, or a legacy
    /// conversation).
    pub charged_usage: Option<ChargedUsageTotals>,
}

impl ConversationUsageTotals {
    /// Cost billed to the customer so far, in US cents: the summed per-turn charges when the
    /// server streamed them, otherwise the GraphQL billed total. `None` when neither is known;
    /// the provider cost is never a substitute.
    pub fn total_cost_in_cents(&self) -> Option<f32> {
        self.charged_usage
            .map(|usage| usage.total_cost_in_cents())
            .or(self.billed_cost_in_cents)
    }
}
#[derive(thiserror::Error, Debug)]
pub enum RestoreConversationError {
    #[error("Restored conversation has no root task")]
    NoRootTask,
}

#[derive(thiserror::Error, Debug)]
#[error("Subagent task not found")]
pub struct SubagentTaskNotFound;
/// The harness that produced an agent conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AIAgentHarness {
    Oz,
    ClaudeCode,
    Gemini,
    Pi,
    Antigravity,
    Codex,
    Unknown,
}

/// Describes the format of the conversation transcript data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AIAgentSerializedBlockFormat {
    JsonV1,
}

/// Describes the format capabilities of a conversation.
#[derive(Debug, Clone)]
pub struct AIAgentConversationFormat {
    /// Whether there is a Warp MAA task list available for this conversation.
    pub has_task_list: bool,
    /// The format of the TUI serialized block, if available.
    pub block_snapshot: Option<AIAgentSerializedBlockFormat>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum AIConversationAutoexecuteMode {
    #[default]
    RespectUserSettings,
    RunToCompletion,
}

impl AIConversationAutoexecuteMode {
    pub fn is_autoexecute_any_action(&self) -> bool {
        matches!(self, AIConversationAutoexecuteMode::RunToCompletion)
    }
}

impl From<PersistedAutoexecuteMode> for AIConversationAutoexecuteMode {
    fn from(value: PersistedAutoexecuteMode) -> Self {
        match value {
            PersistedAutoexecuteMode::RespectUserSettings => Self::RespectUserSettings,
            PersistedAutoexecuteMode::RunToCompletion => Self::RunToCompletion,
        }
    }
}

impl From<AIConversationAutoexecuteMode> for PersistedAutoexecuteMode {
    fn from(value: AIConversationAutoexecuteMode) -> Self {
        match value {
            AIConversationAutoexecuteMode::RespectUserSettings => Self::RespectUserSettings,
            AIConversationAutoexecuteMode::RunToCompletion => Self::RunToCompletion,
        }
    }
}

#[derive(Clone, Copy)]
pub enum StatusColorStyle {
    /// Foreground-blend colors (`ansi_fg`) used by the regular status badge.
    Standard,
    /// Background-blend colors (`ansi_bg`) used by the cloud overlay badge.
    Cloud,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ConversationStatus {
    /// Agent is running.
    InProgress,

    /// The last turn of the agent finished with success.
    Success,

    /// The last turn of the agent completed with error.
    Error,

    /// The last turn failed transiently and an automatic recovery (retry or resume)
    /// is pending. Non-terminal: returns to `InProgress` when the recovery request
    /// sends, or falls to `Error` if recovery is exhausted.
    TransientError,

    /// The last turn of the agent was cancelled by the user.
    Cancelled,

    /// The last turn of the agent resulted in an action whose execution is blocked by the user.
    Blocked { blocked_action: String },

    /// Agent yielded via wait_for_events and is listening for inbound
    /// input. Quiescent but not terminal.
    WaitingForEvents,
}

impl From<&warp_cli_agent_sessions::CLIAgentSessionStatus> for ConversationStatus {
    fn from(status: &warp_cli_agent_sessions::CLIAgentSessionStatus) -> Self {
        use warp_cli_agent_sessions::CLIAgentSessionStatus;
        match status {
            CLIAgentSessionStatus::InProgress => ConversationStatus::InProgress,
            CLIAgentSessionStatus::Success => ConversationStatus::Success,
            CLIAgentSessionStatus::Failed { .. } => ConversationStatus::Error,
            CLIAgentSessionStatus::Blocked { message, .. } => ConversationStatus::Blocked {
                blocked_action: message.clone().unwrap_or_default(),
            },
            CLIAgentSessionStatus::Cancelled => ConversationStatus::Cancelled,
        }
    }
}

impl std::fmt::Display for ConversationStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConversationStatus::InProgress => write!(f, "In progress"),
            ConversationStatus::Success => write!(f, "Done"),
            ConversationStatus::Error => write!(f, "Error"),
            ConversationStatus::TransientError => write!(f, "Reconnecting"),
            ConversationStatus::Cancelled => write!(f, "Cancelled"),
            ConversationStatus::Blocked { .. } => write!(f, "Blocked"),
            ConversationStatus::WaitingForEvents => write!(f, "Waiting"),
        }
    }
}

impl ConversationStatus {
    pub fn render_icon(&self, appearance: &Appearance) -> warpui::elements::Icon {
        match self {
            ConversationStatus::InProgress => in_progress_icon(appearance),
            ConversationStatus::Success => succeeded_icon(appearance),
            ConversationStatus::Blocked { .. } => yellow_stop_icon(appearance),
            ConversationStatus::Error => failed_icon(appearance),
            // Recovery pending: keep the in-progress treatment rather than an error one.
            ConversationStatus::TransientError => in_progress_icon(appearance),
            ConversationStatus::Cancelled => gray_stop_icon(appearance),
            ConversationStatus::WaitingForEvents => in_progress_icon(appearance),
        }
    }

    pub fn status_icon_and_color(
        &self,
        theme: &WarpTheme,
        color_style: StatusColorStyle,
    ) -> (Icon, ColorU) {
        match self {
            ConversationStatus::InProgress => (
                Icon::ClockLoader,
                match color_style {
                    StatusColorStyle::Standard => theme.ansi_fg_magenta(),
                    StatusColorStyle::Cloud => theme.ansi_bg_magenta(),
                },
            ),
            ConversationStatus::Success => (
                Icon::Check,
                match color_style {
                    StatusColorStyle::Standard => theme.ansi_fg_green(),
                    StatusColorStyle::Cloud => theme.ansi_bg_green(),
                },
            ),
            ConversationStatus::Error => (
                Icon::Triangle,
                match color_style {
                    StatusColorStyle::Standard => theme.ansi_fg_red(),
                    StatusColorStyle::Cloud => theme.ansi_bg_red(),
                },
            ),
            ConversationStatus::TransientError => (
                Icon::ClockLoader,
                match color_style {
                    StatusColorStyle::Standard => theme.ansi_fg_yellow(),
                    StatusColorStyle::Cloud => theme.ansi_bg_yellow(),
                },
            ),
            ConversationStatus::Cancelled => (Icon::StopFilled, internal_colors::neutral_5(theme)),
            ConversationStatus::Blocked { .. } => (
                Icon::StopFilled,
                match color_style {
                    StatusColorStyle::Standard => theme.ansi_fg_yellow(),
                    StatusColorStyle::Cloud => theme.ansi_bg_yellow(),
                },
            ),
            ConversationStatus::WaitingForEvents => (
                Icon::ClockLoader,
                match color_style {
                    StatusColorStyle::Standard => theme.ansi_fg_magenta(),
                    StatusColorStyle::Cloud => theme.ansi_bg_magenta(),
                },
            ),
        }
    }

    pub fn is_in_progress(&self) -> bool {
        matches!(self, ConversationStatus::InProgress)
    }

    /// True while a transient failure is being automatically recovered.
    pub fn is_transient_error(&self) -> bool {
        matches!(self, ConversationStatus::TransientError)
    }

    pub fn is_blocked(&self) -> bool {
        matches!(self, ConversationStatus::Blocked { .. })
    }

    pub fn is_cancelled(&self) -> bool {
        matches!(self, ConversationStatus::Cancelled)
    }

    /// True iff the run is finished and cannot resume on its own.
    pub fn is_done(&self) -> bool {
        matches!(
            self,
            ConversationStatus::Success | ConversationStatus::Error | ConversationStatus::Cancelled
        )
    }

    /// True iff the agent has yielded via `wait_for_events` and is listening
    /// for inbound input.
    pub fn is_waiting_for_events(&self) -> bool {
        matches!(self, ConversationStatus::WaitingForEvents)
    }

    pub fn is_error(&self) -> bool {
        matches!(self, ConversationStatus::Error)
    }
}
/// Returns an iterator over `AIAgentContext`s attached to inputs in the given `exchanges`, in the
/// same order in which they appeared.
pub fn context_in_exchanges<'a>(
    exchanges: impl Iterator<Item = &'a AIAgentExchange> + 'a,
) -> impl Iterator<Item = &'a AIAgentContext> + 'a {
    exchanges.flat_map(|exchange| {
        exchange
            .input
            .iter()
            .filter_map(AIAgentInput::context)
            .flatten()
    })
}

impl AIAgentExchange {
    /// Returns an error if the output was already initialized.
    pub fn init_output(&mut self, server_output_id: ServerOutputId) -> Result<(), UpdateTaskError> {
        match &mut self.output_status {
            AIAgentOutputStatus::Streaming { output } => {
                if let Some(shared_output) = output {
                    // We expect to initialize output that has already been initialized if we retry
                    // after receiving a StreamInit event but before receiving any ClientActions.
                    shared_output.get_mut().server_output_id = Some(server_output_id);
                } else {
                    *output = Some(Shared::new(AIAgentOutput {
                        messages: vec![],
                        citations: vec![],
                        server_output_id: Some(server_output_id),
                        api_metadata_bytes: None,
                        suggestions: None,
                        model_info: None,
                        request_cost: None,
                    }));
                }
                Ok(())
            }
            AIAgentOutputStatus::Finished { .. } => Err(UpdateTaskError::OutputAlreadyFinished),
        }
    }

    pub fn update_suggestions(&self, suggestions: api::Suggestions) {
        if let AIAgentOutputStatus::Streaming {
            output: Some(output),
        } = &self.output_status
        {
            let mut output = output.get_mut();
            output.suggestions = Some(suggestions.into());
        }
    }
}
pub fn update_todo_list_from_todo_op(
    todo_lists: &mut Vec<AIAgentTodoList>,
    op: api::message::update_todos::Operation,
) {
    use api::message::update_todos::Operation;

    match op {
        Operation::CreateTodoList(create_todo_list) => {
            todo_lists.push(
                AIAgentTodoList::default().with_pending_items(
                    create_todo_list
                        .initial_todos
                        .into_iter()
                        .map(Into::into)
                        .collect(),
                ),
            );
        }
        Operation::UpdatePendingTodos(update_pending_todos) => {
            let updated_todo_list = todo_lists.pop().unwrap_or_default().with_pending_items(
                update_pending_todos
                    .updated_pending_todos
                    .into_iter()
                    .map(Into::into)
                    .collect(),
            );
            todo_lists.push(updated_todo_list);
        }
        Operation::MarkTodosCompleted(completed_items) => {
            if let Some(todo_list) = todo_lists.last_mut() {
                todo_list.mark_todos_complete(completed_items.todo_ids);
            }
        }
    }
}
/// Map [`AIAgentHarness`] (from `ServerAIConversationMetadata`) to the
/// canonical [`Harness`].
impl From<AIAgentHarness> for Harness {
    fn from(harness: AIAgentHarness) -> Self {
        match harness {
            AIAgentHarness::Oz => Harness::Oz,
            AIAgentHarness::ClaudeCode => Harness::Claude,
            AIAgentHarness::Gemini => Harness::Gemini,
            AIAgentHarness::Pi => Harness::Pi,
            AIAgentHarness::Antigravity => Harness::Antigravity,
            AIAgentHarness::Codex => Harness::Codex,
            AIAgentHarness::Unknown => Harness::Unknown,
        }
    }
}

impl PartialEq<Harness> for AIAgentHarness {
    fn eq(&self, other: &Harness) -> bool {
        Harness::from(*self) == *other
    }
}
impl ConversationStatus {
    /// Returns true if the updating the conversation with this status should trigger some
    /// notification to the user.
    ///
    /// Exhaustive match so a new `ConversationStatus` variant forces a
    /// deliberate decision about whether it should fire a notification.
    pub fn should_trigger_notification(&self) -> bool {
        match self {
            ConversationStatus::Success
            | ConversationStatus::Blocked { .. }
            | ConversationStatus::Error => true,
            // Streaming hasn't reached a notable state; a recovering or
            // yielded conversation is still active; user-cancellations are
            // self-evident.
            ConversationStatus::InProgress
            | ConversationStatus::TransientError
            | ConversationStatus::WaitingForEvents
            | ConversationStatus::Cancelled => false,
        }
    }
}
