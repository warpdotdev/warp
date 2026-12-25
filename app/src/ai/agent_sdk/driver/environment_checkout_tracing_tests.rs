use std::fs;
use std::path::{Path, PathBuf};

use command::blocking::Command;
use tempfile::TempDir;
use warp_cli::agent::{RepositoryForge, RepositoryHeadRef, RepositoryIdentity};
use warp_cli::environment_checkout::EnvironmentCheckoutArgs;

use super::environment_checkout::run;
use super::environment_checkout_protocol::{CheckoutBatch, CheckoutRequest};

struct Fixture {
    root: PathBuf,
}

impl Fixture {
    fn work(&self) -> PathBuf {
        self.root.join("work")
    }

    fn request(&self, checkout_name: &str, head: Option<RepositoryHeadRef>) -> CheckoutRequest {
        CheckoutRequest {
            source: RepositoryIdentity {
                code_forge: RepositoryForge::GitHub,
                repo_owner: "fixtures".to_owned(),
                repo_name: "source".to_owned(),
            },
            checkout_name: checkout_name.to_owned(),
            head,
            fetch_branch_only: false,
            expected_sha: None,
            remove_origin: false,
            reuse_objects_from: None,
        }
    }

    fn batch(&self, repositories: Vec<CheckoutRequest>) -> CheckoutBatch {
        CheckoutBatch {
            working_dir: self.work(),
            repositories,
        }
    }
}

fn git(cwd: &Path, args: &[&str]) {
    let output = Command::new("git")
        .current_dir(cwd)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@example.com")
        .env("GIT_COMMITTER_NAME", "Fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.com")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn fixture_test(test_name: &str, body: impl FnOnce(&Fixture)) {
    if let Some(root) = std::env::var_os("WARP_TEST_CHECKOUT_TRACING_FIXTURE") {
        body(&Fixture { root: root.into() });
        return;
    }
    let directory = TempDir::new().unwrap();
    let root = directory.path().to_path_buf();
    let origin = root.join("origin.git");
    let seed = root.join("seed");
    let work = root.join("work");
    let home = root.join("home");
    fs::create_dir_all(&origin).unwrap();
    fs::create_dir_all(&seed).unwrap();
    fs::create_dir_all(&work).unwrap();
    fs::create_dir_all(&home).unwrap();
    git(&origin, &["init", "--bare", "-b", "main"]);
    git(&seed, &["init", "-b", "main"]);
    fs::write(seed.join("README.md"), "hello\n").unwrap();
    git(&seed, &["add", "README.md"]);
    git(&seed, &["commit", "-m", "initial"]);
    git(
        &seed,
        &["remote", "add", "origin", origin.to_str().unwrap()],
    );
    git(&seed, &["push", "origin", "main"]);
    let origin_url = url::Url::from_file_path(&origin).unwrap();
    fs::write(
        home.join(".gitconfig"),
        format!("[url \"{origin_url}\"]\n\tinsteadOf = https://github.com/fixtures/source.git\n"),
    )
    .unwrap();
    let mut command = Command::new(std::env::current_exe().unwrap());
    #[cfg(windows)]
    command.creation_flags(0);
    let output = command
        .args([
            "--exact",
            &format!("ai::agent_sdk::driver::environment_checkout_tracing_tests::{test_name}"),
            "--nocapture",
        ])
        .env("WARP_TEST_CHECKOUT_TRACING_FIXTURE", &root)
        .env("HOME", &home)
        .env("GIT_CONFIG_GLOBAL", home.join(".gitconfig"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env(super::environment_preparation::MODE_ENV, "legacy")
        .env(super::environment_preparation::FILE_ENV, "")
        .output()
        .unwrap();
    assert!(
        output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn helper_without_handoff_keeps_checkout_working() {
    fixture_test("helper_without_handoff_keeps_checkout_working", |fixture| {
        let directory = TempDir::new().unwrap();
        let args = EnvironmentCheckoutArgs {
            requests_file: directory.path().join("requests.json"),
            report_file: directory.path().join("report.json"),
            remove_origins_only: false,
            fail_if_target_exists: false,
            legacy_preparation: false,
            managed_azure_devops_credentials: false,
        };
        fs::write(
            &args.requests_file,
            serde_json::to_vec(&fixture.batch(vec![fixture.request("untraced", None)])).unwrap(),
        )
        .unwrap();
        let (_initialization, _parent_context) =
            crate::tracing::init_child_process(&args.requests_file).unwrap();
        run(&args).unwrap();
        assert!(fixture.work().join("untraced/.git").is_dir());
    });
}

#[test]
fn helper_with_expired_handoff_keeps_checkout_working() {
    fixture_test(
        "helper_with_expired_handoff_keeps_checkout_working",
        |fixture| {
            use chrono::{TimeDelta, Utc};

            let directory = TempDir::new().unwrap();
            let args = EnvironmentCheckoutArgs {
                requests_file: directory.path().join("requests.json"),
                report_file: directory.path().join("report.json"),
                remove_origins_only: false,
                fail_if_target_exists: false,
                legacy_preparation: false,
                managed_azure_devops_credentials: false,
            };
            fs::write(
                &args.requests_file,
                serde_json::to_vec(&fixture.batch(vec![fixture.request("untraced", None)]))
                    .unwrap(),
            )
            .unwrap();
            let mut file = tempfile::NamedTempFile::new_in(directory.path()).unwrap();
            serde_json::to_writer(
                &mut file,
                &serde_json::json!({
                    "endpoint": "http://127.0.0.1:1",
                    "credential": {
                        "token": "expired-test-token",
                        "expires_at": Utc::now() - TimeDelta::minutes(1),
                    },
                }),
            )
            .unwrap();
            let handoff_path = directory.path().join("requests.json.otlp");
            file.into_temp_path()
                .persist_noclobber(&handoff_path)
                .unwrap();
            let handoff = tempfile::TempPath::from_path(handoff_path);
            let (_initialization, _parent_context) =
                crate::tracing::init_child_process(&args.requests_file).unwrap();
            assert!(!handoff.exists());
            run(&args).unwrap();
            assert!(fixture.work().join("untraced/.git").is_dir());
        },
    );
}
