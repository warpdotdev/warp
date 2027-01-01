use std::collections::{HashMap, HashSet};
use std::fmt;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ai::index::full_source_code_embedding::manager::{
    CodebaseIndexManager, CodebaseIndexManagerEvent,
};
use chrono::Utc;
use cloud_object_models::{AmbientAgentEnvironment, CodeForge, SourceRepo};
use futures::channel::oneshot;
use futures::future::{Either, join_all, select};
use instant::Instant;
use repo_metadata::repositories::{DetectedRepositories, RepoDetectionSource};
use secret_redaction::redact_secrets;
use warp_cli::agent::{
    RepositoryForge, RepositoryHeadRef, RepositoryIdentity, RepositoryPreparationOverride,
};
use warp_completer::completer::CommandExitStatus;
use warp_core::command::ExitCode;
use warp_core::{safe_info, safe_warn};
use warp_terminal::model::BlockId;
use warp_terminal::shell::{ShellType, shell_escape_single_quotes};
use warpui::r#async::{FutureExt, Timer};
use warpui::{ModelContext, ModelSpawner, SingletonEntity};

#[cfg(feature = "local_fs")]
use super::cache_setup;
use super::environment_checkout_protocol::{
    CheckoutBatch, CheckoutFailureKind, CheckoutReport, CheckoutRequest,
    CloneFailureIdentityDiagnostics, ResolvedHeads, parse_resolved_head_sha,
    sanitize_git_author_name, sanitize_git_credential_username,
};
use super::environment_preparation::{PreparationPolicy, PreparationRepository};
use super::terminal::TerminalDriver;
use super::{AgentDriverError, Harness, failure_output, git_credentials};
use crate::ai::agent_sdk::environment_snapshot::{
    EnvironmentSnapshot, EnvironmentSnapshotReporter, RepositoryRevision,
};
use crate::ai::agent_sdk::setup_observability::{SetupClientEventReporter, SetupStep};
use crate::server::telemetry::secret_redaction::redact_secrets_in_string;

const CODEBASE_INDEX_SYNC_TIMEOUT: Duration = Duration::from_secs(60);
const CLONE_FAILURE_OUTPUT_TRUNCATION_MARKER: &str = "\n… clone output truncated …\n";
const CLONE_RETRY_DELAY: Duration = Duration::from_secs(3);
pub(super) const SETUP_COMMAND_OUTPUT_TRUNCATION_MARKER: &str =
    "\n… setup command output truncated …\n";
const SETUP_COMMAND_TIMEOUT: Duration = Duration::from_mins(30);
const SETUP_COMMAND_CWD_RESET_TIMEOUT: Duration = Duration::from_secs(30);
const CHECKOUT_HELPER_TIMEOUT: Duration = Duration::from_mins(30);
/// Skill sources are optional, so a run waits much less for them.
const SKILL_SOURCE_CHECKOUT_TIMEOUT: Duration = Duration::from_mins(5);

#[derive(Clone, Copy, Debug)]
pub enum SetupCommandPhase {
    Execute,
    ResetWorkingDirectory,
}

#[derive(Clone, Copy)]
pub(super) enum ShellCommandKind {
    Setup,
    Assignment,
}

impl ShellCommandKind {
    fn name(self) -> &'static str {
        match self {
            Self::Setup => "setup",
            Self::Assignment => "assignment",
        }
    }

    fn classify_error(self, error: PrepareEnvironmentError) -> PrepareEnvironmentError {
        match (self, error) {
            (Self::Assignment, PrepareEnvironmentError::SetupCommand { command, output }) => {
                PrepareEnvironmentError::AssignmentCommand { command, output }
            }
            (
                Self::Assignment,
                PrepareEnvironmentError::SetupCommandTimedOut {
                    command_index,
                    command,
                    phase,
                    timeout_seconds,
                },
            ) => PrepareEnvironmentError::AssignmentCommandTimedOut {
                command_index,
                command,
                phase,
                timeout_seconds,
            },
            (
                Self::Assignment,
                PrepareEnvironmentError::TerminalDriver {
                    source:
                        AgentDriverError::SetupCommandExitedShell {
                            mut command,
                            output,
                        },
                },
            ) => {
                redact_secrets(&mut command);
                redact_secrets_in_string(&mut command);
                let output = output
                    .map(|mut output| {
                        redact_secrets(&mut output);
                        failure_output::prepare_failure_output(
                            &output,
                            SETUP_COMMAND_OUTPUT_TRUNCATION_MARKER,
                        )
                    })
                    .filter(|output| !output.is_empty());
                PrepareEnvironmentError::AssignmentCommandExitedShell { command, output }
            }
            (_, error) => error,
        }
    }
}

pub(super) async fn run_shell_commands(
    spawner: &ModelSpawner<TerminalDriver>,
    working_dir: &Path,
    commands: Vec<String>,
    kind: ShellCommandKind,
    setup_events: &SetupClientEventReporter,
) -> Result<(), PrepareEnvironmentError> {
    if commands.is_empty() {
        return Ok(());
    }
    let step = match kind {
        ShellCommandKind::Setup => SetupStep::EnvironmentSetupCommands,
        ShellCommandKind::Assignment => SetupStep::AssignmentCommands,
    };
    setup_events
        .record_result(step, async {
            let result = async {
                let name = kind.name();
                let working_dir_string = working_dir.to_string_lossy().to_string();
                let initial_directory = await_setup_phase(
                    1,
                    &commands[0],
                    SetupCommandPhase::ResetWorkingDirectory,
                    cd_in_terminal(working_dir_string, spawner),
                    Timer::after(SETUP_COMMAND_CWD_RESET_TIMEOUT),
                )
                .await?;
                if initial_directory != 0.into() {
                    return Err(PrepareEnvironmentError::ChangeDirectory {
                        repo_name: working_dir.display().to_string(),
                    });
                }
                // Many installers recognize CI and avoid interactive prompts.
                let shell_type = active_shell_type(spawner).await;
                let set_ci = match shell_type {
                    ShellType::PowerShell => "$env:CI = 'true'",
                    ShellType::Bash | ShellType::Zsh | ShellType::Fish => "export CI=true",
                };
                execute_command(set_ci.to_string(), spawner).await?;
                for (index, command) in commands.into_iter().enumerate() {
                    let command_index = index + 1;
                    let mut command_for_error = command.clone();
                    redact_secrets_in_string(&mut command_for_error);
                    log::info!("Running {name} command #{command_index}");
                    let command_result = await_setup_phase(
                        command_index,
                        &command_for_error,
                        SetupCommandPhase::Execute,
                        execute_command(command, spawner),
                        Timer::after(SETUP_COMMAND_TIMEOUT),
                    )
                    .await?;
                    if command_result.exit_code != 0.into() {
                        let output =
                            fetch_block_output_plaintext(&command_result.block_id, spawner).await;
                        return Err(setup_command_failure(command_for_error, output));
                    }
                    let reset_result = await_setup_phase(
                        command_index,
                        &command_for_error,
                        SetupCommandPhase::ResetWorkingDirectory,
                        cd_in_terminal(working_dir.to_string_lossy().to_string(), spawner),
                        Timer::after(SETUP_COMMAND_CWD_RESET_TIMEOUT),
                    )
                    .await;
                    if matches!(
                        &reset_result,
                        Err(PrepareEnvironmentError::SetupCommandTimedOut { .. })
                    ) {
                        reset_result?;
                    } else if let Err(error) = reset_result {
                        log::warn!(
                            "Failed to reset working directory after {name} command: {error}"
                        );
                    }
                    log::info!("Successfully completed {name} command #{command_index}");
                }
                // Keep the harness out of CI mode while retaining other shell exports.
                let unset_ci = match shell_type {
                    ShellType::PowerShell => "Remove-Item Env:CI",
                    ShellType::Bash | ShellType::Zsh | ShellType::Fish => "unset CI",
                };
                execute_command(unset_ci.to_string(), spawner).await?;
                Ok(())
            }
            .await;
            result.map_err(|error| kind.classify_error(error))
        })
        .await
}

impl SetupCommandPhase {
    fn timeout(self) -> Duration {
        match self {
            Self::Execute => SETUP_COMMAND_TIMEOUT,
            Self::ResetWorkingDirectory => SETUP_COMMAND_CWD_RESET_TIMEOUT,
        }
    }
}

impl fmt::Display for SetupCommandPhase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Execute => "waiting for command to complete",
            Self::ResetWorkingDirectory => "resetting the working directory after the command",
        })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum PrepareEnvironmentError {
    #[error("Invalid runtime state - please file a bug report.")]
    InvalidRuntimeState,
    #[error(
        "Failed to clone {repo_name}{}{}{identity_diagnostics}",
        clone_failure_output_suffix(.output.as_deref()),
        missing_credentials_guidance_suffix(.output.as_deref(), .identity_diagnostics)
    )]
    CloneRepo {
        repo_name: String,
        output: Option<String>,
        identity_diagnostics: CloneFailureIdentityDiagnostics,
    },
    #[error("Failed to check out {checkout_ref} in {repo_name}{identity_diagnostics}")]
    CheckoutFailed {
        repo_name: String,
        checkout_ref: String,
        identity_diagnostics: CloneFailureIdentityDiagnostics,
    },
    #[error("Invalid repository preparation overrides: {reason}")]
    InvalidRepositoryPreparationOverrides { reason: String },
    #[error("Failed to remove origins from environment repositories")]
    RemoveRepositoryOrigins,
    #[error(
        "Failed to run setup command: {command}{}",
        setup_command_output_suffix(.output.as_deref())
    )]
    SetupCommand {
        command: String,
        output: Option<String>,
    },
    #[error(
        "Setup command #{command_index} timed out after {timeout_seconds}s while {phase}: `{command}`"
    )]
    SetupCommandTimedOut {
        command_index: usize,
        command: String,
        phase: SetupCommandPhase,
        timeout_seconds: u64,
    },
    #[error(
        "Failed to run assignment command: {command}{}",
        setup_command_output_suffix(.output.as_deref())
    )]
    AssignmentCommand {
        command: String,
        output: Option<String>,
    },
    #[error(
        "Assignment command #{command_index} timed out after {timeout_seconds}s while {phase}: `{command}`"
    )]
    AssignmentCommandTimedOut {
        command_index: usize,
        command: String,
        phase: SetupCommandPhase,
        timeout_seconds: u64,
    },
    #[error(
        "The shell exited during assignment command `{command}`, so the run could not continue. \
         Commands that run `exit` or fail under `set -e` terminate the persistent setup shell; \
         run fallible steps in a subshell or check why the command exited. Check your assignment \
         commands.{}",
        setup_command_output_suffix(.output.as_deref())
    )]
    AssignmentCommandExitedShell {
        command: String,
        output: Option<String>,
    },
    #[error("Failed to change directory into {repo_name}")]
    ChangeDirectory { repo_name: String },
    #[error(
        "Repositories {first_owner}/{repo_name} and {second_owner}/{repo_name} share a clone directory name"
    )]
    CloneDirectoryCollision {
        repo_name: String,
        first_owner: String,
        second_owner: String,
    },
    #[error(
        "Repository {repo_name} has a code forge this client build doesn't support; update Warp to a version that does"
    )]
    UnsupportedRepositoryForge { repo_name: String },
    #[error("Environment checkout helper failed: {reason}")]
    CheckoutHelper { reason: &'static str },
    #[error("Environment checkout helper timed out after {timeout_seconds}s")]
    CheckoutHelperTimedOut { timeout_seconds: u64 },
    #[error("Terminal driver error while preparing environment: {source}")]
    TerminalDriver { source: AgentDriverError },
}

pub(super) fn setup_command_output_suffix(output: Option<&str>) -> String {
    output
        .filter(|output| !output.is_empty())
        .map(|output| format!("\nCommand output:\n{output}"))
        .unwrap_or_default()
}

fn setup_command_failure(mut command: String, output: Option<String>) -> PrepareEnvironmentError {
    redact_secrets_in_string(&mut command);
    let output = output
        .map(|output| {
            failure_output::prepare_failure_output(&output, SETUP_COMMAND_OUTPUT_TRUNCATION_MARKER)
        })
        .filter(|output| !output.is_empty());
    PrepareEnvironmentError::SetupCommand { command, output }
}

async fn await_setup_phase<T>(
    command_index: usize,
    command: &str,
    phase: SetupCommandPhase,
    operation: impl Future<Output = Result<T, PrepareEnvironmentError>>,
    deadline: impl Future,
) -> Result<T, PrepareEnvironmentError> {
    let started_at = Instant::now();
    log::info!(
        "Environment setup lifecycle: event=phase_started command_index={command_index} phase={phase:?} timeout_seconds={}",
        phase.timeout().as_secs()
    );
    match select(Box::pin(operation), Box::pin(deadline)).await {
        Either::Left((result, _)) => {
            log::info!(
                "Environment setup lifecycle: event=phase_finished command_index={command_index} phase={phase:?} elapsed_ms={} result_ok={}",
                started_at.elapsed().as_millis(),
                result.is_ok()
            );
            result
        }
        Either::Right((_, _)) => {
            log::warn!(
                "Environment setup lifecycle: event=phase_timed_out command_index={command_index} phase={phase:?} elapsed_ms={}",
                started_at.elapsed().as_millis()
            );
            let mut command = command.to_owned();
            redact_secrets_in_string(&mut command);
            Err(PrepareEnvironmentError::SetupCommandTimedOut {
                command_index,
                command,
                phase,
                timeout_seconds: phase.timeout().as_secs(),
            })
        }
    }
}

fn clone_failure_output_suffix(output: Option<&str>) -> String {
    output
        .filter(|output| !output.is_empty())
        .map(|output| format!(": {output}"))
        .unwrap_or_default()
}

fn missing_credentials_guidance_suffix(
    output: Option<&str>,
    identity_diagnostics: &CloneFailureIdentityDiagnostics,
) -> String {
    if !output.is_some_and(is_clone_auth_or_not_found_error) {
        return String::new();
    }
    let mut missing_hosts = Vec::new();
    for credential in &identity_diagnostics.credentials {
        if credential.username.is_some() {
            continue;
        }
        let host = credential.host.trim();
        if !host.is_empty()
            && !missing_hosts
                .iter()
                .any(|&existing| host.eq_ignore_ascii_case(existing))
        {
            missing_hosts.push(host);
        }
    }
    match missing_hosts.as_slice() {
        [] => String::new(),
        [host] => match forge_integration_label(host) {
            Some(forge) => format!(
                "\nNo Git credentials are configured for {host} on this environment or run. Connect your {forge} integration and grant repository access, or verify the repository URL."
            ),
            None => format!(
                "\nNo Git credentials are configured for {host} on this environment or run. Connect the {host} integration and grant repository access, or verify the repository URL."
            ),
        },
        hosts => {
            let host_list = hosts.join(", ");
            let integrations = hosts
                .iter()
                .map(|host| forge_integration_label(host).unwrap_or(host))
                .collect::<Vec<_>>()
                .join(", ");
            format!(
                "\nNo Git credentials are configured for {host_list} on this environment or run. Connect the corresponding Git integrations ({integrations}) and grant repository access, or verify the repository URLs."
            )
        }
    }
}

fn is_clone_auth_or_not_found_error(output: &str) -> bool {
    let lower = output.to_ascii_lowercase();
    const PATTERNS: &[&str] = &[
        "repository not found",
        "could not read username",
        "terminal prompts disabled",
        "authentication failed",
        "http basic: access denied",
        "returned error: 401",
        "returned error: 403",
        "could not be found or you don't have permission",
        "401 unauthorized",
        "403 forbidden",
    ];
    PATTERNS.iter().any(|pattern| lower.contains(pattern))
        || (lower.contains("fatal: repository ") && lower.contains(" not found"))
}

fn forge_integration_label(host: &str) -> Option<&'static str> {
    if host.eq_ignore_ascii_case("github.com") {
        Some("GitHub")
    } else if host.eq_ignore_ascii_case("gitlab.com") {
        Some("GitLab")
    } else if host.eq_ignore_ascii_case("dev.azure.com") {
        Some("Azure DevOps")
    } else {
        None
    }
}

fn checkout_path(working_dir: &Path, repo_name: &str) -> String {
    working_dir
        .join(repo_name)
        .strip_prefix(working_dir)
        .unwrap_or_else(|_| Path::new(repo_name))
        .to_string_lossy()
        .into_owned()
}

fn environment_snapshot(
    repos: &[RepositoryCloneRequest],
    working_dir: &Path,
    resolved_heads: &ResolvedHeads,
) -> EnvironmentSnapshot {
    let repositories = repos
        .iter()
        .filter_map(|request| {
            Some(RepositoryRevision {
                code_forge: request.remote.code_forge?,
                git_host: request.remote.git_host.clone(),
                code_forge_instance_uid: request.remote.code_forge_instance_uid.clone(),
                repo_owner: request.remote.owner.clone(),
                repo_name: request.remote.repo.clone(),
                checkout_path: checkout_path(working_dir, &request.checkout_name),
                requested_checkout_ref: request
                    .checkout
                    .as_ref()
                    .map(RepositoryHeadRef::value)
                    .map(str::to_string),
                resolved_head_sha: resolved_heads.get(&request.checkout_name)?.clone(),
            })
        })
        .collect::<Vec<_>>();
    if repositories.len() < repos.len() {
        log::warn!(
            "Could not capture resolved HEAD for {}/{} structured repositories",
            repos.len() - repositories.len(),
            repos.len()
        );
    }
    EnvironmentSnapshot {
        captured_at: Utc::now(),
        repositories,
    }
}

/// Holds shared workspace inputs for normal run setup and standby preparation.
#[derive(Clone, Default)]
pub(crate) struct WorkspaceConfiguration {
    pub source_repos: Vec<SourceRepo>,
    pub deferred_repos: Vec<ResolvedRepository>,
    pub setup_commands: Vec<String>,
    pub assignment_commands: Vec<String>,
    /// Overrides `WARP_SKILL_DIRS` when present, including an empty list.
    pub factory_skill_dirs: Option<Vec<PathBuf>>,
    /// The server-provided Factory definition folders within `factory_skill_dirs`, before
    /// configured-skill folders are merged in. Only these are scanned for skill reference files.
    pub definition_skill_dirs: Option<Vec<PathBuf>>,
    /// The commit a Factory branch run checks its run-scoped definition clone out at. `None` keeps
    /// the clone on the definition repository's default branch.
    pub factory_definition_sha: Option<String>,
    pub imported_skill_references: Vec<super::ImportedSkillReference>,
    /// Retains an explicitly selected environment even when it has no repositories or commands.
    pub has_environment: bool,
    pub(super) preparation_policy: Option<PreparationPolicy>,
    resolved_repos: Vec<ResolvedRepository>,
    clone_requests: Vec<RepositoryCloneRequest>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ResolvedRepository {
    pub source: SourceRepo,
    pub checkout: Option<RepositoryHeadRef>,
    pub clone_from: Option<SourceRepo>,
    pub preserve_origin: bool,
    pub expected_sha: Option<String>,
}

impl WorkspaceConfiguration {
    pub(super) fn checkout_repositories(&self) -> impl Iterator<Item = &SourceRepo> {
        self.source_repos
            .iter()
            .chain(self.clone_requests.iter().map(|request| &request.remote))
    }

    pub(crate) fn bind_execution(
        &mut self,
        task_id: String,
        execution_id: String,
        working_dir: PathBuf,
        supports_deferred_repositories: bool,
        hooks: &[super::hooks::ConfiguredHookSource],
    ) -> anyhow::Result<()> {
        let records = |repos: &[ResolvedRepository]| -> anyhow::Result<Vec<PreparationRepository>> {
            repos
                .iter()
                .map(|repo| {
                    let clones = resolved_repository_clone_requests(std::slice::from_ref(repo))?;
                    let batch = checkout_requests_batch(&clones, &working_dir)?;
                    let mut request = batch
                        .repositories
                        .into_iter()
                        .next()
                        .ok_or(PrepareEnvironmentError::InvalidRuntimeState)?;
                    request.remove_origin = clones[0].remove_origin;
                    Ok(PreparationRepository {
                        source: RepositoryIdentity {
                            git_host: repo.source.git_host.clone(),
                            code_forge_instance_uid: repo.source.code_forge_instance_uid.clone(),
                            code_forge: repository_forge_for_repo(&repo.source)
                                .ok_or(PrepareEnvironmentError::InvalidRuntimeState)?,
                            repo_owner: repo.source.owner.clone(),
                            repo_name: repo.source.repo.clone(),
                        },
                        request,
                    })
                })
                .collect()
        };
        let eager = records(&self.resolved_repos)?;
        let deferred = records(&self.deferred_repos)?;
        let eager_identities = eager
            .iter()
            .map(|record| record.source.identity())
            .collect::<HashSet<_>>();
        let deferred_identities = deferred
            .iter()
            .map(|record| record.source.identity())
            .collect::<HashSet<_>>();
        let mut deferred_hooks = Vec::new();
        for source in hooks {
            if !source.allow_deferred {
                continue;
            }
            if let super::hooks::ConfiguredHookLocation::Repository { repo, path } =
                &source.location
            {
                let Some(code_forge) = repository_forge_for_repo(repo) else {
                    continue;
                };
                let identity = RepositoryIdentity {
                    code_forge,
                    git_host: repo.git_host.clone(),
                    code_forge_instance_uid: repo.code_forge_instance_uid.clone(),
                    repo_owner: repo.owner.clone(),
                    repo_name: repo.repo.clone(),
                };
                if !eager_identities.contains(&identity.identity())
                    && deferred_identities.contains(&identity.identity())
                {
                    deferred_hooks.push(super::environment_preparation::DeferredHookSpec {
                        repo: identity,
                        path: path.clone(),
                        format: source.format,
                        strict: source.policy.strict,
                    });
                }
            }
        }
        let policy = PreparationPolicy {
            task_id,
            execution_id,
            working_dir: working_dir.clone(),
            supports_deferred_repositories,
            eager,
            deferred,
            deferred_git_identities: None,
            deferred_hooks,
        };
        policy.validate()?;
        self.preparation_policy = Some(policy);
        Ok(())
    }

    /// Compares only the checkouts and commands that standby preparation runs, because a run checks
    /// out its deferred repositories itself.
    pub(super) fn same_preparation(&self, other: &Self) -> bool {
        self.source_repos == other.source_repos
            && self.setup_commands == other.setup_commands
            && self.clone_requests == other.clone_requests
            && self.factory_definition_sha == other.factory_definition_sha
    }

    /// Reports whether the workspace requires setup before harness startup.
    pub fn needs_preparation(&self) -> bool {
        self.has_environment || !self.source_repos.is_empty() || !self.setup_commands.is_empty()
    }
    /// Builds a workspace from a locally resolved environment and CLI repository overrides.
    pub fn from_legacy(
        environment: Option<&AmbientAgentEnvironment>,
        additional_source_repos: Vec<SourceRepo>,
        preparation_overrides: Vec<RepositoryPreparationOverride>,
        remove_origins: bool,
    ) -> Result<Self, PrepareEnvironmentError> {
        let setup_commands = environment
            .map(|environment| environment.setup_commands.clone())
            .unwrap_or_default();
        let source_repos = merge_repos_deduped(
            environment
                .map(AmbientAgentEnvironment::effective_repos)
                .unwrap_or_default(),
            additional_source_repos,
        )?;
        let clone_requests =
            repository_clone_requests(&source_repos, &preparation_overrides, remove_origins)?;
        Ok(Self {
            source_repos,
            deferred_repos: Vec::new(),
            setup_commands,
            assignment_commands: Vec::new(),
            factory_skill_dirs: None,
            definition_skill_dirs: None,
            factory_definition_sha: None,
            imported_skill_references: Vec::new(),
            has_environment: environment.is_some(),
            clone_requests,
            preparation_policy: None,
            resolved_repos: Vec::new(),
        })
    }

    /// Builds a workspace from server-selected checkouts without resolving an environment locally.
    pub fn from_resolved(
        repositories: Vec<ResolvedRepository>,
        deferred_repos: Vec<ResolvedRepository>,
        setup_commands: Vec<String>,
    ) -> Result<Self, PrepareEnvironmentError> {
        let clone_requests = resolved_repository_clone_requests(&repositories)?;
        Ok(Self {
            source_repos: repositories
                .iter()
                .map(|repo| repo.source.clone())
                .collect(),
            deferred_repos,
            setup_commands,
            assignment_commands: Vec::new(),
            factory_skill_dirs: None,
            definition_skill_dirs: None,
            factory_definition_sha: None,
            imported_skill_references: Vec::new(),
            has_environment: false,
            clone_requests,
            preparation_policy: None,
            resolved_repos: repositories,
        })
    }
}

pub(crate) fn validate_repository_preparation_overrides(
    source_repos: &[SourceRepo],
    overrides: &[RepositoryPreparationOverride],
) -> Result<(), PrepareEnvironmentError> {
    if source_repos.is_empty() && !overrides.is_empty() {
        return Err(
            PrepareEnvironmentError::InvalidRepositoryPreparationOverrides {
                reason: "repository preparation overrides require at least one repository"
                    .to_string(),
            },
        );
    }

    let mut source_identities = HashSet::new();
    for repo in source_repos {
        source_identities.insert(source_repo_identity(repo)?);
    }

    let mut override_identities = HashSet::new();
    for preparation_override in overrides {
        let identity = preparation_override.identity();
        if !override_identities.insert(identity.clone()) {
            return Err(
                PrepareEnvironmentError::InvalidRepositoryPreparationOverrides {
                    reason: format!(
                        "duplicate repository identity {:?}/{}/{}",
                        preparation_override.code_forge,
                        preparation_override.repo_owner,
                        preparation_override.repo_name
                    ),
                },
            );
        }
        if !source_identities.contains(&identity) {
            return Err(
                PrepareEnvironmentError::InvalidRepositoryPreparationOverrides {
                    reason: format!(
                        "repository {:?}/{}/{} is not declared by the environment",
                        preparation_override.code_forge,
                        preparation_override.repo_owner,
                        preparation_override.repo_name
                    ),
                },
            );
        }
    }

    Ok(())
}

/// Prepare a cloud agent environment within a terminal session. This will:
/// 1. Materialize all repositories, enforcing server-provided HEAD overrides.
/// 2. Begin codebase indexing for all repositories (Oz harness only).
/// 3. Run any setup commands.
/// 4. If there is only one repository, navigate into it.
///
/// Returns the directory where the harness will run.
///
/// `is_sandbox` tells the preparer that `working_dir` only exists inside a
/// Docker sandbox container and therefore the host filesystem can't be used
/// for repo detection or indexing. This is an explicit signal from the
/// caller rather than a path-prefix inference, so non-sandbox callers that
/// happen to pass a path like `/home/agent/...` don't silently flip into
/// sandbox-only mode.
pub(crate) fn prepare_environment(
    working_dir: PathBuf,
    is_sandbox: bool,
    harness: Harness,
    workspace: WorkspaceConfiguration,
    setup_events: SetupClientEventReporter,
    environment_snapshot_reporter: EnvironmentSnapshotReporter,
    ctx: &mut ModelContext<TerminalDriver>,
) -> impl Future<Output = Result<PathBuf, PrepareEnvironmentError>> + use<> {
    let spawner = ctx.spawner();
    async move {
        let WorkspaceConfiguration {
            source_repos,
            setup_commands,
            assignment_commands: _,
            factory_skill_dirs: _,
            definition_skill_dirs: _,
            factory_definition_sha: _,
            imported_skill_references: _,
            clone_requests,
            has_environment: _,
            deferred_repos: _,
            preparation_policy: _,
            resolved_repos: _,
        } = workspace;
        // Only index the codebase for the Oz harness; third-party harnesses (e.g. Claude)
        // have their own methods for navigating a codebase.
        let should_index_codebase = harness == Harness::Oz;
        let should_subscribe_to_index_updates = should_index_codebase && !source_repos.is_empty();
        let repo_channels = Arc::new(Mutex::new(HashMap::<PathBuf, oneshot::Sender<()>>::new()));

        if should_subscribe_to_index_updates {
            subscribe_to_codebase_index_events(&spawner, Arc::clone(&repo_channels)).await?;
        }

        let result = prepare_environment_impl(
            &spawner,
            working_dir.as_path(),
            is_sandbox,
            &source_repos,
            clone_requests,
            setup_commands,
            should_index_codebase,
            Arc::clone(&repo_channels),
            setup_events,
            environment_snapshot_reporter,
        )
        .await;

        if should_subscribe_to_index_updates && result.is_err() {
            let _ = spawner
                .spawn(|_, ctx| {
                    ctx.unsubscribe_from_model(&CodebaseIndexManager::handle(ctx));
                })
                .await;
        }

        result
    }
}

/// Merge environment repositories with task-level repositories, preserving
/// environment order and de-duplicating by forge plus case-insensitive owner
/// and repository names.
pub(crate) fn merge_repos_deduped(
    environment_repos: Vec<SourceRepo>,
    additional_repos: Vec<SourceRepo>,
) -> Result<Vec<SourceRepo>, PrepareEnvironmentError> {
    let mut seen = HashSet::new();
    let mut names = HashMap::new();
    let mut merged = Vec::with_capacity(environment_repos.len() + additional_repos.len());

    for repo in environment_repos.into_iter().chain(additional_repos) {
        let key = source_repo_identity(&repo)?;
        if !seen.insert(key.clone()) {
            continue;
        }

        if let Some((identity, owner)) = names.insert(
            repo.repo.to_lowercase(),
            (key.clone(), format!("{}/{}", repo.host(), repo.owner)),
        ) && identity != key
        {
            return Err(PrepareEnvironmentError::CloneDirectoryCollision {
                repo_name: repo.repo.clone(),
                first_owner: owner,
                second_owner: format!("{}/{}", repo.host(), repo.owner),
            });
        }

        merged.push(repo);
    }

    Ok(merged)
}

/// Environment variable carrying the authenticated remote URL of a Factory's
/// definition repository. Dispatch attaches it only to runs that execute as a
/// Factory agent whose Factory definition lives in a Warp-managed repository.
pub(crate) const FACTORY_REPO_CLONE_URL_ENV_VAR: &str = "WARP_FACTORY_REPO_CLONE_URL";

/// Environment variable carrying the directory, relative to the working
/// directory, that the Factory definition repository is cloned into.
pub(crate) const FACTORY_REPO_DIR_ENV_VAR: &str = "WARP_FACTORY_REPO_DIR";

/// Prepends the setup command that clones a Factory's definition repository
/// when the dispatch attached the clone variables to this run, so the checkout
/// exists before user-declared setup commands run. `checkout_sha` additionally
/// moves the clone to that commit.
pub(super) fn prepend_factory_definition_clone(
    setup_commands: &mut Vec<String>,
    checkout_sha: Option<&str>,
    shell_type: Option<ShellType>,
) {
    let clone_url = std::env::var(FACTORY_REPO_CLONE_URL_ENV_VAR).unwrap_or_default();
    let clone_dir = std::env::var(FACTORY_REPO_DIR_ENV_VAR).unwrap_or_default();
    prepend_factory_definition_clone_for_values(
        &clone_url,
        &clone_dir,
        checkout_sha,
        shell_type.unwrap_or(ShellType::Bash),
        setup_commands,
    );
}

/// Adds the Factory clone command, and a checkout of `checkout_sha` directly after it, from
/// supplied variables without reading process state.
pub(crate) fn prepend_factory_definition_clone_for_values(
    clone_url: &str,
    clone_dir: &str,
    checkout_sha: Option<&str>,
    shell_type: ShellType,
    setup_commands: &mut Vec<String>,
) {
    if clone_url.trim().is_empty() || clone_dir.trim().is_empty() {
        return;
    }
    // Environments provisioned before run-scoped cloning still persist their
    // own copy of the clone command; leave that copy in charge rather than
    // cloning twice.
    let checkout_position = match setup_commands
        .iter()
        .position(|command| command.contains(FACTORY_REPO_CLONE_URL_ENV_VAR))
    {
        Some(persisted_clone) => persisted_clone + 1,
        None => {
            // The command expands the variables in the session shell instead of
            // inlining their values so the credential-bearing URL never appears in
            // command text. There is deliberately no existence guard: a bare clone
            // into an already-present target directory fails, which is treated as a
            // fatal setup-command error upstream.
            setup_commands.insert(0, factory_definition_clone_command(shell_type));
            1
        }
    };
    if let Some(sha) = checkout_sha {
        setup_commands.insert(
            checkout_position,
            factory_definition_checkout_command(shell_type, sha),
        );
    }
}

fn shell_env_var_reference(shell_type: ShellType, name: &str) -> String {
    // PowerShell reads environment variables through the `env:` drive; a bare `$NAME` there is
    // an unset PowerShell variable that expands to an empty string.
    match shell_type {
        ShellType::PowerShell => format!("$env:{name}"),
        ShellType::Zsh | ShellType::Bash | ShellType::Fish => format!("${name}"),
    }
}

fn factory_definition_clone_command(shell_type: ShellType) -> String {
    format!(
        "git clone \"{}\" \"{}\"",
        shell_env_var_reference(shell_type, FACTORY_REPO_CLONE_URL_ENV_VAR),
        shell_env_var_reference(shell_type, FACTORY_REPO_DIR_ENV_VAR)
    )
}

/// A missing commit fails setup rather than leaving the run on the default branch's definition.
fn factory_definition_checkout_command(shell_type: ShellType, sha: &str) -> String {
    format!(
        "git -C \"{}\" -c advice.detachedHead=false checkout --quiet --detach {sha}",
        shell_env_var_reference(shell_type, FACTORY_REPO_DIR_ENV_VAR)
    )
}

#[allow(clippy::too_many_arguments)]
async fn prepare_environment_impl(
    spawner: &ModelSpawner<TerminalDriver>,
    working_dir: &Path,
    is_sandbox: bool,
    source_repos: &[SourceRepo],
    repository_clone_requests: Vec<RepositoryCloneRequest>,
    setup_commands: Vec<String>,
    should_index_codebase: bool,
    repo_channels: Arc<Mutex<HashMap<PathBuf, oneshot::Sender<()>>>>,
    setup_events: SetupClientEventReporter,
    environment_snapshot_reporter: EnvironmentSnapshotReporter,
) -> Result<PathBuf, PrepareEnvironmentError> {
    let working_dir_string = working_dir.to_string_lossy().to_string();

    // Position the session in `working_dir` before running any probes / clones.
    // Routed through the silent executor so we don't add a user-visible `cd`
    // block to the blocklist — in the common case (cloud agents) the session
    // is already cd'd here by its startup dir, so this is a no-op re-cd and
    // shouldn't appear in the user's terminal history.
    if !cd_in_terminal_silent(working_dir_string.clone(), spawner).await? {
        return Err(PrepareEnvironmentError::ChangeDirectory {
            repo_name: working_dir_string,
        });
    }
    let mut codebase_context_receivers = Vec::new();

    // Snapshot the process-wide identity bootstrap set, before anything below
    // (cloning, setup commands) has a chance to change it for a given repo.
    // The post-setup-commands fallback below compares each repo's effective
    // identity against this baseline to tell whether the customer already
    // claimed that repo's identity, rather than assuming so from forge count.
    let git_identity_baseline = git_credentials::global_git_identity();

    let environment_snapshot = if repository_clone_requests.is_empty() {
        EnvironmentSnapshot::empty()
    } else {
        setup_events
            .record_result(SetupStep::EnvironmentRepoClone, async {
                clone_checkout_requests(&repository_clone_requests, working_dir, spawner, true)
                    .await
            })
            .await?
    };
    environment_snapshot_reporter.report(environment_snapshot);
    if !repository_clone_requests.is_empty() {
        for request in &repository_clone_requests {
            register_cloned_repo(&request.checkout_name, working_dir, is_sandbox, spawner).await?;
            if !is_sandbox && should_index_codebase {
                let receiver = index_repo_codebase(
                    &request.checkout_name,
                    working_dir,
                    Arc::clone(&repo_channels),
                    spawner,
                )
                .await?;
                if let Some(receiver) = receiver {
                    codebase_context_receivers.push(receiver);
                }
            }
        }

        if should_index_codebase {
            record_codebase_indexing(
                setup_events.clone(),
                spawner.clone(),
                codebase_context_receivers,
            );
        }
    }

    #[cfg(feature = "local_fs")]
    if let Some(cache_root) = cache_setup::enabled_cache_root() {
        log::info!("Configuring build cache");
        let result = setup_events
            .record_result(
                SetupStep::CacheSetup,
                cache_setup::setup_caches(
                    cache_root.clone(),
                    &repository_clone_requests,
                    super::environment_checkout::mirror_cache_usage(&cache_root),
                    working_dir,
                    spawner,
                ),
            )
            .await;
        if let Err(error) = result {
            log::warn!("Build cache setup degraded; continuing environment preparation: {error}");
        }
    } else {
        log::info!("Build cache not available");
    }

    let has_setup_commands = !setup_commands.is_empty();
    let setup_result = if has_setup_commands {
        run_shell_commands(
            spawner,
            working_dir,
            setup_commands,
            ShellCommandKind::Setup,
            &setup_events,
        )
        .await
    } else if should_index_codebase && source_repos.is_empty() {
        let _ = spawner
            .spawn(|_, ctx| {
                ctx.unsubscribe_from_model(&CodebaseIndexManager::handle(ctx));
            })
            .await;
        Ok(())
    } else {
        Ok(())
    };

    // A timed-out command may still own the terminal; issuing cleanup commands can hang again.
    let setup_result = match setup_result {
        Err(error @ PrepareEnvironmentError::SetupCommandTimedOut { .. }) => return Err(error),
        result => result,
    };

    // Fill in a forge-appropriate identity for any repo whose effective
    // identity is still exactly what bootstrap set — i.e. nothing (a setup
    // command, or anything else run above) has claimed it yet. This runs
    // after setup commands specifically so a customer's own git identity
    // config always wins: repo-local config always beats `--global` config
    // regardless of write order, so applying Warp's own fallback any earlier
    // would permanently shadow a later customer override. Runs even if a
    // setup command failed, so whatever happens next (e.g. a failure-linger
    // session) still has a usable identity for every repo.
    for request in &repository_clone_requests {
        git_credentials::configure_repository_git_identity_if_unset(
            &working_dir.join(&request.checkout_name),
            request.remote.host(),
            git_identity_baseline.clone(),
        );
    }
    let remove_origins_result =
        remove_repository_origins_from_repos(&repository_clone_requests, working_dir, spawner)
            .await;
    setup_result?;
    remove_origins_result?;

    if should_index_codebase && source_repos.is_empty() {
        log::info!("No repositories to index for codebase context");
    }

    // If there's only one repo in the environment, start the agent in that repo.
    // This way, it doesn't have to locate the correct repo to work on.
    let harness_working_dir = if let Some(repo_name) = single_repo_name(source_repos) {
        safe_info!(
            safe: ("Changing directory into single repository"),
            full: ("Changing directory into single repository: {repo_name}")
        );
        let exit_code = cd_in_terminal(repo_name.clone(), spawner).await?;
        if exit_code != 0.into() {
            return Err(PrepareEnvironmentError::ChangeDirectory { repo_name });
        }
        working_dir.join(repo_name)
    } else {
        working_dir.to_path_buf()
    };
    Ok(harness_working_dir)
}

fn record_codebase_indexing(
    setup_events: SetupClientEventReporter,
    spawner: ModelSpawner<TerminalDriver>,
    codebase_context_receivers: Vec<oneshot::Receiver<()>>,
) {
    if codebase_context_receivers.is_empty() {
        setup_events.record_value_detached(SetupStep::EnvironmentCodebaseIndexing, async move {
            let _ = spawner
                .spawn(|_, ctx| {
                    ctx.unsubscribe_from_model(&CodebaseIndexManager::handle(ctx));
                })
                .await;
        });
        return;
    }

    setup_events.record_value_detached(SetupStep::EnvironmentCodebaseIndexing, async move {
        let repos_indexed = join_all(codebase_context_receivers);
        if repos_indexed
            .with_timeout(CODEBASE_INDEX_SYNC_TIMEOUT)
            .await
            .is_err()
        {
            log::warn!(
                "Timed out waiting for codebase index sync; continuing without guaranteed codebase context",
            );
            tracing::warn!(
                "Timed out waiting for codebase index sync; continuing without guaranteed codebase context",
            );
        }
        let _ = spawner
            .spawn(|_, ctx| {
                ctx.unsubscribe_from_model(&CodebaseIndexManager::handle(ctx));
            })
            .await;
    });
}

// `None` covers both a repo-less container forge and one this client build
// doesn't recognize. Unlike `None`, a future server can assign the latter to
// a real repository before this client updates, so callers must treat it as
// an ordinary "can't clone this" outcome rather than an invariant violation.
pub(super) fn repository_forge_for_repo(repo: &SourceRepo) -> Option<RepositoryForge> {
    match repo.code_forge {
        Some(CodeForge::GitHub) => Some(RepositoryForge::GitHub),
        Some(CodeForge::GitLab) => Some(RepositoryForge::GitLab),
        Some(CodeForge::AzureDevOps) => Some(RepositoryForge::AzureDevOps),
        Some(CodeForge::None | CodeForge::Unknown) | None => None,
    }
}

fn code_forge_for_repository_forge(forge: RepositoryForge) -> CodeForge {
    match forge {
        RepositoryForge::GitHub => CodeForge::GitHub,
        RepositoryForge::GitLab => CodeForge::GitLab,
        RepositoryForge::AzureDevOps => CodeForge::AzureDevOps,
    }
}

fn source_repo_identity(
    repo: &SourceRepo,
) -> Result<(RepositoryForge, String, Option<String>, String, String), PrepareEnvironmentError> {
    let Some(forge) = repository_forge_for_repo(repo) else {
        return Err(PrepareEnvironmentError::UnsupportedRepositoryForge {
            repo_name: format!("{}/{}", repo.owner, repo.repo),
        });
    };
    if repo.owner.is_empty()
        || repo.owner.trim() != repo.owner
        || repo.repo.is_empty()
        || repo.repo.trim() != repo.repo
    {
        return Err(
            PrepareEnvironmentError::InvalidRepositoryPreparationOverrides {
                reason: format!(
                    "repository identity {:?}/{}/{} must be non-empty without surrounding whitespace",
                    forge, repo.owner, repo.repo
                ),
            },
        );
    }
    repo.validate_host().map_err(|reason| {
        PrepareEnvironmentError::InvalidRepositoryPreparationOverrides {
            reason: reason.to_owned(),
        }
    })?;
    Ok((
        forge,
        repo.host().to_owned(),
        repo.code_forge_instance_uid.clone(),
        repo.owner.to_lowercase(),
        repo.repo.to_lowercase(),
    ))
}

fn preparation_override_matches_repo(
    preparation_override: &RepositoryPreparationOverride,
    repo: &SourceRepo,
) -> bool {
    source_repo_identity(repo).is_ok_and(|identity| identity == preparation_override.identity())
}

fn preparation_override_for_repo<'a>(
    overrides: &'a [RepositoryPreparationOverride],
    repo: &SourceRepo,
) -> Option<&'a RepositoryPreparationOverride> {
    overrides
        .iter()
        .find(|preparation_override| preparation_override_matches_repo(preparation_override, repo))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RepositoryCloneRequest {
    pub(super) remote: SourceRepo,
    pub(super) checkout_name: String,
    pub(super) checkout: Option<RepositoryHeadRef>,
    pub(super) remove_origin: bool,
    pub(super) fetch_branch_only: bool,
    pub(super) expected_sha: Option<String>,
}

fn repository_clone_requests(
    repos: &[SourceRepo],
    overrides: &[RepositoryPreparationOverride],
    remove_repository_origins: bool,
) -> Result<Vec<RepositoryCloneRequest>, PrepareEnvironmentError> {
    validate_repository_preparation_overrides(repos, overrides)?;
    repos
        .iter()
        .cloned()
        .map(|repo| {
            source_repo_identity(&repo)?;
            let preparation_override = preparation_override_for_repo(overrides, &repo);
            let checkout = preparation_override
                .map(|preparation_override| preparation_override.head.clone())
                .or_else(|| repo.checkout_ref.clone().map(RepositoryHeadRef::Branch));
            let remote = match preparation_override
                .and_then(|preparation_override| preparation_override.clone_from.as_ref())
            {
                Some(identity) => {
                    let mut remote = SourceRepo::new(
                        code_forge_for_repository_forge(identity.code_forge),
                        identity.repo_owner.clone(),
                        identity.repo_name.clone(),
                    );
                    remote.git_host = identity.git_host.clone();
                    remote.code_forge_instance_uid = identity.code_forge_instance_uid.clone();
                    remote
                }
                None => repo.clone(),
            };
            let remove_origin = remove_repository_origins
                && !preparation_override
                    .is_some_and(|preparation_override| preparation_override.preserve_origin);
            Ok(RepositoryCloneRequest {
                remote,
                checkout_name: repo.repo,
                checkout,
                remove_origin,
                fetch_branch_only: preparation_override.is_some_and(|preparation_override| {
                    preparation_override.clone_from.is_some()
                        && matches!(preparation_override.head, RepositoryHeadRef::Branch(_))
                }),
                expected_sha: None,
            })
        })
        .collect()
}

fn resolved_repository_clone_requests(
    repositories: &[ResolvedRepository],
) -> Result<Vec<RepositoryCloneRequest>, PrepareEnvironmentError> {
    let source_repos: Vec<_> = repositories
        .iter()
        .map(|repo| repo.source.clone())
        .collect();
    if merge_repos_deduped(source_repos, Vec::new())?.len() != repositories.len() {
        return Err(
            PrepareEnvironmentError::InvalidRepositoryPreparationOverrides {
                reason: "duplicate resolved repository identity".to_owned(),
            },
        );
    }
    repositories
        .iter()
        .map(|repo| {
            source_repo_identity(&repo.source)?;
            let remote = repo.clone_from.as_ref().unwrap_or(&repo.source).clone();
            source_repo_identity(&remote)?;
            Ok(RepositoryCloneRequest {
                remote,
                checkout_name: repo.source.repo.clone(),
                checkout: repo.checkout.clone(),
                remove_origin: !repo.preserve_origin,
                fetch_branch_only: repo.clone_from.is_some()
                    && matches!(repo.checkout, Some(RepositoryHeadRef::Branch(_))),
                expected_sha: repo.expected_sha.clone(),
            })
        })
        .collect()
}
async fn active_shell_type(spawner: &ModelSpawner<TerminalDriver>) -> ShellType {
    spawner
        .spawn(|driver, ctx| {
            driver
                .active_session_shell_type(ctx)
                .unwrap_or(ShellType::Bash)
        })
        .await
        .unwrap_or(ShellType::Bash)
}

#[tracing::instrument(skip_all, err, fields(tags.cloud_agent = true))]
async fn remove_repository_origins_from_repos(
    repos: &[RepositoryCloneRequest],
    working_dir: &Path,
    spawner: &ModelSpawner<TerminalDriver>,
) -> Result<(), PrepareEnvironmentError> {
    if !repos.iter().any(|request| request.remove_origin) {
        return Ok(());
    }
    let selected = repos
        .iter()
        .filter(|request| request.remove_origin)
        .cloned()
        .collect::<Vec<_>>();
    let batch = checkout_requests_batch(&selected, working_dir)?;
    let result = execute_checkout_helper(&batch, true, false, spawner)
        .await
        .map_err(|error| match error {
            error @ PrepareEnvironmentError::CheckoutHelperTimedOut { .. } => error,
            _ => PrepareEnvironmentError::RemoveRepositoryOrigins,
        })?;
    if result.command_result.exit_code == 0.into() {
        Ok(())
    } else {
        Err(PrepareEnvironmentError::RemoveRepositoryOrigins)
    }
}

/// Clone all source repositories to `{working_dir}/{repo.repo}` if they do not already exist.
/// Multiple repositories are cloned in parallel to reduce environment setup time.
pub(super) async fn clone_repos(
    repos: &[SourceRepo],
    working_dir: &Path,
    spawner: &ModelSpawner<TerminalDriver>,
) -> Result<(), PrepareEnvironmentError> {
    clone_checkout_requests(
        &repository_clone_requests(repos, &[], false)?,
        working_dir,
        spawner,
        false,
    )
    .await
    .map(|_| ())
}

/// Construct a command line for the Git checkout helper, executable in the driver's terminal session.
fn build_checkout_helper_command(
    executable: &Path,
    requests_file: &Path,
    report_file: &Path,
    remove_origins_only: bool,
    legacy_preparation: bool,
    managed_azure_devops_credentials: bool,
    shell_type: ShellType,
) -> String {
    let quote = |path: &Path| {
        format!(
            "'{}'",
            shell_escape_single_quotes(&path.to_string_lossy(), shell_type)
        )
    };
    // The release Windows CLI is a GUI-subsystem binary, and PowerShell only waits for one when
    // its output is consumed by the pipeline. Without the trailing `| Out-Host` the block ends as
    // soon as the helper is spawned and the driver reads the report file before it is written.
    let (prefix, suffix) = if shell_type == ShellType::PowerShell {
        ("& ", " | Out-Host")
    } else {
        ("", "")
    };
    let operation = if remove_origins_only {
        " --remove-origins-only"
    } else {
        ""
    };
    let preparation = if legacy_preparation {
        " --legacy-preparation"
    } else {
        ""
    };
    let credentials = if managed_azure_devops_credentials {
        " --managed-azure-devops-credentials"
    } else {
        ""
    };
    format!(
        "{prefix}{} environment-checkout --requests-file {} --report-file {}{operation}{preparation}{credentials}{suffix}",
        quote(executable),
        quote(requests_file),
        quote(report_file)
    )
}

/// Take the per-checkout report written by the Git helper subcommand, discarding one that does
/// not describe the batch that was sent.
fn read_checkout_report(path: &Path, request_count: usize) -> Option<CheckoutReport> {
    let bytes = std::fs::read(path);
    let _ = std::fs::remove_file(path);
    let mut report: CheckoutReport = serde_json::from_slice(&bytes.ok()?).ok()?;
    let mut indexes = HashSet::new();
    if !report.outcomes.iter().all(|outcome| {
        outcome.request_index < request_count && indexes.insert(outcome.request_index)
    }) {
        return None;
    }
    for outcome in &mut report.outcomes {
        outcome.resolved_head = outcome
            .resolved_head
            .as_deref()
            .and_then(parse_resolved_head_sha);
    }
    if let Some(identity) = &mut report.identity_diagnostics {
        identity.author = identity
            .author
            .as_deref()
            .and_then(sanitize_git_author_name);
        identity
            .credentials
            .retain(|credential| warp_cli::agent::validate_git_host(&credential.host).is_ok());
        for credential in &mut identity.credentials {
            credential.username = credential
                .username
                .as_deref()
                .and_then(sanitize_git_credential_username);
            if let Some(checkout_name) = &mut credential.checkout_name {
                *checkout_name = failure_output::prepare_failure_output(
                    checkout_name,
                    CLONE_FAILURE_OUTPUT_TRUNCATION_MARKER,
                );
            }
        }
    }
    Some(report)
}

/// The HEAD commits the report resolved, keyed by checkout name. Checkouts whose HEAD the helper
/// could not resolve are absent.
fn reported_resolved_heads(report: &CheckoutReport, batch: &CheckoutBatch) -> ResolvedHeads {
    report
        .outcomes
        .iter()
        .filter_map(|outcome| {
            let request = batch.repositories.get(outcome.request_index)?;
            Some((
                request.checkout_name.clone(),
                outcome.resolved_head.clone()?,
            ))
        })
        .collect()
}

/// Logs how each checkout in the batch went, and how long it took.
fn log_checkout_timing(report: &CheckoutReport, batch: &CheckoutBatch) {
    for outcome in &report.outcomes {
        let Some(request) = batch.repositories.get(outcome.request_index) else {
            continue;
        };
        tracing::info!(
            tags.cloud_agent = true,
            repo = %request.checkout_name,
            failure = ?outcome.failure,
            duration_ms = outcome.duration_ms,
            "environment checkout finished"
        );
        let status = match outcome.failure {
            Some(kind) => format!("{kind:?} failure"),
            None => "succeeded".to_owned(),
        };
        log::info!(
            "Environment checkout {}: {status} in {}ms",
            request.checkout_name,
            outcome.duration_ms
        );
    }
}

/// Build batch configuration for the Git checkout helper to clone the requested repositories
/// into `working_dir`.
fn checkout_requests_batch(
    repos: &[RepositoryCloneRequest],
    working_dir: &Path,
) -> Result<CheckoutBatch, PrepareEnvironmentError> {
    let batch = CheckoutBatch {
        working_dir: working_dir.to_owned(),
        repositories: repos
            .iter()
            .map(|request| {
                let code_forge = repository_forge_for_repo(&request.remote).ok_or_else(|| {
                    PrepareEnvironmentError::UnsupportedRepositoryForge {
                        repo_name: request.remote.to_string(),
                    }
                })?;
                Ok(CheckoutRequest {
                    source: RepositoryIdentity {
                        git_host: request.remote.git_host.clone(),
                        code_forge_instance_uid: request.remote.code_forge_instance_uid.clone(),
                        code_forge,
                        repo_owner: request.remote.owner.clone(),
                        repo_name: request.remote.repo.clone(),
                    },
                    checkout_name: request.checkout_name.clone(),
                    head: request.checkout.clone(),
                    fetch_branch_only: request.fetch_branch_only,
                    expected_sha: request.expected_sha.clone(),
                    anonymous_public: false,
                    remove_origin: false,
                    reuse_objects_from: None,
                    sparse_paths: Vec::new(),
                })
            })
            .collect::<Result<Vec<_>, PrepareEnvironmentError>>()?,
    };
    batch.validate().map_err(|reason| {
        PrepareEnvironmentError::InvalidRepositoryPreparationOverrides {
            reason: reason.to_owned(),
        }
    })?;
    Ok(batch)
}

struct CheckoutHelperResult {
    command_result: ExecutedCommand,
    report: Option<CheckoutReport>,
}

async fn await_checkout_helper<T>(
    operation: impl Future<Output = Result<T, PrepareEnvironmentError>>,
    deadline: impl Future,
) -> Result<T, PrepareEnvironmentError> {
    match select(Box::pin(operation), Box::pin(deadline)).await {
        Either::Left((result, _)) => result,
        Either::Right((_, _)) => Err(PrepareEnvironmentError::CheckoutHelperTimedOut {
            timeout_seconds: CHECKOUT_HELPER_TIMEOUT.as_secs(),
        }),
    }
}

#[tracing::instrument(skip_all, err, fields(
    tags.cloud_agent = true,
    remove_origins_only = remove_origins_only,
))]
async fn execute_checkout_helper(
    batch: &CheckoutBatch,
    remove_origins_only: bool,
    legacy_preparation: bool,
    spawner: &ModelSpawner<TerminalDriver>,
) -> Result<CheckoutHelperResult, PrepareEnvironmentError> {
    #[cfg(unix)]
    let directory = {
        use std::os::unix::fs::PermissionsExt as _;
        tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()
    };
    #[cfg(not(unix))]
    let directory = tempfile::tempdir();
    let directory = directory.map_err(|_| PrepareEnvironmentError::CheckoutHelper {
        reason: "could not create private checkout request directory",
    })?;
    let requests_file = directory.path().join("requests.json");
    let report_file = directory.path().join("report.json");
    let bytes = serde_json::to_vec(batch).map_err(|_| PrepareEnvironmentError::CheckoutHelper {
        reason: "could not serialize checkout requests",
    })?;
    std::fs::write(&requests_file, bytes).map_err(|_| PrepareEnvironmentError::CheckoutHelper {
        reason: "could not write checkout requests",
    })?;
    #[cfg(not(target_family = "wasm"))]
    let _tracing_handoff = crate::tracing::create_child_process_handoff(&requests_file);
    let executable =
        std::env::current_exe().map_err(|_| PrepareEnvironmentError::CheckoutHelper {
            reason: "could not resolve the running Warp/Oz executable",
        })?;
    let command = build_checkout_helper_command(
        &executable,
        &requests_file,
        &report_file,
        remove_origins_only,
        legacy_preparation,
        !remove_origins_only
            && cfg!(windows)
            && git_credentials::has_managed_azure_devops_credentials(),
        active_shell_type(spawner).await,
    );
    let result = await_checkout_helper(
        execute_command(command, spawner),
        Timer::after(CHECKOUT_HELPER_TIMEOUT),
    )
    .await;
    let _ = std::fs::remove_file(&requests_file);
    let command_result = result?;
    let report = read_checkout_report(&report_file, batch.repositories.len());
    if let Some(report) = &report {
        log_checkout_timing(report, batch);
    }
    Ok(CheckoutHelperResult {
        command_result,
        report,
    })
}

async fn checkout_with_clone_retry<Execute, Execution>(
    batch: &CheckoutBatch,
    mut execute: Execute,
    delay: impl Future<Output = ()>,
) -> Result<CheckoutHelperResult, PrepareEnvironmentError>
where
    Execute: FnMut(CheckoutBatch) -> Execution,
    Execution: Future<Output = Result<CheckoutHelperResult, PrepareEnvironmentError>>,
{
    let mut result = execute(batch.clone()).await?;
    if result.command_result.exit_code == 0.into() {
        return Ok(result);
    }
    let Some(report) = &mut result.report else {
        return Ok(result);
    };
    let first_report_complete = report.outcomes.len() == batch.repositories.len();
    let indexes = report
        .failures()
        .filter(|failure| failure.failure == Some(CheckoutFailureKind::Clone))
        .map(|failure| failure.request_index)
        .collect::<Vec<_>>();
    if indexes.is_empty() {
        return Ok(result);
    }
    let retry_batch = CheckoutBatch {
        working_dir: batch.working_dir.clone(),
        repositories: indexes
            .iter()
            .map(|&index| batch.repositories[index].clone())
            .collect(),
    };
    let names = retry_batch
        .repositories
        .iter()
        .map(|request| request.checkout_name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    safe_info!(
        safe: ("Retrying {} environment clones once: reason=clone_failure", indexes.len()),
        full: ("Retrying environment clones once: repos={names} reason=clone_failure")
    );
    delay.await;
    let retry = execute(retry_batch).await;
    let retry_ok = retry
        .as_ref()
        .is_ok_and(|retry| retry.command_result.exit_code == 0.into());
    safe_info!(
        safe: ("Environment clone retry finished: result_ok={retry_ok}"),
        full: ("Environment clone retry finished: repos={names} result_ok={retry_ok}")
    );
    let retry_report_complete = merge_checkout_retry_report(report, retry?.report, &indexes);
    annotate_clone_retry_failures(report, batch, &indexes, retry_report_complete);
    if retry_ok
        && retry_report_complete
        && first_report_complete
        && report.failures().next().is_none()
    {
        result.command_result.exit_code = 0.into();
    }
    Ok(result)
}

fn merge_checkout_retry_report(
    report: &mut CheckoutReport,
    retry_report: Option<CheckoutReport>,
    indexes: &[usize],
) -> bool {
    let Some(retry_report) = retry_report.filter(|report| report.outcomes.len() == indexes.len())
    else {
        return false;
    };
    merge_clone_failure_identity(
        &mut report.identity_diagnostics,
        retry_report.identity_diagnostics,
    );
    report
        .outcomes
        .retain(|outcome| !indexes.contains(&outcome.request_index));
    for mut outcome in retry_report.outcomes {
        outcome.request_index = indexes[outcome.request_index];
        report.outcomes.push(outcome);
    }
    true
}

fn merge_clone_failure_identity(
    current: &mut Option<CloneFailureIdentityDiagnostics>,
    latest: Option<CloneFailureIdentityDiagnostics>,
) {
    let Some(mut latest) = latest else {
        return;
    };
    if let Some(previous) = current.take() {
        latest.author = latest.author.or(previous.author);
        for credential in previous.credentials {
            if let Some(updated) = latest.credentials.iter_mut().find(|updated| {
                updated.host == credential.host && updated.checkout_name == credential.checkout_name
            }) {
                if updated.username.is_none() {
                    updated.username = credential.username;
                }
            } else {
                latest.credentials.push(credential);
            }
        }
    }
    *current = Some(latest);
}

fn annotate_clone_retry_failures(
    report: &mut CheckoutReport,
    batch: &CheckoutBatch,
    indexes: &[usize],
    retry_report_complete: bool,
) {
    let reason = if retry_report_complete {
        "still failed"
    } else {
        "failed without a complete checkout report"
    };
    for outcome in &mut report.outcomes {
        if indexes.contains(&outcome.request_index) && outcome.failure.is_some() {
            outcome.diagnostics = format!(
                "{}\n{}: clone was retried once and {reason}.",
                outcome.diagnostics, batch.repositories[outcome.request_index].checkout_name
            );
        }
    }
}

/// Runs `batch` through the checkout helper, returning its report, or `None` when the helper
/// produced none. Per-request failures are left in the report. A helper still running at the
/// deadline is interrupted, so the session is free for the run.
pub(super) fn checkout_skill_sources(
    batch: CheckoutBatch,
    ctx: &mut ModelContext<TerminalDriver>,
) -> impl Future<Output = Option<CheckoutReport>> + use<> {
    let spawner = ctx.spawner();
    // The execution preparation policy covers only the run's own repositories, so skill sources
    // check out under legacy preparation instead.
    let legacy_preparation = true;
    async move {
        let checkout = Box::pin(execute_checkout_helper(
            &batch,
            false,
            legacy_preparation,
            &spawner,
        ));
        let deadline = Box::pin(Timer::after(SKILL_SOURCE_CHECKOUT_TIMEOUT));
        let result = match select(checkout, deadline).await {
            Either::Left((result, _)) => result,
            Either::Right((_, checkout)) => {
                log::warn!("Skill source checkout timed out; interrupting it");
                let _ = spawner
                    .spawn(|driver, ctx| driver.send_interrupt_to_pty(ctx))
                    .await;
                checkout.await
            }
        };
        match result {
            Ok(result) => result.report,
            Err(error) => {
                log::warn!("Skill source checkout did not run: {error}");
                None
            }
        }
    }
}

#[tracing::instrument(skip_all, err, fields(tags.cloud_agent = true))]
async fn clone_checkout_requests(
    repos: &[RepositoryCloneRequest],
    working_dir: &Path,
    spawner: &ModelSpawner<TerminalDriver>,
    retry_clone_failures: bool,
) -> Result<EnvironmentSnapshot, PrepareEnvironmentError> {
    if repos.is_empty() {
        return Ok(EnvironmentSnapshot::empty());
    }
    let batch = checkout_requests_batch(repos, working_dir)?;
    let CheckoutHelperResult {
        command_result,
        mut report,
    } = if retry_clone_failures {
        checkout_with_clone_retry(
            &batch,
            |batch| async move { execute_checkout_helper(&batch, false, false, spawner).await },
            async {
                Timer::after(CLONE_RETRY_DELAY).await;
            },
        )
        .await?
    } else {
        execute_checkout_helper(&batch, false, false, spawner).await?
    };
    if command_result.exit_code != 0.into() {
        let fallback_output = if report
            .as_ref()
            .is_some_and(|report| report.failures().next().is_some())
        {
            None
        } else {
            fetch_clone_failure_output(&command_result.block_id, spawner).await
        };
        return Err(checkout_failure_error(
            repos,
            report.take(),
            fallback_output,
        ));
    }
    let resolved_heads = report
        .as_ref()
        .map(|report| reported_resolved_heads(report, &batch))
        .unwrap_or_default();
    Ok(environment_snapshot(repos, working_dir, &resolved_heads))
}

fn checkout_failure_error(
    repos: &[RepositoryCloneRequest],
    mut report: Option<CheckoutReport>,
    fallback_output: Option<String>,
) -> PrepareEnvironmentError {
    let identity_diagnostics = report
        .as_mut()
        .and_then(|report| report.identity_diagnostics.take())
        .unwrap_or_default();
    let failures = report
        .as_ref()
        .map(|report| report.failures().collect::<Vec<_>>())
        .filter(|failures| !failures.is_empty());
    let failed_requests = match &failures {
        Some(failures) => failures
            .iter()
            .map(|failure| &repos[failure.request_index])
            .collect(),
        None => repos.iter().collect::<Vec<_>>(),
    };
    let repo_name = failed_requests
        .iter()
        .map(|request| request.remote.to_string())
        .collect::<Vec<_>>()
        .join(", ");
    if let Some(failures) = &failures
        && failures
            .iter()
            .all(|failure| failure.failure == Some(CheckoutFailureKind::Checkout))
    {
        return PrepareEnvironmentError::CheckoutFailed {
            repo_name,
            checkout_ref: failed_requests
                .iter()
                .filter_map(|request| request.checkout.as_ref())
                .map(RepositoryHeadRef::value)
                .collect::<Vec<_>>()
                .join(", "),
            identity_diagnostics,
        };
    }
    let output = match failures {
        Some(failures) => Some(failure_output::prepare_failure_output(
            &failures
                .iter()
                .map(|failure| failure.diagnostics.as_str())
                .collect::<Vec<_>>()
                .join("\n"),
            CLONE_FAILURE_OUTPUT_TRUNCATION_MARKER,
        )),
        None => fallback_output,
    };
    PrepareEnvironmentError::CloneRepo {
        repo_name,
        output,
        identity_diagnostics,
    }
}

/// Register a cloned source repository with `DetectedRepositories` so that the
/// skill watcher and other repo-aware subsystems can discover it.
#[tracing::instrument(skip_all, err, fields(tags.cloud_agent = true, repo = checkout_name, is_sandbox = is_sandbox))]
pub(super) async fn register_cloned_repo(
    checkout_name: &str,
    working_dir: &Path,
    is_sandbox: bool,
    spawner: &ModelSpawner<TerminalDriver>,
) -> Result<(), PrepareEnvironmentError> {
    let repo_dir = working_dir.join(checkout_name);

    // Register the repo with DetectedRepositories so that the skill watcher
    // and other repo-aware subsystems can discover it before the first query.
    //
    // TODO(advait): When the remote code server lands for Docker sandboxes,
    // sandbox-only working directories will be reachable from the host and
    // we should register + index them here too (likely via a remote-aware
    // path instead of `detect_possible_local_git_repo`/`index_directory`, which
    // both assume a local filesystem). For now, skip so we don't try to
    // stat paths that only exist inside the sandbox.
    if is_sandbox {
        safe_info!(
            safe: ("Skipping local repo detection for sandbox-only working directory"),
            full: (
                "Skipping local repo detection and indexing for sandbox-only working directory {}",
                working_dir.display()
            )
        );
    } else {
        let repo_dir_str = repo_dir.to_string_lossy().to_string();
        let detect_future = spawner
            .spawn(move |_, ctx| {
                DetectedRepositories::handle(ctx).update(ctx, |repos, ctx| {
                    repos.detect_possible_local_git_repo(
                        &repo_dir_str,
                        RepoDetectionSource::CloudEnvironmentPrep,
                        ctx,
                    )
                })
            })
            .await
            .map_err(|_| PrepareEnvironmentError::InvalidRuntimeState)?;
        // Await detection so the repo is registered in DirectoryWatcher
        // before the agent's first query.
        if detect_future.await.is_none() {
            safe_warn!(
                safe: ("Repository detection returned no path"),
                full: ("Repository detection returned no path for {}", repo_dir.display())
            );
        }
    }

    Ok(())
}

async fn subscribe_to_codebase_index_events(
    spawner: &ModelSpawner<TerminalDriver>,
    repo_channels: Arc<Mutex<HashMap<PathBuf, oneshot::Sender<()>>>>,
) -> Result<(), PrepareEnvironmentError> {
    spawner
        .spawn(move |_, ctx| {
            let repo_channels = Arc::clone(&repo_channels);
            ctx.subscribe_to_model(&CodebaseIndexManager::handle(ctx), move |_, _, event, ctx| {
                    if !matches!(
                        event,
                        CodebaseIndexManagerEvent::SyncStateUpdated { .. }
                    ) {
                        return;
                    }

                    let manager = CodebaseIndexManager::as_ref(ctx);
                    let mut repos_to_notify = Vec::new();
                    let mut channels = repo_channels
                        .lock()
                        .expect("repo channel map lock should not be poisoned");

                    for repo in channels.keys() {
                        let Some(status) =
                            manager.get_codebase_index_status_for_path(repo, ctx)
                        else {
                            continue;
                        };

                        if status.has_synced_version() {
                            repos_to_notify.push(repo.clone());
                            continue;
                        }

                        if !status.has_pending() && status.last_sync_successful() == Some(false) {
                            safe_warn!(
                                safe: ("Codebase index sync failed for a repo; unblocking environment setup"),
                                full: ("Codebase index sync failed for {repo:?}; unblocking environment setup")
                            );
                            repos_to_notify.push(repo.clone());
                        }
                    }

                    for repo in repos_to_notify {
                        if let Some(tx) = channels.remove(&repo) {
                            let _ = tx.send(());
                        }
                    }
                });
        })
        .await
        .map_err(|_| PrepareEnvironmentError::InvalidRuntimeState)
}

#[tracing::instrument(skip_all, err, fields(tags.cloud_agent = true, repo = %repo_name))]
async fn index_repo_codebase(
    repo_name: &str,
    working_dir: &Path,
    repo_channels: Arc<Mutex<HashMap<PathBuf, oneshot::Sender<()>>>>,
    spawner: &ModelSpawner<TerminalDriver>,
) -> Result<Option<oneshot::Receiver<()>>, PrepareEnvironmentError> {
    let repo_path = working_dir.join(repo_name);

    safe_info!(
        safe: ("Trying to index repository for codebase context"),
        full: ("Trying to index {:?} for codebase context", repo_path)
    );

    let repo_path_for_spawn = repo_path.clone();
    spawner
        .spawn(move |_, ctx| {
            CodebaseIndexManager::handle(ctx).update(ctx, |manager, ctx| {
                manager.index_directory(repo_path_for_spawn.clone(), ctx);
            });

            let status = CodebaseIndexManager::as_ref(ctx)
                .get_codebase_index_status_for_path(&repo_path_for_spawn, ctx);

            match status {
                Some(status) if status.has_synced_version() => {
                    safe_info!(
                        safe: ("Not waiting on codebase index for repository; we have one already"),
                        full: ("Not waiting on codebase index for {:?}, we have one already", repo_path_for_spawn)
                    );
                    None
                }
                _ => {
                    safe_info!(
                        safe: ("Waiting on codebase index for repository"),
                        full: ("Waiting on codebase index for {:?}", repo_path_for_spawn)
                    );
                    let (tx, rx) = oneshot::channel::<()>();
                    repo_channels
                        .lock()
                        .expect("repo channel map lock should not be poisoned")
                        .insert(repo_path_for_spawn, tx);
                    Some(rx)
                }
            }
        })
        .await
        .map_err(|_| PrepareEnvironmentError::InvalidRuntimeState)
}

struct ExecutedCommand {
    exit_code: ExitCode,
    block_id: BlockId,
}

/// Execute a command in the context of a terminal session.
async fn execute_command(
    command: String,
    spawner: &ModelSpawner<TerminalDriver>,
) -> Result<ExecutedCommand, PrepareEnvironmentError> {
    let command_handle = spawner
        .spawn(move |terminal_driver, ctx| terminal_driver.execute_command(&command, ctx))
        .await
        .map_err(|_| PrepareEnvironmentError::InvalidRuntimeState)?
        .map_err(|error| match error {
            AgentDriverError::InvalidRuntimeState => PrepareEnvironmentError::InvalidRuntimeState,
            source => PrepareEnvironmentError::TerminalDriver { source },
        })?
        .await
        .map_err(|error| match error {
            AgentDriverError::InvalidRuntimeState => PrepareEnvironmentError::InvalidRuntimeState,
            source => PrepareEnvironmentError::TerminalDriver { source },
        })?;
    let block_id = command_handle.block_id().clone();
    let exit_code = command_handle.await.map_err(|error| match error {
        AgentDriverError::InvalidRuntimeState => PrepareEnvironmentError::InvalidRuntimeState,
        source => PrepareEnvironmentError::TerminalDriver { source },
    })?;
    Ok(ExecutedCommand {
        exit_code,
        block_id,
    })
}

async fn fetch_clone_failure_output(
    block_id: &BlockId,
    spawner: &ModelSpawner<TerminalDriver>,
) -> Option<String> {
    fetch_block_output_plaintext(block_id, spawner)
        .await
        .map(|output| {
            failure_output::prepare_failure_output(&output, CLONE_FAILURE_OUTPUT_TRUNCATION_MARKER)
        })
        .filter(|output| !output.is_empty())
}

async fn fetch_block_output_plaintext(
    block_id: &BlockId,
    spawner: &ModelSpawner<TerminalDriver>,
) -> Option<String> {
    let block_id = block_id.clone();
    spawner
        .spawn(move |driver, ctx| driver.block_output_plaintext(&block_id, ctx))
        .await
        .ok()
        .flatten()
}

/// Change the current directory in the context of a terminal session (using `cd {dir}`).
async fn cd_in_terminal(
    target: String,
    spawner: &ModelSpawner<TerminalDriver>,
) -> Result<ExitCode, PrepareEnvironmentError> {
    spawner
        .spawn(move |terminal_driver, ctx| terminal_driver.cd(&target, ctx))
        .await
        .map_err(|_| PrepareEnvironmentError::InvalidRuntimeState)?
        .map_err(|error| match error {
            AgentDriverError::InvalidRuntimeState => PrepareEnvironmentError::InvalidRuntimeState,
            source => PrepareEnvironmentError::TerminalDriver { source },
        })?
        .await
        .map_err(|error| match error {
            AgentDriverError::InvalidRuntimeState => PrepareEnvironmentError::InvalidRuntimeState,
            source => PrepareEnvironmentError::TerminalDriver { source },
        })?
        .await
        .map_err(|error| match error {
            AgentDriverError::InvalidRuntimeState => PrepareEnvironmentError::InvalidRuntimeState,
            source => PrepareEnvironmentError::TerminalDriver { source },
        })
}

fn single_repo_name(repos: &[SourceRepo]) -> Option<String> {
    if repos.len() != 1 {
        return None;
    }
    Some(repos[0].repo.clone())
}

/// Change the active terminal session's working directory via `cd <target>`,
/// silently.
///
/// Thin wrapper around [`TerminalDriver::cd_silent`] so the call stays
/// consistent with the other `*_in_terminal` / `terminal_*` helpers in this
/// module. Uses the same [`ShellFamily::shell_escape`] logic as the visible
/// [`TerminalDriver::cd`] path, so it's safe across bash/zsh/fish/pwsh host
/// shells.
///
/// Returns `true` if the `cd` exited successfully.
async fn cd_in_terminal_silent(
    target: String,
    spawner: &ModelSpawner<TerminalDriver>,
) -> Result<bool, PrepareEnvironmentError> {
    let output = spawner
        .spawn(move |driver, ctx| driver.cd_silent(&target, ctx))
        .await
        .map_err(|_| PrepareEnvironmentError::InvalidRuntimeState)?
        .await
        .map_err(|error| match error {
            AgentDriverError::InvalidRuntimeState => PrepareEnvironmentError::InvalidRuntimeState,
            source => PrepareEnvironmentError::TerminalDriver { source },
        })?;
    Ok(output.status == CommandExitStatus::Success)
}

#[cfg(test)]
#[path = "environment_tests.rs"]
mod tests;
