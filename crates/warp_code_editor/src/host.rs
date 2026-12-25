//! Host seam connecting `warp_code_editor` to app-level services (settings, rich-text styles,
//! telemetry, comment editor, and action buttons).

use std::sync::Arc;

use pathfinder_color::ColorU;
use pathfinder_geometry::vector::Vector2F;
use warp_ai_agent::editor_line::EditorLineLocation;
use warp_ai_agent::review_comments::{CommentId, CommentOrigin};
use warp_core::ui::appearance::Appearance;
use warp_core::ui::builder::CHECK_SVG_PATH;
use warp_core::ui::color::ContrastingColor;
use warp_core::ui::color::contrast::MinimumAllowedContrast;
use warp_core::ui::icons::Icon;
use warp_core::ui::theme::color::internal_colors;
use warp_editor::render::model::{
    BlockSpacing, BrokenLinkStyle, CheckBoxStyle, HorizontalRuleStyle, InlineCodeStyle,
    ParagraphStyles, RichTextStyles, TableStyle,
};
use warpui::elements::{Border, Empty, Margin, Padding};
use warpui::text::word_boundaries::WordBoundariesPolicy;
use warpui::ui_components::checkbox::HOVER_BACKGROUND_COLOR;
use warpui::{
    AppContext, Element, Entity, EntityId, EventContext, ModelHandle, SingletonEntity, ViewContext,
    WindowId,
};

use crate::comments::EditorCommentsModel;
use crate::find::view::CodeEditorFind;
use crate::line_number_mode::CodeEditorLineNumberMode;
use crate::nav_bar::NavBar;
use crate::view::CodeEditorView;

/// Custom action tags passed from the host application when registering code editor keybindings.
#[derive(Clone, Copy, Debug, Default)]
pub struct CodeEditorCustomActions {
    pub copy: Option<isize>,
    pub cut: Option<isize>,
    pub paste: Option<isize>,
    #[cfg(windows)]
    pub windows_paste: Option<isize>,
    #[cfg(windows)]
    pub windows_copy: Option<isize>,
    pub undo: Option<isize>,
    pub redo: Option<isize>,
    pub select_all: Option<isize>,
    pub find: Option<isize>,
    pub go_to_line: Option<isize>,
}

/// Snapshot of code-editor-relevant settings queried from the host application.
#[derive(Clone, Debug)]
pub struct CodeEditorSettingsSnapshot {
    pub vim_mode_enabled: bool,
    pub cursor_blink_enabled: bool,
    pub line_number_mode: CodeEditorLineNumberMode,
    pub word_boundary_policy: WordBoundariesPolicy,
}

impl Default for CodeEditorSettingsSnapshot {
    fn default() -> Self {
        Self {
            vim_mode_enabled: false,
            cursor_blink_enabled: false,
            line_number_mode: CodeEditorLineNumberMode::default(),
            word_boundary_policy: WordBoundariesPolicy::Default,
        }
    }
}

/// Find bar toggle options reported to host telemetry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodeEditorFindOption {
    CaseSensitive,
    Regex,
}

/// Bridge for a host-provided inline comment editor view.
pub trait CommentEditorBridge: 'static {
    fn render(&self) -> Box<dyn Element>;
    fn focus(&self, ctx: &mut ViewContext<CodeEditorView>);
    fn reopen_saved_comment(
        &self,
        id: &CommentId,
        line: Option<EditorLineLocation>,
        comment_text: &str,
        origin: &CommentOrigin,
        ctx: &mut AppContext,
    );
}

/// Bridge for a host-provided button view embedded in code editor overlays (find bar, nav bar).
pub trait CodeEditorButtonBridge: 'static {
    fn render(&self) -> Box<dyn Element>;
    fn set_disabled(&self, disabled: bool, ctx: &mut AppContext);
    fn entity_id(&self) -> Option<EntityId> {
        None
    }
}

struct NoopButtonBridge;

impl CodeEditorButtonBridge for NoopButtonBridge {
    fn render(&self) -> Box<dyn Element> {
        Empty::new().finish()
    }

    fn set_disabled(&self, _disabled: bool, _ctx: &mut AppContext) {}
}

/// Default standalone code editor styles used when no app host overrides rich text styles.
pub fn default_code_text_styles(
    appearance: &Appearance,
    line_height_override: Option<f32>,
) -> RichTextStyles {
    let theme = appearance.theme();
    let font_size = appearance.monospace_font_size();
    let line_height_ratio = line_height_override.unwrap_or(appearance.line_height_ratio());
    let inline_font_color: ColorU = theme.terminal_colors().normal.red.into();

    let base_text = ParagraphStyles {
        font_size,
        line_height_ratio,
        font_family: appearance.monospace_font_family(),
        font_weight: Default::default(),
        text_color: theme.main_text_color(theme.background()).into_solid(),
        baseline_ratio: 0.8,
        fixed_width_tab_size: Some(4),
    };

    let mut styling = RichTextStyles {
        base_text,
        code_text: base_text,
        code_background: theme.background().into(),
        embedding_background: theme.surface_2().into(),
        embedding_text: ParagraphStyles {
            text_color: theme.main_text_color(theme.surface_2()).into_solid(),
            ..base_text
        },
        code_border: Border::all(1.).with_border_fill(theme.surface_3()),
        placeholder_color: theme.hint_text_color(theme.background()).into_solid(),
        selection_fill: theme.text_selection_color().into(),
        cursor_fill: theme
            .cursor()
            .on_background(theme.background(), MinimumAllowedContrast::Text)
            .into(),
        inline_code_style: InlineCodeStyle {
            font_family: appearance.monospace_font_family(),
            background: theme.surface_3().into(),
            font_color: inline_font_color
                .on_background(theme.surface_3().into(), MinimumAllowedContrast::Text),
        },
        check_box_style: CheckBoxStyle {
            border_color: theme.foreground().into(),
            border_width: 2.,
            icon_path: CHECK_SVG_PATH,
            background: theme.accent().into(),
            hover_background: *HOVER_BACKGROUND_COLOR,
        },
        horizontal_rule_style: HorizontalRuleStyle {
            color: theme.surface_3().into(),
            rule_height: 3.,
        },
        broken_link_style: BrokenLinkStyle {
            icon_path: "bundled/svg/link-broken-02.svg",
            icon_color: theme.terminal_colors().normal.red.into(),
        },
        block_spacings: Default::default(),
        show_placeholder_text_on_empty_block: false,
        minimum_paragraph_height: None,
        cursor_width: 2.,
        highlight_urls: false,
        table_style: TableStyle {
            border_color: internal_colors::neutral_4(theme),
            header_background: ColorU::transparent_black(),
            cell_background: ColorU::transparent_black(),
            alternate_row_background: None,
            text_color: internal_colors::text_sub(theme, theme.background()),
            header_text_color: internal_colors::text_main(theme, theme.background()),
            scrollbar_nonactive_thumb_color: theme.nonactive_ui_detail().into_solid(),
            scrollbar_active_thumb_color: theme.active_ui_detail().into_solid(),
            font_family: appearance.ui_font_family(),
            font_size,
            cell_padding: 12.,
            outer_border: false,
            column_dividers: false,
            row_dividers: true,
        },
    };
    styling.block_spacings.text = BlockSpacing {
        margin: Margin::uniform(0.).with_left(1.),
        padding: Padding::uniform(0.),
    };
    styling
}

/// Host services injected by the application into `warp_code_editor`.
pub trait CodeEditorHost: 'static {
    fn settings(&self, ctx: &AppContext) -> CodeEditorSettingsSnapshot;

    /// Subscribe the given `CodeEditorView` to host settings/font changes.
    fn subscribe_code_editor_view(&self, _ctx: &mut ViewContext<CodeEditorView>) {}

    fn code_text_styles(
        &self,
        appearance: &Appearance,
        line_height_override: Option<f32>,
        _ctx: &AppContext,
    ) -> RichTextStyles {
        default_code_text_styles(appearance, line_height_override)
    }

    fn record_toggle_find_option(
        &self,
        _option: CodeEditorFindOption,
        _enabled: bool,
        _ctx: &AppContext,
    ) {
    }

    fn create_comment_editor(
        &self,
        _comment_model: ModelHandle<EditorCommentsModel>,
        _ctx: &mut ViewContext<CodeEditorView>,
    ) -> Option<Box<dyn CommentEditorBridge>> {
        None
    }

    fn comment_editor_laid_out_size(
        &self,
        _window_id: WindowId,
        _entity_id: EntityId,
        _ctx: &AppContext,
    ) -> Option<Vector2F> {
        None
    }

    fn comment_editor_text(
        &self,
        _window_id: WindowId,
        _entity_id: EntityId,
        _ctx: &AppContext,
    ) -> String {
        String::new()
    }

    fn create_find_action_button(
        &self,
        _label: &'static str,
        _width: f32,
        _height: f32,
        _disabled: bool,
        _on_click: Box<dyn Fn(&mut EventContext) + 'static>,
        _ctx: &mut ViewContext<CodeEditorFind>,
    ) -> Box<dyn CodeEditorButtonBridge> {
        Box::new(NoopButtonBridge)
    }

    fn create_nav_bar_button(
        &self,
        _label: &'static str,
        _icon: Icon,
        _on_click: Box<dyn Fn(&mut EventContext) + 'static>,
        _ctx: &mut ViewContext<NavBar>,
    ) -> Box<dyn CodeEditorButtonBridge> {
        Box::new(NoopButtonBridge)
    }
}

/// Default no-op [`CodeEditorHost`] used in tests or standalone environments without an app host.
#[derive(Default)]
pub struct DefaultCodeEditorHost {
    pub settings: CodeEditorSettingsSnapshot,
}

impl CodeEditorHost for DefaultCodeEditorHost {
    fn settings(&self, _ctx: &AppContext) -> CodeEditorSettingsSnapshot {
        self.settings.clone()
    }
}

/// Singleton model holding the active [`CodeEditorHost`] implementation.
pub struct CodeEditorHostModel {
    host: Arc<dyn CodeEditorHost>,
}

impl CodeEditorHostModel {
    pub fn new(host: Arc<dyn CodeEditorHost>) -> Self {
        Self { host }
    }

    pub fn host(&self) -> Arc<dyn CodeEditorHost> {
        Arc::clone(&self.host)
    }

    pub fn set_host(&mut self, host: Arc<dyn CodeEditorHost>) {
        self.host = host;
    }

    pub fn current(ctx: &AppContext) -> Arc<dyn CodeEditorHost> {
        if ctx.has_singleton_model::<Self>() {
            Self::as_ref(ctx).host()
        } else {
            Arc::new(DefaultCodeEditorHost::default())
        }
    }
}

impl Entity for CodeEditorHostModel {
    type Event = ();
}

impl SingletonEntity for CodeEditorHostModel {}

pub(crate) fn word_unit(ctx: &AppContext) -> warp_editor::selection::TextUnit {
    warp_editor::selection::TextUnit::Word(
        CodeEditorHostModel::current(ctx)
            .settings(ctx)
            .word_boundary_policy,
    )
}
