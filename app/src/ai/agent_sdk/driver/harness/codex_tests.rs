use std::collections::HashMap;
use std::ffi::OsString;
use std::fs;
use std::sync::Arc;

use serde_json::Value;
use tempfile::TempDir;
use uuid::Uuid;

use super::super::codex_transcript::CodexTranscriptEnvelope;
use super::super::{HarnessMcpSettings, JSONMCPServer};
use super::*;
use crate::ai::agent::api::ServerConversationToken;
use crate::server::server_api::harness_support::MockHarnessSupportClient;

#[test]
fn prepare_codex_auth_writes_fresh_file_with_api_key_mode() {
    let tmp = TempDir::new().unwrap();
    let auth_path = tmp.path().join(".codex/auth.json");

    prepare_codex_auth(&auth_path, "sk-test-key").unwrap();

    let auth: Value = serde_json::from_slice(&fs::read(&auth_path).unwrap()).unwrap();
    assert_eq!(auth["OPENAI_API_KEY"], "sk-test-key");
    assert_eq!(auth["auth_mode"], "apikey");
}

#[test]
fn codex_command_reads_initial_powershell_prompt_as_raw_utf8() {
    let cmd = codex_command(
        "codex",
        &[],
        None,
        r"C:\Users\O'Brien\[工作]\prompt.txt",
        ShellType::PowerShell,
    );

    assert_eq!(
        cmd,
        "codex --dangerously-bypass-approvals-and-sandbox --dangerously-bypass-hook-trust \
         \"$(Get-Content -LiteralPath 'C:\\Users\\O''Brien\\[工作]\\prompt.txt' -Raw -Encoding UTF8)\""
    );
}

#[test]
fn codex_command_reads_resumed_powershell_prompt_as_raw_utf8() {
    let session_id = Uuid::nil();
    let cmd = codex_command(
        "codex",
        &[],
        Some(&session_id),
        r"C:\Users\O'Brien\[工作]\prompt.txt",
        ShellType::PowerShell,
    );

    assert_eq!(
        cmd,
        "codex resume --dangerously-bypass-approvals-and-sandbox --dangerously-bypass-hook-trust \
         00000000-0000-0000-0000-000000000000 \
         \"$(Get-Content -LiteralPath 'C:\\Users\\O''Brien\\[工作]\\prompt.txt' -Raw -Encoding UTF8)\""
    );
}

#[test]
fn prepare_codex_auth_preserves_unrelated_fields() {
    let tmp = TempDir::new().unwrap();
    let auth_path = tmp.path().join("auth.json");
    fs::write(
        &auth_path,
        r#"{"tokens":{"access_token":"tok"},"last_refresh":"2026-01-01T00:00:00Z"}"#,
    )
    .unwrap();

    prepare_codex_auth(&auth_path, "sk-new-key").unwrap();

    let auth: Value = serde_json::from_slice(&fs::read(&auth_path).unwrap()).unwrap();
    assert_eq!(auth["OPENAI_API_KEY"], "sk-new-key");
    assert_eq!(auth["auth_mode"], "apikey");
    assert_eq!(auth["tokens"]["access_token"], "tok");
    assert_eq!(auth["last_refresh"], "2026-01-01T00:00:00Z");
}

#[test]
fn prepare_codex_auth_does_not_overwrite_existing_auth_mode() {
    let tmp = TempDir::new().unwrap();
    let auth_path = tmp.path().join("auth.json");
    fs::write(&auth_path, r#"{"auth_mode":"Chatgpt"}"#).unwrap();

    prepare_codex_auth(&auth_path, "sk-new-key").unwrap();

    let auth: Value = serde_json::from_slice(&fs::read(&auth_path).unwrap()).unwrap();
    assert_eq!(auth["auth_mode"], "Chatgpt");
    assert_eq!(auth["OPENAI_API_KEY"], "sk-new-key");
}

#[test]
fn prepare_codex_auth_overwrites_stale_openai_api_key() {
    let tmp = TempDir::new().unwrap();
    let auth_path = tmp.path().join("auth.json");
    fs::write(
        &auth_path,
        r#"{"auth_mode":"apikey","OPENAI_API_KEY":"sk-old"}"#,
    )
    .unwrap();

    prepare_codex_auth(&auth_path, "sk-new").unwrap();

    let auth: Value = serde_json::from_slice(&fs::read(&auth_path).unwrap()).unwrap();
    assert_eq!(auth["OPENAI_API_KEY"], "sk-new");
}

#[cfg(unix)]
#[test]
fn prepare_codex_auth_writes_with_0600_perms() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = TempDir::new().unwrap();
    let auth_path = tmp.path().join(".codex/auth.json");

    prepare_codex_auth(&auth_path, "sk-test-key").unwrap();

    let mode = fs::metadata(&auth_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
}

#[test]
fn resolve_openai_api_key_returns_value_from_resolved_map() {
    let resolved = HashMap::from([(
        OsString::from("OPENAI_API_KEY"),
        OsString::from("sk-from-secret"),
    )]);
    assert_eq!(
        resolve_openai_api_key(&resolved).as_deref(),
        Some("sk-from-secret")
    );
}

#[test]
#[serial_test::serial]
fn resolve_openai_api_key_falls_back_to_env_var() {
    let prev = std::env::var(OPENAI_API_KEY_ENV).ok();
    // TODO: Audit that the environment access only happens in single-threaded code.
    unsafe { std::env::set_var(OPENAI_API_KEY_ENV, "sk-from-env") };

    let result = resolve_openai_api_key(&HashMap::new());

    match prev {
        // TODO: Audit that the environment access only happens in single-threaded code.
        Some(v) => unsafe { std::env::set_var(OPENAI_API_KEY_ENV, v) },
        // TODO: Audit that the environment access only happens in single-threaded code.
        None => unsafe { std::env::remove_var(OPENAI_API_KEY_ENV) },
    }
    assert_eq!(result.as_deref(), Some("sk-from-env"));
}

#[test]
#[serial_test::serial]
fn resolve_openai_api_key_returns_none_when_map_and_env_empty() {
    let prev = std::env::var(OPENAI_API_KEY_ENV).ok();
    // TODO: Audit that the environment access only happens in single-threaded code.
    unsafe { std::env::remove_var(OPENAI_API_KEY_ENV) };

    let result = resolve_openai_api_key(&HashMap::new());

    if let Some(v) = prev {
        // TODO: Audit that the environment access only happens in single-threaded code.
        unsafe { std::env::set_var(OPENAI_API_KEY_ENV, v) };
    }
    assert_eq!(result, None);
}

#[test]
#[serial_test::serial]
fn resolve_openai_api_key_prefers_env_over_resolved_map() {
    // Worker-injected env var wins over the resolved secret map because
    // build_secret_env_vars skips secrets that collide with process env.
    let prev = std::env::var(OPENAI_API_KEY_ENV).ok();
    // TODO: Audit that the environment access only happens in single-threaded code.
    unsafe { std::env::set_var(OPENAI_API_KEY_ENV, "sk-from-env") };
    let resolved = HashMap::from([(
        OsString::from("OPENAI_API_KEY"),
        OsString::from("sk-from-secret"),
    )]);

    let result = resolve_openai_api_key(&resolved);

    match prev {
        // TODO: Audit that the environment access only happens in single-threaded code.
        Some(v) => unsafe { std::env::set_var(OPENAI_API_KEY_ENV, v) },
        // TODO: Audit that the environment access only happens in single-threaded code.
        None => unsafe { std::env::remove_var(OPENAI_API_KEY_ENV) },
    }
    assert_eq!(result.as_deref(), Some("sk-from-env"));
}

#[test]
#[serial_test::serial]
fn resolve_openai_api_key_uses_resolved_map_when_env_empty() {
    let prev = std::env::var(OPENAI_API_KEY_ENV).ok();
    // TODO: Audit that the environment access only happens in single-threaded code.
    unsafe { std::env::set_var(OPENAI_API_KEY_ENV, "   ") };
    let resolved = HashMap::from([(
        OsString::from("OPENAI_API_KEY"),
        OsString::from("sk-from-secret"),
    )]);

    let result = resolve_openai_api_key(&resolved);

    match prev {
        // TODO: Audit that the environment access only happens in single-threaded code.
        Some(v) => unsafe { std::env::set_var(OPENAI_API_KEY_ENV, v) },
        // TODO: Audit that the environment access only happens in single-threaded code.
        None => unsafe { std::env::remove_var(OPENAI_API_KEY_ENV) },
    }
    assert_eq!(result.as_deref(), Some("sk-from-secret"));
}

#[test]
#[serial_test::serial]
fn prepare_codex_environment_config_honors_codex_home() {
    let tmp = TempDir::new().unwrap();
    let codex_home = tmp.path().join("codex-home");
    let working_dir = tmp.path().join("workspace");
    fs::create_dir_all(&working_dir).unwrap();
    let prev_codex_home = std::env::var(CODEX_HOME_ENV).ok();
    let prev_openai_api_key = std::env::var(OPENAI_API_KEY_ENV).ok();
    // TODO: Audit that the environment access only happens in single-threaded code.
    unsafe { std::env::set_var(CODEX_HOME_ENV, &codex_home) };
    // TODO: Audit that the environment access only happens in single-threaded code.
    unsafe { std::env::remove_var(OPENAI_API_KEY_ENV) };
    let resolved = HashMap::from([(
        OsString::from(OPENAI_API_KEY_ENV),
        OsString::from("sk-from-secret"),
    )]);

    let model_config = harness_model_config("gpt-5.5", None);
    let role_prompt = "# Project Coordinator\nTrack work items and relay decisions.";
    let result = prepare_codex_environment_config(
        &working_dir,
        Some(role_prompt),
        &resolved,
        &HashMap::new(),
        &ResolvedMCPServers::default(),
        Some(&model_config),
        None,
        HarnessTransport::Pty,
    );

    match prev_codex_home {
        // TODO: Audit that the environment access only happens in single-threaded code.
        Some(v) => unsafe { std::env::set_var(CODEX_HOME_ENV, v) },
        // TODO: Audit that the environment access only happens in single-threaded code.
        None => unsafe { std::env::remove_var(CODEX_HOME_ENV) },
    }
    match prev_openai_api_key {
        // TODO: Audit that the environment access only happens in single-threaded code.
        Some(v) => unsafe { std::env::set_var(OPENAI_API_KEY_ENV, v) },
        // TODO: Audit that the environment access only happens in single-threaded code.
        None => unsafe { std::env::remove_var(OPENAI_API_KEY_ENV) },
    }

    result.unwrap();
    assert_eq!(
        fs::read_to_string(codex_home.join(CODEX_AGENTS_OVERRIDE_FILE_NAME)).unwrap(),
        role_prompt
    );
    let auth: Value =
        serde_json::from_slice(&fs::read(codex_home.join(CODEX_AUTH_FILE_NAME)).unwrap()).unwrap();
    assert_eq!(auth["OPENAI_API_KEY"], "sk-from-secret");
    let cfg = read_codex_config(&codex_home.join(CODEX_CONFIG_TOML_FILE_NAME));
    assert_eq!(cfg["model"].as_str(), Some("gpt-5.5"));
    assert!(!cfg.contains_key("openai_base_url"));
    assert!(!tmp.path().join(CODEX_CONFIG_DIR).exists());
}

fn read_codex_config(path: &std::path::Path) -> toml::Table {
    let content = fs::read_to_string(path).unwrap();
    toml::from_str(&content).unwrap()
}

fn harness_model_config(model_id: &str, reasoning_level: Option<&str>) -> HarnessModelConfig {
    HarnessModelConfig {
        model_id: model_id.to_string(),
        reasoning_level: reasoning_level.map(str::to_string),
    }
}

#[test]
fn prepare_codex_config_toml_writes_fresh_config() {
    let tmp = TempDir::new().unwrap();
    let config_path = tmp.path().join(".codex/config.toml");
    let working_dir = tmp.path().join("workspace/proj");
    fs::create_dir_all(&working_dir).unwrap();

    prepare_codex_config_toml(
        &config_path,
        &working_dir,
        &ResolvedMCPServers::default(),
        None,
        None,
        HarnessTransport::Pty,
    )
    .unwrap();

    let canonical = working_dir.canonicalize().unwrap();
    let key = canonical.to_string_lossy().into_owned();
    let cfg = read_codex_config(&config_path);
    assert_eq!(cfg["check_for_update_on_startup"].as_bool(), Some(false));
    assert_eq!(cfg["agents"]["enabled"].as_bool(), Some(false));
    assert_eq!(cfg["features"]["multi_agent_v2"].as_bool(), Some(false));
    assert_eq!(
        cfg["projects"][&key]["trust_level"].as_str(),
        Some("trusted")
    );
}

#[test]
fn prepare_codex_config_toml_disables_existing_native_orchestration() {
    let tmp = TempDir::new().unwrap();
    let config_path = tmp.path().join("config.toml");
    let working_dir = tmp.path().join("workspace");
    fs::create_dir_all(&working_dir).unwrap();
    fs::write(
        &config_path,
        r#"
[agents]
enabled = true
max_threads = 8

[features]
multi_agent = true
multi_agent_v2 = true
web_search = true
"#,
    )
    .unwrap();

    prepare_codex_config_toml(
        &config_path,
        &working_dir,
        &ResolvedMCPServers::default(),
        None,
        None,
        HarnessTransport::Pty,
    )
    .unwrap();

    let cfg = read_codex_config(&config_path);
    assert_eq!(cfg["agents"]["enabled"].as_bool(), Some(false));
    assert_eq!(cfg["features"]["multi_agent_v2"].as_bool(), Some(false));
    assert_eq!(cfg["agents"]["max_threads"].as_integer(), Some(8));
    assert_eq!(cfg["features"]["web_search"].as_bool(), Some(true));
}

#[test]
fn prepare_codex_config_toml_preserves_unrelated_keys() {
    let tmp = TempDir::new().unwrap();
    let config_path = tmp.path().join("config.toml");
    let working_dir = tmp.path().join("workspace");
    fs::create_dir_all(&working_dir).unwrap();
    fs::write(
        &config_path,
        "model = \"gpt-5\"\n\n[projects.\"/other/path\"]\ntrust_level = \"trusted\"\n",
    )
    .unwrap();

    // Pass `None` — the `model` key is intentionally removed (managed
    // key), but unrelated keys like existing project entries are kept.
    prepare_codex_config_toml(
        &config_path,
        &working_dir,
        &ResolvedMCPServers::default(),
        None,
        None,
        HarnessTransport::Pty,
    )
    .unwrap();

    let canonical = working_dir.canonicalize().unwrap();
    let key = canonical.to_string_lossy().into_owned();
    let cfg = read_codex_config(&config_path);
    // `model` is a managed key — removed when no override is provided.
    assert!(!cfg.contains_key("model"));
    assert_eq!(
        cfg["projects"]["/other/path"]["trust_level"].as_str(),
        Some("trusted")
    );
    assert_eq!(
        cfg["projects"][&key]["trust_level"].as_str(),
        Some("trusted")
    );
}

#[test]
fn prepare_codex_config_toml_is_idempotent() {
    let tmp = TempDir::new().unwrap();
    let config_path = tmp.path().join("config.toml");
    let working_dir = tmp.path().join("workspace");
    fs::create_dir_all(&working_dir).unwrap();

    prepare_codex_config_toml(
        &config_path,
        &working_dir,
        &ResolvedMCPServers::default(),
        None,
        None,
        HarnessTransport::Pty,
    )
    .unwrap();
    let after_first = fs::read_to_string(&config_path).unwrap();
    prepare_codex_config_toml(
        &config_path,
        &working_dir,
        &ResolvedMCPServers::default(),
        None,
        None,
        HarnessTransport::Pty,
    )
    .unwrap();
    let after_second = fs::read_to_string(&config_path).unwrap();

    assert_eq!(after_first, after_second);
    let canonical = working_dir.canonicalize().unwrap();
    let key = canonical.to_string_lossy().into_owned();
    let cfg: toml::Table = toml::from_str(&after_second).unwrap();
    let projects = cfg["projects"].as_table().unwrap();
    assert_eq!(projects.len(), 1);
    assert_eq!(projects[&key]["trust_level"].as_str(), Some("trusted"));
}

#[test]
fn prepare_codex_config_toml_upgrades_untrusted_entry() {
    let tmp = TempDir::new().unwrap();
    let config_path = tmp.path().join("config.toml");
    let working_dir = tmp.path().join("workspace");
    fs::create_dir_all(&working_dir).unwrap();
    let canonical = working_dir.canonicalize().unwrap();
    let key = canonical.to_string_lossy().into_owned();
    // Use a TOML literal-string key ('...') so Windows backslashes in `key`
    // (e.g. `\\?\C:\...`) are not interpreted as escape sequences.
    fs::write(
        &config_path,
        format!("[projects.'{key}']\ntrust_level = \"untrusted\"\n"),
    )
    .unwrap();

    prepare_codex_config_toml(
        &config_path,
        &working_dir,
        &ResolvedMCPServers::default(),
        None,
        None,
        HarnessTransport::Pty,
    )
    .unwrap();

    let cfg = read_codex_config(&config_path);
    assert_eq!(
        cfg["projects"][&key]["trust_level"].as_str(),
        Some("trusted")
    );
}

#[test]
fn prepare_codex_config_toml_trusts_multiple_child_repos() {
    let tmp = TempDir::new().unwrap();
    let config_path = tmp.path().join("config.toml");
    let working_dir = tmp.path().join("workspace");
    let repo_a = working_dir.join("a");
    let repo_b = working_dir.join("b");
    fs::create_dir_all(repo_a.join(".git")).unwrap();
    fs::create_dir_all(repo_b.join(".git")).unwrap();

    prepare_codex_config_toml(
        &config_path,
        &working_dir,
        &ResolvedMCPServers::default(),
        None,
        None,
        HarnessTransport::Pty,
    )
    .unwrap();

    let cfg = read_codex_config(&config_path);
    let projects = cfg["projects"].as_table().unwrap();
    let canonical_a = repo_a.canonicalize().unwrap();
    let canonical_b = repo_b.canonicalize().unwrap();
    assert_eq!(
        projects[canonical_a.to_str().unwrap()]["trust_level"].as_str(),
        Some("trusted")
    );
    assert_eq!(
        projects[canonical_b.to_str().unwrap()]["trust_level"].as_str(),
        Some("trusted")
    );
}

#[test]
fn prepare_codex_config_toml_overwrites_stale_openai_base_url() {
    let tmp = TempDir::new().unwrap();
    let config_path = tmp.path().join("config.toml");
    let working_dir = tmp.path().join("workspace");
    fs::create_dir_all(&working_dir).unwrap();
    fs::write(
        &config_path,
        "openai_base_url = \"https://api.openai.com/v1\"\n",
    )
    .unwrap();

    prepare_codex_config_toml(
        &config_path,
        &working_dir,
        &ResolvedMCPServers::default(),
        None,
        Some("https://custom.api.openai.com/v1"),
        HarnessTransport::Pty,
    )
    .unwrap();

    let cfg = read_codex_config(&config_path);
    assert_eq!(
        cfg["openai_base_url"].as_str(),
        Some("https://custom.api.openai.com/v1")
    );
}

fn resolved(configs: HashMap<String, JSONMCPServer>) -> ResolvedMCPServers {
    ResolvedMCPServers {
        configs,
        ..Default::default()
    }
}

#[test]
fn write_codex_mcp_servers_applies_harness_settings() {
    let tmp = TempDir::new().unwrap();
    let config_path = tmp.path().join("config.toml");
    let working_dir = tmp.path().join("workspace");
    fs::create_dir_all(&working_dir).unwrap();

    let mut servers = resolved(HashMap::from([(
        "computer".to_string(),
        JSONMCPServer {
            transport_type: JSONTransportType::CLIServer {
                command: "oz".to_string(),
                args: vec!["computer-use-mcp".to_string()],
                env: HashMap::new(),
                working_directory: None,
            },
        },
    )]));
    servers.harness_settings.insert(
        "computer".to_string(),
        HarnessMcpSettings {
            forwarded_env_vars: vec!["WARP_API_KEY".to_string()],
            tool_timeout: Some(std::time::Duration::from_secs(600)),
            run_scoped: false,
            ..Default::default()
        },
    );
    prepare_codex_config_toml(
        &config_path,
        &working_dir,
        &servers,
        None,
        None,
        HarnessTransport::Pty,
    )
    .unwrap();

    let cfg = read_codex_config(&config_path);
    let mcp = &cfg["mcp_servers"]["computer"];
    let forwarded: Vec<_> = mcp["env_vars"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_str().unwrap())
        .collect();
    assert_eq!(forwarded, ["WARP_API_KEY"]);
    assert_eq!(mcp["tool_timeout_sec"].as_integer(), Some(600));
}

fn run_scoped_computer_use_servers() -> ResolvedMCPServers {
    let mut servers = resolved(HashMap::from([
        (
            "warp-computer-use".to_string(),
            JSONMCPServer {
                transport_type: JSONTransportType::CLIServer {
                    command: "/opt/oz".to_string(),
                    args: vec!["computer-use-mcp".to_string(), "--run-id".to_string()],
                    env: HashMap::from([("DISPLAY".to_string(), ":99".to_string())]),
                    working_directory: None,
                },
            },
        ),
        (
            "my-mcp".to_string(),
            JSONMCPServer {
                transport_type: JSONTransportType::SSEServer {
                    url: "https://example.com/mcp".to_string(),
                    headers: HashMap::new(),
                },
            },
        ),
    ]));
    servers.harness_settings.insert(
        "warp-computer-use".to_string(),
        HarnessMcpSettings {
            forwarded_env_vars: vec!["WARP_API_KEY".to_string()],
            tool_timeout: Some(std::time::Duration::from_secs(600)),
            run_scoped: true,
            ..Default::default()
        },
    );
    servers
}

#[test]
fn run_scoped_mcp_servers_are_not_written_to_config_toml() {
    let tmp = TempDir::new().unwrap();
    let config_path = tmp.path().join("config.toml");
    let working_dir = tmp.path().join("workspace");
    fs::create_dir_all(&working_dir).unwrap();

    let servers = run_scoped_computer_use_servers();
    prepare_codex_config_toml(
        &config_path,
        &working_dir,
        &servers,
        None,
        None,
        HarnessTransport::Pty,
    )
    .unwrap();

    let cfg = read_codex_config(&config_path);
    let mcp = cfg["mcp_servers"].as_table().unwrap();
    assert!(mcp.contains_key("my-mcp"));
    assert!(!mcp.contains_key("warp-computer-use"));
}

#[test]
fn run_scoped_mcp_servers_become_config_overrides() {
    let overrides = codex_config_overrides(&run_scoped_computer_use_servers(), None).unwrap();
    let [config_override] = overrides.as_slice() else {
        panic!("expected one override, got {overrides:?}");
    };
    let value = config_override
        .strip_prefix("mcp_servers.warp-computer-use=")
        .unwrap_or_else(|| panic!("unexpected override key: {config_override}"));

    let parsed: toml::Table = toml::from_str(&format!("entry = {value}")).unwrap();
    let entry = &parsed["entry"];
    assert_eq!(entry["command"].as_str(), Some("/opt/oz"));
    let args: Vec<_> = entry["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|arg| arg.as_str().unwrap())
        .collect();
    assert_eq!(args, ["computer-use-mcp", "--run-id"]);
    assert_eq!(entry["env"]["DISPLAY"].as_str(), Some(":99"));
    assert_eq!(entry["env_vars"][0].as_str(), Some("WARP_API_KEY"));
    assert_eq!(entry["tool_timeout_sec"].as_integer(), Some(600));
}

#[test]
fn write_codex_mcp_servers_cli_server() {
    let tmp = TempDir::new().unwrap();
    let config_path = tmp.path().join("config.toml");
    let working_dir = tmp.path().join("workspace");
    fs::create_dir_all(&working_dir).unwrap();

    let servers = HashMap::from([(
        "my-mcp".to_string(),
        JSONMCPServer {
            transport_type: JSONTransportType::CLIServer {
                command: "npx".to_string(),
                args: vec!["-y".to_string(), "@some/mcp".to_string()],
                env: HashMap::from([("TOKEN".to_string(), "abc".to_string())]),
                working_directory: None,
            },
        },
    )]);
    prepare_codex_config_toml(
        &config_path,
        &working_dir,
        &resolved(servers),
        None,
        None,
        HarnessTransport::Pty,
    )
    .unwrap();

    let cfg = read_codex_config(&config_path);
    let mcp = &cfg["mcp_servers"]["my-mcp"];
    assert_eq!(mcp["command"].as_str(), Some("npx"));
    let args: Vec<&str> = mcp["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(args, vec!["-y", "@some/mcp"]);
    assert_eq!(mcp["env"]["TOKEN"].as_str(), Some("abc"));
}

#[test]
fn write_codex_mcp_servers_sse_server() {
    let tmp = TempDir::new().unwrap();
    let config_path = tmp.path().join("config.toml");
    let working_dir = tmp.path().join("workspace");
    fs::create_dir_all(&working_dir).unwrap();

    let servers = HashMap::from([(
        "remote-mcp".to_string(),
        JSONMCPServer {
            transport_type: JSONTransportType::SSEServer {
                url: "https://mcp.example.com/sse".to_string(),
                headers: HashMap::from([("X-Key".to_string(), "val".to_string())]),
            },
        },
    )]);
    prepare_codex_config_toml(
        &config_path,
        &working_dir,
        &resolved(servers),
        None,
        None,
        HarnessTransport::Pty,
    )
    .unwrap();

    let cfg = read_codex_config(&config_path);
    let mcp = &cfg["mcp_servers"]["remote-mcp"];
    assert_eq!(mcp["url"].as_str(), Some("https://mcp.example.com/sse"));
    assert_eq!(mcp["http_headers"]["X-Key"].as_str(), Some("val"));
}

#[test]
fn write_codex_mcp_servers_cli_server_with_cwd() {
    let tmp = TempDir::new().unwrap();
    let config_path = tmp.path().join("config.toml");
    let working_dir = tmp.path().join("workspace");
    fs::create_dir_all(&working_dir).unwrap();

    let servers = HashMap::from([(
        "my-mcp".to_string(),
        JSONMCPServer {
            transport_type: JSONTransportType::CLIServer {
                command: "node".to_string(),
                args: vec!["server.js".to_string()],
                env: HashMap::new(),
                working_directory: Some("/opt/mcp-server".to_string()),
            },
        },
    )]);
    prepare_codex_config_toml(
        &config_path,
        &working_dir,
        &resolved(servers),
        None,
        None,
        HarnessTransport::Pty,
    )
    .unwrap();

    let cfg = read_codex_config(&config_path);
    let mcp = &cfg["mcp_servers"]["my-mcp"];
    assert_eq!(mcp["command"].as_str(), Some("node"));
    assert_eq!(mcp["cwd"].as_str(), Some("/opt/mcp-server"));
}

#[test]
fn write_codex_mcp_servers_cli_server_without_cwd_omits_key() {
    let tmp = TempDir::new().unwrap();
    let config_path = tmp.path().join("config.toml");
    let working_dir = tmp.path().join("workspace");
    fs::create_dir_all(&working_dir).unwrap();

    let servers = HashMap::from([(
        "my-mcp".to_string(),
        JSONMCPServer {
            transport_type: JSONTransportType::CLIServer {
                command: "npx".to_string(),
                args: vec![],
                env: HashMap::new(),
                working_directory: None,
            },
        },
    )]);
    prepare_codex_config_toml(
        &config_path,
        &working_dir,
        &resolved(servers),
        None,
        None,
        HarnessTransport::Pty,
    )
    .unwrap();

    let cfg = read_codex_config(&config_path);
    let mcp = &cfg["mcp_servers"]["my-mcp"];
    assert!(mcp.get("cwd").is_none());
}

#[test]
fn prepare_codex_config_toml_writes_model_when_specified() {
    // A non-default model id is written to the top-level `model` key so Codex pins it
    // for new sessions launched from this `~/.codex/config.toml`. Even for the
    // current target model, we stamp a self-referential migration entry so the
    // upgrade prompt is suppressed regardless of what the user selected.
    let tmp = TempDir::new().unwrap();
    let config_path = tmp.path().join("config.toml");
    let working_dir = tmp.path().join("workspace");
    fs::create_dir_all(&working_dir).unwrap();

    prepare_codex_config_toml(
        &config_path,
        &working_dir,
        &ResolvedMCPServers::default(),
        Some(&harness_model_config("gpt-5.5", None)),
        None,
        HarnessTransport::Pty,
    )
    .unwrap();

    let cfg = read_codex_config(&config_path);
    assert_eq!(cfg["model"].as_str(), Some("gpt-5.5"));
    assert_eq!(
        cfg["notice"]["model_migrations"]["gpt-5.5"].as_str(),
        Some(CODEX_MODEL_MIGRATIONS_TARGET),
    );
}

#[test]
fn prepare_codex_config_toml_writes_model_migration_for_older_model() {
    // For an older model id, the migration entry maps it to the current target
    // so Codex's "choose a newer model" prompt is suppressed at session launch.
    let tmp = TempDir::new().unwrap();
    let config_path = tmp.path().join("config.toml");
    let working_dir = tmp.path().join("workspace");
    fs::create_dir_all(&working_dir).unwrap();

    prepare_codex_config_toml(
        &config_path,
        &working_dir,
        &ResolvedMCPServers::default(),
        Some(&harness_model_config("gpt-5.2", None)),
        None,
        HarnessTransport::Pty,
    )
    .unwrap();

    let cfg = read_codex_config(&config_path);
    assert_eq!(cfg["model"].as_str(), Some("gpt-5.2"));
    assert_eq!(
        cfg["notice"]["model_migrations"]["gpt-5.2"].as_str(),
        Some(CODEX_MODEL_MIGRATIONS_TARGET),
    );
}

#[test]
fn prepare_codex_config_toml_skips_model_for_default_sentinel() {
    // The literal "default" sentinel means "let Codex pick its own default model";
    // we should NOT write a `model` key (or a migration entry) in that case.
    let tmp = TempDir::new().unwrap();
    let config_path = tmp.path().join("config.toml");
    let working_dir = tmp.path().join("workspace");
    fs::create_dir_all(&working_dir).unwrap();

    prepare_codex_config_toml(
        &config_path,
        &working_dir,
        &ResolvedMCPServers::default(),
        Some(&harness_model_config("default", None)),
        None,
        HarnessTransport::Pty,
    )
    .unwrap();

    let cfg = read_codex_config(&config_path);
    assert!(
        cfg.get("model").is_none(),
        "`model` should not be written for the default sentinel"
    );
    assert!(
        cfg.get("notice").is_none(),
        "`[notice]` table should not be written without a pinned model id"
    );
}

#[test]
fn prepare_codex_config_toml_skips_model_when_none() {
    // No model id supplied means the user didn't pick one; we should not write a
    // `model` key or any `[notice.model_migrations]` entries.
    let tmp = TempDir::new().unwrap();
    let config_path = tmp.path().join("config.toml");
    let working_dir = tmp.path().join("workspace");
    fs::create_dir_all(&working_dir).unwrap();

    prepare_codex_config_toml(
        &config_path,
        &working_dir,
        &ResolvedMCPServers::default(),
        None,
        None,
        HarnessTransport::Pty,
    )
    .unwrap();

    let cfg = read_codex_config(&config_path);
    assert!(
        cfg.get("model").is_none(),
        "`model` should not be written when no override is supplied"
    );
    assert!(
        cfg.get("notice").is_none(),
        "`[notice]` table should not be written without a pinned model id"
    );
}

#[test]
fn prepare_codex_config_toml_pins_acp_model_without_migration() {
    let tmp = TempDir::new().unwrap();
    let config_path = tmp.path().join("config.toml");
    let working_dir = tmp.path().join("workspace");
    fs::create_dir_all(&working_dir).unwrap();

    prepare_codex_config_toml(
        &config_path,
        &working_dir,
        &ResolvedMCPServers::default(),
        Some(&harness_model_config("gpt-5.5", Some("medium"))),
        None,
        HarnessTransport::Acp,
    )
    .unwrap();

    let cfg = read_codex_config(&config_path);
    assert_eq!(cfg["model"].as_str(), Some("gpt-5.5"));
    assert_eq!(cfg["model_reasoning_effort"].as_str(), Some("medium"));
    assert!(cfg.get("notice").is_none());
    assert_eq!(cfg["project_doc_max_bytes"].as_integer(), Some(262144));
}

#[test]
fn prepare_codex_config_toml_removes_stale_model_config_when_none() {
    let tmp = TempDir::new().unwrap();
    let config_path = tmp.path().join("config.toml");
    let working_dir = tmp.path().join("workspace");
    fs::create_dir_all(&working_dir).unwrap();
    fs::write(
        &config_path,
        "model = \"old\"\nmodel_reasoning_effort = \"high\"\nproject_doc_max_bytes = 32768\n",
    )
    .unwrap();

    prepare_codex_config_toml(
        &config_path,
        &working_dir,
        &ResolvedMCPServers::default(),
        None,
        None,
        HarnessTransport::Pty,
    )
    .unwrap();

    let cfg = read_codex_config(&config_path);
    assert!(cfg.get("model_reasoning_effort").is_none());
    assert!(cfg.get("model").is_none());
    assert_eq!(cfg["project_doc_max_bytes"].as_integer(), Some(262144));
}

#[test]
fn find_child_git_repos_returns_only_repo_children() {
    let tmp = TempDir::new().unwrap();
    let workspace = tmp.path().join("workspace");
    let repo = workspace.join("repo");
    let other = workspace.join("other");
    fs::create_dir_all(repo.join(".git")).unwrap();
    fs::create_dir_all(&other).unwrap();

    let found = find_child_git_repos(&workspace);
    let canonical_repo = repo.canonicalize().unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].canonicalize().unwrap(), canonical_repo);
}

#[test]
fn find_child_git_repos_returns_empty_when_dir_missing() {
    let tmp = TempDir::new().unwrap();
    let missing = tmp.path().join("does-not-exist");
    assert!(find_child_git_repos(&missing).is_empty());
}

#[test]
fn codex_command_with_session_id_invokes_resume_subcommand() {
    let uuid = Uuid::new_v4();
    let cmd = codex_command(
        "codex",
        &[],
        Some(&uuid),
        "/tmp/prompt.txt",
        ShellType::Bash,
    );
    assert!(
        cmd.contains(&format!(
            "resume --dangerously-bypass-approvals-and-sandbox --dangerously-bypass-hook-trust {uuid}"
        )),
        "resume command should pass UUID to `resume`: {cmd}"
    );
    assert!(
        cmd.contains("\"$(cat '/tmp/prompt.txt')\""),
        "resume command should pipe prompt: {cmd}"
    );
}

#[test]
fn codex_command_without_session_id_bypasses_hook_trust() {
    let cmd = codex_command("codex", &[], None, "/tmp/prompt.txt", ShellType::Bash);
    assert!(
        cmd.contains("--dangerously-bypass-approvals-and-sandbox"),
        "command should bypass approvals and sandbox: {cmd}"
    );
    assert!(
        cmd.contains("--dangerously-bypass-hook-trust"),
        "command should bypass hook trust for driver-installed hooks: {cmd}"
    );
    assert!(
        cmd.contains("\"$(cat '/tmp/prompt.txt')\""),
        "command should pipe prompt: {cmd}"
    );
}

#[tokio::test]
async fn fetch_resume_payload_maps_404_to_resume_state_missing() {
    let mut mock = MockHarnessSupportClient::new();
    mock.expect_fetch_transcript()
        .returning(|| Err(anyhow::anyhow!("upstream returned status 404")));
    let conversation_id = ServerConversationToken::new("test-conversation-id".to_string());

    let result = CodexHarness
        .fetch_resume_payload(&conversation_id, Arc::new(mock))
        .await;

    match result {
        Err(AgentDriverError::ConversationResumeStateMissing { harness, .. }) => {
            assert_eq!(harness, "codex");
        }
        other => panic!("expected ConversationResumeStateMissing, got {other:?}"),
    }
}

#[tokio::test]
async fn fetch_resume_payload_maps_other_errors_to_load_failed() {
    let mut mock = MockHarnessSupportClient::new();
    mock.expect_fetch_transcript()
        .returning(|| Err(anyhow::anyhow!("connection reset")));
    let conversation_id = ServerConversationToken::new("test-conversation-id".to_string());

    let result = CodexHarness
        .fetch_resume_payload(&conversation_id, Arc::new(mock))
        .await;

    assert!(
        matches!(result, Err(AgentDriverError::ConversationLoadFailed(_))),
        "expected ConversationLoadFailed, got {result:?}"
    );
}

#[test]
#[serial_test::serial]
fn resolve_openai_base_url_from_secret_returns_base_url_when_typed_secret_active() {
    // When the typed OpenAI secret is the active API key source, the base URL
    // should be extracted from the structured secret.
    let prev = std::env::var(OPENAI_API_KEY_ENV).ok();
    // TODO: Audit that the environment access only happens in single-threaded code.
    unsafe { std::env::remove_var(OPENAI_API_KEY_ENV) };

    let secrets = HashMap::from([(
        "openai-key".to_string(),
        ManagedSecretValue::openai_api_key(
            "sk-test",
            Some("https://us.api.openai.com/v1".to_string()),
        ),
    )]);
    let resolved_env =
        HashMap::from([(OsString::from("OPENAI_API_KEY"), OsString::from("sk-test"))]);

    let result = resolve_openai_base_url_from_secret(&secrets, &resolved_env);

    if let Some(v) = prev {
        // TODO: Audit that the environment access only happens in single-threaded code.
        unsafe { std::env::set_var(OPENAI_API_KEY_ENV, v) };
    }
    assert_eq!(result.as_deref(), Some("https://us.api.openai.com/v1"));
}

#[test]
#[serial_test::serial]
fn resolve_openai_base_url_from_secret_returns_none_when_worker_env_wins() {
    // When a worker-injected OPENAI_API_KEY already exists in process env,
    // the typed-secret base_url should NOT be applied.
    let prev = std::env::var(OPENAI_API_KEY_ENV).ok();
    // TODO: Audit that the environment access only happens in single-threaded code.
    unsafe { std::env::set_var(OPENAI_API_KEY_ENV, "sk-worker-key") };

    let secrets = HashMap::from([(
        "openai-key".to_string(),
        ManagedSecretValue::openai_api_key(
            "sk-secret",
            Some("https://us.api.openai.com/v1".to_string()),
        ),
    )]);
    let resolved_env = HashMap::new();

    let result = resolve_openai_base_url_from_secret(&secrets, &resolved_env);

    match prev {
        // TODO: Audit that the environment access only happens in single-threaded code.
        Some(v) => unsafe { std::env::set_var(OPENAI_API_KEY_ENV, v) },
        // TODO: Audit that the environment access only happens in single-threaded code.
        None => unsafe { std::env::remove_var(OPENAI_API_KEY_ENV) },
    }
    assert_eq!(result, None);
}

#[test]
#[serial_test::serial]
fn resolve_openai_base_url_from_secret_returns_none_when_no_base_url() {
    // When the typed OpenAI secret has no base_url, None is returned.
    let prev = std::env::var(OPENAI_API_KEY_ENV).ok();
    // TODO: Audit that the environment access only happens in single-threaded code.
    unsafe { std::env::remove_var(OPENAI_API_KEY_ENV) };

    let secrets = HashMap::from([(
        "openai-key".to_string(),
        ManagedSecretValue::openai_api_key("sk-test", None),
    )]);
    let resolved_env =
        HashMap::from([(OsString::from("OPENAI_API_KEY"), OsString::from("sk-test"))]);

    let result = resolve_openai_base_url_from_secret(&secrets, &resolved_env);

    if let Some(v) = prev {
        // TODO: Audit that the environment access only happens in single-threaded code.
        unsafe { std::env::set_var(OPENAI_API_KEY_ENV, v) };
    }
    assert_eq!(result, None);
}

#[test]
#[serial_test::serial]
fn resolve_openai_base_url_from_secret_returns_none_when_api_key_not_in_resolved() {
    // When OPENAI_API_KEY is not in the resolved env vars (e.g. the secret was
    // skipped due to collision), the base URL should not be applied.
    let prev = std::env::var(OPENAI_API_KEY_ENV).ok();
    // TODO: Audit that the environment access only happens in single-threaded code.
    unsafe { std::env::remove_var(OPENAI_API_KEY_ENV) };

    let secrets = HashMap::from([(
        "openai-key".to_string(),
        ManagedSecretValue::openai_api_key(
            "sk-test",
            Some("https://us.api.openai.com/v1".to_string()),
        ),
    )]);
    let resolved_env = HashMap::new();

    let result = resolve_openai_base_url_from_secret(&secrets, &resolved_env);

    if let Some(v) = prev {
        // TODO: Audit that the environment access only happens in single-threaded code.
        unsafe { std::env::set_var(OPENAI_API_KEY_ENV, v) };
    }
    assert_eq!(result, None);
}

#[tokio::test]
async fn fetch_resume_payload_returns_codex_variant_on_success() {
    let uuid = Uuid::new_v4();
    let envelope = CodexTranscriptEnvelope {
        cwd: "/cloud/work".into(),
        session_id: uuid,
        codex_version: Some("0.55.0".to_string()),
        session_start_timestamp: None,
        entries: vec![serde_json::json!({"type": "event_msg"})],
    };
    let bytes = serde_json::to_vec(&envelope).unwrap();

    let mut mock = MockHarnessSupportClient::new();
    mock.expect_fetch_transcript()
        .returning(move || Ok(bytes::Bytes::from(bytes.clone())));
    let conversation_id = ServerConversationToken::new("test-conversation-id".to_string());

    let payload = CodexHarness
        .fetch_resume_payload(&conversation_id, Arc::new(mock))
        .await
        .unwrap()
        .unwrap();

    match payload {
        ResumePayload::Codex(info) => {
            assert_eq!(info.session_id, uuid);
            assert_eq!(info.conversation_id, conversation_id);
            assert_eq!(info.envelope.codex_version.as_deref(), Some("0.55.0"));
        }
        other => panic!("expected ResumePayload::Codex, got {other:?}"),
    }
}

#[test]
fn codex_command_passes_config_overrides_to_new_and_resumed_sessions() {
    let config_override = r#"mcp_servers.warp-computer-use={ command = "/opt/o'z" }"#.to_string();
    let uuid = Uuid::new_v4();
    for session_id in [None, Some(&uuid)] {
        let cmd = codex_command(
            "codex",
            std::slice::from_ref(&config_override),
            session_id,
            "/tmp/prompt.txt",
            ShellType::Bash,
        );
        let words = shell_words::split(&cmd).unwrap();
        let flag = words
            .iter()
            .position(|word| word == "-c")
            .unwrap_or_else(|| panic!("command should pass -c: {cmd}"));
        assert_eq!(words[flag + 1], config_override, "{cmd}");
        assert_eq!(
            words[flag + 2],
            "--dangerously-bypass-approvals-and-sandbox",
            "{cmd}"
        );
        let expected_prefix: &[&str] = match session_id {
            Some(_) => &["codex", "resume"],
            None => &["codex"],
        };
        assert_eq!(&words[..flag], expected_prefix, "{cmd}");
    }
}

#[test]
#[serial_test::serial]
fn gateway_context_override_is_scoped_to_the_codex_invocation() {
    let home = TempDir::new().unwrap();
    let previous = std::env::var_os(CODEX_HOME_ENV);
    unsafe { std::env::set_var(CODEX_HOME_ENV, home.path()) };
    let gateway: ResolvedGateway = serde_json::from_value(serde_json::json!({
        "version": 1, "modelId": Uuid::new_v4(), "protocol": "OPENAI_RESPONSES", "baseUrl": "https://gateway.example/v1", "model": "deployment", "credential": {"type":"api_key", "apiKey":"test-key"},
        "modelConfiguration": {"contextWindow":1000000, "maxOutputTokens":128000, "vision":true}
    })).unwrap();
    let result = codex_config_overrides(&ResolvedMCPServers::default(), Some(&gateway));
    match previous {
        Some(value) => unsafe { std::env::set_var(CODEX_HOME_ENV, value) },
        None => unsafe { std::env::remove_var(CODEX_HOME_ENV) },
    }
    let overrides = result.unwrap();
    let command = codex_command("codex", &overrides, None, "/tmp/prompt", ShellType::Bash);
    assert!(command.contains("model_context_window=1000000"));
    let words = shell_words::split(&command).unwrap();
    let catalog_override = words
        .iter()
        .find(|word| word.starts_with("model_catalog_json="))
        .unwrap();
    let doc: toml_edit::DocumentMut = catalog_override.parse().unwrap();
    let catalog: Value =
        serde_json::from_slice(&fs::read(doc[CODEX_MODEL_CATALOG_KEY].as_str().unwrap()).unwrap())
            .unwrap();
    assert_eq!(catalog["models"][0]["max_context_window"], 1000000);
    assert!(!home.path().join(CODEX_CONFIG_TOML_FILE_NAME).exists());
    assert!(
        codex_config_overrides(&ResolvedMCPServers::default(), None)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn gateway_catalog_preserves_configured_models_and_isolates_limits() {
    let home = TempDir::new().unwrap();
    let original = serde_json::json!({"models": [
        {"slug": "deployment", "context_window": 272000, "supported_reasoning_levels": [{"effort": "high"}], "model_messages": {"instructions_template": "custom instructions"}},
        {"slug": "unrelated", "context_window": 64000}
    ]});
    fs::write(
        home.path().join("custom.json"),
        serde_json::to_vec(&original).unwrap(),
    )
    .unwrap();
    let config = "model_catalog_json = 'custom.json'\n";
    fs::write(home.path().join(CODEX_CONFIG_TOML_FILE_NAME), config).unwrap();
    let mut gateway: ResolvedGateway = serde_json::from_value(serde_json::json!({
        "version": 1, "modelId": Uuid::new_v4(), "protocol": "OPENAI_RESPONSES", "baseUrl": "https://gateway.example/v1", "model": "deployment", "credential": {"type":"api_key", "apiKey":"test-key"},
        "modelConfiguration": {"contextWindow":1000000, "maxOutputTokens":128000, "vision":true}
    })).unwrap();
    let first_path = prepare_codex_gateway_model_catalog(home.path(), &gateway).unwrap();
    gateway.model_configuration.as_mut().unwrap().context_window = 128000;
    let second_path = prepare_codex_gateway_model_catalog(home.path(), &gateway).unwrap();
    let first: Value = serde_json::from_slice(&fs::read(first_path).unwrap()).unwrap();
    let second: Value = serde_json::from_slice(&fs::read(second_path).unwrap()).unwrap();

    assert_eq!(first["models"][0]["max_context_window"], 1000000);
    assert_eq!(second["models"][0]["max_context_window"], 128000);
    assert_eq!(
        first["models"][0]["supported_reasoning_levels"],
        original["models"][0]["supported_reasoning_levels"]
    );
    assert_eq!(
        first["models"][0]["model_messages"],
        original["models"][0]["model_messages"]
    );
    assert_eq!(first["models"][1], original["models"][1]);
    assert_eq!(
        fs::read_to_string(home.path().join(CODEX_CONFIG_TOML_FILE_NAME)).unwrap(),
        config
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(home.path().join("custom.json")).unwrap())
            .unwrap(),
        original
    );
}
