use enum_iterator::Sequence;
use serde::{Deserialize, Serialize};

#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    Eq,
    PartialEq,
    Deserialize,
    Serialize,
    Sequence,
    schemars::JsonSchema,
    settings_value::SettingsValue,
)]
#[schemars(
    description = "How line numbers are displayed in code editors.",
    rename_all = "snake_case"
)]
pub enum CodeEditorLineNumberMode {
    #[default]
    Absolute,
    Relative,
}

impl CodeEditorLineNumberMode {
    pub fn dropdown_item_label(&self) -> &'static str {
        match self {
            Self::Absolute => "Absolute",
            Self::Relative => "Relative",
        }
    }
}
