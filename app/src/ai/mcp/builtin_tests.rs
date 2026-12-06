use chrono::Duration;
use cloud_object_models::{JSONMCPServer, JSONTransportType, MCPServer, TransportType};
use warp_server_auth::user::FirebaseAuthTokens;

use super::*;
use crate::ai::mcp::MCPServerExt as _;
use crate::ai::mcp::parsing::resolve_json;

fn firebase_credentials(expires_in: Duration) -> Credentials {
    Credentials::Firebase(FirebaseAuthTokens {
        id_token: "firebase-id-token".to_string(),
        refresh_token: "refresh-token".to_string(),
        expiration_time: chrono::Local::now().fixed_offset() + expires_in,
    })
}

#[test]
fn bearer_token_uses_a_valid_firebase_id_token() {
    assert_eq!(
        builtin_bearer_token(&firebase_credentials(Duration::hours(1))),
        Some("firebase-id-token".to_string())
    );
}

#[test]
fn bearer_token_rejects_a_firebase_token_about_to_expire() {
    assert_eq!(
        builtin_bearer_token(&firebase_credentials(Duration::seconds(30))),
        None
    );
}

#[test]
fn bearer_token_uses_api_keys() {
    let credentials = Credentials::ApiKey {
        key: "wk-test-key".to_string(),
        owner_type: None,
    };
    assert_eq!(
        builtin_bearer_token(&credentials),
        Some("wk-test-key".to_string())
    );
}

#[test]
fn bearer_token_rejects_session_cookie_auth() {
    assert_eq!(builtin_bearer_token(&Credentials::SessionCookie), None);
}

#[test]
fn factory_mcp_url_joins_server_roots_with_and_without_trailing_slash() {
    assert_eq!(
        FACTORY_MCP.url("https://app.warp.dev"),
        "https://app.warp.dev/api/v1/mcp/factory"
    );
    assert_eq!(
        FACTORY_MCP.url("http://localhost:8080/"),
        "http://localhost:8080/api/v1/mcp/factory"
    );
}

#[test]
fn factory_installation_resolves_to_a_preauthenticated_http_server() {
    let installation =
        builtin_mcp_installation(&FACTORY_MCP, "https://staging.warp.dev", "tok-123", &[]);
    assert_eq!(installation.uuid(), FACTORY_MCP_INSTALLATION_UUID);
    // Fully resolved: nothing for the variable-prompt UI to ask for, and
    // nothing for handlebars to substitute at spawn time.
    assert!(installation.template_variables().is_empty());

    // The resolved JSON must parse into a single HTTP server with the
    // pre-authenticated header, exactly as `spawn_server_impl` will see it.
    let resolved = resolve_json(&installation);
    let mut servers =
        MCPServer::from_user_json(&resolved).expect("built-in template must parse as MCP config");
    assert_eq!(servers.len(), 1);
    let server = servers.pop().expect("one server");
    assert_eq!(server.name, FACTORY_MCP_SERVER_NAME);
    match server.transport_type {
        TransportType::ServerSentEvents(sse) => {
            assert_eq!(sse.url, "https://staging.warp.dev/api/v1/mcp/factory");
            assert_eq!(sse.headers.len(), 1);
            assert_eq!(sse.headers[0].name, "Authorization");
            assert_eq!(sse.headers[0].value, "Bearer tok-123");
        }
        TransportType::CLIServer(_) => panic!("expected an HTTP transport"),
    }
}

#[test]
fn factory_installation_attaches_ambient_headers_for_an_active_task() {
    let ambient_headers = [
        (
            "X-Warp-Ambient-Workload-Token".to_string(),
            "workload-tok".to_string(),
        ),
        ("X-Warp-Cloud-Agent-ID".to_string(), "task-abc".to_string()),
    ];
    let installation = builtin_mcp_installation(
        &FACTORY_MCP,
        "https://staging.warp.dev",
        "tok-123",
        &ambient_headers,
    );

    let resolved = resolve_json(&installation);
    let mut servers =
        MCPServer::from_user_json(&resolved).expect("built-in template must parse as MCP config");
    let server = servers.pop().expect("one server");
    match server.transport_type {
        TransportType::ServerSentEvents(sse) => {
            assert_eq!(sse.headers.len(), 3);
            let header_value = |name: &str| {
                sse.headers
                    .iter()
                    .find(|header| header.name == name)
                    .map(|header| header.value.clone())
            };
            assert_eq!(
                header_value("Authorization"),
                Some("Bearer tok-123".to_string())
            );
            assert_eq!(
                header_value("X-Warp-Ambient-Workload-Token"),
                Some("workload-tok".to_string())
            );
            assert_eq!(
                header_value("X-Warp-Cloud-Agent-ID"),
                Some("task-abc".to_string())
            );
        }
        TransportType::CLIServer(_) => panic!("expected an HTTP transport"),
    }
}

#[test]
fn preview_urls_installation_resolves_to_a_preauthenticated_http_server() {
    let ambient_headers = [
        (
            "X-Warp-Ambient-Workload-Token".to_string(),
            "workload-tok".to_string(),
        ),
        ("X-Warp-Cloud-Agent-ID".to_string(), "task-abc".to_string()),
    ];
    let installation = builtin_mcp_installation(
        &PREVIEW_URLS_MCP,
        "http://localhost:8080/",
        "wk-test-key",
        &ambient_headers,
    );

    assert!(installation.template_variables().is_empty());
    let servers: HashMap<String, JSONMCPServer> =
        serde_json::from_str(&resolve_json(&installation)).unwrap();
    assert_eq!(servers.len(), 1);
    assert_eq!(
        servers[PREVIEW_URLS_MCP_SERVER_NAME].transport_type,
        JSONTransportType::SSEServer {
            url: "http://localhost:8080/api/v1/mcp/preview-urls".to_string(),
            headers: HashMap::from([
                (
                    "Authorization".to_string(),
                    "Bearer wk-test-key".to_string()
                ),
                (
                    "X-Warp-Ambient-Workload-Token".to_string(),
                    "workload-tok".to_string()
                ),
                ("X-Warp-Cloud-Agent-ID".to_string(), "task-abc".to_string()),
            ]),
        }
    );
}
