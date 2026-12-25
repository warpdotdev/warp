use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use ai_types::AmbientAgentTaskId;
use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use cloud_object_models::HarnessModelConfig;
use parking_lot::Mutex;
use tempfile::NamedTempFile;
use uuid::Uuid;
pub(super) use warp_agent_sdk_harness::codex_config::{
    codex_auth_check_command, codex_command, codex_config_overrides, codex_runtime_error_patterns,
    gateway_config, prepare_codex_environment_config, publish_skills_for_codex,
};
use warp_cli::agent::{Harness, HarnessTransport};
use warp_errors::report_error;
use warp_features::FeatureFlag;
use warp_harness_usage::api::HarnessSessionOrigin;
use warp_managed_secrets::ManagedSecretValue;
use warp_terminal::model::BlockId;
use warp_terminal::shell::ShellType;
use warpui::{ModelHandle, ModelSpawner, SingletonEntity};

use super::super::gateway::ResolvedGateway;
use super::super::terminal::{CommandHandle, TerminalDriver};
use super::super::{AgentDriver, AgentDriverError};
use super::codex_transcript::{
    CodexResumeInfo, CodexTranscriptEnvelope, codex_sessions_root, find_session_file,
    rehydrate_codex_transcript,
};
use super::codex_usage::capture_transcript_with_usage;
use super::harness_persistence::{
    HarnessPersistence, PersistenceOutcome, save_transcript_and_block,
};
use super::skill_dirs_publish::HarnessSupportSkills;
use super::transcript_persistence::{
    UploadedTranscriptUsage, capture_transcript_with_retry, upload_captured_transcript,
};
use super::{
    HarnessRunner, ResolvedMCPServers, ResumePayload, SavePoint, ThirdPartyHarness,
    install_docs_url, write_temp_file,
};
use crate::ai::agent::BaseUserQuery;
use crate::ai::agent::api::ServerConversationToken;
use crate::ai::agent_sdk::setup_observability::{SetupClientEventReporter, SetupStep};
use crate::server::server_api::ServerApi;
use crate::server::server_api::harness_support::{HarnessSupportClient, HarnessSupportEnvAdapter};
use crate::terminal::CLIAgent;
use crate::terminal::cli_agent_sessions::CLIAgentSessionsModel;

pub(crate) struct CodexHarness;

/// Format slug sent to the server when creating a Codex conversation.
const CODEX_CLI_FORMAT: &str = "codex_cli";
/// Slash command Codex's TUI recognises as a graceful shutdown.
const CODEX_EXIT_COMMAND: &str = "/exit";

#[cfg_attr(not(target_family = "wasm"), async_trait)]
#[cfg_attr(target_family = "wasm", async_trait(?Send))]
impl ThirdPartyHarness for CodexHarness {
    fn harness(&self) -> Harness {
        Harness::Codex
    }

    fn cli_agent(&self) -> CLIAgent {
        CLIAgent::Codex
    }

    fn install_docs_url(&self) -> Option<&'static str> {
        install_docs_url(self.harness())
    }

    fn auth_check_command(&self) -> Option<String> {
        codex_auth_check_command()
    }

    fn runtime_error_patterns(&self) -> &'static [&'static str] {
        codex_runtime_error_patterns()
    }

    fn requires_verified_platform_plugin(&self) -> bool {
        FeatureFlag::CodexPlugin.is_enabled()
    }

    /// Fetch the codex transcript for the current task's conversation and wrap it into a
    /// [`ResumePayload::Codex`].
    async fn fetch_resume_payload(
        &self,
        conversation_id: &ServerConversationToken,
        harness_support_client: Arc<dyn HarnessSupportClient>,
    ) -> Result<Option<ResumePayload>, AgentDriverError> {
        let envelope: CodexTranscriptEnvelope =
            super::fetch_transcript_envelope("codex", conversation_id, harness_support_client)
                .await?;
        let session_id = envelope.session_id;
        Ok(Some(ResumePayload::Codex(CodexResumeInfo {
            conversation_id: conversation_id.clone(),
            session_id,
            envelope,
        })))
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
        _task_id: Option<AmbientAgentTaskId>,
        server_api: Arc<ServerApi>,
        terminal_driver: ModelHandle<TerminalDriver>,
        shell_type: ShellType,
        resume: Option<ResumePayload>,
        resolved_env_vars: &HashMap<OsString, OsString>,
        skill_dirs: &[PathBuf],
        factory_repository_contract: bool,
        resolved_secrets: &HashMap<String, ManagedSecretValue>,
        resolved_mcp_servers: &ResolvedMCPServers,
        third_party_harness_model_config: Option<&HarnessModelConfig>,
        gateway: Option<&ResolvedGateway>,
    ) -> Result<Box<dyn HarnessRunner>, AgentDriverError> {
        // Prepare the environment config files.
        prepare_codex_environment_config(
            harness_working_dir,
            system_prompt,
            resolved_env_vars,
            resolved_secrets,
            resolved_mcp_servers,
            third_party_harness_model_config,
            gateway,
            HarnessTransport::Pty,
        )
        .map_err(|error| AgentDriverError::HarnessConfigSetupFailed {
            harness: self.cli_agent().command_prefix().to_owned(),
            error,
        })?;
        publish_skills_for_codex(
            workspace_root,
            harness_working_dir,
            skill_dirs,
            factory_repository_contract,
            HarnessSupportSkills::Plugin,
        )
        .map_err(|error| AgentDriverError::HarnessConfigSetupFailed {
            harness: self.cli_agent().command_prefix().to_owned(),
            error,
        })?;

        // The ResumePayload shouldn't contain non-Codex information, error if it does.
        let codex_resume = resume.map(CodexResumeInfo::try_from).transpose()?;

        // Mirror Claude harness behavior: prepend the resumption preamble and server context
        // to the user-turn prompt so codex treats it as immediate intent.
        // Order: resumption_prompt → context → prompt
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
        let client: Arc<dyn HarnessSupportClient> = server_api;
        Ok(Box::new(CodexHarnessRunner::new(
            self.cli_agent().command_prefix(),
            &codex_config_overrides(resolved_mcp_servers),
            &owned_prompt,
            system_prompt,
            harness_working_dir,
            client,
            terminal_driver,
            shell_type,
            codex_resume,
        )?))
    }
}

/// Build the shell command that launches the Codex TUI.
///
/// `--dangerously-bypass-approvals-and-sandbox` disables both the sandbox and approval
/// prompts so the agent can run autonomously.
/// `--dangerously-bypass-hook-trust` allows the orchestration plugin hooks installed by
/// Warp to run without a manual hook review in unattended driver sessions. Driver setup
/// verifies the Codex platform plugin before launching commands with this flag.
/// `config_overrides` are passed as `-c` options.
/// `Some(session_id)` indicates that we want to resume that prior session. Unlike claude,
/// codex does not support assigning a session_id to a new conversation.
enum CodexRunnerState {
    Preexec,
    Running {
        conversation_id: ServerConversationToken,
        block_id: BlockId,
    },
}

struct CodexHarnessRunner {
    command: String,
    cli_name: String,
    /// Held so the temp file is cleaned up when the runner is dropped.
    _temp_prompt_file: NamedTempFile,
    client: Arc<dyn HarnessSupportClient>,
    terminal_driver: ModelHandle<TerminalDriver>,
    state: Mutex<CodexRunnerState>,
    persistence: HarnessPersistence,
    /// Codex session UUID. Populated lazily by [`HarnessRunner::handle_session_update`]
    /// once the codex hooks emit `SessionStart`. Set once (using `OnceLock`).
    session_id: OnceLock<Uuid>,
    /// Path to the codex session rollout JSONL file. Populated by the first
    /// successful [`find_session_file`] walk so that subsequent saves skip the YYYY/MM/DD
    /// directory walk and read the JSONL file directly.
    transcript_path: OnceLock<PathBuf>,
    /// Optionally supply an existing conversation ID.
    preexisting_conversation_id: Option<ServerConversationToken>,
}

impl CodexHarnessRunner {
    #[allow(clippy::too_many_arguments)]
    fn new(
        cli_command: &str,
        config_overrides: &[String],
        prompt: &str,
        _system_prompt: Option<&str>,
        harness_working_dir: &Path,
        client: Arc<dyn HarnessSupportClient>,
        terminal_driver: ModelHandle<TerminalDriver>,
        shell_type: ShellType,
        resume: Option<CodexResumeInfo>,
    ) -> Result<Self, AgentDriverError> {
        let temp_file = write_temp_file("oz_prompt_", prompt, ".txt")?;

        let (session_id, preexisting_conversation_id, transcript_path) = match resume {
            Some(CodexResumeInfo {
                conversation_id,
                session_id,
                mut envelope,
            }) => {
                let continuation = rehydrate_codex_transcript(&mut envelope, harness_working_dir)
                    .map_err(AgentDriverError::ConfigBuildFailed)?;
                (
                    Some(session_id),
                    Some(conversation_id),
                    Some(continuation.transcript_path),
                )
            }
            None => (None, None, None),
        };

        let command = codex_command(
            cli_command,
            config_overrides,
            session_id.as_ref(),
            &temp_file.path().display().to_string(),
            shell_type,
        );

        let session_id_cell: OnceLock<Uuid> = OnceLock::new();
        if let Some(id) = session_id {
            let _ = session_id_cell.set(id);
        }
        let transcript_path_cell: OnceLock<PathBuf> = OnceLock::new();
        if let Some(p) = transcript_path {
            let _ = transcript_path_cell.set(p);
        }

        Ok(Self {
            command,
            cli_name: cli_command.to_string(),
            _temp_prompt_file: temp_file,
            client,
            terminal_driver,
            state: Mutex::new(CodexRunnerState::Preexec),
            persistence: {
                let persistence = HarnessPersistence::default();
                persistence.set_session_origin(if preexisting_conversation_id.is_some() {
                    HarnessSessionOrigin::Resumed
                } else {
                    HarnessSessionOrigin::Fresh
                });
                persistence
            },
            session_id: session_id_cell,
            transcript_path: transcript_path_cell,
            preexisting_conversation_id,
        })
    }

    /// Resolve and cache the current rollout path when Codex has created it.
    async fn resolve_transcript_path(&self) -> Result<Option<PathBuf>> {
        if let Some(cached) = self.transcript_path.get() {
            return Ok(Some(cached.clone()));
        }
        let Some(session_id) = self.session_id.get().copied() else {
            return Ok(None);
        };
        let root = codex_sessions_root().context("Failed to resolve Codex sessions root")?;
        let resolved = tokio::task::spawn_blocking(move || find_session_file(&root, session_id))
            .await
            .context("Codex transcript discovery task failed")?;
        if let Some(resolved) = &resolved {
            let _ = self.transcript_path.set(resolved.clone());
        }
        Ok(resolved)
    }

    /// Capture and persist the Codex rollout when its session and path are available.
    async fn capture_and_upload_transcript(
        &self,
        client: Arc<dyn HarnessSupportClient>,
        conversation_id: &ServerConversationToken,
        is_final: bool,
        foreground: &ModelSpawner<AgentDriver>,
    ) -> Result<UploadedTranscriptUsage> {
        let capture =
            capture_transcript_with_retry(self.persistence.is_reporting_enabled(), || async {
                self.handle_session_update(foreground).await?;
                let Some(session_id) = self.session_id.get().copied() else {
                    return Ok(None);
                };
                let Some(transcript_path) = self.resolve_transcript_path().await? else {
                    return Ok(None);
                };
                let identity = self.persistence.begin_capture();
                tokio::task::spawn_blocking(move || {
                    capture_transcript_with_usage(session_id, &transcript_path, is_final, identity)
                })
                .await
                .context("Native transcript capture task failed")?
                .map(Some)
            })
            .await?;
        let Some(capture) = capture else {
            if is_final {
                log::warn!(
                    "Codex session or rollout still unavailable at final save; \
                     transcript was never uploaded"
                );
            } else {
                log::debug!("Codex session or rollout not yet available");
            }
            return Ok(UploadedTranscriptUsage::empty());
        };
        log::info!("Uploading Codex transcript to conversation {conversation_id}");
        let adapter = HarnessSupportEnvAdapter(client);
        upload_captured_transcript(&adapter, conversation_id, capture).await
    }
}

#[cfg_attr(not(target_family = "wasm"), async_trait)]
#[cfg_attr(target_family = "wasm", async_trait(?Send))]
impl HarnessRunner for CodexHarnessRunner {
    fn harness_name(&self) -> &str {
        &self.cli_name
    }

    async fn start(
        &self,
        foreground: &ModelSpawner<AgentDriver>,
        setup_events: &SetupClientEventReporter,
    ) -> Result<CommandHandle, AgentDriverError> {
        // Resume runs reuse the prior server conversation id; fresh runs mint a new one.
        let conversation_id = match &self.preexisting_conversation_id {
            Some(id) => {
                log::info!("Resuming external conversation {id}");
                id.clone()
            }
            None => {
                let id = setup_events
                    .record_result(SetupStep::ThirdPartyHarnessExternalConversation, async {
                        self.client
                            .create_external_conversation(CODEX_CLI_FORMAT, Harness::Codex)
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

        let command = self.command.clone();
        let terminal_driver = self.terminal_driver.clone();
        let command_handle = foreground
            .spawn(move |_, ctx| {
                terminal_driver.update(ctx, |driver, ctx| driver.execute_command(&command, ctx))
            })
            .await??
            .await?;

        *self.state.lock() = CodexRunnerState::Running {
            conversation_id,
            block_id: command_handle.block_id().clone(),
        };

        Ok(command_handle)
    }

    async fn exit(&self, foreground: &ModelSpawner<AgentDriver>) -> Result<()> {
        log::info!("Sending /exit to Codex CLI");
        let terminal_driver = self.terminal_driver.clone();
        foreground
            .spawn(move |_, ctx| {
                terminal_driver.update(ctx, |driver, ctx| {
                    driver.send_text_to_cli(CODEX_EXIT_COMMAND.to_string(), ctx);
                });
            })
            .await
            .map_err(|_| anyhow::anyhow!("Agent driver dropped while sending /exit"))
    }

    async fn exit_followup(&self, foreground: &ModelSpawner<AgentDriver>) -> Result<()> {
        // Retry with a bare Enter shortly after `/exit`, in case the first
        // write was dropped (e.g. the block was transiently under agent
        // control) or Codex is sitting at a confirmation prompt. No
        // numbered confirmation dialog analogous to Claude's has been
        // observed for Codex; this is a blind retry, not a targeted dismissal.
        log::info!("Sending exit follow-up (Enter) to Codex CLI");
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

    /// Capture the codex session ID from the `SessionStart` event picked up by the `CLIAgentSessionsModel`.
    ///
    /// Relies on codex hooks being set up to emit this event correctly.
    async fn handle_session_update(&self, foreground: &ModelSpawner<AgentDriver>) -> Result<()> {
        if self.session_id.get().is_some() {
            return Ok(());
        }
        let terminal_driver = self.terminal_driver.clone();
        let session_id_str = foreground
            .spawn(move |_, ctx| {
                let terminal_view_id = terminal_driver.as_ref(ctx).terminal_view().id();
                CLIAgentSessionsModel::handle(ctx)
                    .as_ref(ctx)
                    .session(terminal_view_id)
                    .and_then(|s| s.session_context.session_id.clone())
            })
            .await
            .ok()
            .flatten();
        let Some(session_id_str) = session_id_str else {
            return Ok(());
        };
        match Uuid::parse_str(&session_id_str) {
            Ok(uuid) => {
                log::info!("Captured codex session id {uuid}");
                let _ = self.session_id.set(uuid);
            }
            Err(e) => log::warn!("Failed to parse codex session id '{session_id_str}': {e}"),
        }
        Ok(())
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
            log::debug!("Will not save conversation, Codex not in progress");
            return PersistenceOutcome::skipped();
        }

        let (conversation_id, block_id) = match &*self.state.lock() {
            CodexRunnerState::Preexec => {
                log::warn!("save_conversation called before start");
                return if matches!(save_point, SavePoint::Final) {
                    PersistenceOutcome::failed(anyhow!(
                        "Cannot finalize Codex persistence before the harness starts"
                    ))
                } else {
                    PersistenceOutcome::skipped()
                };
            }
            CodexRunnerState::Running {
                conversation_id,
                block_id,
            } => (conversation_id.clone(), block_id.clone()),
        };

        let client = self.client.clone();

        let is_final = matches!(save_point, SavePoint::Final);
        save_transcript_and_block(
            self.capture_and_upload_transcript(
                client.clone(),
                &conversation_id,
                is_final,
                foreground,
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
}
