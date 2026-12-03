use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::OsString;
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_io::Timer;
use command::r#async::Command;
#[cfg(unix)]
use instant::Instant;
use warp_errors::ErrorExt as _;

use super::{
    CacheConfiguration, CacheScope, CacheSetupError, CacheSetupPlan, CacheSetupReport,
    CandidateKey, DetectedCacheModes, RepoCacheKey, RepoIdentity, RepositoryCacheSource,
    aggregate_mode_stats, construct_plan, create_retained_scratch_directory, is_valid_env_name,
    produce_candidates, repository_mount_paths, run_command_with_timeout, setup_cache,
};
#[cfg(unix)]
use super::{create_cache_dir_all, current_owner};
use crate::spacectl::{Mount, MountInput, MountOutput, MountResponse};

fn identity(host: &str, owner: &str, repo: &str) -> RepoIdentity {
    RepoIdentity::new(host, owner, repo)
}

fn source(root: &Path, host: &str, owner: &str, repo: &str) -> RepositoryCacheSource {
    let cwd = root.join(repo);
    fs::create_dir_all(&cwd).unwrap();
    RepositoryCacheSource {
        name: format!("{owner}/{repo}"),
        identity: identity(host, owner, repo),
        cwd,
    }
}

fn detection(source: RepositoryCacheSource, modes: &[&str]) -> DetectedCacheModes {
    let key = RepoCacheKey::derive(&source.identity);
    DetectedCacheModes {
        order: CandidateKey {
            repo_key: key.clone(),
            normalized_relative_path: None,
        },
        relative_cache_dir: Path::new("repos").join(key.as_str()),
        source,
        modes: modes.iter().map(ToString::to_string).collect(),
        repository_mount_paths: None,
    }
}

fn child_detection(
    root: &RepositoryCacheSource,
    relative_path: &str,
    modes: &[&str],
    repository_mount_paths: &[&str],
) -> DetectedCacheModes {
    let mut source = root.clone();
    source.cwd = root.cwd.join(relative_path);
    fs::create_dir_all(&source.cwd).unwrap();
    let mut detection =
        with_repository_mount_paths(detection(source, modes), repository_mount_paths);
    detection.order.normalized_relative_path = Some(PathBuf::from(relative_path));
    detection.relative_cache_dir = detection
        .relative_cache_dir
        .join("nested")
        .join(relative_path.replace('/', "-"));
    detection
}

fn with_repository_mount_paths(
    mut detection: DetectedCacheModes,
    paths: &[&str],
) -> DetectedCacheModes {
    detection.repository_mount_paths = Some(paths.iter().map(PathBuf::from).collect());
    detection
}

fn mount_at(mount_path: impl Into<PathBuf>) -> Mount {
    Mount {
        mode: "rust".to_owned(),
        cache_path: PathBuf::new(),
        mount_path: mount_path.into(),
        cache_hit: false,
    }
}

fn response_with_mounts(modes: &[&str], mount_paths: &[&Path]) -> Vec<u8> {
    let mounts = mount_paths
        .iter()
        .map(|path| serde_json::json!({"mode": modes[0], "mount_path": path, "cache_hit": false}))
        .collect::<Vec<_>>();
    serde_json::to_vec(&serde_json::json!({
        "input": {"modes": modes},
        "output": {"mounts": mounts},
    }))
    .unwrap()
}

fn response(modes: &[&str], envs: &[(&str, &str)], mounts: &[(&str, bool)]) -> Vec<u8> {
    let modes = modes
        .iter()
        .map(|mode| format!(r#""{mode}""#))
        .collect::<Vec<_>>()
        .join(",");
    let envs = envs
        .iter()
        .map(|(name, value)| format!(r#""{name}":"{value}""#))
        .collect::<Vec<_>>()
        .join(",");
    let mounts = mounts
        .iter()
        .map(|(mode, hit)| format!(r#"{{"mode":"{mode}","cache_hit":{hit}}}"#))
        .collect::<Vec<_>>()
        .join(",");
    format!(
        r#"{{"input":{{"modes":[{modes}]}},"output":{{"add_envs":{{{envs}}},"mounts":[{mounts}]}}}}"#
    )
    .into_bytes()
}

fn command_args(command: &Command) -> Vec<OsString> {
    command.get_args().map(ToOwned::to_owned).collect()
}

fn block_on<F: Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_multi_thread()
        .enable_time()
        .build()
        .unwrap()
        .block_on(future)
}
#[cfg(unix)]
#[test]
fn permission_denied_cache_directory_uses_noninteractive_sudo_mkdir_and_chown() {
    use std::os::unix::fs::PermissionsExt as _;
    if nix::unistd::geteuid().is_root() {
        return;
    }

    let temp = tempfile::tempdir().unwrap();
    let locked = temp.path().join("locked");
    fs::create_dir(&locked).unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o500)).unwrap();
    let target = locked.join("child").join("grandchild");
    let commands = Mutex::new(Vec::new());
    let result = block_on(create_cache_dir_all(&target, &|command| {
        let args = command_args(&command);
        let directory = Path::new(args.last().unwrap());
        if args[1] == "mkdir" {
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
            fs::create_dir_all(directory).unwrap();
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o500)).unwrap();
            for created in directory.ancestors().take_while(|path| *path != locked) {
                fs::set_permissions(created, fs::Permissions::from_mode(0o500)).unwrap();
            }
        } else {
            fs::set_permissions(directory, fs::Permissions::from_mode(0o700)).unwrap();
        }
        commands.lock().unwrap().push(args);
        futures::future::ready(Ok(Vec::new()))
    }));
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();

    assert_eq!(result, Ok(()));
    let commands = commands.lock().unwrap();
    assert_eq!(commands.len(), 3);
    assert_eq!(
        commands[0],
        [
            OsString::from("-n"),
            OsString::from("mkdir"),
            OsString::from("-p"),
            OsString::from("--"),
            target.clone().into_os_string()
        ]
    );
    assert_eq!(
        commands[1],
        [
            OsString::from("-n"),
            OsString::from("chown"),
            OsString::from("-h"),
            OsString::from("--"),
            OsString::from(current_owner()),
            locked.join("child").into_os_string()
        ]
    );
    assert_eq!(commands[2].last(), Some(&target.clone().into_os_string()));
    fs::create_dir(target.join("home")).unwrap();
    fs::create_dir(locked.join("child/sibling")).unwrap();
}

#[cfg(unix)]
#[test]
fn existing_cache_directory_repairs_ownership_and_rechecks_access() {
    use std::os::unix::fs::PermissionsExt as _;

    let temp = tempfile::tempdir().unwrap();
    fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o500)).unwrap();
    let commands = Mutex::new(Vec::new());
    let result = block_on(create_cache_dir_all(temp.path(), &|command| {
        assert_eq!(command.get_program(), "sudo");
        let args = command_args(&command);
        assert_eq!(
            args,
            [
                OsString::from("-n"),
                OsString::from("chown"),
                OsString::from("-h"),
                OsString::from("--"),
                OsString::from(current_owner()),
                temp.path().as_os_str().to_owned(),
            ]
        );
        commands.lock().unwrap().push(args);
        fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o700)).unwrap();
        futures::future::ready(Ok(Vec::new()))
    }));
    fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(result, Ok(()));
    assert_eq!(
        commands.lock().unwrap().len(),
        usize::from(!nix::unistd::geteuid().is_root())
    );
    fs::create_dir(temp.path().join("home")).unwrap();
}

#[cfg(unix)]
#[test]
fn unsuccessful_ownership_repair_degrades_without_claiming_writability() {
    use std::os::unix::fs::PermissionsExt as _;

    if nix::unistd::geteuid().is_root() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o500)).unwrap();
    for result in [
        Err(CacheSetupError::SpawnFailed),
        Err(CacheSetupError::NonzeroExit {
            exit_code: Some(1),
            stdout: String::new(),
            stderr: "sudo denied".to_owned(),
        }),
        Ok(Vec::new()),
    ] {
        assert_eq!(
            block_on(create_cache_dir_all(temp.path(), &|_| {
                futures::future::ready(result.clone())
            })),
            Err(CacheSetupError::RootCreationFailed)
        );
    }
    fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o700)).unwrap();
}

#[cfg(unix)]
#[test]
fn failed_sudo_creation_degrades_without_attempting_chown() {
    use std::os::unix::fs::PermissionsExt as _;

    if nix::unistd::geteuid().is_root() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o500)).unwrap();
    let target = temp.path().join("child");
    let result = block_on(create_cache_dir_all(&target, &|command| {
        assert_eq!(command_args(&command)[1], "mkdir");
        futures::future::ready(Err(CacheSetupError::SpawnFailed))
    }));
    fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(result, Err(CacheSetupError::RootCreationFailed));
    assert!(!target.exists());
}

fn is_detect(command: &Command) -> bool {
    command_args(command)
        .iter()
        .any(|arg| arg == "--dry_run=true")
}

fn is_global(command: &Command) -> bool {
    command_args(command)
        .iter()
        .any(|arg| Path::new(arg).ends_with("shared"))
}

fn is_mode_query(command: &Command) -> bool {
    command_args(command)
        .get(1)
        .is_some_and(|arg| arg == "modes")
}

fn modes_response(modes: &[&str]) -> Vec<u8> {
    let mut detections = modes
        .iter()
        .map(|mode| (mode.to_string(), serde_json::json!({"detected": true})))
        .collect::<serde_json::Map<_, _>>();
    detections.insert("maven".to_owned(), serde_json::json!({"detected": false}));
    serde_json::to_vec(&serde_json::json!({ "modes": detections })).unwrap()
}

#[test]
fn repo_cache_key_is_stable_for_canonical_identity() {
    let first = RepoCacheKey::derive(&identity(" GitHub.COM ", "WarpDev", "Warp"));
    let second = RepoCacheKey::derive(&identity("github.com", "warpdev", "warp"));
    assert_eq!(first, second);
    assert_eq!(first.as_str().len(), 64);
}

#[test]
fn repo_cache_key_distinguishes_forge_owner_and_repo() {
    let base = RepoCacheKey::derive(&identity("github.com", "warp", "client"));
    assert_ne!(
        base,
        RepoCacheKey::derive(&identity("gitlab.com", "warp", "client"))
    );
    assert_ne!(
        base,
        RepoCacheKey::derive(&identity("github.com", "other", "client"))
    );
    assert_ne!(
        base,
        RepoCacheKey::derive(&identity("github.com", "warp", "server"))
    );
}

#[test]
fn plan_orders_repository_keys_and_places_single_global_last() {
    let temp = tempfile::tempdir().unwrap();
    let left = source(temp.path(), "github.com", "z", "left");
    let right = source(temp.path(), "github.com", "a", "right");
    let plan = construct_plan(
        temp.path().join("cache"),
        vec![detection(left, &["go"]), detection(right, &["cargo"])],
        Vec::new(),
    )
    .unwrap()
    .unwrap();
    plan.validate().unwrap();
    assert!(matches!(
        plan.configurations.last().unwrap().scope,
        CacheScope::Global
    ));
    let keys = plan.configurations[..2]
        .iter()
        .map(|configuration| configuration.scope.repo_key().unwrap())
        .collect::<Vec<_>>();
    assert!(keys[0] <= keys[1]);
    assert_eq!(
        plan.configurations
            .iter()
            .filter(|configuration| matches!(configuration.scope, CacheScope::Global))
            .count(),
        1
    );
}

#[test]
fn plan_uses_only_relative_repo_and_shared_cache_directories() {
    let temp = tempfile::tempdir().unwrap();
    let repo = source(temp.path(), "github.com", "warp", "client");
    let plan = construct_plan(
        temp.path().join("cache"),
        vec![detection(repo, &["cargo"])],
        Vec::new(),
    )
    .unwrap()
    .unwrap();
    assert!(
        plan.configurations[0]
            .relative_cache_dir
            .starts_with("repos")
    );
    assert_eq!(
        plan.configurations.last().unwrap().relative_cache_dir,
        Path::new("shared")
    );
    assert!(
        plan.configurations
            .iter()
            .all(|configuration| !configuration.relative_cache_dir.is_absolute())
    );
}

#[test]
fn plan_sorts_and_deduplicates_configuration_modes() {
    let temp = tempfile::tempdir().unwrap();
    let repo = source(temp.path(), "github.com", "warp", "client");
    let plan = construct_plan(
        temp.path().join("cache"),
        vec![detection(repo, &["cargo", "go"])],
        vec!["apt".to_owned()],
    )
    .unwrap()
    .unwrap();
    assert_eq!(plan.configurations[0].modes, ["cargo", "go"]);
    assert_eq!(
        plan.configurations.last().unwrap().modes,
        ["apt", "cargo", "go"]
    );
}

#[test]
fn global_modes_are_union_of_successful_repo_detections() {
    let temp = tempfile::tempdir().unwrap();
    let one = source(temp.path(), "github.com", "warp", "one");
    let two = source(temp.path(), "github.com", "warp", "two");
    let plan = construct_plan(
        temp.path().join("cache"),
        vec![
            detection(one, &["go", "cargo"]),
            detection(two, &["cargo", "npm"]),
        ],
        Vec::new(),
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        plan.configurations.last().unwrap().modes,
        ["cargo", "go", "npm"]
    );
}

#[test]
fn plan_adds_supplied_apt_global_mode() {
    let temp = tempfile::tempdir().unwrap();
    let with_apt = construct_plan(
        temp.path().join("cache-a"),
        Vec::new(),
        vec!["apt".to_owned()],
    )
    .unwrap()
    .unwrap();
    assert_eq!(with_apt.configurations.last().unwrap().modes, ["apt"]);

    let without_apt = construct_plan(temp.path().join("cache-b"), Vec::new(), Vec::new()).unwrap();
    assert!(without_apt.is_none());
}

#[test]
fn plan_adds_supplied_brew_global_mode() {
    let temp = tempfile::tempdir().unwrap();
    let with_brew = construct_plan(
        temp.path().join("cache-a"),
        Vec::new(),
        vec!["brew".to_owned()],
    )
    .unwrap()
    .unwrap();
    assert_eq!(with_brew.configurations.last().unwrap().modes, ["brew"]);

    let without_brew = construct_plan(temp.path().join("cache-b"), Vec::new(), Vec::new()).unwrap();
    assert!(without_brew.is_none());
}

#[test]
fn empty_mode_union_produces_no_executable_plan() {
    let temp = tempfile::tempdir().unwrap();
    assert!(
        construct_plan(temp.path().join("cache"), Vec::new(), Vec::new(),)
            .unwrap()
            .is_none()
    );
}

#[test]
fn json_parse_failure_is_classified_and_does_not_abort_later_repos() {
    let temp = tempfile::tempdir().unwrap();
    let repositories = vec![
        source(temp.path(), "github.com", "warp", "one"),
        source(temp.path(), "github.com", "warp", "two"),
    ];
    let calls = Arc::new(Mutex::new(0usize));
    let report = block_on(setup_cache(
        temp.path().join("cache"),
        repositories,
        Vec::new(),
        {
            let calls = Arc::clone(&calls);
            move |_| {
                let call = {
                    let mut count = calls.lock().unwrap();
                    *count += 1;
                    *count
                };
                futures::future::ready(Ok(if call == 1 {
                    b"not-json".to_vec()
                } else {
                    response(&["cargo"], &[], &[])
                }))
            }
        },
    ));
    assert_eq!(*calls.lock().unwrap(), 4);
    assert_eq!(
        report.invocations[0].error,
        Some(CacheSetupError::JsonParseFailed)
    );
    assert!(report.plan.is_some());
}

#[test]
fn destructive_execution_uses_resolved_modes_without_redetection() {
    let temp = tempfile::tempdir().unwrap();
    let commands = Arc::new(Mutex::new(Vec::new()));
    let report = block_on(setup_cache(
        temp.path().join("cache"),
        vec![source(temp.path(), "github.com", "warp", "client")],
        Vec::new(),
        {
            let commands = Arc::clone(&commands);
            move |command| {
                let detect = is_detect(&command);
                commands.lock().unwrap().push(command_args(&command));
                futures::future::ready(Ok(if detect {
                    response(&["go", "cargo", "go"], &[], &[])
                } else {
                    response(&["cargo", "go"], &[], &[])
                }))
            }
        },
    ));
    assert!(report.plan.is_some());
    let commands = commands.lock().unwrap();
    assert_eq!(commands.len(), 3);
    for args in &commands[1..] {
        assert!(args.iter().any(|arg| arg == "--mode=cargo,go"));
        assert!(!args.iter().any(|arg| arg == "--detect=*"));
        assert!(args.iter().any(|arg| arg == "--dry_run=false"));
    }
}

#[test]
fn repo_failure_continues_and_global_still_executes() {
    let temp = tempfile::tempdir().unwrap();
    let destructive_calls = Arc::new(Mutex::new(0));
    let report = block_on(setup_cache(
        temp.path().join("cache"),
        vec![
            source(temp.path(), "github.com", "warp", "one"),
            source(temp.path(), "github.com", "warp", "two"),
        ],
        Vec::new(),
        {
            let destructive_calls = Arc::clone(&destructive_calls);
            move |command| {
                if is_detect(&command) {
                    return futures::future::ready(Ok(response(&["cargo"], &[], &[])));
                }
                let mut calls = destructive_calls.lock().unwrap();
                *calls += 1;
                if *calls == 1 {
                    futures::future::ready(Err(CacheSetupError::NonzeroExit {
                        exit_code: Some(1),
                        stdout: String::new(),
                        stderr: "repository mount failed".to_owned(),
                    }))
                } else {
                    futures::future::ready(Ok(response(&["cargo"], &[], &[])))
                }
            }
        },
    ));
    assert_eq!(*destructive_calls.lock().unwrap(), 3);
    assert!(
        report
            .invocations
            .last()
            .is_some_and(|invocation| matches!(invocation.scope, CacheScope::Global))
    );
}

#[test]
fn spacectl_calls_are_bounded_by_two_repos_plus_one_global() {
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(0));
    let report = block_on(setup_cache(
        temp.path().join("cache"),
        vec![
            source(temp.path(), "github.com", "warp", "one"),
            source(temp.path(), "github.com", "warp", "two"),
        ],
        Vec::new(),
        {
            let calls = Arc::clone(&calls);
            move |_| {
                *calls.lock().unwrap() += 1;
                futures::future::ready(Ok(response(&["cargo"], &[], &[])))
            }
        },
    ));
    assert_eq!(*calls.lock().unwrap(), 5);
    assert_eq!(report.invocations.len(), 5);
}
#[test]
fn nested_roots_share_one_bounded_detection_pool_and_mount_serially() {
    let temp = tempfile::tempdir().unwrap();
    let repositories = vec![
        source(temp.path(), "github.com", "warp", "client-a"),
        source(temp.path(), "github.com", "warp", "client-b"),
    ];
    for repository in &repositories {
        for index in 0..6 {
            let child = repository.cwd.join(format!("child-{index:02}"));
            fs::create_dir_all(&child).unwrap();
            fs::write(child.join("Cargo.toml"), "").unwrap();
        }
    }
    let (sender, mut receiver) = tokio::sync::mpsc::channel(64);
    produce_candidates(repositories.clone(), sender);
    let mut expected_candidates =
        std::iter::from_fn(|| receiver.blocking_recv()).collect::<Vec<_>>();
    expected_candidates.sort_by(|left, right| left.key.cmp(&right.key));
    let expected_detection_order = expected_candidates
        .iter()
        .map(|candidate| candidate.relative_cache_dir.clone())
        .collect::<Vec<_>>();
    let detect_delays = expected_candidates
        .iter()
        .rev()
        .enumerate()
        .map(|(index, candidate)| (candidate.source.cwd.clone(), index as u64 + 1))
        .collect::<BTreeMap<_, _>>();
    let active_detects = Arc::new(AtomicUsize::new(0));
    let max_active_detects = Arc::new(AtomicUsize::new(0));
    let detect_count = Arc::new(AtomicUsize::new(0));
    let active_mounts = Arc::new(AtomicUsize::new(0));
    let max_active_mounts = Arc::new(AtomicUsize::new(0));
    let mount_order = Arc::new(Mutex::new(Vec::new()));
    let report = block_on(setup_cache(
        temp.path().join("cache"),
        repositories,
        Vec::new(),
        {
            let active_detects = Arc::clone(&active_detects);
            let max_active_detects = Arc::clone(&max_active_detects);
            let detect_count = Arc::clone(&detect_count);
            let active_mounts = Arc::clone(&active_mounts);
            let max_active_mounts = Arc::clone(&max_active_mounts);
            let mount_order = Arc::clone(&mount_order);
            move |command| {
                let active_detects = Arc::clone(&active_detects);
                let max_active_detects = Arc::clone(&max_active_detects);
                let detect_count = Arc::clone(&detect_count);
                let active_mounts = Arc::clone(&active_mounts);
                let max_active_mounts = Arc::clone(&max_active_mounts);
                let mount_order = Arc::clone(&mount_order);
                let delay = command
                    .get_current_dir()
                    .and_then(|cwd| detect_delays.get(cwd))
                    .copied()
                    .unwrap_or_default();
                async move {
                    // `cargo` is not a mode spacectl knows, so sub-projects still get dry runs.
                    if is_mode_query(&command) {
                        return Ok(modes_response(&["cargo"]));
                    }
                    if is_detect(&command) {
                        detect_count.fetch_add(1, Ordering::SeqCst);
                        let active = active_detects.fetch_add(1, Ordering::SeqCst) + 1;
                        max_active_detects.fetch_max(active, Ordering::SeqCst);
                        Timer::after(Duration::from_millis(delay)).await;
                        active_detects.fetch_sub(1, Ordering::SeqCst);
                    } else {
                        let active = active_mounts.fetch_add(1, Ordering::SeqCst) + 1;
                        max_active_mounts.fetch_max(active, Ordering::SeqCst);
                        Timer::after(Duration::from_millis(1)).await;
                        mount_order
                            .lock()
                            .unwrap()
                            .push(command.get_current_dir().unwrap().to_path_buf());
                        active_mounts.fetch_sub(1, Ordering::SeqCst);
                    }
                    Ok(response(&["cargo"], &[], &[]))
                }
            }
        },
    ));

    assert_eq!(detect_count.load(Ordering::SeqCst), 14);
    assert!(max_active_detects.load(Ordering::SeqCst) > 1);
    assert!(max_active_detects.load(Ordering::SeqCst) <= 8);
    assert_eq!(max_active_mounts.load(Ordering::SeqCst), 1);
    assert_eq!(
        report.invocations[..expected_detection_order.len()]
            .iter()
            .map(|invocation| invocation.relative_cache_dir.clone())
            .collect::<Vec<_>>(),
        expected_detection_order
    );
    let plan = report.plan.as_ref().unwrap();
    assert_eq!(plan.configurations.len(), 15);
    assert_eq!(
        plan.configurations
            .iter()
            .filter(|configuration| matches!(configuration.scope, CacheScope::Repository { .. }))
            .count(),
        14
    );
    let mount_order = mount_order.lock().unwrap();
    assert_eq!(
        mount_order.as_slice(),
        plan.configurations
            .iter()
            .map(|configuration| configuration.cwd.clone())
            .collect::<Vec<_>>()
    );
}

#[test]
fn plan_accepts_repeated_repo_keys_with_distinct_roots_and_cache_paths() {
    let temp = tempfile::tempdir().unwrap();
    let root = source(temp.path(), "github.com", "warp", "client");
    let mut child = root.clone();
    child.cwd = root.cwd.join("nested");
    fs::create_dir_all(&child.cwd).unwrap();
    let key = RepoCacheKey::derive(&root.identity);
    let plan = CacheSetupPlan::try_new(
        temp.path().join("cache"),
        vec![
            CacheConfiguration {
                scope: CacheScope::Repository {
                    name: root.name,
                    key: key.clone(),
                },
                cwd: root.cwd,
                relative_cache_dir: Path::new("repos").join(key.as_str()),
                modes: vec!["cargo".to_owned()],
            },
            CacheConfiguration {
                scope: CacheScope::Repository {
                    name: child.name,
                    key,
                },
                cwd: child.cwd,
                relative_cache_dir: PathBuf::from("repos/key/nested/id"),
                modes: vec!["cargo".to_owned()],
            },
            CacheConfiguration {
                scope: CacheScope::Global,
                cwd: temp.path().join("scratch"),
                relative_cache_dir: PathBuf::from("shared"),
                modes: vec!["cargo".to_owned()],
            },
        ],
    );

    assert!(plan.is_ok());
}

#[test]
fn plan_keeps_roots_and_children_with_unclaimed_destinations() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = source(temp.path(), "github.com", "warp", "workspace");
    let global_only = source(temp.path(), "github.com", "warp", "global-only");
    let unknown = source(temp.path(), "github.com", "warp", "unknown");
    let plan = construct_plan(
        temp.path().join("cache"),
        vec![
            child_detection(&workspace, "crates/member", &["npm", "rust"], &["target"]),
            with_repository_mount_paths(detection(workspace.clone(), &["rust"]), &["target"]),
            child_detection(
                &workspace,
                "ruby",
                &["ruby"],
                &["ruby/vendor/bundle", "target"],
            ),
            with_repository_mount_paths(detection(global_only.clone(), &["go"]), &[]),
            detection(unknown.clone(), &["go"]),
        ],
        Vec::new(),
    )
    .unwrap()
    .unwrap();

    let (global, repositories) = plan.configurations.split_last().unwrap();
    assert_eq!(global.modes, ["go", "npm", "ruby", "rust"]);
    let workspace_cwds = repositories
        .iter()
        .map(|configuration| configuration.cwd.clone())
        .filter(|cwd| cwd.starts_with(&workspace.cwd))
        .collect::<Vec<_>>();
    assert_eq!(
        workspace_cwds,
        [workspace.cwd.clone(), workspace.cwd.join("ruby")]
    );
    assert_eq!(
        repositories
            .iter()
            .map(|configuration| configuration.cwd.clone())
            .collect::<BTreeSet<_>>(),
        BTreeSet::from([
            workspace.cwd.clone(),
            workspace.cwd.join("ruby"),
            global_only.cwd,
            unknown.cwd
        ])
    );
}

#[derive(Default)]
struct ToolCalls {
    dry_runs: AtomicUsize,
    mode_queries: AtomicUsize,
    metadata_queries: AtomicUsize,
    mount_cwds: Mutex<Vec<PathBuf>>,
}

struct WorkspaceLayout {
    _temp: tempfile::TempDir,
    cache_root: PathBuf,
    repositories: Vec<RepositoryCacheSource>,
    workspace_root: PathBuf,
    tools_root: PathBuf,
}

/// A Cargo workspace with two members, a crate excluded from the workspace, and an npm project,
/// plus a Go repository with a nested Go module.
fn workspace_layout() -> WorkspaceLayout {
    let temp = tempfile::tempdir().unwrap();
    let workspace = source(temp.path(), "github.com", "warp", "workspace");
    let tools = source(temp.path(), "github.com", "warp", "tools");
    for (repository, directory, marker) in [
        (&workspace, "", "Cargo.toml"),
        (&workspace, "crates/a", "Cargo.toml"),
        (&workspace, "crates/b", "Cargo.toml"),
        (&workspace, "fuzz", "Cargo.toml"),
        (&workspace, "web", "package-lock.json"),
        (&tools, "", "go.mod"),
        (&tools, "sub", "go.mod"),
    ] {
        let directory = repository.cwd.join(directory);
        fs::create_dir_all(&directory).unwrap();
        fs::write(directory.join(marker), "").unwrap();
    }
    WorkspaceLayout {
        cache_root: temp.path().join("cache"),
        workspace_root: workspace.cwd.clone(),
        tools_root: tools.cwd.clone(),
        repositories: vec![workspace, tools],
        _temp: temp,
    }
}

/// Imitates spacectl and cargo for [`workspace_layout`]. Workspace members report the
/// workspace's shared target directory, like `cargo metadata` does.
fn run_layout_tools(
    layout: &WorkspaceLayout,
    modes_supported: bool,
    calls: &ToolCalls,
    command: Command,
) -> Result<Vec<u8>, CacheSetupError> {
    let cwd = command.get_current_dir().unwrap().to_path_buf();
    let members = ["crates/a", "crates/b"].map(|member| layout.workspace_root.join(member));
    if command.get_program() == "cargo" {
        calls.metadata_queries.fetch_add(1, Ordering::SeqCst);
        assert_eq!(cwd, layout.workspace_root);
        let packages = std::iter::once(&layout.workspace_root)
            .chain(&members)
            .map(|directory| serde_json::json!({"manifest_path": directory.join("Cargo.toml")}))
            .collect::<Vec<_>>();
        return Ok(serde_json::to_vec(&serde_json::json!({ "packages": packages })).unwrap());
    }

    let mut modes = vec!["apt"];
    let mut mounts = vec![PathBuf::from("/var/cache/apt/archives")];
    if cwd.join("Cargo.toml").exists() {
        modes.push("rust");
        mounts.push(PathBuf::from("/home/agent/.cargo/registry"));
        mounts.push(if members.contains(&cwd) {
            layout.workspace_root.join("target")
        } else {
            PathBuf::from("./target")
        });
    }
    if cwd.join("go.mod").exists() {
        modes.push("go");
        mounts.push(PathBuf::from("/home/agent/go/pkg/mod"));
    }
    if cwd.join("package-lock.json").exists() {
        modes.push("npm");
        mounts.push(PathBuf::from("/home/agent/.npm"));
    }

    if is_mode_query(&command) {
        calls.mode_queries.fetch_add(1, Ordering::SeqCst);
        return if modes_supported {
            Ok(modes_response(&modes))
        } else {
            Err(CacheSetupError::NonzeroExit {
                exit_code: Some(1),
                stdout: String::new(),
                stderr: "unknown command \"modes\"".to_owned(),
            })
        };
    }
    if is_detect(&command) {
        calls.dry_runs.fetch_add(1, Ordering::SeqCst);
        let mounts = mounts.iter().map(PathBuf::as_path).collect::<Vec<_>>();
        return Ok(response_with_mounts(&modes, &mounts));
    }
    calls.mount_cwds.lock().unwrap().push(cwd);
    Ok(response(&modes, &[], &[]))
}

fn plan_layout(layout: &WorkspaceLayout, modes_supported: bool) -> (CacheSetupReport, ToolCalls) {
    let calls = ToolCalls::default();
    let report = block_on(setup_cache(
        layout.cache_root.clone(),
        layout.repositories.clone(),
        Vec::new(),
        |command| {
            futures::future::ready(run_layout_tools(layout, modes_supported, &calls, command))
        },
    ));
    (report, calls)
}

/// Working directory, cache directory, and modes of a repository configuration.
type RepositorySummary = (PathBuf, PathBuf, Vec<String>);

/// Repository configurations followed by the global modes. The global working directory is a
/// fresh scratch directory on every run.
fn plan_summary(report: &CacheSetupReport) -> (Vec<RepositorySummary>, Vec<String>) {
    let (global, repositories) = report
        .plan
        .as_ref()
        .unwrap()
        .configurations
        .split_last()
        .unwrap();
    (
        repositories
            .iter()
            .map(|configuration| {
                (
                    configuration.cwd.clone(),
                    configuration.relative_cache_dir.clone(),
                    configuration.modes.clone(),
                )
            })
            .collect(),
        global.modes.clone(),
    )
}

#[test]
fn workspace_members_skip_real_mounts_while_distinct_destinations_are_kept() {
    let layout = workspace_layout();
    let (report, calls) = plan_layout(&layout, false);

    assert_eq!(calls.dry_runs.load(Ordering::SeqCst), 7);
    let (repositories, global_modes) = plan_summary(&report);
    assert_eq!(global_modes, ["apt", "go", "npm", "rust"]);
    assert_eq!(
        repositories
            .iter()
            .map(|(cwd, _, _)| cwd.clone())
            .collect::<BTreeSet<_>>(),
        BTreeSet::from([
            layout.tools_root.clone(),
            layout.workspace_root.clone(),
            layout.workspace_root.join("fuzz"),
            layout.workspace_root.join("web"),
        ])
    );
    let global_cwd = report
        .plan
        .unwrap()
        .configurations
        .last()
        .unwrap()
        .cwd
        .clone();
    let mount_cwds = calls.mount_cwds.lock().unwrap();
    let (last, repositories) = mount_cwds.split_last().unwrap();
    assert_eq!(last, &global_cwd);
    assert_eq!(
        repositories.iter().cloned().collect::<BTreeSet<_>>(),
        BTreeSet::from([
            layout.tools_root.clone(),
            layout.workspace_root.clone(),
            layout.workspace_root.join("fuzz"),
            layout.workspace_root.join("web"),
        ])
    );
}

#[test]
fn mode_queries_reach_the_same_plan_with_fewer_dry_runs() {
    let layout = workspace_layout();
    let (dry_run_report, _) = plan_layout(&layout, false);
    let (report, calls) = plan_layout(&layout, true);

    assert_eq!(plan_summary(&report), plan_summary(&dry_run_report));
    assert_eq!(calls.dry_runs.load(Ordering::SeqCst), 4);
    assert_eq!(calls.mode_queries.load(Ordering::SeqCst), 5);
    assert_eq!(calls.metadata_queries.load(Ordering::SeqCst), 1);
    let mount_cwds = calls.mount_cwds.lock().unwrap();
    assert_eq!(
        mount_cwds[..mount_cwds.len() - 1]
            .iter()
            .cloned()
            .collect::<BTreeSet<_>>(),
        BTreeSet::from([
            layout.tools_root.clone(),
            layout.workspace_root.clone(),
            layout.workspace_root.join("fuzz"),
            layout.workspace_root.join("web"),
        ])
    );
    assert!(
        report.degradations().next().is_none(),
        "mode queries are not degradations"
    );
}

#[test]
fn child_cache_survives_when_concurrent_root_planning_fails() {
    let temp = tempfile::tempdir().unwrap();
    let repo = source(temp.path(), "github.com", "warp", "tools");
    let root = repo.cwd.clone();
    let child = root.join("sub");
    fs::create_dir_all(&child).unwrap();
    fs::write(child.join("go.mod"), "").unwrap();
    let (sender, receiver) = futures::channel::oneshot::channel();
    let sender = Mutex::new(Some(sender));
    let receiver = Mutex::new(Some(receiver));
    let mount_cwds = Mutex::new(Vec::new());

    let report = block_on(setup_cache(
        temp.path().join("cache"),
        vec![repo],
        Vec::new(),
        |command| {
            let cwd = command.get_current_dir().unwrap().to_path_buf();
            let mode_query = is_mode_query(&command);
            let detect = is_detect(&command);
            let root_wait =
                (detect && cwd == root).then(|| receiver.lock().unwrap().take().unwrap());
            let sender = &sender;
            let mount_cwds = &mount_cwds;
            async move {
                if mode_query {
                    sender.lock().unwrap().take().unwrap().send(()).unwrap();
                    Ok(modes_response(&["go"]))
                } else if let Some(wait) = root_wait {
                    wait.await.unwrap();
                    Err(CacheSetupError::Timeout)
                } else if detect {
                    Ok(response_with_mounts(
                        &["go"],
                        &[Path::new("/home/agent/go/pkg/mod")],
                    ))
                } else {
                    mount_cwds.lock().unwrap().push(cwd);
                    Ok(response(&["go"], &[], &[]))
                }
            }
        },
    ));

    let plan = report.plan.as_ref().unwrap();
    assert_eq!(
        *mount_cwds.lock().unwrap(),
        [child, plan.configurations.last().unwrap().cwd.clone()]
    );
    assert_eq!(report.degradations().count(), 1);
}

fn requested_modes(command: &Command) -> Vec<String> {
    command_args(command)
        .iter()
        .find_map(|arg| arg.to_str()?.strip_prefix("--mode="))
        .map(|modes| modes.split(',').map(ToOwned::to_owned).collect())
        .unwrap_or_default()
}

fn spacectl_error(message: &str) -> CacheSetupError {
    CacheSetupError::NonzeroExit {
        exit_code: Some(1),
        stdout: serde_json::json!({"error": true, "message": message}).to_string(),
        stderr: String::new(),
    }
}

/// Runs setup with only global modes. `mount` receives the modes of each real mount and returns
/// an error message, or `None` to succeed. Successful mounts report one mount and `<MODE>_HOME` per
/// mode, plus a `SHARED` variable naming the mode.
fn mount_global_modes(
    modes: &[&str],
    mount: impl Fn(&[String]) -> Option<String>,
) -> (CacheSetupReport, Vec<Vec<String>>) {
    let temp = tempfile::tempdir().unwrap();
    let cache_root = temp.path().join("cache");
    let calls = Mutex::new(Vec::new());
    let report = block_on(setup_cache(
        cache_root.clone(),
        Vec::new(),
        modes.iter().map(ToString::to_string).collect(),
        |command| {
            let modes = requested_modes(&command);
            calls.lock().unwrap().push(modes.clone());
            let result = match mount(&modes) {
                Some(message) => Err(spacectl_error(&message)),
                None => Ok(serde_json::to_vec(&serde_json::json!({
                    "input": {"modes": modes},
                    "output": {
                        "add_envs": modes
                            .iter()
                            .map(|mode| (format!("{}_HOME", mode.to_uppercase()), serde_json::json!("set")))
                            .chain([("SHARED".to_owned(), serde_json::json!(modes.last().unwrap()))])
                            .collect::<serde_json::Map<_, _>>(),
                        "mounts": modes
                            .iter()
                            .map(|mode| serde_json::json!({
                                "mode": mode,
                                "cache_path": cache_root.join("shared").join(mode),
                                "mount_path": format!("/home/agent/{mode}"),
                                "cache_hit": false,
                            }))
                            .collect::<Vec<_>>(),
                    },
                }))
                .unwrap()),
            };
            futures::future::ready(result)
        },
    ));
    (report, calls.into_inner().unwrap())
}

fn mounted_modes(report: &CacheSetupReport) -> Vec<String> {
    report
        .mounted_paths
        .iter()
        .map(|mount| mount.mode.clone())
        .collect()
}

fn degraded_modes(report: &CacheSetupReport) -> Vec<Vec<String>> {
    report
        .degradations()
        .map(|invocation| {
            assert!(matches!(invocation.scope, CacheScope::Global));
            invocation.modes.clone()
        })
        .collect()
}

#[test]
fn global_mount_retries_without_mode_that_failed_planning() {
    let (report, calls) = mount_global_modes(&["apt", "go", "golangci-lint", "npm"], |modes| {
        if modes.iter().any(|mode| mode == "golangci-lint") {
            Some("planning golangci-lint: golangci-lint cache status: exit status 3".to_owned())
        } else if modes.iter().any(|mode| mode == "go") {
            Some("planning go: go env: exit status 1".to_owned())
        } else {
            None
        }
    });

    assert_eq!(
        calls,
        [
            vec!["apt", "go", "golangci-lint", "npm"],
            vec!["apt", "go", "npm"],
            vec!["apt", "npm"],
        ]
    );
    assert_eq!(degraded_modes(&report), [["golangci-lint"], ["go"]]);
    assert_eq!(mounted_modes(&report), ["apt", "npm"]);
    assert_eq!(
        report.add_envs.keys().collect::<Vec<_>>(),
        ["APT_HOME", "NPM_HOME", "SHARED"]
    );
}

#[test]
fn unattributed_global_failure_mounts_each_mode_separately() {
    let (report, calls) = mount_global_modes(&["apt", "go", "npm"], |modes| match modes {
        [mode] if mode == "go" => Some("mounting mode path \"/root/go\": busy".to_owned()),
        [_] => None,
        _ => Some("mounting mode path \"/root/go\": busy".to_owned()),
    });

    assert_eq!(
        calls,
        [
            vec!["apt", "go", "npm"],
            vec!["apt"],
            vec!["go"],
            vec!["npm"]
        ]
    );
    assert_eq!(degraded_modes(&report), [["go"]]);
    assert_eq!(mounted_modes(&report), ["apt", "npm"]);
    let usage = report
        .cache_usage(&report.plan.as_ref().unwrap().cache_root)
        .unwrap();
    assert_eq!(
        usage
            .iter()
            .map(|usage| usage.path.clone())
            .collect::<Vec<_>>(),
        [PathBuf::from("shared/apt"), PathBuf::from("shared/npm")]
    );
}

#[test]
fn per_mode_global_environment_merges_in_canonical_mode_order() {
    let (report, _) = mount_global_modes(&["npm", "apt", "go"], |modes| {
        (modes.len() > 1).then(|| "unexpected failure".to_owned())
    });

    assert!(report.degradations().next().is_none());
    assert_eq!(
        report.add_envs,
        BTreeMap::from(
            [
                ("APT_HOME", "set"),
                ("GO_HOME", "set"),
                ("NPM_HOME", "set"),
                ("SHARED", "npm")
            ]
            .map(|(name, value)| (name.to_owned(), value.to_owned()))
        )
    );
}

#[test]
fn global_mount_reports_every_mode_when_all_fail() {
    let (report, calls) = mount_global_modes(&["apt", "go"], |modes| {
        Some(format!("planning {}: failed", modes[0]))
    });
    assert_eq!(calls, [vec!["apt", "go"], vec!["go"]]);
    assert_eq!(degraded_modes(&report), [["apt"], ["go"]]);
    assert!(report.mounted_paths.is_empty());
    assert!(report.add_envs.is_empty());

    let (report, calls) = mount_global_modes(&["apt", "go"], |_| Some("device busy".to_owned()));
    assert_eq!(calls, [vec!["apt", "go"], vec!["apt"], vec!["go"]]);
    assert_eq!(degraded_modes(&report), [["apt"], ["go"]]);
    assert!(report.add_envs.is_empty());
}

#[test]
fn external_target_directories_keep_roots_and_distinct_child_mounts() {
    let temp = tempfile::tempdir().unwrap();
    let repo = source(temp.path(), "github.com", "warp", "project");
    let root = repo.cwd.clone();
    let first_child = root.join("crates/a");
    let second_child = root.join("crates/b");
    fs::create_dir_all(&first_child).unwrap();
    fs::create_dir_all(&second_child).unwrap();
    fs::write(root.join("Cargo.toml"), "").unwrap();
    fs::write(first_child.join("Cargo.toml"), "").unwrap();
    fs::write(second_child.join("Cargo.toml"), "").unwrap();
    let child_target = temp.path().join("child-target");
    let mount_cwds = Mutex::new(Vec::new());

    let report = block_on(setup_cache(
        temp.path().join("cache"),
        vec![repo],
        Vec::new(),
        |command| {
            if is_mode_query(&command) {
                return futures::future::ready(Err(CacheSetupError::SpawnFailed));
            }
            let cwd = command.get_current_dir().unwrap().to_path_buf();
            let bytes = if !is_detect(&command) {
                mount_cwds.lock().unwrap().push(cwd);
                response(&["rust"], &[], &[])
            } else if cwd == root {
                response_with_mounts(&["rust"], &[Path::new("../root-target")])
            } else {
                response_with_mounts(&["rust"], &[&child_target])
            };
            futures::future::ready(Ok(bytes))
        },
    ));

    let plan = report.plan.unwrap();
    let global = plan.configurations.last().unwrap();
    assert_eq!(
        *mount_cwds.lock().unwrap(),
        [root, first_child, global.cwd.clone()]
    );
}

#[test]
fn repository_mount_paths_include_external_destinations() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("repo");
    let child = root.join("sub");
    let external_cache = temp.path().join("home/agent/.npm");
    fs::create_dir_all(&child).unwrap();

    let paths = repository_mount_paths(
        &root,
        &child,
        &[
            mount_at("./target"),
            mount_at("../shared/out"),
            mount_at(root.join("other")),
            mount_at(&external_cache),
            mount_at(temp.path().join("repo-sibling")),
        ],
    );

    assert_eq!(
        paths,
        Some(BTreeSet::from([
            PathBuf::from("sub/target"),
            PathBuf::from("shared/out"),
            PathBuf::from("other"),
            external_cache,
            temp.path().join("repo-sibling"),
        ]))
    );
}

#[test]
fn repository_mount_paths_are_unknown_without_complete_destinations() {
    let root = Path::new("/work/repo");
    assert_eq!(repository_mount_paths(root, root, &[]), None);
    assert_eq!(
        repository_mount_paths(root, root, &[mount_at("./target"), mount_at("")]),
        None
    );
}

#[cfg(unix)]
#[test]
fn repository_mount_paths_accept_symlink_resolved_destinations() {
    let temp = tempfile::tempdir().unwrap();
    let real = temp.path().join("real");
    fs::create_dir_all(real.join("repo")).unwrap();
    std::os::unix::fs::symlink(&real, temp.path().join("link")).unwrap();
    let root = temp.path().join("link/repo");
    let canonical_target = fs::canonicalize(&root).unwrap().join("target");

    assert_eq!(
        repository_mount_paths(&root, &root, &[mount_at(canonical_target)]),
        Some(BTreeSet::from([PathBuf::from("target")]))
    );
}

#[test]
fn plan_rejects_duplicate_repository_working_or_cache_directories() {
    let temp = tempfile::tempdir().unwrap();
    let repo = source(temp.path(), "github.com", "warp", "client");
    let key = RepoCacheKey::derive(&repo.identity);
    let configuration = CacheConfiguration {
        scope: CacheScope::Repository {
            name: repo.name,
            key,
        },
        cwd: repo.cwd,
        relative_cache_dir: PathBuf::from("repos/key"),
        modes: vec!["cargo".to_owned()],
    };
    let global = CacheConfiguration {
        scope: CacheScope::Global,
        cwd: temp.path().join("scratch"),
        relative_cache_dir: PathBuf::from("shared"),
        modes: vec!["cargo".to_owned()],
    };

    assert!(
        CacheSetupPlan::try_new(
            temp.path().join("cache"),
            vec![configuration.clone(), configuration, global],
        )
        .is_err()
    );
}

#[test]
fn shared_success_replaces_complete_repo_env_overlay() {
    let temp = tempfile::tempdir().unwrap();
    let report = block_on(setup_cache(
        temp.path().join("cache"),
        vec![source(temp.path(), "github.com", "warp", "client")],
        Vec::new(),
        move |command| {
            futures::future::ready(Ok(if is_detect(&command) {
                response(&["cargo"], &[], &[])
            } else if is_global(&command) {
                response(&["cargo"], &[("GLOBAL", "yes")], &[])
            } else {
                response(&["cargo"], &[("REPO", "yes")], &[])
            }))
        },
    ));
    assert_eq!(
        report.add_envs,
        BTreeMap::from([("GLOBAL".to_owned(), "yes".to_owned())])
    );
}

#[test]
fn shared_failure_keeps_canonical_repo_env_overlay() {
    let temp = tempfile::tempdir().unwrap();
    let report = block_on(setup_cache(
        temp.path().join("cache"),
        vec![source(temp.path(), "github.com", "warp", "client")],
        Vec::new(),
        move |command| {
            futures::future::ready(if is_detect(&command) {
                Ok(response(&["cargo"], &[], &[]))
            } else if is_global(&command) {
                Err(CacheSetupError::Timeout)
            } else {
                Ok(response(&["cargo"], &[("REPO", "yes")], &[]))
            })
        },
    ));
    assert_eq!(
        report.add_envs,
        BTreeMap::from([("REPO".to_owned(), "yes".to_owned())])
    );
}

#[test]
fn only_successful_real_mounts_contribute_usage_paths() {
    let temp = tempfile::tempdir().unwrap();
    let cache_root = temp.path().join("cache");
    let mounted_path = cache_root.join("repos/real/target");
    let mounted_path_json = serde_json::to_value(&mounted_path).unwrap();
    let report = block_on(setup_cache(
        cache_root.clone(),
        vec![source(temp.path(), "github.com", "warp", "client")],
        Vec::new(),
        move |command| {
            futures::future::ready(if is_detect(&command) {
                Ok(br#"{"input":{"modes":["rust"]},"output":{"mounts":[{"cache_hit":true,"cache_path":"/dry-run","mount_path":"./target","mode":"rust"}]}}"#.to_vec())
            } else if is_global(&command) {
                Err(CacheSetupError::Timeout)
            } else {
                Ok(serde_json::to_vec(&serde_json::json!({
                    "output": {"mounts": [{
                        "cache_hit": false,
                        "cache_path": mounted_path_json,
                        "mount_path": "/work/target",
                        "mode": "rust"
                    }]}
                }))
                .unwrap())
            })
        },
    ));

    assert_eq!(report.degradations().count(), 1);
    assert_eq!(
        report.mounted_paths,
        [Mount {
            mode: "rust".to_owned(),
            cache_path: mounted_path,
            mount_path: PathBuf::from("/work/target"),
            cache_hit: false,
        }]
    );
    let usage = report.cache_usage(&cache_root.join("child/..")).unwrap();
    assert_eq!(
        usage,
        [crate::metadata::CacheUsage {
            path: PathBuf::from("repos/real/target"),
            cache_framework: Some("rust".to_owned()),
            mount_target: vec!["/work/target".to_owned()],
        }]
    );
    crate::metadata::write_cache_metadata(&cache_root, usage).unwrap();
    let document: serde_json::Value =
        serde_json::from_slice(&fs::read(cache_root.join(".ns/cache-metadata.json")).unwrap())
            .unwrap();
    assert_eq!(
        document["user_request"],
        serde_json::json!({"repos/real/target": {"source": "warp", "cache_framework": "rust", "mount_target": ["/work/target"]}})
    );
}

#[test]
fn no_detected_modes_still_allows_additional_usage_metadata() {
    let temp = tempfile::tempdir().unwrap();
    let cache_root = temp.path().join("cache");
    let report = block_on(setup_cache(
        cache_root.clone(),
        vec![source(temp.path(), "github.com", "warp", "client")],
        Vec::new(),
        |_command| futures::future::ready(Ok(response(&[], &[], &[]))),
    ));
    assert!(report.plan.is_none());
    assert!(report.mounted_paths.is_empty());

    crate::metadata::write_cache_metadata(
        &cache_root,
        report
            .cache_usage(&cache_root)
            .unwrap()
            .into_iter()
            .chain([crate::metadata::CacheUsage {
                path: PathBuf::from("git-mirrors"),
                cache_framework: Some("git".to_owned()),
                mount_target: Vec::new(),
            }]),
    )
    .unwrap();

    let document: serde_json::Value =
        serde_json::from_slice(&fs::read(cache_root.join(".ns/cache-metadata.json")).unwrap())
            .unwrap();
    assert_eq!(
        document["user_request"],
        serde_json::json!({"git-mirrors": {"source": "warp", "cache_framework": "git", "mount_target": []}})
    );
}

#[test]
fn usage_ignores_mounts_without_complete_paths() {
    let root = tempfile::tempdir().unwrap();
    let report = CacheSetupReport {
        mounted_paths: vec![
            Mount {
                mode: "rust".to_owned(),
                cache_path: PathBuf::new(),
                mount_path: PathBuf::from("/work/target"),
                cache_hit: false,
            },
            Mount {
                mode: "go".to_owned(),
                cache_path: root.path().join("cache"),
                mount_path: PathBuf::new(),
                cache_hit: false,
            },
        ],
        ..CacheSetupReport::default()
    };

    assert!(report.cache_usage(root.path()).unwrap().is_empty());
}

#[test]
fn usage_rejects_mounts_outside_cache_volume() {
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let report = CacheSetupReport {
        mounted_paths: vec![Mount {
            mode: "rust".to_owned(),
            cache_path: outside.path().join("target"),
            mount_path: PathBuf::from("/work/target"),
            cache_hit: false,
        }],
        ..CacheSetupReport::default()
    };

    assert!(matches!(
        report.cache_usage(root.path()),
        Err(crate::metadata::CacheMetadataError::InvalidPath)
    ));
}
#[test]
fn repo_env_conflict_resolves_by_key_order() {
    let temp = tempfile::tempdir().unwrap();
    let repositories = vec![
        source(temp.path(), "github.com", "warp", "one"),
        source(temp.path(), "github.com", "warp", "two"),
    ];
    let keys = repositories
        .iter()
        .map(|repo| (RepoCacheKey::derive(&repo.identity), repo.cwd.clone()))
        .collect::<BTreeMap<_, _>>();
    let winning_cwd = keys.last_key_value().unwrap().1.clone();
    let report = block_on(setup_cache(
        temp.path().join("cache"),
        repositories,
        Vec::new(),
        move |command| {
            let value = if command.get_current_dir() == Some(winning_cwd.as_path()) {
                "winner"
            } else {
                "earlier"
            };
            futures::future::ready(if is_detect(&command) {
                Ok(response(&["cargo"], &[], &[]))
            } else if is_global(&command) {
                Err(CacheSetupError::Timeout)
            } else {
                Ok(response(&["cargo"], &[("VALUE", value)], &[]))
            })
        },
    ));
    assert_eq!(report.add_envs["VALUE"], "winner");
}

#[test]
fn invalid_env_names_are_rejected_individually() {
    assert!(is_valid_env_name("VALID_1"));
    assert!(is_valid_env_name("_ALSO_VALID"));
    assert!(!is_valid_env_name(""));
    assert!(!is_valid_env_name("1INVALID"));
    assert!(!is_valid_env_name("BAD-NAME"));

    let temp = tempfile::tempdir().unwrap();
    let report = block_on(setup_cache(
        temp.path().join("cache"),
        vec![source(temp.path(), "github.com", "warp", "client")],
        Vec::new(),
        move |command| {
            futures::future::ready(Ok(if is_detect(&command) {
                response(&["cargo"], &[], &[])
            } else if is_global(&command) {
                response(
                    &["cargo"],
                    &[("BAD-NAME", "ignored"), ("GOOD", "kept")],
                    &[],
                )
            } else {
                response(&["cargo"], &[], &[])
            }))
        },
    ));
    assert_eq!(
        report.add_envs,
        BTreeMap::from([("GOOD".to_owned(), "kept".to_owned())])
    );
}

#[test]
fn hit_miss_aggregation_retains_zero_mount_modes() {
    let response = MountResponse {
        input: MountInput::default(),
        output: MountOutput {
            mounts: vec![
                Mount {
                    mode: "cargo".to_owned(),
                    cache_path: PathBuf::new(),
                    mount_path: PathBuf::new(),
                    cache_hit: true,
                },
                Mount {
                    mode: "cargo".to_owned(),
                    cache_path: PathBuf::new(),
                    mount_path: PathBuf::new(),
                    cache_hit: false,
                },
                Mount {
                    mode: "unknown".to_owned(),
                    cache_path: PathBuf::new(),
                    mount_path: PathBuf::new(),
                    cache_hit: true,
                },
            ],
            ..MountOutput::default()
        },
    };
    let stats = aggregate_mode_stats(&["cargo".to_owned(), "go".to_owned()], &response);
    assert_eq!(stats["cargo"].cache_hits, 1);
    assert_eq!(stats["cargo"].cache_misses, 1);
    assert_eq!(stats["go"].cache_hits, 0);
    assert_eq!(stats["go"].cache_misses, 0);
    assert_eq!(stats["unknown"].cache_hits, 1);
}

#[test]
fn scratch_directories_are_unique_0700_outside_repo_and_retained() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir(&repo).unwrap();
    let first = create_retained_scratch_directory([repo.as_path()].into_iter()).unwrap();
    let second = create_retained_scratch_directory([repo.as_path()].into_iter()).unwrap();
    assert_ne!(first, second);
    assert!(!first.starts_with(&repo));
    assert!(first.exists());
    assert!(second.exists());
    assert!(
        first
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("warp-spacectl-")
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            fs::metadata(&first).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }
}

/// A budget no spawn or immediate exit can plausibly exceed, used by the tests that classify a
/// finished process. They assert on the classification, not on the clock, so the timeout must
/// never be the thing that wins the race — process-spawn latency varies by orders of magnitude
/// under load, and a tight budget made this suite flaky on Windows CI.
const UNREACHABLE_TIMEOUT: Duration = Duration::from_secs(300);

#[test]
fn process_runner_classifies_spawn_failed() {
    let result = block_on(run_command_with_timeout(
        Command::new_with_process_group("/definitely/missing/spacectl"),
        UNREACHABLE_TIMEOUT,
    ));
    assert_eq!(result, Err(CacheSetupError::SpawnFailed));
}

#[test]
fn process_runner_classifies_nonzero_exit() {
    let mut nonzero = Command::new_with_process_group("sh");
    nonzero.args([
        "-c",
        "printf '\\377mount output\\n'; printf 'mount failed\\n' >&2; exit 17",
    ]);
    let error = block_on(run_command_with_timeout(nonzero, UNREACHABLE_TIMEOUT)).unwrap_err();

    assert_eq!(
        error,
        CacheSetupError::NonzeroExit {
            exit_code: Some(17),
            stdout: "\u{fffd}mount output".to_owned(),
            stderr: "mount failed".to_owned(),
        }
    );
    assert_eq!(
        error.to_string(),
        "spacectl exited unsuccessfully (exit code Some(17)): stdout: \u{fffd}mount output; stderr: mount failed"
    );
}

#[test]
fn process_runner_bounds_failure_output() {
    let mut nonzero = Command::new_with_process_group("sh");
    nonzero.args([
        "-c",
        "printf 'out%4097s' ''; printf 'err%4097s' '' >&2; exit 17",
    ]);

    let error = block_on(run_command_with_timeout(nonzero, UNREACHABLE_TIMEOUT)).unwrap_err();

    assert_eq!(
        error,
        CacheSetupError::NonzeroExit {
            exit_code: Some(17),
            stdout: "out\n[stdout truncated]".to_owned(),
            stderr: "err\n[stderr truncated]".to_owned(),
        }
    );
}

#[test]
fn process_runner_classifies_timeout() {
    // This must stay a shell builtin loop rather than a shelled-out `sleep`: process-group kill
    // is Unix-only (see the `TODO(roland)` in `Command::new_with_process_group`), so on Windows a
    // subprocess spawned by `sh` could survive when only the immediate `sh` process is killed.
    let mut timeout = Command::new_with_process_group("sh");
    timeout.args(["-c", "while :; do :; done"]);
    assert_eq!(
        block_on(run_command_with_timeout(
            timeout,
            Duration::from_millis(100)
        )),
        Err(CacheSetupError::Timeout)
    );
}

#[cfg(unix)]
#[test]
fn timeout_returns_bounded_when_descendant_keeps_stdout_open() {
    let mut command = Command::new_with_process_group("sh");
    command.args(["-c", "sleep 5 &"]);
    let started = Instant::now();
    let result = block_on(run_command_with_timeout(
        command,
        Duration::from_millis(100),
    ));

    assert_eq!(result, Err(CacheSetupError::Timeout));
    assert!(started.elapsed() < Duration::from_secs(1));
}

#[test]
fn cache_setup_error_variants_have_expected_is_actionable_classification() {
    assert!(!CacheSetupError::RootCreationFailed.is_actionable());
    assert!(!CacheSetupError::SpawnFailed.is_actionable());
    assert!(
        !CacheSetupError::NonzeroExit {
            exit_code: Some(1),
            stdout: String::new(),
            stderr: String::new(),
        }
        .is_actionable()
    );
    assert!(!CacheSetupError::Timeout.is_actionable());
    assert!(CacheSetupError::JsonParseFailed.is_actionable());
    assert!(CacheSetupError::EnvExportFailed.is_actionable());
    assert!(CacheSetupError::PlanInvariantFailed.is_actionable());
}

#[test]
fn failure_categories_are_preserved() {
    let temp = tempfile::tempdir().unwrap();
    for error in [
        CacheSetupError::SpawnFailed,
        CacheSetupError::NonzeroExit {
            exit_code: Some(17),
            stdout: "mount output".to_owned(),
            stderr: "mount failed".to_owned(),
        },
        CacheSetupError::Timeout,
    ] {
        let report = block_on(setup_cache(
            temp.path().join(format!("cache-{}", error.kind())),
            vec![source(
                temp.path(),
                "github.com",
                "warp",
                &format!("repo-{}", error.kind()),
            )],
            Vec::new(),
            {
                let error = error.clone();
                move |_| futures::future::ready(Err(error.clone()))
            },
        ));
        assert_eq!(report.invocations[0].error.as_ref(), Some(&error));
    }

    let cache_root_file = temp.path().join("cache-file");
    fs::write(&cache_root_file, "not a directory").unwrap();
    let report = block_on(setup_cache(
        cache_root_file,
        vec![source(temp.path(), "github.com", "warp", "root-failure")],
        Vec::new(),
        |_| futures::future::ready(Ok(Vec::new())),
    ));
    assert_eq!(
        report.invocations[0].error,
        Some(CacheSetupError::RootCreationFailed)
    );
}

#[test]
fn queued_executor_can_return_each_failure_category() {
    let temp = tempfile::tempdir().unwrap();
    let queue = Arc::new(Mutex::new(VecDeque::from([
        Err(CacheSetupError::JsonParseFailed),
        Err(CacheSetupError::Timeout),
    ])));
    let report = block_on(setup_cache(
        temp.path().join("cache"),
        vec![
            source(temp.path(), "github.com", "warp", "one"),
            source(temp.path(), "github.com", "warp", "two"),
        ],
        Vec::new(),
        {
            let queue = Arc::clone(&queue);
            move |_| futures::future::ready(queue.lock().unwrap().pop_front().unwrap())
        },
    ));
    assert_eq!(report.invocations.len(), 2);
    assert_eq!(
        report.invocations[0].error,
        Some(CacheSetupError::JsonParseFailed)
    );
    assert_eq!(report.invocations[1].error, Some(CacheSetupError::Timeout));
}
