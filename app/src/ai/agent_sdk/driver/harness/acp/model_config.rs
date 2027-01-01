//! Configures model and thinking settings through the ACP bridge.
//!
//! Model and reasoning settings use each harness's declared configuration method.
use std::collections::HashSet;

use anyhow::{Context as _, Result, anyhow};
use cloud_object_models::HarnessModelConfig;
use warp_cli::agent::Harness;

use super::AcpHarness;
use super::connection::AcpConnection;
use super::protocol::{
    AcpAdvertisedSetting, AcpSetSettingParams, AcpSetSettingResponse,
    METHOD_SESSION_SET_CONFIG_OPTION, NewSessionResponse,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ConfigMethod {
    Acp,
    NativeConfig,
    Unsupported,
}

impl ConfigMethod {
    fn acp_setting_id<'a>(
        self,
        settings: &'a [AcpAdvertisedSetting],
        category: &str,
        value: &str,
    ) -> Result<Option<&'a str>> {
        match self {
            Self::Acp => find_supported_setting_id(settings, category, value).map(Some),
            Self::Unsupported => Err(anyhow!("Configuring {category} is unsupported")),
            Self::NativeConfig => {
                if settings
                    .iter()
                    .any(|setting| setting.category.as_deref() == Some(category))
                {
                    find_supported_setting_id(settings, category, value)?;
                }
                Ok(None)
            }
        }
    }
}

pub(super) struct ModelConfigMethods {
    pub(super) model: ConfigMethod,
    pub(super) reasoning: ConfigMethod,
}

impl ModelConfigMethods {
    fn requested_settings<'a>(
        &self,
        config: &'a HarnessModelConfig,
    ) -> [(&'static str, ConfigMethod, Option<&'a str>); 2] {
        [
            (
                "model",
                self.model,
                Some(config.model_id.as_str()).filter(|id| !id.is_empty() && *id != "default"),
            ),
            (
                "thought_level",
                self.reasoning,
                config
                    .reasoning_level
                    .as_deref()
                    .filter(|level| !level.is_empty()),
            ),
        ]
    }
}

/// Applies requested model and thinking settings, updating the session's advertised settings.
pub(super) async fn configure_model_and_thinking_through_acp(
    connection: &AcpConnection,
    session: &mut NewSessionResponse,
    model_config: Option<&HarnessModelConfig>,
    harness: Harness,
) -> Result<()> {
    let Some(config) = model_config else {
        return Ok(());
    };
    let methods = AcpHarness::model_config_methods(harness);
    // Changing the model can change which thinking levels the adapter offers.
    for (category, method, value) in methods.requested_settings(config) {
        let Some(value) = value else {
            continue;
        };
        let Some(setting_id) = method
            .acp_setting_id(&session.config_options, category, value)
            .with_context(|| format!("Invalid {category} configuration for harness '{harness}'"))?
        else {
            continue;
        };
        let response: AcpSetSettingResponse = connection
            .request(
                METHOD_SESSION_SET_CONFIG_OPTION,
                AcpSetSettingParams {
                    session_id: session.session_id.clone(),
                    config_id: setting_id.to_owned(),
                    value: value.to_owned(),
                },
            )
            .await
            .context("Failed to configure ACP session")?;
        session.config_options = response.config_options;
    }
    Ok(())
}

const MAX_OFFERED_VALUES_IN_ERROR: usize = 10;

/// Finds the adapter's selectable setting ID for a supported category/value pair.
fn find_supported_setting_id<'a>(
    settings: &'a [AcpAdvertisedSetting],
    category: &str,
    value: &str,
) -> Result<&'a str> {
    settings
        .iter()
        .find(|setting| {
            setting.category.as_deref() == Some(category)
                && setting.input_type == "select"
                && setting
                    .choices
                    .iter()
                    .any(|choice| choice.supports_value(value))
        })
        .map(|setting| setting.id.as_str())
        .ok_or_else(|| unsupported_setting_error(settings, category, value))
}

fn offered_values_for_category<'a>(
    settings: &'a [AcpAdvertisedSetting],
    category: &str,
) -> Vec<&'a str> {
    let mut values = Vec::new();
    for setting in settings.iter().filter(|setting| {
        setting.category.as_deref() == Some(category) && setting.input_type == "select"
    }) {
        for choice in &setting.choices {
            choice.collect_values(&mut values);
        }
    }
    let mut seen = HashSet::new();
    values.retain(|value| !value.is_empty() && seen.insert(*value));
    values
}

fn unsupported_setting_error(
    settings: &[AcpAdvertisedSetting],
    category: &str,
    value: &str,
) -> anyhow::Error {
    let offered = offered_values_for_category(settings, category);
    if offered.is_empty() {
        return anyhow!(
            "ACP session does not offer {category} value '{value}' (no values advertised for '{category}'). Choose a supported value or update the harness CLI/image."
        );
    }

    let listed = offered
        .iter()
        .take(MAX_OFFERED_VALUES_IN_ERROR)
        .map(|candidate| format!("'{candidate}'"))
        .collect::<Vec<_>>()
        .join(", ");
    let remaining = offered.len().saturating_sub(MAX_OFFERED_VALUES_IN_ERROR);
    let overflow = if remaining > 0 {
        format!(", and {remaining} more")
    } else {
        String::new()
    };
    anyhow!(
        "ACP session does not offer {category} value '{value}' (offered: {listed}{overflow}). Choose an offered value or update the harness CLI/image."
    )
}

/// Returns the active model value from advertised ACP config options, preferring the `model`
/// category and falling back to an option whose id is `"model"`.
pub(super) fn active_model(settings: &[AcpAdvertisedSetting]) -> Option<String> {
    settings
        .iter()
        .find(|setting| setting.category.as_deref() == Some("model"))
        .or_else(|| settings.iter().find(|setting| setting.id == "model"))
        .and_then(|setting| setting.current_value.as_deref())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

#[cfg(test)]
#[path = "model_config_tests.rs"]
mod tests;
