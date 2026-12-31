use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::future::Future;
use std::io::{ErrorKind, Write};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, TimeDelta, Utc};
use cloud_object_models::SourceRepo;
use command::blocking::Command;
use futures::FutureExt as _;
use instant::Instant;
use warp_graphql::ai::PlatformErrorCode;
use warp_graphql::client::GraphQLError;
use warp_graphql::queries::task_restricted_git_credentials::{
    GitHubCredentialMode, RestrictedTaskGitCredential, RestrictedTaskGitCredentialsOutput,
    TaskGitCredentialProvider,
};
use warp_server_client::HttpStatusError;
use warpui::r#async::Timer;

use super::{
    GIT_CREDENTIALS_BOOTSTRAP_BACKOFF, GIT_CREDENTIALS_REFRESH_INTERVAL, GITHUB_HOST,
    GitCredential, READ_ONLY_CREDENTIAL_HELPER, TaskGitCredentialsError,
    ensure_workload_token_available, home_dir, is_retryable, record_host_identities,
    unique_credentials_by_host, write_gh_hosts_yml, write_git_credentials,
};
use crate::server::retry_strategies::with_retry;
use crate::server::server_api::ai::{AIClient, RestrictedTaskGitCredentialsRequest};

mod per_host;

const AUTH_ENV: &[&str] = &[
    "GH_HOST",
    "GH_TOKEN",
    "GITHUB_TOKEN",
    "GITHUB_ACCESS_TOKEN",
    "GITHUB_PERSONAL_ACCESS_TOKEN",
    "GH_ENTERPRISE_TOKEN",
    "GITHUB_ENTERPRISE_TOKEN",
];
pub(super) const REFRESH_FALLBACK_INTERVAL: Duration = Duration::from_secs(60);
const REFRESH_EXPIRY_BUFFER: TimeDelta = TimeDelta::minutes(10);
const SUPPORTED_PROVIDERS: [TaskGitCredentialProvider; 4] = [
    TaskGitCredentialProvider::Github,
    TaskGitCredentialProvider::Gitlab,
    TaskGitCredentialProvider::AzureDevops,
    TaskGitCredentialProvider::CodeStorage,
];

const GITHUB_CREDENTIAL_FILE: &str = "credentials";
const GITHUB_CREDENTIAL_URL_PREFIX: &str = "https://x-access-token:";
const GITHUB_CREDENTIAL_URL_SUFFIX: &str = "@github.com";

const GIT_OVERRIDE_ENV: &[&str] = &[
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_SYSTEM",
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
];

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum ManagedStoreOwner {
    Task(String),
    Standby {
        sandbox_id: String,
        generation: String,
    },
}

impl From<&str> for ManagedStoreOwner {
    fn from(task_id: &str) -> Self {
        Self::Task(task_id.to_owned())
    }
}

impl From<&String> for ManagedStoreOwner {
    fn from(task_id: &String) -> Self {
        Self::Task(task_id.clone())
    }
}

impl From<&ManagedStoreOwner> for ManagedStoreOwner {
    fn from(owner: &ManagedStoreOwner) -> Self {
        owner.clone()
    }
}

pub(crate) struct CredentialStoreGuard {
    owner: ManagedStoreOwner,
    armed: bool,
}

impl CredentialStoreGuard {
    pub(crate) fn new(owner: ManagedStoreOwner) -> Self {
        Self { owner, armed: true }
    }
    fn disarm(&mut self) {
        self.armed = false;
    }
}

#[derive(Debug, thiserror::Error)]
#[error("Could not remove managed GitHub credentials")]
struct CredentialStoreCleanupError(#[source] anyhow::Error);

pub(crate) fn is_fatal_cleanup_error(error: &TaskGitCredentialsError) -> bool {
    match error {
        TaskGitCredentialsError::Request(error) => error
            .chain()
            .any(|cause| cause.is::<CredentialStoreCleanupError>()),
        TaskGitCredentialsError::Platform { .. } | TaskGitCredentialsError::Unstructured { .. } => {
            false
        }
    }
}

impl Drop for CredentialStoreGuard {
    fn drop(&mut self) {
        if self.armed
            && let Err(error) = close_restricted_credentials(&self.owner)
        {
            log::error!("Failed to close managed GitHub credentials: {error:#}");
        }
    }
}

struct ManagedStore {
    owner: ManagedStoreOwner,
    directory: PathBuf,
    per_host: Option<per_host::HostPolicies>,
    refresh_at: Option<Instant>,
    provider_refresh_at: HashMap<TaskGitCredentialProvider, Instant>,
    expires_at: Option<Instant>,
}

struct ValidatedCredentials {
    credentials: Vec<GitCredential>,
    refresh_at: Instant,
    provider_refresh_at: HashMap<TaskGitCredentialProvider, Instant>,
    expires_at: Option<Instant>,
}

static MANAGED_STORE: Mutex<Option<ManagedStore>> = Mutex::new(None);

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum RunGitHubCredentialMode {
    #[default]
    Legacy,
    RestrictedInstallation,
    RestrictedPerHost,
}

impl RunGitHubCredentialMode {
    pub(crate) fn from_environment() -> Result<Self> {
        let value = std::env::var_os("WARP_GITHUB_CREDENTIAL_MODE");
        credential_mode(
            value
                .as_deref()
                .map(|mode| mode.to_str().context("Invalid GitHub credential mode"))
                .transpose()?,
        )
    }

    pub(crate) fn is_restricted(self) -> bool {
        matches!(self, Self::RestrictedInstallation | Self::RestrictedPerHost)
    }
}

pub(crate) fn credential_mode(value: Option<&str>) -> Result<RunGitHubCredentialMode> {
    match value {
        None | Some("" | "legacy") => Ok(RunGitHubCredentialMode::Legacy),
        Some("restricted_installation") => Ok(RunGitHubCredentialMode::RestrictedInstallation),
        Some("restricted_per_host") => Ok(RunGitHubCredentialMode::RestrictedPerHost),
        Some(_) => bail!("Unsupported GitHub credential mode"),
    }
}

fn validate_owner_component(value: &str) -> Result<()> {
    ensure!(
        !value.is_empty()
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-'),
        "Invalid restricted GitHub store owner",
    );
    Ok(())
}

fn managed_github_root(home: &Path) -> PathBuf {
    home.join(".warp").join("github-git")
}

fn owner_dir(owner: &ManagedStoreOwner) -> Result<PathBuf> {
    let component = match owner {
        ManagedStoreOwner::Task(task_id) => {
            validate_owner_component(task_id)?;
            task_id.clone()
        }
        ManagedStoreOwner::Standby {
            sandbox_id,
            generation,
        } => {
            validate_owner_component(sandbox_id)?;
            validate_owner_component(generation)?;
            format!("standby-{sandbox_id}-{generation}")
        }
    };
    Ok(managed_github_root(&home_dir()?).join(component))
}

fn private_directory(path: &Path) -> Result<()> {
    match fs::create_dir(path) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    let metadata = fs::symlink_metadata(path)?;
    ensure!(
        metadata.is_dir() && !metadata.file_type().is_symlink(),
        "Managed GitHub path is not a real directory: {}",
        path.display()
    );
    #[cfg(unix)]
    {
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn check_store_directory(directory: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(directory)?;
    ensure!(
        metadata.is_dir() && !metadata.file_type().is_symlink(),
        "Unsafe managed GitHub credential path"
    );
    Ok(())
}

fn write_store(directory: &Path, content: &str) -> Result<()> {
    check_store_directory(directory)?;
    let mut temporary = tempfile::NamedTempFile::new_in(directory)?;
    temporary.write_all(content.as_bytes())?;
    temporary
        .persist(directory.join(GITHUB_CREDENTIAL_FILE))
        .map_err(|error| error.error)?;
    Ok(())
}

fn git_config(args: &[&str]) -> Result<()> {
    let output = Command::new("git")
        .args(["config", "--file"])
        .arg(home_dir()?.join(".gitconfig"))
        .args(args)
        .output()?;
    ensure!(
        output.status.success(),
        "Could not configure restricted GitHub credentials"
    );
    Ok(())
}

fn prepare(owner: impl Into<ManagedStoreOwner>) -> Result<PathBuf> {
    let owner = owner.into();
    let mut managed = MANAGED_STORE
        .lock()
        .map_err(|_| anyhow::anyhow!("GitHub store lock failed"))?;
    ensure!(
        managed.is_none(),
        "A managed GitHub credential store is already active"
    );
    let home = home_dir()?;
    ensure!(
        !GIT_OVERRIDE_ENV
            .iter()
            .any(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty())),
        "Restricted GitHub mode does not allow inherited Git configuration overrides",
    );
    ensure!(
        std::env::var_os("GIT_CONFIG_GLOBAL")
            .is_none_or(|path| path == home.join(".gitconfig").as_os_str()),
        "Unsafe managed GitHub credential path",
    );
    for path in [home.join(".gitconfig"), home.join(".config/git/config")] {
        if let Ok(metadata) = fs::symlink_metadata(&path) {
            ensure!(
                metadata.is_file() && !metadata.file_type().is_symlink(),
                "Managed Git configuration is not a regular file: {}",
                path.display()
            );
        }
    }
    ensure!(
        valid_config_count(std::env::var_os("GIT_CONFIG_COUNT").as_deref()),
        "Restricted GitHub mode does not allow nonzero GIT_CONFIG_COUNT"
    );
    for name in [".netrc", "_netrc"] {
        ensure!(
            fs::symlink_metadata(home.join(name))
                .is_err_and(|error| error.kind() == ErrorKind::NotFound),
            "Restricted GitHub mode does not allow inherited netrc credentials"
        );
    }
    let http_auth = Command::new("git")
        .args([
            "config",
            "--get-regexp",
            r"^http\..*(extraheader|cookiefile)$",
        ])
        .output()?;
    ensure!(
        http_auth.status.code() == Some(1),
        "Restricted GitHub mode does not allow inherited HTTP authentication"
    );
    let directory = owner_dir(&owner)?;
    ensure!(
        fs::symlink_metadata(&directory).is_err_and(|error| error.kind() == ErrorKind::NotFound),
        "Managed GitHub owner directory already exists: {}",
        directory.display()
    );
    private_directory(&home.join(".warp"))?;
    private_directory(&managed_github_root(&home))?;
    private_directory(&directory)?;
    private_directory(&directory.join("gh"))?;
    write_store(&directory, "")?;
    *managed = Some(ManagedStore {
        owner,
        directory: directory.clone(),
        per_host: None,
        refresh_at: None,
        provider_refresh_at: HashMap::new(),
        expires_at: None,
    });
    Ok(directory)
}

fn install_host_helper(host: &str, store: &Path) -> Result<()> {
    let store = store
        .to_str()
        .context("GitHub credential path is not UTF-8")?;
    let quoted = format!("'{}'", store.replace('\'', "'\\''"));
    let helper = format!(
        "!f() {{ test \"$1\" = get && exec git credential-store --file={quoted} get; }}; f"
    );
    let key = format!("credential.https://{host}.helper");
    git_config(&["--replace-all", &key, ""])?;
    git_config(&["--add", &key, &helper])
}

fn install_rewrites(host: &str) -> Result<()> {
    let key = format!("url.https://{host}/.insteadOf");
    git_config(&["--add", &key, &format!("git@{host}:")])?;
    git_config(&["--add", &key, &format!("ssh://git@{host}/")])
}

fn install_helper(directory: &Path, credentials: &[GitCredential]) -> Result<()> {
    git_config(&[
        "--replace-all",
        "credential.helper",
        READ_ONLY_CREDENTIAL_HELPER,
    ])?;
    install_host_helper(GITHUB_HOST, &directory.join("credentials"))?;
    install_rewrites(GITHUB_HOST)?;
    for credential in credentials
        .iter()
        .filter(|credential| credential.host != GITHUB_HOST)
    {
        install_rewrites(&credential.host)?;
    }
    Ok(())
}

fn provider_for_host(host: &str) -> Option<TaskGitCredentialProvider> {
    match host {
        GITHUB_HOST => Some(TaskGitCredentialProvider::Github),
        "gitlab.com" => Some(TaskGitCredentialProvider::Gitlab),
        "dev.azure.com" => Some(TaskGitCredentialProvider::AzureDevops),
        host if host
            .strip_suffix(".code.storage")
            .is_some_and(|organization| {
                !organization.is_empty()
                    && organization
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            }) =>
        {
            Some(TaskGitCredentialProvider::CodeStorage)
        }
        _ => None,
    }
}

fn managed_expiry(
    credential: &RestrictedTaskGitCredential,
    now: DateTime<Utc>,
    received_at: Instant,
) -> Result<Instant> {
    let expiry = credential
        .expires_at
        .context("Missing GitHub credential expiry")?
        .utc();
    ensure!(
        expiry > now + TimeDelta::minutes(5)
            && credential
                .repository_scope
                .as_ref()
                .is_some_and(|scope| !scope.trim().is_empty())
            && credential
                .username
                .as_ref()
                .is_some_and(|name| !name.trim().is_empty())
            && credential
                .email
                .as_ref()
                .is_some_and(|email| !email.trim().is_empty())
            && !credential.token.is_empty()
            && !credential.token.contains(['\n', '\r', '@', '/']),
        "Restricted GitHub credential is missing valid expiry, repository scope, or bot identity",
    );
    received_at
        .checked_add((expiry - now).to_std()?)
        .context("Invalid GitHub credential expiry")
}

fn refresh_interval(credential: &RestrictedTaskGitCredential, now: DateTime<Utc>) -> Duration {
    credential
        .expires_at
        .map_or(REFRESH_FALLBACK_INTERVAL, |expiry| {
            (expiry.utc() - now - REFRESH_EXPIRY_BUFFER)
                .to_std()
                .unwrap_or_default()
                .clamp(REFRESH_FALLBACK_INTERVAL, GIT_CREDENTIALS_REFRESH_INTERVAL)
        })
}

fn validate_response(
    response: RestrictedTaskGitCredentialsOutput,
    now: DateTime<Utc>,
    received_at: Instant,
) -> Result<ValidatedCredentials> {
    ensure!(
        response.github_credential_mode == GitHubCredentialMode::RestrictedInstallation,
        "Restricted GitHub credential mode was not returned",
    );
    ensure!(
        response.failed_hosts.is_empty(),
        "Restricted credential refresh was incomplete"
    );
    let mut credentials = Vec::new();
    let mut refresh_interval = GIT_CREDENTIALS_REFRESH_INTERVAL;
    let mut provider_refresh_at = HashMap::new();
    let mut expires_at = None;
    for credential in response.credentials {
        let provider = provider_for_host(&credential.host)
            .context("Unexpected forge in restricted credential response")?;
        if credential.host == GITHUB_HOST {
            let expiry = managed_expiry(&credential, now, received_at)?;
            expires_at = Some(expires_at.map_or(expiry, |old: Instant| old.min(expiry)));
        }
        let interval = self::refresh_interval(&credential, now);
        refresh_interval = refresh_interval.min(interval);
        provider_refresh_at
            .entry(provider)
            .and_modify(|deadline: &mut Instant| {
                *deadline = (*deadline).min(received_at + interval)
            })
            .or_insert(received_at + interval);
        credentials.push(GitCredential {
            code_forge: None,
            token: credential.token,
            username: credential.username,
            email: credential.email,
            host: credential.host,
            refresh_after: None,
        });
    }
    let credentials = unique_credentials_by_host(&credentials)?;
    if credentials.is_empty() {
        refresh_interval = REFRESH_FALLBACK_INTERVAL;
    }
    Ok(ValidatedCredentials {
        credentials,
        refresh_at: received_at + refresh_interval,
        provider_refresh_at,
        expires_at,
    })
}

async fn fetch(
    task_id: &str,
    ai_client: &Arc<dyn AIClient>,
    accepts_partial_refresh: bool,
    use_factory_repositories: bool,
    per_host: bool,
    providers: Option<Vec<TaskGitCredentialProvider>>,
) -> Result<
    (
        RestrictedTaskGitCredentialsOutput,
        Option<Vec<TaskGitCredentialProvider>>,
    ),
    TaskGitCredentialsError,
> {
    ensure_workload_token_available()?;
    let token = warp_isolation_platform::issue_workload_token(Some(Duration::from_secs(300)))
        .await
        .map_err(|error| TaskGitCredentialsError::Request(error.into()))?
        .token;
    let response = ai_client
        .get_restricted_task_git_credentials(RestrictedTaskGitCredentialsRequest {
            task_id: task_id.to_owned(),
            workload_token: token.clone(),
            accepts_partial_refresh,
            use_factory_repositories,
            per_host,
            providers: providers.clone(),
        })
        .await;
    match response {
        Err(error)
            if !per_host && providers.is_some() && is_unknown_provider_schema_error(&error) =>
        {
            let response = ai_client
                .get_restricted_task_git_credentials(RestrictedTaskGitCredentialsRequest {
                    task_id: task_id.to_owned(),
                    workload_token: token,
                    accepts_partial_refresh,
                    use_factory_repositories,
                    per_host: false,
                    providers: None,
                })
                .await?;
            Ok((response, None))
        }
        response => response.map(|response| (response, providers)),
    }
}

fn is_unknown_provider_schema_error(error: &TaskGitCredentialsError) -> bool {
    let TaskGitCredentialsError::Request(error) = error else {
        return false;
    };
    let message = error.to_string();
    message.contains("providers")
        && message.contains("TaskGitCredentialsInput")
        && (message.contains("is not defined by type")
            || message.contains("unknown field")
            || message.contains("field not defined"))
}

fn apply_github(store: &mut ManagedStore, response: &ValidatedCredentials) -> Result<()> {
    ensure!(
        response
            .expires_at
            .is_none_or(|expiry| expiry > Instant::now()),
        "Restricted GitHub credential expired before installation"
    );
    let Some(github) = response
        .credentials
        .iter()
        .find(|credential| credential.host == GITHUB_HOST)
    else {
        return clear_store(store);
    };
    let content = format!(
        "{GITHUB_CREDENTIAL_URL_PREFIX}{}{GITHUB_CREDENTIAL_URL_SUFFIX}\n",
        github.token
    );
    if let Err(error) = write_store(&store.directory, &content).and_then(|()| {
        write_gh_hosts_yml(std::slice::from_ref(github), &store.directory.join("gh"))
    }) {
        store.refresh_at = None;
        if let Err(cleanup) = clear_store(store) {
            log::error!(
                "Failed to clear GitHub credentials after a store write failure: {cleanup:#}"
            );
            return Err(cleanup.context(error));
        }
        return Err(error);
    }
    store.expires_at = response.expires_at;
    Ok(())
}

fn apply(store: &mut ManagedStore, response: &ValidatedCredentials) -> Result<()> {
    apply_github(store, response)?;
    store.refresh_at = Some(response.refresh_at);
    store.provider_refresh_at = response.provider_refresh_at.clone();
    let other = response
        .credentials
        .iter()
        .filter(|credential| credential.host != GITHUB_HOST)
        .cloned()
        .collect::<Vec<_>>();
    write_git_credentials(&other)
}

fn install(
    owner: &ManagedStoreOwner,
    response: &ValidatedCredentials,
    set_identity: bool,
) -> Result<()> {
    with_store(owner, |store| {
        install_helper(&store.directory, &response.credentials)?;
        if set_identity {
            if let Some(github) = response
                .credentials
                .iter()
                .find(|credential| credential.host == GITHUB_HOST)
            {
                git_config(&["user.name", github.username.as_deref().unwrap_or_default()])?;
                git_config(&["user.email", github.email.as_deref().unwrap_or_default()])?;
            }
            record_host_identities(&response.credentials);
        }
        apply(store, response)
    })
}

pub(crate) fn prepare_standby_credentials(
    owner: &ManagedStoreOwner,
    credentials: Vec<RestrictedTaskGitCredential>,
) -> Result<()> {
    ensure!(
        matches!(owner, ManagedStoreOwner::Standby { .. }),
        "Standby credentials need a standby owner"
    );
    prepare(owner)?;
    let result = validate_response(
        RestrictedTaskGitCredentialsOutput {
            removed_hosts: None,
            github_credential_mode: GitHubCredentialMode::RestrictedInstallation,
            credentials,
            failed_hosts: Vec::new(),
        },
        Utc::now(),
        Instant::now(),
    )
    .and_then(|response| install(owner, &response, true));
    if result.is_err() {
        log_cleanup(owner);
    }
    result
}

pub(crate) fn prepare_per_host_standby_credentials(
    owner: &ManagedStoreOwner,
    credentials: Vec<RestrictedTaskGitCredential>,
    repositories: &[SourceRepo],
) -> Result<()> {
    ensure!(
        matches!(owner, ManagedStoreOwner::Standby { .. }),
        "Standby credentials need a standby owner"
    );
    prepare(owner)?;
    let result = with_store(owner, |store| {
        per_host::bootstrap(
            store,
            per_host_standby_response(credentials),
            repositories,
            None,
        )
    });
    if result.is_err() {
        log_cleanup(owner);
    }
    result
}

pub(crate) fn refresh_per_host_standby_credentials(
    owner: &ManagedStoreOwner,
    credentials: Vec<RestrictedTaskGitCredential>,
) -> Result<(), TaskGitCredentialsError> {
    per_host::refresh(
        owner,
        per_host_standby_response(credentials),
        &SUPPORTED_PROVIDERS,
    )
}

fn per_host_standby_response(
    credentials: Vec<RestrictedTaskGitCredential>,
) -> RestrictedTaskGitCredentialsOutput {
    RestrictedTaskGitCredentialsOutput {
        removed_hosts: Some(Vec::new()),
        github_credential_mode: GitHubCredentialMode::RestrictedInstallation,
        credentials,
        failed_hosts: Vec::new(),
    }
}

pub(crate) fn require_checkout_hosts<'a>(
    owner: &ManagedStoreOwner,
    repositories: impl IntoIterator<Item = &'a SourceRepo>,
) -> Result<()> {
    with_store(owner, |store| {
        let policies = store
            .per_host
            .as_ref()
            .context("Missing per-host Git credentials")?;
        per_host::require_checkout_hosts(policies, repositories)
    })
}

pub(crate) async fn bootstrap_restricted_credentials(
    task_id: &str,
    ai_client: &Arc<dyn AIClient>,
    use_factory_repositories: bool,
    per_host_repositories: Option<&[SourceRepo]>,
) -> Result<(), TaskGitCredentialsError> {
    bootstrap_task(
        task_id,
        ai_client,
        use_factory_repositories,
        per_host_repositories,
        None,
    )
    .await
}

pub(crate) async fn install_assignment_credentials(
    task_id: &str,
    ai_client: &Arc<dyn AIClient>,
    use_factory_repositories: bool,
    per_host_repositories: Option<&[SourceRepo]>,
    prepared_checkouts: Option<&[(PathBuf, &str)]>,
) -> Result<(), TaskGitCredentialsError> {
    bootstrap_task(
        task_id,
        ai_client,
        use_factory_repositories,
        per_host_repositories,
        prepared_checkouts,
    )
    .await
}

async fn bootstrap_task(
    task_id: &str,
    ai_client: &Arc<dyn AIClient>,
    use_factory_repositories: bool,
    per_host_repositories: Option<&[SourceRepo]>,
    repositories: Option<&[(PathBuf, &str)]>,
) -> Result<(), TaskGitCredentialsError> {
    let owner = ManagedStoreOwner::from(task_id);
    prepare(&owner).map_err(TaskGitCredentialsError::Request)?;
    let mut guard = CredentialStoreGuard::new(owner.clone());
    let result = async {
        // Preparation is single-use. Retry only the raw fetch, never validation or installation.
        let (response, _) = with_retry(
            "Restricted Git credentials bootstrap",
            || {
                fetch(
                    task_id,
                    ai_client,
                    false,
                    use_factory_repositories,
                    per_host_repositories.is_some(),
                    None,
                )
            },
            is_retryable,
            |delay| async move {
                Timer::after(delay).await;
            },
            |attempt| GIT_CREDENTIALS_BOOTSTRAP_BACKOFF.get(attempt).copied(),
        )
        .await?;
        if let Some(expected) = per_host_repositories {
            return with_store(&owner, |store| {
                per_host::bootstrap(store, response, expected, repositories)
            })
            .map_err(TaskGitCredentialsError::Request);
        }
        let response = validate_response(response, Utc::now(), Instant::now())
            .map_err(TaskGitCredentialsError::Request)?;
        if let Some(repositories) = repositories {
            super::update_assignment_git_identity(&response.credentials, repositories);
        }
        install(&owner, &response, repositories.is_none())
            .map_err(TaskGitCredentialsError::Request)?;
        if repositories.is_some() {
            record_host_identities(&response.credentials);
        }
        Ok(())
    }
    .await;
    if result.is_ok() {
        guard.disarm();
    }
    result
}

fn log_cleanup(owner: &ManagedStoreOwner) {
    if let Err(error) = close_restricted_credentials(owner) {
        log::error!("Failed to close restricted GitHub store: {error:#}");
    }
}

pub(crate) fn is_transient_credential_error(error: &TaskGitCredentialsError) -> bool {
    match error {
        TaskGitCredentialsError::Platform { info, .. } => {
            info.retryable
                && matches!(
                    info.code,
                    PlatformErrorCode::InternalError
                        | PlatformErrorCode::ResourceUnavailable
                        | PlatformErrorCode::AgentStreamNetworkError
                )
                && info
                    .http_status
                    .is_none_or(|status| matches!(status, 408 | 429 | 500..=599))
        }
        TaskGitCredentialsError::Request(error) => is_transient_request_error(error),
        TaskGitCredentialsError::Unstructured { .. } => false,
    }
}

pub(crate) fn is_transient_request_error(error: &anyhow::Error) -> bool {
    let mut transient = false;
    for cause in error.chain() {
        if let Some(error) = cause.downcast_ref::<std::io::Error>() {
            transient |= matches!(
                error.kind(),
                ErrorKind::TimedOut
                    | ErrorKind::ConnectionReset
                    | ErrorKind::ConnectionAborted
                    | ErrorKind::NotConnected
            );
        }
        if let Some(error) = cause.downcast_ref::<TaskGitCredentialsError>() {
            if !is_transient_credential_error(error) {
                return false;
            }
            transient = true;
        }
        if let Some(error) = cause.downcast_ref::<GraphQLError>() {
            match error {
                GraphQLError::HttpError { status, .. } => {
                    if !matches!(status.as_u16(), 408 | 429 | 500..=599) {
                        return false;
                    }
                    transient = true;
                }
                GraphQLError::RequestError(error) | GraphQLError::ResponseError(error) => {
                    if error
                        .status()
                        .is_some_and(|status| !matches!(status.as_u16(), 408 | 429 | 500..=599))
                    {
                        return false;
                    }
                    transient |= error.is_timeout() || error.is_connect() || error.is_body();
                }
                GraphQLError::StagingAccessBlocked
                | GraphQLError::IapChallengeBlocked
                | GraphQLError::AnonymousSessionRejected
                | GraphQLError::SsoRequired => {
                    return false;
                }
            }
        }
        if let Some(error) = cause.downcast_ref::<reqwest::Error>() {
            if let Some(status) = error.status() {
                if !matches!(status.as_u16(), 408 | 429 | 500..=599) {
                    return false;
                }
                transient = true;
            }
            transient |= error.is_timeout() || error.is_connect() || error.is_body();
        }
        if let Some(error) = cause.downcast_ref::<HttpStatusError>() {
            if !matches!(error.status, 408 | 429 | 500..=599) {
                return false;
            }
            transient = true;
        }
    }
    transient
}

pub(crate) async fn refresh_restricted_credentials(
    task_id: &str,
    ai_client: &Arc<dyn AIClient>,
    use_factory_repositories: bool,
) -> Result<(), TaskGitCredentialsError> {
    let owner = ManagedStoreOwner::from(task_id);
    let (providers, per_host) = with_store(&owner, |store| {
        Ok((
            due_providers(store, Instant::now()),
            store.per_host.is_some(),
        ))
    })
    .map_err(TaskGitCredentialsError::Request)?;
    if providers.is_empty() {
        return Ok(());
    }
    let fetched = with_expiry(
        &owner,
        fetch(
            task_id,
            ai_client,
            true,
            use_factory_repositories,
            per_host,
            Some(providers),
        ),
    )
    .await
    .map_err(TaskGitCredentialsError::Request)?;
    match fetched {
        Ok((response, providers)) if per_host => per_host::refresh(
            &owner,
            response,
            providers.as_deref().unwrap_or(&SUPPORTED_PROVIDERS),
        ),
        Ok((response, providers)) => apply_partial_response(&owner, response, providers.as_deref()),
        Err(error) => apply_refresh(&owner, Err(error)),
    }
}

pub(crate) fn apply_standby_refresh(
    owner: &ManagedStoreOwner,
    credentials: Vec<RestrictedTaskGitCredential>,
) -> Result<(), TaskGitCredentialsError> {
    apply_refresh(
        owner,
        validate_response(
            RestrictedTaskGitCredentialsOutput {
                removed_hosts: None,
                github_credential_mode: GitHubCredentialMode::RestrictedInstallation,
                credentials,
                failed_hosts: Vec::new(),
            },
            Utc::now(),
            Instant::now(),
        )
        .map_err(TaskGitCredentialsError::Request),
    )
}

fn apply_partial_response(
    owner: &ManagedStoreOwner,
    response: RestrictedTaskGitCredentialsOutput,
    providers: Option<&[TaskGitCredentialProvider]>,
) -> Result<(), TaskGitCredentialsError> {
    let providers = providers.unwrap_or(&SUPPORTED_PROVIDERS);
    if response.github_credential_mode != GitHubCredentialMode::RestrictedInstallation
        || response
            .credentials
            .iter()
            .map(|credential| &credential.host)
            .chain(response.failed_hosts.iter())
            .any(|host| {
                provider_for_host(host).is_none_or(|provider| !providers.contains(&provider))
            })
        || response.failed_hosts.iter().any(|host| {
            response
                .credentials
                .iter()
                .any(|credential| credential.host == *host)
        })
    {
        return apply_refresh(
            owner,
            Err(TaskGitCredentialsError::Request(anyhow::anyhow!(
                "Restricted credential response has invalid mode, unrequested, or contradictory forges"
            ))),
        );
    }
    let now = Instant::now();
    let wall_now = Utc::now();
    let mut first_error = None;
    for provider in SUPPORTED_PROVIDERS
        .into_iter()
        .filter(|provider| providers.contains(provider))
    {
        let validated = validate_response(
            RestrictedTaskGitCredentialsOutput {
                github_credential_mode: response.github_credential_mode,
                removed_hosts: None,
                credentials: response
                    .credentials
                    .iter()
                    .filter(|credential| provider_for_host(&credential.host) == Some(provider))
                    .cloned()
                    .collect(),
                failed_hosts: response
                    .failed_hosts
                    .iter()
                    .filter(|host| provider_for_host(host) == Some(provider))
                    .cloned()
                    .collect(),
            },
            wall_now,
            now,
        );
        let result = with_store(owner, |store| {
            let result = match &validated {
                Ok(validated) => {
                    if provider == TaskGitCredentialProvider::Github {
                        apply_github(store, validated)
                    } else {
                        write_git_credentials(&validated.credentials)
                    }
                }
                Err(_) if provider == TaskGitCredentialProvider::Github => clear_store(store),
                Err(_) => Ok(()),
            };
            if result.is_err() || validated.is_err() {
                store
                    .provider_refresh_at
                    .insert(provider, now + REFRESH_FALLBACK_INTERVAL);
            } else if let Some(deadline) = validated
                .as_ref()
                .ok()
                .and_then(|validated| validated.provider_refresh_at.get(&provider))
            {
                store.provider_refresh_at.insert(provider, *deadline);
            } else {
                store.provider_refresh_at.remove(&provider);
            }
            update_refresh_at(store, now);
            result?;
            validated.map(|_| ())
        })
        .map_err(TaskGitCredentialsError::Request);
        if let Err(error) = result {
            if is_fatal_cleanup_error(&error) {
                return Err(error);
            }
            first_error.get_or_insert(error);
        }
    }
    first_error.map_or(Ok(()), Err)
}

fn apply_refresh(
    owner: impl Into<ManagedStoreOwner>,
    fetched: Result<ValidatedCredentials, TaskGitCredentialsError>,
) -> Result<(), TaskGitCredentialsError> {
    let owner = owner.into();
    match fetched {
        Ok(response) => with_store(&owner, |store| apply(store, &response))
            .map_err(TaskGitCredentialsError::Request),
        Err(error) => {
            if let Err(cleanup) = credential_fetch_failed(
                &owner,
                is_transient_credential_error(&error),
                Instant::now(),
            ) {
                log::error!("Failed to clear rejected GitHub credentials: {cleanup:#}");
                return Err(TaskGitCredentialsError::Request(cleanup.context(error)));
            }
            Err(error)
        }
    }
}

pub(crate) fn credential_fetch_failed(
    owner: &ManagedStoreOwner,
    transient: bool,
    now: Instant,
) -> Result<()> {
    with_store(owner, |store| {
        retry_due_providers(store, now);
        if store.per_host.is_some() {
            if transient {
                per_host::clear(store, |_, expiry| {
                    expiry.is_some_and(|expiry| expiry <= now)
                })?;
            } else {
                clear_store(store)?;
                store.provider_refresh_at.clear();
            }
        } else if !transient || store.expires_at.is_none_or(|expiry| expiry <= now) {
            clear_store(store)?;
            store.provider_refresh_at.insert(
                TaskGitCredentialProvider::Github,
                now + REFRESH_FALLBACK_INTERVAL,
            );
        }
        update_refresh_at(store, now);
        Ok(())
    })
}

fn due_providers(store: &ManagedStore, now: Instant) -> Vec<TaskGitCredentialProvider> {
    if !store.provider_refresh_at.is_empty()
        && store
            .provider_refresh_at
            .values()
            .all(|deadline| *deadline > now)
    {
        return Vec::new();
    }
    SUPPORTED_PROVIDERS
        .into_iter()
        .filter(|provider| {
            store
                .provider_refresh_at
                .get(provider)
                .is_none_or(|deadline| *deadline <= now)
        })
        .collect()
}

fn update_refresh_at(store: &mut ManagedStore, now: Instant) {
    store.refresh_at = Some(
        store
            .provider_refresh_at
            .values()
            .copied()
            .min()
            .unwrap_or(now + REFRESH_FALLBACK_INTERVAL),
    );
}

fn retry_due_providers(store: &mut ManagedStore, now: Instant) {
    for deadline in store
        .provider_refresh_at
        .values_mut()
        .filter(|deadline| **deadline <= now)
    {
        *deadline = now + REFRESH_FALLBACK_INTERVAL;
    }
    update_refresh_at(store, now);
}

fn clear_store(store: &mut ManagedStore) -> Result<()> {
    let mut cleanup_error = None;
    if store.per_host.is_some() {
        return per_host::clear(store, |_, _| true);
    }
    if let Err(write_error) = write_store(&store.directory, "") {
        let remove_result = (|| {
            let metadata = fs::symlink_metadata(&store.directory)?;
            ensure!(
                metadata.is_dir() && !metadata.file_type().is_symlink(),
                "Unsafe managed GitHub credential path"
            );
            match fs::remove_file(store.directory.join(GITHUB_CREDENTIAL_FILE)) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
                Err(error) => Err(anyhow::Error::new(error)),
            }
        })();
        if let Err(remove_error) = remove_result {
            cleanup_error = Some(remove_error.context(write_error));
        }
    }
    for name in ["hosts.yml", "hosts.yml.tmp"] {
        if let Err(error) = fs::remove_file(store.directory.join("gh").join(name))
            && error.kind() != ErrorKind::NotFound
        {
            cleanup_error = Some(anyhow::Error::new(error));
        }
    }
    if let Some(error) = cleanup_error {
        return Err(CredentialStoreCleanupError(error).into());
    }
    store.expires_at = None;
    Ok(())
}

#[cfg(test)]
fn clear_restricted_credentials(owner: impl Into<ManagedStoreOwner>) -> Result<()> {
    with_store(owner, |store| {
        store.refresh_at = None;
        clear_store(store)
    })
}

pub(crate) fn schedule_refresh_retry(owner: &ManagedStoreOwner, now: Instant) -> Result<()> {
    with_store(owner, |store| {
        retry_due_providers(store, now);
        Ok(())
    })
}

pub(crate) fn refresh_delay(owner: impl Into<ManagedStoreOwner>, now: Instant) -> Duration {
    with_store(owner, |store| {
        Ok(store
            .refresh_at
            .map(|deadline| deadline.saturating_duration_since(now)))
    })
    .ok()
    .flatten()
    .unwrap_or(REFRESH_FALLBACK_INTERVAL)
}

fn expire_credentials(owner: &ManagedStoreOwner, now: Instant) -> Result<()> {
    with_store(owner, |store| {
        if store.expires_at.is_some_and(|expiry| expiry <= now) {
            if store.per_host.is_some() {
                per_host::clear(store, |_, expiry| {
                    expiry.is_some_and(|expiry| expiry <= now)
                })?;
            } else {
                clear_store(store)?;
            }
        }
        Ok(())
    })
}

pub(crate) async fn with_expiry<T>(
    owner: &ManagedStoreOwner,
    operation: impl Future<Output = T>,
) -> Result<T> {
    let operation = operation.fuse();
    futures::pin_mut!(operation);
    loop {
        let expiry = with_store(owner, |store| Ok(store.expires_at))
            .ok()
            .flatten();
        let Some(expiry) = expiry else {
            return Ok(operation.await);
        };
        let timer = Timer::after(expiry.saturating_duration_since(Instant::now())).fuse();
        futures::pin_mut!(timer);
        futures::select_biased! {
            _ = timer => {
                expire_credentials(owner, Instant::now())?;
            }
            result = operation => return Ok(result),
        }
    }
}

fn with_store<T>(
    owner: impl Into<ManagedStoreOwner>,
    action: impl FnOnce(&mut ManagedStore) -> Result<T>,
) -> Result<T> {
    let owner = owner.into();
    let mut managed = MANAGED_STORE
        .lock()
        .map_err(|_| anyhow::anyhow!("GitHub store lock failed"))?;
    let managed = managed
        .as_mut()
        .filter(|managed| managed.owner == owner)
        .context("No active restricted GitHub store for this owner")?;
    action(managed)
}

pub(crate) fn close_restricted_credentials(owner: impl Into<ManagedStoreOwner>) -> Result<()> {
    let owner = owner.into();
    let mut managed = MANAGED_STORE
        .lock()
        .map_err(|_| anyhow::anyhow!("GitHub store lock failed"))?;
    if let Some(store) = managed.as_mut().filter(|managed| managed.owner == owner) {
        store.refresh_at = None;
        clear_store(store)?;
        *managed = None;
    }
    Ok(())
}

pub(crate) fn active_restricted_child_environment() -> Result<HashMap<OsString, OsString>> {
    let owner = MANAGED_STORE
        .lock()
        .map_err(|_| anyhow::anyhow!("GitHub store lock failed"))?
        .as_ref()
        .map(|store| (store.owner.clone(), store.per_host.is_some()));
    match owner {
        Some((owner, per_host)) => restricted_child_environment(owner, per_host),
        None => Ok(HashMap::new()),
    }
}

pub(crate) fn restricted_child_environment(
    owner: impl Into<ManagedStoreOwner>,
    per_host: bool,
) -> Result<HashMap<OsString, OsString>> {
    let owner = owner.into();
    let mut env = AUTH_ENV
        .iter()
        .map(|name| (OsString::from(*name), OsString::new()))
        .collect::<HashMap<_, _>>();
    env.insert(
        "GH_CONFIG_DIR".into(),
        owner_dir(&owner)?.join("gh").into_os_string(),
    );
    env.insert("GIT_TERMINAL_PROMPT".into(), "0".into());
    env.insert("HOME".into(), home_dir()?.into_os_string());
    env.insert(
        "GIT_CONFIG_GLOBAL".into(),
        home_dir()?.join(".gitconfig").into_os_string(),
    );
    env.insert("GIT_CONFIG_COUNT".into(), "0".into());
    env.insert(
        "WARP_GITHUB_CREDENTIAL_MODE".into(),
        if per_host {
            "restricted_per_host"
        } else {
            "restricted_installation"
        }
        .into(),
    );
    Ok(env)
}

pub(crate) fn protected_environment_key(key: &str) -> bool {
    GIT_OVERRIDE_ENV.contains(&key)
        || AUTH_ENV.contains(&key)
        || matches!(
            key,
            "HOME"
                | "GH_CONFIG_DIR"
                | "GIT_CONFIG_GLOBAL"
                | "GIT_CONFIG_COUNT"
                | "GIT_TERMINAL_PROMPT"
                | "WARP_GITHUB_CREDENTIAL_MODE"
        )
}

fn valid_config_count(value: Option<&OsStr>) -> bool {
    value.is_none_or(|value| value.is_empty() || value == "0")
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
pub(crate) fn existing_publish_token() -> Result<String> {
    ensure!(
        std::env::var("WARP_GITHUB_CREDENTIAL_MODE").as_deref() == Ok("restricted_installation"),
        "Verified publication requires a restricted hosted GitHub run"
    );
    let home = home_dir()?;
    ensure!(
        !GIT_OVERRIDE_ENV
            .iter()
            .chain(&[
                "GIT_INDEX_FILE",
                "GIT_OBJECT_DIRECTORY",
                "GIT_ALTERNATE_OBJECT_DIRECTORIES"
            ])
            .any(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()))
            && valid_config_count(std::env::var_os("GIT_CONFIG_COUNT").as_deref())
            && std::env::var_os("GIT_CONFIG_GLOBAL")
                .is_none_or(|path| path == home.join(".gitconfig").as_os_str()),
        "Verified publication does not allow Git environment overrides"
    );
    let store_root = managed_github_root(&home);
    let gh_dir =
        PathBuf::from(std::env::var_os("GH_CONFIG_DIR").context("No managed GitHub store")?);
    let mut components = gh_dir.strip_prefix(&store_root)?.components();
    let (Some(std::path::Component::Normal(owner)), Some(std::path::Component::Normal(gh)), None) =
        (components.next(), components.next(), components.next())
    else {
        bail!("Invalid managed GitHub store");
    };
    validate_owner_component(
        owner
            .to_str()
            .context("Invalid managed GitHub store owner")?,
    )?;
    ensure!(gh == "gh", "Invalid managed GitHub store");
    let dir = store_root.join(owner);
    for path in [home.join(".warp"), store_root, dir.clone()] {
        validate_publish_credential_path(&fs::symlink_metadata(path)?, true)?;
    }

    read_publish_token(&dir.join(GITHUB_CREDENTIAL_FILE))
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
fn validate_publish_credential_path(metadata: &fs::Metadata, directory: bool) -> Result<()> {
    ensure!(
        if directory {
            metadata.is_dir()
        } else {
            metadata.is_file()
        },
        "Unsafe managed GitHub credential path"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let denied_mode = if directory { 0o022 } else { 0o077 };
        ensure!(
            metadata.uid() == nix::unistd::Uid::effective().as_raw()
                && metadata.mode() & denied_mode == 0,
            "Unsafe managed GitHub credential permissions"
        );
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;

        use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        ensure!(
            metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0,
            "Unsafe managed GitHub credential path"
        );
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
fn read_publish_token(path: &Path) -> Result<String> {
    use std::io::Read as _;

    const MAX_CREDENTIAL_BYTES: u64 = 16 * 1024;
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;

        use windows::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0);
    }
    let file = options.open(path)?;
    validate_publish_credential_path(&file.metadata()?, false)?;

    let mut contents = String::new();
    file.take(MAX_CREDENTIAL_BYTES + 1)
        .read_to_string(&mut contents)
        .map_err(|_| anyhow::anyhow!("Could not read managed GitHub credential file"))?;
    ensure!(
        contents.len() as u64 <= MAX_CREDENTIAL_BYTES,
        "Invalid managed GitHub credential"
    );
    let token = contents
        .trim_end_matches(['\r', '\n'])
        .strip_prefix(GITHUB_CREDENTIAL_URL_PREFIX)
        .and_then(|value| value.strip_suffix(GITHUB_CREDENTIAL_URL_SUFFIX))
        .filter(|value| {
            value
                .strip_prefix("ghs_")
                .is_some_and(|secret| !secret.is_empty())
                && value
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
        })
        .context("No GitHub App installation credential in the managed store")?;
    Ok(token.to_owned())
}

pub(crate) fn validate_restricted_child_environment(
    env: &HashMap<OsString, OsString>,
) -> Result<()> {
    ensure!(
        !GIT_OVERRIDE_ENV.iter().any(|name| env
            .get(OsStr::new(name))
            .is_some_and(|value| !value.is_empty()))
            && valid_config_count(
                env.get(OsStr::new("GIT_CONFIG_COUNT"))
                    .map(OsString::as_os_str)
            ),
        "Restricted GitHub mode does not allow task-provided Git configuration overrides",
    );
    Ok(())
}

#[cfg(test)]
#[path = "restricted_tests.rs"]
mod tests;

#[cfg(all(test, not(target_family = "wasm")))]
#[path = "restricted_lifecycle_tests.rs"]
mod lifecycle_tests;

#[cfg(all(test, not(target_family = "wasm")))]
#[path = "restricted_provider_tests.rs"]
mod provider_tests;
