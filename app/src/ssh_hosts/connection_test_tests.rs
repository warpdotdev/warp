use super::*;

fn host(hostname: &str) -> SshHost {
    SshHost {
        id: "id".to_string(),
        label: String::new(),
        hostname: hostname.to_string(),
        user: None,
        port: None,
        identity_file: None,
        proxy_jump: None,
        group: None,
        extra_args: None,
        password_saved: false,
        icon: None,
        icon_image: None,
    }
}

#[test]
fn saved_host_args_pass_options_unquoted() {
    let host = SshHost {
        user: Some("deploy".to_string()),
        port: Some(2222),
        identity_file: Some(r"C:\Users\Jane Doe\.ssh\id_rsa".to_string()),
        proxy_jump: Some("bastion".to_string()),
        ..host("10.0.0.5")
    };
    assert_eq!(
        saved_host_args(&host, false).unwrap(),
        [
            "-o",
            "BatchMode=yes",
            "-o",
            "ConnectTimeout=10",
            "-T",
            "-p",
            "2222",
            "-i",
            r"C:\Users\Jane Doe\.ssh\id_rsa",
            "-J",
            "bastion",
            "deploy@10.0.0.5",
            "exit",
        ]
    );
}

#[test]
fn saved_host_args_drop_forwards_and_session_flags() {
    let host = SshHost {
        extra_args: Some(
            "-L 8080:localhost:80 -R9000:localhost:9000 -N -f -tt -A -o 'ServerAliveInterval 30'"
                .to_string(),
        ),
        ..host("box")
    };
    let args = saved_host_args(&host, false).unwrap();
    assert_eq!(
        &args[5..],
        ["-A", "-o", "ServerAliveInterval 30", "box", "exit"]
    );
}

#[test]
fn password_tests_need_a_trusted_host_key_and_try_once() {
    let args = saved_host_args(&host("box"), true).unwrap();
    assert_eq!(
        args,
        [
            "-o",
            "BatchMode=no",
            "-o",
            "StrictHostKeyChecking=yes",
            "-o",
            "NumberOfPasswordPrompts=1",
            "-o",
            "ConnectTimeout=10",
            "-T",
            "box",
            "exit",
        ]
    );
}

#[test]
fn saved_host_args_reject_unbalanced_quotes() {
    let host = SshHost {
        extra_args: Some("-o 'Unclosed".to_string()),
        ..host("box")
    };
    assert!(saved_host_args(&host, false).is_err());
}

#[test]
fn config_host_args_use_the_alias() {
    assert_eq!(
        &config_host_args("web")[5..],
        ["web".to_string(), "exit".to_string()]
    );
}

#[test]
fn any_remote_exit_status_means_connected() {
    assert_eq!(interpret(Some(0), "", false), TestOutcome::Connected);
    // GitHub-style servers log in but refuse a shell.
    assert_eq!(
        interpret(Some(1), "Hi! You've successfully authenticated", false),
        TestOutcome::Connected
    );
}

#[test]
fn password_servers_are_reachable_without_a_password() {
    let stderr = "user@box: Permission denied (publickey,password).\r\n";
    assert!(matches!(
        interpret(Some(255), stderr, false),
        TestOutcome::Reachable(message) if message.contains("enter one")
    ));
}

#[test]
fn a_rejected_password_fails() {
    let stderr = "user@box: Permission denied (publickey,password).\r\n";
    assert!(matches!(
        interpret(Some(255), stderr, true),
        TestOutcome::Failed(message) if message.contains("rejected")
    ));
}

#[test]
fn key_only_rejection_fails() {
    assert!(matches!(
        interpret(Some(255), "git@box: Permission denied (publickey).", false),
        TestOutcome::Failed(_)
    ));
}

#[test]
fn unknown_host_key_is_reachable_but_changed_key_fails() {
    assert!(matches!(
        interpret(Some(255), "Host key verification failed.", false),
        TestOutcome::Reachable(_)
    ));
    let changed =
        "@ WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED! @\nHost key verification failed.";
    assert!(matches!(
        interpret(Some(255), changed, false),
        TestOutcome::Failed(message) if message.contains("changed")
    ));
}

#[test]
fn network_errors_are_explained() {
    let cases = [
        (
            "ssh: Could not resolve hostname nope: No such host is known.",
            "Couldn't find",
        ),
        (
            "ssh: connect to host box port 22: Connection refused",
            "refused",
        ),
        (
            "ssh: connect to host box port 22: Connection timed out",
            "Timed out",
        ),
    ];
    for (stderr, expected) in cases {
        assert!(matches!(
            interpret(Some(255), stderr, false),
            TestOutcome::Failed(message) if message.contains(expected)
        ));
    }
}

#[test]
fn unknown_errors_show_the_last_line() {
    assert_eq!(
        interpret(
            Some(255),
            "debug\nkex_exchange_identification: read: reset\n\n",
            false
        ),
        TestOutcome::Failed("kex_exchange_identification: read: reset".to_string())
    );
    assert_eq!(
        interpret(None, "", false),
        TestOutcome::Failed("ssh exited with an error.".to_string())
    );
}
