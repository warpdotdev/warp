#![cfg_attr(target_family = "wasm", allow(dead_code, unused_imports))]

pub(crate) mod comment_editor;

use ::settings::Setting as _;
pub use comment_editor::CommentEditor;
use pathfinder_geometry::vector::Vector2F;
use warp_ai_agent::editor_line::EditorLineLocation;
use warp_ai_agent::review_comments::{CommentId, CommentOrigin};
use warp_code_editor::find::view::CodeEditorFind;
#[cfg(feature = "integration_tests")]
pub use warp_code_editor::goto_line;
use warp_code_editor::host::{
    CodeEditorButtonBridge, CodeEditorFindOption, CodeEditorHost, CodeEditorSettingsSnapshot,
    CommentEditorBridge,
};
use warp_code_editor::nav_bar::NavBar;
use warp_code_editor::view::{CodeEditorView, apply_code_text_style_overrides};
pub use warp_code_editor::{
    CommentEditorEvent, EditorCommentsModel, EditorReviewComment, GutterHoverTarget,
    NavBarBehavior, add_color, comments, compute_unified_diff, find, line, model, remove_color,
    scroll,
};
use warp_core::semantic_selection::SemanticSelection;
use warp_core::send_telemetry_from_ctx;
use warp_core::ui::appearance::Appearance;
use warp_core::ui::icons::Icon;
use warp_editor::render::model::RichTextStyles;
use warp_errors::report_error;
use warpui::elements::ChildView;
use warpui::{
    AppContext, Element, EntityId, EventContext, ModelHandle, SingletonEntity, ViewContext,
    ViewHandle, WindowId,
};

use crate::notebooks::editor::rich_text_styles;
use crate::server::telemetry::{FindOption, TelemetryEvent};
use crate::settings::{AppEditorSettings, FontSettings};
use crate::view_components::action_button::{
    ActionButton, ButtonSize, DisabledSecondaryTheme, NakedTheme, SecondaryTheme,
};

pub mod view {
    use std::sync::Arc;

    use warp_code_editor::host::{CodeEditorCustomActions, CodeEditorHostModel};
    pub use warp_code_editor::view::*;
    use warpui::AppContext;

    use super::AppCodeEditorHost;
    use crate::util::bindings::CustomAction;

    pub fn init(app: &mut AppContext) {
        if !app.has_singleton_model::<CodeEditorHostModel>() {
            app.add_singleton_model(|_| CodeEditorHostModel::new(Arc::new(AppCodeEditorHost)));
        }
        warp_code_editor::view::init(
            CodeEditorCustomActions {
                copy: Some(CustomAction::Copy as isize),
                cut: Some(CustomAction::Cut as isize),
                paste: Some(CustomAction::Paste as isize),
                #[cfg(windows)]
                windows_paste: Some(CustomAction::WindowsPaste as isize),
                #[cfg(windows)]
                windows_copy: Some(CustomAction::WindowsCopy as isize),
                undo: Some(CustomAction::Undo as isize),
                redo: Some(CustomAction::Redo as isize),
                select_all: Some(CustomAction::SelectAll as isize),
                find: Some(CustomAction::Find as isize),
                go_to_line: Some(CustomAction::GoToLine as isize),
            },
            app,
        );
    }
}

pub struct AppCodeEditorHost;

struct AppCommentEditorBridge(ViewHandle<CommentEditor>);

impl CommentEditorBridge for AppCommentEditorBridge {
    fn render(&self) -> Box<dyn Element> {
        ChildView::new(&self.0).finish()
    }

    fn focus(&self, ctx: &mut ViewContext<CodeEditorView>) {
        ctx.focus(&self.0);
    }

    fn reopen_saved_comment(
        &self,
        id: &CommentId,
        line: Option<EditorLineLocation>,
        comment_text: &str,
        origin: &CommentOrigin,
        ctx: &mut AppContext,
    ) {
        self.0.update(ctx, |comment_editor, ctx| {
            comment_editor.reopen_saved_comment(id, line, comment_text, origin, ctx);
        });
    }
}

struct AppActionButtonBridge(ViewHandle<ActionButton>);

impl CodeEditorButtonBridge for AppActionButtonBridge {
    fn render(&self) -> Box<dyn Element> {
        ChildView::new(&self.0).finish()
    }

    fn set_disabled(&self, disabled: bool, ctx: &mut AppContext) {
        self.0.update(ctx, |button, ctx| {
            button.set_disabled(disabled, ctx);
        });
    }

    fn entity_id(&self) -> Option<EntityId> {
        Some(self.0.id())
    }
}

impl CodeEditorHost for AppCodeEditorHost {
    fn settings(&self, ctx: &AppContext) -> CodeEditorSettingsSnapshot {
        let editor_settings = AppEditorSettings::as_ref(ctx);
        CodeEditorSettingsSnapshot {
            vim_mode_enabled: editor_settings.vim_mode_enabled(),
            cursor_blink_enabled: editor_settings.cursor_blink_enabled(),
            line_number_mode: *editor_settings.code_editor_line_number_mode.value(),
            word_boundary_policy: SemanticSelection::as_ref(ctx).word_boundary_policy(),
        }
    }

    fn subscribe_code_editor_view(&self, ctx: &mut ViewContext<CodeEditorView>) {
        let font_settings_handle = FontSettings::handle(ctx);
        ctx.subscribe_to_model(&font_settings_handle, |me, _, _, ctx| {
            me.handle_appearance_or_font_change(ctx);
        });
        let app_editor_settings_handle = AppEditorSettings::handle(ctx);
        ctx.subscribe_to_model(&app_editor_settings_handle, |_, _, _, ctx| {
            ctx.notify();
        });
    }

    fn code_text_styles(
        &self,
        appearance: &Appearance,
        line_height_override: Option<f32>,
        ctx: &AppContext,
    ) -> RichTextStyles {
        let base = rich_text_styles(appearance, FontSettings::as_ref(ctx));
        apply_code_text_style_overrides(base, appearance, line_height_override)
    }

    fn record_toggle_find_option(
        &self,
        option: CodeEditorFindOption,
        enabled: bool,
        ctx: &AppContext,
    ) {
        let option = match option {
            CodeEditorFindOption::CaseSensitive => FindOption::CaseSensitive,
            CodeEditorFindOption::Regex => FindOption::Regex,
        };
        send_telemetry_from_ctx!(TelemetryEvent::ToggleFindOption { option, enabled }, ctx);
    }

    fn create_comment_editor(
        &self,
        comment_model: ModelHandle<EditorCommentsModel>,
        ctx: &mut ViewContext<CodeEditorView>,
    ) -> Option<Box<dyn CommentEditorBridge>> {
        let comment_editor =
            ctx.add_typed_action_view(|ctx| CommentEditor::new(ctx, comment_model));
        ctx.subscribe_to_view(&comment_editor, |me, _, event, ctx| {
            me.handle_comment_editor_event(event, ctx);
        });
        Some(Box::new(AppCommentEditorBridge(comment_editor)))
    }

    fn comment_editor_laid_out_size(
        &self,
        window_id: WindowId,
        entity_id: EntityId,
        ctx: &AppContext,
    ) -> Option<Vector2F> {
        let comment_editor = ctx.view_with_id::<CommentEditor>(window_id, entity_id);
        if comment_editor.is_none() {
            report_error!(
                "EmbeddedComment can't layout missing comment editor",
                extra: { "entity_id" => ?entity_id }
            );
        }
        comment_editor.and_then(|editor| editor.read(ctx, |editor, _| editor.get_laid_out_size()))
    }

    fn comment_editor_text(
        &self,
        window_id: WindowId,
        entity_id: EntityId,
        ctx: &AppContext,
    ) -> String {
        match ctx.view_with_id::<CommentEditor>(window_id, entity_id) {
            Some(editor) => editor.read(ctx, |editor, app| editor.comment_text(app)),
            None => String::new(),
        }
    }

    fn create_find_action_button(
        &self,
        label: &'static str,
        width: f32,
        height: f32,
        disabled: bool,
        on_click: Box<dyn Fn(&mut EventContext) + 'static>,
        ctx: &mut ViewContext<CodeEditorFind>,
    ) -> Box<dyn CodeEditorButtonBridge> {
        let button = ctx.add_typed_action_view(move |ctx| {
            let mut button = ActionButton::new(label, SecondaryTheme)
                .on_click(on_click)
                .with_width(width)
                .with_height(height)
                .with_disabled_theme(DisabledSecondaryTheme);
            if disabled {
                button.set_disabled(true, ctx);
            }
            button
        });
        Box::new(AppActionButtonBridge(button))
    }

    fn create_nav_bar_button(
        &self,
        label: &'static str,
        icon: Icon,
        on_click: Box<dyn Fn(&mut EventContext) + 'static>,
        ctx: &mut ViewContext<NavBar>,
    ) -> Box<dyn CodeEditorButtonBridge> {
        let button = ctx.add_typed_action_view(move |_| {
            ActionButton::new(label, NakedTheme)
                .with_size(ButtonSize::InlineActionHeader)
                .with_icon(icon)
                .on_click(on_click)
        });
        Box::new(AppActionButtonBridge(button))
    }
}
