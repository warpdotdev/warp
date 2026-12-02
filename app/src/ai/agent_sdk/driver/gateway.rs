use std::collections::HashMap;
use std::ffi::OsString;

use anyhow::{Result, anyhow, bail};
use serde::Deserialize;
use serde_json::json;
use warp_cli::agent::Harness;
use warp_managed_secrets::ManagedSecretValue;

use crate::ai::ambient_agents::task::HarnessModelConfig;

const CONFIG: &str = "WARP_GATEWAY_CONFIG";
const KEY: &str = "WARP_GATEWAY_API_KEY";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Gateway {
    version: u32,
    config_id: String,
    protocol: String,
    base_url: String,
    model: String,
    credential_ref: String,
}

pub(super) fn resolve(
    harness: Harness,
    secrets: &mut HashMap<String, ManagedSecretValue>,
    model_config: &mut Option<HarnessModelConfig>,
) -> Result<HashMap<OsString, OsString>> {
    let value = match secrets.remove(CONFIG) {
        None => return Ok(HashMap::new()),
        Some(ManagedSecretValue::RawValue { value }) => value,
        Some(_) => bail!("Invalid gateway metadata"),
    };
    let gateway: Gateway =
        serde_json::from_str(&value).map_err(|_| anyhow!("Invalid gateway metadata"))?;
    if gateway.version != 1
        || gateway.credential_ref != "credential"
        || gateway.config_id.is_empty()
        || gateway.model.is_empty()
    {
        bail!("Unsupported gateway configuration");
    }
    let Some(ManagedSecretValue::RawValue { value: key }) = secrets.remove(KEY) else {
        bail!("Gateway credential unavailable");
    };
    if key.is_empty() {
        bail!("Gateway credential unavailable");
    }
    let mut url = url::Url::parse(&gateway.base_url).map_err(|_| anyhow!("Invalid gateway URL"))?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        bail!("Invalid gateway URL");
    }
    let suffix = match gateway.protocol.as_str() {
        "ANTHROPIC_MESSAGES" => "/messages",
        "OPENAI_RESPONSES" => "/responses",
        "OPENAI_CHAT_COMPLETIONS" => "/chat/completions",
        _ => bail!("Unsupported gateway protocol"),
    };
    let path = url.path().trim_end_matches('/').to_owned();
    let root = path.strip_suffix(suffix).unwrap_or(&path);
    let root = if gateway.protocol == "ANTHROPIC_MESSAGES" {
        root.strip_suffix("/v1").unwrap_or(root)
    } else {
        root
    };
    url.set_path(root);
    let base_url = url.to_string().trim_end_matches('/').to_owned();
    let mut env = HashMap::new();
    let mut put = |name: &str, value: String| {
        env.insert(OsString::from(name), OsString::from(value));
    };
    let selected = match harness {
        Harness::Claude => {
            if gateway.protocol != "ANTHROPIC_MESSAGES" {
                bail!("Claude gateway requires the Messages protocol");
            }
            for name in [
                "ANTHROPIC_MODEL",
                "ANTHROPIC_DEFAULT_HAIKU_MODEL",
                "ANTHROPIC_DEFAULT_SONNET_MODEL",
                "ANTHROPIC_DEFAULT_OPUS_MODEL",
            ] {
                put(name, gateway.model.clone());
            }
            for name in [
                "ANTHROPIC_AUTH_TOKEN",
                "CLAUDE_CODE_OAUTH_TOKEN",
                "CLAUDE_CODE_USE_BEDROCK",
                "CLAUDE_CODE_USE_VERTEX",
                "CLAUDE_CODE_USE_FOUNDRY",
            ] {
                put(name, String::new());
            }
            put("ANTHROPIC_BASE_URL", base_url);
            put("ANTHROPIC_API_KEY", key);
            gateway.model
        }
        Harness::Codex => {
            if gateway.protocol != "OPENAI_RESPONSES" {
                bail!("Codex gateway requires the Responses protocol");
            }
            put(KEY, key);
            put("MODEL_PROVIDER", "warp-gateway".into());
            put("CODEX_CONFIG", json!({"model_provider":"warp-gateway", "model_providers":{"warp-gateway":{"name":"Team gateway", "base_url":base_url, "wire_api":"responses", "env_key":KEY}}, "model":gateway.model}).to_string());
            gateway.model
        }
        Harness::Pi => {
            let api = match gateway.protocol.as_str() {
                "ANTHROPIC_MESSAGES" => "anthropic-messages",
                "OPENAI_RESPONSES" => "openai-responses",
                "OPENAI_CHAT_COMPLETIONS" => "openai-completions",
                _ => bail!("Unsupported Pi gateway protocol"),
            };
            put(KEY, key);
            put("WARP_GATEWAY_MODELS", json!({"providers":{"warp-gateway":{"baseUrl":base_url,"api":api,"apiKey":format!("${KEY}"),"models":[{"id":gateway.model}]}}}).to_string());
            format!("warp-gateway/{}", gateway.model)
        }
        Harness::Oz | Harness::OpenCode | Harness::Gemini | Harness::Unknown => {
            bail!("Harness does not support gateway configuration")
        }
    };
    put("WARP_GATEWAY_ACTIVE", "1".into());
    if let Some(config) = model_config {
        config.model_id = selected;
    } else {
        *model_config = Some(HarnessModelConfig {
            model_id: selected,
            reasoning_level: None,
        });
    }
    Ok(env)
}

#[cfg(test)]
#[path = "gateway_tests.rs"]
mod tests;
