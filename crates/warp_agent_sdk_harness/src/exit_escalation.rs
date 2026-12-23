//! Bounded shutdown for a third-party harness.

use std::time::Duration;

use super::super::AgentDriverError;

const FOLLOWUP_DELAY: Duration = Duration::from_secs(1);
pub(crate) const FORCE_KILL_DELAY: Duration = Duration::from_secs(14);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum GracefulExitStrategy {
    FollowupThenForceKill,
    WaitThenInterrupt,
}

/// How far the bounded harness-exit ladder has progressed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ExitEscalationPhase {
    Running,
    AwaitingGracefulExit,
    AwaitingFollowup,
    Done,
}

/// Input that advances [`ExitEscalation`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ExitEscalationEvent {
    CommandExited,
    /// CLI session reached a terminal state and asked the driver to stop the harness.
    ShutdownRequested {
        /// The session is blocked on user input, so typed text would answer the open prompt.
        awaiting_input: bool,
    },
    /// Runtime-failure scanner confirmed a hang/auth failure and asked the driver to stop.
    ScannerDetected,
    FollowupDeadlineElapsed,
    ForceKillDeadlineElapsed,
}

/// Side effect the driver should perform in response to an event.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ExitEscalationAction {
    SendExit,
    SendFollowup,
    SendFollowupAndFinish,
    ForceKillAndFinish,
    Finish,
    Ignore,
}

/// Decision table for bounded harness shutdown.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ExitEscalation {
    phase: ExitEscalationPhase,
    strategy: GracefulExitStrategy,
}

impl ExitEscalation {
    pub(crate) fn new(strategy: GracefulExitStrategy) -> Self {
        Self {
            phase: ExitEscalationPhase::Running,
            strategy,
        }
    }

    pub(crate) fn followup_delay(&self) -> Duration {
        match self.strategy {
            GracefulExitStrategy::FollowupThenForceKill => FOLLOWUP_DELAY,
            GracefulExitStrategy::WaitThenInterrupt => FOLLOWUP_DELAY + FORCE_KILL_DELAY,
        }
    }

    #[cfg(test)]
    pub(crate) fn phase(&self) -> ExitEscalationPhase {
        self.phase
    }

    pub(crate) fn on_event(&mut self, event: ExitEscalationEvent) -> ExitEscalationAction {
        match (self.phase, event) {
            (
                ExitEscalationPhase::Running
                | ExitEscalationPhase::AwaitingGracefulExit
                | ExitEscalationPhase::AwaitingFollowup,
                ExitEscalationEvent::CommandExited,
            ) => {
                self.phase = ExitEscalationPhase::Done;
                ExitEscalationAction::Finish
            }
            (
                ExitEscalationPhase::Running,
                ExitEscalationEvent::ShutdownRequested {
                    awaiting_input: false,
                }
                | ExitEscalationEvent::ScannerDetected,
            ) => {
                self.phase = ExitEscalationPhase::AwaitingGracefulExit;
                ExitEscalationAction::SendExit
            }
            (
                ExitEscalationPhase::Running,
                ExitEscalationEvent::ShutdownRequested {
                    awaiting_input: true,
                },
            ) => {
                self.phase = ExitEscalationPhase::Done;
                ExitEscalationAction::ForceKillAndFinish
            }
            (
                ExitEscalationPhase::AwaitingGracefulExit,
                ExitEscalationEvent::FollowupDeadlineElapsed,
            ) => match self.strategy {
                GracefulExitStrategy::FollowupThenForceKill => {
                    self.phase = ExitEscalationPhase::AwaitingFollowup;
                    ExitEscalationAction::SendFollowup
                }
                GracefulExitStrategy::WaitThenInterrupt => {
                    self.phase = ExitEscalationPhase::Done;
                    ExitEscalationAction::SendFollowupAndFinish
                }
            },
            (
                ExitEscalationPhase::AwaitingFollowup,
                ExitEscalationEvent::ForceKillDeadlineElapsed,
            ) => {
                self.phase = ExitEscalationPhase::Done;
                ExitEscalationAction::ForceKillAndFinish
            }
            (
                ExitEscalationPhase::Done,
                ExitEscalationEvent::CommandExited
                | ExitEscalationEvent::ShutdownRequested { .. }
                | ExitEscalationEvent::ScannerDetected
                | ExitEscalationEvent::FollowupDeadlineElapsed
                | ExitEscalationEvent::ForceKillDeadlineElapsed,
            )
            | (
                ExitEscalationPhase::AwaitingGracefulExit | ExitEscalationPhase::AwaitingFollowup,
                ExitEscalationEvent::ShutdownRequested { .. }
                | ExitEscalationEvent::ScannerDetected,
            )
            | (
                ExitEscalationPhase::Running,
                ExitEscalationEvent::FollowupDeadlineElapsed
                | ExitEscalationEvent::ForceKillDeadlineElapsed,
            )
            | (
                ExitEscalationPhase::AwaitingGracefulExit,
                ExitEscalationEvent::ForceKillDeadlineElapsed,
            )
            | (
                ExitEscalationPhase::AwaitingFollowup,
                ExitEscalationEvent::FollowupDeadlineElapsed,
            ) => ExitEscalationAction::Ignore,
        }
    }
}

/// Maps a bounded harness-exit timeout to `Ok` so `report_driver_error` cannot
/// overwrite the CLI session's already-reported terminal state. Other errors
/// pass through.
pub(crate) fn driver_result_after_harness_run(
    result: Result<(), AgentDriverError>,
) -> Result<(), AgentDriverError> {
    match result {
        Err(AgentDriverError::HarnessExitTimedOut { .. }) => Ok(()),
        other => other,
    }
}

#[cfg(test)]
#[path = "exit_escalation_tests.rs"]
mod tests;
