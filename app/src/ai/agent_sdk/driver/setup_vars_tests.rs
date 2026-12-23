use std::collections::HashMap;
use std::ffi::OsStr;
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::Arc;

use super::*;

#[test]
#[cfg(unix)]
fn cold_setup_metadata_precedes_setup_and_file_values_reach_mcp_processes() {
    use warp_core::execution_mode::{AppExecutionMode, ExecutionMode};
    use warpui::{App, SingletonEntity as _};

    use super::super::AgentDriverOptions;
    use super::super::terminal::TerminalDriver;
    use crate::ai::mcp::{
        FileBasedMCPManager, FileMCPWatcher, ParsedTemplatableMCPServerResult,
        TemplatableMCPServerManager,
    };
    use crate::test_util::terminal::{add_window_with_terminal, initialize_app_for_terminal_view};

    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        let sdk_mode = app.add_model(|ctx| AppExecutionMode::new(ExecutionMode::Sdk, true, ctx));
        AppExecutionMode::handle(&app).update(&mut app, |mode, ctx| {
            *mode = sdk_mode.as_ref(ctx).clone();
        });
        app.add_singleton_model(|_| simple_logger::manager::LogManager::new());
        app.add_singleton_model(|_| FileMCPWatcher::new_inert());
        app.add_singleton_model(FileBasedMCPManager::new);
        let root = tempfile::tempdir().unwrap();
        let (_, config) = super::super::split_run_options(AgentDriverOptions {
            working_dir: root.path().into(),
            environment_variables: HashMap::from([
                ("WARP_METADATA_NAME".into(), "cold-run".into()),
                (
                    "OZ_WORKSPACE_ROOT".into(),
                    root.path().to_string_lossy().into_owned(),
                ),
            ]),
            ..Default::default()
        })
        .unwrap();
        let terminal = add_window_with_terminal(&mut app, None);
        let driver = app.add_model(|ctx| {
            let terminal = TerminalDriver::create_from_existing_view(terminal, ctx);
            let mut driver = AgentDriver::new_for_test(root.path().into(), terminal, ctx);
            driver.apply_run_configuration(config, ctx);
            driver
        });
        let foreground = driver.update(&mut app, |_, ctx| ctx.spawner());
        let pending = ParsedTemplatableMCPServerResult::from_user_json(
            r#"{"pending": {"command": "sh", "args": ["-c", "exec sleep 30"]}}"#,
        )
        .unwrap()
        .pop()
        .unwrap()
        .templatable_mcp_server_installation
        .unwrap();
        let pending_uuid = pending.uuid();
        TemplatableMCPServerManager::handle(&app).update(&mut app, |manager, ctx| {
            manager.spawn_cli_ephemeral_server(pending, None, ctx);
        });

        AgentDriver::read_setup_vars(&foreground, false, true)
            .await
            .unwrap();
        TemplatableMCPServerManager::handle(&app).read(&app, |manager, _| {
            assert!(matches!(
                manager.get_server_state(pending_uuid),
                Some(cloud_object_models::MCPServerState::Starting)
            ));
        });

        AgentDriver::initialize_setup_vars(&foreground, true)
            .await
            .unwrap();
        AgentDriver::read_setup_vars(&foreground, false, true)
            .await
            .unwrap();
        TemplatableMCPServerManager::handle(&app).update(&mut app, |manager, ctx| {
            assert!(matches!(
                manager.get_server_state(pending_uuid),
                Some(cloud_object_models::MCPServerState::Starting)
            ));
            manager.shutdown_server(pending_uuid, ctx);
        });
        let path = driver.read(&app, |driver, _| {
            PathBuf::from(&driver.resolved_env_vars[OsStr::new(VARS_FILE_ENV)])
        });
        assert_eq!(path, root.path().join(".warp.vars"));
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("\ncold-run\n")
        );
        writeln!(
            open_vars_file(&path).unwrap(),
            "CUSTOM_VALUE=from-cold-setup\nHOME=setup-home\nPATH=/setup/bin:/shared/bin"
        )
        .unwrap();
        AgentDriver::read_setup_vars(&foreground, false, true)
            .await
            .unwrap();

        writeln!(
            open_vars_file(&path).unwrap(),
            "CUSTOM_VALUE=from-assignment\nHOME=assignment-home\nPATH=/assignment/bin:/shared/bin"
        )
        .unwrap();
        AgentDriver::read_setup_vars(&foreground, false, true)
            .await
            .unwrap();
        driver.read(&app, |driver, _| {
            assert_eq!(
                std::env::split_paths(&driver.resolved_env_vars[OsStr::new("PATH")])
                    .take(3)
                    .collect::<Vec<_>>(),
                [
                    PathBuf::from("/assignment/bin"),
                    PathBuf::from("/shared/bin"),
                    PathBuf::from("/setup/bin"),
                ]
            );
        });

        let output_path = root.path().join("mcp-environment");
        let json = serde_json::json!({
            "environment-probe": {
                "command": "sh",
                "args": [
                    "-c",
                    "printf '%s\\n%s\\n%s' \"$CUSTOM_VALUE\" \"$WARP_VARS_FILE\" \"$HOME\" > \"$1\"",
                    "sh",
                    output_path,
                ]
            }
        });
        let installation = ParsedTemplatableMCPServerResult::from_user_json(&json.to_string())
            .unwrap()
            .pop()
            .unwrap()
            .templatable_mcp_server_installation
            .unwrap();
        let uuid = installation.uuid();
        TemplatableMCPServerManager::handle(&app).update(&mut app, |manager, ctx| {
            manager.spawn_cli_ephemeral_server(installation, None, ctx);
        });
        let deadline = instant::Instant::now() + Duration::from_secs(5);
        let expected = format!("from-assignment\n{}\nassignment-home", path.display());
        loop {
            if std::fs::read_to_string(&output_path).ok().as_ref() == Some(&expected) {
                break;
            }
            assert!(
                instant::Instant::now() < deadline,
                "MCP must inherit setup values: {:?}",
                TemplatableMCPServerManager::handle(&app).read(&app, |manager, _| {
                    manager.get_server_error_message(uuid).map(str::to_owned)
                })
            );
            warpui::r#async::Timer::after(Duration::from_millis(10)).await;
        }
        TemplatableMCPServerManager::handle(&app).update(&mut app, |manager, ctx| {
            manager.shutdown_server(uuid, ctx);
        });
    });
}

#[test]
fn initialization_uses_exported_path_and_disables_persistence_if_creation_fails() {
    use warpui::App;

    use super::super::AgentDriverOptions;
    use super::super::terminal::TerminalDriver;
    use crate::test_util::terminal::{add_window_with_terminal, initialize_app_for_terminal_view};

    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        let root = tempfile::tempdir().unwrap();
        let (_, mut config) = super::super::split_run_options(AgentDriverOptions {
            working_dir: root.path().into(),
            ..Default::default()
        })
        .unwrap();
        let exported = root.path().join("exported-vars");
        Arc::make_mut(&mut config.resolved_env_vars)
            .insert(VARS_FILE_ENV.into(), exported.as_os_str().to_owned());
        let terminal = add_window_with_terminal(&mut app, None);
        let driver = app.add_model(|ctx| {
            let terminal = TerminalDriver::create_from_existing_view(terminal, ctx);
            let mut driver = AgentDriver::new_for_test(root.path().into(), terminal, ctx);
            driver.apply_run_configuration(config, ctx);
            driver
        });
        let foreground = driver.update(&mut app, |_, ctx| ctx.spawner());

        AgentDriver::initialize_setup_vars(&foreground, false)
            .await
            .unwrap();
        assert!(exported.is_file());
        assert!(!root.path().join(".warp.vars").exists());

        driver.update(&mut app, |driver, _| {
            Arc::make_mut(&mut driver.resolved_env_vars).insert(
                VARS_FILE_ENV.into(),
                root.path().join("missing/.warp.vars").into_os_string(),
            );
        });
        AgentDriver::initialize_setup_vars(&foreground, false)
            .await
            .unwrap();
        driver.read(&app, |driver, _| assert!(driver.setup_vars.is_none()));
        AgentDriver::read_setup_vars(&foreground, true, true)
            .await
            .unwrap();
    });
}

#[test]
fn standby_values_survive_assignment_and_metadata_is_written_without_rereading() {
    use warpui::App;

    use super::super::AgentDriverOptions;
    use super::super::terminal::TerminalDriver;
    use crate::test_util::terminal::{add_window_with_terminal, initialize_app_for_terminal_view};

    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        let root = tempfile::tempdir().unwrap();
        let mut vars = SetupVars::create(&root.path().join(".warp.vars"), HashMap::new()).unwrap();
        let worker_key = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
        assert!(std::env::var_os(worker_key).is_some());
        writeln!(
            open_vars_file(&vars.path).unwrap(),
            "CUSTOM_VALUE=from-standby\nRUN_VALUE=blocked\nSECRET_VALUE=blocked\n{worker_key}=setup-home"
        )
        .unwrap();
        vars.read();
        let runtime = HashMap::from([
            ("RUN_VALUE".into(), "assigned".into()),
            ("WARP_METADATA_NAME".into(), "assigned-metadata".into()),
            (
                "OZ_WORKSPACE_ROOT".into(),
                root.path().to_string_lossy().into_owned(),
            ),
        ]);
        vars.write_assignment_metadata(&runtime).unwrap();
        writeln!(open_vars_file(&vars.path).unwrap(), "CUSTOM_VALUE=too-late").unwrap();
        let terminal = add_window_with_terminal(&mut app, None);
        let driver = app.add_model(|ctx| {
            let terminal = TerminalDriver::create_from_existing_view(terminal, ctx);
            AgentDriver::new_for_test(root.path().to_owned(), terminal, ctx)
        });
        let (_, config) = super::super::split_run_options(AgentDriverOptions {
            working_dir: root.path().to_owned(),
            environment_variables: runtime.clone(),
            secrets: HashMap::from([(
                "SECRET_VALUE".into(),
                warp_managed_secrets::ManagedSecretValue::raw_value("managed"),
            )]),
            ..Default::default()
        })
        .unwrap();
        let mut mcp = runtime;

        driver.update(&mut app, |driver, ctx| {
            driver.setup_vars = Some(vars);
            driver.apply_run_configuration(config, ctx);
            driver.merge_assignment_setup_vars(&mut mcp);

            assert_eq!(
                driver.resolved_env_vars[OsStr::new("CUSTOM_VALUE")],
                "from-standby"
            );
            assert_eq!(
                driver.resolved_env_vars[OsStr::new("RUN_VALUE")],
                "assigned"
            );
            assert_eq!(
                driver.resolved_env_vars[OsStr::new("SECRET_VALUE")],
                "managed"
            );
            assert_eq!(mcp["CUSTOM_VALUE"], "from-standby");
            assert_eq!(mcp[worker_key], "setup-home");
            assert_eq!(
                driver.resolved_env_vars[OsStr::new(worker_key)],
                "setup-home"
            );
            assert_eq!(mcp["RUN_VALUE"], "assigned");
            assert!(!mcp.contains_key("SECRET_VALUE"));
            assert_eq!(mcp["WARP_METADATA_NAME"], "assigned-metadata");
            assert_eq!(
                PathBuf::from(&mcp[VARS_FILE_ENV]),
                root.path().join(".warp.vars")
            );
        });
        let contents = std::fs::read_to_string(root.path().join(".warp.vars")).unwrap();
        assert!(contents.contains("\nassigned-metadata\n"));
    });
}
