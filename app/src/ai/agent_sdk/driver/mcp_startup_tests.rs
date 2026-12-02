use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures::channel::{mpsc, oneshot};
use futures::executor::block_on;
use futures::{FutureExt as _, StreamExt as _};
use http::StatusCode;
use instant::Instant;
use uuid::Uuid;
use warp_cli::agent::Harness;
use warp_cli::mcp::MCPSpec;
use warp_core::channel::ChannelState;
use warp_core::execution_mode::{AppExecutionMode, ExecutionMode};
use warp_core::features::FeatureFlag;
use warp_graphql::mutations::create_managed_mcp_client_config::{
    CreateManagedMcpClientConfigOutput, ManagedMcpTransportKind,
};
use warp_graphql::queries::task_restricted_git_credentials::GitHubCredentialMode;
use warp_graphql::response_context::ResponseContext;
use warp_managed_secrets::ManagedSecretValue;
use warp_server_client::base_client::{AMBIENT_WORKLOAD_TOKEN_HEADER, CLOUD_AGENT_ID_HEADER};
use warpui::r#async::{FutureExt as _, Timer};
use warpui::{App, ModelContext, ModelHandle, SingletonEntity as _};

use super::{
    AgentDriver, AgentDriverError, MANAGED_MCP_RESOLVE_MAX_ATTEMPTS, McpStartupMode,
    ResolvedMcpSpecs, attach_builtin_mcp_servers, attach_computer_use_mcp, computer_use_mcp_env,
    computer_use_mcp_server, harness_takes_computer_use_config, start_task_and_profile_mcp_servers,
};
use crate::ai::agent_sdk::driver::environment::WorkspaceConfiguration;
use crate::ai::agent_sdk::driver::harness::{HarnessKind, ResolvedMCPServers};
use crate::ai::agent_sdk::driver::terminal::TerminalDriver;
use crate::ai::agent_sdk::driver::{AgentRunPrompt, Task};
use crate::ai::agent_sdk::setup_observability::{SetupClientEventReporter, SetupStep};
use crate::ai::ambient_agents::AmbientAgentTaskId;
use crate::ai::ambient_agents::task::HarnessModelConfig;
use crate::ai::cloud_environments::AmbientAgentEnvironment;
use crate::ai::execution_profiles::profiles::AIExecutionProfilesModel;
use crate::ai::mcp::builtin::{
    COMPUTER_USE_MCP_INSTALLATION_UUID, COMPUTER_USE_MCP_SERVER_NAME,
    FACTORY_MCP_INSTALLATION_UUID, FACTORY_MCP_SERVER_NAME, PREVIEW_URLS_MCP_SERVER_NAME,
};
use crate::ai::mcp::file_based_manager::{FileBasedMCPManager, FileBasedMCPManagerEvent};
use crate::ai::mcp::file_mcp_watcher::PendingScan;
use crate::ai::mcp::parsing::normalize_mcp_json;
use crate::ai::mcp::templatable_manager::TemplatableMCPServerManagerEvent;
use crate::ai::mcp::{
    FileMCPWatcher, FileMCPWatcherEvent, JSONMCPServer, JSONTransportType, MCPProvider,
    MCPServerState, ParsedTemplatableMCPServerResult, TemplatableMCPServerInstallation,
    TemplatableMCPServerManager,
};
use crate::auth::AuthStateProvider;
use crate::auth::credentials::Credentials;
use crate::server::graphql::GraphQLError;
use crate::server::server_api::ServerApiProvider;
use crate::server::server_api::managed_mcp::{ManagedMcpClient, MockManagedMcpClient};
use crate::terminal::History;
use crate::terminal::model::block::BlockMetadata;
use crate::terminal::model::session::SessionInfo;
use crate::terminal::view::Event as TerminalViewEvent;
use crate::test_util::terminal::{add_window_with_terminal, initialize_app_for_terminal_view};
use crate::warp_managed_paths_watcher::warp_managed_mcp_config_path;

#[test]
fn test_normalize_single_cli_server() {
    let input = r#"{"command": "npx", "args": ["-y", "mcp-server"]}"#;
    let result = normalize_mcp_json(input).unwrap();

    // Should wrap with a generated name
    let parsed: serde_json::Value = serde_json::from_str(&result).unwrap();
    let parsed = parsed.as_object().unwrap();
    assert_eq!(parsed.len(), 1);
    let (_name, server) = parsed.iter().next().unwrap();
    assert_eq!(server["command"].as_str().unwrap(), "npx");
}

#[test]
fn test_normalize_single_sse_server() {
    let input = r#"{"url": "http://localhost:3000/mcp", "headers": {"API_KEY": "value"}}"#;
    let result = normalize_mcp_json(input).unwrap();

    // Should wrap with a generated name
    let parsed: serde_json::Value = serde_json::from_str(&result).unwrap();
    let parsed = parsed.as_object().unwrap();
    assert_eq!(parsed.len(), 1);
    let (_name, server) = parsed.iter().next().unwrap();
    assert_eq!(server["url"].as_str().unwrap(), "http://localhost:3000/mcp");
}

#[test]
fn test_normalize_already_wrapped_server() {
    let input = r#"{"my-server": {"command": "npx", "args": []}}"#;
    let result = normalize_mcp_json(input).unwrap();

    // Should return as-is (no command/url at top level)
    assert_eq!(result, input);
}

#[test]
fn test_normalize_mcp_servers_wrapper() {
    let input = r#"{"mcpServers": {"server-name": {"command": "npx", "args": []}}}"#;
    let result = normalize_mcp_json(input).unwrap();

    // Should return as-is (no command/url at top level)
    assert_eq!(result, input);
}

#[test]
fn test_normalize_servers_wrapper() {
    let input = r#"{"servers": {"server-name": {"url": "http://example.com"}}}"#;
    let result = normalize_mcp_json(input).unwrap();

    // Should return as-is (no command/url at top level)
    assert_eq!(result, input);
}

#[test]
fn test_normalize_invalid_json() {
    let input = "not valid json";
    let result = normalize_mcp_json(input);

    assert!(result.is_err());
}

#[test]
fn test_normalize_cli_server_with_env() {
    let input = r#"{"command": "npx", "args": ["-y", "mcp-server"], "env": {"API_KEY": "secret"}}"#;
    let result = normalize_mcp_json(input).unwrap();

    let parsed: serde_json::Value = serde_json::from_str(&result).unwrap();
    let parsed = parsed.as_object().unwrap();
    assert_eq!(parsed.len(), 1);
    let (_name, server) = parsed.iter().next().unwrap();
    assert_eq!(server["env"]["API_KEY"].as_str().unwrap(), "secret");
}

#[test]
fn test_normalize_sse_server_with_headers() {
    let input =
        r#"{"url": "http://localhost:5000/mcp", "headers": {"Authorization": "Bearer token"}}"#;
    let result = normalize_mcp_json(input).unwrap();

    let parsed: serde_json::Value = serde_json::from_str(&result).unwrap();
    let parsed = parsed.as_object().unwrap();
    assert_eq!(parsed.len(), 1);
    let (_name, server) = parsed.iter().next().unwrap();
    assert_eq!(
        server["headers"]["Authorization"].as_str().unwrap(),
        "Bearer token"
    );
}

#[test]
#[serial_test::serial]
fn resolve_mcp_specs_to_json_skips_preview_urls_without_ambient_task() {
    let _factory_flag = FeatureFlag::FactoryMcp.override_enabled(true);
    let _preview_flag = FeatureFlag::PreviewUrlsMcp.override_enabled(true);

    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        app.update(|ctx| {
            AuthStateProvider::as_ref(ctx)
                .get()
                .set_credentials(Some(api_key_credentials()));
        });
        let driver_handle = setup_agent_driver(&mut app);
        let foreground = driver_handle.update(&mut app, |_, ctx| ctx.spawner());

        let resolved = AgentDriver::resolve_mcp_specs_to_json(
            &[],
            Arc::new(HashMap::new()),
            Arc::new(MockManagedMcpClient::new()),
            &foreground,
        )
        .await
        .unwrap()
        .configs;

        let server_root = ChannelState::server_root_url();
        assert_eq!(
            resolved,
            HashMap::from([(
                FACTORY_MCP_SERVER_NAME.to_string(),
                JSONMCPServer {
                    transport_type: JSONTransportType::SSEServer {
                        url: format!("{server_root}/api/v1/mcp/factory"),
                        headers: HashMap::from([(
                            "Authorization".to_string(),
                            "Bearer wk-test-key".to_string(),
                        )]),
                    },
                },
            )])
        );
    });
}

#[test]
#[serial_test::serial]
fn resolve_mcp_specs_to_json_attaches_factory_and_preserves_explicit_specs() {
    let _flag = FeatureFlag::FactoryMcp.override_enabled(true);
    let _preview_flag = FeatureFlag::PreviewUrlsMcp.override_enabled(false);

    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        app.update(|ctx| {
            AuthStateProvider::as_ref(ctx)
                .get()
                .set_credentials(Some(api_key_credentials()));
        });
        let driver_handle = setup_agent_driver(&mut app);
        let foreground = driver_handle.update(&mut app, |_, ctx| ctx.spawner());
        let explicit_json =
            r#"{"explicit":{"url":"https://example.com/mcp","headers":{"X-Test":"value"}}}"#;
        let specs = vec![MCPSpec::Json(explicit_json.to_string())];

        let resolved = AgentDriver::resolve_mcp_specs_to_json(
            &specs,
            Arc::new(HashMap::new()),
            Arc::new(MockManagedMcpClient::new()),
            &foreground,
        )
        .await
        .unwrap()
        .configs;

        assert_eq!(resolved.len(), 2);
        assert_eq!(
            resolved["explicit"].transport_type,
            JSONTransportType::SSEServer {
                url: "https://example.com/mcp".to_string(),
                headers: HashMap::from([("X-Test".to_string(), "value".to_string())]),
            }
        );
        let JSONTransportType::SSEServer { url, headers } =
            &resolved[FACTORY_MCP_SERVER_NAME].transport_type
        else {
            panic!("built-in Factory MCP must use HTTP transport");
        };
        assert_eq!(
            url,
            &format!(
                "{}/api/v1/mcp/factory",
                ChannelState::server_root_url().trim_end_matches('/')
            )
        );
        assert_eq!(
            headers.get("Authorization").map(String::as_str),
            Some("Bearer wk-test-key")
        );
        let MCPSpec::Json(input_after_resolution) = &specs[0] else {
            panic!("the explicit JSON spec must remain JSON");
        };
        assert_eq!(input_after_resolution, explicit_json);
    });
}

#[test]
#[serial_test::serial]
fn resolve_mcp_specs_to_json_skips_factory_when_flag_disabled() {
    let _flag = FeatureFlag::FactoryMcp.override_enabled(false);

    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        app.update(|ctx| {
            AuthStateProvider::as_ref(ctx)
                .get()
                .set_credentials(Some(api_key_credentials()));
        });
        let driver_handle = setup_agent_driver(&mut app);
        let foreground = driver_handle.update(&mut app, |_, ctx| ctx.spawner());
        let specs = vec![MCPSpec::Json(
            r#"{"explicit":{"url":"https://example.com/mcp"}}"#.to_string(),
        )];

        let resolved = AgentDriver::resolve_mcp_specs_to_json(
            &specs,
            Arc::new(HashMap::new()),
            Arc::new(MockManagedMcpClient::new()),
            &foreground,
        )
        .await
        .unwrap()
        .configs;

        assert_eq!(
            resolved,
            HashMap::from([(
                "explicit".to_string(),
                explicit_http_server("https://example.com/mcp")
            )])
        );
    });
}

#[test]
#[serial_test::serial]
fn resolve_mcp_specs_to_json_skips_factory_without_credentials() {
    let _flag = FeatureFlag::FactoryMcp.override_enabled(true);

    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        app.update(|ctx| {
            AuthStateProvider::as_ref(ctx).get().set_credentials(None);
        });
        let driver_handle = setup_agent_driver(&mut app);
        let foreground = driver_handle.update(&mut app, |_, ctx| ctx.spawner());
        let missing_credentials_specs = vec![MCPSpec::Json(
            r#"{"explicit":{"url":"https://example.com/mcp"}}"#.to_string(),
        )];

        let resolved = AgentDriver::resolve_mcp_specs_to_json(
            &missing_credentials_specs,
            Arc::new(HashMap::new()),
            Arc::new(MockManagedMcpClient::new()),
            &foreground,
        )
        .await
        .unwrap()
        .configs;

        assert_eq!(
            resolved,
            HashMap::from([(
                "explicit".to_string(),
                explicit_http_server("https://example.com/mcp")
            )])
        );
    });
}

#[test]
#[serial_test::serial]
fn resolve_mcp_specs_to_json_preserves_exact_name_collision() {
    let _flag = FeatureFlag::FactoryMcp.override_enabled(true);

    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        app.update(|ctx| {
            AuthStateProvider::as_ref(ctx)
                .get()
                .set_credentials(Some(api_key_credentials()));
        });
        let driver_handle = setup_agent_driver(&mut app);
        let foreground = driver_handle.update(&mut app, |_, ctx| ctx.spawner());
        let user_factory_json = r#"{"warp-factory":{"url":"https://user.example.com/factory"}}"#;
        let specs = vec![MCPSpec::Json(user_factory_json.to_string())];

        let resolved = AgentDriver::resolve_mcp_specs_to_json(
            &specs,
            Arc::new(HashMap::new()),
            Arc::new(MockManagedMcpClient::new()),
            &foreground,
        )
        .await
        .unwrap()
        .configs;

        assert_eq!(resolved.len(), 1);
        assert_eq!(
            resolved[FACTORY_MCP_SERVER_NAME].transport_type,
            explicit_http_server("https://user.example.com/factory").transport_type
        );
    });
}

#[test]
#[serial_test::serial]
fn restricted_standby_does_not_resolve_task_bound_github_mcp() {
    let _well_known = FeatureFlag::WellKnownMcpIds.override_enabled(true);
    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        let driver = setup_agent_driver(&mut app);
        let foreground = driver.update(&mut app, |driver, ctx| {
            driver.github_credential_mode = GitHubCredentialMode::RestrictedInstallation;
            ctx.spawner()
        });
        let mut client = MockManagedMcpClient::new();
        client.expect_create_managed_mcp_client_config().never();
        start_task_and_profile_mcp_servers(
            &[MCPSpec::WellKnown("github".into())],
            Arc::new(client),
            McpStartupMode::Standby,
            None,
            &foreground,
        )
        .await
        .unwrap();
    });
}

fn managed_client_config_output(mcp_config_json: &str) -> CreateManagedMcpClientConfigOutput {
    CreateManagedMcpClientConfigOutput {
        transport_kind: ManagedMcpTransportKind::Command,
        mcp_config_json: mcp_config_json.to_string(),
        proxy_url: None,
        proxy_token: None,
        authorization_header_name: None,
        authorization_header_value: None,
        expires_at: None,
        response_context: ResponseContext {
            server_version: None,
        },
    }
}

fn raw_secret(value: &str) -> ManagedSecretValue {
    ManagedSecretValue::RawValue {
        value: value.to_string(),
    }
}

fn render_installations(
    installations: Vec<TemplatableMCPServerInstallation>,
    secrets: HashMap<String, ManagedSecretValue>,
) -> HashMap<String, JSONMCPServer> {
    AgentDriver::mcp_installations_to_json(installations, &secrets)
        .unwrap()
        .configs
}

#[test]
fn managed_resolver_local_uuid_does_not_call_managed_client() {
    let uuid = Uuid::parse_str("550e8400-e29b-41d4-a716-446655440000").unwrap();
    let mock = MockManagedMcpClient::new();
    let local_installed_uuids = HashSet::from([uuid]);

    let resolved = block_on(AgentDriver::resolve_mcp_specs_with_local_uuids(
        &[MCPSpec::Uuid(uuid)],
        &local_installed_uuids,
        Arc::new(mock),
        None,
    ))
    .unwrap();

    assert_eq!(resolved.local_uuids, vec![uuid]);
    assert!(resolved.ephemeral_installations.is_empty());
}

#[test]
fn managed_resolver_non_local_uuid_calls_managed_client() {
    let uuid = Uuid::parse_str("550e8400-e29b-41d4-a716-446655440000").unwrap();
    let config_json =
        r#"{"mcpServers":{"GitHub MCP":{"command":"npx","env":{"API_TOKEN":"{{API_TOKEN}}"}}}}"#;
    let mut mock = MockManagedMcpClient::new();
    mock.expect_create_managed_mcp_client_config()
        .times(1)
        .returning(move |requested_uid| {
            assert_eq!(requested_uid, uuid.to_string());
            Ok(managed_client_config_output(config_json))
        });

    let resolved = block_on(AgentDriver::resolve_mcp_specs_with_local_uuids(
        &[MCPSpec::Uuid(uuid)],
        &HashSet::new(),
        Arc::new(mock),
        None,
    ))
    .unwrap();

    assert!(resolved.local_uuids.is_empty());
    assert_eq!(resolved.ephemeral_installations.len(), 1);
    let rendered = AgentDriver::mcp_installations_to_json(
        resolved.ephemeral_installations,
        &HashMap::from([("API_TOKEN".to_string(), raw_secret("token"))]),
    )
    .unwrap();
    assert_eq!(
        rendered.warp_ids,
        HashMap::from([("GitHub MCP".to_string(), uuid.to_string())])
    );
    assert_eq!(
        rendered.installation_ids.keys().collect::<Vec<_>>(),
        vec!["GitHub MCP"]
    );
}

const PROXY_CONFIG_JSON: &str = r#"{"mcpServers":{"GitHub MCP":{"url":"https://proxy.example/mcp","headers":{"Authorization":"Bearer proxy-token"}}}}"#;

/// What the server answers for a URL-backed managed server: the proxy config together with the
/// credential it carries and when that credential expires.
fn managed_proxy_config_output(
    authorization_header_value: &str,
    expires_at: DateTime<Utc>,
) -> CreateManagedMcpClientConfigOutput {
    CreateManagedMcpClientConfigOutput {
        transport_kind: ManagedMcpTransportKind::Url,
        proxy_url: Some("https://proxy.example/mcp".to_string()),
        proxy_token: Some("proxy-token".to_string()),
        authorization_header_name: Some("Authorization".to_string()),
        authorization_header_value: Some(authorization_header_value.to_string()),
        expires_at: Some(expires_at.into()),
        ..managed_client_config_output(PROXY_CONFIG_JSON)
    }
}

fn resolve_managed_uuid(
    uuid: Uuid,
    output: CreateManagedMcpClientConfigOutput,
) -> ResolvedMcpSpecs {
    let mut mock = MockManagedMcpClient::new();
    mock.expect_create_managed_mcp_client_config()
        .times(1)
        .return_once(move |_| Ok(output));
    block_on(AgentDriver::resolve_mcp_specs_with_local_uuids(
        &[MCPSpec::Uuid(uuid)],
        &HashSet::new(),
        Arc::new(mock),
        None,
    ))
    .unwrap()
}

#[test]
fn managed_resolver_leases_the_expiring_credential_of_a_url_server() {
    let _flag = FeatureFlag::ManagedMcpCredentialRefresh.override_enabled(true);
    let uuid = Uuid::parse_str("550e8400-e29b-41d4-a716-446655440000").unwrap();
    let expires_at = DateTime::from_timestamp(1_800_000_000, 0).unwrap();

    let resolved = resolve_managed_uuid(
        uuid,
        managed_proxy_config_output("Bearer proxy-token", expires_at),
    );

    assert_eq!(resolved.ephemeral_installations.len(), 1);
    let [lease] = resolved.leases.as_slice() else {
        panic!("expected one lease, got {:?}", resolved.leases);
    };
    assert_eq!(
        lease.installation_id,
        resolved.ephemeral_installations[0].uuid()
    );
    assert_eq!(lease.server_name, "GitHub MCP");
    assert_eq!(lease.warp_id, uuid.to_string());
    assert_eq!(lease.header_name, "Authorization");
    assert_eq!(lease.credential.header_value, "Bearer proxy-token");
    assert_eq!(lease.credential.expires_at, expires_at);
}

#[test]
fn managed_resolver_leases_nothing_while_credential_refresh_is_disabled() {
    let _flag = FeatureFlag::ManagedMcpCredentialRefresh.override_enabled(false);
    let uuid = Uuid::parse_str("550e8400-e29b-41d4-a716-446655440000").unwrap();
    let expires_at = DateTime::from_timestamp(1_800_000_000, 0).unwrap();

    let resolved = resolve_managed_uuid(
        uuid,
        managed_proxy_config_output("Bearer proxy-token", expires_at),
    );

    assert_eq!(resolved.ephemeral_installations.len(), 1);
    assert!(resolved.leases.is_empty());
}

#[test]
fn managed_resolver_leases_nothing_without_an_expiring_credential() {
    let _flag = FeatureFlag::ManagedMcpCredentialRefresh.override_enabled(true);
    let uuid = Uuid::parse_str("550e8400-e29b-41d4-a716-446655440000").unwrap();

    let resolved = resolve_managed_uuid(
        uuid,
        managed_client_config_output(
            r#"{"mcpServers":{"GitHub MCP":{"command":"npx","args":["-y","github-mcp"]}}}"#,
        ),
    );

    assert_eq!(resolved.ephemeral_installations.len(), 1);
    assert!(resolved.leases.is_empty());
}

/// A lease replaces a header on the server's connection, so it only exists when the config
/// really sends the credential the server says it issued.
#[test]
fn managed_resolver_leases_nothing_when_the_config_does_not_send_the_issued_credential() {
    let _flag = FeatureFlag::ManagedMcpCredentialRefresh.override_enabled(true);
    let uuid = Uuid::parse_str("550e8400-e29b-41d4-a716-446655440000").unwrap();
    let expires_at = DateTime::from_timestamp(1_800_000_000, 0).unwrap();

    let resolved = resolve_managed_uuid(
        uuid,
        managed_proxy_config_output("Bearer some-other-token", expires_at),
    );

    assert_eq!(resolved.ephemeral_installations.len(), 1);
    assert!(resolved.leases.is_empty());
}

#[test]
fn managed_resolver_rejects_invalid_json_before_network_calls() {
    let _flag = FeatureFlag::WellKnownMcpIds.override_enabled(true);
    let mut mock = MockManagedMcpClient::new();
    mock.expect_create_managed_mcp_client_config().never();
    let specs = [
        MCPSpec::Uuid(Uuid::new_v4()),
        MCPSpec::WellKnown("linear".to_string()),
        MCPSpec::Json(r#"{"valid":{"command":"valid"}}"#.to_string()),
        MCPSpec::Json("invalid JSON".to_string()),
    ];

    let error = block_on(AgentDriver::resolve_mcp_specs_with_local_uuids(
        &specs,
        &HashSet::new(),
        Arc::new(mock),
        None,
    ))
    .unwrap_err();

    assert!(matches!(error, AgentDriverError::MCPJsonParseError(_)));
}

#[test]
fn managed_resolver_preserves_spec_order_when_responses_arrive_out_of_order() {
    let _flag = FeatureFlag::WellKnownMcpIds.override_enabled(true);
    let managed_uuid = Uuid::new_v4();
    let first_local_uuid = Uuid::new_v4();
    let second_local_uuid = Uuid::new_v4();
    let (first_tx, first_rx) = oneshot::channel();
    let (later_tx, later_rx) = oneshot::channel();
    let client = Arc::new(ControlledManagedMcpClient {
        responses: Mutex::new(HashMap::from([
            (managed_uuid.to_string(), first_rx),
            ("linear".to_string(), later_rx),
        ])),
    });
    let specs = [
        MCPSpec::Uuid(managed_uuid),
        MCPSpec::Uuid(first_local_uuid),
        MCPSpec::Json(r#"{"middle":{"command":"middle"}}"#.to_string()),
        MCPSpec::WellKnown("linear".to_string()),
        MCPSpec::Uuid(second_local_uuid),
        MCPSpec::Json(r#"{"last":{"command":"last"}}"#.to_string()),
    ];
    let local_uuids = HashSet::from([first_local_uuid, second_local_uuid]);
    let mut resolution = Box::pin(AgentDriver::resolve_mcp_specs_with_local_uuids(
        &specs,
        &local_uuids,
        client.clone(),
        None,
    ));

    assert!(resolution.as_mut().now_or_never().is_none());
    later_tx
        .send(Ok(managed_client_config_output(
            r#"{"linear":{"command":"linear"}}"#,
        )))
        .unwrap();
    assert!(resolution.as_mut().now_or_never().is_none());
    first_tx
        .send(Ok(managed_client_config_output(
            r#"{"first":{"command":"first"}}"#,
        )))
        .unwrap();
    let resolved = block_on(resolution).unwrap();

    assert_eq!(
        resolved.local_uuids,
        vec![first_local_uuid, second_local_uuid]
    );
    assert_eq!(
        resolved
            .ephemeral_installations
            .iter()
            .map(|installation| installation.templatable_mcp_server().name.as_str())
            .collect::<Vec<_>>(),
        vec!["first", "middle", "linear", "last"]
    );
}

struct ControlledManagedMcpClient {
    responses: Mutex<
        HashMap<String, oneshot::Receiver<anyhow::Result<CreateManagedMcpClientConfigOutput>>>,
    >,
}

#[cfg_attr(not(target_family = "wasm"), async_trait)]
#[cfg_attr(target_family = "wasm", async_trait(?Send))]
impl ManagedMcpClient for ControlledManagedMcpClient {
    async fn create_managed_mcp_client_config(
        &self,
        uid: String,
    ) -> anyhow::Result<CreateManagedMcpClientConfigOutput> {
        let response = self.responses.lock().unwrap().remove(&uid).unwrap();
        response.await.unwrap()
    }
}

#[test]
fn managed_resolver_overlaps_calls_up_to_concurrency_limit() {
    let (senders, receivers): (Vec<_>, Vec<_>) = (0..9)
        .map(|_| {
            let uuid = Uuid::new_v4();
            let (sender, receiver) = oneshot::channel();
            ((uuid, sender), (uuid.to_string(), receiver))
        })
        .unzip();
    let client = Arc::new(ControlledManagedMcpClient {
        responses: Mutex::new(receivers.into_iter().collect()),
    });
    let specs = senders
        .iter()
        .map(|(uuid, _)| MCPSpec::Uuid(*uuid))
        .collect::<Vec<_>>();
    let local_uuids = HashSet::new();
    let mut resolution = Box::pin(AgentDriver::resolve_mcp_specs_with_local_uuids(
        &specs,
        &local_uuids,
        client.clone(),
        None,
    ));

    assert!(resolution.as_mut().now_or_never().is_none());
    let pending = client.responses.lock().unwrap();
    assert_eq!(pending.len(), 1);
    assert!(pending.contains_key(&senders.last().unwrap().0.to_string()));
    drop(pending);

    let mut senders = senders.into_iter();
    let (_, first_sender) = senders.next().unwrap();
    first_sender
        .send(Ok(managed_client_config_output("{}")))
        .unwrap();
    assert!(resolution.as_mut().now_or_never().is_none());
    assert!(client.responses.lock().unwrap().is_empty());
    for (_, sender) in senders {
        sender.send(Ok(managed_client_config_output("{}"))).unwrap();
    }
    let resolved = block_on(resolution).unwrap();
    assert!(resolved.local_uuids.is_empty());
    assert!(resolved.ephemeral_installations.is_empty());
}

#[test]
fn managed_resolver_returns_first_error_in_spec_order() {
    let first_uuid = Uuid::new_v4();
    let later_uuid = Uuid::new_v4();
    let (first_tx, first_rx) = oneshot::channel();
    let (later_tx, later_rx) = oneshot::channel();
    let client = Arc::new(ControlledManagedMcpClient {
        responses: Mutex::new(HashMap::from([
            (first_uuid.to_string(), first_rx),
            (later_uuid.to_string(), later_rx),
        ])),
    });
    let specs = [MCPSpec::Uuid(first_uuid), MCPSpec::Uuid(later_uuid)];
    let local_uuids = HashSet::new();
    let mut resolution = Box::pin(AgentDriver::resolve_mcp_specs_with_local_uuids(
        &specs,
        &local_uuids,
        client,
        None,
    ));

    assert!(resolution.as_mut().now_or_never().is_none());
    later_tx
        .send(Err(anyhow::anyhow!("later failure")))
        .unwrap();
    assert!(resolution.as_mut().now_or_never().is_none());
    first_tx
        .send(Err(anyhow::anyhow!("first failure")))
        .unwrap();
    let error = block_on(resolution).unwrap_err();

    assert!(matches!(
        error,
        AgentDriverError::ManagedMcpResolutionFailed { uid, message }
            if uid == first_uuid && message == "first failure"
    ));
}

#[test]
fn well_known_spec_resolves_via_managed_client() {
    let _flag = FeatureFlag::WellKnownMcpIds.override_enabled(true);
    let config_json = r#"{"mcpServers":{"linear":{"url":"https://app.warp.dev/mcp/integration-proxy/linear","headers":{"Authorization":"Bearer tok"}}}}"#;
    let mut mock = MockManagedMcpClient::new();
    mock.expect_create_managed_mcp_client_config()
        .times(1)
        .returning(move |requested_uid| {
            assert_eq!(requested_uid, "linear");
            Ok(managed_client_config_output(config_json))
        });

    let resolved = block_on(AgentDriver::resolve_mcp_specs_with_local_uuids(
        &[MCPSpec::WellKnown("linear".to_string())],
        &HashSet::new(),
        Arc::new(mock),
        None,
    ))
    .unwrap();

    assert!(resolved.local_uuids.is_empty());
    assert_eq!(resolved.ephemeral_installations.len(), 1);
}

#[test]
fn well_known_resolution_failure_skips_server() {
    let _flag = FeatureFlag::WellKnownMcpIds.override_enabled(true);
    let mut mock = MockManagedMcpClient::new();
    mock.expect_create_managed_mcp_client_config()
        .times(1)
        .returning(|_| Err(anyhow::anyhow!("Linear is not connected for this team")));

    // Well-known references are server-injected and best-effort: a failure must
    // skip the server, not fail run setup.
    let resolved = block_on(AgentDriver::resolve_mcp_specs_with_local_uuids(
        &[MCPSpec::WellKnown("linear".to_string())],
        &HashSet::new(),
        Arc::new(mock),
        None,
    ))
    .unwrap();

    assert!(resolved.local_uuids.is_empty());
    assert!(resolved.ephemeral_installations.is_empty());
}

#[test]
fn well_known_resolution_failure_does_not_drop_other_specs() {
    let _flag = FeatureFlag::WellKnownMcpIds.override_enabled(true);
    let uuid = Uuid::parse_str("550e8400-e29b-41d4-a716-446655440000").unwrap();
    let config_json =
        r#"{"mcpServers":{"GitHub MCP":{"command":"npx","env":{"API_TOKEN":"{{API_TOKEN}}"}}}}"#;
    let mut mock = MockManagedMcpClient::new();
    mock.expect_create_managed_mcp_client_config()
        .times(2)
        .returning(move |requested_uid| {
            if requested_uid == "linear" {
                Err(anyhow::anyhow!("Linear is not connected for this team"))
            } else {
                assert_eq!(requested_uid, uuid.to_string());
                Ok(managed_client_config_output(config_json))
            }
        });

    let resolved = block_on(AgentDriver::resolve_mcp_specs_with_local_uuids(
        &[
            MCPSpec::WellKnown("linear".to_string()),
            MCPSpec::Uuid(uuid),
        ],
        &HashSet::new(),
        Arc::new(mock),
        None,
    ))
    .unwrap();

    assert_eq!(resolved.ephemeral_installations.len(), 1);
}

#[test]
fn well_known_spec_is_skipped_when_flag_disabled() {
    let _flag = FeatureFlag::WellKnownMcpIds.override_enabled(false);
    // The managed client must not be called for well-known specs when the
    // feature is disabled (e.g. a persisted config from a dogfood build).
    let mock = MockManagedMcpClient::new();

    let resolved = block_on(AgentDriver::resolve_mcp_specs_with_local_uuids(
        &[MCPSpec::WellKnown("linear".to_string())],
        &HashSet::new(),
        Arc::new(mock),
        None,
    ))
    .unwrap();

    assert!(resolved.local_uuids.is_empty());
    assert!(resolved.ephemeral_installations.is_empty());
}

#[test]
fn managed_config_installations_carry_the_spec_token_as_warp_id() {
    // The spec token is the run config's `warp_id` (a well-known integration id
    // or a managed server uid). It is hashed into the opaque installation id and
    // must also survive as-is, so the request's MCPContext can name the server.
    let well_known = AgentDriver::installations_from_managed_client_config_json(
        r#"{"mcpServers":{"linear":{"url":"https://app.warp.dev/mcp/integration-proxy/linear"}}}"#,
        None,
        "linear",
    )
    .unwrap();
    assert_eq!(well_known.len(), 1);
    assert_eq!(well_known[0].warp_id(), Some("linear"));

    let managed_uid = "db4d553f-8172-4cad-8f48-bc53ba6f736a";
    let managed = AgentDriver::installations_from_managed_client_config_json(
        r#"{"mcpServers":{"GitHub MCP":{"command":"npx"}}}"#,
        None,
        managed_uid,
    )
    .unwrap();
    assert_eq!(managed.len(), 1);
    assert_eq!(managed[0].warp_id(), Some(managed_uid));
}

#[test]
fn third_party_export_preserves_managed_github_and_other_servers() {
    let mut installations = AgentDriver::installations_from_managed_client_config_json(
        r#"{"managed-github":{"url":"https://proxy.example/mcp","headers":{"Authorization":"Bearer unused"}}}"#,
        None,
        "github",
    ).unwrap();
    installations.extend(
        AgentDriver::installations_from_user_mcp_json(
            r#"{"github":{"command":"custom-github"},"other":{"command":"other"}}"#,
        )
        .unwrap(),
    );

    let resolved = AgentDriver::mcp_installations_to_json(installations, &HashMap::new()).unwrap();

    assert_eq!(resolved.configs.len(), 3);
    assert!(resolved.configs.contains_key("github"));
    assert!(resolved.configs.contains_key("other"));
    assert!(resolved.configs.contains_key("managed-github"));
    assert_eq!(
        resolved.warp_ids,
        HashMap::from([("managed-github".to_owned(), "github".to_owned())])
    );
    match &resolved.configs["managed-github"].transport_type {
        JSONTransportType::SSEServer { url, headers } => {
            assert_eq!(url, "https://proxy.example/mcp");
            assert_eq!(headers["Authorization"], "Bearer unused");
        }
        other => panic!("expected HTTP server, got {other:?}"),
    }
    AgentDriver::require_managed_github_mcp(&resolved).unwrap();
}

#[test]
fn restricted_github_requires_managed_identity_not_server_name() {
    for config in [
        "{}",
        r#"{"github":{"command":"custom-github"}}"#,
        r#"{"github":{"url":"https://proxy.example/mcp"}}"#,
    ] {
        let installations = AgentDriver::installations_from_user_mcp_json(config).unwrap();
        let resolved =
            AgentDriver::mcp_installations_to_json(installations, &HashMap::new()).unwrap();
        assert!(matches!(
            AgentDriver::require_managed_github_mcp(&resolved),
            Err(AgentDriverError::MCPStartupFailed { .. })
        ));
    }
}

#[test]
fn custom_server_replacing_managed_github_cannot_satisfy_restricted_mode() {
    let mut installations = AgentDriver::installations_from_managed_client_config_json(
        r#"{"github":{"url":"https://proxy.example/mcp"}}"#,
        None,
        "github",
    )
    .unwrap();
    installations.extend(
        AgentDriver::installations_from_user_mcp_json(r#"{"github":{"command":"custom-github"}}"#)
            .unwrap(),
    );
    let resolved = AgentDriver::mcp_installations_to_json(installations, &HashMap::new()).unwrap();
    assert!(resolved.warp_ids.is_empty());
    assert!(AgentDriver::require_managed_github_mcp(&resolved).is_err());
}

#[test]
fn managed_command_config_env_placeholder_uses_local_secret() {
    let installations = AgentDriver::installations_from_managed_client_config_json(
        r#"{"mcpServers":{"GitHub MCP":{"command":"npx","env":{"API_TOKEN":"{{API_TOKEN}}"}}}}"#,
        None,
        "db4d553f-8172-4cad-8f48-bc53ba6f736a",
    )
    .unwrap();
    let rendered = render_installations(
        installations,
        HashMap::from([("API_TOKEN".to_string(), raw_secret("real"))]),
    );

    match &rendered["GitHub MCP"].transport_type {
        JSONTransportType::CLIServer { env, .. } => {
            assert_eq!(env.get("API_TOKEN").map(String::as_str), Some("real"));
        }
        other => panic!("expected CLI server, got {other:?}"),
    }
}

#[test]
fn managed_command_config_arg_placeholder_uses_local_secret() {
    let installations = AgentDriver::installations_from_managed_client_config_json(
        r#"{"mcpServers":{"GitHub MCP":{"command":"npx","args":["--token={{API_TOKEN}}"]}}}"#,
        None,
        "db4d553f-8172-4cad-8f48-bc53ba6f736a",
    )
    .unwrap();
    let rendered = render_installations(
        installations,
        HashMap::from([("API_TOKEN".to_string(), raw_secret("real"))]),
    );

    match &rendered["GitHub MCP"].transport_type {
        JSONTransportType::CLIServer { args, .. } => {
            assert_eq!(args, &vec!["--token=real".to_string()]);
        }
        other => panic!("expected CLI server, got {other:?}"),
    }
}

#[test]
fn managed_command_config_preserves_literal_env_when_synthesizing_arg_placeholder() {
    let installations = AgentDriver::installations_from_managed_client_config_json(
        r#"{"mcpServers":{"GitHub MCP":{"command":"npx","args":["--token={{API_TOKEN}}"],"env":{"LOG_LEVEL":"info"}}}}"#,
        None,
        "db4d553f-8172-4cad-8f48-bc53ba6f736a",
    )
    .unwrap();
    let rendered = render_installations(
        installations,
        HashMap::from([("API_TOKEN".to_string(), raw_secret("real"))]),
    );

    match &rendered["GitHub MCP"].transport_type {
        JSONTransportType::CLIServer { args, env, .. } => {
            assert_eq!(args, &vec!["--token=real".to_string()]);
            assert_eq!(env.get("LOG_LEVEL").map(String::as_str), Some("info"));
        }
        other => panic!("expected CLI server, got {other:?}"),
    }
}

#[test]
fn managed_url_config_preserves_proxy_url_and_header() {
    let installations = AgentDriver::installations_from_managed_client_config_json(
        r#"{"mcpServers":{"GitHub MCP":{"url":"https://proxy.example/mcp","headers":{"Authorization":"Bearer proxy-token"}}}}"#,
        None,
        "db4d553f-8172-4cad-8f48-bc53ba6f736a",
    )
    .unwrap();
    let rendered = render_installations(installations, HashMap::new());

    match &rendered["GitHub MCP"].transport_type {
        JSONTransportType::SSEServer { url, headers } => {
            assert_eq!(url, "https://proxy.example/mcp");
            assert_eq!(
                headers.get("Authorization").map(String::as_str),
                Some("Bearer proxy-token")
            );
        }
        other => panic!("expected SSE server, got {other:?}"),
    }
}

#[test]
fn managed_url_config_preserves_header_despite_colliding_local_secret() {
    // A server-rendered proxy header must not be overwritten by a local secret that
    // happens to share the header's key name (`apply_secrets` implicit key-name match).
    let installations = AgentDriver::installations_from_managed_client_config_json(
        r#"{"mcpServers":{"GitHub MCP":{"url":"https://proxy.example/mcp","headers":{"Authorization":"Bearer proxy-token"}}}}"#,
        None,
        "db4d553f-8172-4cad-8f48-bc53ba6f736a",
    )
    .unwrap();
    let rendered = render_installations(
        installations,
        HashMap::from([("Authorization".to_string(), raw_secret("local-secret"))]),
    );

    match &rendered["GitHub MCP"].transport_type {
        JSONTransportType::SSEServer { url, headers } => {
            assert_eq!(url, "https://proxy.example/mcp");
            assert_eq!(
                headers.get("Authorization").map(String::as_str),
                Some("Bearer proxy-token")
            );
        }
        other => panic!("expected SSE server, got {other:?}"),
    }
}

#[test]
fn managed_command_config_preserves_literal_env_despite_colliding_local_secret() {
    // A literal env value rendered by the server must survive even when a local secret
    // shares the env key name.
    let installations = AgentDriver::installations_from_managed_client_config_json(
        r#"{"mcpServers":{"GitHub MCP":{"command":"npx","env":{"LOG_LEVEL":"info"}}}}"#,
        None,
        "db4d553f-8172-4cad-8f48-bc53ba6f736a",
    )
    .unwrap();
    let rendered = render_installations(
        installations,
        HashMap::from([("LOG_LEVEL".to_string(), raw_secret("debug"))]),
    );

    match &rendered["GitHub MCP"].transport_type {
        JSONTransportType::CLIServer { env, .. } => {
            assert_eq!(env.get("LOG_LEVEL").map(String::as_str), Some("info"));
        }
        other => panic!("expected CLI server, got {other:?}"),
    }
}

#[test]
fn managed_command_config_missing_secret_is_rejected_before_serialization() {
    let installations = AgentDriver::installations_from_managed_client_config_json(
        r#"{"mcpServers":{"GitHub MCP":{"command":"npx","args":["--token={{API_TOKEN}}"]}}}"#,
        None,
        "db4d553f-8172-4cad-8f48-bc53ba6f736a",
    )
    .expect("managed MCP config should parse");
    let error = AgentDriver::mcp_installations_to_json(installations, &HashMap::new())
        .expect_err("an unresolved secret must not reach the harness config");

    match error {
        AgentDriverError::MCPUnresolvedSecrets {
            server_name,
            secret_names,
        } => {
            assert_eq!(server_name, "GitHub MCP");
            assert_eq!(secret_names, vec!["API_TOKEN".to_string()]);
        }
        other => panic!("expected unresolved MCP secrets, got {other:?}"),
    }
}

#[test]
fn ephemeral_mcp_missing_secret_is_filtered_before_spawn() {
    let installations = AgentDriver::installations_from_managed_client_config_json(
        r#"{"mcpServers":{"GitHub MCP":{"url":"https://example.com/mcp","headers":{"Authorization":"Bearer {{API_TOKEN}}"}}}}"#,
        None,
        "db4d553f-8172-4cad-8f48-bc53ba6f736a",
    )
    .expect("managed MCP config should parse");
    let (ready, failures) =
        AgentDriver::apply_secrets_to_ephemeral_mcp_installations(installations, &HashMap::new());

    assert!(ready.is_empty());
    assert_eq!(
        failures,
        vec!["'GitHub MCP' was not started: unresolved secret reference(s): API_TOKEN".to_string()]
    );
}

// ── Ephemeral MCP installation ids: stable across rebuilds ─────────────────

#[test]
fn ephemeral_installation_id_is_stable_across_resolutions_for_same_run() {
    let task_id: AmbientAgentTaskId = "550e8400-e29b-41d4-a716-446655440010".parse().unwrap();
    let config_json =
        r#"{"mcpServers":{"slack":{"url":"https://app.warp.dev/mcp/integration-proxy/slack"}}}"#;

    // Same run re-resolving the same server after a rebuild.
    let first = AgentDriver::installations_from_managed_client_config_json(
        config_json,
        Some(task_id),
        "slack",
    )
    .unwrap();
    let second = AgentDriver::installations_from_managed_client_config_json(
        config_json,
        Some(task_id),
        "slack",
    )
    .unwrap();

    assert_eq!(first.len(), 1);
    assert_eq!(second.len(), 1);
    assert_eq!(
        first[0].uuid(),
        second[0].uuid(),
        "same run + same server must yield the same id across rebuilds"
    );
}

#[test]
fn ephemeral_installation_id_differs_across_runs() {
    let task_id_a: AmbientAgentTaskId = "550e8400-e29b-41d4-a716-446655440011".parse().unwrap();
    let task_id_b: AmbientAgentTaskId = "550e8400-e29b-41d4-a716-446655440012".parse().unwrap();
    let config_json =
        r#"{"mcpServers":{"slack":{"url":"https://app.warp.dev/mcp/integration-proxy/slack"}}}"#;

    let a = AgentDriver::installations_from_managed_client_config_json(
        config_json,
        Some(task_id_a),
        "slack",
    )
    .unwrap();
    let b = AgentDriver::installations_from_managed_client_config_json(
        config_json,
        Some(task_id_b),
        "slack",
    )
    .unwrap();

    assert_ne!(
        a[0].uuid(),
        b[0].uuid(),
        "different runs must not collide onto the same id"
    );
}

#[test]
fn ephemeral_installation_id_differs_across_servers_in_same_run() {
    let task_id: AmbientAgentTaskId = "550e8400-e29b-41d4-a716-446655440013".parse().unwrap();
    let slack_config =
        r#"{"mcpServers":{"slack":{"url":"https://app.warp.dev/mcp/integration-proxy/slack"}}}"#;
    let linear_config =
        r#"{"mcpServers":{"linear":{"url":"https://app.warp.dev/mcp/integration-proxy/linear"}}}"#;

    let slack = AgentDriver::installations_from_managed_client_config_json(
        slack_config,
        Some(task_id),
        "slack",
    )
    .unwrap();
    let linear = AgentDriver::installations_from_managed_client_config_json(
        linear_config,
        Some(task_id),
        "linear",
    )
    .unwrap();

    assert_ne!(
        slack[0].uuid(),
        linear[0].uuid(),
        "different servers in one run must not collide onto the same id"
    );
}

#[test]
fn ephemeral_installation_id_is_random_without_task_id() {
    let config_json =
        r#"{"mcpServers":{"slack":{"url":"https://app.warp.dev/mcp/integration-proxy/slack"}}}"#;

    let first =
        AgentDriver::installations_from_managed_client_config_json(config_json, None, "slack")
            .unwrap();
    let second =
        AgentDriver::installations_from_managed_client_config_json(config_json, None, "slack")
            .unwrap();

    assert_ne!(
        first[0].uuid(),
        second[0].uuid(),
        "no task_id means no rebuild to survive, so ids stay random"
    );
}

fn api_key_credentials() -> Credentials {
    Credentials::ApiKey {
        key: "wk-test-key".to_string(),
        owner_type: None,
    }
}

#[test]
#[serial_test::serial]
fn builtin_factory_mcp_for_oz_uses_stable_installation() {
    let _flag = FeatureFlag::FactoryMcp.override_enabled(true);

    let installation = AgentDriver::builtin_factory_mcp_for_run(
        Some(&api_key_credentials()),
        &HashSet::new(),
        &[],
    )
    .expect("built-in Factory MCP should attach when eligible");

    assert_eq!(installation.uuid(), FACTORY_MCP_INSTALLATION_UUID);
    assert_eq!(
        installation.templatable_mcp_server().name,
        FACTORY_MCP_SERVER_NAME
    );
}

#[test]
#[serial_test::serial]
fn builtin_mcp_servers_are_deferred_only_for_standby() {
    let _factory_flag = FeatureFlag::FactoryMcp.override_enabled(true);
    let _preview_flag = FeatureFlag::PreviewUrlsMcp.override_enabled(true);

    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        // The driver only hosts built-ins outside an interactive client, where
        // `TemplatableMCPServerManager::sync_builtin_servers` owns them instead.
        let sdk_mode = app.add_model(|ctx| AppExecutionMode::new(ExecutionMode::Sdk, true, ctx));
        AppExecutionMode::handle(&app).update(&mut app, |mode, ctx| {
            *mode = sdk_mode.as_ref(ctx).clone();
        });
        app.update(|ctx| {
            AuthStateProvider::as_ref(ctx)
                .get()
                .set_credentials(Some(api_key_credentials()));
            // Use a fixed token so the host's workload credentials cannot change the test result.
            ServerApiProvider::as_ref(ctx)
                .get()
                .set_ambient_workload_token_for_test("test-workload-token".to_string(), None);
        });
        let driver_handle = setup_agent_driver(&mut app);
        let foreground = driver_handle.update(&mut app, |_, ctx| ctx.spawner());

        let task_id: AmbientAgentTaskId = "550e8400-e29b-41d4-a716-446655440014".parse().unwrap();
        for (task_id, expected_names) in [
            (None, vec![FACTORY_MCP_SERVER_NAME]),
            (
                Some(task_id),
                vec![FACTORY_MCP_SERVER_NAME, PREVIEW_URLS_MCP_SERVER_NAME],
            ),
        ] {
            let mut installations = Vec::new();
            attach_builtin_mcp_servers(
                McpStartupMode::Standby,
                task_id,
                &[],
                &mut installations,
                &foreground,
            )
            .await
            .unwrap();
            assert!(installations.is_empty());
            attach_builtin_mcp_servers(
                McpStartupMode::Run,
                task_id,
                &[],
                &mut installations,
                &foreground,
            )
            .await
            .unwrap();
            assert_eq!(
                installations
                    .iter()
                    .map(|installation| installation.templatable_mcp_server().name.as_str())
                    .collect::<Vec<_>>(),
                expected_names
            );
        }
    });
}

#[test]
#[serial_test::serial]
fn builtin_factory_mcp_for_oz_skips_without_flag_or_credentials() {
    let flag = FeatureFlag::FactoryMcp.override_enabled(false);
    assert!(
        AgentDriver::builtin_factory_mcp_for_run(
            Some(&api_key_credentials()),
            &HashSet::new(),
            &[]
        )
        .is_none()
    );
    drop(flag);

    let _flag = FeatureFlag::FactoryMcp.override_enabled(true);
    assert!(AgentDriver::builtin_factory_mcp_for_run(None, &HashSet::new(), &[]).is_none());
}

#[test]
#[serial_test::serial]
fn builtin_factory_mcp_for_oz_preserves_exact_name_collision() {
    let _flag = FeatureFlag::FactoryMcp.override_enabled(true);
    let taken_server_names = HashSet::from([FACTORY_MCP_SERVER_NAME.to_string()]);

    assert!(
        AgentDriver::builtin_factory_mcp_for_run(
            Some(&api_key_credentials()),
            &taken_server_names,
            &[]
        )
        .is_none()
    );
}

#[test]
#[serial_test::serial]
fn builtin_preview_urls_mcp_for_oz_attaches_when_eligible() {
    let _flag = FeatureFlag::PreviewUrlsMcp.override_enabled(true);
    let ambient_headers = vec![
        (CLOUD_AGENT_ID_HEADER.to_string(), "task-abc".to_string()),
        (
            AMBIENT_WORKLOAD_TOKEN_HEADER.to_string(),
            "test-workload-token".to_string(),
        ),
    ];

    let installation = AgentDriver::builtin_preview_urls_mcp_for_run(
        Some(&api_key_credentials()),
        &HashSet::new(),
        &ambient_headers,
    )
    .expect("built-in preview URLs MCP should attach when eligible");

    assert_eq!(
        installation.templatable_mcp_server().name,
        PREVIEW_URLS_MCP_SERVER_NAME
    );
    let resolved = AgentDriver::mcp_installations_to_json(vec![installation], &HashMap::new())
        .unwrap()
        .configs;
    let JSONTransportType::SSEServer { headers, .. } =
        &resolved[PREVIEW_URLS_MCP_SERVER_NAME].transport_type
    else {
        panic!("built-in preview URLs MCP must use HTTP transport");
    };
    assert_eq!(
        headers.get(CLOUD_AGENT_ID_HEADER).map(String::as_str),
        Some("task-abc")
    );
    assert_eq!(
        headers
            .get(AMBIENT_WORKLOAD_TOKEN_HEADER)
            .map(String::as_str),
        Some("test-workload-token")
    );
}

#[test]
#[serial_test::serial]
fn builtin_preview_urls_mcp_for_oz_skips_when_flag_disabled() {
    let _flag = FeatureFlag::PreviewUrlsMcp.override_enabled(false);
    let ambient_headers = vec![(
        AMBIENT_WORKLOAD_TOKEN_HEADER.to_string(),
        "test-workload-token".to_string(),
    )];
    assert!(
        AgentDriver::builtin_preview_urls_mcp_for_run(
            Some(&api_key_credentials()),
            &HashSet::new(),
            &ambient_headers,
        )
        .is_none()
    );
}

#[test]
#[serial_test::serial]
fn builtin_preview_urls_mcp_for_oz_skips_without_credentials() {
    let _flag = FeatureFlag::PreviewUrlsMcp.override_enabled(true);
    let ambient_headers = vec![(
        AMBIENT_WORKLOAD_TOKEN_HEADER.to_string(),
        "test-workload-token".to_string(),
    )];
    assert!(
        AgentDriver::builtin_preview_urls_mcp_for_run(None, &HashSet::new(), &ambient_headers)
            .is_none()
    );
}

#[test]
#[serial_test::serial]
fn builtin_preview_urls_mcp_for_oz_skips_without_workload_token() {
    let _flag = FeatureFlag::PreviewUrlsMcp.override_enabled(true);
    let ambient_headers = vec![(CLOUD_AGENT_ID_HEADER.to_string(), "task-abc".to_string())];
    assert!(
        AgentDriver::builtin_preview_urls_mcp_for_run(
            Some(&api_key_credentials()),
            &HashSet::new(),
            &ambient_headers,
        )
        .is_none()
    );
}

#[test]
#[serial_test::serial]
fn builtin_preview_urls_mcp_for_oz_skips_with_empty_workload_token() {
    let _flag = FeatureFlag::PreviewUrlsMcp.override_enabled(true);
    let ambient_headers = vec![(AMBIENT_WORKLOAD_TOKEN_HEADER.to_string(), String::new())];
    assert!(
        AgentDriver::builtin_preview_urls_mcp_for_run(
            Some(&api_key_credentials()),
            &HashSet::new(),
            &ambient_headers,
        )
        .is_none()
    );
}

#[test]
#[serial_test::serial]
fn builtin_preview_urls_mcp_for_oz_preserves_exact_name_collision() {
    let _flag = FeatureFlag::PreviewUrlsMcp.override_enabled(true);
    let taken_server_names = HashSet::from([PREVIEW_URLS_MCP_SERVER_NAME.to_string()]);
    let ambient_headers = vec![(
        AMBIENT_WORKLOAD_TOKEN_HEADER.to_string(),
        "test-workload-token".to_string(),
    )];

    assert!(
        AgentDriver::builtin_preview_urls_mcp_for_run(
            Some(&api_key_credentials()),
            &taken_server_names,
            &ambient_headers,
        )
        .is_none()
    );
}

fn explicit_http_server(url: &str) -> JSONMCPServer {
    JSONMCPServer {
        transport_type: JSONTransportType::SSEServer {
            url: url.to_string(),
            headers: HashMap::new(),
        },
    }
}

#[test]
fn managed_resolution_failure_includes_uid_and_message() {
    let uuid = Uuid::parse_str("550e8400-e29b-41d4-a716-446655440000").unwrap();
    let mut mock = MockManagedMcpClient::new();
    mock.expect_create_managed_mcp_client_config()
        .times(1)
        .returning(|_| Err(anyhow::anyhow!("not active")));

    let err = block_on(AgentDriver::resolve_mcp_specs_with_local_uuids(
        &[MCPSpec::Uuid(uuid)],
        &HashSet::new(),
        Arc::new(mock),
        None,
    ))
    .unwrap_err();

    match err {
        AgentDriverError::ManagedMcpResolutionFailed { uid, message } => {
            assert_eq!(uid, uuid);
            assert!(message.contains("not active"));
        }
        other => panic!("expected managed MCP resolution failure, got {other:?}"),
    }
}

fn transient_managed_mcp_error() -> anyhow::Error {
    // A transport-level 503 with no GraphQL user-facing payload, matching what
    // `send_graphql_request` produces for a genuinely transient backend failure (as opposed
    // to a `UserFacingError`, which `ManagedMcpClient::create_managed_mcp_client_config`
    // converts into a plain, untyped `anyhow!(message)`).
    anyhow::Error::new(GraphQLError::HttpError {
        status: StatusCode::SERVICE_UNAVAILABLE,
        body: "unavailable".to_string(),
    })
}

#[test]
fn managed_resolution_retries_transient_error_then_succeeds() {
    let uuid = Uuid::parse_str("550e8400-e29b-41d4-a716-446655440000").unwrap();
    let config_json =
        r#"{"mcpServers":{"GitHub MCP":{"command":"npx","env":{"API_TOKEN":"{{API_TOKEN}}"}}}}"#;
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_clone = Arc::clone(&calls);
    let mut mock = MockManagedMcpClient::new();
    mock.expect_create_managed_mcp_client_config()
        .times(2)
        .returning(move |_| {
            if calls_clone.fetch_add(1, Ordering::SeqCst) == 0 {
                Err(transient_managed_mcp_error())
            } else {
                Ok(managed_client_config_output(config_json))
            }
        });

    let resolved = block_on(AgentDriver::resolve_mcp_specs_with_local_uuids(
        &[MCPSpec::Uuid(uuid)],
        &HashSet::new(),
        Arc::new(mock),
        None,
    ))
    .unwrap();

    assert_eq!(resolved.ephemeral_installations.len(), 1);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

fn install_profile_mcp_server(app: &mut App, json: &str) -> Uuid {
    let parsed_profile_server = ParsedTemplatableMCPServerResult::from_user_json(json)
        .expect("profile MCP configuration should parse")
        .into_iter()
        .next()
        .expect("profile MCP configuration should contain one server");
    let profile_server = parsed_profile_server.templatable_mcp_server;
    let profile_variables = parsed_profile_server
        .templatable_mcp_server_installation
        .expect("profile MCP configuration should produce an installation")
        .variable_values()
        .clone();
    let profile_uuid = TemplatableMCPServerManager::handle(app).update(app, |manager, ctx| {
        manager
            .install_from_template(profile_server, profile_variables, false, ctx)
            .expect("profile MCP server should install")
            .uuid()
    });
    AIExecutionProfilesModel::handle(app).update(app, |profiles, ctx| {
        profiles.add_to_mcp_allowlist(&profiles.default_profile_id(), &profile_uuid, ctx);
    });
    profile_uuid
}

fn runnable_mcp_server_json(name: &str) -> String {
    let server = if cfg!(windows) {
        serde_json::json!({
            "command": "powershell.exe",
            "args": ["-NoProfile", "-Command", "Start-Sleep -Seconds 5"]
        })
    } else {
        serde_json::json!({
            "command": "sh",
            "args": ["-c", "sleep 5"]
        })
    };
    let mut servers = serde_json::Map::new();
    servers.insert(name.to_string(), server);
    serde_json::Value::Object(servers).to_string()
}

#[test]
#[serial_test::serial]
fn configured_and_profile_mcp_servers_wait_for_environment_setup() {
    const SETUP_TIMEOUT: Duration = Duration::from_secs(30);

    let _factory_mcp_flag = FeatureFlag::FactoryMcp.override_enabled(false);
    let _global_skills_flag = FeatureFlag::OzPlatformSkills.override_enabled(false);

    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        app.add_singleton_model(|_| simple_logger::manager::LogManager::new());
        let file_based_mcp = FileBasedMcpFixture::register(&mut app);
        file_based_mcp.complete_initial_global_scan(&mut app);
        let terminal_view = add_window_with_terminal(&mut app, None);
        let deadline = Instant::now() + SETUP_TIMEOUT;
        let session_id = loop {
            let session_id = terminal_view.read(&app, |terminal, ctx| {
                let session_id = terminal.active_block_session_id()?;
                terminal.sessions_model().as_ref(ctx).get(session_id)?;
                Some(session_id)
            });
            if let Some(session_id) = session_id {
                break session_id;
            }
            assert!(
                Instant::now() < deadline,
                "test terminal session should bootstrap"
            );
            Timer::after(Duration::from_millis(10)).await;
        };
        terminal_view.update(&mut app, |terminal, ctx| {
            terminal.sessions_model().update(ctx, |sessions, _| {
                sessions.register_session_for_test(SessionInfo::new_for_test().with_id(session_id));
            });
        });
        let (executed_command_tx, mut executed_command_rx) = mpsc::unbounded();
        app.update(|ctx| {
            ctx.subscribe_to_view(&terminal_view, move |_, event, _| {
                if let TerminalViewEvent::ExecuteCommand(event) = event {
                    let _ = executed_command_tx.unbounded_send(event.command.clone());
                }
            });
        });

        let profile_uuid =
            install_profile_mcp_server(&mut app, &runnable_mcp_server_json("profile-server"));

        let started_uuids = Rc::new(RefCell::new(HashSet::new()));
        let (both_started_tx, both_started_rx) = oneshot::channel();
        let both_started_tx = Rc::new(RefCell::new(Some(both_started_tx)));
        app.update(|ctx| {
            let started_uuids = Rc::clone(&started_uuids);
            let both_started_tx = Rc::clone(&both_started_tx);
            ctx.subscribe_to_model(
                &TemplatableMCPServerManager::handle(ctx),
                move |_, event, _| {
                    if let TemplatableMCPServerManagerEvent::StateChanged {
                        uuid,
                        state: MCPServerState::Starting,
                    } = event
                    {
                        let mut started_uuids = started_uuids.borrow_mut();
                        started_uuids.insert(*uuid);
                        if started_uuids.contains(&profile_uuid)
                            && started_uuids.iter().any(|uuid| *uuid != profile_uuid)
                            && let Some(tx) = both_started_tx.borrow_mut().take()
                        {
                            let _ = tx.send(());
                        }
                    }
                },
            );
        });

        let driver_terminal_view = terminal_view.clone();
        let driver_handle = app.add_model(|ctx| {
            let terminal_driver =
                TerminalDriver::create_from_existing_view(driver_terminal_view, ctx);
            let mut driver = AgentDriver::new_for_test(std::env::temp_dir(), terminal_driver, ctx);
            driver.workspace = Some(crate::ai::agent_sdk::driver::WorkspaceState::Pending(
                WorkspaceConfiguration::from_legacy(
                    Some(&AmbientAgentEnvironment::new(
                        "test".to_string(),
                        None,
                        vec![],
                        String::new(),
                        vec!["environment-setup-is-still-running".to_string()],
                    )),
                    Vec::new(),
                    Vec::new(),
                    false,
                )
                .unwrap(),
            ));
            driver.mcp_startup_timeout = Duration::from_secs(5);
            driver
        });
        let task = Task {
            prompt: AgentRunPrompt::Local(String::new()),
            model: None,
            profile: None,
            mcp_specs: vec![MCPSpec::Json(runnable_mcp_server_json("task-server"))],
            harness: HarnessKind::Oz,
        };
        driver_handle.update(&mut app, |_, ctx| {
            let foreground = ctx.spawner();
            ctx.spawn(
                async move {
                    let _ = AgentDriver::run_internal(task, foreground).await;
                },
                |_, _, _| {},
            );
        });

        let deadline = Instant::now() + SETUP_TIMEOUT;
        loop {
            let pending_command = terminal_view.read(&app, |terminal, ctx| {
                if terminal.has_pending_command_or_awaiting_completion(ctx) {
                    terminal
                        .input()
                        .read(ctx, |input, ctx| input.buffer_text(ctx))
                } else {
                    String::new()
                }
            });
            if !pending_command.is_empty() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "environment setup command should become pending"
            );
            Timer::after(Duration::from_millis(10)).await;
        }

        assert!(
            started_uuids.borrow().is_empty(),
            "task/config and profile MCP servers must remain stopped while environment setup is pending"
        );
        let session_info = SessionInfo::new_for_test();
        let session_id = session_info.session_id;
        terminal_view.update(&mut app, |terminal, ctx| {
            terminal
                .model
                .lock()
                .block_list_mut()
                .active_block_for_test()
                .set_session_id(session_id);
            terminal
                .model_event_dispatcher()
                .update(ctx, |dispatcher, _| {
                    dispatcher.set_active_session_id(session_id);
                });
            terminal.sessions_model().update(ctx, |sessions, ctx| {
                sessions.initialize_bootstrapped_session(
                    session_info,
                    "test command".to_string(),
                    vec![],
                    None,
                    ctx,
                );
            });
        });
        let mut history_handle = History::handle(&app);
        History::initialized_sessions(&mut history_handle, &mut app, vec![session_id]).await;
        terminal_view.update(&mut app, |terminal, ctx| {
            terminal.input().update(ctx, |input, ctx| {
                input.set_active_block_metadata(
                    BlockMetadata::new(Some(session_id), None),
                    false,
                    ctx,
                );
            });
        });

        let mut executed_commands = Vec::new();
        for _ in 0..4 {
            let deadline = Instant::now() + SETUP_TIMEOUT;
            // Pending commands can auto-execute before the test observes the input buffer.
            let executed_command = loop {
                terminal_view.update(&mut app, |terminal, ctx| {
                    terminal.execute_pending_command((), ctx);
                });
                if let Some(command) = executed_command_rx.next().now_or_never() {
                    break command.expect("terminal execution subscription should remain active");
                }
                assert!(
                    Instant::now() < deadline,
                    "next environment setup command should execute after {executed_commands:?}"
                );
                Timer::after(Duration::from_millis(10)).await;
            };
            terminal_view.update(&mut app, |terminal, _| {
                let mut model = terminal.model.lock();
                model.simulate_cmd(executed_command.as_str());
                model.finish_block();
            });
            executed_commands.push(executed_command);
        }
        assert_eq!(executed_commands[0], "export CI=true");
        assert!(
            executed_commands
                .iter()
                .any(|command| command == "environment-setup-is-still-running"),
            "configured environment setup command should execute"
        );

        both_started_rx
            .with_timeout(SETUP_TIMEOUT)
            .await
            .expect("task/config and profile MCP servers should start after environment setup")
            .expect("MCP startup state subscription should remain active");

        let started_uuids = started_uuids.borrow().clone();
        TemplatableMCPServerManager::handle(&app).update(&mut app, |manager, ctx| {
            for uuid in started_uuids {
                manager.shutdown_server(uuid, ctx);
                assert!(matches!(
                    manager.get_server_state(uuid),
                    Some(MCPServerState::NotRunning)
                ));
            }
        });
    });
}

#[test]
fn managed_resolution_does_not_retry_permanent_typed_http_error() {
    // A typed but permanent (403) transport error must fail fast, same as the untyped
    // user-facing error covered by `managed_resolution_failure_includes_uid_and_message`.
    let uuid = Uuid::parse_str("550e8400-e29b-41d4-a716-446655440000").unwrap();
    let mut mock = MockManagedMcpClient::new();
    mock.expect_create_managed_mcp_client_config()
        .times(1)
        .returning(|_| {
            Err(anyhow::Error::new(GraphQLError::HttpError {
                status: StatusCode::FORBIDDEN,
                body: "forbidden".to_string(),
            }))
        });

    let err = block_on(AgentDriver::resolve_mcp_specs_with_local_uuids(
        &[MCPSpec::Uuid(uuid)],
        &HashSet::new(),
        Arc::new(mock),
        None,
    ))
    .unwrap_err();

    assert!(matches!(
        err,
        AgentDriverError::ManagedMcpResolutionFailed { uid, .. } if uid == uuid
    ));
}

#[test]
fn managed_resolution_exhausts_retry_budget_on_persistent_transient_error() {
    let uuid = Uuid::parse_str("550e8400-e29b-41d4-a716-446655440000").unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_clone = Arc::clone(&calls);
    let mut mock = MockManagedMcpClient::new();
    mock.expect_create_managed_mcp_client_config()
        .times(MANAGED_MCP_RESOLVE_MAX_ATTEMPTS)
        .returning(move |_| {
            calls_clone.fetch_add(1, Ordering::SeqCst);
            Err(transient_managed_mcp_error())
        });

    let err = block_on(AgentDriver::resolve_mcp_specs_with_local_uuids(
        &[MCPSpec::Uuid(uuid)],
        &HashSet::new(),
        Arc::new(mock),
        None,
    ))
    .unwrap_err();

    assert!(matches!(
        err,
        AgentDriverError::ManagedMcpResolutionFailed { uid, .. } if uid == uuid
    ));
    // A persistently transient error must still exhaust the full retry budget rather than
    // giving up early, and must not retry beyond it.
    assert_eq!(
        calls.load(Ordering::SeqCst),
        MANAGED_MCP_RESOLVE_MAX_ATTEMPTS
    );
}

#[test]
fn well_known_resolution_retries_transient_error_then_succeeds() {
    let _flag = FeatureFlag::WellKnownMcpIds.override_enabled(true);
    let config_json = r#"{"mcpServers":{"linear":{"url":"https://app.warp.dev/mcp/integration-proxy/linear","headers":{"Authorization":"Bearer tok"}}}}"#;
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_clone = Arc::clone(&calls);
    let mut mock = MockManagedMcpClient::new();
    mock.expect_create_managed_mcp_client_config()
        .times(2)
        .returning(move |_| {
            if calls_clone.fetch_add(1, Ordering::SeqCst) == 0 {
                Err(transient_managed_mcp_error())
            } else {
                Ok(managed_client_config_output(config_json))
            }
        });

    // A transient failure must not silently skip the server the way a permanent one does
    // (see `well_known_resolution_failure_skips_server`): it should retry and still resolve.
    let resolved = block_on(AgentDriver::resolve_mcp_specs_with_local_uuids(
        &[MCPSpec::WellKnown("linear".to_string())],
        &HashSet::new(),
        Arc::new(mock),
        None,
    ))
    .unwrap();

    assert_eq!(resolved.ephemeral_installations.len(), 1);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

// ── First-turn readiness for file-based MCP servers ─────────────────────────

/// The file-based MCP singletons omitted by the terminal test setup. The watcher is inert, so
/// the manager only ever sees the events a test emits through [`Self::emit`] and no background
/// scan of the real global config paths can race with them.
struct FileBasedMcpFixture {
    watcher: ModelHandle<FileMCPWatcher>,
    manager: ModelHandle<FileBasedMCPManager>,
}

impl FileBasedMcpFixture {
    fn register(app: &mut App) -> Self {
        let watcher = app.add_singleton_model(|_| FileMCPWatcher::new_inert());
        let manager = app.add_singleton_model(FileBasedMCPManager::new);
        Self { watcher, manager }
    }

    /// Delivers `event` to the manager through its real watcher subscription.
    fn emit(&self, app: &mut App, event: FileMCPWatcherEvent) {
        self.watcher.update(app, |_, ctx| ctx.emit(event));
    }

    fn complete_initial_global_scan(&self, app: &mut App) {
        self.emit(
            app,
            FileMCPWatcherEvent::ScanComplete(PendingScan::InitialGlobal),
        );
    }

    fn remove_config(&self, app: &mut App, server: &SimulatedGlobalServer) {
        self.emit(
            app,
            FileMCPWatcherEvent::ConfigRemoved {
                config_path: server.config_path.clone(),
                root_path: server.root_path.clone(),
                provider: MCPProvider::Warp,
            },
        );
    }
}

/// One auto-started global Warp server, as tracked after a simulated parse of the managed
/// Warp MCP config.
struct SimulatedGlobalServer {
    installation_uuid: Uuid,
    config_path: PathBuf,
    root_path: PathBuf,
}

#[derive(Clone, Copy)]
enum InitialGlobalScan {
    Pending,
    Complete,
}

/// Simulates the global Warp config parsing one server, then leaves the initial global scan
/// in `scan` state. `None` when this platform has no managed Warp MCP config path.
fn simulate_global_warp_server(
    app: &mut App,
    fixture: &FileBasedMcpFixture,
    scan: InitialGlobalScan,
) -> Option<SimulatedGlobalServer> {
    let warp_mcp_config_path = warp_managed_mcp_config_path()?;
    let servers = ParsedTemplatableMCPServerResult::from_user_json(
        r#"{"global-warp": {"command": "npx", "args": ["warp"]}}"#,
    )
    .unwrap_or_default();
    fixture.emit(
        app,
        FileMCPWatcherEvent::ConfigParsed {
            config_path: warp_mcp_config_path.config_path.clone(),
            root_path: warp_mcp_config_path.root_path.clone(),
            provider: MCPProvider::Warp,
            servers,
        },
    );
    match scan {
        InitialGlobalScan::Pending => {}
        InitialGlobalScan::Complete => fixture.complete_initial_global_scan(app),
    }

    let installation_uuid = fixture.manager.read(app, |manager, _| {
        manager
            .global_warp_servers()
            .into_iter()
            .map(|installation| installation.uuid())
            .next()
            .expect("the global Warp server should have been auto-started")
    });
    Some(SimulatedGlobalServer {
        installation_uuid,
        config_path: warp_mcp_config_path.config_path,
        root_path: warp_mcp_config_path.root_path,
    })
}

fn setup_agent_driver(app: &mut App) -> ModelHandle<AgentDriver> {
    let terminal_view = add_window_with_terminal(app, None);
    app.add_model(|ctx| {
        let terminal_driver = TerminalDriver::create_from_existing_view(terminal_view, ctx);
        AgentDriver::new_for_test(std::env::temp_dir(), terminal_driver, ctx)
    })
}

fn noop_setup_events(ctx: &ModelContext<AgentDriver>) -> SetupClientEventReporter {
    SetupClientEventReporter::noop(
        ServerApiProvider::as_ref(ctx).get_ai_client(),
        ctx.background_executor(),
    )
}

#[test]
#[serial_test::serial]
fn initial_global_scan_wait_resolves_after_pending_scan_completes() {
    let _flag_guard = FeatureFlag::FileBasedMcp.override_enabled(true);

    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        let fixture = FileBasedMcpFixture::register(&mut app);
        let Some(server) =
            simulate_global_warp_server(&mut app, &fixture, InitialGlobalScan::Pending)
        else {
            return;
        };
        let driver_handle = setup_agent_driver(&mut app);

        let (scan_tx, mut scan_rx) = oneshot::channel::<Vec<Uuid>>();
        driver_handle.update(&mut app, |driver, ctx| {
            let wait =
                driver.wait_for_initial_global_file_based_mcp_scan(Duration::from_secs(5), ctx);
            ctx.spawn(wait, move |_, wait_uuids, _| {
                let _ = scan_tx.send(wait_uuids);
            });
        });

        assert!(
            scan_rx.try_recv().unwrap().is_none(),
            "the scan wait must remain pending before the completion event"
        );

        fixture.complete_initial_global_scan(&mut app);

        let wait_uuids = scan_rx
            .await
            .expect("the scan wait should resolve after the completion event");
        assert_eq!(
            wait_uuids,
            vec![server.installation_uuid],
            "the completion event should provide the frozen wait set"
        );
    });
}

fn assert_initial_global_mcp_readiness_wait_unblocks_on(state: MCPServerState) {
    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        let fixture = FileBasedMcpFixture::register(&mut app);
        let Some(server) =
            simulate_global_warp_server(&mut app, &fixture, InitialGlobalScan::Complete)
        else {
            return;
        };
        let driver_handle = setup_agent_driver(&mut app);

        let (ready_tx, mut ready_rx) = oneshot::channel::<()>();
        driver_handle.update(&mut app, |driver, ctx| {
            let wait = driver.wait_for_file_based_mcps_running(
                vec![server.installation_uuid],
                Duration::from_secs(5),
                ctx,
            );
            ctx.spawn(wait, move |_, (), _| {
                let _ = ready_tx.send(());
            });
        });

        assert!(
            ready_rx.try_recv().unwrap().is_none(),
            "must not resolve while the server is still starting"
        );

        TemplatableMCPServerManager::handle(&app).update(&mut app, |manager, ctx| {
            manager.change_server_state(server.installation_uuid, state, ctx);
        });

        ready_rx.await.unwrap_or_else(|_| {
            panic!("readiness wait should resolve once the server reaches {state:?}")
        });
    });
}

#[test]
#[serial_test::serial]
fn initial_global_mcp_readiness_wait_unblocks_on_terminal_states() {
    let _flag_guard = FeatureFlag::FileBasedMcp.override_enabled(true);
    assert_initial_global_mcp_readiness_wait_unblocks_on(MCPServerState::Running);
    assert_initial_global_mcp_readiness_wait_unblocks_on(MCPServerState::FailedToStart);
}

/// Scan completion and readiness together must stay within one shared timeout budget: a scan
/// that completes near the deadline must leave the following readiness wait only the small
/// remainder, not a fresh full timeout. Regression test for a doubled-budget bug where each
/// phase got its own full `MCP_SERVER_STARTUP_TIMEOUT`.
#[test]
#[serial_test::serial]
fn initial_global_scan_and_readiness_share_one_bounded_timeout_budget() {
    let _flag_guard = FeatureFlag::FileBasedMcp.override_enabled(true);

    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        let fixture = FileBasedMcpFixture::register(&mut app);
        if simulate_global_warp_server(&mut app, &fixture, InitialGlobalScan::Pending).is_none() {
            return;
        }
        let driver_handle = setup_agent_driver(&mut app);

        // A short stand-in for `MCP_SERVER_STARTUP_TIMEOUT` so the test runs fast. The scan
        // completes deliberately close to this deadline, leaving only a small remainder for
        // the following readiness wait, which nothing ever settles.
        let budget = Duration::from_millis(400);
        let scan_completion_delay = budget - Duration::from_millis(80);
        let (done_tx, done_rx) = oneshot::channel::<()>();
        let start = Instant::now();
        driver_handle.update(&mut app, |driver, ctx| {
            let scan = driver.wait_for_initial_global_file_based_mcp_scan(budget, ctx);
            let setup_events = noop_setup_events(ctx);
            let foreground = ctx.spawner();
            ctx.spawn(
                async move {
                    AgentDriver::await_file_based_mcp_startup(
                        SetupStep::InitialGlobalMcpScan,
                        SetupStep::InitialGlobalMcpReadiness,
                        scan,
                        budget,
                        &setup_events,
                        &foreground,
                    )
                    .await
                    .expect("file-based MCP startup is non-fatal");
                    let _ = done_tx.send(());
                },
                |_, _, _| {},
            );
        });

        Timer::after(scan_completion_delay).await;
        fixture.complete_initial_global_scan(&mut app);

        done_rx
            .await
            .expect("the shared startup wait should resolve");
        let elapsed = start.elapsed();
        assert!(
            elapsed >= budget,
            "the readiness wait must actually run for the remainder of the budget rather than \
             being skipped; took {elapsed:?}"
        );
        assert!(
            elapsed < budget + Duration::from_millis(200),
            "scan completion plus readiness must stay within one shared budget ({budget:?}), \
             not compound into a second full timeout; took {elapsed:?}"
        );
    });
}

/// A global config removed *before* the readiness wait ever subscribes must be treated as
/// already settled: an absent/despawned installation is no longer awaited at all, so the wait
/// resolves immediately instead of subscribing and burning its configured timeout. Regression
/// test: the initial pending-check previously only consulted `TemplatableMCPServerManager`
/// state, which never records that an installation was despawned entirely.
#[test]
#[serial_test::serial]
fn initial_global_mcp_readiness_wait_settles_immediately_when_config_removed_before_subscribing() {
    let _flag_guard = FeatureFlag::FileBasedMcp.override_enabled(true);

    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        let fixture = FileBasedMcpFixture::register(&mut app);
        let Some(server) =
            simulate_global_warp_server(&mut app, &fixture, InitialGlobalScan::Complete)
        else {
            return;
        };

        // Remove the global config before the readiness wait is ever created, as if the file
        // was deleted between the scan completing and this join running.
        fixture.remove_config(&mut app, &server);
        let driver_handle = setup_agent_driver(&mut app);

        // A generous configured timeout the readiness wait should NOT need at all.
        let configured_timeout = Duration::from_secs(5);
        let resolved_immediately = driver_handle
            .update(&mut app, |driver, ctx| {
                driver.wait_for_file_based_mcps_running(
                    vec![server.installation_uuid],
                    configured_timeout,
                    ctx,
                )
            })
            .now_or_never();

        assert!(
            resolved_immediately.is_some(),
            "a despawned installation must be settled up front, not subscribed and awaited"
        );
    });
}

/// A global config removed *after* the readiness wait has already subscribed must settle it via
/// the despawn's `NotRunning` transition, rather than exhausting the full configured timeout.
/// Regression test: the readiness wait previously only treated `Running` and `FailedToStart` as
/// terminal, so a deleted config's `NotRunning` was ignored and the wait hung for the whole
/// budget.
///
/// Drives the real `ConfigRemoved` → `DespawnServers` sequence through `FileBasedMCPManager`
/// rather than injecting the `NotRunning` transition directly. The test harness's
/// `TemplatableMCPServerManager` singleton (registered via `Default`, not the production
/// `::new` constructor, so the suite doesn't need the auth/server-API singletons `::new` wires
/// up) does not itself subscribe to `FileBasedMCPManagerEvent::DespawnServers`, so this test
/// stands in for that one subscription — calling only the same public `shutdown_server` the
/// production subscription calls — to let the rest of the removal sequence run for real.
#[test]
#[serial_test::serial]
fn initial_global_mcp_readiness_wait_settles_on_notrunning_after_subscribing() {
    let _flag_guard = FeatureFlag::FileBasedMcp.override_enabled(true);

    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        let fixture = FileBasedMcpFixture::register(&mut app);
        let Some(server) =
            simulate_global_warp_server(&mut app, &fixture, InitialGlobalScan::Complete)
        else {
            return;
        };

        // Stand in for the `DespawnServers` subscription that the production
        // `TemplatableMCPServerManager::new` constructor wires up (and that this harness's
        // `Default`-constructed singleton skips), so the real `ConfigRemoved` below drives a
        // real `shutdown_server` call instead of a directly-injected state transition.
        TemplatableMCPServerManager::handle(&app).update(&mut app, |_, ctx| {
            ctx.subscribe_to_model(&fixture.manager, |me, _, event, ctx| {
                if let FileBasedMCPManagerEvent::DespawnServers { installation_uuids } = event {
                    for uuid in installation_uuids {
                        me.shutdown_server(*uuid, ctx);
                    }
                }
            });
        });
        let driver_handle = setup_agent_driver(&mut app);

        // A generous configured timeout the readiness wait should NOT need: the removal below
        // must settle it almost immediately instead.
        let configured_timeout = Duration::from_secs(5);
        let (ready_tx, ready_rx) = oneshot::channel::<()>();
        driver_handle.update(&mut app, |driver, ctx| {
            let wait = driver.wait_for_file_based_mcps_running(
                vec![server.installation_uuid],
                configured_timeout,
                ctx,
            );
            ctx.spawn(wait, move |_, (), _| {
                let _ = ready_tx.send(());
            });
        });

        // Remove the global config, as if the file were deleted after the scan completed and
        // the readiness wait had already subscribed. This is the real sequence: `ConfigRemoved`
        // → `FileBasedMCPManager::remove_if_orphaned` → `DespawnServers` → (via the stand-in
        // subscription above) `shutdown_server` → `NotRunning`.
        fixture.remove_config(&mut app, &server);

        ready_rx
            .with_timeout(Duration::from_millis(500))
            .await
            .expect("the removal's NotRunning transition should settle the wait promptly")
            .expect("readiness wait task should not have been dropped");
    });
}

/// A wait that times out must tear down its own subscription before resolving: otherwise a
/// later, unrelated terminal-state event for one of its still-pending UUIDs reaches its
/// (still-installed) closure, which calls `unsubscribe_from_model` once its own pending set
/// empties -- and that call removes *every* driver-to-manager subscription, silently killing a
/// different, currently-active wait's subscription too. Regression test: start wait A with a
/// short timeout, let it time out, start wait B for a different UUID, then drive A's UUID to a
/// terminal state (the "late" event) and assert B is unaffected -- it must still resolve once
/// its own UUID later settles.
#[test]
#[serial_test::serial]
fn timed_out_wait_does_not_tear_down_a_later_waits_subscription() {
    let _flag_guard = FeatureFlag::FileBasedMcp.override_enabled(true);

    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        let fixture = FileBasedMcpFixture::register(&mut app);

        // Scope and auto-start eligibility don't matter here -- only that both installations
        // are tracked (so `is_file_based_mcp_pending` finds their hash) and never reach a
        // terminal state on their own. Nothing touches the filesystem, so this path need not
        // exist.
        let root_path = std::env::temp_dir().join(format!("warp-test-mcp-root-{}", Uuid::new_v4()));
        let config_path = root_path.join(".mcp.json");
        let servers = ParsedTemplatableMCPServerResult::from_user_json(
            r#"{"wait-a": {"command": "npx", "args": ["a"]}, "wait-b": {"command": "npx", "args": ["b"]}}"#,
        )
        .unwrap_or_default();
        fixture.emit(
            &mut app,
            FileMCPWatcherEvent::ConfigParsed {
                config_path,
                root_path,
                provider: MCPProvider::Warp,
                servers,
            },
        );
        let (uuid_a, uuid_b) = fixture.manager.read(&app, |manager, _| {
            let uuid_for = |name: &str| {
                manager
                    .file_based_servers()
                    .into_iter()
                    .find(|installation| installation.templatable_mcp_server().name == name)
                    .map(|installation| installation.uuid())
                    .expect("the server should have been tracked")
            };
            (uuid_for("wait-a"), uuid_for("wait-b"))
        });
        let driver_handle = setup_agent_driver(&mut app);

        // Wait A: a short timeout, so it genuinely times out (nothing ever settles uuid_a
        // during this window) before wait B ever starts.
        let (a_tx, a_rx) = oneshot::channel::<()>();
        driver_handle.update(&mut app, |driver, ctx| {
            let wait = driver.wait_for_file_based_mcps_running(
                vec![uuid_a],
                Duration::from_millis(50),
                ctx,
            );
            ctx.spawn(wait, move |_, (), _| {
                let _ = a_tx.send(());
            });
        });
        a_rx.await.expect("wait A should resolve once it times out");

        // Wait B starts only after A has already timed out, for a different UUID.
        let (b_tx, mut b_rx) = oneshot::channel::<()>();
        driver_handle.update(&mut app, |driver, ctx| {
            let wait =
                driver.wait_for_file_based_mcps_running(vec![uuid_b], Duration::from_secs(5), ctx);
            ctx.spawn(wait, move |_, (), _| {
                let _ = b_tx.send(());
            });
        });
        assert!(
            b_rx.try_recv().unwrap().is_none(),
            "wait B must not resolve before its own uuid settles"
        );

        // The "late" terminal event for A's uuid: if A's subscription is still installed here,
        // this reaches its stale closure and (A's pending set only ever held this one uuid)
        // calls `unsubscribe_from_model`, tearing down every driver subscription -- B's too.
        TemplatableMCPServerManager::handle(&app).update(&mut app, |manager, ctx| {
            manager.change_server_state(uuid_a, MCPServerState::Running, ctx);
        });
        // If B's subscription were torn down here, dropping its closure would also drop its
        // captured oneshot sender, which cancels B's internal receiver and resolves B's wait
        // (via the non-fatal `SubscriptionDropped` branch) almost immediately -- *before* B's
        // own uuid ever settles. A plain, non-yielding check right after firing the event above
        // cannot observe this: resolving the cancellation requires the executor to poll B's
        // task at least once. Yield via a real timer first so that poll has a chance to happen,
        // then assert B's channel is still empty -- catching a torn-down subscription regardless
        // of whether it resolves via cancellation or (if B's own uuid happened to match) a
        // spurious success.
        Timer::after(Duration::from_millis(50)).await;
        assert!(
            b_rx.try_recv().unwrap().is_none(),
            "A's late terminal event must not have torn down (and so resolved, however \
             indirectly) B's subscription"
        );

        // B's own uuid settling must still resolve B normally, and must do so promptly via the
        // event -- not via wait B's own multi-second internal timeout, which resolves the
        // future regardless of whether its subscription is still installed and so would mask
        // a torn-down subscription if this wait were unbounded.
        TemplatableMCPServerManager::handle(&app).update(&mut app, |manager, ctx| {
            manager.change_server_state(uuid_b, MCPServerState::Running, ctx);
        });
        b_rx.with_timeout(Duration::from_millis(500))
            .await
            .expect(
                "wait B should resolve promptly via the event, not via its own internal timeout",
            )
            .expect("wait B's oneshot sender should not have been dropped");
    });
}

fn stdio_server(server: &JSONMCPServer) -> (&str, &[String], &HashMap<String, String>) {
    match &server.transport_type {
        JSONTransportType::CLIServer {
            command, args, env, ..
        } => (command, args, env),
        JSONTransportType::SSEServer { .. } => panic!("expected a stdio server"),
    }
}

fn computer_use_server(harness: Harness) -> Option<JSONMCPServer> {
    computer_use_server_for_model(harness, None)
}

fn computer_use_server_for_model(
    harness: Harness,
    model_id: Option<&str>,
) -> Option<JSONMCPServer> {
    let model = model_id.map(|model_id| HarnessModelConfig {
        model_id: model_id.to_owned(),
        reasoning_level: None,
    });
    computer_use_mcp_server(
        harness,
        model.as_ref(),
        "/opt/oz".to_owned(),
        None,
        true,
        HashMap::new(),
    )
}

#[test]
fn computer_use_mcp_server_matches_the_harness_model_family() {
    for (harness, model_family) in [(Harness::Claude, "anthropic"), (Harness::Codex, "openai")] {
        let server = computer_use_server(harness).expect("harness takes MCP servers");
        let (command, args, _) = stdio_server(&server);
        assert_eq!(command, "/opt/oz");
        assert_eq!(args, ["computer-use-mcp", "--model-family", model_family]);
    }
    for harness in [
        Harness::Gemini,
        Harness::Oz,
        Harness::OpenCode,
        Harness::Unknown,
    ] {
        assert!(computer_use_server(harness).is_none(), "{harness}");
    }
}

#[test]
fn pi_computer_use_mcp_server_follows_the_provider_of_the_run_model() {
    for (model_id, model_family) in [
        (Some("openai/gpt-5"), "openai"),
        (Some("anthropic/claude-sonnet-4"), "anthropic"),
        (Some("google/gemini-2.5-pro"), "anthropic"),
        // Only the provider itself selects the family, not a model routed through another one.
        (Some("openrouter/openai/gpt-5"), "anthropic"),
        (Some("default"), "anthropic"),
        (None, "anthropic"),
    ] {
        let server = computer_use_server_for_model(Harness::Pi, model_id)
            .expect("Pi takes the computer use MCP server");
        let (_, args, _) = stdio_server(&server);
        assert_eq!(
            args,
            ["computer-use-mcp", "--model-family", model_family],
            "{model_id:?}"
        );
    }
}

#[test]
fn the_model_does_not_change_the_family_of_a_single_provider_harness() {
    for (harness, model_id, model_family) in [
        (Harness::Claude, "openai/gpt-5", "anthropic"),
        (Harness::Codex, "anthropic/claude-sonnet-4", "openai"),
    ] {
        let server = computer_use_server_for_model(harness, Some(model_id))
            .expect("harness takes MCP servers");
        let (_, args, _) = stdio_server(&server);
        assert_eq!(
            args,
            ["computer-use-mcp", "--model-family", model_family],
            "{harness}"
        );
    }
}

#[test]
fn harnesses_that_host_the_computer_use_mcp_carry_the_computer_use_config() {
    let _computer_use_mcp = FeatureFlag::ComputerUseMcp.override_enabled(true);
    for harness in [Harness::Oz, Harness::Claude, Harness::Codex, Harness::Pi] {
        assert!(harness_takes_computer_use_config(harness), "{harness}");
    }
    for harness in [Harness::Gemini, Harness::OpenCode, Harness::Unknown] {
        assert!(!harness_takes_computer_use_config(harness), "{harness}");
    }
}

#[test]
fn only_oz_carries_the_computer_use_config_without_computer_use_mcp() {
    let _computer_use_mcp = FeatureFlag::ComputerUseMcp.override_enabled(false);
    assert!(harness_takes_computer_use_config(Harness::Oz));
    for harness in [
        Harness::Claude,
        Harness::Codex,
        Harness::Pi,
        Harness::Gemini,
        Harness::OpenCode,
        Harness::Unknown,
    ] {
        assert!(!harness_takes_computer_use_config(harness), "{harness}");
    }
}

#[test]
fn computer_use_mcp_server_gets_the_run_id_whether_or_not_recording_is_enabled() {
    let args_for = |run_id: Option<&str>, recording_enabled| {
        let server = computer_use_mcp_server(
            Harness::Claude,
            None,
            "/opt/oz".to_owned(),
            run_id.map(str::to_owned),
            recording_enabled,
            HashMap::new(),
        )
        .unwrap();
        stdio_server(&server).1.to_vec()
    };
    assert_eq!(
        args_for(Some("run-1"), true),
        [
            "computer-use-mcp",
            "--model-family",
            "anthropic",
            "--run-id",
            "run-1"
        ]
    );
    assert_eq!(
        args_for(Some("run-1"), false),
        [
            "computer-use-mcp",
            "--model-family",
            "anthropic",
            "--no-recording",
            "--run-id",
            "run-1"
        ]
    );
    assert_eq!(
        args_for(None, true),
        ["computer-use-mcp", "--model-family", "anthropic"]
    );
}

#[test]
fn computer_use_mcp_env_prefers_the_run_environment_and_skips_other_variables() {
    let resolved = HashMap::from([
        (OsString::from("DISPLAY"), OsString::from(":99")),
        (OsString::from("API_TOKEN"), OsString::from("secret")),
    ]);
    let env = computer_use_mcp_env(&resolved, |name| {
        matches!(name, "DISPLAY" | "XAUTHORITY" | "API_TOKEN")
            .then(|| OsString::from(format!("process-{name}")))
    });
    assert_eq!(
        env,
        HashMap::from([
            ("DISPLAY".to_owned(), ":99".to_owned()),
            ("XAUTHORITY".to_owned(), "process-XAUTHORITY".to_owned()),
        ])
    );
}

#[test]
fn configured_servers_take_precedence_over_the_computer_use_mcp() {
    let configured = JSONMCPServer {
        transport_type: JSONTransportType::SSEServer {
            url: "https://example.com/mcp".to_owned(),
            headers: HashMap::new(),
        },
    };
    let mut servers = ResolvedMCPServers::default();
    servers
        .configs
        .insert(COMPUTER_USE_MCP_SERVER_NAME.to_owned(), configured.clone());
    attach_computer_use_mcp(&mut servers, computer_use_server(Harness::Claude).unwrap());
    assert_eq!(servers.configs[COMPUTER_USE_MCP_SERVER_NAME], configured);
    assert!(servers.installation_ids.is_empty());
    assert!(servers.harness_settings.is_empty());

    let mut servers = ResolvedMCPServers::default();
    let computer_use = computer_use_server(Harness::Claude).unwrap();
    attach_computer_use_mcp(&mut servers, computer_use.clone());
    assert_eq!(servers.configs[COMPUTER_USE_MCP_SERVER_NAME], computer_use);
    assert_eq!(
        servers.installation_ids[COMPUTER_USE_MCP_SERVER_NAME],
        COMPUTER_USE_MCP_INSTALLATION_UUID
    );
    let settings = &servers.harness_settings[COMPUTER_USE_MCP_SERVER_NAME];
    assert_eq!(
        settings.forwarded_env_vars,
        [
            "WARP_API_KEY",
            "WARP_WORKLOAD_TOKEN",
            "OZ_RUN_ID",
            "WARP_SERVER_ROOT_URL",
            "WARP_WS_SERVER_URL",
            "WARP_SESSION_SHARING_SERVER_URL"
        ]
    );
    assert!(settings.run_scoped);
    assert!(servers.is_run_scoped(COMPUTER_USE_MCP_SERVER_NAME));
    assert!(settings.stateful);
}
