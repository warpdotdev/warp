use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use cloud_object_models::{JSONMCPServer, JSONTransportType};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::json_utils::{read_json_file_or_default, write_json_file};
use crate::skill_dirs_publish::HarnessSupportSkills;

pub fn gemini_auth_check_command() -> Option<String> {
    None
}

pub fn gemini_runtime_error_patterns() -> &'static [&'static str] {
    &[]
}

pub fn publish_skills_for_gemini(
    workspace_root: &Path,
    harness_working_dir: &Path,
    skill_dirs: &[PathBuf],
    factory_repository_contract: bool,
    harness_support_skills: HarnessSupportSkills,
) -> Result<()> {
    if !factory_repository_contract && harness_support_skills == HarnessSupportSkills::Plugin {
        return Ok(());
    }
    let skill_root = harness_working_dir.join(".gemini").join("skills");
    let published = super::skill_dirs_publish::publish_skills_for_harness(
        &skill_root,
        workspace_root,
        warp_isolation_platform::detect().is_some(),
        skill_dirs,
        factory_repository_contract,
        harness_support_skills,
    )?;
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
pub fn gemini_command(cli_name: &str, prompt_path: &str) -> String {
    format!("{cli_name} --yolo -i \"$(cat '{prompt_path}')\"")
}

pub fn prepare_gemini_environment_config(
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
#[path = "gemini_config_tests.rs"]
mod tests;
