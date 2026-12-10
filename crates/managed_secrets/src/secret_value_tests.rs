use warp_graphql::managed_secrets::ManagedSecretType;

use crate::secret_value::{ManagedSecretValue, VaultSecretReference};

#[test]
fn llm_provider_task_secret_wire_value_converts_without_exposing_credentials() {
    let wire = serde_json::json!({
        "__typename": "ManagedSecretLlmProviderApiKeyValue",
        "providerId": "openai",
        "apiKey": "private-key",
        "baseUrl": "https://example.test/v1"
    });
    let value: warp_graphql::queries::task_secrets::ManagedSecretValue =
        serde_json::from_value(wire).unwrap();
    assert!(!format!("{value:?}").contains("private-key"));

    let secrets = crate::convert_task_secrets(std::collections::HashMap::from([(
        "OPENAI".to_owned(),
        value,
    )]))
    .unwrap();
    assert_eq!(
        serde_json::to_value(&secrets["OPENAI"]).unwrap(),
        serde_json::json!({
            "provider_id": "openai",
            "api_key": "private-key",
            "base_url": "https://example.test/v1"
        })
    );
}

#[test]
fn llm_provider_payload_omits_absent_endpoint_and_redacts_debug() {
    let secret = ManagedSecretValue::llm_provider_api_key("google", "private-key", None);
    assert_eq!(
        serde_json::to_string(&secret).unwrap(),
        r#"{"provider_id":"google","api_key":"private-key"}"#
    );
    assert_eq!(
        format!("{secret:?}"),
        "ManagedSecret::LlmProviderApiKey { .. }"
    );
}

/// Test to ensure that `raw_value` secrets are serialized in the format that the server expects.
#[test]
fn test_serialize_raw_value() {
    let secret = ManagedSecretValue::RawValue {
        value: "secret".to_string(),
    };
    let serialized = serde_json::to_string(&secret).expect("failed to serialize");
    assert_eq!(serialized, "{\"value\":\"secret\"}");
}

/// Test to ensure that the [`ManagedSecretValue`] debug representation does not leak the secret value.
#[test]
fn test_debug_representation_no_secrets() {
    let secret = ManagedSecretValue::RawValue {
        value: "secret".to_string(),
    };
    let debug_representation = format!("{:?}", secret);
    assert!(
        !debug_representation.contains("secret"),
        "debug representation contains secret value: {debug_representation}"
    );
}

/// Test to ensure that `anthropic_api_key` secrets are serialized in the format that the server expects.
#[test]
fn test_serialize_anthropic_api_key() {
    let secret = ManagedSecretValue::AnthropicApiKey {
        api_key: "sk-ant-test-key".to_string(),
    };
    let serialized = serde_json::to_string(&secret).expect("failed to serialize");
    assert_eq!(serialized, "{\"api_key\":\"sk-ant-test-key\"}");
}

/// Test to ensure that the [`ManagedSecretValue::AnthropicApiKey`] debug representation does not leak the API key.
#[test]
fn test_debug_representation_no_secrets_anthropic_api_key() {
    let secret = ManagedSecretValue::AnthropicApiKey {
        api_key: "sk-ant-secret-key".to_string(),
    };
    let debug_representation = format!("{:?}", secret);
    assert!(
        !debug_representation.contains("sk-ant-secret-key"),
        "debug representation contains secret value: {debug_representation}"
    );
}

/// Test to ensure that `anthropic_bedrock_api_key` secrets are serialized in the format that the server expects.
#[test]
fn test_serialize_anthropic_bedrock_api_key() {
    let secret = ManagedSecretValue::AnthropicBedrockApiKey {
        aws_bearer_token_bedrock: "test-token".to_string(),
        aws_region: "us-east-1".to_string(),
    };
    let serialized = serde_json::to_string(&secret).expect("failed to serialize");
    assert_eq!(
        serialized,
        "{\"aws_bearer_token_bedrock\":\"test-token\",\"aws_region\":\"us-east-1\"}"
    );
}

/// Test to ensure that `anthropic_bedrock_access_key` secrets are serialized in the format that the server expects.
#[test]
fn test_serialize_anthropic_bedrock_access_key() {
    let secret = ManagedSecretValue::AnthropicBedrockAccessKey {
        aws_access_key_id: "AKIAIOSFODNN7EXAMPLE".to_string(),
        aws_secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".to_string(),
        aws_session_token: Some("FwoGZXIvYXdzEBY".to_string()),
        aws_region: "us-east-1".to_string(),
    };
    let serialized = serde_json::to_string(&secret).expect("failed to serialize");
    assert_eq!(
        serialized,
        "{\"aws_access_key_id\":\"AKIAIOSFODNN7EXAMPLE\",\"aws_secret_access_key\":\"wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY\",\"aws_session_token\":\"FwoGZXIvYXdzEBY\",\"aws_region\":\"us-east-1\"}"
    );
}

/// Test to ensure that an `anthropic_bedrock_access_key` secret with no session
/// token (i.e. persistent IAM credentials) omits the `aws_session_token` field
/// from the JSON payload sent to the server.
#[test]
fn test_serialize_anthropic_bedrock_access_key_without_session_token() {
    let secret = ManagedSecretValue::AnthropicBedrockAccessKey {
        aws_access_key_id: "AKIAIOSFODNN7EXAMPLE".to_string(),
        aws_secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".to_string(),
        aws_session_token: None,
        aws_region: "us-east-1".to_string(),
    };
    let serialized = serde_json::to_string(&secret).expect("failed to serialize");
    assert_eq!(
        serialized,
        "{\"aws_access_key_id\":\"AKIAIOSFODNN7EXAMPLE\",\"aws_secret_access_key\":\"wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY\",\"aws_region\":\"us-east-1\"}"
    );
    assert!(
        !serialized.contains("aws_session_token"),
        "aws_session_token must not appear in serialized JSON when None: {serialized}"
    );
}

/// Test that the constructor helper correctly passes an optional session token through.
#[test]
fn test_anthropic_bedrock_access_key_constructor_optional_session_token() {
    let with_token = ManagedSecretValue::anthropic_bedrock_access_key(
        "AKID",
        "secret",
        Some("token".to_string()),
        "us-east-1",
    );
    match with_token {
        ManagedSecretValue::AnthropicBedrockAccessKey {
            aws_session_token, ..
        } => assert_eq!(aws_session_token.as_deref(), Some("token")),
        _ => panic!("unexpected variant"),
    }

    let without_token =
        ManagedSecretValue::anthropic_bedrock_access_key("AKID", "secret", None, "us-east-1");
    match without_token {
        ManagedSecretValue::AnthropicBedrockAccessKey {
            aws_session_token, ..
        } => assert!(aws_session_token.is_none()),
        _ => panic!("unexpected variant"),
    }
}

/// Test to ensure that the [`ManagedSecretValue::AnthropicBedrockAccessKey`] debug representation does not leak secrets.
#[test]
fn test_debug_representation_no_secrets_anthropic_bedrock_access_key() {
    let secret = ManagedSecretValue::AnthropicBedrockAccessKey {
        aws_access_key_id: "AKIAIOSFODNN7EXAMPLE".to_string(),
        aws_secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".to_string(),
        aws_session_token: Some("FwoGZXIvYXdzEBY".to_string()),
        aws_region: "us-west-2".to_string(),
    };
    let debug_representation = format!("{:?}", secret);
    assert!(
        !debug_representation.contains("AKIAIOSFODNN7EXAMPLE"),
        "debug representation contains aws_access_key_id: {debug_representation}"
    );
    assert!(
        !debug_representation.contains("wJalrXUtnFEMI"),
        "debug representation contains aws_secret_access_key: {debug_representation}"
    );
    assert!(
        !debug_representation.contains("FwoGZXIvYXdzEBY"),
        "debug representation contains aws_session_token: {debug_representation}"
    );
    assert!(
        !debug_representation.contains("us-west-2"),
        "debug representation contains aws_region: {debug_representation}"
    );
}

mod validate_field_sizes {
    use crate::secret_value::{
        ENV_VAR_ANTHROPIC_API_KEY, ENV_VAR_AWS_ACCESS_KEY_ID, ENV_VAR_AWS_BEARER_TOKEN_BEDROCK,
        ENV_VAR_AWS_SECRET_ACCESS_KEY, ENV_VAR_AWS_SESSION_TOKEN, ENV_VAR_OPENAI_API_KEY,
        MAX_SECRET_FIELD_BYTES, ManagedSecretValue,
    };

    const NAME: &str = "my-secret";

    fn oversized_for_key(env_key: &str) -> String {
        "x".repeat(MAX_SECRET_FIELD_BYTES - env_key.len() + 1)
    }

    #[test]
    fn combined_at_limit_is_valid() {
        let name = "K";
        let value = "x".repeat(MAX_SECRET_FIELD_BYTES - 2);
        let secret = ManagedSecretValue::raw_value(value);
        assert!(secret.validate_field_sizes(name).is_ok());
    }

    #[test]
    fn combined_one_over_limit_is_rejected() {
        let name = "K";
        let value = "x".repeat(MAX_SECRET_FIELD_BYTES - 1);
        let secret = ManagedSecretValue::raw_value(value);
        assert!(secret.validate_field_sizes(name).is_err());
    }

    #[test]
    fn raw_value_over_limit_is_rejected() {
        let secret = ManagedSecretValue::raw_value(oversized_for_key(NAME));
        let err = secret.validate_field_sizes(NAME).unwrap_err();
        assert!(err.to_string().contains(&format!("'{NAME}'")));
    }

    #[test]
    fn raw_value_combined_name_and_value_over_limit_is_rejected() {
        let half = MAX_SECRET_FIELD_BYTES / 2;
        let name = "x".repeat(half + 1);
        let value = "y".repeat(half);
        let secret = ManagedSecretValue::raw_value(value);
        assert!(secret.validate_field_sizes(&name).is_err());
    }

    #[test]
    fn anthropic_api_key_over_limit_is_rejected() {
        let secret =
            ManagedSecretValue::anthropic_api_key(oversized_for_key(ENV_VAR_ANTHROPIC_API_KEY));
        let err = secret.validate_field_sizes(NAME).unwrap_err();
        assert!(
            err.to_string()
                .contains(&format!("'{ENV_VAR_ANTHROPIC_API_KEY}'"))
        );
    }

    #[test]
    fn anthropic_bedrock_api_key_token_over_limit_is_rejected() {
        let secret = ManagedSecretValue::anthropic_bedrock_api_key(
            oversized_for_key(ENV_VAR_AWS_BEARER_TOKEN_BEDROCK),
            "us-east-1",
        );
        let err = secret.validate_field_sizes(NAME).unwrap_err();
        assert!(
            err.to_string()
                .contains(&format!("'{ENV_VAR_AWS_BEARER_TOKEN_BEDROCK}'"))
        );
    }

    #[test]
    fn anthropic_bedrock_access_key_access_key_id_over_limit_is_rejected() {
        let secret = ManagedSecretValue::anthropic_bedrock_access_key(
            oversized_for_key(ENV_VAR_AWS_ACCESS_KEY_ID),
            "secret",
            None,
            "us-east-1",
        );
        let err = secret.validate_field_sizes(NAME).unwrap_err();
        assert!(
            err.to_string()
                .contains(&format!("'{ENV_VAR_AWS_ACCESS_KEY_ID}'"))
        );
    }

    #[test]
    fn anthropic_bedrock_access_key_secret_over_limit_is_rejected() {
        let secret = ManagedSecretValue::anthropic_bedrock_access_key(
            "AKID",
            oversized_for_key(ENV_VAR_AWS_SECRET_ACCESS_KEY),
            None,
            "us-east-1",
        );
        let err = secret.validate_field_sizes(NAME).unwrap_err();
        assert!(
            err.to_string()
                .contains(&format!("'{ENV_VAR_AWS_SECRET_ACCESS_KEY}'"))
        );
    }

    #[test]
    fn anthropic_bedrock_access_key_session_token_over_limit_is_rejected() {
        let secret = ManagedSecretValue::anthropic_bedrock_access_key(
            "AKID",
            "secret",
            Some(oversized_for_key(ENV_VAR_AWS_SESSION_TOKEN)),
            "us-east-1",
        );
        let err = secret.validate_field_sizes(NAME).unwrap_err();
        assert!(
            err.to_string()
                .contains(&format!("'{ENV_VAR_AWS_SESSION_TOKEN}'"))
        );
    }

    #[test]
    fn openai_api_key_over_limit_is_rejected() {
        let secret =
            ManagedSecretValue::openai_api_key(oversized_for_key(ENV_VAR_OPENAI_API_KEY), None);
        let err = secret.validate_field_sizes(NAME).unwrap_err();
        assert!(
            err.to_string()
                .contains(&format!("'{ENV_VAR_OPENAI_API_KEY}'"))
        );
    }

    #[test]
    fn valid_secret_passes() {
        let secret = ManagedSecretValue::anthropic_bedrock_access_key(
            "AKIAIOSFODNN7EXAMPLE",
            "wJalrXUtnFEMI/K7MDENG/bPxRfi",
            Some("session-token".to_owned()),
            "us-east-1",
        );
        assert!(secret.validate_field_sizes(NAME).is_ok());
    }

    #[test]
    fn raw_value_name_at_limit_is_rejected() {
        // A name this long causes `name.len() + 1 == MAX_SECRET_FIELD_BYTES`, which
        // would underflow the usize subtraction without the upfront guard.
        let name = "x".repeat(MAX_SECRET_FIELD_BYTES - 1);
        let secret = ManagedSecretValue::raw_value("value");
        assert!(secret.validate_field_sizes(&name).is_err());
    }
}

/// Test to ensure that the [`ManagedSecretValue::AnthropicBedrockApiKey`] debug representation does not leak secrets.
#[test]
fn test_debug_representation_no_secrets_anthropic_bedrock_api_key() {
    let secret = ManagedSecretValue::AnthropicBedrockApiKey {
        aws_bearer_token_bedrock: "secret-token".to_string(),
        aws_region: "us-west-2".to_string(),
    };
    let debug_representation = format!("{:?}", secret);
    assert!(
        !debug_representation.contains("secret-token"),
        "debug representation contains secret value: {debug_representation}"
    );
    assert!(
        !debug_representation.contains("us-west-2"),
        "debug representation contains aws_region: {debug_representation}"
    );
}

/// Test to ensure that `docker_registry` secrets are serialized in the format that the server expects.
#[test]
fn test_serialize_docker_registry() {
    let secret =
        ManagedSecretValue::docker_registry("us-docker.pkg.dev", "_json_key", "secret-pass");
    let serialized = serde_json::to_string(&secret).expect("failed to serialize");
    assert_eq!(
        serialized,
        "{\"registry_host\":\"us-docker.pkg.dev\",\"username\":\"_json_key\",\"password\":\"secret-pass\"}"
    );
}

/// Test to ensure that the [`ManagedSecretValue::DockerRegistry`] debug representation does not leak the password.
#[test]
fn test_debug_representation_no_secrets_docker_registry() {
    let secret =
        ManagedSecretValue::docker_registry("us-docker.pkg.dev", "_json_key", "secret-pass");
    let debug_representation = format!("{:?}", secret);
    assert!(
        !debug_representation.contains("secret-pass"),
        "debug representation contains password: {debug_representation}"
    );
}

/// A registry credential is never injected as an environment variable, so it has no
/// field-size limit to enforce - unlike every other secret type, which does.
#[test]
fn test_docker_registry_field_sizes_never_rejected() {
    let secret = ManagedSecretValue::docker_registry(
        "us-docker.pkg.dev",
        "_json_key",
        "x".repeat(1024 * 1024),
    );
    assert!(secret.validate_field_sizes("my-secret").is_ok());
}

/// Test to ensure that `aws_ecr_credential` secrets are serialized in the format that the
/// server expects.
#[test]
fn test_serialize_aws_ecr_credential() {
    let secret = ManagedSecretValue::aws_ecr_credential(
        "123456789012.dkr.ecr.us-east-1.amazonaws.com",
        "arn:aws:iam::123456789012:role/warp-ecr-pull-role",
    );
    let serialized = serde_json::to_string(&secret).expect("failed to serialize");
    assert_eq!(
        serialized,
        "{\"registry_host\":\"123456789012.dkr.ecr.us-east-1.amazonaws.com\",\"role_arn\":\"arn:aws:iam::123456789012:role/warp-ecr-pull-role\"}"
    );
}

/// Neither field of an `aws_ecr_credential` secret is itself sensitive, but the debug
/// representation still redacts it like every other variant, for consistency and so a
/// future field addition doesn't have to remember to add redaction.
#[test]
fn test_debug_representation_no_secrets_aws_ecr_credential() {
    let secret = ManagedSecretValue::aws_ecr_credential(
        "123456789012.dkr.ecr.us-east-1.amazonaws.com",
        "arn:aws:iam::123456789012:role/warp-ecr-pull-role",
    );
    let debug_representation = format!("{:?}", secret);
    assert!(
        !debug_representation.contains("warp-ecr-pull-role"),
        "debug representation contains role_arn: {debug_representation}"
    );
}

#[test]
fn test_serialize_http_bearer_and_redact_debug() {
    let secret = ManagedSecretValue::http_bearer(
        "api.github.com",
        vec!["GET".to_owned()],
        vec!["/user".to_owned()],
        "bearer-secret",
    );
    assert_eq!(
        serde_json::to_string(&secret).expect("failed to serialize"),
        r#"{"host":"api.github.com","allowed_methods":["GET"],"path_prefixes":["/user"],"bearer_token":"bearer-secret"}"#
    );
    assert_eq!(format!("{secret:?}"), "ManagedSecret::HttpBearer { .. }");
    assert!(secret.validate_field_sizes("GITHUB").is_ok());
}

fn vault_reference(namespace: Option<&str>) -> VaultSecretReference {
    VaultSecretReference {
        address: "https://vault.example.com:8200".to_owned(),
        namespace: namespace.map(str::to_owned),
        auth_mount: "jwt".to_owned(),
        role: "oz-agent".to_owned(),
        secret_path: "secret/data/github".to_owned(),
        field: "token".to_owned(),
    }
}

#[test]
fn test_serialize_http_bearer_vault_and_redact_debug() {
    let secret = ManagedSecretValue::http_bearer_vault(
        "api.github.com",
        vec!["GET".to_owned()],
        vec!["/user".to_owned()],
        vault_reference(None),
    );
    assert_eq!(
        serde_json::to_string(&secret).expect("failed to serialize"),
        r#"{"host":"api.github.com","allowed_methods":["GET"],"path_prefixes":["/user"],"vault":{"address":"https://vault.example.com:8200","auth_mount":"jwt","role":"oz-agent","secret_path":"secret/data/github","field":"token"}}"#
    );
    assert_eq!(
        format!("{secret:?}"),
        "ManagedSecret::HttpBearerVault { .. }"
    );
    assert_eq!(secret.secret_type(), ManagedSecretType::HttpBearer);
    assert!(secret.validate_field_sizes("GITHUB").is_ok());
}

#[test]
fn test_serialize_http_bearer_vault_namespace() {
    let secret = ManagedSecretValue::http_bearer_vault(
        "api.github.com",
        vec!["GET".to_owned()],
        vec!["/".to_owned()],
        vault_reference(Some("admin")),
    );
    let json = serde_json::to_value(&secret).expect("failed to serialize");
    assert_eq!(json["vault"]["namespace"], "admin");
}

/// An AWS ECR credential is never injected as an environment variable, so it has no
/// field-size limit to enforce - same reasoning as `docker_registry`.
#[test]
fn test_aws_ecr_credential_field_sizes_never_rejected() {
    let secret = ManagedSecretValue::aws_ecr_credential(
        "123456789012.dkr.ecr.us-east-1.amazonaws.com",
        format!("arn:aws:iam::123456789012:role/{}", "x".repeat(1024 * 1024)),
    );
    assert!(secret.validate_field_sizes("my-secret").is_ok());
}
