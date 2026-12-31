use std::ffi::OsStr;
use std::io::Write as _;
use std::path::Path;
use std::sync::Arc;

use chrono::TimeDelta;
use command::Stdio;
use command::blocking::Command;
use futures::executor::block_on;

use super::super::super::{
    configure_repository_git_identity_if_unset, global_git_identity, repository_git_identity,
};
use super::super::tests::{response, with_home};
use super::super::{
    AIClient, RunGitHubCredentialMode, active_restricted_child_environment,
    close_restricted_credentials, credential_mode, expire_credentials, fetch,
    install_assignment_credentials, prepare,
};
use super::*;
use crate::server::server_api::ai::MockAIClient;

const ENTERPRISE: &str = "github.example.test:8443";
const HOSTED: &str = "github.com";
const WORKLOAD: &[(&str, &str)] = &[
    ("WARP_WORKLOAD_TOKEN", "test-workload"),
    ("WARP_ISOLATION_PLATFORM", "docker"),
];

fn mixed() -> RestrictedTaskGitCredentialsOutput {
    let mut output = response();
    output.removed_hosts = Some(Vec::new());
    let enterprise = &mut output.credentials[0];
    enterprise.host = ENTERPRISE.into();
    enterprise.code_forge = Some(CodeForge::GitHub);
    enterprise.github_credential_mode = Some(GitHubCredentialMode::RestrictedInstallation);
    enterprise.expires_at = Some((Utc::now() + TimeDelta::hours(1)).into());
    output.credentials.push(RestrictedTaskGitCredential {
        host: HOSTED.into(),
        token: "native-test-token".into(),
        username: Some("native".into()),
        email: None,
        expires_at: None,
        repository_scope: None,
        code_forge: Some(CodeForge::GitHub),
        github_credential_mode: Some(GitHubCredentialMode::Legacy),
    });
    output
}

fn checkout(host: &str) -> SourceRepo {
    let mut source = SourceRepo::new(RuntimeForge::GitHub, "example".into(), "repo".into());
    if host != HOSTED {
        source.git_host = Some(host.into());
        source.code_forge_instance_uid = Some("instance".into());
    }
    source
}

fn initial(output: RestrictedTaskGitCredentialsOutput) -> Result<Batch> {
    validate(
        output,
        None,
        &SUPPORTED_PROVIDERS,
        Utc::now(),
        Instant::now(),
    )
}

fn git_lookup(host: &str) -> Result<Option<String>> {
    let mut child = Command::new("git")
        .args(["credential", "fill"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ASKPASS", "")
        .env("SSH_ASKPASS", "")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    writeln!(child.stdin.take().unwrap(), "protocol=https\nhost={host}\n")?;
    let result = child.wait_with_output()?;
    if !result.status.success() {
        assert!(result.stdout.is_empty());
        return Ok(None);
    }
    let output = String::from_utf8(result.stdout)?;
    Ok(output
        .lines()
        .find_map(|line| line.strip_prefix("password=").map(str::to_owned)))
}

#[test]
fn bootstrap_requires_explicit_and_complete_host_policies() -> Result<()> {
    assert_eq!(
        credential_mode(Some("restricted_per_host"))?,
        RunGitHubCredentialMode::RestrictedPerHost
    );
    let mut enterprise_only = mixed();
    enterprise_only.credentials.truncate(1);
    assert!(
        initial(enterprise_only)?.policies[ENTERPRISE]
            .managed
            .is_some()
    );
    let mut managed_hosted = mixed();
    managed_hosted.credentials[0].host = HOSTED.into();
    managed_hosted.credentials[1].host = ENTERPRISE.into();
    let policies = initial(managed_hosted)?.policies;
    assert!(policies[HOSTED].managed.is_some());
    assert!(policies[ENTERPRISE].managed.is_none());

    let invalid: &[fn(&mut RestrictedTaskGitCredentialsOutput)] = &[
        |output| output.github_credential_mode = GitHubCredentialMode::Legacy,
        |output| output.removed_hosts = None,
        |output| output.removed_hosts = Some(vec!["other.test".into()]),
        |output| output.failed_hosts.push("other.test".into()),
        |output| output.credentials[0].host = HOSTED.into(),
        |output| output.credentials[0].host = "*.example.test".into(),
        |output| output.credentials[0].host = "GITHUB.EXAMPLE.TEST".into(),
        |output| output.credentials[0].code_forge = None,
        |output| output.credentials[0].code_forge = Some(CodeForge::GitLab),
        |output| output.credentials[0].github_credential_mode = Some(GitHubCredentialMode::Legacy),
        |output| output.credentials[1].github_credential_mode = None,
        |output| output.credentials[0].expires_at = None,
        |output| output.credentials[0].repository_scope = None,
    ];
    for modify in invalid {
        let mut output = mixed();
        modify(&mut output);
        assert!(initial(output).is_err());
    }
    Ok(())
}

#[test]
fn missing_or_mismatched_checkout_host_fails_before_installation() -> Result<()> {
    with_home(
        "per_host::tests::missing_or_mismatched_checkout_host_fails_before_installation",
        &[],
        |home| {
            let owner = ManagedStoreOwner::from("task");
            let dir = prepare(&owner)?;
            let mut wrong = checkout(ENTERPRISE);
            wrong.code_forge = Some(RuntimeForge::GitLab);
            for required in [wrong, checkout("another.example.test")] {
                assert!(
                    with_store(&owner, |store| bootstrap(
                        store,
                        mixed(),
                        &[checkout(HOSTED), required],
                        None
                    ))
                    .is_err()
                );
                assert!(!dir.join("host-0").exists());
                assert!(!home.join(".gitconfig").exists());
            }
            close_restricted_credentials(&owner)?;
            Ok(())
        },
    )
}

#[test]
fn agent_standby_requires_managed_credentials_on_every_enterprise_host() -> Result<()> {
    with_home(
        "per_host::tests::agent_standby_requires_managed_credentials_on_every_enterprise_host",
        &[],
        |home| {
            let owner = ManagedStoreOwner::Standby {
                sandbox_id: "sandbox".into(),
                generation: "generation".into(),
            };
            let mut output = mixed();
            output.credentials[1].host = "second.example.test".into();
            let checkouts = [checkout(ENTERPRISE), checkout("second.example.test")];
            let result = super::super::prepare_per_host_standby_credentials(
                &owner,
                output.credentials,
                &checkouts,
            );
            assert!(result.is_err());
            assert!(!home.join(".gitconfig").exists());
            Ok(())
        },
    )
}

#[test]
fn agent_assignment_preserves_setup_identity_without_eager_checkouts() -> Result<()> {
    with_home(
        "per_host::tests::agent_assignment_preserves_setup_identity_without_eager_checkouts",
        WORKLOAD,
        |_| {
            let standby = ManagedStoreOwner::Standby {
                sandbox_id: "sandbox".into(),
                generation: "generation".into(),
            };
            let checkouts = [checkout(ENTERPRISE)];
            super::super::prepare_per_host_standby_credentials(
                &standby,
                mixed().credentials,
                &checkouts,
            )?;
            git_config(&["--replace-all", "user.name", "setup-author"])?;
            git_config(&["--replace-all", "user.email", "setup@example.test"])?;
            close_restricted_credentials(&standby)?;

            let mut client = MockAIClient::new();
            client
                .expect_get_restricted_task_git_credentials()
                .times(1)
                .returning(|_| Ok(mixed()));
            let client: Arc<dyn AIClient> = Arc::new(client);
            block_on(install_assignment_credentials(
                "task",
                &client,
                true,
                Some(&checkouts),
                Some(&[]),
            ))?;
            assert_eq!(
                global_git_identity(),
                Some(("setup-author".into(), "setup@example.test".into()))
            );
            close_restricted_credentials("task")
        },
    )
}

#[test]
fn checkout_authors_are_local_to_each_native_and_managed_host() -> Result<()> {
    with_home(
        "per_host::tests::checkout_authors_are_local_to_each_native_and_managed_host",
        &[],
        |home| {
            let owner = ManagedStoreOwner::from("task");
            prepare(&owner)?;
            let mut output = mixed();
            let mut other = output.credentials[0].clone();
            other.host = "another.example.test".into();
            other.username = Some("second-bot".into());
            other.email = Some("second@example.test".into());
            output.credentials.push(other);
            let checkouts = [
                checkout(ENTERPRISE),
                checkout(HOSTED),
                checkout("another.example.test"),
            ];
            with_store(&owner, |store| bootstrap(store, output, &checkouts, None))?;
            super::super::require_checkout_hosts(&owner, &checkouts)?;
            assert!(
                super::super::require_checkout_hosts(
                    &owner,
                    &[checkout("unassigned.example.test")]
                )
                .is_err()
            );
            let baseline = global_git_identity();
            assert_eq!(
                baseline,
                Some((DEFAULT_GIT_NAME.into(), DEFAULT_GIT_EMAIL.into()))
            );
            for (index, (repo, (name, email))) in checkouts
                .iter()
                .zip([
                    ("test-bot[bot]", "test-bot@users.noreply.github.com"),
                    ("native", DEFAULT_GIT_EMAIL),
                    ("second-bot", "second@example.test"),
                ])
                .enumerate()
            {
                let path = home.join(format!("repo-{index}"));
                assert!(
                    Command::new("git")
                        .args(["init", "--quiet"])
                        .arg(&path)
                        .output()?
                        .status
                        .success()
                );
                configure_repository_git_identity_if_unset(&path, repo.host(), baseline.clone());
                assert_eq!(
                    repository_git_identity(&path),
                    Some((name.into(), email.into()))
                );
            }
            assert_eq!(global_git_identity(), baseline);
            close_restricted_credentials(&owner)?;
            Ok(())
        },
    )
}

#[test]
fn refresh_rejects_changed_policy_scope_or_identity() -> Result<()> {
    let policies = initial(mixed())?.policies;
    let invalid: &[fn(&mut RestrictedTaskGitCredentialsOutput)] = &[
        |output| output.credentials[0].host = "unassigned.test".into(),
        |output| output.credentials[0].github_credential_mode = Some(GitHubCredentialMode::Legacy),
        |output| output.credentials[0].repository_scope = Some("example/repo,example/extra".into()),
        |output| output.credentials[0].username = Some("other-bot".into()),
        |output| output.removed_hosts = Some(vec![ENTERPRISE.into()]),
        |output| output.failed_hosts.push(HOSTED.into()),
    ];
    for modify in invalid {
        let mut output = mixed();
        modify(&mut output);
        assert!(
            validate(
                output,
                Some(&policies),
                &[Provider::Github],
                Utc::now(),
                Instant::now()
            )
            .is_err()
        );
    }
    assert!(
        validate(
            mixed(),
            Some(&policies),
            &[Provider::Gitlab],
            Utc::now(),
            Instant::now()
        )
        .is_err()
    );
    Ok(())
}

#[test]
fn assignment_rotates_separate_git_files_and_revokes_one_host() -> Result<()> {
    with_home(
        "per_host::tests::assignment_rotates_separate_git_files_and_revokes_one_host",
        WORKLOAD,
        |home| {
            let mut client = MockAIClient::new();
            client
                .expect_get_restricted_task_git_credentials()
                .times(1)
                .returning(|req| {
                    assert!(
                        !req.accepts_partial_refresh
                            && req.use_factory_repositories
                            && req.per_host
                            && req.providers.is_none()
                    );
                    Ok(mixed())
                });
            let client: Arc<dyn AIClient> = Arc::new(client);
            block_on(install_assignment_credentials(
                "task",
                &client,
                true,
                Some(&[checkout(HOSTED), checkout(ENTERPRISE)]),
                None,
            ))?;
            assert_eq!(
                global_git_identity(),
                Some((DEFAULT_GIT_NAME.into(), DEFAULT_GIT_EMAIL.into()))
            );
            let owner = ManagedStoreOwner::from("task");
            let dir = home.join(".warp/github-git/task");
            let enterprise = dir.join("host-0");
            let hosted = dir.join("host-1");
            let gh = dir.join("gh/hosts.yml");
            assert_eq!(
                fs::read_to_string(&enterprise)?,
                format!("https://x-access-token:installation-test-token@{ENTERPRISE}\n")
            );
            assert_eq!(
                fs::read_to_string(&hosted)?,
                "https://native:native-test-token@github.com\n"
            );
            assert!(!home.join(".git-credentials").exists());
            assert_eq!(
                git_lookup(ENTERPRISE)?.as_deref(),
                Some("installation-test-token")
            );
            assert_eq!(git_lookup(HOSTED)?.as_deref(), Some("native-test-token"));
            assert_eq!(git_lookup("github.example.test")?, None);
            fs::write(
                home.join(".git-credentials"),
                format!("https://other:ambient-test-token@{ENTERPRISE}\n"),
            )?;
            let config = fs::read_to_string(home.join(".gitconfig"))?;
            assert!(config.contains("host-0") && config.contains("host-1"));
            assert!(!config.contains("test-token"));
            let env = active_restricted_child_environment()?;
            assert_eq!(
                env[OsStr::new("WARP_GITHUB_CREDENTIAL_MODE")],
                "restricted_per_host"
            );
            assert_eq!(env[OsStr::new("GH_ENTERPRISE_TOKEN")], "");
            assert_eq!(Path::new(&env[OsStr::new("GH_CONFIG_DIR")]), dir.join("gh"));

            let mut next = mixed();
            next.credentials[1].token = "rotated-test-token".into();
            next.credentials.remove(0);
            next.removed_hosts = Some(vec![ENTERPRISE.into()]);
            refresh(&owner, next, &[Provider::Github])?;
            assert!(!enterprise.exists());
            assert_eq!(git_lookup(ENTERPRISE)?, None);
            assert_eq!(git_lookup(HOSTED)?.as_deref(), Some("rotated-test-token"));
            assert!(fs::read_to_string(&hosted)?.contains("rotated-test-token"));
            let cli = read_cli_configuration(&gh)?;
            assert!(!cli.contains_key(&Value::String(ENTERPRISE.into())));
            assert_eq!(
                cli.get(&Value::String(HOSTED.into())).unwrap()["oauth_token"],
                "rotated-test-token"
            );
            assert!(refresh(&owner, mixed(), &[Provider::Github]).is_err());
            assert!(!enterprise.exists() && !hosted.exists() && !gh.exists());
            close_restricted_credentials(&owner)?;
            assert!(refresh(&owner, mixed(), &[Provider::Github]).is_err());
            Ok(())
        },
    )
}

#[test]
fn provider_refresh_and_expiry_leave_other_hosts_intact() -> Result<()> {
    with_home(
        "per_host::tests::provider_refresh_and_expiry_leave_other_hosts_intact",
        &[],
        |home| {
            let owner = ManagedStoreOwner::from("task");
            let dir = prepare(&owner)?;
            let mut output = mixed();
            let mut gitlab = output.credentials[1].clone();
            gitlab.host = "gitlab.com".into();
            gitlab.github_credential_mode = None;
            gitlab.code_forge = Some(CodeForge::GitLab);
            output.credentials.push(gitlab);
            with_store(&owner, |store| bootstrap(store, output, &[], None))?;
            let other = home.join(".git-credentials");
            let gitlab_before = fs::read(&other)?;
            let expiry = with_store(&owner, |store| Ok(store.expires_at.unwrap()))?;
            expire_credentials(&owner, expiry)?;
            assert!(!dir.join("host-0").exists());
            assert!(dir.join("host-1").is_file());
            refresh(&owner, mixed(), &[Provider::Github])?;
            assert!(dir.join("host-0").is_file());
            let mut failed = mixed();
            failed.credentials.clear();
            failed.failed_hosts = vec![HOSTED.into(), ENTERPRISE.into()];
            assert!(refresh(&owner, failed, &[Provider::Github]).is_err());
            assert!(!dir.join("host-0").exists());
            assert!(dir.join("host-1").is_file());
            assert_eq!(fs::read(&other)?, gitlab_before);
            close_restricted_credentials(&owner)?;
            assert!(!dir.join("host-1").exists());
            assert!(!dir.join("gh/hosts.yml").exists());
            assert!(!other.exists());
            Ok(())
        },
    )
}

#[test]
fn unsupported_schema_does_not_downgrade_refresh() -> Result<()> {
    with_home(
        "per_host::tests::unsupported_schema_does_not_downgrade_refresh",
        WORKLOAD,
        |_| {
            let mut client = MockAIClient::new();
            client
                .expect_get_restricted_task_git_credentials()
                .times(1)
                .returning(|req| {
                    assert!(req.accepts_partial_refresh && req.per_host && req.providers.is_some());
                    Err(TaskGitCredentialsError::Request(anyhow!(
                        "Field providers is not defined by type TaskGitCredentialsInput"
                    )))
                });
            let client: Arc<dyn AIClient> = Arc::new(client);
            assert!(
                block_on(fetch(
                    "task",
                    &client,
                    true,
                    true,
                    true,
                    Some(vec![Provider::Github])
                ))
                .is_err()
            );
            Ok(())
        },
    )
}
