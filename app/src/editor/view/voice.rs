use std::any::Any;

use input_classifier::InputType;
use settings::Setting as _;
use voice_input::{
    StartListeningError, VoiceInput, VoiceInputLifecycle, VoiceInputLifecycleState,
    VoiceSessionResult,
};
use warp_core::send_telemetry_from_ctx;
use warp_core::ui::appearance::Appearance;
use warp_core::ui::icons;
use warp_core::ui::theme::{AnsiColorIdentifier, Fill};
use warp_editor_view::{
    EditorAction, EditorView, EditorVoiceDelegate, Event as EditorEvent, VOICE_ERROR_TOAST_TEXT,
    VOICE_LIMIT_HIT_TOAST_TEXT, VoiceTranscriptionOptions,
};
use warp_errors::report_error;
use warpui::r#async::SpawnedFutureHandle;
use warpui::elements::{ChildView, MouseStateHandle};
use warpui::platform::Cursor;
use warpui::ui_components::button::ButtonTooltipPosition;
use warpui::ui_components::components::{Coords, UiComponent, UiComponentStyles};
use warpui::{AppContext, Element, SingletonEntity, ViewContext, ViewHandle, elements};

use crate::server::server_api::TranscribeError;
use crate::server::team_scope::RequestTeamScope;
use crate::server::telemetry::TelemetryEvent;
use crate::settings::{AISettings, VoiceInputToggleKey};
use crate::ui_components::buttons::{icon_button, icon_button_with_color};
use crate::view_components::{FeaturePopup, NewFeaturePopupLabel};
use crate::voice::transcriber::VoiceTranscriber;
use crate::workspace::ToastStack;
use crate::workspaces::user_workspaces::UserWorkspaces;

const MICROPHONE_ACCESS_ERROR_ID: &str = "MICROPHONE_ACCESS_ERROR";
const NUM_TIMES_TO_SHOW_VOICE_NEW_FEATURE_POPUP: usize = 4;

#[derive(Debug, Default, Clone)]
struct VoiceInputState {
    lifecycle: VoiceInputLifecycle,
    recording_handle: Option<SpawnedFutureHandle>,
    transcription_handle: Option<SpawnedFutureHandle>,
}

impl VoiceInputState {
    fn is_active(&self) -> bool {
        self.lifecycle.is_active()
    }

    fn icon(&self) -> Option<icons::Icon> {
        match self.lifecycle.state() {
            VoiceInputLifecycleState::Listening => Some(icons::Icon::Microphone),
            VoiceInputLifecycleState::Transcribing => Some(icons::Icon::DotsHorizontal),
            VoiceInputLifecycleState::Idle => None,
        }
    }
}

pub(crate) struct AppVoiceDelegate {
    voice_input_state: VoiceInputState,
    voice_transcription_options: VoiceTranscriptionOptions,
    voice_transcription_button_mouse_handle: MouseStateHandle,
    voice_new_feature_popup: ViewHandle<FeaturePopup>,
}

impl AppVoiceDelegate {
    pub(crate) fn new(ctx: &mut ViewContext<EditorView>) -> Self {
        let voice_new_feature_popup = Self::create_voice_new_feature_popup(ctx);
        let voice_transcription_options = Self::voice_options(ctx);
        Self {
            voice_input_state: Default::default(),
            voice_transcription_options,
            voice_transcription_button_mouse_handle: Default::default(),
            voice_new_feature_popup,
        }
    }

    pub(crate) fn voice_options(ctx: &AppContext) -> VoiceTranscriptionOptions {
        let ai_settings_handle = AISettings::handle(ctx);
        if ai_settings_handle.as_ref(ctx).is_voice_input_enabled(ctx) {
            VoiceTranscriptionOptions::Enabled { show_button: false }
        } else {
            VoiceTranscriptionOptions::Disabled
        }
    }

    fn create_voice_new_feature_popup(
        ctx: &mut ViewContext<EditorView>,
    ) -> ViewHandle<FeaturePopup> {
        let voice_new_feature_popup = ctx.add_typed_action_view(|_| {
            FeaturePopup::new_feature(NewFeaturePopupLabel::FromString(
                "Try Voice Input".to_string(),
            ))
        });

        ctx.subscribe_to_view(&voice_new_feature_popup, |_me, _, event, ctx| {
            if matches!(
                event,
                crate::view_components::NewFeaturePopupEvent::Dismissed
            ) {
                AISettings::handle(ctx).update(ctx, |settings, ctx| {
                    warp_errors::report_if_error!(
                        settings
                            .dismissed_voice_input_new_feature_popup
                            .set_value(true, ctx)
                    );
                });
                ctx.notify();
            }
        });

        voice_new_feature_popup
    }

    fn should_show_voice_new_feature_popup(&self, app: &AppContext) -> bool {
        let ai_settings = AISettings::handle(app).as_ref(app);
        let voice_input = voice_input::VoiceInput::handle(app).as_ref(app);

        let num_times_entered_agent_mode = *ai_settings.entered_agent_mode_num_times;
        let manually_dismissed_voice_input_new_feature_popup =
            *ai_settings.dismissed_voice_input_new_feature_popup;
        let explicitly_interacted_with_voice = *ai_settings.explicitly_interacted_with_voice;

        num_times_entered_agent_mode <= NUM_TIMES_TO_SHOW_VOICE_NEW_FEATURE_POPUP
            && !manually_dismissed_voice_input_new_feature_popup
            && !explicitly_interacted_with_voice
            && !voice_input.should_suppress_new_feature_popup
    }

    fn voice_error_toast(message: &str, ctx: &mut ViewContext<EditorView>) {
        let window_id = ctx.window_id();
        ToastStack::handle(ctx).update(ctx, |toast_stack, ctx| {
            let toast = crate::view_components::DismissibleToast::error(message.to_string());
            toast_stack.add_ephemeral_toast(toast, window_id, ctx);
        });
    }

    fn show_microphone_access_toast(ctx: &mut ViewContext<EditorView>) {
        let active_window_id = ctx.window_id();
        ToastStack::handle(ctx).update(ctx, move |toast_stack, ctx| {
            let mut toast = crate::view_components::DismissibleToast::error(String::from(
                "Failed to start voice input (you may need to enable Microphone access)",
            ));
            // Set an id so the toast is shown at most once.
            toast = toast.with_object_id(MICROPHONE_ACCESS_ERROR_ID.to_string());
            toast_stack.add_ephemeral_toast(toast, active_window_id, ctx);
        });
    }

    fn set_voice_input_state(
        &mut self,
        editor: Option<&mut EditorView>,
        voice_input_state: VoiceInputState,
        ctx: &mut ViewContext<EditorView>,
    ) {
        let was_active = self.voice_input_state.is_active();
        let is_listening = matches!(
            voice_input_state.lifecycle.state(),
            VoiceInputLifecycleState::Listening
        );
        let is_transcribing = matches!(
            voice_input_state.lifecycle.state(),
            VoiceInputLifecycleState::Transcribing
        );
        let will_be_active = voice_input_state.is_active();

        if !was_active && will_be_active {
            if let Some(editor) = editor {
                editor.lock_interaction_state_for_voice(true, ctx);
            }
            self.voice_input_state = voice_input_state;
        } else if was_active && !will_be_active {
            self.voice_input_state = voice_input_state;
            if let Some(editor) = editor {
                editor.lock_interaction_state_for_voice(false, ctx);
            }
        } else {
            self.voice_input_state = voice_input_state;
        }

        ctx.emit(EditorEvent::VoiceStateUpdated {
            is_listening,
            is_transcribing,
        });
    }

    fn stop_transcribing_voice_input(
        &mut self,
        editor: Option<&mut EditorView>,
        ctx: &mut ViewContext<EditorView>,
    ) {
        let mut state = self.voice_input_state.clone();
        if let Some(handle) = state.recording_handle.take() {
            log::debug!("Aborting voice input recording callback");
            handle.abort();
        }
        if let Some(handle) = state.transcription_handle.take() {
            log::debug!("Aborting voice input transcription");
            handle.abort();
        }
        state.lifecycle.cancel();
        self.set_voice_input_state(editor, state, ctx);
        VoiceInput::handle(ctx).update(ctx, |voice, _| {
            if voice.is_listening() {
                voice.abort_listening();
            }
            voice.set_transcribing_active(false);
        });
        ctx.notify();
    }

    fn handle_voice_session_result(
        editor: &mut EditorView,
        result: VoiceSessionResult,
        ctx: &mut ViewContext<EditorView>,
    ) {
        editor.with_voice_delegate(|editor, delegate| {
            let Some(this) = delegate.as_any_mut().downcast_mut::<AppVoiceDelegate>() else {
                return;
            };
            let mut state = this.voice_input_state.clone();
            state.recording_handle = None;
            if !UserWorkspaces::handle(ctx).as_ref(ctx).is_voice_enabled() {
                if state.lifecycle.fail() {
                    this.set_voice_input_state(Some(editor), state, ctx);
                }
                return;
            }

            let is_udi_enabled = crate::settings::InputSettings::handle(ctx)
                .as_ref(ctx)
                .is_universal_developer_input_enabled(ctx);
            let current_input_mode = if editor.is_ai_input() {
                InputType::AI
            } else {
                InputType::Shell
            };

            match result {
                VoiceSessionResult::Audio {
                    wav_base64,
                    session_duration_ms,
                } => {
                    send_telemetry_from_ctx!(
                        TelemetryEvent::VoiceInputUsed {
                            action: "stop".to_string(),
                            session_duration_ms: Some(session_duration_ms),
                            is_udi_enabled,
                            current_input_mode,
                        },
                        ctx
                    );

                    // Start transcription
                    let voice_transcriber = VoiceTranscriber::handle(ctx).as_ref(ctx);
                    if let Some(transcriber) = voice_transcriber.transcriber() {
                        let transcriber = transcriber.clone();
                        let language = AISettings::as_ref(ctx)
                            .voice_input_language_code()
                            .map(str::to_owned);
                        let team_scope = RequestTeamScope::from_scope(
                            &UserWorkspaces::as_ref(ctx).team_context_for_view(ctx),
                        );
                        if !state.lifecycle.begin_transcribing() {
                            return;
                        }

                        VoiceInput::handle(ctx).update(ctx, |voice, _| {
                            voice.set_transcribing_active(true);
                        });

                        state.transcription_handle = Some(ctx.spawn(
                            async move {
                                transcriber
                                    .transcribe(wav_base64, language, team_scope)
                                    .await
                            },
                            Self::apply_transcribed_voice_input,
                        ));
                        this.set_voice_input_state(Some(editor), state, ctx);
                    } else if state.lifecycle.fail() {
                        this.set_voice_input_state(Some(editor), state, ctx);
                    }
                }
                VoiceSessionResult::Aborted {
                    session_duration_ms,
                } => {
                    log::info!("Aborted listening for voice input");

                    send_telemetry_from_ctx!(
                        TelemetryEvent::VoiceInputUsed {
                            action: "cancel".to_string(),
                            session_duration_ms,
                            is_udi_enabled,
                            current_input_mode,
                        },
                        ctx
                    );

                    if state.lifecycle.fail() {
                        this.set_voice_input_state(Some(editor), state, ctx);
                    }
                }
            }
            ctx.notify();
        });
    }

    fn apply_transcribed_voice_input(
        editor: &mut EditorView,
        result: Result<String, TranscribeError>,
        ctx: &mut ViewContext<EditorView>,
    ) {
        editor.with_voice_delegate(|editor, delegate| {
            let Some(this) = delegate.as_any_mut().downcast_mut::<AppVoiceDelegate>() else {
                return;
            };
            if !this.voice_transcription_options.is_enabled() {
                this.stop_transcribing_voice_input(Some(editor), ctx);
                return;
            }

            let mut state = this.voice_input_state.clone();
            if !state.lifecycle.complete() {
                return;
            }
            state.transcription_handle = None;
            VoiceInput::handle(ctx).update(ctx, |voice, _| voice.set_transcribing_active(false));
            this.set_voice_input_state(Some(editor), state, ctx);
            match result {
                Ok(transcribe_response) => {
                    log::debug!("Transcribed voice input: {transcribe_response:?}");
                    editor.user_insert(&transcribe_response, ctx);
                }
                Err(e) => match e {
                    TranscribeError::QuotaLimit => {
                        Self::voice_error_toast(VOICE_LIMIT_HIT_TOAST_TEXT, ctx)
                    }
                    _ => {
                        report_error!(
                            anyhow::Error::new(e).context("Failed to transcribe voice input")
                        );
                        Self::voice_error_toast(VOICE_ERROR_TOAST_TEXT, ctx)
                    }
                },
            }
            ctx.notify();
        });
    }

    fn render_voice_transcription_button_tooltip(
        &self,
        appearance: &Appearance,
        app: &AppContext,
    ) -> Box<dyn FnOnce() -> Box<dyn Element>> {
        let tooltip_background = appearance.theme().surface_1().into_solid();
        let tooltip_text_color = appearance
            .theme()
            .main_text_color(tooltip_background.into())
            .into_solid();
        let ui_builder = appearance.ui_builder().clone();

        let microphone_access_state = app.microphone_access_state();
        let mic_access_denied = matches!(
            microphone_access_state,
            warpui::platform::MicrophoneAccessState::Restricted
                | warpui::platform::MicrophoneAccessState::Denied
        );

        let modifier_key = AISettings::handle(app).as_ref(app).voice_input_toggle_key;
        let tooltip_text = if mic_access_denied {
            "Voice transcription is disabled because Microphone access was not granted.".to_string()
        } else if modifier_key == VoiceInputToggleKey::None {
            "Voice transcription".to_string()
        } else {
            format!(
                "Voice transcription (hold `{}` key)",
                modifier_key.display_name().to_lowercase()
            )
        };

        Box::new(move || {
            let tool_tip_style = UiComponentStyles {
                background: Some(elements::Fill::Solid(tooltip_background)),
                font_color: Some(tooltip_text_color),
                ..Default::default()
            };

            ui_builder
                .tool_tip(tooltip_text)
                .with_style(tool_tip_style)
                .build()
                .finish()
        })
    }

    fn render_voice_transcription_button(
        &self,
        icon_size: f32,
        appearance: &Appearance,
        app: &AppContext,
    ) -> Box<dyn Element> {
        let mut button = if voice_input::VoiceInput::handle(app)
            .as_ref(app)
            .is_listening()
        {
            icon_button_with_color(
                appearance,
                icons::Icon::Stop,
                true,
                self.voice_transcription_button_mouse_handle.clone(),
                Fill::Solid(
                    AnsiColorIdentifier::Red
                        .to_ansi_color(&appearance.theme().terminal_colors().normal)
                        .into(),
                ),
            )
        } else {
            let is_transcribing = matches!(
                self.voice_input_state.lifecycle.state(),
                VoiceInputLifecycleState::Transcribing
            );
            icon_button(
                appearance,
                icons::Icon::Microphone,
                is_transcribing,
                self.voice_transcription_button_mouse_handle.clone(),
            )
        };

        button = button.with_style(UiComponentStyles {
            width: Some(icon_size),
            height: Some(icon_size),
            padding: Some(Coords::uniform(icon_size / 10.)),
            ..Default::default()
        });

        if !self.should_show_voice_new_feature_popup(app) {
            button = button
                .with_tooltip_position(ButtonTooltipPosition::Above)
                .with_tooltip(self.render_voice_transcription_button_tooltip(appearance, app));
        }

        if matches!(
            self.voice_input_state.lifecycle.state(),
            VoiceInputLifecycleState::Transcribing
        ) {
            button = button.disabled();
        }

        warpui::elements::SavePosition::new(
            button
                .build()
                .on_click(move |ctx, _, _| {
                    ctx.dispatch_typed_action(EditorAction::ToggleVoiceInput(
                        voice_input::VoiceInputToggledFrom::Button,
                    ));
                })
                .with_cursor(Cursor::PointingHand)
                .finish(),
            "voice_transcription_button",
        )
        .finish()
    }
}

impl EditorVoiceDelegate for AppVoiceDelegate {
    fn is_voice_input_active(&self) -> bool {
        self.voice_input_state.is_active()
    }

    fn voice_cursor_icon(&self) -> Option<icons::Icon> {
        self.voice_input_state.icon()
    }

    fn should_show_button(&self) -> bool {
        self.voice_transcription_options.should_show_button()
    }

    fn update_voice_transcription_options(
        &mut self,
        options: VoiceTranscriptionOptions,
        ctx: &mut ViewContext<EditorView>,
    ) {
        if !UserWorkspaces::handle(ctx).as_ref(ctx).is_voice_enabled() {
            return;
        }

        log::debug!("update_voice_transcription_options: {options:?}");
        self.voice_transcription_options = options;
        if !self.voice_transcription_options.is_enabled() {
            self.stop_voice_input(true, ctx);
        }
        ctx.notify();
    }

    fn toggle_voice_input(
        &mut self,
        source: &voice_input::VoiceInputToggledFrom,
        is_focused: bool,
        is_ai_input: bool,
        ctx: &mut ViewContext<EditorView>,
    ) -> bool {
        if !UserWorkspaces::handle(ctx).as_ref(ctx).is_voice_enabled() {
            return false;
        }

        if !matches!(
            Self::voice_options(ctx),
            VoiceTranscriptionOptions::Enabled { .. }
        ) {
            return false;
        }

        log::debug!(
            "Toggling voice input from {:?} for current state: {:?}",
            source,
            self.voice_input_state
        );

        match *source {
            voice_input::VoiceInputToggledFrom::Button => {
                // Allow button clicks to focus and start/stop voice input.
                ctx.focus_self();
            }
            voice_input::VoiceInputToggledFrom::Key { state } => {
                if !is_focused {
                    return false;
                }

                match self.voice_input_state.lifecycle.state() {
                    VoiceInputLifecycleState::Idle => {
                        if matches!(state, warpui::event::KeyState::Released) {
                            return false;
                        }
                    }
                    VoiceInputLifecycleState::Listening => {
                        if matches!(state, warpui::event::KeyState::Pressed) {
                            return false;
                        }
                    }
                    VoiceInputLifecycleState::Transcribing => {}
                }
            }
        }

        match self.voice_input_state.lifecycle.state() {
            VoiceInputLifecycleState::Idle => {
                if !self.voice_transcription_options.is_enabled() {
                    return false;
                }

                if !crate::ai::AIRequestUsageModel::handle(ctx)
                    .as_ref(ctx)
                    .can_request_voice()
                {
                    Self::voice_error_toast(VOICE_LIMIT_HIT_TOAST_TEXT, ctx);
                    return false;
                }

                if is_focused || matches!(*source, voice_input::VoiceInputToggledFrom::Button) {
                    let session_result = voice_input::VoiceInput::handle(ctx)
                        .update(ctx, |voice_input, ctx| {
                            voice_input.start_listening(ctx, source.clone())
                        });

                    let session = match session_result {
                        Ok(session) => session,
                        Err(e) => {
                            match e {
                                StartListeningError::AccessDenied => {
                                    Self::show_microphone_access_toast(ctx);
                                }
                                _ => {
                                    report_error!(
                                        anyhow::Error::new(e)
                                            .context("Failed to start voice input")
                                    );
                                }
                            }
                            ctx.notify();
                            return false;
                        }
                    };

                    let mut state = self.voice_input_state.clone();
                    if !state.lifecycle.start() {
                        return false;
                    }
                    state.recording_handle = Some(ctx.spawn(
                        async move { session.await_result().await },
                        Self::handle_voice_session_result,
                    ));
                    self.set_voice_input_state(None, state, ctx);

                    let is_udi_enabled = crate::settings::InputSettings::handle(ctx)
                        .as_ref(ctx)
                        .is_universal_developer_input_enabled(ctx);
                    let current_input_mode = if is_ai_input {
                        InputType::AI
                    } else {
                        InputType::Shell
                    };
                    send_telemetry_from_ctx!(
                        TelemetryEvent::VoiceInputUsed {
                            action: "start".to_string(),
                            session_duration_ms: None,
                            is_udi_enabled,
                            current_input_mode,
                        },
                        ctx
                    );

                    if matches!(*source, voice_input::VoiceInputToggledFrom::Button) {
                        let window_id = ctx.window_id();
                        AISettings::handle(ctx).update(ctx, |settings, ctx| {
                            if let Some(toggle_key) = settings.maybe_setup_first_time_voice(ctx) {
                                ToastStack::handle(ctx).update(ctx, |toast_stack, ctx| {
                                    let toast = crate::view_components::DismissibleToast::success(
                                        format!(
                                            "Voice input is enabled. You can also press and hold the `{}` key to activate voice input (configure in Settings > AI > Voice)",
                                            toggle_key.display_name()
                                        ),
                                    );
                                    toast_stack.add_ephemeral_toast(toast, window_id, ctx);
                                });
                            }
                        });
                    }
                    ctx.notify();
                    return true;
                }
            }
            VoiceInputLifecycleState::Listening => {
                self.stop_voice_input(false, ctx);
            }
            VoiceInputLifecycleState::Transcribing => {}
        }
        ctx.notify();
        false
    }

    fn stop_voice_input(&mut self, cancel_transcription: bool, ctx: &mut ViewContext<EditorView>) {
        if !UserWorkspaces::handle(ctx).as_ref(ctx).is_voice_enabled() {
            return;
        }
        if cancel_transcription {
            self.stop_transcribing_voice_input(None, ctx);
            return;
        }

        let voice_input = voice_input::VoiceInput::handle(ctx);
        if voice_input.as_ref(ctx).is_listening() {
            log::debug!("Stopping voice input, cancelling transcription: {cancel_transcription}");
            voice_input.update(ctx, |voice_input, ctx| {
                if let Err(e) = voice_input.stop_listening(ctx) {
                    report_error!(e.context("Failed to stop voice input"));
                }
            });
        }
        ctx.notify();
    }

    fn render_voice_controls(
        &self,
        icon_size: f32,
        appearance: &Appearance,
        ctx: &AppContext,
    ) -> Vec<Box<dyn Element>> {
        let mut controls = vec![self.render_voice_transcription_button(icon_size, appearance, ctx)];
        if self.should_show_voice_new_feature_popup(ctx) {
            controls.push(ChildView::new(&self.voice_new_feature_popup).finish());
        }
        controls
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}
