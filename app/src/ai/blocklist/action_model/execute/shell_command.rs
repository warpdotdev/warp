use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use chrono::{DateTime, Local};
use futures::channel::oneshot;
use futures::future::BoxFuture;
use futures::{FutureExt, select};
use futures_lite::pin;
use itertools::Itertools;
use parking_lot::{FairMutex, Mutex};
use warp_core::command::ExitCode;
use warp_core::execution_mode::AppExecutionMode;
use warp_features::FeatureFlag;
use warp_terminal::event::ObservedExitStatus;
use warp_util::path::ShellFamily;
use warpui::r#async::{Spawnable, Timer};
use warpui::{Entity, EntityId, ModelContext, ModelHandle, SingletonEntity};

use super::lrc_activity::{LrcActivityMonitor, SAMPLE_INTERVAL};
use super::{ActionExecution, AnyActionExecution, ExecuteActionInput, PreprocessActionInput};
use crate::TelemetryEvent;
use crate::ai::blocklist::BlocklistAIPermissions;
use crate::ai::blocklist::action_model::recording_controller::RecordingController;
use crate::ai::blocklist::permissions::CommandExecutionPermission;
use crate::terminal::TerminalModel;
use crate::terminal::event::BlockMetadataReceivedEvent;
use crate::terminal::model::block::{
    Block, BlockId, BlockState, CURSOR_MARKER, formatted_terminal_contents_for_input,
};
use crate::terminal::model::session::SessionType;
use crate::terminal::model::session::active_session::ActiveSession;
use crate::terminal::model_events::{ModelEvent, ModelEventDispatcher};
use crate::terminal::shell::ShellType;
use crate::workspaces::user_workspaces::TeamContext;
use ai::agent::action::AIAgentActionType;
use ai::agent::action::AIAgentPtyWriteMode;
use ai::agent::action::ShellCommandDelay;
use ai::agent::action_result::AIAgentActionResultType;
use ai::agent::action_result::LrcActivity;
use ai::agent::action_result::ReadShellCommandOutputResult;
use ai::agent::action_result::RequestCommandOutputResult;
use ai::agent::action_result::ShellCommandError;
use ai::agent::action_result::TransferShellCommandControlToUserResult;
use ai::agent::action_result::WriteToLongRunningShellCommandResult;
use ai_types::AIAgentActionId;
use ai_types::AIConversationId;
use cloud_object_models::WriteToPtyPermission;
use warp_core::send_telemetry_from_ctx;

pub struct ShellCommandExecutor {
    active_session: ModelHandle<ActiveSession>,
    block_finished_senders: HashMap<BlockSelector, oneshot::Sender<()>>,
    /// Senders used by the `Check now` affordance to force a long-running shell command's
    /// pending poll future to resolve immediately with a fresh snapshot, bypassing the
    /// agent-set timeout.
    force_refresh_senders: HashMap<BlockSelector, oneshot::Sender<()>>,
    /// Senders that resolve a pending poll with the outcome of a cloud shell recovery when the
    /// awaited command terminated the shell, instead of letting it complete as a normal block.
    shell_recovery_senders: HashMap<BlockSelector, oneshot::Sender<ShellRecoveryResult>>,
    terminal_model: Arc<FairMutex<TerminalModel>>,
    terminal_view_id: EntityId,
    /// Sender to notify when user hands control back to agent after TransferShellCommandControlToUser.
    control_handback_sender: Option<oneshot::Sender<()>>,
    /// Liveness signals for the long-running commands this agent is monitoring.
    /// Shared with the snapshot futures, which have no `ModelContext`.
    activity_monitor: Arc<LrcActivityMonitor>,
    /// The cloud shell recovery for this terminal, while it is in progress or its outcome has not
    /// yet been read by the agent. At most one recovery exists at a time.
    shell_recovery: Option<ShellRecovery>,
    /// The block whose recovery is in progress, shared with the poll futures (which have no
    /// `ModelContext`) so a timeout or forced refresh does not report the interrupted command
    /// as a normal completion while its shell is still being replaced.
    recovering_block_id: Arc<Mutex<Option<BlockId>>>,
}

/// Only the local PTY manager reports a replacement shell, so a recovery never completes on wasm.
#[cfg_attr(target_family = "wasm", allow(dead_code))]
enum ShellRecovery {
    InProgress {
        action_id: AIAgentActionId,
        block_id: BlockId,
    },
    /// The replacement shell is ready but no poll was waiting; the next read of the block
    /// consumes this.
    Unread(ShellRecoveryResult),
}

impl ShellCommandExecutor {
    pub const MAX_WAIT_DURATION: Duration = Duration::from_secs(2);
    /// Maximum delay we will honor for any agent-requested wait. Applies both  
    /// to finite `ShellCommandDelay::Duration` requests and to  
    /// `ShellCommandDelay::OnCompletion`, which would otherwise wait indefinitely.  
    pub const MAX_AGENT_DELAY_DURATION: Duration = Duration::from_secs(120);

    pub fn new(
        active_session: ModelHandle<ActiveSession>,
        terminal_model: Arc<FairMutex<TerminalModel>>,
        model_event_dispatcher: &ModelHandle<ModelEventDispatcher>,
        terminal_view_id: EntityId,
        ctx: &mut ModelContext<Self>,
    ) -> Self {
        ctx.subscribe_to_model(model_event_dispatcher, Self::handle_terminal_model_event);

        Self {
            active_session,
            terminal_model,
            block_finished_senders: HashMap::new(),
            force_refresh_senders: HashMap::new(),
            shell_recovery_senders: HashMap::new(),
            terminal_view_id,
            control_handback_sender: None,
            activity_monitor: Arc::new(LrcActivityMonitor::new()),
            shell_recovery: None,
            recovering_block_id: Arc::new(Mutex::new(None)),
        }
    }

    pub(crate) fn interrupt_for_injected_followup(
        &self,
        conversation_id: AIConversationId,
        block_id: BlockId,
        ctx: &mut ModelContext<Self>,
    ) {
        ctx.emit(ShellCommandExecutorEvent::InterruptForInjectedFollowup {
            conversation_id,
            block_id,
        });
    }

    /// Begins collecting liveness signals for the command this action will
    /// snapshot, starting the sampler if it is not already running.
    ///
    /// Returns a guard that must be held for the lifetime of the action.
    /// Sampling is deliberately scoped to actions that can produce a snapshot,
    /// so ordinary terminal use never pays for it.
    fn begin_monitoring(&mut self, ctx: &mut ModelContext<Self>) -> LrcMonitoringGuard {
        // Process signals describe this machine, so they say nothing about a
        // command running on another host. Remote sessions report no activity.
        let is_local = matches!(
            self.active_session.as_ref(ctx).session_type(ctx),
            Some(SessionType::Local)
        );
        self.activity_monitor
            .set_monitoring_enabled(is_local && lrc_activity_signals_supported());

        let guard = LrcMonitoringGuard {
            monitor: self.activity_monitor.clone(),
        };
        if self.activity_monitor.arm() {
            self.sample_activity(ctx);
        }
        guard
    }

    /// Takes one activity sample, rescheduling itself until no monitored
    /// command and no in-flight action remain.
    fn sample_activity(&mut self, ctx: &mut ModelContext<Self>) {
        let monitor = self.activity_monitor.clone();
        let terminal_model = self.terminal_model.clone();
        ctx.spawn(
            async move {
                Timer::after(SAMPLE_INTERVAL).await;
                monitor.sample(&terminal_model)
            },
            move |me, keep_sampling, ctx| {
                if keep_sampling {
                    me.sample_activity(ctx);
                }
            },
        );
    }

    fn handle_terminal_model_event(
        &mut self,
        _: ModelHandle<ModelEventDispatcher>,
        event: &ModelEvent,
        _ctx: &mut ModelContext<Self>,
    ) {
        // We wait for precmd for the block _after_ the requested command's block so that
        // downstream checks for current working directory are fresh. The precmd hook is when
        // the shell relays current working directory to warp.
        if let ModelEvent::BlockMetadataReceived(BlockMetadataReceivedEvent { .. }) = event {
            let model = self.terminal_model.lock();
            // The replacement shell's bootstrap precmd must not complete the command that killed
            // the previous shell; its poll resolves with the recovery outcome instead.
            let recovering_block_id = match &self.shell_recovery {
                Some(ShellRecovery::InProgress { block_id, .. }) => Some(block_id),
                Some(ShellRecovery::Unread(_)) | None => None,
            };
            let block_finished_senders = self.block_finished_senders.drain().collect_vec();
            for (block_selector, block_finished_tx) in block_finished_senders.into_iter() {
                if let Some(block) = block_selector.get_block(&model) {
                    if block.is_command_finished() && recovering_block_id != Some(block.id()) {
                        if let Err(e) = block_finished_tx.send(()) {
                            log::warn!(
                                "Failed to notify block completion for running requested command: {e:?}"
                            )
                        }
                    } else {
                        self.block_finished_senders
                            .insert(block_selector, block_finished_tx);
                    }
                }
            }
        }
    }

    pub(super) fn should_autoexecute(
        &self,
        input: ExecuteActionInput,
        scope: &TeamContext<'_>,
        ctx: &ModelContext<Self>,
    ) -> bool {
        let blocklist_permissions = BlocklistAIPermissions::as_ref(ctx);
        match &input.action.action {
            AIAgentActionType::RequestCommandOutput {
                command,
                is_read_only,
                is_risky,
                ..
            } => {
                let Some(escape_char) = self
                    .active_session
                    .as_ref(ctx)
                    .shell_type(ctx)
                    .map(|s| ShellFamily::from(s).escape_char())
                else {
                    return false;
                };
                let autoexecution_permission = blocklist_permissions.can_autoexecute_command(
                    &input.conversation_id,
                    command,
                    escape_char,
                    is_read_only.unwrap_or(false),
                    *is_risky,
                    Some(self.terminal_view_id),
                    scope,
                    ctx,
                );
                if let CommandExecutionPermission::Allowed(reason) = autoexecution_permission {
                    send_telemetry_from_ctx!(
                        TelemetryEvent::AutoexecutedAgentModeRequestedCommand { reason },
                        ctx
                    );
                } else if let CommandExecutionPermission::Denied(reason) = autoexecution_permission
                    && AppExecutionMode::as_ref(ctx).is_autonomous()
                {
                    log::warn!("Command denied during autonomous execution, reason: {reason:?}");
                }
                autoexecution_permission.is_allowed()
            }
            AIAgentActionType::WriteToLongRunningShellCommand { block_id, .. } => {
                let terminal_model = self.terminal_model.lock();
                let block = terminal_model.block_list().block_with_id(block_id);

                if block.is_none_or(|block| block.finished()) {
                    // If the block is already finished, allow auto-execution - the finished output
                    // will be returned.
                    true
                } else {
                    let should_autoexecute = match blocklist_permissions.can_write_to_pty(
                        &input.conversation_id,
                        Some(self.terminal_view_id),
                        scope,
                        ctx,
                    ) {
                        WriteToPtyPermission::AlwaysAllow => true,
                        WriteToPtyPermission::AskOnFirstWrite => terminal_model
                            .block_list()
                            .active_block()
                            .has_agent_written_to_block(),
                        _ => false,
                    };

                    if should_autoexecute {
                        send_telemetry_from_ctx!(
                            TelemetryEvent::CLISubagentActionExecuted {
                                conversation_id: input.conversation_id,
                                block_id: block_id.clone(),
                                is_autoexecuted: true,
                            },
                            ctx
                        );
                    }

                    should_autoexecute
                }
            }
            AIAgentActionType::ReadShellCommandOutput { .. } => true,
            AIAgentActionType::TransferShellCommandControlToUser { .. } => false,
            _ => false,
        }
    }

    /// Decorate the command so that we can turn off pager.
    fn turn_off_pager_for_command(&self, command: &String, ctx: &mut ModelContext<Self>) -> String {
        match self.active_session.as_ref(ctx).shell_type(ctx) {
            // If it's a posix shell, we can use parentheses as the grouping character. Add command to
            // avoid cases with aliases.
            Some(ShellType::Zsh) | Some(ShellType::Bash) => format!("({command}) | command cat"),
            // Fish doesn't have grouping characters. We need to use begin; and end; to ensure the command
            // gets evaluated first.
            Some(ShellType::Fish) => format!("begin; {command} ;end | command cat"),
            // For powershell, we use Out-Host to send paged output to the
            // console. Add a backslash to avoid executing an alias.
            Some(ShellType::PowerShell) => format!("({command}) | \\Out-Host"),
            // If we can't determine a shell type, run command as it is.
            None => command.clone(),
        }
    }

    pub(super) fn execute(
        &mut self,
        input: ExecuteActionInput,
        ctx: &mut ModelContext<Self>,
    ) -> impl Into<AnyActionExecution> + use<> {
        let model = self.terminal_model.lock();

        // Determine the action we want to take based on the input.
        let action_id = input.action.id.clone();

        let command = model
            .block_list()
            .active_block()
            .command_with_secrets_unobfuscated(false)
            .clone();

        let handle = ctx.handle();
        match &input.action.action {
            AIAgentActionType::RequestCommandOutput {
                command,
                uses_pager,
                wait_until_completion,
                ..
            } => {
                // If another conversation has taken over the agent view since this command
                // was requested, cancel instead of executing.
                let is_displaced_by_other_conversation = model
                    .block_list()
                    .active_conversation_id()
                    .is_some_and(|active_id| active_id != input.conversation_id);
                if is_displaced_by_other_conversation {
                    return ActionExecution::Sync(AIAgentActionResultType::RequestCommandOutput(
                        RequestCommandOutputResult::CancelledBeforeExecution,
                    ));
                }
                if model
                    .block_list()
                    .active_block()
                    .is_active_and_long_running()
                {
                    // If there is an active block, we can't execute another command.
                    return ActionExecution::Sync(AIAgentActionResultType::RequestCommandOutput(
                        RequestCommandOutputResult::TerminalBusy {
                            command: command.clone(),
                            block_id: model.block_list().active_block().id().clone(),
                        },
                    ));
                }
                // If the command might use pager and can't be interacted with,
                // we pipe its output to cat so we can prevent activating the altscreen.
                // The parentheses here ensures the command always gets evaluated first.
                let decorated_command =
                    if uses_pager.is_some_and(|uses_pager| uses_pager) && *wait_until_completion {
                        self.turn_off_pager_for_command(command, ctx)
                    } else {
                        command.clone()
                    };
                // Let the recording controller decide whether this command's
                // on-screen work should be kept in an active computer-use
                // recording, opening an action group before it starts if so.
                let conversation_id = input.conversation_id;
                let opened_recording_group = RecordingController::handle(ctx)
                    .update(ctx, |controller, _| {
                        controller.maybe_begin_action_group(conversation_id, command)
                    });
                ctx.emit(ShellCommandExecutorEvent::ExecuteCommand {
                    action_id: action_id.clone(),
                    command: decorated_command,
                });

                let block_selector = BlockSelector::RequestedCommandId(action_id.clone());
                let command = command.clone();
                drop(model);

                ActionExecution::new_async(
                    self.action_result_future(block_selector.clone(), None, ctx),
                    move |result, ctx| {
                        // Remove the senders from the maps.
                        if let Some(handle) = handle.upgrade(ctx) {
                            handle.update(ctx, |me, _| me.remove_poll_senders(&block_selector));
                        }

                        if opened_recording_group {
                            RecordingController::handle(ctx).update(ctx, |controller, _| {
                                match &result {
                                    // Commit regardless of exit code: failed browser
                                    // automation is still on-screen work worth keeping.
                                    ActionResult::CommandFinished { .. } => {
                                        controller.commit_action_group_now(conversation_id);
                                    }
                                    ActionResult::ShellRecovered(_) => {
                                        controller.commit_action_group_now(conversation_id);
                                    }
                                    ActionResult::Cancelled | ActionResult::BlockNotFound => {
                                        controller.discard_action_group(conversation_id);
                                    }
                                    // Still running; the group stays open until a later
                                    // poll observes the finished block.
                                    ActionResult::LongRunningCommandSnapshot { .. } => {}
                                }
                            });
                        }

                        action_result_for_requested_command(command, result)
                    },
                )
            }
            AIAgentActionType::WriteToLongRunningShellCommand {
                block_id,
                input,
                mode,
            } => {
                let Some(block) = model.block_list().block_with_id(block_id) else {
                    return ActionExecution::Sync(
                        AIAgentActionResultType::WriteToLongRunningShellCommand(
                            WriteToLongRunningShellCommandResult::Error(
                                ShellCommandError::BlockNotFound,
                            ),
                        ),
                    );
                };
                if block.finished() {
                    let output: String = block.output_with_secrets_unobfuscated();
                    let exit_code = block.exit_code();
                    let start_ts = block.start_ts().cloned();
                    let completed_ts = block.completed_ts().cloned();
                    return ActionExecution::Sync(
                        AIAgentActionResultType::WriteToLongRunningShellCommand(
                            WriteToLongRunningShellCommandResult::CommandFinished {
                                block_id: block.id().clone(),
                                output,
                                exit_code,
                                start_ts,
                                completed_ts,
                            },
                        ),
                    );
                }
                // Drop immutable borrow.
                drop(model);

                let mut model = self.terminal_model.lock();
                if let Some(block) = model.block_list_mut().mut_block_from_id(block_id) {
                    block.mark_agent_written_to_block();
                }
                drop(model);

                ctx.emit(ShellCommandExecutorEvent::WriteToPty {
                    input: input.clone(),
                    mode: *mode,
                });

                let block_selector = BlockSelector::Id(block_id.clone());
                ActionExecution::new_async(
                    self.action_result_future(
                        block_selector.clone(),
                        Some(ShellCommandDelay::Duration(Duration::from_millis(200))),
                        ctx,
                    ),
                    move |result, ctx| {
                        if let Some(handle) = handle.upgrade(ctx) {
                            handle.update(ctx, |me, _| me.remove_poll_senders(&block_selector));
                        }

                        action_result_for_write_to_long_running_shell_command(result)
                    },
                )
            }
            AIAgentActionType::ReadShellCommandOutput { block_id, delay } => {
                let unread_recovery = self.shell_recovery.take_if(|recovery| {
                    matches!(recovery, ShellRecovery::Unread(result) if result.block_id == *block_id)
                });
                if let Some(ShellRecovery::Unread(result)) = unread_recovery {
                    let command = model
                        .block_list()
                        .block_with_id(block_id)
                        .map(|block| block.command_with_secrets_unobfuscated(false))
                        .unwrap_or_default();
                    return ActionExecution::Sync(action_result_for_read_shell_command_output(
                        command,
                        ActionResult::ShellRecovered(result),
                    ));
                }
                let recovering = matches!(
                    &self.shell_recovery,
                    Some(ShellRecovery::InProgress { block_id: recovering_block_id, .. })
                        if recovering_block_id == block_id
                );
                let Some(block) = model.block_list().block_with_id(block_id) else {
                    return ActionExecution::Sync(AIAgentActionResultType::ReadShellCommandOutput(
                        ReadShellCommandOutputResult::Error(ShellCommandError::BlockNotFound),
                    ));
                };
                // While the shell is being recovered the interrupted block may already look
                // finished, but its outcome is the recovery result.
                if block.finished() && !recovering {
                    let command = block.command_with_secrets_unobfuscated(false);
                    let output: String = block.output_with_secrets_unobfuscated();
                    let exit_code = block.exit_code();
                    let start_ts = block.start_ts().cloned();
                    let completed_ts = block.completed_ts().cloned();
                    // A finished poll settles any action group left open by a
                    // long-running `playwright-cli` command; no-op when no
                    // group is pending.
                    let conversation_id = input.conversation_id;
                    RecordingController::handle(ctx).update(ctx, |controller, _| {
                        controller.commit_action_group_now(conversation_id);
                    });
                    return ActionExecution::Sync(AIAgentActionResultType::ReadShellCommandOutput(
                        ReadShellCommandOutputResult::CommandFinished {
                            command,
                            block_id: block_id.clone(),
                            output,
                            exit_code,
                            start_ts,
                            completed_ts,
                        },
                    ));
                }
                drop(model);

                let block_selector = BlockSelector::Id(block_id.clone());
                let conversation_id = input.conversation_id;
                ActionExecution::new_async(
                    self.action_result_future(block_selector.clone(), delay.clone(), ctx),
                    move |result, ctx| {
                        if let Some(handle) = handle.upgrade(ctx) {
                            handle.update(ctx, |me, _| me.remove_poll_senders(&block_selector));
                        }

                        match &result {
                            ActionResult::CommandFinished { .. } => {
                                RecordingController::handle(ctx).update(ctx, |controller, _| {
                                    controller.commit_action_group_now(conversation_id);
                                });
                            }
                            ActionResult::LongRunningCommandSnapshot { .. }
                            | ActionResult::ShellRecovered(_)
                            | ActionResult::Cancelled
                            | ActionResult::BlockNotFound => {}
                        }

                        action_result_for_read_shell_command_output(command.clone(), result)
                    },
                )
            }
            AIAgentActionType::TransferShellCommandControlToUser { reason } => {
                let active_block = model.block_list().active_block();
                if !active_block.is_active_and_long_running() {
                    return ActionExecution::Sync(
                        AIAgentActionResultType::TransferShellCommandControlToUser(
                            TransferShellCommandControlToUserResult::Error(
                                ShellCommandError::BlockNotFound,
                            ),
                        ),
                    );
                }

                let block_id = active_block.id().clone();
                drop(model);

                // Emit event to transfer control to user.
                ctx.emit(ShellCommandExecutorEvent::TransferControlToUser {
                    action_id: action_id.clone(),
                    reason: reason.clone(),
                });

                // Create a channel to wait for control handback.
                let (handback_tx, handback_rx) = oneshot::channel();
                self.control_handback_sender = Some(handback_tx);

                let block_selector = BlockSelector::Id(block_id.clone());

                // Set up a future to also wait for block completion.
                let (block_finished_tx, block_finished_rx) = oneshot::channel();
                self.block_finished_senders
                    .insert(block_selector.clone(), block_finished_tx);

                // Build the future that captures terminal model and block data.
                let monitoring = self.begin_monitoring(ctx);
                let monitor = self.activity_monitor.clone();
                let transfer_future = {
                    let terminal_model = self.terminal_model.clone();
                    let block_id = block_id.clone();
                    async move {
                        let _monitoring = monitoring;
                        pin!(handback_rx);
                        pin!(block_finished_rx);

                        // Wait for either control handback or block completion.
                        let transfer_result = select! {
                            val = handback_rx => match val {
                                Ok(_) => TransferControlResult::ControlHandedBack,
                                Err(_) => TransferControlResult::Cancelled,
                            },
                            val = block_finished_rx => match val {
                                Ok(_) => TransferControlResult::BlockFinished,
                                Err(_) => TransferControlResult::Cancelled,
                            },
                        };

                        // Convert to ActionResult
                        let model = terminal_model.lock();
                        match transfer_result {
                            TransferControlResult::ControlHandedBack
                            | TransferControlResult::BlockFinished => {
                                match model.block_list().block_with_id(&block_id) {
                                    Some(block) => {
                                        if block.finished() {
                                            monitor.forget(block.id());
                                            ActionResult::CommandFinished {
                                                block_id: block.id().clone(),
                                                output: block.output_with_secrets_unobfuscated(),
                                                exit_code: block.exit_code(),
                                                start_ts: block.start_ts().cloned(),
                                                completed_ts: block.completed_ts().cloned(),
                                            }
                                        } else {
                                            let grid_contents = if model.is_alt_screen_active() {
                                                formatted_terminal_contents_for_input(
                                                    model.alt_screen().grid_handler(),
                                                    None,
                                                    CURSOR_MARKER,
                                                )
                                            } else if block.state() == BlockState::BeforeExecution {
                                                // Preexec has not fired yet — the shell is either
                                                // echoing the command or waiting at a continuation
                                                // prompt (e.g. `dquote>` from unbalanced quotes).
                                                // In this state all PTY output is routed to the
                                                // command/header grid, not the output grid.
                                                formatted_terminal_contents_for_input(
                                                    block.prompt_and_command_grid().grid_handler(),
                                                    Some(1000),
                                                    CURSOR_MARKER,
                                                )
                                            } else {
                                                formatted_terminal_contents_for_input(
                                                    block.output_grid().grid_handler(),
                                                    Some(1000),
                                                    CURSOR_MARKER,
                                                )
                                            };
                                            ActionResult::LongRunningCommandSnapshot {
                                                block_id: block.id().clone(),
                                                grid_contents,
                                                cursor: CURSOR_MARKER,
                                                is_alt_screen_active: model.is_alt_screen_active(),
                                                is_preempted: false,
                                                activity: monitor.report(block.id()),
                                            }
                                        }
                                    }
                                    None => ActionResult::BlockNotFound,
                                }
                            }
                            TransferControlResult::Cancelled => ActionResult::Cancelled,
                        }
                    }
                };

                ActionExecution::new_async(transfer_future, move |result, ctx| {
                    // Clean up.
                    if let Some(handle) = handle.upgrade(ctx) {
                        handle.update(ctx, |me, _| {
                            me.block_finished_senders.remove(&block_selector);
                            me.control_handback_sender = None;
                        });
                    }

                    action_result_for_transfer_shell_command_control_to_user(result)
                })
            }
            _ => ActionExecution::InvalidAction,
        }
    }

    /// Called when user hands control back to agent after TransferShellCommandControlToUser.
    pub fn notify_control_handed_back(&mut self) {
        if let Some(sender) = self.control_handback_sender.take() {
            let _ = sender.send(());
        }
    }

    /// Marks the command behind `action_id`/`block_id` as having terminated the cloud shell, so
    /// its outcome is reported by [`Self::finish_shell_recovery`] rather than by the block.
    pub(crate) fn begin_shell_recovery(&mut self, action_id: &AIAgentActionId, block_id: &BlockId) {
        self.shell_recovery = Some(ShellRecovery::InProgress {
            action_id: action_id.clone(),
            block_id: block_id.clone(),
        });
        *self.recovering_block_id.lock() = Some(block_id.clone());
    }

    /// Drops an in-progress recovery whose replacement shell never became ready, so the
    /// interrupted block reports its outcome like any other block again.
    pub(crate) fn abort_shell_recovery(&mut self) {
        if matches!(self.shell_recovery, Some(ShellRecovery::InProgress { .. })) {
            self.shell_recovery = None;
            *self.recovering_block_id.lock() = None;
        }
    }

    /// Delivers the recovery outcome to any poll waiting on the interrupted command, or holds it
    /// for the agent's next read of that block.
    #[cfg_attr(target_family = "wasm", allow(dead_code))]
    pub(crate) fn finish_shell_recovery(&mut self, result: ShellRecoveryResult) {
        let Some(ShellRecovery::InProgress {
            action_id,
            block_id,
        }) = &self.shell_recovery
        else {
            return;
        };
        if *block_id != result.block_id {
            return;
        }
        *self.recovering_block_id.lock() = None;
        let selectors = [
            BlockSelector::RequestedCommandId(action_id.clone()),
            BlockSelector::Id(block_id.clone()),
        ];
        let delivered = selectors
            .iter()
            .filter(|selector| {
                self.shell_recovery_senders
                    .remove(selector)
                    .is_some_and(|sender| sender.send(result.clone()).is_ok())
            })
            .count()
            > 0;
        self.shell_recovery = (!delivered).then_some(ShellRecovery::Unread(result));
    }

    fn remove_poll_senders(&mut self, block_selector: &BlockSelector) {
        self.block_finished_senders.remove(block_selector);
        self.force_refresh_senders.remove(block_selector);
        self.shell_recovery_senders.remove(block_selector);
    }

    /// Produces a future which resolves when the action is complete and
    /// we have a result to send to the agent.
    fn action_result_future(
        &mut self,
        block_selector: BlockSelector,
        delay: Option<ShellCommandDelay>,
        ctx: &mut ModelContext<Self>,
    ) -> impl Spawnable<Output = ActionResult> + use<> {
        // Held for the lifetime of the future so liveness sampling runs for as
        // long as this action might report a snapshot.
        let monitoring = self.begin_monitoring(ctx);
        let monitor = self.activity_monitor.clone();

        // Create a channel to notify us when we receive block metadata.
        let (block_metadata_received_tx, block_metadata_received_rx) = oneshot::channel();
        self.block_finished_senders
            .insert(block_selector.clone(), block_metadata_received_tx);

        // Create a channel so the `Check now` affordance can short-circuit the timeout
        // and deliver the agent a fresh snapshot immediately.
        let (force_refresh_tx, force_refresh_rx) = oneshot::channel();
        self.force_refresh_senders
            .insert(block_selector.clone(), force_refresh_tx);

        let (shell_recovery_tx, shell_recovery_rx) = oneshot::channel();
        self.shell_recovery_senders
            .insert(block_selector.clone(), shell_recovery_tx);

        // Create a future that resolves when we should send a result to the agent.
        let terminal_model = self.terminal_model.clone();
        let recovering_block_id = self.recovering_block_id.clone();

        #[derive(Debug, Clone, Copy)]
        enum WakeReason {
            BlockFinished,
            Timeout,
            /// User clicked `Check now` in the warping indicator, short-circuiting  
            /// the agent-set poll timer. Treated as a preemption so the server does  
            /// not interpret the early snapshot as a completion.  
            ForceRefresh,
        }

        async move {
            let _monitoring = monitoring;
            // If we support long-running commands, set up a timeout after which we'll
            // treat the command as long-running and give the agent a snapshot of the
            // current state.  Otherwise, we'll wait indefinitely for the command to
            // finish executing.
            let mut timeout = match delay {
                Some(ShellCommandDelay::Duration(duration)) => {
                    // Enforce a maximum allowed delay that the agent may request, never waiting longer than MAX_AGENT_DELAY_DURATION.
                    // If the requested duration exceeds this cap, we'll still behave as if the agent may expect a running command,
                    // so there's no need to signal preemption (the agent already anticipates an incomplete command state).
                    Timer::after(duration.min(Self::MAX_AGENT_DELAY_DURATION))
                }
                Some(ShellCommandDelay::OnCompletion) => {
                    Timer::after(Self::MAX_AGENT_DELAY_DURATION)
                }
                None => Timer::after(Self::MAX_WAIT_DURATION),
            }
            .fuse();

            pin!(block_metadata_received_rx);
            pin!(force_refresh_rx);
            pin!(shell_recovery_rx);

            let wake_reason = select! {
                val = block_metadata_received_rx => match val {
                    Ok(_) => WakeReason::BlockFinished,
                    Err(_) => return ActionResult::Cancelled,
                },
                val = shell_recovery_rx => match val {
                    Ok(result) => return ActionResult::ShellRecovered(result),
                    Err(_) => return ActionResult::Cancelled,
                },
                val = force_refresh_rx => match val {
                    // User asked the agent to check now; fall through to the snapshot
                    // code path below. Treated as a preemption (snapshot arrives before
                    // the agent's own timer would have fired).
                    Ok(_) => WakeReason::ForceRefresh,
                    // Sender was dropped (e.g. because the executor is being torn down).
                    Err(_) => return ActionResult::Cancelled,
                },
                _ = timeout => WakeReason::Timeout,
            };

            // Mark the snapshot as preempted if woken early, allowing the server to distinguish
            // true completion from a forced client poll (`ForceRefresh`) or a timeout during `on_completion`.
            let is_preempted = matches!(wake_reason, WakeReason::ForceRefresh)
                || matches!(
                    (&wake_reason, &delay),
                    (WakeReason::Timeout, Some(ShellCommandDelay::OnCompletion))
                );

            // At this point, we've either received block metadata or we've timed out.
            // Check the current state of the block and produce a result accordingly.
            let model = terminal_model.lock();

            match block_selector.get_block(&model) {
                Some(block) => {
                    // The replacement shell's bootstrap finishes the interrupted block before the
                    // recovery outcome is known, so it must keep reading as still running.
                    let is_recovering = recovering_block_id.lock().as_ref() == Some(block.id());
                    if block.finished() && !is_recovering {
                        monitor.forget(block.id());
                        ActionResult::CommandFinished {
                            block_id: block.id().clone(),
                            output: block.output_with_secrets_unobfuscated(),
                            exit_code: block.exit_code(),
                            start_ts: block.start_ts().cloned(),
                            completed_ts: block.completed_ts().cloned(),
                        }
                    } else {
                        let grid_contents = if model.is_alt_screen_active() {
                            formatted_terminal_contents_for_input(
                                model.alt_screen().grid_handler(),
                                None,
                                CURSOR_MARKER,
                            )
                        } else if block.state() == BlockState::BeforeExecution {
                            // Preexec has not fired yet — the shell is either echoing the command
                            // or waiting at a continuation prompt (e.g. `dquote>` from unbalanced
                            // quotes). In this state all PTY output is routed to the command/header
                            // grid rather than the output grid, so read from there so the agent
                            // can observe the stuck state.
                            formatted_terminal_contents_for_input(
                                block.prompt_and_command_grid().grid_handler(),
                                // TODO(vorporeal): This is probably too large.
                                Some(1000),
                                CURSOR_MARKER,
                            )
                        } else {
                            formatted_terminal_contents_for_input(
                                block.output_grid().grid_handler(),
                                // TODO(vorporeal): This is probably too large.
                                Some(1000),
                                CURSOR_MARKER,
                            )
                        };
                        ActionResult::LongRunningCommandSnapshot {
                            block_id: block.id().clone(),
                            grid_contents,
                            cursor: CURSOR_MARKER,
                            is_alt_screen_active: model.is_alt_screen_active(),
                            is_preempted,
                            activity: monitor.report(block.id()),
                        }
                    }
                }
                None => ActionResult::BlockNotFound,
            }
        }
    }

    pub(super) fn cancel_execution(&mut self, id: &AIAgentActionId, _ctx: &mut ModelContext<Self>) {
        let terminal_model = self.terminal_model.lock();
        let active_block = terminal_model.block_list().active_block();
        if !active_block.is_active_and_long_running() {
            return;
        }

        let selector = if active_block
            .requested_command_action_id()
            .is_some_and(|requested_command_id| requested_command_id == id)
        {
            BlockSelector::RequestedCommandId(id.clone())
        } else {
            BlockSelector::Id(active_block.id().clone())
        };
        drop(terminal_model);
        self.remove_poll_senders(&selector);
    }

    /// Force any in-flight poll for the given long-running command block to resolve
    /// immediately with a fresh snapshot, bypassing the agent-set timeout.
    ///
    /// Called by the `Check now` affordance in the warping indicator. No-ops if there
    /// is no matching in-flight poll (e.g. because the block already finished or the
    /// agent has transferred control to the user).
    pub fn force_refresh_block(&mut self, block_id: &BlockId) {
        let terminal_model = self.terminal_model.lock();
        // Find a sender whose selector resolves to this block. In practice there is at
        // most one: a given block can have at most one in-flight `action_result_future`
        // at a time.
        let matching_selector = self
            .force_refresh_senders
            .keys()
            .find(|selector| {
                selector
                    .get_block(&terminal_model)
                    .is_some_and(|block| block.id() == block_id)
            })
            .cloned();
        drop(terminal_model);

        if let Some(selector) = matching_selector
            && let Some(sender) = self.force_refresh_senders.remove(&selector)
        {
            let _ = sender.send(());
        }
    }

    pub(super) fn preprocess_action(
        &mut self,
        _action: PreprocessActionInput,
        _ctx: &mut ModelContext<Self>,
    ) -> BoxFuture<'static, ()> {
        futures::future::ready(()).boxed()
    }
}

#[derive(Debug, Clone, Hash, PartialEq, Eq)]
enum BlockSelector {
    Id(BlockId),
    RequestedCommandId(AIAgentActionId),
}

impl BlockSelector {
    fn get_block<'a>(&self, model: &'a TerminalModel) -> Option<&'a Block> {
        match self {
            BlockSelector::Id(block_id) => model.block_list().block_with_id(block_id),
            BlockSelector::RequestedCommandId(requested_command_id) => model
                .block_list()
                .block_for_ai_action_id(requested_command_id),
        }
    }
}

/// Returns the result from executing a requested command.
fn action_result_for_requested_command(
    command: String,
    result: ActionResult,
) -> AIAgentActionResultType {
    match result {
        ActionResult::CommandFinished {
            block_id,
            output,
            exit_code,
            start_ts,
            completed_ts,
        } => AIAgentActionResultType::RequestCommandOutput(RequestCommandOutputResult::Completed {
            command,
            block_id,
            output,
            exit_code,
            start_ts,
            completed_ts,
        }),
        ActionResult::LongRunningCommandSnapshot {
            block_id,
            grid_contents,
            cursor,
            is_alt_screen_active,
            activity,
            ..
        } => AIAgentActionResultType::RequestCommandOutput(
            RequestCommandOutputResult::LongRunningCommandSnapshot {
                command,
                block_id,
                grid_contents,
                cursor: cursor.to_owned(),
                is_alt_screen_active,
                activity,
            },
        ),
        ActionResult::ShellRecovered(result) => AIAgentActionResultType::RequestCommandOutput(
            RequestCommandOutputResult::ShellRecovered {
                block_id: result.block_id,
                command,
                output: result.output,
                status: result.status,
                restored_working_directory: result.restored_working_directory,
                used_fallback_directory: result.used_fallback_directory,
                start_ts: result.start_ts,
                completed_ts: result.completed_ts,
            },
        ),
        ActionResult::BlockNotFound | ActionResult::Cancelled => {
            AIAgentActionResultType::RequestCommandOutput(
                RequestCommandOutputResult::CancelledBeforeExecution,
            )
        }
    }
}

/// Returns the result from writing to a long-running shell command.
fn action_result_for_write_to_long_running_shell_command(
    result: ActionResult,
) -> AIAgentActionResultType {
    match result {
        ActionResult::CommandFinished {
            block_id,
            output,
            exit_code,
            start_ts,
            completed_ts,
        } => AIAgentActionResultType::WriteToLongRunningShellCommand(
            WriteToLongRunningShellCommandResult::CommandFinished {
                block_id,
                output,
                exit_code,
                start_ts,
                completed_ts,
            },
        ),
        ActionResult::LongRunningCommandSnapshot {
            block_id,
            grid_contents,
            cursor,
            is_alt_screen_active,
            is_preempted,
            activity,
        } => AIAgentActionResultType::WriteToLongRunningShellCommand(
            WriteToLongRunningShellCommandResult::Snapshot {
                block_id,
                grid_contents,
                cursor: cursor.to_owned(),
                is_alt_screen_active,
                is_preempted,
                activity,
            },
        ),
        ActionResult::ShellRecovered(result) => {
            AIAgentActionResultType::WriteToLongRunningShellCommand(
                WriteToLongRunningShellCommandResult::CommandFinished {
                    block_id: result.block_id,
                    output: result.output,
                    exit_code: ExitCode::from(result.status.exit_code()),
                    start_ts: result.start_ts,
                    completed_ts: result.completed_ts,
                },
            )
        }
        ActionResult::Cancelled => AIAgentActionResultType::WriteToLongRunningShellCommand(
            WriteToLongRunningShellCommandResult::Cancelled,
        ),
        ActionResult::BlockNotFound => AIAgentActionResultType::WriteToLongRunningShellCommand(
            WriteToLongRunningShellCommandResult::Error(ShellCommandError::BlockNotFound),
        ),
    }
}

/// Returns the result from reading shell command output.
fn action_result_for_read_shell_command_output(
    command: String,
    result: ActionResult,
) -> AIAgentActionResultType {
    match result {
        ActionResult::CommandFinished {
            output,
            exit_code,
            block_id,
            start_ts,
            completed_ts,
        } => AIAgentActionResultType::ReadShellCommandOutput(
            ReadShellCommandOutputResult::CommandFinished {
                command,
                block_id,
                output,
                exit_code,
                start_ts,
                completed_ts,
            },
        ),
        ActionResult::LongRunningCommandSnapshot {
            block_id,
            grid_contents,
            cursor,
            is_alt_screen_active,
            is_preempted,
            activity,
        } => AIAgentActionResultType::ReadShellCommandOutput(
            ReadShellCommandOutputResult::LongRunningCommandSnapshot {
                command,
                block_id,
                grid_contents,
                cursor: cursor.to_owned(),
                is_alt_screen_active,
                is_preempted,
                activity,
            },
        ),
        ActionResult::ShellRecovered(result) => AIAgentActionResultType::ReadShellCommandOutput(
            ReadShellCommandOutputResult::ShellRecovered {
                command,
                block_id: result.block_id,
                output: result.output,
                status: result.status,
                start_ts: result.start_ts,
                completed_ts: result.completed_ts,
            },
        ),
        ActionResult::Cancelled => {
            AIAgentActionResultType::ReadShellCommandOutput(ReadShellCommandOutputResult::Cancelled)
        }
        ActionResult::BlockNotFound => AIAgentActionResultType::ReadShellCommandOutput(
            ReadShellCommandOutputResult::Error(ShellCommandError::BlockNotFound),
        ),
    }
}

/// Returns the result from transferring shell command control to user.
fn action_result_for_transfer_shell_command_control_to_user(
    result: ActionResult,
) -> AIAgentActionResultType {
    match result {
        ActionResult::CommandFinished {
            block_id,
            output,
            exit_code,
            start_ts,
            completed_ts,
        } => AIAgentActionResultType::TransferShellCommandControlToUser(
            TransferShellCommandControlToUserResult::CommandFinished {
                block_id,
                output,
                exit_code,
                start_ts,
                completed_ts,
            },
        ),
        ActionResult::LongRunningCommandSnapshot {
            block_id,
            grid_contents,
            cursor,
            is_alt_screen_active,
            is_preempted,
            activity,
        } => AIAgentActionResultType::TransferShellCommandControlToUser(
            TransferShellCommandControlToUserResult::Snapshot {
                block_id,
                grid_contents,
                cursor: cursor.to_owned(),
                is_alt_screen_active,
                is_preempted,
                activity,
            },
        ),
        ActionResult::ShellRecovered(result) => {
            AIAgentActionResultType::TransferShellCommandControlToUser(
                TransferShellCommandControlToUserResult::CommandFinished {
                    block_id: result.block_id,
                    output: result.output,
                    exit_code: ExitCode::from(result.status.exit_code()),
                    start_ts: result.start_ts,
                    completed_ts: result.completed_ts,
                },
            )
        }
        ActionResult::Cancelled => AIAgentActionResultType::TransferShellCommandControlToUser(
            TransferShellCommandControlToUserResult::Cancelled,
        ),
        ActionResult::BlockNotFound => AIAgentActionResultType::TransferShellCommandControlToUser(
            TransferShellCommandControlToUserResult::Error(ShellCommandError::BlockNotFound),
        ),
    }
}

#[derive(Debug, Clone)]
pub enum ShellCommandExecutorEvent {
    ExecuteCommand {
        action_id: AIAgentActionId,
        command: String,
    },
    WriteToPty {
        input: Bytes,
        mode: AIAgentPtyWriteMode,
    },
    CancelExecution,
    InterruptForInjectedFollowup {
        conversation_id: AIConversationId,
        block_id: BlockId,
    },
    /// Emitted when the agent requests to transfer control of a long-running command to the user.
    TransferControlToUser {
        action_id: AIAgentActionId,
        reason: String,
    },
}

impl Entity for ShellCommandExecutor {
    type Event = ShellCommandExecutorEvent;
}

/// Result from waiting for control transfer.
#[derive(Debug, Clone)]
enum TransferControlResult {
    ControlHandedBack,
    BlockFinished,
    Cancelled,
}

/// The possible results of taking an action.
#[derive(Debug, Clone)]
enum ActionResult {
    CommandFinished {
        block_id: BlockId,
        output: String,
        exit_code: ExitCode,
        start_ts: Option<DateTime<Local>>,
        completed_ts: Option<DateTime<Local>>,
    },
    LongRunningCommandSnapshot {
        block_id: BlockId,
        grid_contents: String,
        cursor: &'static str,
        is_alt_screen_active: bool,
        is_preempted: bool,
        /// Evidence that the command is still doing work, for snapshots where
        /// the grid alone cannot distinguish silence from a hang.
        activity: Option<LrcActivity>,
    },
    ShellRecovered(ShellRecoveryResult),
    Cancelled,
    BlockNotFound,
}

#[derive(Debug, Clone)]
pub struct ShellRecoveryResult {
    pub block_id: BlockId,
    pub output: String,
    pub status: ObservedExitStatus,
    pub restored_working_directory: String,
    pub used_fallback_directory: bool,
    pub start_ts: Option<DateTime<Local>>,
    pub completed_ts: Option<DateTime<Local>>,
}

/// Whether liveness signals are trustworthy enough to collect on this platform.
///
/// Wasm has no local process table to read at all.
fn lrc_activity_signals_supported() -> bool {
    !cfg!(target_family = "wasm") && FeatureFlag::LrcActivitySignal.is_enabled()
}

/// Keeps liveness sampling armed for as long as an action that might report a
/// snapshot is in flight.
struct LrcMonitoringGuard {
    monitor: Arc<LrcActivityMonitor>,
}

impl Drop for LrcMonitoringGuard {
    fn drop(&mut self) {
        self.monitor.disarm();
    }
}

#[cfg(test)]
#[path = "shell_command_tests.rs"]
mod tests;
