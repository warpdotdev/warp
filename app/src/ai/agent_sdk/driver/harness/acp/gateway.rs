use anyhow::{Result, anyhow};
use serde_json::{Value, json};

use super::connection::AcpConnection;
use super::protocol::InitializeResponse;
use crate::ai::agent_sdk::driver::gateway::{GatewayProtocol, ResolvedGateway};

pub(super) async fn authenticate(
    connection: &AcpConnection,
    initialize: &InitializeResponse,
    gateway: &ResolvedGateway,
) -> Result<()> {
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

#[cfg(test)]
#[path = "gateway_tests.rs"]
mod tests;
