use super::*;

#[test]
fn vars_file_uses_workspace_root_instead_of_a_repository_directory() {
    let root = tempfile::tempdir().unwrap();
    let repository = root.path().join("repo");

    assert_eq!(
        file_path(
            &repository,
            &HashMap::from([(
                OsString::from("OZ_WORKSPACE_ROOT"),
                root.path().as_os_str().to_owned(),
            )]),
        ),
        root.path().join(".warp.vars")
    );
    assert_eq!(
        file_path(
            &repository,
            &HashMap::from([(OsString::from("OZ_WORKSPACE_ROOT"), OsString::new())]),
        ),
        repository.join(".warp.vars")
    );
}

#[test]
#[cfg(windows)]
fn windows_runtime_path_replaces_case_variant_before_file_prepend() {
    let mut environment = HashMap::from([
        (OsString::from("Path"), OsString::from("C:\\system")),
        (OsString::from("Run_Value"), OsString::from("process")),
    ]);
    extend_environment(
        &mut environment,
        [
            (OsString::from("PATH"), OsString::from("C:\\runtime")),
            (OsString::from("RUN_VALUE"), OsString::from("runtime")),
        ],
    );
    let protected = environment.clone();
    let values = parse("PATH=C:\\tools\nrun_value=file\n", &HashMap::new());

    merge(&values, &protected, &mut environment);

    assert_eq!(
        environment,
        HashMap::from([
            (
                OsString::from("PATH"),
                OsString::from("C:\\tools;C:\\runtime")
            ),
            (OsString::from("RUN_VALUE"), OsString::from("runtime")),
        ])
    );
}

#[test]
#[cfg(windows)]
fn windows_keys_use_last_write_and_paths_deduplicate_without_case() {
    let values = parse(
        "Value=old\nVALUE=last\nPath=C:\\Tools;C:\\WINDOWS\nPATH=C:\\Tools;C:\\Windows\n",
        &HashMap::new(),
    );
    let mut environment = HashMap::from([(
        OsString::from("Path"),
        OsString::from("C:\\windows;C:\\System"),
    )]);

    merge(&values, &HashMap::new(), &mut environment);

    assert_eq!(environment[OsStr::new("VALUE")], "last");
    assert_eq!(
        environment[OsStr::new("Path")],
        "C:\\Tools;C:\\Windows;C:\\System"
    );
}

#[test]
fn parses_literal_assignments_with_bom_and_last_write_wins() {
    let values = parse(
        "\u{feff}# ignored\r\n\r\nFOO=old\r\nFOO=  \"$(cmd)\" `cmd`; '$HOME'=x  \r\n_EMPTY=\r\n",
        &HashMap::new(),
    );

    assert_eq!(
        values,
        HashMap::from([
            ("FOO".into(), "  \"$(cmd)\" `cmd`; '$HOME'=x  ".into()),
            ("_EMPTY".into(), String::new()),
        ])
    );
}

#[test]
fn first_separator_determines_the_entry_format() {
    let values = parse(
        "ASSIGNMENT=a<<b\nHEREDOC<<END=marker\nbody\nEND=marker\n",
        &HashMap::new(),
    );

    assert_eq!(
        values,
        HashMap::from([
            ("ASSIGNMENT".into(), "a<<b".into()),
            ("HEREDOC".into(), "body".into()),
        ])
    );
}

#[test]
#[cfg(windows)]
fn cold_powershell_assignments_preserve_unicode_and_literal_metacharacters() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join(".warp.vars");
    std::fs::write(
        &path,
        "\u{feff}VALUE=’$(exit 41); ‘`exit 42` \"quoted\" = literal\r\n",
    )
    .unwrap();
    let values = parse(&std::fs::read_to_string(path).unwrap(), &HashMap::new())
        .into_iter()
        .map(|(key, value)| (key.into(), value.into()))
        .collect();
    let (file, command) = private_assignment_script(&values, ShellType::PowerShell).unwrap();
    let output = command::blocking::Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command"])
        .arg(format!(
            "$ErrorActionPreference='Stop'; $env:EXISTING='kept'; {command}; [Console]::OutputEncoding=[System.Text.Encoding]::UTF8; [Console]::Write($env:VALUE + \"`n\" + $env:EXISTING)"
        ))
        .output()
        .unwrap();
    drop(file);

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "’$(exit 41); ‘`exit 42` \"quoted\" = literal\nkept"
    );
}

#[test]
fn heredocs_preserve_blank_lines_and_comment_contents() {
    let values = parse(
        "TEXT<<END\r\nfirst=one\r\n\r\n# literal\r\n'$(cmd)'; `cmd`\r\nEND\r\nEMPTY<<END\nEND\nAFTER=ok\n",
        &HashMap::new(),
    );

    assert_eq!(
        values,
        HashMap::from([
            (
                "TEXT".into(),
                "first=one\n\n# literal\n'$(cmd)'; `cmd`".into()
            ),
            ("EMPTY".into(), String::new()),
            ("AFTER".into(), "ok".into()),
        ])
    );
}

#[test]
fn rejects_malformed_and_reserved_entries_without_losing_valid_entries() {
    let values = parse(
        "1BAD=value\nBAD-KEY=value\n=empty\nno assignment\nNULL=a\0b\n\
         WARP_API_KEY=blocked\nOZ_RUN_ID=blocked\nWARP_METADATA_NAME=forged\n\
         WARP_OTHER<<END\ninert\nEND\nGOOD=value\nUNFINISHED<<END\nunterminated\n",
        &HashMap::new(),
    );

    assert_eq!(values, HashMap::from([("GOOD".into(), "value".into())]));
}

#[test]
fn merging_preserves_runtime_and_secret_values() {
    let protected = HashMap::from([
        (OsString::from("RUN_VALUE"), OsString::from("runtime")),
        (OsString::from("SECRET_VALUE"), OsString::from("secret")),
    ]);
    let values = HashMap::from([
        ("RUN_VALUE".into(), "file".into()),
        ("SECRET_VALUE".into(), "file".into()),
        ("CUSTOM_VALUE".into(), "file".into()),
    ]);
    let mut environment = protected.clone();

    let applied = merge(&values, &protected, &mut environment);

    assert_eq!(
        applied,
        HashMap::from([(OsString::from("CUSTOM_VALUE"), OsString::from("file"))])
    );
    assert_eq!(environment[OsStr::new("RUN_VALUE")], "runtime");
    assert_eq!(environment[OsStr::new("SECRET_VALUE")], "secret");
}

#[test]
fn path_entries_prepend_and_deduplicate_without_dropping_existing_paths() {
    let file_path = std::env::join_paths(["tools", "shared", "tools"]).unwrap();
    let existing = std::env::join_paths(["system", "shared"]).unwrap();
    let values = HashMap::from([("PATH".into(), file_path.into_string().unwrap())]);
    let mut environment = HashMap::from([(OsString::from("PATH"), existing)]);
    let protected = environment.clone();

    merge(&values, &protected, &mut environment);

    assert_eq!(
        std::env::split_paths(&environment[OsStr::new("PATH")]).collect::<Vec<_>>(),
        [
            PathBuf::from("tools"),
            PathBuf::from("shared"),
            PathBuf::from("system")
        ]
    );
}

#[test]
fn metadata_is_available_before_setup_and_user_entries_remain_untrusted() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join(".warp.vars"), "STALE_VALUE=untrusted\n").unwrap();
    let mut vars = SetupVars::create(
        &root.path().join(".warp.vars"),
        HashMap::from([("WARP_METADATA_NAME".into(), "first\nsecond".into())]),
    )
    .unwrap();
    let contents = std::fs::read_to_string(&vars.path).unwrap();
    assert!(contents.contains("WARP_METADATA_NAME<<"));
    assert!(contents.contains("\nfirst\nsecond\n"));
    writeln!(
        open_vars_file(&vars.path).unwrap(),
        "FOO=setup\nWARP_METADATA_NAME=forged"
    )
    .unwrap();

    vars.read();

    assert_eq!(vars.values, HashMap::from([("FOO".into(), "setup".into())]));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            std::fs::metadata(&vars.path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}

#[test]
#[cfg(unix)]
fn recreating_vars_file_does_not_modify_link_targets() {
    use std::os::unix::fs::symlink;

    let root = tempfile::tempdir().unwrap();
    let path = root.path().join(".warp.vars");
    let target = root.path().join("target");
    std::fs::write(&target, "untouched").unwrap();
    symlink(&target, &path).unwrap();

    SetupVars::create(&path, HashMap::new()).unwrap();
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "untouched");
    assert!(!std::fs::symlink_metadata(&path).unwrap().is_symlink());

    std::fs::remove_file(&path).unwrap();
    std::fs::hard_link(&target, &path).unwrap();
    SetupVars::create(&path, HashMap::new()).unwrap();
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "untouched");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "");
}

#[test]
fn assignment_scripts_quote_metacharacters_for_each_shell() {
    let values = HashMap::from([(
        OsString::from("VALUE"),
        OsString::from("$(cmd) `cmd` \"double\" 'single'; \\\nnext"),
    )]);

    assert_eq!(
        assignment_script(&values, ShellType::Bash),
        "export VALUE='$(cmd) `cmd` \"double\" '\\''single'\\''; \\\nnext'\n"
    );
    assert_eq!(
        assignment_script(&values, ShellType::Zsh),
        "export VALUE='$(cmd) `cmd` \"double\" '\\''single'\\''; \\\nnext'\n"
    );
    assert_eq!(
        assignment_script(&values, ShellType::Fish),
        "set -gx VALUE '$(cmd) `cmd` \"double\" \\'single\\'; \\\\\nnext'\n"
    );
}

#[test]
#[cfg(unix)]
fn cold_assignment_script_preserves_literal_values_in_the_existing_shell() {
    let values = HashMap::from([(
        OsString::from("VALUE"),
        OsString::from("$(exit 41) `exit 42` \"double\" 'single'; \\\nnext"),
    )]);
    let (file, command) = private_assignment_script(&values, ShellType::Bash).unwrap();
    assert!(!command.contains("exit"));
    let output = command::blocking::Command::new("bash")
        .args(["--noprofile", "--norc", "-c"])
        .arg(format!(
            "export EXISTING=kept; {command}; printf '%s\\n%s' \"$VALUE\" \"$EXISTING\""
        ))
        .output()
        .unwrap();
    drop(file);

    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "$(exit 41) `exit 42` \"double\" 'single'; \\\nnext\nkept"
    );
}
