use ai_types::AmbientAgentTaskId;
use chrono::{TimeZone, Utc};
use cloud_object_models::NotebookId;
use cloud_objects::ids::ServerId;
use futures::executor::block_on;
use itertools::Itertools;
use mockito::{Matcher, Mock, Request, Server};
use serde_json::{Value, json};
use warp_graphql::ai::PlatformErrorCode;
use warp_graphql::platform_error::{PlatformErrorInfo, PlatformErrorMessageFormat};
use warp_graphql::queries::execution_config::CodeForge;
use warp_server_client::base_client::{
    AMBIENT_WORKLOAD_TOKEN_HEADER, CLOUD_AGENT_ID_HEADER, TEAM_UID_HEADER,
};

use super::super::ServerApi;
use super::{
    AIClient, AgentMessageHeader, AgentRunEvent, AgentRunEventKind, AgentSource,
    AmbientAgentTaskState, Artifact, ArtifactDownloadResponse, ArtifactType,
    CONNECTED_SELF_HOSTED_WORKERS_PATH, ConnectedSelfHostedWorker, CreateAgentRequest,
    DeliveredAgentInputs, ExecutionLocation, ForkConversationResponse,
    ListConnectedSelfHostedWorkersResponse, ListRunsResponse, PrepareAttachmentUploadsResponse,
    ReadAgentMessageResponse, RunFollowupRequest, RunSortBy, RunSortOrder, SendAgentMessageRequest,
    SpawnAgentRequest, TaskGitCredentialsError, TaskListFilter, TaskStatusUpdate, UploadFieldValue,
    UserQueryMode, agent_task_status_message_input, build_fork_conversation_url,
    build_list_agent_runs_url, build_run_followup_url, is_unknown_git_credential_schema_error,
};
use crate::server::server_api::presigned_upload::upload_to_target;
use crate::server::team_scope::RequestTeamScope;
use crate::workspaces::user_workspaces::{TeamContextForOperation, TeamlessScopeForTest};

fn request_scope_for_team(team_uid: ServerId) -> RequestTeamScope {
    RequestTeamScope::from_scope(&TeamContextForOperation::new_for_test(team_uid))
}

#[test]
fn list_run_previews_uses_ambient_run_auth_and_reads_app_ports() {
    let task_id: AmbientAgentTaskId = "550e8400-e29b-41d4-a716-446655440000".parse().unwrap();
    let request = {
        let mut server = warp_core::channel::ChannelState::mock_server();
        server
            .mock("GET", format!("/api/v1/agent/runs/{task_id}/previews").as_str())
            .match_header(CLOUD_AGENT_ID_HEADER, task_id.to_string().as_str())
            .match_header(AMBIENT_WORKLOAD_TOKEN_HEADER, "test-workload-token")
            .with_status(200)
            .with_body(
                r#"{"execution_id":42,"previews":[{"id":"550e8400-e29b-41d4-a716-446655440003","url":"https://preview.example.test","port":3000}]}"#,
            )
            .expect(1)
            .create()
    };
    let api = execution_bootstrap_server_api();
    let response = block_on(api.list_run_previews(&task_id)).unwrap();
    assert_eq!(response.execution_id, Some(42));
    assert_eq!(response.previews.len(), 1);
    assert_eq!(response.previews[0].port, 3000);
    assert_eq!(
        response.previews[0].id.as_deref(),
        Some("550e8400-e29b-41d4-a716-446655440003")
    );
    assert_eq!(
        response.previews[0].url.as_deref(),
        Some("https://preview.example.test")
    );
    request.assert();
}
#[test]
fn list_run_previews_no_execution_and_older_server() {
    let task_id: AmbientAgentTaskId = "550e8400-e29b-41d4-a716-446655440001".parse().unwrap();
    for (status, body) in [
        (200, r#"{"previews":[]}"#),
        (404, r#"{"error":"not found"}"#),
    ] {
        let request = {
            let mut server = warp_core::channel::ChannelState::mock_server();
            server
                .mock(
                    "GET",
                    format!("/api/v1/agent/runs/{task_id}/previews").as_str(),
                )
                .with_status(status)
                .with_body(body)
                .expect(1)
                .create()
        };
        let result = block_on(execution_bootstrap_server_api().list_run_previews(&task_id));
        if status == 200 {
            let response = result.unwrap();
            assert_eq!(response.execution_id, None);
            assert!(response.previews.is_empty());
        } else {
            assert!(result.is_err());
        }
        request.assert();
    }
}

fn execution_bootstrap_response() -> Value {
    json!({
        "data": {
            "task": {
                "__typename": "TaskOutput",
                "task": {
                    "qualified_execution_config": {
                        "taskId": "task-one",
                        "executionId": "1",
                        "teamId": null,
                        "conversationId": null,
                        "parentRunId": null,
                        "harness": "OZ",
                        "modelId": null,
                        "reasoningLevel": null,
                        "profileId": null,
                        "mcpServersJson": "{}",
                        "skills": [],
                        "factorySkillDirs": [],
                        "factoryBranch": null,
                        "computerUseEnabled": false,
                        "computerUseModelId": null,
                        "inferenceProviders": null,
                        "repositories": [],
                        "deferredRepositories": [{
                            "forge": "GITHUB", "owner": "platform", "name": "api",
                            "gitHost": "github.example.net", "codeForgeInstanceUid": "instance-123",
                            "ref": null, "cloneFrom": null, "preserveOrigin": true,
                            "expectedSha": "0123456789abcdef0123456789abcdef01234567"
                        }],
                        "setupCommands": [],
                        "providers": null,
                        "sessionSharingAcls": [],
                        "skipInitialTurn": false,
                        "idleOnCompleteSeconds": null,
                        "idleOnFailSeconds": null,
                        "snapshotDisabled": false,
                        "agentHookSources": []
                    },
                    "attachments": [{
                        "fileId": "file-one",
                        "filename": "file-one_test.txt",
                        "downloadUrl": "https://example.com/file",
                        "mimeType": "text/plain"
                    }]
                }
            },
            "taskSecrets": {
                "__typename": "TaskSecretsOutput",
                "gateway": null,
                "secrets": [{
                    "name": "API_KEY",
                    "value": {"__typename": "ManagedSecretRawValue", "value": "secret"}
                }]
            }
        }
    })
}

fn mock_execution_bootstrap(
    response: Value,
    workload_token: &str,
    supports_deferred_repositories: bool,
) -> Mock {
    let mut server = warp_core::channel::ChannelState::mock_server();
    server
        .mock("POST", "/graphql/v2")
        .match_query(Matcher::UrlEncoded(
            "op".into(),
            "ExecutionBootstrap".into(),
        ))
        .match_body(Matcher::PartialJson(json!({
            "variables": {
                "executionId": "1",
                "supportsDeferredRepositories": supports_deferred_repositories,
                "secretsInput": {"taskId": "task-one", "workloadToken": workload_token},
                "taskInput": {"taskId": "task-one"}
            }
        })))
        .match_request(move |request| {
            let body: Value = serde_json::from_slice(request.body().unwrap()).unwrap();
            let query = body["query"].as_str().unwrap();
            query.contains("deferredRepositories") == supports_deferred_repositories
                && query.contains("expectedSha") == supports_deferred_repositories
                && query.contains("supportsCodeForgeInstances: true")
        })
        .with_status(200)
        .with_body(response.to_string())
        .expect(1)
        .create()
}

fn execution_bootstrap_server_api() -> ServerApi {
    let api = ServerApi::new_for_test();
    api.base_client
        .set_ambient_workload_token_for_test("test-workload-token".to_owned(), None);
    api
}

#[test]
fn block_snapshot_resolves_url_before_deserializing_storage_bytes() {
    let block =
        super::SerializedBlock::new_for_test(b"command".to_vec(), b"\x1b[32moutput".to_vec());
    let mut storage = Server::new();
    let storage_request = storage
        .mock("GET", "/block_snapshot.json")
        .match_query(Matcher::Exact("X-Amz-Signature=test%2Bsignature".into()))
        .match_header("x-warp-os-category", Matcher::Missing)
        .with_status(200)
        .with_body(block.to_json().unwrap())
        .create();
    let api_request = {
        let mut server = warp_core::channel::ChannelState::mock_server();
        server.mock("GET", "/api/v1/agent/conversations/test-block-download/block-snapshot")
            .match_query(Matcher::UrlEncoded("redirect".into(), "false".into()))
            .with_status(200)
            .with_body(json!({"url": format!("{}/block_snapshot.json?X-Amz-Signature=test%2Bsignature", storage.url())}).to_string())
            .create()
    };
    let result = block_on(execution_bootstrap_server_api().get_block_snapshot(
        super::ServerConversationToken::new("test-block-download".into()),
    ))
    .unwrap();
    assert_eq!(result.stylized_command, block.stylized_command);
    assert_eq!(result.stylized_output, block.stylized_output);
    api_request.assert();
    storage_request.assert();
}

#[test]
fn execution_bootstrap_fetches_config_secrets_and_attachments_once() {
    for supports_deferred_repositories in [false, true] {
        let mut response = execution_bootstrap_response();
        if !supports_deferred_repositories {
            let config = &mut response["data"]["task"]["task"]["qualified_execution_config"];
            config["repositories"] = json!([{
                "forge": "GITLAB", "owner": "platform/backend", "name": "api",
                "gitHost": null, "codeForgeInstanceUid": null,
                "ref": {"type": "COMMIT_SHA", "value": "0123456789abcdef0123456789abcdef01234567"},
                "cloneFrom": {"codeForge": "GITHUB", "owner": "acme", "repo": "api", "gitHost": null, "codeForgeInstanceUid": null},
                "preserveOrigin": true
            }]);
            config
                .as_object_mut()
                .unwrap()
                .remove("deferredRepositories");
        }
        response["data"]["taskSecrets"]["gateway"] = json!({"version":1,"modelId":"3d465513-3896-4a6f-b42a-e0d35911fed7","protocol":"OPENAI_RESPONSES","baseUrl":"https://gateway.example/v1","model":"deployment","reasoningEffort":null,"modelConfiguration":null,"credential":{"type":"api_key","apiKey":"gateway-test-key"}});
        let request =
            mock_execution_bootstrap(response, "token-success", supports_deferred_repositories);
        let data = block_on(execution_bootstrap_server_api().get_execution_bootstrap(
            "task-one",
            "1",
            "token-success".into(),
            supports_deferred_repositories,
            false,
        ))
        .unwrap();
        assert_eq!(data.config.task_id.inner(), "task-one");
        assert_eq!(data.config.execution_id.inner(), "1");
        if supports_deferred_repositories {
            assert!(data.config.repositories.is_empty());
            let deferred_repositories = data.config.deferred_repositories.unwrap();
            assert_eq!(deferred_repositories.len(), 1);
            assert_eq!(deferred_repositories[0].forge, CodeForge::GitHub);
            assert_eq!(deferred_repositories[0].owner, "platform");
            assert_eq!(deferred_repositories[0].name, "api");
            assert_eq!(
                deferred_repositories[0].git_host.as_deref(),
                Some("github.example.net")
            );
            assert_eq!(
                deferred_repositories[0]
                    .code_forge_instance_uid
                    .as_ref()
                    .unwrap()
                    .inner(),
                "instance-123"
            );
            assert_eq!(
                deferred_repositories[0].expected_sha.as_deref(),
                Some("0123456789abcdef0123456789abcdef01234567")
            );
        } else {
            assert!(data.config.deferred_repositories.is_none());
            assert_eq!(data.config.repositories.len(), 1);
            assert_eq!(data.config.repositories[0].forge, CodeForge::GitLab);
            assert_eq!(data.config.repositories[0].owner, "platform/backend");
            assert_eq!(data.config.repositories[0].name, "api");
            assert_eq!(
                data.config.repositories[0].ref_.as_ref().unwrap().value,
                "0123456789abcdef0123456789abcdef01234567"
            );
            assert_eq!(
                data.config.repositories[0]
                    .clone_from
                    .as_ref()
                    .unwrap()
                    .code_forge,
                CodeForge::GitHub
            );
            assert!(data.config.repositories[0].preserve_origin);
            assert!(data.config.repositories[0].expected_sha.is_none());
        }
        let startup = data.secrets.unwrap();
        assert!(startup.secrets.contains_key("API_KEY"));
        let gateway =
            crate::server::server_api::gateway::ResolvedGateway::try_from(startup.gateway.unwrap())
                .unwrap();
        assert_eq!(gateway.model, "deployment");
        assert_eq!(gateway.api_key(), "gateway-test-key");
        assert_eq!(data.attachments.unwrap()[0].filename, "file-one_test.txt");
        request.assert();
    }
}

#[test]
fn execution_bootstrap_retries_without_instance_fields_on_an_older_schema() {
    let mut response = execution_bootstrap_response();
    let task = response["data"]["task"]["task"].as_object_mut().unwrap();
    let mut config = task.remove("qualified_execution_config").unwrap();
    config
        .as_object_mut()
        .unwrap()
        .remove("deferredRepositories");
    task.insert("executionConfig".into(), config);
    let (qualified, legacy) = {
        let mut server = warp_core::channel::ChannelState::mock_server();
        let qualified = server
            .mock("POST", "/graphql/v2")
            .match_query(Matcher::UrlEncoded("op".into(), "ExecutionBootstrap".into()))
            .match_request(|request| {
                let body: Value = serde_json::from_slice(request.body().unwrap()).unwrap();
                body["query"].as_str().unwrap().contains("supportsCodeForgeInstances:")
            })
            .with_status(200)
            .with_body(json!({"errors": [{"message": "Unknown argument \"supportsCodeForgeInstances\" on field \"Task.executionConfig\"."}]}).to_string())
            .expect(2)
            .create();
        let legacy = server
            .mock("POST", "/graphql/v2")
            .match_query(Matcher::UrlEncoded(
                "op".into(),
                "ExecutionBootstrap".into(),
            ))
            .match_request(|request| {
                let body: Value = serde_json::from_slice(request.body().unwrap()).unwrap();
                let query = body["query"].as_str().unwrap();
                query.contains("executionConfig(")
                    && !query.contains("codeForgeInstanceUid")
                    && !query.contains("supportsCodeForgeInstances:")
            })
            .with_status(200)
            .with_body(response.to_string())
            .expect(1)
            .create();
        (qualified, legacy)
    };
    assert!(
        block_on(execution_bootstrap_server_api().get_execution_bootstrap(
            "task-one",
            "1",
            "per-host-bootstrap".into(),
            false,
            true,
        ))
        .is_err()
    );
    let data = block_on(execution_bootstrap_server_api().get_execution_bootstrap(
        "task-one",
        "1",
        "legacy-bootstrap".into(),
        false,
        false,
    ))
    .unwrap();
    assert_eq!(data.config.execution_id.inner(), "1");
    qualified.assert();
    legacy.assert();
}

#[test]
fn execution_bootstrap_decodes_enabled_features_and_falls_back_on_older_schema() {
    let mut with_features = execution_bootstrap_response();
    let task = with_features["data"]["task"]["task"]
        .as_object_mut()
        .unwrap();
    let mut config = task.remove("qualified_execution_config").unwrap();
    config["enabledFeatures"] = json!([
        "factory_third_party_mcp_messaging",
        "factory_mcp_wait_for_events"
    ]);
    task.insert("feature_execution_config".into(), config);

    let fallback_response = execution_bootstrap_response();

    let (supported, unsupported, fallback) = {
        let mut server = warp_core::channel::ChannelState::mock_server();
        let supported = server
            .mock("POST", "/graphql/v2")
            .match_query(Matcher::UrlEncoded(
                "op".into(),
                "ExecutionBootstrap".into(),
            ))
            .match_request(|request| {
                let body: Value = serde_json::from_slice(request.body().unwrap()).unwrap();
                let query = body["query"].as_str().unwrap();
                body["variables"]["secretsInput"]["workloadToken"] == "features-supported"
                    && query.contains("capabilities: $capabilities")
                    && query.contains("enabledFeatures")
            })
            .with_status(200)
            .with_body(with_features.to_string())
            .expect(1)
            .create();
        let unsupported = server
            .mock("POST", "/graphql/v2")
            .match_query(Matcher::UrlEncoded(
                "op".into(),
                "ExecutionBootstrap".into(),
            ))
            .match_request(|request| {
                let body: Value = serde_json::from_slice(request.body().unwrap()).unwrap();
                let query = body["query"].as_str().unwrap();
                body["variables"]["secretsInput"]["workloadToken"] == "features-unsupported"
                    && query.contains("capabilities: $capabilities")
            })
            .with_status(200)
            .with_body(
                json!({"errors": [{"message": "Unknown argument \"capabilities\" on field \"Task.executionConfig\"."}]})
                    .to_string(),
            )
            .expect(1)
            .create();
        let fallback = server
            .mock("POST", "/graphql/v2")
            .match_query(Matcher::UrlEncoded(
                "op".into(),
                "ExecutionBootstrap".into(),
            ))
            .match_request(|request| {
                let body: Value = serde_json::from_slice(request.body().unwrap()).unwrap();
                let query = body["query"].as_str().unwrap();
                body["variables"]["secretsInput"]["workloadToken"] == "features-unsupported"
                    && query.contains("supportsCodeForgeInstances: true")
                    && !query.contains("capabilities: $capabilities")
                    && !query.contains("enabledFeatures")
            })
            .with_status(200)
            .with_body(fallback_response.to_string())
            .expect(1)
            .create();
        (supported, unsupported, fallback)
    };

    let data = block_on(execution_bootstrap_server_api().get_execution_bootstrap(
        "task-one",
        "1",
        "features-supported".into(),
        false,
        true,
    ))
    .unwrap();
    assert_eq!(
        data.config.enabled_features,
        Some(vec![
            "factory_third_party_mcp_messaging".to_owned(),
            "factory_mcp_wait_for_events".to_owned(),
        ])
    );

    let legacy_data = block_on(execution_bootstrap_server_api().get_execution_bootstrap(
        "task-one",
        "1",
        "features-unsupported".into(),
        false,
        true,
    ))
    .unwrap();
    assert_eq!(legacy_data.config.enabled_features, None);

    supported.assert();
    unsupported.assert();
    fallback.assert();
}

#[test]
fn execution_bootstrap_uses_the_server_selected_message_owner() {
    let _feature = warp_features::FeatureFlag::SessionAgentMessages.override_enabled(true);
    for selected in [false, true] {
        let mut response = execution_bootstrap_response();
        response["data"]["task"]["task"]["qualified_execution_config"]["sessionAgentMessages"] =
            json!(selected);
        let request = mock_execution_bootstrap(response, "token-success", false);
        let api = execution_bootstrap_server_api();
        block_on(api.get_execution_bootstrap(
            "task-one",
            "1",
            "token-success".into(),
            false,
            false,
        ))
        .unwrap();

        assert_eq!(api.uses_session_agent_messages("task-one"), selected);
        assert!(!api.uses_session_agent_messages("another-task"));
        request.assert();
    }
}

#[test]
fn execution_bootstrap_uses_the_server_selected_lifecycle_owner() {
    let _feature = warp_features::FeatureFlag::SessionLifecycleEvents.override_enabled(true);
    for selected in [false, true] {
        let mut response = execution_bootstrap_response();
        response["data"]["task"]["task"]["qualified_execution_config"]["sessionLifecycleEvents"] =
            json!(selected);
        let request = {
            let mut server = warp_core::channel::ChannelState::mock_server();
            server
                .mock("POST", "/graphql/v2")
                .match_query(Matcher::UrlEncoded(
                    "op".into(),
                    "ExecutionBootstrap".into(),
                ))
                .match_body(Matcher::PartialJson(json!({
                    "variables": {
                        "executionId": "1",
                        "supportsDeferredRepositories": false,
                        "supportsSessionLifecycleEvents": true,
                        "secretsInput": {
                            "taskId": "task-one",
                            "workloadToken": "token-lifecycle-owner"
                        },
                        "taskInput": {"taskId": "task-one"}
                    }
                })))
                .match_request(|request| {
                    let body: Value = serde_json::from_slice(request.body().unwrap()).unwrap();
                    let query = body["query"].as_str().unwrap();
                    query.contains("sessionLifecycleEvents")
                })
                .with_status(200)
                .with_body(response.to_string())
                .expect(1)
                .create()
        };
        let api = execution_bootstrap_server_api();
        block_on(api.get_execution_bootstrap(
            "task-one",
            "1",
            "token-lifecycle-owner".into(),
            false,
            false,
        ))
        .unwrap();

        assert_eq!(api.uses_session_lifecycle_events("task-one"), selected);
        assert!(!api.uses_session_lifecycle_events("another-task"));
        request.assert();
    }
}

#[test]
fn mark_agent_inputs_delivered_for_task_posts_batch_payload_and_skips_empty_batch() {
    let task_id: AmbientAgentTaskId = "550e8400-e29b-41d4-a716-446655440010".parse().unwrap();
    let api = execution_bootstrap_server_api();

    // Empty batches must not issue a network request.
    block_on(api.mark_agent_inputs_delivered_for_task(&task_id, &DeliveredAgentInputs::default()))
        .unwrap();

    for status in [200, 204] {
        let request = {
            let mut server = warp_core::channel::ChannelState::mock_server();
            server
                .mock("POST", "/api/v1/harness-support/inputs/delivered")
                .match_header(CLOUD_AGENT_ID_HEADER, task_id.to_string().as_str())
                .match_header(AMBIENT_WORKLOAD_TOKEN_HEADER, "test-workload-token")
                .match_body(Matcher::Json(json!({
                    "message_ids": ["msg-1"],
                    "lifecycle_event_ids": ["evt-1", "evt-2"]
                })))
                .with_status(status)
                .expect(1)
                .create()
        };
        block_on(api.mark_agent_inputs_delivered_for_task(
            &task_id,
            &DeliveredAgentInputs {
                message_ids: vec!["msg-1".to_string()],
                lifecycle_event_ids: vec!["evt-1".to_string(), "evt-2".to_string()],
                followup_ids: Vec::new(),
            },
        ))
        .unwrap();
        request.assert();
    }

    let failed = {
        let mut server = warp_core::channel::ChannelState::mock_server();
        server
            .mock("POST", "/api/v1/harness-support/inputs/delivered")
            .match_header(CLOUD_AGENT_ID_HEADER, task_id.to_string().as_str())
            .match_header(AMBIENT_WORKLOAD_TOKEN_HEADER, "test-workload-token")
            .with_status(503)
            .expect(1)
            .create()
    };
    assert!(
        block_on(api.mark_agent_inputs_delivered_for_task(
            &task_id,
            &DeliveredAgentInputs {
                message_ids: vec!["msg-1".to_string()],
                ..Default::default()
            },
        ))
        .is_err()
    );
    failed.assert();
}

#[test]
fn delivered_followup_ids_are_sent_only_when_present() {
    let inputs = DeliveredAgentInputs {
        followup_ids: vec!["followup-1".to_string()],
        ..Default::default()
    };
    assert!(!inputs.is_empty());
    assert_eq!(
        serde_json::to_value(&inputs).unwrap(),
        json!({
            "message_ids": [],
            "lifecycle_event_ids": [],
            "followup_ids": ["followup-1"]
        })
    );
    assert_eq!(
        serde_json::to_value(DeliveredAgentInputs::default()).unwrap(),
        json!({ "message_ids": [], "lifecycle_event_ids": [] })
    );
}

#[test]
fn list_pending_agent_inputs_for_task_deserializes_mixed_items_empty_and_errors() {
    use super::{PendingAgentInput, PendingLifecycleEventDetail, PendingLifecycleEventType};

    let task_id: AmbientAgentTaskId = "550e8400-e29b-41d4-a716-446655440011".parse().unwrap();
    let api = execution_bootstrap_server_api();

    let mixed_request = {
        let mut server = warp_core::channel::ChannelState::mock_server();
        server
            .mock("GET", "/api/v1/harness-support/pending-inputs")
            .match_query(Matcher::UrlEncoded("limit".into(), "100".into()))
            .match_header(CLOUD_AGENT_ID_HEADER, task_id.to_string().as_str())
            .match_header(AMBIENT_WORKLOAD_TOKEN_HEADER, "test-workload-token")
            .with_status(200)
            .with_body(
                json!({
                    "items": [
                        {
                            "type": "message",
                            "id": "msg-1",
                            "sender_run_id": "child-1",
                            "subject": "Status",
                            "body": "Working",
                            "sent_at": "2026-12-01T00:00:00Z",
                            "delegated_github_coauthor_user_uid": "user-1"
                        },
                        {
                            "type": "lifecycle_event",
                            "id": "evt-1",
                            "sender_run_id": "child-1",
                            "event_type": "run_failed",
                            "occurred_at": "2026-12-01T00:00:01Z",
                            "detail": {
                                "reason": "exit_nonzero",
                                "error_message": "tests failed"
                            }
                        },
                        {
                            "type": "lifecycle_event",
                            "id": "evt-2",
                            "sender_run_id": "child-2",
                            "event_type": "run_blocked",
                            "occurred_at": "2026-12-01T00:00:02Z",
                            "detail": {
                                "blocked_action": "approve_command"
                            }
                        },
                        {
                            "type": "lifecycle_event",
                            "id": "evt-3",
                            "sender_run_id": "child-3",
                            "event_type": "run_waited_on",
                            "occurred_at": "2026-12-01T00:00:03Z"
                        },
                        {
                            "type": "lifecycle_event",
                            "id": "evt-4",
                            "sender_run_id": "child-4",
                            "event_type": "run_future_state",
                            "occurred_at": "2026-12-01T00:00:04Z",
                            "detail": {}
                        },
                        {
                            "type": "lifecycle_event",
                            "id": "evt-5",
                            "sender_run_id": "child-5",
                            "event_type": "run_idle",
                            "occurred_at": "2026-12-01T00:00:05Z"
                        }
                    ]
                })
                .to_string(),
            )
            .expect(1)
            .create()
    };

    let items = block_on(api.list_pending_agent_inputs_for_task(&task_id, 100)).unwrap();
    assert_eq!(
        items,
        vec![
            PendingAgentInput::Message {
                id: "msg-1".into(),
                sender_run_id: "child-1".into(),
                subject: "Status".into(),
                body: "Working".into(),
                sent_at: "2026-12-01T00:00:00Z".into(),
                delegated_github_coauthor_user_uid: Some("user-1".into()),
            },
            PendingAgentInput::LifecycleEvent {
                id: "evt-1".into(),
                sender_run_id: "child-1".into(),
                event_type: PendingLifecycleEventType::Failed,
                occurred_at: "2026-12-01T00:00:01Z".into(),
                detail: Some(PendingLifecycleEventDetail {
                    reason: Some("exit_nonzero".into()),
                    error_message: Some("tests failed".into()),
                    blocked_action: None,
                }),
            },
            PendingAgentInput::LifecycleEvent {
                id: "evt-2".into(),
                sender_run_id: "child-2".into(),
                event_type: PendingLifecycleEventType::Blocked,
                occurred_at: "2026-12-01T00:00:02Z".into(),
                detail: Some(PendingLifecycleEventDetail {
                    reason: None,
                    error_message: None,
                    blocked_action: Some("approve_command".into()),
                }),
            },
            PendingAgentInput::LifecycleEvent {
                id: "evt-3".into(),
                sender_run_id: "child-3".into(),
                event_type: PendingLifecycleEventType::WaitedOn,
                occurred_at: "2026-12-01T00:00:03Z".into(),
                detail: None,
            },
            PendingAgentInput::LifecycleEvent {
                id: "evt-4".into(),
                sender_run_id: "child-4".into(),
                event_type: PendingLifecycleEventType::Other("run_future_state".into()),
                occurred_at: "2026-12-01T00:00:04Z".into(),
                detail: Some(PendingLifecycleEventDetail::default()),
            },
            PendingAgentInput::LifecycleEvent {
                id: "evt-5".into(),
                sender_run_id: "child-5".into(),
                event_type: PendingLifecycleEventType::Succeeded,
                occurred_at: "2026-12-01T00:00:05Z".into(),
                detail: None,
            },
        ]
    );
    mixed_request.assert();

    let empty_request = {
        let mut server = warp_core::channel::ChannelState::mock_server();
        server
            .mock("GET", "/api/v1/harness-support/pending-inputs")
            .match_query(Matcher::UrlEncoded("limit".into(), "50".into()))
            .match_header(CLOUD_AGENT_ID_HEADER, task_id.to_string().as_str())
            .match_header(AMBIENT_WORKLOAD_TOKEN_HEADER, "test-workload-token")
            .with_status(200)
            .with_body(r#"{"items":[]}"#)
            .expect(1)
            .create()
    };
    let empty = block_on(api.list_pending_agent_inputs_for_task(&task_id, 50)).unwrap();
    assert!(empty.is_empty());
    empty_request.assert();

    let error_request = {
        let mut server = warp_core::channel::ChannelState::mock_server();
        server
            .mock("GET", "/api/v1/harness-support/pending-inputs")
            .match_query(Matcher::UrlEncoded("limit".into(), "100".into()))
            .match_header(CLOUD_AGENT_ID_HEADER, task_id.to_string().as_str())
            .match_header(AMBIENT_WORKLOAD_TOKEN_HEADER, "test-workload-token")
            .with_status(503)
            .expect(1)
            .create()
    };
    assert!(block_on(api.list_pending_agent_inputs_for_task(&task_id, 100)).is_err());
    error_request.assert();
}

#[test]
fn execution_bootstrap_preserves_secret_errors_with_task_configuration() {
    let mut response = execution_bootstrap_response();
    response["data"]["taskSecrets"] = json!({
        "__typename": "UserFacingError",
        "error": {"__typename": "InvalidSecretError", "message": "Unable to access task secrets"},
        "responseContext": {"serverVersion": null}
    });
    let request = mock_execution_bootstrap(response, "token-errors", false);
    let data = block_on(execution_bootstrap_server_api().get_execution_bootstrap(
        "task-one",
        "1",
        "token-errors".into(),
        false,
        false,
    ))
    .unwrap();
    assert_eq!(data.config.execution_id.inner(), "1");
    assert_eq!(
        data.secrets.unwrap_err().to_string(),
        "Unable to access task secrets"
    );
    assert_eq!(data.attachments.unwrap()[0].filename, "file-one_test.txt");
    request.assert();
}

#[test]
fn execution_bootstrap_rejects_configuration_errors() {
    let mut response = execution_bootstrap_response();
    response["data"]["task"] = json!({
        "__typename": "UserFacingError",
        "error": {"__typename": "ResourceUnavailableError", "message": "Required repository is unavailable"},
        "responseContext": {"serverVersion": null}
    });
    let request = mock_execution_bootstrap(response, "token-config-error", false);
    let error = block_on(execution_bootstrap_server_api().get_execution_bootstrap(
        "task-one",
        "1",
        "token-config-error".into(),
        false,
        false,
    ))
    .err()
    .expect("configuration errors must abort bootstrap");
    assert_eq!(error.to_string(), "Required repository is unavailable");
    request.assert();
}

fn mock_git_credentials(input: Value, response: Value, operation: &str) -> Mock {
    let mut server = warp_core::channel::ChannelState::mock_server();
    server
        .mock("POST", "/graphql/v2")
        .match_query(Matcher::UrlEncoded("op".into(), operation.into()))
        .match_request(move |request| {
            let body: Value = serde_json::from_slice(request.body().unwrap()).unwrap();
            body["variables"]["input"] == input
        })
        .with_status(200)
        .with_body(response.to_string())
        .expect(1)
        .create()
}

fn unknown_refresh_after_response() -> Value {
    json!({"errors": [{
        "message": "Cannot query field \"refreshAfter\" on type \"TaskGitCredential\""
    }]})
}

#[test]
fn git_credentials_keep_repository_scope_for_bootstrap_and_partial_refresh() {
    for use_factory_repositories in [false, true] {
        for accepts_partial_refresh in [false, true] {
            let mut input = json!({
                "taskId": "task-one",
                "workloadToken": "token-request",
                "acceptsPartialRefresh": accepts_partial_refresh
            });
            if use_factory_repositories {
                input["useFactoryRepositories"] = json!(true);
            }
            let request = mock_git_credentials(
                input,
                json!({"data": {"taskGitCredentials": {
                    "__typename": "TaskGitCredentialsOutput",
                    "credentials": [],
                    "failedHosts": []
                }}}),
                "TaskGitCredentialsWithRefreshAfter",
            );
            let response = block_on(execution_bootstrap_server_api().get_task_git_credentials(
                "task-one".into(),
                "token-request".into(),
                accepts_partial_refresh,
                use_factory_repositories,
            ))
            .unwrap();
            assert!(response.credentials.is_empty());
            assert!(response.failed_hosts.is_empty());
            request.assert();
        }
    }
}

#[test]
fn git_credentials_read_the_refresh_time_of_each_credential() {
    let request = mock_git_credentials(
        json!({
            "taskId": "task-one",
            "workloadToken": "token-request",
            "acceptsPartialRefresh": true
        }),
        json!({"data": {"taskGitCredentials": {
            "__typename": "TaskGitCredentialsOutput",
            "credentials": [
                {
                    "token": "github-token",
                    "username": "creator",
                    "email": "creator@example.com",
                    "host": "github.com",
                    "refreshAfter": "2027-01-01T01:00:00Z"
                },
                {
                    "token": "gitlab-token",
                    "username": null,
                    "email": null,
                    "host": "gitlab.com",
                    "refreshAfter": null
                }
            ],
            "failedHosts": []
        }}}),
        "TaskGitCredentialsWithRefreshAfter",
    );

    let response = block_on(execution_bootstrap_server_api().get_task_git_credentials(
        "task-one".into(),
        "token-request".into(),
        true,
        false,
    ))
    .unwrap();
    let refresh_times = response
        .credentials
        .iter()
        .map(|credential| (credential.host.as_str(), credential.refresh_after))
        .collect_vec();
    assert_eq!(
        refresh_times,
        [
            (
                "github.com",
                Some(Utc.with_ymd_and_hms(2027, 1, 1, 1, 0, 0).unwrap())
            ),
            ("gitlab.com", None),
        ]
    );
    request.assert();
}

#[test]
fn git_credentials_fall_back_when_the_refresh_time_is_not_deployed() {
    for use_factory_repositories in [false, true] {
        let mut input = json!({
            "taskId": "task-one",
            "workloadToken": "token-request",
            "acceptsPartialRefresh": true
        });
        if use_factory_repositories {
            input["useFactoryRepositories"] = json!(true);
        }
        let refresh_after_request = mock_git_credentials(
            input.clone(),
            unknown_refresh_after_response(),
            "TaskGitCredentialsWithRefreshAfter",
        );
        let fallback = mock_git_credentials(
            input,
            json!({"data": {"taskGitCredentials": {
                "__typename": "TaskGitCredentialsOutput",
                "credentials": [{
                    "token": "github-token",
                    "username": "creator",
                    "email": "creator@example.com",
                    "host": "github.com"
                }],
                "failedHosts": []
            }}}),
            "TaskGitCredentials",
        );

        let response = block_on(execution_bootstrap_server_api().get_task_git_credentials(
            "task-one".into(),
            "token-request".into(),
            true,
            use_factory_repositories,
        ))
        .unwrap();
        assert_eq!(response.credentials.len(), 1);
        assert_eq!(response.credentials[0].host, "github.com");
        assert_eq!(response.credentials[0].refresh_after, None);
        refresh_after_request.assert();
        fallback.assert();
    }
}

#[test]
fn factory_git_credentials_do_not_fall_back_after_schema_errors() {
    let input = json!({
        "taskId": "task-one",
        "workloadToken": "token-request",
        "acceptsPartialRefresh": false,
        "useFactoryRepositories": true
    });
    let refresh_after_request = mock_git_credentials(
        input.clone(),
        unknown_refresh_after_response(),
        "TaskGitCredentialsWithRefreshAfter",
    );
    let request = mock_git_credentials(
        input,
        json!({"errors": [{
            "message": "Cannot query field \"failedHosts\" on type \"TaskGitCredentialsOutput\""
        }]}),
        "TaskGitCredentials",
    );
    let mut server = warp_core::channel::ChannelState::mock_server();
    let fallback = server
        .mock("POST", "/graphql/v2")
        .match_query(Matcher::UrlEncoded(
            "op".into(),
            "TaskGitCredentialsLegacy".into(),
        ))
        .expect(0)
        .create();

    let error = block_on(execution_bootstrap_server_api().get_task_git_credentials(
        "task-one".into(),
        "token-request".into(),
        false,
        true,
    ))
    .err()
    .expect("Factory credential scope must not fall back after schema errors");
    let TaskGitCredentialsError::Request(error) = error else {
        panic!("expected the credential schema request error");
    };
    assert!(error.to_string().contains("failedHosts"));
    refresh_after_request.assert();
    request.assert();
    fallback.assert();
}

#[test]
fn legacy_git_credentials_keep_partial_refresh_schema_fallback() {
    let input = json!({
        "taskId": "task-one",
        "workloadToken": "token-request",
        "acceptsPartialRefresh": true
    });
    let refresh_after_request = mock_git_credentials(
        input.clone(),
        unknown_refresh_after_response(),
        "TaskGitCredentialsWithRefreshAfter",
    );
    let request = mock_git_credentials(
        input,
        json!({"errors": [{
            "message": "Cannot query field \"failedHosts\" on type \"TaskGitCredentialsOutput\""
        }]}),
        "TaskGitCredentials",
    );
    let fallback = mock_git_credentials(
        json!({"taskId": "task-one", "workloadToken": "token-request"}),
        json!({"data": {"taskGitCredentials": {
            "__typename": "TaskGitCredentialsOutput",
            "credentials": []
        }}}),
        "TaskGitCredentialsLegacy",
    );

    let response = block_on(execution_bootstrap_server_api().get_task_git_credentials(
        "task-one".into(),
        "token-request".into(),
        true,
        false,
    ))
    .unwrap();
    assert!(response.credentials.is_empty());
    refresh_after_request.assert();
    request.assert();
    fallback.assert();
}

#[test]
fn task_status_message_input_preserves_full_platform_error() {
    let input = agent_task_status_message_input(TaskStatusUpdate {
        message: "Repository access failed.".to_string(),
        error_code: Some(PlatformErrorCode::ResourceUnavailable),
        platform_error: Some(Box::new(PlatformErrorInfo {
            error_message: Some("GitHub is temporarily unavailable.".to_string()),
            code: PlatformErrorCode::ResourceUnavailable,
            http_status: Some(503),
            user_facing_messages: std::collections::BTreeMap::from([(
                PlatformErrorMessageFormat::PlainText,
                "GitHub is temporarily unavailable.".to_string(),
            )]),
            detail: Some("Repository access could not be resolved.".to_string()),
            retryable: true,
            is_user_error: Some(false),
            metadata: std::collections::BTreeMap::from([(
                "provider".to_string(),
                "github".to_string(),
            )]),
            debug: Some("request-id=dogfood-only".to_string()),
            metrics_category: Some("dependency_unavailable".to_string()),
            trace_id: Some("0123456789abcdef".to_string()),
        })),
    });
    let error = input.error.unwrap();

    assert_eq!(
        error.error_message.as_deref(),
        Some("GitHub is temporarily unavailable.")
    );
    assert_eq!(error.code, PlatformErrorCode::ResourceUnavailable);
    assert_eq!(error.http_status, Some(503));
    let messages = error.user_facing_messages.unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].format, PlatformErrorMessageFormat::PlainText);
    assert_eq!(messages[0].message, "GitHub is temporarily unavailable.");
    assert_eq!(
        error.detail.as_deref(),
        Some("Repository access could not be resolved.")
    );
    assert!(error.retryable);
    assert_eq!(error.is_user_error, Some(false));
    assert_eq!(error.metadata[0].key, "provider");
    assert_eq!(error.metadata[0].value, "github");
    assert_eq!(error.debug.as_deref(), Some("request-id=dogfood-only"));
    assert_eq!(
        error.metrics_category.as_deref(),
        Some("dependency_unavailable")
    );
    assert_eq!(error.trace_id.as_deref(), Some("0123456789abcdef"));
}

#[test]
fn list_agents_sends_selected_team_header() {
    let team_uid = ServerId::from(7);
    let _request = {
        let mut server = warp_core::channel::ChannelState::mock_server();
        server
            .mock("GET", "/api/v1/agent/identities")
            .match_header(TEAM_UID_HEADER, team_uid.to_string().as_str())
            .with_status(200)
            .with_body(r#"{"agents":[]}"#)
            .create()
    };
    let server_api = ServerApi::new_for_test();

    let agents = block_on(server_api.list_agents(request_scope_for_team(team_uid))).unwrap();

    assert!(agents.is_empty());
}

#[test]
fn create_agent_sends_selected_team_header() {
    let team_uid = ServerId::from(8);
    let _request = {
        let mut server = warp_core::channel::ChannelState::mock_server();
        server
            .mock("POST", "/api/v1/agent/identities")
            .match_header(TEAM_UID_HEADER, team_uid.to_string().as_str())
            .with_status(200)
            .with_body(
                r#"{"uid":"agent-1","name":"catalog-agent","description":null,"available":true,"created_at":"2026-09-04T00:00:00Z","secrets":[],"skills":[],"base_model":null,"environment_id":null}"#,
            )
            .create()
    };
    let server_api = ServerApi::new_for_test();
    let request = CreateAgentRequest {
        name: "catalog-agent".to_string(),
        description: None,
        prompt: None,
        secrets: vec![],
        skills: vec![],
        base_model: None,
        environment_id: None,
    };

    let agent =
        block_on(server_api.create_agent(request, request_scope_for_team(team_uid))).unwrap();

    assert_eq!(agent.uid, "agent-1");
}

#[test]
fn list_skills_sends_selected_team_header() {
    let team_uid = ServerId::from(9);
    let _request = {
        let mut server = warp_core::channel::ChannelState::mock_server();
        server
            .mock("GET", "/api/v1/agent")
            .match_header(TEAM_UID_HEADER, team_uid.to_string().as_str())
            .with_status(200)
            .with_body(r#"{"agents":[]}"#)
            .create()
    };
    let server_api = ServerApi::new_for_test();

    let skills = block_on(server_api.list_skills(None, request_scope_for_team(team_uid))).unwrap();

    assert!(skills.is_empty());
}

#[test]
fn list_memory_stores_sends_selected_team_header() {
    let team_uid = ServerId::from(10);
    let _request = {
        let mut server = warp_core::channel::ChannelState::mock_server();
        server
            .mock("GET", "/api/v1/memory_stores")
            .match_header(TEAM_UID_HEADER, team_uid.to_string().as_str())
            .with_status(200)
            .with_body(r#"{"memory_stores":[]}"#)
            .create()
    };
    let server_api = ServerApi::new_for_test();

    let stores = block_on(server_api.list_memory_stores(request_scope_for_team(team_uid))).unwrap();

    assert!(stores.is_empty());
}

#[test]
fn list_agents_omits_team_header_for_personal_scope() {
    let _request = {
        let mut server = warp_core::channel::ChannelState::mock_server();
        server
            .mock("GET", "/api/v1/agent/identities")
            .match_header(TEAM_UID_HEADER, Matcher::Missing)
            .with_status(200)
            .with_body(r#"{"agents":[]}"#)
            .create()
    };
    let server_api = ServerApi::new_for_test();

    let agents =
        block_on(server_api.list_agents(RequestTeamScope::from_scope(&TeamlessScopeForTest)))
            .unwrap();

    assert!(agents.is_empty());
}

#[test]
fn ambient_agent_headers_for_task_overrides_existing_cloud_agent_header() {
    let server_api = ServerApi::new_for_test();
    let ambient_task_id = "550e8400-e29b-41d4-a716-446655440000".parse().unwrap();
    let task_scoped_id = "123e4567-e89b-12d3-a456-426614174000".parse().unwrap();

    server_api.set_ambient_agent_task_id(Some(ambient_task_id));

    let cloud_agent_headers: Vec<_> =
        block_on(server_api.ambient_agent_headers_for_task(&task_scoped_id))
            .unwrap()
            .into_iter()
            .filter(|(name, _)| *name == CLOUD_AGENT_ID_HEADER)
            .collect();

    assert_eq!(
        cloud_agent_headers,
        vec![(
            CLOUD_AGENT_ID_HEADER.to_string(),
            task_scoped_id.to_string()
        )]
    );
}

#[test]
fn list_agent_runs_sends_selected_team_header() {
    let team_uid = ServerId::from(123);
    let scope = RequestTeamScope::from_scope(&TeamContextForOperation::new_for_test(team_uid));
    let _request = {
        let mut server = warp_core::channel::ChannelState::mock_server();
        server
            .mock("GET", "/api/v1/agent/runs")
            .match_header(TEAM_UID_HEADER, team_uid.to_string().as_str())
            .with_status(200)
            .with_body(r#"{"runs":[]}"#)
            .create()
    };
    let server_api = ServerApi::new_for_test();

    block_on(
        server_api.get_public_api_with_team_scope::<serde_json::Value>("agent/runs", Some(scope)),
    )
    .unwrap();
}

#[test]
fn list_agent_runs_omits_team_header_for_teamless_scope() {
    let scope = RequestTeamScope::from_scope(&TeamlessScopeForTest);
    let _request = {
        let mut server = warp_core::channel::ChannelState::mock_server();
        server
            .mock("GET", "/api/v1/agent/runs")
            .match_header(TEAM_UID_HEADER, Matcher::Missing)
            .with_status(200)
            .with_body(r#"{"runs":[]}"#)
            .create()
    };
    let server_api = ServerApi::new_for_test();

    block_on(
        server_api.get_public_api_with_team_scope::<serde_json::Value>("agent/runs", Some(scope)),
    )
    .unwrap();
}

#[test]
fn send_message_serialization_distinguishes_empty_and_absent_github_attribution() {
    let mut request = SendAgentMessageRequest {
        delegated_github_coauthor_user_uid: Some("delegated-human".to_string()),
        to: vec!["child".to_string()],
        subject: "Follow-up".to_string(),
        body: "Continue".to_string(),
        sender_run_id: "parent-run".to_string(),
    };
    let value = serde_json::to_value(&request).unwrap();
    assert_eq!(
        value["delegated_github_coauthor_user_uid"],
        "delegated-human"
    );

    request.delegated_github_coauthor_user_uid = Some(String::new());
    let value = serde_json::to_value(&request).unwrap();
    assert_eq!(value["delegated_github_coauthor_user_uid"], "");

    request.delegated_github_coauthor_user_uid = None;
    let value = serde_json::to_value(&request).unwrap();
    assert!(value.get("delegated_github_coauthor_user_uid").is_none());
}

#[test]
fn spawn_agent_request_serializes_explicit_personal_ownership() {
    let request = SpawnAgentRequest {
        delegated_github_coauthor_user_uid: None,
        metadata: Default::default(),
        prompt: Some("hello".to_string()),
        mode: UserQueryMode::Normal,
        config: None,
        title: None,
        team: Some(false),
        agent_identity_uid: None,
        skill: None,
        attachments: vec![],
        interactive: None,
        parent_run_id: None,
        runtime_skills: vec![],
        referenced_attachments: vec![],
        conversation_id: None,
        initial_snapshot_token: None,
        snapshot_disabled: None,
        orchestration_handoff: None,
    };
    let value = serde_json::to_value(request).unwrap();
    assert_eq!(
        value.get("team").and_then(|value| value.as_bool()),
        Some(false)
    );
}

#[test]
fn spawn_agent_request_serializes_agent_uid_as_agent_identity_uid() {
    let request = SpawnAgentRequest {
        delegated_github_coauthor_user_uid: None,
        metadata: Default::default(),
        prompt: Some("hello".to_string()),
        mode: UserQueryMode::Normal,
        config: None,
        title: None,
        team: None,
        agent_identity_uid: Some("agent_123".to_string()),
        skill: None,
        attachments: vec![],
        interactive: None,
        parent_run_id: None,
        runtime_skills: vec![],
        referenced_attachments: vec![],
        conversation_id: None,
        initial_snapshot_token: None,
        snapshot_disabled: None,
        orchestration_handoff: None,
    };

    let value = serde_json::to_value(&request).unwrap();

    assert_eq!(
        value.get("agent_identity_uid").and_then(|v| v.as_str()),
        Some("agent_123")
    );
    assert!(value.get("agent_uid").is_none());
}

#[test]
fn connected_self_hosted_workers_path_uses_public_api_route() {
    assert_eq!(
        CONNECTED_SELF_HOSTED_WORKERS_PATH,
        "agent/connected-self-hosted-workers"
    );
}

#[test]
fn list_connected_self_hosted_workers_sends_selected_team_header() {
    let team_uid = ServerId::from(124);
    let _request = {
        let mut server = warp_core::channel::ChannelState::mock_server();
        server
            .mock("GET", "/api/v1/agent/connected-self-hosted-workers")
            .match_header(TEAM_UID_HEADER, team_uid.to_string().as_str())
            .with_status(200)
            .with_body(r#"{"workers":[]}"#)
            .create()
    };
    let server_api = ServerApi::new_for_test();

    let response =
        block_on(server_api.list_connected_self_hosted_workers(request_scope_for_team(team_uid)))
            .unwrap();

    assert!(response.workers.is_empty());
}

#[test]
fn deserialize_connected_self_hosted_workers_response() {
    let json = r#"{
        "workers": [
            {
                "worker_host": "worker-2",
                "connection_count": 2,
                "connected_at": "2026-05-18T19:00:00Z",
                "last_seen_at": "2026-05-18T19:05:00Z"
            },
            {
                "worker_host": "worker-1",
                "connection_count": 1,
                "connected_at": "2026-05-18T18:00:00Z",
                "last_seen_at": "2026-05-18T18:05:00Z"
            }
        ]
    }"#;

    let response: ListConnectedSelfHostedWorkersResponse = serde_json::from_str(json).unwrap();

    assert_eq!(
        response.workers,
        vec![
            ConnectedSelfHostedWorker {
                worker_host: "worker-2".to_string(),
                connection_count: 2,
                connected_at: "2026-05-18T19:00:00Z".to_string(),
                last_seen_at: "2026-05-18T19:05:00Z".to_string(),
            },
            ConnectedSelfHostedWorker {
                worker_host: "worker-1".to_string(),
                connection_count: 1,
                connected_at: "2026-05-18T18:00:00Z".to_string(),
                last_seen_at: "2026-05-18T18:05:00Z".to_string(),
            },
        ]
    );
}

#[test]
fn spawn_agent_request_omits_prompt_when_none() {
    let request = SpawnAgentRequest {
        delegated_github_coauthor_user_uid: None,
        metadata: Default::default(),
        prompt: None,
        mode: UserQueryMode::Normal,
        config: None,
        title: None,
        team: None,
        agent_identity_uid: None,
        skill: None,
        attachments: vec![],
        interactive: None,
        parent_run_id: None,
        runtime_skills: vec![],
        referenced_attachments: vec![],
        conversation_id: None,
        initial_snapshot_token: None,
        snapshot_disabled: None,
        orchestration_handoff: None,
    };

    let value = serde_json::to_value(&request).unwrap();

    assert!(value.get("prompt").is_none());
}

#[test]
fn test_deserialize_file_artifact_download_response() {
    let json = r#"{
        "artifact_uid": "artifact-123",
        "artifact_type": "FILE",
        "created_at": "2024-01-15T10:30:00Z",
        "data": {
            "download_url": "https://storage.example.com/report.txt",
            "expires_at": "2024-01-15T11:30:00Z",
            "content_type": "text/plain",
            "filepath": "outputs/report.txt",
            "filename": "report.txt",
            "description": "daily summary",
            "size_bytes": 42
        }
    }"#;

    let artifact: ArtifactDownloadResponse = serde_json::from_str(json).unwrap();

    let ArtifactDownloadResponse::File { common, data } = artifact else {
        panic!("expected File artifact download response");
    };
    assert_eq!(common.artifact_uid, "artifact-123");
    assert_eq!(common.created_at.to_rfc3339(), "2024-01-15T10:30:00+00:00");
    assert_eq!(data.download_url, "https://storage.example.com/report.txt");
    assert_eq!(data.expires_at.to_rfc3339(), "2024-01-15T11:30:00+00:00");
    assert_eq!(data.content_type, "text/plain");
    assert_eq!(data.filepath, "outputs/report.txt");
    assert_eq!(data.filename, "report.txt");
    assert_eq!(data.description.as_deref(), Some("daily summary"));
    assert_eq!(data.size_bytes, Some(42));
}

#[test]
fn test_deserialize_screenshot_artifact_download_response() {
    let json = r#"{
        "artifact_uid": "screenshot-123",
        "artifact_type": "SCREENSHOT",
        "created_at": "2024-01-15T10:30:00Z",
        "data": {
            "download_url": "https://storage.example.com/screenshot.png",
            "expires_at": "2024-01-15T11:30:00Z",
            "content_type": "image/png",
            "description": "dashboard screenshot"
        }
    }"#;

    let artifact: ArtifactDownloadResponse = serde_json::from_str(json).unwrap();

    let ArtifactDownloadResponse::Screenshot { common, data } = artifact else {
        panic!("expected Screenshot artifact download response");
    };
    assert_eq!(common.artifact_uid, "screenshot-123");
    assert_eq!(common.created_at.to_rfc3339(), "2024-01-15T10:30:00+00:00");
    assert_eq!(
        data.download_url,
        "https://storage.example.com/screenshot.png"
    );
    assert_eq!(data.expires_at.to_rfc3339(), "2024-01-15T11:30:00+00:00");
    assert_eq!(data.content_type, "image/png");
    assert_eq!(data.description.as_deref(), Some("dashboard screenshot"));
}

#[test]
fn test_deserialize_plan_artifact() {
    let json = r#"{
        "created_at": "2024-01-15T10:30:00Z",
        "artifact_type": "PLAN",
        "data": {
            "document_uid": "doc-uid-123",
            "notebook_uid": "1234567890123456789012",
            "title": "My Plan"
        }
    }"#;

    let artifact: Artifact = serde_json::from_str(json).unwrap();

    let Artifact::Plan {
        document_uid,
        notebook_uid,
        title,
    } = &artifact
    else {
        panic!("expected Plan artifact");
    };
    assert_eq!(document_uid, "doc-uid-123");
    assert_eq!(
        notebook_uid.as_ref().map(|n| n.to_string()),
        Some("1234567890123456789012".to_string())
    );
    assert_eq!(*title, Some("My Plan".to_string()));
}

#[test]
fn test_deserialize_pull_request_artifact() {
    let json = r#"{
        "created_at": "2024-01-15T10:30:00Z",
        "artifact_type": "PULL_REQUEST",
        "data": {
            "url": "https://github.com/org/repo/pull/42",
            "branch": "feature-branch"
        }
    }"#;

    let artifact: Artifact = serde_json::from_str(json).unwrap();

    let Artifact::PullRequest {
        url,
        branch,
        repo,
        number,
    } = &artifact
    else {
        panic!("expected PullRequest artifact");
    };
    assert_eq!(url, "https://github.com/org/repo/pull/42");
    assert_eq!(branch, "feature-branch");
    assert_eq!(*repo, Some("repo".to_string()));
    assert_eq!(*number, Some(42));
}

#[test]
fn test_deserialize_pull_request_non_github_url() {
    let json = r#"{
        "created_at": "2024-01-15T10:30:00Z",
        "artifact_type": "PULL_REQUEST",
        "data": {
            "url": "https://gitlab.com/org/repo/merge_requests/42",
            "branch": "feature-branch"
        }
    }"#;

    let artifact: Artifact = serde_json::from_str(json).unwrap();

    let Artifact::PullRequest { repo, number, .. } = &artifact else {
        panic!("expected PullRequest artifact");
    };
    assert_eq!(*repo, None);
    assert_eq!(*number, None);
}

#[test]
fn test_deserialize_plan_artifact_with_optional_fields_missing() {
    let json = r#"{
        "created_at": "2024-01-15T10:30:00Z",
        "artifact_type": "PLAN",
        "data": {
            "document_uid": "doc-uid-123",
            "notebook_uid": "abcdefghijklmnopqrstuv"
        }
    }"#;

    let artifact: Artifact = serde_json::from_str(json).unwrap();

    let Artifact::Plan {
        document_uid,
        notebook_uid,
        title,
    } = &artifact
    else {
        panic!("expected Plan artifact");
    };
    assert_eq!(document_uid, "doc-uid-123");
    assert_eq!(
        notebook_uid.as_ref().map(|n| n.to_string()),
        Some("abcdefghijklmnopqrstuv".to_string())
    );
    assert!(title.is_none());
}

#[test]
fn test_deserialize_list_tasks_response_with_artifacts() {
    let json = r#"{
        "runs": [
            {
                "task_id": "550e8400-e29b-41d4-a716-446655440000",
                "title": "Test Task",
                "state": "SUCCEEDED",
                "prompt": "test prompt",
                "created_at": "2024-01-15T10:00:00Z",
                "updated_at": "2024-01-15T10:30:00Z",
                "is_sandbox_running": true,
                "artifacts": [
                    {
                        "created_at": "2024-01-15T10:20:00Z",
                        "artifact_type": "PLAN",
                        "data": {
                            "document_uid": "doc-1",
                            "notebook_uid": "xyz1234567890123456789",
                            "title": "Plan Title"
                        }
                    },
                    {
                        "created_at": "2024-01-15T10:25:00Z",
                        "artifact_type": "PULL_REQUEST",
                        "data": {
                            "url": "https://github.com/org/repo/pull/1",
                            "branch": "main"
                        }
                    },
                    {
                        "created_at": "2024-01-15T10:27:00Z",
                        "artifact_type": "FILE",
                        "data": {
                            "artifact_uid": "artifact-file-1",
                            "filepath": "outputs/report.txt",
                            "filename": "report.txt",
                            "mime_type": "text/plain",
                            "description": "Daily summary",
                            "size_bytes": 42
                        }
                    }
                ]
            }
        ]
    }"#;

    let response: ListRunsResponse = serde_json::from_str(json).unwrap();

    assert_eq!(response.runs.len(), 1);
    let task = &response.runs[0];
    assert_eq!(
        task.task_id.to_string(),
        "550e8400-e29b-41d4-a716-446655440000"
    );
    assert_eq!(task.artifacts.len(), 3);

    // Check first artifact (Plan)
    let Artifact::Plan {
        document_uid,
        title,
        ..
    } = &task.artifacts[0]
    else {
        panic!("expected Plan artifact");
    };
    assert_eq!(document_uid, "doc-1");
    assert_eq!(*title, Some("Plan Title".to_string()));

    // Check second artifact (PullRequest)
    let Artifact::PullRequest {
        url,
        branch,
        repo,
        number,
        ..
    } = &task.artifacts[1]
    else {
        panic!("expected PullRequest artifact");
    };
    assert_eq!(url, "https://github.com/org/repo/pull/1");
    assert_eq!(branch, "main");
    assert_eq!(*repo, Some("repo".to_string()));
    assert_eq!(*number, Some(1));

    let Artifact::File {
        artifact_uid,
        filepath,
        filename,
        mime_type,
        description,
        size_bytes,
    } = &task.artifacts[2]
    else {
        panic!("expected File artifact");
    };
    assert_eq!(artifact_uid, "artifact-file-1");
    assert_eq!(filepath, "outputs/report.txt");
    assert_eq!(filename, "report.txt");
    assert_eq!(mime_type, "text/plain");
    assert_eq!(*description, Some("Daily summary".to_string()));
    assert_eq!(*size_bytes, Some(42));
}

#[test]
fn test_deserialize_list_tasks_response_empty_artifacts() {
    let json = r#"{
        "runs": [
            {
                "task_id": "550e8400-e29b-41d4-a716-446655440001",
                "title": "Test Task",
                "state": "INPROGRESS",
                "prompt": "test prompt",
                "created_at": "2024-01-15T10:00:00Z",
                "updated_at": "2024-01-15T10:30:00Z",
                "is_sandbox_running": true,
                "artifacts": []
            }
        ]
    }"#;

    let response: ListRunsResponse = serde_json::from_str(json).unwrap();

    assert_eq!(response.runs.len(), 1);
    assert!(response.runs[0].artifacts.is_empty());
}

#[test]
fn test_deserialize_list_tasks_response_missing_artifacts_field() {
    // Server may not include artifacts field at all for older responses
    let json = r#"{
        "runs": [
            {
                "task_id": "550e8400-e29b-41d4-a716-446655440002",
                "title": "Test Task",
                "state": "QUEUED",
                "prompt": "test prompt",
                "created_at": "2024-01-15T10:00:00Z",
                "updated_at": "2024-01-15T10:30:00Z",
                "is_sandbox_running": true
            }
        ]
    }"#;

    let response: ListRunsResponse = serde_json::from_str(json).unwrap();

    assert_eq!(response.runs.len(), 1);
    assert!(response.runs[0].artifacts.is_empty());
}

#[test]
fn test_deserialize_artifacts_skips_invalid_items() {
    // deserialize_artifacts should skip invalid items and keep valid ones
    let json = r#"{
        "runs": [
            {
                "task_id": "550e8400-e29b-41d4-a716-446655440000",
                "title": "Test Task",
                "state": "SUCCEEDED",
                "prompt": "test prompt",
                "created_at": "2024-01-15T10:00:00Z",
                "updated_at": "2024-01-15T10:30:00Z",
                "is_sandbox_running": true,
                "artifacts": [
                    {
                        "created_at": "2024-01-15T10:20:00Z",
                        "artifact_type": "PLAN",
                        "data": {
                            "document_uid": "valid-doc",
                            "notebook_uid": "validnotebook123456789",
                            "title": "Valid Plan"
                        }
                    },
                    {
                        "created_at": "2024-01-15T10:25:00Z",
                        "artifact_type": "UNKNOWN_TYPE",
                        "data": {
                            "some_field": "value"
                        }
                    },
                    {
                        "created_at": "2024-01-15T10:30:00Z",
                        "artifact_type": "PULL_REQUEST",
                        "data": {
                            "url": "https://github.com/org/repo/pull/1",
                            "branch": "main"
                        }
                    }
                ]
            }
        ]
    }"#;

    let response: ListRunsResponse = serde_json::from_str(json).unwrap();

    assert_eq!(response.runs.len(), 1);
    // Invalid artifact skipped, valid ones kept
    assert_eq!(response.runs[0].artifacts.len(), 2);
    assert!(matches!(
        response.runs[0].artifacts[0],
        Artifact::Plan { .. }
    ));
    assert!(matches!(
        response.runs[0].artifacts[1],
        Artifact::PullRequest { .. }
    ));
}

#[test]
fn test_deserialize_artifacts_all_invalid_returns_empty() {
    // When all artifacts are invalid, result should be empty vec
    let json = r#"{
        "runs": [
            {
                "task_id": "550e8400-e29b-41d4-a716-446655440000",
                "title": "Test Task",
                "state": "SUCCEEDED",
                "prompt": "test prompt",
                "created_at": "2024-01-15T10:00:00Z",
                "updated_at": "2024-01-15T10:30:00Z",
                "is_sandbox_running": true,
                "artifacts": [
                    {
                        "created_at": "2024-01-15T10:20:00Z",
                        "artifact_type": "UNKNOWN_TYPE",
                        "data": {}
                    }
                ]
            }
        ]
    }"#;

    let response: ListRunsResponse = serde_json::from_str(json).unwrap();

    assert_eq!(response.runs.len(), 1);
    assert!(response.runs[0].artifacts.is_empty());
}

#[test]
fn test_deserialize_artifact_missing_data_field() {
    let json = r#"{
        "created_at": "2024-01-15T10:30:00Z",
        "artifact_type": "PLAN"
    }"#;

    let result = serde_json::from_str::<Artifact>(json);
    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("missing field"));
}

#[test]
fn test_deserialize_artifact_invalid_plan_data() {
    // Missing required `document_uid` field should fail deserialization
    let json = r#"{
        "created_at": "2024-01-15T10:30:00Z",
        "artifact_type": "PLAN",
        "data": {
            "title": "Only title, no document_uid"
        }
    }"#;

    let result = serde_json::from_str::<Artifact>(json);
    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("missing field"));
}

#[test]
fn test_deserialize_artifact_invalid_pr_data() {
    let json = r#"{
        "created_at": "2024-01-15T10:30:00Z",
        "artifact_type": "PULL_REQUEST",
        "data": {
            "url": "https://github.com/org/repo/pull/1"
        }
    }"#;

    let result = serde_json::from_str::<Artifact>(json);
    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("missing field"));
}

#[test]
fn test_deserialize_artifact_unknown_variant() {
    let json = r#"{
        "created_at": "2024-01-15T10:30:00Z",
        "artifact_type": "UNKNOWN_TYPE",
        "data": {
            "some_field": "value"
        }
    }"#;

    let result = serde_json::from_str::<Artifact>(json);
    assert!(result.is_err());
    let error_msg = result.unwrap_err().to_string();
    assert!(error_msg.contains("unknown variant"));
}

// ---------------------------------------------------------------------------------------------------------------------
//  Tests for resilient task list deserialization (skipping malformed tasks while tolerating unknown states)
// ---------------------------------------------------------------------------------------------------------------------

#[test]
fn test_deserialize_list_tasks_skips_invalid_task() {
    // One valid task and one invalid task (missing required field)
    let json = r#"{
        "runs": [
            {
                "task_id": "550e8400-e29b-41d4-a716-446655440000",
                "title": "Valid Task",
                "state": "SUCCEEDED",
                "prompt": "test prompt",
                "created_at": "2024-01-15T10:00:00Z",
                "updated_at": "2024-01-15T10:30:00Z",
                "is_sandbox_running": true
            },
            {
                "task_id": "550e8400-e29b-41d4-a716-446655440001",
                "title": "Invalid Task",
                "state": "INPROGRESS"
            }
        ]
    }"#;

    let response: ListRunsResponse = serde_json::from_str(json).unwrap();

    // Should only have the valid task
    assert_eq!(response.runs.len(), 1);
    assert_eq!(
        response.runs[0].task_id.to_string(),
        "550e8400-e29b-41d4-a716-446655440000"
    );
    assert_eq!(response.runs[0].title, "Valid Task");
}

#[test]
fn test_deserialize_list_tasks_error_and_blocked_states() {
    let json = r#"{
        "runs": [
            {
                "task_id": "550e8400-e29b-41d4-a716-446655440000",
                "title": "Errored Task",
                "state": "ERROR",
                "prompt": "test prompt",
                "created_at": "2024-01-15T10:00:00Z",
                "updated_at": "2024-01-15T10:30:00Z",
                "is_sandbox_running": false
            },
            {
                "task_id": "550e8400-e29b-41d4-a716-446655440001",
                "title": "Blocked Task",
                "state": "BLOCKED",
                "prompt": "test prompt",
                "created_at": "2024-01-15T10:00:00Z",
                "updated_at": "2024-01-15T10:30:00Z",
                "is_sandbox_running": false
            }
        ]
    }"#;

    let response: ListRunsResponse = serde_json::from_str(json).unwrap();
    assert_eq!(response.runs.len(), 2);
    assert_eq!(response.runs[0].state, AmbientAgentTaskState::Error);
    assert_eq!(response.runs[1].state, AmbientAgentTaskState::Blocked);
}

#[test]
fn test_deserialize_list_tasks_all_tasks_invalid_returns_empty() {
    // All tasks are missing required fields
    let json = r#"{
        "runs": [
            {
                "task_id": "550e8400-e29b-41d4-a716-446655440000",
                "title": "Missing State"
            },
            {
                "task_id": "550e8400-e29b-41d4-a716-446655440001",
                "state": "SUCCEEDED"
            }
        ]
    }"#;

    let response: ListRunsResponse = serde_json::from_str(json).unwrap();

    // Should return empty list, not fail
    assert_eq!(response.runs.len(), 0);
}

#[test]
fn test_deserialize_list_tasks_invalid_state_enum() {
    // Task with an unknown state enum value
    let json = r#"{
        "runs": [
            {
                "task_id": "550e8400-e29b-41d4-a716-446655440000",
                "title": "Valid Task",
                "state": "SUCCEEDED",
                "prompt": "test prompt",
                "created_at": "2024-01-15T10:00:00Z",
                "updated_at": "2024-01-15T10:30:00Z",
                "is_sandbox_running": true
            },
            {
                "task_id": "550e8400-e29b-41d4-a716-446655440001",
                "title": "Task with Invalid State",
                "state": "INVALID_STATE",
                "prompt": "test prompt",
                "created_at": "2024-01-15T10:00:00Z",
                "updated_at": "2024-01-15T10:30:00Z",
                "is_sandbox_running": true
            }
        ]
    }"#;

    let response: ListRunsResponse = serde_json::from_str(json).unwrap();

    // Unknown states should deserialize to AmbientAgentTaskState::Unknown.
    assert_eq!(response.runs.len(), 2);
    assert_eq!(response.runs[0].title, "Valid Task");
    assert_eq!(response.runs[1].title, "Task with Invalid State");
    assert_eq!(response.runs[1].state, AmbientAgentTaskState::Unknown);
}

#[test]
fn test_deserialize_list_tasks_corrupted_json_in_middle() {
    // Mix of valid and completely malformed JSON
    let json = r#"{
        "runs": [
            {
                "task_id": "550e8400-e29b-41d4-a716-446655440000",
                "title": "First Valid Task",
                "state": "SUCCEEDED",
                "prompt": "test prompt",
                "created_at": "2024-01-15T10:00:00Z",
                "updated_at": "2024-01-15T10:30:00Z",
                "is_sandbox_running": true
            },
            {
                "task_id": 12345,
                "title": 999,
                "state": true
            },
            {
                "task_id": "550e8400-e29b-41d4-a716-446655440002",
                "title": "Second Valid Task",
                "state": "INPROGRESS",
                "prompt": "test prompt 2",
                "created_at": "2024-01-15T11:00:00Z",
                "updated_at": "2024-01-15T11:30:00Z",
                "is_sandbox_running": false
            }
        ]
    }"#;

    let response: ListRunsResponse = serde_json::from_str(json).unwrap();

    // Should have both valid tasks, malformed one skipped
    assert_eq!(response.runs.len(), 2);
    assert_eq!(response.runs[0].title, "First Valid Task");
    assert_eq!(response.runs[1].title, "Second Valid Task");
}

#[test]
fn test_deserialize_list_runs_null_returns_empty() {
    let response: ListRunsResponse = serde_json::from_str(
        r#"{
            "as_of": "2026-10-20T20:19:11.750Z",
            "page_info": {"has_next_page": false},
            "runs": null,
            "team_uid": null
        }"#,
    )
    .unwrap();

    assert!(response.runs.is_empty());
}

#[test]
fn test_deserialize_list_runs_rejects_non_array() {
    assert!(serde_json::from_str::<ListRunsResponse>(r#"{"runs": {}}"#).is_err());
}

#[test]
fn test_deserialize_list_runs_requires_runs_field() {
    assert!(serde_json::from_str::<ListRunsResponse>(r#"{}"#).is_err());
}

#[test]
fn test_deserialize_list_tasks_empty_tasks_array() {
    // Empty tasks array should work fine
    let json = r#"{
        "runs": []
    }"#;

    let response: ListRunsResponse = serde_json::from_str(json).unwrap();
    assert_eq!(response.runs.len(), 0);
}

#[test]
fn test_deserialize_list_tasks_all_tasks_valid() {
    // Ensure we don't break the happy path
    let json = r#"{
        "runs": [
            {
                "task_id": "550e8400-e29b-41d4-a716-446655440000",
                "title": "Task 1",
                "state": "SUCCEEDED",
                "prompt": "test prompt",
                "created_at": "2024-01-15T10:00:00Z",
                "updated_at": "2024-01-15T10:30:00Z",
                "is_sandbox_running": true
            },
            {
                "task_id": "550e8400-e29b-41d4-a716-446655440001",
                "title": "Task 2",
                "state": "INPROGRESS",
                "prompt": "test prompt 2",
                "created_at": "2024-01-15T11:00:00Z",
                "updated_at": "2024-01-15T11:30:00Z",
                "is_sandbox_running": false
            },
            {
                "task_id": "550e8400-e29b-41d4-a716-446655440002",
                "title": "Task 3",
                "state": "FAILED",
                "prompt": "test prompt 3",
                "created_at": "2024-01-15T12:00:00Z",
                "updated_at": "2024-01-15T12:30:00Z",
                "is_sandbox_running": false
            }
        ]
    }"#;

    let response: ListRunsResponse = serde_json::from_str(json).unwrap();

    // All tasks should be present
    assert_eq!(response.runs.len(), 3);
    assert_eq!(response.runs[0].title, "Task 1");
    assert_eq!(response.runs[1].title, "Task 2");
    assert_eq!(response.runs[2].title, "Task 3");
}

// ---------------------------------------------------------------------------------------------------------------------
//  We test roundtripping serialize and deserialize since we use this for persisting artifacts for local conversations.
// ---------------------------------------------------------------------------------------------------------------------

#[test]
fn test_artifact_plan_serialize_deserialize_roundtrip() {
    let original = Artifact::Plan {
        document_uid: "doc-123".to_string(),
        notebook_uid: Some(NotebookId::from("notebook12345678901234".to_string())),
        title: Some("My Plan".to_string()),
    };

    let serialized = serde_json::to_string(&original).unwrap();
    let deserialized: Artifact = serde_json::from_str(&serialized).unwrap();

    assert_eq!(original, deserialized);
}

#[test]
fn test_deserialize_agent_message_headers() {
    let json = r#"[
        {
            "message_id": "message-1",
            "sender_run_id": "run-1",
            "subject": "Build finished",
            "sent_at": "2026-04-09T20:00:00Z",
            "delivered_at": "2026-04-09T20:01:00Z",
            "read_at": null
        }
    ]"#;

    let headers: Vec<AgentMessageHeader> = serde_json::from_str(json).unwrap();

    assert_eq!(headers.len(), 1);
    assert_eq!(headers[0].message_id, "message-1");
    assert_eq!(headers[0].sender_run_id, "run-1");
    assert_eq!(headers[0].subject, "Build finished");
    assert_eq!(headers[0].sent_at, "2026-04-09T20:00:00Z");
    assert_eq!(
        headers[0].delivered_at.as_deref(),
        Some("2026-04-09T20:01:00Z")
    );
    assert_eq!(headers[0].read_at, None);
}

#[test]
fn test_deserialize_read_agent_message_response_with_timestamps() {
    let json = r#"{
        "message_id": "message-1",
        "sender_run_id": "run-1",
        "subject": "Build finished",
        "body": "Everything passed.",
        "sent_at": "2026-04-09T20:00:00Z",
        "delivered_at": "2026-04-09T20:01:00Z",
        "read_at": "2026-04-09T20:02:00Z"
    }"#;

    let response: ReadAgentMessageResponse = serde_json::from_str(json).unwrap();

    assert_eq!(response.message_id, "message-1");
    assert_eq!(response.sender_run_id, "run-1");
    assert_eq!(response.subject, "Build finished");
    assert_eq!(response.body, "Everything passed.");
    assert_eq!(response.sent_at, "2026-04-09T20:00:00Z");
    assert_eq!(
        response.delivered_at.as_deref(),
        Some("2026-04-09T20:01:00Z")
    );
    assert_eq!(response.read_at.as_deref(), Some("2026-04-09T20:02:00Z"));
}

#[test]
fn test_deserialize_agent_run_events_with_optional_fields() {
    let json = r#"[
        {
            "event_type": "run_started",
            "run_id": "run-1",
            "ref_id": null,
            "execution_id": "exec-1",
            "occurred_at": "2026-04-09T20:00:00Z",
            "sequence": 7
        },
        {
            "event_type": "new_message",
            "run_id": "run-2",
            "ref_id": "message-9",
            "execution_id": null,
            "occurred_at": "2026-04-09T20:05:00Z",
            "sequence": 8
        }
    ]"#;

    let events: Vec<AgentRunEvent> = serde_json::from_str(json).unwrap();

    assert_eq!(events.len(), 2);
    assert_eq!(events[0].kind, AgentRunEventKind::LegacyStarted);
    assert_eq!(events[0].execution_id.as_deref(), Some("exec-1"));
    assert_eq!(events[0].ref_id, None);
    assert_eq!(events[0].sequence, 7);
    assert_eq!(events[1].kind, AgentRunEventKind::NewMessage);
    assert_eq!(events[1].ref_id.as_deref(), Some("message-9"));
    assert_eq!(events[1].execution_id, None);
    assert_eq!(events[1].sequence, 8);
}

#[test]
fn test_artifact_plan_serialize_deserialize_roundtrip_no_notebook_uid() {
    let original = Artifact::Plan {
        document_uid: "doc-123".to_string(),
        notebook_uid: None,
        title: Some("My Plan".to_string()),
    };

    let serialized = serde_json::to_string(&original).unwrap();
    let deserialized: Artifact = serde_json::from_str(&serialized).unwrap();

    assert_eq!(original, deserialized);
}

#[test]
fn test_artifact_pr_serialize_deserialize_roundtrip() {
    let original = Artifact::PullRequest {
        url: "https://github.com/org/repo/pull/42".to_string(),
        branch: "feature-branch".to_string(),
        repo: Some("repo".to_string()),
        number: Some(42),
    };

    let serialized = serde_json::to_string(&original).unwrap();
    let deserialized: Artifact = serde_json::from_str(&serialized).unwrap();

    // repo/number are re-derived from URL on deserialize, so should match
    assert_eq!(original, deserialized);
}

#[test]
fn test_artifact_file_serialize_deserialize_roundtrip() {
    let original = Artifact::File {
        artifact_uid: "artifact-file-1".to_string(),
        filepath: "outputs/report.txt".to_string(),
        filename: "report.txt".to_string(),
        mime_type: "text/plain".to_string(),
        description: Some("Daily summary".to_string()),
        size_bytes: Some(42),
    };

    let serialized = serde_json::to_string(&original).unwrap();
    let deserialized: Artifact = serde_json::from_str(&serialized).unwrap();

    assert_eq!(original, deserialized);
}

#[test]
fn test_artifact_vec_serialize_deserialize_roundtrip() {
    let original = vec![
        Artifact::Plan {
            document_uid: "doc-1".to_string(),
            notebook_uid: None,
            title: Some("Plan 1".to_string()),
        },
        Artifact::PullRequest {
            url: "https://github.com/org/repo/pull/1".to_string(),
            branch: "main".to_string(),
            repo: Some("repo".to_string()),
            number: Some(1),
        },
        Artifact::File {
            artifact_uid: "artifact-file-1".to_string(),
            filepath: "outputs/report.txt".to_string(),
            filename: "report.txt".to_string(),
            mime_type: "text/plain".to_string(),
            description: Some("Daily summary".to_string()),
            size_bytes: Some(42),
        },
    ];

    let serialized = serde_json::to_string(&original).unwrap();
    let deserialized: Vec<Artifact> = serde_json::from_str(&serialized).unwrap();

    assert_eq!(original, deserialized);
}

#[test]
fn build_list_agent_runs_url_empty_filter() {
    let url = build_list_agent_runs_url(10, &TaskListFilter::default());
    assert_eq!(url, "agent/runs?limit=10");
}

#[test]
fn build_list_agent_runs_url_all_fields() {
    let filter = TaskListFilter {
        creator_uid: Some("user-uid".to_string()),
        updated_after: Some(Utc.with_ymd_and_hms(2026, 4, 3, 12, 30, 0).unwrap()),
        created_after: Some(Utc.with_ymd_and_hms(2026, 4, 1, 0, 0, 0).unwrap()),
        created_before: Some(Utc.with_ymd_and_hms(2026, 4, 2, 0, 0, 0).unwrap()),
        states: Some(vec![
            AmbientAgentTaskState::Failed,
            AmbientAgentTaskState::Error,
        ]),
        source: Some(AgentSource::AgentWebhook),
        execution_location: Some(ExecutionLocation::Remote),
        environment_id: Some("env-123".to_string()),
        skill_spec: Some("owner/repo:SKILL.md".to_string()),
        schedule_id: Some("sched-1".to_string()),
        ancestor_run_id: Some("run-parent".to_string()),
        config_name: Some("nightly".to_string()),
        model_id: Some("claude-4-5".to_string()),
        artifact_type: Some(ArtifactType::PullRequest),
        search_query: Some("oz run".to_string()),
        sort_by: Some(RunSortBy::CreatedAt),
        sort_order: Some(RunSortOrder::Asc),
        cursor: Some("abcd==".to_string()),
    };

    let url = build_list_agent_runs_url(42, &filter);
    assert_eq!(
        url,
        "agent/runs?limit=42\
         &creator=user-uid\
         &updated_after=2026-04-03T12%3A30%3A00%2B00%3A00\
         &created_after=2026-04-01T00%3A00%3A00%2B00%3A00\
         &created_before=2026-04-02T00%3A00%3A00%2B00%3A00\
         &state=FAILED\
         &state=ERROR\
         &source=API\
         &execution_location=REMOTE\
         &environment_id=env-123\
         &skill_spec=owner%2Frepo%3ASKILL.md\
         &schedule_id=sched-1\
         &ancestor_run_id=run-parent\
         &name=nightly\
         &model_id=claude-4-5\
         &artifact_type=PULL_REQUEST\
         &q=oz%20run\
         &sort_by=created_at\
         &sort_order=asc\
         &cursor=abcd%3D%3D"
    );
}

#[test]
fn build_list_agent_runs_url_repeats_state_filter() {
    let filter = TaskListFilter {
        states: Some(vec![
            AmbientAgentTaskState::Queued,
            AmbientAgentTaskState::InProgress,
            AmbientAgentTaskState::Succeeded,
        ]),
        ..TaskListFilter::default()
    };
    let url = build_list_agent_runs_url(5, &filter);
    assert_eq!(
        url,
        "agent/runs?limit=5&state=QUEUED&state=INPROGRESS&state=SUCCEEDED"
    );
}

#[test]
fn build_list_agent_runs_url_skips_unknown_state() {
    // The deserializer keeps `Unknown` for forward compatibility, but we shouldn't send it to
    // the server as a filter value.
    let filter = TaskListFilter {
        states: Some(vec![
            AmbientAgentTaskState::Unknown,
            AmbientAgentTaskState::Succeeded,
        ]),
        ..TaskListFilter::default()
    };
    let url = build_list_agent_runs_url(1, &filter);
    assert_eq!(url, "agent/runs?limit=1&state=SUCCEEDED");
}

#[test]
fn build_list_agent_runs_url_routes_to_runs_not_tasks() {
    let url = build_list_agent_runs_url(10, &TaskListFilter::default());
    assert!(url.starts_with("agent/runs?"));
    assert!(!url.starts_with("agent/tasks"));
}

#[test]
fn build_run_followup_url_routes_to_run_followups() {
    let run_id = "550e8400-e29b-41d4-a716-446655440000".parse().unwrap();
    assert_eq!(
        build_run_followup_url(&run_id),
        "agent/runs/550e8400-e29b-41d4-a716-446655440000/followups"
    );
}

#[test]
fn serialize_run_followup_request() {
    let request = RunFollowupRequest {
        message: "continue from here".to_string(),
    };

    let json = serde_json::to_value(request).unwrap();

    assert_eq!(
        json,
        serde_json::json!({
            "message": "continue from here",
        })
    );
}

#[test]
fn build_fork_conversation_url_routes_to_conversation_fork() {
    assert_eq!(
        build_fork_conversation_url("550e8400-e29b-41d4-a716-446655440000"),
        "agent/conversations/550e8400-e29b-41d4-a716-446655440000/fork"
    );
}

#[test]
fn build_fork_conversation_url_escapes_path_param() {
    assert_eq!(
        build_fork_conversation_url("conversation/with spaces"),
        "agent/conversations/conversation%2Fwith%20spaces/fork"
    );
}

#[test]
fn deserialize_fork_conversation_response() {
    let response: ForkConversationResponse = serde_json::from_value(serde_json::json!({
        "forked_conversation_id": "abcdef01-2345-6789-abcd-ef0123456789",
    }))
    .unwrap();
    assert_eq!(
        response.forked_conversation_id,
        "abcdef01-2345-6789-abcd-ef0123456789"
    );
}

/// Verbatim prepare-upload response bodies, captured by marshalling the
/// handler's own `PrepareAttachmentUploadsResponse` in warp-server. Hand-written
/// approximations hid two mismatches that the real bytes exposed, so keep these
/// literal rather than rebuilding them with `serde_json::json!`.
const S3_FORM_PREPARE_RESPONSE: &str = r#"{"attachments":[{"attachment_id":"7b1f1f6c-2f5c-4c3e-9c3a-6a1a3d9f0001","upload_target":{"fields":[{"name":"key","value":{"kind":"static","value":"task-1/7b1f1f6c-2f5c-4c3e-9c3a-6a1a3d9f0001"}},{"name":"x-amz-checksum-crc32c","value":{"kind":"content_crc32c"}},{"name":"file","value":{"kind":"content_data"}}],"headers":null,"method":"POST","url":"UPLOAD_URL"},"upload_url":"UPLOAD_URL"}]}"#;

const PUT_PREPARE_RESPONSE: &str = r#"{"attachments":[{"attachment_id":"7b1f1f6c-2f5c-4c3e-9c3a-6a1a3d9f0001","upload_target":{"fields":[],"headers":{"Content-Type":"image/png"},"method":"PUT","url":"UPLOAD_URL"},"upload_url":"UPLOAD_URL"}]}"#;

/// What a server that predates `upload_target` returns.
const LEGACY_PREPARE_RESPONSE: &str = r#"{"attachments":[{"attachment_id":"7b1f1f6c-2f5c-4c3e-9c3a-6a1a3d9f0001","upload_url":"UPLOAD_URL"}]}"#;

fn parse_prepare_response(body: &str, upload_url: &str) -> PrepareAttachmentUploadsResponse {
    serde_json::from_str(&body.replace("UPLOAD_URL", upload_url)).unwrap()
}

#[test]
fn prepare_attachment_uploads_response_parses_s3_form_upload_target() {
    let response = parse_prepare_response(S3_FORM_PREPARE_RESPONSE, "https://s3.test/bucket");

    let target = response.attachments[0].resolve_upload_target("image/png");
    assert_eq!(target.method, "POST");
    assert_eq!(target.url, "https://s3.test/bucket");
    assert!(target.headers.is_empty());
    assert_eq!(
        target
            .fields
            .iter()
            .map(|field| field.name.as_str())
            .collect_vec(),
        vec!["key", "x-amz-checksum-crc32c", "file"]
    );
    assert!(matches!(
        target.fields[1].value,
        UploadFieldValue::ContentCrc32C
    ));
    assert!(matches!(
        target.fields[2].value,
        UploadFieldValue::ContentData
    ));
}

#[test]
fn prepare_attachment_uploads_response_prefers_upload_target_over_upload_url() {
    let response = parse_prepare_response(PUT_PREPARE_RESPONSE, "https://gcs.test/bucket/file");

    let target = response.attachments[0].resolve_upload_target("application/octet-stream");
    assert_eq!(target.method, "PUT");
    assert_eq!(target.url, "https://gcs.test/bucket/file");
    // The presigned URL is only valid for the type it was signed with, so the
    // server's header wins over the caller's content type.
    assert_eq!(target.headers.get("Content-Type").unwrap(), "image/png");
}

#[test]
fn prepare_attachment_uploads_response_falls_back_to_upload_url() {
    let response = parse_prepare_response(LEGACY_PREPARE_RESPONSE, "https://gcs.test/bucket/file");

    let attachment = &response.attachments[0];
    assert!(attachment.upload_target.is_none());

    let target = attachment.resolve_upload_target("image/png");
    assert_eq!(target.method, "PUT");
    assert_eq!(target.url, "https://gcs.test/bucket/file");
    assert_eq!(target.headers.get("Content-Type").unwrap(), "image/png");
    assert!(target.fields.is_empty());
}

/// Upload `b"attachment bytes"` to the target the response's first attachment
/// resolves to, the way the attachment upload path does.
fn upload_first_attachment(body: &str, upload_url: &str) {
    let response = parse_prepare_response(body, upload_url);
    let target = response.attachments[0].resolve_upload_target("image/png");

    block_on(upload_to_target(
        &http_client::Client::new_for_test(),
        &target,
        b"attachment bytes".to_vec(),
    ))
    .unwrap();
}

/// A form-POST target must be uploaded as a multipart form. Uploading its URL
/// with a plain PUT — what the client did before it read `upload_target` — is
/// rejected by S3, so self-hosted S3 teams could not attach files at all.
#[test]
fn s3_form_upload_target_is_uploaded_as_a_multipart_post() {
    let mut server = Server::new();
    let storage = server
        .mock("POST", "/s3/bucket")
        .match_header(
            "content-type",
            Matcher::Regex("^multipart/form-data; boundary=.+".to_string()),
        )
        .match_body(Matcher::AllOf(vec![
            Matcher::Regex(
                r#"name="key"\r\n\r\ntask-1/7b1f1f6c-2f5c-4c3e-9c3a-6a1a3d9f0001\r\n"#.to_string(),
            ),
            Matcher::Regex(r#"name="x-amz-checksum-crc32c""#.to_string()),
            Matcher::Regex(r#"name="file"[\s\S]*attachment bytes"#.to_string()),
        ]))
        .with_status(204)
        .create();

    upload_first_attachment(
        S3_FORM_PREPARE_RESPONSE,
        &format!("{}/s3/bucket", server.url()),
    );

    storage.assert();
}

#[test]
fn upload_url_fallback_is_uploaded_as_a_put_with_its_content_type() {
    let mut server = Server::new();
    let storage = server
        .mock("PUT", "/gcs/task-1/file")
        .match_header("content-type", "image/png")
        .match_body("attachment bytes")
        .with_status(200)
        .create();

    upload_first_attachment(
        LEGACY_PREPARE_RESPONSE,
        &format!("{}/gcs/task-1/file", server.url()),
    );

    storage.assert();
}

#[test]
fn unknown_git_credential_schema_error_matches_undeployed_partial_refresh_fields() {
    assert!(is_unknown_git_credential_schema_error(
        &TaskGitCredentialsError::Request(anyhow::anyhow!(
            "Cannot query field \"failedHosts\" on type \"TaskGitCredentialsOutput\""
        ))
    ));
    assert!(is_unknown_git_credential_schema_error(
        &TaskGitCredentialsError::Request(anyhow::anyhow!(
            "Unknown argument \"acceptsPartialRefresh\" on field \"taskGitCredentials\""
        ))
    ));
    assert!(is_unknown_git_credential_schema_error(
        &TaskGitCredentialsError::Request(anyhow::anyhow!(
            "Cannot query field \"refreshAfter\" on type \"TaskGitCredential\""
        ))
    ));
    assert!(!is_unknown_git_credential_schema_error(
        &TaskGitCredentialsError::Request(anyhow::anyhow!("Failed to fetch task git credentials"))
    ));
}

#[cfg(unix)]
fn non_zero_exit_status() -> std::process::ExitStatus {
    use std::os::unix::process::ExitStatusExt;
    std::process::ExitStatus::from_raw(256)
}

#[cfg(windows)]
fn non_zero_exit_status() -> std::process::ExitStatus {
    use std::os::windows::process::ExitStatusExt;
    std::process::ExitStatus::from_raw(1)
}

#[test]
fn task_git_credentials_request_error_preserves_sanitized_category_without_leaking_secrets() {
    use warp_graphql::client::GraphQLError;
    use warp_isolation_platform::IsolationPlatformError;
    use warp_server_client::HttpStatusError;
    use warp_server_client::auth::UserAuthenticationError;
    use warp_server_client::graphql_helpers::AUTH_REJECTED_MESSAGE;

    let secret = "super-secret-token-value";
    let cases: Vec<(anyhow::Error, &str)> = vec![
        (
            IsolationPlatformError::NoIsolationPlatformDetected.into(),
            "Failed to fetch task git credentials (no isolation platform detected)",
        ),
        (
            anyhow::Error::from(IsolationPlatformError::GenericWorkloadTokenMissing)
                .context("Failed to get ambient agent workload token"),
            "Failed to fetch task git credentials (workload token missing)",
        ),
        (
            IsolationPlatformError::CommandUnavailable {
                command: format!("/private/{secret}/nsc"),
                source: std::io::Error::from(std::io::ErrorKind::NotFound),
            }
            .into(),
            "Failed to fetch task git credentials (workload token command unavailable)",
        ),
        (
            IsolationPlatformError::CommandFailed {
                command: format!("/private/{secret}/nsc"),
                status: non_zero_exit_status(),
            }
            .into(),
            "Failed to fetch task git credentials (workload token command failed)",
        ),
        (
            IsolationPlatformError::Other(anyhow::anyhow!("token={secret}")).into(),
            "Failed to fetch task git credentials (workload token issuance failed)",
        ),
        (
            GraphQLError::StagingAccessBlocked.into(),
            "Failed to fetch task git credentials (staging access blocked)",
        ),
        (
            GraphQLError::IapChallengeBlocked.into(),
            "Failed to fetch task git credentials (IAP challenge blocked)",
        ),
        (
            GraphQLError::AnonymousSessionRejected.into(),
            "Failed to fetch task git credentials (anonymous session rejected)",
        ),
        (
            GraphQLError::HttpError {
                status: http::StatusCode::BAD_GATEWAY,
                body: format!("upstream body with {secret}"),
            }
            .into(),
            "Failed to fetch task git credentials (HTTP 502)",
        ),
        (
            HttpStatusError::new(503, format!("service unavailable {secret}")).into(),
            "Failed to fetch task git credentials (HTTP 503)",
        ),
        (
            anyhow::anyhow!(AUTH_REJECTED_MESSAGE),
            "Failed to fetch task git credentials (authentication rejected)",
        ),
        (
            UserAuthenticationError::MissingStateParameter.into(),
            "Failed to fetch task git credentials (access token unavailable)",
        ),
        (
            anyhow::anyhow!("internal detail {secret}")
                .context("Failed to get access token for GraphQL request"),
            "Failed to fetch task git credentials (access token unavailable)",
        ),
        (
            anyhow::anyhow!("missing authentication credentials"),
            "Failed to fetch task git credentials (access token unavailable)",
        ),
        (
            anyhow::anyhow!("missing response data for TaskGitCredentials: {secret}"),
            "Failed to fetch task git credentials (GraphQL response missing data)",
        ),
        (
            anyhow::anyhow!("Unknown taskGitCredentials response"),
            "Failed to fetch task git credentials (unknown GraphQL response)",
        ),
        (
            anyhow::anyhow!("Unknown restricted taskGitCredentials response"),
            "Failed to fetch task git credentials (unknown GraphQL response)",
        ),
        (
            anyhow::anyhow!("token={secret} https://internal.example/secret"),
            "Failed to fetch task git credentials",
        ),
    ];

    for (source, expected) in cases {
        let rendered = TaskGitCredentialsError::Request(source).to_string();
        assert_eq!(rendered, expected);
        assert!(!rendered.contains(secret));
    }
}

#[test]
fn task_git_credentials_request_error_classifies_reqwest_errors_without_leaking_urls() {
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::time::Duration;

    use warp_graphql::client::GraphQLError;

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    rt.block_on(async {
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let timeout_client = reqwest::Client::builder()
            .timeout(Duration::from_millis(100))
            .no_proxy()
            .build()
            .unwrap();

        let build_err = client
            .get("://invalid-url?token=secret-build")
            .build()
            .unwrap_err();
        let build_msg =
            TaskGitCredentialsError::Request(GraphQLError::RequestError(build_err).into())
                .to_string();
        assert_eq!(
            build_msg,
            "Failed to fetch task git credentials (HTTP request build error)"
        );
        assert!(!build_msg.contains("secret-build"));

        let direct_build_err = client
            .get("://invalid-url?token=secret-direct")
            .build()
            .unwrap_err();
        let direct_msg = TaskGitCredentialsError::Request(
            anyhow::Error::from(direct_build_err)
                .context("Failed to get access token for GraphQL request"),
        )
        .to_string();
        assert_eq!(
            direct_msg,
            "Failed to fetch task git credentials (HTTP request build error)"
        );
        assert!(!direct_msg.contains("secret-direct"));

        // Bind a port and immediately drop the listener to trigger a connection-refused error.
        let closed_port = {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().port()
        };
        let connect_err = client
            .get(format!("http://127.0.0.1:{closed_port}/secret-connect"))
            .send()
            .await
            .unwrap_err();
        let connect_msg =
            TaskGitCredentialsError::Request(GraphQLError::RequestError(connect_err).into())
                .to_string();
        assert_eq!(
            connect_msg,
            "Failed to fetch task git credentials (HTTP connection error)"
        );
        assert!(!connect_msg.contains("secret-connect"));
        assert!(!connect_msg.contains("127.0.0.1"));

        // Hold an accepted TCP socket open without replying to trigger a request timeout.
        let stall_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let stall_port = stall_listener.local_addr().unwrap().port();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let accept_thread = std::thread::spawn(move || {
            let _conn = stall_listener.accept().ok();
            let _ = release_rx.recv();
        });
        let timeout_err = timeout_client
            .get(format!("http://127.0.0.1:{stall_port}/secret-timeout"))
            .send()
            .await
            .unwrap_err();
        drop(release_tx);
        let _ = accept_thread.join();
        let timeout_msg =
            TaskGitCredentialsError::Request(GraphQLError::RequestError(timeout_err).into())
                .to_string();
        assert_eq!(
            timeout_msg,
            "Failed to fetch task git credentials (HTTP request timeout)"
        );
        assert!(!timeout_msg.contains("secret-timeout"));

        let mut server = Server::new_async().await;
        let _mock = server
            .mock("GET", "/secret-decode")
            .with_status(200)
            .with_body("not-json-secret-body")
            .create_async()
            .await;
        let decode_err = client
            .get(format!("{}/secret-decode", server.url()))
            .send()
            .await
            .unwrap()
            .json::<serde_json::Value>()
            .await
            .unwrap_err();
        let decode_msg =
            TaskGitCredentialsError::Request(GraphQLError::ResponseError(decode_err).into())
                .to_string();
        assert_eq!(
            decode_msg,
            "Failed to fetch task git credentials (HTTP response decode error)"
        );
        assert!(!decode_msg.contains("secret-decode"));
        assert!(!decode_msg.contains("not-json-secret-body"));
    });
}

#[test]
fn execution_bootstrap_preserves_imports_when_anonymous_public_is_unknown() {
    let mut response = execution_bootstrap_response();
    response["data"]["task"]["task"]["qualified_execution_config"]["factorySkillReferences"] = json!([{
        "importFile": "imports/shared.yaml", "forge": "GITHUB", "owner": "acme", "repo": "shared",
        "commitSha": "0123456789abcdef0123456789abcdef01234567", "requestedRef": null,
        "include": [{"kind": "PATH", "value": "skills/qa", "label": "qa"}], "exclude": []
    }]);
    let mut server = warp_core::channel::ChannelState::mock_server();
    let rejected = server
        .mock("POST", "/graphql/v2?op=ExecutionBootstrap")
        .match_body(Matcher::Regex("anonymousPublic".into()))
        .with_status(422)
        .with_body(json!({"errors": [{
            "message": "Cannot query field \"anonymousPublic\" on type \"FactoryImportedSkillReference\"."
        }]}).to_string())
        .create();
    let accepted = server
        .mock("POST", "/graphql/v2?op=ExecutionBootstrap")
        .match_request(|request| {
            let body: Value = serde_json::from_slice(request.body().unwrap()).unwrap();
            let query = body["query"].as_str().unwrap();
            query.contains("factorySkillReferences") && !query.contains("anonymousPublic")
        })
        .with_body(response.to_string())
        .create();

    let data = block_on(execution_bootstrap_server_api().get_execution_bootstrap(
        "task-one",
        "1",
        "token-success".into(),
        false,
        false,
    ))
    .unwrap();
    let imports = data.config.factory_skill_references.unwrap();
    assert_eq!(imports[0].repo, "shared");
    assert_eq!(imports[0].anonymous_public, None);
    rejected.assert();
    accepted.assert();
}

#[test]
fn execution_bootstrap_retries_without_imported_skills_for_an_older_server() {
    let query_selects_references = |request: &Request| {
        let body: Value = serde_json::from_slice(request.body().unwrap()).unwrap();
        body["query"]
            .as_str()
            .unwrap()
            .contains("factorySkillReferences")
    };
    let mut server = warp_core::channel::ChannelState::mock_server();
    let rejected = server
        .mock("POST", "/graphql/v2")
        .match_query(Matcher::UrlEncoded("op".into(), "ExecutionBootstrap".into()))
        .match_request(query_selects_references)
        .with_status(200)
        .with_body(
            json!({"errors": [{
                "message": "Cannot query field \"factorySkillReferences\" on type \"ExecutionConfiguration\"."
            }]})
            .to_string(),
        )
        .expect(1)
        .create();
    let accepted = server
        .mock("POST", "/graphql/v2")
        .match_query(Matcher::UrlEncoded(
            "op".into(),
            "ExecutionBootstrap".into(),
        ))
        .match_request(move |request| !query_selects_references(request))
        .with_status(200)
        .with_body(execution_bootstrap_response().to_string())
        .expect(1)
        .create();

    let data = block_on(execution_bootstrap_server_api().get_execution_bootstrap(
        "task-one",
        "1",
        "token-success".into(),
        false,
        false,
    ))
    .unwrap();

    assert!(data.config.factory_skill_references.is_none());
    rejected.assert();
    accepted.assert();
}
