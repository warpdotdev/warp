use std::fmt;

use serde::Serialize;
use warp_graphql::managed_secrets::ManagedSecretType;

/// Maximum length in bytes of a `KEY=VALUE` env string, one less than Linux's `MAX_ARG_STRLEN`
/// (128 KiB). The kernel stores each env string NUL-terminated, so the `KEY=VALUE` content must
/// be strictly shorter than `MAX_ARG_STRLEN` to leave room for the trailing `\0`.
pub(crate) const MAX_SECRET_FIELD_BYTES: usize = 128 * 1024 - 1;

pub(crate) const ENV_VAR_ANTHROPIC_API_KEY: &str = "ANTHROPIC_API_KEY";
pub(crate) const ENV_VAR_AWS_BEARER_TOKEN_BEDROCK: &str = "AWS_BEARER_TOKEN_BEDROCK";
pub(crate) const ENV_VAR_AWS_REGION: &str = "AWS_REGION";
pub(crate) const ENV_VAR_AWS_ACCESS_KEY_ID: &str = "AWS_ACCESS_KEY_ID";
pub(crate) const ENV_VAR_AWS_SECRET_ACCESS_KEY: &str = "AWS_SECRET_ACCESS_KEY";
pub(crate) const ENV_VAR_AWS_SESSION_TOKEN: &str = "AWS_SESSION_TOKEN";
pub(crate) const ENV_VAR_OPENAI_API_KEY: &str = "OPENAI_API_KEY";

#[derive(Clone, Serialize)]
#[serde(untagged)]
pub enum ManagedSecretValue {
    RawValue {
        value: String,
    },
    AnthropicApiKey {
        api_key: String,
    },
    AnthropicBedrockAccessKey {
        aws_access_key_id: String,
        aws_secret_access_key: String,
        /// Optional AWS session token. Only required for temporary/STS credentials;
        /// persistent IAM access keys do not need one. When `None`, the field is
        /// omitted from the serialized JSON payload sent to the server.
        #[serde(skip_serializing_if = "Option::is_none")]
        aws_session_token: Option<String>,
        aws_region: String,
    },
    AnthropicBedrockApiKey {
        aws_bearer_token_bedrock: String,
        aws_region: String,
    },
    OpenaiApiKey {
        api_key: String,
        /// Optional base URL for the OpenAI API (e.g. regional endpoints).
        /// When absent, the harness uses the provider's default endpoint.
        #[serde(skip_serializing_if = "Option::is_none")]
        base_url: Option<String>,
    },
    LlmProviderApiKey {
        provider_id: String,
        api_key: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        base_url: Option<String>,
    },
    DockerRegistry {
        registry_host: String,
        username: String,
        password: String,
    },
    /// An AWS ECR credential backed by an IAM role. Unlike `DockerRegistry`, no password is
    /// ever stored: the server assumes the role and mints a fresh one at dispatch time.
    AwsEcrCredential {
        registry_host: String,
        role_arn: String,
    },
    /// A bearer token that only an execution's credential proxy adds to matching HTTPS requests.
    /// It is never injected into the agent process.
    HttpBearer {
        host: String,
        allowed_methods: Vec<String>,
        path_prefixes: Vec<String>,
        bearer_token: String,
    },
    /// An HTTP bearer credential that the execution's credential proxy reads from the customer's
    /// HashiCorp Vault. Warp stores only the reference, never the value.
    HttpBearerVault {
        host: String,
        allowed_methods: Vec<String>,
        path_prefixes: Vec<String>,
        vault: VaultSecretReference,
    },
}

/// The location of a secret in a HashiCorp Vault that the credential proxy logs in to with the
/// run's Warp-signed identity token.
#[derive(Clone, Debug, Serialize)]
pub struct VaultSecretReference {
    /// The Vault origin, for example `https://vault.example.com:8200`.
    pub address: String,
    /// The Vault Enterprise or HCP Vault namespace.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    /// The mount path of the JWT auth method.
    pub auth_mount: String,
    /// The JWT auth role.
    pub role: String,
    /// The API path after `/v1/`, for example `secret/data/github`.
    pub secret_path: String,
    /// The key of the bearer value in the secret's data.
    pub field: String,
}

impl ManagedSecretValue {
    pub fn raw_value(s: impl Into<String>) -> Self {
        Self::RawValue { value: s.into() }
    }

    pub fn anthropic_api_key(s: impl Into<String>) -> Self {
        Self::AnthropicApiKey { api_key: s.into() }
    }

    /// Construct an Anthropic Bedrock access key secret from IAM credentials and AWS region.
    ///
    /// `session_token` is optional and may be `None` for persistent IAM credentials
    /// that do not require a session token.
    pub fn anthropic_bedrock_access_key(
        access_key_id: impl Into<String>,
        secret_access_key: impl Into<String>,
        session_token: Option<String>,
        region: impl Into<String>,
    ) -> Self {
        Self::AnthropicBedrockAccessKey {
            aws_access_key_id: access_key_id.into(),
            aws_secret_access_key: secret_access_key.into(),
            aws_session_token: session_token,
            aws_region: region.into(),
        }
    }

    /// Construct an Anthropic Bedrock API key secret from a bearer token and AWS region.
    pub fn anthropic_bedrock_api_key(token: impl Into<String>, region: impl Into<String>) -> Self {
        Self::AnthropicBedrockApiKey {
            aws_bearer_token_bedrock: token.into(),
            aws_region: region.into(),
        }
    }

    /// Construct an OpenAI API key secret value with an optional base URL.
    pub fn openai_api_key(api_key: impl Into<String>, base_url: Option<String>) -> Self {
        Self::OpenaiApiKey {
            api_key: api_key.into(),
            base_url,
        }
    }

    pub fn llm_provider_api_key(
        provider_id: impl Into<String>,
        api_key: impl Into<String>,
        base_url: Option<String>,
    ) -> Self {
        Self::LlmProviderApiKey {
            provider_id: provider_id.into(),
            api_key: api_key.into(),
            base_url,
        }
    }

    /// Construct a private image credential secret value.
    pub fn docker_registry(
        registry_host: impl Into<String>,
        username: impl Into<String>,
        password: impl Into<String>,
    ) -> Self {
        Self::DockerRegistry {
            registry_host: registry_host.into(),
            username: username.into(),
            password: password.into(),
        }
    }

    /// Construct an AWS ECR credential secret value from a registry host and IAM role ARN.
    pub fn aws_ecr_credential(
        registry_host: impl Into<String>,
        role_arn: impl Into<String>,
    ) -> Self {
        Self::AwsEcrCredential {
            registry_host: registry_host.into(),
            role_arn: role_arn.into(),
        }
    }

    /// Construct a proxy-only HTTP bearer credential scoped to `host`, the request methods, and
    /// the URL path prefixes.
    pub fn http_bearer(
        host: impl Into<String>,
        allowed_methods: Vec<String>,
        path_prefixes: Vec<String>,
        bearer_token: impl Into<String>,
    ) -> Self {
        Self::HttpBearer {
            host: host.into(),
            allowed_methods,
            path_prefixes,
            bearer_token: bearer_token.into(),
        }
    }

    /// Construct a proxy-only HTTP bearer credential whose value the proxy reads from Vault.
    pub fn http_bearer_vault(
        host: impl Into<String>,
        allowed_methods: Vec<String>,
        path_prefixes: Vec<String>,
        vault: VaultSecretReference,
    ) -> Self {
        Self::HttpBearerVault {
            host: host.into(),
            allowed_methods,
            path_prefixes,
            vault,
        }
    }

    /// Returns an error if any env var produced by this secret would exceed [`MAX_SECRET_FIELD_BYTES`] bytes.
    pub fn validate_field_sizes(&self, name: &str) -> anyhow::Result<()> {
        let check = |env_key: &str, value: &str| -> anyhow::Result<()> {
            // Guard against a pathologically long key name causing usize underflow below.
            if env_key.len() + 1 >= MAX_SECRET_FIELD_BYTES {
                anyhow::bail!(
                    "Secret name is too long ({} bytes) to be used as an environment variable \
                     name; the maximum is {} bytes.",
                    env_key.len(),
                    MAX_SECRET_FIELD_BYTES - 2,
                );
            }
            let max_value_len = MAX_SECRET_FIELD_BYTES - env_key.len() - 1 /* '=' */;
            if value.len() > max_value_len {
                anyhow::bail!(
                    "Secret '{env_key}' value is too large to inject as an environment variable \
                     ({} bytes); the maximum is {max_value_len} bytes. Use a shorter value.",
                    value.len()
                );
            }
            Ok(())
        };

        match self {
            ManagedSecretValue::RawValue { value } => check(name, value),
            ManagedSecretValue::AnthropicApiKey { api_key } => {
                check(ENV_VAR_ANTHROPIC_API_KEY, api_key)
            }
            ManagedSecretValue::AnthropicBedrockApiKey {
                aws_bearer_token_bedrock,
                aws_region,
            } => {
                check(ENV_VAR_AWS_BEARER_TOKEN_BEDROCK, aws_bearer_token_bedrock)?;
                check(ENV_VAR_AWS_REGION, aws_region)
            }
            ManagedSecretValue::AnthropicBedrockAccessKey {
                aws_access_key_id,
                aws_secret_access_key,
                aws_session_token,
                aws_region,
            } => {
                check(ENV_VAR_AWS_ACCESS_KEY_ID, aws_access_key_id)?;
                check(ENV_VAR_AWS_SECRET_ACCESS_KEY, aws_secret_access_key)?;
                if let Some(token) = aws_session_token {
                    check(ENV_VAR_AWS_SESSION_TOKEN, token)?;
                }
                check(ENV_VAR_AWS_REGION, aws_region)
            }
            ManagedSecretValue::OpenaiApiKey { api_key, .. } => {
                // base_url goes to a config file, not an env var argument.
                check(ENV_VAR_OPENAI_API_KEY, api_key)
            }
            ManagedSecretValue::LlmProviderApiKey {
                provider_id,
                api_key,
                ..
            } => match provider_id.as_str() {
                "anthropic" => check(ENV_VAR_ANTHROPIC_API_KEY, api_key),
                "openai" => check(ENV_VAR_OPENAI_API_KEY, api_key),
                // Other providers' keys are written to a credentials file, not the environment.
                _ => Ok(()),
            },
            ManagedSecretValue::DockerRegistry { .. } => {
                // Never injected as an environment variable - it authenticates an image
                // pull, not the agent process - so the MAX_ARG_STRLEN concern this
                // function exists for does not apply.
                Ok(())
            }
            ManagedSecretValue::AwsEcrCredential { .. } => {
                // Same reasoning as DockerRegistry: never injected, and neither field would
                // need size validation even if it were, since neither is a password.
                Ok(())
            }
            // Only the execution's credential proxy receives this value; the server validates it.
            ManagedSecretValue::HttpBearer { .. } | ManagedSecretValue::HttpBearerVault { .. } => {
                Ok(())
            }
        }
    }

    pub fn secret_type(&self) -> ManagedSecretType {
        match self {
            ManagedSecretValue::RawValue { .. } => ManagedSecretType::RawValue,
            ManagedSecretValue::AnthropicApiKey { .. } => ManagedSecretType::AnthropicApiKey,
            ManagedSecretValue::AnthropicBedrockAccessKey { .. } => {
                ManagedSecretType::AnthropicBedrockAccessKey
            }
            ManagedSecretValue::AnthropicBedrockApiKey { .. } => {
                ManagedSecretType::AnthropicBedrockApiKey
            }
            ManagedSecretValue::OpenaiApiKey { .. } => ManagedSecretType::OpenaiApiKey,
            ManagedSecretValue::LlmProviderApiKey { .. } => ManagedSecretType::LlmProviderApiKey,
            ManagedSecretValue::DockerRegistry { .. } => ManagedSecretType::DockerRegistry,
            ManagedSecretValue::AwsEcrCredential { .. } => ManagedSecretType::AwsEcrCredential,
            ManagedSecretValue::HttpBearer { .. } | ManagedSecretValue::HttpBearerVault { .. } => {
                ManagedSecretType::HttpBearer
            }
        }
    }
}

impl fmt::Debug for ManagedSecretValue {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            ManagedSecretValue::RawValue { .. } => f
                .debug_struct("ManagedSecret::RawValue")
                .finish_non_exhaustive(),
            ManagedSecretValue::AnthropicApiKey { .. } => f
                .debug_struct("ManagedSecret::AnthropicApiKey")
                .finish_non_exhaustive(),
            ManagedSecretValue::AnthropicBedrockAccessKey { .. } => f
                .debug_struct("ManagedSecret::AnthropicBedrockAccessKey")
                .finish_non_exhaustive(),
            ManagedSecretValue::AnthropicBedrockApiKey { .. } => f
                .debug_struct("ManagedSecret::AnthropicBedrockApiKey")
                .finish_non_exhaustive(),
            ManagedSecretValue::OpenaiApiKey { .. } => f
                .debug_struct("ManagedSecret::OpenaiApiKey")
                .finish_non_exhaustive(),
            ManagedSecretValue::LlmProviderApiKey { .. } => f
                .debug_struct("ManagedSecret::LlmProviderApiKey")
                .finish_non_exhaustive(),
            ManagedSecretValue::DockerRegistry { .. } => f
                .debug_struct("ManagedSecret::DockerRegistry")
                .finish_non_exhaustive(),
            ManagedSecretValue::AwsEcrCredential { .. } => f
                .debug_struct("ManagedSecret::AwsEcrCredential")
                .finish_non_exhaustive(),
            ManagedSecretValue::HttpBearer { .. } => f
                .debug_struct("ManagedSecret::HttpBearer")
                .finish_non_exhaustive(),
            ManagedSecretValue::HttpBearerVault { .. } => f
                .debug_struct("ManagedSecret::HttpBearerVault")
                .finish_non_exhaustive(),
        }
    }
}

#[cfg(test)]
#[path = "secret_value_tests.rs"]
mod tests;
