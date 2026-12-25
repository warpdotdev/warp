pub use warp_server_cloud_objects::cloud_object::{ContainingObject, ContainingObjectKind};

use crate::drive::items::WarpDriveItemId;
use crate::ui_components::breadcrumb::Breadcrumb;

impl Breadcrumb for ContainingObject {
    fn label(&self) -> String {
        self.name.clone()
    }

    fn enabled(&self) -> bool {
        true
    }
}

pub trait ContainingObjectKindExt {
    fn into_item_id(self) -> WarpDriveItemId;
}

impl ContainingObjectKindExt for ContainingObjectKind {
    fn into_item_id(self) -> WarpDriveItemId {
        match self {
            ContainingObjectKind::Space(space) => WarpDriveItemId::Space(space),
            ContainingObjectKind::Object(object) => WarpDriveItemId::Object(object),
        }
    }
}
