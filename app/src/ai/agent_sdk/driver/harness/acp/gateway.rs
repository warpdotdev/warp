use std::collections::HashMap;

use anyhow::{Result, anyhow, ensure};
use serde_json::{Value, json};
use warp_cli::agent::Harness;

use super::connection::AcpConnection;
use super::protocol::{InitializeResponse, SessionRequestMeta};
use crate::ai::agent_sdk::driver::gateway::{
    GatewayLaunchConfig, GatewayProtocol, ResolvedGateway,
};

pub(super) fn launch_config(
    harness: Harness,
    gateway: &ResolvedGateway,
) -> Result<GatewayLaunchConfig> {
    ensure!(
        matches!(
            (harness, gateway.protocol),
            (Harness::Claude, GatewayProtocol::AnthropicMessages)
                | (Harness::Codex, GatewayProtocol::OpenAiResponses)
        ),
        "Gateway protocol is incompatible with the ACP harness"
    );
    gateway.base_url()?;
    Ok(GatewayLaunchConfig {
        model: gateway.model.clone(),
        env: if harness == Harness::Codex {
            HashMap::from([(
                "CODEX_CONFIG".into(),
                json!({"model": gateway.model}).to_string().into(),
            )])
        } else {
            HashMap::new()
        },
    })
}

pub(super) async fn authenticate(
    connection: &AcpConnection,
    initialize: &InitializeResponse,
    harness: Harness,
    gateway: &ResolvedGateway,
) -> Result<()> {
    launch_config(harness, gateway)?;
    let (protocol, headers) = match gateway.protocol {
        GatewayProtocol::AnthropicMessages => {
            ("anthropic", json!({"x-api-key": gateway.api_key()}))
        }
        GatewayProtocol::OpenAiResponses => (
            "openai",
            json!({"Authorization": format!("Bearer {}", gateway.api_key())}),
        ),
        GatewayProtocol::OpenAiChatCompletions => {
            return Err(anyhow!("Unsupported ACP gateway protocol"));
        }
    };
    let method = initialize
        .auth_methods
        .iter()
        .find(|method| {
            method
                .pointer("/_meta/gateway/protocol")
                .and_then(Value::as_str)
                == Some(protocol)
        })
        .and_then(|method| method.get("id"))
        .and_then(Value::as_str)
        .ok_or_else(|| {
            anyhow!("ACP adapter does not advertise compatible gateway authentication")
        })?;
    let params = json!({
        "methodId": method,
        "_meta": {
            "gateway": {
                "baseUrl": gateway.base_url()?,
                "headers": headers,
            }
        }
    });
    // An adapter error may echo the request, which contains the gateway credential.
    connection
        .request::<_, Value>("authenticate", params)
        .await
        .map_err(|_| anyhow!("ACP gateway authentication failed"))?;
    Ok(())
}

pub(super) fn session_meta(
    harness: Harness,
    gateway: Option<&ResolvedGateway>,
    mut meta: Option<SessionRequestMeta>,
) -> Option<SessionRequestMeta> {
    if harness == Harness::Claude
        && let Some(gateway) = gateway
    {
        meta.get_or_insert_default().claude_code = Some(json!({
            "options": {
                "model": gateway.model,
                "settings": {
                    "model": gateway.model,
                    "availableModels": [gateway.model],
                }
            }
        }));
    }
    meta
}

#[cfg(test)]
#[path = "gateway_tests.rs"]
mod tests;
