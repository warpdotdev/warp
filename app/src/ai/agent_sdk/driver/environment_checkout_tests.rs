use std::collections::HashMap;
use std::io::{BufRead as _, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use std::{fs, thread};

use async_compat::Compat;
use command::Stdio;
use command::blocking::Command;
use futures::executor::block_on;
use instant::Instant;
use opentelemetry::KeyValue;
use opentelemetry::trace::TracerProvider as _;
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::trace::{SdkTracerProvider, SpanData, SpanExporter};
use tempfile::TempDir;
use tracing_subscriber::layer::SubscriberExt as _;
use warp_cli::agent::{RepositoryForge, RepositoryHeadRef, RepositoryIdentity};
use warp_cli::environment_checkout::EnvironmentCheckoutArgs;
use warp_features::FeatureFlag;

use super::super::environment_checkout_protocol::{
    CheckoutBatch, CheckoutFailureKind, CheckoutOutcome, CheckoutReport, CheckoutRequest,
};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use super::{CachedCheckout, attempt_cached_checkout};
use super::{Git, capture, mirror_key, optional_mirror_root, run};

#[test]
#[cfg(unix)]
fn public_checkout_fetches_only_the_pin_without_customer_git_settings() {
    use std::os::unix::fs::PermissionsExt as _;

    fixture_test(
        "public_checkout_fetches_only_the_pin_without_customer_git_settings",
        |fixture| {
            let sha = fixture.pinned();
            let mut request =
                fixture.request("public", Some(RepositoryHeadRef::CommitSha(sha.clone())));
            request.source.repo_owner = "warpdotdev".into();
            request.source.repo_name = "factory-components".into();
            request.expected_sha = Some(sha.clone());
            request.anonymous_public = true;
            let batch = fixture.batch(vec![request]);
            let shim = fixture.root.join("git");
            fs::write(
                &shim,
                format!(
                    r#"#!/bin/sh
PATH="${{PATH#*:}}"
test "$GIT_CONFIG_NOSYSTEM" = 1 && test "$GIT_TERMINAL_PROMPT" = 0 || exit 1
test -z "$GIT_ASKPASS$GIT_CONFIG_COUNT$GITHUB_TOKEN" || exit 1
test "$GIT_ALLOW_PROTOCOL" = https && test "${{HOME%/.git}}" -ef . || exit 1
case " $* " in
  *" fetch "*)
    case "$*" in
      *" https://github.com/warpdotdev/factory-components.git {sha}") ;;
      *) exit 1 ;;
    esac
    GIT_ALLOW_PROTOCOL=file exec git -c 'url.file://{origin}.insteadOf=https://github.com/warpdotdev/factory-components.git' "$@" ;;
  *) exec git "$@" ;;
esac
"#,
                    origin = fixture.origin().display()
                ),
            )
            .unwrap();
            fs::set_permissions(&shim, fs::Permissions::from_mode(0o700)).unwrap();
            // The fixture runs in a dedicated subprocess.
            unsafe {
                std::env::set_var(
                    "PATH",
                    format!(
                        "{}:{}",
                        fixture.root.display(),
                        std::env::var("PATH").unwrap()
                    ),
                );
                std::env::set_var("GIT_ASKPASS", "fixture-askpass");
                std::env::set_var("GIT_CONFIG_COUNT", "1");
                std::env::set_var("GITHUB_TOKEN", "fixture-token");
            }
            let outcomes = checkout_batch(&batch, None).unwrap();
            assert_succeeded(&outcomes);
            assert_eq!(outcomes[0].resolved_head.as_ref(), Some(&sha));
            let target = fixture.work().join("public");
            assert!(target.join("PINNED").is_file());
            let repo = git2::Repository::open(&target).unwrap();
            assert!(repo.head_detached().unwrap());
            assert!(repo.is_shallow());
            assert!(repo.remotes().unwrap().is_empty());
            let repeated = checkout_batch(&batch, None).unwrap();
            assert_eq!(repeated[0].failure, Some(CheckoutFailureKind::Clone));
        },
    );
}

#[test]
fn managed_azure_checkout_fills_a_repo_credential_from_the_host_store() {
    fixture_test(
        "managed_azure_checkout_fills_a_repo_credential_from_the_host_store",
        |fixture| {
            unsafe {
                std::env::set_var("HOME", &fixture.root);
            }
            git(
                &fixture.root,
                &[
                    "config",
                    "--global",
                    "credential.https://dev.azure.com.useHttpPath",
                    "true",
                ],
            );
            git(
                &fixture.root,
                &["config", "--global", "credential.helper", "store"],
            );
            fs::write(
                fixture.root.join(".git-credentials"),
                "https://fixture:fixture-only-secret-not-a-real-token@dev.azure.com\n",
            )
            .unwrap();
            let mut request = fixture.request("azure-source", None);
            request.source.code_forge = RepositoryForge::AzureDevOps;
            request.source.repo_owner = "org/project".to_owned();
            let batch = fixture.batch(vec![request]);
            let outcomes = [CheckoutOutcome {
                request_index: 0,
                failure: Some(CheckoutFailureKind::Clone),
                diagnostics: String::new(),
                duration_ms: 0,
                resolved_head: None,
            }];

            let probe = |managed| {
                block_on(Compat::new(super::collect_failure_identity(
                    &batch, &outcomes, managed,
                )))
            };

            let unmanaged = probe(false);
            assert_eq!(unmanaged.credentials[0].username, None);
            git(
                &fixture.root,
                &[
                    "config",
                    "--global",
                    "credential.helper",
                    "!f() { printf 'quit=true\\n'; }; f",
                ],
            );
            let managed = probe(true);
            assert_eq!(
                managed.credentials[0].checkout_name.as_deref(),
                Some("azure-source"),
            );
            assert_eq!(managed.credentials[0].username.as_deref(), Some("fixture"));
            assert!(
                !serde_json::to_string(&managed)
                    .unwrap()
                    .contains("fixture-only-secret-not-a-real-token")
            );
            assert_eq!(
                git(
                    &fixture.root,
                    &[
                        "config",
                        "--global",
                        "--get",
                        "credential.https://dev.azure.com.useHttpPath"
                    ],
                ),
                "true",
            );
        },
    );
}

#[test]
fn skill_sources_reuse_committed_objects_without_remote_pack_transfer() {
    fixture_test(
        "skill_sources_reuse_committed_objects_without_remote_pack_transfer",
        |fixture| {
            let old = git(&fixture.origin(), &["rev-parse", "main^"]);
            git(
                &fixture.origin(),
                &["update-ref", "refs/heads/shared", &fixture.pinned()],
            );
            git(
                &fixture.origin(),
                &["update-ref", "refs/tags/shared", &fixture.base()],
            );
            git(
                &fixture.origin(),
                &[
                    "-c",
                    "user.name=Fixture",
                    "-c",
                    "user.email=fixture@example.com",
                    "tag",
                    "-a",
                    "-m",
                    "tagged commit",
                    "release",
                    &old,
                ],
            );
            let workspace = fixture.seed();
            fs::write(workspace.join("README"), "edited by setup\n").unwrap();
            fs::write(workspace.join("LOCAL"), "untracked\n").unwrap();
            git(
                &fixture.root,
                &[
                    "config",
                    "--file",
                    fixture.root.join("gitconfig").to_str().unwrap(),
                    "uploadpack.packObjectsHook",
                    "false",
                ],
            );
            let cases = [
                ("default", None, "main", fixture.base(), "current blob\n"),
                (
                    "branch",
                    Some(RepositoryHeadRef::Branch("shared".into())),
                    "HEAD",
                    fixture.pinned(),
                    "current blob\n",
                ),
                (
                    "tag",
                    Some(RepositoryHeadRef::Branch("release".into())),
                    "HEAD",
                    old.clone(),
                    "old blob\n",
                ),
                (
                    "pin",
                    Some(RepositoryHeadRef::CommitSha(old.clone())),
                    "HEAD",
                    old,
                    "old blob\n",
                ),
            ];
            let requests = cases
                .iter()
                .map(|(name, head, _, _, _)| {
                    let mut request = fixture.request(name, head.clone());
                    request.reuse_objects_from = Some(workspace.clone());
                    request
                })
                .collect();

            let outcomes = checkout_batch(&fixture.batch(requests), None).unwrap();

            assert_succeeded(&outcomes);
            for (name, _, head, sha, readme) in cases {
                let target = fixture.work().join(name);
                assert_eq!(git(&target, &["rev-parse", "HEAD"]), sha);
                assert_eq!(git(&target, &["rev-parse", "--abbrev-ref", "HEAD"]), head);
                assert_eq!(fs::read_to_string(target.join("README")).unwrap(), readme);
                assert!(!target.join("LOCAL").exists());
                assert!(!target.join(".git/objects/info/alternates").exists());
            }
            assert_eq!(
                fs::read_to_string(workspace.join("README")).unwrap(),
                "edited by setup\n"
            );
            assert_eq!(git(&workspace, &["rev-parse", "HEAD"]), fixture.pinned());
        },
    );
}

#[test]
fn skill_source_falls_back_when_the_branch_moves_past_workspace_objects() {
    fixture_test(
        "skill_source_falls_back_when_the_branch_moves_past_workspace_objects",
        |fixture| {
            fixture.prepare(fixture.request("workspace", None), false);
            let old = fixture.base();
            git(&fixture.seed(), &["push", "origin", "HEAD:refs/heads/main"]);
            let workspace = fixture.work().join("workspace");
            let mut request = fixture.request(
                "skill-source",
                Some(RepositoryHeadRef::Branch("main".into())),
            );
            request.reuse_objects_from = Some(workspace.clone());

            let outcomes = checkout_batch(&fixture.batch(vec![request]), None).unwrap();

            assert_succeeded(&outcomes);
            let target = fixture.work().join("skill-source");
            assert_eq!(git(&target, &["rev-parse", "HEAD"]), fixture.pinned());
            assert_eq!(
                fs::read_to_string(target.join("PINNED")).unwrap(),
                "hidden object\n"
            );
            assert_eq!(git(&workspace, &["rev-parse", "HEAD"]), old);
        },
    );
}

#[test]
fn skill_source_does_not_reuse_local_objects_when_origin_cannot_confirm_revision() {
    fixture_test(
        "skill_source_does_not_reuse_local_objects_when_origin_cannot_confirm_revision",
        |fixture| {
            fixture.prepare(fixture.request("workspace", None), false);
            let mut request = fixture.request(
                "skill-source",
                Some(RepositoryHeadRef::CommitSha(fixture.base())),
            );
            request.reuse_objects_from = Some(fixture.work().join("workspace"));
            fs::rename(fixture.origin(), fixture.root.join("unavailable")).unwrap();

            let outcomes = checkout_batch(&fixture.batch(vec![request]), None).unwrap();

            assert_eq!(outcomes[0].failure, Some(CheckoutFailureKind::Clone));
            assert!(!fixture.work().join("skill-source").exists());
        },
    );
}

#[test]
fn github_mirrors_are_qualified_by_host_and_instance() {
    let first = CheckoutRequest {
        source: RepositoryIdentity {
            code_forge: RepositoryForge::GitHub,
            git_host: Some("github.company.com".into()),
            code_forge_instance_uid: Some("enterprise".into()),
            repo_owner: "owner".into(),
            repo_name: "repo".into(),
        },
        checkout_name: "repo".into(),
        head: None,
        expected_sha: None,
        fetch_branch_only: false,
        remove_origin: false,
        anonymous_public: false,
        reuse_objects_from: None,
        sparse_paths: Vec::new(),
    };
    let mut second = first.clone();
    second.source.git_host = Some("github.other.com".into());
    assert_ne!(mirror_key(&first), mirror_key(&second));
    let mut replacement = first.clone();
    replacement.source.code_forge_instance_uid = Some("other".into());
    assert_ne!(mirror_key(&first), mirror_key(&replacement));
    assert_eq!(
        super::source_repo(&first).https_clone_url(),
        "https://github.company.com/owner/repo.git"
    );
}

#[test]
fn strict_checkout_preserves_existing_work_and_reports_partial_success() {
    fixture_test(
        "strict_checkout_preserves_existing_work_and_reports_partial_success",
        |fixture| {
            fixture.prepare(fixture.request("existing", None), false);
            let target = fixture.work().join("existing");
            fs::write(target.join("README"), "uncommitted work\n").unwrap();
            let original_config = fs::read(target.join(".git/config")).unwrap();
            let original_refs = git(&target, &["show-ref"]);
            let directory = TempDir::new().unwrap();
            let args = EnvironmentCheckoutArgs {
                requests_file: directory.path().join("requests.json"),
                report_file: directory.path().join("report.json"),
                remove_origins_only: false,
                fail_if_target_exists: true,
                legacy_preparation: false,
                managed_azure_devops_credentials: false,
            };
            let batch = fixture.batch(vec![
                fixture.request(
                    "existing",
                    Some(RepositoryHeadRef::CommitSha(fixture.pinned())),
                ),
                fixture.request("fresh", None),
            ]);
            fs::write(&args.requests_file, serde_json::to_vec(&batch).unwrap()).unwrap();
            assert!(run(&args).is_err());
            let report: CheckoutReport =
                serde_json::from_slice(&fs::read(&args.report_file).unwrap()).unwrap();
            assert_eq!(report.outcomes.len(), 2);
            assert_eq!(report.outcomes[0].request_index, 0);
            assert_eq!(report.outcomes[0].failure, Some(CheckoutFailureKind::Clone));
            assert!(
                report.outcomes[0]
                    .diagnostics
                    .contains("checkout target already exists; choose an unused checkout name")
            );
            assert_eq!(report.outcomes[1].request_index, 1);
            assert_eq!(report.outcomes[1].failure, None);
            assert_eq!(
                git(&fixture.work().join("fresh"), &["rev-parse", "HEAD"]),
                fixture.base()
            );
            assert_eq!(git(&target, &["show-ref"]), original_refs);
            assert_eq!(
                fs::read(target.join(".git/config")).unwrap(),
                original_config
            );
            assert_eq!(
                fs::read_to_string(target.join("README")).unwrap(),
                "uncommitted work\n"
            );
            let mut retry = batch.repositories[0].clone();
            retry.checkout_name = "alternate".to_owned();
            fs::write(
                &args.requests_file,
                serde_json::to_vec(&fixture.batch(vec![retry])).unwrap(),
            )
            .unwrap();
            run(&args).unwrap();
            let report: CheckoutReport =
                serde_json::from_slice(&fs::read(&args.report_file).unwrap()).unwrap();
            assert_eq!(report.outcomes.len(), 1);
            assert_eq!(report.outcomes[0].failure, None);
            assert_eq!(
                git(&fixture.work().join("alternate"), &["rev-parse", "HEAD"]),
                fixture.pinned()
            );
            assert_eq!(git(&target, &["show-ref"]), original_refs);
            assert_eq!(
                fs::read(target.join(".git/config")).unwrap(),
                original_config
            );
            assert_eq!(
                fs::read_to_string(target.join("README")).unwrap(),
                "uncommitted work\n"
            );
        },
    );
}

#[cfg(unix)]
#[test]
fn strict_checkout_rejects_dangling_symlinks_without_removing_them() {
    fixture_test(
        "strict_checkout_rejects_dangling_symlinks_without_removing_them",
        |fixture| {
            let target = fixture.work().join("linked");
            let destination = fixture.root.join("absent");
            std::os::unix::fs::symlink(&destination, &target).unwrap();
            let outcomes = block_on(Compat::new(super::checkout_batch(
                &fixture.batch(vec![fixture.request("linked", None)]),
                None,
                false,
                true,
            )))
            .unwrap();
            assert_eq!(outcomes[0].failure, Some(CheckoutFailureKind::Clone));
            assert!(outcomes[0].diagnostics.contains("target already exists"));
            assert_eq!(fs::read_link(target).unwrap(), destination);
            assert!(!destination.exists());
        },
    );
}

#[test]
fn cleanup_only_preserves_refs_and_reports_failures_without_cloning() {
    fixture_test(
        "cleanup_only_preserves_refs_and_reports_failures_without_cloning",
        |fixture| {
            fixture.prepare(fixture.request("cleanup", None), false);
            fixture.prepare(fixture.request("preserved", None), false);
            let target = fixture.work().join("cleanup");
            let packed = format!(
                "{} refs/remotes/origin/Foo\n{} refs/remotes/origin/foo\n",
                fixture.base(),
                fixture.base()
            );
            fs::write(target.join(".git/packed-refs"), &packed).unwrap();
            fs::write(target.join(".git/config.lock"), "").unwrap();
            let directory = TempDir::new().unwrap();
            let args = EnvironmentCheckoutArgs {
                requests_file: directory.path().join("requests.json"),
                report_file: directory.path().join("report.json"),
                remove_origins_only: true,
                fail_if_target_exists: false,
                legacy_preparation: false,
                managed_azure_devops_credentials: false,
            };
            let batch = fixture.batch(vec![
                fixture.request(
                    "cleanup",
                    Some(RepositoryHeadRef::Branch("missing".to_owned())),
                ),
                fixture.request("not-cloned", None),
            ]);
            fs::write(&args.requests_file, serde_json::to_vec(&batch).unwrap()).unwrap();
            assert!(run(&args).is_err());
            let report: CheckoutReport =
                serde_json::from_slice(&fs::read(&args.report_file).unwrap()).unwrap();
            assert_eq!(
                report
                    .outcomes
                    .iter()
                    .map(|outcome| (outcome.request_index, outcome.failure))
                    .collect::<Vec<_>>(),
                vec![
                    (0, Some(CheckoutFailureKind::RemoveOrigin)),
                    (1, Some(CheckoutFailureKind::RemoveOrigin))
                ]
            );
            assert!(!fixture.work().join("not-cloned").exists());
            fs::remove_file(target.join(".git/config.lock")).unwrap();
            fs::write(
                &args.requests_file,
                serde_json::to_vec(&fixture.batch(vec![batch.repositories[0].clone()])).unwrap(),
            )
            .unwrap();
            run(&args).unwrap();
            run(&args).unwrap();
            assert_eq!(git(&target, &["remote"]), "");
            assert_eq!(
                fs::read_to_string(target.join(".git/packed-refs")).unwrap(),
                packed
            );
            assert_eq!(
                git(
                    &fixture.work().join("preserved"),
                    &["remote", "get-url", "origin"]
                ),
                url::Url::from_file_path(fixture.origin())
                    .unwrap()
                    .to_string()
            );
        },
    );
}

#[test]
fn checkout_io_failures_include_operation_and_underlying_error() {
    let directory = TempDir::new().unwrap();
    let fixture = Fixture {
        root: directory.path().to_owned(),
    };
    let batch = fixture.batch(vec![fixture.request("missing-parent", None)]);
    let target = batch.working_dir.join("missing-parent");
    for remove_origins_only in [false, true] {
        let (expected_kind, context, error) = if remove_origins_only {
            (
                CheckoutFailureKind::RemoveOrigin,
                "could not inspect origin cleanup target",
                fs::symlink_metadata(&target).unwrap_err(),
            )
        } else {
            (
                CheckoutFailureKind::Clone,
                "could not create checkout target",
                fs::create_dir(&target).unwrap_err(),
            )
        };
        let results = block_on(Compat::new(super::checkout_batch(
            &batch,
            None,
            remove_origins_only,
            false,
        )))
        .unwrap();
        assert_eq!(results[0].failure, Some(expected_kind));
        assert!(results[0].diagnostics.contains(context));
        assert!(results[0].diagnostics.contains(&error.to_string()));
    }
}

#[test]
fn git_failures_include_operation_and_status_without_output() {
    fixture_test(
        "git_failures_include_operation_and_status_without_output",
        |fixture| {
            git(
                &fixture.root,
                &[
                    "config",
                    "--file",
                    fixture.root.join("gitconfig").to_str().unwrap(),
                    "alias.quiet-failure",
                    "!exit 23",
                ],
            );
            let mut git = Git::default();
            assert!(
                block_on(Compat::new(git.run(
                    "quiet-failure",
                    &fixture.work(),
                    &["quiet-failure"]
                )))
                .is_err()
            );
            assert!(git.diagnostics.contains("Git quiet-failure failed"));
            assert!(git.diagnostics.contains("23"));
        },
    );
}

#[test]
fn helper_report_times_every_checkout_and_omits_unresolved_heads() {
    fixture_test(
        "helper_report_times_every_checkout_and_omits_unresolved_heads",
        |fixture| {
            let empty = fixture.work().join("empty");
            fs::create_dir(&empty).unwrap();
            git(&empty, &["init", "--quiet"]);
            let directory = TempDir::new().unwrap();
            let mut args = EnvironmentCheckoutArgs {
                requests_file: directory.path().join("requests.json"),
                report_file: directory.path().join("report.json"),
                remove_origins_only: false,
                fail_if_target_exists: false,
                legacy_preparation: false,
                managed_azure_devops_credentials: false,
            };
            let batch = fixture.batch(vec![
                fixture.request("empty", None),
                fixture.request(
                    "pinned",
                    Some(RepositoryHeadRef::CommitSha(fixture.pinned())),
                ),
                fixture.request("default", None),
            ]);
            fs::write(&args.requests_file, serde_json::to_vec(&batch).unwrap()).unwrap();
            run(&args).unwrap();
            let report: CheckoutReport =
                serde_json::from_slice(&fs::read(&args.report_file).unwrap()).unwrap();
            assert!(report.failures().next().is_none());
            assert_eq!(
                report
                    .outcomes
                    .iter()
                    .map(|outcome| outcome.resolved_head.clone())
                    .collect::<Vec<_>>(),
                vec![None, Some(fixture.pinned()), Some(fixture.base())]
            );
            // Timing is reported for every checkout, including the one with no resolvable HEAD.
            assert_eq!(report.outcomes.len(), 3);
            // An unwritable report path fails the run, since the report is the only result.
            args.report_file = directory.path().to_owned();
            assert!(run(&args).is_err());
        },
    );
}

#[test]
fn credential_identity_parser_rejects_malformed_or_ambiguous_usernames() {
    for output in [
        "username=https://token@github.com\npassword=fixture-secret\n",
        "username=first\nusername=second\npassword=fixture-secret\n",
        "password=fixture-secret\n",
        "username=fixture\npassword=\n",
        "username=fixture-secret\npassword=fixture-secret\n",
    ] {
        assert_eq!(super::git_credential_username(output), None);
    }
    assert_eq!(
        super::sanitize_git_author_name("Ada Lovelace\n"),
        Some("Ada Lovelace".to_owned())
    );
    assert_eq!(
        super::sanitize_git_author_name("Ada\npassword=fixture-secret\n"),
        None
    );
}

#[test]
fn credential_identity_queries_discard_failed_output_and_time_out() {
    fixture_test(
        "credential_identity_queries_discard_failed_output_and_time_out",
        |fixture| {
            let config = fixture.root.join("gitconfig");
            let query = || {
                block_on(Compat::new(super::identity_query(
                    &Git::default(),
                    &fixture.work(),
                    &["credential", "fill"],
                    Some("protocol=https\nhost=github.com\n\n"),
                )))
            };
            git(
                &fixture.root,
                &[
                    "config",
                    "--file",
                    config.to_str().unwrap(),
                    "alias.identity-fixture",
                    "!f() { printf 'username=fixture\\npassword=fixture-only-secret-not-a-real-token\\n'; printf 'fixture-only-secret-not-a-real-token' >&2; exit 1; }; f",
                ],
            );
            assert!(
                block_on(Compat::new(super::identity_query(
                    &Git::default(),
                    &fixture.work(),
                    &["identity-fixture"],
                    None
                )))
                .is_none()
            );
            git(
                &fixture.root,
                &[
                    "config",
                    "--file",
                    config.to_str().unwrap(),
                    "credential.helper",
                    "!f() { sleep 10; }; f",
                ],
            );
            let started = Instant::now();
            assert!(query().is_none());
            assert!(started.elapsed() >= super::IDENTITY_QUERY_TIMEOUT);
            assert!(started.elapsed() < Duration::from_secs(5));
        },
    );
}

#[cfg(unix)]
#[test]
fn distinct_sources_run_concurrently_with_a_bounded_active_count() {
    fixture_test(
        "distinct_sources_run_concurrently_with_a_bounded_active_count",
        |fixture| {
            use std::os::unix::fs::PermissionsExt as _;
            // Every pack the origin serves runs this hook, which records when it starts and ends
            // so that overlapping transfers can be counted.
            let activity = fixture.root.join("activity");
            let hook = fixture.root.join("record-transfer");
            fs::write(
                &hook,
                format!(
                    "#!/bin/sh\necho start >> '{path}'\nsleep 1\necho end >> '{path}'\nexec \"$@\"\n",
                    path = activity.display()
                ),
            )
            .unwrap();
            fs::set_permissions(&hook, fs::Permissions::from_mode(0o700)).unwrap();
            git(
                &fixture.root,
                &[
                    "config",
                    "--file",
                    fixture.root.join("gitconfig").to_str().unwrap(),
                    "uploadpack.packObjectsHook",
                    hook.to_str().unwrap(),
                ],
            );
            let file_url = url::Url::from_file_path(fixture.origin())
                .unwrap()
                .to_string();
            let mut requests = Vec::new();
            for index in 0..6 {
                let mut request = fixture.request(&format!("checkout-{index}"), None);
                request.source.repo_name = format!("source-{index}");
                git(
                    &fixture.root,
                    &[
                        "config",
                        "--file",
                        fixture.root.join("gitconfig").to_str().unwrap(),
                        "--add",
                        &format!("url.{file_url}.insteadOf"),
                        &format!("https://github.com/fixtures/source-{index}.git"),
                    ],
                );
                requests.push(request);
            }
            let root = optional_mirror_root();
            let results = checkout_batch(&fixture.batch(requests), root.as_deref()).unwrap();
            assert_succeeded(&results);
            let mut active = 0;
            let mut maximum = 0;
            for line in fs::read_to_string(&activity).unwrap().lines() {
                match line {
                    "start" => {
                        active += 1;
                        maximum = maximum.max(active);
                    }
                    "end" => active -= 1,
                    other => panic!("unexpected activity line {other:?}"),
                }
            }
            assert_eq!(active, 0);
            assert_eq!(maximum, super::CHECKOUT_WORKERS);
        },
    );
}

#[test]
fn absent_unwritable_and_non_namespace_roots_use_network_checkout() {
    if let Ok(expected) = std::env::var("WARP_TEST_MIRROR_ROOT_EXPECTED") {
        let _mirrors = FeatureFlag::GitMirrorCache.override_enabled(true);
        assert_eq!(optional_mirror_root().is_some(), expected == "present");
        return;
    }
    fixture_test(
        "absent_unwritable_and_non_namespace_roots_use_network_checkout",
        |fixture| {
            for scenario in ["absent", "other-platform", "unusable"] {
                let mut command = Command::new(std::env::current_exe().unwrap());
                #[cfg(windows)]
                command.creation_flags(0);
                command.args(["--exact", "ai::agent_sdk::driver::environment_checkout::tests::absent_unwritable_and_non_namespace_roots_use_network_checkout", "--nocapture"])
                .env("WARP_TEST_MIRROR_ROOT_EXPECTED", "absent");
                match scenario {
                    "absent" => {
                        command.env_remove("WARP_BUILD_CACHE_ROOT");
                    }
                    "other-platform" => {
                        command.env("WARP_ISOLATION_PLATFORM", "docker");
                    }
                    "unusable" => {
                        let file = fixture.root.join("unusable");
                        fs::write(&file, "not a directory").unwrap();
                        command.env("WARP_BUILD_CACHE_ROOT", file);
                    }
                    _ => unreachable!(),
                }
                let output = command.output().unwrap();
                assert!(
                    output.status.success(),
                    "{scenario}: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let path = fixture.root.join("cache");
                let permissions = fs::metadata(&path).unwrap().permissions();
                fs::set_permissions(&path, fs::Permissions::from_mode(0o500)).unwrap();
                assert!(optional_mirror_root().is_none());
                fs::set_permissions(&path, permissions).unwrap();
            }
            fixture.prepare(fixture.request("network", None), false);
            assert_eq!(
                git(
                    &fixture.work().join("network"),
                    &["config", "remote.origin.promisor"]
                ),
                "true"
            );
            #[cfg(windows)]
            assert!(optional_mirror_root().is_none());
        },
    );
}

#[test]
fn direct_clone_failure_is_fatal_and_attributed_to_its_request() {
    fixture_test(
        "direct_clone_failure_is_fatal_and_attributed_to_its_request",
        |fixture| {
            let config = fixture.root.join("gitconfig");
            let prefix = url::Url::from_directory_path(&fixture.root)
                .unwrap()
                .to_string();
            git(
                &fixture.root,
                &[
                    "config",
                    "--file",
                    config.to_str().unwrap(),
                    &format!("url.{prefix}.insteadOf"),
                    "https://github.com/fixtures/",
                ],
            );
            let mut bad = fixture.request("bad-clone", None);
            bad.source.repo_name = "missing".to_owned();
            let results = checkout_batch(
                &fixture.batch(vec![fixture.request("good-clone", None), bad]),
                None,
            )
            .unwrap();
            assert!(results[0].failure.is_none());
            assert_eq!(results[1].failure, Some(CheckoutFailureKind::Clone));
        },
    );
}

#[test]
fn empty_remote_can_be_cloned_without_a_requested_head() {
    fixture_test(
        "empty_remote_can_be_cloned_without_a_requested_head",
        |fixture| {
            git(&fixture.origin(), &["update-ref", "-d", "refs/heads/main"]);
            fixture.prepare(fixture.request("empty", None), false);
            assert!(fixture.work().join("empty/.git").is_dir());
        },
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn cold_and_warm_mirrors_refresh_default_and_remain_independent() {
    fixture_test(
        "cold_and_warm_mirrors_refresh_default_and_remain_independent",
        |fixture| {
            git(
                &fixture.origin(),
                &["update-ref", "refs/tags/v1", &fixture.pinned()],
            );
            fixture.prepare(fixture.request("cold", None), true);
            let cold = fixture.work().join("cold");
            assert!(is_partial_clone(&cold));
            assert_eq!(
                git(&cold, &["config", "--local", "remote.origin.url"]),
                CANONICAL_URL
            );
            assert_eq!(git(&cold, &["rev-parse", "HEAD"]), fixture.base());
            assert_eq!(
                git(&fixture.mirror(), &["rev-parse", "refs/tags/v1"]),
                fixture.pinned()
            );
            let old_blob = git(&cold, &["rev-parse", "HEAD~1:README"]);
            let current_blob = git(&cold, &["rev-parse", "HEAD:README"]);
            let missing = git(
                &fixture.mirror(),
                &["rev-list", "--objects", "--all", "--missing=print"],
            );
            assert!(missing.lines().any(|line| line == format!("?{old_blob}")));
            assert!(
                !missing
                    .lines()
                    .any(|line| line == format!("?{current_blob}"))
            );
            let pinned = fixture.pinned();
            git(
                &fixture.origin(),
                &["update-ref", "refs/heads/trunk", &pinned],
            );
            git(&fixture.origin(), &["update-ref", "-d", "refs/heads/main"]);
            git(
                &fixture.origin(),
                &["symbolic-ref", "HEAD", "refs/heads/trunk"],
            );
            git(&fixture.origin(), &["update-ref", "-d", "refs/tags/v1"]);
            fixture.prepare(fixture.request("warm", None), true);
            let warm = fixture.work().join("warm");
            assert!(is_partial_clone(&warm));
            assert_eq!(git(&warm, &["rev-parse", "HEAD"]), pinned);
            assert_eq!(
                git(&fixture.mirror(), &["symbolic-ref", "HEAD"]),
                "refs/heads/trunk"
            );
            assert!(git(&fixture.mirror(), &["for-each-ref", "refs/tags"]).is_empty());
            fs::remove_dir_all(fixture.mirror()).unwrap();
            assert!(!warm.join(".git/objects/info/alternates").exists());
            assert_eq!(
                fs::read_to_string(warm.join("README")).unwrap(),
                "current blob\n"
            );
            assert_eq!(git(&warm, &["cat-file", "-p", &old_blob]), "old blob");
        },
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn warm_checkouts_reuse_hydrated_blobs_before_and_after_a_tip_change() {
    fixture_test(
        "warm_checkouts_reuse_hydrated_blobs_before_and_after_a_tip_change",
        |fixture| {
            fixture.prepare(fixture.request("cold", None), true);
            let config = fixture.root.join("gitconfig");
            let config = config.to_str().unwrap();
            let forbid_packs = || {
                git(
                    &fixture.root,
                    &[
                        "config",
                        "--file",
                        config,
                        "uploadpack.packObjectsHook",
                        "false",
                    ],
                )
            };
            forbid_packs();
            fixture.prepare(fixture.request("same", None), true);
            git(
                &fixture.root,
                &[
                    "config",
                    "--file",
                    config,
                    "--unset",
                    "uploadpack.packObjectsHook",
                ],
            );
            let tip = fixture.pinned();
            let pack_directory = fixture.mirror().join("objects/pack");
            let baseline = block_on(Compat::new(super::pack_indexes(&pack_directory))).unwrap();
            git(&fixture.origin(), &["update-ref", "refs/heads/main", &tip]);
            fixture.prepare(fixture.request("advanced", None), true);
            assert_eq!(
                fs::read_to_string(fixture.work().join("advanced/PINNED")).unwrap(),
                "hidden object\n"
            );
            let after = block_on(Compat::new(super::pack_indexes(&pack_directory))).unwrap();
            let mut written_blobs = Vec::new();
            for index in after.difference(&baseline) {
                let pack = git(
                    &pack_directory,
                    &["verify-pack", "-v", index.to_str().unwrap()],
                );
                written_blobs.extend(pack.lines().filter_map(|line| {
                    let (id, info) = line.split_once(' ')?;
                    info.starts_with("blob ").then(|| id.to_owned())
                }));
            }
            assert_eq!(
                written_blobs,
                vec![git(&fixture.origin(), &["rev-parse", "main:PINNED"])]
            );

            // Even a direct fallback would need a pack transfer against this fixture.
            forbid_packs();
            fixture.prepare(fixture.request("hydrated", None), true);
            assert_eq!(
                git(&fixture.work().join("hydrated"), &["rev-parse", "HEAD"]),
                tip
            );
        },
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn mirror_pack_compaction_keeps_hydrated_tips_without_backfilling_history() {
    fixture_test(
        "mirror_pack_compaction_keeps_hydrated_tips_without_backfilling_history",
        |fixture| {
            fixture.prepare(fixture.request("initial", None), true);
            let old = git(&fixture.origin(), &["rev-parse", "main~1:README"]);
            let mirror = fixture.mirror();
            for change in 0..(super::MIRROR_PACK_LIMIT / 2) {
                fs::write(fixture.seed().join("README"), format!("new tip {change}\n")).unwrap();
                git(&fixture.seed(), &["commit", "-am", "advance"]);
                git(&fixture.seed(), &["push", "origin", "HEAD:main"]);
                fixture.prepare(fixture.request(&format!("change-{change}"), None), true);
            }
            let packs = fs::read_dir(mirror.join("objects/pack"))
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .collect::<Vec<_>>();
            assert_eq!(
                packs
                    .iter()
                    .filter(|path| path.extension().is_some_and(|ext| ext == "idx"))
                    .count(),
                1
            );
            assert!(
                packs
                    .iter()
                    .any(|path| path.extension().is_some_and(|ext| ext == "promisor"))
            );
            let missing = git(
                &mirror,
                &["rev-list", "--objects", "--all", "--missing=print"],
            );
            assert!(missing.lines().any(|line| line == format!("?{old}")));
            let tip_blob = git(&mirror, &["rev-parse", "HEAD:README"]);
            assert!(!missing.lines().any(|line| line == format!("?{tip_blob}")));
        },
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn server_ignoring_filters_seeds_a_non_promisor_mirror() {
    fixture_test(
        "server_ignoring_filters_seeds_a_non_promisor_mirror",
        |fixture| {
            git(
                &fixture.origin(),
                &["config", "uploadpack.allowFilter", "false"],
            );
            fixture.prepare(fixture.request("cold", None), true);
            assert!(
                !fs::read_to_string(fixture.mirror().join("config"))
                    .unwrap()
                    .contains("promisor")
            );
            fixture.prepare(fixture.request("warm", None), true);
            let warm = fixture.work().join("warm");
            assert!(!is_partial_clone(&warm));
            fixture.full_objects(&warm);
        },
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn seed_failure_preserves_the_direct_checkout() {
    fixture_test("seed_failure_preserves_the_direct_checkout", |fixture| {
        let root = fixture.root.join("unavailable-cache-root");
        let batch = fixture.batch(vec![fixture.request("direct", None)]);
        assert_succeeded(&checkout_batch(&batch, Some(&root)).unwrap());
        assert_eq!(
            fs::read_to_string(fixture.work().join("direct/README")).unwrap(),
            "current blob\n"
        );
        assert!(!root.exists());
    });
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn writeback_failure_preserves_the_warm_checkout() {
    fixture_test("writeback_failure_preserves_the_warm_checkout", |fixture| {
        use std::os::unix::fs::PermissionsExt as _;

        fixture.prepare(fixture.request("initial", None), true);
        let packs = fixture.mirror().join("objects/pack");
        let moved = packs.with_extension("saved");
        let hooks = fixture.root.join("hooks");
        fs::create_dir(&hooks).unwrap();
        let hook = hooks.join("post-checkout");
        fs::write(&hook, format!(
            "#!/bin/sh\nif [ -d '{packs}' ]; then mv '{packs}' '{moved}' && touch '{packs}'; fi\n",
            packs = packs.display(),
            moved = moved.display(),
        )).unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o700)).unwrap();
        git(
            &fixture.root,
            &[
                "config",
                "--file",
                fixture.root.join("gitconfig").to_str().unwrap(),
                "core.hooksPath",
                hooks.to_str().unwrap(),
            ],
        );

        let tip = fixture.pinned();
        git(&fixture.origin(), &["update-ref", "refs/heads/main", &tip]);
        fixture.prepare(fixture.request("advanced", None), true);
        assert!(packs.is_file());
        fs::remove_file(&packs).unwrap();
        fs::rename(moved, packs).unwrap();

        let target = fixture.work().join("advanced");
        assert_eq!(git(&target, &["rev-parse", "HEAD"]), tip);
        assert_eq!(
            fs::read_to_string(target.join("PINNED")).unwrap(),
            "hidden object\n"
        );
        let new_blob = git(&target, &["rev-parse", "HEAD:PINNED"]);
        assert!(
            git(
                &fixture.mirror(),
                &["rev-list", "--objects", "--all", "--missing=print"]
            )
            .lines()
            .any(|line| line == format!("?{new_blob}"))
        );
    });
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn removing_origin_from_a_warm_checkout_keeps_the_worktree_usable() {
    fixture_test(
        "removing_origin_from_a_warm_checkout_keeps_the_worktree_usable",
        |fixture| {
            fixture.prepare(fixture.request("initial", None), true);
            let mut request = fixture.request("no-origin", None);
            request.remove_origin = true;
            fixture.prepare(request, true);
            let target = fixture.work().join("no-origin");
            assert_eq!(git(&target, &["remote"]), "");
            assert_eq!(git(&target, &["status", "--porcelain"]), "");
            assert_eq!(git(&target, &["log", "-1", "--format=%H"]), fixture.base());
        },
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn mirror_tracks_branches_and_tags_and_cached_checkout_survives_commit_graphs() {
    fixture_test(
        "mirror_tracks_branches_and_tags_and_cached_checkout_survives_commit_graphs",
        |fixture| {
            fixture.prepare(fixture.request("cold", None), true);
            let mirror = fixture.mirror();
            assert_eq!(
                git(
                    &mirror,
                    &["config", "--local", "--get-all", "remote.origin.fetch"]
                ),
                "+refs/heads/*:refs/heads/*\n+refs/tags/*:refs/tags/*"
            );
            assert!(git(&mirror, &["for-each-ref", "refs/pinned"]).is_empty());
            git(
                &mirror,
                &["commit-graph", "write", "--reachable", "--split"],
            );
            fixture.prepare(fixture.request("warm", None), true);
            let warm = fixture.work().join("warm");
            assert!(is_partial_clone(&warm));
            assert_eq!(git(&warm, &["rev-parse", "HEAD"]), fixture.base());
            assert_eq!(git(&warm, &["branch", "--show-current"]), "main");
            assert_eq!(
                git(&warm, &["symbolic-ref", "refs/remotes/origin/HEAD"]),
                "refs/remotes/origin/main"
            );
        },
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn cached_checkout_keeps_branches_that_differ_only_by_case() {
    fixture_test(
        "cached_checkout_keeps_branches_that_differ_only_by_case",
        |fixture| {
            // Packed refs let the origin hold both names even on a case-insensitive filesystem.
            let (base, pinned) = (fixture.base(), fixture.pinned());
            fs::write(
                fixture.origin().join("packed-refs"),
                format!("{base} refs/heads/Casey\n{pinned} refs/heads/casey\n"),
            )
            .unwrap();
            for name in ["cold", "warm"] {
                fixture.prepare(fixture.request(name, None), true);
                let target = fixture.work().join(name);
                let refs = git(
                    &target,
                    &[
                        "for-each-ref",
                        "--format=%(objectname) %(refname)",
                        "refs/remotes/origin",
                    ],
                );
                assert!(refs.contains(&format!("{base} refs/remotes/origin/Casey")));
                assert!(refs.contains(&format!("{pinned} refs/remotes/origin/casey")));
            }
        },
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn refresh_handles_moved_branches_that_differ_only_by_case() {
    fixture_test(
        "refresh_handles_moved_branches_that_differ_only_by_case",
        |fixture| {
            let (base, pinned) = (fixture.base(), fixture.pinned());
            let write_refs = |casey: &str, lower: &str| {
                fs::write(
                    fixture.origin().join("packed-refs"),
                    format!("{casey} refs/heads/Casey\n{lower} refs/heads/casey\n"),
                )
                .unwrap();
            };
            write_refs(&base, &pinned);
            fixture.prepare(fixture.request("cold", None), true);
            // Both refs move, so refreshing the mirror has to rewrite both of them.
            write_refs(&pinned, &base);
            fixture.prepare(fixture.request("warm", None), true);
            let target = fixture.work().join("warm");
            let refs = git(
                &target,
                &[
                    "for-each-ref",
                    "--format=%(objectname) %(refname)",
                    "refs/remotes/origin",
                ],
            );
            assert!(refs.contains(&format!("{pinned} refs/remotes/origin/Casey")));
            assert!(refs.contains(&format!("{base} refs/remotes/origin/casey")));
        },
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn mirror_configuration_is_normalized_before_reuse() {
    fixture_test(
        "mirror_configuration_is_normalized_before_reuse",
        |fixture| {
            let root = optional_mirror_root().unwrap();
            fs::create_dir(fixture.mirror()).unwrap();
            fixture.prepare(fixture.request("partial", None), true);
            assert_eq!(
                git(&fixture.mirror(), &["rev-parse", "--is-bare-repository"]),
                "true"
            );
            git(
                &fixture.mirror(),
                &[
                    "config",
                    "remote.origin.url",
                    "https://user:fake-secret@example.com/repo",
                ],
            );
            fs::write(fixture.mirror().join("KEEP"), "retained objects").unwrap();
            git(
                &fixture.mirror(),
                &[
                    "config",
                    "remote.origin.pushurl",
                    "https://user:fake-secret@example.com/push",
                ],
            );
            git(
                &fixture.mirror(),
                &["config", "http.extraHeader", "Authorization: fake-secret"],
            );
            git(&fixture.mirror(), &["config", "core.worktree", "/outside"]);
            git(
                &fixture.mirror(),
                &["config", "include.path", "/missing/config"],
            );
            fixture.prepare(fixture.request("credential", None), true);
            assert!(fixture.mirror().join("KEEP").exists());
            assert_eq!(
                git(
                    &fixture.mirror(),
                    &["config", "--local", "remote.origin.url"]
                ),
                CANONICAL_URL
            );
            assert!(
                !fs::read_to_string(fixture.mirror().join("config"))
                    .unwrap()
                    .contains("fake-secret")
            );
            let cache = fs::canonicalize(fixture.root.join("cache")).unwrap();
            assert_eq!(root, cache.join("git-mirrors/v2"));
        },
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn failed_refresh_rebuilds_the_mirror_instead_of_serving_stale_history() {
    fixture_test(
        "failed_refresh_rebuilds_the_mirror_instead_of_serving_stale_history",
        |fixture| {
            fixture.prepare(fixture.request("initial", None), true);
            let pinned = fixture.pinned();
            git(
                &fixture.origin(),
                &["update-ref", "refs/heads/main", &pinned],
            );
            // A directory where git writes `FETCH_HEAD` makes the next fetch fail.
            fs::create_dir(fixture.mirror().join("FETCH_HEAD")).unwrap();
            fixture.prepare(fixture.request("rebuilt", None), true);
            let target = fixture.work().join("rebuilt");
            assert_eq!(git(&target, &["rev-parse", "HEAD"]), pinned);
            assert!(!fixture.mirror().join("FETCH_HEAD").is_dir());
            assert_eq!(git(&fixture.mirror(), &["rev-parse", "HEAD"]), pinned);
        },
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn failed_rebuild_keeps_the_existing_mirror() {
    fixture_test("failed_rebuild_keeps_the_existing_mirror", |fixture| {
        fixture.prepare(fixture.request("initial", None), true);
        let base = fixture.base();
        // With the origin gone, the refresh, the rebuild and the direct fallback all fail.
        fs::rename(fixture.origin(), fixture.root.join("origin-offline.git")).unwrap();
        let root = optional_mirror_root();
        let results = checkout_batch(
            &fixture.batch(vec![fixture.request("offline", None)]),
            root.as_deref(),
        )
        .unwrap();
        assert_eq!(results[0].failure, Some(CheckoutFailureKind::Clone));
        let mirror = fixture.mirror();
        assert_eq!(git(&mirror, &["rev-parse", "refs/heads/main"]), base);
        let entries = fs::read_dir(mirror.parent().unwrap()).unwrap().count();
        assert_eq!(entries, 1, "no staging directory should be left behind");
    });
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn failed_cached_attempt_cleans_only_its_new_checkout() {
    fixture_test(
        "failed_cached_attempt_cleans_only_its_new_checkout",
        |fixture| {
            fixture.prepare(fixture.request("initial", None), true);
            // Only the network path resolves a branch head that names a ref that is neither a
            // branch nor a tag, so the cached attempt fails after it has created and populated its
            // checkout.
            fixture.prepare(
                fixture.request(
                    "recovered",
                    Some(RepositoryHeadRef::Branch("refs/pinned/base".to_owned())),
                ),
                true,
            );
            let recovered = fixture.work().join("recovered");
            assert_eq!(git(&recovered, &["rev-parse", "HEAD"]), fixture.pinned());
            assert!(is_partial_clone(&recovered));

            assert!(fixture.mirror().is_dir());
            let request = fixture.request("raced", None);
            let target = fixture.work().join("raced");
            fs::create_dir(&target).unwrap();
            fs::write(target.join("KEEP"), "pre-existing target").unwrap();
            let outcome = block_on(Compat::new(attempt_cached_checkout(
                &request,
                CANONICAL_URL,
                &target,
                &fixture.mirror(),
                &mut None,
                &mut Git::default(),
            )))
            .unwrap();
            assert_eq!(outcome, CachedCheckout::Failed);
            assert_eq!(
                fs::read_to_string(target.join("KEEP")).unwrap(),
                "pre-existing target"
            );
        },
    );
}

#[test]
fn pins_fetch_hidden_objects_and_prefer_fresh_remote_refs() {
    fixture_test(
        "pins_fetch_hidden_objects_and_prefer_fresh_remote_refs",
        |fixture| {
            let pinned = fixture.pinned();
            let cached = cfg!(any(target_os = "linux", target_os = "macos"));
            if cached {
                fixture.prepare(fixture.request("seed-cache", None), true);
            }
            fixture.prepare(
                fixture.request("hidden", Some(RepositoryHeadRef::CommitSha(pinned.clone()))),
                cached,
            );
            let target = fixture.work().join("hidden");
            assert_eq!(git(&target, &["rev-parse", "HEAD"]), pinned);
            assert_eq!(git(&target, &["rev-parse", "--abbrev-ref", "HEAD"]), "HEAD");
            assert_eq!(
                fs::read_to_string(target.join("PINNED")).unwrap(),
                "hidden object\n"
            );
            git(&target, &["branch", "feature", &fixture.base()]);
            git(
                &fixture.origin(),
                &["update-ref", "refs/heads/feature", &pinned],
            );
            fixture.prepare(
                fixture.request(
                    "hidden",
                    Some(RepositoryHeadRef::Branch("feature".to_owned())),
                ),
                true,
            );
            assert_eq!(git(&target, &["rev-parse", "HEAD"]), pinned);
            fs::write(target.join("KEEP"), "untouched").unwrap();
            fixture.prepare(fixture.request("hidden", None), true);
            assert_eq!(git(&target, &["rev-parse", "HEAD"]), pinned);
            assert_eq!(
                fs::read_to_string(target.join("KEEP")).unwrap(),
                "untouched"
            );
        },
    );
}

#[test]
fn parallel_substituted_branches_preserve_alias_and_attribute_failure() {
    fixture_test(
        "parallel_substituted_branches_preserve_alias_and_attribute_failure",
        |fixture| {
            let pinned = fixture.pinned();
            git(
                &fixture.origin(),
                &["update-ref", "refs/heads/trunk", &fixture.base()],
            );
            git(
                &fixture.origin(),
                &["symbolic-ref", "HEAD", "refs/heads/trunk"],
            );
            git(
                &fixture.origin(),
                &["update-ref", "refs/heads/live", &pinned],
            );
            let modes = if cfg!(any(target_os = "linux", target_os = "macos")) {
                vec![false, true]
            } else {
                vec![false]
            };
            for cached in modes {
                let mut request = fixture.request(
                    if cached {
                        "cached-alias"
                    } else {
                        "direct-alias"
                    },
                    Some(RepositoryHeadRef::Branch("live".to_owned())),
                );
                request.fetch_branch_only = true;
                let mut second = request.clone();
                second.checkout_name.push_str("-second");
                let bad = fixture.request(
                    if cached { "cached-bad" } else { "direct-bad" },
                    Some(RepositoryHeadRef::Branch("missing".to_owned())),
                );
                let root = cached.then(optional_mirror_root).flatten();
                let results = checkout_batch(
                    &fixture.batch(vec![request.clone(), second, bad]),
                    root.as_deref(),
                )
                .unwrap();
                assert_succeeded(&results[..2]);
                assert_eq!(results[2].failure, Some(CheckoutFailureKind::Checkout));
                let target = fixture.work().join(&request.checkout_name);
                assert_eq!(git(&target, &["rev-parse", "HEAD"]), pinned);
                assert_eq!(
                    git(&target, &["config", "remote.origin.fetch"]),
                    "+refs/heads/live:refs/remotes/origin/trunk"
                );
                assert_eq!(
                    git(&target, &["symbolic-ref", "refs/remotes/origin/HEAD"]),
                    "refs/remotes/origin/trunk"
                );
                assert_eq!(
                    git(
                        &target,
                        &["for-each-ref", "--format=%(refname)", "refs/remotes/origin"]
                    ),
                    "refs/remotes/origin/HEAD\nrefs/remotes/origin/trunk"
                );
                assert!(!fixture.mirror().exists());
            }
        },
    );
}

#[test]
fn branch_heads_check_out_branches_then_tags_on_both_paths() {
    fixture_test(
        "branch_heads_check_out_branches_then_tags_on_both_paths",
        |fixture| {
            let (base, pinned) = (fixture.base(), fixture.pinned());
            let origin = fixture.origin();
            git(&origin, &["update-ref", "refs/heads/feature", &pinned]);
            git(&origin, &["update-ref", "refs/tags/v1", &pinned]);
            git(
                &fixture.seed(),
                &["tag", "-a", "annotated", "-m", "release", &pinned],
            );
            git(&fixture.seed(), &["push", "origin", "annotated"]);
            git(&origin, &["update-ref", "refs/heads/same", &base]);
            git(&origin, &["update-ref", "refs/tags/same", &pinned]);
            let expected = [
                ("main", &base),
                ("feature", &pinned),
                ("v1", &pinned),
                ("annotated", &pinned),
                ("same", &base),
            ];
            let modes = if cfg!(any(target_os = "linux", target_os = "macos")) {
                vec![false, true]
            } else {
                vec![false]
            };
            for cached in modes {
                let prefix = if cached { "cached" } else { "direct" };
                let branch = |name: &str| {
                    fixture.request(
                        &format!("{prefix}-{name}"),
                        Some(RepositoryHeadRef::Branch(name.to_owned())),
                    )
                };
                let mut requests = expected.map(|(name, _)| branch(name)).to_vec();
                requests.push(branch("missing"));
                let root = cached.then(optional_mirror_root).flatten();
                let results = checkout_batch(&fixture.batch(requests), root.as_deref()).unwrap();
                assert_eq!(results[5].failure, Some(CheckoutFailureKind::Checkout));
                for (outcome, (name, commit)) in results.iter().zip(expected) {
                    assert_eq!(outcome.failure, None, "{prefix} {name}");
                    let target = fixture.work().join(format!("{prefix}-{name}"));
                    assert_eq!(
                        &git(&target, &["rev-parse", "HEAD"]),
                        commit,
                        "{prefix} {name}"
                    );
                }
                // An existing branch resolves on the first attempt, as it did before tag support.
                for outcome in &results[..2] {
                    for operation in ["requested head checkout", "requested branch fetch"] {
                        let failure = format!("Git {operation} failed");
                        assert!(
                            !outcome.diagnostics.contains(&failure),
                            "{}",
                            outcome.diagnostics
                        );
                    }
                }
            }
        },
    );
}

#[test]
fn uncached_sha_fetch_avoids_later_default_history_and_preserves_failures() {
    fixture_test(
        "uncached_sha_fetch_avoids_later_default_history_and_preserves_failures",
        |fixture| {
            let base = fixture.base();
            git(
                &fixture.origin(),
                &["update-ref", "refs/heads/main", &fixture.pinned()],
            );
            fixture.prepare(
                fixture.request("sha", Some(RepositoryHeadRef::CommitSha(base.clone()))),
                false,
            );
            let target = fixture.work().join("sha");
            assert_eq!(git(&target, &["rev-parse", "HEAD"]), base);
            assert!(!target.join("PINNED").exists());
            assert_eq!(
                git(&target, &["config", "remote.origin.partialclonefilter"]),
                "blob:none"
            );
            let results = checkout_batch(
                &fixture.batch(vec![
                    fixture.request("sha", Some(RepositoryHeadRef::Branch("missing".to_owned()))),
                ]),
                None,
            )
            .unwrap();
            assert_eq!(results[0].failure, Some(CheckoutFailureKind::Checkout));
            assert_eq!(git(&target, &["rev-parse", "HEAD"]), base);

            // On either path, a commit the remote lacks fails the checkout and a remote that can't
            // be reached fails the clone.
            let absent = "0123456789abcdef".repeat(3)[..40].to_owned();
            let modes = if cfg!(any(target_os = "linux", target_os = "macos")) {
                vec![false, true]
            } else {
                vec![false]
            };
            let pinned_failure = |name: &str, cached: bool| {
                let request = fixture.request(
                    &format!("{name}-{cached}"),
                    Some(RepositoryHeadRef::CommitSha(absent.clone())),
                );
                let root = cached.then(optional_mirror_root).flatten();
                checkout_batch(&fixture.batch(vec![request]), root.as_deref()).unwrap()[0].failure
            };
            for &cached in &modes {
                let failure = pinned_failure("absent", cached);
                assert_eq!(failure, Some(CheckoutFailureKind::Checkout), "{cached}");
            }
            fs::rename(fixture.origin(), fixture.root.join("origin-offline.git")).unwrap();
            for &cached in &modes {
                let failure = pinned_failure("offline", cached);
                assert_eq!(failure, Some(CheckoutFailureKind::Clone), "{cached}");
            }
        },
    );
}

#[test]
fn helper_writes_typed_failures_and_rejects_invalid_requests_before_work() {
    fixture_test(
        "helper_writes_typed_failures_and_rejects_invalid_requests_before_work",
        |fixture| {
            let credentials = fixture.root.join("identity-credentials");
            fs::write(
                &credentials,
                "https://fixture:fixture-only-secret-not-a-real-token@github.com\n",
            )
            .unwrap();
            git(
                &fixture.root,
                &[
                    "config",
                    "--file",
                    fixture.root.join("gitconfig").to_str().unwrap(),
                    "credential.helper",
                    &format!(
                        "store --file=\"{}\"",
                        credentials.to_str().unwrap().replace('\\', "/")
                    ),
                ],
            );
            let directory = TempDir::new().unwrap();
            let args = EnvironmentCheckoutArgs {
                requests_file: directory.path().join("requests.json"),
                report_file: directory.path().join("report.json"),
                remove_origins_only: false,
                fail_if_target_exists: false,
                legacy_preparation: false,
                managed_azure_devops_credentials: false,
            };
            let batch = fixture.batch(vec![
                fixture.request("good", None),
                fixture.request("bad", Some(RepositoryHeadRef::Branch("missing".to_owned()))),
                fixture.request(
                    "another-bad",
                    Some(RepositoryHeadRef::Branch("missing".to_owned())),
                ),
            ]);
            fs::write(&args.requests_file, serde_json::to_vec(&batch).unwrap()).unwrap();
            assert!(run(&args).is_err());
            let report: CheckoutReport =
                serde_json::from_slice(&fs::read(&args.report_file).unwrap()).unwrap();
            assert_eq!(report.outcomes.len(), 3);
            assert_eq!(
                report.outcomes[0].resolved_head.as_deref(),
                Some(fixture.base().as_str())
            );
            assert!(
                report.outcomes[1..]
                    .iter()
                    .all(|outcome| outcome.resolved_head.is_none())
            );
            let failures = report.failures().collect::<Vec<_>>();
            assert_eq!(failures.len(), 2);
            assert_eq!(failures[0].request_index, 1);
            assert_eq!(failures[0].failure, Some(CheckoutFailureKind::Checkout));
            assert_eq!(failures[1].request_index, 2);
            let identity = report.identity_diagnostics.as_ref().unwrap();
            assert_eq!(identity.credentials.len(), 2);
            for name in ["bad", "another-bad"] {
                assert!(identity.credentials.iter().any(|credential| {
                    credential.checkout_name.as_deref() == Some(name)
                        && credential.host == "github.com"
                        && credential.username.as_deref() == Some("fixture")
                }));
            }
            assert!(
                !serde_json::to_string(&report)
                    .unwrap()
                    .contains("fixture-only-secret-not-a-real-token")
            );
            fs::write(&args.requests_file, b"{").unwrap();
            let error = run(&args).unwrap_err().to_string();
            assert!(error.contains("invalid checkout JSON"));
            assert!(error.contains("EOF while parsing an object at line 1 column 1"));
            let mut invalid = serde_json::to_value(&batch).unwrap();
            let sentinel = "fixture-only-secret-not-a-real-token";
            invalid["repositories"][0]["source"]["code_forge"] = serde_json::json!(format!(
                "https://fixture:{sentinel}@example.com/{}?token=AKIAIOSFODNN7EXAMPLE",
                "x".repeat(8192)
            ));
            fs::write(&args.requests_file, serde_json::to_vec(&invalid).unwrap()).unwrap();
            let error = run(&args).unwrap_err();
            let message = error.to_string();
            assert!(message.contains("unknown variant"));
            assert!(message.contains("line 1 column"));
            assert!(message.len() <= 4096);
            let diagnostic = format!("{error:?}");
            assert!(!diagnostic.contains(sentinel));
            assert!(!diagnostic.contains("AKIAIOSFODNN7EXAMPLE"));
        },
    );
}

#[cfg(unix)]
#[test]
fn top_level_mirror_symlinks_are_rebuilt_without_following_targets() {
    fixture_test(
        "top_level_mirror_symlinks_are_rebuilt_without_following_targets",
        |fixture| {
            use std::os::unix::fs::symlink;
            optional_mirror_root().unwrap();
            let outside = fixture.root.join("outside");
            fs::create_dir(&outside).unwrap();
            fs::write(outside.join("KEEP"), "untouched").unwrap();
            symlink(&outside, fixture.mirror()).unwrap();
            fixture.prepare(fixture.request("safe", None), true);
            assert_eq!(
                fs::read_to_string(outside.join("KEEP")).unwrap(),
                "untouched"
            );
            assert!(
                !fs::symlink_metadata(fixture.mirror())
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            fs::remove_dir_all(fixture.root.join("cache/git-mirrors")).unwrap();
            symlink(&outside, fixture.root.join("cache/git-mirrors")).unwrap();
            assert!(optional_mirror_root().is_none());
        },
    );
}

#[test]
fn output_capture_retains_the_failure_tail_without_partial_secret_lines() {
    let text = format!(
        "{}://user:fixture-only-secret-not-a-real-token@example.com\nfatal: repository not found",
        "x".repeat(128 * 1024)
    );
    let mut reader = text.as_bytes();
    let (captured, truncated) = block_on(capture(&mut reader)).unwrap();
    assert!(truncated);
    assert!(reader.is_empty());
    assert_eq!(captured, "fatal: repository not found");
    let mut git = Git::default();
    git.record(&format!("{} AKIAIOSFODNN7EXAMPLE", "line\n".repeat(2048)));
    assert!(git.diagnostics.len() <= 4096);
    assert!(!git.diagnostics.contains("AKIAIOSFODNN7EXAMPLE"));
}

#[test]
fn inherited_credentials_authenticate_without_leaking() {
    fixture_test(
        "inherited_credentials_authenticate_without_leaking",
        |fixture| {
            use base64::Engine as _;
            let sentinel = "fixture-only-secret-not-a-real-token";
            let auth = format!(
                "Basic {}",
                base64::engine::general_purpose::STANDARD.encode(format!("fixture:{sentinel}"))
            );
            let remote = HttpRemote::new(&fixture.root, auth);
            let config = fixture.root.join("gitconfig");
            let old_url = url::Url::from_file_path(fixture.origin())
                .unwrap()
                .to_string();
            git(
                &fixture.root,
                &[
                    "config",
                    "--file",
                    config.to_str().unwrap(),
                    "--unset-all",
                    &format!("url.{old_url}.insteadOf"),
                ],
            );
            let url = format!("http://{}/origin.git", remote.address);
            git(
                &fixture.root,
                &[
                    "config",
                    "--file",
                    config.to_str().unwrap(),
                    &format!("url.{url}.insteadOf"),
                    CANONICAL_URL,
                ],
            );
            let credentials = fixture.root.join("credentials");
            fs::write(
                &credentials,
                format!("http://fixture:{sentinel}@{}\n", remote.address),
            )
            .unwrap();
            let credential_path = credentials.to_str().unwrap().replace('\\', "/");
            git(
                &fixture.root,
                &[
                    "config",
                    "--file",
                    config.to_str().unwrap(),
                    "credential.helper",
                    &format!("store --file=\"{credential_path}\""),
                ],
            );
            let batch = fixture.batch(vec![fixture.request("authenticated", None)]);
            let cached = cfg!(any(target_os = "linux", target_os = "macos"));
            let root = cached.then(optional_mirror_root).flatten();
            let results = checkout_batch(&batch, root.as_deref()).unwrap();
            assert_succeeded(&results);
            assert!(remote.received.load(Ordering::SeqCst));
            let target = fixture.work().join("authenticated");
            for value in [
                serde_json::to_string(&batch).unwrap(),
                serde_json::to_string(&CheckoutReport::default()).unwrap(),
                fs::read_to_string(target.join(".git/config")).unwrap(),
            ] {
                assert!(!value.contains(sentinel));
            }
            if cached {
                assert!(
                    !fs::read_to_string(fixture.mirror().join("config"))
                        .unwrap()
                        .contains(sentinel)
                );
            }
            fixture.prepare(fixture.request("blobless", None), false);
            let blobless = fixture.work().join("blobless");
            assert_eq!(
                git(&blobless, &["config", "remote.origin.promisor"]),
                "true"
            );
            let old_blob = git(&blobless, &["rev-parse", "HEAD~1:README"]);
            assert_eq!(git(&blobless, &["cat-file", "-p", &old_blob]), "old blob");
        },
    );
}

#[test]
fn git_subprocesses_do_not_inherit_otlp_credentials() {
    fixture_test(
        "git_subprocesses_do_not_inherit_otlp_credentials",
        |fixture| {
            unsafe {
                std::env::set_var("WARP_CLOUD_AGENT_OTLP_TOKEN", "inherited-test-token");
            }
            git(
                &fixture.root,
                &[
                    "config",
                    "--file",
                    fixture.root.join("gitconfig").to_str().unwrap(),
                    "alias.check-otlp",
                    "!test -z \"$WARP_CLOUD_AGENT_OTLP_TOKEN\"",
                ],
            );
            let mut child_git = Git::default();
            block_on(Compat::new(child_git.run(
                "credential isolation",
                &fixture.work(),
                &["check-otlp"],
            )))
            .unwrap();
            assert_eq!(
                block_on(Compat::new(super::identity_query(
                    &Git::default(),
                    &fixture.work(),
                    &["check-otlp"],
                    None,
                ))),
                Some(String::new()),
            );
        },
    );
}

#[derive(Clone, Debug, Default)]
struct RecordingExporter(Arc<Mutex<Vec<SpanData>>>);

impl SpanExporter for RecordingExporter {
    async fn export(&self, batch: Vec<SpanData>) -> OTelSdkResult {
        self.0.lock().unwrap().extend(batch);
        Ok(())
    }
}

#[test]
fn checkout_traces_report_operation_outcomes_without_request_details() {
    fixture_test(
        "checkout_traces_report_operation_outcomes_without_request_details",
        |fixture| {
            let exporter = RecordingExporter::default();
            let provider = SdkTracerProvider::builder()
                .with_batch_exporter(exporter.clone())
                .build();
            let subscriber = tracing_subscriber::registry()
                .with(tracing_opentelemetry::layer().with_tracer(provider.tracer("checkout-test")));
            tracing::subscriber::with_default(subscriber, || {
                let directory = TempDir::new().unwrap();
                let args = EnvironmentCheckoutArgs {
                    requests_file: directory.path().join("requests.json"),
                    report_file: directory.path().join("report.json"),
                    remove_origins_only: false,
                    fail_if_target_exists: false,
                    legacy_preparation: false,
                    managed_azure_devops_credentials: false,
                };
                let batch = fixture.batch(vec![
                    fixture.request("direct", None),
                    fixture.request(
                        "pinned",
                        Some(RepositoryHeadRef::CommitSha(fixture.pinned())),
                    ),
                ]);
                let mut outcomes = checkout_batch(&batch, None).unwrap();
                assert_succeeded(&outcomes);
                block_on(Compat::new(super::resolve_heads(&batch, &mut outcomes)));
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                {
                    fs::write(
                        &args.requests_file,
                        serde_json::to_vec(&fixture.batch(vec![
                            fixture.request("cold-cache", None),
                            fixture.request("warm-cache", None),
                        ]))
                        .unwrap(),
                    )
                    .unwrap();
                    run(&args).unwrap();
                }
                fs::write(
                    &args.requests_file,
                    serde_json::to_vec(&fixture.batch(vec![fixture.request(
                        "direct",
                        Some(RepositoryHeadRef::Branch("missing-private-head".to_owned())),
                    )]))
                    .unwrap(),
                )
                .unwrap();
                assert!(run(&args).is_err());
            });
            provider.shutdown().unwrap();
            let spans = exporter.0.lock().unwrap();
            for name in [
                "checkout_direct",
                "clone_repository",
                "checkout_requested_head",
                "resolve_head",
            ] {
                assert!(spans.iter().any(|span| span.name == name), "missing {name}");
            }
            let repository = spans
                .iter()
                .find(|span| {
                    span.name == "repository_checkout"
                        && span.attributes.contains(&KeyValue::new("err", "Checkout"))
                })
                .unwrap();
            assert!(repository.attributes.contains(&KeyValue::new(
                "repo",
                "github.com/fixtures/source (checkout direct)"
            )));
            assert!(
                repository
                    .attributes
                    .contains(&KeyValue::new("result_ok", false))
            );
            assert!(spans.iter().any(|span| {
                span.name == "checkout_requested_head"
                    && span
                        .attributes
                        .contains(&KeyValue::new("head_kind", "commit"))
                    && span.attributes.contains(&KeyValue::new("result_ok", true))
            }));
            assert!(spans.iter().any(|span| {
                span.name == "checkout_requested_head"
                    && span
                        .attributes
                        .contains(&KeyValue::new("head_kind", "branch"))
                    && span.attributes.contains(&KeyValue::new("result_ok", false))
            }));
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            {
                for name in [
                    "seed_mirror",
                    "clone_from_mirror",
                    "writeback_mirror_packs",
                    "materialize_cached_head",
                ] {
                    assert!(spans.iter().any(|span| span.name == name), "missing {name}");
                }
                for path in ["cold_direct", "warm_mirror"] {
                    assert!(spans.iter().any(|span| span.name == "checkout"
                        && span.attributes.contains(&KeyValue::new("cache_path", path))));
                }
            }
            for span in spans.iter() {
                assert!(
                    span.attributes
                        .contains(&KeyValue::new("tags.cloud_agent", true))
                );
                assert!(span.end_time > span.start_time);
                let attributes = format!("{:?}", span.attributes);
                assert!(!attributes.contains("missing-private-head"));
                assert!(!attributes.contains(CANONICAL_URL));
                assert!(!attributes.contains(fixture.root.to_str().unwrap()));
            }
        },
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

// Fixtures and helpers shared by the tests above.

const CANONICAL_URL: &str = "https://github.com/fixtures/source.git";
#[test]
fn execution_policy_helper_subprocess() {
    let Some(requests_file) = std::env::var_os("WARP_TEST_POLICY_REQUESTS") else {
        return;
    };
    let report_file = PathBuf::from(std::env::var_os("WARP_TEST_POLICY_REPORT").unwrap());
    let cleanup = std::env::var_os("WARP_TEST_POLICY_CLEANUP").is_some();
    let strict = std::env::var_os("WARP_TEST_POLICY_STRICT").is_some();
    let args = EnvironmentCheckoutArgs {
        requests_file: requests_file.into(),
        report_file: report_file.clone(),
        remove_origins_only: cleanup,
        fail_if_target_exists: strict,
        legacy_preparation: std::env::var_os("WARP_TEST_POLICY_LEGACY").is_some(),
        managed_azure_devops_credentials: false,
    };
    let result = run(&args);
    match std::env::var("WARP_TEST_POLICY_EXPECT").unwrap().as_str() {
        "success" => result.unwrap(),
        "partial" => {
            assert!(result.is_err());
            assert!(report_file.exists());
        }
        "blocked" => {
            assert!(result.is_err());
            assert!(!report_file.exists());
        }
        value => panic!("unknown expectation {value}"),
    }
}

#[test]
fn execution_policy_checkout_enforces_binding_and_preparation() {
    fixture_test(
        "execution_policy_checkout_enforces_binding_and_preparation",
        |fixture| {
            use super::super::environment_preparation::{
                FILE_ENV, MODE_ENV, PreparationPolicy, PreparationRepository, launch_environment,
            };
            let sha = fixture.pinned();
            let branch = format!("benchmark-base/{sha}");
            git(
                &fixture.origin(),
                &["update-ref", &format!("refs/heads/{branch}"), &sha],
            );
            let root = dunce::canonicalize(fixture.work()).unwrap();
            let mut selected = fixture.request("original", None);
            selected.source.git_host = Some("source.example.test".into());
            selected.source.code_forge_instance_uid = Some("enterprise".into());
            selected.source.repo_owner = "configured".into();
            selected.source.repo_name = "original".into();
            let mut frozen = fixture.request("original", Some(RepositoryHeadRef::Branch(branch)));
            frozen.expected_sha = Some(sha.clone());
            frozen.fetch_branch_only = true;
            let mut mismatch = frozen.clone();
            mismatch.checkout_name = "mismatch".into();
            mismatch.expected_sha = Some(fixture.base());
            let mut mismatch_selection = selected.clone();
            mismatch_selection.source.repo_name = "mismatch".into();
            mismatch_selection.checkout_name = "mismatch".into();
            let mut policy = PreparationPolicy {
                task_id: "task".into(),
                execution_id: "execution".into(),
                working_dir: root.clone(),
                supports_deferred_repositories: true,
                deferred_git_identities: Some(HashMap::from([(
                    frozen.source.host().to_owned(),
                    ("remote-bot".into(), "remote-bot@example.test".into()),
                )])),
                eager: Vec::new(),
                deferred: vec![
                    PreparationRepository {
                        source: selected.source.clone(),
                        request: frozen,
                    },
                    PreparationRepository {
                        source: mismatch_selection.source.clone(),
                        request: mismatch,
                    },
                ],
                deferred_hooks: Vec::new(),
            };
            let mut eager = fixture.request("eager", None);
            eager.remove_origin = true;
            policy.eager.push(PreparationRepository {
                source: RepositoryIdentity {
                    repo_name: "eager".into(),
                    ..eager.source.clone()
                },
                request: eager.clone(),
            });
            let mut env = std::collections::HashMap::new();
            let owner = launch_environment(Some(&policy), Some("task"), &root, &mut env).unwrap();
            let scratch = TempDir::new().unwrap();
            let requests = scratch.path().join("requests.json");
            let invoke =
                |batch: &CheckoutBatch,
                 env: &std::collections::HashMap<std::ffi::OsString, std::ffi::OsString>,
                 strict: bool,
                 cleanup: bool,
                 expected: &str,
                 name: &str| {
                    let report = scratch.path().join(format!("{name}.json"));
                    fs::write(&requests, serde_json::to_vec(batch).unwrap()).unwrap();
                    let mut command =
                        isolated_test_command(fixture, "execution_policy_helper_subprocess");
                    command
                        .envs(env)
                        .env("WARP_TEST_POLICY_REQUESTS", &requests)
                        .env("WARP_TEST_POLICY_REPORT", &report)
                        .env("WARP_TEST_POLICY_EXPECT", expected);
                    if strict {
                        command.env("WARP_TEST_POLICY_STRICT", "1");
                    }
                    if cleanup {
                        command.env("WARP_TEST_POLICY_CLEANUP", "1");
                    }
                    let output = command.output().unwrap();
                    assert!(
                        output.status.success(),
                        "{name}: {}{}",
                        String::from_utf8_lossy(&output.stdout),
                        String::from_utf8_lossy(&output.stderr)
                    );
                    report
                };
            let mut batch = CheckoutBatch {
                working_dir: root.clone(),
                repositories: vec![selected.clone()],
            };
            for (name, key, value) in [
                ("missing-mode", MODE_ENV, ""),
                ("legacy-bypass", MODE_ENV, "legacy"),
                ("missing-file", FILE_ENV, ""),
                ("unreadable-file", FILE_ENV, "/absent/preparation.json"),
                ("stale-task", "OZ_RUN_ID", "other-task"),
                ("stale-execution", "WARP_EXECUTION_ID", "other-execution"),
                ("stale-root", "WARP_WORKSPACE_ROOT", "/other-root"),
            ] {
                let mut invalid = env.clone();
                invalid.insert(key.into(), value.into());
                invoke(&batch, &invalid, true, false, "blocked", name);
                assert!(!root.join("original").exists());
            }
            let malformed = scratch.path().join("malformed-policy.json");
            fs::write(&malformed, "{}").unwrap();
            let mut invalid = env.clone();
            invalid.insert(FILE_ENV.into(), malformed.into_os_string());
            invoke(&batch, &invalid, true, false, "blocked", "malformed");
            invoke(&batch, &env, false, false, "blocked", "strict-flag-dropped");
            let skill_source = CheckoutBatch {
                working_dir: root.clone(),
                repositories: vec![fixture.request("skill-source", None)],
            };
            invoke(
                &skill_source,
                &env,
                false,
                false,
                "blocked",
                "no-legacy-flag",
            );
            let mut legacy = env.clone();
            legacy.insert("WARP_TEST_POLICY_LEGACY".into(), "1".into());
            invoke(
                &skill_source,
                &legacy,
                false,
                false,
                "success",
                "legacy-flag",
            );
            assert!(root.join("skill-source").exists());
            batch.repositories[0] = fixture.request("substitute-identity", None);
            invoke(
                &batch,
                &env,
                true,
                false,
                "blocked",
                "substitute-not-original",
            );
            batch.repositories = vec![selected, mismatch_selection];
            let report = invoke(&batch, &env, true, false, "partial", "substituted");
            let report: CheckoutReport =
                serde_json::from_slice(&fs::read(report).unwrap()).unwrap();
            assert_eq!(report.requests[0].source.repo_owner, "fixtures");
            assert_eq!(report.requests[0].source.repo_name, "source");
            assert_eq!(report.requests[0].checkout_name, "original");
            assert!(report.requests[0].fetch_branch_only);
            assert_eq!(
                report.requests[0].expected_sha.as_deref(),
                Some(sha.as_str())
            );
            assert_eq!(report.outcomes[0].failure, None);
            assert_eq!(
                report.outcomes[0].resolved_head.as_deref(),
                Some(sha.as_str())
            );
            assert_eq!(
                report.outcomes[1].failure,
                Some(CheckoutFailureKind::VerifyHead)
            );
            assert_eq!(git(&root.join("original"), &["rev-parse", "HEAD"]), sha);
            assert_eq!(
                git(&root.join("original"), &["config", "--local", "user.name"]),
                "remote-bot"
            );
            assert_eq!(
                git(&root.join("original"), &["config", "--local", "user.email"]),
                "remote-bot@example.test"
            );
            eager.remove_origin = false;
            batch.repositories = vec![eager];
            invoke(&batch, &env, false, false, "success", "eager-clone");
            assert_eq!(git(&root.join("eager"), &["remote"]), "origin");
            invoke(&batch, &env, false, true, "success", "eager-cleanup");
            assert_eq!(git(&root.join("eager"), &["remote"]), "");
            drop(owner);
            invoke(&batch, &env, false, false, "blocked", "expired-owner");
        },
    );
}

#[test]
fn lazy_pins_verify_sha_origin_policy_and_never_fall_back() {
    fixture_test(
        "lazy_pins_verify_sha_origin_policy_and_never_fall_back",
        |fixture| {
            let sha = fixture.pinned();
            let branch = format!("benchmark-base/{sha}");
            git(
                &fixture.origin(),
                &["update-ref", &format!("refs/heads/{branch}"), &sha],
            );
            let mut frozen = fixture.request(
                "source-name",
                Some(RepositoryHeadRef::Branch(branch.clone())),
            );
            frozen.fetch_branch_only = true;
            frozen.expected_sha = Some(sha.clone());
            let mut mismatch = frozen.clone();
            mismatch.checkout_name = "mismatch".into();
            mismatch.expected_sha = Some(fixture.base());
            let mut missing = frozen.clone();
            missing.checkout_name = "missing".into();
            missing.head = Some(RepositoryHeadRef::Branch("benchmark-base/absent".into()));
            let mut source = fixture.request(
                "source-pin",
                Some(RepositoryHeadRef::CommitSha(sha.clone())),
            );
            source.expected_sha = Some(sha.clone());
            source.remove_origin = true;
            let batch = fixture.batch(vec![frozen, mismatch, missing, source]);
            let directory = TempDir::new().unwrap();
            let args = EnvironmentCheckoutArgs {
                requests_file: directory.path().join("requests.json"),
                report_file: directory.path().join("report.json"),
                remove_origins_only: false,
                fail_if_target_exists: true,
                legacy_preparation: false,
                managed_azure_devops_credentials: false,
            };
            fs::write(&args.requests_file, serde_json::to_vec(&batch).unwrap()).unwrap();
            assert!(run(&args).is_err());
            let report: CheckoutReport =
                serde_json::from_slice(&fs::read(&args.report_file).unwrap()).unwrap();
            assert_eq!(report.requests.len(), 4);
            assert_eq!(report.requests[0].checkout_name, "source-name");
            assert_eq!(report.outcomes[0].failure, None);
            assert_eq!(
                report.outcomes[0].resolved_head.as_deref(),
                Some(sha.as_str())
            );
            assert_eq!(
                report.outcomes[1].failure,
                Some(CheckoutFailureKind::VerifyHead)
            );
            assert_eq!(
                report.outcomes[1].resolved_head.as_deref(),
                Some(sha.as_str())
            );
            assert_eq!(
                report.outcomes[2].failure,
                Some(CheckoutFailureKind::Checkout)
            );
            assert_eq!(report.outcomes[3].failure, None);
            assert_eq!(
                report.outcomes[3].resolved_head.as_deref(),
                Some(sha.as_str())
            );
            let target = fixture.work().join("source-name");
            assert_eq!(
                git(&target, &["config", "--get", "remote.origin.fetch"]),
                format!("+refs/heads/{branch}:refs/remotes/origin/main")
            );
            assert_eq!(git(&target, &["rev-parse", "origin/HEAD"]), sha);
            assert_eq!(git(&fixture.work().join("source-pin"), &["remote"]), "");
            assert!(!fixture.mirror().exists());
        },
    );
}

struct Fixture {
    root: PathBuf,
}
#[test]
fn failed_direct_clone_leaves_a_retryable_target() {
    fixture_test("failed_direct_clone_leaves_a_retryable_target", |fixture| {
        fixture.prepare(fixture.request("ready", None), false);
        let preserved = fixture.work().join("ready");
        fs::write(preserved.join("README"), "uncommitted work\n").unwrap();
        let original_config = fs::read(preserved.join(".git/config")).unwrap();
        let unavailable = fixture.root.join("unavailable.git");
        fs::rename(fixture.origin(), &unavailable).unwrap();
        let batch = fixture.batch(vec![
            fixture.request("ready", None),
            fixture.request("retry", None),
        ]);
        let args = EnvironmentCheckoutArgs {
            requests_file: fixture.root.join("requests.json"),
            report_file: fixture.root.join("report.json"),
            remove_origins_only: false,
            fail_if_target_exists: false,
            legacy_preparation: false,
            managed_azure_devops_credentials: false,
        };
        fs::write(fixture.root.join("cache/git-mirrors"), "").unwrap();
        fs::write(&args.requests_file, serde_json::to_vec(&batch).unwrap()).unwrap();
        assert!(run(&args).is_err());
        let report: CheckoutReport =
            serde_json::from_slice(&fs::read(&args.report_file).unwrap()).unwrap();
        assert_eq!(
            report.outcomes[0].resolved_head.as_deref(),
            Some(git(&unavailable, &["rev-parse", "main"]).as_str())
        );
        assert_eq!(report.outcomes[1].failure, Some(CheckoutFailureKind::Clone));
        assert!(!fixture.work().join("retry").exists());

        fs::rename(&unavailable, fixture.origin()).unwrap();
        let retry = fixture.batch(vec![batch.repositories[1].clone()]);
        fs::write(&args.requests_file, serde_json::to_vec(&retry).unwrap()).unwrap();
        run(&args).unwrap();
        assert_eq!(
            git(&fixture.work().join("retry"), &["rev-parse", "HEAD"]),
            fixture.base()
        );
        assert_eq!(
            fs::read_to_string(preserved.join("README")).unwrap(),
            "uncommitted work\n"
        );
        assert_eq!(
            fs::read(preserved.join(".git/config")).unwrap(),
            original_config
        );
    });
}

#[cfg(unix)]
#[test]
fn failed_blob_transfer_cleans_partial_clone_before_retry() {
    fixture_test(
        "failed_blob_transfer_cleans_partial_clone_before_retry",
        |fixture| {
            use std::os::unix::fs::PermissionsExt as _;

            let transfers = fixture.root.join("transfers");
            let hook = fixture.root.join("fail-blob-transfer");
            fs::write(
                &hook,
                format!(
                    "#!/bin/sh\n\
                     echo transfer >> '{transfers}'\n\
                     if [ \"$(wc -l < '{transfers}')\" -eq 2 ]; then exit 1; fi\n\
                     exec \"$@\"\n",
                    transfers = transfers.display(),
                ),
            )
            .unwrap();
            fs::set_permissions(&hook, fs::Permissions::from_mode(0o700)).unwrap();
            git(
                &fixture.root,
                &[
                    "config",
                    "--file",
                    fixture.root.join("gitconfig").to_str().unwrap(),
                    "uploadpack.packObjectsHook",
                    hook.to_str().unwrap(),
                ],
            );
            let batch = fixture.batch(vec![fixture.request("retry", None)]);
            let target = fixture.work().join("retry");
            let outcomes = checkout_batch(&batch, None).unwrap();
            assert_eq!(fs::read_to_string(&transfers).unwrap().lines().count(), 2);
            assert!(
                outcomes[0]
                    .diagnostics
                    .contains("Clone succeeded, but checkout failed")
            );
            assert_eq!(outcomes[0].failure, Some(CheckoutFailureKind::Clone));
            assert!(!target.exists());

            assert_succeeded(&checkout_batch(&batch, None).unwrap());
            assert_eq!(git(&target, &["rev-parse", "HEAD"]), fixture.base());
            assert_eq!(
                fs::read_to_string(target.join("README")).unwrap(),
                "current blob\n"
            );
        },
    );
}

impl Fixture {
    fn origin(&self) -> PathBuf {
        self.root.join("origin.git")
    }
    fn work(&self) -> PathBuf {
        self.root.join("work")
    }
    fn seed(&self) -> PathBuf {
        self.root.join("seed")
    }
    fn base(&self) -> String {
        git(&self.origin(), &["rev-parse", "main"])
    }
    fn pinned(&self) -> String {
        git(&self.origin(), &["rev-parse", "refs/pinned/base"])
    }
    fn request(&self, name: &str, head: Option<RepositoryHeadRef>) -> CheckoutRequest {
        CheckoutRequest {
            anonymous_public: false,
            expected_sha: None,
            remove_origin: false,
            reuse_objects_from: None,
            sparse_paths: Vec::new(),

            source: RepositoryIdentity {
                git_host: None,
                code_forge_instance_uid: None,
                code_forge: RepositoryForge::GitHub,
                repo_owner: "fixtures".to_owned(),
                repo_name: "source".to_owned(),
            },
            checkout_name: name.to_owned(),
            head,
            fetch_branch_only: false,
        }
    }
    fn batch(&self, repositories: Vec<CheckoutRequest>) -> CheckoutBatch {
        CheckoutBatch {
            working_dir: self.work(),
            repositories,
        }
    }
    fn mirror(&self) -> PathBuf {
        self.root
            .join("cache/git-mirrors/v2")
            .join(mirror_key(&self.request("source", None)).as_str())
    }
    fn prepare(&self, request: CheckoutRequest, cached: bool) {
        let root = cached.then(optional_mirror_root).flatten();
        let results = checkout_batch(&self.batch(vec![request]), root.as_deref()).unwrap();
        assert_succeeded(&results);
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn full_objects(&self, target: &Path) {
        assert!(!target.join(".git/objects/info/alternates").exists());
        for line in git(target, &["rev-list", "--objects", "--all"]).lines() {
            let object = line.split(' ').next().unwrap();
            let output = Command::new("git")
                .current_dir(target)
                .env("GIT_NO_LAZY_FETCH", "1")
                .args([
                    "-c",
                    "remote.origin.promisor=false",
                    "cat-file",
                    "-e",
                    object,
                ])
                .output()
                .unwrap();
            assert!(output.status.success(), "missing reachable object {object}");
        }
    }
}

/// Runs `test` against a fixture. The test body executes in a re-run of the test process that
/// is isolated from the user's git configuration; the outer invocation only sets that up.
fn fixture_test(name: &str, test: impl FnOnce(&Fixture)) {
    if let Some(root) = std::env::var_os("WARP_TEST_CHECKOUT_ROOT") {
        let _mirrors = FeatureFlag::GitMirrorCache.override_enabled(true);
        test(&Fixture { root: root.into() });
        return;
    }
    let tmp = TempDir::new().unwrap();
    run_isolated(&create_fixture(tmp.path()), name);
}

/// Creates the origin repository, its seed history, and the git config that maps the canonical
/// clone URL to the origin.
fn create_fixture(root: &Path) -> Fixture {
    for directory in ["origin.git", "seed", "work", "cache"] {
        fs::create_dir(root.join(directory)).unwrap();
    }
    let fixture = Fixture {
        root: root.to_owned(),
    };
    git(&fixture.origin(), &["init", "--bare", "-b", "main"]);
    git(
        &fixture.origin(),
        &["config", "uploadpack.allowFilter", "true"],
    );
    git(
        &fixture.origin(),
        &["config", "uploadpack.allowAnySHA1InWant", "true"],
    );
    git(&fixture.seed(), &["init", "-b", "main"]);
    git(
        &fixture.seed(),
        &["config", "user.name", "Checkout Fixture"],
    );
    git(
        &fixture.seed(),
        &["config", "user.email", "checkout@example.com"],
    );
    git(&fixture.seed(), &["config", "commit.gpgsign", "false"]);
    for value in ["old blob\n", "current blob\n"] {
        fs::write(fixture.seed().join("README"), value).unwrap();
        git(&fixture.seed(), &["add", "."]);
        git(&fixture.seed(), &["commit", "-m", "history"]);
    }
    git(
        &fixture.seed(),
        &[
            "remote",
            "add",
            "origin",
            fixture.origin().to_str().unwrap(),
        ],
    );
    git(&fixture.seed(), &["push", "origin", "main"]);
    fs::write(fixture.seed().join("PINNED"), "hidden object\n").unwrap();
    git(&fixture.seed(), &["add", "."]);
    git(&fixture.seed(), &["commit", "-m", "hidden"]);
    git(
        &fixture.seed(),
        &["push", "origin", "HEAD:refs/pinned/base"],
    );
    let config = root.join("gitconfig");
    let url = url::Url::from_file_path(fixture.origin())
        .unwrap()
        .to_string();
    git(
        root,
        &[
            "config",
            "--file",
            config.to_str().unwrap(),
            &format!("url.{url}.insteadOf"),
            CANONICAL_URL,
        ],
    );
    fixture
}

/// Builds the command that reruns test `name` in a fresh process whose git configuration and
/// mirror cache point at this fixture.
fn isolated_test_command(fixture: &Fixture, name: &str) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    #[cfg(windows)]
    command.creation_flags(0);
    command
        .args([
            "--exact",
            &format!("ai::agent_sdk::driver::environment_checkout::tests::{name}"),
            "--nocapture",
        ])
        .env("WARP_TEST_CHECKOUT_ROOT", &fixture.root)
        .env("GIT_CONFIG_GLOBAL", fixture.root.join("gitconfig"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("WARP_ISOLATION_PLATFORM", "namespace")
        .env("WARP_BUILD_CACHE_ROOT", fixture.root.join("cache"))
        .env(super::super::environment_preparation::MODE_ENV, "legacy")
        .env(super::super::environment_preparation::FILE_ENV, "")
        .env("WARP_EXECUTION_ID", "")
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE");
    command
}

fn run_isolated(fixture: &Fixture, name: &str) {
    let output = isolated_test_command(fixture, name).output().unwrap();
    assert!(
        !String::from_utf8_lossy(&output.stdout).contains("fixture-only-secret-not-a-real-token")
    );
    assert!(
        !String::from_utf8_lossy(&output.stderr).contains("fixture-only-secret-not-a-real-token")
    );
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn is_partial_clone(target: &Path) -> bool {
    fs::read_to_string(target.join(".git/config"))
        .unwrap()
        .contains("promisor")
}

fn checkout_batch(
    batch: &CheckoutBatch,
    mirror_root: Option<&Path>,
) -> anyhow::Result<Vec<CheckoutOutcome>> {
    block_on(Compat::new(super::checkout_batch(
        batch,
        mirror_root,
        false,
        false,
    )))
}

fn assert_succeeded(outcomes: &[CheckoutOutcome]) {
    assert!(
        outcomes.iter().all(|outcome| outcome.failure.is_none()),
        "{outcomes:?}"
    );
}

fn git(cwd: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(cwd)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

struct HttpRemote {
    address: std::net::SocketAddr,
    stop: Arc<AtomicBool>,
    received: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl HttpRemote {
    fn new(root: &Path, authorization: String) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let received = Arc::new(AtomicBool::new(false));
        let worker_stop = stop.clone();
        let worker_received = received.clone();
        let root = root.to_owned();
        let thread = thread::spawn(move || {
            while !worker_stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        serve_git_http(stream, &root, &authorization, &worker_received)
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(error) => panic!("Git fixture accept: {error}"),
                }
            }
        });
        Self {
            address,
            stop,
            received,
            thread: Some(thread),
        }
    }
}

impl Drop for HttpRemote {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.thread.take().unwrap().join().unwrap();
    }
}

fn serve_git_http(mut stream: TcpStream, root: &Path, authorization: &str, received: &AtomicBool) {
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
    let mut first = String::new();
    reader.read_line(&mut first).unwrap();
    let mut length = 0;
    let mut authenticated = false;
    let mut content_type = String::new();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        if line.trim().is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            match name.to_ascii_lowercase().as_str() {
                "content-length" => length = value.trim().parse::<usize>().unwrap(),
                "authorization" => authenticated = value.trim() == authorization,
                "content-type" => content_type = value.trim().to_owned(),
                _ => {}
            }
        }
    }
    if !authenticated {
        stream.write_all(b"HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"fixture\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
        return;
    }
    received.store(true, Ordering::SeqCst);
    thread::sleep(Duration::from_millis(100));
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap();
    let uri = parts.next().unwrap();
    let (path, query) = uri.split_once('?').unwrap_or((uri, ""));
    let mut child = Command::new("git")
        .arg("http-backend")
        .env("GIT_PROJECT_ROOT", root)
        .env("GIT_HTTP_EXPORT_ALL", "1")
        .env("REQUEST_METHOD", method)
        .env("PATH_INFO", path)
        .env("QUERY_STRING", query)
        .env("CONTENT_TYPE", content_type)
        .env("CONTENT_LENGTH", length.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(&body).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    stream
        .write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n")
        .unwrap();
    stream.write_all(&output.stdout).unwrap();
}

#[test]
fn sparse_workspace_direct_and_mirror_checkouts_materialize_only_requested_paths_and_open_with_git2()
 {
    fixture_test(
        "sparse_workspace_direct_and_mirror_checkouts_materialize_only_requested_paths_and_open_with_git2",
        |fixture| {
            let seed = fixture.seed();
            fs::create_dir_all(seed.join("skills/wanted")).unwrap();
            fs::create_dir_all(seed.join("unrelated/dir")).unwrap();
            fs::write(
                seed.join("skills/wanted/SKILL.md"),
                "---\nname: wanted\n---\n",
            )
            .unwrap();
            fs::write(seed.join("unrelated/dir/large.txt"), "not needed\n").unwrap();
            git(
                &seed,
                &["add", "skills/wanted/SKILL.md", "unrelated/dir/large.txt"],
            );
            git(&seed, &["commit", "-m", "add skill and unrelated dir"]);
            let tip = git(&seed, &["rev-parse", "HEAD"]);
            git(&seed, &["push", "origin", "HEAD:refs/heads/main"]);

            // 1. Sparse workspace-object reuse
            fixture.prepare(fixture.request("workspace", None), false);
            let mut ws_req = fixture.request("sparse-ws", None);
            ws_req.reuse_objects_from = Some(fixture.work().join("workspace"));
            ws_req.sparse_paths = vec!["skills/wanted".into()];

            // 2. Sparse direct checkout (default branch + pinned commit)
            let mut direct_default = fixture.request("sparse-direct", None);
            direct_default.sparse_paths = vec!["skills/wanted".into()];
            let mut direct_pin = fixture.request(
                "sparse-pin",
                Some(RepositoryHeadRef::CommitSha(tip.clone())),
            );
            direct_pin.sparse_paths = vec!["skills/wanted".into()];

            let outcomes = checkout_batch(
                &fixture.batch(vec![ws_req, direct_default, direct_pin]),
                None,
            )
            .unwrap();
            assert_succeeded(&outcomes);

            // 3. Warm mirror sparse checkout + in-batch mirror refresh reuse across 2 requests
            let seed_mirror_req = fixture.request("seed-mirror", None);
            let seed_outcomes = checkout_batch(
                &fixture.batch(vec![seed_mirror_req]),
                optional_mirror_root().as_deref(),
            )
            .unwrap();
            assert_succeeded(&seed_outcomes);

            let mut mirror_default = fixture.request("sparse-mirror-default", None);
            mirror_default.sparse_paths = vec!["skills/wanted".into()];
            let mut mirror_pin = fixture.request(
                "sparse-mirror-pin",
                Some(RepositoryHeadRef::CommitSha(tip.clone())),
            );
            mirror_pin.sparse_paths = vec!["skills/wanted".into()];
            let mirror_outcomes = checkout_batch(
                &fixture.batch(vec![mirror_default, mirror_pin]),
                optional_mirror_root().as_deref(),
            )
            .unwrap();
            assert_succeeded(&mirror_outcomes);

            for name in [
                "sparse-ws",
                "sparse-direct",
                "sparse-pin",
                "sparse-mirror-default",
                "sparse-mirror-pin",
            ] {
                let target = fixture.work().join(name);
                assert!(
                    target.join("skills/wanted/SKILL.md").is_file(),
                    "{name} missing requested skill"
                );
                assert!(
                    !target.join("unrelated/dir/large.txt").exists(),
                    "{name} should not materialize unrelated directory"
                );
                assert_eq!(
                    git(&target, &["rev-parse", "HEAD"]),
                    tip,
                    "{name} HEAD mismatch"
                );
                if !name.starts_with("sparse-mirror-") {
                    let repo = git2::Repository::open(&target)
                        .unwrap_or_else(|err| panic!("git2 failed to open {name}: {err}"));
                    let head = repo
                        .head()
                        .unwrap()
                        .peel_to_commit()
                        .unwrap()
                        .id()
                        .to_string();
                    assert_eq!(head, tip, "{name} git2 HEAD mismatch");
                }
                let config = fs::read_to_string(target.join(".git/config")).unwrap();
                assert!(
                    !config.contains("file://"),
                    "{name} retained temporary file:// promisor remote in .git/config"
                );
            }
        },
    );
}
