//! Host seam connecting `warp_editor_view` to app-level services (settings, toasts, telemetry,
//! AI context menus, voice input, and shared UI buttons/avatars).

use std::any::Any;
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

use input_classifier::InputType;
use warp_core::ui::appearance::Appearance;
use warp_core::ui::icons::Icon;
use warp_core::ui::theme::Fill;
use warpui::clipboard::ClipboardContent;
use warpui::elements::MouseStateHandle;
use warpui::keymap::Keystroke;
use warpui::platform::keyboard::KeyCode;
use warpui::ui_components::button::{Button, ButtonVariant};
use warpui::{AppContext, Element, Entity, SingletonEntity, ViewContext, WindowId};

use crate::cursor_settings::{CursorBlink, CursorDisplayType};
use crate::view::EditorView;

/// Keymap context flag names shared with the host application.
pub mod keymap_flags {
    pub const AUTOSUGGESTIONS_ENABLED_FLAG: &str = "Autosuggestions_Enabled";
    pub const TERMINAL_INPUT_PAGE_KEYS_HANDLED_BY_INPUT: &str =
        "TerminalInputPageKeysHandledByInput";
    pub const CTRL_ENTER_ACCEPTS_PROMPT_SUGGESTION: &str = "CtrlEnterAcceptsPromptSuggestion";
    pub const CTRL_ENTER_ENTERS_AGENT_VIEW: &str = "CtrlEnterEntersAgentView";
    pub const AGENT_VIEW_ENABLED: &str = "FeatureFlag.AgentView";
    pub const CLI_AGENT_RICH_INPUT_OPEN: &str = "CLIAgentRichInputOpen";
}

/// Custom action tags passed from the host application when registering editor keybindings.
#[derive(Clone, Copy, Debug, Default)]
pub struct EditorCustomActions {
    pub copy: Option<isize>,
    pub cut: Option<isize>,
    pub paste: Option<isize>,
    #[cfg(windows)]
    pub windows_paste: Option<isize>,
    pub undo: Option<isize>,
    pub redo: Option<isize>,
    pub select_all: Option<isize>,
    pub add_next_occurrence: Option<isize>,
    pub clear_editor: Option<isize>,
    pub add_cursor_above: Option<isize>,
    pub add_cursor_below: Option<isize>,
}

/// Snapshot of editor-relevant settings queried from the host application.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EditorSettingsSnapshot {
    pub cursor_display_type: CursorDisplayType,
    pub cursor_blink: CursorBlink,
    pub vim_mode_enabled: bool,
    pub vim_unnamed_system_clipboard: bool,
    pub autocomplete_symbols: bool,
    pub enable_autosuggestions: bool,
    pub autosuggestion_keybinding_hint: bool,
    pub show_autosuggestion_ignore_button: bool,
    pub is_universal_developer_input_enabled: bool,
    pub is_any_ai_enabled: bool,
    pub at_context_menu_in_terminal_mode: bool,
    pub voice_input_toggle_key_code: Option<KeyCode>,
}

impl Default for EditorSettingsSnapshot {
    fn default() -> Self {
        Self {
            cursor_display_type: CursorDisplayType::default(),
            cursor_blink: CursorBlink::default(),
            vim_mode_enabled: false,
            vim_unnamed_system_clipboard: false,
            autocomplete_symbols: true,
            enable_autosuggestions: true,
            autosuggestion_keybinding_hint: true,
            show_autosuggestion_ignore_button: false,
            is_universal_developer_input_enabled: false,
            is_any_ai_enabled: false,
            at_context_menu_in_terminal_mode: false,
            voice_input_toggle_key_code: None,
        }
    }
}

/// Type-erased payload carried by host-provided AI context menu events.
pub struct OpaqueEventPayload(pub Box<dyn Any>);

impl fmt::Debug for OpaqueEventPayload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("OpaqueEventPayload(..)")
    }
}

/// Processed image ready to be attached to an AI context sink.
#[derive(Clone, Debug)]
pub struct ProcessedAttachedImage {
    pub data: String,
    pub mime_type: String,
    pub file_name: String,
    pub is_figma: bool,
}

/// Non-image file attachment ready to be forwarded to an AI context sink.
#[derive(Clone, Debug)]
pub struct PendingFileAttachment {
    pub file_name: String,
    pub file_path: PathBuf,
    pub mime_type: String,
}

/// Supplies intelligent next-command suggestions to an [`EditorView`].
pub trait NextCommandProvider: 'static {
    fn command_suggestion(&self, ctx: &AppContext) -> Option<String>;
    fn is_cycling(&self, ctx: &AppContext) -> bool;
    fn clear(&self, ctx: &mut AppContext);
}

/// Receives processed image and file attachments from an [`EditorView`].
pub trait EditorAttachmentSink: 'static {
    fn append_pending_images(&self, images: Vec<ProcessedAttachedImage>, ctx: &mut AppContext);
    fn append_pending_files(&self, files: Vec<PendingFileAttachment>, ctx: &mut AppContext);
}

/// Bridge for a host-provided inline autosuggestion keybinding view.
pub trait AcceptAutosuggestionKeybindingBridge: 'static {
    fn render(&self) -> Box<dyn Element>;
    fn close_menu(&self, ctx: &mut AppContext);
}

/// Bridge for a host-provided AI `@`-context menu view.
pub trait AIContextMenuBridge: 'static {
    fn render(&self) -> Box<dyn Element>;
    fn should_render(&self, ctx: &AppContext) -> bool;
    fn as_any(&self) -> &dyn Any;
}

/// Host-provided voice input delegate for an [`EditorView`].
#[cfg(feature = "voice_input")]
pub trait EditorVoiceDelegate: 'static {
    fn is_voice_input_active(&self) -> bool;
    fn voice_cursor_icon(&self) -> Option<Icon>;
    fn should_show_button(&self) -> bool;
    fn update_voice_transcription_options(
        &mut self,
        options: crate::view::VoiceTranscriptionOptions,
        ctx: &mut ViewContext<EditorView>,
    );
    fn toggle_voice_input(
        &mut self,
        source: &voice_input::VoiceInputToggledFrom,
        is_focused: bool,
        is_ai_input: bool,
        ctx: &mut ViewContext<EditorView>,
    ) -> bool;
    fn stop_voice_input(&mut self, cancel_transcription: bool, ctx: &mut ViewContext<EditorView>);
    fn render_voice_controls(
        &self,
        icon_size: f32,
        appearance: &Appearance,
        ctx: &AppContext,
    ) -> Vec<Box<dyn Element>>;
    fn as_any(&self) -> &dyn Any;
    fn as_any_mut(&mut self) -> &mut dyn Any;
}

/// Callback used to resize attached images on a background task.
pub type ImageResizerFn = Arc<dyn Fn(&[u8]) -> Result<Vec<u8>, String> + Send + Sync>;

/// Host services injected by the application into `warp_editor_view`.
pub trait EditorHost: 'static {
    fn settings(&self, ctx: &AppContext) -> EditorSettingsSnapshot;

    /// Subscribe the given `EditorView` to host settings changes so cached fields stay in sync.
    fn subscribe_editor_view(&self, _ctx: &mut ViewContext<EditorView>) {}

    fn keybinding_name_to_keystroke(&self, _name: &str, _ctx: &AppContext) -> Option<Keystroke> {
        None
    }

    fn show_error_toast(
        &self,
        _message: String,
        _persistent: bool,
        _window_id: WindowId,
        _ctx: &mut AppContext,
    ) {
    }

    fn is_shell_command_suggestion_ignored(&self, _command: &str, _ctx: &AppContext) -> bool {
        false
    }

    /// Returns `(is_agent_responding, is_pending_passive_ai_block)` for Ctrl+C handling.
    fn ctrl_c_blockers(&self, _ctx: &AppContext) -> (bool, bool) {
        (false, false)
    }

    fn read_for_middle_click_paste(&self, _ctx: &mut AppContext) -> Option<ClipboardContent> {
        None
    }

    fn maybe_write_to_linux_selection_clipboard(
        &self,
        _content_fn: Box<dyn FnOnce(&AppContext) -> ClipboardContent>,
        _ctx: &mut AppContext,
    ) {
    }

    fn send_attached_images_telemetry(
        &self,
        _num_images: usize,
        _is_udi_enabled: bool,
        _ctx: &AppContext,
    ) {
    }

    fn send_at_menu_interacted_telemetry(
        &self,
        _action: &'static str,
        _item_count: usize,
        _query_length: usize,
        _is_udi_enabled: bool,
        _current_input_mode: InputType,
        _ctx: &AppContext,
    ) {
    }

    fn image_resizer(&self) -> ImageResizerFn {
        Arc::new(|bytes| Ok(bytes.to_vec()))
    }

    fn render_peer_avatar(
        &self,
        _image_url: Option<String>,
        _display_name: String,
        _color: Fill,
        _font_size: f32,
        _avatar_size: f32,
        _appearance: &Appearance,
    ) -> Option<Box<dyn Element>> {
        None
    }

    fn render_icon_button(
        &self,
        appearance: &Appearance,
        icon: Icon,
        is_active: bool,
        mouse_handle: MouseStateHandle,
    ) -> Button {
        let _ = (icon, is_active);
        appearance
            .ui_builder()
            .button(ButtonVariant::Secondary, mouse_handle)
    }

    fn create_accept_autosuggestion_keybinding(
        &self,
        _ctx: &mut ViewContext<EditorView>,
    ) -> Option<Box<dyn AcceptAutosuggestionKeybindingBridge>> {
        None
    }

    fn create_ai_context_menu(
        &self,
        _ctx: &mut ViewContext<EditorView>,
    ) -> Option<Box<dyn AIContextMenuBridge>> {
        None
    }

    #[cfg(feature = "voice_input")]
    fn create_voice_delegate(
        &self,
        _ctx: &mut ViewContext<EditorView>,
    ) -> Option<Box<dyn EditorVoiceDelegate>> {
        None
    }
}

/// Default no-op [`EditorHost`] used in tests or standalone environments without an app host.
#[derive(Default)]
pub struct DefaultEditorHost {
    pub settings: EditorSettingsSnapshot,
}

impl EditorHost for DefaultEditorHost {
    fn settings(&self, _ctx: &AppContext) -> EditorSettingsSnapshot {
        self.settings
    }
}

/// Singleton model holding the active [`EditorHost`] implementation.
pub struct EditorHostModel {
    host: Arc<dyn EditorHost>,
}

impl EditorHostModel {
    pub fn new(host: Arc<dyn EditorHost>) -> Self {
        Self { host }
    }

    pub fn host(&self) -> Arc<dyn EditorHost> {
        Arc::clone(&self.host)
    }

    pub fn set_host(&mut self, host: Arc<dyn EditorHost>) {
        self.host = host;
    }

    pub fn current(ctx: &AppContext) -> Arc<dyn EditorHost> {
        if ctx.has_singleton_model::<Self>() {
            Self::as_ref(ctx).host()
        } else {
            Arc::new(DefaultEditorHost::default())
        }
    }
}

impl Entity for EditorHostModel {
    type Event = ();
}

impl SingletonEntity for EditorHostModel {}
