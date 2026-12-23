use futures::executor::block_on;
use mockito::{Matcher, Mock};
use serde_json::{Value, json};
use warp_core::channel::ChannelState;

use super::{ManagedMcpClient, ManagedMcpClientConfigRejected, ServerApi};

fn server_api() -> ServerApi {
    let server_api = ServerApi::new_for_test();
    server_api
        .base_client
        .set_ambient_workload_token_for_test("test-workload-token".to_owned(), None);
    server_api
}

fn mock_batch(uids: &[String], results: Value) -> Mock {
    ChannelState::mock_server()
        .mock("POST", "/graphql/v2")
        .match_query(Matcher::UrlEncoded(
            "op".to_owned(),
            "CreateManagedMcpClientConfigs".to_owned(),
        ))
        .match_body(Matcher::PartialJson(json!({
            "variables": {"input": {"uids": uids}}
        })))
        .with_status(200)
        .with_body(
            json!({
                "data": {
                    "createManagedMcpClientConfigs": {
                        "__typename": "CreateManagedMcpClientConfigsOutput",
                        "results": results,
                        "responseContext": {"serverVersion": null}
                    }
                }
            })
            .to_string(),
        )
        .create()
}

fn rejected_item(uid: &str) -> Value {
    json!({
        "uid": uid,
        "result": {
            "__typename": "UserFacingError",
            "error": {"__typename": "InvalidInputError", "message": "Not connected"},
            "responseContext": {"serverVersion": null}
        }
    })
}

#[test]
fn batch_decodes_config_and_rejection_in_request_order() {
    let client = server_api();
    let uuid = "550e8400-e29b-41d4-a716-446655440000";
    let uids = [uuid.to_owned(), "linear".to_owned()];
    let config_json = r#"{"managed":{"command":"mcp"}}"#;
    let request = mock_batch(
        &uids,
        json!([
            {
                "uid": uuid,
                "result": {
                    "__typename": "CreateManagedMcpClientConfigOutput",
                    "transportKind": "COMMAND",
                    "mcpConfigJson": config_json,
                    "proxyUrl": null,
                    "proxyToken": null,
                    "authorizationHeaderName": null,
                    "authorizationHeaderValue": null,
                    "expiresAt": null,
                    "responseContext": {"serverVersion": null}
                }
            },
            rejected_item("linear")
        ]),
    );

    let [config, rejection] = block_on(client.create_managed_mcp_client_configs(&uids))
        .unwrap()
        .try_into()
        .unwrap();

    assert_eq!(config.unwrap().mcp_config_json, config_json);
    assert_eq!(
        rejection
            .unwrap_err()
            .downcast::<ManagedMcpClientConfigRejected>()
            .unwrap()
            .0,
        "Not connected"
    );
    request.assert();
}

#[test]
fn batch_rejects_results_in_a_different_order_than_requested() {
    let client = server_api();
    let uids = ["linear".to_owned(), "github".to_owned()];
    let request = mock_batch(
        &uids,
        json!([rejected_item("github"), rejected_item("linear")]),
    );

    let error = block_on(client.create_managed_mcp_client_configs(&uids)).unwrap_err();

    assert_eq!(
        error.to_string(),
        "Managed MCP client config results do not match requested UIDs"
    );
    request.assert();
}
