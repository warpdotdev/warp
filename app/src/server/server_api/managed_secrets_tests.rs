use std::future::Future;
use std::time::Duration;

use cloud_objects::ids::ServerId;
use futures::executor::block_on;
use mockito::{Matcher, Mock};
use serde_json::json;
use vec1::vec1;
use warp_graphql::ai::AgentHarness;
use warp_graphql::managed_secrets::ManagedSecretType;
use warp_managed_secrets::client::{IdentityTokenOptions, ManagedSecretsClient as _, SecretOwner};
use warp_server_client::base_client::TEAM_UID_HEADER;

use super::super::ServerApi;
use super::IdentityTokenUserFacingError;
use crate::server::team_scope::RequestTeamScope;
use crate::workspaces::user_workspaces::TeamContextForOperation;

fn request_scope_for_team(team_uid: ServerId) -> RequestTeamScope {
    RequestTeamScope::from_scope(&TeamContextForOperation::new_for_test(team_uid))
}

#[test]
fn identity_token_request_sends_selected_team_without_changing_subject_template() {
    let server_api = server_api();
    let team_uid = ServerId::from(17);
    let request_scope = request_scope_for_team(team_uid);
    let mut server = warp_core::channel::ChannelState::mock_server();
    let request = server.mock("POST", "/graphql/v2")
        .match_query(Matcher::UrlEncoded("op".to_string(), "IssueTaskIdentityToken".to_string()))
        .match_header(TEAM_UID_HEADER, team_uid.to_string().as_str())
        .match_body(Matcher::PartialJson(json!({
            "variables": {
                "input": {
                    "audience": "sts.amazonaws.com",
                    "requestedDurationSeconds": 3600,
                    "subjectTemplate": ["scoped_principal"]
                }
            }
        })))
        .with_status(200)
        .with_body(r#"{"data":{"issueTaskIdentityToken":{"__typename":"IssueTaskIdentityTokenOutput","token":"test-token","expiresAt":"2026-09-22T10:00:00Z","issuer":"test-issuer","responseContext":{"serverVersion":null}}}}"#)
        .create();
    drop(server);
    let token = block_on(server_api.issue_task_identity_token(
        Some(&request_scope),
        IdentityTokenOptions {
            audience: "sts.amazonaws.com".to_string(),
            requested_duration: Duration::from_secs(3600),
            subject_template: vec1!["scoped_principal".to_string()],
        },
    ))
    .unwrap();
    assert_eq!(token.issuer, "test-issuer");
    request.assert();
}

#[test]
fn identity_token_user_facing_error_is_distinct_from_transport_errors() {
    let server_api = server_api();
    let message = "Cannot issue a team-scoped identity token: you belong to multiple teams. Select a team using the X-Warp-Team-Uid request header.";
    let mut server = warp_core::channel::ChannelState::mock_server();
    let request = server
        .mock("POST", "/graphql/v2")
        .match_query(Matcher::UrlEncoded(
            "op".to_string(),
            "IssueTaskIdentityToken".to_string(),
        ))
        .match_header(TEAM_UID_HEADER, Matcher::Missing)
        .with_status(200)
        .with_body(
            json!({
                "data": {
                    "issueTaskIdentityToken": {
                        "__typename": "UserFacingError",
                        "error": {"__typename": "InvalidInputError", "message": message},
                        "responseContext": {"serverVersion": null}
                    }
                }
            })
            .to_string(),
        )
        .create();
    drop(server);
    let error = block_on(server_api.issue_task_identity_token(
        None,
        IdentityTokenOptions {
            audience: "sts.amazonaws.com".to_string(),
            requested_duration: Duration::from_secs(3600),
            subject_template: vec1!["scoped_principal".to_string()],
        },
    ))
    .unwrap_err();
    assert_eq!(
        error
            .downcast_ref::<IdentityTokenUserFacingError>()
            .unwrap()
            .to_string(),
        message
    );
    request.assert();
}

fn server_api() -> ServerApi {
    let server_api = ServerApi::new_for_test();
    server_api
        .base_client
        .set_ambient_workload_token_for_test("test-workload-token".to_string(), None);
    server_api
}

fn mock_graphql_request(operation: &str, team_uid: Option<&str>) -> Mock {
    let mut server = warp_core::channel::ChannelState::mock_server();
    let request = server
        .mock("POST", "/graphql/v2")
        .match_query(Matcher::UrlEncoded("op".to_string(), operation.to_string()))
        .with_status(200)
        .with_body(r#"{"data":null}"#);
    match team_uid {
        Some(team_uid) => request.match_header(TEAM_UID_HEADER, team_uid).create(),
        None => request
            .match_header(TEAM_UID_HEADER, Matcher::Missing)
            .create(),
    }
}

fn assert_request_sent<T>(request: Mock, future: impl Future<Output = anyhow::Result<T>>) {
    assert!(block_on(future).is_err());
    request.assert();
}

#[test]
fn scoped_managed_secret_requests_send_selected_team_header() {
    let server_api = server_api();
    let team_uid = ServerId::from(17);
    let team_uid_header = team_uid.to_string();
    let request_scope = request_scope_for_team(team_uid);

    assert_request_sent(
        mock_graphql_request("GetManagedSecretConfig", Some(&team_uid_header)),
        server_api.get_managed_secret_configs(&request_scope),
    );
    assert_request_sent(
        mock_graphql_request("CreateManagedSecret", Some(&team_uid_header)),
        server_api.create_managed_secret(
            &request_scope,
            SecretOwner::CurrentUser,
            "API_KEY".to_string(),
            ManagedSecretType::RawValue,
            "encrypted".to_string(),
            None,
        ),
    );
    assert_request_sent(
        mock_graphql_request("DeleteManagedSecret", Some(&team_uid_header)),
        server_api.delete_managed_secret(
            &request_scope,
            SecretOwner::CurrentUser,
            "API_KEY".to_string(),
        ),
    );
    assert_request_sent(
        mock_graphql_request("UpdateManagedSecret", Some(&team_uid_header)),
        server_api.update_managed_secret(
            &request_scope,
            SecretOwner::CurrentUser,
            "API_KEY".to_string(),
            Some("updated".to_string()),
            None,
        ),
    );
    assert_request_sent(
        mock_graphql_request("ListManagedSecrets", Some(&team_uid_header)),
        server_api.list_secrets(Some(&request_scope)),
    );
    assert_request_sent(
        mock_graphql_request("ListHarnessAuthSecrets", Some(&team_uid_header)),
        server_api.list_harness_auth_secrets(&request_scope, AgentHarness::ClaudeCode),
    );
}

#[test]
fn list_secrets_tolerates_secret_types_newer_than_the_client() {
    let server_api = server_api();
    let secret = |name: &str, type_: &str| {
        json!({
            "name": name,
            "description": null,
            "providerId": null,
            "createdAt": "2026-12-01T00:00:00Z",
            "updatedAt": "2026-12-01T00:00:00Z",
            "owner": {"uid": "user-uid", "type": "User"},
            "type": type_,
        })
    };
    let mut server = warp_core::channel::ChannelState::mock_server();
    let request = server
        .mock("POST", "/graphql/v2")
        .match_query(Matcher::UrlEncoded(
            "op".to_string(),
            "ListManagedSecrets".to_string(),
        ))
        .with_status(200)
        .with_body(
            json!({
                "data": {
                    "managedSecrets": {
                        "__typename": "ManagedSecretsOutput",
                        "managedSecrets": [
                            secret("KNOWN", "RAW_VALUE"),
                            secret("FROM_THE_FUTURE", "FUTURE_SECRET_TYPE"),
                        ]
                    }
                }
            })
            .to_string(),
        )
        .create();
    drop(server);

    let secrets = block_on(server_api.list_secrets(None)).unwrap();

    let types: Vec<_> = secrets.iter().map(|s| (s.name.as_str(), s.type_)).collect();
    assert_eq!(
        types,
        [
            ("KNOWN", ManagedSecretType::RawValue),
            ("FROM_THE_FUTURE", ManagedSecretType::Unknown),
        ]
    );
    request.assert();
}

#[test]
fn unscoped_managed_secret_list_omits_team_header() {
    let server_api = server_api();

    assert_request_sent(
        mock_graphql_request("ListManagedSecrets", None),
        server_api.list_secrets(None),
    );
}

#[test]
fn unscoped_identity_token_and_task_secret_requests_omit_team_header() {
    let server_api = server_api();

    assert_request_sent(
        mock_graphql_request("TaskSecrets", None),
        server_api.get_task_secrets("task-id".to_string(), "workload-token".to_string()),
    );
    assert_request_sent(
        mock_graphql_request("IssueTaskIdentityToken", None),
        server_api.issue_task_identity_token(
            None,
            IdentityTokenOptions {
                audience: "https://example.com".to_string(),
                requested_duration: Duration::from_secs(300),
                subject_template: vec1!["scoped_principal".to_string()],
            },
        ),
    );
}

#[test]
fn startup_fetches_gateway_and_secrets_in_one_response() {
    let api = server_api();
    let mut server = warp_core::channel::ChannelState::mock_server();
    let request = server.mock("POST", "/graphql/v2")
        .match_query(Matcher::UrlEncoded("op".into(), "TaskSecrets".into()))
        .match_body(Matcher::PartialJson(json!({"variables":{"input":{"taskId":"task-one","workloadToken":"proof","includeGateway":true}}})))
        .with_status(200)
        .with_body(json!({"data":{"taskSecrets":{"__typename":"TaskSecretsOutput","secrets":[],"gateway":{"version":1,"modelId":"3d465513-3896-4a6f-b42a-e0d35911fed7","protocol":"OPENAI_RESPONSES","baseUrl":"https://gateway.example/v1","model":"deployment","reasoningEffort":null,"modelConfiguration":{"contextWindow":272000,"maxOutputTokens":128000,"vision":true},"credential":{"type":"api_key","apiKey":"gateway-test-key"}}}}}).to_string())
        .expect(1)
        .create();
    drop(server);
    let data = block_on(api.get_task_startup_secrets("task-one".into(), "proof".into())).unwrap();
    assert!(data.secrets.is_empty());
    assert!(!format!("{data:?}").contains("gateway-test-key"));
    let gateway = data.gateway.unwrap();
    assert_eq!(gateway.model, "deployment");
    assert_eq!(gateway.credential.api_key, "gateway-test-key");
    let profile = gateway.model_configuration.unwrap();
    assert_eq!(profile.context_window, 272_000);
    assert_eq!(profile.max_output_tokens, 128_000);
    assert!(profile.vision);
    request.assert();
}
