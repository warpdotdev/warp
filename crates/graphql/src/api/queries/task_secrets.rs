use warp_graphql_schema::schema;

use crate::error::UserFacingError;
use crate::request_context::RequestContext;

/// A GraphQL query to fetch secrets for a specific task.
///
/// This query is used by Agent Mode tasks to retrieve secrets that have been made available
/// to them via a short-lived workload token.
#[derive(cynic::QueryFragment, Debug)]
#[cynic(graphql_type = "RootQuery", variables = "TaskSecretsVariables")]
pub struct TaskSecrets {
    #[arguments(input: $input, requestContext: $request_context)]
    pub task_secrets: TaskSecretsResult,
}

crate::client::define_operation! {
    task_secrets(TaskSecretsVariables) -> TaskSecrets;
}

#[derive(cynic::QueryVariables, Debug)]
pub struct TaskSecretsVariables {
    pub input: TaskSecretsInput,
    pub request_context: RequestContext,
}

#[derive(cynic::InputObject, Debug)]
pub struct TaskSecretsInput {
    pub task_id: cynic::Id,
    pub workload_token: String,
    pub include_gateway: Option<bool>,
}

#[derive(cynic::InlineFragments, Debug)]
pub enum TaskSecretsResult {
    TaskSecretsOutput(TaskSecretsOutput),
    UserFacingError(UserFacingError),
    #[cynic(fallback)]
    Unknown,
}

#[derive(cynic::QueryFragment, Debug)]
pub struct TaskSecretsOutput {
    pub secrets: Vec<TaskSecretEntry>,
    pub gateway: Option<TaskGatewayConfiguration>,
}

#[derive(cynic::QueryFragment, Debug)]
pub struct TaskSecretEntry {
    pub name: String,
    pub value: ManagedSecretValue,
}

#[derive(cynic::InlineFragments, Debug)]
pub enum ManagedSecretValue {
    ManagedSecretRawValue(ManagedSecretRawValue),
    ManagedSecretAnthropicApiKeyValue(ManagedSecretAnthropicApiKeyValue),
    ManagedSecretAnthropicBedrockAccessKeyValue(ManagedSecretAnthropicBedrockAccessKeyValue),
    ManagedSecretAnthropicBedrockApiKeyValue(ManagedSecretAnthropicBedrockApiKeyValue),
    ManagedSecretOpenAiApiKeyValue(ManagedSecretOpenAiApiKeyValue),
    ManagedSecretLlmProviderApiKeyValue(ManagedSecretLlmProviderApiKeyValue),
    #[cynic(fallback)]
    Unknown,
}

#[derive(cynic::QueryFragment, Debug)]
pub struct ManagedSecretRawValue {
    pub value: String,
}

#[derive(cynic::QueryFragment, Debug)]
pub struct ManagedSecretAnthropicApiKeyValue {
    pub api_key: String,
}

#[derive(cynic::QueryFragment, Debug)]
pub struct ManagedSecretAnthropicBedrockAccessKeyValue {
    pub aws_access_key_id: String,
    pub aws_secret_access_key: String,
    /// Optional session token. Only set for temporary/STS credentials.
    pub aws_session_token: Option<String>,
    pub aws_region: String,
}

#[derive(cynic::QueryFragment, Debug)]
pub struct ManagedSecretAnthropicBedrockApiKeyValue {
    pub aws_bearer_token_bedrock: String,
    pub aws_region: String,
}

#[derive(cynic::QueryFragment, Debug)]
pub struct ManagedSecretOpenAiApiKeyValue {
    pub api_key: String,
    /// Optional base URL for regional endpoints.
    pub base_url: Option<String>,
}

#[derive(cynic::QueryFragment)]
pub struct ManagedSecretLlmProviderApiKeyValue {
    pub provider_id: String,
    pub api_key: String,
    pub base_url: Option<String>,
}

impl std::fmt::Debug for ManagedSecretLlmProviderApiKeyValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ManagedSecretLlmProviderApiKeyValue")
            .finish_non_exhaustive()
    }
}

#[derive(cynic::QueryFragment)]
pub struct TaskGatewayConfiguration {
    pub reasoning_effort: Option<String>,
    pub version: i32,
    pub model_id: String,
    pub protocol: String,
    pub base_url: String,
    pub model: String,
    pub credential: TaskGatewayCredential,
    pub model_configuration: Option<TaskGatewayModelConfiguration>,
}
impl std::fmt::Debug for TaskGatewayConfiguration {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TaskGatewayConfiguration([redacted])")
    }
}
#[derive(cynic::QueryFragment)]
pub struct TaskGatewayCredential {
    #[cynic(rename = "type")]
    pub credential_type: String,
    pub api_key: String,
}

#[derive(cynic::QueryFragment)]
pub struct TaskGatewayModelConfiguration {
    pub context_window: i32,
    pub max_output_tokens: i32,
    pub vision: bool,
}
