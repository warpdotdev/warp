#![cfg_attr(target_family = "wasm", allow(dead_code, unused_imports))]

pub mod comments;
pub mod diff;
mod diff_result;
mod element;
pub mod embedded_comment;
pub mod find;
pub mod goto_line;
pub mod host;
pub mod line;
mod line_iterator;
mod line_number_mode;
pub mod model;
pub mod nav_bar;
mod providers;
pub mod scroll;
pub mod view;
mod word_range;

pub use comments::{CommentEditorEvent, EditorCommentsModel, EditorReviewComment};
pub use diff::{add_color, compute_unified_diff, remove_color};
pub use diff_result::DiffResult;
pub use element::GutterHoverTarget;
pub use find::direction::FindDirection;
pub use host::{
    CodeEditorButtonBridge, CodeEditorCustomActions, CodeEditorFindOption, CodeEditorHost,
    CodeEditorHostModel, CodeEditorSettingsSnapshot, CommentEditorBridge, DefaultCodeEditorHost,
};
pub use line_number_mode::CodeEditorLineNumberMode;
pub use nav_bar::{NavBar, NavBarAction, NavBarBehavior};
pub use providers::{
    NoopCommentEditorProvider, NoopFindReferencesCardProvider, ShowCommentEditorProvider,
    ShowFindReferencesCardProvider,
};
pub use word_range::get_word_range_at_offset;
