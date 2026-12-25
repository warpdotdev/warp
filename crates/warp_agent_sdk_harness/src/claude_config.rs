use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use cloud_object_models::{JSONMCPServer, JSONTransportType};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use warp_cli_agent_sessions::CLIAgent;
use warp_core::safe_info;

use crate::claude_transcript::{claude_config_dir, home_dir_for_claude_config};
use crate::gateway::{GatewayLaunchConfig, GatewayProtocol, ResolvedGateway};
use crate::json_utils::{read_json_file_or_default, write_json_file};
use crate::skill_dirs_publish::HarnessSupportSkills;

pub fn claude_auth_check_command() -> Option<String> {
    let cli = CLIAgent::Claude.command_prefix();
    Some(format!("{cli} auth status --json"))
}

pub fn claude_runtime_error_patterns() -> &'static [&'static str] {
    &[
        // Out-of-credits / billing.
        "Credit balance too low",
        // Plan/usage limits emitted as `You've hit your <kind> limit`.
        // We match on the common prefix so the variants (session,
        // weekly, Opus, etc.) all hit.
        "You've hit your",
        // Invalid or malformed API key.
        "Invalid API key",
        "This organization has been disabled",
        "belongs to a disabled organization",
        // OAuth / login state.
        "Not logged in",
        "OAuth token revoked",
        "OAuth token has expired",
        // Routines disabled by org policy.
        "Routines are disabled by your organization's policy",
        // Generic upstream API failures Claude Code surfaces verbatim.
        "API Error: Request rejected (429)",
        "authentication_error",
    ]
}

pub fn prepare_claude_environment_config(
    workspace_root: &Path,
    harness_working_dir: &Path,
    resolved_env_vars: &HashMap<OsString, OsString>,
    skill_dirs: &[PathBuf],
    factory_repository_contract: bool,
    harness_support_skills: HarnessSupportSkills,
    gateway: Option<&ResolvedGateway>,
) -> Result<()> {
    let claude_json_path = claude_global_config_path()?;
    let claude_dir = claude_config_dir()?;
    let claude_settings_path = claude_dir.join(CLAUDE_SETTINGS_FILE_NAME);
    let api_key_suffix = resolve_anthropic_api_key_suffix(resolved_env_vars, gateway);
    prepare_claude_config(
        &claude_json_path,
        harness_working_dir,
        api_key_suffix.as_deref(),
    )?;
    prepare_claude_settings(&claude_settings_path)?;
    publish_skills_for_claude(
        workspace_root,
        harness_working_dir,
        skill_dirs,
        factory_repository_contract,
        harness_support_skills,
    )?;
    Ok(())
}

/// Publish `WARP_SKILL_DIRS` and eligible bundled skills under
/// `<harness_working_dir>/.claude/skills`.
///
/// Relative source directories are resolved from the workspace root, matching
/// Oz. The links are published into the harness working directory because
/// Claude Code discovers `.claude/skills` by walking up from its starting
/// directory to the repository root (or, absent a repository, just the
/// starting directory itself). This also keeps concurrent tasks from
/// publishing into a shared home directory. A published skill overrides any
/// existing entry with the same name (see
/// `skill_dirs_publish::publish_skill`), with the conflict-resolution behavior
/// depending on whether this run is sandboxed (see
/// `warp_isolation_platform::detect`).
fn publish_skills_for_claude(
    workspace_root: &Path,
    harness_working_dir: &Path,
    skill_dirs: &[PathBuf],
    factory_repository_contract: bool,
    harness_support_skills: HarnessSupportSkills,
) -> Result<()> {
    let skill_root = harness_working_dir.join(".claude").join("skills");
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
            safe: ("Published {published} skill(s) to the Claude Code skill root"),
            full: (
                "Published {published} skill(s) to Claude Code skill root {}",
                skill_root.display()
            )
        );
    }
    Ok(())
}

// This function is used specifically for determining where to land `.claude.json`.
fn claude_global_config_path() -> Result<PathBuf> {
    if let Ok(dir) = std::env::var("CLAUDE_CONFIG_DIR")
        && !dir.is_empty()
    {
        return Ok(PathBuf::from(dir).join(CLAUDE_JSON_FILE_NAME));
    }

    home_dir_for_claude_config()
        .map(|home| home.join(CLAUDE_JSON_FILE_NAME))
        .ok_or_else(|| anyhow::anyhow!("could not determine home directory"))
}

pub fn prepare_claude_config(
    claude_json_path: &Path,
    working_dir: &Path,
    api_key_suffix: Option<&str>,
) -> Result<()> {
    let mut claude_config: ClaudeConfig = read_json_file_or_default(claude_json_path)?;
    claude_config.has_completed_onboarding = true;
    claude_config.lsp_recommendation_disabled = true;
    claude_config
        .projects
        .entry(working_dir.to_string_lossy().into_owned())
        .or_default()
        .has_trust_dialog_accepted = true;
    if let Some(suffix) = api_key_suffix {
        let responses = claude_config
            .custom_api_key_responses
            .get_or_insert_with(CustomApiKeyResponses::default);
        if !responses.approved.iter().any(|s| s == suffix) {
            responses.approved.push(suffix.to_owned());
        }
    }
    write_json_file(
        claude_json_path,
        &claude_config,
        "Failed to serialize Claude config",
    )?;
    Ok(())
}

pub fn prepare_claude_settings(claude_settings_path: &Path) -> Result<()> {
    let mut settings: ClaudeSettings = read_json_file_or_default(claude_settings_path)?;
    settings.skip_dangerous_mode_permission_prompt = true;
    write_json_file(
        claude_settings_path,
        &settings,
        "Failed to serialize Claude settings",
    )?;
    Ok(())
}

/// Makes Manual (`default`) the permission mode Claude sessions start in, unless the settings
/// already choose one.
pub fn default_claude_sessions_to_manual_permission_mode() -> Result<()> {
    set_manual_permission_mode_if_unset(&claude_config_dir()?.join(CLAUDE_SETTINGS_FILE_NAME))
}

pub fn set_manual_permission_mode_if_unset(claude_settings_path: &Path) -> Result<()> {
    let mut settings: Map<String, Value> = read_json_file_or_default(claude_settings_path)?;
    let Some(permissions) = settings
        .entry(CLAUDE_PERMISSIONS_SETTING)
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
    else {
        log::warn!("Claude settings `permissions` is not an object; leaving its mode unset");
        return Ok(());
    };
    if permissions.contains_key(CLAUDE_DEFAULT_MODE_SETTING) {
        return Ok(());
    }
    // With no mode configured, claude-agent-acp starts a session in Auto, where Claude Code
    // decides on tool calls itself instead of asking its client for permission.
    permissions.insert(
        CLAUDE_DEFAULT_MODE_SETTING.to_owned(),
        Value::String(CLAUDE_MANUAL_PERMISSION_MODE.to_owned()),
    );
    write_json_file(
        claude_settings_path,
        &settings,
        "Failed to serialize Claude settings",
    )
}

pub const ANTHROPIC_API_KEY_ENV: &str = "ANTHROPIC_API_KEY";
pub const CLAUDE_JSON_FILE_NAME: &str = ".claude.json";
pub const CLAUDE_SETTINGS_FILE_NAME: &str = "settings.json";
const CLAUDE_PERMISSIONS_SETTING: &str = "permissions";
const CLAUDE_DEFAULT_MODE_SETTING: &str = "defaultMode";
const CLAUDE_MANUAL_PERMISSION_MODE: &str = "default";
const ANTHROPIC_API_KEY_SUFFIX_LEN: usize = 20;

#[derive(Default, Deserialize, Serialize, Debug)]
#[serde(rename_all = "camelCase")]
struct ClaudeConfig {
    #[serde(default)]
    has_completed_onboarding: bool,
    #[serde(default)]
    lsp_recommendation_disabled: bool,
    #[serde(default)]
    projects: HashMap<String, ClaudeProjectConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    custom_api_key_responses: Option<CustomApiKeyResponses>,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

#[derive(Default, Deserialize, Serialize, Debug)]
#[serde(rename_all = "camelCase")]
struct CustomApiKeyResponses {
    #[serde(default)]
    approved: Vec<String>,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

#[derive(Default, Deserialize, Serialize, Debug)]
#[serde(rename_all = "camelCase")]
struct ClaudeProjectConfig {
    #[serde(default)]
    has_trust_dialog_accepted: bool,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

#[derive(Default, Deserialize, Serialize, Debug)]
#[serde(rename_all = "camelCase")]
struct ClaudeSettings {
    #[serde(default)]
    skip_dangerous_mode_permission_prompt: bool,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

/// Try to get the last 20 chars of the ANTHROPIC_API_KEY, where 20 chars is the
/// suffix length that Claude Code truncates keys to.
pub fn resolve_anthropic_api_key_suffix(
    resolved_env_vars: &HashMap<OsString, OsString>,
    gateway: Option<&ResolvedGateway>,
) -> Option<String> {
    if let Some(gateway) = gateway {
        return suffix_of(gateway.api_key()).map(str::to_owned);
    }
    // Worker-injected process env wins.
    if let Ok(key) = std::env::var(ANTHROPIC_API_KEY_ENV)
        && !key.is_empty()
    {
        return suffix_of(&key).map(str::to_owned);
    }
    // Otherwise use the resolved value from the secrets map.
    resolved_env_vars
        .get(OsStr::new(ANTHROPIC_API_KEY_ENV))
        .and_then(|v| v.to_str())
        .and_then(suffix_of)
        .map(str::to_owned)
}

fn suffix_of(key: &str) -> Option<&str> {
    if key.len() >= ANTHROPIC_API_KEY_SUFFIX_LEN {
        key.get(key.len() - ANTHROPIC_API_KEY_SUFFIX_LEN..)
    } else {
        None
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeMcpConfig {
    mcp_servers: HashMap<String, ClaudeMcpServerEntry>,
}

#[derive(Serialize)]
#[serde(tag = "type")]
enum ClaudeMcpServerEntry {
    #[serde(rename = "stdio")]
    Stdio {
        command: String,
        args: Vec<String>,
        #[serde(skip_serializing_if = "HashMap::is_empty")]
        env: HashMap<String, String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
    },
    #[serde(rename = "http")]
    Http {
        url: String,
        #[serde(skip_serializing_if = "HashMap::is_empty")]
        headers: HashMap<String, String>,
    },
}

impl ClaudeMcpServerEntry {
    fn from_json_mcp_server(server: &JSONMCPServer) -> Self {
        match &server.transport_type {
            JSONTransportType::CLIServer {
                command,
                args,
                env,
                working_directory,
            } => Self::Stdio {
                command: command.clone(),
                args: args.clone(),
                env: env.clone(),
                cwd: working_directory.clone(),
            },
            JSONTransportType::SSEServer { url, headers } => Self::Http {
                url: url.clone(),
                headers: headers.clone(),
            },
        }
    }
}

/// Serialize resolved MCP servers into Claude Code's `--mcp-config` JSON format.
///
/// Produces `{ "mcpServers": { "name": { "type": "stdio"|"http", ... }, ... } }`.
pub fn serialize_claude_mcp_config(servers: &HashMap<String, JSONMCPServer>) -> Result<String> {
    let config = ClaudeMcpConfig {
        mcp_servers: servers
            .iter()
            .map(|(name, server)| {
                (
                    name.clone(),
                    ClaudeMcpServerEntry::from_json_mcp_server(server),
                )
            })
            .collect(),
    };
    serde_json::to_string_pretty(&config).context("Failed to serialize Claude MCP config")
}

pub fn gateway_config(gateway: &ResolvedGateway) -> anyhow::Result<GatewayLaunchConfig> {
    anyhow::ensure!(
        matches!(gateway.protocol, GatewayProtocol::AnthropicMessages),
        "Claude gateway requires the Messages protocol"
    );
    let mut env = HashMap::new();
    for name in [
        "ANTHROPIC_MODEL",
        "ANTHROPIC_DEFAULT_HAIKU_MODEL",
        "ANTHROPIC_DEFAULT_SONNET_MODEL",
        "ANTHROPIC_DEFAULT_OPUS_MODEL",
    ] {
        env.insert(name.into(), gateway.model.clone().into());
    }
    for name in [
        "ANTHROPIC_AUTH_TOKEN",
        "CLAUDE_CODE_OAUTH_TOKEN",
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_CODE_USE_VERTEX",
        "CLAUDE_CODE_USE_FOUNDRY",
    ] {
        env.insert(name.into(), "".into());
    }
    env.insert("ANTHROPIC_BASE_URL".into(), gateway.base_url()?.into());
    env.insert("ANTHROPIC_API_KEY".into(), gateway.api_key().into());
    Ok(GatewayLaunchConfig {
        model: gateway.model.clone(),
        env,
    })
}
