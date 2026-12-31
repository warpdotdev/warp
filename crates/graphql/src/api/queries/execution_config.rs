use warp_graphql_schema::schema;

use super::task_attachments::{TaskAttachment, TaskInput};
use super::task_secrets::{TaskSecretsInput, TaskSecretsResult};
use crate::ai::AgentHarness;
use crate::error::UserFacingError;
use crate::request_context::RequestContext;

#[derive(cynic::QueryVariables, Debug)]
pub struct ExecutionBootstrapVariables {
    pub execution_id: cynic::Id,
    pub supports_assignment_commands: bool,
    pub supports_deferred_repositories: bool,
    pub supports_session_agent_messages: bool,
    pub supports_session_lifecycle_events: bool,
    pub supports_code_forge_instances: bool,
    pub supports_execution_features: bool,
    pub capabilities: Option<Vec<String>>,
    pub secrets_input: TaskSecretsInput,
    pub task_input: TaskInput,
    pub request_context: RequestContext,
}

#[derive(cynic::QueryFragment, Debug)]
#[cynic(graphql_type = "RootQuery", variables = "ExecutionBootstrapVariables")]
pub struct ExecutionBootstrap {
    #[arguments(input: $secrets_input, requestContext: $request_context)]
    pub task_secrets: TaskSecretsResult,
    #[arguments(input: $task_input, requestContext: $request_context)]
    pub task: BootstrapTaskResult,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SkillReferenceSupport {
    None,
    Imports,
    AnonymousPublic,
}

impl ExecutionBootstrap {
    pub fn build_with_capabilities(
        variables: ExecutionBootstrapVariables,
        skill_references: SkillReferenceSupport,
    ) -> Result<cynic::Operation<Self, ExecutionBootstrapVariables>, cynic::OperationBuildError>
    {
        let supports_assignment_commands = variables.supports_assignment_commands;
        let supports_deferred_repositories = variables.supports_deferred_repositories;
        let supports_session_agent_messages = variables.supports_session_agent_messages;
        let supports_session_lifecycle_events = variables.supports_session_lifecycle_events;
        let supports_code_forge_instances = variables.supports_code_forge_instances;
        let supports_execution_features = variables.supports_execution_features;
        let mut builder = cynic::OperationBuilder::query().with_variables(variables);
        builder = if supports_code_forge_instances {
            let builder = builder.with_feature_enabled("code_forge_instances");
            if supports_execution_features {
                builder.with_feature_enabled("execution_features")
            } else {
                builder.with_feature_enabled("code_forge_instances_without_features")
            }
        } else {
            builder.with_feature_enabled("legacy_forge_instances")
        };
        if supports_assignment_commands {
            builder = builder.with_feature_enabled("assignment_commands");
        }
        if supports_deferred_repositories {
            builder = builder.with_feature_enabled("deferred_repositories");
        }
        if supports_session_agent_messages {
            builder = builder.with_feature_enabled("session_agent_messages");
        }
        if supports_session_lifecycle_events {
            builder = builder.with_feature_enabled("session_lifecycle_events");
        }
        if skill_references != SkillReferenceSupport::None {
            builder = builder.with_feature_enabled("factory_skill_references");
        }
        if skill_references == SkillReferenceSupport::AnonymousPublic {
            builder = builder.with_feature_enabled("anonymous_public");
        }
        builder.build()
    }
}

crate::client::define_operation! {
    execution_bootstrap(ExecutionBootstrapVariables) -> ExecutionBootstrap;
}

#[derive(cynic::InlineFragments, Debug)]
#[cynic(graphql_type = "TaskResult", variables = "ExecutionBootstrapVariables")]
pub enum BootstrapTaskResult {
    TaskOutput(Box<BootstrapTaskOutput>),
    UserFacingError(UserFacingError),
    #[cynic(fallback)]
    Unknown,
}

#[derive(cynic::QueryFragment, Debug)]
#[cynic(graphql_type = "TaskOutput", variables = "ExecutionBootstrapVariables")]
pub struct BootstrapTaskOutput {
    pub task: BootstrapTask,
}

#[derive(cynic::QueryFragment, Debug)]
#[cynic(graphql_type = "Task", variables = "ExecutionBootstrapVariables")]
pub struct BootstrapTask {
    #[cynic(feature = "legacy_forge_instances")]
    #[arguments(executionId: $execution_id, supportsAssignmentCommands: $supports_assignment_commands, supportsDeferredRepositories: $supports_deferred_repositories, supportsAgentHooks: true, supportsDeferredAgentHooks: $supports_deferred_repositories, supportsSessionAgentMessages: $supports_session_agent_messages, supportsSessionLifecycleEvents: $supports_session_lifecycle_events)]
    pub execution_config: Option<ExecutionConfiguration>,
    #[cynic(
        alias,
        rename = "executionConfig",
        feature = "code_forge_instances_without_features"
    )]
    #[arguments(executionId: $execution_id, supportsAssignmentCommands: $supports_assignment_commands, supportsDeferredRepositories: $supports_deferred_repositories, supportsAgentHooks: true, supportsDeferredAgentHooks: $supports_deferred_repositories, supportsSessionAgentMessages: $supports_session_agent_messages, supportsSessionLifecycleEvents: $supports_session_lifecycle_events, supportsCodeForgeInstances: true)]
    pub qualified_execution_config: Option<ExecutionConfiguration>,
    #[cynic(alias, rename = "executionConfig", feature = "execution_features")]
    #[arguments(executionId: $execution_id, supportsAssignmentCommands: $supports_assignment_commands, supportsDeferredRepositories: $supports_deferred_repositories, supportsAgentHooks: true, supportsDeferredAgentHooks: $supports_deferred_repositories, supportsSessionAgentMessages: $supports_session_agent_messages, supportsSessionLifecycleEvents: $supports_session_lifecycle_events, supportsCodeForgeInstances: true, capabilities: $capabilities)]
    pub feature_execution_config: Option<ExecutionConfiguration>,
    pub attachments: Vec<TaskAttachment>,
}

#[derive(cynic::QueryFragment, Debug)]
pub struct ExecutionConfiguration {
    #[cynic(feature = "session_agent_messages")]
    pub session_agent_messages: Option<bool>,
    #[cynic(feature = "session_lifecycle_events")]
    pub session_lifecycle_events: Option<bool>,
    #[cynic(feature = "execution_features")]
    pub enabled_features: Option<Vec<String>>,
    pub task_id: cynic::Id,
    pub execution_id: cynic::Id,
    pub conversation_id: Option<cynic::Id>,
    pub parent_run_id: Option<cynic::Id>,
    pub team_id: Option<cynic::Id>,
    pub harness: AgentHarness,
    pub model_id: Option<String>,
    pub reasoning_level: Option<String>,
    pub profile_id: Option<cynic::Id>,
    pub mcp_servers_json: String,
    pub skills: Vec<ExecutionSkillSpec>,
    pub factory_skill_dirs: Vec<String>,
    #[cynic(feature = "factory_skill_references")]
    pub factory_skill_references: Option<Vec<FactoryImportedSkillReference>>,
    pub factory_branch: Option<FactoryBranchExecutionConfig>,
    pub computer_use_enabled: bool,
    pub computer_use_model_id: Option<String>,
    pub inference_providers: Option<InferenceProviderClientConfigs>,
    pub repositories: Vec<ExecutionRepository>,
    #[cynic(feature = "deferred_repositories")]
    pub deferred_repositories: Option<Vec<ExecutionRepository>>,
    pub setup_commands: Vec<String>,
    #[cynic(feature = "assignment_commands")]
    pub assignment_commands: Option<Vec<String>>,
    pub providers: Option<CloudProviderClientConfigs>,
    pub session_sharing_acls: Vec<SessionSharingAclSpec>,
    pub skip_initial_turn: bool,
    pub idle_on_complete_seconds: Option<i32>,
    pub idle_on_fail_seconds: Option<i32>,
    pub snapshot_disabled: bool,
    pub agent_hook_sources: Vec<AgentHookSource>,
}

#[derive(cynic::Enum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentHookFormat {
    #[cynic(rename = "CURSOR")]
    Cursor,
    #[cynic(fallback)]
    Unknown,
}

#[derive(cynic::Enum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentHookLevel {
    #[cynic(rename = "FACTORY")]
    Factory,
    #[cynic(rename = "AGENT")]
    Agent,
    #[cynic(fallback)]
    Unknown,
}

#[derive(cynic::Enum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentHookOnAsk {
    #[cynic(rename = "DENY")]
    Deny,
    #[cynic(rename = "FAIL_RUN")]
    FailRun,
    #[cynic(fallback)]
    Unknown,
}

#[derive(cynic::QueryFragment, Clone, Debug)]
pub struct AgentHookRepository {
    pub forge: CodeForge,
    pub owner: String,
    pub name: String,
}

#[derive(cynic::QueryFragment, Clone, Debug)]
pub struct AgentHookSource {
    pub format: AgentHookFormat,
    pub repository: Option<AgentHookRepository>,
    pub path: String,
    pub level: AgentHookLevel,
    pub strict: bool,
    pub on_ask: AgentHookOnAsk,
    pub allow_deferred: bool,
}

#[derive(cynic::QueryFragment, Debug)]
pub struct ExecutionSkillSpec {
    pub spec: String,
}

#[derive(cynic::QueryFragment, Clone, Debug)]
pub struct FactoryBranchExecutionConfig {
    pub source_sha: String,
}

#[derive(cynic::QueryFragment, Clone, Debug)]
pub struct FactoryImportedSkillReference {
    pub import_file: String,
    #[cynic(feature = "anonymous_public")]
    pub anonymous_public: Option<bool>,
    pub forge: CodeForge,
    pub owner: String,
    pub repo: String,
    pub commit_sha: String,
    pub requested_ref: Option<String>,
    pub include: Vec<FactorySkillSelector>,
    pub exclude: Vec<FactorySkillSelector>,
}

#[derive(cynic::QueryFragment, Clone, Debug)]
pub struct FactorySkillSelector {
    pub kind: FactorySkillSelectorKind,
    pub value: String,
    pub label: String,
}

#[derive(cynic::Enum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum FactorySkillSelectorKind {
    #[cynic(rename = "PATH")]
    Path,
    #[cynic(rename = "PATH_GLOB")]
    PathGlob,
    #[cynic(fallback)]
    Unknown,
}

#[derive(cynic::Enum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodeForge {
    #[cynic(rename = "GITHUB")]
    GitHub,
    #[cynic(rename = "GITLAB")]
    GitLab,
    #[cynic(rename = "AZURE_DEVOPS")]
    AzureDevOps,
    #[cynic(fallback)]
    Unknown,
}

#[derive(cynic::Enum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExecutionRepositoryRefType {
    #[cynic(rename = "COMMIT_SHA")]
    CommitSha,
    #[cynic(rename = "BRANCH")]
    Branch,
    #[cynic(fallback)]
    Unknown,
}

#[derive(cynic::QueryFragment, Clone, Debug)]
pub struct ExecutionRepositoryRef {
    #[cynic(rename = "type")]
    pub type_: ExecutionRepositoryRefType,
    pub value: String,
}

#[derive(cynic::QueryFragment, Clone, Debug)]
pub struct SourceRepo {
    pub code_forge: CodeForge,
    #[cynic(feature = "code_forge_instances")]
    pub git_host: Option<String>,
    #[cynic(feature = "code_forge_instances")]
    pub code_forge_instance_uid: Option<cynic::Id>,
    pub owner: String,
    pub repo: String,
}

#[derive(cynic::QueryFragment, Clone, Debug)]
pub struct ExecutionRepository {
    pub forge: CodeForge,
    #[cynic(feature = "code_forge_instances")]
    pub git_host: Option<String>,
    #[cynic(feature = "code_forge_instances")]
    pub code_forge_instance_uid: Option<cynic::Id>,
    pub owner: String,
    pub name: String,
    #[cynic(rename = "ref")]
    pub ref_: Option<ExecutionRepositoryRef>,
    pub clone_from: Option<SourceRepo>,
    pub preserve_origin: bool,
    #[cynic(feature = "deferred_repositories")]
    pub expected_sha: Option<String>,
}

#[derive(cynic::QueryFragment, Clone, Debug)]
pub struct CloudProviderClientConfigs {
    pub gcp: Option<GcpCloudProviderClientConfig>,
    pub aws: Option<AwsCloudProviderClientConfig>,
}

#[derive(cynic::QueryFragment, Clone, Debug)]
#[cynic(graphql_type = "GCPCloudProviderClientConfig")]
pub struct GcpCloudProviderClientConfig {
    pub project_number: String,
    pub pool_id: String,
    pub provider_id: String,
    pub service_account_email: Option<String>,
}

#[derive(cynic::QueryFragment, Clone, Debug)]
#[cynic(graphql_type = "AWSCloudProviderClientConfig")]
pub struct AwsCloudProviderClientConfig {
    pub role_arn: String,
}

#[derive(cynic::QueryFragment, Debug)]
pub struct InferenceProviderClientConfigs {
    pub aws_bedrock: Option<AwsBedrockInferenceClientConfig>,
    pub google_vertex: Option<GoogleVertexInferenceClientConfig>,
}

#[derive(cynic::QueryFragment, Debug)]
#[cynic(graphql_type = "AWSBedrockInferenceClientConfig")]
pub struct AwsBedrockInferenceClientConfig {
    pub role_arn: String,
    pub region: Option<String>,
}

#[derive(cynic::QueryFragment, Clone, Debug)]
#[cynic(graphql_type = "GoogleVertexInferenceClientConfig")]
pub struct GoogleVertexInferenceClientConfig {
    pub project_id: String,
    pub location: String,
    pub project_number: String,
    pub pool_id: String,
    pub provider_id: String,
    pub service_account_email: Option<String>,
}

#[derive(cynic::Enum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionSharingSubjectType {
    #[cynic(rename = "TEAM")]
    Team,
    #[cynic(rename = "USER_EMAIL")]
    UserEmail,
    #[cynic(rename = "PUBLIC")]
    Public,
    #[cynic(fallback)]
    Unknown,
}

#[derive(cynic::Enum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionSharingAccessLevel {
    #[cynic(rename = "VIEW")]
    View,
    #[cynic(rename = "EDIT")]
    Edit,
    #[cynic(fallback)]
    Unknown,
}

#[derive(cynic::QueryFragment, Debug, Clone)]
pub struct SessionSharingAclSpec {
    pub subject_type: SessionSharingSubjectType,
    pub email: Option<String>,
    pub access: SessionSharingAccessLevel,
}

#[cfg(test)]
#[path = "execution_config_tests.rs"]
mod tests;
