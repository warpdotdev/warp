use std::collections::HashMap;
use std::ffi::OsString;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use ai_types::{AIConversationId, AmbientAgentTaskId};
use anyhow::Context as _;
use chrono::{DateTime, Utc};
use futures::channel::oneshot;
use instant::Instant;
use regex_dfas::RegexDFAs;
use secret_redaction::redact_secrets;
use session_sharing_protocol::common::{Role, SessionId};
use session_sharing_protocol::sharer::SessionRetentionReason;
use uuid::Uuid;
use warp_cli::share::{ShareAccessLevel, ShareRequest, ShareSubject};
use warp_completer::completer::CommandOutput;
use warp_core::command::ExitCode;
use warp_errors::report_if_error;
use warp_features::FeatureFlag;
use warp_terminal::model::BlockId;
use warp_terminal::model::grid::{Dimensions, RespectDisplayedOutput};
use warp_terminal::model::index::Point;
use warp_terminal::model::secrets::RespectObfuscatedSecrets;
use warp_terminal::shell::{ShellLaunchData, ShellType};
use warp_util::path::ShellFamily;
use warpui::r#async::FutureExt;
use warpui::{AppContext, Entity, ModelContext, ModelHandle, SingletonEntity as _, ViewHandle};

use super::super::setup_observability::SetupTimestamp;
use super::{AgentDriverError, environment, failure_output};
use crate::ai::attachment_utils::attachments_download_dir;
use crate::pane_group::{NewTerminalOptions, PaneGroup};
use crate::root_view::{NewWorkspaceSource, open_new_with_workspace_source};
use crate::server::telemetry::secret_redaction::redact_secrets_in_string;
use crate::terminal::TerminalView;
use crate::terminal::model::block::{BlockState, SerializedBlock};
use crate::terminal::model::session::ExecuteCommandOptions;
use crate::terminal::model::terminal_model::ShellProcessInfo;
use crate::terminal::shared_session::sharer::network::{
    AMBIENT_SESSION_STARTUP_TIMEOUT, SessionSharingStartupTimeout,
};
use crate::terminal::shared_session::{
    self, IsSharedSessionCreator, SharedSessionScrollbackType, SharedSessionSource,
};
use crate::terminal::view::{ConversationRestorationInNewPaneType, Event};
use crate::workspaces::user_workspaces::{HeadlessTeamScope, TeamScope, UserWorkspaces};

/// Describes why a terminal session bootstrap failed.
#[derive(Debug, Clone)]
pub(crate) enum BootstrapError {
    /// The PTY or shell process failed before the bootstrap script completed.
    /// When `reason` is `Some`, the message is
    /// "Shell spawn failed: {reason}. Check the Warp logs for details."
    /// When `reason` is `None`, it is
    /// "Shell spawn failed. Check the Warp logs for details."
    PtySpawnFailed { reason: Option<String> },
    /// The bootstrap script did not complete within the expected time.
    TimedOut,
    /// An unexpected internal error in the bootstrap channel
    /// (e.g. the sender was dropped without sending).
    InternalError,
}

impl std::fmt::Display for BootstrapError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BootstrapError::PtySpawnFailed { reason: Some(r) } => {
                write!(
                    f,
                    "Shell spawn failed: {r}. Check the Warp logs for details."
                )
            }
            BootstrapError::PtySpawnFailed { reason: None } => {
                write!(f, "Shell spawn failed. Check the Warp logs for details.")
            }
            BootstrapError::TimedOut => write!(
                f,
                "Terminal session did not start within the expected time. \
                 Check the Warp logs for details."
            ),
            BootstrapError::InternalError => {
                write!(f, "An unexpected internal error occurred during bootstrap.")
            }
        }
    }
}

impl std::error::Error for BootstrapError {}

/// Describes why an agent's session-sharing request failed.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ShareSessionError {
    /// Connection to the session-sharing server failed.
    #[error("Internal error")]
    Internal(#[source] Arc<anyhow::Error>),
    /// The server rejected the session-sharing request.
    #[error("{0}")]
    Failed(String),
    /// Session sharing is disabled for this user or team.
    #[error(
        "Session sharing is not enabled. This is likely because an administrator has disabled session sharing for your team."
    )]
    Disabled,
    /// The session-sharing request timed out.
    #[error("Timed out waiting for session sharing to start")]
    Timeout,
    /// The session-sharing channel was dropped before completing.
    #[error("Session sharing was interrupted")]
    Interrupted,
}

const TERMINAL_SESSION_BOOTSTRAP_TIMEOUT: Duration = Duration::from_secs(60);
/// Allows the network deadline to expire and deliver its failure before the fallback wait ends.
const TERMINAL_SESSION_SHARE_DELAY: Duration =
    AMBIENT_SESSION_STARTUP_TIMEOUT.saturating_add(Duration::from_secs(5));

/// Whether to wait for a requested share, which is skipped when the server runs behind ngrok.
fn sharing_expected(should_share: bool) -> bool {
    should_share && !warp_core::channel::ChannelState::server_root_url().contains("ngrok")
}

/// Options for creating the terminal view before constructing a [`TerminalDriver`].
pub(crate) struct TerminalDriverOptions<'a> {
    pub working_dir: PathBuf,
    pub env_vars: HashMap<OsString, OsString>,
    pub should_share: bool,
    pub task_id: Option<AmbientAgentTaskId>,
    pub conversation_restoration: Option<ConversationRestorationInNewPaneType>,
    pub team_scope: Option<&'a HeadlessTeamScope>,
}

pub(super) struct PrewarmedTaskBinding<'a> {
    pub task_id: AmbientAgentTaskId,
    pub working_dir: PathBuf,
    pub team_scope: &'a HeadlessTeamScope,
    pub share_requests: Vec<ShareRequest>,
    pub should_share: bool,
    pub restored_conversation_id: Option<AIConversationId>,
}

/// Events emitted by [`TerminalDriver`] for [`super::AgentDriver`] to react to.
pub(crate) enum TerminalDriverEvent {
    /// Terminal bootstrap is taking unusually long.
    SlowBootstrap,
    /// The terminal session has established a shared session.
    EstablishedSharedSession {
        session_id: session_sharing_protocol::common::SessionId,
        join_url: String,
        established_at: DateTime<Utc>,
    },
    /// A shared-session viewer sent input into this session: a command run in it, raw PTY bytes,
    /// or an edit to the shared input. Emitted regardless of whether anything is listening.
    SharedSessionViewerInput,
}

struct WaitingCommand {
    exit_tx: oneshot::Sender<Result<ExitCode, AgentDriverError>>,
    started_block_id: Option<BlockId>,
}

/// Manages the terminal session lifecycle for the agent driver.
///
/// Responsibilities:
/// - Monitoring for terminal bootstrapping to be done
/// - Configuring session sharing and applying guest requests
/// - Executing commands in the session
/// - Detecting block completion
pub(crate) struct TerminalDriver {
    terminal_view: ViewHandle<TerminalView>,
    pane_group: Option<ViewHandle<PaneGroup>>,
    #[cfg(test)]
    pub(super) launch_env_vars_for_test: Option<HashMap<OsString, OsString>>,
    /// Sender half of the bootstrap result channel. Exactly one of
    /// `SessionBootstrapped`, `PtySpawnFailed`, or `Exited` (pre-bootstrap)
    /// will send the outcome; all others no-op after the first send.
    bootstrap_tx: Option<oneshot::Sender<Result<(), BootstrapError>>>,
    /// Receiver half consumed by `wait_for_session_bootstrapped`.
    bootstrap_rx: Option<oneshot::Receiver<Result<(), BootstrapError>>>,
    /// The session ID once sharing has been established.
    shared_session_id: Option<SessionId>,
    shared_session_start: Option<SetupTimestamp>,
    /// Receiver for the session sharing result. Present when sharing is expected
    /// and `wait_for_session_shared` has not yet been called.
    session_share_rx: Option<oneshot::Receiver<Result<(), ShareSessionError>>>,
    session_share_tx: Option<oneshot::Sender<Result<(), ShareSessionError>>>,
    session_share_failure_rx: Option<oneshot::Receiver<ShareSessionError>>,
    session_share_failure_tx: Option<oneshot::Sender<ShareSessionError>>,
    pending_share_requests: Vec<ShareRequest>,
    /// Resolves the in-flight command's exit status. Sent `Ok` when the
    /// command's block completes, or
    /// `Err(AgentDriverError::SetupCommandExitedShell)` if the shell process
    /// exits while the command is still running.
    waiting_command: Option<WaitingCommand>,

    /// State for the pending command we're expecting to start executing.
    /// The `String` is the expected command text, and the sender is used
    /// to send the block ID to the waiting caller (or a shell-exit error if
    /// the shell dies before the command starts).
    pending_command_start: Option<(String, oneshot::Sender<Result<BlockId, AgentDriverError>>)>,

    /// True once the shell process backing this session has exited
    /// post-bootstrap. No further commands can execute, so
    /// [`Self::execute_command`] fails fast with
    /// [`AgentDriverError::SetupCommandExitedShell`].
    shell_exited: bool,

    /// The most recently submitted command (secret-redacted), used to
    /// attribute a shell exit to the command that caused it. When the shell
    /// dies mid-command, the exit path force-finishes the command's block
    /// (with exit code 0) before `Event::Exited` is delivered, so at exit
    /// time this — not any still-pending command — names the culprit.
    ///
    /// Stored redacted because it flows into error reports (server task
    /// status, Sentry) via [`AgentDriverError::SetupCommandExitedShell`].
    last_command: Option<String>,
    last_command_block_id: Option<BlockId>,
    last_command_output: Option<String>,
}

impl Entity for TerminalDriver {
    type Event = TerminalDriverEvent;
}

/// Create the terminal window and extract the [`ViewHandle<TerminalView>`].
///
/// This is separate from [`TerminalDriver::new`] because [`AppContext::add_model`]
/// requires an infallible constructor; the fallible window/view creation must happen first.
fn create_terminal_view(
    options: TerminalDriverOptions<'_>,
    ctx: &mut AppContext,
) -> Result<(ViewHandle<TerminalView>, ViewHandle<PaneGroup>), AgentDriverError> {
    let is_shared_session_creator = if options.should_share {
        IsSharedSessionCreator::Yes {
            source: SharedSessionSource::ambient_agent(options.task_id.map(|t| t.to_string())),
        }
    } else {
        IsSharedSessionCreator::No
    };

    let initial_team_uid = options.team_scope.and_then(TeamScope::team_uid);
    let (_, root_view) = open_new_with_workspace_source(
        NewWorkspaceSource::Session {
            options: Box::new(NewTerminalOptions {
                is_shared_session_creator,
                initial_directory: Some(options.working_dir),
                env_vars: options.env_vars,
                conversation_restoration: options.conversation_restoration,
                ..Default::default()
            }),
            initial_team_uid,
        },
        ctx,
    );

    let pane_group = root_view
        .as_ref(ctx)
        .workspace_view()
        .ok_or(AgentDriverError::TerminalUnavailable)?
        .as_ref(ctx)
        .active_tab_pane_group()
        .clone();
    let terminal_view = pane_group
        .as_ref(ctx)
        .active_session_view(ctx)
        .ok_or(AgentDriverError::TerminalUnavailable)?;
    Ok((terminal_view, pane_group))
}

impl TerminalDriver {
    /// Create a terminal view from the given options and wrap it in a new `TerminalDriver` model.
    pub(crate) fn create(
        options: TerminalDriverOptions<'_>,
        ctx: &mut AppContext,
    ) -> Result<ModelHandle<Self>, AgentDriverError> {
        #[cfg(test)]
        let launch_env_vars_for_test = options.env_vars.clone();
        let should_share = options.should_share;
        let task_id = options.task_id;
        let working_dir = options.working_dir.clone();
        let (terminal_view, pane_group) = create_terminal_view(options, ctx)?;
        let driver =
            ctx.add_model(|ctx| Self::new(terminal_view, should_share, task_id, working_dir, ctx));
        driver.update(ctx, |driver, _| driver.pane_group = Some(pane_group));
        #[cfg(test)]
        driver.update(ctx, |driver, _| {
            driver.launch_env_vars_for_test = Some(launch_env_vars_for_test);
        });
        Ok(driver)
    }

    pub(super) fn session_path(&self, ctx: &AppContext) -> Option<String> {
        self.terminal_view.read(ctx, |terminal, ctx| {
            let session = terminal
                .active_block_session_id()
                .and_then(|id| terminal.sessions_model().as_ref(ctx).get(id))?;
            session.path().clone()
        })
    }

    /// Wrap an already-created terminal view in a new `TerminalDriver` model.
    ///
    /// Unlike [`Self::create`], this does not open a new window — it reuses an
    /// existing view (e.g. a docker sandbox pane). Session sharing is disabled
    /// and no task ID is associated.
    pub(crate) fn create_from_existing_view(
        terminal_view: ViewHandle<TerminalView>,
        ctx: &mut AppContext,
    ) -> ModelHandle<Self> {
        ctx.add_model(|ctx| Self::new(terminal_view, false, None, PathBuf::default(), ctx))
    }

    /// Set up event subscriptions and session-sharing conditions for an
    /// already-created terminal view.
    fn new(
        terminal_view: ViewHandle<TerminalView>,
        should_share: bool,
        task_id: Option<AmbientAgentTaskId>,
        working_dir: PathBuf,
        ctx: &mut ModelContext<Self>,
    ) -> Self {
        // Create a oneshot channel for session sharing when sharing is expected.
        // When sharing is disabled (or running against ngrok), leave both halves
        // as None so that `wait_for_session_shared` returns immediately.
        let (session_share_tx, session_share_rx) = if sharing_expected(should_share) {
            if !FeatureFlag::CreatingSharedSessions.is_enabled() {
                // Session sharing was requested but the feature is not enabled for this
                // user/team (typically an enterprise/admin setting). Fail immediately
                // with a clear error rather than waiting for a timeout.
                log::warn!(
                    "Session sharing requested but the CreatingSharedSessions feature flag \
                     is not enabled. This is likely due to a team administrator disabling \
                     session sharing."
                );
                let (tx, rx) = oneshot::channel();
                let _ = tx.send(Err(ShareSessionError::Disabled));
                (None, Some(rx))
            } else {
                log::info!("Waiting for requested session sharing to start");
                let (tx, rx) = oneshot::channel();
                (Some(tx), Some(rx))
            }
        } else {
            (None, None)
        };

        // Set the task_id and attachments download dir on the AI controller right away
        // so they're available for session sharing and file downloads.
        // Only set the download dir when a task_id is present (cloud mode),
        // since attachments require a task to fetch presigned URLs.
        if let Some(tid) = task_id {
            let attachments_dir = attachments_download_dir(&working_dir);
            terminal_view.update(ctx, |terminal, ctx| {
                terminal.ai_controller().update(ctx, |controller, ctx| {
                    controller.set_ambient_agent_task_id(Some(tid), ctx);
                    controller.set_attachments_download_dir(attachments_dir);
                });
            });
        }

        let (session_share_failure_tx, session_share_failure_rx) = oneshot::channel();
        ctx.subscribe_to_view(&terminal_view, move |me, _, event, ctx| {
            me.handle_terminal_view_event(event, ctx);
        });

        let (bootstrap_tx_inner, bootstrap_rx) = oneshot::channel::<Result<(), BootstrapError>>();

        // If bootstrap already completed before we subscribed, resolve the
        // channel immediately so `wait_for_session_bootstrapped` doesn't block.
        let already_bootstrapped = terminal_view.read(ctx, |terminal, _| {
            terminal
                .model
                .lock()
                .block_list()
                .is_bootstrapping_precmd_done()
        });
        let bootstrap_tx = if already_bootstrapped {
            let _ = bootstrap_tx_inner.send(Ok(()));
            None
        } else {
            Some(bootstrap_tx_inner)
        };

        Self {
            terminal_view,
            pane_group: None,
            #[cfg(test)]
            launch_env_vars_for_test: None,
            bootstrap_tx,
            bootstrap_rx: Some(bootstrap_rx),
            shared_session_id: None,
            shared_session_start: None,
            session_share_rx,
            session_share_tx,
            session_share_failure_rx: Some(session_share_failure_rx),
            session_share_failure_tx: Some(session_share_failure_tx),
            pending_share_requests: Vec::new(),
            waiting_command: None,
            pending_command_start: None,
            shell_exited: false,
            last_command: None,
            last_command_block_id: None,
            last_command_output: None,
        }
    }

    /// Get a handle to the backing terminal view.
    pub fn terminal_view(&self) -> &ViewHandle<TerminalView> {
        &self.terminal_view
    }

    pub(super) fn shared_session_start(&self) -> Option<SetupTimestamp> {
        self.shared_session_start
    }

    pub(crate) fn pane_group(&self) -> Option<&ViewHandle<PaneGroup>> {
        self.pane_group.as_ref()
    }

    pub(super) fn bind_prewarmed_task(
        &mut self,
        binding: PrewarmedTaskBinding<'_>,
        ctx: &mut ModelContext<Self>,
    ) -> Result<(), AgentDriverError> {
        let PrewarmedTaskBinding {
            task_id,
            working_dir,
            team_scope,
            share_requests,
            should_share,
            restored_conversation_id,
        } = binding;
        let should_share = sharing_expected(should_share);
        if should_share && !FeatureFlag::CreatingSharedSessions.is_enabled() {
            return Err(AgentDriverError::ShareSessionFailed {
                error: ShareSessionError::Disabled,
            });
        }
        let window_id = self.terminal_view.window_id(ctx);
        UserWorkspaces::handle(ctx).update(ctx, |workspaces, ctx| {
            workspaces.set_window_team_uid(window_id, team_scope.team_uid(), ctx);
        });
        self.terminal_view.update(ctx, |terminal, ctx| {
            terminal.ai_controller().update(ctx, |controller, ctx| {
                controller.set_ambient_agent_task_id(Some(task_id), ctx);
                controller.set_attachments_download_dir(attachments_download_dir(&working_dir));
                controller.bind_native_prompt_conversation(restored_conversation_id, ctx);
            });
            terminal
                .model
                .lock()
                .set_shared_session_source(SharedSessionSource::ambient_agent(Some(
                    task_id.to_string(),
                )));
        });
        self.pending_share_requests = share_requests;
        self.shared_session_start = None;
        let (failure_tx, failure_rx) = oneshot::channel();
        self.session_share_failure_tx = Some(failure_tx);
        self.session_share_failure_rx = Some(failure_rx);
        if should_share {
            let (tx, rx) = oneshot::channel();
            self.session_share_tx = Some(tx);
            self.session_share_rx = Some(rx);
            self.terminal_view.update(ctx, |terminal, ctx| {
                terminal.attempt_to_share_session(
                    SharedSessionScrollbackType::All,
                    None,
                    SharedSessionSource::ambient_agent(Some(task_id.to_string())),
                    false,
                    ctx,
                );
            });
        }
        Ok(())
    }

    /// Provide mutable access to the terminal view through a closure.
    pub fn with_terminal_view(
        &self,
        ctx: &mut ModelContext<Self>,
        f: impl FnOnce(&mut TerminalView, &mut warpui::ViewContext<TerminalView>),
    ) {
        self.terminal_view.update(ctx, f);
    }

    /// Request that the terminal session be shared with the given participants.
    ///
    /// This has no effect if the session is not being shared.
    pub fn add_share_requests(
        &mut self,
        share_requests: impl IntoIterator<Item = ShareRequest>,
        ctx: &mut ModelContext<Self>,
    ) {
        self.pending_share_requests.extend(share_requests);
        if self.shared_session_id.is_some() {
            self.apply_share_requests(ctx);
        }
    }

    /// Apply pending session-sharing guest requests.
    fn apply_share_requests(&mut self, ctx: &mut ModelContext<Self>) {
        if self.pending_share_requests.is_empty() {
            return;
        }

        let share_requests = std::mem::take(&mut self.pending_share_requests);
        self.terminal_view.update(ctx, |terminal_view, ctx| {
            let mut viewer_emails = Vec::new();
            let mut editor_emails = Vec::new();

            for request in share_requests {
                let role = match request.access_level {
                    ShareAccessLevel::View => Role::Reader,
                    ShareAccessLevel::Edit => Role::Executor,
                };

                match request.subject {
                    ShareSubject::Team => {
                        if let Some(team_uid) = UserWorkspaces::as_ref(ctx)
                            .team_for_view(ctx)
                            .map(|team| team.uid)
                        {
                            terminal_view.update_session_team_permissions(
                                Some(role),
                                team_uid.to_string(),
                                ctx,
                            );
                        }
                    }
                    ShareSubject::Public => {
                        // Apply an anyone-with-link ACL at the requested role.
                        // This uses the same path as the share modal's
                        // "anyone with link" toggle. The workspace-level
                        // anyone-with-link setting on the server still gates
                        // whether the ACL write succeeds.
                        terminal_view.update_session_link_permissions(Some(role), ctx);
                    }
                    ShareSubject::User { email } => match request.access_level {
                        ShareAccessLevel::View => viewer_emails.push(email),
                        ShareAccessLevel::Edit => editor_emails.push(email),
                    },
                }
            }

            if !viewer_emails.is_empty() {
                terminal_view.add_guests(viewer_emails, Role::Reader, ctx);
            }
            if !editor_emails.is_empty() {
                terminal_view.add_guests(editor_emails, Role::Executor, ctx);
            }
        });
    }

    /// Submit `text` to the active CLI agent on the terminal PTY using the
    /// agent-specific submission strategy.
    ///
    /// Used to send exit commands to third-party harnesses.
    pub(super) fn send_text_to_cli(&self, text: String, ctx: &mut ModelContext<Self>) {
        self.terminal_view.update(ctx, |terminal, ctx| {
            terminal.submit_text_to_cli_agent_pty(text, ctx);
        });
    }

    /// Sends a raw Enter (`\r`) to the CLI agent's PTY, bypassing the normal
    /// rich-input submission pipeline (which no-ops on empty text). Used to
    /// retry a bare Enter during harness exit escalation — e.g. in case a
    /// prior exit write was silently dropped, or to dismiss a confirmation
    /// prompt.
    pub(super) fn send_bare_enter_to_cli(&self, ctx: &mut ModelContext<Self>) {
        self.terminal_view.update(ctx, |terminal, ctx| {
            terminal.submit_bare_enter_to_cli_agent_pty(ctx);
        });
    }

    /// Sends a raw Ctrl-C (`\x03`) to the PTY, interrupting the foreground process group. Unlike
    /// [`Self::send_bare_enter_to_cli`] this does not require a CLI agent session, so it also
    /// reaches harnesses that run as plain commands in the session.
    pub(super) fn send_interrupt_to_pty(&self, ctx: &mut ModelContext<Self>) {
        self.terminal_view.update(ctx, |terminal, ctx| {
            terminal.write_to_pty(b"\x03".to_vec(), ctx);
        });
    }

    /// The pty's shell process info for this terminal, if the shell has been
    /// spawned and hasn't exited. Used to locate the actual foreground
    /// process group when force-killing a harness that didn't exit
    /// gracefully.
    pub(super) fn shell_process_info(&self, ctx: &AppContext) -> Option<ShellProcessInfo> {
        let terminal = self.terminal_view.as_ref(ctx);
        terminal.model.lock().shell_process_info().copied()
    }

    /// How this terminal's shell was launched, once the session has resolved it.
    pub(super) fn active_shell_launch_data(&self, ctx: &AppContext) -> Option<ShellLaunchData> {
        let terminal = self.terminal_view.as_ref(ctx);
        terminal.model.lock().active_shell_launch_data().cloned()
    }

    /// Return a snapshot of the block with the given ID.
    pub fn block_snapshot(&self, block_id: &BlockId, ctx: &AppContext) -> Option<SerializedBlock> {
        let terminal = self.terminal_view.as_ref(ctx);
        let model = terminal.model.lock();
        model
            .block_list()
            .block_with_id(block_id)
            .map(SerializedBlock::from)
    }

    /// Full visible plaintext of `block_id`'s active grid (no ANSI escape
    /// sequences; secrets obfuscated). Used by the harness output monitor
    /// to detect whether the block has stalled — two byte-identical
    /// snapshots taken N seconds apart imply the harness has produced no
    /// new output and no spinner activity.
    ///
    /// When the block is in [`BlockState::BeforeExecution`] (preexec has not
    /// fired yet), terminal output — including shell continuation prompts such
    /// as `dquote>` from unbalanced quotes — is routed to the command/header
    /// grid rather than the output grid. We read from there in that state so
    /// stall detection can observe a stuck continuation prompt.
    ///
    /// We intentionally pass `None` for `max_rows` so we compare the entire
    /// visible output; capping the row count could falsely report "stalled"
    /// when content scrolled below the cap actually changed.
    pub fn block_output_plaintext(&self, block_id: &BlockId, ctx: &AppContext) -> Option<String> {
        let terminal = self.terminal_view.as_ref(ctx);
        let model = terminal.model.lock();
        let block = model.block_list().block_with_id(block_id)?;
        let grid = if block.state() == BlockState::BeforeExecution {
            block.prompt_and_command_grid()
        } else {
            block.output_grid()
        };
        Some(grid.contents_to_string(
            false, // include_escape_sequences
            None,  // max_rows: full visible output
        ))
    }

    pub fn find_first_match_in_block_output(
        &self,
        block_id: &BlockId,
        dfas: &RegexDFAs,
        ctx: &AppContext,
    ) -> Option<BlockOutputMatch> {
        let terminal = self.terminal_view.as_ref(ctx);
        let model = terminal.model.lock();
        let block = model.block_list().block_with_id(block_id)?;
        let grid = block.output_grid();
        let m = grid.find(dfas).next()?;
        let handler = grid.grid_handler();
        let matched_text = handler.bounds_to_string(
            *m.start(),
            *m.end(),
            false, // include_esc_sequences
            RespectObfuscatedSecrets::Yes,
            false, // force_secrets_obfuscated
            RespectDisplayedOutput::Yes,
        );
        let cols = handler.columns();
        let row_start = Point::new(m.start().row, 0);
        let row_end = Point::new(m.end().row, cols.saturating_sub(1));
        let excerpt = handler.bounds_to_string(
            row_start,
            row_end,
            false,
            RespectObfuscatedSecrets::Yes,
            false,
            RespectDisplayedOutput::Yes,
        );
        Some(BlockOutputMatch {
            matched_text: matched_text.trim().to_owned(),
            excerpt: excerpt.trim().to_owned(),
        })
    }

    /// Captures bounded, secret-redacted output from the failing command's output grid.
    fn capture_shell_exit_output(&self, ctx: &AppContext) -> Option<String> {
        self.last_command.as_ref()?;
        let tracked_block_id = self
            .waiting_command
            .as_ref()
            .and_then(|command| command.started_block_id.as_ref())
            .or(self.last_command_block_id.as_ref());
        let raw = self.terminal_view.read(ctx, |terminal, _| {
            let model = terminal.model.lock();
            let block_list = model.block_list();
            let block = match tracked_block_id {
                Some(block_id) => block_list.block_with_id(block_id)?,
                None => block_list.active_block(),
            };
            Some(block.output_grid().contents_to_string(false, None))
        })?;
        let mut redacted = raw;
        redact_secrets(&mut redacted);
        let prepared = failure_output::prepare_failure_output(
            &redacted,
            environment::SETUP_COMMAND_OUTPUT_TRUNCATION_MARKER,
        );
        (!prepared.is_empty()).then_some(prepared)
    }

    /// The error reported for commands affected by a shell exit, attributing
    /// the most recently submitted command as the cause.
    fn shell_exited_error(&self) -> AgentDriverError {
        AgentDriverError::SetupCommandExitedShell {
            command: self
                .last_command
                .clone()
                .unwrap_or_else(|| "<unknown>".to_string()),
            output: self.last_command_output.clone(),
        }
    }

    /// Execute a command in the terminal and return a future that resolves to a
    /// [`CommandHandle`] once the command starts executing.
    pub fn execute_command(
        &mut self,
        command: &str,
        ctx: &mut ModelContext<Self>,
    ) -> Result<
        impl Future<Output = Result<CommandHandle, AgentDriverError>> + use<>,
        AgentDriverError,
    > {
        // The shell process has exited, so no further commands can run in
        // this session. Fail fast with the shell-exit error so callers
        // (e.g. environment setup) report the failure instead of waiting
        // forever on a command that can never start.
        if self.shell_exited {
            return Err(self.shell_exited_error());
        }

        let (exit_tx, exit_rx) = oneshot::channel::<Result<ExitCode, AgentDriverError>>();
        let (start_tx, start_rx) = oneshot::channel::<Result<BlockId, AgentDriverError>>();

        // We should not be able to execute a command while we are still waiting on another one.
        // This is enforced by the caller by waiting on rx before continuing.
        if self.waiting_command.is_some() || self.pending_command_start.is_some() {
            return Err(AgentDriverError::InvalidRuntimeState);
        }

        let command_string = command.to_string();
        let command_id = Uuid::new_v4();
        let submitted_at = Instant::now();
        let session_id = self.shared_session_id;
        log::info!(
            "Terminal command lifecycle: event=submitted command_id={command_id} session_id={session_id:?}"
        );
        // Store a secret-redacted copy for shell-exit attribution: the text
        // flows into error reports (server task status, Sentry) if the shell
        // dies, so never retain the raw command here.
        let mut redacted_command = command_string.clone();
        redact_secrets(&mut redacted_command);
        redact_secrets_in_string(&mut redacted_command);
        self.last_command = Some(redacted_command);
        self.last_command_block_id = None;
        self.last_command_output = None;
        self.terminal_view.update(ctx, |terminal, ctx| {
            self.waiting_command = Some(WaitingCommand {
                exit_tx,
                started_block_id: None,
            });
            self.pending_command_start = Some((command_string, start_tx));
            terminal.execute_command_or_set_pending(command, ctx);
        });

        Ok(async move {
            let block_id = start_rx
                .await
                .map_err(|_| AgentDriverError::InvalidRuntimeState)??;
            log::info!(
                "Terminal command lifecycle: event=started command_id={command_id} session_id={session_id:?} block_id={block_id:?} elapsed_ms={}",
                submitted_at.elapsed().as_millis()
            );
            Ok(CommandHandle {
                exit_status_rx: exit_rx,
                block_id,
                command_id,
                submitted_at,
                session_id,
            })
        })
    }

    /// Execute a command through the active session's in-band command
    /// executor, without adding a block to the user-visible blocklist.
    ///
    /// Intended for silent probes (e.g. `test -d`) that the agent needs to
    /// drive through the terminal session (so they run against the correct
    /// filesystem, including inside a Docker sandbox) but should not clutter
    /// the user's command history.
    pub fn execute_silent_command(
        &self,
        command: String,
        ctx: &ModelContext<Self>,
    ) -> impl Future<Output = Result<CommandOutput, AgentDriverError>> + use<> {
        let session = self.terminal_view.read(ctx, |terminal, app| {
            terminal
                .active_block_session_id()
                .and_then(|id| terminal.sessions_model().as_ref(app).get(id))
        });
        async move {
            let session = session.ok_or(AgentDriverError::InvalidRuntimeState)?;
            session
                .execute_command(&command, None, None, ExecuteCommandOptions::default())
                .await
                .map_err(|e| {
                    log::warn!("silent command failed: {e:#}");
                    AgentDriverError::InvalidRuntimeState
                })
        }
    }

    /// Returns the shell type of the active terminal session, if known.
    pub fn active_session_shell_type(&self, ctx: &AppContext) -> Option<ShellType> {
        self.terminal_view
            .read(ctx, |terminal, app| terminal.active_session_shell_type(app))
    }

    /// Build the shell-aware `cd <escaped>` command for the active session.
    ///
    /// Shared between [`Self::cd`] and [`Self::cd_silent`] so both paths use
    /// the same [`ShellFamily::shell_escape`] logic (posix single-quoting,
    /// fish backslash, pwsh double-quote doubling) and don't drift.
    fn build_cd_command(&self, target: &str, ctx: &AppContext) -> String {
        let shell_family = self.terminal_view.read(ctx, |terminal, app| {
            terminal
                .active_session_shell_type(app)
                .map(ShellFamily::from)
                .unwrap_or(ShellFamily::Posix)
        });
        let escaped_target = shell_family.shell_escape(target);
        format!("cd {escaped_target}")
    }

    /// Change directory within the active terminal session.
    pub fn cd(
        &mut self,
        target: &str,
        ctx: &mut ModelContext<Self>,
    ) -> Result<
        impl Future<Output = Result<CommandHandle, AgentDriverError>> + use<>,
        AgentDriverError,
    > {
        let cd_command = self.build_cd_command(target, ctx);
        self.execute_command(&cd_command, ctx)
    }

    /// Change directory within the active terminal session, silently — no
    /// visible block is added to the user-facing blocklist.
    ///
    /// Uses the same shell-aware escaping as [`Self::cd`] but dispatches
    /// through [`Self::execute_silent_command`]. Intended for callers that
    /// need to position the session's CWD as an implementation detail of a
    /// larger setup step (e.g. positioning the session before running
    /// silent probes).
    pub fn cd_silent(
        &self,
        target: &str,
        ctx: &ModelContext<Self>,
    ) -> impl Future<Output = Result<CommandOutput, AgentDriverError>> + use<> {
        let cd_command = self.build_cd_command(target, ctx);
        self.execute_silent_command(cd_command, ctx)
    }

    /// The current working directory of the active terminal session, if known.
    #[allow(dead_code)]
    pub fn current_directory(&self, ctx: &AppContext) -> Option<PathBuf> {
        // TODO(ben): This should handle non-local paths.
        self.terminal_view
            .as_ref(ctx)
            .active_session_path_if_local(ctx)
    }

    /// Returns a future that resolves when the session has bootstrapped.
    ///
    /// The bootstrap result channel carries `Ok(())` on success or
    /// `Err(BootstrapError)` on failure. If the channel times out, the error
    /// is `BootstrapError::TimedOut`.
    pub fn wait_for_session_bootstrapped(
        &mut self,
    ) -> impl Future<Output = Result<(), BootstrapError>> + use<> {
        let bootstrap_rx = self.bootstrap_rx.take();

        async move {
            if let Some(rx) = bootstrap_rx {
                // Map channel cancellation (sender dropped without sending)
                // to InternalError — this shouldn't happen in practice.
                let inner = async move { rx.await.unwrap_or(Err(BootstrapError::InternalError)) };
                match inner.with_timeout(TERMINAL_SESSION_BOOTSTRAP_TIMEOUT).await {
                    Ok(result) => result,
                    Err(_timeout) => Err(BootstrapError::TimedOut),
                }
            } else {
                // bootstrap_rx already consumed — shouldn't happen in normal flow.
                Err(BootstrapError::InternalError)
            }
        }
    }

    /// Returns a future that resolves when (optional) session sharing has started.
    ///
    /// This is separate from `wait_for_session_bootstrapped` so that callers can:
    /// - wait for terminal bootstrap early (e.g. before starting MCP servers)
    /// - wait for session sharing later (e.g. right before running visible commands)
    pub fn wait_for_session_shared(
        &mut self,
    ) -> impl Future<Output = Result<(), AgentDriverError>> + use<> {
        let rx = self.session_share_rx.take();

        async move {
            let Some(rx) = rx else {
                // Sharing is disabled or already resolved.
                return Ok(());
            };

            match rx.with_timeout(TERMINAL_SESSION_SHARE_DELAY).await {
                Ok(Ok(Ok(()))) => Ok(()),
                Ok(Ok(Err(error))) => Err(AgentDriverError::ShareSessionFailed { error }),
                Ok(Err(_canceled)) => Err(AgentDriverError::ShareSessionFailed {
                    error: ShareSessionError::Interrupted,
                }),
                Err(_timeout) => Err(AgentDriverError::ShareSessionFailed {
                    error: ShareSessionError::Timeout,
                }),
            }
        }
    }

    pub fn wait_for_session_share_failure(
        &mut self,
    ) -> impl Future<Output = AgentDriverError> + use<> {
        let rx = self.session_share_failure_rx.take();

        async move {
            let error = match rx {
                Some(rx) => match rx.await {
                    Ok(error) => error,
                    Err(_) => std::future::pending().await,
                },
                None => std::future::pending().await,
            };
            AgentDriverError::ShareSessionFailed { error }
        }
    }

    pub fn replace_shell(
        &mut self,
        working_dir: PathBuf,
        env_vars: HashMap<OsString, OsString>,
        ctx: &mut ModelContext<Self>,
    ) -> impl Future<Output = Result<(), BootstrapError>> + use<> {
        let (bootstrap_tx, bootstrap_rx) = oneshot::channel();
        let (complete_tx, complete_rx) = oneshot::channel();
        self.bootstrap_rx = Some(bootstrap_rx);
        let rx = self.terminal_view.update(ctx, |terminal, ctx| {
            terminal.replace_shell(working_dir, env_vars, ctx)
        });
        ctx.spawn(
            async move {
                match rx.await {
                    Ok(result) => result.map_err(|error| BootstrapError::PtySpawnFailed {
                        reason: Some(format!("{error:#}")),
                    }),
                    Err(_) => Err(BootstrapError::InternalError),
                }
            },
            move |_, result, _| {
                let _ = bootstrap_tx.send(result.clone());
                let _ = complete_tx.send(result);
            },
        );
        async move {
            complete_rx
                .await
                .unwrap_or(Err(BootstrapError::InternalError))
        }
    }

    pub fn extend_shared_session_retention(
        &mut self,
        reason: SessionRetentionReason,
        ctx: &mut ModelContext<Self>,
    ) {
        let result = self.terminal_view.try_update(ctx, |terminal, ctx| {
            if !terminal
                .model
                .lock()
                .shared_session_status()
                .is_active_sharer()
            {
                log::warn!(
                    "Tried to extend shared session retention before sharing was active: {reason:?}"
                );
                return;
            }

            log::info!("Emitting request to extend shared session retention: {reason:?}");
            ctx.emit(Event::ExtendSessionRetention { reason });
        });
        report_if_error!(
            result.context("Could not extend shared session retention"),
            extra: { "retention_reason" => ?reason }
        );
    }
}

/// The first DFA match returned by
/// [`TerminalDriver::find_first_match_in_block_output`].
///
/// `matched_text` is the exact substring from the grid (no ANSI escapes),
/// used by the harness output monitor to map the hit back to the originating
/// pattern. `excerpt` is the full row(s) containing the match, also as
/// plaintext, suitable for surfacing in user-visible error messages.
#[derive(Debug, Clone)]
pub(crate) struct BlockOutputMatch {
    pub matched_text: String,
    pub excerpt: String,
}

/// A handle to a running terminal command.
///
/// Resolves to the command's [`ExitCode`] when the block completes.
/// Also carries the [`BlockId`] so callers can retrieve the block snapshot
/// after completion.
pub(crate) struct CommandHandle {
    exit_status_rx: oneshot::Receiver<Result<ExitCode, AgentDriverError>>,
    block_id: BlockId,
    command_id: Uuid,
    submitted_at: Instant,
    session_id: Option<SessionId>,
}

impl CommandHandle {
    /// The block ID of the command that was executed.
    pub fn block_id(&self) -> &BlockId {
        &self.block_id
    }
}

impl Future for CommandHandle {
    type Output = Result<ExitCode, AgentDriverError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let result = Pin::new(&mut self.exit_status_rx)
            .poll(cx)
            .map(|result| match result {
                Ok(exit_status) => exit_status,
                Err(_) => Err(AgentDriverError::InvalidRuntimeState),
            });
        if let Poll::Ready(status) = &result {
            log::info!(
                "Terminal command lifecycle: event=finished command_id={} session_id={:?} block_id={:?} elapsed_ms={} exit_code={:?} exit_status_received={}",
                self.command_id,
                self.session_id,
                self.block_id,
                self.submitted_at.elapsed().as_millis(),
                status.as_ref().ok().map(|code| code.value()),
                status.is_ok()
            );
        }
        result
    }
}

impl TerminalDriver {
    /// Handle terminal view events.
    fn handle_terminal_view_event(
        &mut self,
        event: &crate::terminal::view::Event,
        ctx: &mut ModelContext<Self>,
    ) {
        match event {
            crate::terminal::view::Event::SessionBootstrapped => {
                if let Some(tx) = self.bootstrap_tx.take() {
                    let _ = tx.send(Ok(()));
                }
            }
            crate::terminal::view::Event::SharedSessionViewerInput => {
                ctx.emit(TerminalDriverEvent::SharedSessionViewerInput);
            }
            crate::terminal::view::Event::PtySpawnFailed { reason } => {
                // Signal the bootstrap waiter immediately so it doesn't wait
                // for the full 60 s timeout when a spawn failure has already
                // been confirmed.
                if let Some(tx) = self.bootstrap_tx.take() {
                    let _ = tx.send(Err(BootstrapError::PtySpawnFailed {
                        reason: Some(reason.clone()),
                    }));
                }
            }
            crate::terminal::view::Event::Exited => {
                log::warn!(
                    "Terminal command lifecycle: event=shell_exited session_id={:?} pending_start={} waiting_exit={}",
                    self.shared_session_id,
                    self.pending_command_start.is_some(),
                    self.waiting_command.is_some()
                );
                // The shell process exited before bootstrap completed —
                // cancel the wait immediately rather than sitting out the
                // full 60 s timeout. No specific reason is known at this
                // point; the logs will have details.
                if let Some(tx) = self.bootstrap_tx.take() {
                    let _ = tx.send(Err(BootstrapError::PtySpawnFailed { reason: None }));
                }

                // The shell is gone: no further command can start or finish.
                // Fail any in-flight command (e.g. an environment setup
                // command) with the shell-exit error so the run reports the
                // failure instead of hanging until the sandbox is killed.
                if !self.shell_exited {
                    self.last_command_output = self.capture_shell_exit_output(ctx);
                    self.shell_exited = true;
                }
                if let Some((_, sender)) = self.pending_command_start.take() {
                    let _ = sender.send(Err(self.shell_exited_error()));
                }
                if let Some(command) = self.waiting_command.take() {
                    let _ = command.exit_tx.send(Err(self.shell_exited_error()));
                }
            }
            crate::terminal::view::Event::SlowBootstrap => {
                ctx.emit(TerminalDriverEvent::SlowBootstrap);
            }
            crate::terminal::view::Event::EstablishedSharedSession { session_id } => {
                let established = SetupTimestamp::now();
                self.shared_session_start.get_or_insert(established);
                self.shared_session_id = Some(*session_id);
                if let Some(tx) = self.session_share_tx.take() {
                    let _ = tx.send(Ok(()));
                }

                // Apply any pending share requests now that the session is established.
                self.apply_share_requests(ctx);

                ctx.emit(TerminalDriverEvent::EstablishedSharedSession {
                    session_id: *session_id,
                    join_url: shared_session::join_link(session_id),
                    established_at: established.wall,
                });
            }
            crate::terminal::view::Event::FailedToShareSession { reason, cause } => {
                if let Some(tx) = self.session_share_tx.take() {
                    let error = match cause {
                        Some(cause) if cause.is::<SessionSharingStartupTimeout>() => {
                            ShareSessionError::Timeout
                        }
                        Some(cause) => ShareSessionError::Internal(cause.clone()),
                        None => ShareSessionError::Failed(reason.clone()),
                    };
                    let _ = tx.send(Err(error));
                }
            }
            crate::terminal::view::Event::SharedSessionFailed { reason } => {
                if let Some(tx) = self.session_share_failure_tx.take() {
                    let _ = tx.send(ShareSessionError::Failed(reason.clone()));
                }
            }
            crate::terminal::view::Event::ExecuteCommand(event) => {
                if let Some((_expected_command, sender)) = self
                    .pending_command_start
                    .take_if(|(cmd, _)| *cmd == event.command)
                {
                    let block_id = self.terminal_view.read(ctx, |terminal, _| {
                        terminal.model.lock().block_list().active_block_id().clone()
                    });
                    self.last_command_block_id = Some(block_id.clone());
                    if let Some(command) = self.waiting_command.as_mut() {
                        command.started_block_id = Some(block_id.clone());
                    }
                    let _ = sender.send(Ok(block_id));
                }
            }
            crate::terminal::view::Event::BlockCompleted { block, .. } => {
                // Missing preexec hooks leave did_execute false even for commands that ran.
                if let Some(command) = self
                    .waiting_command
                    .take_if(|command| command.started_block_id.as_ref() == Some(&block.id))
                {
                    let _ = command.exit_tx.send(Ok(block.exit_code));
                } else if let Some(command) = self.waiting_command.as_ref() {
                    log::info!(
                        "Ignoring terminal block completion while waiting for command: completed_block_id={:?} started_block_id={:?}",
                        block.id,
                        command.started_block_id
                    );
                }
            }
            _ => (),
        }
    }
}

#[cfg(test)]
#[path = "terminal_tests.rs"]
mod tests;

#[cfg(all(test, unix))]
#[path = "assignment_commands_tests.rs"]
mod assignment_commands_tests;

#[cfg(test)]
#[path = "powershell_setup_tests.rs"]
mod powershell_setup_tests;
