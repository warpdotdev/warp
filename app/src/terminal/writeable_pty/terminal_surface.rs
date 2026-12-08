use std::borrow::Cow;

use ai::agent::action::AIAgentPtyWriteMode;
use async_channel::Sender;
use uuid::Uuid;
use warp_completer::meta::Span;
#[cfg(unix)]
use warp_terminal::model::BlockIndex;
use warp_terminal::model::completions::ShellCompletion;
use warp_terminal::shell::ShellLaunchData;
#[cfg(unix)]
use warpui::AppContext;
use warpui::{Entity, ViewContext};

use crate::server::telemetry::CloudAgentShellRecoveryFailureClass;
use crate::terminal::SizeUpdate;
#[cfg(unix)]
use crate::terminal::event::AfterBlockCompletedEvent;
use crate::terminal::view::ExecuteCommandEvent;

/// A normalized request from a terminal UI surface to the PTY controller.
///
/// This is the narrow vocabulary that `TerminalManager` uses to drive the PTY
/// without knowing the concrete UI implementation. It only contains actions
/// meaningful to the PTY/session boundary: process control, byte writes,
/// resizing, command execution, and native shell completions.
pub enum PtyIntent {
    CtrlD,
    #[cfg(not(target_family = "wasm"))]
    Interrupt,
    ShutdownPty,
    WriteBytes(Cow<'static, [u8]>),
    WriteAgentInput {
        bytes: Cow<'static, [u8]>,
        mode: AIAgentPtyWriteMode,
    },
    Resize(SizeUpdate),
    ExecuteCommand(ExecuteCommandEvent),
    RunNativeShellCompletions {
        buffer_text: String,
        results_tx: Sender<(Vec<ShellCompletion>, Option<Span>)>,
    },
}

/// Event types that can be projected into an [`Option<PtyIntent>`].
pub trait PtyIntentEvent {
    /// Projects this event into a PTY/session intent, or `None` if it is not a
    /// PTY-driving event.
    fn pty_intent(&self) -> Option<PtyIntent>;
}

/// A terminal frontend surface driven by `TerminalManager`.
///
/// Each surface defines how its own event type collapses into a PTY/session intent.
/// This is bounded by [`Entity`] instead of [`View`](warpui::View) so the same
/// manager can drive both GUI views and TUI views.
pub trait TerminalSurface: Entity + 'static
where
    <Self as Entity>::Event: PtyIntentEvent,
{
    #[cfg_attr(target_family = "wasm", allow(dead_code))]
    fn on_shell_replaced(
        &mut self,
        _request_id: Uuid,
        _result: anyhow::Result<()>,
        _ctx: &mut ViewContext<Self>,
    ) {
    }

    /// Whether the local manager should start polling termios for a password prompt
    /// after the given block starts.
    #[cfg(unix)]
    fn should_start_password_prompt_polling(&self, _command: &str, _ctx: &AppContext) -> bool {
        false
    }

    /// The replacement shell requested via `TerminalManager::recover_cloud_shell` bootstrapped.
    #[cfg_attr(target_family = "wasm", allow(dead_code))]
    fn on_cloud_shell_recovered(
        &mut self,
        _restored_working_directory: String,
        _used_fallback_directory: bool,
        _ctx: &mut ViewContext<Self>,
    ) {
    }

    #[cfg_attr(target_family = "wasm", allow(dead_code))]
    fn on_cloud_shell_recovery_failed(
        &mut self,
        _failure_class: CloudAgentShellRecoveryFailureClass,
        _error: anyhow::Error,
        _ctx: &mut ViewContext<Self>,
    ) {
    }

    /// Whether the local manager should stop password-prompt polling for this completed block.
    #[cfg(unix)]
    fn should_stop_password_prompt_polling(&self, _completed: &AfterBlockCompletedEvent) -> bool {
        false
    }

    /// Called once the shell starter has been determined and the PTY event loop
    /// has started, so the surface can react to shell launch metadata.
    #[cfg(feature = "local_tty")]
    fn on_shell_determined(&mut self, _ctx: &mut ViewContext<Self>) {}

    /// Called when the active shell launch data is updated (e.g. shell indicator metadata).
    fn on_active_shell_launch_data_updated(
        &mut self,
        _shell_launch_data: Option<ShellLaunchData>,
        _ctx: &mut ViewContext<Self>,
    ) {
    }

    /// Called when the PTY fails to spawn so the surface can surface the error.
    #[cfg(feature = "local_tty")]
    fn on_pty_spawn_failed(&mut self, error: anyhow::Error, ctx: &mut ViewContext<Self>);

    /// Called when termios indicates a likely password prompt is blocking the active block.
    #[cfg(unix)]
    fn on_possible_password_prompt(
        &mut self,
        _block_index: Option<BlockIndex>,
        _ctx: &mut ViewContext<Self>,
    ) {
    }

    /// Called when the block the poller was tracking completes.
    #[cfg(unix)]
    fn on_polled_block_completed(
        &mut self,
        _completed: &AfterBlockCompletedEvent,
        _ctx: &mut ViewContext<Self>,
    ) {
    }
}
