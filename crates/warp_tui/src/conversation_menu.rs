//! Searchable `/conversations` menu state for the TUI.
//!
//! The model reads normalized entries from `AgentConversationsModel`, applies the TUI
//! selection policy and shared query ranking, and preserves stable selection and scrolling
//! across live model updates. It owns menu lifecycle and presentation only; the terminal
//! session revalidates an accepted entry before restoring it.

use warp::editor::{CodeEditorModel, CodeEditorModelEvent};
use warp::tui_export::{
    AgentConversationEntryId, AgentConversationListEntryState, AgentConversationsModel,
    AgentConversationsModelEvent, AgentManagementFilters, ConversationSelectionHandle, Harness,
    HarnessFilter, TeamContextResolver, agent_conversations_cloud_metadata_load_failed,
    query_conversation_entries,
};
use warp_editor::model::CoreEditorModel;
use warpui_core::{AppContext, Entity, ModelContext, ModelHandle, SingletonEntity, WindowId};

use crate::inline_menu::{
    MAX_INLINE_MENU_ROWS, TuiInlineMenuHeader, TuiInlineMenuListState, TuiInlineMenuRow,
    TuiInlineMenuRowStyle, TuiInlineMenuSnapshot, TuiInlineMenuStatus, result_row_capacity,
};
use crate::input_suggestions_mode::{TuiInputSuggestionsMode, TuiInputSuggestionsModeModel};
use crate::telemetry::TuiConversationMenuTelemetryEvent;

const MAX_VISIBLE_ROWS: usize = result_row_capacity(MAX_INLINE_MENU_ROWS, true, false);

#[derive(Debug, Clone, PartialEq, Eq)]
struct TuiConversationMenuRow {
    id: AgentConversationEntryId,
    title: String,
}

#[derive(Debug, Clone, Default)]
enum TuiConversationMenuState {
    #[default]
    Closed,
    Open {
        list: TuiInlineMenuListState<TuiConversationMenuRow>,
    },
}

/// Events emitted by the TUI conversation menu.
#[derive(Debug, Clone, Copy)]
pub(crate) enum TuiConversationMenuEvent {
    Updated,
    CloudMetadataUnavailable,
}

/// Query, selection, and model-subscription state for `/conversations`.
pub(crate) struct TuiConversationMenuModel {
    input_editor: ModelHandle<CodeEditorModel>,
    suggestions_mode: ModelHandle<TuiInputSuggestionsModeModel>,
    conversation_selection: ConversationSelectionHandle,
    team_context_resolver: TeamContextResolver,
    window_id: WindowId,
    state: TuiConversationMenuState,
    cloud_warning_shown: bool,
}

impl TuiConversationMenuModel {
    /// Creates a closed conversation menu and subscribes it to input/model changes.
    pub(crate) fn new(
        input_editor: ModelHandle<CodeEditorModel>,
        suggestions_mode: ModelHandle<TuiInputSuggestionsModeModel>,
        conversation_selection: ConversationSelectionHandle,
        team_context_resolver: TeamContextResolver,
        window_id: WindowId,
        ctx: &mut ModelContext<Self>,
    ) -> Self {
        ctx.subscribe_to_model(&input_editor, |model, _, event, ctx| {
            if model.is_open(ctx) && matches!(event, CodeEditorModelEvent::ContentChanged { .. }) {
                model.refresh_rows(ctx);
            }
        });
        ctx.subscribe_to_model(
            &AgentConversationsModel::handle(ctx),
            |model, _, _: &AgentConversationsModelEvent, ctx| {
                if model.is_open(ctx) {
                    model.refresh_rows(ctx);
                }
            },
        );
        Self {
            input_editor,
            suggestions_mode,
            conversation_selection,
            team_context_resolver,
            window_id,
            state: TuiConversationMenuState::Closed,
            cloud_warning_shown: false,
        }
    }

    /// Returns whether the conversation menu is currently open.
    fn has_open_state(&self) -> bool {
        matches!(self.state, TuiConversationMenuState::Open { .. })
    }

    pub(crate) fn is_open(&self, ctx: &AppContext) -> bool {
        self.has_open_state()
            && self.suggestions_mode.as_ref(ctx).mode() == TuiInputSuggestionsMode::ConversationMenu
    }

    /// Opens the menu and registers it as an active conversation-list consumer.
    pub(crate) fn open(&mut self, ctx: &mut ModelContext<Self>) {
        if self.has_open_state() {
            return;
        }
        let did_open = self.suggestions_mode.update(ctx, |mode, ctx| {
            mode.try_open(TuiInputSuggestionsMode::ConversationMenu, ctx)
        });
        if !did_open {
            return;
        }
        self.input_editor
            .update(ctx, |editor, ctx| editor.clear_buffer(ctx));
        let mut list = TuiInlineMenuListState::default();
        list.set_loading(true);
        self.state = TuiConversationMenuState::Open { list };
        warp_core::send_telemetry_from_ctx!(TuiConversationMenuTelemetryEvent::Opened, ctx);
        self.cloud_warning_shown = false;
        let window_id = self.window_id;
        let model_id = ctx.model_id();
        let team_context_resolver = self.team_context_resolver.clone();
        AgentConversationsModel::handle(ctx).update(ctx, move |model, ctx| {
            model.register_view_open(window_id, model_id, team_context_resolver, ctx);
        });
        self.refresh_rows(ctx);
    }

    /// Closes the menu and clears its query buffer.
    pub(crate) fn dismiss(&mut self, ctx: &mut ModelContext<Self>) {
        if !self.is_open(ctx) {
            return;
        }
        self.close(ctx);
        self.input_editor
            .update(ctx, |editor, ctx| editor.clear_buffer(ctx));
    }

    /// Moves selection to the previous row and keeps it visible.
    pub(crate) fn select_previous(&mut self, ctx: &mut ModelContext<Self>) {
        let TuiConversationMenuState::Open { list } = &mut self.state else {
            return;
        };
        list.select_previous(MAX_VISIBLE_ROWS, |_| true);
        ctx.emit(TuiConversationMenuEvent::Updated);
    }

    /// Moves selection to the next row and keeps it visible.
    pub(crate) fn select_next(&mut self, ctx: &mut ModelContext<Self>) {
        let TuiConversationMenuState::Open { list } = &mut self.state else {
            return;
        };
        list.select_next(MAX_VISIBLE_ROWS, |_| true);
        ctx.emit(TuiConversationMenuEvent::Updated);
    }

    /// Selects the row at absolute snapshot index `index` (for mouse click).
    /// Returns `true` when the row was actually selected, `false` when the
    /// index is out of bounds or the menu is not open.
    pub(crate) fn select_at_snapshot_index(
        &mut self,
        index: usize,
        ctx: &mut ModelContext<Self>,
    ) -> bool {
        let TuiConversationMenuState::Open { list } = &mut self.state else {
            return false;
        };
        let selected = list.select_absolute(index, MAX_VISIBLE_ROWS, |_| true);
        ctx.emit(TuiConversationMenuEvent::Updated);
        selected
    }

    /// Scrolls the viewport by `delta` rows without changing the selection.
    pub(crate) fn scroll_by_delta(&mut self, delta: isize, ctx: &mut ModelContext<Self>) {
        let TuiConversationMenuState::Open { list } = &mut self.state else {
            return;
        };
        list.scroll_by(delta, MAX_VISIBLE_ROWS);
        ctx.emit(TuiConversationMenuEvent::Updated);
    }

    /// Returns the stable ID of the selected row without closing the menu.
    pub(crate) fn accept_selected(
        &mut self,
        ctx: &mut ModelContext<Self>,
    ) -> Option<AgentConversationEntryId> {
        if !self.is_open(ctx) {
            return None;
        }

        match &self.state {
            TuiConversationMenuState::Open { list } => list.selected_row().map(|row| row.id),
            TuiConversationMenuState::Closed => None,
        }
    }

    /// Returns the render snapshot for the open menu.
    pub(crate) fn snapshot(&self, ctx: &AppContext) -> Option<TuiInlineMenuSnapshot> {
        if !self.is_open(ctx) {
            return None;
        }
        let TuiConversationMenuState::Open { list } = &self.state else {
            return None;
        };
        let status = if list.rows().is_empty() {
            Some(if list.is_loading() {
                TuiInlineMenuStatus::Loading("Loading conversations…".to_owned())
            } else {
                TuiInlineMenuStatus::Empty("No conversations found".to_owned())
            })
        } else {
            None
        };
        Some(TuiInlineMenuSnapshot {
            header: Some(TuiInlineMenuHeader {
                title: Some("Conversations".to_owned()),
                tabs: Vec::new(),
            }),
            rows: list
                .rows()
                .iter()
                .map(|row| TuiInlineMenuRow {
                    title: row.title.clone(),
                    prefix: None,
                    description: None,
                    state_suffix: None,
                    promotional_suffix: None,
                    is_selectable: true,
                    style: TuiInlineMenuRowStyle::Default,
                })
                .collect(),
            selected_index: list.selected_index(),
            scroll_offset: list.scroll_offset(),
            scroll_anchor: list.scroll_anchor(),
            max_visible_rows: MAX_VISIBLE_ROWS,
            status,
        })
    }

    /// Closes the menu and unregisters its conversation-list consumer.
    fn close(&mut self, ctx: &mut ModelContext<Self>) {
        if self.has_open_state() {
            self.state = TuiConversationMenuState::Closed;
            let window_id = self.window_id;
            let model_id = ctx.model_id();
            AgentConversationsModel::handle(ctx).update(ctx, |model, ctx| {
                model.register_view_closed(window_id, model_id, ctx);
            });
            ctx.emit(TuiConversationMenuEvent::Updated);
        }
        self.suggestions_mode.update(ctx, |mode, ctx| {
            mode.close_if_active(TuiInputSuggestionsMode::ConversationMenu, ctx);
        });
    }

    /// Rebuilds rows from the current query while preserving stable selection.
    fn refresh_rows(&mut self, ctx: &mut ModelContext<Self>) {
        let (previous_id, previous_index) = match &self.state {
            TuiConversationMenuState::Open { list } => {
                (list.selected_row().map(|row| row.id), list.selected_index())
            }
            TuiConversationMenuState::Closed => return,
        };
        let conversations_model = AgentConversationsModel::as_ref(ctx);
        let is_loading = conversations_model.is_loading();
        let cloud_metadata_load_failed = agent_conversations_cloud_metadata_load_failed(ctx);
        let rows = if is_loading {
            Vec::new()
        } else {
            let filters = AgentManagementFilters {
                harness: HarnessFilter::Specific(Harness::Oz),
                ..Default::default()
            };
            let scope = (self.team_context_resolver)(ctx);
            let policy = self.conversation_selection.as_ref(ctx);
            let entries = conversations_model
                .get_entries(&filters, &scope, ctx)
                .into_iter()
                .filter(|entry| {
                    policy.classify_entry(entry, ctx) == AgentConversationListEntryState::Available
                })
                .collect();
            query_conversation_entries(entries, &input_text(&self.input_editor, ctx))
                .into_iter()
                .map(|result| TuiConversationMenuRow {
                    id: result.entry.id,
                    title: result.entry.display.title,
                })
                .collect()
        };

        let preferred_index = reconciled_selection_index(&rows, previous_id, previous_index);
        let TuiConversationMenuState::Open { list } = &mut self.state else {
            return;
        };
        list.replace_rows(rows, is_loading, preferred_index, MAX_VISIBLE_ROWS, |_| {
            true
        });
        if cloud_metadata_load_failed && !self.cloud_warning_shown {
            self.cloud_warning_shown = true;
            ctx.emit(TuiConversationMenuEvent::CloudMetadataUnavailable);
        }
        ctx.emit(TuiConversationMenuEvent::Updated);
    }
}

/// Preserves selection by ID, falling back to the nearest valid index.
fn reconciled_selection_index(
    rows: &[TuiConversationMenuRow],
    previous_id: Option<AgentConversationEntryId>,
    previous_index: Option<usize>,
) -> Option<usize> {
    previous_id
        .and_then(|id| rows.iter().position(|row| row.id == id))
        .or_else(|| {
            (!rows.is_empty()).then(|| {
                previous_index
                    .unwrap_or(rows.len().saturating_sub(1))
                    .min(rows.len().saturating_sub(1))
            })
        })
}

impl Entity for TuiConversationMenuModel {
    type Event = TuiConversationMenuEvent;
}

/// Returns the input editor's current plain text.
fn input_text(editor: &ModelHandle<CodeEditorModel>, app: &AppContext) -> String {
    let model = editor.as_ref(app);
    let buffer = model.content().as_ref(app);
    if buffer.is_empty() {
        String::new()
    } else {
        buffer.text().into_string()
    }
}

#[cfg(test)]
#[path = "conversation_menu_tests.rs"]
mod tests;
