//! This module is responsible for applying
//! server-side experiment state to the client.
//!
//! After adding support for your experiment on the server,
//! you need to define what effect the experiment will
//! have on the client (i.e. see [`ServerExperiment::on_added_to`]).
//!
//! Then, you can use the global [`ServerExperiments`] model
//! to update and query the latest experiment state.
//!
//! See [here](https://www.notion.so/warpdev/Server-side-experiments-dynamic-feature-enablement-c0fb9aed695d4178a19b8830e3269094)
//! for a full guide on the server-side experiment framework.

use warp_features::FeatureFlag;
pub use warp_workspaces::experiments::ServerExperiment;
use warpui::AppContext;
#[cfg(test)]
use warpui::SingletonEntity;

mod model;

pub use model::{Event as ServerExperimentsEvent, ServerExperiments};

/// When the client is added to an experiment.
pub(crate) fn on_experiment_added(experiment: &ServerExperiment, _ctx: &mut AppContext) {
    match experiment {
        ServerExperiment::SessionSharingExperiment => {
            FeatureFlag::CreatingSharedSessions.set_enabled(true);
        }
        ServerExperiment::SessionSharingControl => {
            FeatureFlag::CreatingSharedSessions.set_enabled(false);
        }
        ServerExperiment::DisableAgentModeExperiment => {
            FeatureFlag::AgentMode.set_enabled(false);
        }
        ServerExperiment::EnvVarsEarlyAccessExperiment => {
            // EnvVars is now always enabled; no-op.
        }
        ServerExperiment::AgentModeAnalyticsExperiment => {
            FeatureFlag::AgentModeAnalytics.set_enabled(true);
            FeatureFlag::AIRules.set_enabled(true);
            FeatureFlag::SuggestedRules.set_enabled(true);
        }
        ServerExperiment::WindowsLaunchExperiment => {
            // TODO(alokedesai): Clean this up now that we no longer gate access to the Windows
            // build on an allowlist.
        }
        ServerExperiment::CodebaseContextExperiment => {
            FeatureFlag::FullSourceCodeEmbedding.set_enabled(true);
            FeatureFlag::CodebaseIndexPersistence.set_enabled(true);
            FeatureFlag::CodebaseIndexSpeedbump.set_enabled(true);
            FeatureFlag::CrossRepoContext.set_enabled(true);
        }
        ServerExperiment::CodebaseContextControl => {
            FeatureFlag::FullSourceCodeEmbedding.set_enabled(false);
            FeatureFlag::CodebaseIndexPersistence.set_enabled(false);
            FeatureFlag::CodebaseIndexSpeedbump.set_enabled(false);
            FeatureFlag::CrossRepoContext.set_enabled(false);
        }
        ServerExperiment::SuggestedCodeDiffsExperiment => {}
        ServerExperiment::SuggestedCodeDiffsControl => {}
        ServerExperiment::BuildPlanAutoReloadControl => {
            // Control group - disable both experiment flags
            FeatureFlag::BuildPlanAutoReloadBannerToggle.set_enabled(false);
            FeatureFlag::BuildPlanAutoReloadPostPurchaseModal.set_enabled(false);
        }
        ServerExperiment::BuildPlanAutoReloadBannerToggle => {
            // Experiment variant 1 - enable banner toggle modal
            FeatureFlag::BuildPlanAutoReloadBannerToggle.set_enabled(true);
            FeatureFlag::BuildPlanAutoReloadPostPurchaseModal.set_enabled(false);
        }
        ServerExperiment::BuildPlanAutoReloadPostPurchaseModal => {
            // Experiment variant 2 - enable post-purchase modal
            FeatureFlag::BuildPlanAutoReloadBannerToggle.set_enabled(false);
            FeatureFlag::BuildPlanAutoReloadPostPurchaseModal.set_enabled(true);
        }
        ServerExperiment::PromptSuggestionsViaMaaControl => {
            FeatureFlag::PromptSuggestionsViaMAA.set_enabled(false);
        }
        ServerExperiment::PromptSuggestionsViaMaaOutOfBandExperiment => {
            FeatureFlag::PromptSuggestionsViaMAA.set_enabled(true);
        }
        // The normal experiment arm is no longer used.
        ServerExperiment::PromptSuggestionsViaMaaExperiment => {}
        ServerExperiment::OzMultiHarnessControl => {
            FeatureFlag::AgentHarness.set_enabled(false);
        }
        ServerExperiment::OzMultiHarnessExperiment => {
            FeatureFlag::AgentHarness.set_enabled(true);
        }
        ServerExperiment::MacosRunnersControl | ServerExperiment::MacosRunnersExperiment => {
            // Runner availability is gated directly by the experiment arm.
        }
        #[cfg(test)]
        ServerExperiment::TestExperiment => {
            model::TestModel::handle(_ctx).update(_ctx, |model, _| {
                model.0 += 1;
            });
        }
        #[cfg(not(test))]
        ServerExperiment::TestExperiment => {}
    }
}
