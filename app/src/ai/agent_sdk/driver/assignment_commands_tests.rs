use std::collections::HashMap;
use std::ffi::OsStr;
use std::future::Future;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Stdio};
use std::sync::Arc;
use std::time::Duration;

use command::blocking::Command;
use futures::future::{Either, select};
use warp_cli::agent::Harness;
use warp_terminal::model::BlockId;
use warpui::r#async::FutureExt as _;
use warpui::{App, ModelHandle};

use super::TerminalDriver;
use crate::ai::agent_sdk::driver::agent_setup::GlobalSkillResolution;
use crate::ai::agent_sdk::driver::environment::{
    ShellCommandKind, WorkspaceConfiguration, run_shell_commands,
};
use crate::ai::agent_sdk::driver::harness::HarnessKind;
use crate::ai::agent_sdk::driver::{
    AgentDriver, AgentDriverError, AgentDriverOptions, AgentRunPrompt, Task, split_run_options,
};
use crate::ai::agent_sdk::setup_observability::SetupClientEventReporter;
use crate::server::server_api::ai::MockAIClient;
use crate::test_util::terminal::{add_window_with_terminal, initialize_app_for_terminal_view};

struct Shell {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
}

#[test]
fn empty_assignment_commands_do_not_record_a_step_or_touch_the_terminal() {
    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        let view = add_window_with_terminal(&mut app, None);
        let terminal = app.update(|ctx| TerminalDriver::create_from_existing_view(view, ctx));
        let spawner = terminal.update(&mut app, |_, ctx| ctx.spawner());
        let events = SetupClientEventReporter::standby(
            Arc::new(MockAIClient::new()),
            app.background_executor(),
        );
        run_shell_commands(
            &spawner,
            Path::new("/does-not-exist"),
            Vec::new(),
            ShellCommandKind::Assignment,
            &events,
        )
        .await
        .unwrap();
        terminal.read(&app, |driver, _| assert!(driver.last_command.is_none()));
    });
}

#[test]
fn assignment_failure_stops_following_commands_and_reports_the_assignment_step() {
    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        let root = tempfile::tempdir().unwrap();
        let view = add_window_with_terminal(&mut app, None);
        let terminal = app.update(|ctx| TerminalDriver::create_from_existing_view(view, ctx));
        let (tx, rx) = std::sync::mpsc::channel();
        let mut client = MockAIClient::new();
        client
            .expect_post_agent_run_client_event()
            .times(1)
            .returning(move |_, request| {
                tx.send(serde_json::to_value(request).unwrap()).unwrap();
                Ok(())
            });
        let events = SetupClientEventReporter::new(
            "550e8400-e29b-41d4-a716-446655440000".parse().unwrap(),
            Arc::new(client),
            app.background_executor(),
        );
        let driver = app.add_model(|ctx| {
            let mut driver = AgentDriver::new_for_test(root.path().into(), terminal.clone(), ctx);
            driver.idle_on_fail = Some(Duration::ZERO);
            driver
        });
        let foreground = driver.update(&mut app, |_, ctx| ctx.spawner());
        let mut shell = Shell::new(root.path());
        let operation = AgentDriver::run_assignment_commands(
            &foreground,
            vec!["false".into(), "touch should-not-exist".into()],
            &events,
        );
        let error = with_shell(operation, &terminal, &mut shell, &mut app)
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            AgentDriverError::AssignmentCommandFailed { .. }
        ));
        assert!(!root.path().join("should-not-exist").exists());
        driver.read(&app, |driver, _| {
            assert!(driver.last_published_debug_deadline.is_some());
        });
        let event = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(event["event_name"], "setup_assignment_commands");
        assert_eq!(event["payload"]["is_error"], true);
    });
}

impl Shell {
    fn new(root: &Path) -> Self {
        let mut child = Command::new("bash")
            .args(["--noprofile", "--norc"])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("WARP_METADATA_WORKER", "assigned-worker")
            .env("OZ_RUN_ID", "assigned-run")
            .env("WARP_RUN_ID", "assigned-run")
            .env("WARP_EXECUTION_ID", "assigned-execution")
            .env("MANAGED_SECRET", "fixture-value")
            .env("OZ_WORKSPACE_ROOT", root)
            .env("WARP_VARS_FILE", root.join(".warp.vars"))
            .env("RUNTIME_VALUE", "configured")
            .env("TEST_ROOT", root)
            .current_dir(root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        Self {
            input: child.stdin.take().unwrap(),
            output: BufReader::new(child.stdout.take().unwrap()),
            child,
        }
    }

    fn execute(&mut self, command: &str) -> i32 {
        writeln!(
            self.input,
            "{command}\nprintf '\\n__warp_test_exit_%s\\n' \"$?\""
        )
        .unwrap();
        self.input.flush().unwrap();
        loop {
            let mut line = String::new();
            assert_ne!(self.output.read_line(&mut line).unwrap(), 0, "shell exited");
            if let Some(code) = line.trim().strip_prefix("__warp_test_exit_") {
                return code.parse().unwrap();
            }
        }
    }
}

impl Drop for Shell {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// Drive real shell state through the terminal driver's command-start/completion channels without
// requiring a display or a session-sharing service.
async fn with_shell<T>(
    operation: impl Future<Output = T>,
    terminal: &ModelHandle<TerminalDriver>,
    shell: &mut Shell,
    app: &mut App,
) -> T {
    let spawner = terminal.update(app, |_, ctx| ctx.spawner());
    let completions = async {
        loop {
            let pending = spawner
                .spawn(|driver, _| {
                    let completed = driver.waiting_command.take()?.exit_tx;
                    let (command, started) = match driver.pending_command_start.take() {
                        Some((command, started)) => (command, Some(started)),
                        None => (driver.last_command.clone().unwrap(), None),
                    };
                    Some((command, started, completed))
                })
                .await
                .unwrap();
            if let Some((command, started, completed)) = pending {
                let exit_code = shell.execute(&command);
                if let Some(started) = started {
                    started.send(Ok(BlockId::new())).unwrap();
                }
                completed.send(Ok(exit_code.into())).unwrap();
            }
            let mut yielded = false;
            futures::future::poll_fn(|ctx| {
                if std::mem::replace(&mut yielded, true) {
                    std::task::Poll::Ready(())
                } else {
                    ctx.waker().wake_by_ref();
                    std::task::Poll::Pending
                }
            })
            .await;
        }
    };
    match select(Box::pin(operation), Box::pin(completions))
        .with_timeout(Duration::from_secs(15))
        .await
        .expect("command runner should complete")
    {
        Either::Left((result, _)) => result,
        Either::Right(_) => unreachable!(),
    }
}

#[test]
fn shared_commands_preserve_exports_and_reset_working_directory() {
    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("nested")).unwrap();
        let view = add_window_with_terminal(&mut app, None);
        let terminal = app.update(|ctx| TerminalDriver::create_from_existing_view(view, ctx));
        let spawner = terminal.update(&mut app, |_, ctx| ctx.spawner());
        let events = SetupClientEventReporter::noop(
            Arc::new(MockAIClient::new()),
            app.background_executor(),
        );
        let mut shell = Shell::new(root.path());
        let operation = async {
            run_shell_commands(
                &spawner,
                root.path(),
                vec!["export FROM_SETUP=ready; cd nested".into()],
                ShellCommandKind::Setup,
                &events,
            )
            .await
            .unwrap();
            run_shell_commands(
                &spawner,
                root.path(),
                vec![
                    "test \"$CI:$FROM_SETUP\" = true:ready && export FROM_ASSIGNMENT=ready && cd nested"
                        .into(),
                    "test \"$PWD\" = \"$OZ_WORKSPACE_ROOT\" && export OZ_WORKSPACE_ROOT=/exported"
                        .into(),
                ],
                ShellCommandKind::Assignment,
                &events,
            )
            .await
        };
        with_shell(operation, &terminal, &mut shell, &mut app)
            .await
            .unwrap();
        assert_eq!(
            shell.execute(
                "test -z \"${CI+x}\" && test \"$FROM_ASSIGNMENT:$OZ_WORKSPACE_ROOT\" = ready:/exported"
            ),
            0,
        );
        assert_eq!(shell.execute("test \"$PWD\" = \"$TEST_ROOT\""), 0);
    });
}

fn assignment_lifecycle(prewarmed: bool) {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let _runtime = runtime.enter();
    App::test((), move |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        let root = tempfile::tempdir().unwrap();
        let view = add_window_with_terminal(&mut app, None);
        let terminal = app.update(|ctx| TerminalDriver::create_from_existing_view(view, ctx));
        let mut workspace = WorkspaceConfiguration::from_resolved(
            Vec::new(),
            Vec::new(),
            vec!["printf setup >> order; printf 'FILE_VALUE=setup\\nUNCHANGED_FILE=setup\\n' >> \"$WARP_VARS_FILE\"".into()],
        ).unwrap();
        workspace.assignment_commands = vec![
            "test \"$WARP_METADATA_WORKER:$OZ_RUN_ID:$WARP_RUN_ID:$WARP_EXECUTION_ID:$MANAGED_SECRET\" = assigned-worker:assigned-run:assigned-run:assigned-execution:fixture-value && printf assignment >> order && export OZ_WORKSPACE_ROOT=/exported && export UNCHANGED_FILE=exported".into(),
            "printf 'FILE_VALUE=assignment\\nASSIGNMENT_ONLY=added\\nRUNTIME_VALUE=forged\\nMANAGED_SECRET=forged\\nOZ_RUN_ID=forged\\nWARP_METADATA_WORKER=forged\\n' >> \"$WARP_VARS_FILE\"".into(),
        ];
        let configuration = || {
            split_run_options(AgentDriverOptions {
                working_dir: root.path().into(),
                workspace: workspace.clone(),
                environment_variables: HashMap::from([
                    (
                        "OZ_WORKSPACE_ROOT".into(),
                        root.path().to_string_lossy().into_owned(),
                    ),
                    ("RUNTIME_VALUE".into(), "configured".into()),
                    ("OZ_RUN_ID".into(), "assigned-run".into()),
                    ("WARP_METADATA_WORKER".into(), "assigned-worker".into()),
                ]),
                secrets: HashMap::from([(
                    "MANAGED_SECRET".into(),
                    warp_managed_secrets::ManagedSecretValue::raw_value("fixture-value"),
                )]),
                ..Default::default()
            })
            .unwrap()
            .1
        };
        let driver = app.add_model(|ctx| {
            let mut driver = AgentDriver::new_for_test(root.path().into(), terminal.clone(), ctx);
            driver.apply_run_configuration(configuration(), ctx);
            driver
        });
        let foreground = driver.update(&mut app, |_, ctx| ctx.spawner());
        let mut shell = Shell::new(root.path());
        if prewarmed {
            let events = SetupClientEventReporter::standby(
                Arc::new(MockAIClient::new()),
                app.background_executor(),
            );
            let preparation = AgentDriver::prepare_resources(
                &foreground,
                Harness::Claude,
                Vec::new(),
                GlobalSkillResolution {
                    specs: Vec::new(),
                    repos: Vec::new(),
                },
                &events,
                false,
            );
            with_shell(preparation, &terminal, &mut shell, &mut app)
                .await
                .unwrap();
            assert_eq!(
                std::fs::read_to_string(root.path().join("order")).unwrap(),
                "setup"
            );
            driver.update(&mut app, |driver, ctx| {
                driver.apply_run_configuration(configuration(), ctx);
                let mut mcp = HashMap::new();
                driver.merge_assignment_setup_vars(&mut mcp);
            });
            shell = Shell::new(root.path());
            terminal.update(&mut app, |driver, _| {
                let (tx, rx) = futures::channel::oneshot::channel();
                tx.send(Ok(())).unwrap();
                driver.bootstrap_rx = Some(rx);
            });
        }
        let task = Task {
            prompt: AgentRunPrompt::Local("unused".into()),
            model: None,
            profile: None,
            mcp_specs: Vec::new(),
            harness: HarnessKind::Unsupported(Harness::Claude),
        };
        let result = with_shell(
            AgentDriver::run_internal(task, foreground),
            &terminal,
            &mut shell,
            &mut app,
        )
        .await;
        assert!(
            matches!(result, Err(AgentDriverError::HarnessSetupFailed { .. })),
            "{result:?}"
        );
        assert_eq!(
            std::fs::read_to_string(root.path().join("order")).unwrap(),
            "setupassignment"
        );
        driver.read(&app, |driver, _| {
            assert_eq!(driver.working_dir, root.path());
            assert_eq!(driver.harness_working_dir, root.path());
            assert_eq!(
                driver.resolved_env_vars[OsStr::new("FILE_VALUE")],
                "assignment"
            );
            assert_eq!(
                driver.resolved_env_vars[OsStr::new("ASSIGNMENT_ONLY")],
                "added"
            );
            assert_eq!(
                driver.resolved_env_vars[OsStr::new("RUNTIME_VALUE")],
                "configured"
            );
            assert_eq!(
                driver.resolved_env_vars[OsStr::new("MANAGED_SECRET")],
                "fixture-value"
            );
            assert_eq!(driver.resolved_env_vars[OsStr::new("OZ_RUN_ID")], "");
            assert_eq!(
                driver.resolved_env_vars[OsStr::new("WARP_METADATA_WORKER")],
                "assigned-worker"
            );
        });
        assert_eq!(
            shell.execute("bash -c 'test \"$FILE_VALUE:$ASSIGNMENT_ONLY:$RUNTIME_VALUE:$MANAGED_SECRET:$OZ_RUN_ID:$WARP_METADATA_WORKER:$OZ_WORKSPACE_ROOT:$UNCHANGED_FILE\" = assignment:added:configured:fixture-value:assigned-run:assigned-worker:/exported:exported'"),
            0,
        );
    });
}

#[test]
fn cold_start_runs_assignment_after_setup() {
    assignment_lifecycle(false);
}

#[test]
fn prewarmed_standby_defers_assignment_until_run() {
    assignment_lifecycle(true);
}
