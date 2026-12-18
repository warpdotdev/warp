use super::*;

struct TestAssetProvider;

impl AssetProvider for TestAssetProvider {
    fn get(&self, path: &str) -> anyhow::Result<Cow<'_, [u8]>> {
        let content = match path {
            "bundled/bootstrap/bash.sh" => "#include hello_world",
            "bundled/bootstrap/fish.sh" => "# this is a comment\nthis_is_a_command",
            "bundled/bootstrap/zsh.sh" => {
                "asdf\n#include whitespace\n    prepended whitespace\n\n\n"
            }
            "bundled/bootstrap/pwsh.ps1" => {
                r#"# This is a comment
                Write-Output 'Testing some output'
                function test1 {
                    [Diagnostics.CodeAnalysis.SuppressMessageAttribute('PSAvoidUsingInvokeExpression', '', Justification = 'We actually need it')]
                    param([string]$command)
                    Invoke-Expression $command
                }"#
            }
            "hello_world" => "hello world!",
            "whitespace" => "no whitespace\n\n\n yes whitespace!",
            _ => anyhow::bail!("path not found in assets"),
        };
        Ok(Cow::Borrowed(content.as_bytes()))
    }
}

#[test]
fn test_include_directive() {
    assert_eq!(
        decode_script(&script_for_shell(ShellType::Bash, &TestAssetProvider)),
        "hello world!\n"
    );
}

#[test]
fn test_trims_comments() {
    assert_eq!(
        decode_script(&script_for_shell(ShellType::Fish, &TestAssetProvider)),
        "this_is_a_command\n"
    );
}

#[test]
fn test_trims_whitespace() {
    assert_eq!(
        decode_script(&script_for_shell(ShellType::Zsh, &TestAssetProvider)),
        "asdf\nno whitespace\n yes whitespace!\n prepended whitespace\n"
    );
}

#[test]
fn test_trims_powershell_specifics() {
    assert_eq!(
        decode_script(&script_for_shell(ShellType::PowerShell, &TestAssetProvider)),
        " Write-Output 'Testing some output'\n function test1 {\n param([string]$command)\n Invoke-Expression $command\n }\n"
    );
}

fn decode_script(bytes: &[u8]) -> &str {
    std::str::from_utf8(bytes).expect("should not fail to decode")
}

#[cfg(unix)]
fn bash_body_path() -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../app/assets/bundled/bootstrap/bash_body.sh")
}

#[cfg(unix)]
fn run_bash_body_snippet(
    snippet: &str,
    cwd: &std::path::Path,
    extra_env: &[(&str, &str)],
) -> String {
    let mut cmd = command::blocking::Command::new("/bin/bash");
    cmd.args(["--norc", "--noprofile", "-c", snippet, "_"])
        .arg(bash_body_path())
        .current_dir(cwd);
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let output = cmd.output().expect("failed to run /bin/bash");
    assert!(
        output.status.success(),
        "bash failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    String::from_utf8(output.stdout).expect("stdout should be valid utf-8")
}

#[cfg(unix)]
#[test]
fn test_bash_escape_json_special_chars() {
    let tmp = tempfile::tempdir().unwrap();
    let snippet = r#"
WARP_SESSION_ID=1
WARP_USING_WINDOWS_CON_PTY=false
WARP_IN_MSYS2=false
define_bashpreexec_functions() { :; }
source "$1" >/dev/null 2>&1
for tc in "" "simple" 'quote"here' 'back\slash' 'both\"here' 'amp&sand/slash$var' $'a\bb\tc\fd\re\nf' "utf8: café"; do
  printf '%s\n' "$(warp_escape_json "$tc")"
done
"#;
    let out = run_bash_body_snippet(snippet, tmp.path(), &[]);
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(
        lines,
        vec![
            "",
            "simple",
            r#"quote\"here"#,
            r#"back\\slash"#,
            r#"both\\\"here"#,
            "amp&sand/slash$var",
            r#"a\bb\tc\fd\re\nf"#,
            "utf8: café",
        ]
    );
}

#[cfg(unix)]
#[test]
fn test_bash_escape_ps1_and_hex_encode() {
    let tmp = tempfile::tempdir().unwrap();
    let snippet = r#"
WARP_SESSION_ID=1
WARP_USING_WINDOWS_CON_PTY=false
WARP_IN_MSYS2=false
define_bashpreexec_functions() { :; }
source "$1" >/dev/null 2>&1
printf '%s\n' "$(warp_escape_ps1 "")"
printf '%s\n' "$(warp_escape_ps1 $'a\nb')"
printf '%s\n' "$(warp_hex_encode_string "hi")"
long=$(printf 'a%.0s' {1..300})
printf '%s\n' "$(warp_hex_encode_string "$long")"
"#;
    let out = run_bash_body_snippet(snippet, tmp.path(), &[]);
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines[0], "20");
    assert_eq!(lines[1], "61206220");
    assert_eq!(lines[2], "6869");
    assert_eq!(lines[3], "61".repeat(300));
}

#[cfg(unix)]
#[test]
fn test_bash_precmd_skips_git_outside_repo_and_detects_repos() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir().unwrap();
    let nongit = tmp.path().join("nongit");
    std::fs::create_dir(&nongit).unwrap();

    // Put a sentinel `git` binary first on PATH to assert `warp_precmd` does not invoke it.
    let sentinel_bin = tmp.path().join("sentinel-bin");
    std::fs::create_dir(&sentinel_bin).unwrap();
    let marker = tmp.path().join("git-was-called");
    let sentinel_git = sentinel_bin.join("git");
    std::fs::write(
        &sentinel_git,
        format!("#!/bin/sh\ntouch '{}'\nexit 1\n", marker.display()),
    )
    .unwrap();
    std::fs::set_permissions(&sentinel_git, std::fs::Permissions::from_mode(0o755)).unwrap();

    let precmd_snippet = r#"
WARP_SESSION_ID=12345
WARP_USING_WINDOWS_CON_PTY=false
WARP_IN_MSYS2=false
WARP_HONOR_PS1=0
WARP_IS_LOCAL_SHELL_SESSION=1
WARP_PROMPT_NODE_VERSION_ENABLED=0
PS1='$ '
SAVED_PS1="$PS1"
define_bashpreexec_functions() { :; }
bind() { :; }
history() { :; }
source "$1" >/dev/null 2>&1
WARP_BOOTSTRAPPED=1
block_id=1
warp_precmd
"#;

    let path_with_sentinel = format!(
        "{}:{}",
        sentinel_bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let _ = run_bash_body_snippet(precmd_snippet, &nongit, &[("PATH", &path_with_sentinel)]);
    assert!(
        !marker.exists(),
        "warp_precmd should not invoke git outside a git repository"
    );

    // Create a real repo, a worktree (.git file), and a detached worktree to verify detection.
    let repo = tmp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    let run_git = |args: &[&str], dir: &std::path::Path| {
        let status = command::blocking::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .status()
            .expect("git command failed");
        assert!(status.success(), "git {args:?} failed");
    };
    run_git(&["init", "-q", "-b", "main"], &repo);
    run_git(&["commit", "-q", "--allow-empty", "-m", "init"], &repo);

    let wt = tmp.path().join("wt");
    run_git(
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "feat/wt",
            wt.to_str().unwrap(),
        ],
        &repo,
    );

    let decode_last_dcs = |raw: &str| -> String {
        let hex = raw
            .rsplit("\x1bP$d")
            .next()
            .and_then(|s| s.split("\x1b\\").next())
            .expect("expected DCS JSON payload");
        let bytes: Vec<u8> = (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
            .collect();
        String::from_utf8(bytes).unwrap()
    };

    let repo_json = decode_last_dcs(&run_bash_body_snippet(precmd_snippet, &repo, &[]));
    assert!(repo_json.contains(r#""git_branch": "main""#), "{repo_json}");
    assert!(repo_json.contains(r#""git_head": "main""#), "{repo_json}");

    let wt_json = decode_last_dcs(&run_bash_body_snippet(precmd_snippet, &wt, &[]));
    assert!(wt_json.contains(r#""git_branch": "feat/wt""#), "{wt_json}");
    assert!(wt_json.contains(r#""git_head": "feat/wt""#), "{wt_json}");
}
