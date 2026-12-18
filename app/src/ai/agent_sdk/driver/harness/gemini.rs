use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ai_types::AmbientAgentTaskId;
use anyhow::{Context, Result};
use async_trait::async_trait;
use cloud_object_models::{HarnessModelConfig, JSONMCPServer, JSONTransportType};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tempfile::NamedTempFile;
use warp_cli::agent::Harness;
use warp_errors::report_error;
use warp_managed_secrets::ManagedSecretValue;
use warp_terminal::model::BlockId;
use warp_terminal::shell::ShellType;
use warpui::{ModelHandle, ModelSpawner};

use super::super::gateway::ResolvedGateway;
use super::super::terminal::{CommandHandle, TerminalDriver};
use super::super::{AgentDriver, AgentDriverError};
use super::harness_persistence::{HarnessPersistence, PersistenceOutcome};
use super::json_utils::{read_json_file_or_default, write_json_file};
use super::skill_dirs_publish::{HarnessSupportSkills, publish_bundled_factory_files};
use super::{
    FactorySkillOptions, HarnessCleanupDisposition, HarnessRunner, ResolvedMCPServers,
    ResumePayload, SavePoint, ThirdPartyHarness, install_docs_url, write_temp_file,
};
use crate::ai::agent::BaseUserQuery;
use crate::ai::agent::api::ServerConversationToken;
use crate::ai::agent_sdk::setup_observability::{SetupClientEventReporter, SetupStep};
use crate::server::server_api::ServerApi;
use crate::server::server_api::harness_support::HarnessSupportClient;
use crate::terminal::CLIAgent;

pub(crate) struct GeminiHarness;

/// Format slug sent to the server when creating a Gemini conversation.
const GEMINI_CLI_FORMAT: &str = "gemini_cli";
/// Slash command Gemini's TUI recognises as a graceful shutdown.
const GEMINI_EXIT_COMMAND: &str = "/quit";

#[cfg_attr(not(target_family = "wasm"), async_trait)]
#[cfg_attr(target_family = "wasm", async_trait(?Send))]
impl ThirdPartyHarness for GeminiHarness {
    fn harness(&self) -> Harness {
        Harness::Gemini
    }

    fn cli_agent(&self) -> CLIAgent {
        CLIAgent::Gemini
    }

    fn install_docs_url(&self) -> Option<&'static str> {
        install_docs_url(self.harness())
    }

    fn build_runner(
        &self,
        prompt: &str,
        system_prompt: Option<&str>,
        _resumption_prompt: Option<&str>,
        context: Option<&str>,
        _prompt_attribution: Option<&BaseUserQuery>,
        workspace_root: &Path,
        harness_working_dir: &Path,
        _task_id: Option<AmbientAgentTaskId>,
        server_api: Arc<ServerApi>,
        terminal_driver: ModelHandle<TerminalDriver>,
        _: ShellType,
        _resume: Option<ResumePayload>,
        _resolved_env_vars: &HashMap<OsString, OsString>,
        skill_dirs: &[PathBuf],
        factory_skills: FactorySkillOptions,
        _resolved_secrets: &HashMap<String, ManagedSecretValue>,
        resolved_mcp_servers: &ResolvedMCPServers,
        _third_party_harness_model_config: Option<&HarnessModelConfig>,
        _gateway: Option<&ResolvedGateway>,
    ) -> Result<Box<dyn HarnessRunner>, AgentDriverError> {
        // Prepare the environment config files.
        prepare_gemini_environment_config(
            harness_working_dir,
            system_prompt,
            &resolved_mcp_servers.configs,
        )
        .map_err(|error| AgentDriverError::HarnessConfigSetupFailed {
            harness: self.cli_agent().command_prefix().to_owned(),
            error,
        })?;
        publish_skills_for_gemini(
            workspace_root,
            harness_working_dir,
            skill_dirs,
            factory_skills,
            HarnessSupportSkills::Plugin,
        )
        .map_err(|error| AgentDriverError::HarnessConfigSetupFailed {
            harness: self.cli_agent().command_prefix().to_owned(),
            error,
        })?;

        // Gemini does not support conversation resume yet. When it does, it will add its
        // own `ResumePayload::Gemini(..)` variant and override `fetch_resume_payload`,
        // and decide how to surface the user-turn resumption preamble.
        // Prepend server context to the prompt if available.
        let effective_prompt = match context {
            Some(ctx) if !ctx.is_empty() => format!("{ctx}\n\n{prompt}"),
            _ => prompt.to_string(),
        };
        let client: Arc<dyn HarnessSupportClient> = server_api;
        Ok(Box::new(GeminiHarnessRunner::new(
            self.cli_agent().command_prefix(),
            &effective_prompt,
            system_prompt,
            client,
            terminal_driver,
        )?))
    }
}

pub(super) fn publish_skills_for_gemini(
    workspace_root: &Path,
    harness_working_dir: &Path,
    skill_dirs: &[PathBuf],
    factory_skills: FactorySkillOptions,
    harness_support_skills: HarnessSupportSkills,
) -> Result<()> {
    let publish_configured = factory_skills.repository_contract
        || harness_support_skills == HarnessSupportSkills::Bundled;
    let skill_root = harness_working_dir.join(".gemini").join("skills");
    let published = if publish_configured {
        super::skill_dirs_publish::publish_skills_for_harness(
            &skill_root,
            workspace_root,
            warp_isolation_platform::detect().is_some(),
            skill_dirs,
            factory_skills,
            harness_support_skills,
        )?
    } else {
        publish_bundled_factory_files(&skill_root, factory_skills.factory_files.as_deref())
    };
    super::skill_dirs_publish::exclude_published_skill_paths_from_git(
        harness_working_dir,
        &published,
    );
    Ok(())
}

/// Build the shell command that launches the Gemini TUI.
///
/// `--yolo` auto-approves tool call. `-i` seeds the initial prompt and
/// continues in interactive TUI mode.
fn gemini_command(cli_name: &str, prompt_path: &str) -> String {
    format!("{cli_name} --yolo -i \"$(cat '{prompt_path}')\"")
}

enum GeminiRunnerState {
    Preexec,
    Running {
        conversation_id: ServerConversationToken,
        block_id: BlockId,
    },
}

struct GeminiHarnessRunner {
    command: String,
    /// The CLI name used to invoke Gemini.
    cli_name: String,
    /// Held so the temp file is cleaned up when the runner is dropped.
    _temp_prompt_file: NamedTempFile,
    client: Arc<dyn HarnessSupportClient>,
    terminal_driver: ModelHandle<TerminalDriver>,
    state: Mutex<GeminiRunnerState>,
    persistence: HarnessPersistence,
}

impl GeminiHarnessRunner {
    fn new(
        cli_command: &str,
        prompt: &str,
        _system_prompt: Option<&str>,
        client: Arc<dyn HarnessSupportClient>,
        terminal_driver: ModelHandle<TerminalDriver>,
    ) -> Result<Self, AgentDriverError> {
        let temp_file = write_temp_file("oz_prompt_", prompt, ".txt")?;
        let prompt_path = temp_file.path().display().to_string();

        Ok(Self {
            command: gemini_command(cli_command, &prompt_path),
            cli_name: cli_command.to_string(),
            _temp_prompt_file: temp_file,
            client,
            terminal_driver,
            state: Mutex::new(GeminiRunnerState::Preexec),
            persistence: HarnessPersistence::default(),
        })
    }
}

#[cfg_attr(not(target_family = "wasm"), async_trait)]
#[cfg_attr(target_family = "wasm", async_trait(?Send))]
impl HarnessRunner for GeminiHarnessRunner {
    fn harness_name(&self) -> &str {
        &self.cli_name
    }
    fn persistence(&self) -> &HarnessPersistence {
        &self.persistence
    }

    async fn start(
        &self,
        foreground: &ModelSpawner<AgentDriver>,
        setup_events: &SetupClientEventReporter,
    ) -> Result<CommandHandle, AgentDriverError> {
        // Create the external conversation record on the server.
        let conversation_id = setup_events
            .record_result(SetupStep::ThirdPartyHarnessExternalConversation, async {
                self.client
                    .create_external_conversation(GEMINI_CLI_FORMAT, Harness::Gemini)
                    .await
                    .map_err(|e| {
                        report_error!(&e);
                        AgentDriverError::ConfigBuildFailed(e)
                    })
            })
            .await?;
        log::info!("Created external conversation {conversation_id}");

        let command = self.command.clone();
        let terminal_driver = self.terminal_driver.clone();
        let command_handle = foreground
            .spawn(move |_, ctx| {
                terminal_driver.update(ctx, |driver, ctx| driver.execute_command(&command, ctx))
            })
            .await??
            .await?;

        // Only store conversation info once the CLI command has started.
        *self.state.lock() = GeminiRunnerState::Running {
            conversation_id,
            block_id: command_handle.block_id().clone(),
        };

        Ok(command_handle)
    }

    async fn exit(&self, foreground: &ModelSpawner<AgentDriver>) -> Result<()> {
        log::info!("Sending /quit to Gemini CLI");
        let terminal_driver = self.terminal_driver.clone();
        foreground
            .spawn(move |_, ctx| {
                terminal_driver.update(ctx, |driver, ctx| {
                    driver.send_text_to_cli(GEMINI_EXIT_COMMAND.to_string(), ctx);
                });
            })
            .await
            .map_err(|_| anyhow::anyhow!("Agent driver dropped while sending /quit"))
    }

    async fn save_conversation(
        &self,
        save_point: SavePoint,
        foreground: &ModelSpawner<AgentDriver>,
    ) -> PersistenceOutcome {
        if matches!(save_point, SavePoint::Periodic)
            && !super::has_running_cli_agent(&self.terminal_driver, foreground).await
        {
            log::debug!("Will not save conversation, Gemini not in progress");
            return PersistenceOutcome::without_transcript(Ok(()));
        }

        let (conversation_id, block_id) = match &*self.state.lock() {
            GeminiRunnerState::Preexec => {
                log::warn!("save_conversation called before start");
                return PersistenceOutcome::without_transcript(Ok(()));
            }
            GeminiRunnerState::Running {
                conversation_id,
                block_id,
            } => (conversation_id.clone(), block_id.clone()),
        };

        // TODO(REMOTE-1408) Also save the conversation transcript.
        PersistenceOutcome::without_transcript(
            super::upload_current_block_snapshot(
                foreground,
                &self.terminal_driver,
                self.client.as_ref(),
                &conversation_id,
                block_id,
            )
            .await,
        )
    }

    async fn cleanup(
        &self,
        _cleanup_disposition: HarnessCleanupDisposition,
        _foreground: &ModelSpawner<AgentDriver>,
    ) -> Result<()> {
        Ok(())
    }
}

pub(super) fn prepare_gemini_environment_config(
    harness_working_dir: &Path,
    system_prompt: Option<&str>,
    resolved_mcp_servers: &HashMap<String, JSONMCPServer>,
) -> Result<()> {
    let home_dir =
        dirs::home_dir().ok_or_else(|| anyhow::anyhow!("could not determine home directory"))?;
    let gemini_dir = home_dir.join(GEMINI_CONFIG_DIR);
    prepare_gemini_settings(
        &gemini_dir.join(GEMINI_SETTINGS_FILE_NAME),
        system_prompt.is_some(),
        resolved_mcp_servers,
    )?;
    prepare_gemini_trusted_folders(
        &gemini_dir.join(GEMINI_TRUSTED_FOLDERS_FILE_NAME),
        harness_working_dir,
    )?;
    if let Some(prompt) = system_prompt {
        let prompt_path = gemini_dir.join(GEMINI_SYSTEM_PROMPT_FILE_NAME);
        std::fs::write(&prompt_path, prompt).with_context(|| {
            format!(
                "Failed to write Gemini system prompt to {}",
                prompt_path.display()
            )
        })?;
    }
    Ok(())
}

fn prepare_gemini_settings(
    settings_path: &Path,
    has_system_prompt: bool,
    resolved_mcp_servers: &HashMap<String, JSONMCPServer>,
) -> Result<()> {
    let mut settings: GeminiSettings = read_json_file_or_default(settings_path)?;
    settings
        .security
        .get_or_insert_with(GeminiSecurity::default)
        .auth
        .get_or_insert_with(GeminiAuth::default)
        .selected_type = Some(GEMINI_API_KEY_AUTH_TYPE.to_owned());

    if has_system_prompt {
        let context = settings.context.get_or_insert_with(GeminiContext::default);
        let file_name = GEMINI_SYSTEM_PROMPT_FILE_NAME.to_owned();
        if !context.file_name.contains(&file_name) {
            context.file_name.push(file_name);
        }
    }

    for (name, server) in resolved_mcp_servers {
        let config = match &server.transport_type {
            JSONTransportType::SSEServer { url, headers } => {
                json!({"httpUrl": url, "headers": headers})
            }
            JSONTransportType::CLIServer {
                command,
                args,
                env,
                working_directory,
            } => {
                let mut config = json!({"command": command, "args": args, "env": env});
                if let Some(cwd) = working_directory {
                    config["cwd"] = json!(cwd);
                }
                config
            }
        };
        settings.mcp_servers.insert(name.clone(), config);
    }

    write_json_file(
        settings_path,
        &settings,
        "Failed to serialize Gemini settings",
    )
}

fn prepare_gemini_trusted_folders(trusted_path: &Path, working_dir: &Path) -> Result<()> {
    let mut trusted: HashMap<String, String> = read_json_file_or_default(trusted_path)?;
    trusted.insert(
        working_dir.to_string_lossy().into_owned(),
        GEMINI_TRUST_LEVEL_FOLDER.to_owned(),
    );
    write_json_file(
        trusted_path,
        &trusted,
        "Failed to serialize Gemini trusted folders",
    )
}

const GEMINI_CONFIG_DIR: &str = ".gemini";
const GEMINI_SETTINGS_FILE_NAME: &str = "settings.json";
const GEMINI_TRUSTED_FOLDERS_FILE_NAME: &str = "trustedFolders.json";
const GEMINI_SYSTEM_PROMPT_FILE_NAME: &str = "OZ_SYSTEM_PROMPT.md";
/// Auth-type discriminant for API-key auth — matches `AuthType.USE_GEMINI` in
/// Gemini's `packages/core/src/core/contentGenerator.ts`.
const GEMINI_API_KEY_AUTH_TYPE: &str = "gemini-api-key";
/// Trust level discriminant that grants full trust to a single folder — matches
/// Gemini's `TrustLevel.TRUST_FOLDER` in `packages/cli/src/config/trustedFolders.ts`.
const GEMINI_TRUST_LEVEL_FOLDER: &str = "TRUST_FOLDER";

#[derive(Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct GeminiSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    security: Option<GeminiSecurity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    context: Option<GeminiContext>,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    mcp_servers: Map<String, Value>,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct GeminiSecurity {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    auth: Option<GeminiAuth>,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct GeminiAuth {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    selected_type: Option<String>,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct GeminiContext {
    #[serde(default)]
    file_name: Vec<String>,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

#[cfg(test)]
#[path = "gemini_tests.rs"]
mod tests;
