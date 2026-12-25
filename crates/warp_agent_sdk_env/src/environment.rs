use std::collections::{HashMap, HashSet};
use std::fmt;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::Duration;

use ai::hooks::HookFormat;
use chrono::{DateTime, Utc};
use cloud_object_models::{AmbientAgentEnvironment, CodeForge, SourceRepo};
use futures::future::{Either, select};
use instant::Instant;
use warp_cli::agent::{
    RepositoryForge, RepositoryHeadRef, RepositoryIdentity, RepositoryPreparationOverride,
};
use warp_core::command::ExitCode;
use warp_core::safe_info;
use warp_terminal::model::BlockId;
use warp_terminal::shell::{ShellType, shell_escape_single_quotes};

use crate::environment_checkout_protocol::{
    CheckoutBatch, CheckoutFailureKind, CheckoutReport, CheckoutRequest,
    CloneFailureIdentityDiagnostics, ResolvedHeads, parse_resolved_head_sha,
    sanitize_git_author_name, sanitize_git_credential_username,
};
use crate::environment_preparation::{DeferredHookSpec, PreparationPolicy, PreparationRepository};
use crate::failure_output;
use crate::secret_redaction::redact_secrets_in_string;
use crate::skill_references::ImportedSkillReference;

pub trait TerminalErrorExt: Sized {
    fn into_setup_command_exited_shell(self) -> Result<String, Self>;
}

#[derive(Debug, thiserror::Error)]
pub enum EnvironmentTerminalError {
    #[error("The shell exited during setup command `{command}`.")]
    SetupCommandExitedShell { command: String },
}

impl TerminalErrorExt for EnvironmentTerminalError {
    fn into_setup_command_exited_shell(self) -> Result<String, Self> {
        match self {
            Self::SetupCommandExitedShell { command } => Ok(command),
        }
    }
}

pub struct DeferredHookCandidate<'a> {
    pub repo: &'a SourceRepo,
    pub path: &'a str,
    pub format: HookFormat,
    pub strict: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepositoryRevision {
    pub code_forge: CodeForge,
    pub repo_owner: String,
    pub repo_name: String,
    pub checkout_path: String,
    pub requested_checkout_ref: Option<String>,
    pub resolved_head_sha: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnvironmentSnapshot {
    pub captured_at: DateTime<Utc>,
    pub repositories: Vec<RepositoryRevision>,
}

impl EnvironmentSnapshot {
    pub fn empty() -> Self {
        Self {
            captured_at: Utc::now(),
            repositories: Vec::new(),
        }
    }
}
pub const CODEBASE_INDEX_SYNC_TIMEOUT: Duration = Duration::from_secs(60);
pub const CLONE_FAILURE_OUTPUT_TRUNCATION_MARKER: &str = "\n… clone output truncated …\n";
pub const CLONE_RETRY_DELAY: Duration = Duration::from_secs(3);
pub const SETUP_COMMAND_OUTPUT_TRUNCATION_MARKER: &str = "\n… setup command output truncated …\n";
pub const SETUP_COMMAND_TIMEOUT: Duration = Duration::from_mins(30);
pub const SETUP_COMMAND_CWD_RESET_TIMEOUT: Duration = Duration::from_secs(30);
pub const CHECKOUT_HELPER_TIMEOUT: Duration = Duration::from_mins(30);
/// Skill sources are optional, so a run waits much less for them.
pub const SKILL_SOURCE_CHECKOUT_TIMEOUT: Duration = Duration::from_mins(5);

#[derive(Clone, Copy, Debug)]
pub enum SetupCommandPhase {
    Execute,
    ResetWorkingDirectory,
}

#[derive(Clone, Copy)]
pub enum ShellCommandKind {
    Setup,
    Assignment,
}

impl ShellCommandKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Setup => "setup",
            Self::Assignment => "assignment",
        }
    }

    pub fn classify_error<E: TerminalErrorExt>(
        self,
        error: PrepareEnvironmentError<E>,
    ) -> PrepareEnvironmentError<E> {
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
            (Self::Assignment, PrepareEnvironmentError::TerminalDriver { source }) => {
                match source.into_setup_command_exited_shell() {
                    Ok(mut command) => {
                        redact_secrets_in_string(&mut command);
                        PrepareEnvironmentError::AssignmentCommandExitedShell { command }
                    }
                    Err(source) => PrepareEnvironmentError::TerminalDriver { source },
                }
            }
            (_, error) => error,
        }
    }
}
impl SetupCommandPhase {
    pub fn timeout(self) -> Duration {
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
pub enum PrepareEnvironmentError<E = EnvironmentTerminalError> {
    #[error("Invalid runtime state - please file a bug report.")]
    InvalidRuntimeState,
    #[error(
        "Failed to clone {repo_name}{}{identity_diagnostics}",
        clone_failure_output_suffix(.output.as_deref())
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
        "The shell exited during assignment command `{command}`, so the run could not continue."
    )]
    AssignmentCommandExitedShell { command: String },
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
    TerminalDriver { source: E },
}

impl<E> PrepareEnvironmentError<E> {
    pub fn map_terminal_error<E2>(self, f: impl FnOnce(E) -> E2) -> PrepareEnvironmentError<E2> {
        match self {
            Self::InvalidRuntimeState => PrepareEnvironmentError::InvalidRuntimeState,
            Self::CloneRepo {
                repo_name,
                output,
                identity_diagnostics,
            } => PrepareEnvironmentError::CloneRepo {
                repo_name,
                output,
                identity_diagnostics,
            },
            Self::CheckoutFailed {
                repo_name,
                checkout_ref,
                identity_diagnostics,
            } => PrepareEnvironmentError::CheckoutFailed {
                repo_name,
                checkout_ref,
                identity_diagnostics,
            },
            Self::InvalidRepositoryPreparationOverrides { reason } => {
                PrepareEnvironmentError::InvalidRepositoryPreparationOverrides { reason }
            }
            Self::RemoveRepositoryOrigins => PrepareEnvironmentError::RemoveRepositoryOrigins,
            Self::SetupCommand { command, output } => {
                PrepareEnvironmentError::SetupCommand { command, output }
            }
            Self::SetupCommandTimedOut {
                command_index,
                command,
                phase,
                timeout_seconds,
            } => PrepareEnvironmentError::SetupCommandTimedOut {
                command_index,
                command,
                phase,
                timeout_seconds,
            },
            Self::AssignmentCommand { command, output } => {
                PrepareEnvironmentError::AssignmentCommand { command, output }
            }
            Self::AssignmentCommandTimedOut {
                command_index,
                command,
                phase,
                timeout_seconds,
            } => PrepareEnvironmentError::AssignmentCommandTimedOut {
                command_index,
                command,
                phase,
                timeout_seconds,
            },
            Self::AssignmentCommandExitedShell { command } => {
                PrepareEnvironmentError::AssignmentCommandExitedShell { command }
            }
            Self::ChangeDirectory { repo_name } => {
                PrepareEnvironmentError::ChangeDirectory { repo_name }
            }
            Self::CloneDirectoryCollision {
                repo_name,
                first_owner,
                second_owner,
            } => PrepareEnvironmentError::CloneDirectoryCollision {
                repo_name,
                first_owner,
                second_owner,
            },
            Self::UnsupportedRepositoryForge { repo_name } => {
                PrepareEnvironmentError::UnsupportedRepositoryForge { repo_name }
            }
            Self::CheckoutHelper { reason } => PrepareEnvironmentError::CheckoutHelper { reason },
            Self::CheckoutHelperTimedOut { timeout_seconds } => {
                PrepareEnvironmentError::CheckoutHelperTimedOut { timeout_seconds }
            }
            Self::TerminalDriver { source } => {
                PrepareEnvironmentError::TerminalDriver { source: f(source) }
            }
        }
    }
}

fn setup_command_output_suffix(output: Option<&str>) -> String {
    output
        .filter(|output| !output.is_empty())
        .map(|output| format!("\nCommand output:\n{output}"))
        .unwrap_or_default()
}

pub fn setup_command_failure(
    mut command: String,
    output: Option<String>,
) -> PrepareEnvironmentError {
    redact_secrets_in_string(&mut command);
    let output = output
        .map(|output| {
            failure_output::prepare_failure_output(&output, SETUP_COMMAND_OUTPUT_TRUNCATION_MARKER)
        })
        .filter(|output| !output.is_empty());
    PrepareEnvironmentError::SetupCommand { command, output }
}

pub async fn await_setup_phase<T>(
    command_index: usize,
    command: &str,
    phase: SetupCommandPhase,
    operation: impl Future<Output = Result<T, PrepareEnvironmentError>>,
    deadline: impl Future,
) -> Result<T, PrepareEnvironmentError> {
    await_setup_phase_with_error(command_index, command, phase, operation, deadline).await
}

pub async fn await_setup_phase_with_error<T, E>(
    command_index: usize,
    command: &str,
    phase: SetupCommandPhase,
    operation: impl Future<Output = Result<T, PrepareEnvironmentError<E>>>,
    deadline: impl Future,
) -> Result<T, PrepareEnvironmentError<E>> {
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

fn checkout_path(working_dir: &Path, repo_name: &str) -> String {
    working_dir
        .join(repo_name)
        .strip_prefix(working_dir)
        .unwrap_or_else(|_| Path::new(repo_name))
        .to_string_lossy()
        .into_owned()
}

pub fn environment_snapshot(
    repos: &[RepositoryCloneRequest],
    working_dir: &Path,
    resolved_heads: &ResolvedHeads,
) -> EnvironmentSnapshot {
    let repositories = repos
        .iter()
        .filter_map(|request| {
            Some(RepositoryRevision {
                code_forge: request.remote.code_forge?,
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
pub struct WorkspaceConfiguration {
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
    pub imported_skill_references: Vec<ImportedSkillReference>,
    /// Retains an explicitly selected environment even when it has no repositories or commands.
    pub has_environment: bool,
    pub preparation_policy: Option<PreparationPolicy>,
    resolved_repos: Vec<ResolvedRepository>,
    clone_requests: Vec<RepositoryCloneRequest>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedRepository {
    pub source: SourceRepo,
    pub checkout: Option<RepositoryHeadRef>,
    pub clone_from: Option<SourceRepo>,
    pub preserve_origin: bool,
    pub expected_sha: Option<String>,
}

impl WorkspaceConfiguration {
    pub fn clone_requests(&self) -> &[RepositoryCloneRequest] {
        &self.clone_requests
    }

    pub fn bind_execution(
        &mut self,
        task_id: String,
        execution_id: String,
        working_dir: PathBuf,
        supports_deferred_repositories: bool,
        hooks: &[DeferredHookCandidate<'_>],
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
                        .ok_or(PrepareEnvironmentError::<EnvironmentTerminalError>::InvalidRuntimeState)?;
                    request.remove_origin = clones[0].remove_origin;
                    Ok(PreparationRepository {
                        source: RepositoryIdentity {
                            code_forge: repository_forge_for_repo(&repo.source).ok_or(
                                PrepareEnvironmentError::<EnvironmentTerminalError>::InvalidRuntimeState,
                            )?,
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
            let Some(code_forge) = repository_forge_for_repo(source.repo) else {
                continue;
            };
            let identity = RepositoryIdentity {
                code_forge,
                repo_owner: source.repo.owner.clone(),
                repo_name: source.repo.repo.clone(),
            };
            if !eager_identities.contains(&identity.identity())
                && deferred_identities.contains(&identity.identity())
            {
                deferred_hooks.push(DeferredHookSpec {
                    repo: identity,
                    path: source.path.to_owned(),
                    format: source.format,
                    strict: source.strict,
                });
            }
        }
        let policy = PreparationPolicy {
            task_id,
            execution_id,
            working_dir: working_dir.clone(),
            supports_deferred_repositories,
            eager,
            deferred,
            deferred_hooks,
        };
        policy.validate()?;
        self.preparation_policy = Some(policy);
        Ok(())
    }

    /// Compares only the checkouts and commands that standby preparation runs, because a run checks
    /// out its deferred repositories itself.
    pub fn same_preparation(&self, other: &Self) -> bool {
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

pub fn validate_repository_preparation_overrides(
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
pub fn merge_repos_deduped(
    environment_repos: Vec<SourceRepo>,
    additional_repos: Vec<SourceRepo>,
) -> Result<Vec<SourceRepo>, PrepareEnvironmentError> {
    let mut seen = HashSet::new();
    let mut names = HashMap::<String, (String, Option<CodeForge>)>::new();
    let mut merged = Vec::with_capacity(environment_repos.len() + additional_repos.len());

    for repo in environment_repos.into_iter().chain(additional_repos) {
        let forge = repo.code_forge;
        let key = (forge, repo.owner.to_lowercase(), repo.repo.to_lowercase());
        if !seen.insert(key) {
            continue;
        }

        if let Some((owner, existing_forge)) =
            names.insert(repo.repo.to_lowercase(), (repo.owner.clone(), forge))
            && (!owner.eq_ignore_ascii_case(&repo.owner) || existing_forge != forge)
        {
            return Err(PrepareEnvironmentError::CloneDirectoryCollision {
                repo_name: repo.repo,
                first_owner: owner,
                second_owner: repo.owner,
            });
        }

        merged.push(repo);
    }

    Ok(merged)
}

/// Environment variable carrying the authenticated remote URL of a Factory's
/// definition repository. Dispatch attaches it only to runs that execute as a
/// Factory agent whose Factory definition lives in a Warp-managed repository.
pub const FACTORY_REPO_CLONE_URL_ENV_VAR: &str = "WARP_FACTORY_REPO_CLONE_URL";

/// Environment variable carrying the directory, relative to the working
/// directory, that the Factory definition repository is cloned into.
pub const FACTORY_REPO_DIR_ENV_VAR: &str = "WARP_FACTORY_REPO_DIR";

/// Prepends the setup command that clones a Factory's definition repository
/// when the dispatch attached the clone variables to this run, so the checkout
/// exists before user-declared setup commands run. `checkout_sha` additionally
/// moves the clone to that commit.
pub fn prepend_factory_definition_clone(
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
pub fn prepend_factory_definition_clone_for_values(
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

pub fn repository_forge_for_repo(repo: &SourceRepo) -> Option<RepositoryForge> {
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
) -> Result<(RepositoryForge, String, String), PrepareEnvironmentError> {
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
    Ok((forge, repo.owner.to_lowercase(), repo.repo.to_lowercase()))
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
pub struct RepositoryCloneRequest {
    pub remote: SourceRepo,
    pub checkout_name: String,
    pub checkout: Option<RepositoryHeadRef>,
    pub remove_origin: bool,
    pub fetch_branch_only: bool,
    pub expected_sha: Option<String>,
}

pub fn repository_clone_requests(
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
                Some(identity) => SourceRepo::new(
                    code_forge_for_repository_forge(identity.code_forge),
                    identity.repo_owner.clone(),
                    identity.repo_name.clone(),
                ),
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

pub fn build_checkout_helper_command(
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
pub fn read_checkout_report(path: &Path, request_count: usize) -> Option<CheckoutReport> {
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
        identity.credentials.retain(|credential| {
            matches!(
                credential.host.as_str(),
                "github.com" | "gitlab.com" | "dev.azure.com"
            )
        });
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
pub fn reported_resolved_heads(report: &CheckoutReport, batch: &CheckoutBatch) -> ResolvedHeads {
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
pub fn log_checkout_timing(report: &CheckoutReport, batch: &CheckoutBatch) {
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
pub fn checkout_requests_batch(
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
                        code_forge,
                        repo_owner: request.remote.owner.clone(),
                        repo_name: request.remote.repo.clone(),
                    },
                    checkout_name: request.checkout_name.clone(),
                    head: request.checkout.clone(),
                    fetch_branch_only: request.fetch_branch_only,
                    expected_sha: request.expected_sha.clone(),
                    remove_origin: false,
                    reuse_objects_from: None,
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

pub struct CheckoutHelperResult {
    pub command_result: ExecutedCommand,
    pub report: Option<CheckoutReport>,
}

pub async fn await_checkout_helper<T>(
    operation: impl Future<Output = Result<T, PrepareEnvironmentError>>,
    deadline: impl Future,
) -> Result<T, PrepareEnvironmentError> {
    await_checkout_helper_with_error(operation, deadline).await
}

pub async fn await_checkout_helper_with_error<T, E>(
    operation: impl Future<Output = Result<T, PrepareEnvironmentError<E>>>,
    deadline: impl Future,
) -> Result<T, PrepareEnvironmentError<E>> {
    match select(Box::pin(operation), Box::pin(deadline)).await {
        Either::Left((result, _)) => result,
        Either::Right((_, _)) => Err(PrepareEnvironmentError::CheckoutHelperTimedOut {
            timeout_seconds: CHECKOUT_HELPER_TIMEOUT.as_secs(),
        }),
    }
}

pub async fn checkout_with_clone_retry<Execute, Execution>(
    batch: &CheckoutBatch,
    execute: Execute,
    delay: impl Future<Output = ()>,
) -> Result<CheckoutHelperResult, PrepareEnvironmentError>
where
    Execute: FnMut(CheckoutBatch) -> Execution,
    Execution: Future<Output = Result<CheckoutHelperResult, PrepareEnvironmentError>>,
{
    checkout_with_clone_retry_with_error(batch, execute, delay).await
}

pub async fn checkout_with_clone_retry_with_error<Execute, Execution, E>(
    batch: &CheckoutBatch,
    mut execute: Execute,
    delay: impl Future<Output = ()>,
) -> Result<CheckoutHelperResult, PrepareEnvironmentError<E>>
where
    Execute: FnMut(CheckoutBatch) -> Execution,
    Execution: Future<Output = Result<CheckoutHelperResult, PrepareEnvironmentError<E>>>,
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
pub fn checkout_failure_error(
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
pub struct ExecutedCommand {
    pub exit_code: ExitCode,
    pub block_id: BlockId,
}

pub fn single_repo_name(repos: &[SourceRepo]) -> Option<String> {
    if repos.len() != 1 {
        return None;
    }
    Some(repos[0].repo.clone())
}
#[cfg(test)]
#[path = "environment_tests.rs"]
mod tests;
