use std::io::Write as _;
use std::process::Stdio;

use super::*;

const RESTRICTED_JOB_CHILD_ENV: &str = "WARP_COMMAND_TEST_RESTRICTED_JOB_CHILD";

#[test]
fn limits_without_a_breakaway_limit_do_not_permit_breakaway() {
    assert!(!limits_permit_breakaway(JOB_OBJECT_LIMIT(0)));
    assert!(!limits_permit_breakaway(JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE));
}

#[test]
fn either_breakaway_limit_permits_breakaway() {
    assert!(limits_permit_breakaway(JOB_OBJECT_LIMIT_BREAKAWAY_OK));
    assert!(limits_permit_breakaway(
        JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK
    ));
    assert!(limits_permit_breakaway(JOB_OBJECT_LIMIT(
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE.0 | JOB_OBJECT_LIMIT_BREAKAWAY_OK.0
    )));
}

/// Runs the test binary again as a child assigned to a job without a breakaway limit, as hosted
/// Windows cloud agents are, and checks that commands can still be spawned from inside it.
#[test]
fn commands_spawn_inside_a_job_that_forbids_breakaway() {
    if std::env::var_os(RESTRICTED_JOB_CHILD_ENV).is_some() {
        // The parent writes a line once this process has been assigned to the job.
        let mut line = String::new();
        io::stdin()
            .read_line(&mut line)
            .expect("reads the go-ahead");

        assert!(!current_job_permits_breakaway());
        let status = crate::blocking::Command::new("cmd")
            .args(["/C", "exit", "0"])
            .status()
            .expect("spawns inside a job that forbids breakaway");
        assert!(status.success());
        return;
    }

    let full_name = concat!(
        module_path!(),
        "::commands_spawn_inside_a_job_that_forbids_breakaway"
    );
    let test_name = full_name
        .split_once("::")
        .map_or(full_name, |(_, rest)| rest);
    let mut child =
        crate::blocking::Command::new(std::env::current_exe().expect("test binary path"))
            .args([test_name, "--exact", "--nocapture"])
            .env(RESTRICTED_JOB_CHILD_ENV, "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawns the test binary");
    let _job = ProcessJob::create_for(child.id())
        .expect("assigns the child to a job without a breakaway limit");
    child
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(b"go\n")
        .expect("signals the child");

    let output = child.wait_with_output().expect("collects the child");
    assert!(
        output.status.success(),
        "child failed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
