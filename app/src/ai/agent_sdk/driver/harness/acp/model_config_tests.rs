use cloud_object_models::HarnessModelConfig;
use serde_json::json;
use warp_cli::agent::Harness;

use super::super::protocol::AcpAdvertisedSetting;
use super::{AcpHarness, ConfigMethod, active_model, find_supported_setting_id};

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
fn claude_uses_the_advertised_reasoning_setting() {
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

    let methods = AcpHarness::model_config_methods(Harness::Claude);
    let (category, method, value) = methods.requested_settings(&config)[1];
    assert_eq!(
        method
            .acp_setting_id(&settings, category, value.unwrap())
            .unwrap(),
        Some("effort")
    );
}

#[test]
fn unsupported_settings_are_allowed_when_default_or_empty() {
    let config = HarnessModelConfig {
        model_id: "default".into(),
        reasoning_level: Some(String::new()),
    };
    let methods = AcpHarness::model_config_methods(Harness::Unknown);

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
fn unavailable_value_error_lists_offered_values_and_guidance() {
    let settings: Vec<AcpAdvertisedSetting> = serde_json::from_value(json!([
        {
            "id": "model",
            "category": "model",
            "type": "select",
            "options": [
                {"value": "gpt-5.4", "name": "GPT-5.4"},
                {"value": "", "name": "Empty"},
                {"unknown": true},
                {
                    "group": "More",
                    "options": [
                        {"value": "gpt-5.4", "name": "Duplicate"},
                        {"value": "gpt-5.3-codex", "name": "GPT-5.3 Codex"}
                    ]
                }
            ]
        },
        {
            "id": "model-text",
            "category": "model",
            "type": "text",
            "options": [{"value": "ignored-non-select", "name": "Ignored"}]
        },
        {
            "id": "thinking",
            "category": "thought_level",
            "type": "select",
            "options": [{"value": "off", "name": "Off"}]
        }
    ]))
    .unwrap();

    let err = find_supported_setting_id(&settings, "model", "gpt-6.2-sol")
        .unwrap_err()
        .to_string();
    assert_eq!(
        err,
        "ACP session does not offer model value 'gpt-6.2-sol' (offered: 'gpt-5.4', 'gpt-5.3-codex'). Choose an offered value or update the harness CLI/image."
    );
}

#[test]
fn unavailable_value_error_bounds_long_offered_lists() {
    let options: Vec<_> = (1..=12)
        .map(|i| json!({"value": format!("model-{i}"), "name": format!("Model {i}")}))
        .collect();
    let settings: Vec<AcpAdvertisedSetting> = serde_json::from_value(json!([{
        "id": "model",
        "category": "model",
        "type": "select",
        "options": options
    }]))
    .unwrap();

    let err = find_supported_setting_id(&settings, "model", "missing")
        .unwrap_err()
        .to_string();
    assert_eq!(
        err,
        "ACP session does not offer model value 'missing' (offered: 'model-1', 'model-2', 'model-3', 'model-4', 'model-5', 'model-6', 'model-7', 'model-8', 'model-9', 'model-10', and 2 more). Choose an offered value or update the harness CLI/image."
    );
}

#[test]
fn unavailable_value_error_handles_empty_offered_choices() {
    let err_missing = find_supported_setting_id(&[], "model", "openai/gpt-model")
        .unwrap_err()
        .to_string();
    assert_eq!(
        err_missing,
        "ACP session does not offer model value 'openai/gpt-model' (no values advertised for 'model'). Choose a supported value or update the harness CLI/image."
    );

    let settings: Vec<AcpAdvertisedSetting> = serde_json::from_value(json!([{
        "id": "thinking",
        "category": "thought_level",
        "type": "select",
        "options": [{"value": "", "name": "Empty"}, {"unknown": true}]
    }]))
    .unwrap();
    let err_empty = find_supported_setting_id(&settings, "thought_level", "high")
        .unwrap_err()
        .to_string();
    assert_eq!(
        err_empty,
        "ACP session does not offer thought_level value 'high' (no values advertised for 'thought_level'). Choose a supported value or update the harness CLI/image."
    );
}

#[test]
fn active_model_prefers_category_and_falls_back_to_model_id() {
    let by_category: Vec<AcpAdvertisedSetting> = serde_json::from_value(json!([
        {
            "id": "model",
            "type": "select",
            "currentValue": "fallback-model"
        },
        {
            "id": "adapter-model",
            "category": "model",
            "type": "select",
            "currentValue": "gemini-2.5-pro"
        }
    ]))
    .unwrap();
    assert_eq!(
        active_model(&by_category).as_deref(),
        Some("gemini-2.5-pro")
    );

    let by_id: Vec<AcpAdvertisedSetting> = serde_json::from_value(json!([
        {
            "id": "model",
            "type": "select",
            "currentValue": "gemini-2.5-flash"
        }
    ]))
    .unwrap();
    assert_eq!(active_model(&by_id).as_deref(), Some("gemini-2.5-flash"));

    let blank: Vec<AcpAdvertisedSetting> = serde_json::from_value(json!([
        {
            "id": "model",
            "category": "model",
            "type": "select",
            "currentValue": "   "
        }
    ]))
    .unwrap();
    assert_eq!(active_model(&blank), None);
}
