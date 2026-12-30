use std::path::Path;

use clap::Parser;
use clap::error::ErrorKind;

use super::{CreateProvider, CreateSecretArgs, LinearMethod, ListSecretsArgs, SecretCommand};

#[derive(Debug, Parser)]
struct TestSecret {
    #[command(subcommand)]
    command: SecretCommand,
}

fn parse_list(argv: &[&str]) -> ListSecretsArgs {
    let mut full = vec!["test"];
    full.extend_from_slice(argv);
    let command = TestSecret::try_parse_from(full)
        .expect("parse succeeds")
        .command;
    let SecretCommand::List(args) = command else {
        panic!("expected list command");
    };
    args
}

fn parse_create(argv: &[&str]) -> CreateSecretArgs {
    let mut full = vec!["test"];
    full.extend_from_slice(argv);
    let command = TestSecret::try_parse_from(full)
        .expect("parse succeeds")
        .command;
    let SecretCommand::Create(args) = command else {
        panic!("expected create command");
    };
    args
}

#[test]
fn list_accepts_explicit_team_uid() {
    let args = parse_list(&["list", "--team=team-uid"]);
    assert_eq!(args.scope.requested_team_uid(), Some("team-uid"));
}

#[test]
fn list_accepts_bare_team_selection() {
    let args = parse_list(&["list", "--team"]);
    assert!(args.scope.is_team());
    assert_eq!(args.scope.requested_team_uid(), None);
}

#[test]
fn list_accepts_no_team_flag() {
    let args = parse_list(&["list"]);
    assert!(!args.scope.is_team());
    assert!(!args.scope.personal);
}

#[test]
fn list_accepts_personal_scope() {
    let args = parse_list(&["list", "--personal"]);

    assert!(args.scope.personal);
    assert!(!args.scope.is_team());
}

#[test]
fn create_docker_registry_parses_minimal() {
    let args = parse_create(&["create", "docker-registry", "my-registry"]);
    let Some(CreateProvider::DockerRegistry(docker_registry)) = &args.provider else {
        panic!("expected docker-registry provider subcommand");
    };

    assert_eq!(docker_registry.common.name, "my-registry");
    assert!(docker_registry.host.is_none());
    assert!(docker_registry.username.is_none());
    assert!(docker_registry.password.is_none());
}

#[test]
fn create_docker_registry_accepts_host_username_password() {
    let args = parse_create(&[
        "create",
        "docker-registry",
        "my-registry",
        "--host",
        "ghcr.io",
        "--username",
        "octocat",
        "--password",
        "token-value",
    ]);
    let Some(CreateProvider::DockerRegistry(docker_registry)) = &args.provider else {
        panic!("expected docker-registry provider subcommand");
    };

    assert_eq!(docker_registry.host.as_deref(), Some("ghcr.io"));
    assert_eq!(docker_registry.username.as_deref(), Some("octocat"));
    assert_eq!(docker_registry.password.as_deref(), Some("token-value"));
}

#[test]
fn create_docker_registry_requires_name() {
    let result = TestSecret::try_parse_from(["test", "create", "docker-registry"]);
    assert!(result.is_err());
}

#[test]
fn create_docker_registry_accepts_password_file() {
    let args = parse_create(&[
        "create",
        "docker-registry",
        "my-registry",
        "--password-file",
        "password.txt",
    ]);
    let Some(CreateProvider::DockerRegistry(docker_registry)) = &args.provider else {
        panic!("expected docker-registry provider subcommand");
    };

    assert!(docker_registry.password.is_none());
    assert_eq!(
        docker_registry
            .password_file
            .as_ref()
            .and_then(|p| p.to_str()),
        Some("password.txt")
    );
}

#[test]
fn create_docker_registry_rejects_password_and_password_file() {
    let result = TestSecret::try_parse_from([
        "test",
        "create",
        "docker-registry",
        "my-registry",
        "--password",
        "token-value",
        "--password-file",
        "password.txt",
    ]);
    assert!(result.is_err());
}

#[test]
fn create_linear_app_parses_minimal() {
    let args = parse_create(&["create", "linear", "app", "LINEAR_APP"]);
    let Some(CreateProvider::Linear(linear)) = &args.provider else {
        panic!("expected linear provider subcommand");
    };
    let LinearMethod::App(linear_app) = &linear.method;

    assert_eq!(linear_app.common.name, "LINEAR_APP");
    assert!(linear_app.client_secret.is_none());
    assert!(linear_app.client_secret_file.is_none());
    assert!(linear_app.webhook_secret.is_none());
    assert!(linear_app.webhook_secret_file.is_none());
}

#[test]
fn create_linear_app_accepts_secret_flags() {
    let args = parse_create(&[
        "create",
        "linear",
        "app",
        "LINEAR_APP",
        "--client-secret",
        "client-value",
        "--webhook-secret",
        "webhook-value",
        "--personal",
        "--description",
        "Custom Linear app",
    ]);
    let Some(CreateProvider::Linear(linear)) = &args.provider else {
        panic!("expected linear provider subcommand");
    };
    let LinearMethod::App(linear_app) = &linear.method;

    assert_eq!(linear_app.client_secret.as_deref(), Some("client-value"));
    assert_eq!(linear_app.webhook_secret.as_deref(), Some("webhook-value"));
    assert!(linear_app.client_secret_file.is_none());
    assert!(linear_app.webhook_secret_file.is_none());
    assert!(linear_app.common.scope.personal);
    assert_eq!(
        linear_app.common.description.as_deref(),
        Some("Custom Linear app")
    );
}

#[test]
fn create_linear_app_accepts_secret_files() {
    let args = parse_create(&[
        "create",
        "linear",
        "app",
        "LINEAR_APP",
        "--client-secret-file",
        "client.txt",
        "--webhook-secret-file",
        "webhook.txt",
        "--team",
    ]);
    let Some(CreateProvider::Linear(linear)) = &args.provider else {
        panic!("expected linear provider subcommand");
    };
    let LinearMethod::App(linear_app) = &linear.method;

    assert_eq!(linear_app.common.name, "LINEAR_APP");
    assert!(linear_app.common.scope.is_team());
    assert_eq!(
        linear_app.client_secret_file.as_deref(),
        Some(Path::new("client.txt"))
    );
    assert_eq!(
        linear_app.webhook_secret_file.as_deref(),
        Some(Path::new("webhook.txt"))
    );
    assert!(linear_app.client_secret.is_none());
    assert!(linear_app.webhook_secret.is_none());
}

#[test]
fn create_linear_requires_credential_type() {
    let result = TestSecret::try_parse_from(["test", "create", "linear"]);
    assert!(result.is_err());
}

#[test]
fn create_linear_app_requires_name() {
    let result = TestSecret::try_parse_from(["test", "create", "linear", "app"]);
    assert!(result.is_err());
}

#[test]
fn create_linear_rejects_unknown_credential_type() {
    let result = TestSecret::try_parse_from(["test", "create", "linear", "unknown"]);
    assert_eq!(result.unwrap_err().kind(), ErrorKind::InvalidSubcommand);
}

#[test]
fn create_linear_app_rejects_integration_flag() {
    let result = TestSecret::try_parse_from([
        "test",
        "create",
        "linear",
        "app",
        "LINEAR_APP",
        "--integration",
        "linear",
    ]);
    assert_eq!(result.unwrap_err().kind(), ErrorKind::UnknownArgument);
}

#[test]
fn create_linear_app_rejects_client_secret_and_file() {
    let result = TestSecret::try_parse_from([
        "test",
        "create",
        "linear",
        "app",
        "LINEAR_APP",
        "--client-secret",
        "value",
        "--client-secret-file",
        "secret.txt",
    ]);
    assert_eq!(result.unwrap_err().kind(), ErrorKind::ArgumentConflict);
}

#[test]
fn create_linear_app_rejects_webhook_secret_and_file() {
    let result = TestSecret::try_parse_from([
        "test",
        "create",
        "linear",
        "app",
        "LINEAR_APP",
        "--webhook-secret",
        "value",
        "--webhook-secret-file",
        "secret.txt",
    ]);
    assert_eq!(result.unwrap_err().kind(), ErrorKind::ArgumentConflict);
}

#[test]
fn create_linear_app_help_shows_credential_flags() {
    let error =
        TestSecret::try_parse_from(["test", "create", "linear", "app", "--help"]).unwrap_err();

    assert_eq!(error.kind(), ErrorKind::DisplayHelp);
    let help = error.to_string();
    assert!(help.contains("test create linear app"));
    assert!(help.contains("--client-secret <CLIENT_SECRET>"));
    assert!(help.contains("--client-secret-file <CLIENT_SECRET_FILE>"));
    assert!(help.contains("--webhook-secret <WEBHOOK_SECRET>"));
    assert!(help.contains("--webhook-secret-file <WEBHOOK_SECRET_FILE>"));
    assert!(!help.contains("--integration"));
}
