use anyhow::{Result, bail};
use warp_cli::agent::{Harness, HarnessTransport};

use super::*;
use crate::ai::agent_sdk::driver::harness::{HarnessKind, harness_kind};

fn gateway(protocol: GatewayProtocol) -> ResolvedGateway {
    ResolvedGateway {
        version: 1,
        model_id: uuid::Uuid::new_v4(),
        protocol,
        base_url: "https://gateway.example/v1/responses".into(),
        model: "deployment".into(),
        reasoning_effort: None,
        credential: GatewayCredential::ApiKey {
            api_key: "private-test-key".into(),
        },
    }
}

fn config(harness: Harness, gateway: &ResolvedGateway) -> Result<GatewayLaunchConfig> {
    let HarnessKind::ThirdParty(harness) = harness_kind(harness, HarnessTransport::Acp)? else {
        bail!("unsupported")
    };
    Ok(harness.gateway_config(gateway)?)
}

#[test]
fn codex_config_references_key_without_serializing_it() {
    let settings = config(Harness::Codex, &gateway(GatewayProtocol::OpenAiResponses)).unwrap();
    let value = settings.env[&OsString::from("CODEX_CONFIG")]
        .to_str()
        .unwrap();
    assert!(!value.contains("private-test-key"));
    let value: serde_json::Value = serde_json::from_str(value).unwrap();
    assert_eq!(
        value["model_providers"]["warp-gateway"]["env_key"],
        "WARP_CODEX_GATEWAY_API_KEY"
    );
    assert_eq!(
        value["model_providers"]["warp-gateway"]["base_url"],
        "https://gateway.example/v1"
    );
    assert_eq!(settings.model, "deployment");
    assert_eq!(
        settings.env[&OsString::from("WARP_CODEX_GATEWAY_API_KEY")],
        "private-test-key"
    );
}

#[test]
fn incompatible_gateway_fails_instead_of_using_default_provider() {
    let gateway = gateway(GatewayProtocol::AnthropicMessages);
    assert!(config(Harness::Codex, &gateway).is_err());
    let HarnessKind::ThirdParty(codex) =
        harness_kind(Harness::Codex, HarnessTransport::Pty).unwrap()
    else {
        panic!("expected Codex")
    };
    assert!(codex.gateway_config(&gateway).is_err());
}

#[test]
fn claude_messages_route_uses_api_root_and_pins_selected_model() {
    let mut gateway = gateway(GatewayProtocol::AnthropicMessages);
    gateway.base_url = "https://gateway.example/proxy/v1/messages/".into();
    let settings = config(Harness::Claude, &gateway).unwrap();
    assert_eq!(
        settings.env[&OsString::from("ANTHROPIC_BASE_URL")],
        "https://gateway.example/proxy"
    );
    assert_eq!(
        settings.env[&OsString::from("ANTHROPIC_API_KEY")],
        "private-test-key"
    );
    assert_eq!(
        settings.env[&OsString::from("ANTHROPIC_DEFAULT_HAIKU_MODEL")],
        "deployment"
    );
    assert_eq!(settings.env[&OsString::from("CLAUDE_CODE_OAUTH_TOKEN")], "");
    assert_eq!(settings.model, "deployment");
}

#[test]
fn gateway_validation_rejects_unsafe_url() {
    let mut gateway = gateway(GatewayProtocol::OpenAiResponses);
    gateway.base_url = "https://user:password@gateway.example/v1".into();
    assert!(gateway.validate().is_err());
}

#[test]
fn typed_gateway_overrides_worker_endpoint_without_becoming_a_task_secret() {
    use warp_managed_secrets::ManagedSecretValue;

    use crate::ai::agent_sdk::driver::{AgentDriverOptions, split_run_options};
    let root = tempfile::tempdir().unwrap();
    let gateway = gateway(GatewayProtocol::AnthropicMessages);
    let options = AgentDriverOptions {
        working_dir: root.path().to_path_buf(),
        selected_harness: Harness::Claude,
        gateway: Some(gateway),
        secrets: HashMap::from([(
            "ORDINARY_SECRET".into(),
            ManagedSecretValue::raw_value("ordinary"),
        )]),
        environment_variables: HashMap::from([("ANTHROPIC_API_KEY".into(), "worker-key".into())]),
        ..Default::default()
    };
    let (_, config) = split_run_options(options).unwrap();
    assert!(config.gateway.is_some());
    assert_eq!(config.secrets.len(), 1);
    assert!(config.secrets.contains_key("ORDINARY_SECRET"));
    assert_eq!(
        config.resolved_env_vars[&OsString::from("ANTHROPIC_API_KEY")],
        "private-test-key"
    );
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

#[test]
fn responses_gateway_effort_is_defaulted_without_overriding_harness_selection() {
    use cloud_object_models::HarnessModelConfig;

    use crate::ai::agent_sdk::driver::{AgentDriverOptions, split_run_options};

    let root = tempfile::tempdir().unwrap();
    for (harness, protocol, explicit, saved, expected) in [
        (
            Harness::Codex,
            GatewayProtocol::OpenAiResponses,
            None,
            Some(" high "),
            Some("high"),
        ),
        (
            Harness::Codex,
            GatewayProtocol::OpenAiResponses,
            Some("low"),
            Some("high"),
            Some("low"),
        ),
        (
            Harness::Codex,
            GatewayProtocol::OpenAiResponses,
            Some(""),
            Some("high"),
            Some("high"),
        ),
        (
            Harness::Codex,
            GatewayProtocol::OpenAiResponses,
            None,
            None,
            None,
        ),
        (
            Harness::Pi,
            GatewayProtocol::OpenAiResponses,
            None,
            Some("high"),
            Some("high"),
        ),
        (
            Harness::Claude,
            GatewayProtocol::AnthropicMessages,
            None,
            Some("high"),
            None,
        ),
    ] {
        let mut gateway = gateway(protocol);
        gateway.reasoning_effort = saved.map(str::to_owned);
        let (_, config) = split_run_options(AgentDriverOptions {
            working_dir: root.path().to_path_buf(),
            selected_harness: harness,
            harness_transport: HarnessTransport::Acp,
            gateway: Some(gateway),
            third_party_harness_model_config: explicit.map(|level| HarnessModelConfig {
                model_id: "selected-model".into(),
                reasoning_level: Some(level.into()),
            }),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(
            config
                .third_party_harness_model_config
                .unwrap()
                .reasoning_level
                .as_deref(),
            expected
        );
    }
}
