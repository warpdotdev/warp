use ai::agent::action::{RunAgentsExecutionMode, RunAgentsRequest};
use ai::agent::action_result::{
    RunAgentsAgentOutcomeKind, RunAgentsLaunchedExecutionMode, RunAgentsResult,
};
use ai::agent::orchestration_config::{
    OrchestrationConfig, OrchestrationConfigStatus, OrchestrationExecutionMode,
};
use serde::Serialize;
use serde_json::{Value, json};
use strum_macros::{EnumDiscriminants, EnumIter};
use warp_core::send_telemetry_from_app_ctx;
use warp_core::telemetry::{EnablementState, TelemetryEvent, TelemetryEventDesc};
use warpui::AppContext;

use crate::ai::orchestration::OrchestrationConfigState;
use ai_types::AIConversationId;
use ai::agent::action::AIAgentActionType;
use ai::agent::action_result::AIAgentActionResultType;

#[derive(Debug, EnumDiscriminants)]
#[strum_discriminants(derive(EnumIter))]
pub enum BlocklistOrchestrationTelemetryEvent {
    TeamAgentCommunicationFailed(TeamAgentCommunicationFailedEvent),
    PlanConfigApprovalToggled(PlanConfigApprovalToggledEvent),
    RunAgentsCardDecision(RunAgentsCardDecisionEvent),
    RunAgentsCompleted(RunAgentsCompletedEvent),
    PillBarInteraction(PillBarInteractionEvent),
    OrchestrationEntered(OrchestrationEnteredEvent),
    AgentProposedConfig(AgentProposedConfigEvent),
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
#[allow(dead_code)]
pub enum TeamAgentCommunicationKind {
    Message,
    LifecycleEvent,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
#[allow(dead_code)]
pub enum TeamAgentCommunicationTransport {
    Local,
    ServerApi,
}
#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
#[allow(dead_code)]
pub enum TeamAgentOrchestrationVersion {
    V1,
    V2,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
#[allow(dead_code)]
pub enum TeamAgentCommunicationFailureReason {
    InvalidLifecycleEventType,
    MissingSourceConversation,
    MissingSourceIdentifier,
    UnknownAgent,
    NoTargets,
    RequestFailed,
}

#[derive(Debug, Serialize)]
pub struct TeamAgentCommunicationFailedEvent {
    pub communication_kind: TeamAgentCommunicationKind,
    pub transport: TeamAgentCommunicationTransport,
    pub orchestration_version: TeamAgentOrchestrationVersion,
    pub failure_reason: TeamAgentCommunicationFailureReason,
    pub source_conversation_id: AIConversationId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_run_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lifecycle_event_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
}

/// Coarse approval transition for the plan card's
/// `Use orchestration` toggle.
#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OrchestrationApprovalStatus {
    Approved,
    Disapproved,
}

/// Run-wide execution mode reported on telemetry payloads. A flat
/// enum so the payload stays metadata-only and never carries an
/// environment id or worker host.
#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OrchestrationExecutionModeKind {
    Local,
    Remote,
}

impl OrchestrationExecutionModeKind {
    pub fn from_run_agents(mode: &RunAgentsExecutionMode) -> Self {
        if mode.is_remote() {
            Self::Remote
        } else {
            Self::Local
        }
    }
}

/// Closed-set bucket for the run-wide harness selection. Anything
/// unrecognized collapses to `Unknown` to keep the analytics column
/// low-cardinality.
#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OrchestrationHarnessKind {
    Oz,
    ClaudeCode,
    Codex,
    OpenCode,
    Gemini,
    Unknown,
}

impl OrchestrationHarnessKind {
    pub fn from_str(harness_type: &str) -> Self {
        match harness_type {
            "oz" | "" => Self::Oz,
            "claude" | "claude-code" | "claude_code" => Self::ClaudeCode,
            "codex" => Self::Codex,
            "opencode" | "open-code" | "open_code" => Self::OpenCode,
            "gemini" => Self::Gemini,
            _ => Self::Unknown,
        }
    }
}

/// Stable names for run-wide config fields that can diverge between
/// the dispatched orchestration request and either the original tool
/// call or an active approved config. Match the server's equivalent
/// field-name constants so the two telemetry streams can be joined.
pub(crate) mod orchestration_modified_field {
    pub const MODEL_ID: &str = "model_id";
    pub const HARNESS: &str = "harness";
    pub const EXECUTION_MODE: &str = "execution_mode";
    pub const ENVIRONMENT_ID: &str = "environment_id";
    pub const WORKER_HOST: &str = "worker_host";
    pub const AUTH_SECRET: &str = "auth_secret";
}

#[derive(Debug, Serialize)]
pub struct PlanConfigApprovalToggledEvent {
    pub conversation_id: AIConversationId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan_id: Option<String>,
    /// State after the toggle. The pre-toggle state is the opposite
    /// since this event only fires on a binary flip.
    pub status: OrchestrationApprovalStatus,
    pub execution_mode: OrchestrationExecutionModeKind,
    pub harness: OrchestrationHarnessKind,
    pub has_model: bool,
    pub has_environment: bool,
    pub has_worker_host: bool,
    pub has_auth_secret: bool,
}

/// Decision a user took on the run_agents confirmation card.
#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RunAgentsCardDecision {
    Accept,
    AcceptWithoutOrchestration,
    Reject,
}

#[derive(Debug, Serialize)]
pub struct RunAgentsCardDecisionEvent {
    pub conversation_id: AIConversationId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan_id: Option<String>,
    pub decision: RunAgentsCardDecision,
    pub agent_count: usize,
    pub harness: OrchestrationHarnessKind,
    pub execution_mode: OrchestrationExecutionModeKind,
    /// Field names from [`orchestration_modified_field`] that diverged
    /// between the dispatched request and the LLM's original
    /// `RunAgentsRequest`. Empty when the user accepted without edits.
    pub modified_fields_from_tool_call: Vec<&'static str>,
    /// Same shape, but compared against the approved orchestration
    /// config snapshot. Empty when no approved config exists or the
    /// dispatched request matches it.
    pub modified_fields_from_active_config: Vec<&'static str>,
    pub had_active_config: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_config_status: Option<OrchestrationApprovalStatus>,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RunAgentsResultKind {
    Launched,
    Failure,
    Denied,
    Cancelled,
}

#[derive(Debug, Serialize)]
pub struct RunAgentsCompletedEvent {
    pub conversation_id: AIConversationId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan_id: Option<String>,
    pub requested_agent_count: usize,
    pub launched_agent_count: usize,
    pub failed_agent_count: usize,
    pub result: RunAgentsResultKind,
    pub harness: OrchestrationHarnessKind,
    pub execution_mode: OrchestrationExecutionModeKind,
}

/// Surface that first introduced orchestration into a conversation.
///
/// Plan-card surfacing is intentionally NOT a variant here — that signal
/// is covered by [`AgentProposedConfigEvent`] (fires once per plan card
/// instance when an agent-authored snapshot first becomes visible) plus
/// [`PlanConfigApprovalToggledEvent`] (the user's approval toggle).
#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OrchestrationEntrySource {
    /// `/orchestrate` slash-command mode on a user query.
    SlashCommandOrchestrate,
    /// `run_agents` confirmation card was shown (not auto-launched).
    RunAgentsCardShown,
}

#[derive(Debug, Serialize)]
pub struct OrchestrationEnteredEvent {
    pub conversation_id: AIConversationId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan_id: Option<String>,
    pub entry_source: OrchestrationEntrySource,
}

/// Fires when an agent-authored orchestration config snapshot first
/// becomes visible to the user on a plan card. One emission per
/// `OrchestrationConfigBlockView` instance.
#[derive(Debug, Serialize)]
pub struct AgentProposedConfigEvent {
    pub conversation_id: AIConversationId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan_id: Option<String>,
    pub harness: OrchestrationHarnessKind,
    pub execution_mode: OrchestrationExecutionModeKind,
    pub has_model: bool,
    pub has_environment: bool,
    pub has_worker_host: bool,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PillBarPillKind {
    Orchestrator,
    Child,
    /// A leading breadcrumb pill navigating back up the drill-down tree
    /// (to the tree root or the anchor's parent level).
    Breadcrumb,
}

/// Concrete user actions against an orchestration pill bar entry.
#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PillBarActionKind {
    /// User clicked the pill body. See `switch_outcome` for what
    /// happened next.
    Switch,
    OpenInNewPane,
    OpenInNewTab,
    /// User picked "Focus pane" from a pill's 3-dot menu. Distinct
    /// from a pill-body click that resolves to the same outcome
    /// (those are `Switch` with `switch_outcome = focused_existing_pane`).
    FocusOpenedConversation,
    Stop,
    Kill,
    TogglePinOn,
    TogglePinOff,
    ViewInOz,
    OpenMenu,
}

/// Outcome of a pill-body click. Closed enum so future navigation
/// outcomes can be added without splitting `Switch` into multiple
/// action variants again.
#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PillSwitchOutcome {
    /// Pill click navigated within the current pane.
    SwitchedInPlace,
    /// Target conversation was already owned by another visible
    /// terminal view; focus moved there instead of switching in place.
    FocusedExistingPane,
}

#[derive(Debug, Serialize)]
pub struct PillBarInteractionEvent {
    pub action: PillBarActionKind,
    pub pill_kind: PillBarPillKind,
    pub total_pills: usize,
    pub total_pinned: usize,
    /// The drill-down anchor whose level the bar was rendering when the
    /// interaction happened. At orchestration depth 1 this is always the
    /// tree root.
    pub source_conversation_id: AIConversationId,
    /// Root of the orchestration tree containing the anchor. Equal to
    /// `source_conversation_id` when the bar is anchored at the root.
    pub root_conversation_id: AIConversationId,
    /// The pill the action targets.
    pub target_conversation_id: AIConversationId,
    /// Present only when `action == Switch`. Distinguishes whether the
    /// pill-body click navigated within the current pane or moved
    /// focus to an existing pane already owning the conversation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub switch_outcome: Option<PillSwitchOutcome>,
}

pub fn run_agents_card_decision_event(
    conversation_id: AIConversationId,
    plan_id: Option<String>,
    decision: RunAgentsCardDecision,
    agent_count: usize,
    state: &OrchestrationConfigState,
    original: &RunAgentsRequest,
    active_config: Option<&(OrchestrationConfig, OrchestrationConfigStatus)>,
) -> RunAgentsCardDecisionEvent {
    let modified_fields_from_tool_call = diverged_orchestration_fields(state, original);
    let (had_active_config, active_config_status, modified_fields_from_active_config) =
        match active_config {
            Some((config, status)) => {
                let telemetry_status = if status.is_approved() {
                    Some(OrchestrationApprovalStatus::Approved)
                } else if status.is_disapproved() {
                    Some(OrchestrationApprovalStatus::Disapproved)
                } else {
                    None
                };
                let modified_fields = if status.is_approved() {
                    diverged_orchestration_fields_from_config(state, config)
                } else {
                    Vec::new()
                };
                (true, telemetry_status, modified_fields)
            }
            None => (false, None, Vec::new()),
        };
    RunAgentsCardDecisionEvent {
        conversation_id,
        plan_id,
        decision,
        agent_count,
        harness: OrchestrationHarnessKind::from_str(&state.harness_type),
        execution_mode: OrchestrationExecutionModeKind::from_run_agents(&state.execution_mode),
        modified_fields_from_tool_call,
        modified_fields_from_active_config,
        had_active_config,
        active_config_status,
    }
}

pub fn run_agents_completed_event(
    conversation_id: AIConversationId,
    request: &RunAgentsRequest,
    result: &RunAgentsResult,
) -> RunAgentsCompletedEvent {
    let (result_kind, harness, execution_mode, launched_agent_count, failed_agent_count) =
        match result {
            RunAgentsResult::Launched {
                harness_type,
                execution_mode,
                agents,
                ..
            } => {
                let launched_agent_count = agents
                    .iter()
                    .filter(|agent| {
                        matches!(&agent.kind, RunAgentsAgentOutcomeKind::Launched { .. })
                    })
                    .count();
                let failed_agent_count = agents.len().saturating_sub(launched_agent_count);
                let execution_mode = match execution_mode {
                    RunAgentsLaunchedExecutionMode::Local => OrchestrationExecutionModeKind::Local,
                    RunAgentsLaunchedExecutionMode::Remote { .. } => {
                        OrchestrationExecutionModeKind::Remote
                    }
                };
                (
                    RunAgentsResultKind::Launched,
                    OrchestrationHarnessKind::from_str(harness_type),
                    execution_mode,
                    launched_agent_count,
                    failed_agent_count,
                )
            }
            RunAgentsResult::Failure { .. } => (
                RunAgentsResultKind::Failure,
                OrchestrationHarnessKind::from_str(&request.harness_type),
                OrchestrationExecutionModeKind::from_run_agents(&request.execution_mode),
                0,
                request.agent_run_configs.len(),
            ),
            RunAgentsResult::Denied { .. } => (
                RunAgentsResultKind::Denied,
                OrchestrationHarnessKind::from_str(&request.harness_type),
                OrchestrationExecutionModeKind::from_run_agents(&request.execution_mode),
                0,
                0,
            ),
            RunAgentsResult::Cancelled => (
                RunAgentsResultKind::Cancelled,
                OrchestrationHarnessKind::from_str(&request.harness_type),
                OrchestrationExecutionModeKind::from_run_agents(&request.execution_mode),
                0,
                0,
            ),
        };
    RunAgentsCompletedEvent {
        conversation_id,
        plan_id: (!request.plan_id.is_empty()).then(|| request.plan_id.clone()),
        requested_agent_count: request.agent_run_configs.len(),
        launched_agent_count,
        failed_agent_count,
        result: result_kind,
        harness,
        execution_mode,
    }
}

pub(crate) fn send_run_agents_completed_telemetry(
    conversation_id: AIConversationId,
    action: &AIAgentActionType,
    result: &AIAgentActionResultType,
    ctx: &mut AppContext,
) {
    let (AIAgentActionType::RunAgents(request), AIAgentActionResultType::RunAgents(result)) =
        (action, result)
    else {
        return;
    };
    send_telemetry_from_app_ctx!(
        BlocklistOrchestrationTelemetryEvent::RunAgentsCompleted(run_agents_completed_event(
            conversation_id,
            request,
            result,
        )),
        ctx
    );
}

fn diverged_orchestration_fields(
    state: &OrchestrationConfigState,
    original: &RunAgentsRequest,
) -> Vec<&'static str> {
    let mut fields = Vec::new();
    if state.model_id != original.model_id {
        fields.push(orchestration_modified_field::MODEL_ID);
    }
    if state.harness_type != original.harness_type {
        fields.push(orchestration_modified_field::HARNESS);
    }
    let state_remote = state.execution_mode.is_remote();
    let original_remote = original.execution_mode.is_remote();
    if state_remote != original_remote {
        fields.push(orchestration_modified_field::EXECUTION_MODE);
    } else if let (
        RunAgentsExecutionMode::Remote {
            environment_id: state_environment,
            worker_host: state_host,
            ..
        },
        RunAgentsExecutionMode::Remote {
            environment_id: original_environment,
            worker_host: original_host,
            ..
        },
    ) = (&state.execution_mode, &original.execution_mode)
    {
        if state_environment != original_environment {
            fields.push(orchestration_modified_field::ENVIRONMENT_ID);
        }
        if state_host != original_host {
            fields.push(orchestration_modified_field::WORKER_HOST);
        }
    }
    if state.auth_secret_name() != original.harness_auth_secret_name.as_deref() {
        fields.push(orchestration_modified_field::AUTH_SECRET);
    }
    fields
}

fn diverged_orchestration_fields_from_config(
    state: &OrchestrationConfigState,
    config: &OrchestrationConfig,
) -> Vec<&'static str> {
    let mut fields = Vec::new();
    if state.model_id != config.model_id {
        fields.push(orchestration_modified_field::MODEL_ID);
    }
    if state.harness_type != config.harness_type {
        fields.push(orchestration_modified_field::HARNESS);
    }
    let state_remote = state.execution_mode.is_remote();
    let config_remote = matches!(
        config.execution_mode,
        OrchestrationExecutionMode::Remote { .. }
    );
    if state_remote != config_remote {
        fields.push(orchestration_modified_field::EXECUTION_MODE);
    } else if let (
        RunAgentsExecutionMode::Remote {
            environment_id: state_environment,
            worker_host: state_host,
            ..
        },
        OrchestrationExecutionMode::Remote {
            environment_id: config_environment,
            worker_host: config_host,
            ..
        },
    ) = (&state.execution_mode, &config.execution_mode)
    {
        if state_environment != config_environment {
            fields.push(orchestration_modified_field::ENVIRONMENT_ID);
        }
        if state_host != config_host {
            fields.push(orchestration_modified_field::WORKER_HOST);
        }
    }
    fields
}

impl TelemetryEvent for BlocklistOrchestrationTelemetryEvent {
    fn name(&self) -> &'static str {
        BlocklistOrchestrationTelemetryEventDiscriminants::from(self).name()
    }

    fn payload(&self) -> Option<Value> {
        match self {
            Self::TeamAgentCommunicationFailed(event) => Some(json!(event)),
            Self::PlanConfigApprovalToggled(event) => Some(json!(event)),
            Self::RunAgentsCardDecision(event) => Some(json!(event)),
            Self::RunAgentsCompleted(event) => Some(json!(event)),
            Self::PillBarInteraction(event) => Some(json!(event)),
            Self::OrchestrationEntered(event) => Some(json!(event)),
            Self::AgentProposedConfig(event) => Some(json!(event)),
        }
    }

    fn description(&self) -> &'static str {
        BlocklistOrchestrationTelemetryEventDiscriminants::from(self).description()
    }

    fn enablement_state(&self) -> EnablementState {
        BlocklistOrchestrationTelemetryEventDiscriminants::from(self).enablement_state()
    }

    fn contains_ugc(&self) -> bool {
        false
    }

    fn event_descs() -> impl Iterator<Item = Box<dyn TelemetryEventDesc>> {
        warp_core::telemetry::enum_events::<Self>()
    }
}

impl TelemetryEventDesc for BlocklistOrchestrationTelemetryEventDiscriminants {
    fn name(&self) -> &'static str {
        match self {
            Self::TeamAgentCommunicationFailed => {
                "AgentMode.Orchestration.TeamAgentCommunicationFailed"
            }
            Self::PlanConfigApprovalToggled => "AgentMode.Orchestration.PlanConfigApprovalToggled",
            Self::RunAgentsCardDecision => "AgentMode.Orchestration.RunAgentsCardDecision",
            Self::RunAgentsCompleted => "AgentMode.Orchestration.RunAgentsCompleted",
            Self::PillBarInteraction => "AgentMode.Orchestration.PillBarInteraction",
            Self::OrchestrationEntered => "AgentMode.Orchestration.Entered",
            Self::AgentProposedConfig => "AgentMode.Orchestration.AgentProposedConfig",
        }
    }

    fn description(&self) -> &'static str {
        match self {
            Self::TeamAgentCommunicationFailed => {
                "Failed to send an orchestration message or lifecycle event for a TeamAgent"
            }
            Self::PlanConfigApprovalToggled => {
                "User toggled the Use orchestration switch on a plan card"
            }
            Self::RunAgentsCardDecision => {
                "User accepted, accepted-without-orchestration, or rejected a run_agents confirmation card. Reports which config fields diverged from the original tool call and/or the active approved config."
            }
            Self::RunAgentsCompleted => {
                "A run_agents request completed with actual launched and failed child counts"
            }
            Self::PillBarInteraction => {
                "User interacted with the orchestration pill bar (switch, pin, open in pane/tab, stop, kill, etc.)"
            }
            Self::OrchestrationEntered => {
                "Orchestration was activated in a conversation via /orchestrate or a run_agents confirmation card surfacing. Plan-card entries are tracked separately via AgentProposedConfig + PlanConfigApprovalToggled."
            }
            Self::AgentProposedConfig => {
                "An agent-authored orchestration config snapshot first became visible to the user on a plan card"
            }
        }
    }

    fn enablement_state(&self) -> EnablementState {
        EnablementState::Always
    }
}

warp_core::register_telemetry_event!(BlocklistOrchestrationTelemetryEvent);

#[cfg(test)]
#[path = "telemetry_tests.rs"]
mod tests;
