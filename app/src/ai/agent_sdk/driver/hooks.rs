//! Agent hooks in Oz runs: the hook sources a run's execution configuration selected, how they
//! are found on disk and loaded once, and the messenger that writes hook notices and diagnostics
//! to the run's structured output.

use std::collections::HashMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use ai::hooks::{
    DiagnosticSeverity, ExplicitHookSource, HookBoundary, HookDiagnostic, HookDirectory,
    HookExecutionHost, HookFormat, HookMessenger, HookNotice, HookNoticeKind, HookSourceId,
    HookSourceKind, HookSourceLocation, HookSourcePolicy, LogOnlyMessenger, RunMetadata,
    SourceLoadFailure,
};
use ai::skills::ParsedSkill;
use anyhow::Context as _;
use warp_cli::agent::OutputFormat;
use warp_errors::{report_error, report_if_error};
use warpui::{AppContext, ModelContext, SingletonEntity as _};

use super::{
    AgentDriver, AgentDriverError, IdleTimeoutSender, SDKConversationOutputStatus, output,
};
use crate::ai::agent::conversation::AIConversationId;
use crate::ai::agent::{AIAgentActionId, AIAgentInput, RenderableAIError, ResolvedRunPrompt};
use crate::ai::ambient_agents::AmbientAgentTaskId;
#[cfg(feature = "local_fs")]
use crate::ai::blocklist::hooks::PendingDeferredHookSource;
use crate::ai::blocklist::hooks::{HookRuntime, HookRuntimeEvent, RunIdentity, RunSurface};
use crate::ai::blocklist::{BlocklistAIHistoryEvent, BlocklistAIHistoryModel};
use crate::ai::cloud_environments::SourceRepo;
use crate::server::server_api::ServerApiProvider;
use crate::server::server_api::harness_support::{
    ResolvePromptAttachedSkill, ResolvePromptRequest,
};

/// The hooks a run's execution configuration selected, and the kind of run it is.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct RunHooks {
    /// Agent entries first, then factory entries, each in declared order.
    pub sources: Vec<ConfiguredHookSource>,
    pub surface: RunSurface,
}

/// One hook directory the execution configuration selected, before it is found on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ConfiguredHookSource {
    pub format: HookFormat,
    pub location: ConfiguredHookLocation,
    pub kind: HookSourceKind,
    pub policy: HookSourcePolicy,
    pub allow_deferred: bool,
}

/// Where a selected hook directory is, as the server described it. The path is checked when the
/// source is found on disk, so a malformed one is a failure of that entry alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ConfiguredHookLocation {
    /// A directory relative to the root of one of the run's repositories.
    Repository { repo: SourceRepo, path: String },
    /// An absolute directory on the worker.
    Worker { path: String },
}

impl ConfiguredHookLocation {
    fn describe(&self) -> String {
        match self {
            Self::Repository { repo, path } => format!("{}/{}:{path}", repo.owner, repo.repo),
            Self::Worker { path } => path.clone(),
        }
    }
}

/// Whether the server dispatched the run (`--task-id` was passed), which makes it an Oz run. A
/// `warp agent run` without it is a command-line run, even though it creates a task of its own.
pub(crate) fn run_surface_for(dispatched_task: bool) -> RunSurface {
    if dispatched_task {
        RunSurface::Oz
    } else {
        RunSurface::CommandLine
    }
}

/// Finds each selected hook directory on disk. A repository source is looked up among the
/// repositories the run cloned, each at `working_dir/<name>`; a source whose repository was not
/// cloned, or whose path is malformed, becomes a failure of that entry under its own `strict`.
#[cfg_attr(not(test), expect(dead_code))]
pub(crate) fn resolve_sources(
    configured: &[ConfiguredHookSource],
    working_dir: &Path,
    repositories: &[SourceRepo],
) -> (Vec<ExplicitHookSource>, Vec<SourceLoadFailure>) {
    let PartitionedHookSources {
        manifest, failures, ..
    } = partition_sources(configured, working_dir, repositories, &[]);
    let sources = manifest.into_iter().flatten().collect();
    (sources, failures)
}

/// Result of partitioning configured hook sources into startup manifest slots and pending
/// deferred repository sources, preserving each source's original index.
pub(crate) struct PartitionedHookSources {
    pub manifest: Vec<Option<ExplicitHookSource>>,
    #[cfg(feature = "local_fs")]
    pub pending_deferred: Vec<PendingDeferredHookSource>,
    pub failures: Vec<SourceLoadFailure>,
}

/// Partitions `configured` into eager manifest slots (worker paths, already-cloned repositories,
/// and non-`allowDeferred` repositories) and pending deferred sources (`allowDeferred: true`
/// repositories present in `deferred_repositories` and not already cloned), preserving original
/// configured index order.
pub(crate) fn partition_sources(
    configured: &[ConfiguredHookSource],
    working_dir: &Path,
    cloned_repositories: &[SourceRepo],
    deferred_repositories: &[SourceRepo],
) -> PartitionedHookSources {
    let mut manifest = Vec::with_capacity(configured.len());
    #[cfg(feature = "local_fs")]
    let mut pending_deferred = Vec::new();
    let mut failures = Vec::new();

    for (index, source) in configured.iter().enumerate() {
        #[cfg(feature = "local_fs")]
        if source.allow_deferred
            && let ConfiguredHookLocation::Repository { repo, path } = &source.location
            && !cloned_repositories
                .iter()
                .any(|candidate| same_repository(candidate, repo))
            && deferred_repositories
                .iter()
                .any(|candidate| same_repository(candidate, repo))
            && let Some(identity) = repository_identity(repo)
        {
            manifest.push(None);
            pending_deferred.push(PendingDeferredHookSource {
                manifest_index: index,
                repo: identity,
                path: path.clone(),
                format: source.format,
                kind: source.kind,
                policy: source.policy,
            });
            continue;
        }
        #[cfg(not(feature = "local_fs"))]
        let _ = (index, deferred_repositories);

        match hook_directory(&source.location, working_dir, cloned_repositories) {
            Ok(directory) => manifest.push(Some(ExplicitHookSource::from_directory(
                source.format,
                &directory,
                source.kind,
                source.policy,
            ))),
            Err(error) => {
                manifest.push(None);
                failures.push(SourceLoadFailure {
                    diagnostic: HookDiagnostic {
                        source: HookSourceId {
                            kind: source.kind,
                            location: HookSourceLocation::Named(source.location.describe()),
                        },
                        severity: DiagnosticSeverity::Error,
                        message: format!("could not find configured hook source: {error:#}"),
                    },
                    strict: source.policy.strict,
                });
            }
        }
    }

    PartitionedHookSources {
        manifest,
        #[cfg(feature = "local_fs")]
        pending_deferred,
        failures,
    }
}

#[cfg(feature = "local_fs")]
fn repository_identity(repo: &SourceRepo) -> Option<warp_cli::agent::RepositoryIdentity> {
    let code_forge = match repo.code_forge? {
        cloud_object_models::CodeForge::GitHub => warp_cli::agent::RepositoryForge::GitHub,
        cloud_object_models::CodeForge::GitLab => warp_cli::agent::RepositoryForge::GitLab,
        cloud_object_models::CodeForge::AzureDevOps => {
            warp_cli::agent::RepositoryForge::AzureDevOps
        }
        cloud_object_models::CodeForge::None | cloud_object_models::CodeForge::Unknown => {
            return None;
        }
    };
    Some(warp_cli::agent::RepositoryIdentity {
        code_forge,
        repo_owner: repo.owner.clone(),
        repo_name: repo.repo.clone(),
    })
}

fn hook_directory(
    location: &ConfiguredHookLocation,
    working_dir: &Path,
    repositories: &[SourceRepo],
) -> anyhow::Result<HookDirectory> {
    match location {
        ConfiguredHookLocation::Repository { repo, path } => {
            let relative = crate::ai::agent_sdk::execution_config::hook_repository_path(path)?;
            let cloned = repositories
                .iter()
                .find(|candidate| same_repository(candidate, repo))
                .with_context(|| {
                    format!(
                        "repository {}/{} is not checked out for this run",
                        repo.owner, repo.repo
                    )
                })?;
            let root = working_dir.join(&cloned.repo);
            Ok(HookDirectory::Repository {
                directory: root.join(relative),
                root,
            })
        }
        ConfiguredHookLocation::Worker { path } => Ok(HookDirectory::Worker {
            directory: crate::ai::agent_sdk::execution_config::hook_worker_path(path)?,
        }),
    }
}

/// Repository identity as environment preparation compares it: the forge, and the owner and name
/// without regard to case.
fn same_repository(a: &SourceRepo, b: &SourceRepo) -> bool {
    a.code_forge == b.code_forge
        && a.owner.eq_ignore_ascii_case(&b.owner)
        && a.repo.eq_ignore_ascii_case(&b.repo)
}

/// The server token of each conversation in this process, by local id, so a record names a
/// conversation the way `conversation_started` does. Filled in as tokens are assigned.
#[derive(Clone, Default)]
pub(crate) struct ConversationTokens(Arc<Mutex<HashMap<AIConversationId, String>>>);

impl ConversationTokens {
    fn insert(&self, conversation_id: AIConversationId, token: String) {
        if let Ok(mut tokens) = self.0.lock() {
            tokens.insert(conversation_id, token);
        }
    }

    fn get(&self, conversation_id: &AIConversationId) -> Option<String> {
        self.0.lock().ok()?.get(conversation_id).cloned()
    }

    /// Records the token of `conversation_id` when it has one.
    fn record(&self, conversation_id: &AIConversationId, ctx: &AppContext) {
        if let Some(token) = BlocklistAIHistoryModel::as_ref(ctx)
            .conversation(conversation_id)
            .and_then(|conversation| conversation.server_conversation_token())
        {
            self.insert(*conversation_id, token.as_str().to_owned());
        }
    }
}

impl AgentDriver {
    /// Records the run this process belongs to and installs the messenger that writes to the
    /// run's output.
    pub(super) fn prepare_hooks_for_run(&self, ctx: &mut ModelContext<Self>) {
        // A run with no hooks has nothing to record or report.
        if self.hooks.sources.is_empty() || !HookRuntime::is_installed(ctx) {
            return;
        }
        let run = self.task_id.map(|task_id| RunIdentity {
            metadata: RunMetadata {
                run_id: task_id.to_string(),
                parent_run_id: self.parent_run_id.clone(),
                task_id: Some(task_id.to_string()),
            },
            surface: self.hooks.surface,
        });
        let tokens = ConversationTokens::default();
        let history = BlocklistAIHistoryModel::handle(ctx);
        for (_, conversation) in history.as_ref(ctx).all_live_conversations() {
            tokens.record(&conversation.id(), ctx);
        }
        ctx.subscribe_to_model(&history, {
            let tokens = tokens.clone();
            move |_, _, event, ctx| {
                if let BlocklistAIHistoryEvent::ConversationServerTokenAssigned {
                    conversation_id,
                    ..
                } = event
                {
                    tokens.record(conversation_id, ctx);
                }
            }
        });
        let messenger = Arc::new(OzHookMessenger::new(self.output_format, tokens));
        HookRuntime::handle(ctx).update(ctx, |runtime, _| {
            runtime.set_run(run);
            runtime.set_messenger(messenger);
        });
    }

    /// Finds the run's selected hook sources among `repositories` (the ones environment
    /// preparation cloned) and on the worker, then loads and finalizes them in one call. Every
    /// failure and every load warning is reported as a diagnostic; a failure of a strict source
    /// also fails the run. A build that cannot run hooks fails a run that has any, so the hooks
    /// are never silently skipped.
    pub(super) fn load_hook_sources_for_run(
        &self,
        repositories: &[SourceRepo],
        ctx: &mut ModelContext<Self>,
    ) -> Result<(), AgentDriverError> {
        // Without `local_fs` no hook file can be read, so such a build cannot run hooks either.
        if !HookRuntime::is_installed(ctx) || !cfg!(feature = "local_fs") {
            return if self.hooks.sources.is_empty() {
                Ok(())
            } else {
                Err(AgentDriverError::HooksUnsupportedByThisBuild)
            };
        }
        let PartitionedHookSources {
            manifest,
            #[cfg(feature = "local_fs")]
            pending_deferred,
            mut failures,
        } = partition_sources(
            &self.hooks.sources,
            &self.working_dir,
            repositories,
            &self.deferred_repositories,
        );
        failures.extend(load_manifest_into_registry(manifest, ctx)?);

        #[cfg(feature = "local_fs")]
        if !pending_deferred.is_empty() {
            match self.preparation_file.as_ref() {
                Some(preparation_file) => {
                    let checkouts_dir = preparation_file.checkouts_dir();
                    HookRuntime::handle(ctx).update(ctx, |runtime, _| {
                        runtime.set_deferred_hooks(checkouts_dir, pending_deferred);
                    });
                }
                None => {
                    for pending in pending_deferred {
                        failures.push(SourceLoadFailure {
                            diagnostic: HookDiagnostic {
                                source: HookSourceId {
                                    kind: pending.kind,
                                    location: HookSourceLocation::Named(format!(
                                        "{}/{}:{}",
                                        pending.repo.repo_owner,
                                        pending.repo.repo_name,
                                        pending.path
                                    )),
                                },
                                severity: DiagnosticSeverity::Error,
                                message: "deferred hook source requires an execution preparation \
                                          policy to track repository checkouts"
                                    .to_owned(),
                            },
                            strict: pending.policy.strict,
                        });
                    }
                }
            }
        }

        let messenger = HookRuntime::as_ref(ctx).messenger();
        for failure in &failures {
            messenger.diagnostic(failure.diagnostic.clone());
        }
        // Errors were just reported as failures. Warnings describe something that already changed
        // what a source does (entries that disagree on where one file's hooks run, a definition
        // the adapter skipped) and go to the run's output too. Info diagnostics only predict what
        // a hook might emit, so they stay in the log.
        for diagnostic in HookRuntime::as_ref(ctx).snapshot(ctx).diagnostics.iter() {
            match diagnostic.severity {
                DiagnosticSeverity::Error => {}
                DiagnosticSeverity::Warning => messenger.diagnostic(diagnostic.clone()),
                DiagnosticSeverity::Info => {
                    log::info!("hook source {}: {}", diagnostic.source, diagnostic.message)
                }
            }
        }
        let strict_failures = failures
            .iter()
            .filter(|failure| failure.strict)
            .map(|failure| {
                format!(
                    "{}: {}",
                    failure.diagnostic.source, failure.diagnostic.message
                )
            })
            .collect::<Vec<_>>();
        if !strict_failures.is_empty() {
            return Err(AgentDriverError::HookSourcesUnavailable {
                details: strict_failures,
            });
        }
        Ok(())
    }

    /// Ends the run as a failure when a hook asks for confirmation and the run is configured to
    /// fail when nobody can answer.
    pub(super) fn subscribe_to_hook_runtime_events(&self, ctx: &mut ModelContext<Self>) {
        if !HookRuntime::is_installed(ctx) {
            return;
        }
        ctx.subscribe_to_model(&HookRuntime::handle(ctx), |me, _, event, ctx| match event {
            HookRuntimeEvent::ApprovalUnavailable {
                conversation_id,
                action_id,
                reason,
            } => me.fail_run_for_hook(*conversation_id, action_id, reason, ctx),
            HookRuntimeEvent::StrictDeferredHookLoadFailed { reason } => {
                me.fail_run_for_strict_deferred_hook(reason, ctx)
            }
        });
    }

    /// Sends the prompt the run starts with. The server resolves that prompt itself from the
    /// stored task, so the client never needs its text, except for the `prompt.submit` hooks:
    /// when one is active the prompt is fetched first and sent along for them to see. A prompt
    /// that could not be fetched is sent anyway, without the hooks, unless a strict source owns
    /// one of them, in which case the run ends as failed.
    pub(super) fn send_run_prompt(
        &self,
        task_id: AmbientAgentTaskId,
        skill: Option<ParsedSkill>,
        attachments_dir: Option<String>,
        run_exit: IdleTimeoutSender<SDKConversationOutputStatus>,
        ctx: &mut ModelContext<Self>,
    ) {
        if !prompt_hooks_are_active(ctx) {
            self.send_run_start_input(task_id, skill, attachments_dir, None, ctx);
            return;
        }
        let server_api = ServerApiProvider::as_ref(ctx).get();
        let request = ResolvePromptRequest {
            skill: skill.as_ref().map(|skill| ResolvePromptAttachedSkill {
                name: skill.name.clone(),
                content: skill.content.clone(),
                path: Some(skill.path.display_path()),
            }),
            attachments_dir: attachments_dir.clone(),
        };
        let attachments_root = attachments_dir.clone();
        ctx.spawn(
            async move {
                let resolved = server_api.resolve_prompt_for_task(&task_id, request).await;
                resolved.map(|resolved| ResolvedRunPrompt {
                    text: resolved.prompt,
                    attachments: attachments_root
                        .as_deref()
                        .map(attachment_files)
                        .unwrap_or_default(),
                })
            },
            move |me, resolved, ctx| match resolved {
                Ok(prompt) => {
                    me.send_run_start_input(task_id, skill, attachments_dir, Some(prompt), ctx);
                }
                Err(error) => {
                    let sources = prompt_hook_sources(ctx);
                    if sources.iter().any(|(_, strict)| *strict) {
                        let error = RenderableAIError::other(
                            format!(
                                "The run was ended because its prompt could not be fetched for \
                                 a strict source's beforeSubmitPrompt hooks: {error:#}"
                            ),
                            true,
                        );
                        Self::end_run_before_conversation(run_exit, error);
                        return;
                    }
                    let messenger = HookRuntime::as_ref(ctx).messenger();
                    for (source, _) in sources {
                        messenger.diagnostic(HookDiagnostic {
                            source,
                            severity: DiagnosticSeverity::Warning,
                            message: format!(
                                "the run's first prompt could not be fetched, so its \
                                 beforeSubmitPrompt hooks did not run for it: {error:#}"
                            ),
                        });
                    }
                    me.send_run_start_input(task_id, skill, attachments_dir, None, ctx);
                }
            },
        );
    }

    fn send_run_start_input(
        &self,
        task_id: AmbientAgentTaskId,
        skill: Option<ParsedSkill>,
        attachments_dir: Option<String>,
        resolved_prompt: Option<ResolvedRunPrompt>,
        ctx: &mut ModelContext<Self>,
    ) {
        let ambient_run_id = task_id.to_string();
        self.terminal_driver.update(ctx, |td, ctx| {
            td.with_terminal_view(ctx, |terminal, ctx| {
                terminal.ai_controller().update(ctx, |controller, ctx| {
                    controller.send_ai_input_with_context(
                        |context| AIAgentInput::StartFromAmbientRunPrompt {
                            ambient_run_id: ambient_run_id.clone(),
                            context,
                            runtime_skill: skill.clone(),
                            attachments_dir: attachments_dir.clone(),
                            resolved_prompt: resolved_prompt.clone(),
                        },
                        ctx,
                    );
                });
            })
        });
    }

    /// Ends the run as failed because a hook stopped its first prompt, with the hook's reason.
    pub(super) fn end_run_for_halted_prompt(
        run_exit: IdleTimeoutSender<SDKConversationOutputStatus>,
        reason: &str,
    ) {
        let error = RenderableAIError::other(
            format!("The run was ended because an agent hook stopped its first prompt. {reason}"),
            true,
        );
        Self::end_run_before_conversation(run_exit, error);
    }

    /// Ends the run as failed with `error` before its conversation has started.
    fn end_run_before_conversation(
        run_exit: IdleTimeoutSender<SDKConversationOutputStatus>,
        error: RenderableAIError,
    ) {
        report_error!("{error}");
        run_exit.end_run_now(SDKConversationOutputStatus::Error { error });
    }

    /// Fails the conversation where the hook denied an action, or the run's own conversation if
    /// the denial happened on a hidden child's surface.
    fn fail_run_for_hook(
        &self,
        conversation_id: AIConversationId,
        action_id: &AIAgentActionId,
        reason: &str,
        ctx: &mut ModelContext<Self>,
    ) {
        let terminal_view = self.terminal_driver.as_ref(ctx).terminal_view().clone();
        let terminal_view_id = terminal_view.id();
        let on_this_surface = BlocklistAIHistoryModel::as_ref(ctx)
            .terminal_surface_id_for_conversation(&conversation_id)
            == Some(terminal_view_id);
        let Some(target) = on_this_surface
            .then_some(conversation_id)
            .or(self.run_conversation_id)
        else {
            log::warn!(
                "an agent hook asked to end the run, but the run has no conversation to fail"
            );
            return;
        };
        let message = format!(
            "The run was ended because an agent hook asked for confirmation on action \
             {action_id}, and this run is set to fail when nobody can answer. {reason}"
        );
        let controller = terminal_view.as_ref(ctx).ai_controller().clone();
        controller.update(ctx, |controller, ctx| {
            controller.fail_conversation_due_to_hook(target, message, ctx);
        });
    }

    /// Fails the run's conversation when a `strict: true` deferred hook source fails to load at
    /// runtime after its repository was checked out.
    fn fail_run_for_strict_deferred_hook(&self, reason: &str, ctx: &mut ModelContext<Self>) {
        let Some(target) = self.run_conversation_id else {
            log::warn!(
                "a strict deferred hook source failed to load, but the run has no conversation to \
                 fail: {reason}"
            );
            return;
        };
        let message = format!(
            "The run was ended because a strict deferred hook source could not be loaded after \
             repository checkout: {reason}"
        );
        let controller = self
            .terminal_driver
            .as_ref(ctx)
            .terminal_view()
            .as_ref(ctx)
            .ai_controller()
            .clone();
        controller.update(ctx, |controller, ctx| {
            controller.fail_conversation_due_to_hook(target, message, ctx);
        });
    }
}

/// Whether a `prompt.submit` hook is active, so the run's first prompt must be fetched for it.
fn prompt_hooks_are_active(ctx: &AppContext) -> bool {
    HookRuntime::is_active(ctx)
        && HookRuntime::as_ref(ctx)
            .snapshot(ctx)
            .has_bindings_for(HookBoundary::PromptSubmit)
}

/// Each source that owns a `prompt.submit` binding, once, with whether it is strict.
fn prompt_hook_sources(ctx: &AppContext) -> Vec<(HookSourceId, bool)> {
    let mut sources: Vec<(HookSourceId, bool)> = Vec::new();
    for active in HookRuntime::as_ref(ctx)
        .snapshot(ctx)
        .bindings_for(HookBoundary::PromptSubmit, HookExecutionHost::Local)
    {
        let source = &active.binding.id.source;
        match sources.iter_mut().find(|(seen, _)| seen == source) {
            Some((_, strict)) => *strict |= active.policy.strict,
            None => sources.push((source.clone(), active.policy.strict)),
        }
    }
    sources
}

/// The task's attachment files: the regular files directly in `attachments_dir`, in name order.
/// Anything else in the directory (the handoff snapshot's subdirectory) is not an attachment.
fn attachment_files(attachments_dir: &str) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(attachments_dir) else {
        return Vec::new();
    };
    let mut files = entries
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .map(|entry| entry.path())
        .collect::<Vec<_>>();
    files.sort();
    files
}

/// Loads `manifest` into the registry, finalizing it, and returns the sources that failed.
#[cfg(feature = "local_fs")]
fn load_manifest_into_registry(
    manifest: Vec<Option<ExplicitHookSource>>,
    ctx: &mut AppContext,
) -> Result<Vec<SourceLoadFailure>, AgentDriverError> {
    use ai::hooks::{HookRegistry, load_manifest};

    HookRegistry::handle(ctx)
        .update(ctx, |registry, _| load_manifest(manifest, registry))
        .map_err(|error| {
            log::error!("agent hook sources were loaded twice in one run: {error}");
            AgentDriverError::InvalidRuntimeState
        })
}

#[cfg(not(feature = "local_fs"))]
fn load_manifest_into_registry(
    manifest: Vec<Option<ExplicitHookSource>>,
    _: &mut AppContext,
) -> Result<Vec<SourceLoadFailure>, AgentDriverError> {
    Ok(manifest
        .into_iter()
        .flatten()
        .map(|source| SourceLoadFailure {
            diagnostic: HookDiagnostic {
                source: HookSourceId {
                    kind: source.kind,
                    location: HookSourceLocation::Named(source.config_file.display().to_string()),
                },
                severity: DiagnosticSeverity::Error,
                message: "hook files cannot be read in this build".to_owned(),
            },
            strict: source.policy.strict,
        })
        .collect())
}

/// Writes hook notices and diagnostics to the run's standard output in the run's output format,
/// one record per message, and also to the log.
pub(crate) struct OzHookMessenger {
    output_format: OutputFormat,
    tokens: ConversationTokens,
}

impl OzHookMessenger {
    pub(crate) fn new(output_format: OutputFormat, tokens: ConversationTokens) -> Self {
        Self {
            output_format,
            tokens,
        }
    }
}

impl HookMessenger for OzHookMessenger {
    fn notify(&self, notice: HookNotice) {
        let server_token = self.tokens.get(&notice.conversation_id);
        // Each record is written under one stdout lock, so it cannot interleave with the
        // conversation's own records.
        report_if_error!(
            output::with_stdout_buffered(|buf| write_notice(
                &notice,
                server_token.as_deref(),
                self.output_format,
                buf
            ))
            .context("Failed to write a hook notice")
        );
        LogOnlyMessenger.notify(notice);
    }

    fn diagnostic(&self, diagnostic: HookDiagnostic) {
        report_if_error!(
            output::with_stdout_buffered(|buf| write_diagnostic(
                &diagnostic,
                self.output_format,
                buf
            ))
            .context("Failed to write a hook diagnostic")
        );
        LogOnlyMessenger.diagnostic(diagnostic);
    }
}

fn notice_kind_name(kind: HookNoticeKind) -> &'static str {
    match kind {
        HookNoticeKind::Denied => "denied",
        HookNoticeKind::Warning => "warning",
        HookNoticeKind::Info => "info",
    }
}

fn severity_name(severity: DiagnosticSeverity) -> &'static str {
    match severity {
        DiagnosticSeverity::Error => "error",
        DiagnosticSeverity::Warning => "warning",
        DiagnosticSeverity::Info => "info",
    }
}

/// Writes `notice` as one record. `server_token` is the conversation's server token, which the
/// JSON record reports as `conversation_id` like `conversation_started` does; before the server
/// has assigned one it is null, and the local id is always in `local_conversation_id`.
pub(crate) fn write_notice<W: Write>(
    notice: &HookNotice,
    server_token: Option<&str>,
    format: OutputFormat,
    w: &mut W,
) -> io::Result<()> {
    let kind = notice_kind_name(notice.kind);
    match format {
        OutputFormat::Json | OutputFormat::Ndjson => output::json::hook_notice(
            kind,
            server_token,
            &notice.conversation_id.to_string(),
            notice
                .action_id
                .as_ref()
                .map(|id| id.to_string())
                .as_deref(),
            &notice.text,
            w,
        ),
        OutputFormat::Text | OutputFormat::Pretty => {
            output::text::hook_notice(kind, &notice.text, w)
        }
    }
}

pub(crate) fn write_diagnostic<W: Write>(
    diagnostic: &HookDiagnostic,
    format: OutputFormat,
    w: &mut W,
) -> io::Result<()> {
    let severity = severity_name(diagnostic.severity);
    let source = diagnostic.source.to_string();
    match format {
        OutputFormat::Json | OutputFormat::Ndjson => {
            output::json::hook_diagnostic(&source, severity, &diagnostic.message, w)
        }
        OutputFormat::Text | OutputFormat::Pretty => {
            output::text::hook_diagnostic(&source, severity, &diagnostic.message, w)
        }
    }
}

#[cfg(all(test, unix, feature = "local_fs"))]
impl AgentDriver {
    /// Gives the driver `hooks` and loads them, as a claimed run does after environment
    /// preparation.
    pub(crate) fn load_hooks_for_test(
        &mut self,
        hooks: RunHooks,
        repositories: &[SourceRepo],
        ctx: &mut ModelContext<Self>,
    ) -> Result<(), AgentDriverError> {
        self.hooks = hooks;
        self.load_hook_sources_for_run(repositories, ctx)
    }

    /// Loads `hooks` against `repositories` and starts the run with no initial turn, as the run
    /// loop does after environment preparation, for tests outside this module. The runtime keeps
    /// whatever messenger the test installed.
    pub(crate) fn start_run_with_hooks_for_test(
        &mut self,
        hooks: RunHooks,
        repositories: &[SourceRepo],
        ctx: &mut ModelContext<Self>,
    ) -> Result<
        futures::channel::oneshot::Receiver<super::SDKConversationOutputStatus>,
        AgentDriverError,
    > {
        self.skip_initial_turn = true;
        self.idle_on_complete = None;
        self.load_hooks_for_test(hooks, repositories, ctx)?;
        Ok(self.execute_run(super::AgentRunPrompt::Local(String::new()), ctx))
    }
}

#[cfg(test)]
#[path = "hooks_tests.rs"]
mod tests;
