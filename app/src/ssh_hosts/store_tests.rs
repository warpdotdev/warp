use warpui::{App, ModelHandle};

use super::*;

fn host(id: &str, hostname: &str) -> SshHost {
    SshHost {
        id: id.to_string(),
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

fn setup_model(app: &mut App, dir: &Path) -> ModelHandle<SshHostsModel> {
    let hosts_file = dir.join("warp").join("ssh_hosts.toml");
    let ssh_config = dir.join("ssh_config");
    app.add_singleton_model(move |_| SshHostsModel::new(hosts_file, Some(ssh_config)))
}

#[test]
fn upsert_and_delete_persist_to_disk() {
    App::test((), |mut app| async move {
        let dir = tempfile::tempdir().unwrap();
        let model = setup_model(&mut app, dir.path());

        model.update(&mut app, |model, ctx| {
            model.reload(ctx);
            model.upsert(host("a", "a.example.com"), ctx).unwrap();
            model.upsert(host("b", "b.example.com"), ctx).unwrap();
            model.upsert(host("a", "renamed.example.com"), ctx).unwrap();
        });

        let hosts_file = model.read(&app, |model, _| model.hosts_file().to_path_buf());
        let (on_disk, needs_ids) = read_hosts_file(&hosts_file).unwrap();
        assert!(!needs_ids);
        assert_eq!(
            on_disk,
            vec![host("a", "renamed.example.com"), host("b", "b.example.com")]
        );

        model.update(&mut app, |model, ctx| {
            model.delete("a", ctx).unwrap();
        });
        let (on_disk, _) = read_hosts_file(&hosts_file).unwrap();
        assert_eq!(on_disk, vec![host("b", "b.example.com")]);
    });
}

#[test]
fn reload_reads_hand_written_file_and_assigns_ids() {
    App::test((), |mut app| async move {
        let dir = tempfile::tempdir().unwrap();
        let model = setup_model(&mut app, dir.path());
        let hosts_file = model.read(&app, |model, _| model.hosts_file().to_path_buf());
        std::fs::create_dir_all(hosts_file.parent().unwrap()).unwrap();
        std::fs::write(
            &hosts_file,
            "[[hosts]]\nhostname = \"box.local\"\nuser = \"me\"\nport = 2222\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("ssh_config"), "Host from-config\n").unwrap();

        model.update(&mut app, |model, ctx| model.reload(ctx));

        model.read(&app, |model, _| {
            assert_eq!(model.load_error(), None);
            assert_eq!(model.hosts().len(), 1);
            let saved = &model.hosts()[0];
            assert!(!saved.id.is_empty());
            assert_eq!(saved.summary(), "me@box.local:2222");
            assert_eq!(model.config_hosts().len(), 1);
            assert_eq!(model.config_hosts()[0].alias, "from-config");
        });

        // The generated id is written back so it stays stable across reloads.
        let saved_id = model.read(&app, |model, _| model.hosts()[0].id.clone());
        let (on_disk, needs_ids) = read_hosts_file(&hosts_file).unwrap();
        assert!(!needs_ids);
        assert_eq!(on_disk[0].id, saved_id);
    });
}

#[test]
fn deleting_a_host_with_a_saved_password_succeeds() {
    App::test((), |mut app| async move {
        app.update(|ctx| warpui_extras::secure_storage::register_noop("test", ctx));
        let dir = tempfile::tempdir().unwrap();
        let model = setup_model(&mut app, dir.path());
        let with_password = SshHost {
            password_saved: true,
            ..host("a", "a.example.com")
        };

        model.update(&mut app, |model, ctx| {
            model.reload(ctx);
            model.upsert(with_password, ctx).unwrap();
            model.delete("a", ctx).unwrap();
            assert!(model.hosts().is_empty());
        });
    });
}

#[test]
fn invalid_file_is_never_overwritten() {
    App::test((), |mut app| async move {
        let dir = tempfile::tempdir().unwrap();
        let model = setup_model(&mut app, dir.path());
        let hosts_file = model.read(&app, |model, _| model.hosts_file().to_path_buf());
        std::fs::create_dir_all(hosts_file.parent().unwrap()).unwrap();
        let broken = "[[hosts]\nhostname = ";
        std::fs::write(&hosts_file, broken).unwrap();

        model.update(&mut app, |model, ctx| {
            model.reload(ctx);
            assert!(model.load_error().is_some());
            assert!(model.upsert(host("a", "a.example.com"), ctx).is_err());
        });

        assert_eq!(std::fs::read_to_string(&hosts_file).unwrap(), broken);
    });
}
