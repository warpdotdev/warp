use warp_server_auth::AuthStateProvider;
use warp_server_cloud_objects::drive_types::{
    is_feature_gated_anonymous_user_past_env_var_limit,
    is_feature_gated_anonymous_user_past_notebook_limit,
    is_feature_gated_anonymous_user_past_workflow_limit,
};
use warpui::{AppContext, SingletonEntity};

use crate::auth::auth_manager::AuthManager;
use crate::cloud_object::Space;
use crate::cloud_object::model::persistence::CloudModel;

fn has_feature_gated_anonymous_user_reached_limit(
    ctx: &mut AppContext,
    is_past_limit: impl FnOnce(&warp_server_auth::auth_state::AuthState) -> bool,
) -> bool {
    if AuthStateProvider::handle(ctx).read(ctx, |auth_state_provider, _ctx| {
        is_past_limit(auth_state_provider.get())
    }) {
        AuthManager::handle(ctx).update(ctx, |auth_manager: &mut AuthManager, ctx| {
            auth_manager.anonymous_user_hit_drive_object_limit(ctx);
        });
        return true;
    };

    false
}

pub fn has_feature_gated_anonymous_user_reached_notebook_limit(ctx: &mut AppContext) -> bool {
    let count = CloudModel::handle(ctx).read(ctx, |model, ctx| {
        model
            .active_non_welcome_notebooks_in_space(Space::Personal, ctx)
            .count()
    });
    has_feature_gated_anonymous_user_reached_limit(ctx, |auth_state| {
        is_feature_gated_anonymous_user_past_notebook_limit(auth_state, count + 1)
    })
}

pub fn has_feature_gated_anonymous_user_reached_workflow_limit(ctx: &mut AppContext) -> bool {
    let count = CloudModel::handle(ctx).read(ctx, |model, ctx| {
        model
            .active_non_welcome_workflows_in_space(Space::Personal, ctx)
            .count()
    });
    has_feature_gated_anonymous_user_reached_limit(ctx, |auth_state| {
        is_feature_gated_anonymous_user_past_workflow_limit(auth_state, count + 1)
    })
}

pub fn has_feature_gated_anonymous_user_reached_env_var_limit(ctx: &mut AppContext) -> bool {
    let count = CloudModel::handle(ctx).read(ctx, |model, ctx| {
        model
            .active_non_welcome_env_var_collections_in_space(Space::Personal, ctx)
            .count()
    });
    has_feature_gated_anonymous_user_reached_limit(ctx, |auth_state| {
        is_feature_gated_anonymous_user_past_env_var_limit(auth_state, count + 1)
    })
}
