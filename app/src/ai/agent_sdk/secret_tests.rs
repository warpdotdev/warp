use super::*;

#[test]
fn validate_registry_host_accepts_bare_host() {
    assert!(validate_registry_host("ghcr.io").is_ok());
    assert!(validate_registry_host("registry.example.com").is_ok());
    assert!(validate_registry_host("localhost:5000").is_ok());
}

#[test]
fn validate_registry_host_rejects_scheme() {
    let err = validate_registry_host("https://ghcr.io").unwrap_err();
    assert!(err.to_string().contains("scheme or path"));
}

#[test]
fn validate_registry_host_rejects_path() {
    let err = validate_registry_host("ghcr.io/my-org").unwrap_err();
    assert!(err.to_string().contains("scheme or path"));
}

#[test]
fn read_docker_registry_secret_value_reads_password_from_file() {
    let dir = tempfile::tempdir().expect("create temp dir");
    let password_file = dir.path().join("password.txt");
    fs::write(&password_file, "file-token\n").expect("write password file");

    let value = read_docker_registry_secret_value(
        Some("ghcr.io".to_string()),
        Some("octocat".to_string()),
        None,
        Some(password_file),
    )
    .expect("read succeeds")
    .expect("value present");

    let json = serde_json::to_value(&value).expect("serialize");
    assert_eq!(json["registry_host"], "ghcr.io");
    assert_eq!(json["username"], "octocat");
    assert_eq!(json["password"], "file-token");
}

#[test]
fn read_integration_app_secret_value_reads_both_secrets_from_files() {
    let dir = tempfile::tempdir().expect("create temp dir");
    let client_secret_file = dir.path().join("client.txt");
    let webhook_secret_file = dir.path().join("webhook.txt");
    fs::write(&client_secret_file, "client-secret\n").expect("write client secret file");
    fs::write(&webhook_secret_file, "webhook-secret\r\n").expect("write webhook secret file");

    let value = read_integration_app_secret_value(
        IntegrationAppType::Linear,
        None,
        Some(client_secret_file),
        None,
        Some(webhook_secret_file),
    )
    .expect("read succeeds")
    .expect("value present");

    let json = serde_json::to_value(&value).expect("serialize");
    assert_eq!(json["integration_type"], "linear");
    assert_eq!(json["client_secret"], "client-secret");
    assert_eq!(json["webhook_secret"], "webhook-secret");
}

#[test]
fn read_integration_app_secret_field_requires_a_value_outside_a_terminal() {
    let err = read_integration_app_secret_field(None, None, "Client secret:", false).unwrap_err();
    assert!(err.to_string().contains("non-interactive mode"));

    let value = read_integration_app_secret_field(
        Some("from-flag".to_string()),
        None,
        "Client secret:",
        false,
    )
    .expect("read succeeds");
    assert_eq!(value.as_deref(), Some("from-flag"));
}

#[test]
fn integration_app_credential_cannot_be_updated_with_a_value() {
    let err =
        make_secret_value_from_gql_type(ManagedSecretType::IntegrationAppCredential, "new-value")
            .unwrap_err();
    assert!(err.to_string().contains("re-create the secret"));
}

#[test]
fn unknown_secret_type_cannot_be_updated_with_a_value() {
    let err = make_secret_value_from_gql_type(ManagedSecretType::Unknown, "new-value").unwrap_err();
    assert!(err.to_string().contains("Update Warp"));
}

#[test]
fn unknown_secret_type_is_listed_as_unknown() {
    let secret_info = |secret_type| SecretInfo {
        name: "SECRET".to_string(),
        scope: "Personal".to_string(),
        secret_type,
        created_at: DateTime::UNIX_EPOCH,
        updated_at: DateTime::UNIX_EPOCH,
    };

    let unknown = secret_info(ManagedSecretType::Unknown);
    assert_eq!(format_secret_type(&unknown.secret_type), "Unknown");
    let json = serde_json::to_value(&unknown).expect("serialize unknown type");
    assert_eq!(json["type"], "UNKNOWN");

    let json = serde_json::to_value(secret_info(ManagedSecretType::RawValue))
        .expect("serialize known type");
    assert_eq!(json["type"], "RAW_VALUE");
}
