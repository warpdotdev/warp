use super::*;

fn resolve_gateway(
    harness: Harness,
    protocol: &str,
) -> (HashMap<OsString, OsString>, Option<HarnessModelConfig>) {
    let mut secrets = HashMap::from([
        (CONFIG.into(), ManagedSecretValue::RawValue { value: json!({"version":1,"configId":"selected-model","protocol":protocol,"baseUrl":"https://gateway.example/v1/responses","model":"deployment","credentialRef":"credential"}).to_string() }),
        (KEY.into(), ManagedSecretValue::RawValue { value:"private-test-key".into() }),
    ]);
    let mut model = None;
    let env = resolve(harness, &mut secrets, &mut model).unwrap();
    assert!(secrets.is_empty());
    (env, model)
}

#[test]
fn codex_config_references_key_without_serializing_it() {
    let (env, model) = resolve_gateway(Harness::Codex, "OPENAI_RESPONSES");
    let config = env
        .get(&OsString::from("CODEX_CONFIG"))
        .unwrap()
        .to_str()
        .unwrap();
    assert!(!config.contains("private-test-key"));
    let config: serde_json::Value = serde_json::from_str(config).unwrap();
    assert_eq!(config["model_providers"]["warp-gateway"]["env_key"], KEY);
    assert_eq!(
        config["model_providers"]["warp-gateway"]["base_url"],
        "https://gateway.example/v1"
    );
    assert_eq!(model.unwrap().model_id, "deployment");
}

#[test]
fn pi_registers_metadata_with_env_reference_and_selects_registered_provider() {
    let (env, model) = resolve_gateway(Harness::Pi, "OPENAI_RESPONSES");
    let models = env
        .get(&OsString::from("WARP_GATEWAY_MODELS"))
        .unwrap()
        .to_str()
        .unwrap();
    assert!(!models.contains("private-test-key"));
    let models: serde_json::Value = serde_json::from_str(models).unwrap();
    assert_eq!(
        models["providers"]["warp-gateway"]["apiKey"],
        format!("${KEY}")
    );
    assert_eq!(model.unwrap().model_id, "warp-gateway/deployment");
}

#[test]
fn absent_gateway_preserves_legacy_selection() {
    let mut secrets = HashMap::new();
    let mut model = Some(HarnessModelConfig {
        model_id: "legacy".into(),
        reasoning_level: None,
    });
    assert!(
        resolve(Harness::Claude, &mut secrets, &mut model)
            .unwrap()
            .is_empty()
    );
    assert_eq!(model.unwrap().model_id, "legacy");
}

#[test]
fn incompatible_gateway_fails_instead_of_using_default_provider() {
    let mut secrets = HashMap::from([
        (CONFIG.into(), ManagedSecretValue::RawValue { value: json!({"version":1,"configId":"selected-model","protocol":"ANTHROPIC_MESSAGES","baseUrl":"https://gateway.example","model":"deployment","credentialRef":"credential"}).to_string() }),
        (KEY.into(), ManagedSecretValue::RawValue { value:"private-test-key".into() }),
    ]);
    let mut model = None;
    assert!(resolve(Harness::Codex, &mut secrets, &mut model).is_err());
    assert!(model.is_none());
}

#[test]
fn claude_messages_route_uses_api_root_and_pins_selected_model() {
    let mut secrets = HashMap::from([
        (CONFIG.into(), ManagedSecretValue::RawValue { value: json!({"version":1,"configId":"selected-model","protocol":"ANTHROPIC_MESSAGES","baseUrl":"https://gateway.example/proxy/v1/messages/","model":"deployment","credentialRef":"credential"}).to_string() }),
        (KEY.into(), ManagedSecretValue::RawValue { value:"private-test-key".into() }),
    ]);
    let mut model = None;
    let env = resolve(Harness::Claude, &mut secrets, &mut model).unwrap();
    assert_eq!(
        env[&OsString::from("ANTHROPIC_BASE_URL")],
        OsString::from("https://gateway.example/proxy")
    );
    assert_eq!(
        env[&OsString::from("ANTHROPIC_API_KEY")],
        OsString::from("private-test-key")
    );
    assert_eq!(
        env[&OsString::from("ANTHROPIC_DEFAULT_HAIKU_MODEL")],
        OsString::from("deployment")
    );
    assert_eq!(model.unwrap().model_id, "deployment");
}
