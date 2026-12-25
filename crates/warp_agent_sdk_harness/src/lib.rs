#![cfg_attr(target_family = "wasm", allow(dead_code))]

use std::collections::HashMap;
use std::ffi::OsString;
use std::sync::Arc;

use anyhow::Result;
use cloud_object_models::HarnessModelConfig;
pub use cloud_object_models::JSONMCPServer;
use tempfile::TempDir;
use warp_ai_agent::api::ServerConversationToken;
use warp_cli::agent::{Harness, HarnessTransport};

pub mod acp;
pub mod antigravity;
pub mod claude_config;
pub mod claude_transcript;
pub mod claude_usage;
pub mod codex_config;
pub mod codex_transcript;
pub mod codex_usage;
pub mod exit_escalation;
pub mod gateway;
pub mod gemini_config;
pub mod harness_persistence;
pub mod image_mime;
pub mod json_utils;
pub mod launch_warmup;
pub mod pi;
pub mod pi_transcript;
pub mod pi_usage;
pub mod process_control;
pub mod save_coordinator;
pub mod skill_dirs_publish;
pub mod telemetry;
pub mod transcript_persistence;
pub mod types;
pub mod usage_reporting;

#[cfg(any(test, feature = "test-util"))]
pub mod test_support;

pub use types::*;

pub const HARNESS_FAILURE_OUTPUT_TRUNCATION_MARKER: &str = "\n… harness output truncated …\n";

pub fn prepare_harness_failure_output(output: &str) -> String {
    warp_agent_sdk_env::failure_output::prepare_failure_output(
        output,
        HARNESS_FAILURE_OUTPUT_TRUNCATION_MARKER,
    )
}

/// Fetch the harness transcript for `conversation_id` and deserialize it into `E`.
pub async fn fetch_transcript_envelope<E: serde::de::DeserializeOwned>(
    harness_label: &str,
    conversation_id: &ServerConversationToken,
    client: Arc<dyn TranscriptFetchClient>,
) -> Result<E, HarnessError> {
    let bytes = fetch_transcript_bytes(harness_label, conversation_id, client).await?;
    serde_json::from_slice(&bytes).map_err(|err| {
        HarnessError::ConversationLoadFailed(format!(
            "Failed to deserialize {harness_label} transcript for {conversation_id}: {err:#}"
        ))
    })
}

pub async fn fetch_transcript_bytes(
    harness_label: &str,
    conversation_id: &ServerConversationToken,
    client: Arc<dyn TranscriptFetchClient>,
) -> Result<bytes::Bytes, HarnessError> {
    client.fetch_transcript().await.map_err(|err| {
        // A 404 from the server maps to "no stored transcript" so the CLI can tell
        // the user the prior run never saved state.
        let message = format!("{err:#}").to_lowercase();
        if message.contains("status 404") {
            HarnessError::ConversationResumeStateMissing {
                harness: harness_label.to_string(),
                conversation_id: conversation_id.to_string(),
            }
        } else {
            HarnessError::ConversationLoadFailed(format!("{err:#}"))
        }
    })
}

/// Returns the per-run environment for a third-party harness.
pub fn harness_env_vars(
    selected_harness: Harness,
    transport: HarnessTransport,
    third_party_harness_model_config: Option<&HarnessModelConfig>,
) -> Result<(HashMap<OsString, OsString>, Option<TempDir>)> {
    let mut env_vars = HashMap::new();

    match (selected_harness, transport) {
        (Harness::Claude, transport) => {
            if let Some(model_id) = third_party_harness_model_config
                .map(|config| config.model_id.as_str())
                .filter(|id| !id.is_empty())
            {
                env_vars.insert(OsString::from("ANTHROPIC_MODEL"), OsString::from(model_id));
                match transport {
                    HarnessTransport::Acp if model_id != "default" => {
                        env_vars.insert(
                            OsString::from("ANTHROPIC_CUSTOM_MODEL_OPTION"),
                            OsString::from(model_id),
                        );
                    }
                    HarnessTransport::Acp | HarnessTransport::Pty => {}
                }
            }
        }
        (Harness::Codex, HarnessTransport::Acp) => {
            // The runner already provides isolation; nested bwrap cannot start in its sandbox.
            env_vars.insert(
                OsString::from("INITIAL_AGENT_MODE"),
                OsString::from("agent-full-access"),
            );
        }
        (Harness::Pi, _) => {
            let (env_vars, dir) = pi::pi_env_vars()?;
            return Ok((env_vars, Some(dir)));
        }
        (
            Harness::Oz
            | Harness::OpenCode
            | Harness::Gemini
            | Harness::Codex
            | Harness::Antigravity
            | Harness::Unknown,
            _,
        ) => {}
    }

    Ok((env_vars, None))
}
