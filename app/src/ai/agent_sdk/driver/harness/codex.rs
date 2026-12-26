use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use ai_types::AmbientAgentTaskId;
use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use cloud_object_models::{HarnessModelConfig, JSONMCPServer, JSONTransportType};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use shell_words::quote as shell_quote;
use tempfile::NamedTempFile;
use uuid::Uuid;
use warp_cli::agent::{Harness, HarnessTransport};
use warp_core::safe_info;
use warp_errors::report_error;
use warp_features::FeatureFlag;
use warp_harness_usage::api::HarnessSessionOrigin;
use warp_managed_secrets::ManagedSecretValue;
use warp_terminal::model::BlockId;
use warp_terminal::shell::{ShellType, shell_quote_arg};
use warpui::{ModelHandle, ModelSpawner, SingletonEntity};

use super::super::gateway::{GatewayLaunchConfig, GatewayProtocol, ResolvedGateway};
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
use super::json_utils::read_json_file_or_default;
use super::skill_dirs_publish::HarnessSupportSkills;
use super::transcript_persistence::{
    UploadedTranscriptUsage, capture_transcript_with_retry, upload_captured_transcript,
};
use super::{
    HarnessMcpSettings, HarnessRunner, ResolvedMCPServers, ResumePayload, SavePoint,
    ThirdPartyHarness, install_docs_url, write_temp_file,
};
use crate::ai::agent::BaseUserQuery;
use crate::ai::agent::api::ServerConversationToken;
use crate::ai::agent_sdk::setup_observability::{SetupClientEventReporter, SetupStep};
use crate::server::server_api::ServerApi;
use crate::server::server_api::harness_support::HarnessSupportClient;
use crate::terminal::CLIAgent;
use crate::terminal::cli_agent_sessions::CLIAgentSessionsModel;

pub(crate) struct CodexHarness;

/// Format slug sent to the server when creating a Codex conversation.
const CODEX_CLI_FORMAT: &str = "codex_cli";
/// Slash command Codex's TUI recognises as a graceful shutdown.
const CODEX_EXIT_COMMAND: &str = "/exit";
/// Allow the Warp-installed Codex plugin hooks to run in vetted driver sessions
/// without requiring an unattended `/hooks` review step.
const CODEX_BYPASS_HOOK_TRUST_FLAG: &str = "--dangerously-bypass-hook-trust";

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
        let cli = self.cli_agent().command_prefix();
        Some(format!("{cli} login status"))
    }

    fn runtime_error_patterns(&self) -> &'static [&'static str] {
        &[
            // Quota / billing.
            "Quota exceeded. Check your plan and billing details.",
            "You've hit your usage limit",
            // Upstream HTTP failures Codex surfaces verbatim. The 401 form
            // matches invalid-API-key and wrong-endpoint variants.
            "unexpected status 401",
            "Incorrect API key provided",
            "invalid API key",
            // Region/endpoint block (Anthropic-style global vs US-only
            // routing surfaced through Codex's upstream client).
            "Access blocked by Cloudflare",
            // OAuth refresh failures — all five Codex variants share this
            // substring (see upstream session/token messages).
            "could not be refreshed",
            // Generically check for invalid request errors.
            // Keep this last so more specific patterns can be matched first.
            "\"type\": \"invalid_request_error\"",
        ]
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
        let overrides = codex_config_overrides(resolved_mcp_servers, gateway)
            .map_err(AgentDriverError::ConfigBuildFailed)?;
        Ok(Box::new(CodexHarnessRunner::new(
            self.cli_agent().command_prefix(),
            &overrides,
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
fn codex_command(
    cli_name: &str,
    config_overrides: &[String],
    session_id: Option<&Uuid>,
    prompt_path: &str,
    shell_type: ShellType,
) -> String {
    let overrides: String = config_overrides
        .iter()
        .map(|config_override| format!("-c {} ", shell_quote(config_override)))
        .collect();
    let prompt = match shell_type {
        ShellType::PowerShell => format!(
            "\"$(Get-Content -LiteralPath {} -Raw -Encoding UTF8)\"",
            shell_quote_arg(prompt_path, shell_type)
        ),
        ShellType::Bash | ShellType::Zsh | ShellType::Fish => {
            format!("\"$(cat '{prompt_path}')\"")
        }
    };
    match session_id {
        Some(session_id) => format!(
            "{cli_name} resume {overrides}--dangerously-bypass-approvals-and-sandbox {CODEX_BYPASS_HOOK_TRUST_FLAG} {session_id} \
             {prompt}"
        ),
        None => {
            format!(
                "{cli_name} {overrides}--dangerously-bypass-approvals-and-sandbox {CODEX_BYPASS_HOOK_TRUST_FLAG} {prompt}"
            )
        }
    }
}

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
        client: &dyn HarnessSupportClient,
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
        upload_captured_transcript(client, conversation_id, capture).await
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

        let client = self.client.as_ref();

        let is_final = matches!(save_point, SavePoint::Final);
        save_transcript_and_block(
            self.capture_and_upload_transcript(client, &conversation_id, is_final, foreground),
            super::upload_current_block_snapshot(
                foreground,
                &self.terminal_driver,
                client,
                &conversation_id,
                block_id,
            ),
        )
        .await
    }
}

const CODEX_CONFIG_DIR: &str = ".codex";
const CODEX_HOME_ENV: &str = "CODEX_HOME";
const CODEX_AGENTS_OVERRIDE_FILE_NAME: &str = "AGENTS.override.md";
const CODEX_AUTH_FILE_NAME: &str = "auth.json";
const CODEX_CONFIG_TOML_FILE_NAME: &str = "config.toml";
const CODEX_MODEL_CATALOG_KEY: &str = "model_catalog_json";
// A matching catalog entry suppresses Codex's fallback instructions. Preserve its 0.172.0 template.
const CODEX_FALLBACK_PROMPT: &str = include_str!("codex_fallback_prompt.txt");
const OPENAI_API_KEY_ENV: &str = "OPENAI_API_KEY";
const CODEX_AUTH_MODE_API_KEY: &str = "apikey";
/// Lowercase string Codex's `TrustLevel` enum serializes to (codex
/// `protocol/src/config_types.rs::TrustLevel`).
const CODEX_TRUST_LEVEL_TRUSTED: &str = "trusted";
/// Top-level config key codex reads to override the built-in `openai` provider's base URL
/// (codex `core/src/config/mod.rs`).
const CODEX_OPENAI_BASE_URL_KEY: &str = "openai_base_url";
const CODEX_CHECK_FOR_UPDATE_ON_STARTUP_KEY: &str = "check_for_update_on_startup";
const CODEX_MCP_SERVERS_KEY: &str = "mcp_servers";
const CODEX_MODEL_KEY: &str = "model";
const CODEX_MODEL_REASONING_EFFORT_KEY: &str = "model_reasoning_effort";
/// Target model for the `[notice.model_migrations]` table that suppresses Codex's
/// "choose a newer model" upgrade prompt at session launch. We stamp this for any
/// pinned model id (even when it already matches the target) so the unattended
/// cloud run never blocks on the prompt.
///
/// TODO: Ideally, we would make this server-driven so we don't depend on a client
/// release to change this.
const CODEX_MODEL_MIGRATIONS_TARGET: &str = "gpt-5.4";
const CODEX_PROJECT_DOC_MAX_BYTES_KEY: &str = "project_doc_max_bytes";
const CODEX_PROJECT_DOC_MAX_BYTES: i64 = 256 * 1024;

#[allow(clippy::too_many_arguments)]
pub(super) fn prepare_codex_environment_config(
    harness_working_dir: &Path,
    system_prompt: Option<&str>,
    resolved_env_vars: &HashMap<OsString, OsString>,
    resolved_secrets: &HashMap<String, ManagedSecretValue>,
    resolved_mcp_servers: &ResolvedMCPServers,
    third_party_harness_model_config: Option<&HarnessModelConfig>,
    gateway: Option<&ResolvedGateway>,
    transport: HarnessTransport,
) -> Result<()> {
    let codex_dir = codex_config_dir()?;

    if let Some(prompt) = system_prompt {
        write_codex_agents_override(&codex_dir, prompt)?;
    }

    if gateway.is_none() {
        match resolve_openai_api_key(resolved_env_vars) {
            Some(api_key) => prepare_codex_auth(&codex_dir.join(CODEX_AUTH_FILE_NAME), &api_key)?,
            None => log::info!("No OPENAI_API_KEY available; skipping Codex auth.json seed"),
        }
    }

    // Resolve the base URL directly from the typed OpenAI secret. This avoids
    // leaking base_url into the child process environment and ensures we only
    // apply it when the typed secret is the active API key source.
    let openai_base_url = resolve_openai_base_url_from_secret(resolved_secrets, resolved_env_vars);

    prepare_codex_config_toml(
        &codex_dir.join(CODEX_CONFIG_TOML_FILE_NAME),
        harness_working_dir,
        resolved_mcp_servers,
        third_party_harness_model_config,
        openai_base_url.as_deref(),
        transport,
    )?;
    Ok(())
}

/// Publish configured and eligible bundled skills under
/// `<harness_working_dir>/.agents/skills`, so Codex sees the same skills
/// available to the Warp driver.
///
/// Relative source directories are resolved from the workspace root, matching
/// Oz. The links are published into the harness working directory because
/// Codex discovers `.agents/skills` by walking up from its starting directory
/// to the repository root (falling back to just the starting directory itself
/// when no repository is found). This also keeps concurrent tasks from
/// publishing into a shared home directory. A published skill overrides any
/// existing entry with the same name (see
/// `skill_dirs_publish::publish_skill`), with the conflict-resolution behavior
/// depending on whether this run is sandboxed (see
/// `warp_isolation_platform::detect`).
pub(super) fn publish_skills_for_codex(
    workspace_root: &Path,
    harness_working_dir: &Path,
    skill_dirs: &[PathBuf],
    factory_repository_contract: bool,
    harness_support_skills: HarnessSupportSkills,
) -> Result<()> {
    let skill_root = harness_working_dir.join(".agents").join("skills");
    let is_sandbox = warp_isolation_platform::detect().is_some();
    let published = super::skill_dirs_publish::publish_skills_for_harness(
        &skill_root,
        workspace_root,
        is_sandbox,
        skill_dirs,
        factory_repository_contract,
        harness_support_skills,
    )?;
    super::skill_dirs_publish::exclude_published_skill_paths_from_git(
        harness_working_dir,
        &published,
    );
    if !published.is_empty() {
        let published = published.len();
        safe_info!(
            safe: ("Published {published} skill(s) to the Codex skill root"),
            full: (
                "Published {published} skill(s) to Codex skill root {}",
                skill_root.display()
            )
        );
    }
    Ok(())
}

fn codex_config_dir() -> Result<PathBuf> {
    if let Ok(dir) = std::env::var(CODEX_HOME_ENV)
        && !dir.is_empty()
    {
        return Ok(PathBuf::from(dir));
    }
    dirs::home_dir()
        .map(|home| home.join(CODEX_CONFIG_DIR))
        .ok_or_else(|| anyhow::anyhow!("could not determine home directory"))
}

fn write_codex_agents_override(codex_dir: &Path, system_prompt: &str) -> Result<()> {
    fs::create_dir_all(codex_dir).with_context(|| {
        format!(
            "Failed to create Codex config dir at {}",
            codex_dir.display()
        )
    })?;

    // Note: this currently works because we are only doing this for cloud agents; if we enable
    // this for local runs we'll want to make sure we don't clobber any existing file overrides.
    let prompt_path = codex_dir.join(CODEX_AGENTS_OVERRIDE_FILE_NAME);
    fs::write(&prompt_path, system_prompt).with_context(|| {
        format!(
            "Failed to write Codex system prompt to {}",
            prompt_path.display()
        )
    })
}

/// Mirrors the subset of Codex's `AuthDotJson` (codex `login/src/auth/storage.rs`) that we
/// need to seed. Unknown fields (`tokens`, `last_refresh`, `agent_identity`, ...) are
/// preserved via `extra` so we don't clobber an existing login.
#[derive(Default, Deserialize, Serialize, Debug)]
struct CodexAuthDotJson {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    auth_mode: Option<String>,
    #[serde(
        rename = "OPENAI_API_KEY",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    openai_api_key: Option<String>,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

fn prepare_codex_auth(auth_path: &Path, api_key: &str) -> Result<()> {
    let mut auth: CodexAuthDotJson = read_json_file_or_default(auth_path)?;
    auth.openai_api_key = Some(api_key.to_owned());
    if auth.auth_mode.is_none() {
        auth.auth_mode = Some(CODEX_AUTH_MODE_API_KEY.to_owned());
    }
    write_codex_auth_json(auth_path, &auth)
}

/// Write Codex's `auth.json` with restrictive (0o600) permissions, mirroring how
/// codex sets up this file itself.
fn write_codex_auth_json(path: &Path, auth: &CodexAuthDotJson) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create {}", parent.display()))?;
    }
    let bytes = serde_json::to_vec_pretty(auth).context("Failed to serialize Codex auth.json")?;

    #[cfg(unix)]
    {
        use std::io::Write as _;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)
            .with_context(|| format!("Failed to open {} for writing", path.display()))?;
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .with_context(|| format!("Failed to set permissions on {}", path.display()))?;
        file.write_all(&bytes)
            .with_context(|| format!("Failed to write {}", path.display()))?;
    }
    #[cfg(not(unix))]
    fs::write(path, &bytes).with_context(|| format!("Failed to write {}", path.display()))?;

    Ok(())
}

/// Returns the OpenAI API key for Codex auth.
///
/// Checks the worker-injected process env first (not in the resolved map since
/// `build_secret_env_vars` skips env vars already present in the process env),
/// then falls back to the resolved secret env vars map.
fn resolve_openai_api_key(resolved_env_vars: &HashMap<OsString, OsString>) -> Option<String> {
    // Worker-injected process env wins.
    if let Ok(value) = std::env::var(OPENAI_API_KEY_ENV) {
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    // Otherwise use the resolved value from the secrets map.
    resolved_env_vars
        .get(OsStr::new(OPENAI_API_KEY_ENV))
        .and_then(|v| v.to_str())
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

/// Returns the OpenAI base URL from the typed secret, if applicable.
///
/// The base URL is only used when the typed `OpenaiApiKey` secret is the active
/// source of `OPENAI_API_KEY`. If a worker-injected process env already provides
/// the API key, the typed-secret base URL is not applied (the worker controls
/// both the key and endpoint).
fn resolve_openai_base_url_from_secret(
    secrets: &HashMap<String, ManagedSecretValue>,
    resolved_env_vars: &HashMap<OsString, OsString>,
) -> Option<String> {
    // If the worker already injected an API key, the typed secret lost
    // precedence — do not apply its base URL.
    if std::env::var(OPENAI_API_KEY_ENV)
        .ok()
        .is_some_and(|v| !v.trim().is_empty())
    {
        return None;
    }

    // Only apply when the resolved env vars actually contain OPENAI_API_KEY
    // from the typed secret (i.e. the secret was not skipped).
    resolved_env_vars.get(OsStr::new(OPENAI_API_KEY_ENV))?;

    secrets.values().find_map(|secret| match secret {
        ManagedSecretValue::OpenaiApiKey { base_url, .. } => base_url
            .as_ref()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty()),
        ManagedSecretValue::LlmProviderApiKey {
            provider_id,
            base_url,
            ..
        } if provider_id == "openai" => base_url
            .as_ref()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty()),
        _ => None,
    })
}

/// Edit `~/.codex/config.toml` via `toml_edit` to seed the harness defaults
/// while preserving anything that might already exist there. We handle:
/// - project trust: for a working dir and all of its git repo subdirectories,
///   set the projects to `trusted`.
/// - base URL: when `openai_base_url` is provided (from the secret's `base_url`
///   field), write it to config.toml. When absent, skip the key entirely so
///   Codex uses the provider's default global endpoint.
/// - update checks: disable Codex's startup update prompt for unattended runs.
/// - model override: when a non-default harness model config is
///   supplied, write the top-level `model` key so Codex pins the chosen model
///   for new sessions.
fn prepare_codex_config_toml(
    config_toml_path: &Path,
    working_dir: &Path,
    resolved_mcp_servers: &ResolvedMCPServers,
    third_party_harness_model_config: Option<&HarnessModelConfig>,
    openai_base_url: Option<&str>,
    transport: HarnessTransport,
) -> Result<()> {
    let existing = match fs::read_to_string(config_toml_path) {
        Ok(content) => content,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => {
            return Err(anyhow::Error::from(e).context(format!(
                "Failed to read Codex config.toml at {}",
                config_toml_path.display()
            )));
        }
    };
    let mut doc: toml_edit::DocumentMut = existing.parse().with_context(|| {
        format!(
            "Failed to parse Codex config.toml at {}",
            config_toml_path.display()
        )
    })?;

    // Only write openai_base_url when the secret specifies one.
    if let Some(url) = openai_base_url {
        set_codex_openai_base_url(&mut doc, url);
    }
    set_codex_check_for_update_on_startup(&mut doc, false);
    disable_codex_native_orchestration(&mut doc);
    doc[CODEX_PROJECT_DOC_MAX_BYTES_KEY] = toml_edit::value(CODEX_PROJECT_DOC_MAX_BYTES);
    set_codex_model(&mut doc, third_party_harness_model_config, transport);
    set_codex_model_reasoning_effort(&mut doc, third_party_harness_model_config);

    let canonical = working_dir.canonicalize().with_context(|| {
        format!(
            "Failed to canonicalize Codex working dir at {}",
            working_dir.display()
        )
    })?;
    let project_key = canonical.to_string_lossy().into_owned();
    set_codex_project_trust_level(&mut doc, &project_key, CODEX_TRUST_LEVEL_TRUSTED);

    // Codex's trust check is not recursive (see openai/codex#19426) -- since we
    // clone the git repos into workspace/ for cloud agents, we usually have git
    // repo children that we also want to trust.
    for child_repo in find_child_git_repos(&canonical) {
        let key = child_repo.to_string_lossy().into_owned();
        set_codex_project_trust_level(&mut doc, &key, CODEX_TRUST_LEVEL_TRUSTED);
    }

    write_codex_mcp_servers(&mut doc, resolved_mcp_servers);

    if let Some(parent) = config_toml_path.parent() {
        fs::create_dir_all(parent).with_context(|| {
            format!("Failed to create Codex config dir at {}", parent.display())
        })?;
    }
    fs::write(config_toml_path, doc.to_string()).with_context(|| {
        format!(
            "Failed to write Codex config.toml at {}",
            config_toml_path.display()
        )
    })
}

/// Set the top-level `openai_base_url` key, overwriting any existing value.
fn set_codex_openai_base_url(doc: &mut toml_edit::DocumentMut, base_url: &str) {
    doc[CODEX_OPENAI_BASE_URL_KEY] = toml_edit::value(base_url);
}

fn set_codex_check_for_update_on_startup(doc: &mut toml_edit::DocumentMut, enabled: bool) {
    doc[CODEX_CHECK_FOR_UPDATE_ON_STARTUP_KEY] = toml_edit::value(enabled);
}

fn disable_codex_native_orchestration(doc: &mut toml_edit::DocumentMut) {
    // Native children bypass Oz's task tracking. V2 can override agents.enabled, so disable both.
    doc["agents"]["enabled"] = toml_edit::value(false);
    doc["features"]["multi_agent_v2"] = toml_edit::value(false);
}

fn set_codex_model_reasoning_effort(
    doc: &mut toml_edit::DocumentMut,
    third_party_harness_model_config: Option<&HarnessModelConfig>,
) {
    let Some(reasoning_level) = third_party_harness_model_config
        .and_then(|config| config.reasoning_level.as_deref())
        .filter(|level| !level.is_empty())
    else {
        doc.remove(CODEX_MODEL_REASONING_EFFORT_KEY);
        return;
    };
    doc[CODEX_MODEL_REASONING_EFFORT_KEY] = toml_edit::value(reasoning_level);
}

fn set_codex_model(
    doc: &mut toml_edit::DocumentMut,
    third_party_harness_model_config: Option<&HarnessModelConfig>,
    transport: HarnessTransport,
) {
    let Some(model_id) = third_party_harness_model_config
        .map(|config| config.model_id.as_str())
        .filter(|id| !id.is_empty() && *id != "default")
    else {
        // No model specified or "default" selected — remove any pre-existing
        // key so Codex uses its own default.
        doc.remove(CODEX_MODEL_KEY);
        return;
    };
    doc[CODEX_MODEL_KEY] = toml_edit::value(model_id);

    match transport {
        HarnessTransport::Pty => {
            // The unattended TUI must not stop at the model upgrade prompt.
            set_codex_model_migration(doc, model_id, CODEX_MODEL_MIGRATIONS_TARGET);
        }
        HarnessTransport::Acp => {}
    }
}

fn set_codex_model_migration(
    doc: &mut toml_edit::DocumentMut,
    from_model_id: &str,
    to_model_id: &str,
) {
    if !doc.contains_table("notice") {
        let mut notice_tbl = toml_edit::Table::new();
        notice_tbl.set_implicit(true);
        doc.insert("notice", toml_edit::Item::Table(notice_tbl));
    }
    let migrations_tbl = doc["notice"]
        .as_table_mut()
        .expect("notice table inserted above")
        .entry("model_migrations")
        .or_insert_with(toml_edit::table)
        .as_table_mut()
        .expect("model_migrations entry is a table");
    migrations_tbl.set_implicit(false);
    migrations_tbl[from_model_id] = toml_edit::value(to_model_id);
}

/// Return immediate subdirectories of `dir` that contain a `.git`.
fn find_child_git_repos(dir: &Path) -> Vec<std::path::PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            (path.is_dir() && path.join(".git").exists()).then_some(path)
        })
        .collect()
}

/// Insert/update `[projects."<project_key>"] trust_level = <trust_level>`.
///
/// Codex itself always writes `projects` as an explicit table, so we don't
/// handle the inline-table form here.
fn set_codex_project_trust_level(
    doc: &mut toml_edit::DocumentMut,
    project_key: &str,
    trust_level: &str,
) {
    if !doc.contains_table("projects") {
        let mut projects_tbl = toml_edit::Table::new();
        projects_tbl.set_implicit(true);
        doc.insert("projects", toml_edit::Item::Table(projects_tbl));
    }
    let proj_tbl = doc["projects"]
        .as_table_mut()
        .expect("projects table inserted above")
        .entry(project_key)
        .or_insert_with(toml_edit::table)
        .as_table_mut()
        .expect("project entry is a table");
    proj_tbl.set_implicit(false);
    proj_tbl["trust_level"] = toml_edit::value(trust_level);
}

/// Write resolved MCP servers into `[mcp_servers.<name>]` sections in the Codex config, except for
/// run-scoped servers, which [`codex_config_overrides`] passes to the invocation instead.
fn write_codex_mcp_servers(doc: &mut toml_edit::DocumentMut, resolved: &ResolvedMCPServers) {
    let mut servers = resolved
        .configs
        .iter()
        .filter(|(name, _)| !resolved.is_run_scoped(name))
        .peekable();
    if servers.peek().is_none() {
        return;
    }
    if !doc.contains_table(CODEX_MCP_SERVERS_KEY) {
        let mut tbl = toml_edit::Table::new();
        tbl.set_implicit(true);
        doc.insert(CODEX_MCP_SERVERS_KEY, toml_edit::Item::Table(tbl));
    }
    let mcp_tbl = doc[CODEX_MCP_SERVERS_KEY]
        .as_table_mut()
        .expect("mcp_servers table inserted above");

    for (name, server) in servers {
        let entry = mcp_tbl
            .entry(name)
            .or_insert_with(toml_edit::table)
            .as_table_mut()
            .expect("mcp_servers entry is a table");
        entry.set_implicit(false);
        set_codex_mcp_server_fields(entry, server, resolved.harness_settings.get(name));
    }
}

/// Returns invocation overrides so run-scoped settings do not persist in config.toml.
fn codex_config_overrides(
    resolved: &ResolvedMCPServers,
    gateway: Option<&ResolvedGateway>,
) -> Result<Vec<String>> {
    let mut overrides: Vec<_> = resolved
        .configs
        .iter()
        .filter(|(name, _)| resolved.is_run_scoped(name))
        .map(|(name, server)| {
            let mut entry = toml_edit::InlineTable::new();
            set_codex_mcp_server_fields(&mut entry, server, resolved.harness_settings.get(name));
            format!("{CODEX_MCP_SERVERS_KEY}.{name}={entry}")
        })
        .collect();
    if let Some(gateway) = gateway
        && let Some(profile) = &gateway.model_configuration
    {
        overrides.push(format!("model_context_window={}", profile.context_window));
        let catalog = prepare_codex_gateway_model_catalog(&codex_config_dir()?, gateway)?;
        overrides.push(format!(
            "{CODEX_MODEL_CATALOG_KEY}={}",
            toml_edit::Value::from(catalog.to_string_lossy().into_owned())
        ));
    }
    overrides.sort();
    Ok(overrides)
}

/// Sets the keys of a Codex `[mcp_servers.<name>]` entry that configure `server`.
fn set_codex_mcp_server_fields(
    entry: &mut dyn toml_edit::TableLike,
    server: &JSONMCPServer,
    settings: Option<&HarnessMcpSettings>,
) {
    match &server.transport_type {
        JSONTransportType::CLIServer {
            command,
            args,
            env,
            working_directory,
        } => {
            entry.insert("command", toml_edit::value(command.as_str()));
            if !args.is_empty() {
                entry.insert(
                    "args",
                    toml_edit::value(
                        args.iter()
                            .map(String::as_str)
                            .collect::<toml_edit::Array>(),
                    ),
                );
            }
            if !env.is_empty() {
                let mut env_tbl = toml_edit::InlineTable::new();
                for (k, v) in env {
                    env_tbl.insert(k, v.as_str().into());
                }
                entry.insert("env", toml_edit::value(env_tbl));
            }
            if let Some(cwd) = working_directory {
                entry.insert("cwd", toml_edit::value(cwd.as_str()));
            }
        }
        JSONTransportType::SSEServer { url, headers } => {
            entry.insert("url", toml_edit::value(url.as_str()));
            if !headers.is_empty() {
                let mut hdrs_tbl = toml_edit::InlineTable::new();
                for (k, v) in headers {
                    hdrs_tbl.insert(k, v.as_str().into());
                }
                entry.insert("http_headers", toml_edit::value(hdrs_tbl));
            }
        }
    }

    if let Some(settings) = settings {
        // Codex gives stdio MCP servers only an allowlist of its environment plus these.
        if !settings.forwarded_env_vars.is_empty() {
            entry.insert(
                "env_vars",
                toml_edit::value(
                    settings
                        .forwarded_env_vars
                        .iter()
                        .map(String::as_str)
                        .collect::<toml_edit::Array>(),
                ),
            );
        }
        if let Some(timeout) = settings.tool_timeout {
            entry.insert(
                "tool_timeout_sec",
                toml_edit::value(timeout.as_secs() as i64),
            );
        }
    }
}

pub(super) fn gateway_config(gateway: &ResolvedGateway) -> anyhow::Result<GatewayLaunchConfig> {
    anyhow::ensure!(
        matches!(gateway.protocol, GatewayProtocol::OpenAiResponses),
        "Codex gateway requires the Responses protocol"
    );
    let key_env = "WARP_CODEX_GATEWAY_API_KEY";
    let mut config = serde_json::json!({"model_provider":"warp-gateway", "model_providers":{"warp-gateway":{"name":"Team gateway", "base_url":gateway.base_url()?, "wire_api":"responses", "env_key":key_env}}, "model":gateway.model});
    if let Some(profile) = &gateway.model_configuration {
        config["model_context_window"] = serde_json::json!(profile.context_window);
        config[CODEX_MODEL_CATALOG_KEY] = serde_json::json!(prepare_codex_gateway_model_catalog(
            &codex_config_dir()?,
            gateway
        )?);
    }
    Ok(GatewayLaunchConfig {
        model: gateway.model.clone(),
        env: HashMap::from([
            (OsString::from(key_env), OsString::from(gateway.api_key())),
            (
                OsString::from("MODEL_PROVIDER"),
                OsString::from("warp-gateway"),
            ),
            (
                OsString::from("CODEX_CONFIG"),
                OsString::from(config.to_string()),
            ),
        ]),
    })
}

fn prepare_codex_gateway_model_catalog(
    codex_dir: &Path,
    gateway: &ResolvedGateway,
) -> Result<PathBuf> {
    gateway.validate()?;
    let profile = gateway
        .model_configuration
        .as_ref()
        .context("Missing equivalent model configuration")?;
    let config_path = codex_dir.join(CODEX_CONFIG_TOML_FILE_NAME);
    let config = match fs::read_to_string(&config_path) {
        Ok(config) => config
            .parse::<toml_edit::DocumentMut>()
            .map_err(|_| anyhow!("Invalid Codex config for gateway metadata"))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => toml_edit::DocumentMut::new(),
        Err(error) => {
            return Err(error).context("Failed to read Codex config for gateway metadata");
        }
    };
    let catalog_path = config
        .get(CODEX_MODEL_CATALOG_KEY)
        .map(|value| {
            value
                .as_str()
                .context("Codex model catalog path must be a string")
        })
        .transpose()?;
    let mut catalog: Value = match catalog_path {
        Some(path) => {
            let path = codex_dir.join(path);
            serde_json::from_slice(&fs::read(path).context("Failed to read Codex model catalog")?)
                .map_err(|_| anyhow!("Invalid Codex model catalog JSON"))?
        }
        None => serde_json::json!({"models": []}),
    };
    let models = catalog
        .get_mut("models")
        .and_then(Value::as_array_mut)
        .context("Codex model catalog must contain a models array")?;
    let index = match models
        .iter()
        .position(|model| model["slug"].as_str() == Some(gateway.model.as_str()))
    {
        Some(index) => index,
        None => {
            models.push(serde_json::json!({
                "slug": gateway.model,
                "display_name": gateway.model,
                "description": null,
                "default_reasoning_level": null,
                "supported_reasoning_levels": [],
                "shell_type": "unified_exec",
                "visibility": "none",
                "supported_in_api": true,
                "priority": 99,
                "supports_reasoning_summary_parameter": true,
                "default_reasoning_summary": "auto",
                "support_verbosity": false,
                "default_verbosity": null,
                "apply_patch_tool_type": null,
                "truncation_policy": {"mode": "bytes", "limit": 10000},
                "experimental_supported_tools": [],
                "effective_context_window_percent": 95,
                "model_messages": {"instructions_template": CODEX_FALLBACK_PROMPT}
            }));
            models.len() - 1
        }
    };
    models[index]["context_window"] = serde_json::json!(profile.context_window);
    models[index]["max_context_window"] = serde_json::json!(profile.context_window);
    let bytes = serde_json::to_vec(&catalog)?;
    // Concurrent runs sharing CODEX_HOME must not replace each other's model metadata.
    let digest = Sha256::digest(&bytes);
    let path = codex_dir.join(format!("warp-gateway-models-{digest:x}.json"));
    fs::create_dir_all(codex_dir)?;
    let mut file = NamedTempFile::new_in(codex_dir)?;
    file.write_all(&bytes)?;
    file.persist(&path)
        .context("Failed to write Codex gateway model catalog")?;
    Ok(path)
}

#[cfg(test)]
#[path = "codex_tests.rs"]
mod tests;
