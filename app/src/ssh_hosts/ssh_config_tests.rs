use super::*;

#[test]
fn parses_concrete_hosts_and_skips_patterns() {
    let hosts = parse_hosts(
        r#"
# Global defaults
Host *
    User nobody
    ServerAliveInterval 30

Host web web-alias *.internal !blocked
    HostName 10.0.0.5
    User deploy
    Port 2222
    IdentityFile ~/.ssh/web_key

Host bastion
    HostName=bastion.example.com
    ProxyJump "jump host"

Match host db
    User ignored
"#,
    );
    assert_eq!(
        hosts,
        vec![
            SshConfigHost {
                alias: "web".to_string(),
                hostname: Some("10.0.0.5".to_string()),
                user: Some("deploy".to_string()),
                port: Some(2222),
                identity_file: Some("~/.ssh/web_key".to_string()),
                proxy_jump: None,
            },
            SshConfigHost {
                alias: "web-alias".to_string(),
                hostname: Some("10.0.0.5".to_string()),
                user: Some("deploy".to_string()),
                port: Some(2222),
                identity_file: Some("~/.ssh/web_key".to_string()),
                proxy_jump: None,
            },
            SshConfigHost {
                alias: "bastion".to_string(),
                hostname: Some("bastion.example.com".to_string()),
                proxy_jump: Some("jump host".to_string()),
                ..Default::default()
            },
        ]
    );
}

#[test]
fn first_value_wins_across_repeated_blocks() {
    let hosts =
        parse_hosts("Host box\n  HostName first\nHost box\n  HostName second\n  User later\n");
    assert_eq!(hosts.len(), 1);
    assert_eq!(hosts[0].hostname.as_deref(), Some("first"));
    assert_eq!(hosts[0].user.as_deref(), Some("later"));
}

#[test]
fn keywords_are_case_insensitive() {
    let hosts = parse_hosts("HOST box\n\tHOSTNAME box.local\n\tuser me\n");
    assert_eq!(hosts[0].hostname.as_deref(), Some("box.local"));
    assert_eq!(hosts[0].user.as_deref(), Some("me"));
}

#[test]
fn summary_and_command() {
    let host = SshConfigHost {
        alias: "web".to_string(),
        hostname: Some("10.0.0.5".to_string()),
        user: Some("deploy".to_string()),
        port: Some(2222),
        ..Default::default()
    };
    assert_eq!(host.summary().as_deref(), Some("deploy@10.0.0.5:2222"));
    assert_eq!(host.ssh_command(), "ssh web");

    let bare = SshConfigHost {
        alias: "bare".to_string(),
        ..Default::default()
    };
    assert_eq!(bare.summary(), None);
}

#[test]
fn follows_includes_with_globs() {
    let dir = tempfile::tempdir().unwrap();
    let config_d = dir.path().join("config.d");
    std::fs::create_dir(&config_d).unwrap();
    std::fs::write(
        config_d.join("b.conf"),
        "Host from-b\n  HostName b.example.com\n",
    )
    .unwrap();
    std::fs::write(config_d.join("a.conf"), "Host from-a\n").unwrap();
    std::fs::write(dir.path().join("extra"), "Host from-extra\n").unwrap();
    let config = dir.path().join("config");
    std::fs::write(
        &config,
        "Include config.d/*.conf\nInclude extra\nHost main\n  HostName main.example.com\n",
    )
    .unwrap();

    let aliases: Vec<String> = discover_hosts(&config)
        .into_iter()
        .map(|host| host.alias)
        .collect();
    assert_eq!(aliases, vec!["from-a", "from-b", "from-extra", "main"]);
}

#[test]
fn include_cycles_terminate() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config");
    std::fs::write(&config, "Include config\nHost only\n").unwrap();
    let aliases: Vec<String> = discover_hosts(&config)
        .into_iter()
        .map(|host| host.alias)
        .collect();
    assert_eq!(aliases, vec!["only"]);
}

#[test]
fn missing_file_yields_no_hosts() {
    let dir = tempfile::tempdir().unwrap();
    assert!(discover_hosts(&dir.path().join("does-not-exist")).is_empty());
}
