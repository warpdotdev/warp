mod catalog;
pub use catalog::CloudEnvironmentCatalog;
#[cfg(all(feature = "local_fs", not(target_family = "wasm")))]
pub(crate) use catalog::sort_environments_by_recency;
#[cfg(feature = "tui")]
pub use catalog::{CloudEnvironment, CloudEnvironmentCatalogEvent};
use cloud_object_models::CloudAmbientAgentEnvironment;
use cloud_objects::cloud_object::Owner;
use warp_server_auth::auth_state::AuthStateProvider;
use warpui::{AppContext, Entity, SingletonEntity as _, ViewContext};

use crate::cloud_object::CloudObject;
use crate::workspaces::user_workspaces::{TeamScope, UserWorkspaces};

/// Oz web app page for viewing and creating cloud environments.
#[cfg(feature = "tui")]
pub const OZ_ENVIRONMENTS_URL: &str = "https://oz.warp.dev/environments";

pub fn owner_for_new_environment<T: Entity>(ctx: &ViewContext<T>) -> Option<Owner> {
    if let Some(team_uid) = UserWorkspaces::as_ref(ctx)
        .team_for_view(ctx)
        .map(|team| team.uid)
    {
        Some(Owner::Team { team_uid })
    } else {
        let user_id = AuthStateProvider::as_ref(ctx).get().user_id()?;
        Some(Owner::User { user_uid: user_id })
    }
}

/// Resolves the current owner for creating new personal environments.
///
/// Returns `Owner::User` with the current user's ID. Returns `None` if the user
/// is not logged in.
pub fn owner_for_new_personal_environment(ctx: &AppContext) -> Option<Owner> {
    let user_id = AuthStateProvider::as_ref(ctx).get().user_id()?;
    Some(Owner::User { user_uid: user_id })
}

pub(crate) fn environment_matches_scope(
    environment: &CloudAmbientAgentEnvironment,
    team_scope: &(impl TeamScope + ?Sized),
    include_user_owned_for_team_scope: bool,
) -> bool {
    let selected_team_uid = team_scope.team_uid();
    match environment.permissions().owner {
        Owner::User { .. } => selected_team_uid.is_none() || include_user_owned_for_team_scope,
        Owner::Team { team_uid } => selected_team_uid == Some(team_uid),
    }
}
