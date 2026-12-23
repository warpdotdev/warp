use std::collections::HashMap;

use chrono::{Duration, Utc};
use cloud_object_models::{
    CloudAIFact, CloudEnvVarCollection, CloudFolder, CloudMCPServer, CloudNotebook, CloudWorkflow,
};
use cloud_objects::cloud_object::{
    CloudObjectMetadata, GenericStringObjectFormat, JsonObjectType, ObjectType, Owner,
};
use cloud_objects::drive::CloudObjectTypeAndId;
use cloud_objects::ids::{ServerId, SyncId};
use url::Url;
use warp_core::ui::appearance::Appearance;
use warp_graphql::scalars::time::ServerTimestamp;
use warp_server_auth::user_uid::UserUid;
pub use warp_server_cloud_objects::cloud_object::*;
pub use warp_workspaces::space::Space;
use warpui::{AppContext, SingletonEntity};

use self::model::persistence::CloudModel;
use crate::drive::items::WarpDriveItem;
use crate::drive::items::ai_fact::WarpDriveAIFact;
use crate::drive::items::env_var_collection::WarpDriveEnvVarCollection;
use crate::drive::items::folder::WarpDriveFolder;
use crate::drive::items::mcp_server::WarpDriveMCPServer;
use crate::drive::items::notebook::WarpDriveNotebook;
use crate::drive::items::workflow::WarpDriveWorkflow;
use crate::drive::{OpenWarpDriveObjectArgs, OpenWarpDriveObjectSettings};
use crate::util::time_format::format_approx_duration_from_now_utc;
use crate::workflows::WorkflowSource;
use crate::workspaces::user_profiles::UserProfiles;

pub mod breadcrumbs;
pub mod grab_edit_access_modal;
pub mod model;
pub mod toast_message;

/// Extension trait for converting a [`CloudObject`] into a Warp Drive UI item.
pub trait CloudObjectWarpDriveItemExt {
    fn to_warp_drive_item(&self, appearance: &Appearance) -> Option<Box<dyn WarpDriveItem>>;
}

impl CloudObjectWarpDriveItemExt for dyn CloudObject + '_ {
    fn to_warp_drive_item(&self, _appearance: &Appearance) -> Option<Box<dyn WarpDriveItem>> {
        let any = self.as_any();
        if let Some(folder) = any.downcast_ref::<CloudFolder>() {
            return Some(Box::new(WarpDriveFolder::new(
                folder.cloud_object_type_and_id(),
                folder.clone(),
            )));
        }
        if let Some(notebook) = any.downcast_ref::<CloudNotebook>() {
            return Some(Box::new(WarpDriveNotebook::new(
                notebook.cloud_object_type_and_id(),
                notebook.clone(),
                notebook.model().ai_document_id.is_some(),
            )));
        }
        if let Some(workflow) = any.downcast_ref::<CloudWorkflow>() {
            return Some(Box::new(WarpDriveWorkflow::new(
                workflow.cloud_object_type_and_id(),
                workflow.clone(),
            )));
        }
        if let Some(env_vars) = any.downcast_ref::<CloudEnvVarCollection>() {
            return Some(Box::new(WarpDriveEnvVarCollection::new(
                CloudObjectTypeAndId::GenericStringObject {
                    object_type: GenericStringObjectFormat::Json(JsonObjectType::EnvVarCollection),
                    id: env_vars.id,
                },
                env_vars.clone(),
            )));
        }
        if let Some(ai_fact) = any.downcast_ref::<CloudAIFact>() {
            return Some(Box::new(WarpDriveAIFact::new(
                CloudObjectTypeAndId::GenericStringObject {
                    object_type: GenericStringObjectFormat::Json(JsonObjectType::AIFact),
                    id: ai_fact.id,
                },
                ai_fact.clone(),
            )));
        }
        if let Some(mcp_server) = any.downcast_ref::<CloudMCPServer>() {
            return Some(Box::new(WarpDriveMCPServer::new(
                CloudObjectTypeAndId::GenericStringObject {
                    object_type: GenericStringObjectFormat::Json(JsonObjectType::MCPServer),
                    id: mcp_server.id,
                },
                mcp_server.clone(),
            )));
        }
        None
    }
}

impl<T: CloudObject + 'static> CloudObjectWarpDriveItemExt for T {
    fn to_warp_drive_item(&self, appearance: &Appearance) -> Option<Box<dyn WarpDriveItem>> {
        (self as &dyn CloudObject).to_warp_drive_item(appearance)
    }
}

/// Extracts the server id and object type from a (caller validated) Drive link.
/// Intended use is deriving metadata from links such that Warp objects
/// can be opened natively in Warp with no web interaction.
pub fn extract_server_id_and_object_type_from_warp_drive_link(
    url: &Url,
) -> Option<OpenWarpDriveObjectArgs> {
    let server_id = url
        .path_segments()
        .and_then(|mut segments| segments.next_back())
        .and_then(|last_segment| last_segment.split('-').next_back())
        .map(|id| id.to_string());

    let object_type = url.path_segments().and_then(|mut segments| segments.nth(1));

    // Parse the object portion of the path segment (warp.dev/drive/{object})
    // into an object type
    let object_type = match object_type {
        Some("notebook") => ObjectType::Notebook,
        Some("workflow") => ObjectType::Workflow,
        _ => return None,
    };
    let query_string: HashMap<_, _> = url.query_pairs().collect();
    let focused_folder_id: Option<ServerId> = query_string
        .get("focused_folder_id")
        .and_then(|s| s.to_string().try_into().ok());

    let invitee_email: Option<String> = query_string.get("invitee_email").map(|s| s.to_string());

    Some(OpenWarpDriveObjectArgs {
        object_type,
        server_id: match server_id {
            Some(server_id) => server_id.try_into().ok()?,
            _ => return None,
        },
        settings: OpenWarpDriveObjectSettings {
            focused_folder_id,
            invitee_email,
        },
    })
}

/// Extension trait for CloudObjectMetadata with methods that require AppContext.
pub trait CloudObjectMetadataExt {
    /// Returns a semantic summary of the last edit to the object. For example, "Alice edited 4 weeks ago".
    /// Returns None if the revision and last_editor are None.
    fn semantic_editing_history(&self, app: &AppContext) -> Option<String>;

    /// Returns a semantic summary of the object's creator. For example, "Alice" or "joan@warp.dev".
    #[cfg_attr(target_family = "wasm", expect(dead_code))]
    fn semantic_creator(&self, app: &AppContext) -> Option<String>;

    /// Returns semantic summary of countdown of days until permadeletion.
    /// Ex: "27 days until permanent deletion"
    fn semantic_permadeletion_countdown(&self, app: &AppContext) -> Option<String>;
}

impl CloudObjectMetadataExt for CloudObjectMetadata {
    fn semantic_editing_history(&self, app: &AppContext) -> Option<String> {
        let user_profiles = UserProfiles::as_ref(app);

        // First, the editor. For example, "Joan Didion" or "joan@warp.dev".
        let editor_string = self
            .last_editor_uid
            .as_ref()
            .and_then(|uid| user_profiles.displayable_identifier_for_uid(UserUid::new(uid)));

        // Second, the time elapsed since the edit. For example, "just now" or "3 months ago".
        let time_ago_string = self
            .revision
            .map(|r| format_approx_duration_from_now_utc(r.utc()));

        let full_string = match (editor_string, time_ago_string) {
            (Some(name), Some(time_ago)) if name.is_empty() => format!("Edited {time_ago}"),
            (Some(name), Some(time_ago)) => format!("{name} edited {time_ago}"),
            (None, Some(time_ago)) => format!("Edited {time_ago}"),
            (Some(name), None) => format!("Last edited by {name}"),
            _ => return None,
        };

        Some(full_string)
    }

    fn semantic_creator(&self, app: &AppContext) -> Option<String> {
        // Todo(Jack): add creation ts.
        let user_profiles = UserProfiles::as_ref(app);
        self.creator_uid
            .as_ref()
            .and_then(|uid| user_profiles.displayable_identifier_for_uid(UserUid::new(uid)))
    }

    fn semantic_permadeletion_countdown(&self, app: &AppContext) -> Option<String> {
        // 2 cases:
        // 1) Either the object is a root level object.
        // 2) Or the object is inside folder(s), call recursive function to get trashed_ts of top level folder.
        if let Some(trashed_ts) = self
            .trashed_ts
            .or_else(|| get_top_folder_trashed_ts(self.folder_id, app))
        {
            let deletion_time = trashed_ts.utc() + Duration::days(31);
            let current_time = Utc::now();
            let days_left = deletion_time.signed_duration_since(current_time).num_days();

            let full_string = match days_left {
                0 | 1 => "1 day until permanent deletion".to_string(),
                _ => format!("{days_left} days until permanent deletion"),
            };
            Some(full_string)
        } else {
            None
        }
    }
}

/// Helper function to retrieve trashed_ts of top level folder given a folder_id of an object.
fn get_top_folder_trashed_ts(
    folder_id: Option<SyncId>,
    app: &AppContext,
) -> Option<ServerTimestamp> {
    let mut folder_id = folder_id;
    let cloud_model = CloudModel::as_ref(app);
    while let Some(current_folder_id) = folder_id {
        // If the parent folder isn't in CloudModel, short-circuit so we don't loop forever.
        let folder = cloud_model.get_folder_by_uid(&current_folder_id.uid())?;

        if let Some(_parent_folder_id) = folder.metadata.folder_id {
            folder_id = folder.metadata.folder_id
        } else {
            return folder.metadata.trashed_ts;
        }
    }
    None
}

impl From<Space> for WorkflowSource {
    fn from(space: Space) -> Self {
        match space {
            Space::Personal => WorkflowSource::PersonalCloud,
            Space::Team { team_uid } => WorkflowSource::Team { team_uid },
            // TODO(ben): Model sharing in workflow telemetry.
            Space::Shared => WorkflowSource::PersonalCloud,
        }
    }
}

impl From<Owner> for WorkflowSource {
    fn from(owner: Owner) -> WorkflowSource {
        match owner {
            // TODO(ben): Represent shared objects in telemetry.
            Owner::User { .. } => Self::PersonalCloud,
            Owner::Team { team_uid } => Self::Team { team_uid },
        }
    }
}
