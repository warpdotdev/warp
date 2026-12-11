use serde_json::json;
use warp_cli::agent::Harness;

use super::super::protocol::AcpAdvertisedSetting;
use super::{ConfigMethod, ModelConfigMethods, find_supported_setting_id};

#[test]
fn selection_uses_categories_and_grouped_values_instead_of_adapter_ids() {
    let settings: Vec<AcpAdvertisedSetting> = serde_json::from_value(json!([
        {
            "id": "adapter-specific-model",
            "category": "model",
            "type": "select",
            "options": [{
                "group": "OpenAI",
                "options": [{"value": "openai/custom/model", "name": "Custom model"}]
            }]
        },
        {
            "id": "reasoning_effort",
            "category": "thought_level",
            "type": "select",
            "options": [{"value": "high", "name": "High"}]
        }
    ]))
    .unwrap();

    assert_eq!(
        find_supported_setting_id(&settings, "model", "openai/custom/model").unwrap(),
        "adapter-specific-model"
    );
    assert_eq!(
        find_supported_setting_id(&settings, "thought_level", "high").unwrap(),
        "reasoning_effort"
    );
}

#[test]
fn native_config_needs_no_unadvertised_setting() {
    assert_eq!(
        ConfigMethod::NativeConfig
            .acp_setting_id(&[], "thought_level", "provider-specific-effort",)
            .unwrap(),
        None
    );
}

#[test]
fn acp_config_requires_an_advertised_setting() {
    assert!(
        ConfigMethod::Acp
            .acp_setting_id(&[], "thought_level", "high")
            .is_err()
    );
}

#[test]
fn native_config_is_validated_without_an_acp_request() {
    let settings = serde_json::from_value::<Vec<AcpAdvertisedSetting>>(json!([{
        "id": "reasoning_effort",
        "category": "thought_level",
        "type": "select",
        "options": [{"value": "low", "name": "Low"}]
    }]))
    .unwrap();

    assert!(
        ConfigMethod::NativeConfig
            .acp_setting_id(&settings, "thought_level", "high",)
            .is_err()
    );
    assert_eq!(
        ConfigMethod::NativeConfig
            .acp_setting_id(&settings, "thought_level", "low",)
            .unwrap(),
        None
    );
}

#[test]
fn codex_model_uses_acp_and_reasoning_uses_native_config() {
    let methods = ModelConfigMethods::for_harness(Harness::Codex);

    assert_eq!(methods.model, ConfigMethod::Acp);
    assert_eq!(methods.reasoning, ConfigMethod::NativeConfig);
    assert!(
        methods
            .model
            .acp_setting_id(&[], "model", "custom-model")
            .is_err()
    );
}

#[test]
fn pi_model_and_reasoning_use_acp() {
    let methods = ModelConfigMethods::for_harness(Harness::Pi);

    assert_eq!(methods.model, ConfigMethod::Acp);
    assert_eq!(methods.reasoning, ConfigMethod::Acp);
}

#[test]
fn claude_model_and_reasoning_use_acp() {
    let methods = ModelConfigMethods::for_harness(Harness::Claude);

    assert_eq!(methods.model, ConfigMethod::Acp);
    assert_eq!(methods.reasoning, ConfigMethod::Acp);
}

#[test]
fn unavailable_values_are_rejected() {
    let settings: Vec<AcpAdvertisedSetting> = serde_json::from_value(json!([{
        "id": "thinking",
        "category": "thought_level",
        "type": "select",
        "options": [{"value": "off", "name": "Off"}]
    }]))
    .unwrap();

    assert!(find_supported_setting_id(&settings, "thought_level", "high").is_err());
    assert!(find_supported_setting_id(&[], "model", "openai/gpt-model").is_err());
}
