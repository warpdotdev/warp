//! Capability-gating helpers used during MCP server startup.
//!
//! Each `query_*_for` function pairs a capability check with the actual list
//! call from rmcp, gating the call on advertisement and failing soft on errors.
//! They take the list call as a closure so unit tests can drive the gate-and-
//! fail-soft control flow with a fake `RunningService` substitute.

use std::collections::HashMap;
use std::future::Future;
use std::time::Duration;

use cfg_if::cfg_if;
use cloud_object_models::{StaticEnvVar, TransportType};
use futures::{FutureExt as _, StreamExt as _, TryStreamExt as _};
use rmcp::model::{
    ClientConfig, ClientJsonRpcMessage, ClientRequest, DiscoverRequest, DiscoverRequestParams,
    ErrorCode, Implementation, InitializeRequest, ProtocolVersion, RequestId, RequestMetaObject,
    ServerJsonRpcMessage, ServerResult,
};
use rmcp::service::{
    ClientInitializeError, ClientLifecycleMode, ClientServiceExt as _, DynService, RunningService,
    select_protocol_version,
};
use rmcp::transport::ConfigureCommandExt as _;
use rmcp::transport::streamable_http_client::StreamableHttpClient;
use rmcp::{RoleClient, ServiceExt as _};
use simple_logger::SimpleLogger;
use tokio::io::AsyncBufReadExt as _;
use uuid::Uuid;
use warp_errors::report_error;

use super::TemplatableMCPServerInfo;
use crate::refreshable_headers::{RefreshableHeaderClient, RefreshableHeaders};

type ReqwestHttpTransport = rmcp::transport::StreamableHttpClientTransport<reqwest::Client>;
type ReqwestSseTransport = crate::sse_transport::SseClientTransport<reqwest::Client>;

/// Convert an rmcp error to a user-friendly error message.
pub fn error_to_user_message(error: &rmcp::RmcpError) -> String {
    match error {
        rmcp::RmcpError::ClientInitialize(err) => {
            format!("Failed to initialize client: {}", err)
        }
        rmcp::RmcpError::ServerInitialize(err) => {
            format!("Failed to initialize server: {}", err)
        }
        rmcp::RmcpError::TransportCreation { error, .. } => {
            format!("Failed to establish connection: {}", error)
        }
        rmcp::RmcpError::Runtime(err) => {
            format!("Runtime error: {}", err)
        }
        rmcp::RmcpError::Service(err) => match err {
            rmcp::ServiceError::McpError(_) => {
                "Server returned an error. Please check server logs for details.".to_string()
            }
            rmcp::ServiceError::TransportSend(_) => {
                "Failed to send data to server. Connection may have been lost.".to_string()
            }
            rmcp::ServiceError::TransportClosed => {
                "Connection closed unexpectedly. The server may have crashed.".to_string()
            }
            rmcp::ServiceError::UnexpectedResponse => {
                "Server sent an unexpected response. The server may be incompatible.".to_string()
            }
            rmcp::ServiceError::Cancelled { reason } => format!(
                "Operation was cancelled with reason: {}",
                reason.clone().unwrap_or("Unknown reason".to_string())
            ),
            rmcp::ServiceError::Timeout { timeout } => {
                format!(
                    "Connection timed out after {} seconds. The server may be unresponsive.",
                    timeout.as_secs()
                )
            }
            _ => format!("Service error: {}", err),
        },
        // The enum is marked as non-exhaustive, so we need a catch-all.
        _ => {
            format!("Error: {error}")
        }
    }
}

/// Builds a `HeaderMap` from a `HashMap<String, String>` of user-provided headers.
///
/// Invalid header names or values are skipped.
fn build_header_map(headers: &HashMap<String, String>) -> reqwest::header::HeaderMap {
    headers.try_into().unwrap_or_default()
}

/// Header names whose value Warp treats as a caller-supplied credential when
/// deciding whether a `401` means "authenticate me" or "your token was
/// rejected".
///
/// `Authorization` is the standard, but MCP servers behind API gateways
/// commonly take a bearer-equivalent in a bespoke key header instead.
const CREDENTIAL_HEADER_NAMES: [&str; 3] = ["authorization", "x-api-key", "api-key"];

/// Reports whether the caller configured a header that carries its own
/// credential, i.e. whether a `401` should be read as a rejection of that
/// credential rather than as an invitation to start OAuth.
fn has_caller_supplied_credential(headers: &HashMap<String, String>) -> bool {
    headers.iter().any(|(name, value)| {
        !value.trim().is_empty()
            && CREDENTIAL_HEADER_NAMES.contains(&name.to_ascii_lowercase().as_str())
    })
}

/// Reports whether a `WWW-Authenticate` value is an OAuth protected-resource
/// challenge, which is what the MCP authorization spec (via RFC 9728) requires
/// a server to return when it wants a client to begin an OAuth flow.
///
/// The `resource_metadata` parameter is the discriminator: a server that simply
/// rejected a bearer token answers with a plain `Bearer` challenge (often
/// `error="invalid_token"`) and no discovery pointer.
///
/// Matching is on the parameter *name*. A substring test over the raw value
/// would also fire on a rejection whose quoted `error_description` happened to
/// mention the term, routing that rejection back into OAuth and undoing the
/// distinction this function exists to draw.
fn is_oauth_challenge(www_authenticate: &str) -> bool {
    challenge_parameter_names(www_authenticate)
        .iter()
        .any(|name| name.eq_ignore_ascii_case("resource_metadata"))
}

/// Collects the parameter names of a `WWW-Authenticate` value, stepping over
/// quoted parameter values so their contents never contribute structure.
///
/// Deliberately lenient rather than a full RFC 9110 parser: the only question
/// asked of it is whether a given parameter name was present, and anything it
/// cannot make sense of yields no name, which fails safe toward treating the
/// challenge as a plain rejection.
fn challenge_parameter_names(www_authenticate: &str) -> Vec<&str> {
    let mut names = Vec::new();
    let mut rest = www_authenticate;

    while let Some(equals) = rest.find('=') {
        // The name is the last delimiter-separated token before `=`; anything
        // earlier belongs to a previous parameter or to the auth scheme (the
        // `Bearer` in `Bearer realm="x", error="y"`).
        let name = rest[..equals]
            .trim_end()
            .rsplit([',', ' ', '\t'])
            .next()
            .unwrap_or_default()
            .trim();
        if !name.is_empty() {
            names.push(name);
        }

        let after_equals = rest[equals + 1..].trim_start();
        rest = match after_equals.strip_prefix('"') {
            Some(unquoted) => {
                let mut escaped = false;
                let closing_quote = unquoted.char_indices().find_map(|(index, character)| {
                    if escaped {
                        escaped = false;
                        return None;
                    }
                    if character == '\\' {
                        escaped = true;
                        return None;
                    }
                    (character == '"').then_some(index)
                });
                closing_quote.map_or("", |closing| &unquoted[closing + 1..])
            }
            None => match after_equals.find(',') {
                Some(comma) => &after_equals[comma + 1..],
                None => "",
            },
        };
    }

    names
}

/// The `User-Agent` sent to remote MCP servers. Matches the one warp-server sends on managed MCP
/// requests, so servers and WAF allowlists see one Warp MCP client identity.
///
/// reqwest sends no `User-Agent` by default, and some servers (e.g. Snowflake's managed MCP
/// servers) reject such requests with a `400`.
const MCP_USER_AGENT: &str = "Warp-MCP-Client/1.0 (+https://www.warp.dev)";

/// Builds a reqwest client with custom headers for MCP HTTP/SSE connections.
#[allow(clippy::result_large_err)]
pub fn build_client_with_headers(
    headers: &HashMap<String, String>,
) -> Result<reqwest::Client, rmcp::RmcpError> {
    let header_map = build_header_map(headers);

    reqwest::Client::builder()
        // Set before the configured headers so a user-supplied `User-Agent` wins.
        .user_agent(MCP_USER_AGENT)
        .default_headers(header_map)
        .build()
        .map_err(|e| {
            rmcp::RmcpError::transport_creation::<ReqwestHttpTransport>(format!(
                "Failed to build client with headers: {e}",
            ))
        })
}

/// Spawns a new MCP server from a given [`TransportType`]. With `refreshable_headers`, an HTTP
/// connection sends those headers in place of any the transport configures under the same name.
#[allow(clippy::result_large_err, clippy::too_many_arguments)]
pub async fn spawn_server(
    server_name: String,
    description: Option<String>,
    uuid: Uuid,
    warp_id: Option<String>,
    transport_type: TransportType,
    logger: SimpleLogger,
    auth_context: Option<crate::oauth::AuthContext>,
    refreshable_headers: Option<RefreshableHeaders>,
) -> Result<TemplatableMCPServerInfo, rmcp::RmcpError> {
    logger.log("[note] Attention! There may be sensitive information (such as API keys) in these logs. Make sure to redact any secrets before sharing with others.".to_string());

    let mut is_authenticated_transport = false;
    let service = match transport_type {
        TransportType::CLIServer(cli_server) => {
            logger.log("[info] MCP: Using stdio transport".to_string());

            cfg_if! {
                if #[cfg(windows)] {
                    // We wrap the command in cmd.exe /c to allow Windows to be responsible for resolving the
                    // PATH variable rather than depending on the `Command` implementation, which only looks for
                    // `.exe` files in directories found in PATH.
                    // https://github.com/rust-lang/rust/issues/37519
                    let command = "cmd.exe".to_owned();
                    let args = std::iter::once("/c".to_owned())
                        .chain(std::iter::once(cli_server.command))
                        .chain(cli_server.args)
                        .collect::<Vec<String>>();
                } else {
                    let command = cli_server.command;
                    let args = cli_server.args;
                }
            }

            // Capture the command and configured cwd for diagnostics before they're
            // moved into the Command builder closure.
            let command_for_log = command.clone();
            let cwd_for_log = cli_server.cwd_parameter.clone();

            // Try to spawn the child process.
            let (transport, stderr) = rmcp::transport::TokioChildProcess::builder(
                tokio::process::Command::new(command).configure(|cmd| {
                    cmd.args(args);
                    if let Some(cwd) = cli_server.cwd_parameter {
                        cmd.current_dir(cwd);
                    }
                    for StaticEnvVar { name, value } in cli_server.static_env_vars.iter() {
                        if value.is_empty() {
                            // Skip empty/unset environment variables so that, in the CLI, they can be inherited.
                            logger.log(format!(
                                "[warn] MCP: Skipping empty environment variable: {name}"
                            ));
                            continue;
                        }
                        cmd.env(name, value);
                    }

                    // On Windows, ensure that no console window is shown.
                    #[cfg(windows)]
                    cmd.creation_flags(windows::Win32::System::Threading::CREATE_NO_WINDOW.0);
                }),
            )
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|err| {
                if err.kind() == std::io::ErrorKind::NotFound {
                    let cwd_display = cwd_for_log
                        .as_deref()
                        .unwrap_or("<inherited from Warp's process cwd>");
                    logger.log(format!(
                        "[error] MCP: Failed to spawn '{server_name}': command '{command_for_log}' \
                         not found (cwd: {cwd_display}). If your MCP server depends on a specific \
                         working directory, set the `working_directory` field in your config to \
                         override the default."
                    ));
                }
                rmcp::RmcpError::transport_creation::<rmcp::transport::TokioChildProcess>(err)
            })?;

            let pid = transport
                .id()
                .map(|pid| pid.to_string())
                .unwrap_or("??".to_string());

            // We always expect to have an stderr, but this is marginally safer than unwrapping.
            if let Some(stderr) = stderr {
                let logger = logger.clone();
                // Spawn a background task to forward from the child process's stderr to our logger.
                tokio::spawn(async move {
                    let mut buf = String::new();
                    let mut reader = tokio::io::BufReader::new(stderr);
                    loop {
                        match reader.read_line(&mut buf).await {
                            // EOF.
                            Ok(0) => return,
                            // Read some data.
                            Ok(_) => logger.log(format!("[info] MCP [pid: {pid}] stderr: {buf}")),
                            // Failed to read from the child process's stderr.
                            Err(e) => {
                                report_error!(
                                    anyhow::Error::new(e).context("Failed to read stderr")
                                );
                                return;
                            }
                        }
                    }
                });
            }

            // Wrap the transport in a logging wrapper.
            let transport = TransportLoggingWrapper {
                transport,
                logger: logger.clone(),
            };

            // Create the MCP client and connect to the server.
            Ok::<_, rmcp::RmcpError>(
                make_client_info()
                    .into_dyn()
                    .serve_with_lifecycle(
                        transport,
                        ClientLifecycleMode::Auto {
                            preferred_versions: supported_versions(false),
                            legacy_version: Some(ProtocolVersion::LATEST_WITH_INITIALIZE),
                        },
                    )
                    .await?,
            )
        }
        TransportType::ServerSentEvents(sse_server) => {
            let configured_headers: HashMap<String, String> = sse_server
                .headers
                .iter()
                .map(|h| (h.name.clone(), h.value.clone()))
                .collect();
            let transport = determine_transport(
                server_name.clone(),
                &sse_server.url,
                &configured_headers,
                auth_context,
                refreshable_headers.as_ref(),
            )
            .await;
            // Only the Streamable HTTP transport can replace headers on an open connection; the
            // others connect with the ones that are current now.
            let headers = match &refreshable_headers {
                Some(refreshable_headers) => refreshable_headers.applied_to(&configured_headers).0,
                None => configured_headers.clone(),
            };
            match transport {
                Ok(Transport::Http(Some(mut client), protocol)) => {
                    is_authenticated_transport = true;

                    logger.log("[info] MCP: Using Streaming HTTP transport".to_string());
                    if let Some(refreshable_headers) = refreshable_headers {
                        // Exclude refreshable/sourced headers from the inner client's static
                        // default headers so each request sends only the current values.
                        client.http_client = build_client_with_headers(
                            &refreshable_headers.excluded_from(&configured_headers),
                        )?;
                        let client = RefreshableHeaderClient::new(client, refreshable_headers)
                            .without_authorization();
                        let transport = rmcp::transport::StreamableHttpClientTransport::with_client(
                            client,
                            rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig::with_uri(
                                sse_server.url.clone(),
                            ),
                        );
                        serve_streamable_http(transport, &protocol, &logger).await
                    } else {
                        let transport = rmcp::transport::StreamableHttpClientTransport::with_client(
                            client,
                            rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig::with_uri(
                                sse_server.url.clone(),
                            ),
                        );
                        serve_streamable_http(transport, &protocol, &logger).await
                    }
                }
                Ok(Transport::Http(None, protocol)) => {
                    logger.log("[info] MCP: Using Streaming HTTP transport".to_string());
                    if let Some(refreshable_headers) = refreshable_headers {
                        let client = RefreshableHeaderClient::new(
                            build_client_with_headers(
                                &refreshable_headers.excluded_from(&configured_headers),
                            )?,
                            refreshable_headers,
                        );
                        let transport = rmcp::transport::StreamableHttpClientTransport::with_client(
                            client,
                            rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig::with_uri(
                                sse_server.url.clone(),
                            ),
                        );
                        serve_streamable_http(transport, &protocol, &logger).await
                    } else {
                        let transport = rmcp::transport::StreamableHttpClientTransport::with_client(
                            build_client_with_headers(&headers)?,
                            rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig::with_uri(
                                sse_server.url.clone(),
                            ),
                        );
                        serve_streamable_http(transport, &protocol, &logger).await
                    }
                }
                Ok(Transport::Sse(Some(mut client))) => {
                    is_authenticated_transport = true;

                    if refreshable_headers.is_some() {
                        client.http_client = build_client_with_headers(&headers)?;
                    }
                    logger.log("[info] MCP: Using (legacy) SSE transport (due to preflight failing with a 404)".to_string());
                    let transport = crate::sse_transport::SseClientTransport::start_with_client(
                        client,
                        crate::sse_transport::SseClientConfig {
                            sse_endpoint: sse_server.url.into(),
                            ..Default::default()
                        },
                    )
                    .await
                    .map_err(rmcp::RmcpError::transport_creation::<ReqwestSseTransport>)?;
                    let transport = TransportLoggingWrapper {
                        transport,
                        logger: logger.clone(),
                    };
                    Ok(make_client_info()
                        .with_protocol_version(ProtocolVersion::LATEST_WITH_INITIALIZE)
                        .into_dyn()
                        .serve(transport)
                        .await?)
                }
                Ok(Transport::Sse(None)) => {
                    logger.log("[info] MCP: Using (legacy) SSE transport (due to preflight failing with a 404)".to_string());
                    let transport = crate::sse_transport::SseClientTransport::start_with_client(
                        build_client_with_headers(&headers)?,
                        crate::sse_transport::SseClientConfig {
                            sse_endpoint: sse_server.url.clone().into(),
                            ..Default::default()
                        },
                    )
                    .await
                    .map_err(rmcp::RmcpError::transport_creation::<ReqwestSseTransport>)?;
                    let transport = TransportLoggingWrapper {
                        transport,
                        logger: logger.clone(),
                    };
                    Ok(make_client_info()
                        .with_protocol_version(ProtocolVersion::LATEST_WITH_INITIALIZE)
                        .into_dyn()
                        .serve(transport)
                        .await?)
                }
                Err(err) => {
                    logger.log(format!(
                        "[error] MCP: preflight connection to MCP server failed: {err:#}"
                    ));
                    Err(err)?
                }
            }
        }
    }?;

    let server_info = service.peer_info();
    logger.log(format!("[info] MCP: Connected to server: {server_info:#?}"));

    let capabilities = server_info.as_ref().map(|info| &info.capabilities);

    let resources =
        query_resources_for(capabilities, &server_name, || service.list_all_resources()).await;
    let tools = query_tools_for(capabilities, &server_name, || service.list_all_tools()).await;

    Ok(TemplatableMCPServerInfo {
        name: server_name,
        service,
        resources,
        tools,
        installation_id: uuid,
        warp_id,
        description,
        is_authenticated_transport,
    })
}

/// Connects to a server over the Streamable HTTP `transport`, logging its traffic to `logger`.
#[allow(clippy::result_large_err)]
async fn serve_streamable_http<C: StreamableHttpClient>(
    transport: rmcp::transport::StreamableHttpClientTransport<C>,
    protocol: &NegotiatedProtocol,
    logger: &SimpleLogger,
) -> Result<RunningService<RoleClient, Box<dyn DynService<RoleClient>>>, rmcp::RmcpError> {
    let transport = TransportLoggingWrapper {
        transport,
        logger: logger.clone(),
    };
    Ok(make_client_info()
        .with_protocol_version(protocol.version.clone())
        .into_dyn()
        .serve_with_lifecycle(transport, protocol.lifecycle())
        .await?)
}

/// The transport to use for MCP.
enum Transport {
    /// The HTTP transport, with an optional authenticated client.
    Http(
        Option<rmcp::transport::auth::AuthClient<reqwest::Client>>,
        NegotiatedProtocol,
    ),
    /// The SSE transport, with an optional authenticated client.
    Sse(Option<rmcp::transport::auth::AuthClient<reqwest::Client>>),
}

/// Determines which transport to use.
///
/// Negotiates the protocol revision while retaining the authentication challenges needed for OAuth.
#[allow(clippy::result_large_err)]
async fn determine_transport(
    server_name: String,
    url: &str,
    configured_headers: &HashMap<String, String>,
    auth_context: Option<crate::oauth::AuthContext>,
    refreshable_headers: Option<&RefreshableHeaders>,
) -> Result<Transport, rmcp::RmcpError> {
    use reqwest::StatusCode;

    fn unexpected_error(status: reqwest::StatusCode) -> rmcp::RmcpError {
        rmcp::RmcpError::transport_creation::<ReqwestHttpTransport>(format!(
            "Unexpected status code: {status}"
        ))
    }

    let (mut headers, sent_generation) = match refreshable_headers {
        Some(refreshable_headers) => refreshable_headers.applied_to(configured_headers),
        None => (configured_headers.clone(), 0),
    };
    let mut preflight = negotiate_protocol(url, &headers, None).await?;
    if preflight.status == StatusCode::UNAUTHORIZED
        && let Some(refreshable_headers) = refreshable_headers
        && refreshable_headers
            .refreshed_after_rejection(sent_generation, &preflight.www_authenticate.join(", "))
            .await
    {
        (headers, _) = refreshable_headers.applied_to(configured_headers);
        preflight = negotiate_protocol(url, &headers, None).await?;
    }
    let headers = &headers;
    match preflight.status {
        StatusCode::OK => Ok(Transport::Http(None, preflight.protocol)),
        StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED => Ok(Transport::Sse(None)),
        StatusCode::UNAUTHORIZED => {
            // A server that wants OAuth says so with a protected-resource
            // challenge. Without one, a `401` on a request that already carried
            // the caller's own credential means that credential was rejected —
            // starting an OAuth flow there would replace an accurate error with
            // a misleading one.
            if !preflight
                .www_authenticate
                .iter()
                .any(|value| is_oauth_challenge(value))
                && has_caller_supplied_credential(headers)
            {
                return Err(rmcp::RmcpError::transport_creation::<ReqwestHttpTransport>(
                    format!(
                        "MCP server '{server_name}' rejected the configured credentials (HTTP 401). \
                         The request included the credential header(s) you configured, so the \
                         server did not accept that value — check the token itself, its expiry, \
                         and its scope. The server did not ask for OAuth."
                    ),
                ));
            }

            let Some(mut auth_context) = auth_context else {
                return Err(rmcp::RmcpError::transport_creation::<ReqwestHttpTransport>(
                    "Server requires authentication, which is not yet supported.".to_string(),
                ));
            };

            // Grab the post-authentication callback so we can invoke it once we know for sure that we successfully
            // went through the OAuth flow for a server and negotiated a compatible protocol.
            let authenticated_callback = std::mem::take(&mut auth_context.authenticated);

            // Go through the OAuth flow to get an authenticated client.
            // This will first attempt to use cached credentials before starting interactive OAuth.
            let http_client = build_client_with_headers(headers)?;
            let (client, did_require_login) = crate::oauth::make_authenticated_client(
                url,
                http_client,
                crate::oauth::iap_http_client(url, configured_headers, refreshable_headers)
                    .map_err(rmcp::RmcpError::transport_creation::<ReqwestHttpTransport>)?,
                auth_context,
            )
            .await
            .map_err(rmcp::RmcpError::transport_creation::<ReqwestHttpTransport>)?;

            // Define a helper function to invoke when we've successfully authenticated.
            let emit_authenticated_notification = async move || {
                if did_require_login
                    && let Some(authenticated_callback) = authenticated_callback
                    && let Err(err) = authenticated_callback(server_name).await
                {
                    log::warn!("Failed to emit MCP authenticated notification: {err:?}");
                }
            };

            let headers = match refreshable_headers {
                Some(refreshable_headers) => refreshable_headers.applied_to(configured_headers).0,
                None => configured_headers.clone(),
            };
            let preflight = negotiate_protocol(url, &headers, Some(&client)).await?;
            match preflight.status {
                StatusCode::OK => {
                    emit_authenticated_notification().await;
                    Ok(Transport::Http(Some(client), preflight.protocol))
                }
                StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED => {
                    emit_authenticated_notification().await;
                    Ok(Transport::Sse(Some(client)))
                }
                other => Err(unexpected_error(other)),
            }
        }
        status => Err(unexpected_error(status)),
    }
}

fn supported_versions(legacy_only: bool) -> Vec<ProtocolVersion> {
    ProtocolVersion::KNOWN_VERSIONS
        .iter()
        .rev()
        .filter(|version| !legacy_only || version.has_initialize())
        .cloned()
        .collect()
}

#[derive(Clone)]
struct NegotiatedProtocol {
    version: ProtocolVersion,
    discover: bool,
}

impl NegotiatedProtocol {
    fn lifecycle(&self) -> ClientLifecycleMode {
        if self.discover {
            ClientLifecycleMode::Discover {
                preferred_versions: vec![self.version.clone()],
            }
        } else {
            ClientLifecycleMode::Initialize
        }
    }
}
struct PreflightResponse {
    status: reqwest::StatusCode,
    protocol: NegotiatedProtocol,
    /// The `WWW-Authenticate` challenges the server sent. Retained because
    /// they are the only reliable way to tell an OAuth-protected resource apart
    /// from a server that merely rejected the credential we sent.
    www_authenticate: Vec<String>,
}

#[allow(clippy::result_large_err)]
async fn negotiate_protocol(
    url: &str,
    headers: &HashMap<String, String>,
    auth_client: Option<&rmcp::transport::auth::AuthClient<reqwest::Client>>,
) -> Result<PreflightResponse, rmcp::RmcpError> {
    let mut protocol = NegotiatedProtocol {
        version: ProtocolVersion::LATEST,
        discover: true,
    };
    let mut attempted = Vec::new();
    loop {
        attempted.push(protocol.version.clone());
        let (mut preflight, message) =
            send_preflight_request(url, headers, auth_client, protocol.clone()).await?;
        if (!protocol.discover
            && matches!(
                preflight.status,
                reqwest::StatusCode::NOT_FOUND | reqwest::StatusCode::METHOD_NOT_ALLOWED
            ))
            || preflight.status == reqwest::StatusCode::UNAUTHORIZED
            || preflight.status == reqwest::StatusCode::FORBIDDEN
            || preflight.status.is_server_error()
        {
            return Ok(preflight);
        }
        match message {
            Some(ServerJsonRpcMessage::Response(response)) => {
                if response.id != RequestId::Number(0) {
                    return Err(ClientInitializeError::ConflictInitResponseId(
                        RequestId::Number(0),
                        response.id,
                    )
                    .into());
                }
                if !preflight.status.is_success() {
                    return Ok(preflight);
                }
                let server_supported = match response.result {
                    ServerResult::InitializeResult(result) if !protocol.discover => {
                        vec![result.protocol_version]
                    }
                    ServerResult::DiscoverResult(result) if protocol.discover => {
                        result.supported_versions
                    }
                    other => {
                        return Err(ClientInitializeError::ExpectedInitResult(Some(other)).into());
                    }
                };
                preflight.protocol.version = select_protocol_version(
                    &supported_versions(!protocol.discover),
                    &server_supported,
                )
                .ok_or_else(|| {
                    ClientInitializeError::NoCompatibleProtocolVersion {
                        client_supported: supported_versions(!protocol.discover),
                        server_supported,
                    }
                })?;
                return Ok(preflight);
            }
            Some(ServerJsonRpcMessage::Error(error)) => {
                // Python MCP servers reject newer HTTP revisions before reading the request ID.
                let legacy_version_rejection = protocol.discover
                    && preflight.status == reqwest::StatusCode::BAD_REQUEST
                    && matches!(error.id.as_ref(), Some(RequestId::String(id)) if id.as_ref() == "server-error")
                    && error.error.code == ErrorCode::INVALID_REQUEST
                    && error.error.message.starts_with(&format!(
                        "Bad Request: Unsupported protocol version: {}. Supported versions: ",
                        protocol.version.as_str()
                    ));
                if let Some(id) = error.id
                    && id != RequestId::Number(0)
                    && !legacy_version_rejection
                {
                    return Err(ClientInitializeError::UncorrelatedErrorResponse {
                        expected: RequestId::Number(0),
                        received: id,
                    }
                    .into());
                }
                let error = error.error;
                let server_supported = error
                    .data
                    .as_ref()
                    .and_then(|data| data.get("supported"))
                    .and_then(|value| {
                        serde_json::from_value::<Vec<ProtocolVersion>>(value.clone()).ok()
                    });
                if error.code == ErrorCode::UNSUPPORTED_PROTOCOL_VERSION
                    || (!protocol.discover
                        && error.code == ErrorCode::INVALID_PARAMS
                        && server_supported.is_some())
                {
                    let server_supported = server_supported.unwrap_or_default();
                    let candidates = supported_versions(!protocol.discover)
                        .into_iter()
                        .filter(|candidate| !attempted.contains(candidate))
                        .collect::<Vec<_>>();
                    protocol.version = select_protocol_version(&candidates, &server_supported)
                        .ok_or_else(|| ClientInitializeError::NoCompatibleProtocolVersion {
                            client_supported: supported_versions(!protocol.discover),
                            server_supported,
                        })?;
                    continue;
                }
                if !protocol.discover
                    || matches!(
                        error.code,
                        ErrorCode::MISSING_REQUIRED_CLIENT_CAPABILITY | ErrorCode::HEADER_MISMATCH
                    )
                {
                    return Err(ClientInitializeError::JsonRpcError(error).into());
                }
            }
            None if !protocol.discover && !preflight.status.is_success() => return Ok(preflight),
            None if !preflight.status.is_client_error() => {
                return Err(rmcp::RmcpError::transport_creation::<ReqwestHttpTransport>(
                    "MCP preflight did not return a JSON-RPC response",
                ));
            }
            None => {}
            Some(other) => {
                return Err(ClientInitializeError::ExpectedInitResponse(Some(other)).into());
            }
        }
        // A legacy signal, not a recognized modern version error, switches lifecycle.
        protocol = NegotiatedProtocol {
            version: ProtocolVersion::LATEST_WITH_INITIALIZE,
            discover: false,
        };
        attempted.clear();
    }
}

#[allow(clippy::result_large_err)]
async fn send_preflight_request(
    url: &str,
    headers: &HashMap<String, String>,
    auth_client: Option<&rmcp::transport::auth::AuthClient<reqwest::Client>>,
    protocol: NegotiatedProtocol,
) -> Result<(PreflightResponse, Option<ServerJsonRpcMessage>), rmcp::RmcpError> {
    use rmcp::transport::common::http_header::{
        EVENT_STREAM_MIME_TYPE, HEADER_MCP_METHOD, HEADER_MCP_PROTOCOL_VERSION, JSON_MIME_TYPE,
    };
    let info = make_client_info().with_protocol_version(protocol.version.clone());
    let request = if protocol.discover {
        let mut request = DiscoverRequest::new(DiscoverRequestParams {});
        request
            .extensions
            .insert(RequestMetaObject::with_client_context(
                protocol.version.clone(),
                info.client_info,
                info.capabilities,
            ));
        ClientRequest::DiscoverRequest(request)
    } else {
        ClientRequest::InitializeRequest(InitializeRequest::new(info))
    };
    let message = ClientJsonRpcMessage::request(request, RequestId::Number(0));

    let mut request = build_client_with_headers(headers)?
        .post(url)
        .timeout(Duration::from_secs(10))
        .header(
            http::header::ACCEPT,
            [EVENT_STREAM_MIME_TYPE, JSON_MIME_TYPE].join(", "),
        )
        .json(&message);
    if protocol.discover {
        // Legacy initialize negotiates in its body; an unsupported header prevents a counteroffer.
        request = request
            .header(HEADER_MCP_PROTOCOL_VERSION, protocol.version.as_str())
            .header(HEADER_MCP_METHOD, "server/discover");
    }

    if let Some(auth_client) = auth_client.as_ref() {
        let access_token = auth_client
            .get_access_token()
            .await
            .map_err(rmcp::RmcpError::transport_creation::<ReqwestHttpTransport>)?;
        request = request.bearer_auth(access_token);
    }

    let response = request
        .send()
        .await
        .map_err(rmcp::RmcpError::transport_creation::<ReqwestHttpTransport>)?;

    let www_authenticate = response
        .headers()
        .get_all(http::header::WWW_AUTHENTICATE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .map(ToString::to_string)
        .collect();

    let preflight = PreflightResponse {
        status: response.status(),
        protocol,
        www_authenticate,
    };
    if preflight.status == reqwest::StatusCode::UNAUTHORIZED
        || preflight.status == reqwest::StatusCode::FORBIDDEN
        || preflight.status.is_server_error()
    {
        return Ok((preflight, None));
    }
    let message = read_preflight_response(response)
        .await
        .map_err(rmcp::RmcpError::transport_creation::<ReqwestHttpTransport>)?;
    Ok((preflight, message))
}

async fn read_preflight_response(
    response: reqwest::Response,
) -> anyhow::Result<Option<ServerJsonRpcMessage>> {
    let is_sse = response
        .headers()
        .get(http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.split(';').next() == Some("text/event-stream"));
    let mut remaining: usize = 1024 * 1024;
    let stream = response.bytes_stream().map(move |chunk| {
        let chunk = chunk.map_err(std::io::Error::other)?;
        remaining = remaining
            .checked_sub(chunk.len())
            .ok_or_else(|| std::io::Error::other("MCP preflight response exceeds 1 MiB"))?;
        Ok::<_, std::io::Error>(chunk)
    });
    if is_sse {
        let mut events = Box::pin(sse_stream::SseStream::from_bytes_stream(stream));
        while let Some(event) = events.try_next().await? {
            if let Some(data) = event.data
                && !data.is_empty()
            {
                let message = serde_json::from_str(&data)?;
                if matches!(
                    message,
                    ServerJsonRpcMessage::Response(_) | ServerJsonRpcMessage::Error(_)
                ) {
                    return Ok(Some(message));
                }
            }
        }
        Ok(None)
    } else {
        let mut stream = Box::pin(stream);
        let mut body = Vec::new();
        while let Some(chunk) = stream.try_next().await? {
            body.extend_from_slice(&chunk);
        }
        Ok(serde_json::from_slice(&body).ok())
    }
}

/// Creates a [`ClientConfig`] for the MCP client.
///
/// This tells the MCP server who we are and what capabilities we have.
fn make_client_info() -> ClientConfig {
    ClientConfig::new(
        Default::default(),
        Implementation::new(
            warp_core::channel::ChannelState::app_id().to_string(),
            warp_core::channel::ChannelState::app_version()
                .map(|v| v.to_string())
                .unwrap_or_default(),
        ),
    )
}

/// Whether to query `resources/list` for a server with the given capabilities.
///
/// Per the MCP spec, the client should only invoke a list method when the server
/// has advertised the corresponding capability during initialization.
fn should_query_resources(capabilities: Option<&rmcp::model::ServerCapabilities>) -> bool {
    capabilities.is_some_and(|c| c.resources.is_some())
}

/// Whether to query `tools/list` for a server with the given capabilities.
///
/// Per the MCP spec, the client should only invoke a list method when the server
/// has advertised the corresponding capability during initialization.
fn should_query_tools(capabilities: Option<&rmcp::model::ServerCapabilities>) -> bool {
    capabilities.is_some_and(|c| c.tools.is_some())
}

/// Query `resources/list` for a connected MCP server.
///
/// Skips the call entirely when `resources` was not advertised. Treats any
/// listing error as "no resources" (fail-soft) so a flaky `resources/list`
/// does not abort the entire server startup. Mirrors the behavior of
/// [`query_tools_for`] so the two capabilities are handled symmetrically.
async fn query_resources_for<F, Fut>(
    capabilities: Option<&rmcp::model::ServerCapabilities>,
    server_name: &str,
    list_resources: F,
) -> Vec<rmcp::model::Resource>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<Vec<rmcp::model::Resource>, rmcp::ServiceError>>,
{
    if !should_query_resources(capabilities) {
        return Vec::new();
    }
    match list_resources().await {
        Ok(result) => result,
        Err(err) => {
            log::warn!("Failed to list resources for MCP server '{server_name}': {err}");
            Vec::new()
        }
    }
}

/// Query `tools/list` for a connected MCP server.
///
/// Skips the call entirely when `tools` was not advertised. Treats any listing
/// error as "no tools" (fail-soft) so a transient `tools/list` failure does
/// not abort the entire server startup — the user-visible regression #6798
/// was rooted in the prior asymmetric handling, where a tools-list error on
/// a server with healthy resources would propagate and fail startup.
async fn query_tools_for<F, Fut>(
    capabilities: Option<&rmcp::model::ServerCapabilities>,
    server_name: &str,
    list_tools: F,
) -> Vec<rmcp::model::Tool>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<Vec<rmcp::model::Tool>, rmcp::ServiceError>>,
{
    if !should_query_tools(capabilities) {
        return Vec::new();
    }
    match list_tools().await {
        Ok(result) => result,
        Err(err) => {
            log::warn!("Failed to list tools for MCP server '{server_name}': {err}");
            Vec::new()
        }
    }
}

/// A wrapper around a [`rmcp::transport::Transport`] that logs all requests and responses.
struct TransportLoggingWrapper<T> {
    transport: T,
    logger: SimpleLogger,
}

impl<T: rmcp::transport::Transport<R>, R: rmcp::service::ServiceRole> rmcp::transport::Transport<R>
    for TransportLoggingWrapper<T>
{
    type Error = T::Error;

    fn send(
        &mut self,
        item: rmcp::service::TxJsonRpcMessage<R>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        if let Ok(json) = serde_json::to_string(&item) {
            self.logger
                .log(format!("[info] MCP: Sending request: {json}"));
        }

        let logger = self.logger.clone();
        self.transport.send(item).map(move |result| {
            if let Err(e) = &result {
                logger.log(format!("[warn] MCP: Failed to send request: {e:#}"));
            }
            result
        })
    }

    fn receive(
        &mut self,
    ) -> impl Future<Output = Option<rmcp::service::RxJsonRpcMessage<R>>> + Send {
        let logger = self.logger.clone();
        async move {
            let result = self.transport.receive().await;
            if let Some(item) = &result
                && let Ok(json) = serde_json::to_string(item)
            {
                logger.log(format!("[info] MCP: Received response: {json}"));
            }
            result
        }
    }

    fn close(&mut self) -> impl Future<Output = Result<(), Self::Error>> + Send {
        self.transport.close()
    }
}

#[cfg(test)]
#[path = "runtime_tests.rs"]
mod tests;
