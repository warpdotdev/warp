use std::sync::Arc;

use ::settings::{ChangeEventReason, Setting};
use ai::credit_availability::AICreditAvailability;
use anyhow::Context;
use cloud_objects::ids::ServerId;
use warp_errors::report_if_error;
use warp_workspaces::experiments::ServerExperiment;
use warp_workspaces::host::{WorkspaceDbEvent, WorkspacesHost, WorkspacesHostProvider};
use warp_workspaces::space::Space;
use warp_workspaces::update_manager::TeamUpdateManager;
use warp_workspaces::user_workspaces::{UserWorkspaces, UserWorkspacesEvent};
use warpui::{AppContext, ModelContext, SingletonEntity};

use crate::GlobalResourceHandlesProvider;
use crate::ai::request_usage_model::AIRequestUsageModel;
use crate::cloud_object::model::persistence::CloudModel;
use crate::network::{NetworkStatus, NetworkStatusEvent, NetworkStatusKind};
use crate::persistence::ModelEvent;
use crate::pricing::PricingInfoModel;
use crate::server::cloud_objects::update_manager::UpdateManager;
use crate::server::experiments::{ServerExperiments, ServerExperimentsEvent};
use crate::server::server_api::ServerApiProvider;
use crate::settings::{
    AISettings, AISettingsChangedEvent, CodeSettings, CodeSettingsChangedEvent, PrivacySettings,
};

pub(crate) struct AppWorkspacesHost;

pub(crate) fn register_app_workspaces_host(ctx: &mut AppContext) {
    ctx.add_singleton_model(|_| WorkspacesHostProvider::new(Arc::new(AppWorkspacesHost)));
}

impl WorkspacesHost for AppWorkspacesHost {
    fn is_any_ai_enabled(&self, ctx: &AppContext) -> bool {
        AISettings::as_ref(ctx).is_any_ai_enabled(ctx)
    }

    fn is_codebase_context_user_enabled(&self, ctx: &AppContext) -> bool {
        *CodeSettings::as_ref(ctx).codebase_context_enabled.value()
    }

    fn is_aws_bedrock_user_enabled(&self, ctx: &AppContext) -> bool {
        *AISettings::as_ref(ctx)
            .aws_bedrock_credentials_enabled
            .value()
    }

    fn is_gemini_enterprise_user_enabled(&self, ctx: &AppContext) -> bool {
        *AISettings::as_ref(ctx)
            .gemini_enterprise_credentials_enabled
            .value()
    }

    fn is_server_experiment_enabled(
        &self,
        experiment: &ServerExperiment,
        ctx: &AppContext,
    ) -> bool {
        ServerExperiments::as_ref(ctx).is_experiment_enabled(experiment)
    }

    fn sync_privacy_settings(&self, workspaces: &UserWorkspaces, ctx: &mut AppContext) {
        PrivacySettings::handle(ctx).update(ctx, |settings, ctx| {
            settings.set_is_telemetry_force_enabled(workspaces.is_telemetry_force_enabled());
            settings.set_enterprise_secret_redaction_settings(
                workspaces.is_enterprise_secret_redaction_enabled(),
                workspaces.get_enterprise_secret_redaction_regex_list(),
                ChangeEventReason::CloudSync,
                ctx,
            );
        });
    }

    fn active_notebooks_in_space(&self, space: Space, ctx: &AppContext) -> usize {
        CloudModel::as_ref(ctx)
            .active_notebooks_in_space(space, ctx)
            .count()
    }

    fn active_workflows_in_space(&self, space: Space, ctx: &AppContext) -> usize {
        CloudModel::as_ref(ctx)
            .active_workflows_in_space(space, ctx)
            .count()
    }

    fn has_directly_shared_objects(&self, workspaces: &UserWorkspaces, ctx: &AppContext) -> bool {
        CloudModel::as_ref(ctx).has_directly_shared_objects(workspaces, ctx)
    }

    fn update_pricing_info(
        &self,
        pricing_info: warp_graphql::billing::PricingInfo,
        ctx: &mut AppContext,
    ) {
        PricingInfoModel::handle(ctx).update(ctx, |model, ctx| {
            model.update_pricing_info(pricing_info, ctx);
        });
    }

    fn update_ai_credit_availability(
        &self,
        availability: AICreditAvailability,
        ctx: &mut AppContext,
    ) {
        AIRequestUsageModel::handle(ctx).update(ctx, |usage_model, ctx| {
            usage_model.apply_server_availability(Ok(availability), ctx);
        });
    }

    fn is_network_online(&self, ctx: &AppContext) -> bool {
        NetworkStatus::as_ref(ctx).is_online()
    }

    fn on_team_left_cloud_objects(&self, team_uid: ServerId, ctx: &mut AppContext) {
        UpdateManager::handle(ctx).update(ctx, |update_manager, ctx| {
            // We first remove team objects from local state so that they're not shown to the user.
            // Then, refresh all objects to fetch any that were independently shared.
            update_manager.remove_team_objects(team_uid, ctx);
            update_manager.refresh_updated_objects(ctx);
        });
    }

    fn handle_experiments_fetched(&self, experiments: Vec<ServerExperiment>, ctx: &mut AppContext) {
        ServerApiProvider::handle(ctx).update(ctx, |provider, ctx| {
            provider.handle_experiments_fetched(experiments, ctx);
        });
    }

    fn save_db_event(&self, event: WorkspaceDbEvent, ctx: &AppContext) {
        if let Some(model_event_sender) = GlobalResourceHandlesProvider::as_ref(ctx)
            .get()
            .model_event_sender
            .as_ref()
        {
            let model_event = match event {
                WorkspaceDbEvent::UpsertWorkspace { workspace } => {
                    ModelEvent::UpsertWorkspace { workspace }
                }
                WorkspaceDbEvent::UpsertWorkspaces { workspaces } => {
                    ModelEvent::UpsertWorkspaces { workspaces }
                }
                WorkspaceDbEvent::SetCurrentWorkspace { workspace_uid } => {
                    ModelEvent::SetCurrentWorkspace { workspace_uid }
                }
            };
            report_if_error!(
                model_event_sender
                    .send(model_event)
                    .context("Unable to save teams metadata to sqlite")
            );
        }
    }

    fn subscribe_user_workspaces(&self, ctx: &mut ModelContext<UserWorkspaces>) {
        ctx.subscribe_to_model(&ServerExperiments::handle(ctx), |me, _, event, ctx| {
            let ServerExperimentsEvent::ExperimentsUpdated = event;
            me.update_session_sharing_enablement(ctx);
        });

        ctx.subscribe_to_model(
            &CodeSettings::handle(ctx),
            |_, _, code_settings_event, ctx| match code_settings_event {
                CodeSettingsChangedEvent::CodebaseContextEnabled { .. }
                | CodeSettingsChangedEvent::AutoIndexingEnabled { .. } => {
                    ctx.emit(UserWorkspacesEvent::CodebaseContextEnablementChanged);
                }
                _ => {}
            },
        );

        ctx.subscribe_to_model(&AISettings::handle(ctx), |_, _, ai_settings_event, ctx| {
            if let AISettingsChangedEvent::IsAnyAIEnabled { .. } = ai_settings_event {
                ctx.emit(UserWorkspacesEvent::CodebaseContextEnablementChanged);
            }
        });
    }

    fn subscribe_team_update_manager(&self, ctx: &mut ModelContext<TeamUpdateManager>) {
        let network_status = NetworkStatus::handle(ctx);
        ctx.subscribe_to_model(&network_status, |me, _, event, ctx| match event {
            NetworkStatusEvent::NetworkStatusChanged { new_status } => match new_status {
                NetworkStatusKind::Online => me.on_network_online_changed(true, ctx),
                NetworkStatusKind::Offline => me.on_network_online_changed(false, ctx),
            },
        });
    }
}
