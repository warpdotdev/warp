use warp_graphql_schema::schema;

use crate::error::UserFacingError;
use crate::request_context::RequestContext;
use crate::scalars::Time;

#[derive(cynic::QueryFragment, Debug)]
#[cynic(
    graphql_type = "RootQuery",
    variables = "RestrictedTaskGitCredentialsVariables"
)]
pub struct RestrictedTaskGitCredentials {
    #[arguments(input: $input, requestContext: $request_context)]
    pub task_git_credentials: RestrictedTaskGitCredentialsResult,
}

impl RestrictedTaskGitCredentials {
    pub fn build_with_capabilities(
        variables: RestrictedTaskGitCredentialsVariables,
    ) -> Result<
        cynic::Operation<Self, RestrictedTaskGitCredentialsVariables>,
        cynic::OperationBuildError,
    > {
        let per_host = variables.input.github_credential_contract_version == Some(2);
        let mut builder = cynic::OperationBuilder::query().with_variables(variables);
        if per_host {
            builder = builder
                .with_feature_enabled("code_forge_instances")
                .with_feature_enabled("github_per_host");
        }
        builder.build()
    }
}

crate::client::define_operation! {
    restricted_task_git_credentials(RestrictedTaskGitCredentialsVariables) -> RestrictedTaskGitCredentials;
}

#[derive(cynic::QueryVariables, Debug)]
pub struct RestrictedTaskGitCredentialsVariables {
    pub input: RestrictedTaskGitCredentialsInput,
    pub request_context: RequestContext,
}

#[derive(cynic::InputObject, Debug)]
#[cynic(graphql_type = "TaskGitCredentialsInput")]
pub struct RestrictedTaskGitCredentialsInput {
    pub task_id: cynic::Id,
    pub workload_token: String,
    pub accepts_partial_refresh: Option<bool>,
    pub use_factory_repositories: Option<bool>,
    pub github_credential_contract_version: Option<i32>,
    #[cynic(skip_serializing_if = "Option::is_none")]
    pub supports_code_forge_instances: Option<bool>,
    #[cynic(skip_serializing_if = "Option::is_none")]
    pub providers: Option<Vec<TaskGitCredentialProvider>>,
}

#[derive(cynic::InlineFragments, Debug)]
#[cynic(graphql_type = "TaskGitCredentialsResult")]
pub enum RestrictedTaskGitCredentialsResult {
    TaskGitCredentialsOutput(RestrictedTaskGitCredentialsOutput),
    UserFacingError(UserFacingError),
    #[cynic(fallback)]
    Unknown,
}

#[derive(cynic::QueryFragment, Debug)]
#[cynic(graphql_type = "TaskGitCredentialsOutput")]
pub struct RestrictedTaskGitCredentialsOutput {
    pub credentials: Vec<RestrictedTaskGitCredential>,
    pub failed_hosts: Vec<String>,
    #[cynic(feature = "github_per_host")]
    pub removed_hosts: Option<Vec<String>>,
    pub github_credential_mode: GitHubCredentialMode,
}

#[derive(cynic::Enum, Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum GitHubCredentialMode {
    #[default]
    Legacy,
    RestrictedInstallation,
}

#[derive(cynic::QueryFragment, Clone)]
#[cynic(graphql_type = "TaskGitCredential")]
pub struct RestrictedTaskGitCredential {
    #[cynic(feature = "code_forge_instances")]
    pub code_forge: Option<super::execution_config::CodeForge>,
    #[cynic(feature = "github_per_host")]
    pub github_credential_mode: Option<GitHubCredentialMode>,
    pub token: String,
    pub username: Option<String>,
    pub email: Option<String>,
    pub host: String,
    pub expires_at: Option<Time>,
    pub repository_scope: Option<String>,
}

#[derive(cynic::Enum, Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum TaskGitCredentialProvider {
    Github,
    Gitlab,
    AzureDevops,
    CodeStorage,
}
impl std::fmt::Debug for RestrictedTaskGitCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RestrictedTaskGitCredential")
            .field("host", &self.host)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
#[path = "task_restricted_git_credentials_tests.rs"]
mod tests;
