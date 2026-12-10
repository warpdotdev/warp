mod config;

use std::path::PathBuf;

use warp_core::ui::Icon;
use warp_core::ui::appearance::Appearance;
use warp_core::ui::theme::color::internal_colors;
use warpui::elements::{
    Align, ClippedScrollStateHandle, ClippedScrollable, ConstrainedBox, Container,
    CrossAxisAlignment, Element, Fill, Flex, Hoverable, MainAxisAlignment, MainAxisSize,
    MouseStateHandle, ParentElement, ScrollbarWidth, Shrinkable, Text,
};
use warpui::fonts::{Properties, Weight};
use warpui::platform::Cursor;
use warpui::ui_components::components::UiComponent;
use warpui::{AppContext, Entity, SingletonEntity, TypedActionView, View, ViewContext};

pub use config::SshHost;

use crate::ui_components::buttons::icon_button;
use crate::ui_components::item_highlight::ItemHighlightState;

const TITLE_FONT_SIZE: f32 = 13.;
const ALIAS_FONT_SIZE: f32 = 14.;
const DETAIL_FONT_SIZE: f32 = 12.;
const ROW_ICON_SIZE: f32 = 16.;

#[derive(Clone, Debug)]
pub enum SshHostsAction {
    Connect(usize),
    Refresh,
    OpenConfig,
}

#[derive(Clone, Debug)]
pub enum SshHostsEvent {
    Connect(SshHost),
}

struct HostRow {
    host: SshHost,
    mouse_state: MouseStateHandle,
}

/// Tool panel listing the hosts in the user's OpenSSH client config, each of which opens an SSH
/// session in a new tab when clicked.
pub struct SshHostsView {
    ssh_dir: Option<PathBuf>,
    config_exists: bool,
    rows: Vec<HostRow>,
    scroll_state: ClippedScrollStateHandle,
    refresh_button: MouseStateHandle,
    open_config_button: MouseStateHandle,
}

impl SshHostsView {
    pub fn new() -> Self {
        let mut view = Self {
            ssh_dir: config::default_ssh_dir(),
            config_exists: false,
            rows: Vec::new(),
            scroll_state: Default::default(),
            refresh_button: Default::default(),
            open_config_button: Default::default(),
        };
        view.load_hosts();
        view
    }

    /// Re-reads the SSH config so edits made outside Warp show up.
    pub fn reload(&mut self, ctx: &mut ViewContext<Self>) {
        self.load_hosts();
        ctx.notify();
    }

    fn load_hosts(&mut self) {
        let Some(ssh_dir) = &self.ssh_dir else {
            self.config_exists = false;
            self.rows.clear();
            return;
        };
        self.config_exists = ssh_dir.join("config").is_file();
        self.rows = config::load_hosts(ssh_dir)
            .into_iter()
            .map(|host| HostRow {
                host,
                mouse_state: Default::default(),
            })
            .collect();
    }

    fn render_header(&self, appearance: &Appearance) -> Box<dyn Element> {
        let theme = appearance.theme();
        let title = Text::new_inline("SSH hosts", appearance.ui_font_family(), TITLE_FONT_SIZE)
            .with_color(internal_colors::text_main(theme, theme.background()))
            .with_style(Properties::default().weight(Weight::Semibold))
            .finish();

        let mut buttons = Flex::row()
            .with_cross_axis_alignment(CrossAxisAlignment::Center)
            .with_spacing(2.)
            .with_main_axis_size(MainAxisSize::Min)
            .with_child(self.render_header_button(
                appearance,
                Icon::Refresh,
                "Reload ~/.ssh/config",
                self.refresh_button.clone(),
                SshHostsAction::Refresh,
            ));
        if self.config_exists {
            buttons.add_child(self.render_header_button(
                appearance,
                Icon::LinkExternal,
                "Open ~/.ssh/config",
                self.open_config_button.clone(),
                SshHostsAction::OpenConfig,
            ));
        }

        Container::new(
            Flex::row()
                .with_main_axis_size(MainAxisSize::Max)
                .with_main_axis_alignment(MainAxisAlignment::SpaceBetween)
                .with_cross_axis_alignment(CrossAxisAlignment::Center)
                .with_child(Shrinkable::new(1., title).finish())
                .with_child(buttons.finish())
                .finish(),
        )
        .with_padding_left(10.)
        .with_padding_right(6.)
        .with_padding_bottom(4.)
        .finish()
    }

    fn render_header_button(
        &self,
        appearance: &Appearance,
        icon: Icon,
        tooltip: &'static str,
        mouse_state: MouseStateHandle,
        action: SshHostsAction,
    ) -> Box<dyn Element> {
        let tooltip = appearance
            .ui_builder()
            .tool_tip(tooltip.to_string())
            .build()
            .finish();
        icon_button(appearance, icon, false, mouse_state)
            .with_tooltip(move || tooltip)
            .build()
            .on_click(move |ctx, _, _| {
                ctx.dispatch_typed_action(action.clone());
            })
            .with_cursor(Cursor::PointingHand)
            .finish()
    }

    fn render_row(index: usize, row: &HostRow, appearance: &Appearance) -> Box<dyn Element> {
        let host = row.host.clone();
        Hoverable::new(row.mouse_state.clone(), move |mouse_state| {
            let highlight = ItemHighlightState::new(false, mouse_state);
            let theme = appearance.theme();
            let color = highlight.text_and_icon_color(appearance);

            let mut labels = Flex::column()
                .with_main_axis_size(MainAxisSize::Min)
                .with_child(
                    Text::new_inline(
                        host.alias.clone(),
                        appearance.ui_font_family(),
                        ALIAS_FONT_SIZE,
                    )
                    .with_color(color)
                    .with_style(Properties::default().weight(Weight::Medium))
                    .finish(),
                );
            if let Some(summary) = host.connection_summary() {
                labels.add_child(
                    Text::new_inline(summary, appearance.ui_font_family(), DETAIL_FONT_SIZE)
                        .with_color(internal_colors::text_disabled(theme, theme.background()))
                        .finish(),
                );
            }

            let icon = ConstrainedBox::new(Icon::Globe.to_warpui_icon(color.into()).finish())
                .with_width(ROW_ICON_SIZE)
                .with_height(ROW_ICON_SIZE)
                .finish();

            let mut container = Container::new(
                Flex::row()
                    .with_cross_axis_alignment(CrossAxisAlignment::Center)
                    .with_child(Container::new(icon).with_margin_right(8.).finish())
                    .with_child(Shrinkable::new(1., labels.finish()).finish())
                    .finish(),
            )
            .with_vertical_padding(5.)
            .with_horizontal_padding(8.);
            if let Some(background) = highlight.background_color(appearance) {
                container = container.with_background(background);
            }
            if let Some(corner_radius) = highlight.corner_radius() {
                container = container.with_corner_radius(corner_radius);
            }
            container.finish()
        })
        .on_click(move |ctx, _, _| {
            ctx.dispatch_typed_action(SshHostsAction::Connect(index));
        })
        .with_cursor(Cursor::PointingHand)
        .finish()
    }

    fn render_empty_state(&self, appearance: &Appearance) -> Box<dyn Element> {
        let theme = appearance.theme();
        let message = if self.config_exists {
            "No hosts found in ~/.ssh/config.\nAdd a Host entry to see it here."
        } else {
            "No ~/.ssh/config found.\nCreate one with Host entries to see them here."
        };
        Align::new(
            Container::new(
                Text::new(message, appearance.ui_font_family(), DETAIL_FONT_SIZE)
                    .with_color(internal_colors::text_sub(theme, theme.background()))
                    .finish(),
            )
            .with_uniform_padding(24.)
            .finish(),
        )
        .finish()
    }
}

impl Entity for SshHostsView {
    type Event = SshHostsEvent;
}

impl TypedActionView for SshHostsView {
    type Action = SshHostsAction;

    fn handle_action(&mut self, action: &Self::Action, ctx: &mut ViewContext<Self>) {
        match action {
            SshHostsAction::Connect(index) => {
                if let Some(row) = self.rows.get(*index) {
                    ctx.emit(SshHostsEvent::Connect(row.host.clone()));
                }
            }
            SshHostsAction::Refresh => self.reload(ctx),
            SshHostsAction::OpenConfig => {
                if let Some(ssh_dir) = &self.ssh_dir {
                    ctx.open_file_path(&ssh_dir.join("config"));
                }
            }
        }
    }
}

impl View for SshHostsView {
    fn ui_name() -> &'static str {
        "SshHostsView"
    }

    fn render(&self, app: &AppContext) -> Box<dyn Element> {
        let appearance = Appearance::as_ref(app);
        let theme = appearance.theme();

        let body = if self.rows.is_empty() {
            self.render_empty_state(appearance)
        } else {
            let rows = Flex::column()
                .with_main_axis_size(MainAxisSize::Min)
                .with_cross_axis_alignment(CrossAxisAlignment::Stretch)
                .with_children(
                    self.rows
                        .iter()
                        .enumerate()
                        .map(|(index, row)| Self::render_row(index, row, appearance)),
                )
                .finish();
            ClippedScrollable::vertical(
                self.scroll_state.clone(),
                Container::new(rows).with_horizontal_padding(4.).finish(),
                ScrollbarWidth::Auto,
                theme.disabled_text_color(theme.background()).into(),
                theme.main_text_color(theme.background()).into(),
                Fill::None,
            )
            .finish()
        };

        Flex::column()
            .with_main_axis_size(MainAxisSize::Max)
            .with_cross_axis_alignment(CrossAxisAlignment::Stretch)
            .with_child(self.render_header(appearance))
            .with_child(Shrinkable::new(1., body).finish())
            .finish()
    }
}
