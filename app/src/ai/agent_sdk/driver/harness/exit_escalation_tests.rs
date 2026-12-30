use super::{
    ExitEscalation, ExitEscalationAction, ExitEscalationEvent, ExitEscalationPhase,
    GracefulExitStrategy, driver_result_after_harness_run,
};
use crate::ai::agent_sdk::driver::AgentDriverError;

const SHUTDOWN: ExitEscalationEvent = ExitEscalationEvent::ShutdownRequested {
    awaiting_input: false,
};
const SHUTDOWN_AWAITING_INPUT: ExitEscalationEvent = ExitEscalationEvent::ShutdownRequested {
    awaiting_input: true,
};

fn actions_for(events: &[ExitEscalationEvent]) -> (ExitEscalation, Vec<ExitEscalationAction>) {
    let mut escalation = ExitEscalation::new(GracefulExitStrategy::FollowupThenForceKill);
    let actions = events
        .iter()
        .copied()
        .map(|event| escalation.on_event(event))
        .collect();
    (escalation, actions)
}

#[test]
fn clean_exit_after_exit_request_finishes_before_followup() {
    let (escalation, actions) = actions_for(&[SHUTDOWN, ExitEscalationEvent::CommandExited]);

    assert_eq!(
        actions,
        vec![ExitEscalationAction::SendExit, ExitEscalationAction::Finish,]
    );
    assert_eq!(escalation.phase(), ExitEscalationPhase::Done);
}

#[test]
fn followup_enter_is_sent_after_the_first_deadline() {
    let (escalation, actions) = actions_for(&[
        SHUTDOWN,
        ExitEscalationEvent::FollowupDeadlineElapsed,
        ExitEscalationEvent::CommandExited,
    ]);

    assert_eq!(
        actions,
        vec![
            ExitEscalationAction::SendExit,
            ExitEscalationAction::SendFollowup,
            ExitEscalationAction::Finish,
        ]
    );
    assert_eq!(escalation.phase(), ExitEscalationPhase::Done);
}

#[test]
fn force_kill_completes_the_ladder_after_the_second_deadline() {
    let (escalation, actions) = actions_for(&[
        SHUTDOWN,
        ExitEscalationEvent::FollowupDeadlineElapsed,
        ExitEscalationEvent::ForceKillDeadlineElapsed,
    ]);

    assert_eq!(
        actions,
        vec![
            ExitEscalationAction::SendExit,
            ExitEscalationAction::SendFollowup,
            ExitEscalationAction::ForceKillAndFinish,
        ]
    );
    assert_eq!(escalation.phase(), ExitEscalationPhase::Done);
}

#[test]
fn wait_then_interrupt_spends_the_full_exit_budget_before_its_only_fallback() {
    let legacy = ExitEscalation::new(GracefulExitStrategy::FollowupThenForceKill);
    let mut wait_then_interrupt = ExitEscalation::new(GracefulExitStrategy::WaitThenInterrupt);
    assert_eq!(
        wait_then_interrupt.on_event(SHUTDOWN),
        ExitEscalationAction::SendExit
    );
    assert_eq!(
        wait_then_interrupt.followup_delay(),
        legacy.followup_delay() + super::FORCE_KILL_DELAY
    );
    assert_eq!(
        wait_then_interrupt.on_event(ExitEscalationEvent::FollowupDeadlineElapsed),
        ExitEscalationAction::SendFollowupAndFinish
    );
    assert_eq!(
        wait_then_interrupt.on_event(ExitEscalationEvent::ForceKillDeadlineElapsed),
        ExitEscalationAction::Ignore
    );
}

#[test]
fn scanner_detection_starts_the_same_ladder_as_an_exit_request() {
    let (from_scanner, scanner_actions) = actions_for(&[
        ExitEscalationEvent::ScannerDetected,
        ExitEscalationEvent::FollowupDeadlineElapsed,
        ExitEscalationEvent::ForceKillDeadlineElapsed,
    ]);
    let (from_shutdown, shutdown_actions) = actions_for(&[
        SHUTDOWN,
        ExitEscalationEvent::FollowupDeadlineElapsed,
        ExitEscalationEvent::ForceKillDeadlineElapsed,
    ]);

    assert_eq!(scanner_actions, shutdown_actions);
    assert_eq!(from_scanner, from_shutdown);
}

#[test]
fn scanner_detection_during_an_in_flight_ladder_does_not_restart_it() {
    let mut escalation = ExitEscalation::new(GracefulExitStrategy::FollowupThenForceKill);
    assert_eq!(
        escalation.on_event(SHUTDOWN),
        ExitEscalationAction::SendExit
    );
    assert_eq!(
        escalation.on_event(ExitEscalationEvent::ScannerDetected),
        ExitEscalationAction::Ignore
    );
    assert_eq!(
        escalation.phase(),
        ExitEscalationPhase::AwaitingGracefulExit
    );
}

#[test]
fn shutdown_while_awaiting_input_force_kills_without_sending_any_input() {
    let (escalation, actions) = actions_for(&[SHUTDOWN_AWAITING_INPUT]);

    assert_eq!(actions, vec![ExitEscalationAction::ForceKillAndFinish]);
    assert_eq!(escalation.phase(), ExitEscalationPhase::Done);
}

#[test]
fn shutdown_while_awaiting_input_does_not_restart_an_in_flight_ladder() {
    let mut escalation = ExitEscalation::new(GracefulExitStrategy::FollowupThenForceKill);
    assert_eq!(
        escalation.on_event(SHUTDOWN),
        ExitEscalationAction::SendExit
    );
    assert_eq!(
        escalation.on_event(SHUTDOWN_AWAITING_INPUT),
        ExitEscalationAction::Ignore
    );
    assert_eq!(
        escalation.phase(),
        ExitEscalationPhase::AwaitingGracefulExit
    );
}

#[test]
fn bounded_timeout_is_not_a_driver_error_and_is_still_err_before_mapping() {
    let timeout = Err(AgentDriverError::HarnessExitTimedOut {
        harness: "claude".into(),
    });

    // Flush uses `result.is_ok()` before this mapping, so timeout skips SUCCEEDED.
    assert!(timeout.is_err());
    assert!(driver_result_after_harness_run(timeout).is_ok());
}

#[test]
fn successful_harness_completion_stays_ok() {
    assert!(driver_result_after_harness_run(Ok(())).is_ok());
}

#[test]
fn runtime_failure_stays_a_driver_error() {
    let failure = Err(AgentDriverError::HarnessRuntimeFailureDetected {
        harness: "claude".into(),
        pattern: "credit balance is too low".into(),
        excerpt: "Error: Your credit balance is too low".into(),
    });

    assert!(matches!(
        driver_result_after_harness_run(failure),
        Err(AgentDriverError::HarnessRuntimeFailureDetected { .. })
    ));
}
