/// Git credentials management for cloud agent sandboxes.
///
/// This module handles:
/// - Writing provider credentials to `~/.git-credentials`, GitHub credentials
///   to the `gh` config directory, and refresh-safe Azure CLI authentication.
/// - One-time git configuration (read-only credentials, SSH→HTTPS URL rewrites).
/// - Configuring the git user identity from the server-returned username/email.
/// - An async refresh loop that periodically fetches a fresh token from the
///   server and overwrites the credential files, keeping long-running agents
///   authenticated for their entire duration.
use std::{
    collections::{BTreeMap, HashMap},
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
// Use the project's allowed Command wrapper (not std::process::Command, which is
// disallowed by clippy rules because it flashes a terminal window on Windows).
use command::blocking::Command as BlockingCommand;
use instant::Instant;
use warp_isolation_platform::IsolationPlatformError;
use warp_util::path::resolve_executable;
use warpui::r#async::Timer;

use crate::server::server_api::ai::{
    AIClient, GitCredential, TaskGitCredentialsError, TaskGitCredentialsResponse,
};

pub(crate) mod restricted;
pub(crate) use restricted::{
    ManagedStoreOwner, RunGitHubCredentialMode, bootstrap_restricted_credentials,
    close_restricted_credentials, credential_mode, restricted_child_environment,
    validate_restricted_child_environment,
};

/// How long to wait between credential refresh attempts (~50 minutes, staying
/// well ahead of the shortest-lived one-hour token expiry).
pub(crate) const GIT_CREDENTIALS_REFRESH_INTERVAL: Duration = Duration::from_secs(50 * 60);
pub(crate) const GIT_CREDENTIALS_BOOTSTRAP_BACKOFF: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
];
const GIT_CREDENTIALS_REFRESH_BACKOFF: [Duration; 3] = [
    Duration::from_secs(60),
    Duration::from_secs(2 * 60),
    Duration::from_secs(4 * 60),
];
/// How long after a credential's `refresh_after` to fetch, so the request does not arrive just
/// before the server starts to replace the token.
const REFRESH_AFTER_MARGIN: Duration = Duration::from_secs(5);
/// Shortest wait before a scheduled refresh, so a `refresh_after` that stays in the past cannot
/// cause a tight fetch loop.
const MIN_REFRESH_INTERVAL: Duration = Duration::from_secs(60);
/// How many consecutive refreshes a `refresh_after` in the past can bring forward before the
/// loop goes back to the fixed interval.
const MAX_EARLY_REFRESHES: u32 = 5;

const DEFAULT_GIT_NAME: &str = "Warp";
const DEFAULT_GIT_EMAIL: &str = "agent@warp.dev";
pub(super) const READ_ONLY_CREDENTIAL_HELPER: &str =
    r#"!f() { test "$1" = get && exec git credential-store get; }; f"#;
const GITHUB_HOST: &str = "github.com";
const GH_HOSTS_FILENAME: &str = "hosts.yml";
const GLAB_HOST: &str = "gitlab.com";
const GLAB_CONFIG_FILENAME: &str = "config.yml";
const MANAGED_AUTH_CONFIGURATION: &[&str] = &[
    "WARP_GIT_AUTH_DIR",
    "WARP_GIT_AUTH_BINDING",
    "WARP_GIT_AUTH_PID",
    "GIT_CONFIG_GLOBAL",
    "GIT_CONFIG_NOSYSTEM",
    "GH_CONFIG_DIR",
    "GLAB_CONFIG_DIR",
];
const MANAGED_AUTH_OVERRIDES: &[&str] = &[
    "GH_TOKEN",
    "GITHUB_TOKEN",
    "GH_ENTERPRISE_TOKEN",
    "GITHUB_ENTERPRISE_TOKEN",
    "GH_HOST",
    "GITHUB_ACCESS_TOKEN",
    "GITHUB_PERSONAL_ACCESS_TOKEN",
    "GITLAB_TOKEN",
    "GITLAB_ACCESS_TOKEN",
    "OAUTH_TOKEN",
    "GLAB_TOKEN",
    "GITLAB_HOST",
    "GL_HOST",
    "GIT_CONFIG",
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_CONFIG_SYSTEM",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
];
const AZURE_DEVOPS_HOST: &str = "dev.azure.com";
const AZURE_DEVOPS_AUTH_DIR: &str = "azure-devops";
const AZURE_DEVOPS_TOKEN_FILENAME: &str = "entra-token";
const AZURE_DEVOPS_BIN_DIR: &str = "bin";
const AZURE_CLI_FILENAME: &str = "az";

/// Whether a `TaskGitCredentialsError` is worth retrying. Platform errors
/// defer to the server's `retryable` flag; request-layer errors are retried
/// unless they indicate the sandbox has no isolation platform at all, since
/// retrying can never succeed in that case.
pub(crate) fn is_retryable(error: &TaskGitCredentialsError) -> bool {
    match error {
        TaskGitCredentialsError::Platform { info, .. } => info.retryable,
        TaskGitCredentialsError::Request(error) => !error
            .downcast_ref::<IsolationPlatformError>()
            .is_some_and(|error| {
                matches!(error, IsolationPlatformError::NoIsolationPlatformDetected)
            }),
        TaskGitCredentialsError::Unstructured { .. } => false,
    }
}

/// Fails fast with `NoIsolationPlatformDetected` when no workload token can
/// plausibly be issued, instead of waiting for the request to fail
/// asynchronously. This accepts both a detected platform with its own
/// issuance mechanism and a platform-agnostic token configured via
/// `WARP_WORKLOAD_TOKEN`, matching `issue_workload_token`'s own resolution,
/// so it only short-circuits attempts that are guaranteed to fail.
pub(crate) fn ensure_workload_token_available() -> Result<(), TaskGitCredentialsError> {
    if !warp_isolation_platform::workload_token_available() {
        return Err(TaskGitCredentialsError::Request(
            IsolationPlatformError::NoIsolationPlatformDetected.into(),
        ));
    }
    Ok(())
}

fn replace_secret_file(path: &Path, content: &str) -> Result<()> {
    use std::io::Write as _;

    let mut replacement = tempfile::Builder::new()
        .prefix(".oz-credential-")
        .tempfile_in(path.parent().context("Credential file has no parent")?)?;
    replacement.write_all(content.as_bytes())?;
    replacement.as_file().sync_all()?;
    replacement.persist(path).map_err(|error| error.error)?;
    Ok(())
}

fn read_cli_configuration(path: &Path) -> Result<serde_yaml::Mapping> {
    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error.into()),
    };
    if content.trim().is_empty() {
        return Ok(serde_yaml::Mapping::new());
    }
    serde_yaml::from_str(&content)
        .map_err(|_| anyhow::anyhow!("Invalid CLI credential configuration"))
}

fn update_cli_host(
    configuration: &mut serde_yaml::Mapping,
    host: &str,
    fields: impl IntoIterator<Item = (&'static str, String)>,
) -> Result<()> {
    let entry = configuration
        .entry(host.into())
        .or_insert_with(|| serde_yaml::Mapping::new().into());
    let entry = entry
        .as_mapping_mut()
        .context("Invalid CLI host configuration")?;
    for (key, value) in fields {
        entry.insert(key.into(), value.into());
    }
    Ok(())
}

pub(crate) fn protect_managed_auth_environment(env: &mut HashMap<OsString, OsString>) {
    if std::env::var_os("WARP_GIT_AUTH_DIR").is_none() {
        return;
    }
    // Git treats an empty GIT_DIR as a repository path, not an absent override.
    env.retain(|name, _| {
        name.to_str()
            .is_none_or(|name| !managed_auth_environment_key(name))
    });
    for &name in MANAGED_AUTH_CONFIGURATION {
        if let Some(value) = std::env::var_os(name) {
            env.insert(name.into(), value);
        }
    }
    env.insert("GIT_CONFIG_COUNT".into(), "0".into());
}

pub(super) fn managed_auth_environment_key(key: &str) -> bool {
    MANAGED_AUTH_CONFIGURATION
        .iter()
        .chain(MANAGED_AUTH_OVERRIDES)
        .any(|name| {
            if cfg!(windows) {
                key.eq_ignore_ascii_case(name)
            } else {
                key == *name
            }
        })
}

fn home_dir() -> Result<PathBuf> {
    if let Some(root) = std::env::var_os("WARP_GIT_AUTH_DIR") {
        return Ok(root.into());
    }
    git_user_home()
}

fn git_user_home() -> Result<PathBuf> {
    let home = if cfg!(windows) {
        git_home_dir(|key| std::env::var_os(key))
    } else {
        None
    };
    home.or_else(dirs::home_dir)
        .ok_or_else(|| anyhow::anyhow!("Could not determine home directory"))
}

#[cfg(not(target_family = "wasm"))]
pub(crate) struct ManagedAuthScope(PathBuf);

#[cfg(not(target_family = "wasm"))]
impl Drop for ManagedAuthScope {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(not(target_family = "wasm"))]
pub(crate) fn isolate_managed_auth(binding: &str) -> Result<ManagedAuthScope> {
    let temporary_root = dunce::canonicalize(std::env::temp_dir())?;
    if std::env::var("WARP_GIT_AUTH_BINDING").as_deref() == Ok(binding) {
        let root = PathBuf::from(
            std::env::var_os("WARP_GIT_AUTH_DIR")
                .context("Missing managed Git authentication directory")?,
        );
        anyhow::ensure!(
            root.parent() == Some(temporary_root.as_path())
                && root
                    .file_name()
                    .and_then(OsStr::to_str)
                    .is_some_and(|name| name.starts_with("oz-git-auth-"))
                && std::fs::symlink_metadata(&root)?.is_dir()
                && dunce::canonicalize(&root)? == root
                && std::env::var_os("GIT_CONFIG_GLOBAL").as_deref()
                    == Some(root.join(".gitconfig").as_os_str())
                && std::env::var_os("GH_CONFIG_DIR").as_deref()
                    == Some(root.join("gh").as_os_str())
                && std::env::var_os("GLAB_CONFIG_DIR").as_deref()
                    == Some(root.join(".config/glab-cli").as_os_str())
                && std::env::var_os("GIT_CONFIG_NOSYSTEM").as_deref() == Some(OsStr::new("1"))
                && MANAGED_AUTH_OVERRIDES
                    .iter()
                    .all(|name| std::env::var_os(name).is_none()),
            "Invalid managed Git authentication directory"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            let metadata = std::fs::symlink_metadata(&root)?;
            anyhow::ensure!(
                metadata.uid() == nix::unistd::Uid::effective().as_raw()
                    && metadata.mode() & 0o077 == 0
                    && std::env::var("WARP_GIT_AUTH_PID").as_deref()
                        == Ok(std::process::id().to_string().as_str()),
                "Invalid managed Git authentication process"
            );
        }
        return Ok(ManagedAuthScope(root));
    }
    let directory = tempfile::Builder::new()
        .prefix("oz-git-auth-")
        .tempdir_in(temporary_root)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700))?;
    }
    let root = directory.path();
    write_secret_file(&root.join(".gitconfig"), "")?;
    let mut command = BlockingCommand::new(std::env::current_exe()?);
    command
        .args(std::env::args_os().skip(1))
        .env("WARP_GIT_AUTH_BINDING", binding)
        .env("WARP_GIT_AUTH_DIR", root)
        .env("GIT_CONFIG_GLOBAL", root.join(".gitconfig"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GH_CONFIG_DIR", root.join("gh"))
        .env("GLAB_CONFIG_DIR", root.join(".config/glab-cli"));
    for &name in MANAGED_AUTH_OVERRIDES {
        command.env_remove(name);
    }
    // Direct runner cancellation targets this PID. Re-exec also avoids changing a multithreaded
    // process's environment while retaining the runner's shared HOME.
    #[cfg(unix)]
    {
        use command::unix::CommandExt as _;
        command.env("WARP_GIT_AUTH_PID", std::process::id().to_string());
        Err(command.exec()).context("Failed to enter managed Git authentication scope")
    }
    #[cfg(windows)]
    {
        let status = command
            .status()
            .context("Failed to enter managed Git authentication scope")?;
        drop(directory);
        std::process::exit(status.code().unwrap_or(1));
    }
}

/// Resolves `~` the way git does on Windows: from the environment, not from the profile of the
/// account the process runs as. The credential files must land where git's `store` helper reads
/// them, and `dirs::home_dir` disagrees with git when a process running as SYSTEM carries another
/// user's `USERPROFILE`.
fn git_home_dir(get_env: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    let non_empty = |key: &str| get_env(key).filter(|value| !value.is_empty());
    if let Some(home) = non_empty("HOME") {
        return Some(PathBuf::from(home));
    }
    if let (Some(drive), Some(path)) = (non_empty("HOMEDRIVE"), non_empty("HOMEPATH")) {
        let mut combined = drive;
        combined.push(path);
        let combined = PathBuf::from(combined);
        if combined.is_dir() {
            return Some(combined);
        }
    }
    non_empty("USERPROFILE").map(PathBuf::from)
}

/// Write `content` to `path` using owner-only (0600) permissions.
///
/// On Unix the file is created with mode 0600 so no other user can read the
/// credential material. On non-Unix platforms the function falls back to the
/// standard write, relying on OS default permissions.
fn write_secret_file(path: &std::path::Path, content: &str) -> Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write as _;
        use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)
            .with_context(|| format!("Failed to open {} for writing", path.display()))?;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("Failed to set permissions on {}", path.display()))?;
        file.write_all(content.as_bytes())
            .with_context(|| format!("Failed to write {}", path.display()))?;
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, content)
            .with_context(|| format!("Failed to write {}", path.display()))?;
    }
    Ok(())
}

fn azure_devops_auth_dir(home: &Path) -> PathBuf {
    home.join(".warp").join(AZURE_DEVOPS_AUTH_DIR)
}

fn azure_cli_wrapper_path(home: &Path) -> PathBuf {
    azure_devops_auth_dir(home)
        .join(AZURE_DEVOPS_BIN_DIR)
        .join(AZURE_CLI_FILENAME)
}

fn prepare_azure_devops_auth_dir(home: &Path) -> Result<PathBuf> {
    let auth_dir = azure_devops_auth_dir(home);
    std::fs::create_dir_all(&auth_dir)
        .with_context(|| format!("Failed to create {}", auth_dir.display()))?;
    let metadata = std::fs::symlink_metadata(&auth_dir)
        .with_context(|| format!("Failed to inspect {}", auth_dir.display()))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        bail!(
            "Azure DevOps auth path is not a real directory: {}",
            auth_dir.display()
        );
    }
    Ok(auth_dir)
}

fn write_azure_cli_token(auth_dir: &Path, token: &str) -> Result<()> {
    use std::io::Write as _;

    let token_path = auth_dir.join(AZURE_DEVOPS_TOKEN_FILENAME);
    let mut temp_file = tempfile::Builder::new()
        .prefix(&format!(".{AZURE_DEVOPS_TOKEN_FILENAME}.tmp-"))
        .tempfile_in(auth_dir)
        .with_context(|| {
            format!(
                "Failed to create a temporary token in {}",
                auth_dir.display()
            )
        })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        temp_file
            .as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600))
            .with_context(|| {
                format!(
                    "Failed to set permissions on temporary token in {}",
                    auth_dir.display()
                )
            })?;
    }
    temp_file
        .write_all(token.as_bytes())
        .with_context(|| format!("Failed to write temporary token in {}", auth_dir.display()))?;
    temp_file
        .as_file()
        .sync_all()
        .with_context(|| format!("Failed to sync temporary token in {}", auth_dir.display()))?;
    temp_file
        .persist(&token_path)
        .map_err(|error| error.error)
        .with_context(|| format!("Failed to replace {}", token_path.display()))?;
    Ok(())
}

fn shell_single_quote(value: &Path) -> String {
    format!("'{}'", value.to_string_lossy().replace('\'', "'\"'\"'"))
}

fn write_executable_file(path: &Path, content: &str) -> Result<()> {
    write_secret_file(path, content)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .with_context(|| format!("Failed to set permissions on {}", path.display()))?;
    }
    Ok(())
}

fn write_azure_cli_auth_for_executable(
    credential: &GitCredential,
    home: &Path,
    azure_cli: &Path,
) -> Result<()> {
    let auth_dir = prepare_azure_devops_auth_dir(home)?;
    let bin_dir = auth_dir.join(AZURE_DEVOPS_BIN_DIR);
    std::fs::create_dir_all(&bin_dir)
        .with_context(|| format!("Failed to create {}", bin_dir.display()))?;
    write_azure_cli_token(&auth_dir, &credential.token)?;

    let wrapper_path = azure_cli_wrapper_path(home);
    let token_path = auth_dir.join(AZURE_DEVOPS_TOKEN_FILENAME);
    let wrapper = format!(
        "#!/bin/sh\n\
         AZURE_DEVOPS_EXT_PAT=\"$(cat {})\" || exit 1\n\
         export AZURE_DEVOPS_EXT_PAT\n\
         exec {} \"$@\"\n",
        shell_single_quote(&token_path),
        shell_single_quote(azure_cli),
    );
    write_executable_file(&wrapper_path, &wrapper)
}

fn write_azure_cli_auth(credentials: &[GitCredential], home: &Path) -> Result<()> {
    let Some(credential) = credentials
        .iter()
        .find(|credential| credential.host == AZURE_DEVOPS_HOST)
    else {
        return Ok(());
    };

    let wrapper_path = azure_cli_wrapper_path(home);
    if wrapper_path.exists() {
        let auth_dir = prepare_azure_devops_auth_dir(home)?;
        return write_azure_cli_token(&auth_dir, &credential.token);
    }
    let Some(azure_cli) = resolve_executable(AZURE_CLI_FILENAME) else {
        log::warn!("Azure CLI not found; skipped Azure DevOps CLI authentication");
        return Ok(());
    };
    write_azure_cli_auth_for_executable(credential, home, &azure_cli)
}

pub(crate) fn prepend_azure_cli_wrapper_to_path(
    env_vars: &mut HashMap<OsString, OsString>,
) -> Result<()> {
    let home = home_dir()?;
    prepend_azure_cli_wrapper_to_path_for_home(env_vars, &home)
}

fn prepend_azure_cli_wrapper_to_path_for_home(
    env_vars: &mut HashMap<OsString, OsString>,
    home: &Path,
) -> Result<()> {
    let wrapper_path = azure_cli_wrapper_path(home);
    if !wrapper_path.exists() {
        return Ok(());
    }

    let path_key = OsStr::new("PATH");
    let current_path = env_vars
        .get(path_key)
        .cloned()
        .or_else(|| std::env::var_os(path_key))
        .unwrap_or_default();
    let wrapper_dir = wrapper_path
        .parent()
        .expect("Azure CLI wrapper always has a parent directory")
        .to_path_buf();
    let path = std::env::join_paths(
        std::iter::once(wrapper_dir).chain(std::env::split_paths(&current_path)),
    )
    .context("Failed to prepend the Azure CLI wrapper to PATH")?;
    env_vars.insert(path_key.to_os_string(), path);
    Ok(())
}

fn git_credentials_line(cred: &GitCredential) -> String {
    let mut url = url::Url::parse(&format!("https://{}", cred.host)).expect("validated git host");
    url.set_username(
        &cred
            .username
            .as_deref()
            .unwrap_or("x-access-token")
            .replace('%', "%25"),
    )
    .expect("HTTPS username");
    url.set_password(Some(&cred.token.replace('%', "%25")))
        .expect("HTTPS password");
    url.as_str().trim_end_matches('/').to_owned()
}

fn remove_credentials_for_hosts(hosts: &[String]) -> Result<()> {
    if hosts.is_empty() {
        return Ok(());
    }
    for host in hosts {
        warp_cli::agent::validate_git_host(host).map_err(anyhow::Error::msg)?;
    }
    let home = home_dir()?;
    clear_git_credential_hosts(&home.join(".git-credentials"), hosts)?;
    let gh_path = gh_config_dir(&home).join(GH_HOSTS_FILENAME);
    let glab_path = home.join(".config/glab-cli").join(GLAB_CONFIG_FILENAME);
    for host in hosts {
        clear_cli_host_auth(&gh_path, None, host, "oauth_token")?;
        clear_cli_host_auth(&glab_path, Some("hosts"), host, "token")?;
    }
    if hosts.iter().any(|host| host == AZURE_DEVOPS_HOST) {
        let path = azure_devops_auth_dir(&home).join(AZURE_DEVOPS_TOKEN_FILENAME);
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

fn host_of_credentials_line(line: &str) -> Option<&str> {
    line.rsplit_once('@').map(|(_, host)| host)
}

/// Keep one credential per host. Identical duplicates are dropped; conflicting
/// token or identity fields for the same host are rejected so `gh`/`glab` YAML
/// cannot grow duplicate mapping keys.
fn unique_credentials_by_host(credentials: &[GitCredential]) -> Result<Vec<GitCredential>> {
    let mut index_by_host = HashMap::new();
    let mut unique = Vec::new();
    for cred in credentials {
        warp_cli::agent::validate_git_host(&cred.host).map_err(anyhow::Error::msg)?;
        if let Some(forge) = cred.code_forge {
            use cloud_object_models::CodeForge;
            let matches_host = match cred.host.as_str() {
                GITHUB_HOST => forge == CodeForge::GitHub,
                GLAB_HOST => forge == CodeForge::GitLab,
                AZURE_DEVOPS_HOST => forge == CodeForge::AzureDevOps,
                _ => matches!(forge, CodeForge::GitHub | CodeForge::GitLab),
            };
            anyhow::ensure!(matches_host, "Git credential forge does not match its host");
        }
        if cred.token.is_empty() || cred.token.bytes().any(|byte| byte.is_ascii_control()) {
            bail!("Invalid git credential token");
        }
        if cred
            .username
            .as_ref()
            .is_some_and(|username| username.bytes().any(|byte| byte.is_ascii_control()))
        {
            bail!("Invalid git credential username");
        }
        if let Some(&index) = index_by_host.get(&cred.host) {
            let existing: &GitCredential = &unique[index];
            if existing.token != cred.token
                || existing.username != cred.username
                || existing.email != cred.email
                || existing.code_forge != cred.code_forge
            {
                bail!(
                    "Conflicting git credentials for host {}; refusing to write duplicate mapping keys",
                    cred.host
                );
            }
            continue;
        }
        index_by_host.insert(cred.host.clone(), unique.len());
        unique.push(cred.clone());
    }
    Ok(unique)
}

/// Bootstrap has no prior credential store, so a one-host success would leave
/// the other host unauthenticated for the first clone.
pub(crate) fn credentials_for_bootstrap(
    response: TaskGitCredentialsResponse,
) -> Result<Vec<GitCredential>> {
    if !response.failed_hosts.is_empty() {
        bail!(
            "Git credential bootstrap cannot proceed with failed hosts ({}); \
             an all-or-nothing fetch is required before the first clone",
            response.failed_hosts.join(", ")
        );
    }
    unique_credentials_by_host(&response.credentials)
}

/// Merge fresh credentials into the existing `~/.git-credentials` content,
/// replacing the line for each refreshed host and preserving every other line.
fn merge_git_credentials_file_content(existing: &str, credentials: &[GitCredential]) -> String {
    let refreshed_hosts = credentials
        .iter()
        .map(|cred| cred.host.as_str())
        .collect::<Vec<_>>();

    let mut lines = Vec::new();
    for line in existing.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let superseded =
            host_of_credentials_line(trimmed).is_some_and(|host| refreshed_hosts.contains(&host));
        if !superseded {
            lines.push(trimmed.to_string());
        }
    }
    for cred in credentials {
        lines.push(git_credentials_line(cred));
    }

    let mut content = lines.join("\n");
    if !content.is_empty() {
        content.push('\n');
    }
    content
}

/// Write `~/.git-credentials`, replacing the entry for each host in
/// `credentials` and leaving every other host's entry in place.
///
/// Each credential entry is formatted as:
/// - `https://{username}:{token}@{host}` when a username is present
/// - `https://x-access-token:{token}@{host}` for service-account tokens
///
/// The write is done atomically: a temporary file is written then renamed.
fn write_git_credentials_file(credentials: &[GitCredential]) -> Result<()> {
    if credentials.is_empty() {
        return Ok(());
    }

    let home = home_dir()?;
    let path = home.join(".git-credentials");
    let existing = match std::fs::read_to_string(&path) {
        Ok(existing) => existing,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error.into()),
    };
    let content = merge_git_credentials_file_content(&existing, credentials);
    replace_secret_file(&path, &content)
}

/// The directory `gh` reads its config from, in `gh`'s own precedence order. On Windows `gh`
/// ignores `~/.config/gh` whenever `APPDATA` is set.
fn gh_config_dir(home: &Path) -> PathBuf {
    if std::env::var_os("WARP_GIT_AUTH_DIR").is_some() {
        return home.join("gh");
    }
    resolve_gh_config_dir(home, cfg!(windows), |key| std::env::var_os(key))
}

fn resolve_gh_config_dir(
    home: &Path,
    is_windows: bool,
    get_env: impl Fn(&str) -> Option<OsString>,
) -> PathBuf {
    let non_empty = |key: &str| {
        get_env(key)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    if let Some(dir) = non_empty("GH_CONFIG_DIR") {
        return dir;
    }
    if let Some(dir) = non_empty("XDG_CONFIG_HOME") {
        return dir.join("gh");
    }
    if is_windows && let Some(app_data) = non_empty("APPDATA") {
        return app_data.join("GitHub CLI");
    }
    home.join(".config").join("gh")
}

/// Write `hosts.yml` into `gh_config_dir` so the `gh` CLI is authenticated.
///
/// The YAML format is stable for `gh` v2+:
/// ```yaml
/// github.com:
///     oauth_token: TOKEN
///     git_protocol: https
///     user: USERNAME
/// ```
///
/// The write is atomic: a temporary file is written then renamed.
fn write_gh_hosts_yml(credentials: &[GitCredential], gh_config_dir: &Path) -> Result<()> {
    let github_credentials = credentials
        .iter()
        .filter(|credential| {
            credential.code_forge == Some(cloud_object_models::CodeForge::GitHub)
                || (credential.code_forge.is_none() && credential.host == GITHUB_HOST)
        })
        .collect::<Vec<_>>();
    if github_credentials.is_empty() {
        return Ok(());
    }
    std::fs::create_dir_all(gh_config_dir)
        .with_context(|| format!("Failed to create {}", gh_config_dir.display()))?;
    let path = gh_config_dir.join(GH_HOSTS_FILENAME);
    let mut configuration = read_cli_configuration(&path)?;
    for cred in github_credentials {
        let mut fields = vec![
            ("oauth_token", cred.token.clone()),
            ("git_protocol", "https".to_owned()),
        ];
        if let Some(username) = &cred.username {
            fields.push(("user", username.clone()));
        }
        update_cli_host(&mut configuration, &cred.host, fields)?;
    }
    replace_secret_file(&path, &serde_yaml::to_string(&configuration)?)
}

/// Write `~/.config/glab-cli/config.yml` so the `glab` CLI is authenticated.
///
/// The YAML format for glab is:
/// ```yaml
/// hosts:
///     gitlab.com:
///         token: TOKEN
///         git_protocol: https
///         api_protocol: https
/// ```
///
/// The write is atomic: a temporary file is written then renamed.
fn write_glab_config(credentials: &[GitCredential], home: &std::path::Path) -> Result<()> {
    let gitlab_credentials = credentials
        .iter()
        .filter(|credential| {
            credential.code_forge == Some(cloud_object_models::CodeForge::GitLab)
                || (credential.code_forge.is_none() && credential.host == GLAB_HOST)
        })
        .collect::<Vec<_>>();
    if gitlab_credentials.is_empty() {
        return Ok(());
    }
    let glab_config_dir = home.join(".config").join("glab-cli");
    std::fs::create_dir_all(&glab_config_dir)
        .with_context(|| format!("Failed to create {}", glab_config_dir.display()))?;
    let path = glab_config_dir.join(GLAB_CONFIG_FILENAME);
    let mut configuration = read_cli_configuration(&path)?;
    let hosts = configuration
        .entry("hosts".into())
        .or_insert_with(|| serde_yaml::Mapping::new().into())
        .as_mapping_mut()
        .context("Invalid glab hosts configuration")?;
    for cred in gitlab_credentials {
        update_cli_host(
            hosts,
            &cred.host,
            [
                ("token", cred.token.clone()),
                ("git_protocol", "https".to_owned()),
                ("api_protocol", "https".to_owned()),
            ],
        )?;
    }

    replace_secret_file(&path, &serde_yaml::to_string(&configuration)?)
}

/// Formats non-sensitive metadata for verifying local credential injection.
pub(crate) fn credential_diagnostics(
    credentials: &[GitCredential],
    failed_hosts: &[String],
) -> String {
    let mut entries = credentials
        .iter()
        .map(|credential| {
            format!(
                "{}(refreshed, token_present={}, username_present={})",
                credential.host,
                !credential.token.is_empty(),
                credential.username.is_some()
            )
        })
        .collect::<Vec<_>>();
    entries.extend(
        failed_hosts
            .iter()
            .map(|host| format!("{host}(stale, refresh failed; existing credential kept)")),
    );
    entries.join(", ")
}

pub(crate) fn write_git_credentials(credentials: &[GitCredential]) -> Result<()> {
    write_git_credentials_with_failures(credentials, &[])
}

pub(crate) fn write_git_credentials_with_failures(
    credentials: &[GitCredential],
    failed_hosts: &[String],
) -> Result<()> {
    let credentials = unique_credentials_by_host(credentials)?;
    let credentials = credentials.as_slice();
    if credentials.is_empty() {
        if !failed_hosts.is_empty() {
            log::info!(
                "Wrote 0 git credential(s) to the local credential store: {}",
                credential_diagnostics(credentials, failed_hosts)
            );
        }
        return Ok(());
    }
    let home = home_dir()?;
    let outcomes = [
        write_git_credentials_file(credentials),
        write_gh_hosts_yml(credentials, &gh_config_dir(&home)),
        write_glab_config(credentials, &home),
        write_azure_cli_auth(credentials, &home),
    ];
    let mut first_error = None;
    for outcome in outcomes {
        if let Err(e) = outcome {
            log::warn!("Failed to write a git credential store: {e:#}");
            first_error.get_or_insert(e);
        }
    }
    log::info!(
        "Wrote {} git credential(s) to the local credential store: {}",
        credentials.len(),
        credential_diagnostics(credentials, failed_hosts)
    );
    match first_error {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

pub(crate) fn configure_git_credentials(credentials: &[GitCredential]) -> Result<()> {
    let credentials = unique_credentials_by_host(credentials)?;
    if credentials.is_empty() {
        return Ok(());
    }
    setup_git_config(&credentials);
    configure_git_identity(&credentials);
    record_host_identities(&credentials);
    write_git_credentials(&credentials)?;
    record_refresh_times(&credentials, &[]);
    Ok(())
}

/// Clears git and GitHub CLI authentication before a standby sandbox changes principals.
pub(crate) fn clear_standby_credentials() -> Result<()> {
    clear_standby_provider_credentials()?;
    let home = home_dir()?;
    clear_git_credential_hosts(&home.join(".git-credentials"), &[GITHUB_HOST.to_owned()])?;
    clear_cli_host_auth(
        &gh_config_dir(&home).join(GH_HOSTS_FILENAME),
        None,
        GITHUB_HOST,
        "oauth_token",
    )?;
    Ok(())
}

/// Installs run credentials without overwriting setup-customized author identities.
pub(crate) fn configure_assignment_git_credentials(
    credentials: &[GitCredential],
    repositories: &[(PathBuf, &str)],
) -> Result<()> {
    let credentials = unique_credentials_by_host(credentials)?;
    update_assignment_git_identity(&credentials, repositories);
    setup_git_config(&credentials);
    record_host_identities(&credentials);
    write_git_credentials(&credentials)?;
    record_refresh_times(&credentials, &[]);
    Ok(())
}

fn update_assignment_git_identity(credentials: &[GitCredential], repositories: &[(PathBuf, &str)]) {
    let managed = repositories
        .iter()
        .map(|(path, host)| {
            (
                path,
                *host,
                repository_git_identity(path),
                recorded_identity_for_host(host),
            )
        })
        .collect::<Vec<_>>();
    let replacement = identity_of(
        credentials
            .iter()
            .find(|credential| credential.host == GITHUB_HOST)
            .or_else(|| credentials.first()),
    );
    if let (Some(current), Some(previous)) = (
        global_git_identity(),
        recorded_identity_for_host(GITHUB_HOST),
    ) && current == previous
    {
        run_git_config("user.name", &replacement.0);
        run_git_config("user.email", &replacement.1);
    }
    for (path, host, current, previous) in managed {
        if let (Some(current), Some(previous)) = (current, previous) {
            let replacement = identity_of(
                credentials
                    .iter()
                    .find(|credential| credential.host == host),
            );
            if current == previous {
                run_repository_git_config(path, "user.name", &replacement.0);
                run_repository_git_config(path, "user.email", &replacement.1);
            }
        }
    }
    ensure_git_identity_if_unset(replacement);
}

fn clear_git_credential_hosts(path: &Path, hosts: &[String]) -> Result<()> {
    let existing = match std::fs::read_to_string(path) {
        Ok(existing) => existing,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let content = existing
        .lines()
        .filter(|line| {
            host_of_credentials_line(line)
                .is_none_or(|host| !hosts.iter().any(|managed| managed == host))
        })
        .map(|line| format!("{line}\n"))
        .collect::<String>();
    if content.is_empty() {
        std::fs::remove_file(path)?;
        return Ok(());
    }
    replace_secret_file(path, &content)
}

fn clear_cli_host_auth(
    path: &Path,
    hosts_key: Option<&str>,
    host: &str,
    token_key: &str,
) -> Result<()> {
    if !path.try_exists()? {
        return Ok(());
    }
    let mut configuration = read_cli_configuration(path)?;
    let hosts = if let Some(key) = hosts_key {
        let Some(hosts) = configuration.get_mut(&serde_yaml::Value::String(key.to_owned())) else {
            return Ok(());
        };
        hosts
            .as_mapping_mut()
            .context("Invalid CLI hosts configuration")?
    } else {
        &mut configuration
    };
    let host_key = serde_yaml::Value::String(host.to_owned());
    if let Some(entry) = hosts.get_mut(&host_key) {
        let entry = entry
            .as_mapping_mut()
            .context("Invalid CLI host configuration")?;
        entry.remove(&serde_yaml::Value::String(token_key.to_owned()));
        if entry.is_empty() {
            hosts.remove(&host_key);
        }
    }
    if configuration.is_empty() {
        std::fs::remove_file(path)?;
        return Ok(());
    }
    replace_secret_file(path, &serde_yaml::to_string(&configuration)?)
}

pub(crate) fn clear_standby_provider_credentials() -> Result<()> {
    let hosts = HOST_IDENTITIES
        .read()
        .map_err(|_| anyhow::anyhow!("Git identity lock failed"))?
        .iter()
        .filter(|identity| identity.host != GITHUB_HOST)
        .map(|identity| identity.host.clone())
        .collect::<Vec<_>>();
    if hosts.is_empty() {
        return Ok(());
    }
    remove_credentials_for_hosts(&hosts)
}

/// Run a git config command, logging a warning on failure rather than
/// propagating the error (git may not be installed in all sandboxes).
fn run_git_config(key: &str, value: &str) {
    match BlockingCommand::new("git")
        .args(["config", "--global", key, value])
        .output()
    {
        Ok(output) if output.status.success() => {}
        Ok(output) => {
            log::warn!(
                "git config --global {key} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        Err(e) => {
            log::warn!("Failed to run git config --global {key}: {e}");
        }
    }
}

/// Like [`run_git_config`] but passes `--add` so the new value is appended to
/// any existing values for `key` rather than replacing them.
fn run_git_config_add(key: &str, value: &str) {
    match BlockingCommand::new("git")
        .args(["config", "--global", "--add", key, value])
        .output()
    {
        Ok(output) if output.status.success() => {}
        Ok(output) => {
            log::warn!(
                "git config --global --add {key} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        Err(e) => {
            log::warn!("Failed to run git config --global --add {key}: {e}");
        }
    }
}

fn credential_store_helper() -> &'static str {
    if std::env::var_os("WARP_GIT_AUTH_DIR").is_some() {
        r#"!f() { test "$1" = get && exec git credential-store --file "$WARP_GIT_AUTH_DIR/.git-credentials" get; }; f"#
    } else {
        READ_ONLY_CREDENTIAL_HELPER
    }
}

/// Configures read-only credential lookup and SSH-to-HTTPS rewrites for managed hosts.
pub(crate) fn setup_git_config(credentials: &[GitCredential]) {
    run_git_config("credential.helper", credential_store_helper());
    // Use --add for both forms per host so all values coexist as a
    // multi-value key rather than each entry overwriting the previous one.
    for cred in credentials {
        let host = &cred.host;
        run_git_config_add(
            &format!("url.https://{host}/.insteadOf"),
            &format!("ssh://git@{host}/"),
        );
        run_git_config_add(
            &format!("url.https://{host}/.insteadOf"),
            &format!("git@{host}:"),
        );
    }
}

/// Configure the global git user identity from the server-returned credential.
///
/// Uses the first credential's `username`/`email` fields, falling back to the
/// Warp defaults when either is absent (e.g. service-account principals).
pub(crate) fn configure_git_identity(credentials: &[GitCredential]) {
    let (name, email) = identity_of(credentials.first());
    run_git_config("user.name", &name);
    run_git_config("user.email", &email);
}

pub(crate) fn ensure_default_git_identity() {
    ensure_git_identity_if_unset(identity_of(None));
}

fn ensure_git_identity_if_unset((name, email): (String, String)) {
    let configured = ["--global", "--system"].map(|scope| {
        let output = BlockingCommand::new("git")
            .args([
                "config",
                scope,
                "--null",
                "--get-regexp",
                r"^user\.(name|email)$",
            ])
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        Some(
            String::from_utf8_lossy(&output.stdout)
                .split('\0')
                .filter(|entry| !entry.is_empty())
                .map(|entry| entry.split_once('\n').unwrap_or((entry, "")))
                .map(|(key, value)| (key.to_owned(), value.trim().to_owned()))
                .collect::<HashMap<_, _>>(),
        )
    });
    for (key, value) in [("user.name", name), ("user.email", email)] {
        if !configured
            .iter()
            .flatten()
            .any(|config| config.get(key).is_some_and(|value| !value.is_empty()))
        {
            run_git_config(key, &value);
        }
    }
}

#[derive(Clone)]
struct HostIdentity {
    host: String,
    name: String,
    email: String,
}

static HOST_IDENTITIES: RwLock<Vec<HostIdentity>> = RwLock::new(Vec::new());

fn record_host_identities(credentials: &[GitCredential]) {
    let identities = credentials
        .iter()
        .map(|c| {
            let (name, email) = identity_of(Some(c));
            HostIdentity {
                host: c.host.clone(),
                name,
                email,
            }
        })
        .collect::<Vec<_>>();
    match HOST_IDENTITIES.write() {
        Ok(mut stored) => *stored = identities,
        Err(e) => log::warn!("Failed to record git author identities: {e}"),
    }
}

fn identity_of(credential: Option<&GitCredential>) -> (String, String) {
    match credential {
        Some(c) => (
            c.username
                .as_deref()
                .unwrap_or(DEFAULT_GIT_NAME)
                .to_string(),
            c.email.as_deref().unwrap_or(DEFAULT_GIT_EMAIL).to_string(),
        ),
        None => (DEFAULT_GIT_NAME.to_string(), DEFAULT_GIT_EMAIL.to_string()),
    }
}

fn select_host_identity<'a>(
    identities: &'a [HostIdentity],
    host: &str,
) -> Option<&'a HostIdentity> {
    identities.iter().find(|identity| identity.host == host)
}

pub(super) fn has_managed_azure_devops_credentials() -> bool {
    HOST_IDENTITIES.read().is_ok_and(|identities| {
        identities
            .iter()
            .any(|identity| identity.host == AZURE_DEVOPS_HOST)
    })
}

pub(super) fn recorded_identity_for_host(host: &str) -> Option<(String, String)> {
    let stored = HOST_IDENTITIES.read().ok()?;
    let matched = select_host_identity(&stored, host)?;
    Some((matched.name.clone(), matched.email.clone()))
}

/// Write `user.name`/`user.email` into one repository's LOCAL git config,
/// selecting the identity of the forge that hosts it.
///
/// Repo-local config always wins over `--global` config, so most callers want
/// [`configure_repository_git_identity_if_unset`] instead, which only applies
/// this when nothing has already claimed the repo's identity. Calling this
/// unconditionally would permanently defeat a later `--global` override, such
/// as a customer's own setup command.
fn configure_repository_git_identity(repository_dir: &std::path::Path, host: &str) {
    let Some((name, email)) = recorded_identity_for_host(host) else {
        return;
    };
    run_repository_git_config(repository_dir, "user.name", &name);
    run_repository_git_config(repository_dir, "user.email", &email);
}

/// Where to read a git identity from: either the global config or a specific repository's effective
/// config (local over global over system, exactly as git resolves it for a commit there).
///
/// `--global` is an option to the `config` subcommand, while `-C` is a
/// top-level git option that must come *before* the subcommand, so the two
/// scopes need different argument placement — this exists to keep that
/// placement correct in one place rather than repeated at call sites.
enum GitIdentityScope<'a> {
    Global,
    Repository(&'a std::path::Path),
}

/// Reads a single git config key with `--get` from `scope`. Returns `None` if
/// the key is unset or the invocation fails.
fn read_git_config(scope: &GitIdentityScope, key: &str) -> Option<String> {
    let output = match scope {
        GitIdentityScope::Global => BlockingCommand::new("git")
            .args(["config", "--global", "--get", key])
            .output(),
        GitIdentityScope::Repository(dir) => {
            let dir = dir.to_string_lossy();
            BlockingCommand::new("git")
                .args(["-C", dir.as_ref(), "config", "--get", key])
                .output()
        }
    }
    .ok()?;
    if !output.status.success() {
        return None;
    }
    let value = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!value.is_empty()).then_some(value)
}

/// The `user.name`/`user.email` pair currently in effect at `scope` (see
/// [`read_git_config`]). `None` unless both are set.
fn read_git_identity(scope: &GitIdentityScope) -> Option<(String, String)> {
    let name = read_git_config(scope, "user.name")?;
    let email = read_git_config(scope, "user.email")?;
    Some((name, email))
}

/// The process-wide git identity right now. Intended to be snapshotted once,
/// right after bootstrap (before any repo is cloned or any setup command
/// runs), as the `baseline` for [`configure_repository_git_identity_if_unset`].
pub(crate) fn global_git_identity() -> Option<(String, String)> {
    read_git_identity(&GitIdentityScope::Global)
}

/// The git identity currently in effect for `repository_dir` (local over
/// global over system, exactly as git itself resolves it for a commit there).
fn repository_git_identity(repository_dir: &std::path::Path) -> Option<(String, String)> {
    read_git_identity(&GitIdentityScope::Repository(repository_dir))
}

/// Reports whether `repository_dir`'s effective identity differs from
/// `baseline`, meaning something — a customer's setup command, a repo-local
/// config the agent ran itself, etc. — has already claimed an identity for
/// this repo since `baseline` was captured.
fn repository_identity_changed_since(
    repository_dir: &std::path::Path,
    baseline: Option<(String, String)>,
) -> bool {
    repository_git_identity(repository_dir) != baseline
}

/// Write `user.name`/`user.email` into one repository's LOCAL git config from
/// the recorded identity for `host` — but only if nothing has changed the
/// repo's effective identity away from `baseline` since it was captured.
///
/// This is how a forge-specific identity reaches a repo in a mixed-forge
/// sandbox without permanently overriding a customer's own git identity:
/// repo-local config always wins over `--global` config regardless of write
/// order, so this can only safely run *after* setup commands (or anything
/// else that might configure git identity) have had their chance, comparing
/// against a `baseline` captured before any of that ran (see
/// [`global_git_identity`]). A repo the customer's setup command already gave
/// its own identity — globally, or locally for just that repo — is left
/// alone; every other repo falls back to the forge-appropriate identity Warp
/// resolved at bootstrap.
pub(crate) fn configure_repository_git_identity_if_unset(
    repository_dir: &std::path::Path,
    host: &str,
    baseline: Option<(String, String)>,
) {
    if repository_identity_changed_since(repository_dir, baseline) {
        return;
    }
    configure_repository_git_identity(repository_dir, host);
}

fn run_repository_git_config(repository_dir: &std::path::Path, key: &str, value: &str) {
    let dir = repository_dir.to_string_lossy();
    match BlockingCommand::new("git")
        .args(["-C", dir.as_ref(), "config", key, value])
        .output()
    {
        Ok(output) if output.status.success() => {}
        Ok(output) => {
            log::warn!(
                "git -C {} config {key} failed: {}",
                repository_dir.display(),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        Err(e) => {
            log::warn!(
                "Failed to run git -C {} config {key}: {e}",
                repository_dir.display()
            );
        }
    }
}

static REFRESH_TIMES_BY_HOST: RwLock<BTreeMap<String, DateTime<Utc>>> =
    RwLock::new(BTreeMap::new());

fn record_refresh_times(credentials: &[GitCredential], failed_hosts: &[String]) {
    match REFRESH_TIMES_BY_HOST.write() {
        Ok(mut stored) => {
            // A failed host still has its previous credential on disk.
            stored.retain(|host, _| failed_hosts.contains(host));
            stored.extend(credentials.iter().filter_map(|credential| {
                Some((credential.host.clone(), credential.refresh_after?))
            }));
        }
        Err(e) => log::warn!("Failed to record the git credential refresh time: {e}"),
    }
}

fn recorded_refresh_after() -> Option<DateTime<Utc>> {
    REFRESH_TIMES_BY_HOST.read().ok()?.values().copied().min()
}

/// Write refreshed credentials and report whether every host succeeded.
///
/// Returns `Ok(true)` when every applicable forge refreshed, and `Ok(false)`
/// when some refreshed and others failed. Returns `Err` when the local write
/// fails.
fn apply_refreshed_credentials(response: TaskGitCredentialsResponse) -> Result<bool> {
    if response.credentials.is_empty()
        && response.failed_hosts.is_empty()
        && response.removed_hosts.is_empty()
    {
        record_refresh_times(&[], &[]);
        log::debug!("No git credentials returned during refresh; skipping file write");
        return Ok(true);
    }

    if response.removed_hosts.iter().any(|host| {
        response.failed_hosts.contains(host)
            || response
                .credentials
                .iter()
                .any(|credential| &credential.host == host)
    }) {
        bail!("Conflicting git credential refresh outcomes");
    }
    remove_credentials_for_hosts(&response.removed_hosts)?;
    if let Ok(mut identities) = HOST_IDENTITIES.write() {
        identities.retain(|identity| !response.removed_hosts.contains(&identity.host));
    }
    write_git_credentials_with_failures(&response.credentials, &response.failed_hosts)
        .context("Failed to write refreshed git credentials")?;
    record_refresh_times(&response.credentials, &response.failed_hosts);
    log::info!("Git credentials refreshed successfully");
    Ok(response.failed_hosts.is_empty())
}

/// Perform one git credentials refresh attempt: fetch fresh credentials from
/// the server and overwrite the local credential files.
///
/// Returns `Ok(())` on success (including when the server returns no
/// credentials, in which case the on-disk files are left untouched). Returns
/// `Err` when the workload-token issuance, the server API call, or the
/// credential-file write fails — these are transient failures worth retrying.
#[tracing::instrument(name = "git_credentials::try_refresh", skip_all, err, fields(
    tags.cloud_agent = true,
    task_id,
))]
async fn try_refresh(
    task_id: &str,
    ai_client: &Arc<dyn AIClient>,
    use_factory_repositories: bool,
    mode: RunGitHubCredentialMode,
) -> Result<(), TaskGitCredentialsError> {
    if mode.is_restricted() {
        return restricted::refresh_restricted_credentials(
            task_id,
            ai_client,
            use_factory_repositories,
        )
        .await;
    }
    ensure_workload_token_available()?;
    let workload_token =
        warp_isolation_platform::issue_workload_token(Some(Duration::from_secs(5 * 60)))
            .await
            .map_err(|error| TaskGitCredentialsError::Request(error.into()))?
            .token;

    let response = ai_client
        .get_task_git_credentials(
            task_id.to_string(),
            workload_token,
            true,
            use_factory_repositories,
        )
        .await?;

    if apply_refreshed_credentials(response).map_err(TaskGitCredentialsError::Request)? {
        Ok(())
    } else {
        Err(TaskGitCredentialsError::Request(anyhow::anyhow!(
            "Git credentials remained stale for some forges"
        )))
    }
}

/// When the next scheduled refresh must start, for a cycle that begins at `cycle_start`.
///
/// The result is never later than the fixed interval. A `refresh_after` inside that interval
/// brings the refresh forward to just after the server replaces the token. `ignore_due` keeps
/// the fixed interval for a `refresh_after` that is already in the past.
fn next_refresh_deadline(
    cycle_start: DateTime<Utc>,
    refresh_after: Option<DateTime<Utc>>,
    ignore_due: bool,
) -> DateTime<Utc> {
    let latest = cycle_start + GIT_CREDENTIALS_REFRESH_INTERVAL;
    let Some(refresh_after) = refresh_after else {
        return latest;
    };
    if refresh_after >= latest || (ignore_due && refresh_after <= cycle_start) {
        return latest;
    }
    (refresh_after + REFRESH_AFTER_MARGIN)
        .max(cycle_start + MIN_REFRESH_INTERVAL)
        .min(latest)
}

/// Refreshes Git credentials before restricted GitHub-only credentials expire. For other
/// credential modes, refreshes at the normal interval, or just after the server replaces a
/// credential when that is earlier.
///
/// On each iteration:
/// 1. Issue a short-lived workload token.
/// 2. Call `taskGitCredentials` to get a fresh token from the server.
/// 3. Overwrite `~/.git-credentials` and refresh GitHub credentials in the
///    `gh` `hosts.yml`.
///
/// On transient failure, the refresh is retried up to three times with
/// exponential backoff (1 min, 2 min, 4 min), keeping all retries within the
/// ~10-minute buffer before the one-hour token expires. If all retries fail,
/// a warning is logged and restricted credentials retry after one minute.
///
/// This future resolves only when managed credentials cannot be cleared. It is raced with the
/// harness execution future and dropped when the harness completes.
pub(crate) async fn refresh_loop(
    task_id: String,
    ai_client: Arc<dyn AIClient>,
    use_factory_repositories: bool,
    mode: RunGitHubCredentialMode,
) -> Result<(), TaskGitCredentialsError> {
    let owner = ManagedStoreOwner::Task(task_id.clone());
    let mut early_refreshes = 0u32;
    loop {
        if mode.is_restricted() {
            let interval = restricted::refresh_delay(&task_id, Instant::now());
            restricted::with_expiry(&owner, Timer::after(interval))
                .await
                .map_err(TaskGitCredentialsError::Request)?;
        } else {
            let cycle_start = Utc::now();
            let refresh_after = recorded_refresh_after();
            if refresh_after.is_some_and(|refresh_after| refresh_after <= cycle_start) {
                early_refreshes = early_refreshes.saturating_add(1);
            } else {
                early_refreshes = 0;
            }
            let deadline = next_refresh_deadline(
                cycle_start,
                refresh_after,
                early_refreshes > MAX_EARLY_REFRESHES,
            );
            log::info!("Next git credentials refresh for task {task_id} is due at {deadline}");
            restricted::with_expiry(
                &owner,
                Timer::after((deadline - cycle_start).to_std().unwrap_or_default()),
            )
            .await
            .map_err(TaskGitCredentialsError::Request)?;
        }

        log::info!("Refreshing git credentials for task {task_id}");

        let mut failed = false;
        for attempt in 0..=GIT_CREDENTIALS_REFRESH_BACKOFF.len() {
            match try_refresh(&task_id, &ai_client, use_factory_repositories, mode).await {
                Ok(()) => {
                    failed = false;
                    break;
                }
                Err(error) => {
                    if restricted::is_fatal_cleanup_error(&error) {
                        return Err(error);
                    }
                    failed = true;
                    if !is_retryable(&error) {
                        break;
                    }
                    let Some(delay) = GIT_CREDENTIALS_REFRESH_BACKOFF.get(attempt) else {
                        break;
                    };
                    restricted::with_expiry(&owner, Timer::after(*delay))
                        .await
                        .map_err(TaskGitCredentialsError::Request)?;
                }
            }
        }
        if failed {
            if mode.is_restricted()
                && let Err(error) = restricted::schedule_refresh_retry(&owner, Instant::now())
            {
                log::error!("Could not schedule restricted GitHub refresh retry: {error:#}");
            }
            log::warn!(
                "Git credentials refresh stopped after a non-retryable error or exhausted \
                 retries; credentials may expire before the next refresh cycle"
            );
        }
    }
}

#[cfg(test)]
#[path = "git_credentials_tests.rs"]
mod tests;
