use std::sync::Arc;

use ai_types::AIConversationId;
use cloud_objects::cloud_object::ServerPermissions;
use cloud_objects::ids::SyncId;
use warp_server_cloud_objects::host::{CloudObjectsHost, CloudObjectsHostProvider};
use warpui::{AppContext, SingletonEntity};

use crate::ai::blocklist::BlocklistAIHistoryModel;
use crate::ai::execution_profiles::profiles::AIExecutionProfilesModel;
use crate::auth::auth_manager::AuthManager;

pub(crate) struct AppCloudObjectsHost;

pub(crate) fn register_app_cloud_objects_host(ctx: &mut AppContext) {
    ctx.add_singleton_model(|_| CloudObjectsHostProvider::new(Arc::new(AppCloudObjectsHost)));
}

impl CloudObjectsHost for AppCloudObjectsHost {
    fn anonymous_user_hit_drive_object_limit(&self, ctx: &mut AppContext) {
        AuthManager::handle(ctx).update(ctx, |auth_manager: &mut AuthManager, ctx| {
            auth_manager.anonymous_user_hit_drive_object_limit(ctx);
        });
    }

    fn replace_ai_execution_profile_client_id(
        &self,
        server_id: SyncId,
        client_id: SyncId,
        ctx: &mut AppContext,
    ) {
        AIExecutionProfilesModel::handle(ctx).update(ctx, |model, ctx| {
            model.replace_client_id_with_server_id(server_id, client_id, ctx);
        });
    }

    fn get_ai_conversation_permissions(
        &self,
        conversation_id: &AIConversationId,
        ctx: &AppContext,
    ) -> Option<ServerPermissions> {
        BlocklistAIHistoryModel::as_ref(ctx)
            .get_server_conversation_metadata(conversation_id)
            .map(|metadata| metadata.permissions.clone())
    }

    fn set_ai_conversation_permissions(
        &self,
        conversation_id: AIConversationId,
        permissions: ServerPermissions,
        ctx: &mut AppContext,
    ) {
        BlocklistAIHistoryModel::handle(ctx).update(ctx, |model, ctx| {
            let current_metadata = model
                .get_server_conversation_metadata(&conversation_id)
                .cloned();
            if let Some(mut metadata) = current_metadata {
                metadata.permissions = permissions;
                model.set_server_metadata_for_conversation(conversation_id, metadata, ctx);
            }
        });
    }
}
