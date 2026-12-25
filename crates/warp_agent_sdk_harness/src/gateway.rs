use std::collections::HashMap;
use std::ffi::OsString;

use anyhow::{Result, bail, ensure};
use serde::Deserialize;

pub struct GatewayLaunchConfig {
    pub model: String,
    pub env: HashMap<OsString, OsString>,
}

#[derive(Clone, Copy, Deserialize)]
pub enum GatewayProtocol {
    #[serde(rename = "ANTHROPIC_MESSAGES")]
    AnthropicMessages,
    #[serde(rename = "OPENAI_RESPONSES")]
    OpenAiResponses,
    #[serde(rename = "OPENAI_CHAT_COMPLETIONS")]
    OpenAiChatCompletions,
}

#[derive(Clone, Deserialize)]
#[serde(tag = "type")]
pub enum GatewayCredential {
    #[serde(rename = "api_key", rename_all = "camelCase")]
    ApiKey { api_key: String },
}

/// A workload-authorized gateway selection. Intentionally excludes Debug to protect credentials.
#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedGateway {
    pub version: u32,
    pub model_id: uuid::Uuid,
    pub protocol: GatewayProtocol,
    pub base_url: String,
    pub model: String,
    pub reasoning_effort: Option<String>,
    pub credential: GatewayCredential,
}

impl ResolvedGateway {
    pub fn validate(&self) -> Result<()> {
        ensure!(!self.model_id.is_nil(), "Missing gateway model");
        ensure!(
            self.version == 1 && !self.model.is_empty(),
            "Unsupported gateway configuration"
        );
        ensure!(!self.api_key().is_empty(), "Gateway credential unavailable");
        self.base_url()?;
        Ok(())
    }

    pub fn api_key(&self) -> &str {
        match &self.credential {
            GatewayCredential::ApiKey { api_key } => api_key,
        }
    }

    pub fn base_url(&self) -> Result<String> {
        let mut url =
            url::Url::parse(&self.base_url).map_err(|_| anyhow::anyhow!("Invalid gateway URL"))?;
        if !matches!(url.scheme(), "http" | "https")
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            bail!("Invalid gateway URL");
        }
        let suffix = match self.protocol {
            GatewayProtocol::AnthropicMessages => "/messages",
            GatewayProtocol::OpenAiResponses => "/responses",
            GatewayProtocol::OpenAiChatCompletions => "/chat/completions",
        };
        let path = url.path().trim_end_matches('/').to_owned();
        let root = path.strip_suffix(suffix).unwrap_or(&path);
        let root = if matches!(self.protocol, GatewayProtocol::AnthropicMessages) {
            root.strip_suffix("/v1").unwrap_or(root)
        } else {
            root
        };
        url.set_path(root);
        Ok(url.to_string().trim_end_matches('/').to_owned())
    }
}

impl TryFrom<warp_graphql::queries::task_secrets::TaskGatewayConfiguration> for ResolvedGateway {
    type Error = anyhow::Error;
    fn try_from(
        value: warp_graphql::queries::task_secrets::TaskGatewayConfiguration,
    ) -> Result<Self> {
        ensure!(
            value.credential.credential_type == "api_key",
            "Unsupported gateway credential"
        );
        let protocol = match value.protocol.as_str() {
            "ANTHROPIC_MESSAGES" => GatewayProtocol::AnthropicMessages,
            "OPENAI_RESPONSES" => GatewayProtocol::OpenAiResponses,
            "OPENAI_CHAT_COMPLETIONS" => GatewayProtocol::OpenAiChatCompletions,
            _ => bail!("Unsupported gateway protocol"),
        };
        let result = Self {
            version: u32::try_from(value.version)?,
            model_id: value
                .model_id
                .parse()
                .map_err(|_| anyhow::anyhow!("Invalid gateway model"))?,
            protocol,
            base_url: value.base_url,
            model: value.model,
            reasoning_effort: value.reasoning_effort,
            credential: GatewayCredential::ApiKey {
                api_key: value.credential.api_key,
            },
        };
        result.validate()?;
        Ok(result)
    }
}
