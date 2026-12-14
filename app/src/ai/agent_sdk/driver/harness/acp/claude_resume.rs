use std::path::{Path, PathBuf};
use std::sync::Arc;

use cloud_object_models::SourceRepo;
use parking_lot::Mutex;
use warp_cli::agent::RepositoryIdentity;

use super::super::claude_transcript::{ClaudeLaunchProvenance, ClaudeTranscriptEnvelope};
use super::super::fetch_transcript_envelope;
use super::RestoredConversation;
use crate::ai::agent_sdk::driver::AgentDriverError;
use crate::ai::agent_sdk::driver::environment::{PreparedCheckout, repository_forge_for_repo};
use crate::server::server_api::harness_support::HarnessSupportClient;

#[derive(Clone, Copy, Debug, thiserror::Error)]
pub(crate) enum ClaudeResumeFailure {
    #[error(
        "Couldn’t resume Claude Code: Warp couldn’t find or verify the repository where the previous session started. Check that the original repository is configured for this run."
    )]
    RepositoryUnavailable,
    #[error(
        "Couldn’t resume Claude Code: Warp couldn’t find or verify the working directory where the previous session started."
    )]
    WorkspaceUnavailable,
    #[error(
        "Couldn’t resume Claude Code: the previous session started in a different working directory, and the save doesn’t have enough information to verify the original location."
    )]
    LegacyDirectoryMismatch,
    #[error(
        "Couldn’t resume Claude Code: Warp verified the original working directory, but Claude Code couldn’t reopen the saved session."
    )]
    OverrideReopenFailed,
}

/// The directory and native state selected before building the cloud Claude runner.
pub(crate) struct CloudClaudeLaunch {
    pub(super) cwd: PathBuf,
    pub(super) provenance: Option<ClaudeLaunchProvenance>,
    pub(super) restored: Option<RestoredConversation>,
    pub(super) envelope: Mutex<Option<ClaudeTranscriptEnvelope>>,
    pub(super) saved_with_provenance: bool,
    pub(super) directory_overridden: bool,
}

impl CloudClaudeLaunch {
    pub(super) async fn prepare(
        workspace_root: &Path,
        default_cwd: &Path,
        checkouts: &[PreparedCheckout],
        restored: Option<RestoredConversation>,
        client: Arc<dyn HarnessSupportClient>,
    ) -> Result<Self, AgentDriverError> {
        let envelope = if let Some(restored) = &restored {
            match fetch_transcript_envelope::<ClaudeTranscriptEnvelope>(
                "claude",
                &restored.server_id,
                client,
            )
            .await
            {
                Ok(envelope) => Some(envelope),
                Err(AgentDriverError::ConversationResumeStateMissing { .. }) => None,
                Err(_) => {
                    return Err(AgentDriverError::ConversationLoadFailed(
                        "Could not read the saved Claude Code transcript".to_owned(),
                    ));
                }
            }
        } else {
            None
        };
        let cwd = match &envelope {
            Some(envelope) => resolve_cwd(workspace_root, default_cwd, checkouts, envelope)?,
            None => default_cwd,
        };
        Ok(Self {
            directory_overridden: !same_cwd(cwd, default_cwd),
            cwd: cwd.to_path_buf(),
            provenance: launch_provenance(workspace_root, cwd, checkouts),
            restored,
            saved_with_provenance: envelope
                .as_ref()
                .is_some_and(|envelope| envelope.launch_provenance.is_some()),
            envelope: Mutex::new(envelope),
        })
    }
}

fn same_cwd(left: &Path, right: &Path) -> bool {
    // Path equality normalizes interior `.` and trailing slashes; Claude's project key does not.
    left.as_os_str() == right.as_os_str()
}

fn resolve_cwd<'a>(
    root: &Path,
    default: &'a Path,
    checkouts: &[PreparedCheckout],
    envelope: &'a ClaudeTranscriptEnvelope,
) -> Result<&'a Path, ClaudeResumeFailure> {
    let saved = envelope.cwd.as_path();
    match &envelope.launch_provenance {
        Some(ClaudeLaunchProvenance::WorkspaceRoot) => {
            if !same_cwd(saved, root) || !workspace_root_exists(root) {
                return Err(ClaudeResumeFailure::WorkspaceUnavailable);
            }
        }
        Some(saved_identity @ ClaudeLaunchProvenance::ManagedCheckout { .. }) => {
            if managed_checkout(root, saved, checkouts).as_ref() != Some(saved_identity) {
                return Err(ClaudeResumeFailure::RepositoryUnavailable);
            }
        }
        None if same_cwd(saved, default) => return Ok(default),
        None => return Err(ClaudeResumeFailure::LegacyDirectoryMismatch),
    }
    Ok(saved)
}

fn workspace_root_exists(root: &Path) -> bool {
    root.is_absolute() && std::fs::symlink_metadata(root).is_ok_and(|metadata| metadata.is_dir())
}

fn launch_provenance(
    root: &Path,
    cwd: &Path,
    checkouts: &[PreparedCheckout],
) -> Option<ClaudeLaunchProvenance> {
    if same_cwd(cwd, root) && workspace_root_exists(root) {
        Some(ClaudeLaunchProvenance::WorkspaceRoot)
    } else {
        managed_checkout(root, cwd, checkouts)
    }
}

fn managed_checkout(
    root: &Path,
    cwd: &Path,
    checkouts: &[PreparedCheckout],
) -> Option<ClaudeLaunchProvenance> {
    let checkout = checkouts
        .iter()
        .find(|checkout| same_cwd(checkout.path(), cwd) && checkout.is_verified(root))?;
    let repository = normalized_identity(checkout.logical_source())?;
    let clone_source = normalized_identity(checkout.clone_source())?;
    Some(ClaudeLaunchProvenance::ManagedCheckout {
        clone_source: (clone_source != repository).then_some(clone_source),
        repository,
    })
}

fn normalized_identity(source: &SourceRepo) -> Option<RepositoryIdentity> {
    Some(RepositoryIdentity {
        code_forge: repository_forge_for_repo(source)?,
        repo_owner: source.owner.to_lowercase(),
        repo_name: source.repo.to_lowercase(),
    })
}

#[cfg(test)]
#[path = "claude_resume_tests.rs"]
mod tests;
