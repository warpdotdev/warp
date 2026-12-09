use anyhow::{Result, bail};
use warp_cli::agent::{Harness, HarnessTransport};
use warp_managed_secrets::ManagedSecretValue;

use super::*;
use crate::ai::agent_sdk::driver::harness::{HarnessKind, harness_kind};

fn gateway(protocol: GatewayProtocol) -> ResolvedGateway {
    ResolvedGateway {
        version: 1,
        model_id: uuid::Uuid::new_v4(),
        protocol,
        base_url: "https://gateway.example/v1/responses".into(),
        model: "deployment".into(),
        credential: GatewayCredential::ApiKey {
            api_key: "private-test-key".into(),
        },
    }
}

#[test]
fn acp_gateway_launch_keeps_credentials_out_of_resolved_environment() {
    use crate::ai::agent_sdk::driver::{AgentDriverOptions, split_run_options};

    for (harness, protocol) in [
        (Harness::Claude, GatewayProtocol::AnthropicMessages),
        (Harness::Codex, GatewayProtocol::OpenAiResponses),
    ] {
        let root = tempfile::tempdir().unwrap();
        let (_, config) = split_run_options(AgentDriverOptions {
            working_dir: root.path().to_path_buf(),
            selected_harness: harness,
            harness_transport: HarnessTransport::Acp,
            gateway: Some(gateway(protocol)),
            secrets: HashMap::from([(
                "ORDINARY_SECRET".into(),
                ManagedSecretValue::raw_value("ordinary"),
            )]),
            ..Default::default()
        })
        .unwrap();

        assert!(
            !config
                .resolved_env_vars
                .values()
                .any(|value| { value.to_string_lossy().contains("private-test-key") }),
            "{harness} leaked the gateway key into the shell environment"
        );
        assert!(
            !config
                .resolved_env_vars
                .contains_key(&OsString::from("ANTHROPIC_BASE_URL"))
        );
        let codex_config = config
            .resolved_env_vars
            .get(&OsString::from("CODEX_CONFIG"));
        if harness == Harness::Codex {
            let value: serde_json::Value =
                serde_json::from_str(codex_config.unwrap().to_str().unwrap()).unwrap();
            assert_eq!(value, serde_json::json!({"model": "deployment"}));
        } else {
            assert!(codex_config.is_none());
        }
        assert_eq!(
            config.third_party_harness_model_config.unwrap().model_id,
            "deployment"
        );
        assert_eq!(config.gateway.unwrap().api_key(), "private-test-key");
        assert_eq!(config.secrets.len(), 1);
        assert!(config.secrets.contains_key("ORDINARY_SECRET"));
    }
}

fn config(harness: Harness, gateway: &ResolvedGateway) -> Result<GatewayLaunchConfig> {
    let HarnessKind::ThirdParty(harness) = harness_kind(harness, HarnessTransport::Acp)? else {
        bail!("unsupported")
    };
    Ok(harness.gateway_config(gateway)?)
}

#[test]
fn incompatible_gateway_fails_instead_of_using_default_provider() {
    let anthropic_gateway = gateway(GatewayProtocol::AnthropicMessages);
    assert!(config(Harness::Codex, &anthropic_gateway).is_err());
    assert!(config(Harness::Claude, &gateway(GatewayProtocol::OpenAiResponses)).is_err());
    let HarnessKind::ThirdParty(codex) =
        harness_kind(Harness::Codex, HarnessTransport::Pty).unwrap()
    else {
        panic!("expected Codex")
    };
    assert!(codex.gateway_config(&anthropic_gateway).is_err());
}

#[test]
fn gateway_validation_rejects_unsafe_url() {
    let mut gateway = gateway(GatewayProtocol::OpenAiResponses);
    gateway.base_url = "https://user:password@gateway.example/v1".into();
    assert!(gateway.validate().is_err());
}

#[test]
fn claude_pty_rejects_gateway_configuration_before_resolving_environment() {
    use crate::ai::agent_sdk::driver::{AgentDriverError, AgentDriverOptions, split_run_options};
    let root = tempfile::tempdir().unwrap();
    let result = split_run_options(AgentDriverOptions {
        working_dir: root.path().to_path_buf(),
        selected_harness: Harness::Claude,
        harness_transport: HarnessTransport::Pty,
        gateway: Some(gateway(GatewayProtocol::AnthropicMessages)),
        ..Default::default()
    });
    assert!(matches!(
        result,
        Err(AgentDriverError::ConfigBuildFailed(_))
    ));
}

#[test]
fn legacy_launch_keeps_model_credentials_and_auth_preflight() {
    use cloud_object_models::HarnessModelConfig;

    use crate::ai::agent_sdk::driver::{AgentDriverOptions, split_run_options};
    let root = tempfile::tempdir().unwrap();
    let (_, config) = split_run_options(AgentDriverOptions {
        working_dir: root.path().to_path_buf(),
        selected_harness: Harness::Claude,
        third_party_harness_model_config: Some(HarnessModelConfig {
            model_id: "legacy-model".into(),
            reasoning_level: None,
        }),
        environment_variables: HashMap::from([("ANTHROPIC_API_KEY".into(), "worker-key".into())]),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(
        config.third_party_harness_model_config.unwrap().model_id,
        "legacy-model"
    );
    assert_eq!(
        config.resolved_env_vars[&OsString::from("ANTHROPIC_API_KEY")],
        "worker-key"
    );
    assert!(config.gateway.is_none());
}
