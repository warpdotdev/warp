use std::path::PathBuf;

use warp_terminal::model::ansi::dcs_hooks::InitShellValue;

use super::*;
use crate::terminal::ShellLaunchData;
use crate::terminal::model::terminal_model::SubshellInitializationInfo;

fn test_session_info(
    shell_type: ShellType,
    session_type: BootstrapSessionType,
    launch_data: Option<ShellLaunchData>,
    subshell_command: Option<&str>,
) -> SessionInfo {
    let subshell_info = subshell_command.map(|cmd| SubshellInitializationInfo {
        spawning_command: cmd.to_owned(),
        was_triggered_by_rc_file_snippet: false,
        env_var_collection_name: None,
        ssh_connection_info: None,
    });
    let mut info = SessionInfo::create_pending(
        shell_type,
        InitShellValue {
            session_id: SessionId::from(1),
            shell: "bash".to_owned(),
            is_subshell: subshell_command.is_some(),
            user: "user".to_owned(),
            hostname: "localhost".to_owned(),
            wsl_name: None,
        },
        subshell_info,
        launch_data,
        None,
        None,
    );
    info.session_type = session_type;
    info
}

#[test]
fn local_bash_uses_rc_file_bootstrap() {
    let info = test_session_info(
        ShellType::Bash,
        BootstrapSessionType::Local,
        Some(ShellLaunchData::Executable {
            executable_path: PathBuf::from("/opt/homebrew/bin/bash"),
            shell_type: ShellType::Bash,
        }),
        None,
    );
    assert!(should_use_rc_file_bootstrap_method(ShellType::Bash, &info));
}

#[test]
fn remote_bash_does_not_use_rc_file_bootstrap() {
    let info = test_session_info(
        ShellType::Bash,
        BootstrapSessionType::WarpifiedRemote,
        None,
        None,
    );
    assert!(!should_use_rc_file_bootstrap_method(ShellType::Bash, &info));
}

#[test]
fn container_and_docker_sandbox_bash_do_not_use_rc_file_bootstrap() {
    let docker_exec = test_session_info(
        ShellType::Bash,
        BootstrapSessionType::Local,
        None,
        Some("docker exec -it mycontainer bash"),
    );
    assert!(!should_use_rc_file_bootstrap_method(
        ShellType::Bash,
        &docker_exec
    ));

    let docker_sandbox = test_session_info(
        ShellType::Bash,
        BootstrapSessionType::Local,
        Some(ShellLaunchData::DockerSandbox {
            sbx_path: PathBuf::from("/usr/local/bin/sbx"),
            base_image: None,
        }),
        None,
    );
    assert!(!should_use_rc_file_bootstrap_method(
        ShellType::Bash,
        &docker_sandbox
    ));
}
