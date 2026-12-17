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
use crate::ai::agent_sdk::driver::environment::checkout_workspace_fixture;
use crate::ai::agent_sdk::driver::harness::{HarnessKind, harness_kind};
use crate::ai::agent_sdk::driver::{AgentDriverOptions, AgentRunPrompt, split_run_options};
use crate::ai::agent_sdk::is_legacy_hosted_launch;
use crate::ai::agent_sdk::test_support::EnvVarGuard;
use crate::ai::agent_sdk::tests::parse_run_agent_args;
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

fn git(cwd: &Path, args: &[&str]) {
    let output = command::blocking::Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
#[ignore = "requires a local claude-agent-acp 0.108.0 executable (WARP_TEST_CLAUDE_ADAPTER)"]
#[serial_test::serial]
fn real_claude_adapter_reopens_the_saved_checkout_after_a_second_checkout_is_added() {
    let adapter = std::env::var_os("WARP_TEST_CLAUDE_ADAPTER").unwrap();
    let adapter = dunce::canonicalize(adapter).unwrap();
    let fixture = TempDir::new().unwrap();
    let local_remotes = fixture.path().join("remotes");
    let git_config = fixture.path().join("gitconfig");
    let _git_env = [
        EnvVarGuard::set("GIT_CONFIG_GLOBAL", &git_config),
        EnvVarGuard::set("GIT_CONFIG_NOSYSTEM", "1"),
        EnvVarGuard::set("GIT_ALLOW_PROTOCOL", "file"),
        EnvVarGuard::remove("GIT_CONFIG_COUNT"),
        EnvVarGuard::remove("GIT_CONFIG_PARAMETERS"),
        EnvVarGuard::remove("GIT_DIR"),
        EnvVarGuard::remove("GIT_WORK_TREE"),
        EnvVarGuard::set("OZ_REPOSITORY_PREPARATION_MODE", "legacy"),
        EnvVarGuard::remove("OZ_REPOSITORY_PREPARATION_FILE"),
        EnvVarGuard::remove("WARP_EXECUTION_ID"),
    ];
    for name in ["app", "docs"] {
        let repo = local_remotes.join(format!("{name}.git"));
        fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "--quiet", "-b", "main"]);
        git(
            &repo,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.com",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "--quiet",
                "--allow-empty",
                "-m",
                "Seed",
            ],
        );
    }
    let remote_url = url::Url::from_directory_path(local_remotes).unwrap();
    git(
        fixture.path(),
        &[
            "config",
            "--global",
            &format!("url.{remote_url}.insteadOf"),
            "https://github.com/fixture/",
        ],
    );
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
        .expect_at_least(4)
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
                .expect(3)
                .create(),
            server
                .mock("POST", "/api/v1/harness-support/conversation-data")
                .expect(4)
                .create(),
            server
                .mock("POST", "/api/v1/harness-support/transcript")
                .with_body(
                    json!({"url": format!("{url}/native-save"), "method": "PUT"}).to_string(),
                )
                .expect(4)
                .create(),
            server
                .mock("PUT", "/native-save")
                .with_body_from_request(move |request| {
                    save.lock().push(request.body().unwrap().to_vec());
                    Vec::new()
                })
                .expect(4)
                .create(),
        )
    };

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Run {
        FreshSingle,
        LocalResume,
        UnverifiedResume,
        VerifiedResume,
        FreshMultiple,
        LocalFresh,
    }

    for run in [
        Run::FreshSingle,
        Run::LocalResume,
        Run::UnverifiedResume,
        Run::VerifiedResume,
        Run::FreshMultiple,
        Run::LocalFresh,
    ] {
        let resumed = matches!(
            run,
            Run::LocalResume | Run::UnverifiedResume | Run::VerifiedResume
        );
        let storage = fixture.path().join(format!("{run:?}"));
        let config_dir = storage.clone();
        fs::create_dir(&config_dir).unwrap();
        let _config = EnvVarGuard::set("CLAUDE_CONFIG_DIR", &config_dir);
        if run != Run::FreshSingle {
            fs::remove_dir_all(&root).unwrap();
        }
        fs::create_dir(&root).unwrap();
        let repositories = ["app", "docs"]
            .into_iter()
            .take(if run == Run::FreshSingle { 1 } else { 2 })
            .map(|name| SourceRepo::new(CodeForge::GitHub, "fixture".into(), name.into()))
            .collect::<Vec<_>>();
        let (default, mut checkouts) = checkout_workspace_fixture(&root, &repositories);
        assert_eq!(checkouts.len(), repositories.len());
        if run == Run::UnverifiedResume {
            // The next helper sees the real repositories as pre-existing with no retained report.
            drop(checkouts);
            (_, checkouts) = checkout_workspace_fixture(&root, &repositories);
            assert!(checkouts.is_empty());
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
        let expected_cwd = if matches!(run, Run::FreshSingle | Run::VerifiedResume) {
            checkout_a.clone()
        } else {
            root.clone()
        };
        let process_cwd = default.clone();
        let workspace_root = root.clone();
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
                    let mut args = vec![
                        "agent",
                        "run",
                        "--harness",
                        "claude",
                        "--harness-transport",
                        "acp",
                    ];
                    if matches!(run, Run::LocalResume | Run::LocalFresh) {
                        args.extend(["--prompt", PRIOR_PROMPT]);
                    } else {
                        args.extend(["--task-id", TASK_ID, "--sandboxed"]);
                    }
                    let launch = parse_run_agent_args(&args);
                    let (_, options) = split_run_options(AgentDriverOptions {
                        working_dir: workspace_root.clone(),
                        hosted_launch: is_legacy_hosted_launch(&launch),
                        // Both a dispatched run and a CLI run that negotiated a task have a UUID.
                        task_id: Some(TASK_ID.parse().unwrap()),
                        selected_harness: launch.harness,
                        harness_transport: launch.harness_transport.unwrap(),
                        snapshot_disabled: Some(true),
                        ..Default::default()
                    })
                    .unwrap();
                    let mut driver =
                        AgentDriver::new_for_test(workspace_root, terminal_driver, ctx);
                    driver.apply_run_configuration(options, ctx);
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
                if run == Run::LocalResume {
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
                    config["projects"][expected_cwd.to_str().unwrap()]["hasTrustDialogAccepted"],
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
        if !matches!(run, Run::LocalResume | Run::UnverifiedResume) {
            let saved: ClaudeTranscriptEnvelope =
                serde_json::from_slice(uploads.lock().last().unwrap()).unwrap();
            assert!(session_transcript_path(&storage, &saved.cwd, saved.uuid).is_file());
            if run == Run::FreshMultiple {
                assert_eq!(saved.cwd, root);
                assert_eq!(
                    serde_json::to_value(saved.launch_provenance).unwrap(),
                    json!({"kind": "workspace_root"})
                );
            } else if run == Run::LocalFresh {
                assert_eq!(saved.cwd, root);
                assert!(saved.launch_provenance.is_none());
            }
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
