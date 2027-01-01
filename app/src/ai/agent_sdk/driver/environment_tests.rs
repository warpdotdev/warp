use std::fs;
use std::path::{Path, PathBuf};

use cloud_object_models::{AmbientAgentEnvironment, CodeForge, SourceRepo};
use command::blocking::Command;
use futures::channel::oneshot;
use futures::executor::block_on;
use futures::future::{pending, ready};
use futures::poll;
use warp_cli::agent::{
    RepositoryForge, RepositoryHeadRef, RepositoryIdentity, RepositoryPreparationOverride,
};
use warp_core::command::ExitCode;
use warp_terminal::shell::ShellType;

use super::super::environment_checkout_protocol::{
    CheckoutBatch, CheckoutFailureKind, CheckoutOutcome, CheckoutReport, CheckoutRequest,
    CloneFailureCredentialIdentity, ResolvedHeads, is_valid_git_object_id,
};
use super::{
    CheckoutHelperResult, CloneFailureIdentityDiagnostics, ExecutedCommand,
    PrepareEnvironmentError, RepositoryCloneRequest, ResolvedRepository,
    SETUP_COMMAND_OUTPUT_TRUNCATION_MARKER, SetupCommandPhase, WorkspaceConfiguration,
    await_checkout_helper, await_setup_phase, build_checkout_helper_command,
    checkout_failure_error, checkout_with_clone_retry, environment_snapshot, merge_repos_deduped,
    parse_resolved_head_sha, read_checkout_report, reported_resolved_heads,
    repository_clone_requests, setup_command_failure, single_repo_name,
    validate_repository_preparation_overrides,
};
use crate::ai::agent_sdk::driver::AgentDriverError;

fn checkout_outcome(
    index: usize,
    failure: Option<CheckoutFailureKind>,
    diagnostics: &str,
) -> CheckoutOutcome {
    CheckoutOutcome {
        request_index: index,
        failure,
        diagnostics: diagnostics.to_owned(),
        duration_ms: 0,
        resolved_head: failure
            .is_none()
            .then(|| "0123456789abcdef0123456789abcdef01234567".to_owned()),
    }
}

#[test]
fn assignment_command_failure_redacts_command_and_output() {
    let error = super::ShellCommandKind::Assignment.classify_error(setup_command_failure(
        "./configure AKIAIOSFODNN7EXAMPLE".into(),
        Some("failed with AKIAIOSFODNN7EXAMPLE".into()),
    ));
    assert!(matches!(
        &error,
        PrepareEnvironmentError::AssignmentCommand { .. }
    ));
    assert!(!format!("{error:?}").contains("AKIAIOSFODNN7EXAMPLE"));
    assert!(
        error
            .to_string()
            .starts_with("Failed to run assignment command:")
    );
}

#[test]
fn assignment_shell_exit_redacts_command_and_output() {
    let error = super::ShellCommandKind::Assignment.classify_error(
        PrepareEnvironmentError::TerminalDriver {
            source: AgentDriverError::SetupCommandExitedShell {
                command: "exit # AKIAIOSFODNN7EXAMPLE".into(),
                output: Some("  fatal: https://user:secret@example.com/repo.git  ".into()),
            },
        },
    );
    match &error {
        PrepareEnvironmentError::AssignmentCommandExitedShell { command, output } => {
            assert!(!command.contains("AKIAIOSFODNN7EXAMPLE"));
            assert_eq!(
                output.as_deref(),
                Some("fatal: https://***@example.com/repo.git")
            );
        }
        other => panic!("expected AssignmentCommandExitedShell, got {other:?}"),
    }
    assert!(!format!("{error:?}").contains("AKIAIOSFODNN7EXAMPLE"));
    assert!(!format!("{error:?}").contains("user:secret"));
}

#[test]
fn assignment_timeout_preserves_phase_and_redaction() {
    let error = block_on(await_setup_phase::<()>(
        2,
        "./configure AKIAIOSFODNN7EXAMPLE",
        SetupCommandPhase::ResetWorkingDirectory,
        pending(),
        ready(()),
    ))
    .unwrap_err();
    let error = super::ShellCommandKind::Assignment.classify_error(error);
    assert!(matches!(
        &error,
        PrepareEnvironmentError::AssignmentCommandTimedOut {
            command_index: 2,
            phase: SetupCommandPhase::ResetWorkingDirectory,
            timeout_seconds: 30,
            ..
        }
    ));
    assert!(!format!("{error:?}").contains("AKIAIOSFODNN7EXAMPLE"));
}

fn checkout_result(outcomes: Vec<CheckoutOutcome>) -> CheckoutHelperResult {
    CheckoutHelperResult {
        command_result: ExecutedCommand {
            exit_code: i32::from(outcomes.iter().any(|outcome| outcome.failure.is_some())).into(),
            block_id: super::BlockId::new(),
        },
        report: Some(CheckoutReport {
            outcomes,
            ..Default::default()
        }),
    }
}

#[test]
fn clone_retry_preserves_successful_checkouts_and_all_resolved_heads() {
    let batch = checkout_batch(["ready", "rejected", "unknown"]);
    let mut passes = Vec::new();
    let mut successful = checkout_outcome(0, None, "");
    successful.resolved_head = Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned());
    let mut results = [
        checkout_result(vec![
            successful,
            checkout_outcome(1, Some(CheckoutFailureKind::Clone), "Authentication failed"),
            checkout_outcome(2, Some(CheckoutFailureKind::Clone), ""),
        ]),
        checkout_result(vec![
            checkout_outcome(0, None, ""),
            checkout_outcome(1, None, ""),
        ]),
    ]
    .into_iter();
    let mut delays = 0;

    let result = block_on(checkout_with_clone_retry(
        &batch,
        |batch| {
            passes.push(batch.repositories);
            ready(Ok(results.next().unwrap()))
        },
        async {
            delays += 1;
        },
    ))
    .unwrap();

    assert_eq!(delays, 1);
    assert_eq!(
        passes,
        vec![
            batch.repositories.clone(),
            vec![batch.repositories[1].clone(), batch.repositories[2].clone(),]
        ]
    );
    assert_eq!(result.command_result.exit_code, 0.into());
    let heads = reported_resolved_heads(&result.report.unwrap(), &batch);
    assert_eq!(
        heads,
        ResolvedHeads::from([
            (
                "ready".to_owned(),
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned()
            ),
            (
                "rejected".to_owned(),
                "0123456789abcdef0123456789abcdef01234567".to_owned()
            ),
            (
                "unknown".to_owned(),
                "0123456789abcdef0123456789abcdef01234567".to_owned()
            ),
        ])
    );
}

#[test]
fn clone_retry_stops_after_second_failure_and_preserves_identity() {
    let batch = checkout_batch(["first", "second"]);
    let mut attempts = 0;
    let result = block_on(checkout_with_clone_retry(
        &batch,
        |batch| {
            attempts += 1;
            let mut result = checkout_result(
                batch
                    .repositories
                    .iter()
                    .enumerate()
                    .map(|(index, _)| {
                        checkout_outcome(
                            index,
                            Some(CheckoutFailureKind::Clone),
                            "HTTP Basic: Access denied",
                        )
                    })
                    .collect(),
            );
            result.report.as_mut().unwrap().identity_diagnostics =
                Some(CloneFailureIdentityDiagnostics {
                    author: Some("Fixture".to_owned()),
                    credentials: Vec::new(),
                });
            ready(Ok(result))
        },
        ready(()),
    ))
    .unwrap();
    assert_eq!(attempts, 2);
    assert_ne!(result.command_result.exit_code, 0.into());
    let repos = repository_clone_requests(
        &[
            repo(CodeForge::GitHub, "warpdotdev", "first"),
            repo(CodeForge::GitHub, "warpdotdev", "second"),
        ],
        &[],
        false,
    )
    .unwrap();
    let error = checkout_failure_error(&repos, result.report, None);
    assert!(
        matches!(&error, PrepareEnvironmentError::CloneRepo { repo_name, .. } if repo_name == "warpdotdev/first, warpdotdev/second")
    );
    let message = error.to_string();
    assert!(message.contains("first: clone was retried once and still failed"));
    assert!(message.contains("second: clone was retried once and still failed"));
    assert!(message.contains("Author: Fixture"));
}

#[test]
fn clone_retry_retains_identity_for_other_failed_forges() {
    let mut batch = checkout_batch(["forbidden", "rejected"]);
    batch.repositories[1].source.code_forge = RepositoryForge::GitLab;
    let github = CloneFailureCredentialIdentity {
        host: "github.com".to_owned(),
        checkout_name: None,
        username: Some("github-user".to_owned()),
    };
    let gitlab = CloneFailureCredentialIdentity {
        host: "gitlab.com".to_owned(),
        checkout_name: None,
        username: Some("gitlab-user".to_owned()),
    };
    let mut first = checkout_result(vec![
        checkout_outcome(0, Some(CheckoutFailureKind::Checkout), "HTTP 403"),
        checkout_outcome(1, Some(CheckoutFailureKind::Clone), "Authentication failed"),
    ]);
    first.report.as_mut().unwrap().identity_diagnostics = Some(CloneFailureIdentityDiagnostics {
        author: Some("Fixture".to_owned()),
        credentials: vec![github.clone(), gitlab.clone()],
    });
    let mut retry = checkout_result(vec![checkout_outcome(
        0,
        Some(CheckoutFailureKind::Clone),
        "Authentication failed",
    )]);
    retry.report.as_mut().unwrap().identity_diagnostics = Some(CloneFailureIdentityDiagnostics {
        author: None,
        credentials: vec![CloneFailureCredentialIdentity {
            host: "gitlab.com".to_owned(),
            checkout_name: None,
            username: None,
        }],
    });
    let mut results = [first, retry].into_iter();

    let result = block_on(checkout_with_clone_retry(
        &batch,
        |_| ready(Ok(results.next().unwrap())),
        ready(()),
    ))
    .unwrap();

    let identity = result.report.unwrap().identity_diagnostics.unwrap();
    assert_eq!(identity.author.as_deref(), Some("Fixture"));
    assert!(identity.credentials.contains(&github));
    assert!(identity.credentials.contains(&gitlab));
}

#[test]
fn clone_retry_does_not_retry_or_delay_other_failure_kinds() {
    let batch = checkout_batch(["failed"]);
    for kind in [
        CheckoutFailureKind::Checkout,
        CheckoutFailureKind::VerifyHead,
        CheckoutFailureKind::RemoveOrigin,
        CheckoutFailureKind::RemoveTarget,
    ] {
        let mut attempts = 0;
        let result = block_on(checkout_with_clone_retry(
            &batch,
            |_| {
                attempts += 1;
                ready(Ok(checkout_result(vec![checkout_outcome(
                    0,
                    Some(kind),
                    "Authentication failed",
                )])))
            },
            async { panic!("non-clone failures must not delay") },
        ))
        .unwrap();
        assert_eq!(attempts, 1, "{kind:?}");
        assert_ne!(result.command_result.exit_code, 0.into());
    }
}

#[test]
fn clone_retry_preserves_other_checkout_errors() {
    let batch = checkout_batch(["forbidden", "rejected"]);
    let mut results = [
        checkout_result(vec![
            checkout_outcome(0, Some(CheckoutFailureKind::Checkout), "HTTP 403"),
            checkout_outcome(1, Some(CheckoutFailureKind::Clone), "Authentication failed"),
        ]),
        checkout_result(vec![checkout_outcome(0, None, "")]),
    ]
    .into_iter();
    let result = block_on(checkout_with_clone_retry(
        &batch,
        |_| ready(Ok(results.next().unwrap())),
        ready(()),
    ))
    .unwrap();
    assert_ne!(result.command_result.exit_code, 0.into());
    let report = result.report.unwrap();
    assert_eq!(
        report
            .failures()
            .map(|failure| failure.request_index)
            .collect::<Vec<_>>(),
        [0]
    );
    assert!(reported_resolved_heads(&report, &batch).contains_key("rejected"));
}

#[test]
fn clone_retry_does_not_accept_a_missing_retry_report() {
    let batch = checkout_batch(["rejected"]);
    let mut retry = checkout_result(Vec::new());
    retry.report = None;
    let mut results = [
        checkout_result(vec![checkout_outcome(
            0,
            Some(CheckoutFailureKind::Clone),
            "Authentication failed",
        )]),
        retry,
    ]
    .into_iter();
    let result = block_on(checkout_with_clone_retry(
        &batch,
        |_| ready(Ok(results.next().unwrap())),
        ready(()),
    ))
    .unwrap();
    assert_ne!(result.command_result.exit_code, 0.into());
    assert!(
        result
            .report
            .unwrap()
            .failures()
            .next()
            .unwrap()
            .diagnostics
            .contains("failed without a complete checkout report")
    );
}

#[test]
fn resolved_repositories_apply_origin_policy_per_checkout() {
    let first = SourceRepo::new(CodeForge::GitHub, "owner".into(), "first".into());
    let second = SourceRepo::new(CodeForge::GitLab, "owner".into(), "second".into());
    let workspace = WorkspaceConfiguration::from_resolved(
        vec![
            ResolvedRepository {
                expected_sha: None,

                source: first,
                checkout: None,
                clone_from: None,
                preserve_origin: true,
            },
            ResolvedRepository {
                expected_sha: None,

                source: second,
                checkout: Some(RepositoryHeadRef::Branch("feature".into())),
                clone_from: Some(SourceRepo::new(
                    CodeForge::GitLab,
                    "source".into(),
                    "second".into(),
                )),
                preserve_origin: false,
            },
        ],
        Vec::new(),
        vec!["make setup".into()],
    )
    .unwrap();
    assert_eq!(workspace.setup_commands, vec!["make setup"]);
    let requests = workspace.clone_requests;
    assert!(!requests[0].remove_origin);
    assert!(requests[1].remove_origin);
    assert!(requests[1].fetch_branch_only);
    assert_eq!(requests[1].remote.owner, "source");
}

#[test]
fn eager_checkouts_on_different_github_hosts_cannot_use_the_same_directory() {
    let public = resolved_repo(CodeForge::GitHub, "owner", "repo");
    let mut enterprise = public.clone();
    enterprise.source.git_host = Some("github.company.com".into());
    enterprise.source.code_forge_instance_uid = Some("enterprise".into());
    let result =
        WorkspaceConfiguration::from_resolved(vec![public, enterprise], Vec::new(), Vec::new());
    assert!(
        matches!(result, Err(PrepareEnvironmentError::CloneDirectoryCollision {
        first_owner, second_owner, ..
    }) if first_owner == "github.com/owner" && second_owner == "github.company.com/owner")
    );
}

#[test]
fn deferred_policy_keeps_identities_for_unused_target_selection() {
    let root = tempfile::TempDir::new().unwrap();
    let mut workspace = WorkspaceConfiguration::from_resolved(
        Vec::new(),
        vec![
            resolved_repo(CodeForge::GitHub, "first", "api"),
            resolved_repo(CodeForge::GitLab, "second", "api-other"),
        ],
        Vec::new(),
    )
    .unwrap();
    workspace
        .bind_execution(
            "task".into(),
            "execution".into(),
            root.path().to_owned(),
            true,
            &[],
        )
        .unwrap();
    let policy = workspace.preparation_policy.unwrap();
    let mut requests = policy
        .deferred
        .iter()
        .map(|record| record.request.clone())
        .collect::<Vec<_>>();
    requests[1].checkout_name = "api-second".into();
    let mut batch = CheckoutBatch {
        working_dir: root.path().to_owned(),
        repositories: requests,
    };
    policy.resolve(&mut batch, true, false).unwrap();
    assert_eq!(batch.repositories[0].checkout_name, "api");
    assert_eq!(batch.repositories[1].checkout_name, "api-second");
    assert!(workspace.source_repos.is_empty());
}

#[test]
fn duplicate_resolved_repositories_fail_before_clone() {
    let repositories = (0..2)
        .map(|_| ResolvedRepository {
            expected_sha: None,

            source: SourceRepo::new(CodeForge::GitHub, "owner".into(), "repo".into()),
            checkout: None,
            clone_from: None,
            preserve_origin: true,
        })
        .collect::<Vec<_>>();
    assert!(WorkspaceConfiguration::from_resolved(repositories, Vec::new(), Vec::new()).is_err());
}

#[test]
fn checkout_helper_timeout_covers_command_start_and_exit() {
    for command_started in [false, true] {
        block_on(async {
            let (start_tx, start_rx) = oneshot::channel::<()>();
            let (exit_tx, exit_rx) = oneshot::channel::<ExitCode>();
            let (deadline_tx, deadline_rx) = oneshot::channel::<()>();
            let operation = async {
                start_rx.await.unwrap();
                Ok(exit_rx.await.unwrap())
            };
            let mut wait = Box::pin(await_checkout_helper(operation, deadline_rx));
            assert!(poll!(wait.as_mut()).is_pending());
            if command_started {
                start_tx.send(()).unwrap();
                assert!(poll!(wait.as_mut()).is_pending());
            }
            deadline_tx.send(()).unwrap();

            assert!(matches!(
                wait.await,
                Err(PrepareEnvironmentError::CheckoutHelperTimedOut {
                    timeout_seconds: 1800
                })
            ));
            assert!(exit_tx.is_canceled());
        });
    }
}

#[test]
fn checkout_helper_completion_preserves_command_result() {
    assert_eq!(
        block_on(await_checkout_helper(ready(Ok(17)), pending::<()>())).unwrap(),
        17
    );
    assert!(matches!(
        block_on(await_checkout_helper(
            ready(Err::<(), _>(PrepareEnvironmentError::InvalidRuntimeState)),
            pending::<()>()
        )),
        Err(PrepareEnvironmentError::InvalidRuntimeState)
    ));
}

#[test]
fn setup_timeout_covers_command_start_and_exit_without_resetting_deadline() {
    for command_started in [false, true] {
        block_on(async {
            let (start_tx, start_rx) = oneshot::channel::<()>();
            let (exit_tx, exit_rx) = oneshot::channel::<ExitCode>();
            let (deadline_tx, deadline_rx) = oneshot::channel::<()>();
            let operation = async {
                start_rx.await.unwrap();
                Ok(exit_rx.await.unwrap())
            };
            let mut wait = Box::pin(await_setup_phase(
                2,
                "./setup.sh",
                SetupCommandPhase::Execute,
                operation,
                deadline_rx,
            ));
            assert!(poll!(wait.as_mut()).is_pending());
            let start_tx = if command_started {
                start_tx.send(()).unwrap();
                assert!(poll!(wait.as_mut()).is_pending());
                None
            } else {
                Some(start_tx)
            };
            deadline_tx.send(()).unwrap();
            let error = wait.await.unwrap_err();
            assert_eq!(
                error.to_string(),
                "Setup command #2 timed out after 1800s while waiting for command to complete: `./setup.sh`"
            );
            if let Some(start_tx) = start_tx {
                assert!(start_tx.is_canceled());
            }
            assert!(exit_tx.is_canceled());
        });
    }
}
#[test]
fn reported_heads_are_keyed_by_checkout_name_and_omit_unresolved_heads() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("report.json");
    let sha = "0123456789abcdef0123456789abcdef01234567";
    std::fs::write(
        &path,
        format!(
            r#"{{"outcomes":[
                {{"request_index":0,"failure":null,"diagnostics":"","duration_ms":12,"resolved_head":"{sha}"}},
                {{"request_index":1,"failure":null,"diagnostics":"","duration_ms":34,"resolved_head":"not-a-sha"}}
            ]}}"#
        ),
    )
    .unwrap();
    let report = read_checkout_report(&path, 2).unwrap();
    assert!(!path.exists());
    assert_eq!(report.outcomes[0].duration_ms, 12);
    assert_eq!(
        reported_resolved_heads(&report, &checkout_batch(["warp", "invalid"])),
        ResolvedHeads::from([("warp".to_owned(), sha.to_owned())])
    );
}

#[cfg(unix)]
#[test]
fn head_probe_timeout_preserves_later_snapshot_repositories() {
    if std::env::var_os("WARP_TEST_HEAD_PROBE").is_none() {
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "ai::agent_sdk::driver::environment::tests::head_probe_timeout_preserves_later_snapshot_repositories",
                "--nocapture",
            ])
            .env("WARP_TEST_HEAD_PROBE", "1")
            .env(super::super::environment_preparation::MODE_ENV, "legacy")
            .env(super::super::environment_preparation::FILE_ENV, "")
            .env("WARP_EXECUTION_ID", "")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    use std::io::Write as _;

    use nix::sys::stat::Mode;
    use nix::unistd::mkfifo;
    use warp_cli::environment_checkout::EnvironmentCheckoutArgs;
    use warp_features::FeatureFlag;

    let _mirrors = FeatureFlag::GitMirrorCache.override_enabled(false);
    let directory = tempfile::tempdir().unwrap();
    let git = |cwd: &Path, args: &[&str]| {
        let output = Command::new("git")
            .current_dir(cwd)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    for name in ["before", "slow-1", "slow-2", "slow-3", "slow-4", "later"] {
        let target = directory.path().join(name);
        fs::create_dir(&target).unwrap();
        git(&target, &["init", "--quiet", "-b", "main"]);
        fs::write(
            target.join(".git/config"),
            "[core]\nrepositoryformatversion = 0\nbare = false\nhooksPath = /dev/null\n\
             [user]\nname = Checkout Fixture\nemail = checkout@example.com\n\
             [commit]\ngpgsign = false\n",
        )
        .unwrap();
        git(&target, &["commit", "--quiet", "--allow-empty", "-m", name]);
    }
    let before = git(
        &directory.path().join("before"),
        &["rev-parse", "--verify", "HEAD"],
    );
    let later = git(
        &directory.path().join("later"),
        &["rev-parse", "--verify", "HEAD"],
    );
    let fifo = directory.path().join("blocked-config");
    mkfifo(&fifo, Mode::S_IRUSR | Mode::S_IWUSR).unwrap();
    for name in ["slow-1", "slow-2", "slow-3", "slow-4"] {
        writeln!(
            fs::OpenOptions::new()
                .append(true)
                .open(directory.path().join(name).join(".git/config"))
                .unwrap(),
            "[include]\npath = \"{}\"",
            fifo.display()
        )
        .unwrap();
    }
    let mut batch = checkout_batch(["before", "slow-1", "slow-2", "slow-3", "slow-4", "later"]);
    batch.working_dir = directory.path().to_owned();
    let args = EnvironmentCheckoutArgs {
        requests_file: directory.path().join("requests.json"),
        report_file: directory.path().join("report.json"),
        remove_origins_only: false,
        fail_if_target_exists: false,
        legacy_preparation: false,
        managed_azure_devops_credentials: false,
    };
    fs::write(&args.requests_file, serde_json::to_vec(&batch).unwrap()).unwrap();

    super::super::environment_checkout::run(&args).unwrap();

    let report = read_checkout_report(&args.report_file, 6).unwrap();
    assert!(report.failures().next().is_none());
    assert_eq!(
        report
            .outcomes
            .iter()
            .map(|outcome| (outcome.request_index, outcome.resolved_head.as_deref()))
            .collect::<Vec<_>>(),
        vec![
            (0, Some(before.as_str())),
            (1, None),
            (2, None),
            (3, None),
            (4, None),
            (5, Some(later.as_str()))
        ]
    );
    let requests = repository_clone_requests(
        &[
            repo(CodeForge::GitHub, "warpdotdev", "before"),
            repo(CodeForge::GitHub, "warpdotdev", "slow-1"),
            repo(CodeForge::GitHub, "warpdotdev", "slow-2"),
            repo(CodeForge::GitHub, "warpdotdev", "slow-3"),
            repo(CodeForge::GitHub, "warpdotdev", "slow-4"),
            repo(CodeForge::GitHub, "warpdotdev", "later"),
        ],
        &[],
        false,
    )
    .unwrap();
    let snapshot = environment_snapshot(
        &requests,
        directory.path(),
        &reported_resolved_heads(&report, &batch),
    );
    assert_eq!(
        snapshot
            .repositories
            .iter()
            .map(|revision| (
                revision.checkout_path.as_str(),
                revision.resolved_head_sha.as_str()
            ))
            .collect::<Vec<_>>(),
        vec![("before", before.as_str()), ("later", later.as_str())]
    );
}
fn checkout_batch<const COUNT: usize>(checkout_names: [&str; COUNT]) -> CheckoutBatch {
    CheckoutBatch {
        working_dir: PathBuf::from("/workspace"),
        repositories: checkout_names
            .into_iter()
            .map(|checkout_name| CheckoutRequest {
                anonymous_public: false,
                expected_sha: None,
                remove_origin: false,
                reuse_objects_from: None,
                sparse_paths: Vec::new(),

                source: RepositoryIdentity {
                    git_host: None,
                    code_forge_instance_uid: None,
                    code_forge: RepositoryForge::GitHub,
                    repo_owner: "warpdotdev".to_owned(),
                    repo_name: checkout_name.to_owned(),
                },
                checkout_name: checkout_name.to_owned(),
                head: None,
                fetch_branch_only: false,
            })
            .collect(),
    }
}

#[test]
fn setup_deadline_preserves_success_and_nonzero_exit_codes() {
    for code in [0, 7] {
        let result = block_on(await_setup_phase(
            1,
            "./setup.sh",
            SetupCommandPhase::Execute,
            ready(Ok(ExitCode::from(code))),
            pending::<()>(),
        ))
        .unwrap();
        assert_eq!(result, ExitCode::from(code));
    }
}

#[test]
fn setup_deadline_preserves_shell_exit_error() {
    let result = block_on(await_setup_phase::<()>(
        1,
        "./setup.sh",
        SetupCommandPhase::Execute,
        ready(Err(PrepareEnvironmentError::TerminalDriver {
            source: AgentDriverError::SetupCommandExitedShell {
                command: "./setup.sh".to_string(),
                output: None,
            },
        })),
        pending::<()>(),
    ));
    assert!(matches!(
        result,
        Err(PrepareEnvironmentError::TerminalDriver {
            source: AgentDriverError::SetupCommandExitedShell { .. }
        })
    ));
}

#[test]
fn setup_reset_timeout_is_distinct_and_names_the_configured_command() {
    let error = block_on(await_setup_phase::<ExitCode>(
        3,
        "./setup.sh",
        SetupCommandPhase::ResetWorkingDirectory,
        pending(),
        ready(()),
    ))
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Setup command #3 timed out after 30s while resetting the working directory after the command: `./setup.sh`"
    );
}

#[test]
fn setup_timeout_redacts_command_before_constructing_error() {
    let secret = "AKIAIOSFODNN7EXAMPLE";
    let command = format!("./setup.sh {secret}");
    let error = block_on(await_setup_phase::<()>(
        1,
        &command,
        SetupCommandPhase::Execute,
        pending(),
        ready(()),
    ))
    .unwrap_err();
    assert!(!error.to_string().contains(secret));
    assert!(!format!("{error:?}").contains(secret));
    assert!(error.to_string().contains(&"*".repeat(secret.len())));
}

#[test]
fn setup_timeout_stops_following_work_and_drops_the_pending_command() {
    block_on(async {
        let (command_tx, command_rx) = oneshot::channel::<()>();
        let (deadline_tx, deadline_rx) = oneshot::channel::<()>();
        let mut reached_next_command = false;
        let mut setup = Box::pin(async {
            await_setup_phase(
                1,
                "./setup.sh",
                SetupCommandPhase::Execute,
                async {
                    command_rx.await.unwrap();
                    Ok(())
                },
                deadline_rx,
            )
            .await?;
            reached_next_command = true;
            Ok::<(), PrepareEnvironmentError>(())
        });
        assert!(poll!(setup.as_mut()).is_pending());
        deadline_tx.send(()).unwrap();
        assert!(setup.await.is_err());
        assert!(!reached_next_command);
        assert!(command_tx.is_canceled());
    });
}

#[test]
fn clone_error_includes_short_output() {
    let error = PrepareEnvironmentError::CloneRepo {
        repo_name: "warpdotdev/warp".to_string(),
        output: Some("fatal: repository not found".to_string()),
        identity_diagnostics: CloneFailureIdentityDiagnostics {
            author: None,
            credentials: Vec::new(),
        },
    };

    assert_eq!(
        error.to_string(),
        "Failed to clone warpdotdev/warp: fatal: repository not found\nGit identity diagnostics:\n  Author: unset"
    );
}

#[test]
fn clone_error_without_credentials_adds_plain_english_guidance_for_repository_not_found() {
    let error = PrepareEnvironmentError::CloneRepo {
        repo_name: "org/private-repo".to_string(),
        output: Some(
            "remote: Repository not found.\nfatal: repository 'https://github.com/org/private-repo.git/' not found"
                .to_string(),
        ),
        identity_diagnostics: CloneFailureIdentityDiagnostics {
            author: None,
            credentials: vec![CloneFailureCredentialIdentity {
                host: "github.com".to_string(),
                checkout_name: Some("private-repo".to_string()),
                username: None,
            }],
        },
    };

    assert_eq!(
        error.to_string(),
        concat!(
            "Failed to clone org/private-repo: remote: Repository not found.\n",
            "fatal: repository 'https://github.com/org/private-repo.git/' not found\n",
            "No Git credentials are configured for github.com on this environment or run. ",
            "Connect your GitHub integration and grant repository access, or verify the repository URL.\n",
            "Git identity diagnostics:\n",
            "  Author: unset\n",
            "  Credential username for github.com (checkout private-repo): unavailable"
        )
    );
}

#[test]
fn clone_error_without_credentials_deduplicates_hosts_and_handles_non_github_forges() {
    let error = PrepareEnvironmentError::CloneRepo {
        repo_name: "org/repo-a, org/repo-b".to_string(),
        output: Some(
            "fatal: Authentication failed for 'https://gitlab.com/org/repo-a.git/'".to_string(),
        ),
        identity_diagnostics: CloneFailureIdentityDiagnostics {
            author: Some("Warp Bot".to_string()),
            credentials: vec![
                CloneFailureCredentialIdentity {
                    host: "gitlab.com".to_string(),
                    checkout_name: Some("repo-a".to_string()),
                    username: None,
                },
                CloneFailureCredentialIdentity {
                    host: "gitlab.com".to_string(),
                    checkout_name: Some("repo-a-dup".to_string()),
                    username: None,
                },
                CloneFailureCredentialIdentity {
                    host: "github.com".to_string(),
                    checkout_name: Some("repo-ok".to_string()),
                    username: Some("x-access-token".to_string()),
                },
                CloneFailureCredentialIdentity {
                    host: "git.example.com".to_string(),
                    checkout_name: Some("repo-b".to_string()),
                    username: None,
                },
            ],
        },
    };

    let message = error.to_string();
    assert!(
        message.contains(
            "\nNo Git credentials are configured for gitlab.com, git.example.com on this environment or run. Connect the corresponding Git integrations (GitLab, git.example.com) and grant repository access, or verify the repository URLs.\nGit identity diagnostics:"
        ),
        "unexpected message: {message}"
    );
}

#[test]
fn clone_error_omits_missing_credentials_guidance_when_credentials_present() {
    let error = PrepareEnvironmentError::CloneRepo {
        repo_name: "org/private-repo".to_string(),
        output: Some("remote: Repository not found.".to_string()),
        identity_diagnostics: CloneFailureIdentityDiagnostics {
            author: None,
            credentials: vec![CloneFailureCredentialIdentity {
                host: "github.com".to_string(),
                checkout_name: Some("private-repo".to_string()),
                username: Some("x-access-token".to_string()),
            }],
        },
    };
    assert!(
        !error
            .to_string()
            .contains("No Git credentials are configured")
    );
}

#[test]
fn clone_error_omits_missing_credentials_guidance_for_non_auth_failures() {
    for output in [
        "fatal: unable to access 'https://github.com/org/private-repo.git/': Could not resolve host: github.com",
        "fatal: could not create work tree dir 'repo': Permission denied",
    ] {
        let error = PrepareEnvironmentError::CloneRepo {
            repo_name: "org/private-repo".to_string(),
            output: Some(output.to_string()),
            identity_diagnostics: CloneFailureIdentityDiagnostics {
                author: None,
                credentials: vec![CloneFailureCredentialIdentity {
                    host: "github.com".to_string(),
                    checkout_name: Some("private-repo".to_string()),
                    username: None,
                }],
            },
        };
        assert!(
            !error
                .to_string()
                .contains("No Git credentials are configured"),
            "unexpected missing-credentials guidance for output: {output}"
        );
    }
}

#[test]
fn setup_command_error_includes_short_output() {
    let error = setup_command_failure(
        "./setup.sh".to_string(),
        Some(" \n permission denied \n ".to_string()),
    );
    assert_eq!(
        error.to_string(),
        "Failed to run setup command: ./setup.sh\nCommand output:\npermission denied"
    );
}

#[test]
fn setup_command_error_includes_redacted_truncated_output() {
    let secret = "AKIAIOSFODNN7EXAMPLE";
    let output = format!("START {secret}\n{} END", "x".repeat(5_000));
    let error = setup_command_failure("./setup.sh".to_string(), Some(output));
    let prefix = format!("START {}\n", "*".repeat(secret.len()));
    let marker = SETUP_COMMAND_OUTPUT_TRUNCATION_MARKER;
    let retained = 4_096 - marker.len();
    let expected_output = format!(
        "{}{}{}{} END",
        prefix,
        "x".repeat(retained / 2 - prefix.len()),
        marker,
        "x".repeat(retained - retained / 2 - " END".len()),
    );
    assert_eq!(
        error.to_string(),
        format!("Failed to run setup command: ./setup.sh\nCommand output:\n{expected_output}")
    );
}

#[test]
fn setup_command_error_without_readable_output_keeps_original_message() {
    for output in [None, Some("  \n  ".to_string())] {
        let error = setup_command_failure("./setup.sh".to_string(), output);
        assert_eq!(error.to_string(), "Failed to run setup command: ./setup.sh");
    }
}

fn commit_head_override(
    code_forge: RepositoryForge,
    owner: &str,
    repo: &str,
    sha: &str,
) -> RepositoryPreparationOverride {
    RepositoryPreparationOverride {
        git_host: None,
        code_forge_instance_uid: None,
        code_forge,
        repo_owner: owner.to_string(),
        repo_name: repo.to_string(),
        head: RepositoryHeadRef::CommitSha(sha.to_string()),
        clone_from: None,
        preserve_origin: false,
    }
}

#[test]
fn substituted_branch_request_preserves_origin_without_affecting_other_repos() {
    let sha = "0123456789abcdef0123456789abcdef01234567";
    let mut override_for_warp =
        substitution_override("source", "warp", sha, "copy", "warp-for-benchmarks");
    override_for_warp.head = RepositoryHeadRef::Branch(format!("benchmark-base/{sha}"));
    let requests = repository_clone_requests(
        &[
            repo(CodeForge::GitHub, "source", "warp"),
            repo(CodeForge::GitHub, "source", "other"),
        ],
        &[override_for_warp],
        true,
    )
    .unwrap();
    assert_eq!(requests[0].remote.repo, "warp-for-benchmarks");
    assert_eq!(requests[0].checkout_name, "warp");
    assert!(requests[0].fetch_branch_only);
    assert!(!requests[0].remove_origin);
    assert!(!requests[1].fetch_branch_only);
    assert!(requests[1].remove_origin);
}

#[test]
fn git_object_id_validation_accepts_lowercase_sha1_and_sha256() {
    assert!(is_valid_git_object_id(
        "0123456789abcdef0123456789abcdef01234567"
    ));
    assert!(is_valid_git_object_id(
        "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
    ));
    assert!(!is_valid_git_object_id(
        "0123456789ABCDEF0123456789ABCDEF01234567"
    ));
    assert!(!is_valid_git_object_id("0123456789abcdef"));
    assert!(!is_valid_git_object_id(
        "g123456789abcdef0123456789abcdef01234567"
    ));
}

#[test]
fn parse_resolved_head_sha_accepts_trimmed_valid_object_ids() {
    assert_eq!(
        parse_resolved_head_sha("0123456789abcdef0123456789abcdef01234567").as_deref(),
        Some("0123456789abcdef0123456789abcdef01234567")
    );
    assert_eq!(
        parse_resolved_head_sha(
            "  0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef  "
        )
        .as_deref(),
        Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
    );
    assert_eq!(
        parse_resolved_head_sha("0123456789ABCDEF0123456789ABCDEF01234567"),
        None
    );
    assert_eq!(parse_resolved_head_sha("not-a-sha"), None);
    assert_eq!(parse_resolved_head_sha(""), None);
}

#[test]
fn environment_snapshot_matches_resolved_heads_to_requests_by_checkout_name() {
    let requests = vec![
        clone_request(
            repo(CodeForge::GitHub, "warpdotdev", "warp"),
            Some(RepositoryHeadRef::Branch("main".to_string())),
        ),
        clone_request(
            repo(CodeForge::GitLab, "platform/backend", "api"),
            Some(RepositoryHeadRef::CommitSha(
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
            )),
        ),
    ];
    let first_sha = "0123456789abcdef0123456789abcdef01234567";
    let second_sha = "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";

    let snapshot = environment_snapshot(
        &requests,
        Path::new("/workspace"),
        &ResolvedHeads::from([
            ("api".to_owned(), second_sha.to_owned()),
            ("warp".to_owned(), first_sha.to_owned()),
        ]),
    );

    assert_eq!(snapshot.repositories.len(), 2);
    assert_eq!(snapshot.repositories[0].repo_owner, "warpdotdev");
    assert_eq!(snapshot.repositories[0].checkout_path, "warp");
    assert_eq!(
        snapshot.repositories[0].requested_checkout_ref.as_deref(),
        Some("main")
    );
    assert_eq!(snapshot.repositories[0].resolved_head_sha, first_sha);
    assert_eq!(snapshot.repositories[1].code_forge, CodeForge::GitLab);
    assert_eq!(snapshot.repositories[1].resolved_head_sha, second_sha);
}

#[test]
fn environment_snapshot_omits_unresolved_heads() {
    let requests = vec![
        clone_request(repo(CodeForge::GitHub, "one", "first"), None),
        clone_request(repo(CodeForge::GitHub, "two", "second"), None),
    ];

    let snapshot = environment_snapshot(
        &requests,
        Path::new("/workspace"),
        &ResolvedHeads::from([(
            "second".to_owned(),
            "0123456789abcdef0123456789abcdef01234567".to_owned(),
        )]),
    );

    assert_eq!(snapshot.repositories.len(), 1);
    assert_eq!(snapshot.repositories[0].repo_name, "second");
}

fn substitution_override(
    owner: &str,
    repo: &str,
    sha: &str,
    target_owner: &str,
    target_repo: &str,
) -> RepositoryPreparationOverride {
    RepositoryPreparationOverride {
        git_host: None,
        code_forge_instance_uid: None,
        code_forge: RepositoryForge::GitHub,
        repo_owner: owner.to_string(),
        repo_name: repo.to_string(),
        head: RepositoryHeadRef::CommitSha(sha.to_string()),
        clone_from: Some(RepositoryIdentity {
            git_host: None,
            code_forge_instance_uid: None,
            code_forge: RepositoryForge::GitHub,
            repo_owner: target_owner.to_string(),
            repo_name: target_repo.to_string(),
        }),
        preserve_origin: true,
    }
}

fn clone_request(repo: SourceRepo, checkout: Option<RepositoryHeadRef>) -> RepositoryCloneRequest {
    let checkout_name = repo.repo.clone();
    RepositoryCloneRequest {
        expected_sha: None,

        remote: repo,
        checkout_name,
        checkout,
        remove_origin: false,
        fetch_branch_only: false,
    }
}

fn environment_with_repos(repos: Vec<SourceRepo>) -> AmbientAgentEnvironment {
    let mut environment =
        AmbientAgentEnvironment::new(String::new(), None, vec![], String::new(), vec![]);
    environment.source_repos = Some(repos);
    environment
}

#[test]
fn single_repo_name_returns_repo_when_exactly_one_repo() {
    let repos = vec![SourceRepo::new(
        CodeForge::GitHub,
        "warpdotdev".to_string(),
        "warp-internal".to_string(),
    )];
    let selected_repo = single_repo_name(&repos);
    assert_eq!(selected_repo, Some("warp-internal".to_string()));
}

fn repo(forge: CodeForge, owner: &str, name: &str) -> SourceRepo {
    SourceRepo::new(forge, owner.to_string(), name.to_string())
}

#[test]
fn merge_repos_dedupes_case_insensitively_and_preserves_environment_order() {
    let environment = vec![repo(CodeForge::GitHub, "WarpDotDev", "Warp")];
    let additional = vec![
        repo(CodeForge::GitHub, "warpdotdev", "warp"),
        repo(CodeForge::GitHub, "warpdotdev", "warp-server"),
    ];

    assert_eq!(
        merge_repos_deduped(environment, additional).unwrap(),
        vec![
            repo(CodeForge::GitHub, "WarpDotDev", "Warp"),
            repo(CodeForge::GitHub, "warpdotdev", "warp-server"),
        ]
    );
}

#[test]
fn merge_repos_keeps_distinct_repositories() {
    let merged = merge_repos_deduped(
        vec![repo(CodeForge::GitHub, "a", "widget")],
        vec![
            repo(CodeForge::GitHub, "b", "widget-api"),
            repo(CodeForge::GitLab, "a", "widget-web"),
        ],
    )
    .unwrap();

    assert_eq!(merged.len(), 3);
}
#[test]
fn merge_repos_rejects_clone_directory_collisions() {
    let error = merge_repos_deduped(
        vec![repo(CodeForge::GitHub, "a", "widget")],
        vec![repo(CodeForge::GitLab, "b", "widget")],
    )
    .unwrap_err();

    assert!(matches!(
        error,
        PrepareEnvironmentError::CloneDirectoryCollision {
            repo_name,
            first_owner,
            second_owner,
        } if repo_name == "widget" && first_owner == "github.com/a" && second_owner == "gitlab.com/b"
    ));
}

#[test]
fn merge_repos_supports_additional_only_and_empty_inputs() {
    let additional = vec![repo(CodeForge::GitHub, "warpdotdev", "warp")];
    assert_eq!(
        merge_repos_deduped(Vec::new(), additional.clone()).unwrap(),
        additional
    );
    assert!(
        merge_repos_deduped(Vec::new(), Vec::new())
            .unwrap()
            .is_empty()
    );
}

#[test]
fn legacy_workspace_merges_environment_and_task_additions_without_deferred_inventory() {
    let environment = environment_with_repos(vec![repo(CodeForge::GitHub, "WarpDotDev", "Warp")]);
    let additional = vec![repo(CodeForge::GitHub, "warpdotdev", "warp-server")];

    let workspace =
        WorkspaceConfiguration::from_legacy(Some(&environment), additional, Vec::new(), false)
            .unwrap();
    assert_eq!(
        workspace.source_repos,
        vec![
            repo(CodeForge::GitHub, "WarpDotDev", "Warp"),
            repo(CodeForge::GitHub, "warpdotdev", "warp-server"),
        ]
    );
    assert!(workspace.deferred_repos.is_empty());
}

#[test]
fn resolved_empty_eager_membership_skips_preparation_with_deferred_inventory() {
    let deferred = vec![resolved_repo(CodeForge::GitLab, "platform/backend", "api")];
    let workspace =
        WorkspaceConfiguration::from_resolved(Vec::new(), deferred.clone(), Vec::new()).unwrap();
    assert!(workspace.source_repos.is_empty());
    assert!(workspace.clone_requests.is_empty());
    assert_eq!(workspace.deferred_repos, deferred);
    assert_eq!(single_repo_name(&workspace.source_repos), None);
}

#[test]
fn resolved_workspace_keeps_deferred_inventory_out_of_preparation() {
    let eager = repo(CodeForge::GitHub, "acme", "billing");
    let deferred = vec![resolved_repo(CodeForge::GitLab, "other", "inventory")];
    let workspace = WorkspaceConfiguration::from_resolved(
        vec![ResolvedRepository {
            expected_sha: None,

            source: eager.clone(),
            checkout: None,
            clone_from: None,
            preserve_origin: true,
        }],
        deferred.clone(),
        Vec::new(),
    )
    .unwrap();
    assert_eq!(workspace.source_repos, vec![eager.clone()]);
    assert_eq!(workspace.deferred_repos, deferred);
    assert_eq!(workspace.clone_requests.len(), 1);
    assert_eq!(workspace.clone_requests[0].remote, eager);
    assert_eq!(
        single_repo_name(&workspace.source_repos),
        Some("billing".to_owned())
    );
}

#[test]
fn resolved_repositories_reject_clone_directory_collisions() {
    let result = WorkspaceConfiguration::from_resolved(
        vec![
            ResolvedRepository {
                expected_sha: None,

                source: repo(CodeForge::GitHub, "a", "widget"),
                checkout: None,
                clone_from: None,
                preserve_origin: true,
            },
            ResolvedRepository {
                expected_sha: None,

                source: repo(CodeForge::GitLab, "b", "widget"),
                checkout: None,
                clone_from: None,
                preserve_origin: true,
            },
        ],
        Vec::new(),
        Vec::new(),
    );

    assert!(matches!(
        result,
        Err(PrepareEnvironmentError::CloneDirectoryCollision { repo_name, .. }) if repo_name == "widget"
    ));
}

#[test]
fn single_repo_name_returns_none_for_zero_or_many_repos() {
    let no_repos = Vec::<SourceRepo>::new();
    assert_eq!(single_repo_name(&no_repos), None);

    let two_repos = vec![
        SourceRepo::new(
            CodeForge::GitHub,
            "warpdotdev".to_string(),
            "warp-internal".to_string(),
        ),
        SourceRepo::new(
            CodeForge::GitHub,
            "warpdotdev".to_string(),
            "warp-server".to_string(),
        ),
    ];
    assert_eq!(single_repo_name(&two_repos), None);
}

#[test]
fn sparse_substitution_uses_target_remote_and_preserves_source_checkout_name() {
    let source_sha = "0123456789abcdef0123456789abcdef01234567";
    let repos = vec![
        repo(CodeForge::GitHub, "WarpDotDev", "Warp")
            .with_checkout_ref(Some("source-default".to_string())),
        repo(CodeForge::GitHub, "warpdotdev", "common-skills")
            .with_checkout_ref(Some("main".to_string())),
    ];
    let overrides = vec![substitution_override(
        "warpdotdev",
        "warp",
        source_sha,
        "warpdotdev",
        "warp-for-benchmarks",
    )];

    let prepared = repository_clone_requests(&repos, &overrides, true).unwrap();

    assert_eq!(prepared[0].remote.owner, "warpdotdev");
    assert_eq!(prepared[0].remote.repo, "warp-for-benchmarks");
    assert_eq!(prepared[0].checkout_name, "Warp");
    assert_eq!(
        prepared[0].checkout,
        Some(RepositoryHeadRef::CommitSha(source_sha.to_string()))
    );
    assert!(!prepared[0].remove_origin);
    assert_eq!(prepared[1].remote.repo, "common-skills");
    assert_eq!(prepared[1].checkout_name, "common-skills");
    assert_eq!(
        prepared[1].checkout,
        Some(RepositoryHeadRef::Branch("main".to_string()))
    );
    assert!(prepared[1].remove_origin);
}

#[test]
fn substituted_request_uses_target_identity_and_source_checkout_path() {
    let source_sha = "0123456789abcdef0123456789abcdef01234567";
    let repos = vec![repo(CodeForge::GitHub, "warpdotdev", "warp")];
    let overrides = vec![substitution_override(
        "warpdotdev",
        "warp",
        source_sha,
        "warpdotdev",
        "warp-for-benchmarks",
    )];
    let requests = repository_clone_requests(&repos, &overrides, true).unwrap();

    assert_eq!(requests[0].checkout_name, "warp");
    let snapshot = environment_snapshot(
        &requests,
        Path::new("/workspace"),
        &ResolvedHeads::from([("warp".to_owned(), source_sha.to_owned())]),
    );
    assert_eq!(snapshot.repositories[0].repo_name, "warp-for-benchmarks");
    assert_eq!(snapshot.repositories[0].checkout_path, "warp");
}

#[test]
fn preparation_overrides_replace_checkout_ref_only_for_matching_repos() {
    let repos = vec![
        SourceRepo::new(
            CodeForge::GitHub,
            "warpdotdev".to_string(),
            "warp".to_string(),
        )
        .with_checkout_ref(Some("abc123".to_string())),
        SourceRepo::new(
            CodeForge::GitHub,
            "warpdotdev".to_string(),
            "warp-server".to_string(),
        )
        .with_checkout_ref(Some("old-pin".to_string())),
    ];
    let overrides = vec![commit_head_override(
        RepositoryForge::GitHub,
        "warpdotdev",
        "warp",
        "0123456789abcdef0123456789abcdef01234567",
    )];

    let prepared = repository_clone_requests(&repos, &overrides, false).unwrap();

    assert_eq!(
        prepared[0].checkout,
        Some(RepositoryHeadRef::CommitSha(
            "0123456789abcdef0123456789abcdef01234567".to_string(),
        ))
    );
    assert_eq!(
        prepared[1].checkout,
        Some(RepositoryHeadRef::Branch("old-pin".to_string()))
    );
}

#[test]
fn clone_requests_use_each_repository_host() {
    let repos = vec![
        SourceRepo::new(
            CodeForge::GitHub,
            "warpdotdev".to_string(),
            "warp".to_string(),
        ),
        SourceRepo::new(
            CodeForge::GitLab,
            "platform/backend".to_string(),
            "api".to_string(),
        ),
    ];

    let prepared = repository_clone_requests(&repos, &[], false).unwrap();

    assert_eq!(
        prepared[0].remote.https_clone_url(),
        "https://github.com/warpdotdev/warp.git"
    );
    assert_eq!(
        prepared[1].remote.https_clone_url(),
        "https://gitlab.com/platform/backend/api.git"
    );
}

#[test]
fn clone_requests_accept_azure_devops_repositories() {
    let repos = vec![SourceRepo::new(
        CodeForge::AzureDevOps,
        "warpdotdev/test-project".to_string(),
        "test-project".to_string(),
    )];

    let prepared = repository_clone_requests(&repos, &[], false).unwrap();

    assert_eq!(
        prepared[0].remote.https_clone_url(),
        "https://dev.azure.com/warpdotdev/test-project/_git/test-project"
    );
}

#[test]
fn clone_requests_reject_a_mixed_repository_missing_forge() {
    let repos = AmbientAgentEnvironment {
        name: "mixed-omitted".into(),
        description: None,
        code_forge: Some(CodeForge::GitHub),
        code_forges: Some(vec![CodeForge::GitHub, CodeForge::GitLab]),
        github_repos: vec![],
        source_repos: Some(vec![
            SourceRepo::new(
                CodeForge::GitHub,
                "warpdotdev".to_string(),
                "warp".to_string(),
            ),
            SourceRepo {
                git_host: None,
                code_forge_instance_uid: None,
                code_forge: None,
                owner: "platform/backend".to_string(),
                repo: "api".to_string(),
                checkout_ref: None,
            },
        ]),
        base_image: None,
        setup_commands: vec![],
        providers: Default::default(),
        secrets: None,
        default_runner_uid: None,
    }
    .effective_repos();

    let error = repository_clone_requests(&repos, &[], false).unwrap_err();

    assert!(matches!(
        error,
        PrepareEnvironmentError::UnsupportedRepositoryForge { repo_name }
            if repo_name == "platform/backend/api"
    ));
}

#[test]
fn clone_requests_reject_an_omitted_forge_when_github_is_paired_with_an_unknown_forge() {
    let repos = AmbientAgentEnvironment {
        name: "github-plus-future".into(),
        description: None,
        code_forge: Some(CodeForge::GitHub),
        code_forges: Some(vec![CodeForge::GitHub, CodeForge::Unknown]),
        github_repos: vec![],
        source_repos: Some(vec![
            SourceRepo::new(
                CodeForge::GitHub,
                "warpdotdev".to_string(),
                "warp".to_string(),
            ),
            SourceRepo {
                git_host: None,
                code_forge_instance_uid: None,
                code_forge: None,
                owner: "acme".to_string(),
                repo: "widgets".to_string(),
                checkout_ref: None,
            },
        ]),
        base_image: None,
        setup_commands: vec![],
        providers: Default::default(),
        secrets: None,
        default_runner_uid: None,
    }
    .effective_repos();

    assert_eq!(repos[1].code_forge, None);
    let error = repository_clone_requests(&repos, &[], false).unwrap_err();

    assert!(matches!(
        error,
        PrepareEnvironmentError::UnsupportedRepositoryForge { repo_name }
            if repo_name == "acme/widgets"
    ));
}

#[test]
fn clone_requests_reject_a_repository_with_an_unrecognized_forge() {
    // An environment forge value newer than this client build (see
    // CodeForge::Unknown) can still be assigned to a real repository by a
    // newer server. Building clone requests for it must fail clearly rather
    // than panic or silently attempt a clone with no host.
    let repos = vec![SourceRepo::new(
        CodeForge::Unknown,
        "warpdotdev".to_string(),
        "warp".to_string(),
    )];

    let error = repository_clone_requests(&repos, &[], false).unwrap_err();

    assert!(matches!(
        error,
        PrepareEnvironmentError::UnsupportedRepositoryForge { repo_name }
            if repo_name == "warpdotdev/warp"
    ));
}

#[test]
fn clone_requests_reject_an_unrecognized_forge_repository_even_with_unrelated_overrides() {
    // A head override targeting a different, supported-forge repository must
    // not mask the unsupported repository elsewhere in the same environment:
    // every repository is checked, not just the ones an override names.
    let repos = vec![
        SourceRepo::new(
            CodeForge::GitHub,
            "warpdotdev".to_string(),
            "warp".to_string(),
        ),
        SourceRepo::new(
            CodeForge::Unknown,
            "warpdotdev".to_string(),
            "warp-server".to_string(),
        ),
    ];
    let overrides = vec![commit_head_override(
        RepositoryForge::GitHub,
        "warpdotdev",
        "warp",
        "0123456789abcdef0123456789abcdef01234567",
    )];

    let error = repository_clone_requests(&repos, &overrides, false).unwrap_err();

    assert!(matches!(
        error,
        PrepareEnvironmentError::UnsupportedRepositoryForge { repo_name }
            if repo_name == "warpdotdev/warp-server"
    ));
}

#[test]
fn head_override_validation_treats_an_unrecognized_forge_repository_as_never_matching() {
    // No head override can target a repository whose forge this client can't
    // represent; validation must reject it as "not declared" (an override
    // that names a repository the environment doesn't have) rather than
    // panicking while checking whether it matches.
    let environment = environment_with_repos(vec![SourceRepo::new(
        CodeForge::Unknown,
        "warpdotdev".to_string(),
        "warp".to_string(),
    )]);
    let override_for_it = commit_head_override(
        RepositoryForge::GitHub,
        "warpdotdev",
        "warp",
        "0123456789abcdef0123456789abcdef01234567",
    );

    let error = validate_repository_preparation_overrides(
        &environment.effective_repos(),
        &[override_for_it],
    )
    .expect_err("an unrecognized-forge repository can never match an override");
    assert!(error.to_string().contains("support"));
}

#[test]
fn repository_head_override_validation_rejects_duplicates_and_mismatches() {
    let environment = environment_with_repos(vec![SourceRepo::new(
        CodeForge::GitHub,
        "warpdotdev".to_string(),
        "warp".to_string(),
    )]);
    let github = commit_head_override(
        RepositoryForge::GitHub,
        "warpdotdev",
        "warp",
        "0123456789abcdef0123456789abcdef01234567",
    );

    let duplicate_error = validate_repository_preparation_overrides(
        &environment.effective_repos(),
        &[github.clone(), github.clone()],
    )
    .expect_err("duplicate repository identity must fail");
    assert!(duplicate_error.to_string().contains("duplicate"));

    let forge_mismatch = commit_head_override(
        RepositoryForge::GitLab,
        "warpdotdev",
        "warp",
        "0123456789abcdef0123456789abcdef01234567",
    );
    let mismatch_error = validate_repository_preparation_overrides(
        &environment.effective_repos(),
        &[forge_mismatch],
    )
    .expect_err("forge mismatch must fail");
    assert!(mismatch_error.to_string().contains("not declared"));
}

#[test]
fn repository_head_override_validation_accepts_partial_multi_repo_sets() {
    let environment = environment_with_repos(vec![
        SourceRepo::new(
            CodeForge::GitHub,
            "warpdotdev".to_string(),
            "warp".to_string(),
        ),
        SourceRepo::new(
            CodeForge::GitLab,
            "platform/backend".to_string(),
            "api".to_string(),
        ),
    ]);
    let partial_overrides = vec![commit_head_override(
        RepositoryForge::GitHub,
        "warpdotdev",
        "warp",
        "0123456789abcdef0123456789abcdef01234567",
    )];

    validate_repository_preparation_overrides(&environment.effective_repos(), &partial_overrides)
        .expect("repositories without overrides should use their default branches");
}

#[test]
fn checkout_helper_quotes_paths_without_embedding_repository_payloads() {
    for shell in [
        ShellType::Bash,
        ShellType::Zsh,
        ShellType::Fish,
        ShellType::PowerShell,
    ] {
        let command = build_checkout_helper_command(
            Path::new("/Applications/Warp's App/Contents/MacOS/warp"),
            Path::new("/private/a path/requests.json"),
            Path::new("/private/a path/report.json"),
            true,
            false,
            false,
            shell,
        );
        assert!(command.contains("environment-checkout --requests-file"));
        assert!(command.contains("' --report-file '"));
        assert!(!command.contains("github.com") && !command.contains("sh -c"));
        assert_eq!(command.starts_with("& "), shell == ShellType::PowerShell);
        if shell == ShellType::PowerShell {
            assert!(
                command.ends_with(" --remove-origins-only | Out-Host"),
                "{command}"
            );
        } else {
            assert!(command.ends_with(" --remove-origins-only"), "{command}");
        }
    }
}

#[test]
fn checkout_helper_renders_a_posix_command_without_a_pipeline() {
    let command = build_checkout_helper_command(
        Path::new("/Applications/Warp.app/Contents/MacOS/warp"),
        Path::new("/private/a path/requests.json"),
        Path::new("/private/a path/report.json"),
        false,
        false,
        false,
        ShellType::Bash,
    );
    assert_eq!(
        command,
        "'/Applications/Warp.app/Contents/MacOS/warp' environment-checkout \
         --requests-file '/private/a path/requests.json' \
         --report-file '/private/a path/report.json'"
    );
}

/// PowerShell only waits for a GUI-subsystem program when its output is consumed by the
/// pipeline, so the helper is piped into the host; otherwise the driver would read the report
/// file before the helper has written it.
#[test]
fn checkout_helper_pipes_into_the_host_under_powershell() {
    let command = build_checkout_helper_command(
        Path::new(r"C:\Program Files\Warp\warp.exe"),
        Path::new(r"C:\Temp\oz x\requests.json"),
        Path::new(r"C:\Temp\oz x\report.json"),
        false,
        false,
        true,
        ShellType::PowerShell,
    );
    assert_eq!(
        command,
        r"& 'C:\Program Files\Warp\warp.exe' environment-checkout --requests-file 'C:\Temp\oz x\requests.json' --report-file 'C:\Temp\oz x\report.json' --managed-azure-devops-credentials | Out-Host"
    );
}

#[test]
fn only_skill_source_checkouts_run_under_legacy_preparation() {
    for shell in [
        ShellType::Bash,
        ShellType::Zsh,
        ShellType::Fish,
        ShellType::PowerShell,
    ] {
        for skill_sources in [false, true] {
            let command = build_checkout_helper_command(
                Path::new("/oz"),
                Path::new("/requests.json"),
                Path::new("/report.json"),
                false,
                skill_sources,
                false,
                shell,
            );
            let command = command.strip_suffix(" | Out-Host").unwrap_or(&command);
            assert_eq!(
                command.ends_with(" --legacy-preparation"),
                skill_sources,
                "{command}"
            );
            assert!(!command.contains("PREPARATION"), "{command}");
        }
    }
}

#[test]
fn checkout_reports_are_validated_and_removed_on_every_read() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("report.json");
    std::fs::write(
        &path,
        r#"{"outcomes":[
            {"request_index":0,"failure":null,"diagnostics":"","duration_ms":5,"resolved_head":null},
            {"request_index":1,"failure":"Checkout","diagnostics":"unknown ref","duration_ms":9,"resolved_head":null}
        ]}"#,
    )
    .unwrap();
    let report = read_checkout_report(&path, 2).unwrap();
    let failures = report.failures().collect::<Vec<_>>();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].request_index, 1);
    assert_eq!(failures[0].diagnostics, "unknown ref");
    assert!(!path.exists());
    for bytes in [
        "{",
        r#"{"outcomes":[{"request_index":2,"failure":"Clone","diagnostics":"","duration_ms":0,"resolved_head":null}]}"#,
        r#"{"outcomes":[{"request_index":0,"failure":"Clone","diagnostics":"","duration_ms":0,"resolved_head":null},{"request_index":0,"failure":"Clone","diagnostics":"","duration_ms":0,"resolved_head":null}]}"#,
    ] {
        std::fs::write(&path, bytes).unwrap();
        assert!(read_checkout_report(&path, 2).is_none());
        assert!(!path.exists());
    }
}

#[test]
fn clone_failure_errors_preserve_the_original_failure_before_diagnostics() {
    let diagnostics = CloneFailureIdentityDiagnostics {
        author: None,
        credentials: Vec::new(),
    };
    let clone_error = PrepareEnvironmentError::CloneRepo {
        repo_name: "warpdotdev/warp".to_string(),
        output: None,
        identity_diagnostics: diagnostics.clone(),
    };
    let checkout_error = PrepareEnvironmentError::CheckoutFailed {
        repo_name: "warpdotdev/warp".to_string(),
        checkout_ref: "deadbeef".to_string(),
        identity_diagnostics: diagnostics,
    };

    assert_eq!(
        clone_error.to_string(),
        "Failed to clone warpdotdev/warp\nGit identity diagnostics:\n  Author: unset"
    );
    assert_eq!(
        checkout_error.to_string(),
        "Failed to check out deadbeef in warpdotdev/warp\nGit identity diagnostics:\n  Author: unset"
    );
}

fn git(args: &[&str], cwd: &Path) {
    let output = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .env("GIT_AUTHOR_NAME", "saga-test")
        .env("GIT_AUTHOR_EMAIL", "saga-test@example.com")
        .env("GIT_COMMITTER_NAME", "saga-test")
        .env("GIT_COMMITTER_EMAIL", "saga-test@example.com")
        .output()
        .expect("git should be runnable");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Regression test for APP-5509: a `--filter=blob:none` clone must carry
/// enough tree data that a path-limited `git log` never reaches the network.
/// A regression to `--filter=tree:0` would instead try to lazily fetch a
/// tree per commit walked, so repointing `origin` at an unreachable URL
/// after the clone turns that regression into a fast failure here instead of
/// the hang seen in production.
#[test]
fn blobless_clone_walks_path_limited_history_without_network() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();

    let origin = root.join("origin.git");
    fs::create_dir_all(&origin).unwrap();
    git(&["init", "-b", "main", "--bare", "."], &origin);
    git(&["config", "uploadpack.allowFilter", "true"], &origin);
    let origin_url = format!("file://{}", origin.display());

    let seed = root.join("seed");
    fs::create_dir_all(&seed).unwrap();
    git(&["init", "-b", "main", "."], &seed);
    git(&["remote", "add", "origin", &origin_url], &seed);
    for (contents, message) in [("one\n", "first"), ("one\ntwo\n", "second")] {
        fs::write(seed.join("notes.md"), contents).unwrap();
        git(&["add", "."], &seed);
        git(&["commit", "-m", message], &seed);
    }
    git(&["push", "origin", "main"], &seed);

    let repo_dir = root.join("clone");
    git(
        &[
            "clone",
            "--filter=blob:none",
            &origin_url,
            repo_dir.to_str().unwrap(),
        ],
        root,
    );

    // Simulate the origin becoming unreachable after the clone (e.g. the
    // sandbox network being torn down), so a lazy tree fetch fails fast
    // instead of hanging.
    git(
        &[
            "remote",
            "set-url",
            "origin",
            "https://127.0.0.1:1/unreachable.git",
        ],
        &repo_dir,
    );

    let output = Command::new("git")
        .args(["--no-pager", "log", "--oneline", "--", "notes.md"])
        .current_dir(&repo_dir)
        .output()
        .expect("git should be runnable");
    assert!(
        output.status.success(),
        "path-limited git log must stay local on a blobless clone: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let commit_count = String::from_utf8(output.stdout).unwrap().lines().count();
    assert_eq!(commit_count, 2, "expected both commits touching notes.md");
}

const FACTORY_DEFINITION_SHA: &str = "0123456789abcdef0123456789abcdef01234567";
const FACTORY_DEFINITION_CHECKOUT: &str = "git -C \"$WARP_FACTORY_REPO_DIR\" -c advice.detachedHead=false checkout --quiet --detach 0123456789abcdef0123456789abcdef01234567";

#[test]
fn factory_clone_is_prepended_when_clone_values_are_present() {
    let mut setup_commands = vec!["make setup".to_string()];
    super::prepend_factory_definition_clone_for_values(
        "https://t:token@definitions.example.com/team/factory.git",
        "acme_factory_repo",
        None,
        ShellType::Bash,
        &mut setup_commands,
    );
    assert_eq!(
        setup_commands,
        vec![
            "git clone \"$WARP_FACTORY_REPO_CLONE_URL\" \"$WARP_FACTORY_REPO_DIR\"".to_string(),
            "make setup".to_string(),
        ]
    );
}

#[test]
fn factory_clone_references_env_vars_with_the_session_shells_syntax() {
    let posix_command = "git clone \"$WARP_FACTORY_REPO_CLONE_URL\" \"$WARP_FACTORY_REPO_DIR\"";
    let powershell_command =
        "git clone \"$env:WARP_FACTORY_REPO_CLONE_URL\" \"$env:WARP_FACTORY_REPO_DIR\"";
    for (shell_type, expected) in [
        (ShellType::Bash, posix_command),
        (ShellType::Zsh, posix_command),
        (ShellType::Fish, posix_command),
        (ShellType::PowerShell, powershell_command),
    ] {
        let mut setup_commands = Vec::new();
        super::prepend_factory_definition_clone_for_values(
            "https://t:token@definitions.example.com/team/factory.git",
            "acme_factory_repo",
            None,
            shell_type,
            &mut setup_commands,
        );
        assert_eq!(setup_commands, vec![expected.to_string()], "{shell_type:?}");
    }
}

#[test]
fn factory_checkout_runs_after_the_clone_and_before_customer_setup() {
    let mut setup_commands = vec!["make setup".to_string()];
    super::prepend_factory_definition_clone_for_values(
        "https://t:token@definitions.example.com/team/factory.git",
        "acme_factory_repo",
        Some(FACTORY_DEFINITION_SHA),
        ShellType::Bash,
        &mut setup_commands,
    );
    assert_eq!(
        setup_commands,
        vec![
            "git clone \"$WARP_FACTORY_REPO_CLONE_URL\" \"$WARP_FACTORY_REPO_DIR\"".to_string(),
            FACTORY_DEFINITION_CHECKOUT.to_string(),
            "make setup".to_string(),
        ]
    );
}

#[test]
fn factory_checkout_references_the_clone_dir_with_the_session_shells_syntax() {
    let powershell_checkout = format!(
        "git -C \"$env:WARP_FACTORY_REPO_DIR\" -c advice.detachedHead=false checkout --quiet --detach {FACTORY_DEFINITION_SHA}"
    );
    for (shell_type, expected) in [
        (ShellType::Bash, FACTORY_DEFINITION_CHECKOUT),
        (ShellType::Zsh, FACTORY_DEFINITION_CHECKOUT),
        (ShellType::Fish, FACTORY_DEFINITION_CHECKOUT),
        (ShellType::PowerShell, powershell_checkout.as_str()),
    ] {
        let mut setup_commands = Vec::new();
        super::prepend_factory_definition_clone_for_values(
            "https://t:token@definitions.example.com/team/factory.git",
            "acme_factory_repo",
            Some(FACTORY_DEFINITION_SHA),
            shell_type,
            &mut setup_commands,
        );
        assert_eq!(setup_commands[1], expected, "{shell_type:?}");
    }
}

#[test]
fn factory_checkout_follows_a_persisted_environment_clone() {
    let persisted =
        "git clone \"$WARP_FACTORY_REPO_CLONE_URL\" \"$WARP_FACTORY_REPO_DIR\"".to_string();
    let mut setup_commands = vec![
        "echo before".to_string(),
        persisted.clone(),
        "make setup".to_string(),
    ];
    super::prepend_factory_definition_clone_for_values(
        "https://t:token@definitions.example.com/team/factory.git",
        "acme_factory_repo",
        Some(FACTORY_DEFINITION_SHA),
        ShellType::Bash,
        &mut setup_commands,
    );
    assert_eq!(
        setup_commands,
        vec![
            "echo before".to_string(),
            persisted,
            FACTORY_DEFINITION_CHECKOUT.to_string(),
            "make setup".to_string(),
        ]
    );
}

#[test]
fn factory_clone_and_checkout_are_skipped_without_clone_values() {
    let mut setup_commands = vec!["make setup".to_string()];
    super::prepend_factory_definition_clone_for_values(
        "",
        "",
        Some(FACTORY_DEFINITION_SHA),
        ShellType::Bash,
        &mut setup_commands,
    );
    super::prepend_factory_definition_clone_for_values(
        "url",
        "  ",
        Some(FACTORY_DEFINITION_SHA),
        ShellType::Bash,
        &mut setup_commands,
    );
    super::prepend_factory_definition_clone_for_values(
        "  ",
        "dir",
        Some(FACTORY_DEFINITION_SHA),
        ShellType::Bash,
        &mut setup_commands,
    );
    assert_eq!(setup_commands, vec!["make setup".to_string()]);
}

#[test]
fn factory_clone_defers_to_a_persisted_environment_copy() {
    // Environments provisioned before run-scoped cloning persist their own
    // copy of the clone command. Detection keys off the URL env var name,
    // not the command's exact shape, so this must still be recognized and
    // left alone rather than duplicated.
    let persisted =
        "git clone \"$WARP_FACTORY_REPO_CLONE_URL\" \"$WARP_FACTORY_REPO_DIR\"".to_string();
    let mut setup_commands = vec![persisted.clone(), "make setup".to_string()];
    super::prepend_factory_definition_clone_for_values(
        "https://t:token@definitions.example.com/team/factory.git",
        "acme_factory_repo",
        None,
        ShellType::Bash,
        &mut setup_commands,
    );
    assert_eq!(setup_commands, vec![persisted, "make setup".to_string()]);
}

#[test]
fn factory_clone_defers_to_a_persisted_bare_clone_copy() {
    // A persisted copy in the bare (no target dir) shape must also be
    // recognized, since detection is shape-independent.
    let persisted = "git clone \"$WARP_FACTORY_REPO_CLONE_URL\"".to_string();
    let mut setup_commands = vec![persisted.clone(), "make setup".to_string()];
    super::prepend_factory_definition_clone_for_values(
        "https://t:token@definitions.example.com/team/factory.git",
        "acme_factory_repo",
        None,
        ShellType::Bash,
        &mut setup_commands,
    );
    assert_eq!(setup_commands, vec![persisted, "make setup".to_string()]);
}

fn resolved_repo(forge: CodeForge, owner: &str, name: &str) -> ResolvedRepository {
    ResolvedRepository {
        source: repo(forge, owner, name),
        checkout: None,
        clone_from: None,
        preserve_origin: true,
        expected_sha: None,
    }
}

#[test]
fn deferred_inventory_keeps_source_path_and_all_frozen_preparation() {
    let root = tempfile::TempDir::new().unwrap();
    let sha = "0123456789abcdef0123456789abcdef01234567";
    let deferred = ResolvedRepository {
        source: repo(CodeForge::GitHub, "source", "source-name"),
        clone_from: Some(repo(CodeForge::GitHub, "benchmarks", "substitute")),
        checkout: Some(RepositoryHeadRef::Branch(format!("benchmark-base/{sha}"))),
        expected_sha: Some(sha.into()),
        preserve_origin: true,
    };
    let mut workspace =
        WorkspaceConfiguration::from_resolved(Vec::new(), vec![deferred], Vec::new()).unwrap();
    workspace
        .bind_execution(
            "task".into(),
            "execution".into(),
            root.path().to_owned(),
            true,
            &[],
        )
        .unwrap();
    let policy = workspace.preparation_policy.unwrap();
    assert!(policy.eager.is_empty());
    assert_eq!(policy.deferred[0].source.repo_owner, "source");
    assert_eq!(policy.deferred[0].source.repo_name, "source-name");
    let request = &policy.deferred[0].request;
    request.validate().unwrap();
    assert_eq!(request.source.repo_owner, "benchmarks");
    assert_eq!(request.source.repo_name, "substitute");
    assert_eq!(request.checkout_name, "source-name");
    assert_eq!(
        request.head,
        Some(RepositoryHeadRef::Branch(format!("benchmark-base/{sha}")))
    );
    assert_eq!(request.expected_sha.as_deref(), Some(sha));
    assert!(request.fetch_branch_only);
    assert!(!request.remove_origin);
}
