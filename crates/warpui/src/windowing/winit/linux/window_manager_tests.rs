use std::path::Path;
use std::time::Duration;
use std::{fs, thread};

use instant::Instant;

use super::*;

/// PIDs of zombie children of the current process whose `/proc/<pid>` `Name` is `name`.
fn zombie_children_named(name: &str) -> Vec<u32> {
    let parent_pid = std::process::id().to_string();
    let mut zombies = Vec::new();
    let Ok(entries) = fs::read_dir("/proc") else {
        return zombies;
    };
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(pid) = file_name.to_str() else {
            continue;
        };
        if !pid.bytes().all(|byte| byte.is_ascii_digit()) {
            continue;
        }
        let Ok(status) = fs::read_to_string(entry.path().join("status")) else {
            continue;
        };
        let mut parent_matches = false;
        let mut is_zombie = false;
        let mut comm_matches = false;
        for line in status.lines() {
            if let Some(ppid) = line.strip_prefix("PPid:") {
                parent_matches = ppid.trim() == parent_pid;
            } else if let Some(state) = line.strip_prefix("State:") {
                is_zombie = state.trim_start().starts_with('Z');
            } else if let Some(comm) = line.strip_prefix("Name:") {
                comm_matches = comm.trim() == name;
            }
        }
        if parent_matches
            && is_zombie
            && comm_matches
            && let Ok(pid) = pid.parse::<u32>()
        {
            zombies.push(pid);
        }
    }
    zombies
}

#[test]
fn look_for_wayland_compositor_reaps_ps_helper() {
    if !Path::new("/proc/self/status").exists() {
        return;
    }

    let _ = look_for_wayland_compositor();

    // The `ps` helper exits on its own, but an unreaped child stays visible as a
    // zombie for the rest of this process's life. Poll briefly so the helper has
    // time to exit while still catching the leak.
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let zombies = zombie_children_named("ps");
        assert!(
            zombies.is_empty(),
            "look_for_wayland_compositor left unreaped ps child process(es) {zombies:?} as zombies"
        );
        if Instant::now() >= deadline {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
}
