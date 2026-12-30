use warp_graphql_schema::schema;

use crate::error::UserFacingError;
use crate::request_context::RequestContext;
use crate::scalars::Time;

/// A GraphQL query to fetch git credentials for a specific task.
///
/// This query is used by Agent Mode tasks to retrieve fresh provider credentials that
/// the driver uses to configure git and supported provider CLIs, and to refresh those
/// credentials periodically so long-running agents retain repository access.
#[derive(cynic::QueryFragment, Debug)]
#[cynic(graphql_type = "RootQuery", variables = "TaskGitCredentialsVariables")]
pub struct TaskGitCredentials {
    #[arguments(input: $input, requestContext: $request_context)]
    pub task_git_credentials: TaskGitCredentialsResult,
}

impl TaskGitCredentials {
    pub fn build_with_capabilities(
        variables: TaskGitCredentialsVariables,
    ) -> Result<cynic::Operation<Self, TaskGitCredentialsVariables>, cynic::OperationBuildError>
    {
        let enabled = variables.input.supports_code_forge_instances == Some(true);
        let mut builder = cynic::OperationBuilder::query().with_variables(variables);
        if enabled {
            builder = builder.with_feature_enabled("code_forge_instances");
        }
        builder.build()
    }
}

crate::client::define_operation! {
    task_git_credentials(TaskGitCredentialsVariables) -> TaskGitCredentials;
}

#[derive(cynic::QueryVariables, Debug)]
pub struct TaskGitCredentialsVariables {
    pub input: TaskGitCredentialsInput,
    pub request_context: RequestContext,
}

#[derive(cynic::InputObject, Debug)]
pub struct TaskGitCredentialsInput {
    pub task_id: cynic::Id,
    pub workload_token: String,
    #[cynic(skip_serializing_if = "Option::is_none")]
    pub accepts_partial_refresh: Option<bool>,
    #[cynic(skip_serializing_if = "Option::is_none")]
    pub use_factory_repositories: Option<bool>,
    #[cynic(skip_serializing_if = "Option::is_none")]
    pub supports_code_forge_instances: Option<bool>,
}

#[derive(cynic::InlineFragments, Debug)]
pub enum TaskGitCredentialsResult {
    TaskGitCredentialsOutput(TaskGitCredentialsOutput),
    UserFacingError(UserFacingError),
    #[cynic(fallback)]
    Unknown,
}

#[derive(cynic::QueryFragment, Debug)]
pub struct TaskGitCredentialsOutput {
    pub credentials: Vec<TaskGitCredential>,
    pub failed_hosts: Vec<String>,
    #[cynic(feature = "code_forge_instances")]
    pub removed_hosts: Option<Vec<String>>,
}

/// [`TaskGitCredentials`] plus each credential's `refreshAfter`. It is a separate operation so
/// a server that has not deployed the field can still validate [`TaskGitCredentials`].
#[derive(cynic::QueryFragment, Debug)]
#[cynic(graphql_type = "RootQuery", variables = "TaskGitCredentialsVariables")]
pub struct TaskGitCredentialsWithRefreshAfter {
    #[arguments(input: $input, requestContext: $request_context)]
    pub task_git_credentials: TaskGitCredentialsWithRefreshAfterResult,
}

impl TaskGitCredentialsWithRefreshAfter {
    pub fn build_with_capabilities(
        variables: TaskGitCredentialsVariables,
    ) -> Result<cynic::Operation<Self, TaskGitCredentialsVariables>, cynic::OperationBuildError>
    {
        let enabled = variables.input.supports_code_forge_instances == Some(true);
        let mut builder = cynic::OperationBuilder::query().with_variables(variables);
        if enabled {
            builder = builder.with_feature_enabled("code_forge_instances");
        }
        builder.build()
    }
}

crate::client::define_operation! {
    task_git_credentials_with_refresh_after(TaskGitCredentialsVariables) -> TaskGitCredentialsWithRefreshAfter;
}

#[derive(cynic::InlineFragments, Debug)]
#[cynic(graphql_type = "TaskGitCredentialsResult")]
pub enum TaskGitCredentialsWithRefreshAfterResult {
    TaskGitCredentialsOutput(TaskGitCredentialsWithRefreshAfterOutput),
    UserFacingError(UserFacingError),
    #[cynic(fallback)]
    Unknown,
}

#[derive(cynic::QueryFragment, Debug)]
#[cynic(graphql_type = "TaskGitCredentialsOutput")]
pub struct TaskGitCredentialsWithRefreshAfterOutput {
    pub credentials: Vec<TaskGitCredentialWithRefreshAfter>,
    pub failed_hosts: Vec<String>,
    #[cynic(feature = "code_forge_instances")]
    pub removed_hosts: Option<Vec<String>>,
}

#[derive(cynic::QueryFragment)]
#[cynic(graphql_type = "TaskGitCredential")]
pub struct TaskGitCredentialWithRefreshAfter {
    #[cynic(feature = "code_forge_instances")]
    pub code_forge: Option<super::execution_config::CodeForge>,
    pub token: String,
    pub username: Option<String>,
    pub email: Option<String>,
    pub host: String,
    pub refresh_after: Option<Time>,
}

impl std::fmt::Debug for TaskGitCredentialWithRefreshAfter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TaskGitCredentialWithRefreshAfter")
            .field("host", &self.host)
            .field("refresh_after", &self.refresh_after)
            .finish_non_exhaustive()
    }
}

/// Pre-#16215 operation: omits `acceptsPartialRefresh` and `failedHosts` so a
/// server that has not deployed those fields can still validate the query.
pub mod legacy {
    use warp_graphql_schema::schema;

    use crate::error::UserFacingError;
    use crate::request_context::RequestContext;

    #[derive(cynic::QueryFragment, Debug)]
    #[cynic(
        graphql_type = "RootQuery",
        variables = "TaskGitCredentialsLegacyVariables"
    )]
    pub struct TaskGitCredentialsLegacy {
        #[arguments(input: $input, requestContext: $request_context)]
        pub task_git_credentials: TaskGitCredentialsLegacyResult,
    }

    crate::client::define_operation! {
        task_git_credentials_legacy(TaskGitCredentialsLegacyVariables) -> TaskGitCredentialsLegacy;
    }

    #[derive(cynic::QueryVariables, Debug)]
    pub struct TaskGitCredentialsLegacyVariables {
        pub input: TaskGitCredentialsLegacyInput,
        pub request_context: RequestContext,
    }

    #[derive(cynic::InputObject, Debug)]
    #[cynic(graphql_type = "TaskGitCredentialsInput")]
    pub struct TaskGitCredentialsLegacyInput {
        pub task_id: cynic::Id,
        pub workload_token: String,
    }

    #[derive(cynic::InlineFragments, Debug)]
    #[cynic(graphql_type = "TaskGitCredentialsResult")]
    pub enum TaskGitCredentialsLegacyResult {
        TaskGitCredentialsOutput(TaskGitCredentialsLegacyOutput),
        UserFacingError(UserFacingError),
        #[cynic(fallback)]
        Unknown,
    }

    #[derive(cynic::QueryFragment, Debug)]
    #[cynic(graphql_type = "TaskGitCredentialsOutput")]
    pub struct TaskGitCredentialsLegacyOutput {
        pub credentials: Vec<TaskGitCredentialLegacy>,
    }

    #[derive(cynic::QueryFragment, Debug)]
    #[cynic(graphql_type = "TaskGitCredential")]
    pub struct TaskGitCredentialLegacy {
        pub token: String,
        pub username: Option<String>,
        pub email: Option<String>,
        pub host: String,
    }
}

pub use legacy::{
    TaskGitCredentialsLegacy, TaskGitCredentialsLegacyInput, TaskGitCredentialsLegacyResult,
    TaskGitCredentialsLegacyVariables,
};

#[derive(cynic::QueryFragment, Debug)]
pub struct TaskGitCredential {
    #[cynic(feature = "code_forge_instances")]
    pub code_forge: Option<super::execution_config::CodeForge>,
    pub token: String,
    pub username: Option<String>,
    pub email: Option<String>,
    pub host: String,
}

#[cfg(test)]
#[path = "task_git_credentials_tests.rs"]
mod tests;
