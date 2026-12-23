#![allow(clippy::doc_lazy_continuation)]

pub mod autosuggestion_ignore_view;
pub mod cursor_settings;
pub mod grid_size_util;
pub mod host;
mod soft_wrap;
pub mod util;
mod view;
pub mod vim_registers;

use std::cmp;
use std::ops::Range;

pub use cursor_settings::{CursorBlink, CursorDisplayType};
pub use host::*;
use session_sharing_protocol::common::Role;
/// Consumers of the editor should only interface with the view.
/// They should _not_ be able to interface with the internal
/// details of the editor (e.g. the [`Buffer`]).
pub use view::*;
use warpui::AppContext;

pub fn init(custom_actions: EditorCustomActions, app: &mut AppContext) {
    view::init(custom_actions, app);
}

pub(crate) trait RangeExt<T> {
    fn sorted(&self) -> (T, T);
}

impl<T: Ord + Clone> RangeExt<T> for Range<T> {
    fn sorted(&self) -> (T, T) {
        (
            cmp::min(&self.start, &self.end).clone(),
            cmp::max(&self.start, &self.end).clone(),
        )
    }
}
impl From<ReplicaId> for session_sharing_protocol::common::InputReplicaId {
    fn from(value: ReplicaId) -> Self {
        value.to_string().into()
    }
}

impl From<session_sharing_protocol::common::InputReplicaId> for ReplicaId {
    fn from(value: session_sharing_protocol::common::InputReplicaId) -> Self {
        ReplicaId::new(value)
    }
}

impl From<&Role> for InteractionState {
    fn from(value: &Role) -> InteractionState {
        match value {
            Role::Reader => InteractionState::Selectable,
            Role::Executor => InteractionState::Editable,
            Role::Full => InteractionState::Editable,
        }
    }
}

#[cfg(test)]
#[path = "mod_tests.rs"]
pub mod tests;
