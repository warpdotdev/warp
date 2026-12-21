//! Frontend-neutral validation predicates for orchestration edit flows.

use ai::agent::action::RunAgentsExecutionMode;
use warp_cli::agent::Harness;
use warpui::{AppContext, SingletonEntity as _};

use super::config_state::{AuthSecretSelection, OrchestrationConfigState};
use super::remote_child::PrepareRemoteChildLaunchError;
use crate::ai::auth_secret_types::auth_secret_types_for_harness;
use crate::ai::harness_availability::HarnessAvailabilityModel;
use crate::ai::local_harness_setup::{
    LocalHarnessSetupState, local_harness_is_product_enabled, local_harness_setup_state,
};
use crate::ai::orchestration::providers::ORCHESTRATION_WARP_WORKER_HOST;

/// Whether a harness's local setup allows selecting it: always true for
/// Cloud, otherwise requires the local CLI to be installed and the
/// harness to be product-enabled.
#[cfg_attr(not(feature = "tui"), allow(dead_code))]
pub(crate) fn local_harness_setup_is_ready(harness: Harness, is_local: bool) -> bool {
    !is_local || local_harness_setup_state(harness).is_selectable()
}

pub(super) fn harness_is_supported(harness: Harness, is_local: bool) -> bool {
    // Gemini hangs at "Spawning agents". The orchestration protocol cannot encode Antigravity.
    !matches!(harness, Harness::Gemini | Harness::Antigravity)
        && (!is_local || (harness != Harness::Pi && local_harness_is_product_enabled(harness)))
}

/// Whether the run-wide harness is supported and its local CLI is ready if needed.
#[cfg_attr(not(feature = "tui"), allow(dead_code))]
pub fn harness_is_selectable(harness: Harness, is_local: bool) -> bool {
    harness_is_supported(harness, is_local) && local_harness_setup_is_ready(harness, is_local)
}

/// Returns `true` when the auth secret picker should be visible: Cloud +
/// non-Oz + a harness with at least one supported auth-secret type. Local
/// non-Oz children inherit auth from the user's shell environment.
pub fn should_show_auth_secret_picker(state: &OrchestrationConfigState) -> bool {
    if !state.execution_mode.is_remote() {
        return false;
    }
    let Some(harness) = Harness::parse_orchestration_harness(&state.harness_type) else {
        return false;
    };
    if harness == Harness::Oz {
        return false;
    }
    !auth_secret_types_for_harness(harness).is_empty()
}

/// `true` when the user must pick an API key (or Inherit) before Accept is
/// allowed. Fires on `Unset` for any non-Oz cloud harness with managed-secret
/// types, regardless of fetch state — dispatching with an unintended
/// `Inherit` while secrets are still loading would fail downstream.
pub fn auth_secret_selection_required(state: &OrchestrationConfigState, _ctx: &AppContext) -> bool {
    if !should_show_auth_secret_picker(state) {
        return false;
    }
    if !matches!(
        state.auth_secret_selection,
        AuthSecretSelection::Unset | AuthSecretSelection::CreatingNew
    ) {
        return false;
    }
    let Some(harness) = Harness::parse_orchestration_harness(&state.harness_type) else {
        return false;
    };
    !(harness == Harness::Oz || auth_secret_types_for_harness(harness).is_empty())
}

/// [`OrchestrationConfigState::accept_disabled_reason`] plus the
/// auth-secret-selection gate. Card views should prefer this.
pub fn accept_disabled_reason_with_auth(
    state: &OrchestrationConfigState,
    ctx: &AppContext,
) -> Option<String> {
    let harness = Harness::parse_orchestration_harness(&state.harness_type);
    if harness == Some(Harness::Antigravity) {
        return Some(PrepareRemoteChildLaunchError::AntigravityOverride.user_message());
    }
    if harness == Some(Harness::Pi) {
        if !state.execution_mode.is_remote() {
            return Some("Pi child agents require Cloud execution.".to_string());
        }
        if !HarnessAvailabilityModel::as_ref(ctx).is_harness_enabled(Harness::Pi) {
            return Some("The pi harness is not available.".to_string());
        }
    }
    if let Some(reason) = state.accept_disabled_reason() {
        return Some(reason.to_string());
    }
    if matches!(state.execution_mode, RunAgentsExecutionMode::Local)
        && let Some(harness) = Harness::parse_local_child_harness(&state.harness_type)
    {
        match local_harness_setup_state(harness) {
            LocalHarnessSetupState::MissingHarness { tooltip } => {
                return Some(tooltip.to_string());
            }
            LocalHarnessSetupState::ProductDisabled { message } => {
                return Some(message.to_string());
            }
            LocalHarnessSetupState::Ready => {}
        }
    }
    if auth_secret_selection_required(state, ctx) {
        return Some("Select an API key for this harness to continue.".to_string());
    }
    None
}

/// Soft recommendation copy shown when a Warp-hosted Cloud run has no
/// environment selected. `None` when not applicable.
pub fn empty_env_recommendation_message(
    execution_mode: &RunAgentsExecutionMode,
    has_visible_environment: bool,
) -> Option<String> {
    let RunAgentsExecutionMode::Remote {
        environment_id,
        worker_host,
        ..
    } = execution_mode
    else {
        return None;
    };
    if !environment_id.trim().is_empty() {
        return None;
    }
    if !worker_host.eq_ignore_ascii_case(ORCHESTRATION_WARP_WORKER_HOST) {
        return None;
    }
    Some(if has_visible_environment {
        "We recommend selecting an environment for cloud agents.".to_string()
    } else {
        "We recommend creating an environment for cloud agents.".to_string()
    })
}

#[cfg(test)]
#[path = "validation_tests.rs"]
mod tests;
