use cloud_object_models::HarnessModelConfig;
use serde_json::json;
use warp_cli::agent::Harness;

use super::super::protocol::AcpAdvertisedSetting;
use super::{AcpHarness, ConfigMethod, find_supported_setting_id};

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
fn claude_gateway_reasoning_is_rejected_during_setting_resolution() {
    let config = HarnessModelConfig {
        model_id: "sonnet".into(),
        reasoning_level: Some("high".into()),
    };

    let methods = AcpHarness::model_config_methods(Harness::Claude, true);
    let (category, method, value) = methods.requested_settings(&config)[1];
    let error = method
        .acp_setting_id(&[], category, value.unwrap())
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Configuring thought_level is unsupported"
    );
}

#[test]
fn standard_claude_uses_reasoning_only_when_advertised() {
    let config = HarnessModelConfig {
        model_id: "default".into(),
        reasoning_level: Some("medium".into()),
    };
    let settings: Vec<AcpAdvertisedSetting> = serde_json::from_value(json!([{
        "id": "effort",
        "category": "thought_level",
        "type": "select",
        "options": [{"value": "medium", "name": "Medium"}]
    }]))
    .unwrap();

    let methods = AcpHarness::model_config_methods(Harness::Claude, false);
    let (category, method, value) = methods.requested_settings(&config)[1];
    let level = value.unwrap();
    assert_eq!(
        method.acp_setting_id(&settings, category, level).unwrap(),
        Some("effort")
    );
    assert_eq!(method.acp_setting_id(&[], category, level).unwrap(), None);
    assert!(method.acp_setting_id(&settings, category, "low").is_err());
}

#[test]
fn unsupported_settings_are_allowed_when_default_or_empty() {
    let config = HarnessModelConfig {
        model_id: "default".into(),
        reasoning_level: Some(String::new()),
    };
    let methods = AcpHarness::model_config_methods(Harness::Unknown, false);

    assert_eq!(
        methods.requested_settings(&config),
        [
            ("model", ConfigMethod::Unsupported, None),
            ("thought_level", ConfigMethod::Unsupported, None),
        ]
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
