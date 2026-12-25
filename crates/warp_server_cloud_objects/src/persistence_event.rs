use std::sync::Arc;
use std::sync::mpsc::SyncSender;

use chrono::{DateTime, Utc};
use cloud_object_client::ObjectAction;
use cloud_object_models::{CloudFolder, CloudNotebook, CloudWorkflow, UserProfileWithUID};
use cloud_objects::cloud_object::{
    CloudObjectMetadata, ObjectIdType, RevisionAndLastEditor, ServerCreationInfo,
};
use cloud_objects::ids::SyncId;
use warp_graphql::scalars::time::ServerTimestamp;

use crate::model::generic_string_model::CloudStringObject;

/// Persistence events emitted by [`crate::model::persistence::CloudModel`] and
/// [`crate::cloud_objects::update_manager::UpdateManager`].
#[derive(Debug)]
pub enum CloudObjectPersistenceEvent {
    UpsertWorkflows(Vec<CloudWorkflow>),
    UpsertNotebooks(Vec<CloudNotebook>),
    UpsertFolders(Vec<CloudFolder>),
    MarkObjectAsSynced {
        hashed_sqlite_id: String,
        revision_and_editor: RevisionAndLastEditor,
        metadata_ts: Option<ServerTimestamp>,
    },
    IncrementRetryCount(String),
    UpsertGenericStringObject {
        object: Box<dyn CloudStringObject>,
    },
    UpsertGenericStringObjects(Vec<Box<dyn CloudStringObject>>),
    UpsertNotebook {
        notebook: CloudNotebook,
    },
    UpsertWorkflow {
        workflow: CloudWorkflow,
    },
    UpsertFolder {
        folder: CloudFolder,
    },
    UpdateObjectAfterServerCreation {
        client_id: String,
        server_creation_info: ServerCreationInfo,
    },
    DeleteObjects {
        ids: Vec<(SyncId, ObjectIdType)>,
    },
    UpdateObjectMetadata {
        id: String,
        metadata: CloudObjectMetadata,
    },
    UpsertUserProfiles {
        profiles: Vec<UserProfileWithUID>,
    },
    ClearUserProfiles,
    RecordTimeOfNextRefresh {
        timestamp: DateTime<Utc>,
    },
    InsertObjectAction {
        object_action: ObjectAction,
    },
    SyncObjectActions {
        actions_to_sync: Vec<ObjectAction>,
    },
}

/// Cloneable sink for sending [`CloudObjectPersistenceEvent`] values to SQLite persistence.
#[derive(Clone)]
pub struct CloudObjectPersistenceSender {
    send_fn: Arc<dyn Fn(CloudObjectPersistenceEvent) -> Result<(), String> + Send + Sync>,
}

impl CloudObjectPersistenceSender {
    pub fn new(
        send_fn: impl Fn(CloudObjectPersistenceEvent) -> Result<(), String> + Send + Sync + 'static,
    ) -> Self {
        Self {
            send_fn: Arc::new(send_fn),
        }
    }

    pub fn from_channel(sender: SyncSender<CloudObjectPersistenceEvent>) -> Self {
        Self::new(move |event| sender.send(event).map_err(|e| e.to_string()))
    }

    pub fn send(&self, event: CloudObjectPersistenceEvent) -> Result<(), String> {
        (self.send_fn)(event)
    }
}

impl From<SyncSender<CloudObjectPersistenceEvent>> for CloudObjectPersistenceSender {
    fn from(sender: SyncSender<CloudObjectPersistenceEvent>) -> Self {
        Self::from_channel(sender)
    }
}
