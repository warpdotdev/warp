use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use ai_types::AmbientAgentTaskId;
use anyhow::Result;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use cloud_object_models::JSONMCPServer;
use http_client::StatusCode;
use instant::Instant;
use serde::Deserialize;
use session_sharing_protocol::common::{AgentAttachment, ParticipantId};
use uuid::Uuid;
use warp_agent_sdk_env::snapshot_api::UploadTarget;
use warp_ai_agent::BaseUserQuery;
use warp_ai_agent::api::ServerConversationToken;
use warp_harness_usage::api::HarnessUsageRequest;

/// The stage of bringing up a third-party harness over ACP at which setup failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HarnessSetupStage {
    Manifest,
    Validate,
    BridgeSpawn,
    BridgeAccept,
    Initialize,
    SessionOpen,
    ModelConfig,
    ExternalConversation,
    BeginTurn,
}

impl HarnessSetupStage {
    /// The stage's snake_case label, as recorded on failure metrics.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Manifest => "manifest",
            Self::Validate => "validate",
            Self::BridgeSpawn => "bridge_spawn",
            Self::BridgeAccept => "bridge_accept",
            Self::Initialize => "initialize",
            Self::SessionOpen => "session_open",
            Self::ModelConfig => "model_config",
            Self::ExternalConversation => "external_conversation",
            Self::BeginTurn => "begin_turn",
        }
    }
}

/// Narrow error enum for lower-layer harness operations, mapped into `AgentDriverError` in `app`.
#[derive(Debug, thiserror::Error)]
pub enum HarnessError {
    #[error("Invalid runtime state - please file a bug report.")]
    InvalidRuntimeState,
    #[error("Failed to build agent configuration")]
    ConfigBuildFailed(#[source] anyhow::Error),
    #[error("Harness '{harness}' setup failed: {reason}")]
    HarnessSetupFailed {
        harness: String,
        stage: Option<HarnessSetupStage>,
        reason: String,
    },
    #[error("Harness '{harness}' config setup failed")]
    HarnessConfigSetupFailed {
        harness: String,
        #[source]
        error: anyhow::Error,
    },
    #[error("Failed to load conversation: {0}")]
    ConversationLoadFailed(String),
    #[error(
        "Conversation {conversation_id} has no stored transcript for the {harness} harness. \
         The prior run may have crashed before saving any state."
    )]
    ConversationResumeStateMissing {
        harness: String,
        conversation_id: String,
    },
    #[error(
        "{} did not make progress for {} minutes. Check that the sandbox can reach your model provider, then retry.",
        .harness.display_name(),
        .timeout.as_secs() / 60
    )]
    AcpTurnTimedOut {
        harness: warp_cli::agent::Harness,
        timeout: Duration,
    },
    #[error(
        "Harness '{harness}' did not exit within the graceful shutdown window and was \
         forcibly terminated."
    )]
    HarnessExitTimedOut { harness: String },
}

/// The MCP servers resolved for a third-party harness run, keyed by server name.
#[derive(Debug, Default)]
pub struct ResolvedMCPServers {
    /// The config each harness writes into its native format.
    pub configs: HashMap<String, JSONMCPServer>,
    /// The `warp_id` of each server resolved from a managed MCP server or a well-known
    /// integration, with the semantics of `MCPServerConfig.warp_id`.
    pub warp_ids: HashMap<String, String>,
    /// The installation id of each server, which the native conversation records as
    /// `CallMCPTool.server_id`.
    pub installation_ids: HashMap<String, Uuid>,
    /// Settings that only matter to some harnesses, keyed by server name.
    pub harness_settings: HashMap<String, HarnessMcpSettings>,
}

impl ResolvedMCPServers {
    pub fn is_run_scoped(&self, name: &str) -> bool {
        self.harness_settings
            .get(name)
            .is_some_and(|settings| settings.run_scoped)
    }
}

/// MCP server settings that only matter to some harnesses.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HarnessMcpSettings {
    /// Variables to forward from the harness's environment, for harnesses that don't give MCP
    /// servers their whole environment.
    pub forwarded_env_vars: Vec<String>,
    /// How long the harness waits for one of the server's tool calls to finish.
    pub tool_timeout: Option<Duration>,
    /// Whether the server must not outlive the run, so harnesses whose MCP config persists across
    /// runs pass it per invocation instead.
    pub run_scoped: bool,
    /// Whether the server keeps state between tool calls, so harnesses that connect to MCP
    /// servers on demand hold one connection to it for the whole run instead.
    pub stateful: bool,
}

/// Distinguishes ordinary post-turn saves from the final shutdown save so capture code can tune
/// retry behavior without branching on driver lifecycle details.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SavePoint {
    Periodic,
    PostTurn,
    Final,
}

/// A task file attachment downloaded to local disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadedAttachment {
    /// The UUID of the attachment.
    pub file_id: String,
    /// The sanitized display name.
    pub file_name: String,
    /// The full resolved path on disk where the file was downloaded.
    pub file_path: String,
}

#[derive(Clone, Copy)]
pub struct SetupTimestamp {
    pub wall: DateTime<Utc>,
    pub monotonic: Instant,
}

impl SetupTimestamp {
    pub fn now() -> Self {
        Self {
            wall: Utc::now(),
            monotonic: Instant::now(),
        }
    }

    pub fn elapsed_ms(self, finish: Self) -> i64 {
        i64::try_from(
            finish
                .monotonic
                .saturating_duration_since(self.monotonic)
                .as_millis(),
        )
        .unwrap_or(i64::MAX)
    }
}

/// Names ACP actions whose latency and outcome are reported as client events.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AcpActionEvent {
    /// A follow-up steered into the running turn.
    Steer,
    /// A `session/cancel` of the running turn.
    Cancel,
    /// A prompt turn, from its prompt to its response.
    Turn,
    /// Held follow-ups that could not be sent; counted through the error flag.
    FollowupsDropped,
}

impl AcpActionEvent {
    pub fn as_event_name(self) -> &'static str {
        match self {
            Self::Steer => "acp_steer",
            Self::Cancel => "acp_cancel",
            Self::Turn => "acp_turn",
            Self::FollowupsDropped => "acp_followups_dropped",
        }
    }
}

/// A globally unique identifier for a single queued prompt row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct QueuedQueryId(pub Uuid);

impl QueuedQueryId {
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for QueuedQueryId {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ResponseStreamId(pub String);

impl ResponseStreamId {
    pub fn new(id: String) -> Self {
        Self(id)
    }

    pub fn for_shared_session(
        init_event: &warp_multi_agent_api::response_event::StreamInit,
    ) -> Self {
        Self(format!("{}-{}", init_event.request_id, Uuid::new_v4()))
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn new_for_test() -> Self {
        Self(Uuid::new_v4().to_string())
    }
}

/// Identifiers for one harness-driven turn.
#[derive(Clone, Debug)]
pub struct ExternalHarnessTurn {
    pub stream_id: ResponseStreamId,
    pub request_id: String,
}

/// A prompt relayed to the external harness driving a native conversation.
#[derive(Clone, Debug)]
pub struct ExternalHarnessPrompt {
    pub text: String,
    /// Context the prompt's author attached, kept in its shared-session wire shape so the
    /// harness can decide how to present each kind to its agent.
    pub attachments: Vec<AgentAttachment>,
    /// The shared-session participant who injected the prompt, so the turn it opens is
    /// attributed to them for viewers.
    pub participant_id: ParticipantId,
    /// The `Request.Input.UserQuery` warp-server injected with the prompt, when it sent one.
    /// Its attribution is copied onto the user query echoed into the conversation.
    pub base: Option<BaseUserQuery>,
    /// Signalled only after ACP accepts the prompt, not when the conversation queues it.
    pub accepted: Option<async_channel::Sender<()>>,
}

impl ExternalHarnessPrompt {
    pub fn new(
        text: String,
        attachments: Vec<AgentAttachment>,
        participant_id: ParticipantId,
        base: Option<BaseUserQuery>,
        commit_attribution: bool,
    ) -> Self {
        let mut query = base
            .unwrap_or_else(|| BaseUserQuery::unattributed("shared_session_author_unavailable"))
            .to_proto();
        // The base retains raw text when a displayed queue row is relayed again.
        if query.query.is_empty() {
            query.query = text;
        }
        let base = BaseUserQuery::from_proto(query);
        Self {
            text: base.format_third_party_prompt("", commit_attribution),
            attachments,
            participant_id,
            base: Some(base),
            accepted: None,
        }
    }
}

/// A request to interrupt the turn an external harness is running, relayed to that harness.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExternalHarnessCancel;

/// Execution ownership supplied only by authenticated, reporting-enabled startup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HarnessUsageCapability {
    pub execution_id: i64,
}

/// Server disposition for one cumulative usage capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HarnessUsagePublicationStatus {
    /// The server retained this capture as the newest cumulative value.
    Accepted,
    /// The server had already retained a newer capture.
    IgnoredOlderCapture,
    /// The server had already retained this exact capture.
    Idempotent,
}

/// Determines whether publication may retry or should stop for this execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HarnessUsageErrorKind {
    /// A transient failure eligible for bounded retry.
    Retryable,
    /// The server does not support or has disabled publication.
    Disabled,
    /// The server rejected the task authentication.
    Unauthorized,
    /// The capture conflicts with the server's execution state.
    Conflict,
    /// The request failed local validation or server validation.
    InvalidReport,
    /// A successful response did not acknowledge a valid capture identity.
    InvalidResponse,
}

/// Safe publication diagnostics that never retain response bodies or credential errors.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("Harness usage publication failed: {kind:?} (HTTP {status:?})")]
pub struct HarnessUsageError {
    pub kind: HarnessUsageErrorKind,
    pub status: Option<StatusCode>,
    pub retry_after: Option<Duration>,
}

impl HarnessUsageError {
    pub fn new(kind: HarnessUsageErrorKind) -> Self {
        Self {
            kind,
            status: None,
            retry_after: None,
        }
    }
}

/// Minimal snapshot of a tracked shell process needed for safe process-group force-kill.
#[derive(Debug, Clone, Copy)]
pub struct ShellProcessSnapshot {
    pub pid: u32,
    #[cfg(unix)]
    pub pty_leader_fd: Option<std::os::fd::RawFd>,
}

#[cfg_attr(any(test, feature = "test-util"), mockall::automock)]
#[async_trait]
pub trait TranscriptFetchClient: Send + Sync {
    async fn fetch_transcript(&self) -> Result<bytes::Bytes>;
}

#[async_trait]
pub trait TranscriptUploadClient: Send + Sync {
    async fn get_transcript_upload_target(
        &self,
        conversation_id: &ServerConversationToken,
    ) -> Result<UploadTarget>;
    fn external_http_client(&self) -> &http_client::Client;
}

#[async_trait]
pub trait UsagePublisher: Send + Sync {
    async fn publish_harness_usage_for_task(
        &self,
        task_id: &AmbientAgentTaskId,
        request: &HarnessUsageRequest,
    ) -> Result<HarnessUsagePublicationStatus, HarnessUsageError>;
}

#[async_trait]
pub trait AttachmentDownloader: Send + Sync {
    async fn resolve_and_download(
        &self,
        attachments: Vec<AgentAttachment>,
    ) -> (Vec<String>, Vec<DownloadedAttachment>);
}

pub trait LaunchWarmupSpawner: Send + Sync {
    fn spawn_warmup(&self, fut: Pin<Box<dyn Future<Output = ()> + Send>>);
}
