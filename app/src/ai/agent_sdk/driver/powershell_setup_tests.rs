use std::sync::Arc;
use std::time::Duration;

use command::blocking::Command;
use futures::future::{Either, select};
use warp_terminal::model::{BlockId, BlockIndex};
use warp_terminal::shell::ShellType;
use warpui::App;
use warpui::r#async::{FutureExt as _, Timer};

use super::TerminalDriver;
use crate::ai::agent_sdk::driver::environment::{ShellCommandKind, run_shell_commands};
use crate::ai::agent_sdk::setup_observability::SetupClientEventReporter;
use crate::server::server_api::ai::MockAIClient;
use crate::terminal::event::BlockMetadataReceivedEvent;
use crate::terminal::model::block::BlockMetadata;
use crate::terminal::model::session::SessionInfo;
use crate::terminal::model_events::ModelEvent;
use crate::test_util::terminal::{add_window_with_terminal, initialize_app_for_terminal_view};

#[test]
#[cfg_attr(not(windows), ignore = "requires Windows PowerShell")]
fn powershell_setup_sets_ci_and_clears_it_before_the_harness() {
    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        let root = tempfile::Builder::new().prefix("setup~").tempdir().unwrap();
        let view = add_window_with_terminal(&mut app, None);
        let session_id = async {
            loop {
                let session_id = view.read(&app, |terminal, ctx| {
                    let id = terminal.active_block_session_id()?;
                    terminal.sessions_model().as_ref(ctx).get(id)?;
                    Some(id)
                });
                if let Some(id) = session_id {
                    break id;
                }
                Timer::after(Duration::from_millis(1)).await;
            }
        }
        .with_timeout(Duration::from_secs(15))
        .await
        .expect("test terminal should bootstrap before selecting PowerShell");
        view.update(&mut app, |terminal, ctx| {
            terminal.sessions_model().update(ctx, |sessions, _| {
                sessions.register_session_for_test(
                    SessionInfo::new_for_test()
                        .with_id(session_id)
                        .with_shell_type(ShellType::PowerShell),
                );
            });
        });
        let report_prompt = |app: &mut App| {
            view.update(app, |terminal, ctx| {
                terminal
                    .model_event_dispatcher()
                    .update(ctx, |dispatcher, ctx| {
                        dispatcher.set_active_session_id(session_id);
                        ctx.emit(ModelEvent::BlockMetadataReceived(
                            BlockMetadataReceivedEvent {
                                block_metadata: BlockMetadata::new(Some(session_id), None),
                                block_index: BlockIndex::zero(),
                                is_after_in_band_command: true,
                                is_done_bootstrapping: true,
                            },
                        ));
                    });
            });
        };
        report_prompt(&mut app);
        let terminal =
            app.update(|ctx| TerminalDriver::create_from_existing_view(view.clone(), ctx));
        let spawner = terminal.update(&mut app, |_, ctx| ctx.spawner());
        let events = SetupClientEventReporter::noop(
            Arc::new(MockAIClient::new()),
            app.background_executor(),
        );
        let operation = run_shell_commands(
            &spawner,
            root.path(),
            vec!["if ($env:CI -ne 'true') { throw 'Setup did not receive CI=true' }; Write-Output 'setup-ran'".into()],
            ShellCommandKind::Setup,
            &events,
        );
        let mut commands = Vec::new();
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
                    report_prompt(&mut app);
                    commands.push(command);
                    if let Some(started) = started {
                        started.send(Ok(BlockId::new())).unwrap();
                    }
                    completed.send(Ok(0.into())).unwrap();
                }
                Timer::after(Duration::from_millis(1)).await;
            }
        };
        match select(Box::pin(operation), Box::pin(completions))
            .with_timeout(Duration::from_secs(15))
            .await
            .expect("setup command dispatch should complete")
        {
            Either::Left((result, _)) => result.unwrap(),
            Either::Right(_) => unreachable!(),
        }
        let script = format!(
            "$ErrorActionPreference = 'Stop'\n{}\nif (Test-Path Env:CI) {{ throw 'CI leaked into the harness' }}",
            commands.join("\n")
        );
        let output = Command::new("powershell.exe")
            .args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command"])
            .arg(script)
            .env_remove("CI")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            String::from_utf8(output.stdout).unwrap().trim(),
            "setup-ran"
        );
    });
}
