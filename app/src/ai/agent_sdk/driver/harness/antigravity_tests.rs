use std::fs;

use serde_json::Value;
use tempfile::TempDir;

use super::*;
use crate::ai::agent_sdk::driver::gateway::GatewayCredential;

fn test_gateway(protocol: GatewayProtocol) -> ResolvedGateway {
    ResolvedGateway {
        version: 1,
        model_configuration: None,
        model_id: uuid::Uuid::new_v4(),
        protocol,
        base_url: "https://gateway.example/v1/chat/completions".into(),
        model: "deployment".into(),
        reasoning_effort: None,
        credential: GatewayCredential::ApiKey {
            api_key: "private-test-key".into(),
        },
    }
}

#[test]
fn prepare_antigravity_settings_creates_file_with_gemini_provider() {
    let tmp = TempDir::new().unwrap();
    let settings_path = tmp.path().join("antigravity-cli/settings.json");

    prepare_antigravity_settings(&settings_path, None).unwrap();

    let settings: Value = serde_json::from_slice(&fs::read(settings_path).unwrap()).unwrap();
    assert_eq!(
        settings["modelProvider"],
        Value::String("gemini".to_owned()),
    );
}

#[test]
fn prepare_antigravity_settings_preserves_unrelated_keys() {
    let tmp = TempDir::new().unwrap();
    let settings_path = tmp.path().join("settings.json");
    fs::write(
        &settings_path,
        r#"{
            "theme": "dark",
            "modelProvider": "vertex"
        }"#,
    )
    .unwrap();

    prepare_antigravity_settings(&settings_path, None).unwrap();

    let settings: Value = serde_json::from_slice(&fs::read(settings_path).unwrap()).unwrap();
    assert_eq!(settings["theme"], "dark");
    assert_eq!(settings["modelProvider"], "gemini");
}

#[test]
fn prepare_antigravity_settings_uses_gateway_provider_and_preserves_unrelated_keys() {
    let tmp = TempDir::new().unwrap();
    let settings_path = tmp.path().join("settings.json");
    fs::write(
        &settings_path,
        r#"{
            "theme": "dark",
            "modelProvider": "gemini"
        }"#,
    )
    .unwrap();

    let gateway = test_gateway(GatewayProtocol::OpenAiChatCompletions);
    prepare_antigravity_settings(&settings_path, Some(&gateway)).unwrap();

    let settings: Value = serde_json::from_slice(&fs::read(settings_path).unwrap()).unwrap();
    assert_eq!(settings["theme"], "dark");
    assert_eq!(settings["modelProvider"], "gateway");
}

#[test]
fn prepare_antigravity_settings_surfaces_malformed_json_as_error() {
    let tmp = TempDir::new().unwrap();
    let settings_path = tmp.path().join("settings.json");
    fs::write(&settings_path, r#"{"modelProvider": 42}"#).unwrap();

    assert!(prepare_antigravity_settings(&settings_path, None).is_err());
}

#[test]
fn antigravity_publishes_configured_skills_in_the_user_skill_root() {
    let workspace = TempDir::new().unwrap();
    let source_dir = TempDir::new().unwrap();
    let skill_dir = source_dir.path().join("my-skill");
    fs::create_dir_all(&skill_dir).unwrap();
    fs::write(skill_dir.join("SKILL.md"), "# My Skill\n").unwrap();

    let home = TempDir::new().unwrap();
    prepare_antigravity_environment_config(
        home.path(),
        workspace.path(),
        &[source_dir.path().to_path_buf()],
        false,
        Default::default(),
        None,
    )
    .unwrap();

    assert!(
        home.path()
            .join(".gemini/config/skills/my-skill/SKILL.md")
            .exists()
    );
}
