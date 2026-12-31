//! Checks whether a host can be reached and logged in to, by running the user's own `ssh`. The
//! test never prompts and never changes `known_hosts`. Given a password grant, it logs in with it
//! through [`super::askpass`].

use std::ffi::OsString;

use super::host::SshHost;

/// `ssh` exits with this status when it fails itself; any other status comes from the remote
/// command, which means the login worked.
const SSH_ERROR_EXIT_CODE: i32 = 255;
/// Per connection attempt, so a jump host gets its own allowance.
const CONNECT_TIMEOUT_SECS: u32 = 10;
#[cfg(not(target_family = "wasm"))]
const OVERALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Options that would make the test hang, fork or open forwards it doesn't need. Each maps to
/// whether it takes a value.
const DROPPED_OPTIONS: &[(&str, bool)] = &[
    ("-f", false),
    ("-N", false),
    ("-n", false),
    ("-t", false),
    ("-tt", false),
    ("-T", false),
    ("-L", true),
    ("-R", true),
    ("-D", true),
    ("-W", true),
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TestOutcome {
    Connected,
    /// The server answered but the test couldn't log in, for a reason that may be fine when
    /// connecting for real (a password prompt, or a host key to accept).
    Reachable(String),
    Failed(String),
}

/// `ssh` arguments that test a saved host, logging in with a password when `with_password` is set.
/// Fails if the extra arguments can't be parsed.
pub fn saved_host_args(host: &SshHost, with_password: bool) -> Result<Vec<String>, String> {
    let mut args = base_args(with_password);
    if let Some(port) = host.port {
        args.extend(["-p".to_string(), port.to_string()]);
    }
    if let Some(identity_file) = &host.identity_file {
        args.extend(["-i".to_string(), identity_file.clone()]);
    }
    if let Some(proxy_jump) = &host.proxy_jump {
        args.extend(["-J".to_string(), proxy_jump.clone()]);
    }
    if let Some(extra_args) = &host.extra_args {
        let extra_args = shell_words::split(extra_args).map_err(|_| {
            "Couldn't read the extra ssh arguments. Check their quotes.".to_string()
        })?;
        args.extend(without_dropped_options(extra_args));
    }
    args.extend([host.destination(), "exit".to_string()]);
    Ok(args)
}

/// `ssh` arguments that test a `~/.ssh/config` alias.
pub fn config_host_args(alias: &str) -> Vec<String> {
    let mut args = base_args(false);
    args.extend([alias.to_string(), "exit".to_string()]);
    args
}

fn base_args(with_password: bool) -> Vec<String> {
    let mut args: Vec<String> = if with_password {
        // The password only goes to a server whose host key is already trusted, and only once so a
        // wrong password can't trip a lockout.
        [
            "-o",
            "BatchMode=no",
            "-o",
            "StrictHostKeyChecking=yes",
            "-o",
            "NumberOfPasswordPrompts=1",
        ]
        .map(str::to_string)
        .into()
    } else {
        ["-o", "BatchMode=yes"].map(str::to_string).into()
    };
    args.extend([
        "-o".to_string(),
        format!("ConnectTimeout={CONNECT_TIMEOUT_SECS}"),
        "-T".to_string(),
    ]);
    args
}

fn without_dropped_options(args: Vec<String>) -> Vec<String> {
    let mut kept = Vec::with_capacity(args.len());
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let dropped = DROPPED_OPTIONS.iter().find_map(|(option, takes_value)| {
            if arg == *option {
                Some(*takes_value)
            } else if *takes_value && arg.starts_with(option) {
                // The value is attached, as in `-L8080:localhost:80`.
                Some(false)
            } else {
                None
            }
        });
        match dropped {
            Some(true) => {
                args.next();
            }
            Some(false) => {}
            None => kept.push(arg),
        }
    }
    kept
}

/// Runs `ssh` with `args`, plus `askpass_vars` when a password was granted, and explains the
/// result.
#[cfg(not(target_family = "wasm"))]
pub async fn run(args: Vec<String>, askpass_vars: Vec<(&'static str, OsString)>) -> TestOutcome {
    use std::io;

    use command::Stdio;
    use command::r#async::Command;
    use warpui::r#async::FutureExt as _;

    let mut command = Command::new("ssh");
    command
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let tried_password = !askpass_vars.is_empty();
    command.envs(askpass_vars);
    match command.output().with_timeout(OVERALL_TIMEOUT).await {
        Ok(Ok(output)) => interpret(
            output.status.code(),
            &String::from_utf8_lossy(&output.stderr),
            tried_password,
        ),
        Ok(Err(err)) if err.kind() == io::ErrorKind::NotFound => TestOutcome::Failed(
            "Couldn't find ssh. Install OpenSSH and make sure ssh is on your PATH.".to_string(),
        ),
        Ok(Err(err)) => TestOutcome::Failed(format!("Couldn't run ssh: {err}")),
        Err(_) => TestOutcome::Failed(format!(
            "No answer after {} seconds.",
            OVERALL_TIMEOUT.as_secs()
        )),
    }
}

/// Browsers can't start processes.
#[cfg(target_family = "wasm")]
pub async fn run(_args: Vec<String>, _askpass_vars: Vec<(&'static str, OsString)>) -> TestOutcome {
    TestOutcome::Failed("Testing connections needs the desktop app.".to_string())
}

/// Turns `ssh`'s exit status and error output into a user-facing result. `tried_password` is
/// whether `ssh` was given a password.
pub fn interpret(exit_code: Option<i32>, stderr: &str, tried_password: bool) -> TestOutcome {
    if exit_code.is_some_and(|code| code != SSH_ERROR_EXIT_CODE) {
        return TestOutcome::Connected;
    }
    let lower = stderr.to_lowercase();
    let mentions = |needles: &[&str]| needles.iter().any(|needle| lower.contains(needle));

    if mentions(&["remote host identification has changed"]) {
        TestOutcome::Failed(
            "The server's host key has changed since you last connected. Check why before \
             connecting."
                .to_string(),
        )
    } else if mentions(&["host key verification failed"]) {
        TestOutcome::Reachable(
            "Reached the server. Its host key isn't trusted yet: connect once to check and \
             accept it."
                .to_string(),
        )
    } else if mentions(&["permission denied"]) {
        if tried_password {
            TestOutcome::Failed(
                "The server rejected the login. Check the user and password.".to_string(),
            )
        } else if mentions(&["password", "keyboard-interactive"]) {
            TestOutcome::Reachable(
                "Reached the server. It asks for a password: enter one to test logging in, or \
                 type it when you connect."
                    .to_string(),
            )
        } else {
            TestOutcome::Failed("Reached the server, but it didn't accept your keys.".to_string())
        }
    } else if mentions(&[
        "could not resolve hostname",
        "name or service not known",
        "no such host is known",
        "nodename nor servname",
    ]) {
        TestOutcome::Failed("Couldn't find this host. Check its name.".to_string())
    } else if mentions(&["connection refused"]) {
        TestOutcome::Failed("The server refused the connection. Check the port.".to_string())
    } else if mentions(&["timed out"]) {
        TestOutcome::Failed("Timed out connecting to the server.".to_string())
    } else if mentions(&["no route to host", "network is unreachable"]) {
        TestOutcome::Failed("Your network can't reach this host.".to_string())
    } else {
        let last_line = stderr
            .lines()
            .map(str::trim)
            .rfind(|line| !line.is_empty())
            .unwrap_or("ssh exited with an error.");
        TestOutcome::Failed(last_line.to_string())
    }
}

#[cfg(test)]
#[path = "connection_test_tests.rs"]
mod tests;
