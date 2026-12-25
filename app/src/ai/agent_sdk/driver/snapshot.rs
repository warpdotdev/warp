use std::path::{Path, PathBuf};
use std::sync::Arc;

use ai_types::AmbientAgentTaskId;
use anyhow::Result;
pub use warp_agent_sdk_env::snapshot::{
    CheckpointResult, DEFAULT_DECLARATIONS_SCRIPT_TIMEOUT, DEFAULT_SNAPSHOT_UPLOAD_TIMEOUT,
    DeclarationsWriterHandle, resolve_declarations_path, run_declarations_script,
};
use warp_agent_sdk_env::snapshot_api::{HandoffSnapshotClient, SnapshotClient};

use crate::server::server_api::ai::{AIClient, AiClientEnvAdapter, InitialSnapshotToken};
use crate::server::server_api::harness_support::{
    CheckpointGeneration, HarnessSupportClient, HarnessSupportEnvAdapter,
};

pub(super) async fn upload_snapshot_from_declarations(
    client: Arc<dyn HarnessSupportClient>,
    task_id: &AmbientAgentTaskId,
) {
    let client: Arc<dyn SnapshotClient> = Arc::new(HarnessSupportEnvAdapter(client));
    warp_agent_sdk_env::snapshot::upload_snapshot_from_declarations(client, task_id).await;
}

pub(crate) async fn upload_snapshot_for_handoff(
    repo_paths: Vec<PathBuf>,
    orphan_file_paths: Vec<PathBuf>,
    client: Arc<dyn AIClient>,
    http: &http_client::Client,
) -> Result<Option<InitialSnapshotToken>> {
    let client: Arc<dyn HandoffSnapshotClient> = Arc::new(AiClientEnvAdapter(client));
    warp_agent_sdk_env::snapshot::upload_snapshot_for_handoff(
        repo_paths,
        orphan_file_paths,
        client,
        http,
    )
    .await
}

pub(super) async fn run_checkpoint_from_declarations_file(
    path: &Path,
    client: Arc<dyn HarnessSupportClient>,
    generation: Option<CheckpointGeneration>,
) -> CheckpointResult {
    let client: Arc<dyn SnapshotClient> = Arc::new(HarnessSupportEnvAdapter(client));
    warp_agent_sdk_env::snapshot::run_checkpoint_from_declarations_file(path, client, generation)
        .await
}
