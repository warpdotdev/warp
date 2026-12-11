use std::env;
use std::ffi::OsStr;
use std::io::{self, Write};

use ai_types::AIConversationId;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use warp::tui_export::{
    AIActionStatus, AIAgentActionResultType, AIAgentActionType, AIAgentTextSection, ActiveSession,
    BlocklistAIActionEvent, BlocklistAIActionModel, BlocklistAIHistoryEvent,
    BlocklistAIHistoryModel, ConversationSelectionHandle, ConversationStatus,
    ConversationStatusUpdate,
};
use warp_core::cli_agent_protocol::{
    CLI_AGENT_NOTIFICATION_SENTINEL, CLIAgentNotification, WARP_CLI_AGENT_PROTOCOL_VERSION_ENV,
    WARP_CLIENT_VERSION_ENV,
};
use warp_terminal::model::escape_sequences::{C0, C1, tmux_passthrough};
use warpui::{AppContext, Entity, EntityId, ModelContext, ModelHandle, SingletonEntity as _};

use crate::tool_call_labels::tool_call_label;

const WARP_TUI_AGENT_NAME: &str = "warp-tui";
const MAX_NOTIFICATION_DESCRIPTION_CHARS: usize = 320;

/// Returns whether the host terminal advertises structured Warp notifications.
///
/// Requiring both values matches the Claude plugin's structured-notification
/// capability check and prevents standalone TUI runs from emitting Warp OSC.
pub(crate) fn host_supports_cli_agent_notifications() -> bool {
    let protocol_version = env::var_os(WARP_CLI_AGENT_PROTOCOL_VERSION_ENV);
    let client_version = env::var_os(WARP_CLIENT_VERSION_ENV);
    has_warp_host_capability(protocol_version.as_deref(), client_version.as_deref())
}

fn has_warp_host_capability(
    protocol_version: Option<&OsStr>,
    client_version: Option<&OsStr>,
) -> bool {
    protocol_version.is_some_and(|value| !value.is_empty())
        && client_version.is_some_and(|value| !value.is_empty())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct StatusOscEvent {
    event: &'static str,
    error_type: Option<&'static str>,
}

/// Publishes this TUI session's agent lifecycle through terminal OSC protocols.
///
/// Emits Warp's structured `OSC 777` events when the host terminal advertises
/// Warp CLI-agent notification support, and always emits generic Program Status
/// Protocol (`OSC 7501`) reports for compatible host terminals.
pub(crate) struct CliAgentOscEventPublisher {
    terminal_surface_id: EntityId,
    active_session: ModelHandle<ActiveSession>,
    conversation_selection: ConversationSelectionHandle,
    emit_warp_osc_777: bool,
}

impl Entity for CliAgentOscEventPublisher {
    type Event = ();
}

impl Drop for CliAgentOscEventPublisher {
    fn drop(&mut self) {
        write_osc_sequence(&format_osc_7501_clear());
    }
}

impl CliAgentOscEventPublisher {
    pub(crate) fn new(
        terminal_surface_id: EntityId,
        active_session: ModelHandle<ActiveSession>,
        conversation_selection: ConversationSelectionHandle,
        action_model: &ModelHandle<BlocklistAIActionModel>,
        emit_warp_osc_777: bool,
        ctx: &mut ModelContext<Self>,
    ) -> Self {
        ctx.subscribe_to_model(action_model, |publisher, action_model, event, ctx| {
            publisher.handle_action_event(&action_model, event, ctx);
        });
        ctx.subscribe_to_model(
            &BlocklistAIHistoryModel::handle(ctx),
            |publisher, _, event, ctx| publisher.handle_history_event(event, ctx),
        );
        Self {
            terminal_surface_id,
            active_session,
            conversation_selection,
            emit_warp_osc_777,
        }
    }

    pub(crate) fn publish_session_start(&self, ctx: &AppContext) {
        let mut notification = self.notification("session_start", ctx);
        notification.summary = Some("Warp Agent session started.".to_owned());
        self.publish(notification);
    }

    pub(crate) fn publish_prompt_submit(&self, prompt: String, ctx: &AppContext) {
        let mut notification = self.notification("prompt_submit", ctx);
        notification.query = notification_excerpt(&prompt);
        notification.summary = Some("Warp Agent is working on your request.".to_owned());
        self.publish(notification);
    }

    fn handle_action_event(
        &self,
        action_model: &ModelHandle<BlocklistAIActionModel>,
        event: &BlocklistAIActionEvent,
        ctx: &AppContext,
    ) {
        match event {
            BlocklistAIActionEvent::ActionBlockedOnUserConfirmation(action_id) => {
                let Some(selected_conversation_id) = self
                    .conversation_selection
                    .as_ref(ctx)
                    .selected_conversation_id(ctx)
                else {
                    return;
                };
                let action_model = action_model.as_ref(ctx);
                let Some(action) = action_model
                    .get_pending_actions_for_conversation(&selected_conversation_id)
                    .find(|action| &action.id == action_id)
                else {
                    return;
                };
                if let AIAgentActionType::AskUserQuestion { questions } = &action.action {
                    let mut notification = self.notification("question_asked", ctx);
                    notification.summary = notification_excerpt(
                        &questions
                            .iter()
                            .map(|item| item.question.as_str())
                            .collect::<Vec<_>>()
                            .join("\n"),
                    );
                    notification.tool_name = Some(action.action.user_friendly_name());
                    self.publish(notification);
                } else {
                    let mut notification = self.notification("permission_request", ctx);
                    notification.tool_name = Some(action.action.user_friendly_name());
                    notification.summary = Some(tool_call_label(
                        action,
                        Some(&AIActionStatus::Blocked),
                        false,
                        None,
                    ));
                    self.publish(notification);
                }
            }
            BlocklistAIActionEvent::FinishedAction {
                action_id,
                conversation_id,
                ..
            } => {
                let selected_conversation_id = self
                    .conversation_selection
                    .as_ref(ctx)
                    .selected_conversation_id(ctx);
                let finished_asking_question = action_model
                    .as_ref(ctx)
                    .get_action_result(action_id)
                    .is_some_and(|result| {
                        matches!(&result.result, AIAgentActionResultType::AskUserQuestion(_))
                    });
                if finished_asking_question && selected_conversation_id == Some(*conversation_id) {
                    self.publish(self.notification("tool_complete", ctx));
                }
            }
            BlocklistAIActionEvent::QueuedAction(_)
            | BlocklistAIActionEvent::ExecutingAction(_)
            | BlocklistAIActionEvent::InitProject(_)
            | BlocklistAIActionEvent::ToggleCodeReview(_)
            | BlocklistAIActionEvent::InsertCodeReviewComments { .. } => {}
        }
    }

    fn handle_history_event(&self, event: &BlocklistAIHistoryEvent, ctx: &AppContext) {
        if event
            .terminal_surface_id()
            .is_some_and(|id| id != self.terminal_surface_id)
        {
            return;
        }
        let BlocklistAIHistoryEvent::UpdatedConversationStatus {
            conversation_id,
            update,
            new_status,
            ..
        } = event
        else {
            return;
        };
        let selected_conversation_id = self
            .conversation_selection
            .as_ref(ctx)
            .selected_conversation_id(ctx);
        let Some(status_event) = status_osc_event(
            selected_conversation_id,
            *conversation_id,
            update,
            new_status,
        ) else {
            return;
        };
        let mut notification = self.notification(status_event.event, ctx);
        notification.error_type = status_event.error_type.map(str::to_owned);
        notification.summary = Some(
            match new_status {
                ConversationStatus::Success => "Warp Agent completed your request.",
                ConversationStatus::Error => "Warp Agent encountered an error.",
                ConversationStatus::Cancelled => "Warp Agent was cancelled.",
                ConversationStatus::InProgress => "Warp Agent is working on your request.",
                ConversationStatus::Blocked { .. } => "Warp Agent is waiting for your input.",
                ConversationStatus::TransientError => "Warp Agent is reconnecting.",
                ConversationStatus::WaitingForEvents => "Warp Agent is waiting for events.",
            }
            .to_owned(),
        );
        if let Some(conversation) =
            BlocklistAIHistoryModel::as_ref(ctx).conversation(conversation_id)
        {
            notification.query = conversation
                .latest_user_query()
                .as_deref()
                .and_then(notification_excerpt);
            notification.response = match new_status {
                ConversationStatus::Success => {
                    conversation.exchanges_reversed().find_map(|exchange| {
                        let output = exchange.output_status.output()?;
                        let output = output.get();
                        let response = output
                            .text_from_agent_output()
                            .flat_map(|text| &text.sections)
                            .filter_map(|section| match section {
                                AIAgentTextSection::PlainText { text } => Some(text.text()),
                                AIAgentTextSection::Code { .. }
                                | AIAgentTextSection::Table { .. }
                                | AIAgentTextSection::Image { .. }
                                | AIAgentTextSection::MermaidDiagram { .. } => None,
                            })
                            .collect::<Vec<_>>()
                            .join("\n");
                        notification_excerpt(&response)
                    })
                }
                ConversationStatus::Error => conversation.latest_exchange().and_then(|exchange| {
                    exchange
                        .output_status
                        .to_string()
                        .strip_prefix("Error: ")
                        .and_then(notification_excerpt)
                }),
                ConversationStatus::Cancelled => {
                    Some("The task was cancelled before completion.".to_owned())
                }
                ConversationStatus::InProgress
                | ConversationStatus::Blocked { .. }
                | ConversationStatus::TransientError
                | ConversationStatus::WaitingForEvents => None,
            };
        }
        self.publish(notification);
    }

    fn notification(&self, event: &str, ctx: &AppContext) -> CLIAgentNotification {
        let cwd = self
            .active_session
            .as_ref(ctx)
            .current_working_directory()
            .cloned()
            .or_else(|| {
                env::current_dir()
                    .ok()
                    .map(|cwd| cwd.to_string_lossy().into_owned())
            });
        CLIAgentNotification {
            session_id: Some(self.terminal_surface_id.to_string()),
            project: cwd.as_deref().and_then(|cwd| {
                std::path::Path::new(cwd)
                    .file_name()
                    .filter(|name| !name.is_empty())
                    .map(|name| name.to_string_lossy().into_owned())
            }),
            cwd,
            ..CLIAgentNotification::new(WARP_TUI_AGENT_NAME, event)
        }
    }

    fn publish(&self, notification: CLIAgentNotification) {
        if self.emit_warp_osc_777 {
            let json = serde_json::to_string(&notification)
                .expect("CLI-agent notification is serializable");
            let osc = C1::to_utf8(C1::OSC);
            let bell = char::from(C0::BEL);
            let sequence =
                format!("{osc}777;notify;{CLI_AGENT_NOTIFICATION_SENTINEL};{json}{bell}");
            write_osc_sequence(&sequence);
        }

        if let Some(sequence) = format_osc_7501_for_notification(&notification) {
            write_osc_sequence(&sequence);
        }
    }
}

fn write_osc_sequence(sequence: &str) {
    let sequence = if env::var_os("TMUX").is_some() {
        tmux_passthrough(sequence)
    } else {
        sequence.to_owned()
    };

    // Lifecycle notifications are best-effort and must not disrupt the TUI
    // if its stdout is unavailable.
    let mut stdout = io::stdout().lock();
    let _ = stdout.write_all(sequence.as_bytes());
    let _ = stdout.flush();
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Osc7501State {
    Idle,
    Working,
    Done,
    Blocked,
    Error,
}

impl Osc7501State {
    fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Working => "working",
            Self::Done => "done",
            Self::Blocked => "blocked",
            Self::Error => "error",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Osc7501BlockedKind {
    Permission,
    Question,
}

impl Osc7501BlockedKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Permission => "permission",
            Self::Question => "question",
        }
    }
}

fn sanitize_osc_7501_msg(text: &str) -> Option<String> {
    let cleaned: String = text
        .chars()
        .map(|ch| {
            if matches!(ch, '\n' | '\r' | '\t') {
                ' '
            } else {
                ch
            }
        })
        .filter(|ch| !ch.is_control())
        .collect();
    notification_excerpt(&cleaned)
}

fn format_osc_7501_report(
    state: Osc7501State,
    kind: Option<Osc7501BlockedKind>,
    msg: Option<&str>,
) -> String {
    let osc = C1::to_utf8(C1::OSC);
    let st = C1::to_utf8(C1::ST);
    let mut pairs = format!("state={}", state.as_str());
    if state == Osc7501State::Blocked
        && let Some(kind) = kind
    {
        pairs.push_str(":kind=");
        pairs.push_str(kind.as_str());
    }
    pairs.push_str(":app=");
    pairs.push_str(WARP_TUI_AGENT_NAME);
    if let Some(msg) = msg.and_then(sanitize_osc_7501_msg) {
        pairs.push_str(":msg=");
        pairs.push_str(&BASE64_STANDARD.encode(msg.as_bytes()));
    }
    format!("{osc}7501;{pairs}{st}")
}

fn format_osc_7501_clear() -> String {
    let osc = C1::to_utf8(C1::OSC);
    let st = C1::to_utf8(C1::ST);
    format!("{osc}7501;state=clear{st}")
}

fn format_osc_7501_for_notification(notification: &CLIAgentNotification) -> Option<String> {
    match notification.event.as_str() {
        "session_start" => Some(format_osc_7501_report(Osc7501State::Idle, None, None)),
        "prompt_submit" => Some(format_osc_7501_report(
            Osc7501State::Working,
            None,
            notification
                .query
                .as_deref()
                .or(notification.summary.as_deref()),
        )),
        "tool_complete" | "permission_replied" => {
            Some(format_osc_7501_report(Osc7501State::Working, None, None))
        }
        "question_asked" => Some(format_osc_7501_report(
            Osc7501State::Blocked,
            Some(Osc7501BlockedKind::Question),
            notification.summary.as_deref(),
        )),
        "permission_request" => Some(format_osc_7501_report(
            Osc7501State::Blocked,
            Some(Osc7501BlockedKind::Permission),
            notification.summary.as_deref(),
        )),
        "stop" => Some(format_osc_7501_report(
            Osc7501State::Done,
            None,
            notification
                .response
                .as_deref()
                .or(notification.summary.as_deref()),
        )),
        "stop_failure" if notification.error_type.as_deref() == Some("cancelled") => {
            Some(format_osc_7501_report(Osc7501State::Idle, None, None))
        }
        "stop_failure" => Some(format_osc_7501_report(
            Osc7501State::Error,
            None,
            notification
                .response
                .as_deref()
                .or(notification.summary.as_deref()),
        )),
        _ => None,
    }
}

fn notification_excerpt(text: &str) -> Option<String> {
    let normalized = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.is_empty() {
        return None;
    }

    let mut excerpt = normalized
        .chars()
        .take(MAX_NOTIFICATION_DESCRIPTION_CHARS)
        .collect::<String>();
    if normalized.chars().count() > MAX_NOTIFICATION_DESCRIPTION_CHARS {
        excerpt.push('…');
    }
    Some(excerpt)
}

fn status_osc_event(
    selected_conversation_id: Option<AIConversationId>,
    conversation_id: AIConversationId,
    update: &ConversationStatusUpdate,
    new_status: &ConversationStatus,
) -> Option<StatusOscEvent> {
    if selected_conversation_id != Some(conversation_id)
        || matches!(update, ConversationStatusUpdate::Restored)
    {
        return None;
    }
    match new_status {
        ConversationStatus::Success => Some(StatusOscEvent {
            event: "stop",
            error_type: None,
        }),
        ConversationStatus::Error => Some(StatusOscEvent {
            event: "stop_failure",
            error_type: Some("error"),
        }),
        ConversationStatus::Cancelled => Some(StatusOscEvent {
            event: "stop_failure",
            error_type: Some("cancelled"),
        }),
        ConversationStatus::InProgress
            if matches!(
                update,
                ConversationStatusUpdate::Changed {
                    prev_status: ConversationStatus::Blocked { .. }
                }
            ) =>
        {
            Some(StatusOscEvent {
                event: "permission_replied",
                error_type: None,
            })
        }
        ConversationStatus::InProgress
        | ConversationStatus::Blocked { .. }
        | ConversationStatus::TransientError
        | ConversationStatus::WaitingForEvents => None,
    }
}

#[cfg(test)]
#[path = "cli_agent_osc_event_publisher_tests.rs"]
mod tests;
