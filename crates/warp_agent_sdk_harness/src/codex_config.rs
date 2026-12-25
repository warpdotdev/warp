use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use cloud_object_models::{HarnessModelConfig, JSONMCPServer, JSONTransportType};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use shell_words::quote as shell_quote;
use uuid::Uuid;
use warp_ai_agent::api::ServerConversationToken;
use warp_cli::agent::HarnessTransport;
use warp_cli_agent_sessions::CLIAgent;
use warp_core::safe_info;
use warp_managed_secrets::ManagedSecretValue;
use warp_terminal::shell::{ShellType, shell_quote_arg};

use crate::codex_transcript::{CodexResumeInfo, CodexTranscriptEnvelope};
use crate::gateway::{GatewayLaunchConfig, GatewayProtocol, ResolvedGateway};
use crate::json_utils::read_json_file_or_default;
use crate::skill_dirs_publish::HarnessSupportSkills;
use crate::{
    HarnessError, HarnessMcpSettings, ResolvedMCPServers, TranscriptFetchClient,
    fetch_transcript_envelope,
};

/// Allow the Warp-installed Codex plugin hooks to run in vetted driver sessions
/// without requiring an unattended `/hooks` review step.
pub const CODEX_BYPASS_HOOK_TRUST_FLAG: &str = "--dangerously-bypass-hook-trust";

pub fn codex_auth_check_command() -> Option<String> {
    let cli = CLIAgent::Codex.command_prefix();
    Some(format!("{cli} login status"))
}

pub fn codex_runtime_error_patterns() -> &'static [&'static str] {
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

pub async fn fetch_codex_resume_payload(
    conversation_id: &ServerConversationToken,
    client: Arc<dyn TranscriptFetchClient>,
) -> Result<CodexResumeInfo, HarnessError> {
    let envelope: CodexTranscriptEnvelope =
        fetch_transcript_envelope("codex", conversation_id, client).await?;
    let session_id = envelope.session_id;
    Ok(CodexResumeInfo {
        conversation_id: conversation_id.clone(),
        session_id,
        envelope,
    })
}

pub fn codex_command(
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

const CODEX_CONFIG_DIR: &str = ".codex";
const CODEX_HOME_ENV: &str = "CODEX_HOME";
const CODEX_AGENTS_OVERRIDE_FILE_NAME: &str = "AGENTS.override.md";
const CODEX_AUTH_FILE_NAME: &str = "auth.json";
const CODEX_CONFIG_TOML_FILE_NAME: &str = "config.toml";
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
pub fn prepare_codex_environment_config(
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
pub fn publish_skills_for_codex(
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

/// Returns `-c` config overrides that give a single Codex invocation the run-scoped MCP servers,
/// so they aren't left in config.toml after the run.
pub fn codex_config_overrides(resolved: &ResolvedMCPServers) -> Vec<String> {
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
    overrides.sort();
    overrides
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

pub fn gateway_config(gateway: &ResolvedGateway) -> anyhow::Result<GatewayLaunchConfig> {
    anyhow::ensure!(
        matches!(gateway.protocol, GatewayProtocol::OpenAiResponses),
        "Codex gateway requires the Responses protocol"
    );
    let key_env = "WARP_CODEX_GATEWAY_API_KEY";
    let config = serde_json::json!({"model_provider":"warp-gateway", "model_providers":{"warp-gateway":{"name":"Team gateway", "base_url":gateway.base_url()?, "wire_api":"responses", "env_key":key_env}}, "model":gateway.model});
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

#[cfg(test)]
#[path = "codex_config_tests.rs"]
mod tests;
