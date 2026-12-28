use std::borrow::Cow;
use std::fs;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use chrono::Utc;
use clap::Parser;
use cloud_object_models::{AgentConfigSnapshot, AmbientAgentEnvironment, CodeForge, SourceRepo};
use cloud_objects::ids::ServerId;
use command::blocking::Command as ProcessCommand;
use futures::FutureExt;
use http::StatusCode;
use mockito::{Matcher, Server};
use serde_json::json;
use warp_cli::agent::{
    AgentCommand, Harness, HarnessTransport, OutputFormat, RepositoryForge, RepositoryHeadRef,
    RepositoryPreparationOverride, RunAgentArgs,
};
use warp_cli::artifact::{
    ArtifactCommand, DownloadArtifactArgs, GetArtifactArgs, UploadArtifactArgs,
};
use warp_cli::mcp::MCPSpec;
use warp_cli::task::{MessageCommand, MessageSendArgs, MessageWatchArgs, TaskCommand};
use warp_cli::{Args, CliCommand, Command, GlobalOptions};
use warp_core::channel::IapConfig;
use warp_core::telemetry::TelemetryEvent;
use warp_features::FeatureFlag;
use warp_graphql::ai::AgentTaskState;
use warp_graphql::client::GraphQLError;
use warp_server_auth::auth_state::AuthStateProvider;
use warp_server_auth::user::{PrincipalType, User};
use warp_server_client::iap::{IapManager, IapManagerEvent, IapState};
use warpui::{App, SingletonEntity, WindowId};

use super::driver::agent_setup::configured_skills::selected_execution_skills;
use super::{
    AgentDriverRunner, CommandAuthentication, command_authentication, command_requires_auth,
    command_requires_iap_access, command_to_telemetry_event, execute_after_iap_access,
    launch_command, reconcile_task_harness, resolve_agent_driver_team_scope,
};
use crate::ai::agent_sdk::driver::environment::WorkspaceConfiguration;
use crate::ai::agent_sdk::driver::harness::HarnessKind;
use crate::ai::agent_sdk::driver::{AgentDriverError, AgentDriverOptions, AgentRunPrompt, Task};
use crate::ai::ambient_agents::task::{
    AmbientAgentTask, AmbientAgentTaskState, TaskAttachment, TaskScope,
};
use crate::ai::skills::ResolvedSkill;
use crate::network::NetworkStatus;
use crate::root_view::NewWorkspaceSource;
use crate::server::server_api::ServerApiProvider;
use crate::server::server_api::ai::{AIClient, MockAIClient};
use crate::server::server_api::managed_secrets::AppManagedSecretManager;
use crate::server::server_api::team::MockTeamClient;
use crate::server::server_api::workspace::MockWorkspaceClient;
use crate::settings::PrivacySettings;
use crate::workspaces::team::{Team, TeamVisibility};
use crate::workspaces::team_tester::TeamTesterStatus;
use crate::workspaces::update_manager::TeamUpdateManager;
#[cfg(not(target_family = "wasm"))]
use crate::workspaces::update_manager::WorkspaceMetadataRetryPolicy;
use crate::workspaces::user_workspaces::{
    HeadlessTeamScope, TeamScope, UserWorkspaces, WorkspacesMetadataResponse,
    WorkspacesMetadataWithPricing,
};
use crate::workspaces::workspace::{ChargeUnit, UserTier, Workspace, WorkspaceUid};

const TASK_ID: &str = "00000000-0000-0000-0000-000000000001";

#[test]
fn git_identity_bootstrap_covers_empty_credentials_and_skipped_authentication() {
    for scenario in ["empty", "refresh-disabled", "no-workload-token"] {
        let home = tempfile::tempdir().unwrap();
        let mut command = ProcessCommand::new(std::env::current_exe().unwrap());
        #[cfg(windows)]
        command.creation_flags(0);
        let output = command
            .args([
                "--exact",
                "ai::agent_sdk::tests::git_identity_bootstrap_subprocess",
                "--nocapture",
            ])
            .current_dir(home.path())
            .env("WARP_TEST_GIT_IDENTITY_BOOTSTRAP", scenario)
            .env("HOME", home.path())
            .env("XDG_CONFIG_HOME", home.path().join(".config"))
            .env("GIT_CONFIG_GLOBAL", home.path().join(".gitconfig"))
            .env("WARP_GITHUB_CREDENTIAL_MODE", "legacy")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("WARP_ISOLATION_PLATFORM", "docker")
            .env(
                "WARP_WORKLOAD_TOKEN",
                if scenario == "no-workload-token" {
                    ""
                } else {
                    "test-workload-token"
                },
            )
            .env_remove("GIT_CONFIG_COUNT")
            .env_remove("GIT_CONFIG_PARAMETERS")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{scenario}: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn git_identity_bootstrap_subprocess() {
    let Ok(scenario) = std::env::var("WARP_TEST_GIT_IDENTITY_BOOTSTRAP") else {
        return;
    };
    let mut server = warp_core::channel::ChannelState::mock_server();
    let credentials = server
        .mock("POST", "/graphql/v2")
        .match_query(Matcher::UrlEncoded(
            "op".into(),
            "TaskGitCredentialsWithRefreshAfter".into(),
        ))
        .with_status(200)
        .with_body(
            json!({"data": {"taskGitCredentials": {
                "__typename": "TaskGitCredentialsOutput", "credentials": [], "failedHosts": []
            }}})
            .to_string(),
        )
        .expect(usize::from(scenario == "empty"))
        .create();
    App::test((), |mut app| async move {
        let _refresh =
            FeatureFlag::GitCredentialRefresh.override_enabled(scenario != "refresh-disabled");
        app.add_singleton_model(|_| ServerApiProvider::new_for_test());
        let runner = app.add_singleton_model(|_| AgentDriverRunner);
        let foreground = runner.update(&mut app, |_, ctx| ctx.spawner());
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let _enter = runtime.enter();

        AgentDriverRunner::bootstrap_git_credentials_for_task(
            &foreground,
            TASK_ID,
            false,
            false,
            super::GitHubCredentialMode::Legacy,
        )
        .await
        .unwrap();

        assert_eq!(
            super::driver::git_credentials::global_git_identity(),
            Some(("Warp".into(), "agent@warp.dev".into()))
        );
    });
    credentials.assert();
}

#[test]
fn paired_execution_launch_keeps_inventory_separate_from_eager_membership() {
    let sha = "0123456789abcdef0123456789abcdef01234567";
    App::test((), |mut app| async move {
        let root = tempfile::TempDir::new().unwrap();
        let args =
            parse_run_agent_args(&["agent", "run", "--task-id", TASK_ID, "--execution-id", "42"]);
        let eager_repository = json!([{
            "forge": "GITHUB", "owner": "acme", "name": "api",
            "ref": {"type": "BRANCH", "value": "feature"},
            "cloneFrom": null, "preserveOrigin": true, "expectedSha": null,
        }]);
        for (supports_deferred_repositories, eager, deferred_forge) in [
            (true, json!([]), "GITLAB"),
            (true, eager_repository.clone(), "GITLAB"),
            (false, eager_repository, "UNSUPPORTED_FORGE"),
        ] {
            let expected_eager_count = eager.as_array().unwrap().len();
            let config = serde_json::from_value(json!({
                "taskId": TASK_ID, "executionId": "42", "harness": "OZ",
                "conversationId": null, "parentRunId": null, "teamId": null, "modelId": null,
                "reasoningLevel": null, "profileId": null, "computerUseModelId": null,
                "inferenceProviders": null, "providers": null,
                "idleOnCompleteSeconds": 120, "idleOnFailSeconds": 60,
                "mcpServersJson": "{}", "skills": [], "factorySkillDirs": [".agents/skills"],
                "factoryBranch": null, "computerUseEnabled": false, "repositories": eager,
                "deferredRepositories": [{
                    "forge": deferred_forge, "owner": "platform/backend", "name": "api",
                    "ref": {"type": "BRANCH", "value": "benchmark-base"},
                    "cloneFrom": {"codeForge": "GITHUB", "owner": "benchmarks", "repo": "frozen-api"},
                    "expectedSha": sha, "preserveOrigin": true,
                }],
                "setupCommands": ["prepare-workspace"], "sessionSharingAcls": [],
                "skipInitialTurn": true, "snapshotDisabled": true, "agentHookSources": [],
            }))
            .unwrap();
            let (options, _, _, _) = app.update(|ctx| {
                super::build_execution_task_and_options(
                    Some(&args),
                    args.harness_transport.unwrap_or_default(),
                    config,
                    super::RepositoryContract {
                        supports_deferred_repositories,
                        use_factory_repositories: false,
                    },
                    root.path().to_path_buf(),
                    None,
                    Vec::new(),
                    ctx,
                )
                .unwrap()
            });
            assert_eq!(options.workspace.source_repos.len(), expected_eager_count);
            assert!(!options.use_factory_repositories);
            if expected_eager_count != 0 {
                assert_eq!(
                    options.workspace.source_repos,
                    vec![SourceRepo::new(
                        CodeForge::GitHub,
                        "acme".into(),
                        "api".into(),
                    )]
                );
            }
            if supports_deferred_repositories {
                let deferred = &options.workspace.deferred_repos[0];
                assert_eq!(deferred.expected_sha.as_deref(), Some(sha));
                assert_eq!(
                    deferred.checkout,
                    Some(RepositoryHeadRef::Branch("benchmark-base".into()))
                );
                assert_eq!(
                    deferred.clone_from,
                    Some(SourceRepo::new(
                        CodeForge::GitHub,
                        "benchmarks".into(),
                        "frozen-api".into(),
                    ))
                );
                assert!(deferred.preserve_origin);
                assert_eq!(
                    options
                        .workspace
                        .deferred_repos
                        .iter()
                        .map(|repo| repo.source.clone())
                        .collect::<Vec<_>>(),
                    vec![SourceRepo::new(
                        CodeForge::GitLab,
                        "platform/backend".into(),
                        "api".into(),
                    )]
                );
            } else {
                assert!(options.workspace.deferred_repos.is_empty());
            }
            assert_eq!(options.workspace.setup_commands, ["prepare-workspace"]);
            assert_eq!(
                options.workspace.factory_skill_dirs,
                Some(vec![".agents/skills".into()])
            );
            assert_eq!(options.idle_on_complete, Some(Duration::from_secs(120)));
            assert_eq!(options.idle_on_fail, Some(Duration::from_secs(60)));
            assert!(options.skip_initial_turn);
            assert_eq!(options.snapshot_disabled, Some(true));
        }
    });
}

#[test]
fn factory_repositories_need_a_task_support_and_a_factory_id() {
    let task_id = || TASK_ID.parse().ok();
    assert!(super::factory_repository_contract(
        task_id(),
        true,
        Some("factory")
    ));
    assert!(!super::factory_repository_contract(
        task_id(),
        true,
        Some("")
    ));
    assert!(!super::factory_repository_contract(
        task_id(),
        true,
        None::<&str>
    ));
    assert!(!super::factory_repository_contract(
        task_id(),
        false,
        Some("factory")
    ));
    assert!(!super::factory_repository_contract(
        None,
        true,
        Some("factory")
    ));
}

#[test]
fn paired_execution_rejects_a_different_task_or_execution() {
    App::test((), |mut app| async move {
        let root = tempfile::TempDir::new().unwrap();
        let args =
            parse_run_agent_args(&["agent", "run", "--task-id", TASK_ID, "--execution-id", "42"]);
        for (task_id, execution_id) in [
            ("00000000-0000-0000-0000-000000000002", "42"),
            (TASK_ID, "43"),
        ] {
            let config = serde_json::from_value(json!({
                "taskId": task_id, "executionId": execution_id, "harness": "OZ",
                "conversationId": null, "parentRunId": null, "teamId": null, "modelId": null,
                "reasoningLevel": null, "profileId": null, "computerUseModelId": null,
                "inferenceProviders": null, "providers": null,
                "idleOnCompleteSeconds": null, "idleOnFailSeconds": null,
                "mcpServersJson": "{}", "skills": [], "factorySkillDirs": [],
                "factoryBranch": null, "computerUseEnabled": false, "repositories": [],
                "deferredRepositories": [],
                "setupCommands": [], "sessionSharingAcls": [],
                "skipInitialTurn": false, "snapshotDisabled": false, "agentHookSources": [],
            }))
            .unwrap();
            let result = app.update(|ctx| {
                super::build_execution_task_and_options(
                    Some(&args),
                    args.harness_transport.unwrap_or_default(),
                    config,
                    super::RepositoryContract {
                        supports_deferred_repositories: true,
                        use_factory_repositories: false,
                    },
                    root.path().to_owned(),
                    None,
                    Vec::new(),
                    ctx,
                )
            });
            assert!(result.is_err());
        }
    });
}

fn execution_config_with_hooks(hooks: serde_json::Value) -> serde_json::Value {
    json!({
        "taskId": TASK_ID, "executionId": "42", "harness": "OZ",
        "conversationId": null, "parentRunId": null, "teamId": null, "modelId": null,
        "reasoningLevel": null, "profileId": null, "computerUseModelId": null,
        "inferenceProviders": null, "providers": null,
        "idleOnCompleteSeconds": null, "idleOnFailSeconds": null,
        "mcpServersJson": "{}", "skills": [], "factorySkillDirs": [], "factoryBranch": null,
        "computerUseEnabled": false, "repositories": [], "deferredRepositories": [],
        "setupCommands": [], "sessionSharingAcls": [],
        "skipInitialTurn": false, "snapshotDisabled": false, "agentHookSources": hooks,
    })
}

fn options_for(app: &mut App, config: serde_json::Value) -> anyhow::Result<AgentDriverOptions> {
    let root = tempfile::TempDir::new().unwrap();
    let args =
        parse_run_agent_args(&["agent", "run", "--task-id", TASK_ID, "--execution-id", "42"]);
    let config = serde_json::from_value(config).unwrap();
    app.update(|ctx| {
        super::build_execution_task_and_options(
            Some(&args),
            args.harness_transport.unwrap_or_default(),
            config,
            super::RepositoryContract {
                supports_deferred_repositories: true,
                use_factory_repositories: false,
            },
            root.path().to_owned(),
            None,
            Vec::new(),
            ctx,
        )
    })
    .map(|(options, ..)| options)
}

/// The execution configuration's hook sources reach the driver in the order the server sent them,
/// with each entry's own settings, and a dispatched run reports itself as an Oz run.
#[test]
fn execution_hook_sources_reach_the_driver_in_order() {
    App::test((), |mut app| async move {
        let options = options_for(
            &mut app,
            execution_config_with_hooks(json!([
                {
                    "format": "CURSOR",
                    "repository": { "forge": "GITHUB", "owner": "acme", "name": "api" },
                    "path": ".cursor",
                    "level": "AGENT",
                    "strict": true,
                    "onAsk": "FAIL_RUN",
                    "allowDeferred": false
                },
                {
                    "format": "CURSOR",
                    "repository": null,
                    "path": "/etc/acme/hooks",
                    "level": "FACTORY",
                    "strict": false,
                    "onAsk": "DENY",
                    "allowDeferred": false
                }
            ])),
        )
        .expect("builds");
        assert_eq!(
            options.hooks.surface,
            crate::ai::blocklist::hooks::RunSurface::Oz
        );
        assert_eq!(
            options.hooks.sources,
            vec![
                super::driver::hooks::ConfiguredHookSource {
                    format: ai::hooks::HookFormat::Cursor,
                    location: super::driver::hooks::ConfiguredHookLocation::Repository {
                        repo: SourceRepo::new(
                            CodeForge::GitHub,
                            "acme".to_owned(),
                            "api".to_owned(),
                        ),
                        path: ".cursor".to_owned(),
                    },
                    kind: ai::hooks::HookSourceKind::FactoryAgent,
                    policy: ai::hooks::HookSourcePolicy {
                        strict: true,
                        on_ask: ai::hooks::HookOnAsk::FailRun,
                    },
                    allow_deferred: false,
                },
                super::driver::hooks::ConfiguredHookSource {
                    format: ai::hooks::HookFormat::Cursor,
                    location: super::driver::hooks::ConfiguredHookLocation::Worker {
                        path: "/etc/acme/hooks".to_owned(),
                    },
                    kind: ai::hooks::HookSourceKind::FactoryWide,
                    policy: ai::hooks::HookSourcePolicy::default(),
                    allow_deferred: false,
                },
            ]
        );
    });
}

/// A value this client does not know fails the run rather than dropping the entry, and the
/// message names the entry counting from 1, as the server does.
#[test]
fn an_unknown_hook_value_fails_the_execution() {
    App::test((), |mut app| async move {
        for (field, value) in [
            ("format", "CLAUDE_CODE"),
            ("level", "TEAM"),
            ("onAsk", "ESCALATE"),
        ] {
            let known = json!({
                "format": "CURSOR",
                "repository": null,
                "path": "/etc/acme/hooks",
                "level": "AGENT",
                "strict": false,
                "onAsk": "DENY",
                "allowDeferred": false
            });
            let mut unknown = known.clone();
            unknown[field] = json!(value);
            let Err(error) = options_for(
                &mut app,
                execution_config_with_hooks(json!([known, unknown])),
            ) else {
                panic!("an unknown {field} must fail the execution");
            };
            let message = format!("{error:#}");
            assert!(
                message.contains("Hook entry 2 ") && message.contains("does not support"),
                "{field}: {message}"
            );
        }
    });
}

#[test]
fn paired_execution_keeps_captured_capability_after_runtime_flag_changes() {
    for scenario in ["eager", "deferred", "empty", "non-factory", "missing"] {
        let home = tempfile::tempdir().unwrap();
        let output = ProcessCommand::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "ai::agent_sdk::tests::deferred_capability_bootstrap_subprocess",
                "--nocapture",
            ])
            .env("WARP_TEST_DEFERRED_CAPABILITY_BOOTSTRAP", scenario)
            .env("HOME", home.path())
            .env("GIT_CONFIG_GLOBAL", home.path().join(".gitconfig"))
            .env("WARP_GITHUB_CREDENTIAL_MODE", "legacy")
            .env(
                "WARP_FACTORY_ID",
                if scenario == "non-factory" {
                    ""
                } else {
                    "factory"
                },
            )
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
}

#[test]
fn deferred_capability_bootstrap_subprocess() {
    let Ok(scenario) = std::env::var("WARP_TEST_DEFERRED_CAPABILITY_BOOTSTRAP") else {
        return;
    };
    let supports_deferred_repositories = scenario != "eager";
    let use_factory_repositories = supports_deferred_repositories && scenario != "non-factory";
    let eager = if supports_deferred_repositories {
        json!([])
    } else {
        json!([{
            "forge": "GITLAB", "owner": "platform/backend", "name": "api",
            "ref": null, "cloneFrom": null, "preserveOrigin": true, "expectedSha": null,
        }])
    };
    let deferred = if scenario == "deferred" {
        json!([{
            "forge": "GITLAB", "owner": "platform/backend", "name": "api",
            "ref": null, "cloneFrom": null, "expectedSha": null, "preserveOrigin": true
        }])
    } else {
        json!([])
    };
    let mut config = json!({
        "taskId": TASK_ID, "executionId": "42", "harness": "OZ",
        "conversationId": null, "parentRunId": null, "teamId": null, "modelId": null,
        "reasoningLevel": null, "profileId": null, "computerUseModelId": null,
        "inferenceProviders": null, "providers": null,
        "idleOnCompleteSeconds": null, "idleOnFailSeconds": null,
        "mcpServersJson": "{}", "skills": [], "factorySkillDirs": [],
        "factoryBranch": null, "computerUseEnabled": false, "repositories": eager,
        "setupCommands": [], "sessionSharingAcls": [],
        "skipInitialTurn": false, "snapshotDisabled": false, "agentHookSources": [],
    });
    if supports_deferred_repositories && scenario != "missing" {
        config["deferredRepositories"] = deferred;
    }
    let mut server = warp_core::channel::ChannelState::mock_server();
    let bootstrap = server
        .mock("POST", "/graphql/v2")
        .match_query(Matcher::UrlEncoded(
            "op".into(),
            "ExecutionBootstrap".into(),
        ))
        .match_body(Matcher::PartialJson(json!({"variables": {
            "executionId": "42",
            "supportsDeferredRepositories": supports_deferred_repositories,
            "secretsInput": {"taskId": TASK_ID, "workloadToken": "test-workload-token"},
            "taskInput": {"taskId": TASK_ID}
        }})))
        .with_status(200)
        .with_body(
            json!({"data": {
                "task": {"__typename": "TaskOutput", "task": {
                    "executionConfig": config, "attachments": []
                }},
                "taskSecrets": {"__typename": "TaskSecretsOutput", "secrets": [], "gateway": null}
            }})
            .to_string(),
        )
        .expect(1)
        .create();
    let mut credentials_input = json!({
        "taskId": TASK_ID, "workloadToken": "test-workload-token",
        "acceptsPartialRefresh": false
    });
    if use_factory_repositories {
        credentials_input["useFactoryRepositories"] = json!(true);
    }
    let credentials = server
        .mock("POST", "/graphql/v2")
        .match_query(Matcher::UrlEncoded(
            "op".into(),
            "TaskGitCredentialsWithRefreshAfter".into(),
        ))
        .match_request(move |request| {
            let body: serde_json::Value = serde_json::from_slice(request.body().unwrap()).unwrap();
            body["variables"]["input"] == credentials_input
        })
        .with_status(200)
        .with_body(
            json!({"data": {"taskGitCredentials": {
                "__typename": "TaskGitCredentialsOutput", "credentials": [], "failedHosts": []
            }}})
            .to_string(),
        )
        .expect(1)
        .create();
    App::test((), |mut app| async move {
        let _refresh = FeatureFlag::GitCredentialRefresh.override_enabled(true);
        let _handoff = FeatureFlag::OzHandoff.override_enabled(false);
        let _capability = FeatureFlag::FactoryDeferredRepositories
            .override_enabled(supports_deferred_repositories);
        let provider = app.add_singleton_model(|_| ServerApiProvider::new_for_test());
        let ai_client = provider.read(&app, |provider, _| provider.get_ai_client());
        let runner = app.add_singleton_model(|_| AgentDriverRunner);
        let foreground = runner.update(&mut app, |_, ctx| ctx.spawner());
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let _enter = runtime.enter();
        let data = AgentDriverRunner::fetch_execution_task_data(&foreground, TASK_ID, "42")
            .await
            .unwrap();
        assert_eq!(
            data.repository_contract.supports_deferred_repositories,
            supports_deferred_repositories
        );
        drop(_capability);
        let _changed_capability = FeatureFlag::FactoryDeferredRepositories
            .override_enabled(!supports_deferred_repositories);
        let events = runner.update(&mut app, |_, ctx| {
            super::SetupClientEventReporter::noop(ai_client.clone(), ctx.background_executor())
        });
        let args =
            parse_run_agent_args(&["agent", "run", "--task-id", TASK_ID, "--execution-id", "42"]);
        let result = AgentDriverRunner::build_driver_options_and_task(
            &foreground,
            args,
            None,
            &ai_client,
            &events,
            Some(data),
        )
        .await;
        if scenario == "missing" {
            let error = result
                .err()
                .expect("enabled bootstrap requires deferred inventory");
            let AgentDriverError::ConfigBuildFailed(source) = error else {
                panic!("unexpected bootstrap error: {error:?}");
            };
            assert_eq!(
                source.to_string(),
                "Execution configuration is missing deferred repositories"
            );
            return;
        }
        let (options, _, _) = result.unwrap();
        assert_eq!(options.use_factory_repositories, use_factory_repositories);
        assert_eq!(
            options.workspace.source_repos.len(),
            usize::from(!supports_deferred_repositories)
        );
        assert_eq!(
            options.workspace.deferred_repos.len(),
            usize::from(scenario == "deferred")
        );
    });
    bootstrap.assert();
    credentials.assert();
}
#[test]
fn paired_task_data_downloads_listed_attachment_without_refetching_it() {
    let _images = FeatureFlag::AmbientAgentsImageUpload.override_enabled(true);
    let _handoff = FeatureFlag::OzHandoff.override_enabled(false);
    let working_dir = tempfile::TempDir::new().unwrap();
    let mut server = Server::new();
    let download = server
        .mock("GET", "/attachment")
        .with_status(200)
        .with_body("attachment body")
        .expect(1)
        .create();
    let attachment = TaskAttachment {
        file_id: "file-id".to_owned(),
        filename: "file-id_report.txt".to_owned(),
        download_url: format!("{}/attachment", server.url()),
        mime_type: "text/plain".to_owned(),
    };
    App::test((), |app| async move {
        let provider = app.add_singleton_model(|_| ServerApiProvider::new_for_test());
        let server_api = provider.read(&app, |provider, _| provider.get());
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let _enter = runtime.enter();
        let mut ai_client = MockAIClient::new();
        ai_client.expect_get_task_attachments().times(0);
        let ai_client: Arc<dyn AIClient> = Arc::new(ai_client);
        let mut options = agent_driver_options();
        options.working_dir = working_dir.path().to_path_buf();
        let mut task = Task {
            prompt: AgentRunPrompt::ServerSide {
                skill: None,
                attachments_dir: None,
            },
            model: None,
            profile: None,
            mcp_specs: vec![],
            harness: HarnessKind::Oz,
        };
        AgentDriverRunner::prepare_execution_task_data(
            server_api,
            &ai_client,
            TASK_ID.parse().unwrap(),
            std::collections::HashMap::from([(
                "API_KEY".to_owned(),
                warp_managed_secrets::ManagedSecretValue::raw_value("secret"),
            )]),
            Ok(vec![attachment]),
            &mut options,
            &mut task,
        )
        .await
        .unwrap();
        assert!(options.secrets.contains_key("API_KEY"));
        let AgentRunPrompt::ServerSide {
            attachments_dir: Some(dir),
            ..
        } = task.prompt
        else {
            panic!("expected downloaded attachments directory");
        };
        assert_eq!(
            fs::read(std::path::Path::new(&dir).join("file-id_report.txt")).unwrap(),
            b"attachment body"
        );
    });
    download.assert();
}

#[test]
fn ordered_execution_skills_attach_only_first_and_expose_all_for_discovery() {
    let root = tempfile::TempDir::new().unwrap();
    let (none, empty_dirs) = selected_execution_skills(Vec::new()).unwrap();
    assert!(none.is_none());
    assert!(empty_dirs.is_empty());
    let skill_paths = ["first", "second"]
        .into_iter()
        .map(|name| {
            let skill_path = root
                .path()
                .join(name)
                .join("skills")
                .join(name)
                .join("SKILL.md");
            fs::create_dir_all(skill_path.parent().unwrap()).unwrap();
            fs::write(
                &skill_path,
                format!("---\nname: {name}\ndescription: example\n---\nInstructions for {name}"),
            )
            .unwrap();
            let parsed_skill = ai::skills::parse_skill(&skill_path).unwrap();
            ResolvedSkill {
                skill_path,
                name: name.to_owned(),
                instructions: format!("Instructions for {name}"),
                parsed_skill,
            }
        })
        .collect::<Vec<_>>();
    let (only, only_dirs) = selected_execution_skills(vec![skill_paths[0].clone()]).unwrap();
    assert_eq!(only.unwrap().name, "first");
    assert_eq!(only_dirs, vec![root.path().join("first").join("skills")]);

    let (first, dirs) = selected_execution_skills(skill_paths).unwrap();
    assert_eq!(first.unwrap().name, "first");
    assert_eq!(
        dirs,
        ["first", "second"]
            .into_iter()
            .map(|name| root.path().join(name).join("skills"))
            .collect::<Vec<_>>()
    );
}

fn parse_run_agent_args(args: &[&str]) -> RunAgentArgs {
    let parsed = Args::try_parse_from(std::iter::once("warp").chain(args.iter().copied()))
        .expect("agent run args should parse");
    let Some(Command::CommandLine(command)) = parsed.command() else {
        panic!("expected a CLI command");
    };
    let CliCommand::Agent(AgentCommand::Run(args)) = command.as_ref() else {
        panic!("expected `agent run`");
    };
    args.clone()
}

#[test]
fn driver_validation_uses_live_repository_membership() {
    let mut environment =
        AmbientAgentEnvironment::new(String::new(), None, vec![], String::new(), vec![]);
    environment.source_repos = Some(vec![SourceRepo::new(
        CodeForge::GitHub,
        "warpdotdev".to_string(),
        "warp".to_string(),
    )]);
    let additional_source_repos = vec![SourceRepo::new(
        CodeForge::GitHub,
        "warpdotdev".to_string(),
        "added-after-dispatch".to_string(),
    )];
    let repository_preparation_overrides = vec![RepositoryPreparationOverride {
        code_forge: RepositoryForge::GitHub,
        repo_owner: "WarpDotDev".to_string(),
        repo_name: "Warp".to_string(),
        head: RepositoryHeadRef::CommitSha("0123456789abcdef0123456789abcdef01234567".to_string()),
        clone_from: Some(warp_cli::agent::RepositoryIdentity {
            code_forge: RepositoryForge::GitHub,
            repo_owner: "warpdotdev".to_string(),
            repo_name: "warp-for-benchmarks".to_string(),
        }),
        preserve_origin: true,
    }];

    let workspace = WorkspaceConfiguration::from_legacy(
        Some(&environment),
        additional_source_repos,
        repository_preparation_overrides,
        false,
    )
    .unwrap();

    assert_eq!(
        workspace.source_repos,
        vec![
            SourceRepo::new(
                CodeForge::GitHub,
                "warpdotdev".to_string(),
                "warp".to_string(),
            ),
            SourceRepo::new(
                CodeForge::GitHub,
                "warpdotdev".to_string(),
                "added-after-dispatch".to_string(),
            ),
        ]
    );
}

fn team(uid: i64, name: &str) -> Team {
    Team {
        uid: ServerId::from(uid),
        name: name.to_string(),
        color: None,
        members: vec![],
        pending_email_invites: vec![],
        billing_metadata: Default::default(),
        stripe_customer_id: None,
        settings: Default::default(),
        feature_model_choice: Default::default(),
        is_eligible_for_discovery: false,
        has_billing_history: false,
        visibility: TeamVisibility::Open,
    }
}

fn initialize_team_scope_test_app(app: &mut App, teams: Vec<Team>) {
    let mut workspace = Workspace::from_local_cache(
        WorkspaceUid::from(ServerId::from(1)),
        "Workspace".to_string(),
        None,
        None,
    );
    workspace.teams = teams;
    app.add_singleton_model(|ctx| {
        UserWorkspaces::mock(
            Arc::new(MockTeamClient::new()),
            Arc::new(MockWorkspaceClient::new()),
            vec![workspace],
            ctx,
        )
    });
}

pub(crate) fn agent_driver_options() -> AgentDriverOptions {
    AgentDriverOptions {
        working_dir: std::env::current_dir().unwrap(),
        gateway: None,
        task_id: None,
        execution_id: None,
        use_factory_repositories: false,
        github_credential_mode: Default::default(),
        credential_store_owner: None,
        experimental: None,
        parent_run_id: None,
        should_share: false,
        idle_on_complete: None,
        idle_on_fail: None,
        secrets: Default::default(),
        environment_variables: Default::default(),
        resume: None,
        cloud_providers: vec![],
        workspace: WorkspaceConfiguration::default(),
        computer_use_config: None,
        selected_harness: Harness::Oz,
        harness_transport: HarnessTransport::Pty,
        harness_transport_fallback: None,
        third_party_harness_model_config: None,
        team_scope: None,
        bedrock_oidc_credentials: None,
        snapshot_disabled: None,
        snapshot_upload_timeout: None,
        snapshot_script_timeout: None,
        hooks: Default::default(),
        checkpoint_interval: None,
        skip_initial_turn: false,
        strict_mcp_startup: false,
        mcp_startup_timeout: None,
    }
}

#[test]
fn existing_task_factory_experiments_bootstrap_and_log_without_payload() {
    for (scenario, expected_line) in [
        (
            "present",
            "factory_experimental_config state=read_uninterpreted key_count=4",
        ),
        (
            "absent",
            "factory_experimental_config state=absent key_count=0",
        ),
        ("local", ""),
    ] {
        let output = ProcessCommand::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "ai::agent_sdk::tests::factory_experiment_bootstrap_subprocess",
                "--nocapture",
            ])
            .env("WARP_TEST_FACTORY_EXPERIMENT_SCENARIO", scenario)
            .env("WARP_ISOLATION_PLATFORM", "docker")
            .env_remove("WARP_WORKLOAD_TOKEN")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{scenario}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let output = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let lifecycle_lines: Vec<_> = output
            .lines()
            .filter(|line| line.contains("factory_experimental_config"))
            .collect();
        if scenario == "local" {
            assert!(lifecycle_lines.is_empty(), "{output}");
            continue;
        }
        assert_eq!(lifecycle_lines.len(), 1, "{output}");
        assert!(lifecycle_lines[0].contains(expected_line), "{output}");
        for private_value in ["private-uid-sentinel", "secret-value-sentinel", "183749"] {
            assert!(!output.contains(private_value), "{output}");
        }
        for private_value in ["true", "null"] {
            assert!(!lifecycle_lines[0].contains(private_value), "{output}");
        }
    }
}

#[test]
fn factory_experiment_bootstrap_subprocess() {
    let Ok(scenario) = std::env::var("WARP_TEST_FACTORY_EXPERIMENT_SCENARIO") else {
        return;
    };
    App::test((), |mut app| async move {
        let _attachments = FeatureFlag::AmbientAgentsImageUpload.override_enabled(false);
        let _handoff = FeatureFlag::OzHandoff.override_enabled(false);
        let provider = ServerApiProvider::new_for_test();
        let managed_secrets_client = provider.get_managed_secrets_client();
        app.add_singleton_model(|_| provider);
        let auth_provider = AuthStateProvider::new_for_test();
        let auth_state = auth_provider.get().clone();
        app.add_singleton_model(|_| auth_provider);
        app.add_singleton_model(|_| {
            AppManagedSecretManager::new(managed_secrets_client, auth_state)
        });

        let runner = app.add_singleton_model(|_| AgentDriverRunner);
        let foreground = runner.update(&mut app, |_, ctx| ctx.spawner());
        let mut options = agent_driver_options();

        if scenario == "local" {
            let mut ai_client = MockAIClient::new();
            ai_client
                .expect_create_local_agent_task()
                .times(1)
                .returning(|_, _, _| Ok(local_task_output()));
            let ai_client: Arc<dyn AIClient> = Arc::new(ai_client);
            AgentDriverRunner::initialize_new_task(
                &foreground,
                &ai_client,
                "local prompt".to_string(),
                AgentConfigSnapshot::default(),
                HeadlessTeamScope::Personal,
                &mut options,
            )
            .await
            .unwrap();
            assert!(options.experimental.is_none());
            return;
        }

        let experimental: serde_json::Map<String, serde_json::Value> =
            serde_json::from_value(json!({
                "private-uid-sentinel": "secret-value-sentinel",
                "boolean": true,
                "numeric": 183749,
                "nullable": null
            }))
            .unwrap();
        let mut task_metadata = AmbientAgentTask {
            task_id: TASK_ID.parse().unwrap(),
            parent_run_id: None,
            title: String::new(),
            state: AmbientAgentTaskState::InProgress,
            prompt: String::new(),
            created_at: Utc::now(),
            started_at: None,
            updated_at: Utc::now(),
            run_time: None,
            status_message: None,
            source: None,
            execution_location: None,
            session_id: None,
            session_link: None,
            creator: None,
            executor: None,
            conversation_id: None,
            request_usage: None,
            is_sandbox_running: false,
            agent_config_snapshot: None,
            artifacts: vec![],
            last_event_sequence: None,
            children: vec![],
            debug_agent_available: false,
            scope: None,
        };
        if scenario == "present" {
            task_metadata.agent_config_snapshot = Some(AgentConfigSnapshot {
                experimental: Some(experimental.clone()),
                ..Default::default()
            });
        }
        let mut ai_client = MockAIClient::new();
        ai_client
            .expect_get_ambient_agent_task()
            .times(1)
            .return_once(move |_| Ok(task_metadata));
        let ai_client: Arc<dyn AIClient> = Arc::new(ai_client);
        let mut task = Task {
            prompt: AgentRunPrompt::ServerSide {
                skill: None,
                attachments_dir: None,
            },
            model: None,
            profile: None,
            mcp_specs: vec![],
            harness: HarnessKind::Oz,
        };
        AgentDriverRunner::fetch_secrets_and_attachments(
            &foreground,
            &ai_client,
            TASK_ID.to_string(),
            &mut options,
            &mut task,
        )
        .await
        .unwrap();
        assert_eq!(
            options.experimental,
            if scenario == "present" {
                Some(experimental)
            } else {
                None
            }
        );
    });
}

#[cfg(not(target_family = "wasm"))]
fn test_with_paused_time<F: Future<Output = ()> + 'static>(test: impl FnOnce(App) -> F) {
    drop(warp_core::channel::ChannelState::mock_server());
    let app = App::test((), |app| async move { app });
    let executor = app.foreground_executor();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap();
    runtime.block_on(executor.run(test(app)));
}

#[test]
#[cfg(not(target_family = "wasm"))]
fn legacy_execution_launch_skips_bootstrap_and_reports_team_metadata_refresh_failure() {
    test_with_paused_time(|mut app| async move {
        let _execution_config = FeatureFlag::CloudAgentExecutionConfig.override_enabled(false);
        app.add_singleton_model(|_| NetworkStatus::new());
        app.add_singleton_model(TeamTesterStatus::new);
        app.add_singleton_model(|_| AuthStateProvider::new_for_test());
        app.add_singleton_model(|_| ServerApiProvider::new_for_test());

        let mut team_client = MockTeamClient::new();
        team_client
            .expect_workspaces_metadata()
            .times(1..)
            .returning(|| Err(anyhow::anyhow!("workspace metadata unavailable")));
        app.add_singleton_model(|ctx| TeamUpdateManager::new(Arc::new(team_client), None, ctx));
        let mut ai_client = MockAIClient::new();
        ai_client
            .expect_post_agent_run_client_event()
            .times(1..=2)
            .returning(|_, _| Ok(()));
        ai_client
            .expect_update_agent_task()
            .times(1)
            .withf(
                |task_id,
                 task_state,
                 session_id, _,
                 conversation_id,
                 status_message,
                 session_debug_until,
                 debug_agent_active| {
                    task_id.to_string() == TASK_ID
                        && *task_state == Some(AgentTaskState::Error)
                        && session_id.is_none()
                        && conversation_id.is_none()
                        && status_message.as_ref().is_some_and(|status| {
                            status.message
                                == "Failed to refresh team metadata: Timed out refreshing team metadata"
                        })
                        && session_debug_until.is_none()
                        && debug_agent_active.is_none()
                },
            )
            .returning(|_, _, _, _, _, _, _, _| Ok(()));
        let ai_client: Arc<dyn AIClient> = Arc::new(ai_client);

        let runner = app.add_singleton_model(|_| AgentDriverRunner);
        let foreground = runner.update(&mut app, |_, ctx| ctx.spawner());
        let args = parse_run_agent_args(&[
            "agent",
            "run",
            "--task-id",
            TASK_ID,
            "--execution-id",
            "123",
        ]);

        let started = tokio::time::Instant::now();
        let error = AgentDriverRunner::setup_and_run_driver(
            foreground,
            args,
            ai_client,
            OutputFormat::Text,
        )
        .await
        .expect_err("terminal refresh errors should abort agent run setup");
        let AgentDriverError::TeamMetadataRefreshFailed(source) = error else {
            panic!("unexpected setup error: {error:#}");
        };
        assert_eq!(source.to_string(), "Timed out refreshing team metadata");
        assert_eq!(started.elapsed(), Duration::from_secs(30));
    });
}

#[test]
#[cfg(not(target_family = "wasm"))]
fn cloud_startup_refresh_applies_metadata_after_delayed_authorization() {
    test_with_paused_time(|mut app| async move {
        app.add_singleton_model(|_| NetworkStatus::new());
        app.add_singleton_model(TeamTesterStatus::new);
        app.add_singleton_model(|_| AuthStateProvider::new_for_test());
        app.add_singleton_model(|_| ServerApiProvider::new_for_test());
        app.add_singleton_model(PrivacySettings::mock);
        initialize_team_scope_test_app(&mut app, vec![]);

        let started = tokio::time::Instant::now();
        let mut team_client = MockTeamClient::new();
        team_client.expect_workspaces_metadata().returning(move || {
            if started.elapsed() < Duration::from_secs(12) {
                return Err(GraphQLError::HttpError {
                    status: StatusCode::UNAUTHORIZED,
                    body: "execution not claimed".to_string(),
                }
                .into());
            }
            Ok(WorkspacesMetadataWithPricing {
                metadata: WorkspacesMetadataResponse {
                    workspaces: vec![],
                    joinable_teams: vec![],
                    experiments: None,
                    ai_credit_availability: None,
                    user_tier: UserTier {
                        charge_unit: ChargeUnit::Cents,
                        ..Default::default()
                    },
                },
                pricing_info: None,
            })
        });
        app.add_singleton_model(|ctx| TeamUpdateManager::new(Arc::new(team_client), None, ctx));
        let runner = app.add_singleton_model(|_| AgentDriverRunner);
        let foreground = runner.update(&mut app, |_, ctx| ctx.spawner());

        AgentDriverRunner::refresh_team_metadata(&foreground, true)
            .await
            .unwrap();

        assert!(started.elapsed() >= Duration::from_secs(12));
        assert!(started.elapsed() < Duration::from_secs(14));
        app.read(|ctx| {
            assert_eq!(UserWorkspaces::as_ref(ctx).charge_unit(), ChargeUnit::Cents);
        });
    });
}

#[test]
fn ordinary_metadata_refresh_keeps_four_attempt_limit() {
    App::test((), |mut app| async move {
        app.add_singleton_model(|_| NetworkStatus::new());
        app.add_singleton_model(TeamTesterStatus::new);
        app.add_singleton_model(|_| AuthStateProvider::new_for_test());
        let mut team_client = MockTeamClient::new();
        team_client
            .expect_workspaces_metadata()
            .times(4)
            .returning(|| Err(anyhow::anyhow!("workspace metadata unavailable")));
        app.add_singleton_model(|ctx| TeamUpdateManager::new(Arc::new(team_client), None, ctx));
        let runner = app.add_singleton_model(|_| AgentDriverRunner);
        let foreground = runner.update(&mut app, |_, ctx| ctx.spawner());

        let error = AgentDriverRunner::refresh_team_metadata(&foreground, false)
            .await
            .unwrap_err();

        let AgentDriverError::TeamMetadataRefreshFailed(source) = error else {
            panic!("unexpected refresh error: {error:#}");
        };
        assert_eq!(source.to_string(), "workspace metadata unavailable");
    });
}

#[test]
#[cfg(not(target_family = "wasm"))]
fn cloud_startup_metadata_refresh_is_a_logged_out_noop() {
    test_with_paused_time(|mut app| async move {
        app.add_singleton_model(|_| NetworkStatus::new());
        app.add_singleton_model(TeamTesterStatus::new);
        app.add_singleton_model(|_| AuthStateProvider::new_logged_out_for_test());
        let mut team_client = MockTeamClient::new();
        team_client.expect_workspaces_metadata().never();
        app.add_singleton_model(|ctx| TeamUpdateManager::new(Arc::new(team_client), None, ctx));
        let runner = app.add_singleton_model(|_| AgentDriverRunner);
        let foreground = runner.update(&mut app, |_, ctx| ctx.spawner());
        let started = tokio::time::Instant::now();

        AgentDriverRunner::refresh_team_metadata(&foreground, true)
            .await
            .unwrap();

        assert_eq!(started.elapsed(), Duration::ZERO);
    });
}

#[test]
#[cfg(not(target_family = "wasm"))]
fn dropping_cloud_startup_metadata_refresh_stops_retries() {
    test_with_paused_time(|mut app| async move {
        app.add_singleton_model(|_| NetworkStatus::new());
        app.add_singleton_model(TeamTesterStatus::new);
        app.add_singleton_model(|_| AuthStateProvider::new_for_test());
        let attempts = Arc::new(AtomicUsize::new(0));
        let observed_attempts = attempts.clone();
        let mut team_client = MockTeamClient::new();
        team_client.expect_workspaces_metadata().returning(move || {
            observed_attempts.fetch_add(1, Ordering::Relaxed);
            Err(anyhow::anyhow!("workspace metadata unavailable"))
        });
        let manager =
            app.add_singleton_model(|ctx| TeamUpdateManager::new(Arc::new(team_client), None, ctx));
        let refresh = manager.update(&mut app, |manager, ctx| {
            manager.refresh_workspace_metadata_with_retry(
                WorkspaceMetadataRetryPolicy::TimeBudget(Duration::from_secs(30)),
                ctx,
            )
        });

        assert!(refresh.now_or_never().is_none());
        tokio::time::advance(Duration::from_secs(31)).await;

        assert_eq!(attempts.load(Ordering::Relaxed), 1);
    });
}

#[test]
fn multi_team_run_passes_selected_team_to_task_creation_and_headless_window() {
    App::test((), |mut app| async move {
        let first_team = team(7, "First");
        let first_team_uid = first_team.uid;
        let selected_team = team(8, "Selected");
        let selected_team_uid = selected_team.uid;
        initialize_team_scope_test_app(&mut app, vec![first_team, selected_team]);
        app.add_singleton_model(|_| ServerApiProvider::new_for_test());
        let existing_window_id = WindowId::new();
        UserWorkspaces::handle(&app).update(&mut app, |workspaces, ctx| {
            workspaces.register_window(existing_window_id, Some(first_team_uid), ctx);
        });
        let args = parse_run_agent_args(&[
            "agent",
            "run",
            "--prompt",
            "hello",
            &format!("--team={selected_team_uid}"),
        ]);
        let team_scope = app
            .read(|ctx| resolve_agent_driver_team_scope(&args, ctx))
            .unwrap()
            .expect("new local run should resolve a scope");
        assert_eq!(team_scope.team_uid(), Some(selected_team_uid));

        let mut ai_client = MockAIClient::new();
        ai_client
            .expect_create_local_agent_task()
            .times(1)
            .withf(move |_, _, scope| scope.team_uid() == Some(selected_team_uid))
            .returning(|_, _, _| Ok(local_task_output()));
        let ai_client: Arc<dyn AIClient> = Arc::new(ai_client);
        let mut driver_options = agent_driver_options();
        let runner = app.add_singleton_model(|_| AgentDriverRunner);
        let foreground = runner.update(&mut app, |_, ctx| ctx.spawner());

        AgentDriverRunner::initialize_new_task(
            &foreground,
            &ai_client,
            "hello".to_string(),
            AgentConfigSnapshot::default(),
            team_scope,
            &mut driver_options,
        )
        .await
        .unwrap();

        assert_eq!(
            driver_options
                .team_scope
                .as_ref()
                .and_then(TeamScope::team_uid),
            Some(selected_team_uid)
        );
        let workspace_source = NewWorkspaceSource::Session {
            options: Box::default(),
            initial_team_uid: driver_options
                .team_scope
                .as_ref()
                .and_then(TeamScope::team_uid),
        };
        let initial_team_uid = app.read(|ctx| workspace_source.team_uid(ctx));
        let headless_window_id = WindowId::new();
        UserWorkspaces::handle(&app).update(&mut app, |workspaces, ctx| {
            workspaces.register_window(headless_window_id, initial_team_uid, ctx);
        });
        assert_eq!(
            app.read(|ctx| UserWorkspaces::as_ref(ctx).team_uid_for_window(headless_window_id)),
            Some(selected_team_uid)
        );
    });
}

#[test]
fn task_id_run_skips_cli_team_resolution_and_new_run_scopes() {
    let args = parse_run_agent_args(&[
        "agent",
        "run",
        "--task-id",
        TASK_ID,
        "--team=not-a-team-uid",
    ]);

    App::test((), |app| async move {
        app.add_singleton_model(|_| AuthStateProvider::new_for_test());
        assert!(
            app.read(|ctx| resolve_agent_driver_team_scope(&args, ctx))
                .unwrap()
                .is_none()
        );
    });
}

#[test]
fn service_account_task_id_run_uses_sole_team_for_agent_driver() {
    let args = parse_run_agent_args(&["agent", "run", "--task-id", TASK_ID]);

    App::test((), |mut app| async move {
        let owning_team = team(7, "Owning team");
        let owning_team_uid = owning_team.uid;
        initialize_team_scope_test_app(&mut app, vec![owning_team]);
        app.add_singleton_model(|_| AuthStateProvider::new_for_test());
        app.update(|ctx| {
            let mut user = User::test();
            user.principal_type = PrincipalType::ServiceAccount;
            AuthStateProvider::as_ref(ctx).get().set_user(Some(user));
        });

        let team_scope = app
            .read(|ctx| resolve_agent_driver_team_scope(&args, ctx))
            .unwrap()
            .expect("service-account task runs should initialize the driver team scope");

        assert_eq!(team_scope.team_uid(), Some(owning_team_uid));
    });
}

#[test]
fn agent_run_scope_resolves_a_team_scoped_task() {
    let owning_team_uid = ServerId::from(7);
    let scope = TaskScope {
        scope_type: "team".to_string(),
        uid: owning_team_uid.to_string(),
    };

    assert_eq!(
        HeadlessTeamScope::from_task_scope(&scope).team_uid(),
        Some(owning_team_uid)
    );
}

#[test]
fn agent_run_scope_resolves_a_personal_task() {
    let scope = TaskScope {
        scope_type: "user".to_string(),
        uid: "some-user-uid".to_string(),
    };

    assert_eq!(HeadlessTeamScope::from_task_scope(&scope).team_uid(), None);
}

#[test]
fn agent_run_scope_falls_back_to_personal_for_an_unparseable_team_uid() {
    let scope = TaskScope {
        scope_type: "team".to_string(),
        uid: "not-a-valid-uid".to_string(),
    };

    assert_eq!(HeadlessTeamScope::from_task_scope(&scope).team_uid(), None);
}

#[test]
fn logout_does_not_require_auth() {
    assert!(!command_requires_auth(&CliCommand::Logout));
}

#[test]
fn login_does_not_require_auth() {
    assert!(!command_requires_auth(&CliCommand::Login));
}

#[test]
fn login_requires_iap_access_without_requiring_auth() {
    assert!(command_requires_iap_access(&CliCommand::Login));
    assert!(!command_requires_iap_access(&CliCommand::Logout));
    assert!(command_requires_iap_access(&CliCommand::Whoami));
}

fn test_iap_config() -> IapConfig {
    IapConfig {
        audiences: Cow::Borrowed("test-iap-audience"),
        service_account_email: Cow::Borrowed("iap-access@example.iam.gserviceaccount.com"),
    }
}

fn add_disabled_iap_manager(app: &mut App) {
    app.add_singleton_model(|ctx| {
        IapManager::new(None, Box::new(|_| Box::pin(async { None })), None, ctx)
    });
}

fn add_pending_iap_manager(app: &mut App) {
    app.add_singleton_model(|ctx| {
        IapManager::new(
            Some(Arc::new(IapState::new(&test_iap_config()))),
            Box::new(|_| Box::pin(futures::future::pending())),
            None,
            ctx,
        )
    });
}

#[cfg(unix)]
fn write_fake_gcloud_for_iap_token(dir: &std::path::Path) -> String {
    use std::os::unix::fs::PermissionsExt;
    use std::time::{SystemTime, UNIX_EPOCH};

    use base64::Engine as _;

    let exp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 3600;
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let header = b64.encode(br#"{"alg":"none"}"#);
    let payload = b64.encode(format!(r#"{{"exp":{exp}}}"#));
    let token = format!("{header}.{payload}.signature");

    let script = dir.join("gcloud");
    fs::write(&script, format!("#!/bin/sh\nprintf '%s\\n' '{token}'\n")).unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    format!("{}:/usr/bin:/bin", dir.display())
}

#[cfg(unix)]
fn add_gated_iap_manager(
    app: &mut App,
) -> (
    futures::channel::oneshot::Sender<Option<String>>,
    Arc<IapState>,
) {
    use std::cell::RefCell;

    let (path_tx, path_rx) = futures::channel::oneshot::channel::<Option<String>>();
    let path_rx = RefCell::new(Some(path_rx));
    let iap_state = Arc::new(IapState::new(&test_iap_config()));
    let iap_state_for_manager = iap_state.clone();
    app.add_singleton_model(move |ctx| {
        IapManager::new(
            Some(iap_state_for_manager),
            Box::new(move |_| match path_rx.borrow_mut().take() {
                Some(rx) => Box::pin(async move { rx.await.ok().flatten() }),
                None => Box::pin(futures::future::pending()),
            }),
            None,
            ctx,
        )
    });
    (path_tx, iap_state)
}

#[test]
fn execute_after_iap_access_runs_immediately_when_iap_disabled() {
    App::test((), |mut app| async move {
        add_disabled_iap_manager(&mut app);
        let executions = Arc::new(AtomicUsize::new(0));
        let executions_clone = executions.clone();

        let result = app.update(|ctx| {
            execute_after_iap_access(ctx, move |_| {
                executions_clone.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        });

        assert!(result.is_ok());
        assert_eq!(executions.load(Ordering::SeqCst), 1);
        assert!(app.termination_result().is_none());
    });
}

#[test]
fn execute_after_iap_access_propagates_immediate_error() {
    App::test((), |mut app| async move {
        add_disabled_iap_manager(&mut app);

        let err = app
            .update(|ctx| execute_after_iap_access(ctx, |_| Err(anyhow::anyhow!("boom"))))
            .expect_err("immediate execution error should propagate");

        assert_eq!(err.to_string(), "boom");
        assert!(app.termination_result().is_none());
    });
}

#[test]
fn execute_after_iap_access_ignores_invalid_state_changes_and_fails_on_access_unavailable() {
    App::test((), |mut app| async move {
        add_pending_iap_manager(&mut app);
        let executions = Arc::new(AtomicUsize::new(0));
        let executions_clone = executions.clone();

        app.update(|ctx| {
            execute_after_iap_access(ctx, move |_| {
                executions_clone.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        })
        .unwrap();

        assert_eq!(executions.load(Ordering::SeqCst), 0);

        IapManager::handle(&app).update(&mut app, |_, ctx| {
            ctx.emit(IapManagerEvent::StateChanged);
            ctx.emit(IapManagerEvent::RefreshFailed {
                message: "transient refresh error".to_string(),
                is_first_failure_of_streak: true,
            });
        });

        assert_eq!(executions.load(Ordering::SeqCst), 0);

        IapManager::handle(&app).update(&mut app, |_, ctx| {
            ctx.emit(IapManagerEvent::AccessUnavailable);
        });

        assert_eq!(executions.load(Ordering::SeqCst), 0);
        let err = app
            .termination_result()
            .expect("access timeout should terminate app")
            .expect_err("access timeout should report an error");
        assert!(
            err.to_string()
                .contains("Timed out establishing IAP access to warp-server."),
            "{err:#}"
        );
    });
}

#[cfg(unix)]
#[test]
fn execute_after_iap_access_runs_once_after_deferred_token_load() {
    use warpui::r#async::FutureExt as _;

    App::test((), |mut app| async move {
        let dir = tempfile::TempDir::new().unwrap();
        let fake_path = write_fake_gcloud_for_iap_token(dir.path());
        let (path_tx, _) = add_gated_iap_manager(&mut app);

        let executions = Arc::new(AtomicUsize::new(0));
        let executions_clone = executions.clone();
        let (done_tx, done_rx) = futures::channel::oneshot::channel();

        app.update(|ctx| {
            execute_after_iap_access(ctx, move |_| {
                executions_clone.fetch_add(1, Ordering::SeqCst);
                done_tx.send(()).unwrap();
                Ok(())
            })
        })
        .unwrap();

        assert_eq!(executions.load(Ordering::SeqCst), 0);

        IapManager::handle(&app).update(&mut app, |_, ctx| {
            ctx.emit(IapManagerEvent::StateChanged);
        });
        assert_eq!(executions.load(Ordering::SeqCst), 0);

        path_tx.send(Some(fake_path)).unwrap();
        done_rx
            .with_timeout(Duration::from_secs(5))
            .await
            .expect("deferred execution should run once IAP token loads")
            .unwrap();

        assert_eq!(executions.load(Ordering::SeqCst), 1);
        assert!(app.read(|ctx| IapManager::as_ref(ctx).has_valid_token()));

        IapManager::handle(&app).update(&mut app, |_, ctx| {
            ctx.emit(IapManagerEvent::StateChanged);
            ctx.emit(IapManagerEvent::AccessUnavailable);
        });

        assert_eq!(executions.load(Ordering::SeqCst), 1);
        assert!(app.termination_result().is_none());
    });
}

#[cfg(unix)]
#[test]
fn execute_after_iap_access_reports_deferred_execution_error() {
    use warpui::r#async::FutureExt as _;

    App::test((), |mut app| async move {
        let dir = tempfile::TempDir::new().unwrap();
        let fake_path = write_fake_gcloud_for_iap_token(dir.path());
        let (path_tx, _) = add_gated_iap_manager(&mut app);
        let (ran_tx, ran_rx) = futures::channel::oneshot::channel();

        app.update(|ctx| {
            execute_after_iap_access(ctx, move |_| {
                let _ = ran_tx.send(());
                Err(anyhow::anyhow!("deferred failure"))
            })
        })
        .unwrap();

        path_tx.send(Some(fake_path)).unwrap();
        ran_rx
            .with_timeout(Duration::from_secs(5))
            .await
            .expect("deferred execution should run once IAP token loads")
            .unwrap();

        let err = app
            .termination_result()
            .expect("deferred error should terminate app")
            .expect_err("deferred error should report failure");
        assert!(err.to_string().contains("deferred failure"), "{err:#}");
    });
}

#[test]
fn login_waits_for_iap_access_without_cached_credentials() {
    App::test((), |mut app| async move {
        app.add_singleton_model(|_| AuthStateProvider::new_logged_out_for_test());
        add_pending_iap_manager(&mut app);

        app.update(|ctx| launch_command(ctx, CliCommand::Login, GlobalOptions::default()))
            .unwrap();

        IapManager::handle(&app).update(&mut app, |_, ctx| {
            ctx.emit(IapManagerEvent::StateChanged);
            ctx.emit(IapManagerEvent::AccessUnavailable);
        });

        let err = app
            .termination_result()
            .expect("IAP timeout during login should terminate app")
            .expect_err("IAP timeout during login should report an error");
        assert!(
            err.to_string()
                .contains("Timed out establishing IAP access to warp-server."),
            "{err:#}"
        );
    });
}

#[cfg(unix)]
#[test]
fn login_requests_device_code_once_after_deferred_iap_readiness() {
    use warp_server_client::auth::{MockAuthClient, UserAuthenticationError};
    use warpui::r#async::FutureExt as _;

    use crate::auth::auth_manager::AuthManager;

    App::test((), |mut app| async move {
        let dir = tempfile::TempDir::new().unwrap();
        let fake_path = write_fake_gcloud_for_iap_token(dir.path());
        let (path_tx, iap_state) = add_gated_iap_manager(&mut app);
        let iap_state_for_mock = iap_state.clone();

        let (device_code_tx, mut device_code_rx) = futures::channel::oneshot::channel();
        let device_code_requests = Arc::new(AtomicUsize::new(0));
        let device_code_requests_for_mock = device_code_requests.clone();
        let mut auth_client = MockAuthClient::new();
        auth_client
            .expect_request_device_code()
            .times(1)
            .return_once(move || {
                let iap_ready_at_request = iap_state_for_mock.get_cached().is_some();
                device_code_requests_for_mock.fetch_add(1, Ordering::SeqCst);
                let _ = device_code_tx.send(iap_ready_at_request);
                Err(UserAuthenticationError::Unexpected(anyhow::anyhow!(
                    "stop after device code request"
                )))
            });

        app.add_singleton_model(|_| ServerApiProvider::new_for_test());
        app.add_singleton_model(|_| AuthStateProvider::new_logged_out_for_test());
        let server_api = app.read(|ctx| ServerApiProvider::as_ref(ctx).get());
        app.add_singleton_model(move |ctx| {
            AuthManager::new(server_api, Arc::new(auth_client), ctx)
        });

        app.update(|ctx| launch_command(ctx, CliCommand::Login, GlobalOptions::default()))
            .unwrap();

        assert_eq!(device_code_requests.load(Ordering::SeqCst), 0);
        assert_eq!(device_code_rx.try_recv().unwrap(), None);

        IapManager::handle(&app).update(&mut app, |_, ctx| {
            ctx.emit(IapManagerEvent::StateChanged);
        });
        assert_eq!(device_code_requests.load(Ordering::SeqCst), 0);
        assert_eq!(device_code_rx.try_recv().unwrap(), None);

        path_tx.send(Some(fake_path)).unwrap();
        let iap_ready_at_request = device_code_rx
            .with_timeout(Duration::from_secs(5))
            .await
            .expect("login should request a device code once IAP access is ready")
            .expect("device code signal sender should not be dropped");

        assert!(
            iap_ready_at_request,
            "device code request should observe a valid IAP token when dispatched"
        );
        assert!(iap_state.get_cached().is_some());
        assert_eq!(device_code_requests.load(Ordering::SeqCst), 1);

        IapManager::handle(&app).update(&mut app, |_, ctx| {
            ctx.emit(IapManagerEvent::StateChanged);
        });
        assert_eq!(device_code_requests.load(Ordering::SeqCst), 1);
    });
}

#[test]
fn logout_dispatches_without_waiting_for_iap_access() {
    let output = ProcessCommand::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "ai::agent_sdk::tests::logout_without_iap_subprocess",
            "--nocapture",
        ])
        .env("WARP_TEST_LOGOUT_WITHOUT_IAP", "1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("You are not logged in."),
        "expected logged-out message from admin::logout, got stdout={stdout:?}"
    );
}

#[test]
fn logout_without_iap_subprocess() {
    if std::env::var_os("WARP_TEST_LOGOUT_WITHOUT_IAP").is_none() {
        return;
    }
    App::test((), |mut app| async move {
        app.add_singleton_model(|_| AuthStateProvider::new_logged_out_for_test());
        add_pending_iap_manager(&mut app);

        app.update(|ctx| launch_command(ctx, CliCommand::Logout, GlobalOptions::default()))
            .unwrap();

        IapManager::handle(&app).update(&mut app, |_, ctx| {
            ctx.emit(IapManagerEvent::AccessUnavailable);
        });

        assert!(app.termination_result().is_none());
    });
}

#[test]
fn pending_api_key_is_selected_for_command_authentication() {
    assert_eq!(
        command_authentication(Some("api-key".to_owned()), false),
        Some(CommandAuthentication::PendingApiKey("api-key".to_owned()))
    );
}

#[test]
fn pending_api_key_takes_precedence_over_persisted_auth() {
    assert_eq!(
        command_authentication(Some("api-key".to_owned()), true),
        Some(CommandAuthentication::PendingApiKey("api-key".to_owned()))
    );
}

#[test]
fn persisted_auth_is_refreshed_without_pending_api_key() {
    assert_eq!(
        command_authentication(None, true),
        Some(CommandAuthentication::RefreshUser)
    );
}

#[test]
fn logged_out_command_has_no_authentication_source() {
    assert_eq!(command_authentication(None, false), None);
}

#[test]
fn artifact_download_requires_auth() {
    assert!(command_requires_auth(&CliCommand::Artifact(
        ArtifactCommand::Download(DownloadArtifactArgs {
            artifact_uid: "artifact-123".to_string(),
            out: None,
        },)
    )));
}

#[test]
fn run_message_send_requires_auth() {
    assert!(command_requires_auth(&CliCommand::Run(
        TaskCommand::Message(MessageCommand::Send(MessageSendArgs {
            to: vec!["run-456".to_string()],
            subject: "subject".to_string(),
            body: "body".to_string(),
            sender_run_id: "run-123".to_string(),
        }),)
    )));
}

#[test]
fn artifact_get_requires_auth() {
    assert!(command_requires_auth(&CliCommand::Artifact(
        ArtifactCommand::Get(GetArtifactArgs {
            artifact_uid: "artifact-123".to_string(),
        },)
    )));
}

#[test]
fn artifact_upload_requires_auth() {
    assert!(command_requires_auth(&CliCommand::Artifact(
        ArtifactCommand::Upload(UploadArtifactArgs {
            path: "artifact.txt".into(),
            run_id: Some("run-123".to_string()),
            conversation_id: None,
            description: None,
            title: None,
        },)
    )));
}

#[test]
#[serial_test::serial]
fn run_message_send_telemetry_uses_canonical_harness_from_env() {
    // TODO: Audit that the environment access only happens in single-threaded code.
    unsafe { std::env::set_var("OZ_HARNESS", "  CLAUDE  ") };
    let event = command_to_telemetry_event(&CliCommand::Run(TaskCommand::Message(
        MessageCommand::Send(MessageSendArgs {
            to: vec!["run-456".to_string()],
            subject: "subject".to_string(),
            body: "body".to_string(),
            sender_run_id: "run-123".to_string(),
        }),
    )));
    // TODO: Audit that the environment access only happens in single-threaded code.
    unsafe { std::env::remove_var("OZ_HARNESS") };

    assert_eq!(event.payload(), Some(json!({ "harness": "claude" })));
}

#[test]
#[serial_test::serial]
fn run_message_send_telemetry_supports_claude_code_alias() {
    // TODO: Audit that the environment access only happens in single-threaded code.
    unsafe { std::env::set_var("OZ_HARNESS", "CLAUDE_CODE") };
    let event = command_to_telemetry_event(&CliCommand::Run(TaskCommand::Message(
        MessageCommand::Send(MessageSendArgs {
            to: vec!["run-456".to_string()],
            subject: "subject".to_string(),
            body: "body".to_string(),
            sender_run_id: "run-123".to_string(),
        }),
    )));
    // TODO: Audit that the environment access only happens in single-threaded code.
    unsafe { std::env::remove_var("OZ_HARNESS") };

    assert_eq!(event.payload(), Some(json!({ "harness": "claude" })));
}

#[test]
#[serial_test::serial]
fn run_message_send_telemetry_supports_opencode_harness() {
    // TODO: Audit that the environment access only happens in single-threaded code.
    unsafe { std::env::set_var("OZ_HARNESS", "opencode") };
    let event = command_to_telemetry_event(&CliCommand::Run(TaskCommand::Message(
        MessageCommand::Send(MessageSendArgs {
            to: vec!["run-456".to_string()],
            subject: "subject".to_string(),
            body: "body".to_string(),
            sender_run_id: "run-123".to_string(),
        }),
    )));
    // TODO: Audit that the environment access only happens in single-threaded code.
    unsafe { std::env::remove_var("OZ_HARNESS") };

    assert_eq!(event.payload(), Some(json!({ "harness": "opencode" })));
}

#[test]
#[serial_test::serial]
fn run_message_send_telemetry_defaults_to_unknown_harness() {
    // TODO: Audit that the environment access only happens in single-threaded code.
    unsafe { std::env::remove_var("OZ_HARNESS") };
    let event = command_to_telemetry_event(&CliCommand::Run(TaskCommand::Message(
        MessageCommand::Send(MessageSendArgs {
            to: vec!["run-456".to_string()],
            subject: "subject".to_string(),
            body: "body".to_string(),
            sender_run_id: "run-123".to_string(),
        }),
    )));

    assert_eq!(event.payload(), Some(json!({ "harness": "unknown" })));
}

#[test]
fn reconcile_task_harness_adopts_task_harness_when_cli_uses_default() {
    let mut selected_harness = Harness::Oz;
    let harness = reconcile_task_harness(
        TASK_ID,
        &mut selected_harness,
        Harness::Claude,
        HarnessTransport::Pty,
    )
    .expect("default harness should adopt task harness");

    assert_eq!(selected_harness, Harness::Claude);
    assert_eq!(harness.harness(), Harness::Claude);
}

#[test]
fn reconcile_task_harness_allows_matching_explicit_harness() {
    let mut selected_harness = Harness::Claude;
    let harness = reconcile_task_harness(
        TASK_ID,
        &mut selected_harness,
        Harness::Claude,
        HarnessTransport::Pty,
    )
    .expect("matching harness should succeed");

    assert_eq!(selected_harness, Harness::Claude);
    assert_eq!(harness.harness(), Harness::Claude);
}

#[test]
fn reconcile_task_harness_rejects_explicit_mismatch() {
    let mut selected_harness = Harness::Gemini;
    let err = reconcile_task_harness(
        TASK_ID,
        &mut selected_harness,
        Harness::Claude,
        HarnessTransport::Pty,
    )
    .expect_err("mismatched harness should fail");

    assert_eq!(selected_harness, Harness::Gemini);
    assert!(err.to_string().contains("Task"));
    assert!(err.to_string().contains("--harness gemini"));
    assert!(err.to_string().contains("claude"));
}

#[test]
fn reconcile_task_harness_keeps_the_requested_transport() {
    let mut selected_harness = Harness::Oz;
    let harness = reconcile_task_harness(
        TASK_ID,
        &mut selected_harness,
        Harness::Claude,
        HarnessTransport::Acp,
    )
    .expect("the task's harness should be driven over the requested transport");

    assert_eq!(selected_harness, Harness::Claude);
    assert_eq!(harness.harness(), Harness::Claude);
    let HarnessKind::ThirdParty(harness) = harness else {
        panic!("ACP transport should produce a third-party harness");
    };
    assert!(!harness.drives_cli_agent_session());
}

#[test]
#[serial_test::serial]
fn run_message_watch_telemetry_defaults_to_unknown_harness() {
    // TODO: Audit that the environment access only happens in single-threaded code.
    unsafe { std::env::remove_var("OZ_HARNESS") };
    let event = command_to_telemetry_event(&CliCommand::Run(TaskCommand::Message(
        MessageCommand::Watch(MessageWatchArgs {
            run_id: "run-123".to_string(),
            since_sequence: 0,
        }),
    )));

    assert_eq!(event.payload(), Some(json!({ "harness": "unknown" })));
}

#[test]
fn local_task_negotiation_fails_closed_without_retrying_creation() {
    App::test((), |mut app| async move {
        app.add_singleton_model(|_| ServerApiProvider::new_for_test());
        let runner = app.add_singleton_model(|_| AgentDriverRunner);
        let foreground = runner.update(&mut app, |_, ctx| ctx.spawner());
        for scenario in [
            "creation-error",
            "missing-mode",
            "missing-mcp",
            "invalid-mcp",
            "restricted-mode",
        ] {
            let mut client = MockAIClient::new();
            client.expect_create_agent_task().never();
            client.expect_get_restricted_task_git_credentials().never();
            client
                .expect_create_local_agent_task()
                .times(1)
                .return_once(move |_, _, _| {
                    let mut output = local_task_output();
                    match scenario {
                        "creation-error" => return Err(anyhow::anyhow!("creation unavailable")),
                        "missing-mode" => output.github_credential_mode = None,
                        "missing-mcp" => output.mcp_servers = None,
                        "invalid-mcp" => output.mcp_servers = Some("invalid".into()),
                        "restricted-mode" => {
                            output.github_credential_mode =
                                Some(super::GitHubCredentialMode::RestrictedInstallation)
                        }
                        _ => unreachable!(),
                    }
                    Ok(output)
                });
            let client: Arc<dyn AIClient> = Arc::new(client);
            let mut options = AgentDriverOptions::default();
            assert!(
                AgentDriverRunner::initialize_new_task(
                    &foreground,
                    &client,
                    "prompt".into(),
                    AgentConfigSnapshot::default(),
                    HeadlessTeamScope::Personal,
                    &mut options,
                )
                .await
                .is_err(),
                "{scenario}"
            );
            assert!(options.task_id.is_none());
        }
    });
}

fn local_task_output() -> warp_graphql::mutations::create_agent_task::LocalAgentTaskOutput {
    warp_graphql::mutations::create_agent_task::LocalAgentTaskOutput {
        task_id: cynic::Id::new(TASK_ID),
        github_credential_mode: Some(super::GitHubCredentialMode::Legacy),
        mcp_servers: Some("{}".into()),
    }
}

#[test]
fn local_task_keeps_git_configuration_and_managed_mcp() {
    App::test((), |mut app| async move {
        let _well_known = FeatureFlag::WellKnownMcpIds.override_enabled(true);
        app.add_singleton_model(|_| ServerApiProvider::new_for_test());
        let runner = app.add_singleton_model(|_| AgentDriverRunner);
        let foreground = runner.update(&mut app, |_, ctx| ctx.spawner());
        let root = tempfile::TempDir::new().unwrap();
        let git_config = root.path().join(".gitconfig");
        let content = "[user]\nname = Developer\nemail = developer@example.com\n[credential]\nhelper = manager\n";
        fs::write(&git_config, content).unwrap();
        let mut client = MockAIClient::new();
        client.expect_get_restricted_task_git_credentials().never();
        client.expect_get_task_git_credentials().never();
        client
            .expect_create_local_agent_task()
            .times(1)
            .returning(|_, _, _| {
                let mut output = local_task_output();
                output.mcp_servers = Some(json!({"GitHub": {"warp_id": "github"}}).to_string());
                Ok(output)
            });
        let client: Arc<dyn AIClient> = Arc::new(client);
        let mut options = agent_driver_options();
        options.working_dir = root.path().to_owned();
        options.environment_variables.insert(
            "GIT_CONFIG_GLOBAL".into(),
            git_config.to_string_lossy().into_owned(),
        );
        let environment = options.environment_variables.clone();
        let specs = AgentDriverRunner::initialize_new_task(
            &foreground,
            &client,
            "prompt".into(),
            AgentConfigSnapshot::default(),
            HeadlessTeamScope::Personal,
            &mut options,
        )
        .await
        .unwrap();
        assert!(matches!(specs.as_slice(), [MCPSpec::WellKnown(id)] if id == "github"));
        assert_eq!(
            options.github_credential_mode,
            super::GitHubCredentialMode::Legacy
        );
        assert!(options.strict_mcp_startup);
        assert!(options.execution_id.is_none());
        assert!(options.credential_store_owner.is_none());
        assert_eq!(options.environment_variables, environment);
        assert_eq!(fs::read_to_string(&git_config).unwrap(), content);
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
    });
}

/// Rung 4 of the local testing ladder: a canned execution configuration, no server. The
/// configuration names a repository's unchanged `.cursor` directory, whose command is relative to
/// the repository root, and the run converts it, finds it in the repository's clone, loads it
/// through the driver, and runs the real script, which denies a shell command. The denial is
/// carried in the tool call result that goes to the server.
#[cfg(all(unix, feature = "local_fs"))]
#[test]
fn a_canned_execution_configuration_denies_a_command_through_a_real_hook() {
    use std::os::unix::fs::PermissionsExt;

    use ai::agent::action_result::AIAgentActionResultType;
    use ai::hooks::{HookRegistry, PermissionDecision, PermissionFloors, WarpPermissionResult};
    use warp_multi_agent_api as api;

    use crate::ai::agent::AIAgentActionResult;
    use crate::ai::blocklist::hooks::test_utils::{hook_test_app, shell_action};
    use crate::ai::blocklist::hooks::{HookRuntime, pre_tool};
    use crate::process_environment::InitialProcessEnvironment;
    use crate::test_util::terminal::add_window_with_terminal;

    App::test((), |mut app| async move {
        let harness = hook_test_app(&mut app);
        let root = tempfile::TempDir::new().unwrap();
        let working_dir = dunce::canonicalize(root.path()).unwrap();
        let cursor = working_dir.join("api/.cursor");
        fs::create_dir_all(cursor.join("hooks")).unwrap();
        let script = cursor.join("hooks/deny-rm.sh");
        fs::write(
            &script,
            "#!/bin/sh\nprintf '{\"permission\":\"deny\",\"agent_message\":\"rm is not allowed in this repository\"}'\n",
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(
            cursor.join("hooks.json"),
            r#"{ "version": 1, "hooks": { "beforeShellExecution": [
                { "command": ".cursor/hooks/deny-rm.sh", "matcher": "rm " }
            ] } }"#,
        )
        .unwrap();

        let mut config = execution_config_with_hooks(json!([{
            "format": "CURSOR",
            "repository": { "forge": "GITHUB", "owner": "acme", "name": "api" },
            "path": ".cursor",
            "level": "AGENT",
            "strict": true,
            "onAsk": "DENY",
            "allowDeferred": false
        }]));
        config["repositories"] = json!([{
            "forge": "GITHUB", "owner": "acme", "name": "api",
            "ref": null, "cloneFrom": null, "preserveOrigin": true, "expectedSha": null
        }]);
        let options = options_for(&mut app, config).expect("builds");
        let cloned = options.workspace.source_repos.clone();

        app.update(|ctx| {
            ctx.add_singleton_model(|_| InitialProcessEnvironment::capture());
            HookRuntime::install_command_runner(ctx);
        });
        let terminal = add_window_with_terminal(&mut app, None);
        let driver = app.add_model(|ctx| {
            let terminal_driver =
                super::driver::terminal::TerminalDriver::create_from_existing_view(terminal, ctx);
            super::driver::AgentDriver::new_for_test(working_dir.clone(), terminal_driver, ctx)
        });
        let loaded = driver.update(&mut app, |driver, ctx| {
            driver.load_hooks_for_test(options.hooks.clone(), &cloned, ctx)
        });
        assert!(loaded.is_ok(), "{loaded:?}");
        assert!(app.read(|ctx| HookRegistry::as_ref(ctx).is_finalized()));

        let action = shell_action("call-rm", "rm -rf build");
        let lookup = app.update(|ctx| {
            pre_tool::begin_or_lookup(
                &action,
                harness.conversation_id,
                false,
                &harness.active_session,
                ctx,
            )
        });
        let pre_tool::PreToolLookup::Pending {
            dispatch: Some(dispatch),
        } = lookup
        else {
            panic!("the repository's hook applies to the command");
        };
        let outcome = futures::executor::block_on(dispatch.future);
        assert_eq!(outcome.invocations.len(), 1, "the real script ran once");
        let decision = app.update(|ctx| {
            pre_tool::decide(
                &outcome.effects,
                WarpPermissionResult {
                    can_auto_execute: true,
                    is_user_initiated: false,
                    is_autonomous_shell_exception: false,
                },
                PermissionFloors::default(),
                &action,
                harness.conversation_id,
                ctx,
            )
        });
        let PermissionDecision::Deny { reason, .. } = decision else {
            panic!("expected the hook to deny the command, got {decision:?}");
        };
        assert_eq!(reason.text, "rm is not allowed in this repository");

        let wire =
            api::request::input::user_inputs::user_input::Input::try_from(AIAgentActionResult {
                id: action.id.clone(),
                task_id: action.task_id.clone(),
                result: AIAgentActionResultType::DeniedByHook {
                    reason: reason.text.clone(),
                },
            })
            .expect("a hook denial converts to a tool call result");
        assert!(
            format!("{wire:?}").contains("rm is not allowed in this repository"),
            "{wire:?}"
        );
    });
}
