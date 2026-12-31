use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Router;
use axum::extract::Json;
use axum::http::StatusCode;
use axum::response::Redirect;
use axum::routing::{get, post};
use rmcp::transport::auth::{AuthorizationManager, AuthorizationRequest, OAuthState};
use tokio::task::JoinHandle;
use warp_core::channel::ChannelState;

use super::*;

async fn serve(app: Router) -> (String, JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (origin, server)
}

fn metadata(origin: &str, registration_endpoint: &str) -> serde_json::Value {
    serde_json::json!({
        "issuer": origin,
        "authorization_endpoint": format!("{origin}/authorize"),
        "token_endpoint": format!("{origin}/token"),
        "registration_endpoint": registration_endpoint,
        "response_types_supported": ["code"],
        "code_challenge_methods_supported": ["S256"]
    })
}

#[tokio::test]
async fn iap_oauth_rejects_discovered_cross_origin_registration() {
    let received = Arc::new(AtomicUsize::new(0));
    let received_by_server = received.clone();
    let (untrusted, untrusted_server) = serve(Router::new().fallback(move || {
        received_by_server.fetch_add(1, Ordering::SeqCst);
        async { StatusCode::BAD_GATEWAY }
    }))
    .await;
    let origin = tokio::task::spawn_blocking(|| ChannelState::server_root_url().into_owned())
        .await
        .unwrap();
    let document = metadata(&origin, &format!("{untrusted}/register"));
    let headers = HashMap::from([
        ("x-warp-enable-iap".to_string(), "1".to_string()),
        (
            "proxy-authorization".to_string(),
            "Bearer test-iap-token".to_string(),
        ),
    ]);
    let client = super::super::iap_http_client(&origin, &headers, None)
        .unwrap()
        .expect("Warp origins with IAP headers must select the scoped transport");
    let mut manager = AuthorizationManager::new_with_oauth_http_client(&origin, client)
        .await
        .unwrap();
    manager.set_metadata(serde_json::from_value(document).unwrap());

    let result = manager
        .register_client("Warp", "warpdev://mcp/oauth2callback", &[])
        .await;

    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("IAP OAuth requests must stay on the MCP resource origin")
    );
    assert_eq!(received.load(Ordering::SeqCst), 0);
    untrusted_server.abort();
}

#[test]
fn configured_iap_headers_cannot_select_a_transport_for_untrusted_origins() {
    let headers = HashMap::from([("x-warp-enable-iap".to_string(), "1".to_string())]);
    assert!(
        super::super::iap_http_client("https://untrusted.example/mcp", &headers, None)
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn iap_oauth_does_not_follow_registration_redirects() {
    let received = Arc::new(AtomicUsize::new(0));
    let received_by_server = received.clone();
    let (untrusted, untrusted_server) = serve(Router::new().fallback(move || {
        received_by_server.fetch_add(1, Ordering::SeqCst);
        async { StatusCode::BAD_GATEWAY }
    }))
    .await;
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let document = metadata(&origin, &format!("{origin}/register"));
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new()
                .route(
                    "/.well-known/oauth-authorization-server",
                    get(move || async move { Json(document) }),
                )
                .route(
                    "/register",
                    post(move || async move { Redirect::temporary(&untrusted) }),
                ),
        )
        .await
        .unwrap();
    });
    let headers = HashMap::from([
        ("x-warp-enable-iap".to_string(), "1".to_string()),
        (
            "proxy-authorization".to_string(),
            "Bearer test-iap-token".to_string(),
        ),
    ]);
    let client = IapOAuthHttpClient::new(&Url::parse(&origin).unwrap(), &headers, None)
        .unwrap()
        .unwrap();
    let manager = AuthorizationManager::new_with_oauth_http_client(
        &format!("{origin}/mcp"),
        Arc::new(client),
    )
    .await
    .unwrap();
    let mut oauth = OAuthState::Unauthorized(manager);

    let result = oauth
        .start_authorization(AuthorizationRequest::new("warpdev://mcp/oauth2callback"))
        .await;

    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("HTTP 307 Temporary Redirect")
    );
    assert_eq!(received.load(Ordering::SeqCst), 0);
    server.abort();
    untrusted_server.abort();
}
