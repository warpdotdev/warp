use std::fs;

use super::*;

fn parse(contents: &str) -> Vec<SshHost> {
    parse_config(contents, &mut |_| Vec::new())
}

fn host(alias: &str, hostname: Option<&str>, user: Option<&str>, port: Option<u16>) -> SshHost {
    SshHost {
        alias: alias.to_string(),
        hostname: hostname.map(str::to_string),
        user: user.map(str::to_string),
        port,
    }
}

#[test]
fn parses_basic_host_blocks() {
    let hosts = parse(
        "Host web\n  HostName 10.0.0.5\n  User ubuntu\n  Port 2222\n\nHost db\n  HostName db.internal\n",
    );
    assert_eq!(
        hosts,
        vec![
            host("web", Some("10.0.0.5"), Some("ubuntu"), Some(2222)),
            host("db", Some("db.internal"), None, None),
        ]
    );
}

#[test]
fn keywords_are_case_insensitive_and_accept_equals() {
    let hosts = parse("HOST web\nhostname=10.0.0.5\nUSER = root\nport= 22\n");
    assert_eq!(
        hosts,
        vec![host("web", Some("10.0.0.5"), Some("root"), Some(22))]
    );
}

#[test]
fn skips_comments_and_wildcard_patterns() {
    let hosts = parse(
        "# global defaults\nHost *\n  User everyone\nHost !bastion *.corp web?\n  User nobody\nHost real\n",
    );
    assert_eq!(hosts, vec![host("real", None, None, None)]);
}

#[test]
fn applies_options_to_every_alias_in_a_block() {
    let hosts = parse("Host a b\n  HostName shared.example.com\n");
    assert_eq!(
        hosts,
        vec![
            host("a", Some("shared.example.com"), None, None),
            host("b", Some("shared.example.com"), None, None),
        ]
    );
}

#[test]
fn match_block_ends_the_previous_host_block() {
    let hosts = parse("Host web\n  User alice\nMatch user bob\n  HostName ignored\n");
    assert_eq!(hosts, vec![host("web", None, Some("alice"), None)]);
}

#[test]
fn first_value_wins_and_repeated_aliases_merge() {
    let hosts = parse(
        "Host web\n  User first\n  User second\nHost web\n  HostName later.example.com\n  User third\n",
    );
    assert_eq!(
        hosts,
        vec![host("web", Some("later.example.com"), Some("first"), None)]
    );
}

#[test]
fn handles_quoted_arguments() {
    let hosts = parse("Host \"my server\" other\n  User \"svc account\"\n");
    assert_eq!(
        hosts,
        vec![
            host("my server", None, Some("svc account"), None),
            host("other", None, Some("svc account"), None),
        ]
    );
}

#[test]
fn ignores_invalid_ports() {
    let hosts = parse("Host web\n  Port not-a-number\n");
    assert_eq!(hosts, vec![host("web", None, None, None)]);
}

#[test]
fn follows_includes_in_place() {
    let hosts = parse_config(
        "Host first\nInclude extra.conf\nHost last\n",
        &mut |pattern| {
            assert_eq!(pattern, "extra.conf");
            vec!["Host included\n  User inc\n".to_string()]
        },
    );
    assert_eq!(
        hosts,
        vec![
            host("first", None, None, None),
            host("included", None, Some("inc"), None),
            host("last", None, None, None),
        ]
    );
}

#[test]
fn stops_recursive_includes() {
    let mut calls = 0;
    let hosts = parse_config("Host loop\nInclude config\n", &mut |_| {
        calls += 1;
        vec!["Host loop\nInclude config\n".to_string()]
    });
    assert_eq!(hosts, vec![host("loop", None, None, None)]);
    assert_eq!(calls, MAX_INCLUDE_DEPTH);
}

#[test]
fn connection_summary_formats_known_parts() {
    assert_eq!(host("web", None, None, None).connection_summary(), None);
    assert_eq!(
        host("web", Some("10.0.0.5"), Some("ubuntu"), Some(2222)).connection_summary(),
        Some("ubuntu@10.0.0.5:2222".to_string())
    );
    assert_eq!(
        host("web", None, Some("root"), None).connection_summary(),
        Some("root@web".to_string())
    );
}

#[test]
fn ssh_command_quotes_unsafe_aliases() {
    assert_eq!(host("web-1", None, None, None).ssh_command(), "ssh web-1");
    assert_eq!(
        host("my server", None, None, None).ssh_command(),
        "ssh 'my server'"
    );
}

#[test]
fn load_hosts_reads_config_and_globbed_includes() {
    let ssh_dir = tempfile::tempdir().unwrap();
    let conf_d = ssh_dir.path().join("conf.d");
    fs::create_dir(&conf_d).unwrap();
    fs::write(conf_d.join("b.conf"), "Host from-b\n").unwrap();
    fs::write(conf_d.join("a.conf"), "Host from-a\n").unwrap();
    fs::write(conf_d.join("ignored.txt"), "Host ignored\n").unwrap();
    fs::write(
        ssh_dir.path().join("config"),
        "Include conf.d/*.conf\nHost main\n  HostName main.example.com\n",
    )
    .unwrap();

    let aliases: Vec<String> = load_hosts(ssh_dir.path())
        .into_iter()
        .map(|h| h.alias)
        .collect();
    assert_eq!(aliases, vec!["from-a", "from-b", "main"]);
}

#[test]
fn load_hosts_without_config_is_empty() {
    let ssh_dir = tempfile::tempdir().unwrap();
    assert!(load_hosts(ssh_dir.path()).is_empty());
}
