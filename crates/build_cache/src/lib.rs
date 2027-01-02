//! Persistent build cache management for sandboxed agents.
//!
//! This crate configures a sandbox environment to use attached persistent storage for caching
//! build artifacts and downloaded dependencies.
//!
//! The cache setup is aware of specific repositories and tech stacks. It:
//! 1. Scans repositories to identify the tools in use, such as the Swift Package Manager, Maven, Go, and more.
//! 2. Checks for system-level package managers such as Homebrew and `apt-get`.
//! 3. Consolidates the results into a single caching plan.
//! 4. Applies the plan to the system. The result is:
//!    * Per-repo cache mounts, such as `./target` in Rust codebases
//!    * Global cache mounts, such as the Go module download cache
//!    * Environment variables to inject into the agent's terminal session
//!
//! A cache mount is a redirect from the usual build output location to a location on the
//! persistent storage volume. On Linux, this is typically a bind mount. On macOS, it will be a
//! symbolic link.
//!
//! Currently, the implementation relies on [`spacectl`](https://github.com/namespacelabs/spacectl),
//! though this may change in the future.
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::future::Future;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_io::Timer;
use command::Stdio;
use command::r#async::Command;
use futures::stream::{self, StreamExt as _};
use futures_lite::future;
use is_executable::IsExecutable as _;
use itertools::Itertools;
use sha2::{Digest, Sha256};
use tokio::sync::watch;
use warp_core::safe_info;
use warp_errors::{ErrorExt, register_error};

mod discovery;
pub mod metadata;
pub mod spacectl;
mod sub_projects;

#[cfg(test)]
use discovery::produce_candidates;
use discovery::{CacheCandidate, CandidateKey, DETECTION_CONCURRENCY, candidate_receiver};
use metadata::{CacheMetadataError, CacheUsage, lexically_normalized, normalized_cache_root};
use spacectl::{
    Mount, MountContext, MountResponse, failed_planning_mode, run_spacectl_modes,
    run_spacectl_mount,
};
use sub_projects::{CargoWorkspace, needs_dry_run};

const SPACECTL_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_CAPTURED_OUTPUT_BYTES: usize = 4 * 1024;

/// Identifiers for a code repository.
///
/// These identifiers are used to scope repo-specific cache locations, such as
/// project-level build output directories.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct RepoIdentity {
    pub forge_host: String,
    pub owner: String,
    pub repo: String,
    instance_uid: Option<String>,
}

impl RepoIdentity {
    pub fn new(
        forge_host: impl Into<String>,
        owner: impl Into<String>,
        repo: impl Into<String>,
    ) -> Self {
        Self {
            forge_host: forge_host.into().trim().to_ascii_lowercase(),
            owner: owner.into().trim().to_ascii_lowercase(),
            repo: repo.into().trim().to_ascii_lowercase(),
            instance_uid: None,
        }
    }

    pub fn with_instance_uid(mut self, instance_uid: Option<String>) -> Self {
        self.instance_uid = instance_uid;
        self
    }
}

/// Key for scoping per-repository build caches. Cache keys are derived from [`RepoIdentity`] values.
///
/// The key format is opaque, but should be as stable as possible. Any changes make existing cache
/// data inaccessible.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct RepoCacheKey(String);

impl RepoCacheKey {
    pub fn derive(identity: &RepoIdentity) -> Self {
        let mut hasher = Sha256::new();
        for part in [&identity.forge_host, &identity.owner, &identity.repo]
            .into_iter()
            .chain(identity.instance_uid.as_ref())
        {
            let bytes = part.as_bytes();
            hasher.update((bytes.len() as u64).to_be_bytes());
            hasher.update(bytes);
        }
        Self(hex::encode(hasher.finalize()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for RepoCacheKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[error("repository cache keys must be exactly 64 lowercase hexadecimal characters")]
pub struct InvalidRepoCacheKey;

/// Ownership scope for a given cache mount.
///
/// The scope determines whether multiple repositories using the same toolchain may share their
/// cache or not.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CacheScope {
    /// This cache mount is specific to a particular repository (e.g. a Rust `./target` directory).
    Repository { name: String, key: RepoCacheKey },
    /// This cache mount is global to the system (e.g. the Homebrew download cache).
    Global,
}

impl CacheScope {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Repository { .. } => "repository",
            Self::Global => "global",
        }
    }

    pub fn repo_key(&self) -> Option<&RepoCacheKey> {
        match self {
            Self::Repository { key, .. } => Some(key),
            Self::Global => None,
        }
    }
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct RepositoryCacheSource {
    pub name: String,
    pub identity: RepoIdentity,
    pub cwd: PathBuf,
}

/// Description of the caches to configure in a particular scope.
///
/// For repository scopes, this is essentially the cache plan for that repository. For the global
/// scope, this is a synthetic combination of all caches to enable in the sandbox.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CacheConfiguration {
    /// Scope of this configuration.
    pub scope: CacheScope,
    /// The working directory to resolve cache source locations from. For repository scopes, this
    /// is the repository root. For global configurations, this has no meaningful value and is set
    /// to a temporary directory.
    pub cwd: PathBuf,
    /// Directory to store this configuration's cache data in within the persistent storage volume.
    pub relative_cache_dir: PathBuf,
    /// Set of cache modes to enable. Each cache mode corresponds to a tool, package manager, or
    /// language runtime. Values are generally stable, but should be considered opaque.
    pub modes: Vec<String>,
}

/// An executable plan for setting up build caches on the current host.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CacheSetupPlan {
    /// The location of the persistent cache volume.
    pub cache_root: PathBuf,
    /// Individual cache configurations. This contains one or more repository-specific
    /// configurations followed by a global configuration.
    pub configurations: Vec<CacheConfiguration>,
}

impl CacheSetupPlan {
    pub fn try_new(
        cache_root: PathBuf,
        configurations: Vec<CacheConfiguration>,
    ) -> Result<Self, PlanInvariantError> {
        let plan = Self {
            cache_root,
            configurations,
        };
        plan.validate()?;
        Ok(plan)
    }

    /// Validate that a cache plan is valid. A valid plan:
    /// * Contains one or more cache configurations
    /// * Ends in a globally-scoped cache configuration
    /// * Lists repository configurations in order by cache key
    /// * Uses unique repository working directories and cache locations
    /// * Only uses safe cache locations within the cache volume (no absolute paths, `..`, or `.` components)
    pub fn validate(&self) -> Result<(), PlanInvariantError> {
        let Some((global, repositories)) = self.configurations.split_last() else {
            return Err(PlanInvariantError);
        };
        if !matches!(global.scope, CacheScope::Global) {
            return Err(PlanInvariantError);
        }

        let mut previous_key: Option<&RepoCacheKey> = None;
        let mut repository_cwds = BTreeSet::new();
        let mut repository_cache_dirs = BTreeSet::new();
        for configuration in repositories {
            let CacheScope::Repository { key, .. } = &configuration.scope else {
                return Err(PlanInvariantError);
            };
            if previous_key.is_some_and(|previous| previous > key) {
                return Err(PlanInvariantError);
            }
            previous_key = Some(key);
            if !repository_cwds.insert(&configuration.cwd)
                || !repository_cache_dirs.insert(&configuration.relative_cache_dir)
            {
                return Err(PlanInvariantError);
            }
        }

        for configuration in &self.configurations {
            if configuration.modes.is_empty()
                || !configuration
                    .modes
                    .windows(2)
                    .all(|window| window[0] < window[1])
                || !is_safe_relative_cache_dir(&configuration.relative_cache_dir)
            {
                return Err(PlanInvariantError);
            }
        }
        if global.relative_cache_dir != Path::new("shared") {
            return Err(PlanInvariantError);
        }
        Ok(())
    }
}

fn is_safe_relative_cache_dir(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && !path.is_absolute()
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[error("cache setup plan invariant violated")]
pub struct PlanInvariantError;

#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum CacheSetupError {
    #[error("failed to create a build cache directory")]
    RootCreationFailed,
    #[error("failed to spawn spacectl")]
    SpawnFailed,
    #[error(
        "spacectl exited unsuccessfully (exit code {exit_code:?}): stdout: {stdout}; stderr: {stderr}"
    )]
    NonzeroExit {
        exit_code: Option<i32>,
        stdout: String,
        stderr: String,
    },
    #[error("failed to parse spacectl JSON output")]
    JsonParseFailed,
    #[error("spacectl timed out")]
    Timeout,
    #[error("failed to export build cache environment variables")]
    EnvExportFailed,
    #[error("cache setup plan invariant violated")]
    PlanInvariantFailed,
}

impl CacheSetupError {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::RootCreationFailed => "root_creation_failed",
            Self::SpawnFailed => "spawn_failed",
            Self::NonzeroExit { .. } => "nonzero_exit",
            Self::JsonParseFailed => "json_parse_failed",
            Self::Timeout => "timeout",
            Self::EnvExportFailed => "env_export_failed",
            Self::PlanInvariantFailed => "plan_invariant_failed",
        }
    }

    pub fn exit_code(&self) -> Option<i32> {
        match self {
            Self::NonzeroExit { exit_code, .. } => *exit_code,
            Self::RootCreationFailed
            | Self::SpawnFailed
            | Self::JsonParseFailed
            | Self::Timeout
            | Self::EnvExportFailed
            | Self::PlanInvariantFailed => None,
        }
    }
}

impl ErrorExt for CacheSetupError {
    fn is_actionable(&self) -> bool {
        match self {
            Self::JsonParseFailed | Self::EnvExportFailed | Self::PlanInvariantFailed => true,
            Self::RootCreationFailed
            | Self::SpawnFailed
            | Self::NonzeroExit { .. }
            | Self::Timeout => false,
        }
    }
}
register_error!(CacheSetupError);

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ModeCacheStats {
    pub cache_hits: usize,
    pub cache_misses: usize,
}

/// Report from preparing caches for a particular scope. This corresponds to a single call to
/// `spacectl cache mount`. The content is highly coupled to `spacectl`, and should only be used
/// for telemetry.
#[derive(Clone, Debug)]
pub struct CachePreparationReport {
    pub scope: CacheScope,
    pub modes: Vec<String>,
    pub relative_cache_dir: PathBuf,
    pub response: Option<MountResponse>,
    pub error: Option<CacheSetupError>,
    pub duration: Duration,
    pub mode_stats: BTreeMap<String, ModeCacheStats>,
}

impl CachePreparationReport {
    pub fn succeeded(&self) -> bool {
        self.error.is_none() && self.response.is_some()
    }
}

/// Report from preparing caches for an environment.
#[derive(Clone, Debug, Default)]
pub struct CacheSetupReport {
    pub plan: Option<CacheSetupPlan>,
    pub invocations: Vec<CachePreparationReport>,
    pub add_envs: BTreeMap<String, String>,
    pub mounted_paths: Vec<spacectl::Mount>,
}

impl CacheSetupReport {
    /// Convert successful mounts to volume-relative usage records.
    pub fn cache_usage(&self, cache_root: &Path) -> Result<Vec<CacheUsage>, CacheMetadataError> {
        let cache_root = normalized_cache_root(cache_root)?;
        self.mounted_paths
            .iter()
            // Older spacectl responses may omit paths; they cannot be attributed to a volume entry.
            .filter(|mount| {
                !mount.cache_path.as_os_str().is_empty() && !mount.mount_path.as_os_str().is_empty()
            })
            .map(|mount| {
                Ok(CacheUsage {
                    path: mount
                        .cache_path
                        .strip_prefix(&cache_root)
                        .map_err(|_| CacheMetadataError::InvalidPath)?
                        .to_owned(),
                    cache_framework: Some(mount.mode.clone()),
                    mount_target: vec![
                        mount
                            .mount_path
                            .to_str()
                            .ok_or(CacheMetadataError::InvalidPath)?
                            .to_owned(),
                    ],
                })
            })
            .collect()
    }
    /// List scoped cache setups which could not be mounted successfully.
    pub fn degradations(&self) -> impl Iterator<Item = &CachePreparationReport> {
        self.invocations
            .iter()
            .filter(|invocation| invocation.error.is_some())
    }
}

#[derive(Clone)]
struct DetectedCacheModes {
    order: CandidateKey,
    source: RepositoryCacheSource,
    relative_cache_dir: PathBuf,
    modes: Vec<String>,
    /// Dry-run destinations: checkout-relative inside the repository, absolute outside it.
    /// `None` when the dry run did not report a complete destination for every mount.
    repository_mount_paths: Option<BTreeSet<PathBuf>>,
}

struct CandidateDetection {
    order: CandidateKey,
    invocation: CachePreparationReport,
    detected: Option<DetectedCacheModes>,
    scheduled: bool,
    dry_run: bool,
}

struct RepositoryDetection {
    cargo_workspace: CargoWorkspace,
    root_modes: watch::Sender<Option<Vec<String>>>,
}

/// Calculates cache modes corresponding to global tools like package managers, which are not
/// detected from an individual repo.
pub fn global_cache_modes() -> Vec<String> {
    let mut modes = Vec::new();
    if cfg!(target_os = "linux") && has_command("apt-config") {
        modes.push("apt".to_owned());
    }
    if cfg!(target_os = "macos") && has_command("brew") {
        modes.push("brew".to_owned());
    }
    modes
}

/// Check if `command` exists on the current `$PATH`.
fn has_command(command: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|path| {
        std::env::split_paths(&path).any(|directory| directory.join(command).is_executable())
    })
}
/// Ensure a writable cache directory, escalating to non-interactive `sudo` on Unix if needed.
///
/// Cache volumes can retain root-owned directories across runs. Ownership repairs are
/// non-recursive and limited to the target and newly created ancestors; pre-existing parents are
/// left alone. Unavailable or unsuccessful escalation degrades to
/// [`CacheSetupError::RootCreationFailed`].
async fn create_cache_dir_all<F, Fut>(path: &Path, run_command: &F) -> Result<(), CacheSetupError>
where
    F: Fn(Command) -> Fut,
    Fut: Future<Output = Result<Vec<u8>, CacheSetupError>>,
{
    let mut missing_directories = Vec::new();
    for directory in path.ancestors() {
        match std::fs::symlink_metadata(directory) {
            Ok(metadata) => {
                if directory == path && metadata.file_type().is_symlink() {
                    return Err(CacheSetupError::RootCreationFailed);
                }
                break;
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {
                missing_directories.push(directory);
            }
            Err(_) => return Err(CacheSetupError::RootCreationFailed),
        }
    }
    #[cfg(unix)]
    if path.is_dir() && cache_directory_is_writable(path) {
        return Ok(());
    }
    #[cfg(not(unix))]
    if path.is_dir() {
        return Ok(());
    }
    let needs_mkdir = match std::fs::create_dir_all(path) {
        Ok(()) => {
            #[cfg(not(unix))]
            return Ok(());
            #[cfg(unix)]
            {
                if cache_directory_is_writable(path) {
                    return Ok(());
                }
                false
            }
        }

        Err(error) if error.kind() != ErrorKind::PermissionDenied => {
            tracing::warn!(
                target: "build_cache",
                error = ?error,
                "failed to create cache directory"
            );
            return Err(CacheSetupError::RootCreationFailed);
        }
        Err(error) => {
            tracing::warn!(
                target: "build_cache",
                error = ?error,
                "cache directory creation was denied; trying sudo fallback"
            );
            true
        }
    };

    #[cfg(not(unix))]
    {
        let _ = (run_command, needs_mkdir);
        Err(CacheSetupError::RootCreationFailed)
    }

    #[cfg(unix)]
    {
        let owner = current_owner();
        if needs_mkdir {
            let mut mkdir = Command::new_with_process_group("sudo");
            mkdir.args(["-n", "mkdir", "-p", "--"]).arg(path);
            if let Err(error) = run_command(mkdir).await {
                tracing::warn!(
                    target: "build_cache",
                    operation = "sudo mkdir",
                    error = ?error,
                    "sudo cache directory creation failed"
                );
                return Err(CacheSetupError::RootCreationFailed);
            }
        }

        if missing_directories.is_empty() {
            missing_directories.push(path);
        }
        for directory in missing_directories.into_iter().rev() {
            if !std::fs::symlink_metadata(directory)
                .is_ok_and(|metadata| metadata.is_dir() && !metadata.file_type().is_symlink())
            {
                return Err(CacheSetupError::RootCreationFailed);
            }
            let mut chown = Command::new_with_process_group("sudo");
            chown
                .args(["-n", "chown", "-h", "--", &owner])
                .arg(directory);
            if let Err(error) = run_command(chown).await {
                tracing::warn!(
                    target: "build_cache",
                    operation = "sudo chown",
                    error = ?error,
                    "sudo cache directory ownership update failed"
                );
                return Err(CacheSetupError::RootCreationFailed);
            }
            if !cache_directory_is_writable(directory) {
                return Err(CacheSetupError::RootCreationFailed);
            }
            tracing::info!(
                target: "build_cache",
                directory = ?directory,
                "repaired cache directory ownership"
            );
        }
        Ok(())
    }
}

#[cfg(unix)]
fn cache_directory_is_writable(path: &Path) -> bool {
    use nix::{NixPath, libc};

    path.with_nix_path(|path| unsafe {
        libc::faccessat(
            libc::AT_FDCWD,
            path.as_ptr(),
            libc::W_OK | libc::X_OK,
            libc::AT_EACCESS,
        )
    })
    .is_ok_and(|result| result == 0)
}

#[cfg(unix)]
fn current_owner() -> String {
    let uid = nix::unistd::geteuid().as_raw();
    let gid = nix::unistd::getegid().as_raw();
    format!("{uid}:{gid}")
}

/// Default implementation of the `run_command` hook for [`setup_cache`].
pub async fn default_run_command(command: Command) -> Result<Vec<u8>, CacheSetupError> {
    run_command_with_timeout(command, SPACECTL_TIMEOUT).await
}

/// Run a [`Command`] with a timeout. If the timeout expires or the future is dropped, then the
/// process is forcibly killed.
async fn run_command_with_timeout(
    mut command: Command,
    timeout: Duration,
) -> Result<Vec<u8>, CacheSetupError> {
    command
        .kill_on_drop(true)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let output = async {
        command
            .output()
            .await
            .map_err(|_| CacheSetupError::SpawnFailed)
    };
    let timeout = async {
        Timer::after(timeout).await;
        Err(CacheSetupError::Timeout)
    };
    let output = future::race(output, timeout).await?;
    if !output.status.success() {
        return Err(CacheSetupError::NonzeroExit {
            exit_code: output.status.code(),
            stdout: bounded_output(&output.stdout, "stdout"),
            stderr: bounded_output(&output.stderr, "stderr"),
        });
    }
    Ok(output.stdout)
}

fn bounded_output(output: &[u8], stream: &str) -> String {
    let truncated = output.len() > MAX_CAPTURED_OUTPUT_BYTES;
    let output = &output[..output.len().min(MAX_CAPTURED_OUTPUT_BYTES)];
    let mut output = String::from_utf8_lossy(output).trim_end().to_owned();
    if truncated {
        output.push_str(&format!("\n[{stream} truncated]"));
    }
    output
}

/// Set up build caching on the current host. See the crate-level documentation for a description
/// of the setup process. This configures caches for all detected repositories, as well as any
/// given global modes.
///
/// This should only be called once per sandbox, as it modifies shared filesystem locations.
/// The calling process need not run with superuser privileges, but the implementation may
/// escalate privileges with `sudo` or similar. It must be called from a Tokio runtime because
/// repository discovery uses Tokio's blocking pool.
#[tracing::instrument(
    name = "setup_caches",
    skip_all,
    fields(
        tags.cloud_agent = true,
        detection_limit = DETECTION_CONCURRENCY,
        total_scheduled_detects = tracing::field::Empty,
        total_dry_runs = tracing::field::Empty,
    )
)]
pub async fn setup_cache<F, Fut>(
    cache_root: PathBuf,
    repositories: Vec<RepositoryCacheSource>,
    additional_global_modes: Vec<String>,
    run_command: F,
) -> CacheSetupReport
where
    F: Fn(Command) -> Fut,
    Fut: Future<Output = Result<Vec<u8>, CacheSetupError>>,
{
    let mut report = CacheSetupReport::default();
    let run_command = Arc::new(run_command);

    let prepare_run_command = Arc::clone(&run_command);
    let prepare_cache_root = cache_root.clone();
    // Preparing inside the source stream prevents permission fallbacks from racing while still
    // allowing each preparation to overlap dry-run detections already in flight.
    let candidates = stream::unfold(
        (
            candidate_receiver(repositories),
            None::<Arc<RepositoryDetection>>,
        ),
        move |(mut receiver, cargo_workspace)| {
            let run_command = Arc::clone(&prepare_run_command);
            let cache_root = prepare_cache_root.clone();
            async move {
                let candidate = receiver.recv().await?;
                // Discovery emits each repository root before its sub-projects.
                let cargo_workspace = match cargo_workspace {
                    Some(workspace) if candidate.key.normalized_relative_path.is_some() => {
                        workspace
                    }
                    _ => Arc::new(RepositoryDetection {
                        cargo_workspace: CargoWorkspace::new(candidate.repository_root.clone()),
                        root_modes: watch::channel(None).0,
                    }),
                };
                let configuration_root = cache_root.join(&candidate.relative_cache_dir);
                let preparation_error =
                    create_cache_dir_all(&configuration_root, run_command.as_ref())
                        .await
                        .err();
                Some((
                    (
                        candidate,
                        configuration_root,
                        preparation_error,
                        Arc::clone(&cargo_workspace),
                    ),
                    (receiver, Some(cargo_workspace)),
                ))
            }
        },
    );
    let detect_run_command = Arc::clone(&run_command);
    let mut detection_results = candidates
        .map(
            move |(candidate, configuration_root, preparation_error, cargo_workspace)| {
                let run_command = Arc::clone(&detect_run_command);
                async move {
                    let is_root = candidate.key.normalized_relative_path.is_none();
                    let detection = detect_candidate(
                        candidate,
                        configuration_root,
                        preparation_error,
                        &cargo_workspace,
                        run_command.as_ref(),
                    )
                    .await;
                    if is_root {
                        let modes = detection
                            .detected
                            .as_ref()
                            .filter(|detected| detected.repository_mount_paths.is_some())
                            .map(|detected| detected.modes.clone())
                            .unwrap_or_default();
                        cargo_workspace.root_modes.send_replace(Some(modes));
                    }
                    detection
                }
            },
        )
        .buffer_unordered(DETECTION_CONCURRENCY)
        .collect::<Vec<_>>()
        .await;
    let span = tracing::Span::current();
    span.record(
        "total_scheduled_detects",
        detection_results
            .iter()
            .filter(|result| result.scheduled)
            .count() as u64,
    );
    span.record(
        "total_dry_runs",
        detection_results
            .iter()
            .filter(|result| result.dry_run)
            .count() as u64,
    );
    detection_results.sort_by(|left, right| left.order.cmp(&right.order));
    let mut detected_modes = Vec::new();
    for result in detection_results {
        if let Some(detected) = result.detected {
            detected_modes.push(detected);
        }
        report.invocations.push(result.invocation);
    }

    // Canonical ordering keeps detection timing from changing the resulting mount plan.
    let plan = match construct_plan(cache_root, detected_modes, additional_global_modes) {
        Ok(Some(plan)) => plan,
        Ok(None) => return report,
        Err(error) => {
            tracing::error!(error = ?error, "Cache planning failed");
            report.invocations.push(failed_invocation(
                CacheScope::Global,
                Vec::new(),
                PathBuf::from("shared"),
                error,
                Duration::ZERO,
            ));
            return report;
        }
    };

    // Real mounts remain serial because cache destinations may overlap across scopes.
    let mut repository_env = BTreeMap::new();
    let mut global_env = None;
    for configuration in &plan.configurations {
        let configuration_root = plan.cache_root.join(&configuration.relative_cache_dir);
        let invocations = if create_cache_dir_all(&configuration_root, run_command.as_ref())
            .await
            .is_err()
        {
            vec![failed_invocation(
                configuration.scope.clone(),
                configuration.modes.clone(),
                configuration.relative_cache_dir.clone(),
                CacheSetupError::RootCreationFailed,
                Duration::ZERO,
            )]
        } else {
            safe_info!(
                safe: ("Mounting cache modes {:?} for scope kind '{}'", configuration.modes, configuration.scope.kind()),
                full: ("Mounting cache modes {:?} for {:?}", configuration.modes, configuration.scope)
            );
            match &configuration.scope {
                CacheScope::Repository { .. } => vec![
                    mount_modes(
                        configuration,
                        &configuration_root,
                        configuration.modes.clone(),
                        run_command.as_ref(),
                    )
                    .await,
                ],
                CacheScope::Global => {
                    mount_global(configuration, &configuration_root, run_command.as_ref()).await
                }
            }
        };

        for invocation in invocations {
            if let Some(response) = &invocation.response {
                report.mounted_paths.extend(response.output.mounts.clone());
                tracing::info!(cache_result = ?response.output, modes = ?response.input.modes, scope = ?configuration.scope, "Mounted cache paths");

                match &configuration.scope {
                    CacheScope::Repository { .. } => {
                        for (name, value) in &response.output.add_envs {
                            if repository_env.insert(name.clone(), value.clone()).is_some() {
                                log::warn!(
                                    "repository build-cache environment conflict resolved by canonical repository order"
                                );
                            }
                        }
                    }
                    // Successful global invocations are in canonical mode order, so later modes
                    // win conflicts.
                    CacheScope::Global => global_env
                        .get_or_insert_with(BTreeMap::new)
                        .extend(response.output.add_envs.clone()),
                }
            }
            report.invocations.push(invocation);
        }
    }

    // The global response covers all detected modes; repository values are only a fallback.
    report.add_envs = global_env.unwrap_or(repository_env);
    report.add_envs.retain(|name, _| {
        if is_valid_env_name(name) {
            true
        } else {
            tracing::warn!(
                target: "build_cache",
                "ignored invalid build-cache environment variable name"
            );
            false
        }
    });
    report.plan = Some(plan);
    report
}

async fn mount_modes<F, Fut>(
    configuration: &CacheConfiguration,
    configuration_root: &Path,
    modes: Vec<String>,
    run_command: &F,
) -> CachePreparationReport
where
    F: Fn(Command) -> Fut,
    Fut: Future<Output = Result<Vec<u8>, CacheSetupError>>,
{
    run_spacectl_mount(
        configuration.scope.clone(),
        modes,
        false,
        MountContext {
            relative_cache_dir: configuration.relative_cache_dir.clone(),
            cache_root: configuration_root.to_owned(),
            cwd: configuration.cwd.clone(),
            stable_child_id: String::new(),
        },
        run_command,
    )
    .await
}

/// Mounts the global configuration so that one failing mode cannot prevent caching for the
/// others. When spacectl names the mode whose planning failed, that mode is dropped and the rest
/// are retried. Otherwise, each remaining mode is mounted in its own invocation.
///
/// spacectl derives each mount's cache location from its destination alone, so splitting modes
/// across invocations keeps the on-volume layout. The one exception is `swiftpm`, which also
/// mounts Xcode's module cache when `xcode` is not part of the same invocation.
///
/// Every invocation either succeeds, drops a mode, or ends the retries, so this makes at most
/// twice as many invocations as there are modes. Each dropped or failed mode is reported in its
/// own failed invocation, and successful invocations are returned in canonical mode order.
async fn mount_global<F, Fut>(
    configuration: &CacheConfiguration,
    configuration_root: &Path,
    run_command: &F,
) -> Vec<CachePreparationReport>
where
    F: Fn(Command) -> Fut,
    Fut: Future<Output = Result<Vec<u8>, CacheSetupError>>,
{
    let mut modes = configuration.modes.clone();
    let mut invocations = Vec::new();
    while !modes.is_empty() {
        let invocation = mount_modes(
            configuration,
            configuration_root,
            modes.clone(),
            run_command,
        )
        .await;
        let Some(error) = invocation.error.clone() else {
            invocations.push(invocation);
            break;
        };
        if let Some(mode) = failed_planning_mode(&error, &modes) {
            tracing::warn!(mode, "Retrying global cache mount without failing mode");
            modes.retain(|candidate| *candidate != mode);
            invocations.push(failed_invocation(
                CacheScope::Global,
                vec![mode],
                configuration.relative_cache_dir.clone(),
                error,
                invocation.duration,
            ));
            continue;
        }
        if modes.len() == 1 {
            invocations.push(invocation);
            break;
        }
        tracing::warn!("Mounting global cache modes individually after unattributed failure");
        for mode in modes {
            invocations.push(
                mount_modes(configuration, configuration_root, vec![mode], run_command).await,
            );
        }
        break;
    }
    invocations
}

/// Detects the cache modes for `candidate`. Repository roots always get a full dry run so their
/// mount destinations are known. Sub-projects first use the cheaper mode-only detection and only
/// escalate to a dry run if their modes might add an unclaimed destination.
async fn detect_candidate<F, Fut>(
    candidate: CacheCandidate,
    configuration_root: PathBuf,
    preparation_error: Option<CacheSetupError>,
    repository: &RepositoryDetection,
    run_command: &F,
) -> CandidateDetection
where
    F: Fn(Command) -> Fut,
    Fut: Future<Output = Result<Vec<u8>, CacheSetupError>>,
{
    let scope = CacheScope::Repository {
        name: candidate.source.name.clone(),
        key: candidate.key.repo_key.clone(),
    };
    if let Some(error) = preparation_error {
        return CandidateDetection {
            order: candidate.key,
            invocation: failed_invocation(
                scope,
                Vec::new(),
                candidate.relative_cache_dir,
                error,
                Duration::ZERO,
            ),
            detected: None,
            scheduled: false,
            dry_run: false,
        };
    }

    if let Some(stable_child_id) = &candidate.stable_child_id {
        let invocation = run_spacectl_modes(
            scope.clone(),
            candidate.relative_cache_dir.clone(),
            &candidate.source.cwd,
            stable_child_id,
            run_command,
        )
        .await;
        let mut root_modes = repository.root_modes.subscribe();
        let covered_by_root = if invocation.succeeded() && !invocation.modes.is_empty() {
            root_modes
                .wait_for(Option::is_some)
                .await
                .ok()
                .and_then(|modes| modes.as_ref().cloned())
                .is_some_and(|root_modes| {
                    invocation
                        .modes
                        .iter()
                        .all(|mode| root_modes.contains(mode))
                })
        } else {
            false
        };
        if invocation.succeeded()
            && (invocation.modes.is_empty()
                || covered_by_root
                    && !needs_dry_run(
                        &invocation.modes,
                        &candidate.source.cwd,
                        &candidate.repository_root,
                        &repository.cargo_workspace,
                        run_command,
                    )
                    .await)
        {
            let detected = (!invocation.modes.is_empty()).then(|| DetectedCacheModes {
                order: candidate.key.clone(),
                source: candidate.source,
                relative_cache_dir: candidate.relative_cache_dir,
                modes: invocation.modes.clone(),
                repository_mount_paths: Some(BTreeSet::new()),
            });
            return CandidateDetection {
                order: candidate.key,
                invocation,
                detected,
                scheduled: true,
                dry_run: false,
            };
        }
    }

    let invocation = run_spacectl_mount(
        scope,
        Vec::new(),
        true,
        MountContext {
            relative_cache_dir: candidate.relative_cache_dir.clone(),
            cache_root: configuration_root,
            cwd: candidate.source.cwd.clone(),
            stable_child_id: candidate.stable_child_id.clone().unwrap_or_default(),
        },
        run_command,
    )
    .await;
    let detected = invocation.response.as_ref().and_then(|response| {
        let modes = canonical_modes(response.input.modes.clone());
        if modes.is_empty() {
            None
        } else {
            Some(DetectedCacheModes {
                order: candidate.key.clone(),
                repository_mount_paths: repository_mount_paths(
                    &candidate.repository_root,
                    &candidate.source.cwd,
                    &response.output.mounts,
                ),
                source: candidate.source,
                relative_cache_dir: candidate.relative_cache_dir,
                modes,
            })
        }
    });
    CandidateDetection {
        order: candidate.key,
        invocation,
        detected,
        scheduled: true,
        dry_run: true,
    }
}

/// Normalizes dry-run destinations for comparison within one repository, including external paths.
/// Checkout-relative identities let lexical and symlink-resolved roots claim the same destinations.
fn repository_mount_paths(
    repository_root: &Path,
    cwd: &Path,
    mounts: &[Mount],
) -> Option<BTreeSet<PathBuf>> {
    if mounts.is_empty() {
        return None;
    }
    let repository_root = std::path::absolute(repository_root).ok()?;
    let cwd = std::path::absolute(cwd).ok()?;
    let roots = [
        Some(lexically_normalized(&repository_root)),
        std::fs::canonicalize(&repository_root).ok(),
    ];
    let mut paths = BTreeSet::new();
    for mount in mounts {
        if mount.mount_path.as_os_str().is_empty() {
            return None;
        }
        let destination = lexically_normalized(&cwd.join(&mount.mount_path));
        if let Some(relative) = roots
            .iter()
            .flatten()
            .find_map(|root| destination.strip_prefix(root).ok())
        {
            paths.insert(relative.to_owned());
        } else {
            paths.insert(destination);
        }
    }
    Some(paths)
}

/// Construct a plan for setting up build caches on the current system. This requires:
/// - Analysis of the toolchains used in each repository (`detections`)
/// - System-level toolchains such as package managers
///
/// The cache plan consists of all per-repository cache configurations, sorted by cache key,
/// followed by a single global configuration. The global configuration includes all cache
/// modes across repos, plus any system-level modes.
///
/// Putting all repo-derived cache modes in the global configuration is counterintuitive, but
/// necessary for multi-repo environments. The problem is that a given cache mode might set
/// both globally-scoped mounts and repo-scoped mounts. For example, the `rust` mode caches
/// `~/.cargo/registry` and `./target`. Given an environment with two Rust projects, if we
/// simply mounted caches for each repo in sequence, then the `~/.cargo/registry` mount would
/// point to the scoped cache directory for an arbitrary repo.
///
/// Adding or removing repos from the
/// environment would therefore change the cache location and make prior data inaccessible.
/// Mounting all modes from each repo in an additional global scope means that the final cache
/// location for `~/.cargo/registry` is that globally-scoped location, which is independent of
/// the specific repos in the environment.
///
/// In the example above, the final cache structure would look something like:
/// - `~/.cargo/registry` => `/cache/shared/$HOME/.cargo/registry`
/// - `/workspace/repo-a/target` => `/cache/<repo-a-key>/target`
/// - `/workspace/repo-b/target` => `/cache/<repo-b-key>/target`
///
/// The global cwd cannot rediscover project-specific targets outside the checkout. Only earlier
/// configurations of the same repository can prove a child's destinations are already covered.
/// Roots retain ownership of shared workspace targets instead of letting member crates replace them.
#[tracing::instrument(skip_all, fields(tags.cloud_agent = true, additional_global_modes = tracing::field::Empty, resolved_modes = tracing::field::Empty, pruned_configurations = tracing::field::Empty))]
fn construct_plan(
    cache_root: PathBuf,
    mut detections: Vec<DetectedCacheModes>,
    additional_global_modes: Vec<String>,
) -> Result<Option<CacheSetupPlan>, CacheSetupError> {
    tracing::Span::current().record(
        "additional_global_modes",
        additional_global_modes.iter().join(", "),
    );
    detections.sort_by(|left, right| left.order.cmp(&right.order));
    for detection in &mut detections {
        detection.modes = canonical_modes(std::mem::take(&mut detection.modes));
        tracing::info!(modes = ?detection.modes, repo_key = %detection.order.repo_key, "Adding detected cache modes");
    }
    let mut global_modes = BTreeSet::new();
    for detection in &detections {
        global_modes.extend(detection.modes.iter().cloned());
    }
    global_modes.extend(additional_global_modes);
    if global_modes.is_empty() {
        return Ok(None);
    }

    // This is a quirk to accommodate the global cache scope described above. `spacectl` uses the
    // current working directory to resolve relative cache paths like `./target`. In the global
    // scope, we only care about the non-relative cache paths. To satisfy `spacectl`, we use a
    // throwaway temporary directory for setting up the global cache scope. This creates useless
    // mounts like `/tmp/abc123/target` => `/cache/shared/target`, but there's no harm in that.
    let scratch = create_retained_scratch_directory(
        detections
            .iter()
            .map(|detection| detection.source.cwd.as_path()),
    )?;
    let mut claimed_paths = BTreeSet::new();
    let mut pruned_configurations = 0u64;
    let mut configurations = Vec::new();
    for detection in detections {
        let is_root = detection.order.normalized_relative_path.is_none();
        let mounts_unclaimed_path = match detection.repository_mount_paths {
            None => true,
            Some(paths) => {
                let mut unclaimed = false;
                for path in paths {
                    unclaimed |= claimed_paths.insert((detection.order.repo_key.clone(), path));
                }
                unclaimed
            }
        };
        if !is_root && !mounts_unclaimed_path {
            pruned_configurations += 1;
            continue;
        }
        configurations.push(CacheConfiguration {
            scope: CacheScope::Repository {
                name: detection.source.name,
                key: detection.order.repo_key,
            },
            cwd: detection.source.cwd,
            relative_cache_dir: detection.relative_cache_dir,
            modes: detection.modes,
        });
    }
    tracing::Span::current().record("pruned_configurations", pruned_configurations);
    tracing::Span::current().record("resolved_modes", global_modes.iter().join(", "));
    configurations.push(CacheConfiguration {
        scope: CacheScope::Global,
        cwd: scratch,
        relative_cache_dir: PathBuf::from("shared"),
        modes: global_modes.into_iter().collect(),
    });
    CacheSetupPlan::try_new(cache_root, configurations)
        .map(Some)
        .map_err(|_| CacheSetupError::PlanInvariantFailed)
}

/// Create a temporary scratch directory for setting up the global cache scope.
fn create_retained_scratch_directory<'a>(
    repository_paths: impl Iterator<Item = &'a Path>,
) -> Result<PathBuf, CacheSetupError> {
    let repository_paths = repository_paths.collect::<Vec<_>>();
    let mut builder = tempfile::Builder::new();
    builder.prefix("warp-spacectl-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    let directory = builder
        .tempdir()
        .map_err(|_| CacheSetupError::RootCreationFailed)?;
    if repository_paths
        .iter()
        .any(|repository| directory.path().starts_with(repository))
    {
        return Err(CacheSetupError::RootCreationFailed);
    }
    Ok(directory.keep())
}

fn failed_invocation(
    scope: CacheScope,
    modes: Vec<String>,
    relative_cache_dir: PathBuf,
    error: CacheSetupError,
    duration: Duration,
) -> CachePreparationReport {
    CachePreparationReport {
        scope,
        modes,
        relative_cache_dir,
        response: None,
        error: Some(error),
        duration,
        mode_stats: BTreeMap::new(),
    }
}

fn canonical_modes(modes: Vec<String>) -> Vec<String> {
    modes
        .into_iter()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn aggregate_mode_stats(
    selected_modes: &[String],
    response: &MountResponse,
) -> BTreeMap<String, ModeCacheStats> {
    let mut stats = selected_modes
        .iter()
        .cloned()
        .map(|mode| (mode, ModeCacheStats::default()))
        .collect::<BTreeMap<_, _>>();
    for mount in &response.output.mounts {
        let entry = stats.entry(mount.mode.clone()).or_default();
        if mount.cache_hit {
            entry.cache_hits += 1;
        } else {
            entry.cache_misses += 1;
        }
    }
    stats
}

fn is_valid_env_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

#[cfg(test)]
#[path = "lib_tests.rs"]
mod tests;
