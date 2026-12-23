use std::path::PathBuf;
use std::sync::Arc;

pub use warp_agent_sdk_env::git_credentials::{
    GIT_CREDENTIALS_BOOTSTRAP_BACKOFF, ManagedStoreOwner, TaskGitCredentialsError,
    clear_standby_credentials, clear_standby_provider_credentials, close_restricted_credentials,
    configure_assignment_git_credentials, configure_git_credentials,
    configure_repository_git_identity_if_unset, credential_mode, credentials_for_bootstrap,
    ensure_default_git_identity, ensure_workload_token_available, global_git_identity,
    has_managed_azure_devops_credentials, is_retryable, prepend_azure_cli_wrapper_to_path,
    restricted_child_environment, validate_restricted_child_environment, write_git_credentials,
};
use warp_agent_sdk_env::git_credentials_types::GitCredentialsClient;
use warp_graphql::queries::task_restricted_git_credentials::GitHubCredentialMode;

use crate::server::server_api::ai::{AIClient, AiClientEnvAdapter};

pub(crate) mod restricted {
    use std::path::PathBuf;
    use std::sync::Arc;

    #[cfg(test)]
    pub use warp_agent_sdk_env::git_credentials::restricted::close_restricted_credentials;
    pub use warp_agent_sdk_env::git_credentials::restricted::{
        CredentialStoreGuard, ManagedStoreOwner, active_restricted_child_environment,
        apply_standby_refresh, credential_fetch_failed, is_fatal_cleanup_error,
        is_transient_request_error, prepare_standby_credentials, protected_environment_key,
        refresh_delay, schedule_refresh_retry, with_expiry,
    };
    use warp_agent_sdk_env::git_credentials_types::GitCredentialsClient;

    use crate::server::server_api::ai::{AIClient, AiClientEnvAdapter, TaskGitCredentialsError};

    pub(crate) async fn bootstrap_restricted_credentials(
        task_id: &str,
        ai_client: &Arc<dyn AIClient>,
        use_factory_repositories: bool,
    ) -> Result<(), TaskGitCredentialsError> {
        let client: Arc<dyn GitCredentialsClient> =
            Arc::new(AiClientEnvAdapter(Arc::clone(ai_client)));
        warp_agent_sdk_env::git_credentials::restricted::bootstrap_restricted_credentials(
            task_id,
            &client,
            use_factory_repositories,
        )
        .await
    }

    pub(crate) async fn install_assignment_credentials(
        task_id: &str,
        ai_client: &Arc<dyn AIClient>,
        use_factory_repositories: bool,
        repositories: &[(PathBuf, &str)],
    ) -> Result<(), TaskGitCredentialsError> {
        let client: Arc<dyn GitCredentialsClient> =
            Arc::new(AiClientEnvAdapter(Arc::clone(ai_client)));
        warp_agent_sdk_env::git_credentials::restricted::install_assignment_credentials(
            task_id,
            &client,
            use_factory_repositories,
            repositories,
        )
        .await
    }

    #[allow(dead_code)]
    pub(crate) async fn refresh_restricted_credentials(
        task_id: &str,
        ai_client: &Arc<dyn AIClient>,
        use_factory_repositories: bool,
    ) -> Result<(), TaskGitCredentialsError> {
        let client: Arc<dyn GitCredentialsClient> =
            Arc::new(AiClientEnvAdapter(Arc::clone(ai_client)));
        warp_agent_sdk_env::git_credentials::restricted::refresh_restricted_credentials(
            task_id,
            &client,
            use_factory_repositories,
        )
        .await
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
#[path = "git_credentials/restricted_lifecycle_tests.rs"]
mod restricted_lifecycle_tests;

pub(crate) async fn bootstrap_restricted_credentials(
    task_id: &str,
    ai_client: &Arc<dyn AIClient>,
    use_factory_repositories: bool,
) -> Result<(), TaskGitCredentialsError> {
    restricted::bootstrap_restricted_credentials(task_id, ai_client, use_factory_repositories).await
}

pub(crate) async fn refresh_loop(
    task_id: String,
    ai_client: Arc<dyn AIClient>,
    use_factory_repositories: bool,
    mode: GitHubCredentialMode,
) -> Result<(), TaskGitCredentialsError> {
    let client: Arc<dyn GitCredentialsClient> = Arc::new(AiClientEnvAdapter(ai_client));
    warp_agent_sdk_env::git_credentials::refresh_loop(
        task_id,
        client,
        use_factory_repositories,
        mode,
    )
    .await
}

#[allow(dead_code)]
pub(crate) async fn install_assignment_credentials(
    task_id: &str,
    ai_client: &Arc<dyn AIClient>,
    use_factory_repositories: bool,
    repositories: &[(PathBuf, &str)],
) -> Result<(), TaskGitCredentialsError> {
    restricted::install_assignment_credentials(
        task_id,
        ai_client,
        use_factory_repositories,
        repositories,
    )
    .await
}
