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
fn ssh_command_for_bare_host() {
    assert_eq!(host("example.com").ssh_command(), "ssh example.com");
}

#[test]
fn ssh_command_includes_all_options() {
    let host = SshHost {
        user: Some("deploy".to_string()),
        port: Some(2222),
        identity_file: Some("~/.ssh/id_ed25519".to_string()),
        proxy_jump: Some("bastion.example.com".to_string()),
        extra_args: Some("-L 8080:localhost:80".to_string()),
        ..host("10.0.0.5")
    };
    assert_eq!(
        host.ssh_command(),
        "ssh -p 2222 -i '~/.ssh/id_ed25519' -J bastion.example.com -L 8080:localhost:80 deploy@10.0.0.5"
    );
}

#[test]
fn ssh_command_omits_default_port() {
    let host = SshHost {
        port: Some(22),
        ..host("example.com")
    };
    assert_eq!(host.ssh_command(), "ssh example.com");
    assert_eq!(host.summary(), "example.com");
}

#[test]
fn ssh_command_quotes_windows_paths_and_jump_lists() {
    let host = SshHost {
        identity_file: Some(r"C:\Users\Jane Doe\.ssh\id_rsa".to_string()),
        proxy_jump: Some("hop1,hop2".to_string()),
        ..host("example.com")
    };
    assert_eq!(
        host.ssh_command(),
        r"ssh -i 'C:\Users\Jane Doe\.ssh\id_rsa' -J 'hop1,hop2' example.com"
    );
}

#[test]
fn summary_and_display_name() {
    let mut host = SshHost {
        user: Some("root".to_string()),
        port: Some(2200),
        ..host("db.internal")
    };
    assert_eq!(host.summary(), "root@db.internal:2200");
    assert_eq!(host.display_name(), "db.internal");
    host.label = "Database".to_string();
    assert_eq!(host.display_name(), "Database");
}

#[test]
fn matches_query_checks_label_host_user_and_group() {
    let host = SshHost {
        label: "Prod Web".to_string(),
        user: Some("ubuntu".to_string()),
        group: Some("Work".to_string()),
        ..host("web-1.example.com")
    };
    assert!(host.matches_query("prod"));
    assert!(host.matches_query("web-1"));
    assert!(host.matches_query("ubuntu"));
    assert!(host.matches_query("work"));
    assert!(!host.matches_query("staging"));
}

#[test]
fn validate_trims_and_drops_empty_fields() {
    let draft = SshHostDraft {
        label: "  Box ".to_string(),
        hostname: " box.local ".to_string(),
        user: " ".to_string(),
        port: "2222".to_string(),
        ..Default::default()
    };
    let host = draft.validate("abc".to_string()).unwrap();
    assert_eq!(host.id, "abc");
    assert_eq!(host.label, "Box");
    assert_eq!(host.hostname, "box.local");
    assert_eq!(host.user, None);
    assert_eq!(host.port, Some(2222));
    assert_eq!(host.identity_file, None);
}

#[test]
fn validate_rejects_bad_input() {
    let cases = [
        SshHostDraft::default(),
        SshHostDraft {
            hostname: "two words".to_string(),
            ..Default::default()
        },
        SshHostDraft {
            hostname: "-oProxyCommand=evil".to_string(),
            ..Default::default()
        },
        SshHostDraft {
            hostname: "host".to_string(),
            port: "70000".to_string(),
            ..Default::default()
        },
        SshHostDraft {
            hostname: "host".to_string(),
            port: "0".to_string(),
            ..Default::default()
        },
        SshHostDraft {
            hostname: "host".to_string(),
            user: "me@host".to_string(),
            ..Default::default()
        },
        SshHostDraft {
            hostname: "host".to_string(),
            identity_file: "it's/key".to_string(),
            ..Default::default()
        },
        SshHostDraft {
            hostname: "host".to_string(),
            password: "line\nbreak".to_string(),
            ..Default::default()
        },
    ];
    for draft in cases {
        assert!(draft.validate("id".to_string()).is_err(), "{draft:?}");
    }
}

#[test]
fn draft_round_trips_through_host() {
    let full = SshHost {
        label: "Label".to_string(),
        user: Some("me".to_string()),
        port: Some(2022),
        identity_file: Some("~/.ssh/key".to_string()),
        proxy_jump: Some("jump".to_string()),
        group: Some("Group".to_string()),
        extra_args: Some("-A".to_string()),
        icon: Some(HostIcon::Ubuntu),
        ..host("host")
    };
    let draft = SshHostDraft::from(&full);
    assert_eq!(draft.validate("id".to_string()).unwrap(), full);

    let with_image = SshHost {
        icon_image: Some(r"C:\pics\box.png".to_string()),
        ..host("host")
    };
    let draft = SshHostDraft::from(&with_image);
    assert_eq!(draft.validate("id".to_string()).unwrap(), with_image);
}

#[test]
fn avatar_prefers_the_image_and_defaults_to_the_server_icon() {
    assert_eq!(host("host").chosen_avatar(), None);
    assert_eq!(host("host").avatar(), HostAvatar::Icon(HostIcon::Server));

    let both = SshHost {
        icon: Some(HostIcon::Docker),
        icon_image: Some("/pics/box.png".to_string()),
        ..host("host")
    };
    assert_eq!(
        both.avatar(),
        HostAvatar::Image("/pics/box.png".to_string())
    );
}

#[test]
fn icon_is_stored_by_name_and_unknown_names_are_ignored() {
    let with_icon = SshHost {
        icon: Some(HostIcon::Warning),
        ..host("example.com")
    };
    let file = toml::to_string(&with_icon).unwrap();
    assert!(file.contains("icon = \"warning\""), "{file}");
    assert_eq!(toml::from_str::<SshHost>(&file).unwrap(), with_icon);

    let file = "id = \"id\"\nhostname = \"example.com\"\nicon = \"no-such-icon\"\n";
    assert_eq!(
        toml::from_str::<SshHost>(file).unwrap(),
        host("example.com")
    );

    let file = toml::to_string(&host("example.com")).unwrap();
    assert!(!file.contains("icon"), "{file}");
}

#[test]
fn password_saved_is_only_written_when_set() {
    let file = toml::to_string(&host("example.com")).unwrap();
    assert!(!file.contains("password"), "{file}");

    let saved = SshHost {
        password_saved: true,
        ..host("example.com")
    };
    let file = toml::to_string(&saved).unwrap();
    assert!(file.contains("password_saved = true"), "{file}");
    assert_eq!(toml::from_str::<SshHost>(&file).unwrap(), saved);
}

#[test]
fn draft_debug_hides_the_password() {
    let draft = SshHostDraft {
        hostname: "host".to_string(),
        password: "hunter2".to_string(),
        ..Default::default()
    };
    assert!(!format!("{draft:?}").contains("hunter2"));
}
