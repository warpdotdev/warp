use std::fs;

use serde_json::Value;
use tempfile::TempDir;

use super::*;

#[test]
fn prepare_antigravity_settings_creates_file_with_gemini_provider() {
    let tmp = TempDir::new().unwrap();
    let settings_path = tmp.path().join("antigravity-cli/settings.json");

    prepare_antigravity_settings(&settings_path).unwrap();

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

    prepare_antigravity_settings(&settings_path).unwrap();

    let settings: Value = serde_json::from_slice(&fs::read(settings_path).unwrap()).unwrap();
    assert_eq!(settings["theme"], "dark");
    assert_eq!(settings["modelProvider"], "gemini");
}

#[test]
fn prepare_antigravity_settings_surfaces_malformed_json_as_error() {
    let tmp = TempDir::new().unwrap();
    let settings_path = tmp.path().join("settings.json");
    fs::write(&settings_path, r#"{"modelProvider": 42}"#).unwrap();

    assert!(prepare_antigravity_settings(&settings_path).is_err());
}

#[test]
fn publish_skills_to_dir_publishes_configured_skills() {
    let workspace = TempDir::new().unwrap();
    let source_dir = TempDir::new().unwrap();
    let skill_dir = source_dir.path().join("my-skill");
    fs::create_dir_all(&skill_dir).unwrap();
    fs::write(skill_dir.join("SKILL.md"), "# My Skill\n").unwrap();

    let skill_root = TempDir::new().unwrap();
    publish_skills_to_dir(
        skill_root.path(),
        workspace.path(),
        &[source_dir.path().to_path_buf()],
        false,
    )
    .unwrap();

    assert!(skill_root.path().join("my-skill/SKILL.md").exists());
}
