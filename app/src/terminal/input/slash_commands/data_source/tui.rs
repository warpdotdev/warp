use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use parking_lot::FairMutex;
use warp_search_core::data_source::{Query, QueryResult};
use warp_search_core::mixer::{DataSourceRunErrorWrapper, SyncDataSource};
use warp_server_auth::auth_state::AuthStateProvider;
use warpui::{AppContext, Entity, EntityId, ModelContext, ModelHandle, SingletonEntity as _};

use super::core::subscribe_to_shared_dependencies;
use super::{
    InlineItem, SlashCommandDataSource, SlashCommandDataSourceState, UpdatedActiveCommands,
};
use crate::ai::blocklist::block::cli_controller::CLISubagentController;
#[cfg(feature = "voice_input")]
use crate::ai::{AIRequestUsageModel, AIRequestUsageModelEvent};
use crate::search::slash_command_menu::static_commands::commands::{COMMAND_REGISTRY, VOICE};
use crate::search::slash_command_menu::static_commands::{Availability, SlashCommandKind};
use crate::settings::{AISettings, AISettingsChangedEvent};
use crate::terminal::TerminalModel;
use crate::terminal::input::slash_commands::AcceptSlashCommandOrSavedPrompt;
use crate::terminal::model::session::active_session::ActiveSession;
use crate::terminal::view::resolve_ai_query_routing;
use crate::workspaces::user_workspaces::{TeamContextResolver, UserWorkspaces};

pub struct TuiDataSourceArgs {
    pub active_session: ModelHandle<ActiveSession>,
    pub cli_subagent_controller: ModelHandle<CLISubagentController>,
    pub terminal_view_id: EntityId,
    pub terminal_model: Arc<FairMutex<TerminalModel>>,
    /// Resolves this data source's terminal surface's window's team context. Minted by the
    /// owning view at construction via `UserWorkspaces::team_context_resolver`.
    pub team_context_resolver: TeamContextResolver,
}

pub struct TuiSlashCommandDataSource {
    state: SlashCommandDataSourceState,
    terminal_model: Arc<FairMutex<TerminalModel>>,
}

impl TuiSlashCommandDataSource {
    pub fn new(args: TuiDataSourceArgs, ctx: &mut ModelContext<Self>) -> Self {
        let TuiDataSourceArgs {
            active_session,
            cli_subagent_controller,
            terminal_view_id,
            terminal_model,
            team_context_resolver,
        } = args;

        subscribe_to_shared_dependencies(
            &active_session,
            &cli_subagent_controller,
            terminal_view_id,
            Self::recompute_active_commands,
            ctx,
        );

        if ctx.has_singleton_model::<AISettings>() {
            ctx.subscribe_to_model(&AISettings::handle(ctx), |me, _, event, ctx| {
                let should_recompute = matches!(event, AISettingsChangedEvent::McpEnabled { .. });
                #[cfg(feature = "voice_input")]
                let should_recompute = should_recompute
                    || matches!(event, AISettingsChangedEvent::VoiceInputEnabled { .. });
                if should_recompute {
                    me.recompute_active_commands(ctx);
                }
            });
        }

        #[cfg(feature = "voice_input")]
        {
            ctx.subscribe_to_model(&AIRequestUsageModel::handle(ctx), |me, _, event, ctx| {
                if matches!(event, AIRequestUsageModelEvent::RequestUsageUpdated) {
                    me.recompute_active_commands(ctx);
                }
            });
        }

        let mut me = Self {
            state: SlashCommandDataSourceState::new(
                active_session,
                cli_subagent_controller,
                terminal_view_id,
                team_context_resolver,
            ),
            terminal_model,
        };
        me.recompute_active_commands(ctx);
        me
    }

    /// Returns whether this TUI surface routes AI work to its local execution host.
    ///
    /// This reuses the GUI's canonical routing decision. TUI surfaces have no
    /// `AmbientAgentViewModel`, so shared-session state comes from the terminal model.
    pub fn local_skills_available(&self, app: &AppContext) -> bool {
        let terminal_model = self.terminal_model.lock();
        resolve_ai_query_routing(self.terminal_view_id(), None, &terminal_model, app).is_local()
    }

    pub fn manage_billing_url(&self, app: &AppContext) -> Option<String> {
        let user_email = AuthStateProvider::as_ref(app).get().user_email()?;
        UserWorkspaces::as_ref(app).admin_billing_link_for_default_team(&user_email)
    }
    pub fn set_active_repo_root(
        &mut self,
        repo_root: Option<PathBuf>,
        ctx: &mut ModelContext<Self>,
    ) {
        if self.update_active_repo_root(repo_root) {
            self.recompute_active_commands(ctx);
        }
    }

    fn recompute_active_commands(&mut self, ctx: &mut ModelContext<Self>) {
        let availability = self.availability(ctx);
        let gates = self.common_command_gates(ctx);
        #[cfg(feature = "voice_input")]
        let voice_command_is_available = AISettings::as_ref(ctx).is_voice_input_enabled(ctx)
            && UserWorkspaces::as_ref(ctx).is_voice_enabled()
            && AIRequestUsageModel::as_ref(ctx).can_request_voice()
            && self.local_skills_available(ctx);
        #[cfg(not(feature = "voice_input"))]
        let voice_command_is_available = false;
        let mcp_enabled =
            !ctx.has_singleton_model::<AISettings>() || AISettings::as_ref(ctx).is_mcp_enabled();
        let commands = HashMap::from_iter(
            COMMAND_REGISTRY
                .all_commands_by_id()
                .filter(|(_, command)| {
                    command.supports_tui()
                        && (command.name != VOICE.name || voice_command_is_available)
                        && (command.kind != SlashCommandKind::Mcp || mcp_enabled)
                        && (command.kind != SlashCommandKind::ManageBilling
                            || self.manage_billing_url(ctx).is_some())
                        && self.command_passes_common_gates(command, availability, &gates)
                })
                .map(|(id, command)| (id, command.clone())),
        );
        if self.replace_active_commands(commands) {
            ctx.emit(UpdatedActiveCommands);
        }
    }

    fn availability(&self, ctx: &AppContext) -> Availability {
        self.base_availability(ctx)
            | Availability::AGENT_VIEW
            | Availability::ACTIVE_CONVERSATION
            | Availability::NOT_CLOUD_AGENT
    }
}

impl SyncDataSource for TuiSlashCommandDataSource {
    type Action = AcceptSlashCommandOrSavedPrompt;

    fn run_query(
        &self,
        query: &Query,
        app: &AppContext,
    ) -> Result<Vec<QueryResult<Self::Action>>, DataSourceRunErrorWrapper> {
        if query.text.is_empty() {
            return Ok(vec![]);
        }

        let query_text = query.text.trim().to_lowercase();
        let mut results = self.match_active_commands(&query_text, app);
        if self.local_skills_available(app) {
            results.extend(self.match_skills(&query_text, app));
        }
        Ok(results
            .into_iter()
            .map(|item: InlineItem| item.into())
            .collect())
    }
}

impl SlashCommandDataSource for TuiSlashCommandDataSource {
    fn state(&self) -> &SlashCommandDataSourceState {
        &self.state
    }

    fn state_mut(&mut self) -> &mut SlashCommandDataSourceState {
        &mut self.state
    }
}

impl Entity for TuiSlashCommandDataSource {
    type Event = UpdatedActiveCommands;
}
