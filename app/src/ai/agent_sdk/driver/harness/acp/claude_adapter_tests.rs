use std::fs;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::process::Stdio;

use async_io::Async;
use cloud_object_models::{CodeForge, SourceRepo};
use futures::io::{AsyncReadExt as _, AsyncWriteExt as _};
use mockito::Matcher;
use serde_json::json;
use tempfile::TempDir;
use warp_multi_agent_api as api;
use warpui::App;
use warpui::r#async::FutureExt as _;

use super::super::claude_transcript::{ClaudeTranscriptEnvelope, session_transcript_path};
use super::tests::test_terminal;
use super::*;
use crate::ai::agent_sdk::driver::AgentRunPrompt;
use crate::ai::agent_sdk::driver::environment::prepared_checkout_fixture;
use crate::ai::agent_sdk::driver::harness::{HarnessKind, harness_kind};
use crate::ai::agent_sdk::test_support::EnvVarGuard;
use crate::server::server_api::ServerApiProvider;
use crate::test_util::terminal::initialize_app_for_terminal_view;

const PRIOR_PROMPT: &str = "native-prior-turn-68e5";
const NEXT_PROMPT: &str = "native-next-turn-72fd";
const TASK_ID: &str = "550e8400-e29b-41d4-a716-446655440000";

fn response_events() -> Vec<u8> {
    let usage = json!({"input_tokens": 8, "output_tokens": 1});
    [
        json!({"type": "message_start", "message": {
            "id": "msg_fixture", "type": "message", "role": "assistant", "model": "claude-sonnet-4-6",
            "content": [], "stop_reason": null, "stop_sequence": null, "usage": usage
        }}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "Synthetic reply"}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn", "stop_sequence": null}, "usage": usage}),
        json!({"type": "message_stop"}),
    ]
    .into_iter()
    .flat_map(|event| {
        format!("event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap()).into_bytes()
    })
    .collect()
}

async fn launch_adapter(
    command: String,
    adapter: &Path,
    root: &Path,
    config_dir: &Path,
    model_url: &str,
) -> tokio::process::Child {
    let args = shell_words::split(command.split_once("--launch-file ").unwrap().1).unwrap();
    let launch: bridge::BridgeLaunch =
        serde_json::from_slice(&fs::read(&args[0]).unwrap()).unwrap();
    let bridge::BridgeEndpoint::Unix(socket) = launch.endpoint else {
        panic!("expected a Unix bridge endpoint");
    };
    let mut stream = Async::<UnixStream>::connect(socket).await.unwrap();
    stream
        .write_all(format!("{}\n", launch.token).as_bytes())
        .await
        .unwrap();
    let mut verdict = [0; 3];
    stream.read_exact(&mut verdict).await.unwrap();
    assert_eq!(&verdict, b"ok\n");
    let stream = stream.into_inner().unwrap();
    stream.set_nonblocking(false).unwrap();
    tokio::process::Command::new(adapter)
        .args(&launch.agent[1..])
        .current_dir(root)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("HOME", config_dir)
        .env("CLAUDE_CONFIG_DIR", config_dir)
        .env("ANTHROPIC_BASE_URL", model_url)
        .env("ANTHROPIC_API_KEY", "synthetic-fixture-key")
        .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1")
        .env("HTTPS_PROXY", "http://127.0.0.1:1")
        .env("HTTP_PROXY", "http://127.0.0.1:1")
        .env("NO_PROXY", "127.0.0.1")
        .stdin(Stdio::from(OwnedFd::from(stream.try_clone().unwrap())))
        .stdout(Stdio::from(OwnedFd::from(stream)))
        .kill_on_drop(true)
        .spawn()
        .unwrap()
}

fn mock_restored_conversation() -> AIConversation {
    let mut conversation = AIConversation::new_restored(
        AIConversationId::new(),
        vec![api::Task {
            id: "fixture-root-task".into(),
            messages: vec![
                api::Message {
                    id: "fixture-query".into(),
                    task_id: "fixture-root-task".into(),
                    request_id: "fixture-request".into(),
                    message: Some(api::message::Message::UserQuery(api::message::UserQuery {
                        query: "Warp history is separate from the prior native turn".into(),
                        ..Default::default()
                    })),
                    ..Default::default()
                },
                api::Message {
                    id: "fixture-answer".into(),
                    task_id: "fixture-root-task".into(),
                    request_id: "fixture-request".into(),
                    message: Some(api::message::Message::AgentOutput(
                        api::message::AgentOutput {
                            text: "Earlier Warp output".into(),
                        },
                    )),
                    ..Default::default()
                },
            ],
            ..Default::default()
        }],
        None,
    )
    .unwrap();
    conversation.set_server_conversation_token("test-conversation".into());
    conversation
}

#[test]
#[ignore = "requires a local claude-agent-acp 0.108.0 executable (WARP_TEST_CLAUDE_ADAPTER)"]
#[serial_test::serial]
fn real_claude_adapter_reopens_the_saved_checkout_after_a_second_checkout_is_added() {
    let adapter = std::env::var_os("WARP_TEST_CLAUDE_ADAPTER").unwrap();
    let adapter = dunce::canonicalize(adapter).unwrap();
    let fixture = TempDir::new().unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let root = fixture.path().join("workspace");
    let checkout_a = root.join("app");
    let uploads: Arc<Mutex<Vec<Vec<u8>>>> = Arc::default();
    let model_input: Arc<Mutex<Vec<Value>>> = Arc::default();
    let records = model_input.clone();
    let mut model_server = mockito::Server::new();
    let model = model_server
        .mock("POST", "/v1/messages")
        .match_query(Matcher::Any)
        .with_header("content-type", "text/event-stream")
        .with_body_from_request(move |request| {
            let body: Value = serde_json::from_slice(request.body().unwrap()).unwrap();
            records.lock().push(body["messages"].clone());
            response_events()
        })
        .expect_at_least(2)
        .create();
    let model_url = model_server.url();
    let (conversation, snapshot, upload_target, upload) = {
        let mut server = ChannelState::mock_server();
        let url = server.url();
        let save = uploads.clone();
        (
            server
                .mock("POST", "/api/v1/harness-support/external-conversation")
                .with_body(r#"{"conversation_id":"test-conversation"}"#)
                .expect(1)
                .create(),
            server
                .mock("POST", "/api/v1/harness-support/conversation-data")
                .expect(2)
                .create(),
            server
                .mock("POST", "/api/v1/harness-support/transcript")
                .with_body(
                    json!({"url": format!("{url}/native-save"), "method": "PUT"}).to_string(),
                )
                .expect(2)
                .create(),
            server
                .mock("PUT", "/native-save")
                .with_body_from_request(move |request| {
                    save.lock().push(request.body().unwrap().to_vec());
                    Vec::new()
                })
                .expect(2)
                .create(),
        )
    };

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Run {
        Fresh,
        OldResume,
        UnverifiedResume,
        VerifiedResume,
    }

    for run in [
        Run::Fresh,
        Run::OldResume,
        Run::UnverifiedResume,
        Run::VerifiedResume,
    ] {
        let resumed = run != Run::Fresh;
        let storage = fixture.path().join(format!("{run:?}"));
        let config_dir = storage.clone();
        fs::create_dir(&config_dir).unwrap();
        let _config = EnvVarGuard::set("CLAUDE_CONFIG_DIR", &config_dir);
        if resumed {
            fs::remove_dir_all(&root).unwrap();
        }
        let mut checkouts = Vec::new();
        for name in ["app", "docs"]
            .into_iter()
            .take(if resumed { 2 } else { 1 })
        {
            let dir = root.join(name);
            fs::create_dir_all(&dir).unwrap();
            assert!(
                command::blocking::Command::new("git")
                    .args(["init", "--quiet"])
                    .current_dir(dir)
                    .status()
                    .unwrap()
                    .success()
            );
            if run != Run::UnverifiedResume || name != "app" {
                let source = SourceRepo::new(CodeForge::GitHub, "fixture".into(), name.into());
                checkouts.push(prepared_checkout_fixture(&root, source.clone(), source));
            }
        }
        let download = resumed.then(|| {
            let mut server = ChannelState::mock_server();
            let url = server.url();
            (
                server
                    .mock("GET", "/api/v1/harness-support/transcript")
                    .match_query(Matcher::UrlEncoded("redirect".into(), "false".into()))
                    .with_body(json!({"url": format!("{url}/native-download")}).to_string())
                    .expect(1)
                    .create(),
                server
                    .mock("GET", "/native-download")
                    .with_body(uploads.lock()[0].clone())
                    .expect(1)
                    .create(),
            )
        });
        let saved_cwd = checkout_a.clone();
        let default = if resumed {
            root.clone()
        } else {
            saved_cwd.clone()
        };
        let process_cwd = default.clone();
        let root = root.clone();
        let model_url = model_url.clone();
        let adapter = adapter.clone();
        let enter = runtime.enter();
        App::test((), |mut app| async move {
            initialize_app_for_terminal_view(&mut app);
            async {
                let (terminal, commands) = test_terminal(&mut app).await;
                let restored = resumed.then(|| {
                    let conversation = mock_restored_conversation();
                    let id = conversation.id();
                    let surface = terminal.id();
                    BlocklistAIHistoryModel::handle(&app).update(&mut app, |history, ctx| {
                        history.restore_conversations(surface, vec![conversation], ctx);
                    });
                    id
                });
                let driver = app.add_model(|ctx| {
                    let terminal_driver = TerminalDriver::create_from_existing_view(terminal, ctx);
                    let mut driver = AgentDriver::new_for_test(root, terminal_driver, ctx);
                    // Without cloud preselection, start takes the original ACP download and
                    // rehydration path with the unchanged startup default.
                    driver.task_id = (run != Run::OldResume).then(|| TASK_ID.parse().unwrap());
                    driver.harness_working_dir = default;
                    driver.restored_conversation_id = restored;
                    driver
                });
                let foreground = driver.update(&mut app, |_, ctx| ctx.spawner());
                let setup_events = app.read(|ctx| {
                    SetupClientEventReporter::noop(
                        ServerApiProvider::as_ref(ctx).get_ai_client(),
                        ctx.background_executor().clone(),
                    )
                });
                let HarnessKind::ThirdParty(harness) =
                    harness_kind(Harness::Claude, HarnessTransport::Acp).unwrap()
                else {
                    panic!("expected Claude ACP");
                };
                let prompt = if resumed { NEXT_PROMPT } else { PRIOR_PROMPT };
                let prepare = AgentDriver::prepare_harness(
                    &AgentRunPrompt::Local(prompt.into()),
                    &[],
                    harness.as_ref(),
                    &checkouts,
                    &foreground,
                    &setup_events,
                )
                .await;
                if run == Run::UnverifiedResume {
                    assert!(matches!(
                        prepare,
                        Err(AgentDriverError::ClaudeResumeFailed(
                            ClaudeResumeFailure::RepositoryUnavailable
                        ))
                    ));
                    assert!(commands.is_empty());
                    assert!(fs::read_dir(&config_dir).unwrap().next().is_none());
                    return;
                }
                let runner = prepare.unwrap();
                let config: Value =
                    serde_json::from_slice(&fs::read(config_dir.join(".claude.json")).unwrap())
                        .unwrap();
                let process = async {
                    launch_adapter(
                        commands.recv().await.unwrap(),
                        &adapter,
                        &process_cwd,
                        &config_dir,
                        &model_url,
                    )
                    .await
                };
                let (started, mut adapter) =
                    futures::join!(runner.start(&foreground, &setup_events), process);
                if run == Run::OldResume {
                    let Err(AgentDriverError::ConfigBuildFailed(error)) = started else {
                        panic!(
                            "the original resume path must refuse the changed working directory"
                        );
                    };
                    assert!(format!("{error:#}").contains("it was saved with working directory"));
                    assert!(!config_dir.join("projects").exists());
                    adapter.kill().await.unwrap();
                    return;
                }
                started.unwrap();
                assert_eq!(
                    config["projects"][saved_cwd.to_str().unwrap()]["hasTrustDialogAccepted"],
                    true
                );
                let save = runner.save_requests().unwrap().recv().await.unwrap();
                runner
                    .save_conversation(save, &foreground)
                    .await
                    .into_result()
                    .unwrap();
                runner.exit(&foreground).await.unwrap();
                adapter.kill().await.unwrap();
            }
            .with_timeout(Duration::from_secs(40))
            .await
            .unwrap();
        });
        drop(enter);
        if let Some((fetch, blob)) = download {
            fetch.assert();
            blob.assert();
            fetch.remove();
            blob.remove();
        }
        if matches!(run, Run::Fresh | Run::VerifiedResume) {
            let saved: ClaudeTranscriptEnvelope =
                serde_json::from_slice(uploads.lock().last().unwrap()).unwrap();
            assert!(session_transcript_path(&storage, &checkout_a, saved.uuid).is_file());
        }
    }

    conversation.assert();
    snapshot.assert();
    upload_target.assert();
    upload.assert();
    model.assert();
    let saves = uploads.lock();
    let first: ClaudeTranscriptEnvelope = serde_json::from_slice(&saves[0]).unwrap();
    let second: ClaudeTranscriptEnvelope = serde_json::from_slice(&saves[1]).unwrap();
    let expected = json!({"kind": "managed_checkout",
        "repository": {"code_forge": "GITHUB", "owner": "fixture", "repo": "app"}});
    assert_eq!(
        serde_json::to_value(first.launch_provenance.unwrap()).unwrap(),
        expected
    );
    assert_eq!(
        serde_json::to_value(second.launch_provenance.unwrap()).unwrap(),
        expected
    );
    assert_eq!(first.cwd, checkout_a);
    assert_eq!(second.cwd, checkout_a);
    assert_eq!(first.uuid, second.uuid);
    assert!(model_input.lock().iter().any(|messages| {
        let messages = messages.to_string();
        messages.contains(PRIOR_PROMPT) && messages.contains(NEXT_PROMPT)
    }));
}
