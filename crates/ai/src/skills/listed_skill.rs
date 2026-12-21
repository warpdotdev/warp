use serde::{Deserialize, Serialize};
use warp_core::ui::icons::Icon;

use super::{ParsedSkill, SkillProvider, SkillReference, SkillScope};

/// Source of a referenced skill whose runtime path is a generated link.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SkillReferenceSource {
    pub code_forge: String,
    pub repository: String,
    pub path: String,
    pub content_sha256: [u8; 32],
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Hash)]
pub struct SkillDescriptor {
    pub reference: SkillReference,
    #[serde(skip)]
    pub reference_source: Option<SkillReferenceSource>,
    pub name: String,
    pub description: String,
    /// The scope of the skill (home directory vs project directory).
    pub scope: SkillScope,
    /// The provider/origin of the skill (Claude, Codex, or Warp).
    /// None if the skill path didn't match a known provider directory.
    pub provider: SkillProvider,
    /// Override icon for this skill. When set, rendering code should use this
    /// instead of deriving the icon from the provider.
    #[serde(skip)]
    pub icon_override: Option<Icon>,
}

impl SkillDescriptor {
    /// Returns whether this skill is from a project directory (vs home directory).
    pub fn is_project_skill(&self) -> bool {
        self.scope == SkillScope::Project
    }

    pub fn new_bundled(id: String, skill: ParsedSkill, icon: Icon) -> Self {
        Self {
            provider: SkillProvider::Warp,
            scope: SkillScope::Bundled,
            reference: SkillReference::BundledSkillId(id),
            reference_source: None,
            name: skill.name,
            description: skill.description,
            icon_override: Some(icon),
        }
    }
}

impl From<ParsedSkill> for SkillDescriptor {
    fn from(skill: ParsedSkill) -> Self {
        Self {
            provider: skill.provider,
            scope: skill.scope,
            reference: SkillReference::Path(skill.path),
            reference_source: None,
            name: skill.name,
            description: skill.description,
            icon_override: None,
        }
    }
}
