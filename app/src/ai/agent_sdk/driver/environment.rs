use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use ai::index::full_source_code_embedding::manager::{
    CodebaseIndexManager, CodebaseIndexManagerEvent,
};
use cloud_object_models::{CodeForge, SourceRepo};
use futures::channel::oneshot;
use futures::future::{Either, join_all, select};
use repo_metadata::repositories::{DetectedRepositories, RepoDetectionSource};
use warp_agent_sdk_env::environment::{
    CHECKOUT_HELPER_TIMEOUT, CLONE_FAILURE_OUTPUT_TRUNCATION_MARKER, CLONE_RETRY_DELAY,
    CODEBASE_INDEX_SYNC_TIMEOUT, CheckoutHelperResult, DeferredHookCandidate, EnvironmentSnapshot,
    ExecutedCommand, SETUP_COMMAND_CWD_RESET_TIMEOUT, SETUP_COMMAND_TIMEOUT,
    SKILL_SOURCE_CHECKOUT_TIMEOUT, TerminalErrorExt, await_checkout_helper_with_error,
    await_setup_phase_with_error, build_checkout_helper_command, checkout_failure_error,
    checkout_requests_batch, checkout_with_clone_retry_with_error as checkout_with_clone_retry,
    environment_snapshot, log_checkout_timing, read_checkout_report, reported_resolved_heads,
    repository_clone_requests, setup_command_failure, single_repo_name,
};
pub(crate) use warp_agent_sdk_env::environment::{
    FACTORY_REPO_CLONE_URL_ENV_VAR, FACTORY_REPO_DIR_ENV_VAR, RepositoryCloneRequest,
    ResolvedRepository, SetupCommandPhase, ShellCommandKind, WorkspaceConfiguration,
    merge_repos_deduped, prepend_factory_definition_clone,
    prepend_factory_definition_clone_for_values,
};
use warp_completer::completer::CommandExitStatus;
use warp_core::command::ExitCode;
use warp_core::{safe_info, safe_warn};
use warp_terminal::model::BlockId;
use warp_terminal::shell::ShellType;
use warpui::r#async::{FutureExt, Timer};
use warpui::{ModelContext, ModelSpawner, SingletonEntity};

#[cfg(feature = "local_fs")]
use super::cache_setup;
use super::environment_checkout_protocol::{CheckoutBatch, CheckoutReport};
use super::terminal::TerminalDriver;
use super::{AgentDriverError, Harness, failure_output, git_credentials};
use crate::ai::agent_sdk::environment_snapshot::EnvironmentSnapshotReporter;
use crate::ai::agent_sdk::setup_observability::{SetupClientEventReporter, SetupStep};
use crate::server::telemetry::secret_redaction::redact_secrets_in_string;

pub(crate) type PrepareEnvironmentError =
    warp_agent_sdk_env::environment::PrepareEnvironmentError<AgentDriverError>;

fn map_pure_env_err(
    error: warp_agent_sdk_env::environment::PrepareEnvironmentError,
) -> PrepareEnvironmentError {
    error.map_terminal_error(|_| AgentDriverError::InvalidRuntimeState)
}

impl TerminalErrorExt for AgentDriverError {
    fn into_setup_command_exited_shell(self) -> Result<String, Self> {
        match self {
            AgentDriverError::SetupCommandExitedShell { command } => Ok(command),
            other => Err(other),
        }
    }
}

pub(crate) fn deferred_hook_candidates<'a>(
    hooks: &'a [super::hooks::ConfiguredHookSource],
) -> Vec<DeferredHookCandidate<'a>> {
    hooks
        .iter()
        .filter(|source| source.allow_deferred)
        .filter_map(|source| match &source.location {
            super::hooks::ConfiguredHookLocation::Repository { repo, path } => {
                Some(DeferredHookCandidate {
                    repo,
                    path,
                    format: source.format,
                    strict: source.policy.strict,
                })
            }
            super::hooks::ConfiguredHookLocation::Worker { .. } => None,
        })
        .collect()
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
                let initial_directory = await_setup_phase_with_error(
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
                    let command_result = await_setup_phase_with_error(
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
                        return Err(map_pure_env_err(setup_command_failure(
                            command_for_error,
                            output,
                        )));
                    }
                    let reset_result = await_setup_phase_with_error(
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
        let clone_requests = workspace.clone_requests().to_vec();
        let source_repos = workspace.source_repos;
        let setup_commands = workspace.setup_commands;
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
            request.remote.code_forge.map(CodeForge::host).unwrap_or(""),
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
    let batch = checkout_requests_batch(&selected, working_dir).map_err(map_pure_env_err)?;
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
        &repository_clone_requests(repos, &[], false).map_err(map_pure_env_err)?,
        working_dir,
        spawner,
        false,
    )
    .await
    .map(|_| ())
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
    let result = await_checkout_helper_with_error(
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

/// deadline is interrupted, so the session is free for the run.
pub(super) fn checkout_skill_sources(
    batch: CheckoutBatch,
    ctx: &mut ModelContext<TerminalDriver>,
) -> impl Future<Output = Option<CheckoutReport>> + use<> {
    let spawner = ctx.spawner();
    // The execution preparation policy covers only the run's own repositories, so skill sources
    // check out under legacy preparation instead. Credentials are unchanged.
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
    let batch = checkout_requests_batch(repos, working_dir).map_err(map_pure_env_err)?;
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
        return Err(map_pure_env_err(checkout_failure_error(
            repos,
            report.take(),
            fallback_output,
        )));
    }
    let resolved_heads = report
        .as_ref()
        .map(|report| reported_resolved_heads(report, &batch))
        .unwrap_or_default();
    Ok(environment_snapshot(repos, working_dir, &resolved_heads))
}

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
