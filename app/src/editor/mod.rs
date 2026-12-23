pub mod accept_autosuggestion_keybinding_view;
#[cfg(feature = "voice_input")]
#[path = "view/voice.rs"]
mod voice;

use std::any::Any;
use std::sync::Arc;

use input_classifier::InputType;
use pathfinder_color::ColorU;
use settings::Setting as _;
use warp_core::send_telemetry_from_ctx;
use warp_core::ui::appearance::Appearance;
use warp_core::ui::icons::Icon;
use warp_core::ui::theme::Fill;
pub use warp_editor_view::{autosuggestion_ignore_view, *};
use warpui::clipboard::ClipboardContent;
use warpui::elements::{ChildView, CornerRadius, MouseStateHandle, Radius};
use warpui::fonts::Weight;
use warpui::keymap::Keystroke;
use warpui::ui_components::button::Button;
use warpui::ui_components::components::{UiComponent, UiComponentStyles};
use warpui::{
    AppContext, Element, ModelHandle, SingletonEntity, ViewContext, ViewHandle, WindowId,
};

use crate::BlocklistAIHistoryModel;
use crate::ai::agent::ImageContext;
use crate::ai::blocklist::{BlocklistAIContextModel, PendingAttachment, PendingFile};
use crate::ai::predict::next_command_model::NextCommandModel;
// Re-exported for use by the `warp_tui` TUI front-end, which needs to
// construct and subscribe to `CodeEditorModel` in char-cell mode.
pub use crate::code::editor::model::{CodeEditorModel, CodeEditorModelEvent, LineBound};
use crate::editor::accept_autosuggestion_keybinding_view::AcceptAutosuggestionKeybinding;
use crate::search::ai_context_menu::view::{AIContextMenu, AIContextMenuEvent};
use crate::server::telemetry::TelemetryEvent;
#[cfg(feature = "voice_input")]
use crate::settings::AISettingsChangedEvent;
use crate::settings::{AISettings, AppEditorSettings, InputSettings, SelectionSettings};
use crate::suggestions::ignored_suggestions_model::{IgnoredSuggestionsModel, SuggestionType};
use crate::ui_components::avatar::{Avatar, AvatarContent};
use crate::ui_components::buttons::icon_button;
use crate::util::bindings::{CustomAction, keybinding_name_to_keystroke};
use crate::util::image::resize_image;
use crate::view_components::DismissibleToast;
pub use crate::voice::transcriber::{Transcriber, VoiceTranscriber};
use crate::workspace::{ToastStack, Workspace};

pub struct AppEditorHost;

struct AcceptAutosuggestionKeybindingViewBridge(ViewHandle<AcceptAutosuggestionKeybinding>);

impl AcceptAutosuggestionKeybindingBridge for AcceptAutosuggestionKeybindingViewBridge {
    fn render(&self) -> Box<dyn Element> {
        ChildView::new(&self.0).finish()
    }

    fn close_menu(&self, ctx: &mut AppContext) {
        self.0.update(ctx, |view, ctx| view.close_menu(ctx));
    }
}

struct AppAIContextMenuBridge(ViewHandle<AIContextMenu>);

impl AIContextMenuBridge for AppAIContextMenuBridge {
    fn render(&self) -> Box<dyn Element> {
        ChildView::new(&self.0).finish()
    }

    fn should_render(&self, ctx: &AppContext) -> bool {
        self.0.as_ref(ctx).should_render(ctx)
    }

    fn as_any(&self) -> &dyn Any {
        &self.0
    }
}

struct AppNextCommandProvider(ModelHandle<NextCommandModel>);

impl NextCommandProvider for AppNextCommandProvider {
    fn command_suggestion(&self, ctx: &AppContext) -> Option<String> {
        self.0
            .as_ref(ctx)
            .get_state()
            .command_suggestion()
            .map(ToOwned::to_owned)
    }

    fn is_cycling(&self, ctx: &AppContext) -> bool {
        self.0.as_ref(ctx).get_state().is_cycling()
    }

    fn clear(&self, ctx: &mut AppContext) {
        self.0.update(ctx, |model, _| {
            model.clear_state();
        });
    }
}

struct AppAttachmentSink(ModelHandle<BlocklistAIContextModel>);

impl EditorAttachmentSink for AppAttachmentSink {
    fn append_pending_images(&self, images: Vec<ProcessedAttachedImage>, ctx: &mut AppContext) {
        let images = images
            .into_iter()
            .map(|img| ImageContext {
                data: img.data,
                mime_type: img.mime_type,
                file_name: img.file_name,
                is_figma: img.is_figma,
            })
            .collect();
        self.0.update(ctx, |context_model, ctx| {
            context_model.append_pending_images(images, ctx);
        });
    }

    fn append_pending_files(&self, files: Vec<PendingFileAttachment>, ctx: &mut AppContext) {
        let attachments = files
            .into_iter()
            .map(|file| {
                PendingAttachment::File(PendingFile {
                    file_name: file.file_name,
                    file_path: file.file_path,
                    mime_type: file.mime_type,
                })
            })
            .collect();
        self.0.update(ctx, |context_model, ctx| {
            context_model.append_pending_attachments(attachments, ctx);
        });
    }
}

/// App-specific convenience extensions on [`EditorView`].
pub trait EditorViewAppExt {
    fn with_next_command_model(self, next_command_model: ModelHandle<NextCommandModel>) -> Self;
    fn with_context_model(self, context_model: ModelHandle<BlocklistAIContextModel>) -> Self;
    fn ai_context_menu(&self) -> Option<&ViewHandle<AIContextMenu>>;
}

impl EditorViewAppExt for EditorView {
    fn with_next_command_model(self, next_command_model: ModelHandle<NextCommandModel>) -> Self {
        self.with_next_command_provider(Box::new(AppNextCommandProvider(next_command_model)))
    }

    fn with_context_model(self, context_model: ModelHandle<BlocklistAIContextModel>) -> Self {
        self.with_attachment_sink(Box::new(AppAttachmentSink(context_model)))
    }

    fn ai_context_menu(&self) -> Option<&ViewHandle<AIContextMenu>> {
        self.ai_context_menu_bridge()?
            .as_any()
            .downcast_ref::<ViewHandle<AIContextMenu>>()
    }
}

impl EditorHost for AppEditorHost {
    fn settings(&self, ctx: &AppContext) -> EditorSettingsSnapshot {
        let editor_settings = AppEditorSettings::as_ref(ctx);
        let input_settings = InputSettings::as_ref(ctx);
        let ai_settings = AISettings::as_ref(ctx);
        EditorSettingsSnapshot {
            cursor_display_type: *editor_settings.cursor_display_type,
            cursor_blink: *editor_settings.cursor_blink.value(),
            vim_mode_enabled: editor_settings.vim_mode_enabled(),
            vim_unnamed_system_clipboard: *editor_settings.vim_unnamed_system_clipboard.value(),
            autocomplete_symbols: *editor_settings.autocomplete_symbols,
            enable_autosuggestions: *editor_settings.enable_autosuggestions,
            autosuggestion_keybinding_hint: *editor_settings.autosuggestion_keybinding_hint,
            show_autosuggestion_ignore_button: *editor_settings.show_autosuggestion_ignore_button,
            is_universal_developer_input_enabled: input_settings
                .is_universal_developer_input_enabled(ctx),
            is_any_ai_enabled: ai_settings.is_any_ai_enabled(ctx),
            at_context_menu_in_terminal_mode: *input_settings.at_context_menu_in_terminal_mode,
            voice_input_toggle_key_code: ai_settings.voice_input_toggle_key.value().to_key_code(),
        }
    }

    fn subscribe_editor_view(&self, ctx: &mut ViewContext<EditorView>) {
        let editor_settings_handle = AppEditorSettings::handle(ctx);
        ctx.subscribe_to_model(&editor_settings_handle, |editor, _, _, ctx| {
            editor.sync_settings_from_host(ctx);
        });

        #[cfg(feature = "voice_input")]
        {
            use crate::workspaces::user_workspaces::UserWorkspaces;

            ctx.subscribe_to_model(&UserWorkspaces::handle(ctx), |me, _handle, _event, ctx| {
                me.update_voice_transcription_options(
                    voice::AppVoiceDelegate::voice_options(ctx),
                    ctx,
                );
                ctx.notify();
            });

            ctx.subscribe_to_model(
                &AISettings::handle(ctx),
                |editor, _, event, ctx| match event {
                    AISettingsChangedEvent::VoiceInputEnabled { .. } => editor
                        .update_voice_transcription_options(
                            voice::AppVoiceDelegate::voice_options(ctx),
                            ctx,
                        ),
                    AISettingsChangedEvent::VoiceInputToggleKey { .. } => ctx.notify(),
                    _ => {}
                },
            );
        }
    }

    fn keybinding_name_to_keystroke(&self, name: &str, ctx: &AppContext) -> Option<Keystroke> {
        keybinding_name_to_keystroke(name, ctx)
    }

    fn show_error_toast(
        &self,
        message: String,
        persistent: bool,
        window_id: WindowId,
        ctx: &mut AppContext,
    ) {
        ToastStack::handle(ctx).update(ctx, |toast_stack, ctx| {
            let toast = DismissibleToast::error(message);
            if persistent {
                toast_stack.add_persistent_toast(toast, window_id, ctx);
            } else {
                toast_stack.add_ephemeral_toast(toast, window_id, ctx);
            }
        });
    }

    fn is_shell_command_suggestion_ignored(&self, command: &str, ctx: &AppContext) -> bool {
        IgnoredSuggestionsModel::as_ref(ctx).is_ignored(command, SuggestionType::ShellCommand)
    }

    fn ctrl_c_blockers(&self, ctx: &AppContext) -> (bool, bool) {
        let terminal_view = ctx
            .windows()
            .active_window()
            .and_then(|active_window| {
                ctx.views_of_type::<Workspace>(active_window)
                    .and_then(|views| views.first().cloned())
            })
            .and_then(|workspace| {
                workspace
                    .as_ref(ctx)
                    .active_tab_pane_group()
                    .as_ref(ctx)
                    .active_session_view(ctx)
            });

        let is_agent_responding = terminal_view
            .as_ref()
            .and_then(|terminal_view| {
                BlocklistAIHistoryModel::as_ref(ctx).active_conversation(terminal_view.id())
            })
            .is_some_and(|conversation| {
                conversation.status().is_in_progress() && conversation.exchange_count() > 0
            });

        let is_pending_passive_ai_block = terminal_view.is_some_and(|terminal_view| {
            let terminal_model = terminal_view.as_ref(ctx).model.lock();
            terminal_model
                .block_list()
                .last_non_hidden_ai_block_handle(ctx)
                .is_some_and(|ai_block| {
                    let block = ai_block.as_ref(ctx);
                    block.is_passive_conversation()
                        && (block.find_undismissed_code_diff(ctx).is_some()
                            || block.pending_unit_test_suggestion(ctx).is_some_and(
                                |suggested_prompt| {
                                    !suggested_prompt.as_ref(ctx).is_keybindings_hidden()
                                },
                            ))
                })
        });

        (is_agent_responding, is_pending_passive_ai_block)
    }

    fn read_for_middle_click_paste(&self, ctx: &mut AppContext) -> Option<ClipboardContent> {
        SelectionSettings::handle(ctx).update(ctx, |selection, ctx| {
            selection.read_for_middle_click_paste(ctx)
        })
    }

    fn maybe_write_to_linux_selection_clipboard(
        &self,
        content_fn: Box<dyn FnOnce(&AppContext) -> ClipboardContent>,
        ctx: &mut AppContext,
    ) {
        SelectionSettings::handle(ctx).update(ctx, |selection_settings, ctx| {
            selection_settings.maybe_write_to_linux_selection_clipboard(|ctx| content_fn(ctx), ctx);
        });
    }

    fn send_attached_images_telemetry(
        &self,
        num_images: usize,
        is_udi_enabled: bool,
        ctx: &AppContext,
    ) {
        send_telemetry_from_ctx!(
            TelemetryEvent::AttachedImagesToAgentModeQuery {
                num_images,
                is_udi_enabled,
            },
            ctx
        );
    }

    fn send_at_menu_interacted_telemetry(
        &self,
        action: &'static str,
        item_count: usize,
        query_length: usize,
        is_udi_enabled: bool,
        current_input_mode: InputType,
        ctx: &AppContext,
    ) {
        send_telemetry_from_ctx!(
            TelemetryEvent::AtMenuInteracted {
                action: action.to_string(),
                item_count: Some(item_count),
                query_length: Some(query_length),
                is_udi_enabled,
                current_input_mode,
            },
            ctx
        );
    }

    fn image_resizer(&self) -> ImageResizerFn {
        Arc::new(|bytes| resize_image(bytes).map_err(|err| format!("{err:?}")))
    }

    fn render_peer_avatar(
        &self,
        image_url: Option<String>,
        display_name: String,
        color: Fill,
        font_size: f32,
        avatar_size: f32,
        appearance: &Appearance,
    ) -> Option<Box<dyn Element>> {
        let avatar_styles = UiComponentStyles {
            width: Some(avatar_size),
            height: Some(avatar_size),
            border_radius: Some(CornerRadius::with_all(Radius::Percentage(50.))),
            border_width: Some(1.),
            font_color: Some(ColorU::black()),
            font_family_id: Some(appearance.ui_font_family()),
            font_weight: Some(Weight::Bold),
            font_size: Some(font_size),
            border_color: Some(color.into()),
            background: Some(color.into()),
            ..Default::default()
        };

        let content = image_url
            .map(|url| AvatarContent::Image {
                url,
                display_name: display_name.clone(),
            })
            .unwrap_or(AvatarContent::DisplayName(display_name));

        Some(Avatar::new(content, avatar_styles).build().finish())
    }

    fn render_icon_button(
        &self,
        appearance: &Appearance,
        icon: Icon,
        is_active: bool,
        mouse_handle: MouseStateHandle,
    ) -> Button {
        icon_button(appearance, icon, is_active, mouse_handle)
    }

    fn create_accept_autosuggestion_keybinding(
        &self,
        ctx: &mut ViewContext<EditorView>,
    ) -> Option<Box<dyn AcceptAutosuggestionKeybindingBridge>> {
        let view = ctx.add_typed_action_view(AcceptAutosuggestionKeybinding::new);
        Some(Box::new(AcceptAutosuggestionKeybindingViewBridge(view)))
    }

    fn create_ai_context_menu(
        &self,
        ctx: &mut ViewContext<EditorView>,
    ) -> Option<Box<dyn AIContextMenuBridge>> {
        let ai_context_menu = ctx.add_typed_action_view(AIContextMenu::new);
        ctx.subscribe_to_view(
            &ai_context_menu,
            |me, _, event: &AIContextMenuEvent, ctx| {
                let is_udi_enabled =
                    InputSettings::as_ref(ctx).is_universal_developer_input_enabled(ctx);
                let current_input_mode = if me.is_ai_input() {
                    InputType::AI
                } else {
                    InputType::Shell
                };
                match event {
                    AIContextMenuEvent::Close {
                        item_count,
                        query_length,
                    } => {
                        send_telemetry_from_ctx!(
                            TelemetryEvent::AtMenuInteracted {
                                action: "cancelled".to_string(),
                                item_count: *item_count,
                                query_length: Some(*query_length),
                                is_udi_enabled,
                                current_input_mode,
                            },
                            ctx
                        );

                        ctx.emit(Event::SetAIContextMenuOpen(false));
                        ctx.focus_self();
                        ctx.notify();
                    }
                    AIContextMenuEvent::ResultAccepted {
                        action,
                        item_count,
                        query_length,
                    } => {
                        send_telemetry_from_ctx!(
                            TelemetryEvent::AtMenuInteracted {
                                action: "item_selected".to_string(),
                                item_count: *item_count,
                                query_length: Some(*query_length),
                                is_udi_enabled,
                                current_input_mode,
                            },
                            ctx
                        );

                        ctx.emit(Event::AcceptAIContextMenuItem(OpaqueEventPayload(
                            Box::new(action.clone()),
                        )));
                        ctx.focus_self();
                        ctx.notify();
                    }
                    AIContextMenuEvent::CategorySelected { category } => {
                        ctx.emit(Event::SelectAIContextMenuCategory(OpaqueEventPayload(
                            Box::new(*category),
                        )));
                        ctx.focus_self();
                        ctx.notify();
                    }
                }
            },
        );
        Some(Box::new(AppAIContextMenuBridge(ai_context_menu)))
    }

    #[cfg(feature = "voice_input")]
    fn create_voice_delegate(
        &self,
        ctx: &mut ViewContext<EditorView>,
    ) -> Option<Box<dyn EditorVoiceDelegate>> {
        Some(Box::new(voice::AppVoiceDelegate::new(ctx)))
    }
}

pub fn init(app: &mut AppContext) {
    if !app.has_singleton_model::<EditorHostModel>() {
        app.add_singleton_model(|_| EditorHostModel::new(Arc::new(AppEditorHost)));
    }
    warp_editor_view::init(
        EditorCustomActions {
            copy: Some(CustomAction::Copy as isize),
            cut: Some(CustomAction::Cut as isize),
            paste: Some(CustomAction::Paste as isize),
            #[cfg(windows)]
            windows_paste: Some(CustomAction::WindowsPaste as isize),
            undo: Some(CustomAction::Undo as isize),
            redo: Some(CustomAction::Redo as isize),
            select_all: Some(CustomAction::SelectAll as isize),
            add_next_occurrence: Some(CustomAction::AddNextOccurrence as isize),
            clear_editor: Some(CustomAction::ClearEditor as isize),
            add_cursor_above: Some(CustomAction::AddCursorAbove as isize),
            add_cursor_below: Some(CustomAction::AddCursorBelow as isize),
        },
        app,
    );
}
