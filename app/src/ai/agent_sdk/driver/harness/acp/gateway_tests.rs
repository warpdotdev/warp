use futures::executor::block_on;
use futures::join;
use serde_json::json;
use uuid::Uuid;

use super::super::connection::tests::{connect, rejecting_handler};
use super::*;
use crate::ai::agent_sdk::driver::gateway::GatewayCredential;

fn gateway(protocol: GatewayProtocol) -> ResolvedGateway {
    ResolvedGateway {
        version: 1,
        model_id: Uuid::new_v4(),
        protocol,
        base_url: "https://gateway.example/proxy/v1".to_owned(),
        model: "custom-deployment".to_owned(),
        credential: GatewayCredential::ApiKey {
            api_key: "private-test-key".to_owned(),
        },
    }
}

fn initialize(protocol: &str) -> InitializeResponse {
    serde_json::from_value(json!({
        "authMethods": [{
            "id": "custom-gateway-method",
            "_meta": {"gateway": {"protocol": protocol}},
        }],
    }))
    .unwrap()
}

#[test]
fn gateway_authentication_sends_protocol_specific_headers_over_acp() {
    for (harness, protocol, advertised, expected_url, expected_headers) in [
        (
            Harness::Claude,
            GatewayProtocol::AnthropicMessages,
            "anthropic",
            "https://gateway.example/proxy",
            json!({"x-api-key": "private-test-key"}),
        ),
        (
            Harness::Codex,
            GatewayProtocol::OpenAiResponses,
            "openai",
            "https://gateway.example/proxy/v1",
            json!({"Authorization": "Bearer private-test-key"}),
        ),
    ] {
        let (connection, _notifications, mut agent) = connect(rejecting_handler());
        block_on(async {
            let gateway = gateway(protocol);
            let initialized = initialize(advertised);
            let authenticate = authenticate(&connection, &initialized, harness, &gateway);
            let adapter = async {
                let request = agent.next_message().await;
                assert_eq!(request["method"], "authenticate");
                assert_eq!(
                    request["params"],
                    json!({
                        "methodId": "custom-gateway-method",
                        "_meta": {"gateway": {
                            "baseUrl": expected_url,
                            "headers": expected_headers,
                        }},
                    })
                );
                agent
                    .send(json!({"jsonrpc": "2.0", "id": request["id"], "result": {}}))
                    .await;
            };
            let (result, ()) = join!(authenticate, adapter);
            result.unwrap();
        });
    }
}

#[test]
fn gateway_authentication_requires_an_advertised_compatible_method() {
    let (connection, _notifications, _agent) = connect(rejecting_handler());
    let gateway = gateway(GatewayProtocol::AnthropicMessages);
    let error = block_on(authenticate(
        &connection,
        &initialize("openai"),
        Harness::Claude,
        &gateway,
    ))
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "ACP adapter does not advertise compatible gateway authentication"
    );
}

#[test]
fn gateway_authentication_errors_do_not_expose_adapter_echoed_credentials() {
    let (connection, _notifications, mut agent) = connect(rejecting_handler());
    block_on(async {
        let gateway = gateway(GatewayProtocol::OpenAiResponses);
        let initialized = initialize("openai");
        let authenticate = authenticate(&connection, &initialized, Harness::Codex, &gateway);
        let adapter = async {
            let request = agent.next_message().await;
            agent
                .send(json!({
                    "jsonrpc": "2.0",
                    "id": request["id"],
                    "error": {
                        "code": -32603,
                        "message": "private-test-key",
                        "data": request["params"],
                    },
                }))
                .await;
        };
        let (result, ()) = join!(authenticate, adapter);
        assert_eq!(
            format!("{:#}", result.unwrap_err()),
            "ACP gateway authentication failed"
        );
    });
}

#[test]
fn claude_gateway_metadata_offers_custom_deployment_for_model_selection() {
    let meta = session_meta(
        Harness::Claude,
        Some(&gateway(GatewayProtocol::AnthropicMessages)),
        None,
    )
    .unwrap();
    assert_eq!(
        serde_json::to_value(meta).unwrap(),
        json!({"claudeCode": {"options": {
            "model": "custom-deployment",
            "settings": {
                "model": "custom-deployment",
                "availableModels": ["custom-deployment"],
            },
        }}})
    );
    assert!(
        session_meta(
            Harness::Codex,
            Some(&gateway(GatewayProtocol::OpenAiResponses)),
            None
        )
        .is_none()
    );
}
