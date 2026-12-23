use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use warp_core::safe_info;

use super::json_utils::{read_json_file_or_default, write_json_file};
use super::skill_dirs_publish::{HarnessSupportSkills, publish_skills_for_harness};

/// Antigravity reads both its Gemini provider setting and skills from the user's `.gemini` tree.
pub(super) fn prepare_antigravity_environment_config(
    home_dir: &Path,
    workspace_root: &Path,
    skill_dirs: &[PathBuf],
    factory_repository_contract: bool,
) -> Result<()> {
    let gemini_dir = home_dir.join(".gemini");
    prepare_antigravity_settings(&gemini_dir.join("antigravity-cli/settings.json"))?;
    let skill_root = gemini_dir.join("config/skills");
    let published = publish_skills_for_harness(
        &skill_root,
        workspace_root,
        warp_isolation_platform::detect().is_some(),
        skill_dirs,
        factory_repository_contract,
        HarnessSupportSkills::Bundled,
    )?;
    if !published.is_empty() {
        let published = published.len();
        safe_info!(
            safe: ("Published {published} skill(s) to the Antigravity skill root"),
            full: (
                "Published {published} skill(s) to Antigravity skill root {}",
                skill_root.display()
            )
        );
    }
    Ok(())
}

fn prepare_antigravity_settings(settings_path: &Path) -> Result<()> {
    let mut settings: AntigravitySettings = read_json_file_or_default(settings_path)?;
    settings.model_provider = Some("gemini".to_owned());
    write_json_file(
        settings_path,
        &settings,
        "Failed to serialize Antigravity settings",
    )
}

#[derive(Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct AntigravitySettings {
    model_provider: Option<String>,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

#[cfg(test)]
#[path = "antigravity_tests.rs"]
mod tests;
