use std::io::Write as _;
use std::process::Stdio;

use warp_graphql::ai::PlatformErrorCode;
use warp_graphql::error::{
    PlatformError as GraphqlPlatformError, UserFacingError, UserFacingErrorInterface,
};
use warp_graphql::platform_error::{
    PlatformErrorInfo, PlatformErrorInfoResponse, PlatformErrorMessage, PlatformErrorMessageFormat,
    PlatformErrorMetadataResponse,
};
use warp_graphql::response_context::ResponseContext;

use super::*;
use crate::server::server_api::ai::{MockAIClient, TaskGitCredentialsResponse};
fn with_assignment_git_home(test_name: &str, test: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
    if let Some(home) = std::env::var_os("WARP_TEST_ASSIGNMENT_GIT_HOME") {
        return test(Path::new(&home));
    }
    let home = tempfile::tempdir()?;
    let mut command = BlockingCommand::new(std::env::current_exe()?);
    #[cfg(windows)]
    command.creation_flags(0);
    let output = command
        .args([
            "--exact",
            &format!("ai::agent_sdk::driver::git_credentials::tests::{test_name}"),
            "--nocapture",
        ])
        .current_dir(home.path())
        .env("WARP_TEST_ASSIGNMENT_GIT_HOME", home.path())
        .env("HOME", home.path())
        .env("GH_CONFIG_DIR", home.path().join("gh"))
        .env("XDG_CONFIG_HOME", home.path().join(".config"))
        .env("GIT_CONFIG_GLOBAL", home.path().join(".gitconfig"))
        .env("GIT_CONFIG_SYSTEM", home.path().join("system.gitconfig"))
        .env_remove("GIT_CONFIG_NOSYSTEM")
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_AUTHOR_NAME")
        .env_remove("GIT_AUTHOR_EMAIL")
        .env_remove("GIT_COMMITTER_NAME")
        .env_remove("GIT_COMMITTER_EMAIL")
        .output()?;
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

#[test]
fn default_git_identity_preserves_global_identity() -> Result<()> {
    with_assignment_git_home("default_git_identity_preserves_global_identity", |_| {
        run_git_config("user.name", "Customer");
        run_git_config("user.email", "customer@example.com");

        ensure_default_git_identity();

        assert_eq!(
            global_git_identity(),
            Some(("Customer".into(), "customer@example.com".into()))
        );
        Ok(())
    })
}

#[test]
fn default_git_identity_ignores_repository_identity() -> Result<()> {
    with_assignment_git_home("default_git_identity_ignores_repository_identity", |home| {
        init_repo(home);
        run_repository_git_config(home, "user.name", "Repository Customer");
        run_repository_git_config(home, "user.email", "repository@example.com");

        ensure_default_git_identity();

        assert_eq!(
            global_git_identity(),
            Some(("Warp".into(), "agent@warp.dev".into()))
        );
        assert_eq!(
            repository_git_identity(home),
            Some((
                "Repository Customer".into(),
                "repository@example.com".into()
            ))
        );
        Ok(())
    })
}

#[test]
fn default_git_identity_uses_last_value_per_scope() -> Result<()> {
    with_assignment_git_home("default_git_identity_uses_last_value_per_scope", |home| {
        std::fs::write(
            home.join("system.gitconfig"),
            "[user]\nname = System Customer\nname\nemail = system@example.com\n",
        )?;

        ensure_default_git_identity();

        assert_eq!(
            read_git_config(&GitIdentityScope::Global, "user.name"),
            Some("Warp".into())
        );
        Ok(())
    })
}

#[test]
fn default_git_identity_fills_missing_email() -> Result<()> {
    with_assignment_git_home("default_git_identity_fills_missing_email", |_| {
        run_git_config("user.name", "Customer");

        ensure_default_git_identity();

        assert_eq!(
            global_git_identity(),
            Some(("Customer".into(), "agent@warp.dev".into()))
        );
        Ok(())
    })
}

#[test]
fn default_git_identity_fills_missing_name() -> Result<()> {
    with_assignment_git_home("default_git_identity_fills_missing_name", |_| {
        run_git_config("user.email", "customer@example.com");

        ensure_default_git_identity();

        assert_eq!(
            global_git_identity(),
            Some(("Warp".into(), "customer@example.com".into()))
        );
        Ok(())
    })
}

#[test]
fn default_git_identity_preserves_system_identity() -> Result<()> {
    with_assignment_git_home("default_git_identity_preserves_system_identity", |home| {
        std::fs::write(
            home.join("system.gitconfig"),
            "[user]\nname = System Customer\nemail = system@example.com\n",
        )?;

        ensure_default_git_identity();

        assert_eq!(global_git_identity(), None);
        Ok(())
    })
}

#[test]
fn default_git_identity_preserves_credential_identity() -> Result<()> {
    with_assignment_git_home("default_git_identity_preserves_credential_identity", |_| {
        let credential = GitCredential {
            username: Some("creator".into()),
            email: Some("creator@example.com".into()),
            ..github_credential()
        };
        configure_git_credentials(&[credential])?;

        ensure_default_git_identity();

        assert_eq!(
            global_git_identity(),
            Some(("creator".into(), "creator@example.com".into()))
        );
        Ok(())
    })
}

#[test]
fn setup_git_identity_overrides_default_for_commits() -> Result<()> {
    with_assignment_git_home("setup_git_identity_overrides_default_for_commits", |home| {
        configure_git_credentials(&[])?;
        ensure_default_git_identity();
        let baseline = global_git_identity();
        assert_eq!(baseline, Some(("Warp".into(), "agent@warp.dev".into())));
        init_repo(home);
        configure_repository_git_identity_if_unset(home, GITHUB_HOST, baseline.clone());
        run_git_config("user.name", "Customer");
        run_git_config("user.email", "customer@example.com");

        configure_repository_git_identity_if_unset(home, GITHUB_HOST, baseline);
        let output = BlockingCommand::new("git")
            .args([
                "commit",
                "--allow-empty",
                "--no-gpg-sign",
                "-m",
                "Test commit",
            ])
            .current_dir(home)
            .output()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let output = BlockingCommand::new("git")
            .args(["log", "-1", "--format=%an <%ae>%n%cn <%ce>"])
            .current_dir(home)
            .output()?;
        assert_eq!(
            String::from_utf8(output.stdout)?.trim(),
            "Customer <customer@example.com>\nCustomer <customer@example.com>"
        );
        Ok(())
    })
}

#[test]
fn assignment_after_empty_standby_uses_credential_identity() -> Result<()> {
    with_assignment_git_home(
        "assignment_after_empty_standby_uses_credential_identity",
        |_| {
            configure_git_credentials(&[])?;
            assert_eq!(global_git_identity(), None);
            let credential = GitCredential {
                username: Some("creator".into()),
                email: Some("creator@example.com".into()),
                ..github_credential()
            };

            configure_assignment_git_credentials(&[credential], &[])?;

            assert_eq!(
                global_git_identity(),
                Some(("creator".into(), "creator@example.com".into()))
            );
            Ok(())
        },
    )
}

#[test]
fn assignment_without_any_credentials_sets_default_identity() -> Result<()> {
    with_assignment_git_home(
        "assignment_without_any_credentials_sets_default_identity",
        |_| {
            configure_assignment_git_credentials(&[], &[])?;

            assert_eq!(
                global_git_identity(),
                Some(("Warp".into(), "agent@warp.dev".into()))
            );
            Ok(())
        },
    )
}

#[test]
fn assignment_without_github_removes_standby_authentication() -> Result<()> {
    with_assignment_git_home(
        "assignment_without_github_removes_standby_authentication",
        |home| {
            configure_git_credentials(&[github_credential()])?;

            clear_standby_credentials()?;
            configure_assignment_git_credentials(&[gitlab_credential()], &[])?;

            assert_eq!(
                std::fs::read_to_string(home.join(".git-credentials"))?,
                "https://oauth2:gitlab-token@gitlab.com\n"
            );
            let hosts = read_cli_configuration(&gh_config_dir(home).join(GH_HOSTS_FILENAME))?;
            let github = hosts[&serde_yaml::Value::String("github.com".into())]
                .as_mapping()
                .unwrap();
            assert!(!github.contains_key(&serde_yaml::Value::String("oauth_token".into())));
            Ok(())
        },
    )
}

#[test]
fn assignment_without_credentials_removes_standby_authentication() -> Result<()> {
    with_assignment_git_home(
        "assignment_without_credentials_removes_standby_authentication",
        |home| {
            configure_git_credentials(&[github_credential()])?;

            clear_standby_credentials()?;
            configure_assignment_git_credentials(&[], &[])?;

            assert!(!home.join(".git-credentials").exists());
            let hosts = read_cli_configuration(&gh_config_dir(home).join(GH_HOSTS_FILENAME))?;
            let github = hosts[&serde_yaml::Value::String("github.com".into())]
                .as_mapping()
                .unwrap();
            assert!(!github.contains_key(&serde_yaml::Value::String("oauth_token".into())));
            Ok(())
        },
    )
}

#[test]
fn assignment_replaces_standby_author_and_credentials() -> Result<()> {
    with_assignment_git_home(
        "assignment_replaces_standby_author_and_credentials",
        |home| {
            init_repo(home);
            configure_git_credentials(&[github_credential()])?;
            configure_repository_git_identity_if_unset(home, GITHUB_HOST, global_git_identity());
            let creator = GitCredential {
                code_forge: None,
                token: "creator-token".into(),
                username: Some("creator".into()),
                email: Some("creator@example.com".into()),
                host: GITHUB_HOST.into(),
                refresh_after: None,
            };

            clear_standby_credentials()?;
            configure_assignment_git_credentials(&[creator], &[(home.into(), GITHUB_HOST)])?;

            assert_eq!(
                repository_git_identity(home),
                Some(("creator".into(), "creator@example.com".into()))
            );
            assert_eq!(
                std::fs::read_to_string(home.join(".git-credentials"))?,
                "https://creator:creator-token@github.com\n"
            );
            let hosts = std::fs::read_to_string(gh_config_dir(home).join(GH_HOSTS_FILENAME))?;
            assert!(hosts.contains("creator-token"));
            assert!(!hosts.contains("github-token"));
            Ok(())
        },
    )
}

#[test]
fn assignment_preserves_setup_authors() -> Result<()> {
    with_assignment_git_home("assignment_preserves_setup_authors", |home| {
        init_repo(home);
        configure_git_credentials(&[github_credential()])?;
        run_git_config("user.name", "Setup Global");
        run_git_config("user.email", "global@example.com");
        run_repository_git_config(home, "user.name", "Setup Local");
        run_repository_git_config(home, "user.email", "local@example.com");
        let creator = GitCredential {
            code_forge: None,
            token: "creator-token".into(),
            username: Some("creator".into()),
            email: Some("creator@example.com".into()),
            host: GITHUB_HOST.into(),
            refresh_after: None,
        };

        clear_standby_credentials()?;
        configure_assignment_git_credentials(&[creator], &[(home.into(), GITHUB_HOST)])?;

        assert_eq!(
            global_git_identity(),
            Some(("Setup Global".into(), "global@example.com".into()))
        );
        assert_eq!(
            repository_git_identity(home),
            Some(("Setup Local".into(), "local@example.com".into()))
        );
        Ok(())
    })
}

#[test]
fn git_authentication_preserves_managed_credentials() -> Result<()> {
    let Some(home) = std::env::var_os("WARP_TEST_MANAGED_CREDENTIALS_HOME") else {
        let home = tempfile::tempdir()?;
        let mut command = BlockingCommand::new(std::env::current_exe()?);
        #[cfg(windows)]
        command.creation_flags(0);
        let output = command
            .args([
                "--exact",
                "ai::agent_sdk::driver::git_credentials::tests::git_authentication_preserves_managed_credentials",
                "--nocapture",
            ])
            .current_dir(home.path())
            .env("WARP_TEST_MANAGED_CREDENTIALS_HOME", home.path())
            .env("HOME", home.path())
            .env("XDG_CONFIG_HOME", home.path().join(".config"))
            .env("GIT_CONFIG_GLOBAL", home.path().join(".gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("GIT_CONFIG_COUNT")
            .env_remove("GIT_CONFIG_PARAMETERS")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .output()?;
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return Ok(());
    };

    let path = PathBuf::from(home).join(".git-credentials");
    let credentials = "https://oauth2:gitlab-token@gitlab.com\n";
    std::fs::write(&path, credentials)?;
    setup_git_config(&[]);

    let credential_command = |operation: &str, input: &str| -> Result<String> {
        let mut child = BlockingCommand::new("git")
            .args(["credential", operation])
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GCM_INTERACTIVE", "never")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        child.stdin.take().unwrap().write_all(input.as_bytes())?;
        let output = child.wait_with_output()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(String::from_utf8(output.stdout)?)
    };

    credential_command(
        "reject",
        "protocol=https\nhost=gitlab.com\nusername=oauth2\npassword=gitlab-token\n\n",
    )?;
    let filled = credential_command("fill", "protocol=https\nhost=gitlab.com\n\n")?;
    assert!(filled.lines().any(|line| line == "username=oauth2"));
    assert!(filled.lines().any(|line| line == "password=gitlab-token"));

    credential_command(
        "approve",
        "protocol=https\nhost=gitlab.com\nusername=oauth2\npassword=other-token\n\n",
    )?;
    assert_eq!(std::fs::read_to_string(path)?, credentials);
    Ok(())
}

#[test]
fn refresh_keeps_the_captured_repository_scope() {
    let output = BlockingCommand::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "ai::agent_sdk::driver::git_credentials::tests::retained_scope_refresh_subprocess",
            "--nocapture",
        ])
        .env("WARP_TEST_RETAINED_SCOPE_REFRESH", "1")
        .env("WARP_ISOLATION_PLATFORM", "docker")
        .env("WARP_WORKLOAD_TOKEN", "test-workload-token")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn retained_scope_refresh_subprocess() {
    if std::env::var_os("WARP_TEST_RETAINED_SCOPE_REFRESH").is_none() {
        return;
    }
    for captured_scope in [false, true] {
        let _flag = warp_features::FeatureFlag::FactoryDeferredRepositories
            .override_enabled(!captured_scope);
        let mut ai_client = MockAIClient::new();
        ai_client
            .expect_get_task_git_credentials()
            .times(1)
            .withf(move |task_id, _, partial, factory_scope| {
                task_id == "task-one" && *partial && *factory_scope == captured_scope
            })
            .returning(|_, _, _, _| {
                Ok(TaskGitCredentialsResponse {
                    removed_hosts: Vec::new(),
                    credentials: Vec::new(),
                    failed_hosts: Vec::new(),
                })
            });
        let ai_client: Arc<dyn AIClient> = Arc::new(ai_client);
        futures::executor::block_on(try_refresh(
            "task-one",
            &ai_client,
            captured_scope,
            RunGitHubCredentialMode::Legacy,
        ))
        .unwrap();
    }
}

#[test]
fn from_user_facing_converts_platform_error_preserving_metadata_and_debug() {
    let error = TaskGitCredentialsError::from_user_facing(UserFacingError {
        error: UserFacingErrorInterface::PlatformError(Box::new(GraphqlPlatformError {
            message: "GitHub is temporarily unavailable.".to_string(),
            detail: Some("Repository access could not be resolved.".to_string()),
            info: PlatformErrorInfoResponse {
                error_message: "GitHub is temporarily unavailable.".to_string(),
                code: PlatformErrorCode::ResourceUnavailable,
                http_status: 503,
                user_facing_messages: vec![PlatformErrorMessage {
                    format: PlatformErrorMessageFormat::PlainText,
                    message: "GitHub is temporarily unavailable.".to_string(),
                }],
                detail: Some("Repository access could not be resolved.".to_string()),
                retryable: true,
                is_user_error: false,
                metadata: vec![
                    PlatformErrorMetadataResponse {
                        key: "provider".to_string(),
                        value: "github".to_string(),
                    },
                    PlatformErrorMetadataResponse {
                        key: "resource".to_string(),
                        value: "installation".to_string(),
                    },
                ],
                debug: Some("request-id=dogfood-only".to_string()),
                metrics_category: "dependency_unavailable".to_string(),
                trace_id: Some("0123456789abcdef".to_string()),
            },
        })),
        response_context: ResponseContext {
            server_version: None,
        },
    });

    match error {
        TaskGitCredentialsError::Platform {
            message,
            detail,
            info,
        } => {
            assert_eq!(message, "GitHub is temporarily unavailable.");
            assert_eq!(
                info.error_message.as_deref(),
                Some("GitHub is temporarily unavailable.")
            );
            assert_eq!(info.code, PlatformErrorCode::ResourceUnavailable);
            assert_eq!(info.http_status, Some(503));
            assert_eq!(
                info.user_facing_messages[&PlatformErrorMessageFormat::PlainText],
                "GitHub is temporarily unavailable."
            );
            assert_eq!(
                info.detail.as_deref(),
                Some("Repository access could not be resolved.")
            );
            assert!(info.retryable);
            assert_eq!(info.is_user_error, Some(false));
            assert_eq!(
                detail.as_deref(),
                Some("Repository access could not be resolved.")
            );
            assert_eq!(info.metadata["provider"], "github");
            assert_eq!(info.metadata["resource"], "installation");
            assert_eq!(info.debug.as_deref(), Some("request-id=dogfood-only"));
            assert_eq!(
                info.metrics_category.as_deref(),
                Some("dependency_unavailable")
            );
            assert_eq!(info.trace_id.as_deref(), Some("0123456789abcdef"));
        }
        error => panic!("expected structured platform error, got {error:?}"),
    }
}

fn dependency_error(retryable: bool) -> TaskGitCredentialsError {
    TaskGitCredentialsError::Platform {
        message: "GitHub is temporarily unavailable.".to_string(),
        detail: Some("Repository access could not be resolved.".to_string()),
        info: Box::new(PlatformErrorInfo {
            error_message: Some("GitHub is temporarily unavailable.".to_string()),
            code: PlatformErrorCode::ResourceUnavailable,
            http_status: Some(503),
            user_facing_messages: std::collections::BTreeMap::from([(
                PlatformErrorMessageFormat::PlainText,
                "GitHub is temporarily unavailable.".to_string(),
            )]),
            detail: Some("Repository access could not be resolved.".to_string()),
            retryable,
            is_user_error: Some(false),
            metadata: std::collections::BTreeMap::from([
                ("provider".to_string(), "github".to_string()),
                ("resource".to_string(), "installation".to_string()),
            ]),
            debug: None,
            metrics_category: Some("dependency_unavailable".to_string()),
            trace_id: None,
        }),
    }
}

#[test]
fn is_retryable_treats_retryable_platform_error_as_retryable() {
    assert!(is_retryable(&dependency_error(true)));
}

#[test]
fn is_retryable_treats_non_retryable_platform_error_as_non_retryable() {
    assert!(!is_retryable(&dependency_error(false)));
}

#[test]
fn is_retryable_treats_unstructured_error_as_non_retryable() {
    let error = TaskGitCredentialsError::Unstructured {
        message: "Unable to access task git credentials".to_string(),
    };
    assert!(!is_retryable(&error));
}

#[test]
fn is_retryable_treats_generic_request_error_as_retryable() {
    let error = TaskGitCredentialsError::Request(anyhow::anyhow!("transient request failure"));
    assert!(is_retryable(&error));
}

#[test]
fn is_retryable_treats_missing_isolation_platform_as_non_retryable() {
    let error = TaskGitCredentialsError::Request(anyhow::anyhow!(
        warp_isolation_platform::IsolationPlatformError::NoIsolationPlatformDetected
    ));
    assert!(!is_retryable(&error));
}

#[test]
fn write_gh_hosts_yml_uses_gh_cli_filename() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let gh_config_dir = temp_dir.path().join(".config").join("gh");

    write_gh_hosts_yml(
        &[GitCredential {
            code_forge: None,
            token: "token".to_string(),
            username: Some("octocat".to_string()),
            email: Some("octocat@example.com".to_string()),
            host: "github.com".to_string(),
            refresh_after: None,
        }],
        &gh_config_dir,
    )?;

    let hosts_path = gh_config_dir.join(GH_HOSTS_FILENAME);
    assert!(hosts_path.exists());
    assert!(
        !gh_config_dir
            .join(format!("{GH_HOSTS_FILENAME}.tmp"))
            .exists()
    );

    let hosts = std::fs::read_to_string(hosts_path)?;
    assert!(hosts.contains("github.com:"));
    let hosts: serde_yaml::Value = serde_yaml::from_str(&hosts)?;
    assert_eq!(hosts["github.com"]["oauth_token"], "token");
    assert_eq!(hosts["github.com"]["git_protocol"], "https");
    assert_eq!(hosts["github.com"]["user"], "octocat");

    Ok(())
}

#[test]
fn write_gh_hosts_yml_excludes_gitlab_credentials() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let gh_config_dir = temp_dir.path().join(".config").join("gh");

    write_gh_hosts_yml(
        &[
            GitCredential {
                code_forge: None,
                token: "github-token".to_string(),
                username: Some("octocat".to_string()),
                email: None,
                host: "github.com".to_string(),
                refresh_after: None,
            },
            GitCredential {
                code_forge: None,
                token: "gitlab-token".to_string(),
                username: Some("oauth2".to_string()),
                email: None,
                host: "gitlab.com".to_string(),
                refresh_after: None,
            },
        ],
        &gh_config_dir,
    )?;

    let hosts = std::fs::read_to_string(gh_config_dir.join(GH_HOSTS_FILENAME))?;
    assert!(hosts.contains("github.com:"));
    assert!(!hosts.contains("gitlab.com:"));
    assert!(!hosts.contains("gitlab-token"));

    Ok(())
}

#[test]
fn write_gh_hosts_yml_skips_gitlab_only_credentials() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let gh_config_dir = temp_dir.path().join(".config").join("gh");

    write_gh_hosts_yml(
        &[GitCredential {
            code_forge: None,
            token: "gitlab-token".to_string(),
            username: Some("oauth2".to_string()),
            email: None,
            host: "gitlab.com".to_string(),
            refresh_after: None,
        }],
        &gh_config_dir,
    )?;

    assert!(!gh_config_dir.exists());

    Ok(())
}

#[test]
fn gh_config_dir_follows_gh_precedence() {
    struct Case {
        name: &'static str,
        is_windows: bool,
        env: Vec<(&'static str, &'static str)>,
        expected: &'static str,
    }
    let cases = [
        Case {
            name: "GH_CONFIG_DIR wins over everything",
            is_windows: true,
            env: vec![
                ("GH_CONFIG_DIR", "/gh-config-dir"),
                ("XDG_CONFIG_HOME", "/xdg"),
                ("APPDATA", "/appdata"),
            ],
            expected: "/gh-config-dir",
        },
        Case {
            name: "XDG_CONFIG_HOME wins over APPDATA",
            is_windows: true,
            env: vec![("XDG_CONFIG_HOME", "/xdg"), ("APPDATA", "/appdata")],
            expected: "/xdg/gh",
        },
        Case {
            name: "Windows uses APPDATA",
            is_windows: true,
            env: vec![("APPDATA", "/appdata")],
            expected: "/appdata/GitHub CLI",
        },
        Case {
            name: "other platforms ignore APPDATA",
            is_windows: false,
            env: vec![("APPDATA", "/appdata")],
            expected: "/home/user/.config/gh",
        },
        Case {
            name: "empty variables are treated as unset",
            is_windows: true,
            env: vec![
                ("GH_CONFIG_DIR", ""),
                ("XDG_CONFIG_HOME", ""),
                ("APPDATA", ""),
            ],
            expected: "/home/user/.config/gh",
        },
        Case {
            name: "nothing set falls back to the home directory",
            is_windows: true,
            env: vec![],
            expected: "/home/user/.config/gh",
        },
    ];

    for case in cases {
        let resolved = resolve_gh_config_dir(Path::new("/home/user"), case.is_windows, |key| {
            case.env
                .iter()
                .find(|(name, _)| *name == key)
                .map(|(_, value)| OsString::from(value))
        });
        assert_eq!(resolved, PathBuf::from(case.expected), "{}", case.name);
    }
}

#[test]
fn github_hosts_refresh_and_remove_independently() -> Result<()> {
    with_assignment_git_home("github_hosts_refresh_and_remove_independently", |home| {
        let enterprise = GitCredential {
            host: "github.company.com".into(),
            code_forge: Some(cloud_object_models::CodeForge::GitHub),
            token: "enterprise-token".into(),
            username: Some("enterprise-user".into()),
            email: None,
            refresh_after: None,
        };
        write_git_credentials(&[github_credential(), enterprise.clone()])?;
        assert!(!apply_refreshed_credentials(TaskGitCredentialsResponse {
            credentials: vec![GitCredential {
                token: "rotated-token".into(),
                ..enterprise
            }],
            failed_hosts: vec!["github.com".into()],
            removed_hosts: Vec::new(),
        })?);
        let hosts = serde_yaml::Value::Mapping(read_cli_configuration(
            &gh_config_dir(home).join(GH_HOSTS_FILENAME),
        )?);
        assert_eq!(
            hosts["github.com"]["oauth_token"].as_str(),
            Some("github-token")
        );
        assert_eq!(
            hosts["github.company.com"]["oauth_token"].as_str(),
            Some("rotated-token")
        );
        assert!(apply_refreshed_credentials(TaskGitCredentialsResponse {
            removed_hosts: vec!["github.company.com".into()],
            ..Default::default()
        })?);
        let hosts = serde_yaml::Value::Mapping(read_cli_configuration(
            &gh_config_dir(home).join(GH_HOSTS_FILENAME),
        )?);
        assert!(hosts["github.company.com"]["oauth_token"].is_null());
        assert_eq!(
            hosts["github.com"]["oauth_token"].as_str(),
            Some("github-token")
        );
        let git = std::fs::read_to_string(home.join(".git-credentials"))?;
        assert!(!git.contains("company.com"));
        assert!(git.contains("github-token@github.com"));
        Ok(())
    })
}

#[test]
fn unknown_hosts_do_not_become_github_without_explicit_metadata() -> Result<()> {
    let directory = tempfile::tempdir()?;
    write_gh_hosts_yml(
        &[GitCredential {
            host: "unknown.company.com".into(),
            ..github_credential()
        }],
        directory.path(),
    )?;
    assert!(!directory.path().join(GH_HOSTS_FILENAME).exists());
    Ok(())
}

#[test]
fn self_managed_gitlab_credentials_refresh_and_revoke_by_host() -> Result<()> {
    with_assignment_git_home(
        "self_managed_gitlab_credentials_refresh_and_revoke_by_host",
        |home| {
            let self_managed = GitCredential {
                host: "gitlab.example.net".into(),
                code_forge: Some(cloud_object_models::CodeForge::GitLab),
                ..gitlab_credential()
            };
            write_git_credentials(&[gitlab_credential(), self_managed.clone()])?;
            apply_refreshed_credentials(TaskGitCredentialsResponse {
                credentials: vec![GitCredential {
                    token: "rotated-token".into(),
                    ..self_managed
                }],
                ..Default::default()
            })?;

            let path = home.join(".config/glab-cli").join(GLAB_CONFIG_FILENAME);
            let configuration = serde_yaml::Value::Mapping(read_cli_configuration(&path)?);
            assert_eq!(
                configuration["hosts"]["gitlab.example.net"]["token"],
                "rotated-token"
            );
            assert!(!gh_config_dir(home).join(GH_HOSTS_FILENAME).exists());

            apply_refreshed_credentials(TaskGitCredentialsResponse {
                removed_hosts: vec!["gitlab.example.net".into()],
                ..Default::default()
            })?;
            let configuration = serde_yaml::Value::Mapping(read_cli_configuration(&path)?);
            assert!(configuration["hosts"]["gitlab.example.net"]["token"].is_null());
            assert_eq!(
                configuration["hosts"]["gitlab.com"]["token"],
                "gitlab-token"
            );
            assert!(
                !std::fs::read_to_string(home.join(".git-credentials"))?
                    .contains("gitlab.example.net")
            );
            Ok(())
        },
    )
}

#[test]
fn managed_auth_is_private_with_a_shared_home() -> Result<()> {
    let Some(shared_home) = std::env::var_os("WARP_TEST_SHARED_AUTH_HOME") else {
        let home = tempfile::tempdir()?;
        std::fs::write(home.path().join(".git-credentials"), "runner-credentials")?;
        std::fs::write(
            home.path().join(".gitconfig"),
            "[user]\nname = Runner\n[include]\npath = runner-config\n",
        )?;
        let output = BlockingCommand::new(std::env::current_exe()?)
            .args(["--exact", "ai::agent_sdk::driver::git_credentials::tests::managed_auth_is_private_with_a_shared_home", "--nocapture"])
            .current_dir(home.path())
            .env("WARP_TEST_SHARED_AUTH_HOME", home.path())
            .env("HOME", home.path())
            .env("GH_TOKEN", "inherited-token")
            .env("GH_ENTERPRISE_TOKEN", "inherited-enterprise-token")
            .env("GITLAB_TOKEN", "inherited-gitlab-token")
            .env("GIT_DIR", "/inherited-repository")
            .env("GIT_CONFIG_GLOBAL", home.path().join(".gitconfig"))
            .env_remove("WARP_GIT_AUTH_BINDING")
            .env_remove("WARP_GIT_AUTH_DIR")
            .output()?;
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(home.path().join(".git-credentials"))?,
            "runner-credentials"
        );
        assert_eq!(
            std::fs::read_to_string(home.path().join(".gitconfig"))?,
            "[user]\nname = Runner\n[include]\npath = runner-config\n"
        );
        let scoped_root = std::fs::read_to_string(home.path().join("scoped-root"))?;
        assert!(!Path::new(&scoped_root).exists());
        return Ok(());
    };
    #[cfg(unix)]
    if std::env::var_os("WARP_GIT_AUTH_BINDING").is_none() {
        std::fs::write(
            PathBuf::from(&shared_home).join("agent-pid"),
            std::process::id().to_string(),
        )?;
    }
    let _managed_auth_scope = isolate_managed_auth("isolation-test")?;
    #[cfg(unix)]
    assert_eq!(
        std::fs::read_to_string(PathBuf::from(&shared_home).join("agent-pid"))?,
        std::process::id().to_string(),
    );
    assert_eq!(std::env::var_os("HOME"), Some(shared_home.clone()));
    std::fs::write(
        PathBuf::from(&shared_home).join("scoped-root"),
        home_dir()?.to_string_lossy().as_bytes(),
    )?;
    assert_eq!(std::fs::read_to_string(home_dir()?.join(".gitconfig"))?, "");
    assert_ne!(home_dir()?, PathBuf::from(shared_home));
    assert!(std::env::var_os("GH_TOKEN").is_none());
    assert!(std::env::var_os("GH_ENTERPRISE_TOKEN").is_none());
    assert!(std::env::var_os("GITLAB_TOKEN").is_none());
    assert!(std::env::var_os("GIT_DIR").is_none());
    configure_git_credentials(&[
        github_credential(),
        GitCredential {
            code_forge: Some(cloud_object_models::CodeForge::GitHub),
            host: "github.company.com".into(),
            token: "enterprise:@/#?%20token".into(),
            username: Some("enterprise-user".into()),
            email: None,
            refresh_after: None,
        },
    ])?;
    let mut overlay = HashMap::from([
        (OsString::from("GH_TOKEN"), OsString::from("overlay-token")),
        (
            OsString::from("GITLAB_TOKEN"),
            OsString::from("overlay-token"),
        ),
        (
            OsString::from("GIT_DIR"),
            OsString::from("/shared-repository"),
        ),
        (
            OsString::from("GIT_CONFIG_GLOBAL"),
            OsString::from("/shared-config"),
        ),
    ]);
    protect_managed_auth_environment(&mut overlay);
    assert!(!overlay.contains_key(OsStr::new("GH_TOKEN")));
    assert!(!overlay.contains_key(OsStr::new("GITLAB_TOKEN")));
    assert!(!overlay.contains_key(OsStr::new("GIT_DIR")));
    assert_eq!(
        overlay[OsStr::new("GIT_CONFIG_GLOBAL")],
        std::env::var_os("GIT_CONFIG_GLOBAL").unwrap()
    );
    let rewritten = BlockingCommand::new("git")
        .args([
            "ls-remote",
            "--get-url",
            "git@github.company.com:owner/repo.git",
        ])
        .envs(&overlay)
        .output()?;
    assert!(rewritten.status.success());
    assert_eq!(
        String::from_utf8(rewritten.stdout)?.trim(),
        "https://github.company.com/owner/repo.git"
    );
    let mut child = BlockingCommand::new("git")
        .args(["credential", "fill"])
        .envs(&overlay)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"protocol=https\nhost=github.company.com\n\n")?;
    let result = child.wait_with_output()?;
    assert!(result.status.success());
    assert!(
        String::from_utf8(result.stdout)?
            .lines()
            .any(|line| line == "password=enterprise:@/#?%20token")
    );
    Ok(())
}

fn github_credential() -> GitCredential {
    GitCredential {
        code_forge: None,
        token: "github-token".to_string(),
        username: None,
        email: None,
        host: "github.com".to_string(),
        refresh_after: None,
    }
}
fn azure_devops_credential(token: &str) -> GitCredential {
    GitCredential {
        code_forge: None,
        token: token.to_string(),
        username: None,
        email: None,
        host: AZURE_DEVOPS_HOST.to_string(),
        refresh_after: None,
    }
}

fn gitlab_credential() -> GitCredential {
    GitCredential {
        code_forge: None,
        token: "gitlab-token".to_string(),
        username: Some("oauth2".to_string()),
        email: None,
        host: "gitlab.com".to_string(),
        refresh_after: None,
    }
}

#[test]
fn merged_credentials_include_each_provider_host() {
    let content = merge_git_credentials_file_content(
        "",
        &[
            github_credential(),
            gitlab_credential(),
            azure_devops_credential("azure-token"),
        ],
    );

    assert_eq!(
        content,
        "https://x-access-token:github-token@github.com\n\
         https://oauth2:gitlab-token@gitlab.com\n\
         https://x-access-token:azure-token@dev.azure.com\n"
    );
}

#[cfg(unix)]
#[test]
fn azure_cli_wrapper_uses_refreshed_entra_token() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let azure_cli = temp_dir.path().join("real-az");
    std::fs::write(
        &azure_cli,
        "#!/bin/sh\n\
         test \"$AZURE_DEVOPS_EXT_PAT\" = \"$EXPECTED_TOKEN\" && \
         test -z \"${AZURE_DEVOPS_TOKEN+x}\"\n",
    )?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&azure_cli, std::fs::Permissions::from_mode(0o700))?;
    }

    let initial = azure_devops_credential("initial-token");
    write_azure_cli_auth_for_executable(&initial, temp_dir.path(), &azure_cli)?;
    let wrapper = azure_cli_wrapper_path(temp_dir.path());
    let initial_output = BlockingCommand::new(&wrapper)
        .env("EXPECTED_TOKEN", "initial-token")
        .env_remove("AZURE_DEVOPS_EXT_PAT")
        .env_remove("AZURE_DEVOPS_TOKEN")
        .output()?;
    assert!(initial_output.status.success());

    let refreshed = azure_devops_credential("refreshed-token");
    write_azure_cli_auth(&[refreshed], temp_dir.path())?;
    let refreshed_output = BlockingCommand::new(&wrapper)
        .env("EXPECTED_TOKEN", "refreshed-token")
        .env_remove("AZURE_DEVOPS_EXT_PAT")
        .env_remove("AZURE_DEVOPS_TOKEN")
        .output()?;
    assert!(refreshed_output.status.success());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let token_path = azure_devops_auth_dir(temp_dir.path()).join(AZURE_DEVOPS_TOKEN_FILENAME);
        assert_eq!(
            std::fs::metadata(token_path)?.permissions().mode() & 0o777,
            0o600
        );
    }

    Ok(())
}

#[cfg(unix)]
#[test]
fn azure_cli_token_write_does_not_follow_predictable_temp_symlink() -> Result<()> {
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    let temp_dir = tempfile::tempdir()?;
    let auth_dir = azure_devops_auth_dir(temp_dir.path());
    std::fs::create_dir_all(&auth_dir)?;
    let victim = temp_dir.path().join("victim");
    std::fs::write(&victim, "unchanged")?;
    let predictable_temp_path = auth_dir.join(format!("{AZURE_DEVOPS_TOKEN_FILENAME}.tmp"));
    symlink(&victim, &predictable_temp_path)?;

    let azure_cli = temp_dir.path().join("real-az");
    std::fs::write(&azure_cli, "#!/bin/sh\n")?;
    std::fs::set_permissions(&azure_cli, std::fs::Permissions::from_mode(0o700))?;
    write_azure_cli_auth_for_executable(
        &azure_devops_credential("azure-token"),
        temp_dir.path(),
        &azure_cli,
    )?;

    assert_eq!(std::fs::read_to_string(&victim)?, "unchanged");
    assert!(
        std::fs::symlink_metadata(&predictable_temp_path)?
            .file_type()
            .is_symlink()
    );
    assert_eq!(
        std::fs::read_to_string(auth_dir.join(AZURE_DEVOPS_TOKEN_FILENAME))?,
        "azure-token"
    );
    Ok(())
}
#[test]
fn azure_cli_wrapper_path_is_injected_without_a_token_env_var() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let credential = azure_devops_credential("token");
    let azure_cli = temp_dir.path().join("real-az");
    std::fs::write(&azure_cli, "")?;
    write_azure_cli_auth_for_executable(&credential, temp_dir.path(), &azure_cli)?;

    let mut env_vars = HashMap::from([(OsString::from("PATH"), OsString::from("/usr/bin"))]);
    prepend_azure_cli_wrapper_to_path_for_home(&mut env_vars, temp_dir.path())?;

    let path = env_vars.get(OsStr::new("PATH")).expect("PATH is set");
    assert_eq!(
        std::env::split_paths(path).next(),
        azure_cli_wrapper_path(temp_dir.path())
            .parent()
            .map(Path::to_path_buf)
    );
    assert!(!env_vars.contains_key(OsStr::new("AZURE_DEVOPS_EXT_PAT")));
    assert!(!env_vars.contains_key(OsStr::new("AZURE_DEVOPS_TOKEN")));
    Ok(())
}

#[test]
fn merged_credentials_replace_only_the_refreshed_host() {
    let existing = "https://x-access-token:stale-github@github.com\n\
                    https://oauth2:stale-gitlab@gitlab.com\n";

    let content = merge_git_credentials_file_content(existing, &[github_credential()]);

    assert!(content.contains("https://x-access-token:github-token@github.com"));
    assert!(!content.contains("stale-github"));
    assert!(content.contains("https://oauth2:stale-gitlab@gitlab.com"));
}

#[test]
fn merged_credentials_preserve_an_unrelated_host() {
    let existing = "https://user:token@git.example.com\n";

    let content = merge_git_credentials_file_content(existing, &[github_credential()]);

    assert_eq!(
        content,
        "https://user:token@git.example.com\n\
         https://x-access-token:github-token@github.com\n"
    );
}

#[test]
fn credential_diagnostics_reports_presence_without_values() {
    let diagnostics = credential_diagnostics(
        &[GitCredential {
            code_forge: None,
            token: "secret-token".to_string(),
            username: Some("oauth2".to_string()),
            email: Some("user@example.com".to_string()),
            host: "gitlab.com".to_string(),
            refresh_after: None,
        }],
        &[],
    );

    assert_eq!(
        diagnostics,
        "gitlab.com(refreshed, token_present=true, username_present=true)"
    );
    assert!(!diagnostics.contains("secret-token"));
    assert!(!diagnostics.contains("oauth2"));
    assert!(!diagnostics.contains("user@example.com"));
}

#[test]
fn credential_diagnostics_names_the_stale_host() {
    let diagnostics = credential_diagnostics(&[github_credential()], &["gitlab.com".to_string()]);

    assert!(diagnostics.contains("github.com(refreshed"));
    assert!(diagnostics.contains("gitlab.com(stale"));
}

#[test]
fn repository_identity_selects_the_matching_host() {
    let identities = [
        HostIdentity {
            host: "github.com".to_string(),
            name: "warp-agent[bot]".to_string(),
            email: "bot@users.noreply.github.com".to_string(),
        },
        HostIdentity {
            host: "gitlab.com".to_string(),
            name: "warp-factory-1".to_string(),
            email: "1-warp-factory-1@users.noreply.gitlab.com".to_string(),
        },
    ];

    let matched = select_host_identity(&identities, "gitlab.com").expect("an identity");
    assert_eq!(matched.name, "warp-factory-1");
    assert_eq!(matched.email, "1-warp-factory-1@users.noreply.gitlab.com");
}

#[test]
fn repository_identity_never_borrows_another_hosts_author() {
    let identities = [HostIdentity {
        host: "github.com".to_string(),
        name: "warp-agent[bot]".to_string(),
        email: "bot@users.noreply.github.com".to_string(),
    }];

    assert!(select_host_identity(&identities, "gitlab.com").is_none());

    assert!(select_host_identity(&[], "github.com").is_none());
}

fn init_repo(dir: &std::path::Path) {
    BlockingCommand::new("git")
        .args(["init", "--quiet"])
        .current_dir(dir)
        .output()
        .expect("git init should succeed");
}

#[test]
#[serial_test::serial]
fn global_git_identity_reads_the_actual_global_config() -> Result<()> {
    // #[serial] because this exercises the real `git config --global`
    // invocation, which reads/writes process-wide state (the `--global`
    // config file resolved from HOME) rather than a repo-local temp dir.
    let temp_home = tempfile::tempdir()?;
    let prev_home = std::env::var_os("HOME");
    let prev_git_config_global = std::env::var_os("GIT_CONFIG_GLOBAL");
    // TODO: Audit that the environment access only happens in single-threaded code.
    unsafe { std::env::set_var("HOME", temp_home.path()) };
    // A `GIT_CONFIG_GLOBAL` override in the ambient environment would take
    // priority over HOME and defeat this test's isolation.
    // TODO: Audit that the environment access only happens in single-threaded code.
    unsafe { std::env::remove_var("GIT_CONFIG_GLOBAL") };

    let attempt = || -> Result<()> {
        assert_eq!(
            global_git_identity(),
            None,
            "no global identity should be configured in the fresh temp HOME yet"
        );

        run_git_config("user.name", "Warp");
        run_git_config("user.email", "agent@warp.dev");

        // This is the regression this test guards: `global_git_identity()` must
        // issue `git config --global --get <key>` (an option to the `config`
        // subcommand). Building it as `git --global config --get <key>` instead
        // (`--global` as a top-level git option, which git rejects) would make
        // this call fail silently and always return `None`, permanently
        // defeating the `configure_repository_git_identity_if_unset` fallback
        // logic that depends on a real baseline.
        assert_eq!(
            global_git_identity(),
            Some(("Warp".to_string(), "agent@warp.dev".to_string()))
        );
        Ok(())
    };
    let result = attempt();

    match prev_home {
        // TODO: Audit that the environment access only happens in single-threaded code.
        Some(home) => unsafe { std::env::set_var("HOME", home) },
        // TODO: Audit that the environment access only happens in single-threaded code.
        None => unsafe { std::env::remove_var("HOME") },
    }
    if let Some(value) = prev_git_config_global {
        // TODO: Audit that the environment access only happens in single-threaded code.
        unsafe { std::env::set_var("GIT_CONFIG_GLOBAL", value) }
    }
    result
}

#[test]
fn repository_identity_is_unchanged_when_it_matches_the_baseline() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    init_repo(temp_dir.path());
    run_repository_git_config(temp_dir.path(), "user.name", "Warp");
    run_repository_git_config(temp_dir.path(), "user.email", "agent@warp.dev");

    let baseline = Some(("Warp".to_string(), "agent@warp.dev".to_string()));
    assert!(!repository_identity_changed_since(
        temp_dir.path(),
        baseline
    ));
    Ok(())
}

#[test]
fn repository_identity_is_changed_when_a_setup_command_overrides_it() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    init_repo(temp_dir.path());
    run_repository_git_config(temp_dir.path(), "user.name", "Vercel Bot");
    run_repository_git_config(temp_dir.path(), "user.email", "vercel-bot@example.com");

    let baseline = Some(("Warp".to_string(), "agent@warp.dev".to_string()));
    assert!(repository_identity_changed_since(temp_dir.path(), baseline));
    Ok(())
}

#[test]
fn repository_identity_is_changed_when_baseline_is_none_but_the_repo_has_one() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    init_repo(temp_dir.path());
    run_repository_git_config(temp_dir.path(), "user.name", "Vercel Bot");
    run_repository_git_config(temp_dir.path(), "user.email", "vercel-bot@example.com");

    assert!(repository_identity_changed_since(temp_dir.path(), None));
    Ok(())
}

#[test]
fn configure_repository_git_identity_if_unset_skips_a_repo_the_customer_already_configured()
-> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    init_repo(temp_dir.path());
    run_repository_git_config(temp_dir.path(), "user.name", "Vercel Bot");
    run_repository_git_config(temp_dir.path(), "user.email", "vercel-bot@example.com");

    // The repo's identity already differs from `baseline`, so this must return
    // before ever consulting HOST_IDENTITIES (via recorded_identity_for_host) —
    // exercised here with a host that has no recorded identity, to make sure a
    // changed repo is left alone rather than falling through to some default.
    configure_repository_git_identity_if_unset(
        temp_dir.path(),
        "github.com",
        Some(("Warp".to_string(), "agent@warp.dev".to_string())),
    );

    assert_eq!(
        repository_git_identity(temp_dir.path()),
        Some((
            "Vercel Bot".to_string(),
            "vercel-bot@example.com".to_string()
        ))
    );
    Ok(())
}

#[test]
fn unique_credentials_drop_identical_duplicate_hosts() {
    let unique = unique_credentials_by_host(&[github_credential(), github_credential()]).unwrap();

    assert_eq!(unique.len(), 1);
    assert_eq!(unique[0].host, "github.com");
    assert_eq!(unique[0].token, "github-token");
}

#[test]
fn unique_credentials_reject_conflicting_duplicate_hosts() {
    let mut conflicting = github_credential();
    conflicting.token = "other-github-token".to_string();

    let error = unique_credentials_by_host(&[github_credential(), conflicting]).unwrap_err();
    assert!(error.to_string().contains("github.com"));
}

#[test]
fn bootstrap_rejects_a_one_host_failure() {
    let error = credentials_for_bootstrap(TaskGitCredentialsResponse {
        removed_hosts: Vec::new(),
        credentials: vec![github_credential()],
        failed_hosts: vec!["gitlab.com".to_string()],
    })
    .unwrap_err();

    assert!(error.to_string().contains("gitlab.com"));
    assert!(error.to_string().contains("all-or-nothing"));
}

#[test]
fn bootstrap_accepts_complete_multi_host_credentials() {
    let credentials = credentials_for_bootstrap(TaskGitCredentialsResponse {
        removed_hosts: Vec::new(),
        credentials: vec![github_credential(), gitlab_credential()],
        failed_hosts: vec![],
    })
    .unwrap();

    assert_eq!(credentials.len(), 2);
}

#[test]
fn write_glab_config_uses_glab_cli_filename() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let glab_config_dir = temp_dir.path().join(".config").join("glab-cli");

    write_glab_config(
        &[GitCredential {
            code_forge: None,
            token: "gitlab-token".to_string(),
            username: Some("oauth2".to_string()),
            email: Some("user@example.com".to_string()),
            host: "gitlab.com".to_string(),
            refresh_after: None,
        }],
        temp_dir.path(),
    )?;

    let config_path = glab_config_dir.join(GLAB_CONFIG_FILENAME);
    assert!(config_path.exists());
    assert!(
        !glab_config_dir
            .join(format!("{GLAB_CONFIG_FILENAME}.tmp"))
            .exists()
    );

    let config = std::fs::read_to_string(config_path)?;
    assert!(config.contains("hosts:"));
    assert!(config.contains("gitlab.com:"));
    assert!(config.contains("token: gitlab-token"));
    assert!(config.contains("git_protocol: https"));
    assert!(config.contains("api_protocol: https"));

    Ok(())
}

#[test]
fn write_glab_config_excludes_github_credentials() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let glab_config_dir = temp_dir.path().join(".config").join("glab-cli");

    write_glab_config(
        &[
            GitCredential {
                code_forge: None,
                token: "github-token".to_string(),
                username: Some("octocat".to_string()),
                email: None,
                host: "github.com".to_string(),
                refresh_after: None,
            },
            GitCredential {
                code_forge: None,
                token: "gitlab-token".to_string(),
                username: Some("oauth2".to_string()),
                email: None,
                host: "gitlab.com".to_string(),
                refresh_after: None,
            },
        ],
        temp_dir.path(),
    )?;

    let config = std::fs::read_to_string(glab_config_dir.join(GLAB_CONFIG_FILENAME))?;
    assert!(config.contains("gitlab.com:"));
    assert!(!config.contains("github.com:"));
    assert!(!config.contains("github-token"));

    Ok(())
}

#[test]
fn write_glab_config_skips_github_only_credentials() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;

    write_glab_config(
        &[GitCredential {
            code_forge: None,
            token: "github-token".to_string(),
            username: Some("octocat".to_string()),
            email: None,
            host: "github.com".to_string(),
            refresh_after: None,
        }],
        temp_dir.path(),
    )?;

    assert!(!temp_dir.path().join(".config").join("glab-cli").exists());

    Ok(())
}

#[test]
fn refreshed_credentials_return_err_when_the_local_write_fails() {
    let mut conflicting = github_credential();
    conflicting.token = "other-github-token".to_string();

    let error = apply_refreshed_credentials(TaskGitCredentialsResponse {
        removed_hosts: Vec::new(),
        credentials: vec![github_credential(), conflicting],
        failed_hosts: vec![],
    })
    .unwrap_err();

    let message = format!("{error:#}");
    assert!(message.contains("Failed to write refreshed git credentials"));
    assert!(message.contains("github.com"));
}

#[test]
fn git_home_dir_resolves_from_the_environment_in_git_order() -> Result<()> {
    let existing_home = tempfile::tempdir()?;
    let existing_home_path = existing_home.path().to_string_lossy().into_owned();
    let missing_home_path = existing_home
        .path()
        .join("does-not-exist")
        .to_string_lossy()
        .into_owned();
    // Splits a path into the non-empty drive and path halves whose concatenation is the original.
    let split_drive = |path: &str| {
        let (drive, rest) = path.split_at(1);
        (drive.to_string(), rest.to_string())
    };
    let (existing_drive, existing_rest) = split_drive(&existing_home_path);
    let (missing_drive, missing_rest) = split_drive(&missing_home_path);

    struct Case {
        name: &'static str,
        env: Vec<(&'static str, String)>,
        expected: Option<String>,
    }
    let cases = [
        Case {
            name: "HOME wins over every other variable",
            env: vec![
                ("HOME", "/from/home".to_string()),
                ("HOMEDRIVE", existing_drive.clone()),
                ("HOMEPATH", existing_rest.clone()),
                ("USERPROFILE", "/from/userprofile".to_string()),
            ],
            expected: Some("/from/home".to_string()),
        },
        Case {
            name: "an empty HOME is treated as unset",
            env: vec![
                ("HOME", String::new()),
                ("USERPROFILE", "/from/userprofile".to_string()),
            ],
            expected: Some("/from/userprofile".to_string()),
        },
        Case {
            name: "HOMEDRIVE and HOMEPATH win over USERPROFILE when the directory exists",
            env: vec![
                ("HOMEDRIVE", existing_drive),
                ("HOMEPATH", existing_rest),
                ("USERPROFILE", "/from/userprofile".to_string()),
            ],
            expected: Some(existing_home_path.clone()),
        },
        Case {
            name: "a missing HOMEDRIVE and HOMEPATH directory falls back to USERPROFILE",
            env: vec![
                ("HOMEDRIVE", missing_drive),
                ("HOMEPATH", missing_rest),
                ("USERPROFILE", "/from/userprofile".to_string()),
            ],
            expected: Some("/from/userprofile".to_string()),
        },
        Case {
            name: "nothing set resolves to nothing",
            env: vec![],
            expected: None,
        },
    ];

    for case in cases {
        let resolved = git_home_dir(|key| {
            case.env
                .iter()
                .find(|(name, _)| *name == key)
                .map(|(_, value)| OsString::from(value))
        });
        assert_eq!(resolved, case.expected.map(PathBuf::from), "{}", case.name);
    }
    Ok(())
}

fn refresh_cycle_start() -> DateTime<Utc> {
    DateTime::from_timestamp(1_800_000_000, 0).expect("a valid timestamp")
}

#[test]
fn partial_refresh_updates_the_deadline_for_a_replaced_credential() -> Result<()> {
    with_assignment_git_home(
        "partial_refresh_updates_the_deadline_for_a_replaced_credential",
        |_| {
            let start = refresh_cycle_start();
            configure_git_credentials(&[GitCredential {
                refresh_after: Some(start),
                ..github_credential()
            }])?;

            assert!(!apply_refreshed_credentials(TaskGitCredentialsResponse {
                credentials: vec![GitCredential {
                    token: "replacement".into(),
                    refresh_after: Some(start + Duration::from_secs(20 * 60)),
                    ..github_credential()
                }],
                failed_hosts: vec![GLAB_HOST.into()],
                removed_hosts: Vec::new(),
            })?);

            assert_eq!(
                next_refresh_deadline(start, recorded_refresh_after(), true),
                start + Duration::from_secs(1205)
            );
            Ok(())
        },
    )
}

#[test]
fn partial_refresh_preserves_the_deadline_for_a_failed_host() -> Result<()> {
    with_assignment_git_home(
        "partial_refresh_preserves_the_deadline_for_a_failed_host",
        |_| {
            let start = refresh_cycle_start();
            let refresh_after = start + Duration::from_secs(20 * 60);
            configure_git_credentials(&[GitCredential {
                refresh_after: Some(refresh_after),
                ..github_credential()
            }])?;

            assert!(!apply_refreshed_credentials(TaskGitCredentialsResponse {
                credentials: vec![gitlab_credential()],
                failed_hosts: vec![GITHUB_HOST.into()],
                removed_hosts: Vec::new(),
            })?);

            assert_eq!(recorded_refresh_after(), Some(refresh_after));
            Ok(())
        },
    )
}

#[test]
fn refresh_deadline_uses_the_fixed_interval_without_a_refresh_time() {
    let start = refresh_cycle_start();

    assert_eq!(
        next_refresh_deadline(start, None, false),
        start + GIT_CREDENTIALS_REFRESH_INTERVAL
    );
}

#[test]
fn refresh_deadline_follows_a_refresh_time_inside_the_interval() {
    let start = refresh_cycle_start();
    let refresh_after = start + Duration::from_secs(20 * 60);

    assert_eq!(
        next_refresh_deadline(start, Some(refresh_after), false),
        refresh_after + REFRESH_AFTER_MARGIN
    );
}

#[test]
fn refresh_deadline_never_exceeds_the_fixed_interval() {
    let start = refresh_cycle_start();
    let latest = start + GIT_CREDENTIALS_REFRESH_INTERVAL;

    for refresh_after in [
        latest - Duration::from_secs(1),
        latest,
        start + Duration::from_secs(8 * 60 * 60),
        DateTime::<Utc>::MAX_UTC,
    ] {
        assert_eq!(
            next_refresh_deadline(start, Some(refresh_after), false),
            latest,
            "{refresh_after}"
        );
    }
}

#[test]
fn refresh_deadline_waits_the_minimum_interval_for_a_due_refresh_time() {
    let start = refresh_cycle_start();

    for refresh_after in [
        start - Duration::from_secs(10 * 60),
        start,
        start + Duration::from_secs(30),
    ] {
        assert_eq!(
            next_refresh_deadline(start, Some(refresh_after), false),
            start + MIN_REFRESH_INTERVAL,
            "{refresh_after}"
        );
    }
}

#[test]
fn refresh_deadline_can_ignore_a_due_refresh_time_but_not_an_upcoming_one() {
    let start = refresh_cycle_start();
    let upcoming = start + Duration::from_secs(20 * 60);

    assert_eq!(
        next_refresh_deadline(start, Some(start - Duration::from_secs(1)), true),
        start + GIT_CREDENTIALS_REFRESH_INTERVAL
    );
    assert_eq!(
        next_refresh_deadline(start, Some(upcoming), true),
        upcoming + REFRESH_AFTER_MARGIN
    );
}
