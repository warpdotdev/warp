use std::collections::HashMap;
use std::ffi::OsString;
use std::path::Path;

use pathfinder_color::ColorU;
use warp_core::ui::Icon;
use warp_core::ui::color::coloru_with_opacity;
use warp_editor::editor::NavigationKey;
use warpui::elements::{
    Border, ChildView, Clipped, ClippedScrollStateHandle, ClippedScrollable, ConstrainedBox,
    Container, CornerRadius, CrossAxisAlignment, Element, Flex, Hoverable, MainAxisAlignment,
    MainAxisSize, MouseStateHandle, Padding, ParentElement, Radius, ScrollbarWidth, Shrinkable,
    Text, Wrap,
};
use warpui::fonts::Weight;
use warpui::platform::{Cursor, FilePickerConfiguration, FileType};
use warpui::text_layout::ClipConfig;
use warpui::ui_components::button::ButtonVariant;
use warpui::ui_components::components::{Coords, UiComponent, UiComponentStyles};
use warpui::{
    AppContext, Entity, FocusContext, SingletonEntity, TypedActionView, View, ViewContext,
    ViewHandle,
};
use zeroize::Zeroizing;

use super::askpass::{AskpassEnv, OtherPrompts, PasswordGrants};
use super::connection_test::{self, TestOutcome};
use super::host::{SshHost, SshHostDraft, new_host_id};
use super::host_icon::{HostAvatar, HostIcon};
use super::host_password::HostPassword;
use super::passwords;
use super::ssh_config::SshConfigHost;
use super::store::{SshHostsEvent, SshHostsModel};
use crate::appearance::Appearance;
use crate::editor::{
    EditorView, Event as EditorEvent, PropagateAndNoOpNavigationKeys,
    PropagateHorizontalNavigationKeys, SingleLineEditorOptions, TextOptions,
};
use crate::ui_components::buttons::icon_button;

const HORIZONTAL_PADDING: f32 = 12.;
const ROW_ICON_SIZE: f32 = 16.;
const ROW_BUTTON_SIZE: f32 = 20.;
const ICON_CHOICE_SIZE: f32 = 26.;
/// Key in [`SshHostsPanel::test_results`] for testing the host in the add/edit form.
const FORM_TEST_KEY: &str = "form";
const SAVED_PASSWORD_PLACEHOLDER: &str = "Saved. Type to replace it";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FormField {
    Label,
    Hostname,
    User,
    Password,
    Port,
    IdentityFile,
    ProxyJump,
    Group,
    ExtraArgs,
}

impl FormField {
    const ALL: [FormField; 9] = [
        FormField::Label,
        FormField::Hostname,
        FormField::User,
        FormField::Password,
        FormField::Port,
        FormField::IdentityFile,
        FormField::ProxyJump,
        FormField::Group,
        FormField::ExtraArgs,
    ];

    fn index(self) -> usize {
        Self::ALL
            .iter()
            .position(|field| *field == self)
            .unwrap_or_default()
    }

    fn title(self) -> &'static str {
        match self {
            FormField::Label => "Name",
            FormField::Hostname => "Host",
            FormField::User => "User",
            FormField::Password => "Password",
            FormField::Port => "Port",
            FormField::IdentityFile => "Identity file",
            FormField::ProxyJump => "Jump host",
            FormField::Group => "Group",
            FormField::ExtraArgs => "Extra ssh arguments",
        }
    }

    fn placeholder(self) -> &'static str {
        match self {
            FormField::Label => "My server",
            FormField::Hostname => "example.com or 10.0.0.5",
            FormField::User => "Optional",
            FormField::Password => "Optional",
            FormField::Port => "22",
            FormField::IdentityFile => "~/.ssh/id_ed25519",
            FormField::ProxyJump => "user@bastion.example.com",
            FormField::Group => "Optional, e.g. Work",
            FormField::ExtraArgs => "-L 8080:localhost:80",
        }
    }

    fn value(self, draft: &SshHostDraft) -> &str {
        match self {
            FormField::Label => &draft.label,
            FormField::Hostname => &draft.hostname,
            FormField::User => &draft.user,
            FormField::Password => &draft.password,
            FormField::Port => &draft.port,
            FormField::IdentityFile => &draft.identity_file,
            FormField::ProxyJump => &draft.proxy_jump,
            FormField::Group => &draft.group,
            FormField::ExtraArgs => &draft.extra_args,
        }
    }

    fn value_mut(self, draft: &mut SshHostDraft) -> &mut String {
        match self {
            FormField::Label => &mut draft.label,
            FormField::Hostname => &mut draft.hostname,
            FormField::User => &mut draft.user,
            FormField::Password => &mut draft.password,
            FormField::Port => &mut draft.port,
            FormField::IdentityFile => &mut draft.identity_file,
            FormField::ProxyJump => &mut draft.proxy_jump,
            FormField::Group => &mut draft.group,
            FormField::ExtraArgs => &mut draft.extra_args,
        }
    }
}

/// The saved password of the host open in the form.
#[derive(Clone, Copy, Debug, Default)]
struct SavedPasswordState {
    exists: bool,
    /// Set when the user asks to remove it; applied on save.
    remove: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum TestStatus {
    /// The id lets a finished test tell whether it is still the latest one for its row.
    Running(u64),
    Done(TestOutcome),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Mode {
    List,
    /// `editing_id` is `None` when adding a new host.
    Form {
        editing_id: Option<String>,
    },
}

#[derive(Clone, Debug)]
pub enum SshHostsPanelAction {
    ConnectSaved(String),
    ConnectConfig(String),
    AddHost,
    EditHost(String),
    /// Opens the add form prefilled from the `~/.ssh/config` entry with this alias.
    SaveConfigHost(String),
    RequestDelete(String),
    ConfirmDelete(String),
    CancelDelete,
    TestSaved(String),
    TestConfig(String),
    /// Tests the host as currently typed in the form.
    TestForm,
    /// Marks the saved password of the host in the form for removal, or undoes that.
    ToggleRemoveSavedPassword,
    BrowseIdentityFile,
    SetIdentityFile(String),
    ChooseIcon(HostIcon),
    BrowseIconImage,
    SetIconImage(String),
    SubmitForm,
    CancelForm,
    Refresh,
}

pub enum SshHostsPanelEvent {
    /// Open a new tab titled `title` and showing `avatar` that runs `command`, with `env_vars`
    /// added to its shell's environment.
    Connect {
        command: String,
        title: String,
        avatar: HostAvatar,
        env_vars: HashMap<OsString, OsString>,
    },
}

#[derive(Clone, Default)]
struct RowMouseStates {
    row: MouseStateHandle,
    test_button: MouseStateHandle,
    primary_button: MouseStateHandle,
    delete_button: MouseStateHandle,
    confirm_delete_button: MouseStateHandle,
    cancel_delete_button: MouseStateHandle,
}

#[derive(Default)]
struct MouseStates {
    add_button: MouseStateHandle,
    refresh_button: MouseStateHandle,
    zero_state_add_button: MouseStateHandle,
    form_close_button: MouseStateHandle,
    form_save_button: MouseStateHandle,
    form_test_button: MouseStateHandle,
    form_cancel_button: MouseStateHandle,
    remove_password_button: MouseStateHandle,
    browse_identity_file_button: MouseStateHandle,
    icon_choice_buttons: HashMap<HostIcon, MouseStateHandle>,
    icon_image_button: MouseStateHandle,
}

/// The left panel tab that lists saved SSH hosts and connects to them in new tabs.
pub struct SshHostsPanel {
    search_editor: ViewHandle<EditorView>,
    form_editors: [ViewHandle<EditorView>; FormField::ALL.len()],
    mode: Mode,
    form_error: Option<String>,
    /// The picture chosen in the form. `None` shows the default icon.
    form_avatar: Option<HostAvatar>,
    saved_password: SavedPasswordState,
    /// Errors from saving or deleting while the list is shown.
    list_error: Option<String>,
    pending_delete: Option<String>,
    /// Keyed like `row_mouse_states`, plus [`FORM_TEST_KEY`].
    test_results: HashMap<String, TestStatus>,
    next_test_id: u64,
    mouse_states: MouseStates,
    /// Keyed by saved host id, or by `config:<alias>` for `~/.ssh/config` entries.
    row_mouse_states: HashMap<String, RowMouseStates>,
    list_scroll_state: ClippedScrollStateHandle,
    form_scroll_state: ClippedScrollStateHandle,
}

impl Entity for SshHostsPanel {
    type Event = SshHostsPanelEvent;
}

fn config_row_key(alias: &str) -> String {
    format!("config:{alias}")
}

fn editor_options(appearance: &Appearance) -> SingleLineEditorOptions {
    SingleLineEditorOptions {
        text: TextOptions::ui_text(Some(13.), appearance),
        select_all_on_focus: true,
        clear_selections_on_blur: true,
        propagate_and_no_op_vertical_navigation_keys: PropagateAndNoOpNavigationKeys::Always,
        ..Default::default()
    }
}

impl SshHostsPanel {
    pub fn new(ctx: &mut ViewContext<Self>) -> Self {
        let search_editor = ctx.add_typed_action_view(|ctx| {
            let appearance = Appearance::as_ref(ctx);
            let mut editor = EditorView::single_line(
                SingleLineEditorOptions {
                    propagate_horizontal_navigation_keys: PropagateHorizontalNavigationKeys::Always,
                    ..editor_options(appearance)
                },
                ctx,
            );
            editor.set_placeholder_text("Search hosts", ctx);
            editor
        });
        ctx.subscribe_to_view(&search_editor, |me, _, event, ctx| {
            me.handle_search_editor_event(event, ctx);
        });

        let form_editors = FormField::ALL.map(|field| {
            let editor = ctx.add_typed_action_view(|ctx| {
                let appearance = Appearance::as_ref(ctx);
                let options = SingleLineEditorOptions {
                    is_password: field == FormField::Password,
                    ..editor_options(appearance)
                };
                let mut editor = EditorView::single_line(options, ctx);
                editor.set_placeholder_text(field.placeholder(), ctx);
                editor
            });
            ctx.subscribe_to_view(&editor, move |me, _, event, ctx| {
                me.handle_form_editor_event(field, event, ctx);
            });
            editor
        });

        let model = SshHostsModel::handle(ctx);
        ctx.subscribe_to_model(&model, |me, _, event, ctx| match event {
            SshHostsEvent::Changed => me.sync_row_mouse_states(ctx),
        });

        let mut panel = Self {
            search_editor,
            form_editors,
            mode: Mode::List,
            form_error: None,
            form_avatar: None,
            saved_password: Default::default(),
            list_error: None,
            pending_delete: None,
            test_results: HashMap::new(),
            next_test_id: 0,
            mouse_states: MouseStates {
                icon_choice_buttons: enum_iterator::all::<HostIcon>()
                    .map(|icon| (icon, MouseStateHandle::default()))
                    .collect(),
                ..Default::default()
            },
            row_mouse_states: HashMap::new(),
            list_scroll_state: Default::default(),
            form_scroll_state: Default::default(),
        };
        panel.sync_row_mouse_states(ctx);
        panel
    }

    /// Re-reads the hosts file and `~/.ssh/config`. Called whenever the panel becomes visible so
    /// edits made outside Warp show up.
    pub fn on_shown(&mut self, ctx: &mut ViewContext<Self>) {
        SshHostsModel::handle(ctx).update(ctx, |model, ctx| model.reload(ctx));
    }

    pub fn focus_default_input(&mut self, ctx: &mut ViewContext<Self>) {
        match self.mode {
            Mode::List => ctx.focus(&self.search_editor),
            Mode::Form { .. } => ctx.focus(&self.form_editors[0]),
        }
    }

    fn sync_row_mouse_states(&mut self, ctx: &mut ViewContext<Self>) {
        let model = SshHostsModel::as_ref(ctx);
        let keys: Vec<String> = model
            .hosts()
            .iter()
            .map(|host| host.id.clone())
            .chain(
                model
                    .config_hosts()
                    .iter()
                    .map(|host| config_row_key(&host.alias)),
            )
            .collect();
        let pending_delete_removed = self
            .pending_delete
            .as_deref()
            .is_some_and(|id| model.host(id).is_none());
        if pending_delete_removed {
            self.pending_delete = None;
        }
        self.test_results
            .retain(|key, _| key == FORM_TEST_KEY || keys.contains(key));
        self.row_mouse_states.retain(|key, _| keys.contains(key));
        for key in keys {
            self.row_mouse_states.entry(key).or_default();
        }
        ctx.notify();
    }

    fn search_query(&self, app: &AppContext) -> String {
        self.search_editor
            .as_ref(app)
            .buffer_text(app)
            .trim()
            .to_lowercase()
    }

    /// Saved hosts sorted by group then name, followed by `~/.ssh/config` hosts, filtered by the
    /// search query.
    fn visible_hosts<'a>(
        &self,
        model: &'a SshHostsModel,
        app: &AppContext,
    ) -> (Vec<&'a SshHost>, Vec<&'a SshConfigHost>) {
        let query = self.search_query(app);
        let mut saved: Vec<&SshHost> = model
            .hosts()
            .iter()
            .filter(|host| query.is_empty() || host.matches_query(&query))
            .collect();
        saved.sort_by_cached_key(|host| {
            (
                host.group.as_ref().map(|group| group.to_lowercase()),
                host.display_name().to_lowercase(),
            )
        });
        let config = model
            .config_hosts()
            .iter()
            .filter(|host| query.is_empty() || host.matches_query(&query))
            .collect();
        (saved, config)
    }

    fn handle_search_editor_event(&mut self, event: &EditorEvent, ctx: &mut ViewContext<Self>) {
        match event {
            EditorEvent::Enter => {
                let model = SshHostsModel::as_ref(ctx);
                let (saved, config) = self.visible_hosts(model, ctx);
                let action = if let Some(host) = saved.first() {
                    Some(SshHostsPanelAction::ConnectSaved(host.id.clone()))
                } else {
                    config
                        .first()
                        .map(|host| SshHostsPanelAction::ConnectConfig(host.alias.clone()))
                };
                if let Some(action) = action {
                    self.handle_action(&action, ctx);
                }
            }
            EditorEvent::Escape => {
                self.search_editor.update(ctx, |editor, ctx| {
                    editor.clear_buffer_and_reset_undo_stack(ctx);
                });
            }
            _ => ctx.notify(),
        }
    }

    fn handle_form_editor_event(
        &mut self,
        field: FormField,
        event: &EditorEvent,
        ctx: &mut ViewContext<Self>,
    ) {
        match event {
            EditorEvent::Enter => self.submit_form(ctx),
            EditorEvent::Escape => self.close_form(ctx),
            EditorEvent::Navigate(NavigationKey::Tab | NavigationKey::Down) => {
                self.focus_adjacent_field(field, 1, ctx)
            }
            EditorEvent::Navigate(NavigationKey::ShiftTab | NavigationKey::Up) => {
                self.focus_adjacent_field(field, -1, ctx)
            }
            _ => {}
        }
    }

    fn focus_adjacent_field(
        &mut self,
        field: FormField,
        offset: isize,
        ctx: &mut ViewContext<Self>,
    ) {
        let Some(index) = FormField::ALL.iter().position(|f| *f == field) else {
            return;
        };
        let count = FormField::ALL.len() as isize;
        let next = (index as isize + offset).rem_euclid(count) as usize;
        ctx.focus(&self.form_editors[next]);
    }

    fn form_editor(&self, field: FormField) -> &ViewHandle<EditorView> {
        &self.form_editors[field.index()]
    }

    fn open_form(
        &mut self,
        draft: SshHostDraft,
        editing_id: Option<String>,
        has_saved_password: bool,
        ctx: &mut ViewContext<Self>,
    ) {
        for (field, editor) in FormField::ALL.iter().zip(&self.form_editors) {
            let value = field.value(&draft).to_string();
            editor.update(ctx, |editor, ctx| {
                editor.system_reset_buffer_text(&value, ctx)
            });
        }
        let password_placeholder = if has_saved_password {
            SAVED_PASSWORD_PLACEHOLDER
        } else {
            FormField::Password.placeholder()
        };
        self.form_editor(FormField::Password)
            .update(ctx, |editor, ctx| {
                editor.set_placeholder_text(password_placeholder, ctx)
            });
        self.mode = Mode::Form { editing_id };
        self.form_error = None;
        self.form_avatar = draft.avatar.clone();
        self.saved_password = SavedPasswordState {
            exists: has_saved_password,
            remove: false,
        };
        self.test_results.remove(FORM_TEST_KEY);
        self.pending_delete = None;
        // Focus the host field for new hosts; the name is optional.
        let focus_field = if draft.hostname.is_empty() {
            FormField::Hostname
        } else {
            FormField::Label
        };
        ctx.focus(self.form_editor(focus_field));
        ctx.notify();
    }

    fn close_form(&mut self, ctx: &mut ViewContext<Self>) {
        self.mode = Mode::List;
        self.form_error = None;
        self.test_results.remove(FORM_TEST_KEY);
        // Don't keep a typed password around once the form is gone.
        self.form_editor(FormField::Password)
            .update(ctx, |editor, ctx| editor.system_reset_buffer_text("", ctx));
        ctx.focus(&self.search_editor);
        ctx.notify();
    }

    fn read_form_draft(&self, app: &AppContext) -> SshHostDraft {
        let mut draft = SshHostDraft {
            avatar: self.form_avatar.clone(),
            ..Default::default()
        };
        for (field, editor) in FormField::ALL.iter().zip(&self.form_editors) {
            *field.value_mut(&mut draft) = editor.as_ref(app).buffer_text(app);
        }
        draft
    }

    fn submit_form(&mut self, ctx: &mut ViewContext<Self>) {
        let Mode::Form { editing_id } = &self.mode else {
            return;
        };
        let draft = self.read_form_draft(ctx);
        let id = editing_id.clone().unwrap_or_else(new_host_id);
        let mut host = match draft.validate(id) {
            Ok(host) => host,
            Err(message) => {
                self.form_error = Some(message);
                ctx.notify();
                return;
            }
        };

        let new_password = Some(draft.password.as_str()).filter(|password| !password.is_empty());
        if let Some(password) = new_password
            && let Err(err) = passwords::store(&host.id, password, ctx)
        {
            self.form_error = Some(format!(
                "Couldn't save the password in your system's secure storage: {err}"
            ));
            ctx.notify();
            return;
        }
        let saved = self.saved_password;
        host.password_saved = new_password.is_some() || (saved.exists && !saved.remove);

        let host_id = host.id.clone();
        let result = SshHostsModel::handle(ctx).update(ctx, |model, ctx| model.upsert(host, ctx));
        match result {
            Ok(()) => {
                if new_password.is_none() && saved.exists && saved.remove {
                    passwords::forget(&host_id, ctx);
                }
                self.close_form(ctx);
            }
            Err(err) => {
                // Don't leave a password behind for a host that was never saved.
                if new_password.is_some() && !saved.exists {
                    passwords::forget(&host_id, ctx);
                }
                self.form_error = Some(format!("Couldn't save: {err:#}"));
                ctx.notify();
            }
        }
    }

    fn connect(
        &mut self,
        command: String,
        title: String,
        avatar: HostAvatar,
        env_vars: HashMap<OsString, OsString>,
        ctx: &mut ViewContext<Self>,
    ) {
        self.list_error = None;
        ctx.emit(SshHostsPanelEvent::Connect {
            command,
            title,
            avatar,
            env_vars,
        });
    }

    /// Connects to a saved host, handing `ssh` its saved password if it has one.
    fn connect_saved(&mut self, id: &str, ctx: &mut ViewContext<Self>) {
        let model = SshHostsModel::as_ref(ctx);
        let Some(host) = model.host(id) else {
            return;
        };
        let (command, title, avatar) = (
            host.ssh_command(),
            host.display_name().to_string(),
            host.avatar(),
        );
        let password = host
            .password_saved
            .then(|| saved_host_password(host, model, ctx));
        let (env_vars, problem) = match password {
            None => (HashMap::new(), None),
            Some(None) => (
                HashMap::new(),
                Some("Couldn't read the saved password. Type it when ssh asks.".to_string()),
            ),
            Some(Some(password)) => {
                match grant_password(password, OtherPrompts::AskInTerminal, ctx) {
                    Ok(askpass) => (
                        askpass
                            .vars
                            .into_iter()
                            .map(|(name, value)| (OsString::from(name), value))
                            .collect(),
                        None,
                    ),
                    Err(err) => (
                        HashMap::new(),
                        Some(format!(
                            "Couldn't hand the saved password to ssh ({err}). Type it when ssh \
                             asks."
                        )),
                    ),
                }
            }
        };
        self.connect(command, title, avatar, env_vars, ctx);
        if let Some(problem) = problem {
            self.list_error = Some(problem);
            ctx.notify();
        }
    }

    fn test_form(&mut self, ctx: &mut ViewContext<Self>) {
        let draft = self.read_form_draft(ctx);
        let host = match draft.validate(String::new()) {
            Ok(host) => host,
            Err(message) => {
                self.form_error = Some(message);
                ctx.notify();
                return;
            }
        };
        self.form_error = None;
        let saved = self.saved_password;
        let password = if !draft.password.is_empty() {
            Some(Zeroizing::new(draft.password))
        } else if let Mode::Form {
            editing_id: Some(id),
        } = &self.mode
            && saved.exists
            && !saved.remove
        {
            passwords::read(id, ctx)
        } else {
            None
        };
        let model = SshHostsModel::as_ref(ctx);
        let password = password.map(|password| host_password(&host, password, model));
        self.test_host(FORM_TEST_KEY.to_string(), &host, password, ctx);
    }

    fn browse_identity_file(&mut self, ctx: &mut ViewContext<Self>) {
        let window_id = ctx.window_id();
        let view_id = ctx.view_id();
        ctx.open_file_picker(
            move |result, ctx| match result {
                Ok(paths) => {
                    if let Some(path) = paths.into_iter().next() {
                        ctx.dispatch_typed_action_for_view(
                            window_id,
                            view_id,
                            &SshHostsPanelAction::SetIdentityFile(path),
                        );
                    }
                }
                Err(err) => log::warn!("Couldn't open the file picker for an identity file: {err}"),
            },
            FilePickerConfiguration::new(),
        );
    }

    fn browse_icon_image(&mut self, ctx: &mut ViewContext<Self>) {
        let window_id = ctx.window_id();
        let view_id = ctx.view_id();
        ctx.open_file_picker(
            move |result, ctx| match result {
                Ok(paths) => {
                    if let Some(path) = paths.into_iter().next() {
                        ctx.dispatch_typed_action_for_view(
                            window_id,
                            view_id,
                            &SshHostsPanelAction::SetIconImage(path),
                        );
                    }
                }
                Err(err) => log::warn!("Couldn't open the file picker for a host image: {err}"),
            },
            FilePickerConfiguration::new().set_allowed_file_types(vec![FileType::Image]),
        );
    }

    fn is_testing(&self, key: &str) -> bool {
        matches!(self.test_results.get(key), Some(TestStatus::Running(_)))
    }

    fn show_test_outcome(
        &mut self,
        key: String,
        outcome: TestOutcome,
        ctx: &mut ViewContext<Self>,
    ) {
        self.test_results.insert(key, TestStatus::Done(outcome));
        ctx.notify();
    }

    /// Tests `host`, logging in with `password` if given.
    fn test_host(
        &mut self,
        key: String,
        host: &SshHost,
        password: Option<HostPassword>,
        ctx: &mut ViewContext<Self>,
    ) {
        if self.is_testing(&key) {
            return;
        }
        let askpass = match password
            .map(|password| grant_password(password, OtherPrompts::Refuse, ctx))
            .transpose()
        {
            Ok(askpass) => askpass,
            Err(err) => {
                let message = format!("Couldn't pass the password to ssh: {err}");
                self.show_test_outcome(key, TestOutcome::Failed(message), ctx);
                return;
            }
        };
        let args = connection_test::saved_host_args(host, askpass.is_some());
        self.start_test(key, args, askpass, ctx);
    }

    /// Runs a connection test in the background and shows its result under `key`'s row. The
    /// `askpass` grant ends with the test.
    fn start_test(
        &mut self,
        key: String,
        args: Result<Vec<String>, String>,
        askpass: Option<AskpassEnv>,
        ctx: &mut ViewContext<Self>,
    ) {
        let (token, askpass_vars) = match askpass {
            Some(AskpassEnv { token, vars }) => (Some(token), vars),
            None => (None, Vec::new()),
        };
        let args = match args {
            Ok(args) if !self.is_testing(&key) => args,
            Ok(_) => {
                revoke_grant(token.as_deref(), ctx);
                return;
            }
            Err(message) => {
                revoke_grant(token.as_deref(), ctx);
                self.show_test_outcome(key, TestOutcome::Failed(message), ctx);
                return;
            }
        };
        let test_id = self.next_test_id;
        self.next_test_id += 1;
        self.test_results
            .insert(key.clone(), TestStatus::Running(test_id));
        ctx.spawn(
            connection_test::run(args, askpass_vars),
            move |me, outcome, ctx| {
                revoke_grant(token.as_deref(), ctx);
                // Drop results for rows that were removed or retested, or a form that was closed.
                if me.test_results.get(&key) == Some(&TestStatus::Running(test_id)) {
                    me.show_test_outcome(key, outcome, ctx);
                }
            },
        );
        ctx.notify();
    }
}

fn grant_password(
    password: HostPassword,
    other_prompts: OtherPrompts,
    ctx: &mut ViewContext<SshHostsPanel>,
) -> Result<AskpassEnv, String> {
    PasswordGrants::handle(ctx)
        .update(ctx, |grants, ctx| {
            grants.grant(password, other_prompts, ctx)
        })
        .map_err(|err| format!("{err:#}"))
}

fn revoke_grant(token: Option<&str>, ctx: &mut ViewContext<SshHostsPanel>) {
    if let Some(token) = token {
        PasswordGrants::handle(ctx).update(ctx, |grants, _| grants.revoke(token));
    }
}

/// The saved password of a host that has one, or `None` if it can't be read.
fn saved_host_password(
    host: &SshHost,
    model: &SshHostsModel,
    app: &AppContext,
) -> Option<HostPassword> {
    let password = passwords::read(&host.id, app)?;
    Some(host_password(host, password, model))
}

fn host_password(
    host: &SshHost,
    password: Zeroizing<String>,
    model: &SshHostsModel,
) -> HostPassword {
    // `ssh` names the host by its `HostName` when the saved host is an `~/.ssh/config` alias.
    let alias_target = model
        .config_hosts()
        .iter()
        .find(|config_host| config_host.alias == host.hostname)
        .and_then(|config_host| config_host.hostname.as_deref());
    let hostnames: Vec<&str> = std::iter::once(host.hostname.as_str())
        .chain(alias_target)
        .collect();
    HostPassword::new(password, host.user.as_deref(), &hostnames)
}

impl TypedActionView for SshHostsPanel {
    type Action = SshHostsPanelAction;

    fn handle_action(&mut self, action: &Self::Action, ctx: &mut ViewContext<Self>) {
        match action {
            SshHostsPanelAction::ConnectSaved(id) => self.connect_saved(id, ctx),
            SshHostsPanelAction::ConnectConfig(alias) => {
                let Some(host) = SshHostsModel::as_ref(ctx)
                    .config_hosts()
                    .iter()
                    .find(|host| &host.alias == alias)
                else {
                    return;
                };
                let (command, title) = (host.ssh_command(), host.alias.clone());
                self.connect(command, title, HostAvatar::default(), HashMap::new(), ctx);
            }
            SshHostsPanelAction::AddHost => {
                self.open_form(SshHostDraft::default(), None, false, ctx);
            }
            SshHostsPanelAction::EditHost(id) => {
                let Some(host) = SshHostsModel::as_ref(ctx).host(id) else {
                    return;
                };
                let draft = SshHostDraft::from(host);
                let has_saved_password = host.password_saved;
                self.open_form(draft, Some(id.clone()), has_saved_password, ctx);
            }
            SshHostsPanelAction::SaveConfigHost(alias) => {
                let Some(host) = SshHostsModel::as_ref(ctx)
                    .config_hosts()
                    .iter()
                    .find(|host| &host.alias == alias)
                else {
                    return;
                };
                let draft = SshHostDraft::from(&host.to_saved_host());
                self.open_form(draft, None, false, ctx);
            }
            SshHostsPanelAction::RequestDelete(id) => {
                self.pending_delete = Some(id.clone());
                ctx.notify();
            }
            SshHostsPanelAction::ConfirmDelete(id) => {
                self.pending_delete = None;
                let result =
                    SshHostsModel::handle(ctx).update(ctx, |model, ctx| model.delete(id, ctx));
                self.list_error = result.err().map(|err| format!("Couldn't delete: {err:#}"));
                ctx.notify();
            }
            SshHostsPanelAction::CancelDelete => {
                self.pending_delete = None;
                ctx.notify();
            }
            SshHostsPanelAction::TestSaved(id) => {
                let model = SshHostsModel::as_ref(ctx);
                let Some(host) = model.host(id).cloned() else {
                    return;
                };
                let password = host
                    .password_saved
                    .then(|| saved_host_password(&host, model, ctx))
                    .flatten();
                self.test_host(id.clone(), &host, password, ctx);
            }
            SshHostsPanelAction::TestConfig(alias) => {
                let args = connection_test::config_host_args(alias);
                self.start_test(config_row_key(alias), Ok(args), None, ctx);
            }
            SshHostsPanelAction::TestForm => self.test_form(ctx),
            SshHostsPanelAction::ToggleRemoveSavedPassword => {
                self.saved_password.remove = !self.saved_password.remove;
                ctx.notify();
            }
            SshHostsPanelAction::BrowseIdentityFile => self.browse_identity_file(ctx),
            SshHostsPanelAction::SetIdentityFile(path) => {
                let editor = self.form_editor(FormField::IdentityFile).clone();
                editor.update(ctx, |editor, ctx| {
                    editor.system_reset_buffer_text(path, ctx)
                });
                ctx.focus(&editor);
                ctx.notify();
            }
            SshHostsPanelAction::ChooseIcon(icon) => {
                self.form_avatar = Some(HostAvatar::Icon(*icon));
                ctx.notify();
            }
            SshHostsPanelAction::BrowseIconImage => self.browse_icon_image(ctx),
            SshHostsPanelAction::SetIconImage(path) => {
                self.form_avatar = Some(HostAvatar::Image(path.clone()));
                ctx.notify();
            }
            SshHostsPanelAction::SubmitForm => self.submit_form(ctx),
            SshHostsPanelAction::CancelForm => self.close_form(ctx),
            SshHostsPanelAction::Refresh => {
                self.list_error = None;
                self.test_results.clear();
                self.on_shown(ctx);
            }
        }
    }
}

impl View for SshHostsPanel {
    fn ui_name() -> &'static str {
        "SshHostsPanel"
    }

    fn on_focus(&mut self, focus_ctx: &FocusContext, ctx: &mut ViewContext<Self>) {
        if focus_ctx.is_self_focused() {
            self.focus_default_input(ctx);
        }
    }

    fn render(&self, app: &AppContext) -> Box<dyn Element> {
        match &self.mode {
            Mode::List => self.render_list(app),
            Mode::Form { editing_id } => self.render_form(editing_id.is_some(), app),
        }
    }
}

impl SshHostsPanel {
    fn render_list(&self, app: &AppContext) -> Box<dyn Element> {
        let appearance = Appearance::as_ref(app);
        let model = SshHostsModel::as_ref(app);
        let (saved, config) = self.visible_hosts(model, app);

        let mut column = Flex::column()
            .with_main_axis_size(MainAxisSize::Max)
            .with_cross_axis_alignment(CrossAxisAlignment::Stretch)
            .with_child(self.render_toolbar(appearance));

        let error = self
            .list_error
            .as_deref()
            .or(model.load_error())
            .map(|error| error.to_string());
        if let Some(error) = error {
            column = column.with_child(render_error(&error, appearance));
        }

        let content = if model.hosts().is_empty() && model.config_hosts().is_empty() {
            self.render_zero_state(model, appearance)
        } else if saved.is_empty() && config.is_empty() {
            render_hint("No matching hosts", appearance)
        } else {
            self.render_host_list(&saved, &config, app)
        };

        column
            .with_child(Shrinkable::new(1.0, content).finish())
            .finish()
    }

    fn render_toolbar(&self, appearance: &Appearance) -> Box<dyn Element> {
        let theme = appearance.theme();
        let search =
            Container::new(Clipped::new(ChildView::new(&self.search_editor).finish()).finish())
                .with_padding(Padding::uniform(6.).with_left(10.).with_right(10.))
                .with_border(Border::all(1.).with_border_fill(theme.surface_3()))
                .with_corner_radius(CornerRadius::with_all(Radius::Pixels(4.)))
                .finish();

        let add_button = toolbar_button(
            appearance,
            Icon::Plus,
            "Add SSH host",
            self.mouse_states.add_button.clone(),
            SshHostsPanelAction::AddHost,
        );
        let refresh_button = toolbar_button(
            appearance,
            Icon::Refresh,
            "Reload hosts and ~/.ssh/config",
            self.mouse_states.refresh_button.clone(),
            SshHostsPanelAction::Refresh,
        );

        Container::new(
            Flex::row()
                .with_cross_axis_alignment(CrossAxisAlignment::Center)
                .with_spacing(4.)
                .with_child(Shrinkable::new(1.0, search).finish())
                .with_child(add_button)
                .with_child(refresh_button)
                .finish(),
        )
        .with_horizontal_padding(HORIZONTAL_PADDING)
        .with_vertical_padding(4.)
        .finish()
    }

    fn render_zero_state(
        &self,
        model: &SshHostsModel,
        appearance: &Appearance,
    ) -> Box<dyn Element> {
        let title = appearance
            .ui_builder()
            .paragraph("No SSH hosts yet")
            .with_style(UiComponentStyles {
                font_size: Some(14.),
                font_weight: Some(Weight::Semibold),
                ..Default::default()
            })
            .build()
            .finish();
        let description = format!(
            "Save hosts here to connect in one click. Hosts in ~/.ssh/config appear \
             automatically. Saved hosts are stored in {}.",
            model.hosts_file().display()
        );
        let add_button = appearance
            .ui_builder()
            .button(
                ButtonVariant::Accent,
                self.mouse_states.zero_state_add_button.clone(),
            )
            .with_text_label("Add host".to_string())
            .build()
            .on_click(|ctx, _, _| ctx.dispatch_typed_action(SshHostsPanelAction::AddHost))
            .finish();

        Container::new(
            Flex::column()
                .with_cross_axis_alignment(CrossAxisAlignment::Start)
                .with_child(title)
                .with_child(
                    Container::new(render_paragraph(&description, appearance))
                        .with_margin_top(6.)
                        .finish(),
                )
                .with_child(Container::new(add_button).with_margin_top(12.).finish())
                .finish(),
        )
        .with_horizontal_padding(HORIZONTAL_PADDING)
        .with_vertical_padding(12.)
        .finish()
    }

    fn render_host_list(
        &self,
        saved: &[&SshHost],
        config: &[&SshConfigHost],
        app: &AppContext,
    ) -> Box<dyn Element> {
        let appearance = Appearance::as_ref(app);
        let theme = appearance.theme();
        let mut column = Flex::column().with_cross_axis_alignment(CrossAxisAlignment::Stretch);

        let mut current_group: Option<Option<&str>> = None;
        for host in saved {
            let group = host.group.as_deref();
            if current_group != Some(group) {
                current_group = Some(group);
                column.add_child(render_section_header(
                    group.unwrap_or("Saved hosts"),
                    appearance,
                ));
            }
            column.add_child(self.render_saved_row(host, appearance));
        }

        if !config.is_empty() {
            column.add_child(render_section_header("From ~/.ssh/config", appearance));
            for host in config {
                column.add_child(self.render_config_row(host, appearance));
            }
        }

        ClippedScrollable::vertical(
            self.list_scroll_state.clone(),
            Container::new(column.finish())
                .with_padding_bottom(8.)
                .finish(),
            ScrollbarWidth::Auto,
            theme.nonactive_ui_detail().into(),
            theme.active_ui_detail().into(),
            warpui::elements::Fill::None,
        )
        .with_overlayed_scrollbar()
        .finish()
    }

    fn render_saved_row(&self, host: &SshHost, appearance: &Appearance) -> Box<dyn Element> {
        let Some(states) = self.row_mouse_states.get(&host.id) else {
            return Flex::row().finish();
        };
        let is_pending_delete = self.pending_delete.as_deref() == Some(host.id.as_str());
        let title = if is_pending_delete {
            format!("Delete \u{201c}{}\u{201d}?", host.display_name())
        } else {
            host.display_name().to_string()
        };
        let summary = Some(host.summary()).filter(|summary| summary != &title);
        let subtitle = match (summary, host.password_saved) {
            (Some(summary), true) => Some(format!("{summary} \u{b7} Password saved")),
            (None, true) => Some("Password saved".to_string()),
            (summary, false) => summary,
        };
        let buttons = if is_pending_delete {
            RowButtons::ConfirmDelete {
                id: host.id.clone(),
            }
        } else {
            RowButtons::Icons(vec![
                test_icon_button(states, SshHostsPanelAction::TestSaved(host.id.clone())),
                RowIconButton {
                    icon: Icon::Pencil,
                    tooltip: "Edit",
                    mouse_state: states.primary_button.clone(),
                    action: SshHostsPanelAction::EditHost(host.id.clone()),
                },
                RowIconButton {
                    icon: Icon::Trash,
                    tooltip: "Delete",
                    mouse_state: states.delete_button.clone(),
                    action: SshHostsPanelAction::RequestDelete(host.id.clone()),
                },
            ])
        };
        render_row(
            RowProps {
                title,
                subtitle,
                status: (!is_pending_delete)
                    .then(|| self.test_results.get(&host.id))
                    .flatten(),
                avatar: host.avatar(),
                states,
                connect_action: (!is_pending_delete)
                    .then(|| SshHostsPanelAction::ConnectSaved(host.id.clone())),
                buttons,
            },
            appearance,
        )
    }

    fn render_config_row(&self, host: &SshConfigHost, appearance: &Appearance) -> Box<dyn Element> {
        let key = config_row_key(&host.alias);
        let Some(states) = self.row_mouse_states.get(&key) else {
            return Flex::row().finish();
        };
        render_row(
            RowProps {
                title: host.alias.clone(),
                subtitle: host.summary(),
                status: self.test_results.get(&key),
                avatar: HostAvatar::default(),
                states,
                connect_action: Some(SshHostsPanelAction::ConnectConfig(host.alias.clone())),
                buttons: RowButtons::Icons(vec![
                    test_icon_button(states, SshHostsPanelAction::TestConfig(host.alias.clone())),
                    RowIconButton {
                        icon: Icon::Plus,
                        tooltip: "Save as a host you can edit",
                        mouse_state: states.primary_button.clone(),
                        action: SshHostsPanelAction::SaveConfigHost(host.alias.clone()),
                    },
                ]),
            },
            appearance,
        )
    }

    fn render_form(&self, is_editing: bool, app: &AppContext) -> Box<dyn Element> {
        let appearance = Appearance::as_ref(app);
        let theme = appearance.theme();

        let title = Text::new_inline(
            if is_editing {
                "Edit SSH host"
            } else {
                "Add SSH host"
            },
            appearance.ui_font_family(),
            14.,
        )
        .with_style(warpui::fonts::Properties::default().weight(Weight::Semibold))
        .with_color(theme.main_text_color(theme.background()).into())
        .finish();
        let close_button = toolbar_button(
            appearance,
            Icon::X,
            "Cancel",
            self.mouse_states.form_close_button.clone(),
            SshHostsPanelAction::CancelForm,
        );
        let header = Container::new(
            Flex::row()
                .with_main_axis_size(MainAxisSize::Max)
                .with_main_axis_alignment(MainAxisAlignment::SpaceBetween)
                .with_cross_axis_alignment(CrossAxisAlignment::Center)
                .with_child(title)
                .with_child(close_button)
                .finish(),
        )
        .with_horizontal_padding(HORIZONTAL_PADDING)
        .with_vertical_padding(6.)
        .finish();

        let mut fields = Flex::column().with_cross_axis_alignment(CrossAxisAlignment::Stretch);
        for (field, editor) in FormField::ALL.iter().zip(&self.form_editors) {
            let trailing_button = (*field == FormField::IdentityFile).then(|| {
                toolbar_button(
                    appearance,
                    Icon::Folder,
                    "Browse\u{2026}",
                    self.mouse_states.browse_identity_file_button.clone(),
                    SshHostsPanelAction::BrowseIdentityFile,
                )
            });
            fields.add_child(render_form_field(
                *field,
                editor,
                trailing_button,
                appearance,
            ));
            if *field == FormField::Label {
                fields.add_child(self.render_avatar_picker(appearance));
            }
            if *field == FormField::Password && self.saved_password.exists {
                fields.add_child(self.render_saved_password_controls(appearance));
            }
        }
        if let Some(error) = &self.form_error {
            fields.add_child(render_error(error, appearance));
        }

        let save_button = appearance
            .ui_builder()
            .button(
                ButtonVariant::Accent,
                self.mouse_states.form_save_button.clone(),
            )
            .with_text_label("Save".to_string())
            .build()
            .on_click(|ctx, _, _| ctx.dispatch_typed_action(SshHostsPanelAction::SubmitForm))
            .finish();
        let test_button = appearance
            .ui_builder()
            .button(
                ButtonVariant::Secondary,
                self.mouse_states.form_test_button.clone(),
            )
            .with_text_label("Test".to_string())
            .build()
            .on_click(|ctx, _, _| ctx.dispatch_typed_action(SshHostsPanelAction::TestForm))
            .finish();
        let cancel_button = appearance
            .ui_builder()
            .button(
                ButtonVariant::Secondary,
                self.mouse_states.form_cancel_button.clone(),
            )
            .with_text_label("Cancel".to_string())
            .build()
            .on_click(|ctx, _, _| ctx.dispatch_typed_action(SshHostsPanelAction::CancelForm))
            .finish();
        fields.add_child(
            Container::new(
                Flex::row()
                    .with_spacing(8.)
                    .with_child(save_button)
                    .with_child(test_button)
                    .with_child(cancel_button)
                    .finish(),
            )
            .with_horizontal_padding(HORIZONTAL_PADDING)
            .with_margin_top(12.)
            .finish(),
        );
        if let Some(status) = self.test_results.get(FORM_TEST_KEY) {
            fields.add_child(
                Container::new(render_test_status(status, appearance))
                    .with_horizontal_padding(HORIZONTAL_PADDING)
                    .with_margin_top(8.)
                    .finish(),
            );
        }
        fields.add_child(
            Container::new(render_paragraph(
                "A saved password is encrypted by your system. Warp hands it straight to ssh, only \
                 when ssh asks for this host's password, and never types it into the terminal. \
                 Keys and ssh-agent work as usual.",
                appearance,
            ))
            .with_horizontal_padding(HORIZONTAL_PADDING)
            .with_vertical_padding(12.)
            .finish(),
        );

        let body = ClippedScrollable::vertical(
            self.form_scroll_state.clone(),
            fields.finish(),
            ScrollbarWidth::Auto,
            theme.nonactive_ui_detail().into(),
            theme.active_ui_detail().into(),
            warpui::elements::Fill::None,
        )
        .with_overlayed_scrollbar()
        .finish();

        Flex::column()
            .with_main_axis_size(MainAxisSize::Max)
            .with_cross_axis_alignment(CrossAxisAlignment::Stretch)
            .with_child(header)
            .with_child(Shrinkable::new(1.0, body).finish())
            .finish()
    }

    fn render_avatar_picker(&self, appearance: &Appearance) -> Box<dyn Element> {
        let theme = appearance.theme();
        let font_family = appearance.ui_font_family();
        let sub_text_color = theme.sub_text_color(theme.background());
        let selected = self.form_avatar.clone().unwrap_or_default();

        let mut choices = Wrap::row().with_spacing(2.).with_run_spacing(2.);
        for icon in enum_iterator::all::<HostIcon>() {
            let Some(mouse_state) = self.mouse_states.icon_choice_buttons.get(&icon) else {
                continue;
            };
            choices = choices.with_child(render_icon_choice(
                IconChoice {
                    icon: icon.icon(),
                    tooltip: icon.label(),
                    is_selected: selected == HostAvatar::Icon(icon),
                    mouse_state: mouse_state.clone(),
                    action: SshHostsPanelAction::ChooseIcon(icon),
                },
                appearance,
            ));
        }
        choices = choices.with_child(render_icon_choice(
            IconChoice {
                icon: Icon::Image,
                tooltip: "Use an image\u{2026}",
                is_selected: matches!(selected, HostAvatar::Image(_)),
                mouse_state: self.mouse_states.icon_image_button.clone(),
                action: SshHostsPanelAction::BrowseIconImage,
            },
            appearance,
        ));

        let mut column = Flex::column()
            .with_cross_axis_alignment(CrossAxisAlignment::Stretch)
            .with_child(
                Container::new(
                    Text::new_inline("Icon", font_family, 11.)
                        .with_color(sub_text_color.into())
                        .finish(),
                )
                .with_padding_bottom(3.)
                .finish(),
            )
            .with_child(choices.finish());
        if let HostAvatar::Image(path) = &selected {
            let file_name = Path::new(path)
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.clone());
            let preview = ConstrainedBox::new(selected.render(sub_text_color))
                .with_width(ROW_ICON_SIZE)
                .with_height(ROW_ICON_SIZE)
                .finish();
            column.add_child(
                Container::new(
                    Flex::row()
                        .with_cross_axis_alignment(CrossAxisAlignment::Center)
                        .with_spacing(6.)
                        .with_child(preview)
                        .with_child(
                            Shrinkable::new(
                                1.0,
                                Text::new_inline(file_name, font_family, 11.)
                                    .with_color(sub_text_color.into())
                                    .with_clip(ClipConfig::ellipsis())
                                    .finish(),
                            )
                            .finish(),
                        )
                        .finish(),
                )
                .with_padding_top(4.)
                .finish(),
            );
        }

        Container::new(column.finish())
            .with_horizontal_padding(HORIZONTAL_PADDING)
            .with_padding_top(8.)
            .finish()
    }

    fn render_saved_password_controls(&self, appearance: &Appearance) -> Box<dyn Element> {
        let (message, button_label) = if self.saved_password.remove {
            ("The saved password will be removed when you save.", "Undo")
        } else {
            (
                "A password is saved. Leave the field empty to keep it.",
                "Remove",
            )
        };
        let button = appearance
            .ui_builder()
            .button(
                ButtonVariant::Secondary,
                self.mouse_states.remove_password_button.clone(),
            )
            .with_text_label(button_label.to_string())
            .with_style(small_button_style())
            .build()
            .on_click(|ctx, _, _| {
                ctx.dispatch_typed_action(SshHostsPanelAction::ToggleRemoveSavedPassword)
            })
            .finish();
        Container::new(
            Flex::row()
                .with_cross_axis_alignment(CrossAxisAlignment::Center)
                .with_spacing(8.)
                .with_child(Shrinkable::new(1.0, render_paragraph(message, appearance)).finish())
                .with_child(button)
                .finish(),
        )
        .with_horizontal_padding(HORIZONTAL_PADDING)
        .with_padding_top(4.)
        .finish()
    }
}

fn test_icon_button(states: &RowMouseStates, action: SshHostsPanelAction) -> RowIconButton {
    RowIconButton {
        icon: Icon::CheckCircleBroken,
        tooltip: "Test connection",
        mouse_state: states.test_button.clone(),
        action,
    }
}

fn render_test_status(status: &TestStatus, appearance: &Appearance) -> Box<dyn Element> {
    let theme = appearance.theme();
    let (text, color): (&str, ColorU) = match status {
        TestStatus::Running(_) => (
            "Testing connection\u{2026}",
            theme.sub_text_color(theme.background()).into(),
        ),
        TestStatus::Done(TestOutcome::Connected) => {
            ("Connected and logged in.", theme.ui_green_color())
        }
        TestStatus::Done(TestOutcome::Reachable(message)) => (message, theme.ui_warning_color()),
        TestStatus::Done(TestOutcome::Failed(message)) => (message, theme.ui_error_color()),
    };
    appearance
        .ui_builder()
        .paragraph(text.to_string())
        .with_style(UiComponentStyles {
            font_size: Some(11.),
            font_color: Some(color),
            ..Default::default()
        })
        .build()
        .finish()
}

fn small_button_style() -> UiComponentStyles {
    UiComponentStyles {
        font_size: Some(12.),
        padding: Some(Coords {
            top: 2.,
            bottom: 2.,
            left: 8.,
            right: 8.,
        }),
        ..Default::default()
    }
}

struct RowIconButton {
    icon: Icon,
    tooltip: &'static str,
    mouse_state: MouseStateHandle,
    action: SshHostsPanelAction,
}

enum RowButtons {
    /// Shown while the row is hovered.
    Icons(Vec<RowIconButton>),
    /// Always shown while a delete is awaiting confirmation.
    ConfirmDelete { id: String },
}

struct RowProps<'a> {
    title: String,
    subtitle: Option<String>,
    /// The latest connection test, shown under the subtitle.
    status: Option<&'a TestStatus>,
    avatar: HostAvatar,
    states: &'a RowMouseStates,
    /// `None` disables clicking the row.
    connect_action: Option<SshHostsPanelAction>,
    buttons: RowButtons,
}

fn render_row(props: RowProps<'_>, appearance: &Appearance) -> Box<dyn Element> {
    let RowProps {
        title,
        subtitle,
        status,
        avatar,
        states,
        connect_action,
        buttons,
    } = props;
    let theme = appearance.theme();
    let font_family = appearance.ui_font_family();

    let icon = ConstrainedBox::new(avatar.render(theme.sub_text_color(theme.background())))
        .with_width(ROW_ICON_SIZE)
        .with_height(ROW_ICON_SIZE)
        .finish();

    let mut text_column = Flex::column()
        .with_cross_axis_alignment(CrossAxisAlignment::Stretch)
        .with_child(
            Text::new_inline(title, font_family, 13.)
                .with_color(theme.main_text_color(theme.background()).into())
                .with_clip(ClipConfig::ellipsis())
                .finish(),
        );
    if let Some(subtitle) = subtitle {
        text_column.add_child(
            Text::new_inline(subtitle, font_family, 11.)
                .with_color(theme.sub_text_color(theme.background()).into())
                .with_clip(ClipConfig::ellipsis())
                .finish(),
        );
    }
    if let Some(status) = status {
        text_column.add_child(
            Container::new(render_test_status(status, appearance))
                .with_padding_top(2.)
                .finish(),
        );
    }

    let confirm_buttons = match &buttons {
        RowButtons::ConfirmDelete { id } => Some(render_confirm_delete_buttons(
            id.clone(),
            states,
            appearance,
        )),
        RowButtons::Icons(_) => None,
    };
    let icon_buttons = match buttons {
        RowButtons::Icons(buttons) => buttons,
        RowButtons::ConfirmDelete { .. } => Vec::new(),
    };

    let is_clickable = connect_action.is_some();
    let mut hoverable = Hoverable::new(states.row.clone(), move |mouse_state| {
        let mut row = Flex::row()
            .with_cross_axis_alignment(CrossAxisAlignment::Center)
            .with_spacing(8.)
            .with_child(icon)
            .with_child(Shrinkable::new(1.0, text_column.finish()).finish());

        if let Some(confirm_buttons) = confirm_buttons {
            row.add_child(confirm_buttons);
        } else if mouse_state.is_hovered() {
            row.add_child(
                Flex::row()
                    .with_spacing(2.)
                    .with_children(
                        icon_buttons
                            .into_iter()
                            .map(|button| render_row_icon_button(button, appearance)),
                    )
                    .finish(),
            );
        }

        let mut container = Container::new(row.finish())
            .with_horizontal_padding(HORIZONTAL_PADDING)
            .with_vertical_padding(5.);
        if mouse_state.is_hovered() && is_clickable {
            container = container.with_background(theme.surface_overlay_1());
        }
        container.finish()
    });
    if let Some(action) = connect_action {
        hoverable = hoverable
            .with_cursor(Cursor::PointingHand)
            .on_click(move |ctx, _, _| ctx.dispatch_typed_action(action.clone()));
    }
    // Clicks on the row's buttons must not also connect.
    hoverable.with_defer_events_to_children().finish()
}

fn render_row_icon_button(button: RowIconButton, appearance: &Appearance) -> Box<dyn Element> {
    let tooltip = appearance
        .ui_builder()
        .tool_tip(button.tooltip.to_string())
        .build()
        .finish();
    let action = button.action;
    icon_button(appearance, button.icon, false, button.mouse_state)
        .with_tooltip(move || tooltip)
        .with_style(UiComponentStyles {
            width: Some(ROW_BUTTON_SIZE),
            height: Some(ROW_BUTTON_SIZE),
            padding: Some(Coords::uniform(3.)),
            ..Default::default()
        })
        .build()
        .on_click(move |ctx, _, _| ctx.dispatch_typed_action(action.clone()))
        .with_cursor(Cursor::PointingHand)
        .finish()
}

fn render_confirm_delete_buttons(
    id: String,
    states: &RowMouseStates,
    appearance: &Appearance,
) -> Box<dyn Element> {
    let small = small_button_style();
    let delete = appearance
        .ui_builder()
        .button(ButtonVariant::Error, states.confirm_delete_button.clone())
        .with_text_label("Delete".to_string())
        .with_style(small)
        .build()
        .on_click(move |ctx, _, _| {
            ctx.dispatch_typed_action(SshHostsPanelAction::ConfirmDelete(id.clone()))
        })
        .finish();
    let cancel = appearance
        .ui_builder()
        .button(
            ButtonVariant::Secondary,
            states.cancel_delete_button.clone(),
        )
        .with_text_label("Cancel".to_string())
        .with_style(small)
        .build()
        .on_click(|ctx, _, _| ctx.dispatch_typed_action(SshHostsPanelAction::CancelDelete))
        .finish();
    Flex::row()
        .with_spacing(4.)
        .with_child(delete)
        .with_child(cancel)
        .finish()
}

struct IconChoice {
    icon: Icon,
    tooltip: &'static str,
    is_selected: bool,
    mouse_state: MouseStateHandle,
    action: SshHostsPanelAction,
}

fn render_icon_choice(choice: IconChoice, appearance: &Appearance) -> Box<dyn Element> {
    let theme = appearance.theme();
    let tooltip = appearance
        .ui_builder()
        .tool_tip(choice.tooltip.to_string())
        .build()
        .finish();
    let action = choice.action;
    let button = icon_button(
        appearance,
        choice.icon,
        choice.is_selected,
        choice.mouse_state,
    )
    .with_tooltip(move || tooltip)
    .with_style(UiComponentStyles {
        width: Some(ICON_CHOICE_SIZE),
        height: Some(ICON_CHOICE_SIZE),
        padding: Some(Coords::uniform(5.)),
        ..Default::default()
    })
    .build()
    .on_click(move |ctx, _, _| ctx.dispatch_typed_action(action.clone()))
    .with_cursor(Cursor::PointingHand)
    .finish();
    // Unselected choices keep a clear border so selecting one doesn't shift the grid.
    let border_fill = if choice.is_selected {
        theme.accent().into()
    } else {
        warpui::elements::Fill::None
    };
    Container::new(button)
        .with_border(Border::all(1.).with_border_fill(border_fill))
        .with_corner_radius(CornerRadius::with_all(Radius::Pixels(4.)))
        .finish()
}

fn toolbar_button(
    appearance: &Appearance,
    icon: Icon,
    tooltip: &str,
    mouse_state: MouseStateHandle,
    action: SshHostsPanelAction,
) -> Box<dyn Element> {
    let tooltip = appearance
        .ui_builder()
        .tool_tip(tooltip.to_string())
        .build()
        .finish();
    icon_button(appearance, icon, false, mouse_state)
        .with_tooltip(move || tooltip)
        .with_style(UiComponentStyles {
            width: Some(24.),
            height: Some(24.),
            padding: Some(Coords::uniform(4.)),
            ..Default::default()
        })
        .build()
        .on_click(move |ctx, _, _| ctx.dispatch_typed_action(action.clone()))
        .with_cursor(Cursor::PointingHand)
        .finish()
}

/// `trailing_button` is shown to the right of the input.
fn render_form_field(
    field: FormField,
    editor: &ViewHandle<EditorView>,
    trailing_button: Option<Box<dyn Element>>,
    appearance: &Appearance,
) -> Box<dyn Element> {
    let theme = appearance.theme();
    let label = Text::new_inline(field.title(), appearance.ui_font_family(), 11.)
        .with_color(theme.sub_text_color(theme.background()).into())
        .finish();
    let input = Container::new(Clipped::new(ChildView::new(editor).finish()).finish())
        .with_padding(Padding::uniform(6.).with_left(10.).with_right(10.))
        .with_border(Border::all(1.).with_border_fill(theme.surface_3()))
        .with_corner_radius(CornerRadius::with_all(Radius::Pixels(4.)))
        .finish();
    let input = match trailing_button {
        Some(button) => Flex::row()
            .with_cross_axis_alignment(CrossAxisAlignment::Center)
            .with_spacing(4.)
            .with_child(Shrinkable::new(1.0, input).finish())
            .with_child(button)
            .finish(),
        None => input,
    };
    Container::new(
        Flex::column()
            .with_cross_axis_alignment(CrossAxisAlignment::Stretch)
            .with_child(Container::new(label).with_padding_bottom(3.).finish())
            .with_child(input)
            .finish(),
    )
    .with_horizontal_padding(HORIZONTAL_PADDING)
    .with_padding_top(8.)
    .finish()
}

fn render_section_header(title: &str, appearance: &Appearance) -> Box<dyn Element> {
    let theme = appearance.theme();
    Container::new(
        Text::new_inline(title.to_uppercase(), appearance.ui_font_family(), 11.)
            .with_color(theme.sub_text_color(theme.background()).into())
            .with_clip(ClipConfig::ellipsis())
            .finish(),
    )
    .with_horizontal_padding(HORIZONTAL_PADDING)
    .with_padding_top(10.)
    .with_padding_bottom(4.)
    .finish()
}

fn render_paragraph(text: &str, appearance: &Appearance) -> Box<dyn Element> {
    let theme = appearance.theme();
    appearance
        .ui_builder()
        .paragraph(text.to_string())
        .with_style(UiComponentStyles {
            font_size: Some(12.),
            font_color: Some(theme.sub_text_color(theme.background()).into()),
            ..Default::default()
        })
        .build()
        .finish()
}

fn render_hint(text: &str, appearance: &Appearance) -> Box<dyn Element> {
    Container::new(render_paragraph(text, appearance))
        .with_horizontal_padding(HORIZONTAL_PADDING)
        .with_vertical_padding(8.)
        .finish()
}

fn render_error(text: &str, appearance: &Appearance) -> Box<dyn Element> {
    let theme = appearance.theme();
    Container::new(
        appearance
            .ui_builder()
            .paragraph(text.to_string())
            .with_style(UiComponentStyles {
                font_size: Some(12.),
                font_color: Some(theme.ui_error_color()),
                ..Default::default()
            })
            .build()
            .finish(),
    )
    .with_horizontal_padding(HORIZONTAL_PADDING)
    .with_vertical_padding(6.)
    .with_background(coloru_with_opacity(theme.ui_error_color(), 10))
    .finish()
}
