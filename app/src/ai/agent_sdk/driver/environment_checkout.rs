use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::time::Duration;
use std::{fmt, io};

use anyhow::anyhow;
use async_compat::Compat;
use build_cache::RepoCacheKey;
use build_cache::metadata::CacheUsage;
use cloud_object_models::{CodeForge, SourceRepo};
use command::Stdio;
use command::r#async::Command;
use futures::{AsyncWriteExt as _, StreamExt as _, stream};
use instant::Instant;
use tokio::fs;
use tokio::io::{AsyncRead, AsyncReadExt as _};
use tracing::Instrument as _;
use tracing_opentelemetry::OpenTelemetrySpanExt as _;
use warp_cli::agent::{RepositoryForge, RepositoryHeadRef};
use warp_cli::environment_checkout::EnvironmentCheckoutArgs;
use warp_features::FeatureFlag;

use super::environment_checkout_protocol::{
    CheckoutBatch, CheckoutFailureKind, CheckoutOutcome, CheckoutReport, CheckoutRequest,
    CloneFailureCredentialIdentity, CloneFailureIdentityDiagnostics, is_valid_git_object_id,
    parse_resolved_head_sha, sanitize_git_author_name, sanitize_git_credential_username,
};
use super::environment_preparation::{
    CheckoutMarker, DeferredHookSpec, ResolvedPreparation, write_checkout_marker,
};
use super::git_credentials::READ_ONLY_CREDENTIAL_HELPER;
use super::{cache_setup, failure_output};

const CHECKOUT_WORKERS: usize = 4;
const CAPTURE_BYTES: usize = 64 * 1024;
const OUTPUT_TRUNCATION_MARKER: &str = "\n… git output truncated …\n";
const MIRRORS_DIRECTORY: &str = "git-mirrors";
#[cfg(any(target_os = "linux", target_os = "macos"))]
const MIRRORS_VERSION: &str = "v2";
const MIRROR_PACK_LIMIT: usize = 20;
const IDENTITY_QUERY_TIMEOUT: Duration = Duration::from_secs(2);
const HEAD_CAPTURE_TIMEOUT: Duration = Duration::from_secs(2);
const WORKSPACE_REUSE_TIMEOUT: Duration = Duration::from_secs(4);
const PUBLIC_FETCH_TIMEOUT: Duration = Duration::from_secs(35);

/// Runs the environment checkout command to completion.
pub(crate) fn run(args: &EnvironmentCheckoutArgs) -> anyhow::Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| sanitized_error("could not start checkout runtime", error))?;
    let span = tracing::info_span!(
        "environment_checkout",
        tags.cloud_agent = true,
        remove_origins_only = args.remove_origins_only,
        result_ok = tracing::field::Empty,
        err = tracing::field::Empty,
    );
    let _ = span.set_parent(opentelemetry::Context::current());
    let result = runtime.block_on(run_async(args).instrument(span.clone()));
    span.record("result_ok", result.is_ok());
    if let Err(err) = &result {
        span.record("err", tracing::field::debug(err));
    }
    result
}

/// Returns a redacted label naming the request's repository and checkout directory for logs.
fn repository_label(request: &CheckoutRequest) -> String {
    let repo = source_repo(request);
    failure_output::prepare_failure_output(
        &format!(
            "{}/{}/{} (checkout {})",
            repo.host(),
            repo.owner,
            repo.repo,
            request.checkout_name
        ),
        OUTPUT_TRUNCATION_MARKER,
    )
}

/// Removes the `origin` remote configuration from an existing checkout, leaving its refs intact.
async fn remove_origin(target: &Path, git: &mut Git) -> Result<(), ()> {
    if !fs::symlink_metadata(target)
        .await
        .map_err(|error| git.record_error("could not inspect origin cleanup target", error))?
        .is_dir()
    {
        git.record("origin cleanup target is not a repository directory");
        return Err(());
    }

    let remotes = git.run("remote list", target, &["remote"]).await?;
    if remotes.lines().any(|remote| remote == "origin") {
        // Removing the remote itself can collide on case-insensitive tracking-ref lock paths.
        git.run(
            "origin remote removal",
            target,
            &["config", "--local", "--remove-section", "remote.origin"],
        )
        .await?;
    }
    Ok(())
}

fn head_kind(head: Option<&RepositoryHeadRef>) -> &'static str {
    match head {
        Some(RepositoryHeadRef::Branch(_)) => "branch",
        Some(RepositoryHeadRef::CommitSha(_)) => "commit",
        None => "default",
    }
}

/// Performs the checkout batch described by `args`, writing one report describing the state,
/// timing, diagnostics and - for successful checkouts - the resolved `HEAD` of every request.
async fn run_async(args: &EnvironmentCheckoutArgs) -> anyhow::Result<()> {
    let bytes = fs::read(&args.requests_file)
        .await
        .map_err(|error| sanitized_error("could not read environment checkout requests", error))?;
    let mut batch = CheckoutBatch::parse(&bytes)
        .map_err(|error| sanitized_error("could not parse environment checkout requests", error))?;
    if batch
        .repositories
        .iter()
        .any(|request| request.anonymous_public)
        && (!args.legacy_preparation || args.remove_origins_only)
    {
        return Err(anyhow!(
            "anonymous checkout requires skill source preparation"
        ));
    }
    let preparation = if !args.legacy_preparation {
        super::environment_preparation::resolve_from_environment(
            &mut batch,
            args.fail_if_target_exists,
            args.remove_origins_only,
        )
        .map_err(|error| sanitized_error("execution repository preparation rejected", error))?
    } else {
        None
    };
    if batch
        .repositories
        .iter()
        .any(|request| request.reuse_objects_from.is_some())
        && (!args.legacy_preparation || args.remove_origins_only)
    {
        return Err(anyhow!("workspace object reuse requires a legacy checkout"));
    }
    if batch
        .repositories
        .iter()
        .any(|request| !request.sparse_paths.is_empty())
        && (!args.legacy_preparation || args.remove_origins_only)
    {
        return Err(anyhow!("sparse checkout requires a legacy checkout"));
    }
    let mirror_root = (!args.remove_origins_only)
        .then(optional_mirror_root)
        .flatten();
    let mut outcomes = checkout_batch_with_preparation(
        &batch,
        mirror_root.as_deref(),
        args.remove_origins_only,
        args.fail_if_target_exists,
        preparation.as_ref(),
        args.managed_azure_devops_credentials,
    )
    .await?;
    let failed = outcomes.iter().any(|outcome| outcome.failure.is_some());
    let identity_diagnostics = if !args.remove_origins_only
        && outcomes.iter().any(|outcome| {
            outcome.failure.is_some() && !batch.repositories[outcome.request_index].anonymous_public
        }) {
        Some(
            collect_failure_identity(&batch, &outcomes, args.managed_azure_devops_credentials)
                .await,
        )
    } else {
        None
    };
    if !args.remove_origins_only {
        resolve_heads(&batch, &mut outcomes).await;
    }
    let bytes = serde_json::to_vec(&CheckoutReport {
        requests: batch.repositories.clone(),
        outcomes,
        identity_diagnostics,
    })?;
    fs::write(&args.report_file, bytes)
        .await
        .map_err(|error| sanitized_error("could not write environment checkout report", error))?;
    if failed {
        Err(anyhow!("structured repository checkout failed"))
    } else {
        Ok(())
    }
}

fn sanitized_error(context: &str, error: impl fmt::Display) -> anyhow::Error {
    // JSON errors can echo untrusted values, so do not retain an unredacted error source.
    anyhow!(
        "{}",
        failure_output::prepare_failure_output(
            &format!("{context}: {error:#}"),
            OUTPUT_TRUNCATION_MARKER
        )
    )
}

/// Resolves missing checkout HEADs with bounded concurrency and a per-checkout timeout.
async fn resolve_heads(batch: &CheckoutBatch, outcomes: &mut [CheckoutOutcome]) {
    let mut capture = stream::iter(
        outcomes
            .iter_mut()
            .filter(|outcome| outcome.failure.is_none())
            .filter(|outcome| outcome.resolved_head.is_none())
            .filter_map(|outcome| {
                batch
                    .repositories
                    .get(outcome.request_index)
                    .map(|request| (request, outcome))
            })
            .map(|(request, outcome)| {
                let span = tracing::info_span!(
                    "resolve_head",
                    tags.cloud_agent = true,
                    repo = %repository_label(request),
                    result_ok = tracing::field::Empty,
                    err = tracing::field::Empty,
                );
                async move {
                    async {
                        let mut git = Git::default();
                        let head = tokio::time::timeout(
                            HEAD_CAPTURE_TIMEOUT,
                            git.run(
                                "HEAD resolution",
                                &batch.working_dir.join(&request.checkout_name),
                                &["rev-parse", "--verify", "HEAD"],
                            ),
                        )
                        .await;
                        let Ok(head) = head else {
                            tracing::Span::current().record("err", "HEAD resolution timed out");
                            log::warn!(
                                "Repository {}: timed out capturing resolved HEAD",
                                repository_label(request)
                            );
                            return;
                        };
                        outcome.resolved_head =
                            head.ok().and_then(|head| parse_resolved_head_sha(&head));
                        if outcome.resolved_head.is_none() {
                            tracing::Span::current().record("err", "could not resolve HEAD");
                        }
                        match &outcome.resolved_head {
                            Some(head) => log::info!(
                                "Repository {}: resolved HEAD {head}",
                                repository_label(request)
                            ),
                            None => log::warn!(
                                "Repository {}: could not resolve HEAD\n{}",
                                repository_label(request),
                                git.diagnostics
                            ),
                        }
                    }
                    .instrument(span.clone())
                    .await;
                    span.record("result_ok", outcome.resolved_head.is_some());
                }
            }),
    )
    .buffer_unordered(CHECKOUT_WORKERS);
    while capture.next().await.is_some() {}
}

/// Runs `git` with an optional stdin `input` and returns its stdout, or `None` if it fails,
/// produces truncated output, or exceeds `IDENTITY_QUERY_TIMEOUT`.
#[tracing::instrument(skip_all, fields(tags.cloud_agent = true))]
async fn identity_query(
    git: &Git,
    cwd: &Path,
    args: &[&str],
    input: Option<&str>,
) -> Option<String> {
    tokio::time::timeout(IDENTITY_QUERY_TIMEOUT, async {
        let mut child = git
            .command(cwd)
            .args(args)
            .stdin(if input.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .ok()?;
        if let Some(input) = input {
            let mut stdin = child.stdin.take()?;
            stdin.write_all(input.as_bytes()).await.ok()?;
            // Dropping Windows subprocess stdin without flushing can discard the buffered query.
            stdin.flush().await.ok()?;
        }
        let stdout = child.stdout.take()?;
        let (output, status) = tokio::join!(capture(Compat::new(stdout)), child.status());
        let (stdout, truncated) = output.ok()?;
        (status.ok()?.success() && !truncated).then_some(stdout)
    })
    .await
    .ok()
    .flatten()
}

/// Extracts a sanitized username from a complete `git credential fill` result.
fn git_credential_username(stdout: &str) -> Option<String> {
    let mut usernames = stdout
        .lines()
        .filter_map(|line| line.strip_prefix("username="));
    let username = usernames.next()?;
    let mut passwords = stdout
        .lines()
        .filter_map(|line| line.strip_prefix("password="));
    let password = passwords.next()?;
    if usernames.next().is_some()
        || passwords.next().is_some()
        || password.is_empty()
        || username.trim() == password
    {
        return None;
    }
    sanitize_git_credential_username(username)
}

/// Collects the git author and credential usernames for the repositories that failed checkout.
async fn collect_failure_identity(
    batch: &CheckoutBatch,
    outcomes: &[CheckoutOutcome],
    managed_azure_devops_credentials: bool,
) -> CloneFailureIdentityDiagnostics {
    let failed_requests = outcomes
        .iter()
        .filter(|outcome| outcome.failure.is_some())
        .filter_map(|outcome| batch.repositories.get(outcome.request_index))
        .filter(|request| !request.anonymous_public);
    let credentials = stream::iter(failed_requests.map(|request| async move {
        let repo = source_repo(request);
        let input = format!("url={}\n\n", repo.https_clone_url());
        let git = Git::for_checkout(request, managed_azure_devops_credentials);
        let username = identity_query(
            &git,
            &batch.working_dir,
            &["credential", "fill"],
            Some(&input),
        )
        .await
        .and_then(|stdout| git_credential_username(&stdout));
        CloneFailureCredentialIdentity {
            host: request.source.host().to_owned(),
            checkout_name: Some(failure_output::prepare_failure_output(
                &request.checkout_name,
                OUTPUT_TRUNCATION_MARKER,
            )),
            username,
        }
    }))
    .buffer_unordered(CHECKOUT_WORKERS)
    .take_until(tokio::time::sleep(IDENTITY_QUERY_TIMEOUT))
    .collect();
    let git = Git::default();
    let author = identity_query(
        &git,
        &batch.working_dir,
        &["config", "--get", "user.name"],
        None,
    );
    let (author, credentials) = tokio::join!(author, credentials);
    CloneFailureIdentityDiagnostics {
        author: author.and_then(|value| sanitize_git_author_name(&value)),
        credentials,
    }
}

/// Reports the git mirror directory as cache usage when it exists under `cache_root`.
pub(super) fn mirror_cache_usage(cache_root: &Path) -> Vec<CacheUsage> {
    if std::fs::symlink_metadata(cache_root.join(MIRRORS_DIRECTORY))
        .is_ok_and(|metadata| metadata.is_dir())
    {
        vec![CacheUsage {
            path: MIRRORS_DIRECTORY.into(),
            cache_framework: Some("git".to_owned()),
            mount_target: Vec::new(),
        }]
    } else {
        Vec::new()
    }
}

/// Returns the canonical, writable directory that holds the git mirrors, or `None` when mirror
/// caching is disabled or the directory is unusable.
fn optional_mirror_root() -> Option<PathBuf> {
    if !FeatureFlag::GitMirrorCache.is_enabled() {
        return None;
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let cache_root = cache_setup::enabled_cache_root()?;
        let prepare = || -> io::Result<PathBuf> {
            let mut root = cache_root;
            for directory in [MIRRORS_DIRECTORY, MIRRORS_VERSION] {
                root.push(directory);
                match std::fs::create_dir(&root) {
                    Ok(()) => (),
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
                    Err(error) => return Err(error),
                }
                if !std::fs::symlink_metadata(&root)?.is_dir() {
                    return Err(io::Error::other("mirror root is not a directory"));
                }
            }
            let _writability_probe = tempfile::NamedTempFile::new_in(&root)?;
            std::fs::canonicalize(&root)
        };
        match prepare() {
            Ok(root) => Some(root),
            Err(error) => {
                log::warn!("{}", sanitized_error("Git mirror cache unavailable", error));
                None
            }
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        None
    }
}

/// Converts the request's source identity into a [`SourceRepo`].
fn source_repo(request: &CheckoutRequest) -> SourceRepo {
    let forge = match request.source.code_forge {
        RepositoryForge::GitHub => CodeForge::GitHub,
        RepositoryForge::GitLab => CodeForge::GitLab,
        RepositoryForge::AzureDevOps => CodeForge::AzureDevOps,
    };
    let mut repo = SourceRepo::new(
        forge,
        request.source.repo_owner.clone(),
        request.source.repo_name.clone(),
    );
    repo.git_host = request.source.git_host.clone();
    repo.code_forge_instance_uid = request.source.code_forge_instance_uid.clone();
    repo
}

/// Returns the cache key that identifies the mirror for the request's source repository.
fn mirror_key(request: &CheckoutRequest) -> RepoCacheKey {
    let repo = source_repo(request);
    RepoCacheKey::derive(&cache_setup::repository_cache_identity(&repo))
}

/// Runs every request in the batch, returning one outcome per request in order. Requests that
/// share a mirror run one after another, and at most `CHECKOUT_WORKERS` groups run concurrently.
#[cfg(test)]
async fn checkout_batch(
    batch: &CheckoutBatch,
    mirror_root: Option<&Path>,
    remove_origins_only: bool,
    fail_if_target_exists: bool,
) -> anyhow::Result<Vec<CheckoutOutcome>> {
    checkout_batch_with_preparation(
        batch,
        mirror_root,
        remove_origins_only,
        fail_if_target_exists,
        None,
        false,
    )
    .await
}

#[tracing::instrument(skip_all, fields(
    tags.cloud_agent = true,
    repository_count = batch.repositories.len(),
    cache_enabled = mirror_root.is_some(),
    remove_origins_only,
))]
async fn checkout_batch_with_preparation(
    batch: &CheckoutBatch,
    mirror_root: Option<&Path>,
    remove_origins_only: bool,
    fail_if_target_exists: bool,
    preparation: Option<&ResolvedPreparation>,
    managed_azure_devops_credentials: bool,
) -> anyhow::Result<Vec<CheckoutOutcome>> {
    batch.validate().map_err(|error| anyhow!(error))?;
    let mut groups = HashMap::<_, Vec<_>>::new();
    for (index, request) in batch.repositories.iter().enumerate() {
        groups
            .entry((
                mirror_key(request),
                request.anonymous_public.then_some(index),
            ))
            .or_default()
            .push((index, request));
    }
    let mut outcomes = vec![None; batch.repositories.len()];
    let mut completed = stream::iter(groups.into_values().map(|requests| async move {
        let mut outcomes = Vec::new();
        let mut refreshed_mirror = None;
        for (index, request) in requests {
            let label = repository_label(request);
            log::info!("Repository {label}: starting checkout");
            let started = Instant::now();
            let mut git = Git::for_checkout(request, managed_azure_devops_credentials);
            let mut resolved_head = None;
            let span = tracing::info_span!(
                "repository_checkout",
                tags.cloud_agent = true,
                repo = %label,
                fetch_branch_only = request.fetch_branch_only,
                sparse = !request.sparse_paths.is_empty(),
                result_ok = tracing::field::Empty,
                err = tracing::field::Empty,
            );
            let result = async {
                if remove_origins_only {
                    remove_origin(&batch.working_dir.join(&request.checkout_name), &mut git)
                        .await
                        .map_err(|_| CheckoutFailureKind::RemoveOrigin)
                } else {
                    checkout(
                        request,
                        &batch.working_dir,
                        mirror_root,
                        fail_if_target_exists,
                        &mut refreshed_mirror,
                        &mut git,
                    )
                    .await?;
                    if request.expected_sha.is_some() || fail_if_target_exists {
                        let head = tokio::time::timeout(
                            HEAD_CAPTURE_TIMEOUT,
                            git.run(
                                "HEAD verification",
                                &batch.working_dir.join(&request.checkout_name),
                                &["rev-parse", "--verify", "HEAD"],
                            ),
                        )
                        .await
                        .map_err(|_| CheckoutFailureKind::VerifyHead)?
                        .map_err(|_| CheckoutFailureKind::VerifyHead)?;
                        resolved_head = parse_resolved_head_sha(&head);
                        if resolved_head.is_none()
                            || request
                                .expected_sha
                                .as_ref()
                                .is_some_and(|expected| resolved_head.as_ref() != Some(expected))
                        {
                            git.record("resolved HEAD does not match expected SHA");
                            return Err(CheckoutFailureKind::VerifyHead);
                        }
                    }
                    if request.remove_origin {
                        remove_origin(&batch.working_dir.join(&request.checkout_name), &mut git)
                            .await
                            .map_err(|_| CheckoutFailureKind::RemoveOrigin)?;
                    }
                    if let Some(prep) = preparation
                        && let Some(logical_source) = prep
                            .logical_sources
                            .get(index)
                            .and_then(|source| source.as_ref())
                    {
                        let target = batch.working_dir.join(&request.checkout_name);
                        if let Some(authors) = &prep.policy.deferred_git_identities {
                            let (name, email) = authors
                                .get(request.source.host())
                                .ok_or(CheckoutFailureKind::Checkout)?;
                            for (key, value) in [("user.name", name), ("user.email", email)] {
                                if git.run("checkout author", &target, &["config", "--local", key, value]).await.is_err() {
                                    rollback_checkout_target(
                                        &target,
                                        "could not remove checkout after author configuration failure",
                                        &mut git,
                                    ).await?;
                                    return Err(CheckoutFailureKind::Checkout);
                                }
                            }
                        }
                        let matching_specs = prep
                            .policy
                            .deferred_hooks
                            .iter()
                            .filter(|spec| spec.repo.identity() == logical_source.identity())
                            .collect::<Vec<_>>();
                        if !matching_specs.is_empty() {
                            if let Err(error) =
                                validate_strict_deferred_hooks(&target, &matching_specs)
                            {
                                git.record(&error);
                                rollback_checkout_target(
                                    &target,
                                    "could not remove checkout after hook validation failure",
                                    &mut git,
                                )
                                .await?;
                                return Err(CheckoutFailureKind::HookValidation);
                            }
                            let marker = CheckoutMarker {
                                repo: logical_source.clone(),
                                checkout_path: target.clone(),
                            };
                            if let Err(error) = write_checkout_marker(&prep.checkouts_dir, &marker)
                            {
                                git.record_error(
                                    "could not record deferred hook checkout marker",
                                    error,
                                );
                                rollback_checkout_target(
                                    &target,
                                    "could not remove checkout after marker failure",
                                    &mut git,
                                )
                                .await?;
                                return Err(CheckoutFailureKind::HookValidation);
                            }
                        }
                    }
                    Ok(())
                }
            }
            .instrument(span.clone())
            .await;
            span.record("result_ok", result.is_ok());
            if let Err(err) = &result {
                span.record("err", tracing::field::debug(err));
            }
            drop(span);
            let duration = started.elapsed();
            log::info!(
                "Repository {label}: {} after {duration:.1?}",
                if result.is_ok() { "finished" } else { "failed" }
            );
            outcomes.push(CheckoutOutcome {
                request_index: index,
                failure: result.err(),
                diagnostics: git.diagnostics,
                duration_ms: u64::try_from(duration.as_millis()).unwrap_or(u64::MAX),
                resolved_head,
            });
        }
        outcomes
    }))
    .buffer_unordered(CHECKOUT_WORKERS);
    while let Some(group) = completed.next().await {
        for outcome in group {
            let index = outcome.request_index;
            outcomes[index] = Some(outcome);
        }
    }
    let outcomes = outcomes
        .into_iter()
        .map(|outcome| outcome.expect("checkout worker outcome"))
        .collect::<Vec<_>>();
    for outcome in &outcomes {
        if outcome.failure.is_some() {
            log::error!(
                "Repository {} diagnostics:\n{}",
                repository_label(&batch.repositories[outcome.request_index]),
                outcome.diagnostics
            );
        }
    }
    Ok(outcomes)
}

/// Removes a freshly created checkout directory during rollback.
async fn rollback_checkout_target(
    target: &Path,
    context: &str,
    git: &mut Git,
) -> Result<(), CheckoutFailureKind> {
    if let Err(error) = fs::remove_dir_all(target).await
        && error.kind() != io::ErrorKind::NotFound
    {
        git.record_error(context, error);
        return Err(CheckoutFailureKind::RemoveTarget);
    }
    Ok(())
}

/// Validates every `strict: true` deferred hook configuration in `specs` against the newly
/// cloned repository at `target`.
fn validate_strict_deferred_hooks(
    target: &Path,
    specs: &[&DeferredHookSpec],
) -> Result<(), String> {
    use ai::hooks::{
        ExplicitHookSource, HookDirectory, HookOnAsk, HookSourceKind, HookSourcePolicy,
        validate_explicit_source,
    };

    let mut errors = Vec::new();
    for spec in specs.iter().filter(|spec| spec.strict) {
        let relative =
            match crate::ai::agent_sdk::execution_config::hook_repository_path(&spec.path) {
                Ok(relative) => relative,
                Err(error) => {
                    errors.push(format!("{}: {error:#}", spec.path));
                    continue;
                }
            };
        let directory = HookDirectory::Repository {
            directory: target.join(relative),
            root: target.to_path_buf(),
        };
        let source = ExplicitHookSource::from_directory(
            spec.format,
            &directory,
            HookSourceKind::FactoryWide,
            HookSourcePolicy {
                strict: true,
                on_ask: HookOnAsk::Deny,
            },
        );
        if let Err(error) = validate_explicit_source(&source) {
            errors.push(format!("{}: {error}", spec.path));
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "strict deferred hook validation failed: {}",
            errors.join("; ")
        ))
    }
}

/// Git CLI wrapper that buffers diagnostic messages. Every request reports them in the checkout
/// report, so they are redacted and bounded in size.
#[derive(Default)]
struct Git {
    diagnostics: String,
    filter_ignored: bool,
    managed_azure_devops_credentials: bool,
    anonymous_public: bool,
}

impl Git {
    fn for_checkout(request: &CheckoutRequest, managed_azure_devops_credentials: bool) -> Self {
        Self {
            anonymous_public: request.anonymous_public,
            managed_azure_devops_credentials: managed_azure_devops_credentials
                && request.source.code_forge == RepositoryForge::AzureDevOps,
            ..Self::default()
        }
    }

    fn command(&self, cwd: &Path) -> Command {
        let mut command = Command::new("git");
        if self.anonymous_public {
            // Ignore inherited helpers, headers, URL rewrites, askpass, netrc and parent repositories.
            command
                .env_clear()
                .envs(
                    [
                        "PATH",
                        "SYSTEMROOT",
                        "TEMP",
                        "TMP",
                        "TMPDIR",
                        "SSL_CERT_FILE",
                        "SSL_CERT_DIR",
                        "GIT_SSL_CAINFO",
                        "GIT_SSL_CAPATH",
                    ]
                    .into_iter()
                    .filter_map(|key| std::env::var_os(key).map(|value| (key, value))),
                )
                .env("HOME", cwd.join(".git"))
                .env("GIT_CONFIG_GLOBAL", cwd.join(".git/empty-config"))
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_ALLOW_PROTOCOL", "https")
                .env("GIT_NO_REPLACE_OBJECTS", "1")
                .args([
                    "--git-dir=.git",
                    "--work-tree=.",
                    "-c",
                    "credential.helper=",
                    "-c",
                    "http.extraHeader=",
                    "-c",
                    "http.followRedirects=false",
                    "-c",
                    "fetch.fsckObjects=true",
                    "-c",
                    "init.templateDir=",
                ]);
        }
        command
            .current_dir(cwd)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GCM_INTERACTIVE", "never")
            .env_remove("WARP_CLOUD_AGENT_OTLP_TOKEN");
        if self.managed_azure_devops_credentials {
            // Git for Windows can enable path matching, but the managed store is host-wide.
            command.args([
                "-c",
                "credential.https://dev.azure.com.useHttpPath=false",
                "-c",
                "credential.https://dev.azure.com.helper=",
                "-c",
                &format!("credential.https://dev.azure.com.helper={READ_ONLY_CREDENTIAL_HELPER}"),
            ]);
        }
        command
    }

    /// Runs `git` in `cwd` and returns its stdout on success. What git reports, and any failure,
    /// is kept in the diagnostics for later reporting, described by `operation`.
    async fn run(&mut self, operation: &str, cwd: &Path, args: &[&str]) -> Result<String, ()> {
        self.run_with_env(operation, cwd, args, &[]).await
    }

    async fn fetch_ref(
        &mut self,
        operation: &str,
        target: &Path,
        remote: &str,
        revision: &str,
    ) -> Result<(), CheckoutFailureKind> {
        if !self.anonymous_public {
            return self
                .run(
                    operation,
                    target,
                    &["fetch", "--filter=blob:none", remote, revision],
                )
                .await
                .map(|_| ())
                .map_err(|_| CheckoutFailureKind::Checkout);
        }
        // A URL-only checkout cannot lazily fetch missing blobs from a promisor remote.
        let args = [
            "fetch",
            "--depth=1",
            "--no-tags",
            "--no-recurse-submodules",
            "--no-auto-maintenance",
            "--",
            remote,
            revision,
        ];
        tokio::time::timeout(PUBLIC_FETCH_TIMEOUT, self.run(operation, target, &args))
            .await
            .map_err(|_| CheckoutFailureKind::Clone)?
            .map(|_| ())
            .map_err(|_| CheckoutFailureKind::Clone)
    }

    /// Like [`Git::run`], with additional environment variables set for the process.
    #[tracing::instrument(skip_all, fields(
        tags.cloud_agent = true,
        operation = operation,
        result_ok = tracing::field::Empty,
    ))]
    async fn run_with_env(
        &mut self,
        operation: &str,
        cwd: &Path,
        args: &[&str],
        env: &[(&str, &OsStr)],
    ) -> Result<String, ()> {
        let result = async {
            let child = self
                .command(cwd)
                .envs(env.iter().copied())
                .env_remove("WARP_CLOUD_AGENT_OTLP_TOKEN")
                .args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn();
            let mut child = child.map_err(|error| {
                self.record_error(&format!("could not start Git {operation}"), error)
            })?;
            let stdout = child.stdout.take().expect("Git stdout pipe");
            let stderr = child.stderr.take().expect("Git stderr pipe");
            let (stdout, stderr, status) = tokio::join!(
                capture(Compat::new(stdout)),
                capture(Compat::new(stderr)),
                child.status(),
            );
            let stdout = stdout.map_err(|error| {
                self.record_error(&format!("could not read Git {operation} stdout"), error)
            });
            let stderr = stderr.map_err(|error| {
                self.record_error(&format!("could not read Git {operation} stderr"), error)
            });
            let status = status.map_err(|error| {
                self.record_error(&format!("could not wait for Git {operation}"), error)
            });
            if !self.anonymous_public
                && let Ok((stderr, stderr_truncated)) = &stderr
            {
                if operation == "clone" {
                    self.filter_ignored = stderr.lines().any(|line| {
                        line == "warning: filtering not recognized by server, ignoring"
                    });
                }
                if *stderr_truncated {
                    self.record(OUTPUT_TRUNCATION_MARKER);
                }
                self.record(stderr);
            }
            let (Ok((stdout, truncated)), Ok(_), Ok(status)) = (stdout, stderr, status) else {
                return Err(());
            };
            if status.success() && !truncated {
                Ok(stdout)
            } else {
                if !self.anonymous_public {
                    self.record(&stdout);
                }
                if !status.success() {
                    self.record_error(&format!("Git {operation} failed"), status);
                }
                if truncated {
                    self.record(&format!(
                        "Git {operation} stdout exceeded the capture limit"
                    ));
                }
                Err(())
            }
        }
        .await;
        tracing::Span::current().record("result_ok", result.is_ok());
        result
    }

    /// Appends `output` to the diagnostics, keeping them redacted and bounded in size.
    fn record(&mut self, output: &str) {
        let combined = format!("{}\n{output}", self.diagnostics);
        self.diagnostics =
            failure_output::prepare_failure_output(&combined, OUTPUT_TRUNCATION_MARKER);
    }

    fn record_error(&mut self, context: &str, error: impl fmt::Display) {
        self.record(&format!("{context}: {error:#}"));
    }
}

/// Reads `reader` to the end, retaining only the tail of long output. The flag reports whether
/// any output was dropped.
async fn capture(mut reader: impl AsyncRead + Unpin) -> io::Result<(String, bool)> {
    let mut bytes = VecDeque::new();
    // Make sure not to store the capture buffer directly in the future's generated state
    // machine, as it's likely to end up on the stack.
    let mut buffer = vec![0; 8192];
    let mut truncated = false;
    let mut starts_on_line = true;
    loop {
        let count = reader.read(&mut buffer).await?;
        if count == 0 {
            break;
        }
        bytes.extend(&buffer[..count]);
        if bytes.len() > CAPTURE_BYTES {
            let excess = bytes.len() - CAPTURE_BYTES;
            starts_on_line = bytes[excess - 1] == b'\n';
            bytes.drain(..excess);
            truncated = true;
        }
    }
    let bytes = bytes.make_contiguous();
    let start = if truncated && !starts_on_line {
        bytes
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(bytes.len(), |index| index + 1)
    } else {
        0
    };
    Ok((
        String::from_utf8_lossy(&bytes[start..]).into_owned(),
        truncated,
    ))
}

/// Checks out one request into `working_dir`, refusing existing targets when requested.
/// New checkouts use the mirror when available, falling back to the network if that fails.
#[tracing::instrument(skip_all, fields(
    tags.cloud_agent = true,
    existing = tracing::field::Empty,
    cache_hit = tracing::field::Empty,
    cache_path = tracing::field::Empty,
))]
async fn checkout(
    request: &CheckoutRequest,
    working_dir: &Path,
    mirror_root: Option<&Path>,
    fail_if_target_exists: bool,
    refreshed_mirror: &mut Option<bool>,
    git: &mut Git,
) -> Result<(), CheckoutFailureKind> {
    let mut existing_field = false;
    let mut cache_hit = false;
    let mut cache_path = "direct";
    let result = async {
        let target = working_dir.join(&request.checkout_name);
        let metadata = fs::symlink_metadata(&target).await;
        existing_field = metadata.is_ok();
        let existing = match metadata {
            Ok(_) if fail_if_target_exists || request.anonymous_public => {
                git.record("checkout target already exists; choose an unused checkout name");
                return Err(CheckoutFailureKind::Clone);
            }
            Ok(metadata) if metadata.is_dir() => true,
            Ok(_) => {
                git.record("checkout target is not a repository directory");
                return Err(CheckoutFailureKind::Clone);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(error) => {
                git.record_error("could not inspect checkout target", error);
                return Err(CheckoutFailureKind::Clone);
            }
        };
        let url = source_repo(request).https_clone_url();
        if existing {
            return checkout_existing(request, &url, &target, git).await;
        }
        if let Some(workspace) = &request.reuse_objects_from {
            let mut reuse_git = Git::for_checkout(request, git.managed_azure_devops_credentials);
            if tokio::time::timeout(
                WORKSPACE_REUSE_TIMEOUT,
                checkout_from_workspace(
                    request.head.as_ref(),
                    &url,
                    workspace,
                    &target,
                    &request.sparse_paths,
                    &mut reuse_git,
                ),
            )
            .await
            .is_ok_and(|result| result.is_ok())
            {
                cache_hit = true;
                cache_path = "workspace_objects";
                return Ok(());
            }
        }
        let mirror = mirror_root
            .filter(|_| request.expected_sha.is_none() && !request.fetch_branch_only)
            .map(|root| root.join(mirror_key(request).as_str()));
        if let Some(mirror) = &mirror {
            cache_path = "cold_direct";
            if attempt_cached_checkout(request, &url, &target, mirror, refreshed_mirror, git)
                .await?
                == CachedCheckout::Built
            {
                cache_hit = true;
                cache_path = "warm_mirror";
                return Ok(());
            }
            if !git.diagnostics.is_empty() {
                log::info!(
                    "Repository {}: cache failure diagnostics:\n{}",
                    repository_label(request),
                    git.diagnostics
                );
            }
            git.diagnostics.clear();
        }
        fs::create_dir(&target).await.map_err(|error| {
            git.record_error("could not create checkout target", error);
            CheckoutFailureKind::Clone
        })?;
        let result = checkout_direct(request, &url, &target, git).await;
        if result == Err(CheckoutFailureKind::Clone)
            || (request.anonymous_public && result.is_err())
        {
            // A failed blob transfer can leave HEAD but no working tree. This target was created
            // by this attempt, so remove it before a retry can mistake it for an existing checkout.
            if let Err(error) = fs::remove_dir_all(&target).await
                && error.kind() != io::ErrorKind::NotFound
            {
                git.record_error("could not remove failed clone target", error);
                return Err(CheckoutFailureKind::RemoveTarget);
            }
        }
        if result.is_ok()
            && let Some(mirror) = &mirror
            // A direct SHA checkout only fetches that commit, not the upstream branch/tag refs.
            && !matches!(request.head, Some(RepositoryHeadRef::CommitSha(_)))
        {
            let mut seed_git = Git::default();
            if seed_mirror(mirror, &url, &target, !git.filter_ignored, &mut seed_git)
                .await
                .is_err()
            {
                log::warn!("Could not seed Git mirror: {}", seed_git.diagnostics);
            }
        }
        result
    }
    .await;
    tracing::Span::current().record("existing", existing_field);
    tracing::Span::current().record("cache_hit", cache_hit);
    tracing::Span::current().record("cache_path", cache_path);
    result
}

async fn workspace_objects(workspace: &Path) -> Option<PathBuf> {
    let git_dir = workspace.join(".git");
    let objects = git_dir.join("objects");
    for path in [workspace, &git_dir, &objects] {
        if !fs::symlink_metadata(path).await.ok()?.is_dir() {
            return None;
        }
    }
    let objects = dunce::canonicalize(objects).ok()?;
    let path = objects.clone();
    tokio::task::spawn_blocking(move || {
        for entry in walkdir::WalkDir::new(&path).follow_links(false) {
            let entry = entry.ok()?;
            if !(entry.file_type().is_dir() || entry.file_type().is_file()) {
                return None;
            }
        }
        for name in ["info/alternates", "info/http-alternates"] {
            if path.join(name).try_exists().ok()? {
                return None;
            }
        }
        Some(())
    })
    .await
    .ok()??;
    Some(objects)
}

struct AdvertisedRevision {
    sha: String,
    default_branch: Option<String>,
}

async fn advertised_revision(
    head: Option<&RepositoryHeadRef>,
    url: &str,
    cwd: &Path,
    git: &mut Git,
) -> Option<AdvertisedRevision> {
    let mut args = vec!["ls-remote", "--symref", "--", url];
    let named_refs = match head {
        Some(RepositoryHeadRef::Branch(name)) => Some([
            format!("refs/heads/{name}"),
            format!("refs/tags/{name}^{{}}"),
            format!("refs/tags/{name}"),
        ]),
        Some(RepositoryHeadRef::CommitSha(_)) | None => None,
    };
    if let Some(names) = &named_refs {
        args.extend(names.iter().map(String::as_str));
    } else if head.is_none() {
        args.push("HEAD");
    }
    let advertised = git.run("skill source ref lookup", cwd, &args).await.ok()?;
    let refs = advertised
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .filter(|(value, _)| is_valid_git_object_id(value))
        .map(|(value, name)| (name, value))
        .collect::<HashMap<_, _>>();
    let (sha, default_branch) = match head {
        Some(RepositoryHeadRef::Branch(_)) => {
            let sha = named_refs?
                .iter()
                .find_map(|name| refs.get(name.as_str()))?;
            (*sha, None)
        }
        // Unadvertised pins need the existing exact-SHA fetch to prove access to that commit.
        Some(RepositoryHeadRef::CommitSha(sha)) => {
            let advertised = refs.values().any(|value| *value == sha.as_str());
            (advertised.then_some(sha.as_str())?, None)
        }
        None => {
            let branch = advertised.lines().find_map(|line| {
                line.strip_prefix("ref: refs/heads/")
                    .and_then(|value| value.strip_suffix("\tHEAD"))
            })?;
            if branch.starts_with('-') {
                return None;
            }
            (*refs.get("HEAD")?, Some(branch.to_owned()))
        }
    };
    Some(AdvertisedRevision {
        sha: parse_resolved_head_sha(sha)?,
        default_branch,
    })
}

async fn configure_sparse_checkout(
    target: &Path,
    sparse_paths: &[String],
    git: &mut Git,
) -> Result<(), ()> {
    configure_sparse_checkout_with_env(target, sparse_paths, &[], git).await
}

async fn configure_sparse_checkout_with_env(
    target: &Path,
    sparse_paths: &[String],
    extra_env: &[(&str, &OsStr)],
    git: &mut Git,
) -> Result<(), ()> {
    if sparse_paths.is_empty() {
        return Ok(());
    }
    let mut args = vec!["sparse-checkout", "set", "--cone", "--"];
    args.extend(sparse_paths.iter().map(String::as_str));
    git.run_with_env("sparse checkout configuration", target, &args, extra_env)
        .await?;
    Ok(())
}

async fn checkout_from_workspace(
    head: Option<&RepositoryHeadRef>,
    url: &str,
    workspace: &Path,
    target: &Path,
    sparse_paths: &[String],
    git: &mut Git,
) -> Result<(), ()> {
    let objects = workspace_objects(workspace).await.ok_or(())?;
    let objects = objects
        .to_str()
        .filter(|path| !path.contains(['\r', '\n']))
        .ok_or(())?;
    let staging = tempfile::tempdir_in(target.parent().ok_or(())?).map_err(|_| ())?;
    let revision = advertised_revision(head, url, staging.path(), git)
        .await
        .ok_or(())?;
    let source = staging.path().join("source");
    let checkout = staging.path().join("checkout");
    fs::create_dir(&source).await.map_err(|_| ())?;
    fs::create_dir(&checkout).await.map_err(|_| ())?;
    let empty_config = staging.path().join("empty-config");
    let local_env = [
        ("GIT_ALLOW_PROTOCOL", OsStr::new("file")),
        ("GIT_CONFIG_GLOBAL", empty_config.as_os_str()),
        ("GIT_CONFIG_NOSYSTEM", OsStr::new("1")),
        ("GIT_NO_REPLACE_OBJECTS", OsStr::new("1")),
    ];
    let local_url = url::Url::from_file_path(&source).map_err(|_| ())?;

    // Read only workspace objects, never its refs or Git config. The receiving Git process
    // validates the transferred pack and the result does not retain the alternate.
    let sparse = !sparse_paths.is_empty();
    git.run_with_env(
        "init workspace object view",
        &source,
        &["init", "--bare", "--quiet", "--template="],
        &local_env,
    )
    .await?;
    if sparse {
        git.run_with_env(
            "enable workspace object filter",
            &source,
            &["config", "--local", "uploadpack.allowFilter", "true"],
            &local_env,
        )
        .await?;
    }
    fs::write(
        source.join("objects/info/alternates"),
        format!("{objects}\n"),
    )
    .await
    .map_err(|_| ())?;
    git.run_with_env(
        "select workspace commit",
        &source,
        &["update-ref", "refs/heads/skill-source", &revision.sha],
        &local_env,
    )
    .await?;
    git.run_with_env(
        "init skill source checkout",
        &checkout,
        &["init", "--quiet", "--template="],
        &local_env,
    )
    .await?;
    let mut fetch_args = vec![
        "-c",
        "fetch.fsckObjects=true",
        "fetch",
        "--depth=1",
        "--no-tags",
        "--no-auto-maintenance",
        "--no-recurse-submodules",
    ];
    if sparse {
        fetch_args.push("--filter=blob:none");
    }
    fetch_args.extend(["--", local_url.as_str(), "refs/heads/skill-source"]);
    git.run_with_env(
        "transfer workspace objects",
        &checkout,
        &fetch_args,
        &local_env,
    )
    .await?;
    let received = git
        .run_with_env(
            "verify workspace commit",
            &checkout,
            &["rev-parse", "--verify", "FETCH_HEAD"],
            &local_env,
        )
        .await?;
    if received.trim() != revision.sha {
        return Err(());
    }
    if sparse {
        configure_sparse_checkout_with_env(&checkout, sparse_paths, &local_env, git).await?;
    }
    let mut args = vec!["checkout", "--quiet"];
    match &revision.default_branch {
        Some(branch) => args.extend(["-B", branch]),
        None => args.push("--detach"),
    }
    args.push(&revision.sha);
    if sparse {
        git.run_with_env("materialize workspace commit", &checkout, &args, &local_env)
            .await?;
        let promisor_section = format!("remote.{local_url}");
        let _ = git
            .run_with_env(
                "cleanup workspace promisor remote",
                &checkout,
                &["config", "--local", "--remove-section", &promisor_section],
                &local_env,
            )
            .await;
    } else {
        git.run("materialize workspace commit", &checkout, &args)
            .await?;
    }
    git.run(
        "record skill source remote",
        &checkout,
        &["remote", "add", "origin", url],
    )
    .await?;
    // Cancellation during the local attempt must not expose a partial working tree to fallback.
    std::fs::rename(checkout, target).map_err(|_| ())
}

/// Result of trying to build a checkout from the mirror.
#[derive(Debug, PartialEq, Eq)]
enum CachedCheckout {
    Built,
    /// The attempt did not produce a checkout, and no checkout it created is left behind.
    Failed,
}

/// Refreshes the mirror and builds the checkout at `target` from it. Only a checkout that this
/// attempt created is removed when it fails, so a `target` that already exists is never touched.
/// Fails outright if a failed checkout cannot be removed, since the target is then unusable.
#[tracing::instrument(skip_all, fields(tags.cloud_agent = true, cache_hit = tracing::field::Empty))]
async fn attempt_cached_checkout(
    request: &CheckoutRequest,
    url: &str,
    target: &Path,
    mirror: &Path,
    refreshed_mirror: &mut Option<bool>,
    git: &mut Git,
) -> Result<CachedCheckout, CheckoutFailureKind> {
    let result = async {
        let partial = match *refreshed_mirror {
            Some(partial) => partial,
            None => {
                let Ok(partial) = refresh_mirror(mirror, url, git).await else {
                    return Ok(CachedCheckout::Failed);
                };
                *refreshed_mirror = Some(partial);
                partial
            }
        };
        if let Err(error) = fs::create_dir(target).await {
            git.record_error("could not create cached checkout target", error);
            return Ok(CachedCheckout::Failed);
        }
        if clone_from_mirror(
            request.head.as_ref(),
            url,
            target,
            mirror,
            partial,
            &request.sparse_paths,
            git,
        )
        .await
        .is_ok()
        {
            return Ok(CachedCheckout::Built);
        }
        *refreshed_mirror = None;
        fs::remove_dir_all(target).await.map_err(|error| {
            git.record_error("could not remove failed cached checkout target", error);
            CheckoutFailureKind::RemoveTarget
        })?;
        Ok(CachedCheckout::Failed)
    }
    .await;
    tracing::Span::current().record("cache_hit", matches!(result, Ok(CachedCheckout::Built)));
    result
}

async fn checked_mirror_mode(mirror: &Path, url: &str, git: &mut Git) -> Result<bool, ()> {
    match fs::symlink_metadata(mirror).await {
        Ok(metadata) if metadata.is_dir() => (),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Err(()),
        _ => {
            git.record("cache mirror is not a directory");
            return Err(());
        }
    }
    let path = mirror.to_path_buf();
    tokio::task::spawn_blocking(move || {
        for entry in walkdir::WalkDir::new(&path).follow_links(false) {
            let entry = entry?;
            let kind = entry.file_type();
            if !(kind.is_file() || kind.is_dir()) {
                return Err(io::Error::other(
                    "cache mirror contains a non-regular entry",
                ));
            }
        }
        for file in [
            ".git",
            "objects/info/alternates",
            "objects/info/http-alternates",
            "commondir",
            "shallow",
        ] {
            if path.join(file).try_exists()? {
                return Err(io::Error::other(
                    "cache mirror has an unsupported repository layout",
                ));
            }
        }
        Ok(())
    })
    .await
    .map_err(|error| git.record_error("could not inspect cache mirror", error))?
    .map_err(|error| git.record_error("invalid cache mirror", error))?;

    let config_path = mirror.join("config");
    let config_path_str = config_path
        .to_str()
        .ok_or_else(|| git.record("cache mirror config path is not valid UTF-8"))?;
    // Never attach diagnostics from arbitrary cached config, even on a parse error.
    let config = Git::default()
        .run("cache mirror config read", mirror.parent().ok_or(())?, &[
            "config", "--file", config_path_str, "--no-includes", "--get-regexp",
            r"^(core\.repositoryformatversion|extensions\..*|remote\..*\.(promisor|partialclonefilter))$",
        ])
        .await
        .map_err(|()| git.record("could not read cache mirror configuration"))?;
    let keys = config.lines().collect::<HashSet<_>>();
    let partial = if keys.len() == config.lines().count()
        && keys
            == HashSet::from([
                "core.repositoryformatversion 1",
                "extensions.partialclone origin",
                "remote.origin.promisor true",
                "remote.origin.partialclonefilter blob:none",
            ]) {
        true
    } else if config.trim_end() == "core.repositoryformatversion 0" {
        false
    } else {
        git.record("unsupported cache mirror configuration");
        return Err(());
    };

    let path = mirror.to_path_buf();
    let config = canonical_mirror_config(url, partial);
    tokio::task::spawn_blocking(move || -> io::Result<()> {
        let mut staged = tempfile::NamedTempFile::new_in(path)?;
        std::io::Write::write_all(&mut staged, config.as_bytes())?;
        staged.persist(config_path)?;
        Ok(())
    })
    .await
    .map_err(|error| git.record_error("could not rewrite cache mirror configuration", error))?
    .map_err(|error| git.record_error("could not rewrite cache mirror configuration", error))?;
    if git
        .run(
            "cache mirror bare check",
            mirror,
            &["--git-dir=.", "rev-parse", "--is-bare-repository"],
        )
        .await?
        .trim()
        != "true"
    {
        git.record("cache mirror is not a bare repository");
        return Err(());
    }
    Ok(partial)
}

#[tracing::instrument(skip_all, fields(tags.cloud_agent = true, cache_hit = tracing::field::Empty, result_ok = tracing::field::Empty))]
async fn refresh_mirror(mirror: &Path, url: &str, git: &mut Git) -> Result<bool, ()> {
    let result = async {
        let partial = checked_mirror_mode(mirror, url, git).await?;
        tracing::Span::current().record("cache_hit", true);
        let mut head_git = Git::default();
        let (fetched, head) = tokio::join!(
            fetch_mirror(mirror, partial, git),
            remote_default_branch(mirror, "origin", &mut head_git),
        );
        if !head_git.diagnostics.is_empty() {
            git.record(&head_git.diagnostics);
        }
        fetched?;
        // Fetch does not follow a moved default branch.
        git.run(
            "cache mirror HEAD update",
            mirror,
            &[
                "--git-dir=.",
                "symbolic-ref",
                "HEAD",
                &format!("refs/heads/{}", head?),
            ],
        )
        .await?;
        Ok(partial)
    }
    .await;
    tracing::Span::current().record("result_ok", result.is_ok());
    result
}

async fn fetch_mirror(mirror: &Path, partial: bool, git: &mut Git) -> Result<String, ()> {
    let mut args = vec![
        "--git-dir=.",
        "-c",
        "protocol.version=2",
        "fetch",
        "--no-auto-maintenance",
        "--no-recurse-submodules",
        "--prune",
        "--prune-tags",
    ];
    if partial {
        args.push("--filter=blob:none");
    }
    args.push("origin");
    git.run("cache mirror fetch", mirror, &args).await
}

fn canonical_mirror_config(url: &str, partial: bool) -> String {
    let version = u8::from(partial);
    let extension = if partial {
        "[extensions]\n\tpartialClone = origin\n"
    } else {
        ""
    };
    let promisor = if partial {
        "\tpromisor = true\n\tpartialCloneFilter = blob:none\n"
    } else {
        ""
    };
    format!(
        "[core]\n\trepositoryformatversion = {version}\n\tbare = true\n\thooksPath = /dev/null\n\
         {extension}[remote \"origin\"]\n\turl = {url}\n\
         \tfetch = +refs/heads/*:refs/heads/*\n\tfetch = +refs/tags/*:refs/tags/*\n{promisor}"
    )
}

#[tracing::instrument(skip_all, fields(tags.cloud_agent = true, result_ok = tracing::field::Empty))]
async fn seed_mirror(
    mirror: &Path,
    url: &str,
    target: &Path,
    partial: bool,
    git: &mut Git,
) -> Result<(), ()> {
    let result = async {
        let parent = mirror.parent().ok_or(())?;
        let default_ref = git
            .run(
                "checkout default branch",
                target,
                &["symbolic-ref", "refs/remotes/origin/HEAD"],
            )
            .await?;
        let default = default_ref
            .trim_end()
            .strip_prefix("refs/remotes/origin/")
            .ok_or_else(|| git.record("checkout has no origin default branch"))?;
        let staging = tempfile::Builder::new()
            .prefix(".mirror-")
            .suffix(".staging")
            .tempdir_in(parent)
            .map_err(|error| {
                git.record_error("could not prepare mirror staging directory", error)
            })?;
        let source = target
            .to_str()
            .ok_or_else(|| git.record("checkout path is not valid UTF-8"))?;
        let staging_path = staging
            .path()
            .to_str()
            .ok_or_else(|| git.record("mirror staging path is not valid UTF-8"))?;
        git.run_with_env(
            "cache mirror local clone",
            parent,
            &[
                "clone",
                "--local",
                "--mirror",
                "--no-hardlinks",
                "--quiet",
                "--template=",
                "--",
                source,
                staging_path,
            ],
            &[("GIT_ALLOW_PROTOCOL", OsStr::new("file"))],
        )
        .await?;
        fs::write(
            staging.path().join("config"),
            canonical_mirror_config(url, partial),
        )
        .await
        .map_err(|error| git.record_error("could not configure mirror staging directory", error))?;
        let packed_refs = staging.path().join("packed-refs");
        seed_mirror_refs(&packed_refs)
            .await
            .map_err(|error| git.record_error("could not map cached branch and tag refs", error))?;
        git.run(
            "cache mirror HEAD update",
            staging.path(),
            &["symbolic-ref", "HEAD", &format!("refs/heads/{default}")],
        )
        .await?;
        match fs::symlink_metadata(mirror).await {
            Ok(metadata) if metadata.is_dir() => fs::remove_dir_all(mirror).await,
            Ok(_) => fs::remove_file(mirror).await,
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
        .map_err(|error| git.record_error("could not remove stale cache mirror", error))?;
        fs::rename(staging.path(), mirror)
            .await
            .map_err(|error| git.record_error("could not publish cache mirror", error))
    }
    .await;
    tracing::Span::current().record("result_ok", result.is_ok());
    result
}

async fn seed_mirror_refs(path: &Path) -> io::Result<()> {
    // Keep the refs packed: branches that differ only by case cannot coexist as loose files on
    // a case-insensitive filesystem. The clone emits sorted refs, and the mapping preserves order.
    let original = fs::read(path).await?;
    let mut mapped = Vec::with_capacity(original.len());
    let mut keep_tag = false;
    for line in original.split_inclusive(|byte| *byte == b'\n') {
        if line.starts_with(b"#") || (keep_tag && line.starts_with(b"^")) {
            mapped.extend_from_slice(line);
            continue;
        }
        keep_tag = false;
        let Some(split) = line.iter().position(|byte| *byte == b' ') else {
            continue;
        };
        let (object, name) = line.split_at(split);
        if name.starts_with(b" refs/tags/") {
            mapped.extend_from_slice(line);
            keep_tag = true;
        } else if let Some(branch) = name.strip_prefix(b" refs/remotes/origin/")
            && branch != b"HEAD\n"
        {
            mapped.extend_from_slice(object);
            mapped.extend_from_slice(b" refs/heads/");
            mapped.extend_from_slice(branch);
        }
    }
    fs::write(path, mapped).await
}

/// Returns the validated name of the branch that `remote`'s `HEAD` points to. `remote` is a
/// remote name or URL, resolved from `cwd`.
#[tracing::instrument(skip_all, fields(tags.cloud_agent = true, result_ok = tracing::field::Empty))]
async fn remote_default_branch(cwd: &Path, remote: &str, git: &mut Git) -> Result<String, ()> {
    let result = async {
        let output = git
            .run(
                "default branch lookup",
                cwd,
                &["ls-remote", "--symref", remote, "HEAD"],
            )
            .await?;
        let branch = output
            .lines()
            .find_map(|line| {
                line.strip_prefix("ref: refs/heads/")
                    .and_then(|value| value.strip_suffix("\tHEAD"))
            })
            .ok_or_else(|| git.record("git ls-remote did not report a symbolic default branch"))?;
        git.run(
            "default branch validation",
            cwd,
            &["check-ref-format", "--branch", branch],
        )
        .await?;
        Ok(branch.to_owned())
    }
    .await;
    tracing::Span::current().record("result_ok", result.is_ok());
    result
}

/// Moves a repository that is already present to the requested head.
async fn checkout_existing(
    request: &CheckoutRequest,
    url: &str,
    target: &Path,
    git: &mut Git,
) -> Result<(), CheckoutFailureKind> {
    if request.fetch_branch_only {
        let action = if git
            .run(
                "origin remote lookup",
                target,
                &["remote", "get-url", "origin"],
            )
            .await
            .is_ok()
        {
            "set-url"
        } else {
            "add"
        };
        git.run(
            "origin remote update",
            target,
            &["remote", action, "origin", url],
        )
        .await
        .map_err(|_| CheckoutFailureKind::Checkout)?;
    }
    checkout_requested_head(request, "origin", target, git).await
}

/// Builds the checkout for `request` directly from the remote, without a mirror.
#[tracing::instrument(skip_all, fields(tags.cloud_agent = true, result_ok = tracing::field::Empty))]
async fn checkout_direct(
    request: &CheckoutRequest,
    url: &str,
    target: &Path,
    git: &mut Git,
) -> Result<(), CheckoutFailureKind> {
    let result = async {
        // Branch-only and pinned-commit requests start from an empty repository because a clone would
        // also download the default branch's history, which they do not want.
        let pinned = matches!(request.head, Some(RepositoryHeadRef::CommitSha(_)));
        if request.fetch_branch_only || pinned {
            git.run("checkout initialization", target, &["init", "--quiet"])
                .await
                .map_err(|_| CheckoutFailureKind::Clone)?;
            if !request.anonymous_public {
                git.run(
                    "origin remote creation",
                    target,
                    &["remote", "add", "origin", url],
                )
                .await
                .map_err(|_| CheckoutFailureKind::Clone)?;
            }
        } else {
            clone_repository(request, url, target, git).await?;
        }
        let remote = if request.anonymous_public {
            url
        } else {
            "origin"
        };
        let result = checkout_requested_head(request, remote, target, git).await;
        // A pinned commit's fetch is the first time the remote is contacted, so a failure only
        // means the commit is missing if the remote answers.
        if pinned
            && !request.anonymous_public
            && result == Err(CheckoutFailureKind::Checkout)
            && git
                .run("remote probe", target, &["ls-remote", "origin", "HEAD"])
                .await
                .is_err()
        {
            return Err(CheckoutFailureKind::Clone);
        }
        result
    }
    .await;
    tracing::Span::current().record("result_ok", result.is_ok());
    result
}

/// Clones without persistent alternates; a partial workspace gets missing blobs from the forge.
#[tracing::instrument(skip_all, fields(
    tags.cloud_agent = true,
    head_kind = head_kind(head),
    result_ok = tracing::field::Empty,
))]
async fn clone_from_mirror(
    head: Option<&RepositoryHeadRef>,
    url: &str,
    target: &Path,
    mirror: &Path,
    partial: bool,
    sparse_paths: &[String],
    git: &mut Git,
) -> Result<(), CheckoutFailureKind> {
    let result = async {
        let clone_error = CheckoutFailureKind::Clone;
        let checkout_error = CheckoutFailureKind::Checkout;
        let parent = target.parent().ok_or_else(|| {
            git.record("checkout target has no parent directory");
            clone_error
        })?;
        let source = mirror.to_str().ok_or_else(|| {
            git.record("cache mirror path is not valid UTF-8");
            clone_error
        })?;
        let destination = target.to_str().ok_or_else(|| {
            git.record("checkout target path is not valid UTF-8");
            clone_error
        })?;
        git.run(
            "cached clone",
            parent,
            &[
                "clone",
                "--quiet",
                "--no-checkout",
                "--",
                source,
                destination,
            ],
        )
        .await
        .map_err(|_| clone_error)?;
        git.run(
            "origin remote update",
            target,
            &["remote", "set-url", "origin", url],
        )
        .await
        .map_err(|_| clone_error)?;
        if partial {
            for (key, value) in [
                ("core.repositoryformatversion", "1"),
                ("extensions.partialClone", "origin"),
                ("remote.origin.promisor", "true"),
                ("remote.origin.partialCloneFilter", "blob:none"),
            ] {
                git.run(
                    "checkout promisor configuration",
                    target,
                    &["config", "--local", key, value],
                )
                .await
                .map_err(|_| clone_error)?;
            }
        }
        let baseline = if partial {
            match pack_indexes(&target.join(".git/objects/pack")).await {
                Ok(packs) => Some(packs),
                Err(error) => {
                    log::warn!(
                        "{}",
                        sanitized_error("could not inspect initial checkout packs", error)
                    );
                    None
                }
            }
        } else {
            None
        };
        configure_sparse_checkout(target, sparse_paths, git)
            .await
            .map_err(|_| clone_error)?;
        materialize_cached_head(head, target, partial, git)
            .await
            .map_err(|_| checkout_error)?;
        if let Some(baseline) = baseline {
            let mut cache_git = Git::default();
            if writeback_mirror_packs(target, mirror, &baseline, &mut cache_git)
                .await
                .is_err()
            {
                log::warn!(
                    "Could not update Git mirror packs: {}",
                    cache_git.diagnostics
                );
            }
        }
        Ok(())
    }
    .await;
    tracing::Span::current().record("result_ok", result.is_ok());
    result
}

#[tracing::instrument(skip_all, fields(tags.cloud_agent = true))]
async fn materialize_cached_head(
    head: Option<&RepositoryHeadRef>,
    target: &Path,
    partial: bool,
    git: &mut Git,
) -> Result<String, ()> {
    match head {
        Some(RepositoryHeadRef::Branch(branch)) => {
            let branch_ref = format!("refs/remotes/origin/{branch}");
            match git
                .run(
                    "requested head checkout",
                    target,
                    &[
                        "-c",
                        "checkout.workers=0",
                        "checkout",
                        "--detach",
                        &branch_ref,
                    ],
                )
                .await
            {
                Ok(output) => Ok(output),
                Err(()) => checkout_tag_without_branch(branch, &branch_ref, target, git).await,
            }
        }
        Some(RepositoryHeadRef::CommitSha(sha)) => {
            // No branch or tag necessarily reaches a pinned commit, so the mirror may lack it.
            let mut args = vec!["fetch", "--no-auto-maintenance", "--keep"];
            if partial {
                args.push("--filter=blob:none");
            }
            args.extend(["origin", sha]);
            git.run("requested head fetch", target, &args).await?;
            git.run(
                "requested head checkout",
                target,
                &["-c", "checkout.workers=0", "checkout", "--detach", sha],
            )
            .await
        }
        None => {
            git.run(
                "cached default checkout",
                target,
                &["-c", "checkout.workers=0", "checkout", "HEAD"],
            )
            .await
        }
    }
}

async fn pack_indexes(directory: &Path) -> io::Result<HashSet<OsString>> {
    let mut entries = fs::read_dir(directory).await?;
    let mut names = HashSet::new();
    while let Some(entry) = entries.next_entry().await? {
        let name = entry.file_name();
        if Path::new(&name).extension() == Some(OsStr::new("idx"))
            && entry.file_type().await?.is_file()
        {
            names.insert(name);
        }
    }
    Ok(names)
}

#[tracing::instrument(skip_all, fields(tags.cloud_agent = true, packs_added = tracing::field::Empty))]
async fn writeback_mirror_packs(
    target: &Path,
    mirror: &Path,
    baseline: &HashSet<OsString>,
    git: &mut Git,
) -> Result<(), ()> {
    let source = target.join(".git/objects/pack");
    let destination = mirror.join("objects/pack");
    for path in [mirror, &mirror.join("objects"), &destination] {
        if !fs::symlink_metadata(path)
            .await
            .is_ok_and(|metadata| metadata.is_dir())
        {
            git.record("invalid mirror pack directory");
            return Err(());
        }
    }
    let after = pack_indexes(&source)
        .await
        .map_err(|error| git.record_error("could not inspect checkout packs", error))?;
    let new_packs = after.difference(baseline).collect::<Vec<_>>();
    tracing::Span::current().record("packs_added", new_packs.len());
    for index in new_packs {
        let pack = source.join(index);
        // Git discovers packs via their index, so publish it only after its data and marker.
        for (extension, optional) in [
            ("pack", false),
            ("promisor", true),
            ("rev", true),
            ("idx", false),
        ] {
            let path = pack.with_extension(extension);
            match fs::symlink_metadata(&path).await {
                Ok(metadata) if metadata.is_file() => (),
                Err(error) if error.kind() == io::ErrorKind::NotFound && optional => continue,
                _ => {
                    git.record("checkout pack contains an invalid file");
                    return Err(());
                }
            }
            publish_pack_file(&path, &destination)
                .await
                .map_err(|error| git.record_error("could not publish checkout pack", error))?;
        }
    }
    let count = pack_indexes(&destination)
        .await
        .map_err(|error| git.record_error("could not count mirror packs", error))?
        .len();
    if count > MIRROR_PACK_LIMIT {
        git.run_with_env(
            "cache mirror repack",
            mirror,
            &["--git-dir=.", "repack", "-a", "-d"],
            &[("GIT_ALLOW_PROTOCOL", OsStr::new(""))],
        )
        .await?;
    }
    Ok(())
}

async fn publish_pack_file(source: &Path, directory: &Path) -> io::Result<()> {
    let destination = directory.join(
        source
            .file_name()
            .ok_or_else(|| io::Error::other("invalid pack path"))?,
    );
    let temporary = tempfile::NamedTempFile::new_in(directory)?.into_temp_path();
    fs::copy(source, &temporary).await?;
    match temporary.persist_noclobber(destination) {
        Ok(()) => Ok(()),
        Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error.error),
    }
}

/// Checks out the tag `name` in a clone of the mirror after its branch checkout failed. Tags ride
/// branch heads, so a name with no branch falls back to the tag of that name; a branch that
/// exists keeps its checkout failure, so the branch wins when both exist.
async fn checkout_tag_without_branch(
    name: &str,
    branch_ref: &str,
    target: &Path,
    git: &mut Git,
) -> Result<String, ()> {
    let tag_ref = format!("refs/tags/{name}");
    let refs = git
        .run(
            "requested tag lookup",
            target,
            &["for-each-ref", "--format=%(refname)", branch_ref, &tag_ref],
        )
        .await?;
    if refs.lines().any(|line| line == branch_ref) || !refs.lines().any(|line| line == tag_ref) {
        return Err(());
    }
    git.run(
        "requested tag checkout",
        target,
        &["-c", "checkout.workers=0", "checkout", "--detach", &tag_ref],
    )
    .await
}

/// Clones the remote into `target`, deferring file contents until needed. When a head is
/// requested the working tree is left for the caller to move to it, and `fetch_branch_only`
/// limits the clone to that branch.
///
/// The clone is blobless (`--filter=blob:none`) so history is available without downloading every
/// file version up front. A requested head makes the clone skip its own checkout
/// (`--no-checkout`), because the default branch it would check out is not wanted.
#[tracing::instrument(skip_all, fields(tags.cloud_agent = true, result_ok = tracing::field::Empty))]
async fn clone_repository(
    request: &CheckoutRequest,
    url: &str,
    target: &Path,
    git: &mut Git,
) -> Result<(), CheckoutFailureKind> {
    let result = async {
        let mut args = vec!["clone", "--quiet", "--filter=blob:none"];
        if request.head.is_some() || !request.sparse_paths.is_empty() {
            args.push("--no-checkout");
        }
        if request.fetch_branch_only {
            // Only the requested branch's history is wanted, without tags.
            args.extend([
                "--no-tags",
                "--single-branch",
                "--branch",
                request
                    .head
                    .as_ref()
                    .ok_or_else(|| {
                        git.record("branch-only checkout requires a branch");
                        CheckoutFailureKind::Checkout
                    })?
                    .value(),
            ]);
        }
        args.extend([
            "--",
            url,
            target.to_str().ok_or_else(|| {
                git.record("checkout target path is not valid UTF-8");
                CheckoutFailureKind::Clone
            })?,
        ]);
        let parent = target.parent().ok_or_else(|| {
            git.record("checkout target has no parent directory");
            CheckoutFailureKind::Clone
        })?;
        git.run_with_env("clone", parent, &args, &[("LC_ALL", OsStr::new("C"))])
            .await
            .map_err(|_| CheckoutFailureKind::Clone)?;
        Ok(())
    }
    .await;
    tracing::Span::current().record("result_ok", result.is_ok());
    result
}

/// Checks out the requested head in detached mode. Anonymous pins use a URL instead of a
/// persistent `origin` remote.
///
/// A branch-only request fetches just the requested branch and stores it under the default
/// branch's tracking ref, so the repository holds a single remote-tracking branch that
/// `origin/HEAD` resolves to. Any other head is fetched by name, which also reaches commits that
/// no branch points to, except that a branch head is first fetched as `refs/heads/<name>`, because
/// fetching a bare name prefers a tag of the same name.
#[tracing::instrument(skip_all, fields(
    tags.cloud_agent = true,
    head_kind = head_kind(request.head.as_ref()),
    fetch_branch_only = request.fetch_branch_only,
    result_ok = tracing::field::Empty,
))]
async fn checkout_requested_head(
    request: &CheckoutRequest,
    remote: &str,
    target: &Path,
    git: &mut Git,
) -> Result<(), CheckoutFailureKind> {
    let result = async {
        let checkout_error = CheckoutFailureKind::Checkout;
        let Some(head) = &request.head else {
            if !request.sparse_paths.is_empty() {
                configure_sparse_checkout(target, &request.sparse_paths, git)
                    .await
                    .map_err(|_| checkout_error)?;
                git.run(
                    "sparse default checkout",
                    target,
                    &["checkout", "--quiet", "HEAD"],
                )
                .await
                .map_err(|_| checkout_error)?;
            }
            return Ok(());
        };
        let default_branch = if request.fetch_branch_only {
            let default = remote_default_branch(target, remote, git)
                .await
                .map_err(|_| checkout_error)?;
            let refspec = format!("+refs/heads/{}:refs/remotes/origin/{default}", head.value());
            git.run(
                "branch refspec configuration",
                target,
                &["config", "--replace-all", "remote.origin.fetch", &refspec],
            )
            .await
            .map_err(|_| checkout_error)?;
            // Tags are skipped because only the requested branch is wanted.
            git.run(
                "branch fetch",
                target,
                &["fetch", "--no-tags", "--filter=blob:none", remote],
            )
            .await
            .map_err(|_| checkout_error)?;
            Some(default)
        } else {
            let fetched_branch = match head {
                RepositoryHeadRef::Branch(branch) => git
                    .fetch_ref(
                        "requested branch fetch",
                        target,
                        remote,
                        &format!("refs/heads/{branch}"),
                    )
                    .await
                    .is_ok(),
                RepositoryHeadRef::CommitSha(_) => false,
            };
            if !fetched_branch {
                git.fetch_ref("requested head fetch", target, remote, head.value())
                    .await?;
            }
            None
        };
        configure_sparse_checkout(target, &request.sparse_paths, git)
            .await
            .map_err(|_| checkout_error)?;
        // Detached, so the working tree is exactly the requested head and not a local branch
        // that could drift from it.
        git.run(
            "requested head checkout",
            target,
            &["checkout", "--detach", "FETCH_HEAD"],
        )
        .await
        .map_err(|_| checkout_error)?;
        // Fetching never sets `origin/HEAD`, which tools use to find the default branch.
        if let Some(default) = default_branch {
            git.run(
                "origin HEAD update",
                target,
                &[
                    "symbolic-ref",
                    "refs/remotes/origin/HEAD",
                    &format!("refs/remotes/origin/{default}"),
                ],
            )
            .await
            .map_err(|_| checkout_error)?;
        }
        Ok(())
    }
    .await;
    tracing::Span::current().record("result_ok", result.is_ok());
    result
}

#[cfg(test)]
#[path = "environment_checkout_tests.rs"]
mod tests;
