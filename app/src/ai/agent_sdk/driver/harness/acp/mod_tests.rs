use std::fmt::{Debug, Display};
use std::fs;

use async_io::Async;
use base64::Engine as _;
use futures::io::{AsyncBufReadExt as _, AsyncRead, AsyncWrite, AsyncWriteExt as _, BufReader};
use serde_json::json;
use static_assertions::assert_not_impl_any;
use tempfile::TempDir;
use url::Url;
use warp_cli::agent::HarnessTransport;
use warp_terminal::shell::ShellType;
use warpui::App;
use warpui::r#async::FutureExt as _;

use super::attachments::ResolvedFile;
use super::protocol::{ContentBlock, EnvVariable, HttpHeader, PromptCapabilities};
use super::resume::{ReopenMethod, ResumeMiss};
use super::*;
use crate::ai::agent_sdk::driver::harness::{HarnessKind, HarnessMcpSettings, harness_kind};
use crate::server::server_api::ServerApiProvider;
use crate::terminal::History;
use crate::terminal::model::block::BlockMetadata;
use crate::terminal::model::session::SessionInfo;
use crate::terminal::view::Event;
use crate::test_util::terminal::{add_window_with_terminal, initialize_app_for_terminal_view};

#[test]
fn acp_auth_check_detail_appends_redacted_stderr_excerpt() {
    let sanitized = sanitize_acp_terminal_output(Some(
        "Bedrock HTTP 403 for AKIAIOSFODNN7EXAMPLE: expired token",
    ));
    let detail =
        format_acp_auth_check_detail("Authentication required".to_owned(), sanitized.as_deref());
    assert!(detail.starts_with("Authentication required\n"));
    assert!(detail.contains("Bedrock HTTP 403"));
    assert!(
        !detail.contains("AKIAIOSFODNN7EXAMPLE"),
        "expected credentials to be redacted: {detail}"
    );

    assert_eq!(
        format_acp_auth_check_detail(
            "Authentication required".to_owned(),
            sanitize_acp_terminal_output(None).as_deref(),
        ),
        "Authentication required",
    );
    assert_eq!(
        format_acp_auth_check_detail(
            "Authentication required".to_owned(),
            sanitize_acp_terminal_output(Some("   \n")).as_deref(),
        ),
        "Authentication required",
    );
}

/// Plays the agent's side of the handshake, answering `initialize` with `initialize_result`,
/// and returns the content of the first `session/prompt`.
async fn first_acp_prompt(
    stream: impl AsyncRead + AsyncWrite + Unpin,
    token: &str,
    initialize_result: Value,
) -> Value {
    let mut stream = BufReader::new(stream);
    stream
        .get_mut()
        .write_all(format!("{token}\n").as_bytes())
        .await
        .unwrap();
    let mut line = String::new();
    stream.read_line(&mut line).await.unwrap();
    assert_eq!(line.trim_end(), "ok");
    for (method, result) in [
        ("initialize", initialize_result),
        ("session/new", json!({"sessionId": "test-session"})),
    ] {
        line.clear();
        stream.read_line(&mut line).await.unwrap();
        let request: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(request["method"], method);
        let response = json!({"jsonrpc": "2.0", "id": request["id"], "result": result});
        stream
            .get_mut()
            .write_all(format!("{response}\n").as_bytes())
            .await
            .unwrap();
    }
    line.clear();
    stream.read_line(&mut line).await.unwrap();
    let request: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(request["method"], "session/prompt");
    assert_eq!(request["params"]["sessionId"], "test-session");
    request["params"]["prompt"].clone()
}

#[test]
#[serial_test::serial]
fn initial_files_reach_the_acp_runner_without_changing_the_pty_prompt() {
    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        let temp = TempDir::new().unwrap();
        let file_path = temp.path().join("image.png");
        fs::write(&file_path, b"image bytes").unwrap();
        let server_api = app.read(|ctx| ServerApiProvider::as_ref(ctx).get());
        let setup_events = app.read(|ctx| {
            SetupClientEventReporter::noop(server_api.clone(), ctx.background_executor().clone())
        });
        let external_conversation = ChannelState::mock_server()
            .mock("POST", "/api/v1/harness-support/external-conversation")
            .with_body(r#"{"conversation_id":"test-conversation"}"#)
            .expect(3)
            .create();

        let file_uri = Url::from_file_path(&file_path).unwrap();
        let link_block = json!({
            "type": "resource_link",
            "uri": file_uri.as_str(),
            "name": "image.png",
        });
        let image_block = json!({
            "type": "image",
            "data": base64::engine::general_purpose::STANDARD.encode(b"image bytes"),
            "mimeType": "image/png",
        });
        let baseline_agent = json!({"protocolVersion": PROTOCOL_VERSION});
        let image_agent = json!({
            "protocolVersion": PROTOCOL_VERSION,
            "agentCapabilities": {"promptCapabilities": {"image": true}},
        });
        let cases = [
            (HarnessTransport::Acp, baseline_agent, link_block),
            (HarnessTransport::Acp, image_agent, image_block),
            (HarnessTransport::Pty, Value::Null, Value::Null),
        ];
        for (transport, initialize_result, expected_file_block) in cases {
            let terminal = add_window_with_terminal(&mut app, None);
            let session_id = terminal.read(&app, |terminal, _| {
                terminal
                    .model
                    .lock()
                    .block_list()
                    .active_block()
                    .session_id()
                    .unwrap()
            });
            terminal.update(&mut app, |terminal, ctx| {
                terminal
                    .model_event_dispatcher()
                    .update(ctx, |dispatcher, _| {
                        dispatcher.set_active_session_id(session_id);
                    });
                terminal.sessions_model().update(ctx, |sessions, ctx| {
                    sessions.initialize_bootstrapped_session(
                        SessionInfo::new_for_test()
                            .with_id(session_id)
                            .with_shell_type(ShellType::Zsh),
                        "test command".to_owned(),
                        Vec::new(),
                        None,
                        ctx,
                    );
                });
                terminal.input().update(ctx, |input, ctx| {
                    input.set_active_block_metadata(
                        BlockMetadata::new(Some(session_id), None),
                        false,
                        ctx,
                    );
                });
            });
            History::initialized_sessions(&mut History::handle(&app), &mut app, vec![session_id])
                .await;
            let (commands, command_rx) = async_channel::unbounded();
            app.update(|ctx| {
                ctx.subscribe_to_view(&terminal, move |_, event, _| {
                    if let Event::ExecuteCommand(event) = event {
                        commands.try_send(event.command.clone()).unwrap();
                    }
                });
            });
            let driver = app.add_model(|ctx| {
                let terminal_driver = TerminalDriver::create_from_existing_view(terminal, ctx);
                AgentDriver::new_for_test(temp.path().to_path_buf(), terminal_driver, ctx)
            });
            let foreground = driver.update(&mut app, |_, ctx| ctx.spawner());
            let terminal_driver = driver.read(&app, |driver, _| driver.terminal_driver.clone());
            let mut harness = harness_kind(Harness::Codex, transport).unwrap();
            harness.set_initial_attachments(vec![DownloadedAttachment {
                file_id: "attachment-id".to_owned(),
                file_name: "image.png".to_owned(),
                file_path: file_path.to_string_lossy().into_owned(),
            }]);
            let HarnessKind::ThirdParty(harness) = harness else {
                panic!("expected a third-party harness");
            };
            let old_codex_home = std::env::var_os("CODEX_HOME");
            unsafe { std::env::set_var("CODEX_HOME", temp.path().join("codex")) };
            let runner = harness.build_runner(
                "inspect these",
                None,
                None,
                Some("context"),
                None,
                temp.path(),
                temp.path(),
                None,
                server_api.clone(),
                terminal_driver,
                ShellType::Zsh,
                None,
                &HashMap::new(),
                &[],
                false,
                &HashMap::new(),
                &ResolvedMCPServers::default(),
                None,
                None,
            );
            match old_codex_home {
                Some(home) => unsafe { std::env::set_var("CODEX_HOME", home) },
                None => unsafe { std::env::remove_var("CODEX_HOME") },
            }
            let runner = runner.unwrap();
            let observe_prompt = async {
                let command = command_rx.recv().await.unwrap();
                match transport {
                    HarnessTransport::Acp => {
                        let launch_args =
                            shell_words::split(command.split_once("--launch-file ").unwrap().1)
                                .unwrap();
                        let launch: bridge::BridgeLaunch =
                            serde_json::from_slice(&fs::read(&launch_args[0]).unwrap()).unwrap();
                        let prompt = match launch.endpoint {
                            #[cfg(unix)]
                            bridge::BridgeEndpoint::Unix(path) => {
                                let stream = Async::<std::os::unix::net::UnixStream>::connect(path)
                                    .await
                                    .unwrap();
                                first_acp_prompt(stream, &launch.token, initialize_result).await
                            }
                            #[cfg(not(unix))]
                            bridge::BridgeEndpoint::Unix(_) => panic!("expected a TCP endpoint"),
                            bridge::BridgeEndpoint::Tcp(address) => {
                                let stream = Async::<std::net::TcpStream>::connect(address)
                                    .await
                                    .unwrap();
                                first_acp_prompt(stream, &launch.token, initialize_result).await
                            }
                        };
                        assert_eq!(
                            prompt,
                            json!([
                                {"type": "text", "text": "context\n\ninspect these"},
                                expected_file_block,
                            ])
                        );
                    }
                    HarnessTransport::Pty => {
                        let prompt_path = command.split_once("$(cat '").unwrap().1;
                        let prompt_path = prompt_path.strip_suffix("')\"").unwrap();
                        assert_eq!(
                            fs::read_to_string(prompt_path).unwrap(),
                            "context\n\ninspect these"
                        );
                    }
                }
            };
            async {
                let (started, ()) =
                    futures::join!(runner.start(&foreground, &setup_events), observe_prompt);
                started.unwrap();
            }
            .with_timeout(Duration::from_secs(10))
            .await
            .unwrap();
        }
        external_conversation.assert();
    });
}

#[test]
fn initial_prompt_links_files_after_server_composed_text() {
    let dir = std::env::temp_dir().join("acp-initial-attachments");
    let screenshot = dir.join("image #雪%.png");
    let notes = dir.join("notes.txt");
    let harness = AcpHarness::new(Harness::Claude).unwrap();
    let text = harness.initial_prompt_text(
        "inspect these",
        Some("system"),
        Some("recovery"),
        Some("context"),
        true,
    );
    let files = [
        ResolvedFile {
            name: "image #雪%.png".to_owned(),
            path: screenshot.clone(),
            mime_type: "image/png".to_owned(),
            contents: None,
        },
        ResolvedFile {
            name: "notes.txt".to_owned(),
            path: notes.clone(),
            mime_type: "text/plain".to_owned(),
            contents: None,
        },
    ];

    let blocks =
        attachments::prompt_content(PromptCapabilities::default(), text, Vec::new(), &files);

    assert_eq!(blocks.len(), 3);
    let ContentBlock::ResourceLink { uri: image_uri, .. } = &blocks[1] else {
        panic!("expected an image resource link");
    };
    let ContentBlock::ResourceLink { uri: notes_uri, .. } = &blocks[2] else {
        panic!("expected a non-image resource link");
    };
    assert_eq!(
        serde_json::to_value(&blocks).unwrap(),
        json!([
            {"type": "text", "text": "recovery\n\ncontext\n\nsystem\n\ninspect these"},
            {"type": "resource_link", "uri": image_uri, "name": "image #雪%.png"},
            {"type": "resource_link", "uri": notes_uri, "name": "notes.txt"}
        ])
    );
    assert_eq!(
        Url::parse(image_uri).unwrap().to_file_path().unwrap(),
        screenshot
    );
    assert_eq!(
        Url::parse(notes_uri).unwrap().to_file_path().unwrap(),
        notes
    );
    assert!(image_uri.contains("image%20%23%E9%9B%AA%25.png"));
}

#[test]
fn initial_prompt_without_files_keeps_the_existing_text() {
    let harness = AcpHarness::new(Harness::Codex).unwrap();

    let text =
        harness.initial_prompt_text("hello", Some("staged in config"), Some(" "), None, true);

    assert_eq!(text, "hello");
}

/// The session capabilities of an agent that announced `session_capabilities`.
fn announced(session_capabilities: Value) -> SessionCapabilities {
    serde_json::from_value(session_capabilities).unwrap()
}

/// Claude's opening turn in a session opened as `origin`, by an agent that was or was not sent
/// the system prompt on the request that opened it.
fn claude_opening_turn(origin: &SessionOrigin, system_prompt_sent_with_session: bool) -> String {
    AcpHarness::new(Harness::Claude)
        .unwrap()
        .initial_prompt_text(
            "inspect these",
            Some("system"),
            Some("recovery"),
            Some("context"),
            system_prompt_belongs_in_turn(origin, system_prompt_sent_with_session),
        )
}

#[test]
fn a_resumed_session_is_not_sent_the_system_prompt_again() {
    for method in [ReopenMethod::Resume, ReopenMethod::Load] {
        assert_eq!(
            claude_opening_turn(&SessionOrigin::Resumed(method), false),
            "recovery\n\ncontext\n\ninspect these",
            "{method:?}"
        );
    }

    assert_eq!(
        claude_opening_turn(
            &SessionOrigin::ResumeMissed(ResumeMiss::NoTranscript),
            false
        ),
        "recovery\n\ncontext\n\nsystem\n\ninspect these"
    );
}

#[test]
fn a_system_prompt_sent_with_the_session_is_left_out_of_the_opening_turn() {
    for origin in [
        SessionOrigin::New,
        SessionOrigin::Resumed(ReopenMethod::Resume),
        SessionOrigin::Resumed(ReopenMethod::Load),
        SessionOrigin::ResumeMissed(ResumeMiss::NoTranscript),
    ] {
        assert_eq!(
            claude_opening_turn(&origin, true),
            "recovery\n\ncontext\n\ninspect these",
            "{origin:?}"
        );
    }
}

#[test]
fn claude_sessions_carry_the_system_prompt_for_agents_that_take_one() {
    let harness = AcpHarness::new(Harness::Claude).unwrap();
    let system_prompt = harness.session_system_prompt(Some("system"));

    for session_capabilities in [
        json!({"systemPrompt": {"mode": {"override": {}}}}),
        json!({"systemPrompt": {}}),
    ] {
        let sent = session_meta_for_system_prompt(
            Harness::Claude,
            system_prompt.as_deref(),
            &announced(session_capabilities),
        );
        assert_eq!(
            serde_json::to_value(sent).unwrap(),
            json!({"systemPrompt": {"append": "system", "snapshot": false}})
        );
    }
}

#[test]
fn agents_that_announce_no_system_prompt_are_not_sent_one_with_the_session() {
    let harness = AcpHarness::new(Harness::Claude).unwrap();
    let system_prompt = harness.session_system_prompt(Some("system"));

    for session_capabilities in [json!({}), json!({"resume": {}})] {
        let sent = session_meta_for_system_prompt(
            Harness::Claude,
            system_prompt.as_deref(),
            &announced(session_capabilities),
        );
        assert!(sent.is_none());
    }
}

#[test]
fn a_blank_system_prompt_is_not_sent_with_the_session() {
    let harness = AcpHarness::new(Harness::Claude).unwrap();

    for system_prompt in [None, Some(""), Some(" \n")] {
        assert_eq!(harness.session_system_prompt(system_prompt), None);
    }
}

#[test]
fn harnesses_that_stage_the_system_prompt_in_their_config_send_none_with_the_session() {
    for harness in [Harness::Codex, Harness::Pi] {
        let harness = AcpHarness::new(harness).unwrap();
        assert_eq!(harness.session_system_prompt(Some("system")), None);
    }
}

#[test]
fn antigravity_sessions_carry_system_prompt_in_antigravity_meta() {
    let harness = AcpHarness::new(Harness::Antigravity).unwrap();
    let system_prompt = harness.session_system_prompt(Some("system"));
    assert_eq!(system_prompt.as_deref(), Some("system"));

    let sent = session_meta_for_system_prompt(
        Harness::Antigravity,
        system_prompt.as_deref(),
        &announced(json!({})),
    );
    assert_eq!(
        serde_json::to_value(sent).unwrap(),
        json!({"antigravity": {"systemPrompt": {"append": "system"}}})
    );
    assert_eq!(
        harness.initial_prompt_text("hello", Some("system"), None, None, true),
        "hello"
    );

    let methods = AcpHarness::model_config_methods(Harness::Antigravity);
    assert_eq!(methods.model, ConfigMethod::Acp);
    assert_eq!(methods.reasoning, ConfigMethod::Acp);
}

// The session request carries credentials in these (forwarded API keys, MCP auth headers).
// Without `Debug` or `Display`, formatting the request into a log line or an error cannot
// print them.
assert_not_impl_any!(McpServer: Debug, Display);
assert_not_impl_any!(EnvVariable: Debug, Display);
assert_not_impl_any!(HttpHeader: Debug, Display);

/// A run's MCP servers: one stdio server, `computer`, whose config sets `DISPLAY` and whose
/// settings ask for `forwarded_env_vars` from the harness's environment.
fn servers_forwarding(forwarded_env_vars: &[&str]) -> ResolvedMCPServers {
    let mut servers = ResolvedMCPServers::default();
    servers.configs.insert(
        "computer".to_owned(),
        JSONMCPServer {
            transport_type: JSONTransportType::CLIServer {
                command: "/opt/oz".to_owned(),
                args: vec!["computer-use-mcp".to_owned()],
                env: HashMap::from([("DISPLAY".to_owned(), ":99".to_owned())]),
                working_directory: None,
            },
        },
    );
    servers.harness_settings.insert(
        "computer".to_owned(),
        HarnessMcpSettings {
            forwarded_env_vars: forwarded_env_vars
                .iter()
                .map(|name| (*name).to_owned())
                .collect(),
            ..Default::default()
        },
    );
    servers
}

fn environment(variables: &[(&str, &str)]) -> HashMap<OsString, OsString> {
    variables
        .iter()
        .map(|(name, value)| (OsString::from(name), OsString::from(value)))
        .collect()
}

/// The `env` of the only server in `servers`, as the session request serializes it.
fn sent_env(servers: &[McpServer]) -> Value {
    assert_eq!(servers.len(), 1);
    serde_json::to_value(servers).unwrap()[0]["env"].clone()
}

#[test]
fn codex_stdio_servers_are_sent_the_variables_they_ask_to_have_forwarded() {
    let servers = servers_forwarding(&["WARP_API_KEY", "OZ_RUN_ID"]);
    let run_env = environment(&[
        ("WARP_API_KEY", "run-key"),
        ("OZ_RUN_ID", "run-1"),
        ("OTHER_SECRET", "not-asked-for"),
    ]);

    let sent = mcp_servers_for_acp(Harness::Codex, &servers, &run_env, |_| None);

    assert_eq!(
        serde_json::to_value(&sent).unwrap(),
        json!([{
            "name": "computer",
            "command": "/opt/oz",
            "args": ["computer-use-mcp"],
            "env": [
                {"name": "DISPLAY", "value": ":99"},
                {"name": "WARP_API_KEY", "value": "run-key"},
                {"name": "OZ_RUN_ID", "value": "run-1"},
            ],
        }])
    );
}

#[test]
fn forwarded_variables_that_are_unset_are_left_off_the_server() {
    let servers = servers_forwarding(&["WARP_API_KEY", "WARP_SERVER_ROOT_URL"]);
    let run_env = environment(&[("WARP_API_KEY", "run-key")]);

    let sent = mcp_servers_for_acp(Harness::Codex, &servers, &run_env, |_| None);

    assert_eq!(
        sent_env(&sent),
        json!([
            {"name": "DISPLAY", "value": ":99"},
            {"name": "WARP_API_KEY", "value": "run-key"},
        ])
    );
}

#[test]
fn forwarded_variables_come_from_the_run_environment_before_the_process_environment() {
    let servers = servers_forwarding(&["WARP_API_KEY", "WARP_SERVER_ROOT_URL"]);
    let run_env = environment(&[("WARP_API_KEY", "run-key")]);
    let process_env = environment(&[
        ("WARP_API_KEY", "standby-key"),
        ("WARP_SERVER_ROOT_URL", "https://process.example"),
    ]);

    let sent = mcp_servers_for_acp(Harness::Codex, &servers, &run_env, |name| {
        process_env.get(OsStr::new(name)).cloned()
    });

    assert_eq!(
        sent_env(&sent),
        json!([
            {"name": "DISPLAY", "value": ":99"},
            {"name": "WARP_API_KEY", "value": "run-key"},
            {"name": "WARP_SERVER_ROOT_URL", "value": "https://process.example"},
        ])
    );
}

#[test]
fn a_harness_that_passes_on_its_environment_is_not_sent_forwarded_variables() {
    let servers = servers_forwarding(&["WARP_API_KEY"]);
    let run_env = environment(&[("WARP_API_KEY", "run-key")]);

    let sent = mcp_servers_for_acp(Harness::Claude, &servers, &run_env, |_| None);

    assert_eq!(
        sent_env(&sent),
        json!([{"name": "DISPLAY", "value": ":99"}])
    );
}

#[test]
fn a_server_that_asks_for_no_forwarded_variables_is_sent_none() {
    let mut servers = servers_forwarding(&[]);
    servers.harness_settings.clear();
    let run_env = environment(&[("WARP_API_KEY", "run-key")]);

    let sent = mcp_servers_for_acp(Harness::Codex, &servers, &run_env, |_| None);

    assert_eq!(
        sent_env(&sent),
        json!([{"name": "DISPLAY", "value": ":99"}])
    );
}

#[test]
fn a_variable_the_server_config_sets_is_not_replaced_by_the_harness_environment() {
    let servers = servers_forwarding(&["DISPLAY"]);
    let run_env = environment(&[("DISPLAY", ":0")]);

    let sent = mcp_servers_for_acp(Harness::Codex, &servers, &run_env, |_| None);

    assert_eq!(
        sent_env(&sent),
        json!([{"name": "DISPLAY", "value": ":99"}])
    );
}

#[test]
fn remote_servers_are_sent_no_forwarded_variables() {
    let mut servers = servers_forwarding(&["WARP_API_KEY"]);
    servers.configs.insert(
        "computer".to_owned(),
        JSONMCPServer {
            transport_type: JSONTransportType::SSEServer {
                url: "https://example.com/mcp".to_owned(),
                headers: HashMap::new(),
            },
        },
    );
    let run_env = environment(&[("WARP_API_KEY", "run-key")]);

    let sent = mcp_servers_for_acp(Harness::Codex, &servers, &run_env, |_| None);

    assert_eq!(
        serde_json::to_value(&sent).unwrap(),
        json!([{
            "type": "http",
            "name": "computer",
            "url": "https://example.com/mcp",
            "headers": [],
        }])
    );
}

#[test]
fn pi_is_handed_no_mcp_servers_when_its_session_opens() {
    let servers = servers_forwarding(&["WARP_API_KEY"]);

    let sent = mcp_servers_for_acp(Harness::Pi, &servers, &HashMap::new(), |_| None);

    assert!(sent.is_empty());
}
