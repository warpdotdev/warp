pub mod bridge;
#[cfg(not(target_arch = "wasm32"))]
pub mod node_runtime;

use std::sync::Arc;

use async_trait::async_trait;
pub use bridge::{
    BridgeGlobRequest, BridgeGlobResponse, BridgeGrepFileMatch, BridgeGrepRequest,
    BridgeGrepResponse, BridgeReadFileRequest, BridgeReadFileResponse, BridgeSearchCodebaseFile,
    BridgeSearchCodebaseRequest, BridgeSearchCodebaseResponse, CodeModeToolBridge, TOOL_GLOB,
    TOOL_GREP, TOOL_READ_FILE, TOOL_SEARCH_CODEBASE,
};
#[cfg(not(target_arch = "wasm32"))]
pub use node_runtime::NodeSubprocessRuntime;
use secret_redaction::redact_secrets;
use warp_features::FeatureFlag;

use crate::agent::action::RunCodeRequest;
use crate::agent::action_result::RunCodeResult;

/// Environment variable that enables or disables Code Mode (`ToolType::RunCode`) at runtime.
pub const CODE_MODE_ENV_VAR: &str = "WARP_CODE_MODE";

pub const DEFAULT_LANGUAGE: &str = "javascript";
pub const DEFAULT_TIMEOUT_MS: u32 = 30_000;
pub const MAX_TIMEOUT_MS: u32 = 120_000;
pub const MAX_OUTPUT_BYTES: usize = 32_768;
pub const MAX_STDERR_BYTES: usize = 8_192;
pub const MAX_TRACEBACK_BYTES: usize = 8_192;
pub const DEFAULT_MAX_BRIDGED_TOOL_CALLS: u32 = 64;

/// Resource limits enforced by a [`CodeModeRuntime`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CodeModeLimits {
    pub default_timeout_ms: u32,
    pub max_timeout_ms: u32,
    pub max_output_bytes: usize,
    pub max_stderr_bytes: usize,
    pub max_traceback_bytes: usize,
    pub max_bridged_tool_calls: u32,
}

impl Default for CodeModeLimits {
    fn default() -> Self {
        Self {
            default_timeout_ms: DEFAULT_TIMEOUT_MS,
            max_timeout_ms: MAX_TIMEOUT_MS,
            max_output_bytes: MAX_OUTPUT_BYTES,
            max_stderr_bytes: MAX_STDERR_BYTES,
            max_traceback_bytes: MAX_TRACEBACK_BYTES,
            max_bridged_tool_calls: DEFAULT_MAX_BRIDGED_TOOL_CALLS,
        }
    }
}

/// Pluggable script execution runtime for `RunCode` tool calls.
#[async_trait]
pub trait CodeModeRuntime: Send + Sync {
    /// Returns the canonical language identifiers supported by this runtime.
    fn supported_languages(&self) -> &[&str];

    /// Executes `request` with bridged access to local tools via `bridge`, honoring cancellation
    /// signaled through `cancel_rx`.
    async fn execute(
        &self,
        request: &RunCodeRequest,
        bridge: Arc<dyn CodeModeToolBridge>,
        cancel_rx: tokio::sync::watch::Receiver<bool>,
    ) -> RunCodeResult;
}

/// Returns whether Code Mode (`ToolType::RunCode`) is enabled via `WARP_CODE_MODE` or
/// [`FeatureFlag::AgentCodeMode`].
pub fn is_code_mode_enabled() -> bool {
    if let Ok(value) = std::env::var(CODE_MODE_ENV_VAR) {
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            return parse_env_bool(trimmed);
        }
    }
    FeatureFlag::AgentCodeMode.is_enabled()
}

fn parse_env_bool(value: &str) -> bool {
    matches!(
        value.to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// Resolves the effective execution timeout in milliseconds from a requested timeout and limits.
pub fn effective_timeout_ms(requested_ms: u32, limits: &CodeModeLimits) -> u32 {
    if requested_ms == 0 {
        limits.default_timeout_ms.min(limits.max_timeout_ms)
    } else {
        requested_ms.min(limits.max_timeout_ms)
    }
}

/// Normalizes a requested language identifier, defaulting empty strings to `"javascript"`.
pub fn normalize_language(language: &str) -> String {
    let trimmed = language.trim();
    if trimmed.is_empty() {
        DEFAULT_LANGUAGE.to_string()
    } else {
        trimmed.to_ascii_lowercase()
    }
}

/// Truncates `input` to at most `max_bytes` on a UTF-8 character boundary.
pub fn truncate_utf8_bytes(input: &str, max_bytes: usize) -> (String, bool) {
    if input.len() <= max_bytes {
        return (input.to_string(), false);
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    (input[..end].to_string(), true)
}

/// Redacts secrets in-place across all text fields of a [`RunCodeResult`].
pub fn redact_run_code_result(result: &mut RunCodeResult) {
    match result {
        RunCodeResult::Success {
            output,
            stderr,
            stats,
            ..
        } => {
            redact_secrets(output);
            redact_secrets(stderr);
            stats.returned_output_bytes = output.len() as u64;
        }
        RunCodeResult::Error {
            message,
            traceback,
            partial_output,
            stats,
            ..
        } => {
            redact_secrets(message);
            redact_secrets(traceback);
            redact_secrets(partial_output);
            stats.returned_output_bytes = partial_output.len() as u64;
        }
        RunCodeResult::Cancelled => {}
    }
}

#[cfg(test)]
#[path = "mod_tests.rs"]
mod tests;
