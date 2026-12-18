use warp_graphql_schema::schema;

use crate::object::Space;
use crate::scalars::Time;

#[derive(cynic::Enum, Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ManagedSecretType {
    AnthropicApiKey,
    AnthropicBedrockAccessKey,
    AnthropicBedrockApiKey,
    AwsEcrCredential,
    DockerRegistry,
    Dotenvx,
    IntegrationAppCredential,
    OpenaiApiKey,
    LlmProviderApiKey,
    RawValue,
    /// Absorbs types added by newer servers so one unfamiliar secret doesn't fail a whole list
    /// response. cynic refuses to serialize it, so it can't be sent back.
    #[cynic(fallback)]
    Unknown,
}

impl ManagedSecretType {
    /// The identifier for this secret type as used in the client-side upload envelope.
    pub fn envelope_name(&self) -> &str {
        match self {
            ManagedSecretType::AnthropicApiKey => "anthropic_api_key",
            ManagedSecretType::AnthropicBedrockAccessKey => "anthropic_bedrock_access_key",
            ManagedSecretType::AnthropicBedrockApiKey => "anthropic_bedrock_api_key",
            ManagedSecretType::AwsEcrCredential => "aws_ecr_credential",
            ManagedSecretType::DockerRegistry => "docker_registry",
            ManagedSecretType::Dotenvx => "dotenvx",
            ManagedSecretType::IntegrationAppCredential => "integration_app_credential",
            ManagedSecretType::OpenaiApiKey => "openai_api_key",
            ManagedSecretType::LlmProviderApiKey => "llm_provider_api_key",
            ManagedSecretType::RawValue => "raw_value",
            // No secret value maps to this type, so nothing is ever encrypted under it.
            ManagedSecretType::Unknown => "unknown",
        }
    }
}

#[derive(cynic::QueryFragment, Debug)]
pub struct ManagedSecretConfig {
    /// The base64-encoded public key.
    pub public_key: Option<String>,
}

#[derive(cynic::QueryFragment, Debug, Clone)]
pub struct ManagedSecret {
    pub name: String,
    pub description: Option<String>,
    pub provider_id: Option<String>,
    pub created_at: Time,
    pub updated_at: Time,
    // In our GraphQL schema, `Space` is essentially the output type equivalent of an `Owner`.
    // Most Warp Drive code converts `Space` to `Owner`, but we don't have that conversion layer
    // for secrets.
    pub owner: Space,
    #[cynic(rename = "type")]
    pub type_: ManagedSecretType,
}
