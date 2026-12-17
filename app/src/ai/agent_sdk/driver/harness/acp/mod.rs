//! Driving third-party harnesses over the Agent Client Protocol.
//!
//! The harness runs as a command in the driver's terminal session, after environment setup, so
//! it inherits the shell state those commands established and shows up as a block in the shared
//! session; its stdio is bridged to the in-process ACP client over a socket (see [`bridge`]). The
//! agent's `session/update` stream is translated into MAA client actions and applied to the
//! driver's native conversation, so viewers and the task status model see an ordinary Warp agent
//! turn.
//!
//! The agent is launched in the driver's own terminal session and bridged over a local socket,
//! so this transport is local-only: the `fs/*` methods act on the driver's file system, which
//! is the agent's. If the bridge ever spans a remote session they must go through the same
//! session-aware file I/O as the native `ReadFiles` / `RequestFileEdits` executors.
//!
//! Local testing: `oz agent run --harness codex --harness-transport acp --share team:view
//! --idle-on-complete 15m --prompt "..."`. For a scripted agent, put a `codex-acp` shim on
//! `PATH` that runs `node app/src/ai/agent_sdk/driver/harness/acp/testdata/fake_agent.mjs`.
use super::super::gateway::{GatewayLaunchConfig, ResolvedGateway};
mod attachments;
mod bridge;
mod claude_resume;
pub(crate) use self::claude_resume::{ClaudeResumeFailure, CloudClaudeLaunch};
mod cli_transcript;
mod connection;
mod inbox;
mod launch;
mod manifest;
mod mapping;
mod mcp_projection;
mod model_config;
mod policy;
mod protocol;
mod resume;
mod turn_driver;
mod turn_failure;

use std::collections::{HashMap, VecDeque};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use ai_types::{AIConversationId, AmbientAgentTaskId};
use anyhow::{Context as _, Result, anyhow};
use async_trait::async_trait;
pub(crate) use bridge::run_bridge;
use cloud_object_models::{HarnessModelConfig, JSONTransportType};
use futures::stream::FuturesUnordered;
use futures::{FutureExt, future, pin_mut, select};
use parking_lot::Mutex;
use prost::Message as _;
use serde_json::Value;
use session_sharing_protocol::common::ParticipantId;
use uuid::Uuid;
use warp_cli::agent::{Harness, HarnessTransport};
use warp_core::channel::ChannelState;
use warp_core::safe_warn;
use warp_errors::report_error;
use warp_harness_usage::api::HarnessSessionOrigin;
use warp_managed_secrets::ManagedSecretValue;
use warp_multi_agent_api::response_event::StreamFinished;
use warp_multi_agent_api::{ClientAction, ResponseEvent, response_event};
use warp_terminal::shell::ShellType;
use warp_util::path::{EscapeChar, ShellFamily, resolve_executable};
use warpui::r#async::Timer;
use warpui::r#async::executor::Background;
use warpui::{ModelContext, ModelHandle, ModelSpawner, SingletonEntity};

use self::attachments::AttachmentResolver;
use self::bridge::{BridgeListener, bridge_command};
use self::cli_transcript::CliTranscriptKind;
use self::connection::{AcpConnection, RpcError};
use self::launch::AcpLaunchSpec;
use self::manifest::HarnessManifest;
use self::mapping::AcpTurnMapper;
use self::mcp_projection::KnownMcpServers;
use self::model_config::{
    ConfigMethod, ModelConfigMethods, configure_model_and_thinking_through_acp,
};
use self::policy::{PolicyDecision, PolicyRequest};
use self::protocol::{
    CancelParams, ClientCapabilities, ClientInfo, FsCapabilities, InitializeParams,
    InitializeResponse, McpServer, PROTOCOL_VERSION, PermissionOptionKind, PermissionOutcome,
    ReadTextFileParams, ReadTextFileResponse, RequestPermissionParams, RequestPermissionResponse,
    SessionCapabilities, SessionRequestMeta, WriteTextFileParams,
};
use self::resume::{
    PendingRehydration, PhaseClock, ReopenMethod, ResumeMiss, SessionOrigin, open_session,
    plan_session, rehydrate_cli_session, rehydrate_prepared_claude_session, restorable_transcript,
};
use self::turn_driver::{
    ACP_PROGRESS_TIMEOUT, EXIT_CANCEL_DEADLINE, STEER_CANCEL_DEADLINE, STEER_SETTLE_DEADLINE,
    TurnCancellation, TurnDriver, TurnHost, TurnState, cancel_deadline,
};
use super::super::terminal::{CommandHandle, TerminalDriver};
use super::super::{AgentDriver, AgentDriverError, HarnessSetupStage, sandbox_deadline};
use super::claude_code::{
    default_claude_sessions_to_manual_permission_mode, prepare_claude_environment_config,
};
use super::claude_transcript::ClaudeLaunchProvenance;
use super::codex::{prepare_codex_environment_config, publish_skills_for_codex};
use super::exit_escalation::GracefulExitStrategy;
use super::gemini::{prepare_gemini_environment_config, publish_skills_for_gemini};
use super::harness_persistence::{
    HarnessPersistence, PersistenceOutcome, save_transcript_and_conversation_data,
};
use super::pi::{self, prepare_pi_environment_config, publish_skills_for_pi};
use super::skill_dirs_publish::HarnessSupportSkills;
use super::transcript_persistence::{
    UploadedTranscriptUsage, capture_transcript_with_retry, upload_captured_transcript,
};
use super::{
    AcpAdapter, HarnessCleanupDisposition, HarnessRunner, JSONMCPServer, ResolvedMCPServers,
    ResumePayload, SavePoint, ThirdPartyHarness, TransportFallbackReason, install_docs_url,
    validate_cli_installed,
};
use crate::ai::agent::api::ServerConversationToken;
use crate::ai::agent::conversation::AIConversation;
use crate::ai::agent::{BaseUserQuery, CancellationReason};
use crate::ai::agent_sdk::setup_observability::{SetupClientEventReporter, SetupStep};
use crate::ai::attachment_utils::{DownloadedAttachment, attachments_download_dir};
use crate::ai::blocklist::local_agent_task_sync_model::LocalAgentTaskSyncModel;
use crate::ai::blocklist::{
    BlocklistAIController, BlocklistAIHistoryModel, ExternalHarnessCancel, ExternalHarnessPrompt,
    ExternalHarnessTurn, QueuedQueryId, ResponseStreamId,
};
use crate::server::server_api::ServerApi;
use crate::server::server_api::harness_support::HarnessSupportClient;
use crate::terminal::CLIAgent;

/// Format slug sent to the server when creating the conversation: its history is stored as
/// native MAA `ConversationData`, which the driver uploads itself.
const MAA_FORMAT: &str = "maa";

/// Bound on each phase of the handshake: the agent connecting back through the bridge and
/// answering `initialize`, then opening its session (reopening one, or starting a new one after
/// a refused reopening), each counted from the phase's start.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(60);

/// [`ThirdPartyHarness::launch_file_roots`] for the sidecar mounted for `harness`, for callers
/// that run before the harness itself is built. Empty when no sidecar manifest is present.
pub(crate) fn sidecar_launch_file_roots(harness: Harness) -> Vec<PathBuf> {
    manifest::resolve(harness)
        .map(|manifest| manifest.launch_file_roots())
        .unwrap_or_default()
}

pub(in crate::ai::agent_sdk::driver) async fn prepare_cloud_claude_launch(
    foreground: &ModelSpawner<AgentDriver>,
    workspace_root: &Path,
    default_cwd: &Path,
    checkouts: &[super::super::environment::PreparedCheckout],
    client: Arc<dyn HarnessSupportClient>,
) -> Result<CloudClaudeLaunch, AgentDriverError> {
    let restored = foreground.spawn(RestoredConversation::resolve).await?;
    CloudClaudeLaunch::prepare(workspace_root, default_cwd, checkouts, restored, client).await
}

/// A third-party harness driven over ACP with manifest-defined launch and setup metadata.
pub(super) struct AcpHarness {
    harness: Harness,
    manifest: HarnessManifest,
    initial_attachments: Vec<DownloadedAttachment>,
}

impl AcpHarness {
    fn model_config_methods(harness: Harness) -> ModelConfigMethods {
        match harness {
            // Resume can retain the old model, but Codex loads effort from its startup config.
            Harness::Codex => ModelConfigMethods {
                model: ConfigMethod::Acp,
                reasoning: ConfigMethod::NativeConfig,
            },
            Harness::Claude => ModelConfigMethods {
                model: ConfigMethod::NativeConfig,
                reasoning: ConfigMethod::Acp,
            },
            Harness::Pi | Harness::Gemini => ModelConfigMethods {
                model: ConfigMethod::Acp,
                reasoning: ConfigMethod::Acp,
            },
            Harness::Oz | Harness::OpenCode | Harness::Unknown => ModelConfigMethods {
                model: ConfigMethod::Unsupported,
                reasoning: ConfigMethod::Unsupported,
            },
        }
    }

    pub(super) fn new(harness: Harness) -> Result<Self, AgentDriverError> {
        Ok(Self {
            harness,
            manifest: manifest::resolve(harness)?,
            initial_attachments: Vec::new(),
        })
    }

    /// The text of the opening turn: every server-composed block that reaches the agent no
    /// other way, folded into the user turn ahead of the prompt itself. The system prompt is
    /// one of them when `system_prompt_in_turn`, unless the harness bootstrap placed it in the
    /// harness's own config.
    fn initial_prompt_text(
        &self,
        prompt: &str,
        system_prompt: Option<&str>,
        resumption_prompt: Option<&str>,
        context: Option<&str>,
        system_prompt_in_turn: bool,
    ) -> String {
        let system_prompt_in_turn = match self.harness {
            Harness::Claude | Harness::Oz | Harness::OpenCode | Harness::Unknown => {
                system_prompt.filter(|_| system_prompt_in_turn)
            }
            Harness::Codex | Harness::Gemini | Harness::Pi => None,
        };
        [
            resumption_prompt,
            context,
            system_prompt_in_turn,
            Some(prompt),
        ]
        .into_iter()
        .flatten()
        .filter(|part| !part.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
    }

    /// The system prompt for the request that opens the session to carry. Only Claude's goes
    /// there: the harness bootstrap places the other harnesses' in their own config.
    fn session_system_prompt(&self, system_prompt: Option<&str>) -> Option<String> {
        match self.harness {
            Harness::Claude => system_prompt
                .filter(|system_prompt| !system_prompt.trim().is_empty())
                .map(str::to_owned),
            Harness::Codex
            | Harness::Gemini
            | Harness::Pi
            | Harness::Oz
            | Harness::OpenCode
            | Harness::Unknown => None,
        }
    }

    /// Writes the harness's own config files (trust, auth, system prompt) the way the terminal
    /// transport does, so the ACP adapter finds the same environment its CLI would.
    #[allow(clippy::too_many_arguments)]
    fn prepare_harness_environment(
        &self,
        system_prompt: Option<&str>,
        workspace_root: &Path,
        harness_working_dir: &Path,
        resolved_env_vars: &HashMap<OsString, OsString>,
        skill_dirs: &[PathBuf],
        factory_repository_contract: bool,
        resolved_secrets: &HashMap<String, ManagedSecretValue>,
        resolved_mcp_servers: &ResolvedMCPServers,
        third_party_harness_model_config: Option<&HarnessModelConfig>,
        gateway: Option<&ResolvedGateway>,
    ) -> Result<()> {
        match self.harness {
            Harness::Claude => {
                prepare_claude_environment_config(
                    workspace_root,
                    harness_working_dir,
                    resolved_env_vars,
                    skill_dirs,
                    factory_repository_contract,
                    HarnessSupportSkills::Bundled,
                    gateway,
                )?;
                default_claude_sessions_to_manual_permission_mode()
            }
            // MCP servers are handed to the agent in `session/new`. The model must be pinned
            // before resume because Codex checks the rollout model before ACP config options apply.
            Harness::Codex => {
                prepare_codex_environment_config(
                    harness_working_dir,
                    system_prompt,
                    resolved_env_vars,
                    resolved_secrets,
                    &ResolvedMCPServers::default(),
                    third_party_harness_model_config,
                    gateway,
                    HarnessTransport::Acp,
                )?;
                publish_skills_for_codex(
                    workspace_root,
                    harness_working_dir,
                    skill_dirs,
                    factory_repository_contract,
                    HarnessSupportSkills::Bundled,
                )
            }
            Harness::Gemini => {
                prepare_gemini_environment_config(
                    harness_working_dir,
                    system_prompt,
                    &HashMap::new(),
                )?;
                publish_skills_for_gemini(
                    workspace_root,
                    harness_working_dir,
                    skill_dirs,
                    factory_repository_contract,
                    HarnessSupportSkills::Bundled,
                )
            }
            Harness::Pi => {
                let agent_dir = prepare_pi_environment_config(
                    harness_working_dir,
                    system_prompt,
                    resolved_env_vars,
                    resolved_mcp_servers,
                    resolved_secrets,
                    third_party_harness_model_config,
                    gateway,
                )?;
                publish_skills_for_pi(
                    workspace_root,
                    &agent_dir,
                    skill_dirs,
                    factory_repository_contract,
                )
            }
            Harness::Oz | Harness::OpenCode | Harness::Unknown => Ok(()),
        }
    }
}

#[cfg_attr(not(target_family = "wasm"), async_trait)]
#[cfg_attr(target_family = "wasm", async_trait(?Send))]
impl ThirdPartyHarness for AcpHarness {
    fn harness(&self) -> Harness {
        self.harness
    }

    fn cli_agent(&self) -> CLIAgent {
        match self.harness {
            Harness::Claude => CLIAgent::Claude,
            Harness::Codex => CLIAgent::Codex,
            Harness::Gemini => CLIAgent::Gemini,
            Harness::Pi | Harness::Oz | Harness::OpenCode | Harness::Unknown => CLIAgent::Unknown,
        }
    }

    fn install_docs_url(&self) -> Option<&'static str> {
        install_docs_url(self.harness)
    }

    fn validate(&self) -> Result<(), AgentDriverError> {
        // A sidecar's program was verified when its manifest was read.
        let Some(adapter) = &self.manifest.default else {
            return Ok(());
        };
        let docs_url = self.install_docs_url();
        // Checked against this process's `PATH`, like the terminal transports do. The bridge
        // picks the name again on the session shell's `PATH`, which is the one that counts.
        if !adapter
            .programs()
            .any(|program| resolve_executable(program).is_some())
        {
            return Err(AgentDriverError::HarnessSetupFailed {
                harness: self.harness.to_string(),
                stage: Some(HarnessSetupStage::Validate),
                reason: adapter.missing_reason(docs_url),
            });
        }
        // The adapter only drives the CLI; without it the run would fail at the auth
        // preflight and read as a login problem.
        if let Some(cli) = adapter.wraps_cli {
            validate_cli_installed(cli, docs_url, Some(HarnessSetupStage::Validate))?;
        }
        Ok(())
    }

    fn acp_adapter(&self) -> Option<AcpAdapter> {
        // A sidecar's program was verified when its manifest was read. Without one, any of the
        // default adapter's names will do, the same lookup `validate` makes.
        let Some(adapter) = &self.manifest.default else {
            return Some(AcpAdapter::Available);
        };
        if adapter
            .programs()
            .any(|program| resolve_executable(program).is_some())
        {
            return Some(AcpAdapter::Available);
        }
        Some(AcpAdapter::Missing(
            if self.manifest.sidecar_without_manifest {
                TransportFallbackReason::SidecarWithoutAdapter
            } else {
                TransportFallbackReason::NoSidecar
            },
        ))
    }

    fn launch_file_roots(&self) -> Vec<PathBuf> {
        self.manifest.launch_file_roots()
    }

    fn auth_check_command(&self) -> Option<String> {
        self.manifest.auth_check_command.clone()
    }

    fn runtime_error_patterns_for_run(&self) -> Vec<String> {
        self.manifest.runtime_error_patterns.clone()
    }

    fn drives_cli_agent_session(&self) -> bool {
        false
    }

    fn set_initial_attachments(&mut self, downloaded: Vec<DownloadedAttachment>) {
        self.initial_attachments = downloaded;
    }

    fn gateway_config(
        &self,
        gateway: &ResolvedGateway,
    ) -> Result<GatewayLaunchConfig, AgentDriverError> {
        match self.harness {
            Harness::Claude => super::claude_code::gateway_config(gateway),
            Harness::Codex => super::codex::gateway_config(gateway),
            Harness::Pi => super::pi::gateway_config(gateway),
            _ => Err(anyhow::anyhow!(
                "Harness does not support gateway configuration"
            )),
        }
        .map_err(AgentDriverError::ConfigBuildFailed)
    }

    fn build_runner(
        &self,
        prompt: &str,
        system_prompt: Option<&str>,
        resumption_prompt: Option<&str>,
        context: Option<&str>,
        prompt_attribution: Option<&BaseUserQuery>,
        workspace_root: &Path,
        harness_working_dir: &Path,
        task_id: Option<AmbientAgentTaskId>,
        server_api: Arc<ServerApi>,
        terminal_driver: ModelHandle<TerminalDriver>,
        _: ShellType,
        resume: Option<ResumePayload>,
        resolved_env_vars: &HashMap<OsString, OsString>,
        skill_dirs: &[PathBuf],
        factory_repository_contract: bool,
        resolved_secrets: &HashMap<String, ManagedSecretValue>,
        resolved_mcp_servers: &ResolvedMCPServers,
        third_party_harness_model_config: Option<&HarnessModelConfig>,
        gateway: Option<&ResolvedGateway>,
        cloud_claude: Option<CloudClaudeLaunch>,
    ) -> Result<Box<dyn HarnessRunner>, AgentDriverError> {
        let harness_working_dir = cloud_claude
            .as_ref()
            .map_or(harness_working_dir, |launch| launch.cwd.as_path());
        self.prepare_harness_environment(
            system_prompt,
            workspace_root,
            harness_working_dir,
            resolved_env_vars,
            skill_dirs,
            factory_repository_contract,
            resolved_secrets,
            resolved_mcp_servers,
            third_party_harness_model_config,
            gateway,
        )
        .map_err(|error| AgentDriverError::HarnessConfigSetupFailed {
            harness: self.harness.to_string(),
            error,
        })?;

        let inbox_server = task_id
            .filter(|task_id| {
                let task_id = task_id.to_string();
                server_api.uses_session_agent_messages(&task_id)
                    || server_api.uses_session_lifecycle_events(&task_id)
            })
            .map(|_| server_api.clone());
        let opening_wake = inbox_server.is_some()
            && prompt_attribution.is_some_and(BaseUserQuery::is_agent_message_wake);
        let initial_prompt = if opening_wake { "" } else { prompt };
        let prompt_text = self.initial_prompt_text(
            initial_prompt,
            system_prompt,
            resumption_prompt,
            context,
            true,
        );
        let prompt_text_without_system_prompt = self.initial_prompt_text(
            initial_prompt,
            system_prompt,
            resumption_prompt,
            context,
            false,
        );
        let attachments = AttachmentResolver::new(
            server_api.clone(),
            server_api.owned_http_client(),
            task_id,
            attachments_download_dir(harness_working_dir),
        );
        // ACP runs resume by restoring the native conversation, never through a harness payload.
        if resume.is_some() {
            log::error!("ACP harness given a resume payload for a terminal-driven harness");
            return Err(AgentDriverError::InvalidRuntimeState);
        }
        let (save_request_tx, save_request_rx) = async_channel::unbounded();
        let cli_session = CliTranscriptKind::for_harness(self.harness).and_then(|kind| match kind
            .root(resolved_env_vars)
        {
            Ok(root) => Some(CliSession {
                kind,
                session_id: OnceLock::new(),
                root,
                transcript_path: OnceLock::new(),
                launch_provenance: OnceLock::new(),
            }),
            Err(error) => {
                log::warn!("Cannot locate {kind:?} transcripts: {error:#}");
                None
            }
        });
        Ok(Box::new(AcpHarnessRunner {
            harness: self.harness,
            launch: self.manifest.launch.clone(),
            program_candidates: self.manifest.program_candidates(),
            user_prompt: prompt.to_owned(),
            opening_base: prompt_attribution.cloned(),
            prompt_text,
            prompt_text_without_system_prompt,
            session_system_prompt: self.session_system_prompt(system_prompt),
            initial_attachments: self.initial_attachments.clone(),
            harness_working_dir: harness_working_dir.to_path_buf(),
            cloud_claude,
            model_config: third_party_harness_model_config.cloned(),
            task_id,
            inbox_server,
            client: server_api,
            terminal_driver,
            attachments: Arc::new(attachments),
            mcp_servers: mcp_servers_for_acp(
                self.harness,
                resolved_mcp_servers,
                resolved_env_vars,
                |name| std::env::var_os(name),
            ),
            known_mcp_servers: KnownMcpServers::from_resolved(resolved_mcp_servers),
            conversation: OnceLock::new(),
            boundary_snapshot: Arc::default(),
            cli_session,
            // Save points are raised at request-stream boundaries, which is the cadence the
            // server persists its own conversations at, so they are uploaded as they come.
            persistence: HarnessPersistence::default().with_save_debounce(Duration::ZERO),
            save_request_tx,
            save_request_rx,
            agent: Mutex::new(None),
            turn_state: Arc::default(),
        }))
    }
}

/// The protocol session with the agent running in the terminal.
struct RunningAgent {
    connection: Arc<AcpConnection>,
    session_id: Option<String>,
}

/// The conversation for this run.
#[derive(Clone)]
struct RunConversation {
    local_id: AIConversationId,
    server_id: ServerConversationToken,
    /// Set when the conversation was restored from the server; the run then continues this
    /// root task instead of creating one.
    restored_root_task_id: Option<String>,
}

/// The restored conversation a run continues, resolved once before the agent launches.
#[derive(Clone)]
struct RestoredConversation {
    local_id: AIConversationId,
    server_id: ServerConversationToken,
    root_task_id: String,
}

impl RestoredConversation {
    fn resolve(me: &mut AgentDriver, ctx: &mut ModelContext<AgentDriver>) -> Option<Self> {
        let local_id = me.restored_conversation_id?;
        let conversation = BlocklistAIHistoryModel::as_ref(ctx).conversation(&local_id)?;
        Some(Self {
            local_id,
            server_id: conversation.server_conversation_token()?.clone(),
            root_task_id: conversation.get_root_task_id().to_string(),
        })
    }
}

/// Why the handshake produced no session.
enum HandshakeError {
    /// The agent, or the connection to it, failed a handshake request.
    Protocol(anyhow::Error),
    /// The restored conversation's transcript could not be put back for the agent to reopen.
    Rehydration(AgentDriverError),
    /// The phase named here outran the handshake budget.
    TimedOut(&'static str),
}

impl std::fmt::Display for HandshakeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Protocol(error) => write!(f, "{error:#}"),
            Self::Rehydration(error) => write!(f, "{error}"),
            Self::TimedOut(phase) => write!(f, "the agent did not finish {phase}"),
        }
    }
}

impl From<anyhow::Error> for HandshakeError {
    fn from(error: anyhow::Error) -> Self {
        match error.downcast::<ClaudeResumeFailure>() {
            Ok(failure) => Self::Rehydration(failure.into()),
            Err(error) => Self::Protocol(error),
        }
    }
}

impl From<AgentDriverError> for HandshakeError {
    fn from(error: AgentDriverError) -> Self {
        Self::Rehydration(error)
    }
}

/// The CLI session behind the ACP session, whose own transcript is uploaded for the run.
struct CliSession {
    kind: CliTranscriptKind,
    /// The CLI's own session id, which names its transcript on disk.
    session_id: OnceLock<Uuid>,
    /// The directory the CLI keeps its transcripts under.
    root: PathBuf,
    /// Cached once the CLI has written the transcript.
    transcript_path: OnceLock<PathBuf>,
    launch_provenance: OnceLock<ClaudeLaunchProvenance>,
}

pub(crate) struct AcpHarnessRunner {
    harness: Harness,
    launch: AcpLaunchSpec,
    /// Names the bridge may launch `launch.program` under, preferred first.
    program_candidates: Vec<String>,
    /// The prompt the server resolved for this execution, echoed into the conversation.
    user_prompt: String,
    /// Who sent the query that opens this execution, carried onto the echo of `user_prompt` so
    /// live viewers see it attributed as the stored snapshot later is.
    opening_base: Option<BaseUserQuery>,
    /// The full text sent to the agent, including server-composed context.
    prompt_text: String,
    /// `prompt_text` for a session that has the system prompt from elsewhere.
    prompt_text_without_system_prompt: String,
    /// The system prompt to send on the request that opens the session, to an agent that takes
    /// one there.
    session_system_prompt: Option<String>,
    /// Task attachments downloaded before the run started. They are shaped for the agent only
    /// once the handshake has revealed what it accepts inline.
    initial_attachments: Vec<DownloadedAttachment>,
    harness_working_dir: PathBuf,
    cloud_claude: Option<CloudClaudeLaunch>,
    model_config: Option<HarnessModelConfig>,
    task_id: Option<AmbientAgentTaskId>,
    inbox_server: Option<Arc<ServerApi>>,
    client: Arc<dyn HarnessSupportClient>,
    terminal_driver: ModelHandle<TerminalDriver>,
    attachments: Arc<AttachmentResolver>,
    mcp_servers: Vec<McpServer>,
    /// Every MCP server configured for the run, including ones the harness is given through
    /// its own config files rather than `session/new`.
    known_mcp_servers: KnownMcpServers,
    /// Set before the first turn.
    conversation: OnceLock<RunConversation>,
    /// The encoded conversation as captured at the most recent request-stream boundary and not
    /// yet uploaded. Captured by the turn driver when it finishes a stream, so the upload never
    /// sees a stream that a later turn has since opened.
    boundary_snapshot: Arc<Mutex<Option<Vec<u8>>>>,
    cli_session: Option<CliSession>,
    persistence: HarnessPersistence,
    /// Save points raised by the turn driver at request-stream and turn boundaries.
    save_request_tx: async_channel::Sender<SavePoint>,
    save_request_rx: async_channel::Receiver<SavePoint>,
    agent: Mutex<Option<RunningAgent>>,
    /// Turn activity reported by the turn driver.
    turn_state: Arc<TurnState>,
}

impl AcpHarnessRunner {
    fn setup_failed(&self, stage: HarnessSetupStage, reason: String) -> AgentDriverError {
        AgentDriverError::HarnessSetupFailed {
            harness: self.harness.to_string(),
            stage: Some(stage),
            reason,
        }
    }

    /// The run's error for a handshake that produced no session; `stage` is where it stopped.
    fn handshake_failed(
        &self,
        error: HandshakeError,
        stage: HarnessSetupStage,
    ) -> AgentDriverError {
        match error {
            HandshakeError::Protocol(error) => {
                // Code -32000 is the agent refusing the session for lack of credentials, which
                // is the run's configuration rather than a defect worth paging on.
                if let Some(rpc_error) = error
                    .downcast_ref::<RpcError>()
                    .filter(|error| error.code == -32000)
                {
                    return AgentDriverError::HarnessAuthCheckFailed {
                        harness: self.harness.to_string(),
                        detail: rpc_error.detail(),
                    };
                }
                let reason = format!("{error:#}");
                report_error!(
                    error.context("ACP handshake failed"),
                    extra: { "harness" => %self.harness, "stage" => stage.as_str() }
                );
                self.setup_failed(stage, reason)
            }
            // The run fails with the rehydration error itself, as a terminal-transport resume
            // does, so the task status says what went wrong.
            HandshakeError::Rehydration(error) => {
                let detail = anyhow::Chain::new(&error)
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(": ");
                report_error!(
                    "ACP session rehydration failed",
                    extra: { "harness" => %self.harness, "detail" => detail }
                );
                error
            }
            HandshakeError::TimedOut(phase) => self.setup_failed(
                stage,
                format!("the agent did not finish {phase} within {HANDSHAKE_TIMEOUT:?}"),
            ),
        }
    }

    fn running_agent(&self) -> Option<(Arc<AcpConnection>, Option<String>)> {
        self.agent
            .lock()
            .as_ref()
            .map(|agent| (agent.connection.clone(), agent.session_id.clone()))
    }

    /// Interrupts whatever the terminal session is running, which is the agent's block while
    /// the harness is up.
    async fn interrupt_terminal(&self, foreground: &ModelSpawner<AgentDriver>) {
        let terminal_driver = self.terminal_driver.clone();
        let _ = foreground
            .spawn(move |_, ctx| {
                terminal_driver.update(ctx, |driver, ctx| driver.send_interrupt_to_pty(ctx));
            })
            .await;
    }

    fn record_cli_session(&self, acp_session_id: &str, origin: &SessionOrigin) {
        let Some(cli) = &self.cli_session else {
            return;
        };
        let kind = cli.kind;
        let Some(session_id) = kind.cli_session_id(acp_session_id) else {
            log::warn!(
                "ACP session id {acp_session_id} does not identify a {kind:?} session, so its \
                 transcript will not be uploaded"
            );
            return;
        };
        if let Some(launch) = &self.cloud_claude
            && let Some(provenance) = &launch.provenance
            && (!matches!(origin, SessionOrigin::Resumed(_)) || launch.saved_with_provenance)
        {
            let _ = cli.launch_provenance.set(provenance.clone());
        }
        let _ = cli.session_id.set(session_id);
    }

    async fn cli_transcript_path(
        &self,
        cli: &CliSession,
        session_id: Uuid,
    ) -> Result<Option<PathBuf>> {
        if let Some(path) = cli.transcript_path.get() {
            return Ok(Some(path.clone()));
        }
        let (kind, root, cwd) = (cli.kind, cli.root.clone(), self.harness_working_dir.clone());
        let path = tokio::task::spawn_blocking(move || kind.locate(&root, &cwd, session_id))
            .await
            .context("CLI transcript discovery task failed")?;
        if let Some(path) = &path {
            let _ = cli.transcript_path.set(path.clone());
        }
        Ok(path)
    }

    /// Captures and uploads the CLI's own session transcript, as its terminal runner does,
    /// including the usage derived from it.
    async fn upload_cli_transcript(
        &self,
        server_id: &ServerConversationToken,
        is_final: bool,
    ) -> Result<UploadedTranscriptUsage> {
        let Some(cli) = &self.cli_session else {
            return Ok(UploadedTranscriptUsage::empty());
        };
        let Some(&session_id) = cli.session_id.get() else {
            return Ok(UploadedTranscriptUsage::empty());
        };
        let capture =
            capture_transcript_with_retry(self.persistence.is_reporting_enabled(), || async {
                let Some(path) = self.cli_transcript_path(cli, session_id).await? else {
                    return Ok(None);
                };
                let identity = self.persistence.begin_capture();
                let (kind, root, cwd) =
                    (cli.kind, cli.root.clone(), self.harness_working_dir.clone());
                let launch_provenance = cli.launch_provenance.get().cloned();
                tokio::task::spawn_blocking(move || {
                    kind.capture(
                        session_id,
                        &path,
                        &root,
                        &cwd,
                        is_final,
                        identity,
                        launch_provenance,
                    )
                })
                .await
                .context("CLI transcript capture task failed")?
                .map(Some)
            })
            .await?;
        match capture {
            Some(capture) => {
                log::info!(
                    "Uploading {:?} transcript to conversation {server_id}",
                    cli.kind
                );
                upload_captured_transcript(self.client.as_ref(), server_id, capture).await
            }
            None => Ok(cli.kind.missing_transcript(is_final)),
        }
    }

    /// Binds the native conversation the run drives and gives it a server identity before the
    /// first turn, so every request stream carries the server-known id. A conversation restored
    /// from the server already has one; otherwise a new server conversation is created.
    async fn bind_server_conversation(
        &self,
        restored: Option<RestoredConversation>,
        foreground: &ModelSpawner<AgentDriver>,
        setup_events: &SetupClientEventReporter,
    ) -> Result<RunConversation, AgentDriverError> {
        let restored_local_id = restored.as_ref().map(|restored| restored.local_id);
        let local_id =
            with_ai_controller(foreground, &self.terminal_driver, move |controller, ctx| {
                controller
                    .native_prompt_conversation_id()
                    .unwrap_or_else(|| {
                        controller.bind_native_prompt_conversation(restored_local_id, ctx)
                    })
            })
            .await?;
        match restored {
            Some(restored) if restored.local_id == local_id => {
                log::info!(
                    "Continuing restored ACP conversation {}",
                    restored.server_id
                );
                return Ok(RunConversation {
                    local_id,
                    server_id: restored.server_id,
                    restored_root_task_id: Some(restored.root_task_id),
                });
            }
            Some(restored) => log::warn!(
                "The run drives conversation {local_id:?} rather than the restored conversation \
                 {:?}; creating a server conversation for it",
                restored.local_id
            ),
            None => {}
        }

        let server_id = setup_events
            .record_result(SetupStep::ThirdPartyHarnessExternalConversation, async {
                self.client
                    .create_external_conversation(MAA_FORMAT, self.harness)
                    .await
                    .map_err(|error| {
                        report_error!(&error);
                        self.setup_failed(
                            HarnessSetupStage::ExternalConversation,
                            format!("{error:#}"),
                        )
                    })
            })
            .await?;
        log::info!("Created ACP conversation {server_id}");
        let token = server_id.as_str().to_owned();
        foreground
            .spawn(move |_, ctx| {
                BlocklistAIHistoryModel::handle(ctx).update(ctx, |history, ctx| {
                    history.set_server_conversation_token_for_conversation_and_persist(
                        local_id, token, ctx,
                    );
                });
            })
            .await
            .map_err(|_| AgentDriverError::InvalidRuntimeState)?;
        Ok(RunConversation {
            local_id,
            server_id,
            restored_root_task_id: None,
        })
    }
}

#[cfg_attr(not(target_family = "wasm"), async_trait)]
#[cfg_attr(target_family = "wasm", async_trait(?Send))]
impl HarnessRunner for AcpHarnessRunner {
    fn harness_name(&self) -> &str {
        // The harness, not the program: the same harness launches under several names.
        self.harness.config_name()
    }
    #[cfg(test)]
    fn prompt_text_for_test(&self) -> Option<&str> {
        Some(&self.prompt_text)
    }

    fn persistence(&self) -> &HarnessPersistence {
        &self.persistence
    }

    fn save_requests(&self) -> Option<async_channel::Receiver<SavePoint>> {
        Some(self.save_request_rx.clone())
    }

    async fn start(
        &self,
        foreground: &ModelSpawner<AgentDriver>,
        setup_events: &SetupClientEventReporter,
    ) -> Result<CommandHandle, AgentDriverError> {
        let setup_events = &setup_events.with_transport(HarnessTransport::Acp);
        let resolve_restored = self.cloud_claude.is_none();
        let prepared_envelope = self
            .cloud_claude
            .as_ref()
            .and_then(|launch| launch.envelope.lock().take());
        let (background, shell_family, restored): (
            Arc<Background>,
            ShellFamily,
            Option<RestoredConversation>,
        ) = foreground
            .spawn(move |me, ctx| {
                let shell_family = me
                    .terminal_driver
                    .as_ref(ctx)
                    .active_session_shell_type(ctx)
                    .map(ShellFamily::from)
                    .unwrap_or(ShellFamily::Posix);
                let restored = resolve_restored
                    .then(|| RestoredConversation::resolve(me, ctx))
                    .flatten();
                (ctx.background_executor(), shell_family, restored)
            })
            .await
            .map_err(|_| AgentDriverError::InvalidRuntimeState)?;

        let restored = match &self.cloud_claude {
            Some(launch) => launch.restored.clone(),
            None => restored,
        };
        let directory_overridden = self
            .cloud_claude
            .as_ref()
            .is_some_and(|launch| launch.directory_overridden);

        // Write-back overlaps the adapter launch. The handshake only waits for it if the
        // adapter supports reopening. Cloud Claude already fetched and validated the save.
        let rehydration = restored.as_ref().map(|restored| {
            if !resolve_restored {
                let envelope = prepared_envelope.ok_or(ResumeMiss::NoTranscript)?;
                restorable_transcript(Some(CliTranscriptKind::Claude), self.cli_session.is_some())?;
                return Ok(PendingRehydration::spawn(
                    &background,
                    rehydrate_prepared_claude_session(envelope, self.harness_working_dir.clone()),
                ));
            }
            restorable_transcript(
                CliTranscriptKind::for_harness(self.harness),
                self.cli_session.is_some(),
            )
            .map(|kind| {
                let conversation = restored.server_id.clone();
                let client = self.client.clone();
                let cwd = self.harness_working_dir.clone();
                let root = self
                    .cli_session
                    .as_ref()
                    .expect("transcript root resolved")
                    .root
                    .clone();
                PendingRehydration::spawn(&background, async move {
                    rehydrate_cli_session(kind, &conversation, client, &cwd, &root).await
                })
            })
        });

        let programs = self
            .program_candidates
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>();
        let listener = BridgeListener::bind(&programs, &self.launch.args).map_err(|error| {
            self.setup_failed(HarnessSetupStage::BridgeSpawn, format!("{error:#}"))
        })?;
        let command = bridge_command(listener.launch_file(), shell_family).map_err(|error| {
            self.setup_failed(HarnessSetupStage::BridgeSpawn, format!("{error:#}"))
        })?;
        let terminal_driver = self.terminal_driver.clone();
        let command_handle = foreground
            .spawn(move |_, ctx| {
                terminal_driver.update(ctx, |driver, ctx| driver.execute_command(&command, ctx))
            })
            .await??
            .await?;

        let clock = PhaseClock::start(HarnessSetupStage::BridgeAccept, "connecting");
        let accepted = setup_events
            .record_result(
                SetupStep::AcpBridgeAccept,
                listener.accept(HANDSHAKE_TIMEOUT),
            )
            .await;
        let (reader, writer) = match accepted {
            Ok(halves) => halves,
            Err(error) => {
                self.interrupt_terminal(foreground).await;
                return Err(
                    self.setup_failed(HarnessSetupStage::BridgeAccept, format!("{error:#}"))
                );
            }
        };
        drop(listener);
        let request_context = Arc::new(AgentRequestContext {
            foreground: foreground.clone(),
            terminal_driver: self.terminal_driver.clone(),
            escape_char: shell_family.escape_char(),
        });
        let (connection, notifications) = AcpConnection::new(
            reader,
            writer,
            agent_request_handler(request_context),
            &background,
        );
        let connection = Arc::new(connection);
        *self.agent.lock() = Some(RunningAgent {
            connection: connection.clone(),
            session_id: None,
        });

        let handshake_connection = connection.clone();
        let handshake_clock = clock.clone();
        let handshake = async move {
            let connection = handshake_connection;
            let clock = handshake_clock;
            clock.restart(HarnessSetupStage::Initialize, "initializing");
            let initialize: InitializeResponse = setup_events
                .record_result(SetupStep::AcpInitialize, async {
                    connection
                        .request(
                            protocol::METHOD_INITIALIZE,
                            InitializeParams {
                                protocol_version: PROTOCOL_VERSION,
                                client_capabilities: ClientCapabilities {
                                    fs: FsCapabilities {
                                        read_text_file: true,
                                        write_text_file: true,
                                    },
                                    terminal: false,
                                },
                                client_info: ClientInfo {
                                    name: "warp".to_owned(),
                                    title: "Warp".to_owned(),
                                    version: ChannelState::app_version()
                                        .unwrap_or(env!("CARGO_PKG_VERSION"))
                                        .to_owned(),
                                },
                            },
                        )
                        .await
                        .context("initialize failed")
                })
                .await?;
            let agent_description = initialize
                .agent_info
                .as_ref()
                .map(|info| format!("{} {}", info.name, info.version))
                .unwrap_or_else(|| "unknown".to_owned());
            // The agent answers with the highest version it supports that is no newer than
            // ours; anything else means the two sides would not agree on the wire format.
            if initialize.protocol_version != PROTOCOL_VERSION {
                return Err(anyhow!(
                    "agent {agent_description} speaks ACP protocol v{} but this client requires v{PROTOCOL_VERSION}",
                    initialize.protocol_version
                )
                .into());
            }
            let capabilities = &initialize.agent_capabilities;
            let extra_capabilities = capabilities.extra.keys().cloned().collect::<Vec<_>>();
            let steering_supported = initialize.supports_steering();
            log::info!(
                "ACP agent initialized: protocol v{} agent={agent_description} auth_methods={} \
                 load_session={} resume_session={} session_system_prompt={} \
                 prompt_capabilities={:?} steering={steering_supported} \
                 other_capabilities={extra_capabilities:?}",
                initialize.protocol_version,
                initialize.auth_methods.len(),
                capabilities.load_session,
                capabilities.session_capabilities.supports_resume(),
                capabilities.session_capabilities.supports_system_prompt(),
                capabilities.prompt_capabilities,
            );
            self.attachments
                .set_prompt_capabilities(capabilities.prompt_capabilities);
            let session_meta = session_meta_for_system_prompt(
                self.session_system_prompt.as_deref(),
                &capabilities.session_capabilities,
            );
            let system_prompt_sent_with_session = session_meta.is_some();
            clock.restart(HarnessSetupStage::SessionOpen, "opening its session");
            let (mut session, origin) = setup_events
                .record_result_with_outcome(
                    SetupStep::AcpSessionOpen,
                    async {
                        let mut plan = plan_session(rehydration, capabilities).await?;
                        if directory_overridden {
                            plan.require_reopen().map_err(AgentDriverError::from)?;
                        }
                        open_session(
                            &connection,
                            plan,
                            self.harness_working_dir.display().to_string(),
                            self.mcp_servers.clone(),
                            session_meta,
                            &clock,
                        )
                        .await
                        .map_err(HandshakeError::from)
                    },
                    |(_, origin)| Some(origin.metric_label()),
                )
                .await?;
            clock.restart(HarnessSetupStage::ModelConfig, "configuring its model");
            setup_events
                .record_result(
                    SetupStep::AcpModelConfig,
                    configure_model_and_thinking_through_acp(
                        &connection,
                        &mut session,
                        self.model_config.as_ref(),
                        self.harness,
                    ),
                )
                .await?;
            let suppressed_startup_message = match self.harness {
                Harness::Pi => pi::startup_message(&session.meta),
                Harness::Claude
                | Harness::Codex
                | Harness::Gemini
                | Harness::Oz
                | Harness::OpenCode
                | Harness::Unknown => None,
            };
            Ok::<_, HandshakeError>((
                session.session_id,
                suppressed_startup_message,
                origin,
                steering_supported,
                system_prompt_sent_with_session,
            ))
        }
        .fuse();
        pin_mut!(handshake);
        // Each phase gets the full budget; a timed-out `session/resume` or `session/load` cannot
        // be taken back, so it ends the run rather than falling back to a new session on the same
        // connection.
        let deadline = clock.expire(HANDSHAKE_TIMEOUT).fuse();
        pin_mut!(deadline);
        let session_id = select! {
            result = handshake => result,
            _ = deadline => {
                if directory_overridden && matches!(clock.stage(), HarnessSetupStage::SessionOpen) {
                    Err(HandshakeError::Rehydration(ClaudeResumeFailure::OverrideReopenFailed.into()))
                } else {
                    Err(HandshakeError::TimedOut(clock.phase()))
                }
            },
        };
        let (
            session_id,
            suppressed_startup_message,
            origin,
            steering_supported,
            system_prompt_sent_with_session,
        ) = match session_id {
            Ok(session) => session,
            Err(error) => {
                connection.close().await;
                self.interrupt_terminal(foreground).await;
                return Err(self.handshake_failed(error, clock.stage()));
            }
        };
        self.persistence.set_session_origin(match &origin {
            SessionOrigin::New | SessionOrigin::ResumeMissed(_) => HarnessSessionOrigin::Fresh,
            SessionOrigin::Resumed(_) => HarnessSessionOrigin::Resumed,
        });
        match &origin {
            SessionOrigin::New => log::info!("ACP session {session_id} created"),
            SessionOrigin::Resumed(ReopenMethod::Resume) => {
                log::info!("ACP session {session_id} resumed")
            }
            SessionOrigin::Resumed(ReopenMethod::Load) => log::info!(
                "ACP session {session_id} loaded; the history the agent replayed was discarded"
            ),
            SessionOrigin::ResumeMissed(miss) => log::warn!(
                "Could not reopen the restored conversation's ACP session ({miss}); continuing \
                 in new session {session_id} without its earlier turns"
            ),
        }
        if let Some(agent) = self.agent.lock().as_mut() {
            agent.session_id = Some(session_id.clone());
        }
        self.record_cli_session(&session_id, &origin);

        let conversation = match self
            .bind_server_conversation(restored, foreground, setup_events)
            .await
        {
            Ok(conversation) => conversation,
            Err(error) => {
                connection.close().await;
                self.interrupt_terminal(foreground).await;
                return Err(error);
            }
        };
        let restored_root_task_id = conversation.restored_root_task_id.clone();
        let local_conversation_id = conversation.local_id;
        let _ = self.conversation.set(conversation);

        let run_id = self.task_id.map(|id| id.to_string());
        let host = Arc::new(DriverTurnHost {
            foreground: foreground.clone(),
            terminal_driver: self.terminal_driver.clone(),
            run_id,
            task_id: self.task_id,
            conversation_id: local_conversation_id,
        });
        let turn = match setup_events
            .record_result(SetupStep::AcpBeginTurn, host.begin_turn(None))
            .await
        {
            Ok(turn) => turn,
            Err(error) => {
                connection.close().await;
                self.interrupt_terminal(foreground).await;
                return Err(self.setup_failed(HarnessSetupStage::BeginTurn, format!("{error:#}")));
            }
        };
        let (follow_up_tx, follow_up_rx) = async_channel::unbounded::<ExternalHarnessPrompt>();
        let (cancel_tx, cancel_rx) = async_channel::unbounded::<ExternalHarnessCancel>();
        with_ai_controller(foreground, &self.terminal_driver, move |controller, ctx| {
            controller.set_external_harness_prompt_sink(follow_up_tx, ctx);
            controller.set_external_harness_cancel_sink(cancel_tx);
        })
        .await?;

        let opening_wake = self.inbox_server.is_some()
            && self
                .opening_base
                .as_ref()
                .is_some_and(BaseUserQuery::is_agent_message_wake);
        let prompt_text = if system_prompt_belongs_in_turn(&origin, system_prompt_sent_with_session)
        {
            self.prompt_text.clone()
        } else {
            self.prompt_text_without_system_prompt.clone()
        };
        let (follow_up_rx, initial_inbox_ready) = match (&self.inbox_server, self.task_id) {
            (Some(server), Some(task_id)) => {
                let (prompts, ready) = inbox::connect(
                    server.clone(),
                    task_id,
                    follow_up_rx,
                    opening_wake.then(|| prompt_text.clone()),
                    &background,
                );
                (prompts, Some(ready))
            }
            (Some(_), None) | (None, _) => (follow_up_rx, None),
        };
        let (mut mapper, mut opening_actions) = match restored_root_task_id {
            Some(root_task_id) => {
                let mapper = AcpTurnMapper::new(
                    root_task_id,
                    turn.request_id.clone(),
                    self.known_mcp_servers.clone(),
                );
                let actions =
                    vec![mapper.user_query_action(&self.user_prompt, self.opening_base.as_ref())];
                (mapper, actions)
            }
            None => {
                let mapper = AcpTurnMapper::new(
                    Uuid::new_v4().to_string(),
                    turn.request_id.clone(),
                    self.known_mcp_servers.clone(),
                );
                let actions = mapper.initial_actions(&self.user_prompt, self.opening_base.as_ref());
                (mapper, actions)
            }
        };
        if opening_wake {
            opening_actions.pop();
        }
        apply_actions(
            foreground,
            &self.terminal_driver,
            &turn.stream_id,
            opening_actions,
        )
        .await?;

        let turn_driver = TurnDriver {
            connection,
            notifications,
            follow_ups: Some(follow_up_rx),
            cancels: Some(cancel_rx),
            host,
            telemetry: Arc::new(setup_events.clone()),
            state: self.turn_state.clone(),
            harness: self.harness,
            watch_progress: self.task_id.is_some() && sandbox_deadline().is_some(),
            turn,
            session_id,
            suppressed_startup_message,
            prompt_text,
            initial_inbox_ready,
            skip_initial_prompt: opening_wake,
            initial_attachments: self.initial_attachments.clone(),
            attachments: self.attachments.clone(),
            boundary_snapshot: self.boundary_snapshot.clone(),
            save_requests: self.save_request_tx.clone(),
            queued: VecDeque::new(),
            cancel_deadline: STEER_CANCEL_DEADLINE,
            steer_settle_deadline: STEER_SETTLE_DEADLINE,
            timer_factory: Arc::new(cancel_deadline),
            steering_supported,
            steering: None,
            awaiting_steer: VecDeque::new(),
            late_steers: Mutex::new(FuturesUnordered::new()),
        };
        background
            .spawn(async move { turn_driver.run(&mut mapper).await })
            .detach();

        // The agent's block is the command the driver waits on. The driver decides when the run
        // is over (from the native conversation's status and its idle windows) and ends it
        // through `exit`; the turn driver just keeps the session serviceable until then.
        Ok(command_handle)
    }

    async fn save_conversation(
        &self,
        save_point: SavePoint,
        foreground: &ModelSpawner<AgentDriver>,
    ) -> PersistenceOutcome {
        let Some(conversation) = self.conversation.get().cloned() else {
            return match save_point {
                SavePoint::Final => PersistenceOutcome::failed(anyhow!(
                    "Cannot finalize ACP persistence before the conversation is bound"
                )),
                SavePoint::PostTurn | SavePoint::Periodic => PersistenceOutcome::skipped(),
            };
        };
        let conversation_data = async {
            let snapshot = match save_point {
                // Mid-stream the conversation holds a request that has not finished; the
                // boundary that closes it raises the save that captures it.
                SavePoint::Periodic => return Ok(()),
                // Coalesced save points share one snapshot: the newest boundary. A request whose
                // snapshot a previous save already took has nothing left to upload.
                SavePoint::PostTurn => match self.boundary_snapshot.lock().take() {
                    Some(snapshot) => snapshot,
                    None => return Ok(()),
                },
                // Nothing streams after the harness exits, so the live conversation is boundary
                // state, including a turn that the exit cut short.
                SavePoint::Final => {
                    match capture_conversation_snapshot(conversation.local_id, foreground).await? {
                        Some(snapshot) => snapshot,
                        None => return Ok(()),
                    }
                }
            };
            upload_conversation_snapshot(self.client.as_ref(), &conversation.server_id, &snapshot)
                .await
        };
        save_transcript_and_conversation_data(
            self.upload_cli_transcript(
                &conversation.server_id,
                matches!(save_point, SavePoint::Final),
            ),
            conversation_data,
        )
        .await
    }

    /// Cancels any turn in flight and waits up to [`EXIT_CANCEL_DEADLINE`] for the agent to
    /// answer it before closing the connection, so an agent that persists its session at the end
    /// of a turn gets to. The driver's exit ladder only starts once this returns.
    async fn exit(&self, _foreground: &ModelSpawner<AgentDriver>) -> Result<()> {
        if self.turn_state.progress_timed_out() {
            // The turn driver is closing the connection. Do not wait on a stalled agent's
            // socket before the exit ladder can start.
            return Ok(());
        }
        let Some((connection, session_id)) = self.running_agent() else {
            return Ok(());
        };
        if let Some(session_id) = session_id {
            connection
                .notify(
                    protocol::METHOD_SESSION_CANCEL,
                    CancelParams {
                        session_id: session_id.clone(),
                    },
                )
                .await?;
            connection
                .cancel_pending_permission_requests(&session_id)
                .await;
            let idle = self.turn_state.wait_until_idle().fuse();
            pin_mut!(idle);
            select! {
                _ = idle => {}
                _ = Timer::after(EXIT_CANCEL_DEADLINE).fuse() => log::warn!(
                    "ACP agent did not answer session/cancel within {EXIT_CANCEL_DEADLINE:?} \
                     on exit; closing anyway"
                ),
            }
        }
        connection.close().await;
        Ok(())
    }

    fn is_settling_turn(&self) -> bool {
        self.turn_state.is_settling()
    }

    fn run_failure(&self) -> Option<AgentDriverError> {
        self.turn_state
            .progress_timed_out()
            .then_some(AgentDriverError::AcpTurnTimedOut {
                harness: self.harness,
                timeout: ACP_PROGRESS_TIMEOUT,
            })
    }

    fn graceful_exit_strategy(&self) -> GracefulExitStrategy {
        if cfg!(windows) {
            // Ctrl-C can interrupt the PowerShell pipeline while the ACP bridge is still
            // waiting for the adapter to exit and draining its stdout after EOF.
            GracefulExitStrategy::WaitThenInterrupt
        } else {
            GracefulExitStrategy::FollowupThenForceKill
        }
    }

    async fn exit_followup(&self, foreground: &ModelSpawner<AgentDriver>) -> Result<()> {
        if self.running_agent().is_some() {
            self.interrupt_terminal(foreground).await;
        }
        Ok(())
    }

    async fn cleanup(
        &self,
        _cleanup_disposition: HarnessCleanupDisposition,
        _foreground: &ModelSpawner<AgentDriver>,
    ) -> Result<()> {
        self.agent.lock().take();
        Ok(())
    }
}

/// Runs `f` against the driver terminal's AI controller on the foreground thread, which owns
/// every entity involved. The terminal view handle is cloned only for the synchronous callback
/// (the borrow of `ctx` through the driver must end before the view can be updated) and is
/// released when it returns.
async fn with_ai_controller<T: Send + 'static>(
    foreground: &ModelSpawner<AgentDriver>,
    terminal_driver: &ModelHandle<TerminalDriver>,
    f: impl FnOnce(&mut BlocklistAIController, &mut ModelContext<BlocklistAIController>) -> T
    + Send
    + 'static,
) -> Result<T, AgentDriverError> {
    let terminal_driver = terminal_driver.clone();
    foreground
        .spawn(move |_, ctx| {
            let terminal = terminal_driver.as_ref(ctx).terminal_view().clone();
            terminal.update(ctx, |terminal, ctx| terminal.ai_controller().update(ctx, f))
        })
        .await
        .map_err(|_| AgentDriverError::InvalidRuntimeState)
}

/// Captures the native conversation on the foreground thread as encoded `ConversationData`.
/// Returns `None` when the conversation has no tasks (its only task was torn down by a failed
/// turn): there is nothing to upload, and the server rejects an empty snapshot.
async fn capture_conversation_snapshot(
    local_id: AIConversationId,
    foreground: &ModelSpawner<AgentDriver>,
) -> Result<Option<Vec<u8>>> {
    foreground
        .spawn(move |_, ctx| {
            let data = BlocklistAIHistoryModel::as_ref(ctx)
                .conversation(&local_id)
                .map(AIConversation::to_conversation_data)?;
            Some((!data.tasks.is_empty()).then(|| data.encode_to_vec()))
        })
        .await
        .map_err(|_| anyhow!("Agent driver dropped before the ACP conversation was captured"))?
        .ok_or_else(|| anyhow!("ACP conversation {local_id:?} is no longer loaded"))
}

/// Replaces the server's copy of the conversation with the encoded `snapshot`.
async fn upload_conversation_snapshot(
    client: &dyn HarnessSupportClient,
    server_conversation_id: &ServerConversationToken,
    snapshot: &[u8],
) -> Result<()> {
    client
        .upload_conversation_data(server_conversation_id, snapshot)
        .await
        .with_context(|| {
            format!("Failed to upload ACP conversation data to {server_conversation_id}")
        })
}

/// The turn driver's view of the driver: the bound native conversation, reached on the
/// foreground thread, and the terminal the agent runs in.
struct DriverTurnHost {
    foreground: ModelSpawner<AgentDriver>,
    terminal_driver: ModelHandle<TerminalDriver>,
    run_id: Option<String>,
    task_id: Option<AmbientAgentTaskId>,
    conversation_id: AIConversationId,
}

#[async_trait]
impl TurnHost for DriverTurnHost {
    async fn on_prompt_submitted(&self) {
        let Some(task_id) = self.task_id else {
            return;
        };
        if let Err(error) = self
            .foreground
            .spawn(move |_, ctx| {
                LocalAgentTaskSyncModel::handle(ctx)
                    .update(ctx, |model, ctx| model.on_prompt_submitted(task_id, ctx));
            })
            .await
        {
            log::warn!("Could not enqueue progress for task {task_id}: {error}");
        }
    }

    /// `initiator` names the shared-session participant whose prompt opens the stream; `None`
    /// keeps the previous one, as the streams a tool round trip chains together all answer the
    /// same prompt.
    async fn begin_turn(&self, initiator: Option<ParticipantId>) -> Result<ExternalHarnessTurn> {
        let run_id = self.run_id.clone();
        with_ai_controller(
            &self.foreground,
            &self.terminal_driver,
            move |controller, ctx| {
                let conversation_id = controller
                    .native_prompt_conversation_id()
                    .unwrap_or_else(|| controller.bind_native_prompt_conversation(None, ctx));
                if let Some(initiator) = initiator {
                    controller.set_current_response_initiator(initiator);
                }
                controller.begin_external_harness_turn(conversation_id, run_id, ctx)
            },
        )
        .await
        .map_err(|error| anyhow!("{error}"))?
        .map_err(|error| anyhow!("could not open conversation turn: {error}"))
    }

    async fn apply_actions(
        &self,
        stream_id: &ResponseStreamId,
        actions: Vec<ClientAction>,
    ) -> Result<()> {
        apply_actions(&self.foreground, &self.terminal_driver, stream_id, actions)
            .await
            .map_err(|error| anyhow!("{error}"))
    }

    async fn finish_turn(
        &self,
        stream_id: ResponseStreamId,
        finished: StreamFinished,
    ) -> Result<()> {
        apply_event(
            &self.foreground,
            &self.terminal_driver,
            stream_id,
            response_event::Type::Finished(finished),
        )
        .await
        .map_err(|error| anyhow!("{error}"))
    }

    async fn cancel_turn(&self, stream_id: ResponseStreamId, by: TurnCancellation) {
        let reason = match by {
            TurnCancellation::FollowUp => CancellationReason::FollowUpSubmitted {
                is_for_same_conversation: true,
            },
            TurnCancellation::Interrupt => CancellationReason::ManuallyCancelled,
        };
        let cancelled = with_ai_controller(
            &self.foreground,
            &self.terminal_driver,
            move |controller, ctx| {
                controller.cancel_external_harness_turn(&stream_id, reason, ctx);
            },
        )
        .await;
        if cancelled.is_err() {
            log::warn!("Agent driver dropped before the cancelled ACP turn could be finished");
        }
    }

    async fn mark_conversation_cancelled(&self) {
        let conversation_id = self.conversation_id;
        let marked = with_ai_controller(
            &self.foreground,
            &self.terminal_driver,
            move |controller, ctx| {
                controller.mark_external_harness_conversation_cancelled(conversation_id, ctx);
            },
        )
        .await;
        if marked.is_err() {
            log::warn!(
                "Agent driver dropped before the ACP conversation could be marked cancelled"
            );
        }
    }

    async fn capture_snapshot(&self) -> Result<Option<Vec<u8>>> {
        capture_conversation_snapshot(self.conversation_id, &self.foreground).await
    }

    async fn interrupt_terminal(&self) {
        let terminal_driver = self.terminal_driver.clone();
        let _ = self
            .foreground
            .spawn(move |_, ctx| {
                terminal_driver.update(ctx, |driver, ctx| driver.send_interrupt_to_pty(ctx));
            })
            .await;
    }

    async fn show_queued_prompt(&self, prompt: &ExternalHarnessPrompt) -> Option<QueuedQueryId> {
        let conversation_id = self.conversation_id;
        let prompt = prompt.clone();
        with_ai_controller(
            &self.foreground,
            &self.terminal_driver,
            move |controller, ctx| {
                controller.show_external_harness_prompt_queued(conversation_id, &prompt, ctx)
            },
        )
        .await
        .ok()
    }

    async fn hide_queued_prompt(&self, query_id: QueuedQueryId) {
        let conversation_id = self.conversation_id;
        let _ = with_ai_controller(
            &self.foreground,
            &self.terminal_driver,
            move |controller, ctx| {
                controller.hide_external_harness_prompt_queued(conversation_id, query_id, ctx);
            },
        )
        .await;
    }

    async fn turn_driver_stopped(&self) {
        let _ = with_ai_controller(&self.foreground, &self.terminal_driver, |controller, _| {
            controller.release_external_harness_sinks();
        })
        .await;
    }
}

async fn apply_actions(
    foreground: &ModelSpawner<AgentDriver>,
    terminal_driver: &ModelHandle<TerminalDriver>,
    stream_id: &ResponseStreamId,
    actions: Vec<ClientAction>,
) -> Result<(), AgentDriverError> {
    if actions.is_empty() {
        return Ok(());
    }
    apply_event(
        foreground,
        terminal_driver,
        stream_id.clone(),
        response_event::Type::ClientActions(response_event::ClientActions { actions }),
    )
    .await
}

async fn apply_event(
    foreground: &ModelSpawner<AgentDriver>,
    terminal_driver: &ModelHandle<TerminalDriver>,
    stream_id: ResponseStreamId,
    event: response_event::Type,
) -> Result<(), AgentDriverError> {
    with_ai_controller(foreground, terminal_driver, move |controller, ctx| {
        controller.apply_external_harness_event(
            &stream_id,
            ResponseEvent {
                r#type: Some(event),
            },
            ctx,
        );
    })
    .await
}

/// What answering the agent's requests needs from the driver: a way onto the foreground thread
/// to consult the permission model, and the shell whose quoting rules the policy parses
/// commands with.
struct AgentRequestContext {
    foreground: ModelSpawner<AgentDriver>,
    terminal_driver: ModelHandle<TerminalDriver>,
    escape_char: EscapeChar,
}

impl AgentRequestContext {
    async fn evaluate(&self, request: PolicyRequest) -> Result<PolicyDecision, RpcError> {
        let terminal_driver = self.terminal_driver.clone();
        let escape_char = self.escape_char;
        self.foreground
            .spawn(move |_, ctx| {
                let terminal = terminal_driver.as_ref(ctx).terminal_view().clone();
                let controller = terminal.as_ref(ctx).ai_controller().clone();
                request.evaluate(controller.as_ref(ctx), terminal.id(), escape_char, ctx)
            })
            .await
            .map_err(|_| RpcError::internal("the agent driver is no longer running"))
    }
}

/// Answers the requests an ACP agent may make of its client. Runs on the connection's read
/// loop (a background runtime thread), so file system work is moved to blocking threads to keep
/// protocol reads flowing.
fn agent_request_handler(context: Arc<AgentRequestContext>) -> connection::AgentRequestHandler {
    Arc::new(move |method, params| {
        let context = context.clone();
        match method {
            protocol::METHOD_REQUEST_PERMISSION => {
                async move { answer_permission_request(&context, params).await }.boxed()
            }
            protocol::METHOD_FS_READ_TEXT_FILE => blocking(move || read_text_file(params)).boxed(),
            protocol::METHOD_FS_WRITE_TEXT_FILE => {
                async move { write_text_file(&context, params).await }.boxed()
            }
            other => future::ready(Err(RpcError::method_not_found(other))).boxed(),
        }
    })
}

async fn blocking(
    work: impl FnOnce() -> Result<Value, RpcError> + Send + 'static,
) -> Result<Value, RpcError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(RpcError::internal)?
}

/// Grants the request with the broadest "allow" option unless Warp's permission policy refuses
/// it outright (see [`policy`]), in which case the narrowest "reject" option is chosen.
async fn answer_permission_request(
    context: &AgentRequestContext,
    params: Value,
) -> Result<Value, RpcError> {
    let params: RequestPermissionParams =
        serde_json::from_value(params).map_err(RpcError::internal)?;
    let decision = match PolicyRequest::for_tool_call(&params.tool_call) {
        Some(request) => context.evaluate(request).await?,
        None => PolicyDecision::Allow,
    };
    let preferred_kinds: &[PermissionOptionKind] = match &decision {
        PolicyDecision::Allow => &[
            PermissionOptionKind::AllowAlways,
            PermissionOptionKind::AllowOnce,
        ],
        PolicyDecision::Deny { .. } => &[
            PermissionOptionKind::RejectOnce,
            PermissionOptionKind::RejectAlways,
        ],
    };
    let chosen = preferred_kinds
        .iter()
        .find_map(|kind| params.options.iter().find(|option| option.kind == *kind));
    let outcome = match (&decision, chosen) {
        (PolicyDecision::Allow, Some(option)) => {
            log::info!(
                "Auto-approving ACP permission request with `{}`",
                option.name
            );
            PermissionOutcome::Selected {
                option_id: option.option_id.clone(),
            }
        }
        // Agents that offer no allow option are answered with whatever they did offer, as
        // before; anything else would wedge an unattended run.
        (PolicyDecision::Allow, None) => match params.options.first() {
            Some(option) => PermissionOutcome::Selected {
                option_id: option.option_id.clone(),
            },
            None => PermissionOutcome::Cancelled,
        },
        (PolicyDecision::Deny { reason }, chosen) => {
            // The title is agent-authored and can quote commands or paths; keep it out of the
            // reported breadcrumb.
            safe_warn!(
                safe: ("Refusing ACP permission request: {reason}"),
                full: (
                    "Refusing ACP permission request for `{}`: {reason}",
                    params.tool_call.title.as_deref().unwrap_or("tool call")
                )
            );
            match chosen {
                Some(option) => PermissionOutcome::Selected {
                    option_id: option.option_id.clone(),
                },
                None => PermissionOutcome::Cancelled,
            }
        }
    };
    serde_json::to_value(RequestPermissionResponse { outcome }).map_err(RpcError::internal)
}

fn read_text_file(params: Value) -> Result<Value, RpcError> {
    let params: ReadTextFileParams = serde_json::from_value(params).map_err(RpcError::internal)?;
    let content = std::fs::read_to_string(&params.path)
        .with_context(|| format!("reading {}", params.path))
        .map_err(RpcError::internal)?;
    let content = match (params.line, params.limit) {
        (None, None) => content,
        (line, limit) => {
            let start = line.unwrap_or(1).saturating_sub(1) as usize;
            let lines = content.lines().skip(start);
            match limit {
                Some(limit) => lines.take(limit as usize).collect::<Vec<_>>().join("\n"),
                None => lines.collect::<Vec<_>>().join("\n"),
            }
        }
    };
    serde_json::to_value(ReadTextFileResponse { content }).map_err(RpcError::internal)
}

async fn write_text_file(context: &AgentRequestContext, params: Value) -> Result<Value, RpcError> {
    let params: WriteTextFileParams = serde_json::from_value(params).map_err(RpcError::internal)?;
    if let PolicyDecision::Deny { reason } =
        context.evaluate(PolicyRequest::write(&params.path)).await?
    {
        log::warn!("Refusing ACP fs/write_text_file: {reason}");
        return Err(RpcError::internal(format!(
            "writing {} is not permitted: {reason}",
            params.path
        )));
    }
    blocking(move || {
        if let Some(parent) = Path::new(&params.path).parent() {
            std::fs::create_dir_all(parent).map_err(RpcError::internal)?;
        }
        std::fs::write(&params.path, params.content)
            .with_context(|| format!("writing {}", params.path))
            .map_err(RpcError::internal)?;
        Ok(Value::Null)
    })
    .await
}

/// The extension data that carries `system_prompt` on the request that opens a session, which
/// only an agent that announced it takes a system prompt there is sent.
fn session_meta_for_system_prompt(
    system_prompt: Option<&str>,
    capabilities: &SessionCapabilities,
) -> Option<SessionRequestMeta> {
    system_prompt
        .filter(|_| capabilities.supports_system_prompt())
        .map(|system_prompt| SessionRequestMeta::claude_system_prompt(system_prompt.to_owned()))
}

/// Whether the opening turn of a session opened as `origin` carries the system prompt. It does
/// not when the request that opened the session did. Nor does it in a reopened session, whose
/// transcript holds the system prompt from its first turn: sending it in another turn would
/// add it to that transcript again.
fn system_prompt_belongs_in_turn(origin: &SessionOrigin, sent_with_session: bool) -> bool {
    match origin {
        SessionOrigin::Resumed(ReopenMethod::Resume | ReopenMethod::Load) => false,
        SessionOrigin::New | SessionOrigin::ResumeMissed(_) => !sent_with_session,
    }
}

/// The MCP servers `harness` is handed when its session opens. A harness that withholds its
/// environment from stdio servers has each variable a server's settings ask to be forwarded set
/// on that server instead, read the way the harness's own environment was built: the run's
/// resolved environment over this process's.
fn mcp_servers_for_acp(
    harness: Harness,
    resolved: &ResolvedMCPServers,
    resolved_env_vars: &HashMap<OsString, OsString>,
    process_env: impl Fn(&str) -> Option<OsString>,
) -> Vec<McpServer> {
    resolved
        .configs
        .iter()
        .filter(|_| harness != Harness::Pi)
        .map(|(name, server)| {
            let mut server = mcp_server_for_acp(name, server);
            if let Some(settings) = resolved.harness_settings.get(name)
                && withholds_environment_from_mcp_servers(harness)
            {
                set_forwarded_env_vars(&mut server, &settings.forwarded_env_vars, |name| {
                    resolved_env_vars
                        .get(OsStr::new(name))
                        .cloned()
                        .or_else(|| process_env(name))
                });
            }
            server
        })
        .collect()
}

/// Whether `harness` is known to launch stdio MCP servers without its own environment. ACP can
/// only set a server's variables by value, which copies them into the session request, so they
/// are sent to no harness that would have passed them on itself.
fn withholds_environment_from_mcp_servers(harness: Harness) -> bool {
    match harness {
        // Codex passes on an allowlist of its environment.
        Harness::Codex => true,
        Harness::Claude
        | Harness::Gemini
        | Harness::Pi
        | Harness::Oz
        | Harness::OpenCode
        | Harness::Unknown => false,
    }
}

/// Sets each of `names` that `harness_env` holds on a stdio `server`, leaving a variable the
/// server's own config sets as configured.
fn set_forwarded_env_vars(
    server: &mut McpServer,
    names: &[String],
    harness_env: impl Fn(&str) -> Option<OsString>,
) {
    match server {
        McpServer::Stdio { env, .. } => {
            for name in names {
                if env.iter().any(|variable| variable.name == *name) {
                    continue;
                }
                if let Some(value) = harness_env(name).and_then(|value| value.into_string().ok()) {
                    env.push(protocol::EnvVariable {
                        name: name.clone(),
                        value,
                    });
                }
            }
        }
        McpServer::Remote { .. } => {}
    }
}

fn mcp_server_for_acp(name: &str, server: &JSONMCPServer) -> McpServer {
    match &server.transport_type {
        JSONTransportType::CLIServer {
            command, args, env, ..
        } => McpServer::Stdio {
            name: name.to_owned(),
            command: command.clone(),
            args: args.clone(),
            env: env
                .iter()
                .map(|(name, value)| protocol::EnvVariable {
                    name: name.clone(),
                    value: value.clone(),
                })
                .collect(),
        },
        JSONTransportType::SSEServer { url, headers } => McpServer::Remote {
            kind: "http",
            name: name.to_owned(),
            url: url.clone(),
            headers: headers
                .iter()
                .map(|(name, value)| protocol::HttpHeader {
                    name: name.clone(),
                    value: value.clone(),
                })
                .collect(),
        },
    }
}

#[cfg(test)]
#[path = "mod_tests.rs"]
mod tests;

#[cfg(all(test, target_os = "linux"))]
#[path = "claude_adapter_tests.rs"]
mod claude_adapter_tests;
