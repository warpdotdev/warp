//! Configures model and thinking settings through the ACP bridge.
//!
//! Model and reasoning settings use each harness's declared configuration method.
use anyhow::{Context as _, Result, anyhow};
use cloud_object_models::HarnessModelConfig;
use warp_cli::agent::Harness;

use super::connection::AcpConnection;
use super::protocol::{
    AcpAdvertisedSetting, AcpSetSettingParams, AcpSetSettingResponse,
    METHOD_SESSION_SET_CONFIG_OPTION, NewSessionResponse,
};

pub fn model_config_methods(harness: Harness) -> ModelConfigMethods {
    match harness {
        // Resume can retain the old model, but Codex loads effort from its startup config.
        Harness::Codex => ModelConfigMethods {
            model: ConfigMethod::Acp,
            reasoning: ConfigMethod::NativeConfig,
        },
        Harness::Claude => ModelConfigMethods {
            model: ConfigMethod::NativeConfig,
            reasoning: ConfigMethod::Acp,
        },
        Harness::Pi | Harness::Gemini | Harness::Antigravity => ModelConfigMethods {
            model: ConfigMethod::Acp,
            reasoning: ConfigMethod::Acp,
        },
        Harness::Oz | Harness::OpenCode | Harness::Unknown => ModelConfigMethods {
            model: ConfigMethod::Unsupported,
            reasoning: ConfigMethod::Unsupported,
        },
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfigMethod {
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

pub struct ModelConfigMethods {
    pub model: ConfigMethod,
    pub reasoning: ConfigMethod,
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
pub async fn configure_model_and_thinking_through_acp(
    connection: &AcpConnection,
    session: &mut NewSessionResponse,
    model_config: Option<&HarnessModelConfig>,
    harness: Harness,
) -> Result<()> {
    let Some(config) = model_config else {
        return Ok(());
    };
    let methods = model_config_methods(harness);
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
        .ok_or_else(|| anyhow!("ACP session does not offer {category} value '{value}'"))
}

#[cfg(test)]
#[path = "model_config_tests.rs"]
mod tests;
