use std::path::{Path, PathBuf};

use warpui::{App, SingletonEntity};
use watcher::BulkFilesystemWatcherEvent;

use super::{
    ContentStamps, KubeContextModel, KubeconfigModel, kubeconfig_files, touches,
    windows_home_is_unambiguous,
};

#[test]
fn test_kubeconfig_files_defaults_to_home_kube_config() {
    let home = Path::new("/home/user");
    let expected = vec![PathBuf::from("/home/user/.kube/config")];
    assert_eq!(kubeconfig_files(None, home), Some(expected.clone()));
    assert_eq!(kubeconfig_files(Some(""), home), Some(expected));
}

#[cfg(unix)]
#[test]
fn test_kubeconfig_files_keeps_kubeconfig_order() {
    assert_eq!(
        kubeconfig_files(Some("/b/config:/a/config::"), Path::new("/home/user")),
        Some(vec![PathBuf::from("/b/config"), PathBuf::from("/a/config")])
    );
}

#[cfg(unix)]
#[test]
fn test_kubeconfig_files_drops_repeats_like_kubectl() {
    assert_eq!(
        kubeconfig_files(
            Some("/b/config:/a/config:/b/config"),
            Path::new("/home/user")
        ),
        Some(vec![PathBuf::from("/b/config"), PathBuf::from("/a/config")])
    );
}

#[cfg(unix)]
#[test]
fn test_kubeconfig_files_rejects_relative_entries() {
    assert_eq!(
        kubeconfig_files(Some("/a/config:dev/config"), Path::new("/home/user")),
        None
    );
}

#[test]
fn test_touches_matches_written_and_renamed_files() {
    let paths = [PathBuf::from("/home/user/.kube/config")];

    let modified = BulkFilesystemWatcherEvent {
        modified: [PathBuf::from("/home/user/.kube/config")].into(),
        ..Default::default()
    };
    assert!(touches(&paths, &modified));

    // kubectl writes a temp file and renames it over the kubeconfig.
    let renamed = BulkFilesystemWatcherEvent {
        moved: [(
            PathBuf::from("/home/user/.kube/config"),
            PathBuf::from("/home/user/.kube/config.lock"),
        )]
        .into(),
        ..Default::default()
    };
    assert!(touches(&paths, &renamed));

    let unrelated = BulkFilesystemWatcherEvent {
        added: [PathBuf::from("/home/user/.kube/cache")].into(),
        ..Default::default()
    };
    assert!(!touches(&paths, &unrelated));
}

#[test]
fn test_kubeconfig_model_is_shared_while_held_and_dropped_after() {
    App::test((), |mut app| async move {
        app.add_singleton_model(KubeContextModel::new_for_test);
        // A path kubectl cannot read, so the model's one fetch finds no context.
        let key = vec![PathBuf::from("/nonexistent-kube-test/config")];
        let subscribe = |app: &mut App| {
            KubeContextModel::handle(app).update(app, |models, ctx| {
                models.subscribe(&key, Some(String::new()), ctx)
            })
        };

        let first = subscribe(&mut app);
        let second = subscribe(&mut app);
        assert_eq!(first.id(), second.id());

        let weak = first.downgrade();
        drop(first);
        drop(second);
        assert!(app.read(|ctx| weak.upgrade(ctx)).is_none());
    });
}

#[cfg(unix)]
#[test]
fn test_symlinked_kubeconfig_is_affected_by_edits_to_its_target() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("dotfiles-kubeconfig");
    std::fs::write(&target, "").unwrap();
    let link = dir.path().join("config");
    std::os::unix::fs::symlink(&target, &link).unwrap();

    let key = vec![link.clone()];
    let paths = super::watch_paths(&key);
    assert!(paths.contains(&link));
    assert!(paths.contains(&target.canonicalize().unwrap()));

    let edited_target = BulkFilesystemWatcherEvent {
        modified: [target.canonicalize().unwrap()].into(),
        ..Default::default()
    };
    assert!(touches(&paths, &edited_target));
}

/// A model for `key` that counts fetches instead of running `kubectl`, so tests drive its state.
fn idle_model(app: &mut App, key: Vec<PathBuf>) -> warpui::ModelHandle<KubeconfigModel> {
    app.add_singleton_model(KubeContextModel::new_for_test);
    KubeContextModel::handle(app).update(app, |models, ctx| {
        models.subscribe(&key, Some(String::new()), ctx)
    })
}

#[test]
fn test_failed_kubectl_run_is_reported_until_one_succeeds() {
    App::test((), |mut app| async move {
        let model = idle_model(
            &mut app,
            vec![PathBuf::from("/nonexistent-kube-test/config")],
        );
        model.update(&mut app, |model, ctx| {
            model.apply_fetch_result(Err(()), ctx);
            assert!(model.failed());

            model.apply_fetch_result(Ok(Some("dev".to_owned())), ctx);
            assert!(!model.failed());
            assert_eq!(model.current_context(), Some(Some("dev")));
        });
    });
}

#[test]
fn test_watch_follows_kubeconfig_dirs_as_they_are_created_and_recreated() {
    App::test((), |mut app| async move {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        let kube_dir = root.join("work").join("k8s");
        let model = idle_model(&mut app, vec![kube_dir.join("config")]);
        let fs_event = |app: &mut App| {
            model.update(app, |model, ctx| {
                let watcher = model.watcher.clone();
                model.handle_fs_event(watcher, &BulkFilesystemWatcherEvent::default(), ctx);
            });
        };
        let watched = |app: &App, dir: &Path| {
            model.read(app, |model, _| model.watched_dirs.contains_key(dir))
        };
        assert!(watched(&app, &root));

        // Two missing levels: the watch moves down as each one is created.
        std::fs::create_dir(root.join("work")).unwrap();
        fs_event(&mut app);
        assert!(watched(&app, &root.join("work")));
        std::fs::create_dir(&kube_dir).unwrap();
        fs_event(&mut app);
        assert!(watched(&app, &kube_dir));

        // A deleted and recreated directory is watched again.
        std::fs::remove_dir(&kube_dir).unwrap();
        fs_event(&mut app);
        assert!(!watched(&app, &kube_dir));
        std::fs::create_dir(&kube_dir).unwrap();
        fs_event(&mut app);
        assert!(watched(&app, &kube_dir));
    });
}

#[cfg(unix)]
#[test]
fn test_missing_kubeconfig_matches_events_under_its_resolved_dir() {
    // macOS reports `/tmp/x` as `/private/tmp/x`, even for a file that doesn't exist yet.
    let dir = tempfile::tempdir().unwrap();
    let real_dir = dir.path().join("real");
    std::fs::create_dir(&real_dir).unwrap();
    let link_dir = dir.path().join("link");
    std::os::unix::fs::symlink(&real_dir, &link_dir).unwrap();

    let paths = super::watch_paths(&vec![link_dir.join("config")]);
    let created = BulkFilesystemWatcherEvent {
        added: [real_dir.canonicalize().unwrap().join("config")].into(),
        ..Default::default()
    };
    assert!(touches(&paths, &created));
}

#[test]
fn test_prompt_refetches_a_kubeconfig_changed_without_a_watch_event() {
    App::test((), |mut app| async move {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config");
        std::fs::write(&config, "current-context: dev\n").unwrap();
        let model = idle_model(&mut app, vec![config.clone()]);
        model.update(&mut app, |model, ctx| {
            assert_eq!(model.fetches_for_test(), 1);
            model.on_prompt(None, ctx);
            assert_eq!(
                model.fetches_for_test(),
                1,
                "unchanged files are not refetched"
            );

            // E.g. on Linux, `mv` from another directory gives the watch no event.
            std::fs::write(&config, "current-context: production\n").unwrap();
            model.on_prompt(None, ctx);
            assert_eq!(model.fetches_for_test(), 2);
        });
    });
}

#[test]
fn test_failed_kubectl_run_is_retried_once_a_minute_not_every_prompt() {
    App::test((), |mut app| async move {
        let model = idle_model(
            &mut app,
            vec![PathBuf::from("/nonexistent-kube-test/config")],
        );
        model.update(&mut app, |model, ctx| {
            model.apply_fetch_result(Err(()), ctx);
            model.on_prompt(None, ctx);
            assert_eq!(model.fetches_for_test(), 1);

            model.failed_at = Some(instant::Instant::now() - super::FAILED_FETCH_RETRY);
            model.on_prompt(Some("/opt/kube/bin".to_owned()), ctx);
            assert_eq!(model.fetches_for_test(), 2);
            assert_eq!(model.path_env.as_deref(), Some("/opt/kube/bin"));
        });
    });
}

#[test]
fn test_windows_home_counts_only_when_every_home_variable_agrees() {
    let home = Path::new(r"C:\Users\me");
    assert!(windows_home_is_unambiguous(
        home,
        Some(r"C:\Users\me"),
        Some("C:"),
        Some(r"\Users\me"),
        Some(r"C:\Users\me")
    ));
    // kubectl reads none of these when none is set.
    assert!(!windows_home_is_unambiguous(home, None, None, None, None));
    // Windows paths ignore case, separator style and a trailing separator.
    assert!(windows_home_is_unambiguous(
        home,
        Some("c:/users/ME/"),
        None,
        None,
        Some(r"C:\Users\me")
    ));
    // kubectl would read %HOME%\.kube\config or %HOMEDRIVE%%HOMEPATH%\.kube\config first.
    assert!(!windows_home_is_unambiguous(
        home,
        Some(r"D:\home"),
        None,
        None,
        Some(r"C:\Users\me")
    ));
    assert!(!windows_home_is_unambiguous(
        home,
        None,
        Some("H:"),
        Some(r"\"),
        Some(r"C:\Users\me")
    ));
    // %USERPROFILE% is kubectl's last choice, but still its choice when it is the only one set.
    assert!(!windows_home_is_unambiguous(
        home,
        None,
        None,
        None,
        Some(r"D:\Profiles\me")
    ));
    // HOMEDRIVE without HOMEPATH is not a path kubectl uses.
    assert!(windows_home_is_unambiguous(
        home,
        None,
        Some("H:"),
        None,
        Some(r"C:\Users\me")
    ));
}

#[test]
fn test_prompt_refetches_a_same_size_edit() {
    App::test((), |mut app| async move {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config");
        std::fs::write(&config, "current-context: dev\n").unwrap();
        let model = idle_model(&mut app, vec![config.clone()]);
        let mtime = std::fs::metadata(&config).unwrap().modified().unwrap();
        // `dev` -> `stg` in place within one mtime tick: same inode, size and mtime.
        std::fs::write(&config, "current-context: stg\n").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&config)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        model.update(&mut app, |model, ctx| {
            model.on_prompt(None, ctx);
            assert_eq!(model.fetches_for_test(), 2);
        });
    });
}

#[test]
fn test_settled_kubeconfig_is_not_reread_while_its_stat_is_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config");
    std::fs::write(&config, "current-context: dev\n").unwrap();
    std::fs::File::options()
        .write(true)
        .open(&config)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(3600))
        .unwrap();
    let key = vec![config.clone()];
    let mut stamps = ContentStamps::default();
    let first = stamps.stamp(&key);
    // A cached hash that a read would not reproduce shows the file wasn't read again.
    stamps.reads.get_mut(&config).unwrap().hash ^= 1;
    assert_ne!(stamps.stamp(&key), first);
}

#[cfg(unix)]
#[test]
fn test_rewrite_with_a_restored_mtime_is_refetched() {
    App::test((), |mut app| async move {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config");
        std::fs::write(&config, "current-context: dev\n").unwrap();
        let an_hour_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        let set_mtime = |mtime| {
            std::fs::File::options()
                .write(true)
                .open(&config)
                .unwrap()
                .set_modified(mtime)
                .unwrap();
        };
        set_mtime(an_hour_ago);
        let model = idle_model(&mut app, vec![config.clone()]);
        std::fs::write(&config, "current-context: stg\n").unwrap();
        set_mtime(an_hour_ago);
        model.update(&mut app, |model, ctx| {
            model.on_prompt(None, ctx);
            assert_eq!(model.fetches_for_test(), 2);
        });
    });
}

#[cfg(unix)]
#[test]
fn test_fifo_kubeconfig_is_not_read() {
    App::test((), |mut app| async move {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("config");
        let status = command::blocking::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(status.success());
        // Reading a FIFO with no writer would block the UI thread forever.
        let model = idle_model(&mut app, vec![fifo]);
        model.update(&mut app, |model, ctx| {
            model.on_prompt(None, ctx);
            assert_eq!(model.fetches_for_test(), 1);
        });
    });
}

#[test]
fn test_result_of_a_superseded_fetch_is_ignored() {
    App::test((), |mut app| async move {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config");
        std::fs::write(&config, "current-context: dev\n").unwrap();
        let model = idle_model(&mut app, vec![config.clone()]);
        model.update(&mut app, |model, ctx| {
            let superseded = model.fetch_generation;
            model.fetch(ctx);
            model.finish_fetch(superseded, Err(()), ctx);
            assert!(!model.failed());

            let current = model.fetch_generation;
            model.finish_fetch(current, Ok(Some("dev".to_owned())), ctx);
            assert_eq!(model.current_context(), Some(Some("dev")));
        });
    });
}

#[test]
fn test_watch_event_for_an_unchanged_kubeconfig_does_not_refetch() {
    App::test((), |mut app| async move {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().canonicalize().unwrap().join("config");
        std::fs::write(&config, "current-context: dev\n").unwrap();
        let model = idle_model(&mut app, vec![config.clone()]);
        let touched = BulkFilesystemWatcherEvent {
            modified: [config.clone()].into(),
            ..Default::default()
        };
        let fs_event = |app: &mut App| {
            model.update(app, |model, ctx| {
                let watcher = model.watcher.clone();
                model.handle_fs_event(watcher, &touched, ctx);
            });
        };
        // kubectl's later write steps (e.g. removing the lock file) change nothing.
        fs_event(&mut app);
        assert_eq!(model.read(&app, |model, _| model.fetches_for_test()), 1);

        std::fs::write(&config, "current-context: production\n").unwrap();
        fs_event(&mut app);
        assert_eq!(model.read(&app, |model, _| model.fetches_for_test()), 2);
    });
}
