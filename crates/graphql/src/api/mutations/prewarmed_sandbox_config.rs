use warp_graphql_schema::schema;

use crate::error::UserFacingError;
use crate::queries::execution_config::{
    CloudProviderClientConfigs, ExecutionRepository, SourceRepo,
};
use crate::queries::task_restricted_git_credentials::{
    GitHubCredentialMode, RestrictedTaskGitCredential,
};
use crate::queries::task_secrets::TaskSecretEntry;
use crate::request_context::RequestContext;
use crate::scalars::Time;

#[derive(cynic::QueryVariables)]
pub struct PrewarmedSandboxConfigVariables {
    pub input: PrewarmedSandboxConfigInput,
    pub request_context: RequestContext,
}

#[derive(cynic::InputObject)]
pub struct PrewarmedSandboxConfigInput {
    #[cynic(skip_serializing_if = "Option::is_none")]
    pub standby_credential_renewal_contract_version: Option<i32>,
    #[cynic(skip_serializing_if = "Option::is_none")]
    pub supports_code_forge_instances: Option<bool>,
    #[cynic(skip_serializing_if = "Option::is_none")]
    pub supports_credential_proxy: Option<bool>,
    pub sandbox_id: cynic::Id,
    pub github_credential_contract_version: Option<i32>,
    pub runner_preparation_contract_version: Option<i32>,
    pub supports_assignment_commands: Option<bool>,
    pub supports_deferred_repositories: Option<bool>,
    pub supports_agent_hooks: Option<bool>,
    pub supports_deferred_agent_hooks: Option<bool>,
}

#[derive(cynic::QueryFragment)]
#[cynic(
    graphql_type = "RootMutation",
    variables = "PrewarmedSandboxConfigVariables"
)]
pub struct PrewarmedSandboxConfig {
    #[arguments(input: $input, requestContext: $request_context)]
    pub prewarmed_sandbox_config: PrewarmedSandboxConfigResult,
}

impl PrewarmedSandboxConfig {
    pub fn build_with_renewal(
        variables: PrewarmedSandboxConfigVariables,
        renewal: bool,
    ) -> Result<cynic::Operation<Self, PrewarmedSandboxConfigVariables>, cynic::OperationBuildError>
    {
        let instances = variables.input.supports_code_forge_instances == Some(true);
        let credential_proxy = variables.input.supports_credential_proxy == Some(true);
        let mut builder = cynic::OperationBuilder::mutation().with_variables(variables);
        if renewal {
            builder = builder.with_feature_enabled("standby_renewal");
        }
        if instances {
            builder = builder.with_feature_enabled("code_forge_instances");
        }
        if credential_proxy {
            builder = builder.with_feature_enabled("credential_proxy");
        }
        builder.build()
    }
}

crate::client::define_operation! {
    prewarmed_sandbox_config(PrewarmedSandboxConfigVariables) -> PrewarmedSandboxConfig;
}

#[derive(cynic::InlineFragments)]
pub enum PrewarmedSandboxConfigResult {
    PrewarmedSandboxConfiguration(Box<PrewarmedSandboxConfiguration>),
    UserFacingError(UserFacingError),
    #[cynic(fallback)]
    Unknown,
}

#[derive(cynic::QueryFragment)]
pub struct PrewarmedSandboxConfiguration {
    #[cynic(feature = "standby_renewal")]
    pub standby_credential_renewal_contract_version: Option<i32>,
    #[cynic(feature = "standby_renewal")]
    pub standby_assignment_margin_seconds: Option<i32>,
    pub sandbox_id: cynic::Id,
    pub fingerprint: String,
    pub preparation_kind: String,
    pub runner_preparation_contract_version: Option<i32>,
    pub spec: PrewarmedSandboxSpec,
    pub environment_variables: Vec<PrewarmedSandboxVariable>,
    pub github_credential_mode: GitHubCredentialMode,
    pub git_credentials: Vec<RestrictedTaskGitCredential>,
    pub managed_secrets: Vec<TaskSecretEntry>,
    #[cynic(feature = "credential_proxy")]
    pub credential_proxy_required: Option<bool>,
    pub expires_at: Time,
}

#[derive(cynic::QueryFragment)]
pub struct PrewarmedSandboxSpec {
    pub harness: String,
    pub repositories: Vec<ExecutionRepository>,
    pub deferred_repositories: Vec<SourceRepo>,
    pub setup_commands: Vec<String>,
    pub mcp_servers_json: String,
    pub skills: Vec<String>,
    pub factory_skill_dirs: Vec<String>,
    pub computer_use_enabled: bool,
    pub providers: Option<CloudProviderClientConfigs>,
}

#[derive(cynic::QueryFragment)]
pub struct PrewarmedSandboxVariable {
    pub name: String,
    pub value: String,
}

#[cfg(test)]
#[path = "prewarmed_sandbox_config_tests.rs"]
mod tests;
