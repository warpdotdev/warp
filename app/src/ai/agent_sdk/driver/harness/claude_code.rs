use std::collections::HashMap;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ai_types::AmbientAgentTaskId;
use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use cloud_object_models::{HarnessModelConfig, JSONMCPServer};
use parking_lot::Mutex;
use tempfile::NamedTempFile;
use uuid::Uuid;
pub(super) use warp_agent_sdk_harness::claude_config::{
    claude_auth_check_command, claude_runtime_error_patterns, gateway_config,
};
pub(crate) use warp_agent_sdk_harness::claude_config::{
    default_claude_sessions_to_manual_permission_mode, prepare_claude_environment_config,
    serialize_claude_mcp_config,
};
use warp_cli::agent::Harness;
use warp_harness_usage::api::HarnessSessionOrigin;
use warp_managed_secrets::ManagedSecretValue;
use warp_terminal::model::BlockId;
use warp_terminal::shell::{ShellType, shell_quote_arg};
use warpui::{ModelHandle, ModelSpawner};

use super::super::gateway::{GatewayLaunchConfig, ResolvedGateway};
use super::super::terminal::{CommandHandle, TerminalDriver};
use super::super::{AgentDriver, AgentDriverError};
use super::claude_transcript::{
    ClaudeResumeInfo, ClaudeTranscriptEnvelope, claude_config_dir, rehydrate_claude_transcript,
};
use super::claude_usage::capture_transcript_with_usage;
use super::harness_persistence::{
    HarnessPersistence, PersistenceOutcome, save_transcript_and_block,
};
use super::skill_dirs_publish::HarnessSupportSkills;
use super::transcript_persistence::{
    UploadedTranscriptUsage, capture_transcript_with_retry, upload_captured_transcript,
};
use super::{
    HarnessCleanupDisposition, HarnessRunner, ResolvedMCPServers, ResumePayload, SavePoint,
    ThirdPartyHarness, cli_agent_session_status, install_docs_url, write_temp_file,
};
use crate::ai::agent::BaseUserQuery;
use crate::ai::agent::api::ServerConversationToken;
use crate::ai::agent_sdk::setup_observability::{SetupClientEventReporter, SetupStep};
use crate::server::server_api::ServerApi;
use crate::server::server_api::harness_support::{HarnessSupportClient, HarnessSupportEnvAdapter};
use crate::terminal::CLIAgent;
use crate::terminal::model::session::ExecuteCommandOptions;
mod parent_bridge;
mod wake_driver;

#[cfg(test)]
use parent_bridge::{
    MESSAGE_BRIDGE_CONTEXT_PREAMBLE, MessageBridgeHookOutput, MessageBridgeMessageRecord,
    acknowledge_parent_bridge_hook_output, ensure_parent_bridge_state_dir,
    parent_bridge_char_count, parent_bridge_event_cursor_file, parent_bridge_hook_output_ack_file,
    parent_bridge_hook_output_file, parent_bridge_root, parent_bridge_staged_message_path,
    parent_bridge_surfaced_message_path, prepare_parent_bridge_hook_output,
    prime_parent_bridge_staged_for_self_managed_wake, read_parent_bridge_event_cursor,
    render_parent_bridge_message_block, stage_parent_bridge_message,
    write_parent_bridge_event_cursor,
};
use parent_bridge::{MessageBridge, MessageBridgeCleanupDisposition};
#[cfg(test)]
use shell_words::quote as shell_quote;
#[cfg(test)]
use wake_driver::{CLAUDE_WAKE_PROMPT_FILE_NAME, ClaudeWakeRemoteContext};
use warp_errors::report_error;

#[cfg(test)]
use super::super::OZ_MESSAGE_LISTENER_STATE_ROOT_ENV;

pub(crate) struct ClaudeHarness;
#[cfg_attr(not(target_family = "wasm"), async_trait)]
#[cfg_attr(target_family = "wasm", async_trait(?Send))]
impl ThirdPartyHarness for ClaudeHarness {
    fn harness(&self) -> Harness {
        Harness::Claude
    }

    fn cli_agent(&self) -> CLIAgent {
        CLIAgent::Claude
    }

    fn install_docs_url(&self) -> Option<&'static str> {
        install_docs_url(self.harness())
    }

    fn auth_check_command(&self) -> Option<String> {
        claude_auth_check_command()
    }

    fn runtime_error_patterns(&self) -> &'static [&'static str] {
        claude_runtime_error_patterns()
    }

    /// Fetch the Claude Code transcript for the current task's conversation and wrap it
    /// into a [`ResumePayload::Claude`]. Maps a server 404 to
    /// [`AgentDriverError::ConversationResumeStateMissing`] tagged as the `claude` harness
    /// so the user sees a resume-specific error rather than a generic load failure.
    async fn fetch_resume_payload(
        &self,
        conversation_id: &ServerConversationToken,
        harness_support_client: Arc<dyn HarnessSupportClient>,
    ) -> Result<Option<ResumePayload>, AgentDriverError> {
        let envelope: ClaudeTranscriptEnvelope =
            super::fetch_transcript_envelope("claude", conversation_id, harness_support_client)
                .await?;
        let session_id = envelope.uuid;
        Ok(Some(ResumePayload::Claude(ClaudeResumeInfo {
            conversation_id: conversation_id.clone(),
            session_id,
            envelope,
        })))
    }

    fn gateway_config(
        &self,
        gateway: &ResolvedGateway,
    ) -> Result<GatewayLaunchConfig, AgentDriverError> {
        gateway_config(gateway).map_err(AgentDriverError::ConfigBuildFailed)
    }

    fn build_runner(
        &self,
        prompt: &str,
        system_prompt: Option<&str>,
        resumption_prompt: Option<&str>,
        context: Option<&str>,
        _prompt_attribution: Option<&BaseUserQuery>,
        workspace_root: &Path,
        harness_working_dir: &Path,
        task_id: Option<AmbientAgentTaskId>,
        server_api: Arc<ServerApi>,
        terminal_driver: ModelHandle<TerminalDriver>,
        shell_type: ShellType,
        resume: Option<ResumePayload>,
        resolved_env_vars: &HashMap<OsString, OsString>,
        skill_dirs: &[PathBuf],
        factory_repository_contract: bool,
        _resolved_secrets: &HashMap<String, ManagedSecretValue>,
        resolved_mcp_servers: &ResolvedMCPServers,
        _third_party_harness_model_config: Option<&HarnessModelConfig>,
        gateway: Option<&ResolvedGateway>,
    ) -> Result<Box<dyn HarnessRunner>, AgentDriverError> {
        // Prepare the environment config files.
        prepare_claude_environment_config(
            workspace_root,
            harness_working_dir,
            resolved_env_vars,
            skill_dirs,
            factory_repository_contract,
            HarnessSupportSkills::Plugin,
            gateway,
        )
        .map_err(|error| AgentDriverError::HarnessConfigSetupFailed {
            harness: self.cli_agent().command_prefix().to_owned(),
            error,
        })?;

        // The ResumePayload shouldn't contain non-Claude information, error if it does.
        let claude_resume = resume.map(ClaudeResumeInfo::try_from).transpose()?;
        // Claude treats the user-turn message as immediate intent, so the resumption preamble
        // and server context are most reliable when prepended directly to the prompt that gets
        // piped into the CLI. Order: resumption_prompt → context → prompt
        let mut parts: Vec<&str> = Vec::new();
        if let Some(preamble) = resumption_prompt
            && !preamble.is_empty()
        {
            parts.push(preamble);
        }
        if let Some(ctx) = context
            && !ctx.is_empty()
        {
            parts.push(ctx);
        }
        parts.push(prompt);
        let owned_prompt = parts.join("\n\n");
        Ok(Box::new(ClaudeHarnessRunner::new(
            self.cli_agent().command_prefix(),
            &owned_prompt,
            system_prompt,
            harness_working_dir,
            task_id,
            server_api,
            terminal_driver,
            shell_type,
            claude_resume,
            &resolved_mcp_servers.configs,
        )?))
    }

    fn requires_verified_platform_plugin(&self) -> bool {
        true
    }
}

/// Format slug sent to the server when creating a Claude Code conversation.
const CLAUDE_CODE_FORMAT: &str = "claude_code_cli";
/// Command used to exit claude.
const CLAUDE_EXIT_COMMAND: &str = "/exit";

/// Build the shell command that launches the Claude CLI for a given session and
/// prompt file.
///
/// When `resuming` is true we pass `--resume <uuid>` so Claude picks up the
/// existing on-disk session; otherwise we pass `--session-id <uuid>` to pin a
/// fresh session to that id. If `system_prompt_path` is provided, the CLI is
/// told to append its contents to the base system prompt.
fn claude_command(
    cli_name: &str,
    session_id: &Uuid,
    prompt_path: &str,
    system_prompt_path: Option<&str>,
    mcp_config_path: Option<&str>,
    resuming: bool,
    shell_type: ShellType,
) -> String {
    let flag = if resuming { "--resume" } else { "--session-id" };
    let mut cmd = format!("{cli_name} {flag} {session_id} --dangerously-skip-permissions");
    if let Some(sp_path) = system_prompt_path {
        let _ = write!(
            cmd,
            " --append-system-prompt-file {}",
            shell_quote_arg(sp_path, shell_type)
        );
    }
    if let Some(mcp_path) = mcp_config_path {
        let _ = write!(
            cmd,
            " --mcp-config {}",
            shell_quote_arg(mcp_path, shell_type)
        );
    }
    let prompt_path = shell_quote_arg(prompt_path, shell_type);
    match shell_type {
        ShellType::PowerShell => format!(
            "& {{ $OutputEncoding = [System.Text.UTF8Encoding]::new($false); \
             Get-Content -LiteralPath {prompt_path} -Raw -Encoding UTF8 | {cmd} }}"
        ),
        ShellType::Bash | ShellType::Zsh | ShellType::Fish => {
            format!("{cmd} < {prompt_path}")
        }
    }
}

/// Runtime state of a [`ClaudeHarnessRunner`].
enum ClaudeRunnerState {
    /// Runner is built but [`HarnessRunner::start`] has not been called yet.
    Preexec,
    /// The harness command is running (or has finished).
    Running {
        conversation_id: ServerConversationToken,
        block_id: BlockId,
    },
}

struct ClaudeHarnessRunner {
    command: String,
    /// The CLI name used to invoke Claude Code.
    cli_name: String,
    /// Held so the temp file is cleaned up when the runner is dropped.
    _temp_prompt_file: NamedTempFile,
    /// Held so the system prompt temp file is cleaned up when the runner is dropped.
    _temp_system_prompt_file: Option<NamedTempFile>,
    /// Held so the MCP config temp file lives until the CLI exits.
    _temp_mcp_config_file: Option<NamedTempFile>,
    client: Arc<dyn HarnessSupportClient>,
    server_api: Arc<ServerApi>,
    terminal_driver: ModelHandle<TerminalDriver>,
    state: Mutex<ClaudeRunnerState>,
    persistence: HarnessPersistence,
    session_id: Uuid,
    harness_working_dir: PathBuf,
    parent_bridge: Option<MessageBridge>,
    /// Lazily cached output of `claude --version`.
    claude_version: Mutex<Option<String>>,
    /// When resuming an existing conversation, we pin the runner's server conversation id
    /// up front instead of calling `create_external_conversation` in [`HarnessRunner::start`].
    /// Subsequent saves overwrite the same GCS objects keyed by this id.
    preexisting_conversation_id: Option<ServerConversationToken>,
}

impl ClaudeHarnessRunner {
    #[allow(clippy::too_many_arguments)]
    fn new(
        cli_command: &str,
        prompt: &str,
        system_prompt: Option<&str>,
        harness_working_dir: &Path,
        task_id: Option<AmbientAgentTaskId>,
        server_api: Arc<ServerApi>,
        terminal_driver: ModelHandle<TerminalDriver>,
        shell_type: ShellType,
        resume: Option<ClaudeResumeInfo>,
        resolved_mcp_servers: &HashMap<String, JSONMCPServer>,
    ) -> Result<Self, AgentDriverError> {
        // Write the prompt to a temp file so we can feed it via stdin redirect,
        // avoiding shell-quoting issues with complex content (e.g. skill instructions).
        let temp_file = write_temp_file("oz_prompt_", prompt, ".txt")?;

        let (session_id, preexisting_conversation_id) = match resume {
            Some(ClaudeResumeInfo {
                conversation_id,
                session_id,
                mut envelope,
            }) => {
                rehydrate_claude_transcript(&mut envelope, harness_working_dir)
                    .map_err(AgentDriverError::ConfigBuildFailed)?;
                (session_id, Some(conversation_id))
            }
            None => (Uuid::new_v4(), None),
        };

        let temp_system_prompt_file = system_prompt
            .map(|sp| write_temp_file("oz_system_prompt_", sp, ".txt"))
            .transpose()?;

        let temp_mcp_config_file = (!resolved_mcp_servers.is_empty())
            .then(|| {
                let mcp_json = serialize_claude_mcp_config(resolved_mcp_servers)
                    .map_err(AgentDriverError::ConfigBuildFailed)?;
                write_temp_file("oz_mcp_config_", &mcp_json, ".json")
            })
            .transpose()?;

        let parent_bridge = task_id
            .map(|task_id| MessageBridge::new(task_id.to_string(), session_id))
            .transpose()
            .map_err(AgentDriverError::ConfigBuildFailed)?;
        let client: Arc<dyn HarnessSupportClient> = server_api.clone();
        let command = claude_command(
            cli_command,
            &session_id,
            &temp_file.path().display().to_string(),
            temp_system_prompt_file
                .as_ref()
                .map(|file| file.path().display().to_string())
                .as_deref(),
            temp_mcp_config_file
                .as_ref()
                .map(|file| file.path().display().to_string())
                .as_deref(),
            preexisting_conversation_id.is_some(),
            shell_type,
        );

        Ok(Self {
            command,
            cli_name: cli_command.to_string(),
            _temp_prompt_file: temp_file,
            _temp_system_prompt_file: temp_system_prompt_file,
            _temp_mcp_config_file: temp_mcp_config_file,
            client,
            server_api,
            terminal_driver,
            state: Mutex::new(ClaudeRunnerState::Preexec),
            persistence: {
                let persistence = HarnessPersistence::default();
                persistence.set_session_origin(if preexisting_conversation_id.is_some() {
                    HarnessSessionOrigin::Resumed
                } else {
                    HarnessSessionOrigin::Fresh
                });
                persistence
            },
            session_id,
            harness_working_dir: harness_working_dir.to_path_buf(),
            parent_bridge,
            claude_version: Mutex::new(None),
            preexisting_conversation_id,
        })
    }
}

impl ClaudeHarnessRunner {
    async fn handle_parent_bridge_session_update(&self) -> Result<()> {
        let Some(parent_bridge) = self.parent_bridge.as_ref() else {
            return Ok(());
        };
        parent_bridge
            .handle_session_update(self.server_api.clone())
            .await
    }

    async fn flush_parent_bridge_acks(&self) -> Result<()> {
        let Some(parent_bridge) = self.parent_bridge.as_ref() else {
            return Ok(());
        };
        parent_bridge.flush_acks(self.server_api.clone()).await
    }
    /// Return the cached Claude Code version, or resolve it by running
    /// `<cli_name> --version`.
    async fn resolve_claude_version(
        &self,
        foreground: &ModelSpawner<AgentDriver>,
    ) -> Option<String> {
        if let Some(cached) = self.claude_version.lock().clone() {
            return Some(cached);
        }

        let terminal_driver = self.terminal_driver.clone();
        let session = foreground
            .spawn(move |_, ctx| {
                let tv = terminal_driver.as_ref(ctx).terminal_view().as_ref(ctx);
                tv.active_session().as_ref(ctx).session(ctx)
            })
            .await
            .ok()?;
        let session = session?;

        let cli_name = &self.cli_name;
        let output = session
            .execute_command(
                &format!("{cli_name} --version"),
                None,
                None,
                ExecuteCommandOptions::default(),
            )
            .await
            .ok()?;

        let version = output.to_string().ok()?.trim().to_string();
        if version.is_empty() {
            return None;
        }

        *self.claude_version.lock() = Some(version.clone());
        Some(version)
    }

    async fn start_parent_bridge(&self, foreground: &ModelSpawner<AgentDriver>) -> Result<()> {
        let Some(parent_bridge) = self.parent_bridge.as_ref() else {
            return Ok(());
        };
        parent_bridge
            .start(foreground, self.server_api.clone())
            .await
    }

    async fn should_preserve_parent_bridge(
        &self,
        cleanup_disposition: HarnessCleanupDisposition,
        foreground: &ModelSpawner<AgentDriver>,
    ) -> bool {
        if !matches!(
            cleanup_disposition,
            HarnessCleanupDisposition::PreserveResumptionStateIfSupported
        ) {
            return false;
        }

        !matches!(
            cli_agent_session_status(&self.terminal_driver, foreground).await,
            Some(crate::terminal::cli_agent_sessions::CLIAgentSessionStatus::Blocked { .. })
                | Some(crate::terminal::cli_agent_sessions::CLIAgentSessionStatus::InProgress)
                | Some(crate::terminal::cli_agent_sessions::CLIAgentSessionStatus::Failed { .. })
        )
    }

    fn cleanup_parent_bridge(&self, preserve_state: bool) -> Result<()> {
        if let Some(parent_bridge) = self.parent_bridge.as_ref() {
            let cleanup_disposition = if preserve_state {
                MessageBridgeCleanupDisposition::PreserveState
            } else {
                MessageBridgeCleanupDisposition::RemoveState
            };
            parent_bridge.cleanup(cleanup_disposition)?;
        }
        Ok(())
    }
}

#[cfg_attr(not(target_family = "wasm"), async_trait)]
#[cfg_attr(target_family = "wasm", async_trait(?Send))]
impl HarnessRunner for ClaudeHarnessRunner {
    fn harness_name(&self) -> &str {
        &self.cli_name
    }

    async fn start(
        &self,
        foreground: &ModelSpawner<AgentDriver>,
        setup_events: &SetupClientEventReporter,
    ) -> Result<CommandHandle, AgentDriverError> {
        // When resuming, we already have a server conversation id from the prior run.
        // Otherwise create a fresh external conversation record for this run.
        // TODO(REMOTE-1149): `create_external_conversation` currently won't work for local CLI
        // runs. We should either support it or have a fallback.
        let conversation_id = match &self.preexisting_conversation_id {
            Some(id) => {
                log::info!("Resuming external conversation {id}");
                id.clone()
            }
            None => {
                let id = setup_events
                    .record_result(SetupStep::ThirdPartyHarnessExternalConversation, async {
                        self.client
                            .create_external_conversation(CLAUDE_CODE_FORMAT, Harness::Claude)
                            .await
                            .map_err(|e| {
                                report_error!(&e);
                                AgentDriverError::ConfigBuildFailed(e)
                            })
                    })
                    .await?;
                log::info!("Created external conversation {id}");
                id
            }
        };
        log::info!("Claude harness startup: stage=message_bridge event=started");
        setup_events
            .record_result(SetupStep::ClaudeMessageBridge, async {
                self.start_parent_bridge(foreground)
                    .await
                    .map_err(AgentDriverError::ConfigBuildFailed)
            })
            .await?;
        log::info!("Claude harness startup: stage=message_bridge event=completed");

        let command = self.command.clone();
        let terminal_driver = self.terminal_driver.clone();
        log::info!("Claude harness startup: stage=command_start event=started");
        let command_handle = setup_events
            .record_result(SetupStep::ClaudeCommandStart, async {
                let command_handle = match foreground
                    .spawn(move |_, ctx| {
                        terminal_driver
                            .update(ctx, |driver, ctx| driver.execute_command(&command, ctx))
                    })
                    .await??
                    .await
                {
                    Ok(command_handle) => command_handle,
                    Err(err) => {
                        self.cleanup_parent_bridge(false)
                            .map_err(AgentDriverError::ConfigBuildFailed)?;
                        return Err(err);
                    }
                };
                Ok(command_handle)
            })
            .await?;
        log::info!("Claude harness startup: stage=command_start event=completed");

        // Only store conversation info once the CLI command has started.
        *self.state.lock() = ClaudeRunnerState::Running {
            conversation_id,
            block_id: command_handle.block_id().clone(),
        };

        Ok(command_handle)
    }

    async fn exit(&self, foreground: &ModelSpawner<AgentDriver>) -> Result<()> {
        log::info!("Sending /exit to Claude Code CLI");
        let terminal_driver = self.terminal_driver.clone();
        foreground
            .spawn(move |_, ctx| {
                terminal_driver.update(ctx, |driver, ctx| {
                    driver.send_text_to_cli(CLAUDE_EXIT_COMMAND.to_string(), ctx);
                });
            })
            .await
            .map_err(|_| anyhow::anyhow!("Agent driver dropped while sending /exit"))
    }

    async fn exit_followup(&self, foreground: &ModelSpawner<AgentDriver>) -> Result<()> {
        // Claude Code opens a numbered confirmation when background work
        // (e.g. a `run_in_background` shell or subagent) is still
        // registered:
        //
        //   Background work is running
        //   The following will stop when you exit:
        //     shell · sleep 620
        //   ❯ 1. Exit anyway
        //     2. Move to background and exit
        //     3. Stay
        //
        // "Exit anyway" is the default-highlighted option, so a bare Enter
        // selects it without needing to write the digit. This is sent
        // unconditionally, shortly after `/exit`, without waiting to see
        // whether the dialog actually appeared: if there's no dialog this is
        // a no-op Enter. If a future Claude Code version changes the default
        // selection, this would need to send the digit explicitly instead.
        log::info!("Sending exit confirmation follow-up (Enter) to Claude Code CLI");
        let terminal_driver = self.terminal_driver.clone();
        foreground
            .spawn(move |_, ctx| {
                terminal_driver.update(ctx, |driver, ctx| {
                    driver.send_bare_enter_to_cli(ctx);
                });
            })
            .await
            .map_err(|_| anyhow::anyhow!("Agent driver dropped while sending exit follow-up"))
    }

    async fn handle_session_update(&self, _foreground: &ModelSpawner<AgentDriver>) -> Result<()> {
        self.handle_parent_bridge_session_update().await
    }
    fn persistence(&self) -> &HarnessPersistence {
        &self.persistence
    }

    async fn save_conversation(
        &self,
        save_point: SavePoint,
        foreground: &ModelSpawner<AgentDriver>,
    ) -> PersistenceOutcome {
        if matches!(save_point, SavePoint::Periodic)
            && !super::has_running_cli_agent(&self.terminal_driver, foreground).await
        {
            log::debug!("Will not save conversation, Claude Code not in progress");
            return PersistenceOutcome::skipped();
        }

        let (conversation_id, block_id) = match &*self.state.lock() {
            ClaudeRunnerState::Preexec => {
                log::warn!("save_conversation called before start");
                return if matches!(save_point, SavePoint::Final) {
                    PersistenceOutcome::failed(anyhow!(
                        "Cannot finalize Claude Code persistence before the harness starts"
                    ))
                } else {
                    PersistenceOutcome::skipped()
                };
            }
            ClaudeRunnerState::Running {
                conversation_id,
                block_id,
            } => (conversation_id.clone(), block_id.clone()),
        };

        let claude_version = self.resolve_claude_version(foreground).await;

        let client = self.client.clone();
        let session_id = self.session_id;
        let harness_working_dir = &self.harness_working_dir;
        let require_main_transcript = matches!(save_point, SavePoint::Final);

        save_transcript_and_block(
            capture_and_upload_transcript(
                client.clone(),
                &conversation_id,
                session_id,
                harness_working_dir,
                claude_version,
                require_main_transcript,
                &self.persistence,
            ),
            super::upload_current_block_snapshot(
                foreground,
                &self.terminal_driver,
                client.as_ref(),
                &conversation_id,
                block_id,
            ),
        )
        .await
    }
    async fn cleanup(
        &self,
        cleanup_disposition: HarnessCleanupDisposition,
        foreground: &ModelSpawner<AgentDriver>,
    ) -> Result<()> {
        self.flush_parent_bridge_acks().await?;
        let preserve_state = self
            .should_preserve_parent_bridge(cleanup_disposition, foreground)
            .await;
        self.cleanup_parent_bridge(preserve_state)
    }
}

/// Capture and persist the Claude Code session transcript.
async fn capture_and_upload_transcript(
    client: Arc<dyn HarnessSupportClient>,
    conversation_id: &ServerConversationToken,
    session_id: Uuid,
    harness_working_dir: &Path,
    claude_version: Option<String>,
    require_main_transcript: bool,
    persistence: &HarnessPersistence,
) -> Result<UploadedTranscriptUsage> {
    log::info!("Uploading Claude Code transcript to conversation {conversation_id}");

    let config_dir = claude_config_dir().context("Failed to resolve Claude config dir")?;
    let harness_working_dir = harness_working_dir.to_path_buf();
    let capture = capture_transcript_with_retry(persistence.is_reporting_enabled(), || {
        let identity = persistence.begin_capture();
        let harness_working_dir = harness_working_dir.clone();
        let config_dir = config_dir.clone();
        let claude_version = claude_version.clone();
        async move {
            tokio::task::spawn_blocking(move || {
                capture_transcript_with_usage(
                    session_id,
                    &harness_working_dir,
                    &config_dir,
                    claude_version,
                    require_main_transcript,
                    identity,
                )
            })
            .await
            .context("Native transcript capture task failed")?
            .map(Some)
        }
    })
    .await?
    .context("Claude transcript capture returned no data")?;
    let adapter = HarnessSupportEnvAdapter(client);
    upload_captured_transcript(&adapter, conversation_id, capture).await
}

#[cfg(test)]
#[path = "claude_code_tests.rs"]
mod tests;
