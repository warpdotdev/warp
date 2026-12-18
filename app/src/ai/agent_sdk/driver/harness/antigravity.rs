use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use warp_core::safe_info;

use super::json_utils::{read_json_file_or_default, write_json_file};
use super::skill_dirs_publish::{HarnessSupportSkills, publish_skills_for_harness};

const GEMINI_CONFIG_DIR: &str = ".gemini";
const ANTIGRAVITY_CLI_DIR: &str = "antigravity-cli";
const ANTIGRAVITY_SETTINGS_FILE_NAME: &str = "settings.json";
const ANTIGRAVITY_MODEL_PROVIDER_GEMINI: &str = "gemini";

/// Configures Antigravity CLI to authenticate via `GEMINI_API_KEY`.
pub(super) fn prepare_antigravity_environment_config() -> Result<()> {
    let home_dir = dirs::home_dir().ok_or_else(|| anyhow!("could not determine home directory"))?;
    let settings_path = home_dir
        .join(GEMINI_CONFIG_DIR)
        .join(ANTIGRAVITY_CLI_DIR)
        .join(ANTIGRAVITY_SETTINGS_FILE_NAME);
    prepare_antigravity_settings(&settings_path)
}

fn prepare_antigravity_settings(settings_path: &Path) -> Result<()> {
    let mut settings: AntigravitySettings = read_json_file_or_default(settings_path)?;
    settings.model_provider = Some(ANTIGRAVITY_MODEL_PROVIDER_GEMINI.to_owned());
    write_json_file(
        settings_path,
        &settings,
        "Failed to serialize Antigravity settings",
    )
}

/// Publishes configured and bundled skills under `~/.gemini/config/skills`, Antigravity's
/// user-level skill root.
pub(super) fn publish_skills_for_antigravity(
    workspace_root: &Path,
    skill_dirs: &[PathBuf],
    has_deferred_repositories: bool,
) -> Result<()> {
    let home_dir = dirs::home_dir().ok_or_else(|| anyhow!("could not determine home directory"))?;
    let skill_root = home_dir
        .join(GEMINI_CONFIG_DIR)
        .join("config")
        .join("skills");
    publish_skills_to_dir(
        &skill_root,
        workspace_root,
        skill_dirs,
        has_deferred_repositories,
    )
}

fn publish_skills_to_dir(
    skill_root: &Path,
    workspace_root: &Path,
    skill_dirs: &[PathBuf],
    has_deferred_repositories: bool,
) -> Result<()> {
    let published = publish_skills_for_harness(
        skill_root,
        workspace_root,
        warp_isolation_platform::detect().is_some(),
        skill_dirs,
        has_deferred_repositories,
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

#[derive(Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct AntigravitySettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model_provider: Option<String>,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

#[cfg(test)]
#[path = "antigravity_tests.rs"]
mod tests;
