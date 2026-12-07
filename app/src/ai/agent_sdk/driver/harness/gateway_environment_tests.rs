use command::blocking::Command;

use super::*;

#[cfg(unix)]
#[test]
fn launcher_hides_credentials_from_xtrace_and_deletes_file_before_exec() {
    use std::os::unix::fs::PermissionsExt as _;

    let value = "clé with '\n`$() ; echo leaked\n";
    let env = HashMap::from([(OsString::from("GATEWAY_TEST_KEY"), OsString::from(value))]);
    let launcher = GatewayEnvironment::new(
        &env,
        "sh -c 'test ! -e \"$1\" && printf \"%s\" \"$GATEWAY_TEST_KEY\"' sh \"$0\"",
        ShellFamily::Posix,
    )
    .unwrap();
    assert_eq!(
        launcher
            .file
            .as_file()
            .metadata()
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    let command = launcher.command(ShellFamily::Posix);
    assert!(!command.contains(value));
    let output = Command::new("bash")
        .args([
            "-xc",
            &format!("{command}; test \"$GATEWAY_TEST_KEY\" = parent"),
        ])
        .env("GATEWAY_TEST_KEY", "parent")
        .output()
        .unwrap();
    assert!(output.status.success(), "{:?}", output);
    assert_eq!(String::from_utf8(output.stdout).unwrap(), value);
    let trace = String::from_utf8(output.stderr).unwrap();
    assert!(!trace.contains(value));
    assert!(!trace.contains("export GATEWAY_TEST_KEY"));
    assert!(!launcher.file.path().exists());
}

#[test]
fn unlaunched_gateway_file_is_removed_on_drop() {
    let launcher = GatewayEnvironment::new(
        &HashMap::from([("KEY".into(), "secret".into())]),
        "bridge",
        ShellFamily::Posix,
    )
    .unwrap();
    let path = launcher.file.path().to_owned();
    assert!(path.exists());
    drop(launcher);
    assert!(!path.exists());
}

#[cfg(windows)]
#[test]
fn powershell_launcher_scopes_credentials_and_preserves_exit_status() {
    let root = tempfile::tempdir().unwrap();
    let output_file = root.path().join("received.txt");
    let output_path = output_file.display().to_string().replace('\'', "''");
    let value = "clé'\n$(Write-Output leaked)";
    let launcher = GatewayEnvironment::new(
        &HashMap::from([("GATEWAY_TEST_KEY".into(), value.into())]),
        &format!("[System.IO.File]::WriteAllText('{output_path}', $env:GATEWAY_TEST_KEY)\n& $env:ComSpec /c exit 7"),
        ShellFamily::PowerShell,
    ).unwrap();
    let path = launcher.file.path().to_owned();
    let command = launcher.command(ShellFamily::PowerShell);
    let output = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command",
            &format!("Set-PSDebug -Trace 1\n{command}\nif ($LASTEXITCODE -ne 7) {{ exit 40 }}\nif ($env:GATEWAY_TEST_KEY -ne 'parent') {{ exit 41 }}\nexit 0")])
        .env("GATEWAY_TEST_KEY", "parent")
        .output()
        .unwrap();
    assert!(output.status.success(), "{:?}", output);
    assert_eq!(std::fs::read_to_string(output_file).unwrap(), value);
    assert!(!String::from_utf8_lossy(&output.stdout).contains(value));
    assert!(!String::from_utf8_lossy(&output.stderr).contains(value));
    assert!(!path.exists());
}

#[test]
fn invalid_environment_is_rejected_without_echoing_values() {
    for (name, value) in [("INVALID;NAME", "secret"), ("KEY", "secret\0value")] {
        let result = GatewayEnvironment::new(
            &HashMap::from([(name.into(), value.into())]),
            "bridge",
            ShellFamily::Posix,
        );
        let error = result.err().unwrap().to_string();
        assert!(!error.contains("secret"));
    }
}
