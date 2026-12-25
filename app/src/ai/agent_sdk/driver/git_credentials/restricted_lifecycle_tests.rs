use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use chrono::{TimeDelta, Utc};
use cloud_object_models::{MCPServer, TransportType};
use command::blocking::Command;
use futures::FutureExt as _;
use futures::executor::block_on;
use futures::future::{self, Either};
use instant::Instant;
use warp_cli::agent::{Harness, HarnessTransport};
use warp_graphql::ai::PlatformErrorCode;
use warp_graphql::platform_error::PlatformErrorInfo;
use warp_graphql::queries::task_restricted_git_credentials::{
    GitHubCredentialMode, RestrictedTaskGitCredential, RestrictedTaskGitCredentialsOutput,
};

use super::restricted::*;
use crate::ai::agent_sdk::driver::{AgentDriverError, AgentDriverOptions, split_run_options};
use crate::ai::agent_sdk::standby::{StandbyClock, renew_standby_credentials};
use crate::ai::mcp::{MCPServerExt as _, TemplatableMCPServerManager};
use crate::server::server_api::ai::TaskGitCredentialsError;
use crate::server::server_api::prewarmed_sandbox::{
    PrewarmedSandboxClient, PrewarmedSandboxConfiguration, PrewarmedSandboxControlStream,
    PrewarmedSandboxPreparation, PrewarmedSandboxState,
};

fn with_home(
    test_name: &str,
    env: &[(&str, &str)],
    test: impl FnOnce(&Path) -> Result<()>,
) -> Result<()> {
    if let Some(home) = std::env::var_os("WARP_TEST_RESTRICTED_LIFECYCLE_HOME") {
        return test(Path::new(&home));
    }
    let home = tempfile::tempdir()?;
    let mut command = Command::new(std::env::current_exe()?);
    #[cfg(windows)]
    command.creation_flags(0);
    command
        .args([
            "--exact",
            &format!(
                "ai::agent_sdk::driver::git_credentials::restricted_lifecycle_tests::{test_name}"
            ),
            "--nocapture",
        ])
        .current_dir(home.path())
        .env("WARP_TEST_RESTRICTED_LIFECYCLE_HOME", home.path())
        .env("HOME", home.path())
        .env("GH_CONFIG_DIR", home.path().join("gh"))
        .env("XDG_CONFIG_HOME", home.path().join(".config"))
        .env("GIT_CONFIG_GLOBAL", home.path().join(".gitconfig"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("WARP_GITHUB_CREDENTIAL_MODE");
    for name in [
        "GH_TOKEN",
        "GITHUB_TOKEN",
        "GITHUB_ACCESS_TOKEN",
        "GITHUB_PERSONAL_ACCESS_TOKEN",
        "GH_ENTERPRISE_TOKEN",
        "GITHUB_ENTERPRISE_TOKEN",
    ] {
        command.env_remove(name);
    }
    command.envs(env.iter().copied());
    let output = command.output()?;
    assert!(
        output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

fn response() -> RestrictedTaskGitCredentialsOutput {
    RestrictedTaskGitCredentialsOutput {
        github_credential_mode: GitHubCredentialMode::RestrictedInstallation,
        failed_hosts: Vec::new(),
        credentials: vec![RestrictedTaskGitCredential {
            host: "github.com".into(),
            token: "installation-test-token".into(),
            username: Some("test-bot[bot]".into()),
            email: Some("test-bot@users.noreply.github.com".into()),
            expires_at: Some((Utc::now() + TimeDelta::hours(1)).into()),
            repository_scope: Some("example/repo".into()),
        }],
    }
}

#[test]
fn initial_mcp_process_environment_uses_active_standby_credentials() -> Result<()> {
    with_home(
        "initial_mcp_process_environment_uses_active_standby_credentials",
        &[],
        |_| {
            let owner = ManagedStoreOwner::Standby {
                sandbox_id: "sandbox".into(),
                generation: "generation".into(),
            };
            let directory =
                warp_agent_sdk_env::git_credentials::restricted::test_prepare_store(&owner)?;
            let mut server = MCPServer::from_user_json(r#"{"local":{"command":"test-mcp","env":{"GH_TOKEN":"configured-test-token","GH_CONFIG_DIR":"/unmanaged","GIT_DIR":"/unmanaged","PATH":"/setup/bin","CUSTOM":"keep"}}}"#)?.pop().unwrap();
            TemplatableMCPServerManager::default()
                .apply_runtime_environment(&mut server.transport_type)?;
            let TransportType::CLIServer(server) = server.transport_type else {
                panic!("stdio expected")
            };
            let environment = server
                .static_env_vars
                .iter()
                .map(|entry| (entry.name.as_str(), entry.value.as_str()))
                .collect::<HashMap<_, _>>();
            assert_eq!(environment["GH_TOKEN"], "");
            assert_eq!(
                Path::new(environment["GH_CONFIG_DIR"]),
                directory.join("gh")
            );
            assert!(!environment.contains_key("GIT_DIR"));
            assert_eq!(environment["PATH"], "/setup/bin");
            assert_eq!(environment["CUSTOM"], "keep");
            Ok(())
        },
    )
}

struct RenewalClient {
    started: (async_channel::Sender<()>, async_channel::Receiver<()>),
    requests: AtomicUsize,
    cancelled: Arc<AtomicBool>,
    pending: bool,
    renew: bool,
}

struct RecordCancellation(Arc<AtomicBool>);

impl Drop for RecordCancellation {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[async_trait]
impl PrewarmedSandboxClient for RenewalClient {
    async fn fetch_configuration(
        &self,
        sandbox_id: &str,
        supports_deferred_repositories: bool,
    ) -> Result<PrewarmedSandboxConfiguration> {
        assert_eq!(sandbox_id, "sandbox");
        assert!(supports_deferred_repositories);
        self.requests.fetch_add(1, Ordering::SeqCst);
        self.started.0.send(()).await?;
        if self.pending {
            let _cancelled = RecordCancellation(self.cancelled.clone());
            return future::pending().await;
        }
        if self.renew {
            let mut credentials = response().credentials;
            credentials[0].token = "renewed-standby-token".into();
            credentials[0].expires_at = Some((Utc::now() + TimeDelta::hours(2)).into());
            return Ok(PrewarmedSandboxConfiguration {
                standby_renewal: false,
                assignment_margin: Duration::from_secs(300),
                runner_preparation: false,
                sandbox_id: "sandbox".into(),
                generation: "renewed".into(),
                github_credential_mode: GitHubCredentialMode::RestrictedInstallation,
                git_credentials: credentials,
                expires_at: Utc::now() + TimeDelta::hours(3),
                environment_variables: HashMap::new(),
                managed_secrets: HashMap::new(),
                preparation: PrewarmedSandboxPreparation {
                    harness: "warp".into(),
                    repositories: Vec::new(),
                    deferred_repositories: Vec::new(),
                    setup_commands: Vec::new(),
                    mcp_servers: serde_json::Map::new(),
                    skills: Vec::new(),
                    factory_skill_dirs: Vec::new(),
                    computer_use_enabled: false,
                    providers: None,
                },
            });
        }
        let mut info = PlatformErrorInfo::new(PlatformErrorCode::OperationNotSupported, false);
        info.http_status = Some(410);
        info.metadata
            .insert("reason".into(), "prewarmed_sandbox_unavailable".into());
        Err(TaskGitCredentialsError::Platform {
            message: "unavailable".into(),
            detail: None,
            info: Box::new(info),
        }
        .into())
    }

    async fn report_status(
        &self,
        sandbox_id: &str,
        generation: &str,
        state: PrewarmedSandboxState,
    ) -> Result<()> {
        panic!("unexpected status {sandbox_id} {generation} {state:?}")
    }

    async fn connect_control_stream(
        &self,
        sandbox_id: &str,
        generation: &str,
    ) -> Result<PrewarmedSandboxControlStream> {
        panic!("unexpected control {sandbox_id} {generation}")
    }
}

#[test]
fn actual_standby_renewal_clears_gone_and_cancels_inflight_fetch_before_task_owner() -> Result<()> {
    with_home(
        "actual_standby_renewal_clears_gone_and_cancels_inflight_fetch_before_task_owner",
        &[],
        |_| {
            for (generation, pending, renew) in [
                ("gone", false, false),
                ("pending", true, false),
                ("renewed", false, true),
            ] {
                let owner = ManagedStoreOwner::Standby {
                    sandbox_id: "sandbox".into(),
                    generation: generation.into(),
                };
                let directory =
                    warp_agent_sdk_env::git_credentials::restricted::test_prepare_store(&owner)?;
                warp_agent_sdk_env::git_credentials::restricted::test_apply_credentials(
                    &owner,
                    response(),
                )?;
                let renewed_after = Instant::now() + Duration::from_secs(7100);
                warp_agent_sdk_env::git_credentials::restricted::test_set_refresh_now(&owner)?;
                let client = RenewalClient {
                    started: async_channel::unbounded(),
                    requests: AtomicUsize::new(0),
                    cancelled: Arc::new(AtomicBool::new(false)),
                    pending,
                    renew,
                };
                let clock = StandbyClock::default();
                block_on(async {
                    let renewal = renew_standby_credentials(
                        &client,
                        &owner,
                        Utc::now() + TimeDelta::hours(2),
                        true,
                        &clock,
                    )
                    .boxed();
                    match future::select(renewal, client.started.1.recv().boxed()).await {
                        Either::Left((result, _)) => {
                            panic!("renewal must remain pending: {result:?}")
                        }
                        Either::Right((started, renewal)) => {
                            started.unwrap();
                            assert_eq!(
                                fs::read_to_string(directory.join("credentials"))
                                    .unwrap()
                                    .is_empty(),
                                !pending && !renew
                            );
                            if renew {
                                assert!(
                                    fs::read_to_string(directory.join("credentials"))
                                        .unwrap()
                                        .contains("renewed-standby-token")
                                );
                                assert!(
                                    warp_agent_sdk_env::git_credentials::restricted::test_store_expires_at(&owner)
                                        .unwrap()
                                        .unwrap()
                                        > renewed_after
                                );
                            }
                            drop(renewal);
                        }
                    }
                });
                assert_eq!(client.requests.load(Ordering::SeqCst), 1);
                assert_eq!(client.cancelled.load(Ordering::SeqCst), pending);
                close_restricted_credentials(&owner)?;
                let task = ManagedStoreOwner::Task(format!("task-{generation}"));
                let task_directory =
                    warp_agent_sdk_env::git_credentials::restricted::test_prepare_store(&task)?;
                warp_agent_sdk_env::git_credentials::restricted::test_apply_credentials(
                    &task,
                    response(),
                )?;
                assert!(apply_standby_refresh(&owner, response().credentials).is_err());
                assert!(!fs::read_to_string(task_directory.join("credentials"))?.is_empty());
                close_restricted_credentials(&task)?;
            }
            Ok(())
        },
    )
}
#[test]
fn third_party_run_options_preserve_restricted_github_environment() -> Result<()> {
    with_home(
        "third_party_run_options_preserve_restricted_github_environment",
        &[("WARP_GITHUB_CREDENTIAL_MODE", "restricted_installation")],
        |home| {
            for harness in [
                Harness::Claude,
                Harness::Codex,
                Harness::Gemini,
                Harness::Pi,
                Harness::OpenCode,
            ] {
                for transport in [HarnessTransport::Pty, HarnessTransport::Acp] {
                    let (_, config) = split_run_options(AgentDriverOptions {
                        working_dir: home.to_path_buf(),
                        github_credential_mode: GitHubCredentialMode::RestrictedInstallation,
                        task_id: Some("550e8400-e29b-41d4-a716-446655440000".parse().unwrap()),
                        selected_harness: harness,
                        harness_transport: transport,
                        environment_variables: HashMap::from([
                            ("GH_TOKEN".to_owned(), "task-provided-test-token".to_owned()),
                            ("RUN_SETTING".to_owned(), "keep".to_owned()),
                        ]),
                        ..Default::default()
                    })
                    .unwrap();

                    assert_eq!(config.resolved_env_vars[OsStr::new("GH_TOKEN")], "");
                    assert_eq!(config.resolved_env_vars[OsStr::new("GITHUB_TOKEN")], "");
                    assert_eq!(config.resolved_env_vars[OsStr::new("RUN_SETTING")], "keep");
                    assert_eq!(
                        config.resolved_env_vars[OsStr::new("WARP_GITHUB_CREDENTIAL_MODE")],
                        "restricted_installation"
                    );
                    assert_eq!(
                        config.resolved_env_vars[OsStr::new("GH_CONFIG_DIR")],
                        home.join(".warp")
                            .join("github-git")
                            .join("550e8400-e29b-41d4-a716-446655440000")
                            .join("gh")
                            .into_os_string()
                    );
                }
            }
            Ok(())
        },
    )
}

#[test]
fn third_party_run_options_reject_git_configuration_overrides() -> Result<()> {
    with_home(
        "third_party_run_options_reject_git_configuration_overrides",
        &[("WARP_GITHUB_CREDENTIAL_MODE", "restricted_installation")],
        |home| {
            let result = split_run_options(AgentDriverOptions {
                working_dir: home.to_path_buf(),
                github_credential_mode: GitHubCredentialMode::RestrictedInstallation,
                task_id: Some("550e8400-e29b-41d4-a716-446655440000".parse().unwrap()),
                selected_harness: Harness::Claude,
                environment_variables: HashMap::from([(
                    "GIT_CONFIG_COUNT".to_owned(),
                    "1".to_owned(),
                )]),
                ..Default::default()
            });
            assert!(matches!(
                result,
                Err(AgentDriverError::ConfigBuildFailed(_))
            ));
            Ok(())
        },
    )
}
#[test]
fn explicit_driver_mode_cannot_be_overridden_by_task_environment() -> Result<()> {
    with_home(
        "explicit_driver_mode_cannot_be_overridden_by_task_environment",
        &[],
        |home| {
            let (_, config) = split_run_options(AgentDriverOptions {
                working_dir: home.into(),
                github_credential_mode: GitHubCredentialMode::RestrictedInstallation,
                credential_store_owner: Some(ManagedStoreOwner::Standby {
                    sandbox_id: "sandbox".into(),
                    generation: "generation".into(),
                }),
                environment_variables: HashMap::from([(
                    "WARP_GITHUB_CREDENTIAL_MODE".into(),
                    "legacy".into(),
                )]),
                ..Default::default()
            })?;
            assert_eq!(
                config.github_credential_mode,
                GitHubCredentialMode::RestrictedInstallation
            );
            assert_eq!(
                config.resolved_env_vars[OsStr::new("WARP_GITHUB_CREDENTIAL_MODE")],
                "restricted_installation"
            );
            assert!(config.task_id.is_none());
            Ok(())
        },
    )
}
