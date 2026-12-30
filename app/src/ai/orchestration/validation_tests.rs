use ai::agent::action::RunAgentsExecutionMode;
use warp_cli::agent::Harness;
use warpui::{App, AppContext, Entity};

use super::{
    accept_disabled_reason_with_auth, empty_env_recommendation_message, harness_is_selectable,
};
use crate::ai::orchestration::config_state::{AuthSecretSelection, OrchestrationConfigState};

/// Minimal entity used to borrow an `AppContext` inside `App::test`.
struct CtxProbe;

impl Entity for CtxProbe {
    type Event = ();
}

#[test]
fn pi_orchestration_requires_cloud_execution() {
    with_app_ctx(|ctx| {
        let state = state(
            "pi",
            RunAgentsExecutionMode::Local,
            AuthSecretSelection::Inherit,
        );
        assert_eq!(
            accept_disabled_reason_with_auth(&state, ctx).as_deref(),
            Some("Pi child agents require Cloud execution."),
        );
        assert!(!harness_is_selectable(Harness::Pi, true));
        assert!(harness_is_selectable(Harness::Pi, false));
    });
}

#[test]
fn antigravity_is_not_an_orchestration_choice_in_either_mode() {
    assert!(!harness_is_selectable(Harness::Antigravity, false));
    assert!(!harness_is_selectable(Harness::Antigravity, true));
    with_app_ctx(|ctx| {
        let mut state = state("antigravity", cloud(), AuthSecretSelection::Inherit);
        assert!(accept_disabled_reason_with_auth(&state, ctx).is_some());
        state.toggle_execution_mode_to_remote(false);
        assert!(accept_disabled_reason_with_auth(&state, ctx).is_some());
    });
}

#[test]
fn pi_cloud_accept_requires_server_availability() {
    App::test((), |mut app| async move {
        crate::test_util::terminal::initialize_app_for_terminal_view(&mut app);
        app.read(|ctx| {
            let state = state("pi", cloud(), AuthSecretSelection::Inherit);
            assert_eq!(
                accept_disabled_reason_with_auth(&state, ctx).as_deref(),
                Some("The pi harness is not available."),
            );
        });
    });
}

/// Runs `f` with a plain `AppContext` (no singletons registered).
fn with_app_ctx(f: impl FnOnce(&AppContext) + 'static) {
    App::test((), |mut app| async move {
        let probe = app.add_model(|_| CtxProbe);
        probe.update(&mut app, |_, ctx| f(ctx));
    });
}

fn state(
    harness: &str,
    mode: RunAgentsExecutionMode,
    auth: AuthSecretSelection,
) -> OrchestrationConfigState {
    let mut state =
        OrchestrationConfigState::from_run_agents_fields(Some("auto"), Some(harness), &mode);
    state.auth_secret_selection = auth;
    state
}

fn cloud() -> RunAgentsExecutionMode {
    RunAgentsExecutionMode::Remote {
        environment_id: "env-1".to_string(),
        worker_host: "warp".to_string(),
        computer_use_enabled: false,
        runner_id: String::new(),
    }
}

#[test]
fn accept_allowed_for_oz_local_and_cloud() {
    with_app_ctx(|ctx| {
        for mode in [RunAgentsExecutionMode::Local, cloud()] {
            let state = state("oz", mode, AuthSecretSelection::Unset);
            assert_eq!(accept_disabled_reason_with_auth(&state, ctx), None);
        }
    });
}

#[test]
fn empty_environment_recommendation_uses_visible_environment_availability() {
    let mode = RunAgentsExecutionMode::Remote {
        environment_id: String::new(),
        worker_host: "warp".to_string(),
        computer_use_enabled: false,
        runner_id: String::new(),
    };

    assert_eq!(
        empty_env_recommendation_message(&mode, true).as_deref(),
        Some("We recommend selecting an environment for cloud agents.")
    );
    assert_eq!(
        empty_env_recommendation_message(&mode, false).as_deref(),
        Some("We recommend creating an environment for cloud agents.")
    );
}

#[test]
fn accept_blocked_for_product_disabled_local_codex() {
    with_app_ctx(|ctx| {
        let state = state(
            "codex",
            RunAgentsExecutionMode::Local,
            AuthSecretSelection::Unset,
        );
        assert_eq!(
            accept_disabled_reason_with_auth(&state, ctx),
            Some("Local Codex child agents are temporarily disabled.".to_string())
        );
    });
}

#[test]
fn accept_blocked_for_opencode_cloud() {
    with_app_ctx(|ctx| {
        let state = state("opencode", cloud(), AuthSecretSelection::Unset);
        let reason = accept_disabled_reason_with_auth(&state, ctx)
            .expect("OpenCode + Cloud should block Accept");
        assert!(reason.contains("OpenCode"));
    });
}

#[test]
fn accept_blocked_for_cloud_harness_with_unset_auth_secret() {
    with_app_ctx(|ctx| {
        for harness in ["claude", "codex"] {
            for auth in [AuthSecretSelection::Unset, AuthSecretSelection::CreatingNew] {
                let state = state(harness, cloud(), auth);
                assert_eq!(
                    accept_disabled_reason_with_auth(&state, ctx),
                    Some("Select an API key for this harness to continue.".to_string()),
                    "Cloud + {harness} without an API key choice should block Accept"
                );
            }
        }
    });
}

#[test]
fn accept_allowed_for_cloud_harness_with_named_or_inherited_auth() {
    with_app_ctx(|ctx| {
        for harness in ["claude", "codex"] {
            for auth in [
                AuthSecretSelection::Named("my-key".to_string()),
                AuthSecretSelection::Inherit,
            ] {
                let state = state(harness, cloud(), auth);
                assert_eq!(accept_disabled_reason_with_auth(&state, ctx), None);
            }
        }
    });
}
