use std::sync::Arc;

use ai::credit_availability::AICreditAvailability;
use cloud_objects::ids::ServerId;
use warpui::{AppContext, Entity, ModelContext, SingletonEntity};

use crate::experiments::ServerExperiment;
use crate::space::Space;
use crate::update_manager::TeamUpdateManager;
use crate::user_workspaces::UserWorkspaces;
use crate::workspace::{Workspace, WorkspaceUid};

#[derive(Clone, Debug)]
pub enum WorkspaceDbEvent {
    UpsertWorkspace { workspace: Box<Workspace> },
    UpsertWorkspaces { workspaces: Vec<Workspace> },
    SetCurrentWorkspace { workspace_uid: WorkspaceUid },
}

/// Host hooks implemented by `warp` to connect `warp_workspaces` to app-owned singletons.
pub trait WorkspacesHost: 'static + Send + Sync {
    fn is_any_ai_enabled(&self, _ctx: &AppContext) -> bool {
        true
    }

    fn is_codebase_context_user_enabled(&self, _ctx: &AppContext) -> bool {
        true
    }

    fn is_aws_bedrock_user_enabled(&self, _ctx: &AppContext) -> bool {
        false
    }

    fn is_gemini_enterprise_user_enabled(&self, _ctx: &AppContext) -> bool {
        false
    }

    fn is_server_experiment_enabled(
        &self,
        _experiment: &ServerExperiment,
        _ctx: &AppContext,
    ) -> bool {
        false
    }

    fn sync_privacy_settings(&self, _workspaces: &UserWorkspaces, _ctx: &mut AppContext) {}

    fn active_notebooks_in_space(&self, _space: Space, _ctx: &AppContext) -> usize {
        0
    }

    fn active_workflows_in_space(&self, _space: Space, _ctx: &AppContext) -> usize {
        0
    }

    fn has_directly_shared_objects(&self, _workspaces: &UserWorkspaces, _ctx: &AppContext) -> bool {
        false
    }

    fn update_pricing_info(
        &self,
        _pricing_info: warp_graphql::billing::PricingInfo,
        _ctx: &mut AppContext,
    ) {
    }

    fn update_ai_credit_availability(
        &self,
        _availability: AICreditAvailability,
        _ctx: &mut AppContext,
    ) {
    }

    fn is_network_online(&self, _ctx: &AppContext) -> bool {
        true
    }

    fn on_team_left_cloud_objects(&self, _team_uid: ServerId, _ctx: &mut AppContext) {}

    fn handle_experiments_fetched(
        &self,
        _experiments: Vec<ServerExperiment>,
        _ctx: &mut AppContext,
    ) {
    }

    fn save_db_event(&self, _event: WorkspaceDbEvent, _ctx: &AppContext) {}

    fn subscribe_user_workspaces(&self, _ctx: &mut ModelContext<UserWorkspaces>) {}

    fn subscribe_team_update_manager(&self, _ctx: &mut ModelContext<TeamUpdateManager>) {}
}

#[derive(Default)]
struct NoopWorkspacesHost;

impl WorkspacesHost for NoopWorkspacesHost {}

pub struct WorkspacesHostProvider {
    host: Arc<dyn WorkspacesHost>,
}

impl WorkspacesHostProvider {
    pub fn new(host: Arc<dyn WorkspacesHost>) -> Self {
        Self { host }
    }

    pub fn host(&self) -> &Arc<dyn WorkspacesHost> {
        &self.host
    }
}

impl Entity for WorkspacesHostProvider {
    type Event = ();
}

impl SingletonEntity for WorkspacesHostProvider {}

pub fn workspaces_host(ctx: &AppContext) -> Arc<dyn WorkspacesHost> {
    if !ctx.models_of_type::<WorkspacesHostProvider>().is_empty() {
        WorkspacesHostProvider::as_ref(ctx).host().clone()
    } else {
        Arc::new(NoopWorkspacesHost)
    }
}

#[cfg(test)]
pub(crate) mod test_host {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;

    pub(crate) struct TestWorkspacesHost {
        pub ai_enabled: AtomicBool,
        pub codebase_context_user_enabled: AtomicBool,
        pub aws_bedrock_user_enabled: AtomicBool,
        pub gemini_enterprise_user_enabled: AtomicBool,
        pub network_online: AtomicBool,
        pub has_directly_shared_objects: AtomicBool,
        pub last_credit_availability: Mutex<Option<AICreditAvailability>>,
        pub left_teams: Mutex<Vec<ServerId>>,
    }

    impl Default for TestWorkspacesHost {
        fn default() -> Self {
            Self {
                ai_enabled: AtomicBool::new(true),
                codebase_context_user_enabled: AtomicBool::new(true),
                aws_bedrock_user_enabled: AtomicBool::new(false),
                gemini_enterprise_user_enabled: AtomicBool::new(false),
                network_online: AtomicBool::new(true),
                has_directly_shared_objects: AtomicBool::new(false),
                last_credit_availability: Mutex::new(None),
                left_teams: Mutex::new(Vec::new()),
            }
        }
    }

    impl WorkspacesHost for TestWorkspacesHost {
        fn is_any_ai_enabled(&self, _ctx: &AppContext) -> bool {
            self.ai_enabled.load(Ordering::SeqCst)
        }

        fn is_codebase_context_user_enabled(&self, _ctx: &AppContext) -> bool {
            self.codebase_context_user_enabled.load(Ordering::SeqCst)
        }

        fn is_aws_bedrock_user_enabled(&self, _ctx: &AppContext) -> bool {
            self.aws_bedrock_user_enabled.load(Ordering::SeqCst)
        }

        fn is_gemini_enterprise_user_enabled(&self, _ctx: &AppContext) -> bool {
            self.gemini_enterprise_user_enabled.load(Ordering::SeqCst)
        }

        fn has_directly_shared_objects(
            &self,
            _workspaces: &UserWorkspaces,
            _ctx: &AppContext,
        ) -> bool {
            self.has_directly_shared_objects.load(Ordering::SeqCst)
        }

        fn update_ai_credit_availability(
            &self,
            availability: AICreditAvailability,
            _ctx: &mut AppContext,
        ) {
            *self.last_credit_availability.lock().unwrap() = Some(availability);
        }

        fn is_network_online(&self, _ctx: &AppContext) -> bool {
            self.network_online.load(Ordering::SeqCst)
        }

        fn on_team_left_cloud_objects(&self, team_uid: ServerId, _ctx: &mut AppContext) {
            self.left_teams.lock().unwrap().push(team_uid);
        }
    }
}
