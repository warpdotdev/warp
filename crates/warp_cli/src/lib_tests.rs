use std::ffi::OsString;

use clap::Parser;

use super::*;
use crate::agent::{
    AgentCommand, Harness, HarnessTransport, OutputFormat, RepositoryForge, RepositoryHeadRef,
    RepositoryPreparationOverride,
};
use crate::artifact::ArtifactCommand;
use crate::environment::{EnvironmentCommand, ImageCommand};
use crate::federate::FederateCommand;
use crate::harness_support::{HarnessSupportCommand, TaskStatus};
use crate::integration::IntegrationCommand;
use crate::memory_store::{MemoryCommand, MemoryStoreCommand};
use crate::runner::RunnerCommand;
use crate::schedule::ScheduleSubcommand;
use crate::secret::{CodexMethod, CreateProvider, SecretCommand};
use crate::task::{MessageCommand, TaskCommand};

#[test]
fn identifies_worker_subcommands() {
    assert!(is_worker_invocation("minidump-server"));
    #[cfg(unix)]
    assert!(is_worker_invocation(&terminal_server_subcommand()));
    assert!(!is_worker_invocation("--prompt"));
}

#[test]
fn parses_computer_use_mcp_worker() {
    use crate::computer_use_mcp::ComputerUseModelFamily;

    assert!(is_worker_invocation("computer-use-mcp"));
    let args = Args::try_parse_from([
        "warp",
        "computer-use-mcp",
        "--model-family",
        "openai",
        "--settle-ms",
        "250",
    ])
    .unwrap();
    let Some(Command::Worker(WorkerCommand::ComputerUseMcp(args))) = args.command() else {
        panic!(
            "expected the computer-use-mcp worker, got {:?}",
            args.command()
        );
    };
    assert_eq!(args.model_family, ComputerUseModelFamily::OpenAi);
    assert_eq!(args.settle_ms, 250);
    assert_eq!(args.max_long_edge_px, None);
}

#[test]
fn execution_config_launch_requires_task_id() {
    let missing_task =
        Args::try_parse_from(["warp", "agent", "run", "--execution-id", "execution"]);
    assert!(missing_task.is_err());
}

#[test]
fn execution_config_launch_accepts_legacy_settings() {
    Args::try_parse_from([
        "warp",
        "agent",
        "run",
        "--task-id",
        "task",
        "--execution-id",
        "execution",
        "--model",
        "legacy-model",
        "--environment",
        "legacy-environment",
        "--share",
        "team:edit",
        "--no-snapshot",
        "--skill",
        "legacy-skill",
        "--mcp",
        r#"{"legacy":{"command":"legacy-mcp"}}"#,
        "--computer-use",
        "--idle-on-complete",
        "10m",
        "--idle-on-fail",
        "5m",
        "--conversation",
        "legacy-conversation",
        "--profile",
        "legacy-profile",
        "--harness",
        "claude",
        "--bedrock-inference-role",
        "legacy-role",
        "--bedrock-role-region",
        "us-west-2",
        "--skip-initial-turn",
        "--remove-repository-origins",
    ])
    .expect("legacy settings must remain compatible with execution bootstrap");
}

#[test]
fn execution_config_launch_accepts_operational_timeouts_without_restricting_legacy() {
    Args::try_parse_from([
        "warp",
        "agent",
        "run",
        "--task-id",
        "task",
        "--execution-id",
        "execution",
        "--snapshot-upload-timeout",
        "2m",
        "--snapshot-script-timeout",
        "30s",
    ])
    .unwrap();
    Args::try_parse_from([
        "warp",
        "agent",
        "run",
        "--task-id",
        "task",
        "--model",
        "auto",
        "--no-snapshot",
    ])
    .unwrap();
    Args::try_parse_from([
        "warp", "agent", "run", "--prompt", "hello", "--model", "auto",
    ])
    .unwrap();
}

#[test]
#[serial_test::serial]
fn execution_config_env_selects_bootstrap_with_legacy_settings() {
    let previous = set_env_var("WARP_EXECUTION_ID", "execution-from-env");
    let parsed = Args::try_parse_from([
        "warp",
        "agent",
        "run",
        "--task-id",
        "task",
        "--model",
        "legacy-model",
        "--share",
        "team:edit",
        "--computer-use",
        "--idle-on-complete",
        "10m",
    ])
    .unwrap();
    let Some(Command::CommandLine(command)) = parsed.command() else {
        panic!("expected a CLI command");
    };
    let CliCommand::Agent(AgentCommand::Run(args)) = command.as_ref() else {
        panic!("expected agent run");
    };
    let execution_id = args.execution_id.clone();
    restore_env_var("WARP_EXECUTION_ID", previous);

    assert_eq!(execution_id.as_deref(), Some("execution-from-env"));
}

#[test]
#[serial_test::serial]
fn execution_config_flag_takes_precedence_over_environment() {
    let previous = set_env_var("WARP_EXECUTION_ID", "execution-from-env");
    let parsed = Args::try_parse_from([
        "warp",
        "agent",
        "run",
        "--task-id",
        "task",
        "--execution-id",
        "explicit-execution",
    ])
    .unwrap();
    let Some(Command::CommandLine(command)) = parsed.command() else {
        panic!("expected a CLI command");
    };
    let CliCommand::Agent(AgentCommand::Run(args)) = command.as_ref() else {
        panic!("expected agent run");
    };
    let execution_id = args.execution_id.clone();
    restore_env_var("WARP_EXECUTION_ID", previous);

    assert_eq!(execution_id.as_deref(), Some("explicit-execution"));
}

#[test]
#[serial_test::serial]
fn execution_config_env_requires_task_id() {
    let previous = set_env_var("WARP_EXECUTION_ID", "parent-execution");
    let parsed = Args::try_parse_from(["warp", "agent", "run"]);
    restore_env_var("WARP_EXECUTION_ID", previous);
    let error = parsed.expect_err("an environment-supplied execution ID requires a task ID");
    assert!(error.to_string().contains("--task-id"));
}

#[test]
#[serial_test::serial]
fn local_run_accepts_inherited_execution_config_env() {
    let previous = set_env_var("WARP_EXECUTION_ID", "parent-execution");
    let parsed = Args::try_parse_from(["warp", "agent", "run", "--prompt", "hello"]);
    restore_env_var("WARP_EXECUTION_ID", previous);
    let parsed = parsed.unwrap();
    let Some(Command::CommandLine(command)) = parsed.command() else {
        panic!("expected a CLI command");
    };
    let CliCommand::Agent(AgentCommand::Run(args)) = command.as_ref() else {
        panic!("expected agent run");
    };
    assert_eq!(args.task_id, None);
    assert_eq!(args.execution_id.as_deref(), Some("parent-execution"));
}

#[test]
#[serial_test::serial]
fn execution_config_launch_ignores_legacy_failure_retention_env() {
    let previous = set_env_var("OZ_IDLE_ON_FAIL", "20m");
    let parsed = Args::try_parse_from([
        "warp",
        "agent",
        "run",
        "--task-id",
        "task",
        "--execution-id",
        "execution",
    ]);
    restore_env_var("OZ_IDLE_ON_FAIL", previous);
    assert!(
        parsed.is_ok(),
        "legacy worker environment must not block the new launch"
    );
}

#[test]
fn agent_run_accepts_git_valid_substituted_branch_override() {
    let base = r#"{"code_forge":"GITHUB","repo_owner":"source","repo_name":"warp","head":{"type":"BRANCH","value":"frozen/prepare"},"clone_from":{"code_forge":"GITHUB","owner":"target","repo":"warp"},"preserve_origin":true}"#;
    let valid = base.replace("frozen/prepare", "release+candidate");
    let args = Args::try_parse_from([
        "warp",
        "agent",
        "run",
        "--task-id",
        "550e8400-e29b-41d4-a716-446655440000",
        "--repository-head-override-json",
        &valid,
    ])
    .unwrap();
    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp agent run` command");
    };
    let CliCommand::Agent(AgentCommand::Run(run_args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp agent run` command");
    };
    assert_eq!(
        run_args.repository_preparation_overrides[0].head,
        RepositoryHeadRef::Branch("release+candidate".to_string())
    );

    for invalid in [
        base.replace(
            ",\"clone_from\":{\"code_forge\":\"GITHUB\",\"owner\":\"target\",\"repo\":\"warp\"}",
            "",
        ),
        base.replace(
            "\"preserve_origin\":true",
            "\"preserve_origin\":true,\"default_branch\":\"main\"",
        ),
    ] {
        assert!(
            invalid.parse::<RepositoryPreparationOverride>().is_err(),
            "{invalid}"
        );
    }
}

#[test]
fn runner_list_accepts_team_uid() {
    let args =
        Args::try_parse_from(["warp", "runner", "list", "--team=team_uid00000000000123"]).unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp runner list` command");
    };
    let CliCommand::Runner(RunnerCommand::List(args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp runner list` command");
    };

    assert_eq!(
        args.team_selection.requested_team_uid(),
        Some("team_uid00000000000123")
    );
}
#[test]
fn agent_run_parses_sparse_repository_substitution() {
    let args = Args::try_parse_from([
        "warp",
        "agent",
        "run",
        "--task-id",
        "550e8400-e29b-41d4-a716-446655440000",
        "--repository-head-override-json",
        r#"{"code_forge":"GITHUB","repo_owner":"warpdotdev","repo_name":"warp","head":{"type":"COMMIT_SHA","value":"0123456789abcdef0123456789abcdef01234567"},"clone_from":{"code_forge":"GITHUB","owner":"warpdotdev","repo":"warp-for-benchmarks"},"preserve_origin":true}"#,
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp agent run` command");
    };
    let CliCommand::Agent(AgentCommand::Run(run_args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp agent run` command");
    };

    let mapped = &run_args.repository_preparation_overrides[0];
    assert_eq!(
        mapped
            .clone_from
            .as_ref()
            .map(|identity| identity.repo_name.as_str()),
        Some("warp-for-benchmarks")
    );
    assert!(mapped.preserve_origin);
    assert_eq!(
        mapped.head,
        RepositoryHeadRef::CommitSha("0123456789abcdef0123456789abcdef01234567".to_string())
    );
}

#[test]
fn agent_run_rejects_malformed_sparse_repository_substitution_payloads() {
    for invalid_override in [
        r#"{"code_forge":"GITHUB","repo_owner":"","repo_name":"warp","head":{"type":"BRANCH","value":"main"}}"#,
        r#"{"code_forge":"GITHUB","repo_owner":"warpdotdev","repo_name":"warp","head":{"type":"COMMIT_SHA","value":"0123456789abcdef0123456789abcdef01234567"},"clone_from":{"code_forge":"GITHUB","owner":"","repo":"target"},"preserve_origin":true}"#,
        r#"{"code_forge":"GITHUB","repo_owner":"warpdotdev","repo_name":"warp","head":{"type":"COMMIT_SHA","value":"0123456789abcdef0123456789abcdef01234567"},"clone_from":{"code_forge":"GITHUB","owner":"warpdotdev","repo":"target"}}"#,
        r#"{"code_forge":"GITHUB","repo_owner":"warpdotdev","repo_name":"warp","head":{"type":"COMMIT_SHA","value":"0123456789abcdef0123456789abcdef01234567"},"preserve_origin":true}"#,
    ] {
        Args::try_parse_from([
            "warp",
            "agent",
            "run",
            "--task-id",
            "550e8400-e29b-41d4-a716-446655440000",
            "--repository-head-override-json",
            invalid_override,
        ])
        .expect_err("invalid repository preparation payload must fail parsing");
    }
}

#[test]
fn agent_run_parses_harness_transport() {
    let parse = |extra: &[&str]| {
        let args = Args::try_parse_from(
            [
                "warp",
                "agent",
                "run",
                "--prompt",
                "hi",
                "--harness",
                "claude",
            ]
            .into_iter()
            .chain(extra.iter().copied()),
        )
        .unwrap();
        let Some(Command::CommandLine(boxed_cmd)) = args.command else {
            panic!("Expected `warp agent run` command");
        };
        let CliCommand::Agent(AgentCommand::Run(run_args)) = *boxed_cmd else {
            panic!("Expected `warp agent run` command");
        };
        run_args
    };

    let default = parse(&[]);
    assert_eq!(default.harness_transport, None);

    let acp = parse(&["--harness-transport", "acp"]);
    assert_eq!(acp.harness_transport, Some(HarnessTransport::Acp));

    let pty = parse(&["--harness-transport", "pty"]);
    assert_eq!(pty.harness_transport, Some(HarnessTransport::Pty));

    Args::try_parse_from([
        "warp",
        "agent",
        "run",
        "--prompt",
        "hi",
        "--harness-transport",
        "telepathy",
    ])
    .expect_err("unknown transports must fail parsing");
}

#[test]
fn runner_name_update_accepts_bare_team_selection() {
    let args = Args::try_parse_from([
        "warp",
        "runner",
        "update",
        "--name",
        "runner-name",
        "--team",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp runner update` command");
    };
    let CliCommand::Runner(RunnerCommand::Update(args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp runner update` command");
    };

    assert!(args.id.is_none());
    assert!(args.team_selection.is_team());
    assert!(args.team_selection.requested_team_uid().is_none());
}

/// Pins that each pair of constants names the same variable under both prefixes. A typo in
/// either half would otherwise go unnoticed until a consumer read the wrong name.
#[test]
fn oz_and_warp_env_var_constants_name_the_same_variables() {
    for (oz_name, warp_name) in [
        (OZ_RUN_ID_ENV, WARP_RUN_ID_ENV),
        (OZ_PARENT_RUN_ID_ENV, WARP_PARENT_RUN_ID_ENV),
        (OZ_CLI_ENV, WARP_CLI_ENV),
        (OZ_HARNESS_ENV, WARP_HARNESS_ENV),
    ] {
        let suffix = oz_name
            .strip_prefix("OZ_")
            .unwrap_or_else(|| panic!("{oz_name} should be OZ_-prefixed"));
        assert_eq!(
            warp_name,
            format!("WARP_{suffix}"),
            "{warp_name} does not correspond to {oz_name}"
        );
    }
}

fn parse_run_cloud(args: &[&str]) -> crate::agent::RunCloudArgs {
    let full: Vec<&str> = std::iter::once("warp")
        .chain(args.iter().copied())
        .collect();
    let parsed = Args::try_parse_from(full).expect("run-cloud args should parse");
    let Some(Command::CommandLine(boxed)) = parsed.command else {
        panic!("Expected a CLI command");
    };
    match *boxed {
        CliCommand::Agent(AgentCommand::RunCloud(args)) => args,
        _ => panic!("Expected `agent run-cloud` command"),
    }
}

#[test]
fn agent_run_rejects_empty_or_padded_repository_head_branch() {
    for invalid_branch in ["", " main", "main "] {
        let head_override = format!(
            r#"{{"code_forge":"GITHUB","repo_owner":"warpdotdev","repo_name":"warp","head":{{"type":"BRANCH","value":"{invalid_branch}"}}}}"#
        );

        Args::try_parse_from([
            "warp",
            "agent",
            "run",
            "--task-id",
            "550e8400-e29b-41d4-a716-446655440000",
            "--repository-head-override-json",
            head_override.as_str(),
        ])
        .expect_err("invalid branch must fail parsing");
    }
}

#[test]
fn run_cloud_help_lists_harness_and_auth_secret_flags() {
    use clap::CommandFactory;
    let mut cmd = <Args as CommandFactory>::command();
    let sub = cmd
        .find_subcommand_mut("agent")
        .expect("agent subcommand exists")
        .find_subcommand_mut("run-cloud")
        .expect("run-cloud subcommand exists");
    let help = sub.render_long_help().to_string();

    assert!(
        help.contains("--harness"),
        "help should list --harness:\n{help}"
    );
    assert!(
        help.contains("--claude-auth-secret"),
        "help should list --claude-auth-secret:\n{help}"
    );
    assert!(
        help.contains("--codex-auth-secret"),
        "help should list --codex-auth-secret:\n{help}"
    );
    assert!(
        help.contains("oz secret create claude api-key"),
        "--claude-auth-secret help should explain how to create a secret:\n{help}"
    );
    assert!(
        help.contains("oz secret create codex api-key"),
        "--codex-auth-secret help should explain how to create a secret:\n{help}"
    );

    // Only GA cloud harnesses are surfaced; gemini/opencode are hidden.
    assert!(
        !help.contains("opencode"),
        "help should not surface the opencode harness (not GA for cloud):\n{help}"
    );
    assert!(
        !help.contains("gemini"),
        "help should not surface the gemini harness (not GA for cloud):\n{help}"
    );

    // Surfaced harness values keep their per-value descriptions.
    assert!(
        help.contains("Use Warp's built-in MAA infrastructure"),
        "help should describe the oz harness value:\n{help}"
    );
    assert!(
        help.contains("Delegate to the `claude` CLI"),
        "help should describe the claude harness value:\n{help}"
    );
    assert!(
        help.contains("Delegate to the `codex` CLI"),
        "help should describe the codex harness value:\n{help}"
    );
}

#[test]
#[serial_test::serial]
fn help_hides_api_key_env_value() {
    const API_KEY: &str = "warp-cli-test-api-key-NOT-REAL";

    let previous_api_key = set_env_var("WARP_API_KEY", API_KEY);

    let mut command = <Args as clap::CommandFactory>::command();
    let top_level_help = command.render_long_help().to_string();
    let runner_help = command
        .find_subcommand_mut("runner")
        .expect("runner subcommand exists")
        .render_long_help()
        .to_string();
    let args = Args::try_parse_from(["warp", "whoami"]).expect("API key env var should parse");

    restore_env_var("WARP_API_KEY", previous_api_key);

    for help in [&top_level_help, &runner_help] {
        assert!(
            help.contains("WARP_API_KEY"),
            "help should identify the API key environment variable:\n{help}"
        );
        assert!(
            !help.contains(API_KEY),
            "help should not reveal the API key environment value:\n{help}"
        );
    }
    assert_eq!(args.api_key().map(String::as_str), Some(API_KEY));
}

#[test]
fn run_cloud_accepts_claude_auth_secret() {
    let args = parse_run_cloud(&[
        "agent",
        "run-cloud",
        "--prompt",
        "hi",
        "--harness",
        "claude",
        "--claude-auth-secret",
        "my-secret",
    ]);
    assert_eq!(args.harness, Harness::Claude);
    assert_eq!(args.claude_auth_secret.as_deref(), Some("my-secret"));
    args.validate_auth_secrets()
        .expect("claude secret with claude harness is valid");
}

#[test]
fn run_cloud_accepts_codex_auth_secret() {
    let args = parse_run_cloud(&[
        "agent",
        "run-cloud",
        "--prompt",
        "hi",
        "--harness",
        "codex",
        "--codex-auth-secret",
        "my-secret",
    ]);
    assert_eq!(args.harness, Harness::Codex);
    assert_eq!(args.codex_auth_secret.as_deref(), Some("my-secret"));
    args.validate_auth_secrets()
        .expect("codex secret with codex harness is valid");
}

#[test]
fn run_cloud_rejects_claude_auth_secret_without_claude_harness() {
    let args = parse_run_cloud(&[
        "agent",
        "run-cloud",
        "--prompt",
        "hi",
        "--claude-auth-secret",
        "my-secret",
    ]);
    let err = args
        .validate_auth_secrets()
        .expect_err("claude secret requires --harness claude");
    assert!(err.contains("--claude-auth-secret"), "got: {err}");
}

#[test]
fn run_cloud_rejects_codex_auth_secret_without_codex_harness() {
    let args = parse_run_cloud(&[
        "agent",
        "run-cloud",
        "--prompt",
        "hi",
        "--codex-auth-secret",
        "my-secret",
    ]);
    let err = args
        .validate_auth_secrets()
        .expect_err("codex secret requires --harness codex");
    assert!(err.contains("--codex-auth-secret"), "got: {err}");
}

fn set_env_var(name: &str, value: &str) -> Option<OsString> {
    let previous = std::env::var_os(name);
    // Safety: tests that mutate process environment are marked `serial` so we
    // do not race with other environment readers/writers in this crate.
    unsafe { std::env::set_var(name, value) };
    previous
}

fn restore_env_var(name: &str, previous: Option<OsString>) {
    match previous {
        // Safety: tests that mutate process environment are marked `serial` so
        // we do not race with other environment readers/writers in this crate.
        Some(value) => unsafe { std::env::set_var(name, value) },
        // Safety: tests that mutate process environment are marked `serial` so
        // we do not race with other environment readers/writers in this crate.
        None => unsafe { std::env::remove_var(name) },
    }
}

fn issue_token_args(args: Args) -> crate::federate::IssueTokenArgs {
    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp federate issue-token` command");
    };
    let CliCommand::Federate(FederateCommand::IssueToken(args)) = *boxed_cmd else {
        panic!("Expected `warp federate issue-token` command");
    };
    args
}

#[test]
#[serial_test::serial]
fn federate_gcp_token_resolves_run_identity_per_invocation() {
    let previous = std::env::var_os(OZ_RUN_ID_ENV);
    restore_env_var(OZ_RUN_ID_ENV, None);
    let argv = [
        "warp",
        "federate",
        "issue-gcp-token",
        "--audience",
        "example.com",
        "--token-type",
        "jwt",
    ];
    let standby = Args::try_parse_from(argv);
    set_env_var(OZ_RUN_ID_ENV, "run-from-env");
    let inherited = Args::try_parse_from(argv);
    let explicit = Args::try_parse_from(argv.into_iter().chain(["--run-id", "run-from-flag"]));
    restore_env_var(OZ_RUN_ID_ENV, previous);

    for (parsed, expected) in [
        (standby, None),
        (inherited, Some("run-from-env")),
        (explicit, Some("run-from-flag")),
    ] {
        let Some(Command::CommandLine(command)) = parsed.unwrap().command else {
            panic!("expected a CLI command");
        };
        let CliCommand::Federate(FederateCommand::IssueGcpToken(args)) = *command else {
            panic!("expected a GCP token command");
        };
        assert_eq!(args.run_id.as_deref(), expected);
    }
}

#[test]
#[serial_test::serial]
fn federate_issue_token_reads_run_id_from_env() {
    let previous = set_env_var(OZ_RUN_ID_ENV, "run-from-env");

    let parsed = Args::try_parse_from([
        "warp",
        "federate",
        "issue-token",
        "--audience",
        "example.com",
    ]);

    restore_env_var(OZ_RUN_ID_ENV, previous);

    let args = issue_token_args(parsed.expect("OZ_RUN_ID should satisfy --run-id"));
    assert_eq!(args.run_id, "run-from-env");
}

#[test]
#[serial_test::serial]
fn federate_issue_token_explicit_run_id_overrides_env() {
    let previous = set_env_var(OZ_RUN_ID_ENV, "run-from-env");

    let parsed = Args::try_parse_from([
        "warp",
        "federate",
        "issue-token",
        "--run-id",
        "run-from-flag",
        "--audience",
        "example.com",
    ]);

    restore_env_var(OZ_RUN_ID_ENV, previous);

    let args = issue_token_args(parsed.expect("explicit --run-id should parse"));
    assert_eq!(args.run_id, "run-from-flag");
}

#[test]
#[serial_test::serial]
fn federate_issue_token_requires_run_id_without_flag_or_env() {
    let previous = std::env::var_os(OZ_RUN_ID_ENV);
    restore_env_var(OZ_RUN_ID_ENV, None);

    let error = Args::try_parse_from([
        "warp",
        "federate",
        "issue-token",
        "--audience",
        "example.com",
    ])
    .expect_err("missing run ID should fail");

    restore_env_var(OZ_RUN_ID_ENV, previous);

    assert!(error.to_string().contains("--run-id"));
}

#[test]
fn federate_issue_token_handles_all_supported_subject_claims() {
    let supported_claims = [
        "principal",
        "scoped_principal",
        "email",
        "teams",
        "factory_uid",
        "agent_type",
        "environment",
        "agent_name",
        "skill_spec",
        "run_id",
        "host",
    ];
    let mut argv = vec![
        "warp",
        "federate",
        "issue-token",
        "--run-id",
        "run-id",
        "--audience",
        "example.com",
        "--subject-template",
    ];
    argv.extend(supported_claims);

    let args = issue_token_args(
        Args::try_parse_from(argv).expect("all supported subject claims should parse"),
    );
    let parsed_claims: Vec<_> = args
        .subject_template
        .as_deref()
        .expect("subject template should be populated")
        .iter()
        .map(String::as_str)
        .collect();
    assert_eq!(parsed_claims, supported_claims);

    let mut command = <Args as clap::CommandFactory>::command();
    let help = command
        .find_subcommand_mut("federate")
        .expect("federate subcommand exists")
        .find_subcommand_mut("issue-token")
        .expect("issue-token subcommand exists")
        .render_long_help()
        .to_string();
    for claim in supported_claims {
        assert!(
            help.contains(claim),
            "help should document the supported {claim} subject claim:\n{help}"
        );
    }
}
#[test]
fn agent_run_accepts_model() {
    let args = Args::try_parse_from([
        "warp", "agent", "run", "--prompt", "hello", "--model", "gpt-4o",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp agent run` command");
    };
    let CliCommand::Agent(AgentCommand::Run(run_args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp agent run` command");
    };

    assert_eq!(run_args.model.model.as_deref(), Some("gpt-4o"));
}

#[test]
fn agent_run_accepts_team_selection() {
    let args = Args::try_parse_from([
        "warp",
        "agent",
        "run",
        "--prompt",
        "hello",
        "--team=team-uid",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp agent run` command");
    };
    let CliCommand::Agent(AgentCommand::Run(run_args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp agent run` command");
    };

    assert_eq!(
        run_args.team_selection.requested_team_uid(),
        Some("team-uid")
    );
}

#[test]
fn agent_run_accepts_hidden_bedrock_inference_role_flag() {
    let args = Args::try_parse_from([
        "warp",
        "agent",
        "run",
        "--prompt",
        "hello",
        "--bedrock-inference-role",
        "arn:aws:iam::123456789012:role/test",
        "--bedrock-role-region",
        "us-east-1",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp agent run` command");
    };
    let CliCommand::Agent(AgentCommand::Run(run_args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp agent run` command");
    };

    assert_eq!(
        run_args.bedrock_inference_role.as_deref(),
        Some("arn:aws:iam::123456789012:role/test")
    );
    assert_eq!(run_args.bedrock_role_region.as_deref(), Some("us-east-1"));
}

#[test]
fn agent_run_rejects_bedrock_inference_role_without_region() {
    let err = Args::try_parse_from([
        "warp",
        "agent",
        "run",
        "--prompt",
        "hello",
        "--bedrock-inference-role",
        "arn:aws:iam::123456789012:role/test",
    ])
    .expect_err("--bedrock-inference-role must require --bedrock-role-region");
    assert!(
        err.to_string().contains("--bedrock-role-region"),
        "expected error to reference --bedrock-role-region, got: {err}"
    );
}

#[test]
fn agent_run_rejects_bedrock_role_region_without_role() {
    let err = Args::try_parse_from([
        "warp",
        "agent",
        "run",
        "--prompt",
        "hello",
        "--bedrock-role-region",
        "us-east-1",
    ])
    .expect_err("--bedrock-role-region must require --bedrock-inference-role");
    assert!(
        err.to_string().contains("--bedrock-inference-role"),
        "expected error to reference --bedrock-inference-role, got: {err}"
    );
}

#[test]
fn agent_run_parses_repeated_repository_head_override_json() {
    let args = Args::try_parse_from([
        "warp",
        "agent",
        "run",
        "--task-id",
        "550e8400-e29b-41d4-a716-446655440000",
        "--repository-head-override-json",
        r#"{"code_forge":"GITHUB","repo_owner":"warpdotdev","repo_name":"warp","head":{"type":"COMMIT_SHA","value":"0123456789abcdef0123456789abcdef01234567"}}"#,
        "--repository-head-override-json",
        r#"{"code_forge":"GITLAB","repo_owner":"platform/backend","repo_name":"api","head":{"type":"BRANCH","value":"develop"}}"#,
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp agent run` command");
    };
    let CliCommand::Agent(AgentCommand::Run(run_args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp agent run` command");
    };

    assert_eq!(run_args.repository_preparation_overrides.len(), 2);
    assert_eq!(
        run_args.repository_preparation_overrides[0].code_forge,
        RepositoryForge::GitHub
    );
    assert_eq!(
        run_args.repository_preparation_overrides[0].head,
        RepositoryHeadRef::CommitSha("0123456789abcdef0123456789abcdef01234567".to_string())
    );
    assert_eq!(
        run_args.repository_preparation_overrides[1].code_forge,
        RepositoryForge::GitLab
    );
    assert_eq!(
        run_args.repository_preparation_overrides[1].repo_owner,
        "platform/backend"
    );
    assert_eq!(
        run_args.repository_preparation_overrides[1].head,
        RepositoryHeadRef::Branch("develop".to_string())
    );
}

#[test]
fn agent_run_parses_remove_repository_origins_without_head_overrides() {
    let args = Args::try_parse_from([
        "warp",
        "agent",
        "run",
        "--task-id",
        "550e8400-e29b-41d4-a716-446655440000",
        "--remove-repository-origins",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp agent run` command");
    };
    let CliCommand::Agent(AgentCommand::Run(run_args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp agent run` command");
    };

    assert!(run_args.remove_repository_origins);
}

#[test]
fn agent_run_preserves_repository_origins_by_default() {
    let args = Args::try_parse_from([
        "warp",
        "agent",
        "run",
        "--task-id",
        "550e8400-e29b-41d4-a716-446655440000",
        "--repository-head-override-json",
        r#"{"code_forge":"GITHUB","repo_owner":"warpdotdev","repo_name":"warp","head":{"type":"BRANCH","value":"main"}}"#,
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp agent run` command");
    };
    let CliCommand::Agent(AgentCommand::Run(run_args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp agent run` command");
    };

    assert!(!run_args.remove_repository_origins);
}

#[test]
fn agent_run_rejects_invalid_exact_repository_sha() {
    for invalid_sha in [
        "0123456789abcdef0123456789abcdef0123456",
        "0123456789abcdef0123456789abcdef012345678",
        "0123456789abcdef0123456789abcdef0123456A",
    ] {
        let head_override = format!(
            r#"{{"code_forge":"GITHUB","repo_owner":"warpdotdev","repo_name":"warp","head":{{"type":"COMMIT_SHA","value":"{invalid_sha}"}}}}"#
        );
        let err = Args::try_parse_from([
            "warp",
            "agent",
            "run",
            "--task-id",
            "550e8400-e29b-41d4-a716-446655440000",
            "--repository-head-override-json",
            head_override.as_str(),
        ])
        .expect_err("invalid commit SHA must fail parsing");
        assert!(
            err.to_string()
                .contains("exact 40-character lowercase hexadecimal SHA"),
            "unexpected parse error: {err}"
        );
    }
}

#[test]
fn agent_run_rejects_invalid_repository_head_override_shape() {
    for invalid_override in [
        r#"{"code_forge":"github","repo_owner":"warpdotdev","repo_name":"warp","head":{"type":"COMMIT_SHA","value":"0123456789abcdef0123456789abcdef01234567"}}"#,
        r#"{"code_forge":"GITHUB","repo_owner":"warpdotdev","repo_name":"warp","head":{"type":"NAMED_REF","value":"main"}}"#,
        r#"{"code_forge":"GITHUB","repo_owner":"warpdotdev","repo_name":"warp","head":{"type":"BRANCH","value":"main"},"unexpected":true}"#,
    ] {
        Args::try_parse_from([
            "warp",
            "agent",
            "run",
            "--task-id",
            "550e8400-e29b-41d4-a716-446655440000",
            "--repository-head-override-json",
            invalid_override,
        ])
        .expect_err("invalid repository head override JSON must fail parsing");
    }
}

#[test]
fn model_list_parses() {
    let args = Args::try_parse_from(["warp", "model", "list"]).unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp model list` command");
    };
    let CliCommand::Model(model_cmd) = boxed_cmd.as_ref() else {
        panic!("Expected `warp model` command");
    };
    let crate::model::ModelCommand::List(list_args) = model_cmd;
    assert_eq!(list_args.team_selection.team, None);
}

#[test]
fn model_list_accepts_team_selection() {
    let args =
        Args::try_parse_from(["warp", "model", "list", "--team=team_uid00000000000123"]).unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp model list` command");
    };
    let CliCommand::Model(crate::model::ModelCommand::List(list_args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp model list` command");
    };

    assert_eq!(
        list_args.team_selection.requested_team_uid(),
        Some("team_uid00000000000123")
    );
}

#[test]
fn memory_store_list_parses() {
    let args = Args::try_parse_from(["warp", "memory-store", "list"]).unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp memory-store list` command");
    };
    let CliCommand::MemoryStore(MemoryStoreCommand::List(args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp memory-store` command");
    };
    assert!(args.team_selection.team.is_none());
}

#[test]
fn memory_store_list_accepts_team_selection() {
    let args = Args::try_parse_from(["warp", "memory-store", "list", "--team=team-123"]).unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp memory-store list` command");
    };
    let CliCommand::MemoryStore(MemoryStoreCommand::List(args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp memory-store list` command");
    };

    assert_eq!(args.team_selection.requested_team_uid(), Some("team-123"));
}

#[test]
fn memory_stores_alias_parses() {
    let args = Args::try_parse_from(["warp", "memory-stores", "list"]).unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp memory-stores list` command");
    };
    let CliCommand::MemoryStore(MemoryStoreCommand::List(_)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp memory-stores` alias to parse as memory-store command");
    };
}

#[test]
fn memory_list_parses() {
    let args = Args::try_parse_from(["warp", "memory", "list", "store-123"]).unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp memory list` command");
    };
    let CliCommand::Memory(MemoryCommand::List(args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp memory list` command");
    };

    assert_eq!(args.store_uid, "store-123");
}

#[test]
fn memory_store_get_parses() {
    let args = Args::try_parse_from(["warp", "memory-store", "get", "store-123"]).unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp memory-store get` command");
    };
    let CliCommand::MemoryStore(MemoryStoreCommand::Get(args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp memory-store get` command");
    };

    assert_eq!(args.store_uid, "store-123");
}

#[test]
fn memory_store_get_store_alias_parses() {
    let args = Args::try_parse_from(["warp", "memory-store", "get-store", "store-123"]).unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp memory-store get-store` command");
    };
    let CliCommand::MemoryStore(MemoryStoreCommand::Get(args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp memory-store get-store` alias to parse as get command");
    };

    assert_eq!(args.store_uid, "store-123");
}

#[test]
fn memory_store_update_parses() {
    let args = Args::try_parse_from([
        "warp",
        "memory-store",
        "update",
        "store-123",
        "--description",
        "team memory store",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp memory-store update` command");
    };
    let CliCommand::MemoryStore(MemoryStoreCommand::Update(args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp memory-store update` command");
    };

    assert_eq!(args.store_uid, "store-123");
    assert_eq!(args.description.as_deref(), Some("team memory store"));
}

#[test]
fn memory_store_update_store_alias_parses() {
    let args = Args::try_parse_from([
        "warp",
        "memory-store",
        "update-store",
        "store-123",
        "--description",
        "team memory store",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp memory-store update-store` command");
    };
    let CliCommand::MemoryStore(MemoryStoreCommand::Update(args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp memory-store update-store` alias to parse as update command");
    };

    assert_eq!(args.store_uid, "store-123");
    assert_eq!(args.description.as_deref(), Some("team memory store"));
}

#[test]
fn memory_create_parses() {
    let args = Args::try_parse_from([
        "warp",
        "memory",
        "create",
        "store-123",
        "--content",
        "remember this",
        "--reason",
        "manual note",
        "--version",
        "v1",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp memory create` command");
    };
    let CliCommand::Memory(MemoryCommand::Create(args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp memory create` command");
    };

    assert_eq!(args.store_uid, "store-123");
    assert_eq!(args.content, "remember this");
    assert_eq!(args.reason, "manual note");
    assert_eq!(args.version.as_deref(), Some("v1"));
}

#[test]
fn memory_update_parses() {
    let args = Args::try_parse_from([
        "warp",
        "memory",
        "update",
        "memory-123",
        "--store",
        "store-123",
        "--content",
        "updated memory",
        "--reason",
        "manual edit",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp memory update` command");
    };
    let CliCommand::Memory(MemoryCommand::Update(args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp memory update` command");
    };

    assert_eq!(args.memory_uid, "memory-123");
    assert_eq!(args.store_uid, "store-123");
    assert_eq!(args.content, "updated memory");
    assert_eq!(args.reason, "manual edit");
}

#[test]
fn memory_delete_parses() {
    let args = Args::try_parse_from([
        "warp",
        "memory",
        "delete",
        "memory-123",
        "--store",
        "store-123",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp memory delete` command");
    };
    let CliCommand::Memory(MemoryCommand::Delete(args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp memory delete` command");
    };

    assert_eq!(args.memory_uid, "memory-123");
    assert_eq!(args.store_uid, "store-123");
}

#[test]
fn memory_versions_parses() {
    let args = Args::try_parse_from([
        "warp",
        "memory",
        "versions",
        "memory-123",
        "--store",
        "store-123",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp memory versions` command");
    };
    let CliCommand::Memory(MemoryCommand::Versions(args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp memory versions` command");
    };

    assert_eq!(args.memory_uid, "memory-123");
    assert_eq!(args.store_uid, "store-123");
}

#[test]
fn legacy_memory_store_memory_commands_are_rejected() {
    for command in [
        "list-memories",
        "memories",
        "create-memory",
        "add-memory",
        "update-memory",
        "edit-memory",
        "delete-memory",
        "remove-memory",
        "list-versions",
        "versions",
    ] {
        let err = Args::try_parse_from(["warp", "memory-store", command, "memory-123"])
            .expect_err("legacy memory-store memory command should not parse");
        assert_eq!(err.kind(), clap::error::ErrorKind::InvalidSubcommand);
    }
}

#[test]
fn api_key_before_subcommand_parses() {
    // Regression test: `warp --api-key KEY <subcommand>` should work.
    // Previously the top-level [URLS] positional would swallow the subcommand
    // when --api-key preceded it.
    let args = Args::try_parse_from(["warp", "--api-key", "test-key", "login"]).unwrap();

    assert_eq!(args.api_key(), Some(&"test-key".to_string()));
    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp login` command");
    };
    assert!(matches!(boxed_cmd.as_ref(), CliCommand::Login));
}

#[test]
fn debug_before_subcommand_parses() {
    // Regression test: `warp --debug <subcommand>` should work.
    // Global flags like --debug must not prevent subcommand detection.
    let args = Args::try_parse_from(["warp", "--debug", "login"]).unwrap();

    assert!(args.debug());
    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp login` command");
    };
    assert!(matches!(boxed_cmd.as_ref(), CliCommand::Login));
}

#[test]
fn multiple_global_flags_before_subcommand_parse() {
    // Both --api-key and --debug before the subcommand should work.
    let args = Args::try_parse_from(["warp", "--api-key", "test-key", "--debug", "login"]).unwrap();

    assert_eq!(args.api_key(), Some(&"test-key".to_string()));
    assert!(args.debug());
    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp login` command");
    };
    assert!(matches!(boxed_cmd.as_ref(), CliCommand::Login));
}

#[test]
fn login_parses() {
    let args = Args::try_parse_from(["warp", "login"]).unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp login` command");
    };

    assert!(matches!(boxed_cmd.as_ref(), CliCommand::Login));
}

#[test]
fn logout_parses() {
    let args = Args::try_parse_from(["warp", "logout"]).unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp logout` command");
    };

    assert!(matches!(boxed_cmd.as_ref(), CliCommand::Logout));
}

#[test]
fn agent_run_accepts_file() {
    let args = Args::try_parse_from([
        "warp",
        "agent",
        "run",
        "--prompt",
        "hello",
        "--file",
        "config.yaml",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp agent run` command");
    };
    let CliCommand::Agent(AgentCommand::Run(run_args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp agent run` command");
    };

    assert_eq!(
        run_args.config_file.file.as_ref().and_then(|p| p.to_str()),
        Some("config.yaml")
    );
}

#[test]
fn agent_run_accepts_idle_on_complete_flag() {
    let args = Args::try_parse_from([
        "warp",
        "agent",
        "run",
        "--prompt",
        "hello",
        "--idle-on-complete",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp agent run` command");
    };
    let CliCommand::Agent(AgentCommand::Run(run_args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp agent run` command");
    };

    assert_eq!(
        run_args.idle_on_complete,
        Some(humantime::Duration::from(std::time::Duration::from_secs(
            45 * 60
        )))
    );
}

#[test]
fn agent_run_accepts_idle_on_complete_duration() {
    let args = Args::try_parse_from([
        "warp",
        "agent",
        "run",
        "--prompt",
        "hello",
        "--idle-on-complete",
        "10m",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp agent run` command");
    };
    let CliCommand::Agent(AgentCommand::Run(run_args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp agent run` command");
    };

    assert_eq!(
        run_args.idle_on_complete,
        Some(humantime::Duration::from(std::time::Duration::from_secs(
            10 * 60
        )))
    );
}

#[test]
fn agent_run_accepts_idle_on_fail_flag() {
    let args = Args::try_parse_from([
        "warp",
        "agent",
        "run",
        "--prompt",
        "hello",
        "--idle-on-fail",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp agent run` command");
    };
    let CliCommand::Agent(AgentCommand::Run(run_args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp agent run` command");
    };

    assert_eq!(
        run_args.effective_idle_on_fail(),
        Some(humantime::Duration::from(std::time::Duration::from_secs(
            15 * 60
        )))
    );
}

#[test]
fn agent_run_accepts_idle_on_fail_duration() {
    let args = Args::try_parse_from([
        "warp",
        "agent",
        "run",
        "--prompt",
        "hello",
        "--idle-on-fail",
        "10m",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp agent run` command");
    };
    let CliCommand::Agent(AgentCommand::Run(run_args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp agent run` command");
    };

    assert_eq!(
        run_args.idle_on_fail,
        Some(humantime::Duration::from(std::time::Duration::from_secs(
            10 * 60
        )))
    );
}

#[test]
#[serial_test::serial]
fn agent_run_reads_idle_on_fail_from_env() {
    // Cloud workers deliver the window through the environment rather than the flag, so an
    // older pinned CLI ignores an unknown variable instead of rejecting an unknown argument.
    let previous = set_env_var("OZ_IDLE_ON_FAIL", "20m");

    let parsed = Args::try_parse_from(["warp", "agent", "run", "--prompt", "hello"]);

    restore_env_var("OZ_IDLE_ON_FAIL", previous);

    let args = parsed.expect("OZ_IDLE_ON_FAIL should parse");
    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp agent run` command");
    };
    let CliCommand::Agent(AgentCommand::Run(run_args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp agent run` command");
    };

    assert_eq!(
        run_args.effective_idle_on_fail(),
        Some(humantime::Duration::from(std::time::Duration::from_secs(
            20 * 60
        )))
    );
}

#[test]
#[serial_test::serial]
fn agent_run_idle_on_fail_flag_overrides_env() {
    let previous = set_env_var("OZ_IDLE_ON_FAIL", "20m");

    let parsed = Args::try_parse_from([
        "warp",
        "agent",
        "run",
        "--prompt",
        "hello",
        "--idle-on-fail",
        "3m",
    ]);

    restore_env_var("OZ_IDLE_ON_FAIL", previous);

    let args = parsed.expect("explicit flag should parse");
    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp agent run` command");
    };
    let CliCommand::Agent(AgentCommand::Run(run_args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp agent run` command");
    };

    assert_eq!(
        run_args.effective_idle_on_fail(),
        Some(humantime::Duration::from(std::time::Duration::from_secs(
            3 * 60
        )))
    );
}

#[test]
#[serial_test::serial]
fn agent_run_leaves_idle_on_fail_unset_without_flag_or_env() {
    let previous = std::env::var_os("OZ_IDLE_ON_FAIL");
    restore_env_var("OZ_IDLE_ON_FAIL", None);

    let parsed = Args::try_parse_from(["warp", "agent", "run", "--prompt", "hello"]);

    restore_env_var("OZ_IDLE_ON_FAIL", previous);

    let args = parsed.expect("run without retention should parse");
    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp agent run` command");
    };
    let CliCommand::Agent(AgentCommand::Run(run_args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp agent run` command");
    };

    assert!(run_args.effective_idle_on_fail().is_none());
}

#[test]
fn agent_run_idle_on_fail_is_independent_of_idle_on_complete() {
    // The success and failure lifecycles are separately configured; neither flag implies
    // the other, so a run can keep its session after a failure without keeping it after
    // a successful completion.
    let args = Args::try_parse_from([
        "warp",
        "agent",
        "run",
        "--prompt",
        "hello",
        "--idle-on-fail",
        "5m",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp agent run` command");
    };
    let CliCommand::Agent(AgentCommand::Run(run_args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp agent run` command");
    };

    assert!(run_args.effective_idle_on_fail().is_some());
    assert!(run_args.idle_on_complete.is_none());
}

#[test]
fn agent_run_accepts_skip_initial_turn_with_task_id_and_idle_on_complete() {
    let args = Args::try_parse_from([
        "warp",
        "agent",
        "run",
        "--task-id",
        "abc",
        "--skip-initial-turn",
        "--idle-on-complete",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp agent run` command");
    };
    let CliCommand::Agent(AgentCommand::Run(run_args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp agent run` command");
    };

    assert_eq!(run_args.task_id.as_deref(), Some("abc"));
    assert!(run_args.skip_initial_turn);
    assert!(run_args.idle_on_complete.is_some());
}

#[test]
fn agent_run_rejects_skip_initial_turn_without_idle_on_complete() {
    // Without `--idle-on-complete`, the driver would exit immediately on Success
    // before any follow-up could arrive, defeating the purpose of skip. Pinned at
    // the CLI layer so the invariant fails loudly at parse time instead of at
    // runtime.
    let result = Args::try_parse_from([
        "warp",
        "agent",
        "run",
        "--task-id",
        "abc",
        "--skip-initial-turn",
    ]);

    assert!(
        result.is_err(),
        "--skip-initial-turn without --idle-on-complete should fail to parse"
    );
}

#[test]
fn agent_run_rejects_skip_initial_turn_without_task_id() {
    // `--skip-initial-turn` is only meaningful on the server-side prompt path,
    // which requires `--task-id`.
    let result = Args::try_parse_from([
        "warp",
        "agent",
        "run",
        "--prompt",
        "hello",
        "--skip-initial-turn",
        "--idle-on-complete",
    ]);

    assert!(
        result.is_err(),
        "--skip-initial-turn without --task-id should fail to parse"
    );
}

#[test]
fn agent_run_accepts_snapshot_flags() {
    let args = Args::try_parse_from([
        "warp",
        "agent",
        "run",
        "--prompt",
        "hello",
        "--no-snapshot",
        "--snapshot-upload-timeout",
        "90s",
        "--snapshot-script-timeout",
        "45s",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp agent run` command");
    };
    let CliCommand::Agent(AgentCommand::Run(run_args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp agent run` command");
    };

    assert!(run_args.snapshot.no_snapshot);
    assert_eq!(
        run_args.snapshot.snapshot_upload_timeout,
        Some(humantime::Duration::from(std::time::Duration::from_secs(
            90
        )))
    );
    assert_eq!(
        run_args.snapshot.snapshot_script_timeout,
        Some(humantime::Duration::from(std::time::Duration::from_secs(
            45
        )))
    );
}
#[test]
fn agent_run_cloud_accepts_file_short_flag() {
    let args = Args::try_parse_from([
        "warp",
        "agent",
        "run-cloud",
        "--prompt",
        "hello",
        "-f",
        "config.json",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp agent run-cloud` command");
    };
    let CliCommand::Agent(AgentCommand::RunCloud(run_args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp agent run-cloud` command");
    };

    assert_eq!(
        run_args.config_file.file.as_ref().and_then(|p| p.to_str()),
        Some("config.json")
    );
}

#[test]
fn agent_run_cloud_accepts_model() {
    let args = Args::try_parse_from([
        "warp",
        "agent",
        "run-cloud",
        "--prompt",
        "hello",
        "--model",
        "gpt-4o",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp agent run-cloud` command");
    };
    let CliCommand::Agent(AgentCommand::RunCloud(run_args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp agent run-cloud` command");
    };

    assert_eq!(run_args.model.model.as_deref(), Some("gpt-4o"));
}

#[test]
fn agent_run_cloud_accepts_agent_flag() {
    let args = Args::try_parse_from([
        "warp",
        "agent",
        "run-cloud",
        "--prompt",
        "hello",
        "--agent",
        "agent_123",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp agent run-cloud` command");
    };
    let CliCommand::Agent(AgentCommand::RunCloud(run_args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp agent run-cloud` command");
    };

    assert_eq!(run_args.agent_uid.as_deref(), Some("agent_123"));
}

#[test]
fn agent_run_cloud_accepts_mcp() {
    let uuid = uuid::Uuid::parse_str("550e8400-e29b-41d4-a716-446655440000").unwrap();

    let args = Args::try_parse_from([
        "warp",
        "agent",
        "run-cloud",
        "--prompt",
        "hello",
        "--mcp",
        "550e8400-e29b-41d4-a716-446655440000",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp agent run-cloud` command");
    };
    let CliCommand::Agent(AgentCommand::RunCloud(run_args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp agent run-cloud` command");
    };

    assert!(matches!(
        run_args.mcp_specs.as_slice(),
        [crate::mcp::MCPSpec::Uuid(parsed_uuid)] if *parsed_uuid == uuid
    ));
}

#[test]
fn agent_run_cloud_accepts_run_ambient_alias() {
    // Ensure backwards compatibility: run-ambient should still work as an alias
    let args = Args::try_parse_from(["warp", "agent", "run-ambient", "--prompt", "hello"]).unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp agent run-ambient` (alias) command");
    };
    let CliCommand::Agent(AgentCommand::RunCloud(_)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp agent run-ambient` to parse as RunCloud");
    };
}

#[test]
fn agent_update_rejects_conflicting_remove_flags() {
    let result = Args::try_parse_from([
        "warp",
        "agent",
        "update",
        "agent_123",
        "--description",
        "new",
        "--remove-description",
    ]);

    assert!(result.is_err());
}

#[test]
fn agent_update_rejects_prompt_and_remove_prompt() {
    let result = Args::try_parse_from([
        "warp",
        "agent",
        "update",
        "agent_123",
        "--prompt",
        "new prompt",
        "--remove-prompt",
    ]);

    assert!(result.is_err());
}

fn parse_agent_update(args: &[&str]) -> crate::agent::AgentUpdateArgs {
    let full: Vec<&str> = std::iter::once("warp")
        .chain(std::iter::once("agent"))
        .chain(std::iter::once("update"))
        .chain(args.iter().copied())
        .collect();
    let parsed = Args::try_parse_from(full).expect("agent update args should parse");
    let Some(Command::CommandLine(boxed)) = parsed.command else {
        panic!("Expected a CLI command");
    };
    match *boxed {
        CliCommand::Agent(AgentCommand::Update(args)) => args,
        _ => panic!("Expected `agent update` command"),
    }
}

#[test]
fn agent_update_accepts_prompt_replacement() {
    let args = parse_agent_update(&["agent_123", "--prompt", "new prompt"]);
    assert_eq!(args.prompt.as_deref(), Some("new prompt"));
    assert!(!args.remove_prompt);
}

#[test]
fn agent_update_accepts_remove_prompt() {
    let args = parse_agent_update(&["agent_123", "--remove-prompt"]);
    assert!(args.prompt.is_none());
    assert!(args.remove_prompt);
}

#[test]
fn agent_update_leaves_prompt_unset_when_neither_flag_passed() {
    let args = parse_agent_update(&["agent_123", "--name", "renamed"]);
    assert!(args.prompt.is_none());
    assert!(!args.remove_prompt);
}

#[test]
fn agent_create_accepts_prompt() {
    let parsed = Args::try_parse_from([
        "warp",
        "agent",
        "create",
        "--name",
        "agent",
        "--prompt",
        "base prompt",
    ])
    .unwrap();
    let Some(Command::CommandLine(boxed)) = parsed.command else {
        panic!("Expected a CLI command");
    };
    let CliCommand::Agent(AgentCommand::Create(args)) = boxed.as_ref() else {
        panic!("Expected `agent create` command");
    };

    assert_eq!(args.name, "agent");
    assert_eq!(args.prompt.as_deref(), Some("base prompt"));
}

#[test]
fn agent_list_accepts_team_selection() {
    let parsed = Args::try_parse_from(["warp", "agent", "list", "--team=team-123"]).unwrap();
    let Some(Command::CommandLine(boxed)) = parsed.command else {
        panic!("Expected a CLI command");
    };
    let CliCommand::Agent(AgentCommand::List(args)) = boxed.as_ref() else {
        panic!("Expected `agent list` command");
    };

    assert_eq!(args.team_selection.requested_team_uid(), Some("team-123"));
}

#[test]
fn agent_create_accepts_team_selection() {
    let parsed = Args::try_parse_from([
        "warp",
        "agent",
        "create",
        "--name",
        "agent",
        "--team=team-123",
    ])
    .unwrap();
    let Some(Command::CommandLine(boxed)) = parsed.command else {
        panic!("Expected a CLI command");
    };
    let CliCommand::Agent(AgentCommand::Create(args)) = boxed.as_ref() else {
        panic!("Expected `agent create` command");
    };

    assert_eq!(args.team_selection.requested_team_uid(), Some("team-123"));
}

#[test]
fn agent_skills_accepts_team_selection() {
    let parsed = Args::try_parse_from(["warp", "agent", "skills", "--team=team-123"]).unwrap();
    let Some(Command::CommandLine(boxed)) = parsed.command else {
        panic!("Expected a CLI command");
    };
    let CliCommand::Agent(AgentCommand::Skills(args)) = boxed.as_ref() else {
        panic!("Expected `agent skills` command");
    };

    assert_eq!(args.team_selection.requested_team_uid(), Some("team-123"));
}

#[test]
fn agent_update_rejects_remove_all_secret_deltas() {
    let result = Args::try_parse_from([
        "warp",
        "agent",
        "update",
        "agent_123",
        "--add-secret",
        "GITHUB_TOKEN",
        "--remove-all-secrets",
    ]);

    assert!(result.is_err());
}

#[test]
fn agent_run_rejects_prompt_and_task_id() {
    let result = Args::try_parse_from([
        "warp",
        "agent",
        "run",
        "--prompt",
        "hello",
        "--task-id",
        "d1b9b002-a8e1-422a-9016-e62490cb6a59",
    ]);
    assert!(result.is_err());
}

#[test]
fn agent_run_rejects_without_prompt_or_task_id() {
    let result = Args::try_parse_from(["warp", "agent", "run", "--model", "gpt-4o"]);
    assert!(result.is_err());
    let err = result.unwrap_err();
    let err_str = err.to_string();
    assert!(err_str.contains("prompt_group") || err_str.contains("required"));
}

#[test]
fn agent_run_accepts_prompt_only() {
    let args = Args::try_parse_from(["warp", "agent", "run", "--prompt", "hello"]).unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp agent run` command");
    };
    let CliCommand::Agent(AgentCommand::Run(run_args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp agent run` command");
    };

    assert_eq!(run_args.prompt_arg.prompt.as_deref(), Some("hello"));
    assert!(run_args.prompt_arg.saved_prompt.is_none());
    assert!(run_args.skill.is_none());
    assert!(run_args.task_id.is_none());
}

#[test]
fn agent_run_accepts_saved_prompt_only() {
    let args = Args::try_parse_from(["warp", "agent", "run", "--saved-prompt", "sp-123"]).unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp agent run` command");
    };
    let CliCommand::Agent(AgentCommand::Run(run_args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp agent run` command");
    };

    assert!(run_args.prompt_arg.prompt.is_none());
    assert_eq!(run_args.prompt_arg.saved_prompt.as_deref(), Some("sp-123"));
    assert!(run_args.skill.is_none());
    assert!(run_args.task_id.is_none());
}

#[test]
fn agent_run_accepts_skill_only() {
    let args = Args::try_parse_from(["warp", "agent", "run", "--skill", "my-skill"]).unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp agent run` command");
    };
    let CliCommand::Agent(AgentCommand::Run(run_args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp agent run` command");
    };

    assert!(run_args.prompt_arg.prompt.is_none());
    assert!(run_args.skill.is_some());
    assert!(run_args.task_id.is_none());
}

#[test]
fn agent_run_accepts_task_id_only() {
    let args = Args::try_parse_from(["warp", "agent", "run", "--task-id", "tid-456"]).unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp agent run` command");
    };
    let CliCommand::Agent(AgentCommand::Run(run_args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp agent run` command");
    };

    assert!(run_args.prompt_arg.prompt.is_none());
    assert!(run_args.skill.is_none());
    assert_eq!(run_args.task_id.as_deref(), Some("tid-456"));
}

#[test]
fn agent_run_accepts_prompt_and_skill() {
    let args = Args::try_parse_from([
        "warp", "agent", "run", "--prompt", "do stuff", "--skill", "my-skill",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp agent run` command");
    };
    let CliCommand::Agent(AgentCommand::Run(run_args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp agent run` command");
    };

    assert_eq!(run_args.prompt_arg.prompt.as_deref(), Some("do stuff"));
    assert!(run_args.skill.is_some());
}

#[test]
fn agent_run_accepts_saved_prompt_and_skill() {
    let args = Args::try_parse_from([
        "warp",
        "agent",
        "run",
        "--saved-prompt",
        "sp-1",
        "--skill",
        "my-skill",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp agent run` command");
    };
    let CliCommand::Agent(AgentCommand::Run(run_args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp agent run` command");
    };

    assert_eq!(run_args.prompt_arg.saved_prompt.as_deref(), Some("sp-1"));
    assert!(run_args.skill.is_some());
}

#[test]
fn agent_run_rejects_saved_prompt_and_task_id() {
    let result = Args::try_parse_from([
        "warp",
        "agent",
        "run",
        "--saved-prompt",
        "sp-1",
        "--task-id",
        "tid-1",
    ]);
    assert!(result.is_err());
}

#[test]
fn agent_run_rejects_file_and_task_id() {
    let result = Args::try_parse_from([
        "warp",
        "agent",
        "run",
        "--task-id",
        "tid-1",
        "--file",
        "config.yaml",
    ]);
    assert!(result.is_err());
}

#[test]
fn agent_run_accepts_skill_and_task_id() {
    let args = Args::try_parse_from([
        "warp",
        "agent",
        "run",
        "--skill",
        "my-skill",
        "--task-id",
        "tid-1",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp agent run` command");
    };
    let CliCommand::Agent(AgentCommand::Run(run_args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp agent run` command");
    };

    assert!(run_args.prompt_arg.prompt.is_none());
    assert!(run_args.skill.is_some());
    assert_eq!(run_args.task_id.as_deref(), Some("tid-1"));
}

#[test]
fn agent_run_rejects_prompt_and_saved_prompt() {
    let result = Args::try_parse_from([
        "warp",
        "agent",
        "run",
        "--prompt",
        "hello",
        "--saved-prompt",
        "sp-1",
    ]);
    assert!(result.is_err());
}

#[test]
fn schedule_create_accepts_file() {
    let args = Args::try_parse_from([
        "warp",
        "schedule",
        "create",
        "--name",
        "test",
        "--cron",
        "0 9 * * 1",
        "--prompt",
        "hello",
        "--file",
        "schedule.yml",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp schedule create` command");
    };
    let CliCommand::Schedule(schedule_cmd) = boxed_cmd.as_ref() else {
        panic!("Expected `warp schedule create` command");
    };

    let Some(ScheduleSubcommand::Create(create_args)) = schedule_cmd.subcommand() else {
        panic!("Expected `warp schedule create` subcommand");
    };

    assert_eq!(
        create_args
            .config_file
            .file
            .as_ref()
            .and_then(|p| p.to_str()),
        Some("schedule.yml")
    );
}

#[test]
fn schedule_resume_alias_parses_as_unpause() {
    let args = Args::try_parse_from(["warp", "schedule", "resume", "schedule-id"]).unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp schedule resume` command");
    };
    let CliCommand::Schedule(schedule_cmd) = boxed_cmd.as_ref() else {
        panic!("Expected `warp schedule resume` command");
    };

    let Some(ScheduleSubcommand::Unpause(unpause_args)) = schedule_cmd.subcommand() else {
        panic!("Expected `warp schedule resume` to parse as `unpause`");
    };

    assert_eq!(unpause_args.schedule_id, "schedule-id");
}

#[test]
fn artifact_upload_accepts_run_id() {
    let args = Args::try_parse_from([
        "warp",
        "artifact",
        "upload",
        "path/to/file.json",
        "--run-id",
        "run-123",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp artifact upload` command");
    };
    let CliCommand::Artifact(ArtifactCommand::Upload(args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp artifact upload` command");
    };

    assert_eq!(args.path.to_str(), Some("path/to/file.json"));
    assert_eq!(args.run_id.as_deref(), Some("run-123"));
    assert_eq!(args.conversation_id, None);
}

#[test]
fn artifact_help_hides_upload_but_keeps_download_visible() {
    warp_core::features::mark_initialized();

    let mut command = Args::clap_command();
    command.build();

    let artifact = command
        .find_subcommand("artifact")
        .expect("artifact subcommand should exist");
    let upload = artifact
        .find_subcommand("upload")
        .expect("upload subcommand should exist");
    let download = artifact
        .find_subcommand("download")
        .expect("download subcommand should exist");
    let get = artifact
        .find_subcommand("get")
        .expect("get subcommand should exist");

    assert!(upload.is_hide_set());
    assert!(!get.is_hide_set());
    assert!(!download.is_hide_set());

    let visible_subcommands: Vec<_> = artifact
        .get_subcommands()
        .filter(|subcommand| !subcommand.is_hide_set())
        .map(|subcommand| subcommand.get_name())
        .collect();
    assert!(visible_subcommands.contains(&"get"));

    assert!(visible_subcommands.contains(&"download"));
    assert!(!visible_subcommands.contains(&"upload"));
}

#[test]
fn raw_command_keeps_message_visible_before_runtime_help_customization() {
    let mut command = <Args as clap::CommandFactory>::command();
    command.build();

    let run = command
        .find_subcommand("run")
        .expect("run subcommand should exist");
    let message = run
        .find_subcommand("message")
        .expect("message subcommand should exist");

    assert!(!message.is_hide_set());

    let visible_subcommands: Vec<_> = run
        .get_subcommands()
        .filter(|subcommand| !subcommand.is_hide_set())
        .map(|subcommand| subcommand.get_name())
        .collect();

    assert!(visible_subcommands.contains(&"message"));
}

#[test]
fn artifact_upload_accepts_run_id_and_description() {
    let args = Args::try_parse_from([
        "warp",
        "artifact",
        "upload",
        "path/to/file.json",
        "--run-id",
        "run-123",
        "--description",
        "Test artifact",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp artifact upload` command");
    };
    let CliCommand::Artifact(ArtifactCommand::Upload(args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp artifact upload` command");
    };

    assert_eq!(args.run_id.as_deref(), Some("run-123"));
    assert_eq!(args.conversation_id, None);
    assert_eq!(args.description.as_deref(), Some("Test artifact"));
}

#[test]
fn artifact_upload_accepts_conversation_id_and_description() {
    let args = Args::try_parse_from([
        "warp",
        "artifact",
        "upload",
        "path/to/file.json",
        "--conversation-id",
        "conversation-123",
        "--description",
        "Test artifact",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp artifact upload` command");
    };
    let CliCommand::Artifact(ArtifactCommand::Upload(args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp artifact upload` command");
    };

    assert_eq!(args.path.to_str(), Some("path/to/file.json"));
    assert_eq!(args.run_id, None);
    assert_eq!(args.conversation_id.as_deref(), Some("conversation-123"));
    assert_eq!(args.description.as_deref(), Some("Test artifact"));
}

#[test]
fn artifact_upload_accepts_missing_association_target_for_env_fallback() {
    let args = Args::try_parse_from(["warp", "artifact", "upload", "path/to/file.json"]).unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp artifact upload` command");
    };
    let CliCommand::Artifact(ArtifactCommand::Upload(args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp artifact upload` command");
    };

    assert_eq!(args.path.to_str(), Some("path/to/file.json"));
    assert_eq!(args.run_id, None);
    assert_eq!(args.conversation_id, None);
}

#[test]
fn artifact_upload_rejects_both_association_targets() {
    let err = Args::try_parse_from([
        "warp",
        "artifact",
        "upload",
        "path/to/file.json",
        "--run-id",
        "run-123",
        "--conversation-id",
        "conversation-123",
    ])
    .unwrap_err();
    let err = err.to_string();

    assert!(err.contains("--run-id"));
    assert!(err.contains("--conversation-id"));
}

#[test]
fn artifact_download_parses_artifact_id_and_out() {
    let args = Args::try_parse_from([
        "warp",
        "artifact",
        "download",
        "artifact-123",
        "--out",
        "downloads/file.json",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp artifact download` command");
    };
    let CliCommand::Artifact(ArtifactCommand::Download(args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp artifact download` command");
    };

    assert_eq!(args.artifact_uid, "artifact-123");
    assert_eq!(
        args.out.as_ref().and_then(|path| path.to_str()),
        Some("downloads/file.json")
    );
}
#[test]
fn artifact_get_parses_artifact_uid() {
    let args = Args::try_parse_from(["warp", "artifact", "get", "artifact-123"]).unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp artifact get` command");
    };
    let CliCommand::Artifact(ArtifactCommand::Get(args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp artifact get` command");
    };

    assert_eq!(args.artifact_uid, "artifact-123");
}

#[test]
fn integration_create_accepts_file() {
    let args = Args::try_parse_from([
        "warp",
        "integration",
        "create",
        "slack",
        "--file",
        "integration.yml",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp integration create` command");
    };
    let CliCommand::Integration(IntegrationCommand::Create(args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp integration create` command");
    };

    assert_eq!(
        args.config_file.file.as_ref().and_then(|p| p.to_str()),
        Some("integration.yml")
    );
}

#[test]
fn integration_create_accepts_model() {
    let args = Args::try_parse_from([
        "warp",
        "integration",
        "create",
        "slack",
        "--model",
        "gpt-4o",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp integration create` command");
    };
    let CliCommand::Integration(IntegrationCommand::Create(args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp integration create` command");
    };

    assert_eq!(args.model.model.as_deref(), Some("gpt-4o"));
}

#[test]
fn integration_update_accepts_file() {
    let args = Args::try_parse_from([
        "warp",
        "integration",
        "update",
        "slack",
        "--file",
        "integration.json",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp integration update` command");
    };
    let CliCommand::Integration(IntegrationCommand::Update(args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp integration update` command");
    };

    assert_eq!(
        args.config_file.file.as_ref().and_then(|p| p.to_str()),
        Some("integration.json")
    );
}

#[test]
fn integration_update_accepts_model() {
    let args = Args::try_parse_from([
        "warp",
        "integration",
        "update",
        "slack",
        "--model",
        "gpt-4o",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp integration update` command");
    };
    let CliCommand::Integration(IntegrationCommand::Update(args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp integration update` command");
    };

    assert_eq!(args.model.model.as_deref(), Some("gpt-4o"));
}

#[test]
fn integration_create_accepts_mcp_json() {
    let json = r#"{"my-server":{"command":"echo"}}"#;

    let args =
        Args::try_parse_from(["warp", "integration", "create", "slack", "--mcp", json]).unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp integration create` command");
    };
    let CliCommand::Integration(IntegrationCommand::Create(args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp integration create` command");
    };

    assert!(matches!(
        args.mcp_specs.as_slice(),
        [crate::mcp::MCPSpec::Json(parsed_json)] if parsed_json == json
    ));
}

#[test]
fn integration_update_accepts_mcp_json_and_remove_mcp() {
    let json = r#"{"my-server":{"command":"echo"}}"#;

    let args = Args::try_parse_from([
        "warp",
        "integration",
        "update",
        "slack",
        "--mcp",
        json,
        "--remove-mcp",
        "existing",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp integration update` command");
    };
    let CliCommand::Integration(IntegrationCommand::Update(args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp integration update` command");
    };

    assert!(matches!(
        args.mcp_specs.as_slice(),
        [crate::mcp::MCPSpec::Json(parsed_json)] if parsed_json == json
    ));
    assert_eq!(args.remove_mcp, vec!["existing".to_string()]);
}

#[test]
fn schedule_create_accepts_mcp_json() {
    let json = r#"{"my-server":{"command":"echo"}}"#;

    let args = Args::try_parse_from([
        "warp",
        "schedule",
        "create",
        "--name",
        "test",
        "--cron",
        "0 9 * * 1",
        "--prompt",
        "hello",
        "--mcp",
        json,
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp schedule create` command");
    };
    let CliCommand::Schedule(schedule_cmd) = boxed_cmd.as_ref() else {
        panic!("Expected `warp schedule create` command");
    };

    let Some(ScheduleSubcommand::Create(create_args)) = schedule_cmd.subcommand() else {
        panic!("Expected `warp schedule create` subcommand");
    };

    assert!(matches!(
        create_args.mcp_specs.as_slice(),
        [crate::mcp::MCPSpec::Json(parsed_json)] if parsed_json == json
    ));
}

#[test]
fn schedule_create_accepts_team_scope() {
    let args = Args::try_parse_from([
        "warp",
        "schedule",
        "create",
        "--name",
        "test",
        "--cron",
        "0 9 * * 1",
        "--prompt",
        "hello",
        "--team",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp schedule create` command");
    };
    let CliCommand::Schedule(schedule_cmd) = boxed_cmd.as_ref() else {
        panic!("Expected `warp schedule create` command");
    };

    let Some(ScheduleSubcommand::Create(create_args)) = schedule_cmd.subcommand() else {
        panic!("Expected `warp schedule create` subcommand");
    };

    assert!(create_args.scope.is_team());
    assert!(create_args.scope.requested_team_uid().is_none());
    assert!(!create_args.scope.personal);
}

#[test]
fn schedule_create_accepts_team_scope_with_uid() {
    let args = Args::try_parse_from([
        "warp",
        "schedule",
        "create",
        "--name",
        "test",
        "--cron",
        "0 9 * * 1",
        "--prompt",
        "hello",
        "--team=team_uid00000000000123",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp schedule create` command");
    };
    let CliCommand::Schedule(schedule_cmd) = boxed_cmd.as_ref() else {
        panic!("Expected `warp schedule create` command");
    };

    let Some(ScheduleSubcommand::Create(create_args)) = schedule_cmd.subcommand() else {
        panic!("Expected `warp schedule create` subcommand");
    };

    assert!(create_args.scope.is_team());
    assert_eq!(
        create_args.scope.requested_team_uid(),
        Some("team_uid00000000000123")
    );
    assert!(!create_args.scope.personal);
}

#[test]
fn schedule_create_rejects_detached_team_uid() {
    assert!(
        Args::try_parse_from([
            "warp",
            "schedule",
            "create",
            "--name",
            "test",
            "--cron",
            "0 9 * * 1",
            "--prompt",
            "hello",
            "--team",
            "team_uid00000000000123",
        ])
        .is_err()
    );
}

/// `--team` predates taking a uid, so a detached value must still reach the positional it
/// always did rather than being read as the team.
#[test]
fn secret_delete_bare_team_leaves_the_name_positional_alone() {
    warp_core::features::mark_initialized();

    let args = Args::try_parse_from(["warp", "secret", "delete", "--team", "my-secret"]).unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp secret delete` command");
    };
    let CliCommand::Secret(SecretCommand::Delete(delete_args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp secret delete` command");
    };

    assert_eq!(delete_args.name, "my-secret");
    assert!(delete_args.scope.is_team());
    assert!(delete_args.scope.requested_team_uid().is_none());
}

#[test]
fn secret_delete_accepts_team_uid_alongside_the_name_positional() {
    warp_core::features::mark_initialized();

    let args = Args::try_parse_from([
        "warp",
        "secret",
        "delete",
        "--team=team_uid00000000000123",
        "my-secret",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp secret delete` command");
    };
    let CliCommand::Secret(SecretCommand::Delete(delete_args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp secret delete` command");
    };

    assert_eq!(delete_args.name, "my-secret");
    assert_eq!(
        delete_args.scope.requested_team_uid(),
        Some("team_uid00000000000123")
    );
}

#[test]
fn schedule_create_accepts_personal_scope() {
    let args = Args::try_parse_from([
        "warp",
        "schedule",
        "create",
        "--name",
        "test",
        "--cron",
        "0 9 * * 1",
        "--prompt",
        "hello",
        "--personal",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp schedule create` command");
    };
    let CliCommand::Schedule(schedule_cmd) = boxed_cmd.as_ref() else {
        panic!("Expected `warp schedule create` command");
    };

    let Some(ScheduleSubcommand::Create(create_args)) = schedule_cmd.subcommand() else {
        panic!("Expected `warp schedule create` subcommand");
    };

    assert!(!create_args.scope.is_team());
    assert!(create_args.scope.personal);
}

#[test]
fn schedule_create_rejects_multiple_scopes() {
    assert!(
        Args::try_parse_from([
            "warp",
            "schedule",
            "create",
            "--name",
            "test",
            "--cron",
            "0 9 * * 1",
            "--prompt",
            "hello",
            "--team",
            "--personal",
        ])
        .is_err()
    );
}

#[test]
fn schedule_update_accepts_file() {
    let args = Args::try_parse_from([
        "warp",
        "schedule",
        "update",
        "schedule-id",
        "--file",
        "schedule.json",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp schedule update` command");
    };
    let CliCommand::Schedule(schedule_cmd) = boxed_cmd.as_ref() else {
        panic!("Expected `warp schedule update` command");
    };

    let Some(ScheduleSubcommand::Update(update_args)) = schedule_cmd.subcommand() else {
        panic!("Expected `warp schedule update` subcommand");
    };

    assert_eq!(
        update_args
            .config_file
            .file
            .as_ref()
            .and_then(|p| p.to_str()),
        Some("schedule.json")
    );
}

#[test]
fn schedule_update_accepts_mcp_json_and_remove_mcp() {
    let json = r#"{"my-server":{"command":"echo"}}"#;

    let args = Args::try_parse_from([
        "warp",
        "schedule",
        "update",
        "schedule-id",
        "--mcp",
        json,
        "--remove-mcp",
        "existing",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp schedule update` command");
    };
    let CliCommand::Schedule(schedule_cmd) = boxed_cmd.as_ref() else {
        panic!("Expected `warp schedule update` command");
    };

    let Some(ScheduleSubcommand::Update(update_args)) = schedule_cmd.subcommand() else {
        panic!("Expected `warp schedule update` subcommand");
    };

    assert!(matches!(
        update_args.mcp_specs.as_slice(),
        [crate::mcp::MCPSpec::Json(parsed_json)] if parsed_json == json
    ));
    assert_eq!(update_args.remove_mcp, vec!["existing".to_string()]);
}

#[test]
fn environment_image_list_parses() {
    let args = Args::try_parse_from(["warp", "environment", "image", "list"]).unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp environment image list` command");
    };
    let CliCommand::Environment(EnvironmentCommand::Image(image_cmd)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp environment image` command");
    };

    assert!(matches!(image_cmd, ImageCommand::List));
}
fn parse_environment_list(args: &[&str]) -> crate::scope::ObjectScope {
    let full_args = std::iter::once("warp")
        .chain(["environment", "list"])
        .chain(args.iter().copied());
    let args = Args::try_parse_from(full_args).expect("environment list args should parse");

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp environment list` command");
    };
    let CliCommand::Environment(EnvironmentCommand::List { scope }) = boxed_cmd.as_ref() else {
        panic!("Expected `warp environment list` command");
    };
    scope.clone()
}

#[test]
fn environment_list_parses_scope_filters() {
    let all = parse_environment_list(&[]);
    let sole_team = parse_environment_list(&["--team"]);
    let explicit_team = parse_environment_list(&["--team=123"]);
    let personal = parse_environment_list(&["--personal"]);

    assert_eq!(all.team_selection.team, None);
    assert!(!all.personal);
    assert_eq!(sole_team.team_selection.team, Some(None));
    assert!(!sole_team.personal);
    assert_eq!(
        explicit_team.team_selection.team,
        Some(Some("123".to_string()))
    );
    assert!(!explicit_team.personal);
    assert_eq!(personal.team_selection.team, None);
    assert!(personal.personal);
}

#[test]
fn environment_list_rejects_team_and_personal_selection() {
    assert!(
        Args::try_parse_from(["warp", "environment", "list", "--team=123", "--personal",]).is_err()
    );
}

#[test]
fn environment_create_accepts_description() {
    let args = Args::try_parse_from([
        "warp",
        "environment",
        "create",
        "--name",
        "test-env",
        "--description",
        "A test environment",
        "--docker-image",
        "ubuntu:latest",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp environment create` command");
    };
    let CliCommand::Environment(EnvironmentCommand::Create {
        name,
        description,
        docker_image,
        ..
    }) = boxed_cmd.as_ref()
    else {
        panic!("Expected `warp environment create` command");
    };

    assert_eq!(name, "test-env");
    assert_eq!(description.as_deref(), Some("A test environment"));
    assert_eq!(docker_image.as_deref(), Some("ubuntu:latest"));
}

#[test]
fn environment_create_description_max_length() {
    // 240 characters should be accepted
    let valid_description = "a".repeat(240);
    let args = Args::try_parse_from([
        "warp",
        "environment",
        "create",
        "--name",
        "test-env",
        "--description",
        &valid_description,
        "--docker-image",
        "ubuntu:latest",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp environment create` command");
    };
    let CliCommand::Environment(EnvironmentCommand::Create { description, .. }) =
        boxed_cmd.as_ref()
    else {
        panic!("Expected `warp environment create` command");
    };

    assert_eq!(description.as_deref(), Some(valid_description.as_str()));

    // 241 characters should be rejected
    let invalid_description = "a".repeat(241);
    assert!(
        Args::try_parse_from([
            "warp",
            "environment",
            "create",
            "--name",
            "test-env",
            "--description",
            &invalid_description,
            "--docker-image",
            "ubuntu:latest",
        ])
        .is_err()
    );
}

#[test]
fn environment_update_accepts_description() {
    let args = Args::try_parse_from([
        "warp",
        "environment",
        "update",
        "env-id",
        "--description",
        "Updated description",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp environment update` command");
    };
    let CliCommand::Environment(EnvironmentCommand::Update {
        id,
        description,
        remove_description,
        default_runner,
        ..
    }) = boxed_cmd.as_ref()
    else {
        panic!("Expected `warp environment update` command");
    };

    assert_eq!(id, "env-id");
    assert_eq!(description.as_deref(), Some("Updated description"));
    assert!(!remove_description);
    assert!(default_runner.is_none());
}

#[test]
fn environment_update_accepts_default_runner_uid() {
    let args = Args::try_parse_from([
        "warp",
        "environment",
        "update",
        "env-id",
        "--default-runner",
        "runner-uid",
        "--force",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp environment update` command");
    };
    let CliCommand::Environment(EnvironmentCommand::Update {
        default_runner,
        repo,
        setup_command,
        remove_repo,
        remove_setup_command,
        force,
        ..
    }) = boxed_cmd.as_ref()
    else {
        panic!("Expected `warp environment update` command");
    };

    assert_eq!(default_runner.as_deref(), Some("runner-uid"));
    assert!(repo.is_empty());
    assert!(setup_command.is_empty());
    assert!(remove_repo.is_empty());
    assert!(remove_setup_command.is_empty());
    assert!(force);
}

#[test]
fn environment_update_rejects_blank_default_runner() {
    for uid in ["", " \t"] {
        assert!(
            Args::try_parse_from([
                "warp",
                "environment",
                "update",
                "env-id",
                "--default-runner",
                uid,
            ])
            .is_err()
        );
    }
}

#[test]
fn environment_update_accepts_remove_description() {
    let args = Args::try_parse_from([
        "warp",
        "environment",
        "update",
        "env-id",
        "--remove-description",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp environment update` command");
    };
    let CliCommand::Environment(EnvironmentCommand::Update {
        id,
        description,
        remove_description,
        ..
    }) = boxed_cmd.as_ref()
    else {
        panic!("Expected `warp environment update` command");
    };

    assert_eq!(id, "env-id");
    assert!(description.is_none());
    assert!(remove_description);
}

#[test]
fn agent_run_accepts_computer_use_flag() {
    let args = Args::try_parse_from([
        "warp",
        "agent",
        "run",
        "--prompt",
        "hello",
        "--computer-use",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp agent run` command");
    };
    let CliCommand::Agent(AgentCommand::Run(run_args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp agent run` command");
    };

    assert!(run_args.computer_use.computer_use);
    assert!(!run_args.computer_use.no_computer_use);
    assert_eq!(run_args.computer_use.computer_use_override(), Some(true));
}

#[test]
fn agent_run_accepts_no_computer_use_flag() {
    let args = Args::try_parse_from([
        "warp",
        "agent",
        "run",
        "--prompt",
        "hello",
        "--no-computer-use",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp agent run` command");
    };
    let CliCommand::Agent(AgentCommand::Run(run_args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp agent run` command");
    };

    assert!(!run_args.computer_use.computer_use);
    assert!(run_args.computer_use.no_computer_use);
    assert_eq!(run_args.computer_use.computer_use_override(), Some(false));
}

#[test]
fn agent_run_rejects_both_computer_use_flags() {
    let result = Args::try_parse_from([
        "warp",
        "agent",
        "run",
        "--prompt",
        "hello",
        "--computer-use",
        "--no-computer-use",
    ]);

    assert!(result.is_err());
}

#[test]
fn agent_run_defaults_to_no_computer_use_override() {
    let args = Args::try_parse_from(["warp", "agent", "run", "--prompt", "hello"]).unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp agent run` command");
    };
    let CliCommand::Agent(AgentCommand::Run(run_args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp agent run` command");
    };

    assert!(!run_args.computer_use.computer_use);
    assert!(!run_args.computer_use.no_computer_use);
    assert_eq!(run_args.computer_use.computer_use_override(), None);
}
#[test]
fn agent_run_cloud_accepts_snapshot_flags() {
    let args = Args::try_parse_from([
        "warp",
        "agent",
        "run-cloud",
        "--prompt",
        "hello",
        "--no-snapshot",
        "--snapshot-upload-timeout",
        "2m",
        "--snapshot-script-timeout",
        "1m",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp agent run-cloud` command");
    };
    let CliCommand::Agent(AgentCommand::RunCloud(run_args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp agent run-cloud` command");
    };

    assert!(run_args.snapshot.no_snapshot);
    assert_eq!(
        run_args.snapshot.snapshot_upload_timeout,
        Some(humantime::Duration::from(std::time::Duration::from_secs(
            120
        )))
    );
    assert_eq!(
        run_args.snapshot.snapshot_script_timeout,
        Some(humantime::Duration::from(std::time::Duration::from_secs(
            60
        )))
    );
}

#[test]
fn agent_run_accepts_task_id_with_conversation_for_worker_followups() {
    let args = Args::try_parse_from([
        "warp",
        "agent",
        "run",
        "--task-id",
        "task-123",
        "--conversation",
        "conv-123",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp agent run` command");
    };
    let CliCommand::Agent(AgentCommand::Run(run_args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp agent run` command");
    };

    assert_eq!(run_args.task_id.as_deref(), Some("task-123"));
    assert_eq!(run_args.conversation.as_deref(), Some("conv-123"));
}

#[test]
fn agent_run_cloud_accepts_computer_use_flag() {
    let args = Args::try_parse_from([
        "warp",
        "agent",
        "run-cloud",
        "--prompt",
        "hello",
        "--computer-use",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp agent run-cloud` command");
    };
    let CliCommand::Agent(AgentCommand::RunCloud(run_args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp agent run-cloud` command");
    };

    assert!(run_args.computer_use.computer_use);
    assert!(!run_args.computer_use.no_computer_use);
    assert_eq!(run_args.computer_use.computer_use_override(), Some(true));
}

#[test]
fn agent_run_cloud_accepts_no_computer_use_flag() {
    let args = Args::try_parse_from([
        "warp",
        "agent",
        "run-cloud",
        "--prompt",
        "hello",
        "--no-computer-use",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp agent run-cloud` command");
    };
    let CliCommand::Agent(AgentCommand::RunCloud(run_args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp agent run-cloud` command");
    };

    assert!(!run_args.computer_use.computer_use);
    assert!(run_args.computer_use.no_computer_use);
    assert_eq!(run_args.computer_use.computer_use_override(), Some(false));
}

#[test]
fn agent_run_cloud_rejects_both_computer_use_flags() {
    let result = Args::try_parse_from([
        "warp",
        "agent",
        "run-cloud",
        "--prompt",
        "hello",
        "--computer-use",
        "--no-computer-use",
    ]);

    assert!(result.is_err());
}

#[test]
fn agent_run_cloud_defaults_to_no_computer_use_override() {
    let args = Args::try_parse_from(["warp", "agent", "run-cloud", "--prompt", "hello"]).unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp agent run-cloud` command");
    };
    let CliCommand::Agent(AgentCommand::RunCloud(run_args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp agent run-cloud` command");
    };

    assert!(!run_args.computer_use.computer_use);
    assert!(!run_args.computer_use.no_computer_use);
    assert_eq!(run_args.computer_use.computer_use_override(), None);
}

#[test]
fn agent_run_cloud_accepts_harness_flag() {
    let args = Args::try_parse_from([
        "warp",
        "agent",
        "run-cloud",
        "--prompt",
        "hello",
        "--harness",
        "claude",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp agent run-cloud` command");
    };
    let CliCommand::Agent(AgentCommand::RunCloud(run_args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp agent run-cloud` command");
    };

    assert_eq!(run_args.harness, Harness::Claude);
}

#[test]
fn agent_run_cloud_defaults_harness_to_oz() {
    let args = Args::try_parse_from(["warp", "agent", "run-cloud", "--prompt", "hello"]).unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp agent run-cloud` command");
    };
    let CliCommand::Agent(AgentCommand::RunCloud(run_args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp agent run-cloud` command");
    };

    assert_eq!(run_args.harness, Harness::Oz);
}

#[test]
fn harness_parse_orchestration_harness_accepts_aliases() {
    assert_eq!(
        Harness::parse_orchestration_harness("pi"),
        Some(Harness::Pi)
    );
    assert_eq!(
        Harness::parse_orchestration_harness("claude-code"),
        Some(Harness::Claude)
    );
    assert_eq!(
        Harness::parse_orchestration_harness("open_code"),
        Some(Harness::OpenCode)
    );
}

#[test]
fn harness_parse_local_child_harness_rejects_oz() {
    assert_eq!(Harness::parse_local_child_harness("oz"), None);
    assert_eq!(Harness::parse_local_child_harness("pi"), None);
    assert_eq!(
        Harness::parse_local_child_harness("opencode"),
        Some(Harness::OpenCode)
    );
}

#[test]
fn harness_parse_orchestration_harness_accepts_codex() {
    assert_eq!(
        Harness::parse_orchestration_harness("codex"),
        Some(Harness::Codex)
    );
}

#[test]
fn harness_parse_local_child_harness_accepts_codex() {
    assert_eq!(
        Harness::parse_local_child_harness("codex"),
        Some(Harness::Codex)
    );
}

#[test]
fn agent_run_cloud_accepts_claude_auth_secret_with_harness() {
    let args = Args::try_parse_from([
        "warp",
        "agent",
        "run-cloud",
        "--prompt",
        "hello",
        "--harness",
        "claude",
        "--claude-auth-secret",
        "my-key",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp agent run-cloud` command");
    };
    let CliCommand::Agent(AgentCommand::RunCloud(run_args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp agent run-cloud` command");
    };

    assert_eq!(run_args.harness, Harness::Claude);
    assert_eq!(run_args.claude_auth_secret.as_deref(), Some("my-key"));
}

#[test]
fn agent_run_cloud_claude_auth_secret_without_harness_parses() {
    // Clap parsing succeeds; runtime validation (in mod.rs) rejects this combination.
    let args = Args::try_parse_from([
        "warp",
        "agent",
        "run-cloud",
        "--prompt",
        "hello",
        "--claude-auth-secret",
        "my-key",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp agent run-cloud` command");
    };
    let CliCommand::Agent(AgentCommand::RunCloud(run_args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp agent run-cloud` command");
    };

    assert_eq!(run_args.harness, Harness::Oz);
    assert_eq!(run_args.claude_auth_secret.as_deref(), Some("my-key"));
}

#[test]
fn agent_run_cloud_standby_parses_standby_id() {
    let args = Args::try_parse_from([
        "warp",
        "agent",
        "run-cloud-standby",
        "--standby-id",
        "550e8400-e29b-41d4-a716-446655440000",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp agent run-cloud-standby` command");
    };
    let CliCommand::Agent(AgentCommand::RunCloudStandby(standby_args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp agent run-cloud-standby` command");
    };

    assert_eq!(
        standby_args.standby_id,
        "550e8400-e29b-41d4-a716-446655440000"
    );
}

#[test]
fn agent_run_cloud_standby_requires_standby_id() {
    assert!(Args::try_parse_from(["warp", "agent", "run-cloud-standby"]).is_err());
}

#[test]
#[serial_test::serial]
fn agent_run_cloud_standby_control_url_uses_env_and_flag_precedence() {
    let previous = set_env_var(
        PREWARMED_SANDBOX_CONTROL_URL_OVERRIDE_ENV,
        "https://platform.warp.dev",
    );
    for (extra_args, expected) in [
        (vec![], "https://platform.warp.dev"),
        (
            vec!["--prewarmed-sandbox-control-url", "http://localhost:8082"],
            "http://localhost:8082",
        ),
    ] {
        let args = Args::try_parse_from(
            [
                "warp",
                "agent",
                "run-cloud-standby",
                "--standby-id",
                "sandbox",
            ]
            .into_iter()
            .chain(extra_args),
        )
        .unwrap();
        let Some(Command::CommandLine(command)) = args.command else {
            panic!("expected a CLI command");
        };
        let CliCommand::Agent(AgentCommand::RunCloudStandby(standby_args)) = command.as_ref()
        else {
            panic!("expected run-cloud-standby");
        };
        assert_eq!(
            standby_args.prewarmed_sandbox_control_url.as_deref(),
            Some(expected)
        );
    }
    restore_env_var(PREWARMED_SANDBOX_CONTROL_URL_OVERRIDE_ENV, previous);
}

/// The Namespace worker launches the standby with `--server-root-url`, which the subcommand
/// does not declare because it is a global flag.
#[test]
fn agent_run_cloud_standby_accepts_global_server_root_url() {
    let args = Args::try_parse_from([
        "warp",
        "agent",
        "run-cloud-standby",
        "--standby-id",
        "550e8400-e29b-41d4-a716-446655440000",
        "--server-root-url",
        "https://app.warp.dev",
    ])
    .unwrap();

    assert_eq!(args.server_root_url(), Some("https://app.warp.dev"));
    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp agent run-cloud-standby` command");
    };
    assert!(matches!(
        boxed_cmd.as_ref(),
        CliCommand::Agent(AgentCommand::RunCloudStandby(_))
    ));
}

#[test]
fn run_message_send_parses() {
    let args = Args::try_parse_from([
        "warp",
        "run",
        "message",
        "send",
        "--to",
        "run-1",
        "--to",
        "run-2",
        "--subject",
        "Build update",
        "--body",
        "Done",
        "--sender-run-id",
        "sender-1",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp run message send` command");
    };
    let CliCommand::Run(TaskCommand::Message(MessageCommand::Send(send_args))) = boxed_cmd.as_ref()
    else {
        panic!("Expected `warp run message send` command");
    };

    assert_eq!(send_args.to, vec!["run-1".to_string(), "run-2".to_string()]);
    assert_eq!(send_args.subject, "Build update");
    assert_eq!(send_args.body, "Done");
    assert_eq!(send_args.sender_run_id, "sender-1");
}

#[test]
fn run_message_list_parses_filters() {
    let args = Args::try_parse_from([
        "warp",
        "run",
        "message",
        "list",
        "run-123",
        "--unread",
        "--since",
        "2026-04-09T20:00:00Z",
        "--limit",
        "25",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp run message list` command");
    };
    let CliCommand::Run(TaskCommand::Message(MessageCommand::List(list_args))) = boxed_cmd.as_ref()
    else {
        panic!("Expected `warp run message list` command");
    };

    assert_eq!(list_args.run_id, "run-123");
    assert!(list_args.unread);
    assert_eq!(list_args.since.as_deref(), Some("2026-04-09T20:00:00Z"));
    assert_eq!(list_args.limit, 25);
}

#[test]
fn run_message_list_rejects_non_positive_limit() {
    assert!(
        Args::try_parse_from(["warp", "run", "message", "list", "run-123", "--limit", "0",])
            .is_err()
    );
}

#[test]
fn run_message_watch_parses() {
    let args = Args::try_parse_from([
        "warp",
        "run",
        "message",
        "watch",
        "--output-format",
        "ndjson",
        "run-123",
        "--since-sequence",
        "7",
    ])
    .unwrap();

    assert_eq!(args.global_options.output_format, OutputFormat::Ndjson);

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp run message watch` command");
    };
    let CliCommand::Run(TaskCommand::Message(MessageCommand::Watch(watch_args))) =
        boxed_cmd.as_ref()
    else {
        panic!("Expected `warp run message watch` command");
    };

    assert_eq!(watch_args.run_id, "run-123");
    assert_eq!(watch_args.since_sequence, 7);
}

#[test]
fn run_message_read_parses() {
    let args = Args::try_parse_from(["warp", "run", "message", "read", "message-123"]).unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp run message read` command");
    };
    let CliCommand::Run(TaskCommand::Message(MessageCommand::Read(read_args))) = boxed_cmd.as_ref()
    else {
        panic!("Expected `warp run message read` command");
    };

    assert_eq!(read_args.message_id, "message-123");
}

#[test]
fn run_message_mark_delivered_parses() {
    let args =
        Args::try_parse_from(["warp", "run", "message", "mark-delivered", "message-456"]).unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp run message mark-delivered` command");
    };
    let CliCommand::Run(TaskCommand::Message(MessageCommand::MarkDelivered(delivered_args))) =
        boxed_cmd.as_ref()
    else {
        panic!("Expected `warp run message mark-delivered` command");
    };

    assert_eq!(delivered_args.message_id, "message-456");
}

#[test]
#[serial_test::serial]
fn hidden_server_overrides_parse_from_env() {
    let previous_server_root = set_env_var(SERVER_ROOT_URL_OVERRIDE_ENV, "http://localhost:8080");
    let previous_ws = set_env_var(WS_SERVER_URL_OVERRIDE_ENV, "ws://localhost:8082/graphql/v2");
    let previous_session_sharing = set_env_var(
        SESSION_SHARING_SERVER_URL_OVERRIDE_ENV,
        "ws://127.0.0.1:8081",
    );

    let args = Args::try_parse_from(["warp", "whoami"]).unwrap();

    restore_env_var(SERVER_ROOT_URL_OVERRIDE_ENV, previous_server_root);
    restore_env_var(WS_SERVER_URL_OVERRIDE_ENV, previous_ws);
    restore_env_var(
        SESSION_SHARING_SERVER_URL_OVERRIDE_ENV,
        previous_session_sharing,
    );

    assert_eq!(args.server_root_url(), Some("http://localhost:8080"));
    assert_eq!(args.ws_server_url(), Some("ws://localhost:8082/graphql/v2"));
    assert_eq!(
        args.session_sharing_server_url(),
        Some("ws://127.0.0.1:8081")
    );
}

#[test]
fn run_message_delivered_alias_parses() {
    let args =
        Args::try_parse_from(["warp", "run", "message", "delivered", "message-456"]).unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp run message delivered` command");
    };
    let CliCommand::Run(TaskCommand::Message(MessageCommand::MarkDelivered(delivered_args))) =
        boxed_cmd.as_ref()
    else {
        panic!("Expected `warp run message delivered` command");
    };

    assert_eq!(delivered_args.message_id, "message-456");
}

#[test]
fn wait_for_events_parses_target_runs() {
    let args = Args::try_parse_from([
        "warp",
        "harness-support",
        "--run-id",
        "parent-run",
        "wait-for-events",
        "--run-ids",
        "child-one",
        "child-two",
    ])
    .unwrap();

    let Some(Command::CommandLine(command)) = args.command else {
        panic!("Expected CLI command");
    };
    let CliCommand::HarnessSupport(args) = command.as_ref() else {
        panic!("Expected harness-support command");
    };
    let HarnessSupportCommand::WaitForEvents(wait) = &args.command else {
        panic!("Expected wait-for-events command");
    };
    assert_eq!(args.run_id, "parent-run");
    assert_eq!(wait.run_ids, ["child-one", "child-two"]);
}

#[test]
fn wait_for_events_requires_target_runs() {
    assert!(
        Args::try_parse_from([
            "warp",
            "harness-support",
            "--run-id",
            "parent-run",
            "wait-for-events",
        ])
        .is_err()
    );
    assert!(
        Args::try_parse_from([
            "warp",
            "harness-support",
            "--run-id",
            "parent-run",
            "wait-for-events",
            "--run-ids",
        ])
        .is_err()
    );
}

#[test]
fn finish_task_accepts_status_success() {
    let args = Args::try_parse_from([
        "warp",
        "harness-support",
        "--run-id",
        "run-1",
        "finish-task",
        "--status",
        "success",
        "--summary",
        "all good",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected harness-support command");
    };
    let CliCommand::HarnessSupport(hs_args) = boxed_cmd.as_ref() else {
        panic!("Expected harness-support command");
    };
    let HarnessSupportCommand::FinishTask(finish_args) = &hs_args.command else {
        panic!("Expected finish-task subcommand");
    };

    assert_eq!(finish_args.status, TaskStatus::Success);
    assert_eq!(finish_args.summary, "all good");
}

#[test]
fn finish_task_accepts_status_failure() {
    let args = Args::try_parse_from([
        "warp",
        "harness-support",
        "--run-id",
        "run-1",
        "finish-task",
        "--status",
        "failure",
        "--summary",
        "something broke",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected harness-support command");
    };
    let CliCommand::HarnessSupport(hs_args) = boxed_cmd.as_ref() else {
        panic!("Expected harness-support command");
    };
    let HarnessSupportCommand::FinishTask(finish_args) = &hs_args.command else {
        panic!("Expected finish-task subcommand");
    };

    assert_eq!(finish_args.status, TaskStatus::Failure);
    assert_eq!(finish_args.summary, "something broke");
}

#[test]
fn finish_task_rejects_invalid_status() {
    let result = Args::try_parse_from([
        "warp",
        "harness-support",
        "--run-id",
        "run-1",
        "finish-task",
        "--status",
        "maybe",
        "--summary",
        "who knows",
    ]);
    assert!(result.is_err());
}

#[test]
fn finish_task_rejects_missing_status() {
    let result = Args::try_parse_from([
        "warp",
        "harness-support",
        "--run-id",
        "run-1",
        "finish-task",
        "--summary",
        "no status",
    ]);
    assert!(result.is_err());
}

#[test]
fn report_shutdown_clean_parses() {
    let args = Args::try_parse_from([
        "warp",
        "harness-support",
        "--run-id",
        "run-1",
        "report-shutdown",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected harness-support command");
    };
    let CliCommand::HarnessSupport(hs_args) = boxed_cmd.as_ref() else {
        panic!("Expected harness-support command");
    };
    let HarnessSupportCommand::ReportShutdown(shutdown_args) = &hs_args.command else {
        panic!("Expected report-shutdown subcommand");
    };

    assert!(shutdown_args.error_category.is_none());
    assert!(shutdown_args.error_message.is_none());
    assert!(shutdown_args.pid.is_none());
    assert!(shutdown_args.exit_code.is_none());
}

#[test]
fn secret_create_codex_api_key_parses_minimal() {
    warp_core::features::mark_initialized();

    let args = Args::try_parse_from([
        "warp",
        "secret",
        "create",
        "codex",
        "api-key",
        "my-openai-key",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp secret create codex api-key` command");
    };
    let CliCommand::Secret(SecretCommand::Create(create_args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp secret create` command");
    };
    let Some(CreateProvider::Codex(codex)) = &create_args.provider else {
        panic!("Expected `codex` provider subcommand");
    };
    let CodexMethod::ApiKey(api_key_args) = &codex.method;

    assert_eq!(api_key_args.common.name, "my-openai-key");
    assert!(api_key_args.common.description.is_none());
    assert!(api_key_args.value.value_file.is_none());
    assert!(api_key_args.base_url.is_none());
}

#[test]
fn secret_create_codex_api_key_accepts_base_url_and_value_file() {
    warp_core::features::mark_initialized();

    let args = Args::try_parse_from([
        "warp",
        "secret",
        "create",
        "codex",
        "api-key",
        "my-openai-key",
        "--value-file",
        "key.txt",
        "--base-url",
        "https://us.api.openai.com/v1",
        "--description",
        "OpenAI key for Codex",
        "--team",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected `warp secret create codex api-key` command");
    };
    let CliCommand::Secret(SecretCommand::Create(create_args)) = boxed_cmd.as_ref() else {
        panic!("Expected `warp secret create` command");
    };
    let Some(CreateProvider::Codex(codex)) = &create_args.provider else {
        panic!("Expected `codex` provider subcommand");
    };
    let CodexMethod::ApiKey(api_key_args) = &codex.method;

    assert_eq!(api_key_args.common.name, "my-openai-key");
    assert_eq!(
        api_key_args.common.description.as_deref(),
        Some("OpenAI key for Codex")
    );
    assert!(api_key_args.common.scope.is_team());
    assert!(!api_key_args.common.scope.personal);
    assert_eq!(
        api_key_args
            .value
            .value_file
            .as_ref()
            .and_then(|p| p.to_str()),
        Some("key.txt")
    );
    assert_eq!(
        api_key_args.base_url.as_deref(),
        Some("https://us.api.openai.com/v1")
    );
}

#[test]
fn secret_create_codex_api_key_requires_name() {
    warp_core::features::mark_initialized();

    let result = Args::try_parse_from(["warp", "secret", "create", "codex", "api-key"]);
    assert!(result.is_err());
}

#[test]
fn report_shutdown_abnormal_parses() {
    let args = Args::try_parse_from([
        "warp",
        "harness-support",
        "--run-id",
        "run-1",
        "report-shutdown",
        "--error-category",
        "oom",
        "--error-message",
        "out of memory",
        "--pid",
        "1234",
        "--exit-code",
        "143",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected harness-support command");
    };
    let CliCommand::HarnessSupport(hs_args) = boxed_cmd.as_ref() else {
        panic!("Expected harness-support command");
    };
    let HarnessSupportCommand::ReportShutdown(shutdown_args) = &hs_args.command else {
        panic!("Expected report-shutdown subcommand");
    };

    assert_eq!(shutdown_args.error_category.as_deref(), Some("oom"));
    assert_eq!(
        shutdown_args.error_message.as_deref(),
        Some("out of memory")
    );
    assert_eq!(shutdown_args.pid, Some(1234));
    assert_eq!(shutdown_args.exit_code, Some(143));
}

#[test]
fn report_shutdown_rejects_zero_exit_code() {
    let result = Args::try_parse_from([
        "warp",
        "harness-support",
        "--run-id",
        "run-1",
        "report-shutdown",
        "--error-category",
        "process_exit",
        "--error-message",
        "agent exited",
        "--exit-code",
        "0",
    ]);

    assert!(result.is_err());
}

#[test]
fn report_shutdown_rejects_exit_code_above_api_range() {
    let result = Args::try_parse_from([
        "warp",
        "harness-support",
        "--run-id",
        "run-1",
        "report-shutdown",
        "--error-category",
        "process_exit",
        "--error-message",
        "agent exited",
        "--exit-code",
        "256",
    ]);

    assert!(result.is_err());
}

#[test]
fn report_external_reference_required_args_parse() {
    let args = Args::try_parse_from([
        "warp",
        "harness-support",
        "--run-id",
        "run-1",
        "report-external-reference",
        "--url",
        "https://linear.app/warpdotdev/issue/REMOTE-2253",
        "--reference-type",
        "LINEAR_ISSUE",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected harness-support command");
    };
    let CliCommand::HarnessSupport(hs_args) = boxed_cmd.as_ref() else {
        panic!("Expected harness-support command");
    };
    let HarnessSupportCommand::ReportExternalReference(report_args) = &hs_args.command else {
        panic!("Expected report-external-reference subcommand");
    };

    assert_eq!(
        report_args.url,
        "https://linear.app/warpdotdev/issue/REMOTE-2253"
    );
    assert_eq!(report_args.reference_type, "LINEAR_ISSUE");
    assert!(report_args.title.is_none());
    assert!(report_args.metadata.is_none());
}

#[test]
fn report_artifact_screenshot_args_parse() {
    use crate::harness_support::ReportArtifactCommand;

    let args = Args::try_parse_from([
        "warp",
        "harness-support",
        "--run-id",
        "run-1",
        "report-artifact",
        "screenshot",
        "--path",
        "/tmp/ui-verification/01-initial.png",
        "--description",
        "Login page before submit",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected harness-support command");
    };
    let CliCommand::HarnessSupport(hs_args) = boxed_cmd.as_ref() else {
        panic!("Expected harness-support command");
    };
    let HarnessSupportCommand::ReportArtifact(report_args) = &hs_args.command else {
        panic!("Expected report-artifact subcommand");
    };
    let ReportArtifactCommand::Screenshot(screenshot) = &report_args.command else {
        panic!("Expected screenshot artifact");
    };
    assert_eq!(
        screenshot.path,
        std::path::PathBuf::from("/tmp/ui-verification/01-initial.png")
    );
    assert_eq!(
        screenshot.description.as_deref(),
        Some("Login page before submit")
    );
}

#[test]
fn report_artifact_video_args_parse() {
    use crate::harness_support::ReportArtifactCommand;

    let args = Args::try_parse_from([
        "warp",
        "harness-support",
        "--run-id",
        "run-1",
        "report-artifact",
        "video",
        "--path",
        "/tmp/ui-verification/checkout-flow.webm",
        "--title",
        "Checkout flow",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected harness-support command");
    };
    let CliCommand::HarnessSupport(hs_args) = boxed_cmd.as_ref() else {
        panic!("Expected harness-support command");
    };
    let HarnessSupportCommand::ReportArtifact(report_args) = &hs_args.command else {
        panic!("Expected report-artifact subcommand");
    };
    let ReportArtifactCommand::Video(video) = &report_args.command else {
        panic!("Expected video artifact");
    };
    assert_eq!(
        video.path,
        std::path::PathBuf::from("/tmp/ui-verification/checkout-flow.webm")
    );
    assert_eq!(video.title.as_deref(), Some("Checkout flow"));
    assert!(video.description.is_none());
}

#[test]
fn pr_media_markdown_parses_with_run_id_from_env_or_flag() {
    let args = Args::try_parse_from([
        "warp",
        "harness-support",
        "--run-id",
        "run-1",
        "pr-media-markdown",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected harness-support command");
    };
    let CliCommand::HarnessSupport(hs_args) = boxed_cmd.as_ref() else {
        panic!("Expected harness-support command");
    };
    assert_eq!(hs_args.run_id, "run-1");
    assert!(matches!(
        hs_args.command,
        HarnessSupportCommand::PrMediaMarkdown
    ));
    assert_eq!(
        hs_args.command.as_str_for_tracing(),
        "harness-support pr-media-markdown"
    );
}

#[test]
fn media_artifact_links_defaults_to_view_links_only() {
    let args = Args::try_parse_from([
        "warp",
        "harness-support",
        "--run-id",
        "run-1",
        "media-artifact-links",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected harness-support command");
    };
    let CliCommand::HarnessSupport(hs_args) = boxed_cmd.as_ref() else {
        panic!("Expected harness-support command");
    };
    assert_eq!(hs_args.run_id, "run-1");
    let HarnessSupportCommand::MediaArtifactLinks(links_args) = &hs_args.command else {
        panic!("Expected media-artifact-links subcommand");
    };
    assert!(!links_args.include_embeddable_urls);
    assert_eq!(
        hs_args.command.as_str_for_tracing(),
        "harness-support media-artifact-links"
    );
}

#[test]
fn media_artifact_links_accepts_embeddable_urls_and_an_output_format() {
    let args = Args::try_parse_from([
        "warp",
        "harness-support",
        "--run-id",
        "run-1",
        "media-artifact-links",
        "--include-embeddable-urls",
        "--output-format",
        "json",
    ])
    .unwrap();

    assert_eq!(args.output_format(), OutputFormat::Json);
    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected harness-support command");
    };
    let CliCommand::HarnessSupport(hs_args) = boxed_cmd.as_ref() else {
        panic!("Expected harness-support command");
    };
    let HarnessSupportCommand::MediaArtifactLinks(links_args) = &hs_args.command else {
        panic!("Expected media-artifact-links subcommand");
    };
    assert!(links_args.include_embeddable_urls);
}

#[test]
fn report_external_reference_optional_title_parses() {
    let args = Args::try_parse_from([
        "warp",
        "harness-support",
        "--run-id",
        "run-1",
        "report-external-reference",
        "--url",
        "https://github.com/warpdotdev/warp/pull/1",
        "--reference-type",
        "GITHUB_PR",
        "--title",
        "My pull request",
        "--metadata",
        "{\"key\":\"val\"}",
    ])
    .unwrap();

    let Some(Command::CommandLine(boxed_cmd)) = args.command else {
        panic!("Expected harness-support command");
    };
    let CliCommand::HarnessSupport(hs_args) = boxed_cmd.as_ref() else {
        panic!("Expected harness-support command");
    };
    let HarnessSupportCommand::ReportExternalReference(report_args) = &hs_args.command else {
        panic!("Expected report-external-reference subcommand");
    };

    assert_eq!(report_args.url, "https://github.com/warpdotdev/warp/pull/1");
    assert_eq!(report_args.reference_type, "GITHUB_PR");
    assert_eq!(report_args.title.as_deref(), Some("My pull request"));
    assert_eq!(report_args.metadata.as_deref(), Some("{\"key\":\"val\"}"));
}

#[test]
fn report_external_reference_missing_url_fails() {
    let result = Args::try_parse_from([
        "warp",
        "harness-support",
        "--run-id",
        "run-1",
        "report-external-reference",
        "--reference-type",
        "LINEAR_ISSUE",
    ]);
    assert!(result.is_err(), "missing --url should fail to parse");
}

#[test]
fn report_external_reference_missing_reference_type_fails() {
    let result = Args::try_parse_from([
        "warp",
        "harness-support",
        "--run-id",
        "run-1",
        "report-external-reference",
        "--url",
        "https://linear.app/warpdotdev/issue/REMOTE-2253",
    ]);
    assert!(
        result.is_err(),
        "missing --reference-type should fail to parse"
    );
}

#[test]
fn external_session_preserves_child_flags_after_e() {
    let argv = [
        "warp", "-e", "python3", "-m", "debugpy", "--listen", "5678", "--debug", "--help",
    ];

    let parsed = Args::try_parse_app_from(argv).unwrap();

    assert!(parsed.command().is_none());
    assert!(!parsed.debug());
    assert_eq!(
        parsed.app_args().external_session.resolved_command_spec(),
        Some(ExternalCommandSpec::Argv(vec![
            "python3".to_owned(),
            "-m".to_owned(),
            "debugpy".to_owned(),
            "--listen".to_owned(),
            "5678".to_owned(),
            "--debug".to_owned(),
            "--help".to_owned(),
        ]))
    );
}

#[test]
fn external_session_parses_working_directory_flag() {
    let argv = ["warp", "--working-directory=/tmp/proj"];

    let parsed = Args::try_parse_app_from(argv).unwrap();

    let ext = &parsed.app_args().external_session;
    assert!(ext.has_session_options());
    assert_eq!(
        ext.working_directory.as_deref(),
        Some(Path::new("/tmp/proj"))
    );
}

#[test]
fn external_session_parses_explicit_wait_after_command_flag() {
    let argv = ["warp", "--wait-after-command=true", "-e", "echo", "hi"];

    let parsed = Args::try_parse_app_from(argv).unwrap();

    let ext = &parsed.app_args().external_session;
    assert_eq!(ext.wait_after_command, Some(true));
    assert_eq!(
        ext.resolved_command_spec(),
        Some(ExternalCommandSpec::Argv(vec![
            "echo".to_owned(),
            "hi".to_owned(),
        ]))
    );
}

#[test]
fn external_session_parses_cwd_alias() {
    let argv = ["warp", "--cwd", "/workspace/app"];

    let parsed = Args::try_parse_app_from(argv).unwrap();

    assert_eq!(
        parsed
            .app_args()
            .external_session
            .working_directory
            .as_deref(),
        Some(Path::new("/workspace/app"))
    );
}

#[test]
fn external_session_parses_new_window_flag() {
    let argv = ["warp", "--new-window"];

    let parsed = Args::try_parse_app_from(argv).unwrap();

    assert!(parsed.app_args().external_session.new_window);
}

#[test]
fn external_session_parses_short_title_flag() {
    let argv = ["warp", "-T", "VS Code Console"];

    let parsed = Args::try_parse_app_from(argv).unwrap();

    assert_eq!(
        parsed.app_args().external_session.title.as_deref(),
        Some("VS Code Console")
    );
}

#[test]
fn external_session_parses_bare_wait_after_command_flag() {
    let argv = ["warp", "--wait-after-command", "-e", "echo"];

    let parsed = Args::try_parse_app_from(argv).unwrap();

    assert_eq!(
        parsed.app_args().external_session.wait_after_command,
        Some(true)
    );
}

#[test]
fn external_session_parses_inline_long_command() {
    let argv = ["warp", "--command=node", "--inspect=9229", "index.js"];

    let parsed = Args::try_parse_app_from(argv).unwrap();

    assert_eq!(
        parsed.app_args().external_session.resolved_command_spec(),
        Some(ExternalCommandSpec::Argv(vec![
            "node".to_owned(),
            "--inspect=9229".to_owned(),
            "index.js".to_owned(),
        ]))
    );
}

#[test]
fn external_session_parses_linux_vscode_bash_command() {
    let argv = ["warp", "-e", "bash", "-c", "''python main.py; read -n1''"];

    let parsed = Args::try_parse_app_from(argv).unwrap();

    assert_eq!(
        parsed.app_args().external_session.resolved_command_spec(),
        Some(ExternalCommandSpec::Argv(vec![
            "bash".to_owned(),
            "-c".to_owned(),
            "''python main.py; read -n1''".to_owned(),
        ]))
    );
}

#[test]
fn external_session_parses_attached_short_e_flag() {
    let argv = ["warp", "-ebash", "-c", "echo hi"];

    let parsed = Args::try_parse_app_from(argv).unwrap();

    assert_eq!(
        parsed.app_args().external_session.resolved_command_spec(),
        Some(ExternalCommandSpec::Argv(vec![
            "bash".to_owned(),
            "-c".to_owned(),
            "echo hi".to_owned(),
        ]))
    );
}

#[test]
fn external_session_parses_windows_slash_c_command() {
    let argv = ["warp.exe", "/c", "\"python.exe\" \"launcher.py\" & pause"];

    let parsed = Args::try_parse_from_iter_with_options(argv, true).unwrap();

    let ext = &parsed.app_args().external_session;
    assert!(ext.has_session_options());
    assert_eq!(
        ext.resolved_command_spec(),
        Some(ExternalCommandSpec::WindowsCmdLine(
            "\"python.exe\" \"launcher.py\" & pause".to_owned(),
        ))
    );
}

#[test]
fn external_session_title_value_matching_flag_does_not_split_early() {
    let argv = ["warp", "--title", "-e", "-e", "echo", "hi"];

    let parsed = Args::try_parse_app_from(argv).unwrap();

    let ext = &parsed.app_args().external_session;
    assert_eq!(ext.title.as_deref(), Some("-e"));
    assert_eq!(
        ext.resolved_command_spec(),
        Some(ExternalCommandSpec::Argv(vec![
            "echo".to_owned(),
            "hi".to_owned()
        ]))
    );
}

#[test]
fn external_session_missing_command_after_e_fails() {
    let argv = ["warp", "-e"];

    let parsed = Args::try_parse_app_from(argv);

    assert!(parsed.is_err());
}

#[test]
fn external_session_missing_command_after_long_command_fails() {
    let argv = ["warp", "--command"];

    let parsed = Args::try_parse_app_from(argv);

    assert!(parsed.is_err());
}

#[test]
fn external_session_missing_command_after_windows_slash_c_fails() {
    let argv = ["warp.exe", "/c"];

    let parsed = Args::try_parse_from_iter_with_options(argv, true);

    assert!(parsed.is_err());
}

#[test]
fn agent_subcommand_remains_unaffected_by_external_command_splitting() {
    let argv = ["warp", "agent", "run", "--prompt", "hi", "--debug"];

    let parsed = Args::try_parse_app_from(argv).unwrap();

    assert!(matches!(
        parsed.command(),
        Some(Command::CommandLine(cmd)) if matches!(cmd.as_ref(), CliCommand::Agent(_))
    ));
    assert!(parsed.debug());
}

#[test]
fn worker_command_remains_unaffected_by_external_command_splitting() {
    let argv = ["warp", "minidump-server", "/tmp/sock"];

    let parsed = Args::try_parse_app_from(argv).unwrap();

    assert!(matches!(
        parsed.command(),
        Some(Command::Worker(WorkerCommand::MinidumpServer { .. }))
    ));
}

#[test]
fn dump_debug_info_long_flag_subcommand_does_not_split_trailing_e() {
    let argv = ["warp", "--dump-debug-info", "-e", "echo"];

    let parsed = Args::try_parse_app_from(argv);

    assert!(
        parsed.is_err(),
        "long-flag subcommand should not split trailing -e as an external command"
    );
}

#[test]
fn external_session_windows_slash_c_preserves_quotes_around_spaced_executable_paths() {
    let argv = [
        "warp.exe",
        "/c",
        r"C:\Users\alexa\AppData\Local\Author Software\nvm\.nodejs\node.exe",
        r"C:\Users\alexa\My Project\index.js",
        "&",
        "pause",
    ];

    let parsed = Args::try_parse_from_iter_with_options(argv, true).unwrap();

    assert_eq!(
        parsed.app_args().external_session.resolved_command_spec(),
        Some(ExternalCommandSpec::WindowsCmdLine(
            r#""C:\Users\alexa\AppData\Local\Author Software\nvm\.nodejs\node.exe" "C:\Users\alexa\My Project\index.js" & pause"#
                .to_owned(),
        ))
    );
}

#[test]
fn external_session_windows_slash_c_escapes_internal_quotes_in_spaced_args() {
    let argv = ["warp.exe", "/c", "cmd.exe", r#"say "hi there""#];

    let parsed = Args::try_parse_from_iter_with_options(argv, true).unwrap();

    assert_eq!(
        parsed.app_args().external_session.resolved_command_spec(),
        Some(ExternalCommandSpec::WindowsCmdLine(
            r#"cmd.exe "say \"hi there\"""#.to_owned(),
        ))
    );
}

#[test]
fn external_session_windows_raw_cmdline_preserves_spaced_paths() {
    let wt_cmdline = r#""C:\Program Files\Warp\warp-oss.exe" --title "Debug" /c "C:\Users\alexa\AppData\Local\Author Software\nvm\.nodejs\node.exe" "C:\Users\alexa\My Project\index.js" & pause"#;
    let argv = [
        r"C:\Program Files\Warp\warp-oss.exe",
        "--title",
        "Debug",
        "/c",
        r"C:\Users\alexa\AppData\Local\Author Software\nvm\.nodejs\node.exe",
        r"C:\Users\alexa\My Project\index.js",
        "&",
        "pause",
    ];

    let parsed = Args::try_parse_from_iter_with_raw_cmdline(argv, true, Some(wt_cmdline)).unwrap();

    assert_eq!(
        parsed.app_args().external_session.resolved_command_spec(),
        Some(ExternalCommandSpec::WindowsCmdLine(
            r#""C:\Users\alexa\AppData\Local\Author Software\nvm\.nodejs\node.exe" "C:\Users\alexa\My Project\index.js" & pause"#
                .to_owned(),
        ))
    );
}

#[test]
fn external_session_windows_raw_cmdline_unwraps_double_outer_quotes() {
    let fallback_cmdline = r#"warp-oss.exe /c ""C:\Users\alexa\AppData\Local\Author Software\nvm\.nodejs\node.exe" "index.js" & pause""#;
    let argv = [
        "warp-oss.exe",
        "/c",
        r"C:\Users\alexa\AppData\Local\Author",
        r#"Software\nvm\.nodejs\node.exe""#,
        "index.js",
        "&",
        "pause",
    ];

    let parsed =
        Args::try_parse_from_iter_with_raw_cmdline(argv, true, Some(fallback_cmdline)).unwrap();

    assert_eq!(
        parsed.app_args().external_session.resolved_command_spec(),
        Some(ExternalCommandSpec::WindowsCmdLine(
            r#""C:\Users\alexa\AppData\Local\Author Software\nvm\.nodejs\node.exe" "index.js" & pause"#
                .to_owned(),
        ))
    );
}

#[test]
fn external_session_windows_raw_cmdline_handles_escaped_trailing_backslash_in_quoted_flag() {
    let raw_cmdline = r#"warp.exe --working-directory "C:\My Dir\\" /c "python.exe" "app.py""#;
    let argv = [
        "warp.exe",
        "--working-directory",
        r"C:\My Dir\",
        "/c",
        "python.exe",
        "app.py",
    ];

    let parsed = Args::try_parse_from_iter_with_raw_cmdline(argv, true, Some(raw_cmdline)).unwrap();

    let ext = &parsed.app_args().external_session;
    assert_eq!(
        ext.working_directory.as_deref(),
        Some(Path::new(r"C:\My Dir\"))
    );
    assert_eq!(
        ext.resolved_command_spec(),
        Some(ExternalCommandSpec::WindowsCmdLine(
            r#""python.exe" "app.py""#.to_owned(),
        ))
    );
}

#[test]
#[serial_test::serial]
fn clap_command_shows_external_session_flags_by_default() {
    let previous = std::env::var_os("WARP_CLI_MODE");
    restore_env_var("WARP_CLI_MODE", None);

    let mut command = Args::clap_command();
    let help = command.render_long_help().to_string();

    restore_env_var("WARP_CLI_MODE", previous);

    for flag in [
        "--working-directory",
        "--new-window",
        "--title",
        "--wait-after-command",
        "--command",
    ] {
        assert!(
            help.contains(flag),
            "default help should display {flag}:\n{help}"
        );
    }
}

#[test]
#[serial_test::serial]
fn clap_command_hides_external_session_flags_in_oz_mode() {
    let previous = set_env_var("WARP_CLI_MODE", "1");

    let mut command = Args::clap_command();
    let help = command.render_long_help().to_string();

    restore_env_var("WARP_CLI_MODE", previous);

    for flag in [
        "--working-directory",
        "--new-window",
        "--title",
        "--wait-after-command",
        "--command",
    ] {
        assert!(
            !help.contains(flag),
            "oz CLI help should hide {flag}:\n{help}"
        );
    }
}
