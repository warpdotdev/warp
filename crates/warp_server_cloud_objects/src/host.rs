use std::sync::Arc;

use ai_types::AIConversationId;
use cloud_objects::cloud_object::ServerPermissions;
use cloud_objects::ids::SyncId;
use warpui::{AppContext, Entity, SingletonEntity};

/// Host hooks implemented by `warp` to connect `warp_server_cloud_objects` to app-owned singletons.
pub trait CloudObjectsHost: 'static + Send + Sync {
    /// Notify the app that an anonymous user hit their personal Warp Drive object limit.
    fn anonymous_user_hit_drive_object_limit(&self, _ctx: &mut AppContext) {}

    /// Update an AI execution profile's in-memory client ID after server creation.
    fn replace_ai_execution_profile_client_id(
        &self,
        _server_id: SyncId,
        _client_id: SyncId,
        _ctx: &mut AppContext,
    ) {
    }

    /// Look up the current server permissions for an AI conversation.
    fn get_ai_conversation_permissions(
        &self,
        _conversation_id: &AIConversationId,
        _ctx: &AppContext,
    ) -> Option<ServerPermissions> {
        None
    }

    /// Update the stored server permissions for an AI conversation.
    fn set_ai_conversation_permissions(
        &self,
        _conversation_id: AIConversationId,
        _permissions: ServerPermissions,
        _ctx: &mut AppContext,
    ) {
    }
}

#[derive(Default)]
struct NoopCloudObjectsHost;

impl CloudObjectsHost for NoopCloudObjectsHost {}

pub struct CloudObjectsHostProvider {
    host: Arc<dyn CloudObjectsHost>,
}

impl CloudObjectsHostProvider {
    pub fn new(host: Arc<dyn CloudObjectsHost>) -> Self {
        Self { host }
    }

    pub fn host(&self) -> &Arc<dyn CloudObjectsHost> {
        &self.host
    }
}

impl Entity for CloudObjectsHostProvider {
    type Event = ();
}

impl SingletonEntity for CloudObjectsHostProvider {}

pub fn cloud_objects_host(ctx: &AppContext) -> Arc<dyn CloudObjectsHost> {
    if !ctx.models_of_type::<CloudObjectsHostProvider>().is_empty() {
        CloudObjectsHostProvider::as_ref(ctx).host().clone()
    } else {
        Arc::new(NoopCloudObjectsHost)
    }
}
