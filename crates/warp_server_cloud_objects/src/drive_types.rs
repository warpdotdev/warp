use std::time::Duration;

use warp_core::user_preferences::GetUserPreferences as _;
use warp_server_auth::auth_state::AuthState;
use warp_server_auth::user::PersonalObjectLimits;
use warpui::{AppContext, RetryOption};

// For listeners, retry up to 5 times, waiting between 10-40 seconds between retries.
pub const LISTENER_RETRY_STRATEGY: RetryOption = RetryOption::linear(
    Duration::from_secs(25), /* interval */
    5,                       /* max retry count */
)
.with_jitter(0.6 /* max_jitter_multiplier */);

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum DriveIndexVariant {
    MainIndex,
    Trash,
}

/// Whether or not a shared object's contents are editable by the current user.
///
/// This is not purely a function of their access level since anonymous users are not allowed to
/// edit (due to the lack of attribution).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContentEditability {
    ReadOnly,
    RequiresLogin,
    Editable,
}

impl ContentEditability {
    pub fn can_edit(self) -> bool {
        matches!(self, ContentEditability::Editable)
    }
}

pub const HAS_AUTO_OPENED_WELCOME_FOLDER: &str = "HasAutoOpenedWelcomeFolder";

pub fn should_auto_open_welcome_folder(app: &mut AppContext) -> bool {
    app.private_user_preferences()
        .read_value(HAS_AUTO_OPENED_WELCOME_FOLDER)
        .unwrap_or_default()
        .and_then(|s| serde_json::from_str(&s).ok())
        .map(|has_opened: bool| !has_opened)
        .unwrap_or(true)
}

pub fn write_has_auto_opened_welcome_folder_to_user_defaults(app: &mut AppContext) {
    let _ = app
        .private_user_preferences()
        .write_value(HAS_AUTO_OPENED_WELCOME_FOLDER, true.to_string());
}

#[derive(Clone, Copy)]
enum AnonymousUserObjectLimit {
    Notebook,
    Workflow,
    EnvVarCollection,
}

impl AnonymousUserObjectLimit {
    fn is_exceeded(self, limits: PersonalObjectLimits, num_objects: usize) -> bool {
        match self {
            Self::Notebook => num_objects > limits.notebook_limit,
            Self::Workflow => num_objects > limits.workflow_limit,
            Self::EnvVarCollection => num_objects > limits.env_var_limit,
        }
    }
}

fn is_feature_gated_anonymous_user_past_limit(
    auth_state: &AuthState,
    num_objects: usize,
    object_limit: AnonymousUserObjectLimit,
) -> bool {
    auth_state
        .is_anonymous_user_feature_gated()
        .unwrap_or_default()
        && auth_state
            .personal_object_limits()
            .is_some_and(|limits| object_limit.is_exceeded(limits, num_objects))
}

pub fn is_feature_gated_anonymous_user_past_notebook_limit(
    auth_state: &AuthState,
    num_objects: usize,
) -> bool {
    is_feature_gated_anonymous_user_past_limit(
        auth_state,
        num_objects,
        AnonymousUserObjectLimit::Notebook,
    )
}

pub fn is_feature_gated_anonymous_user_past_workflow_limit(
    auth_state: &AuthState,
    num_objects: usize,
) -> bool {
    is_feature_gated_anonymous_user_past_limit(
        auth_state,
        num_objects,
        AnonymousUserObjectLimit::Workflow,
    )
}

pub fn is_feature_gated_anonymous_user_past_env_var_limit(
    auth_state: &AuthState,
    num_objects: usize,
) -> bool {
    is_feature_gated_anonymous_user_past_limit(
        auth_state,
        num_objects,
        AnonymousUserObjectLimit::EnvVarCollection,
    )
}
