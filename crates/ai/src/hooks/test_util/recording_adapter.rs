use std::sync::Mutex;

use serde::Deserialize;
use serde_json::json;

use crate::agent::action::AIAgentActionType;
use crate::hooks::adapters::{
    DeclaredBinding, DecodePolicy, HookConfigError, HookFormatAdapter, HookInput, ParsedHookConfig,
};
use crate::hooks::model::{
    ContinuationRequest, HookEffects, HookEnvelope, HookFormat, HookPayload, HookReason,
    HookSourceId, HookVerdict,
};
use crate::hooks::runner::{HookProcessOutcome, ProcessExit};

/// The JSON a scripted hook writes on stdout in tests.
#[derive(Debug, Default, Deserialize)]
struct TestHookOutput {
    #[serde(default)]
    verdict: Option<String>,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    notices: Vec<String>,
    #[serde(default)]
    halt: bool,
    #[serde(default)]
    continuation: Option<String>,
    #[serde(default)]
    replacement_input: Option<serde_json::Value>,
    #[serde(default)]
    env: Vec<(String, String)>,
}

/// An adapter for tests. Matching compares the binding's matcher text to [`test_tool_name`]
/// exactly; an absent, empty, or `*` matcher matches everything. Decoding treats exit code 2 as a
/// deny (stdout is the reason), exit code 0 with JSON stdout as a scripted verdict, and anything
/// else as no opinion. A scripted continuation carries the binding's own loop limit. With
/// [`fan_out`](Self::fan_out) set, every firing is split into one labeled input per label, the
/// way a real adapter splits a batched read into one input per file.
#[derive(Default)]
pub struct RecordingAdapter {
    bindings: Mutex<Vec<DeclaredBinding>>,
    encoded: Mutex<Vec<HookEnvelope>>,
    decode_policies: Mutex<Vec<DecodePolicy>>,
    fan_out: Mutex<Vec<String>>,
}

impl RecordingAdapter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_bindings(bindings: Vec<DeclaredBinding>) -> Self {
        Self {
            bindings: Mutex::new(bindings),
            ..Self::default()
        }
    }

    /// Makes every firing from now on produce one input per label, in this order.
    pub fn fan_out(&self, labels: Vec<&str>) {
        *self.fan_out.lock().expect("adapter lock") =
            labels.into_iter().map(str::to_owned).collect();
    }

    /// Every envelope passed to `encode_inputs`, in order.
    pub fn encoded_envelopes(&self) -> Vec<HookEnvelope> {
        self.encoded.lock().expect("adapter lock").clone()
    }

    /// The policy passed to each `decode_output` call, in order.
    pub fn decode_policies(&self) -> Vec<DecodePolicy> {
        self.decode_policies.lock().expect("adapter lock").clone()
    }

    pub fn encoded_count(&self) -> usize {
        self.encoded.lock().expect("adapter lock").len()
    }

    pub fn clear_encoded(&self) {
        self.encoded.lock().expect("adapter lock").clear();
    }
}

impl HookFormatAdapter for RecordingAdapter {
    fn format(&self) -> HookFormat {
        HookFormat::Cursor
    }

    fn parse(
        &self,
        _bytes: &[u8],
        source: &HookSourceId,
    ) -> Result<ParsedHookConfig, HookConfigError> {
        Ok(ParsedHookConfig {
            source: source.clone(),
            format: HookFormat::Cursor,
            document: serde_json::Value::Null,
            warnings: Vec::new(),
        })
    }

    fn bindings(&self, _config: &ParsedHookConfig) -> Vec<DeclaredBinding> {
        self.bindings.lock().expect("adapter lock").clone()
    }

    /// A matcher names a tool on the tool boundaries and a child on `subagent.start`; it is
    /// ignored elsewhere.
    fn matches(&self, binding: &DeclaredBinding, envelope: &HookEnvelope) -> bool {
        let Some(matcher) = binding.matcher.as_deref() else {
            return true;
        };
        if matcher.is_empty() || matcher == "*" {
            return true;
        }
        if let HookPayload::SubagentStart { launch } = &envelope.payload {
            return launch.name == matcher;
        }
        match envelope.payload.action() {
            Some(action) => test_tool_name(action) == matcher,
            None => true,
        }
    }

    fn encode_inputs(&self, binding: &DeclaredBinding, envelope: &HookEnvelope) -> Vec<HookInput> {
        self.encoded
            .lock()
            .expect("adapter lock")
            .push(envelope.clone());
        let mut input = json!({
            "event": binding.vendor_event,
            "boundary": envelope.boundary().canonical_name(),
            "conversation_id": envelope.conversation_id.to_string(),
            "occurrence_id": envelope.occurrence_id.to_string(),
            "invocation_id": envelope.invocation_id.to_string(),
        });
        if let Some(action_id) = &envelope.action_id {
            input["action_id"] = json!(action_id.to_string());
        }
        if let Some(action) = envelope.payload.action() {
            input["tool_name"] = json!(test_tool_name(action));
        }
        if let HookPayload::ToolPre { action } = &envelope.payload {
            input["tool_input"] = json!(action.to_string());
        }
        let labels = self.fan_out.lock().expect("adapter lock").clone();
        if labels.is_empty() {
            return vec![HookInput::whole(input)];
        }
        labels
            .into_iter()
            .map(|label| {
                let mut payload = input.clone();
                payload["part"] = json!(label);
                HookInput {
                    label: Some(label),
                    payload,
                }
            })
            .collect()
    }

    fn decode_output(
        &self,
        binding: &DeclaredBinding,
        outcome: &HookProcessOutcome,
        policy: &DecodePolicy,
    ) -> HookEffects {
        self.decode_policies
            .lock()
            .expect("adapter lock")
            .push(*policy);
        let stdout = String::from_utf8_lossy(&outcome.stdout).trim().to_owned();
        let reason = |text: String| HookReason {
            text,
            binding: Some(binding.id.clone()),
        };
        match outcome.exit {
            ProcessExit::Code(2) => HookEffects {
                verdict: HookVerdict::Deny,
                reasons: if stdout.is_empty() {
                    Vec::new()
                } else {
                    vec![reason(stdout)]
                },
                ..Default::default()
            },
            ProcessExit::Code(0) => {
                if stdout.is_empty() {
                    return HookEffects::default();
                }
                let Ok(output) = serde_json::from_str::<TestHookOutput>(&stdout) else {
                    return HookEffects {
                        verdict: HookVerdict::Deny,
                        reasons: vec![reason("malformed hook output".to_owned())],
                        ..Default::default()
                    };
                };
                let verdict = match output.verdict.as_deref() {
                    Some("allow") => HookVerdict::Allow,
                    Some("deny") => HookVerdict::Deny,
                    Some("ask") => HookVerdict::Ask,
                    Some("defer") => HookVerdict::Defer,
                    Some(_) | None => HookVerdict::NoOpinion,
                };
                HookEffects {
                    verdict,
                    reasons: output.reason.into_iter().map(reason).collect(),
                    replacement_input: output.replacement_input,
                    replacement_result: None,
                    model_context: Vec::new(),
                    user_notices: output.notices,
                    session_env: output.env,
                    halt_turn: output.halt,
                    continuation: output.continuation.map(|text| ContinuationRequest {
                        text,
                        loop_limit: binding.loop_limit,
                    }),
                    unsupported: Vec::new(),
                }
            }
            ProcessExit::Code(_)
            | ProcessExit::Signal(_)
            | ProcessExit::TimedOut
            | ProcessExit::Cancelled
            | ProcessExit::SpawnFailed(_) => HookEffects::default(),
        }
    }
}

/// The tool vocabulary this adapter's matchers and stdin use. It names the few tools tests match
/// on and lumps the rest together; a real adapter names every tool its format defines.
pub fn test_tool_name(action: &AIAgentActionType) -> &'static str {
    match action {
        AIAgentActionType::RequestCommandOutput { .. } => "Shell",
        AIAgentActionType::ReadFiles(_) => "Read",
        AIAgentActionType::RunAgents(_) => "Task",
        AIAgentActionType::InitProject => "InitProject",
        AIAgentActionType::RequestFileEdits { .. }
        | AIAgentActionType::Grep { .. }
        | AIAgentActionType::CallMCPTool { .. }
        | AIAgentActionType::FileGlob { .. }
        | AIAgentActionType::FileGlobV2 { .. }
        | AIAgentActionType::SearchCodebase(_)
        | AIAgentActionType::ReadMCPResource { .. }
        | AIAgentActionType::WriteToLongRunningShellCommand { .. }
        | AIAgentActionType::ReadShellCommandOutput { .. }
        | AIAgentActionType::TransferShellCommandControlToUser { .. }
        | AIAgentActionType::ReadSkill(_)
        | AIAgentActionType::UseComputer(_)
        | AIAgentActionType::RequestComputerUse(_)
        | AIAgentActionType::StartRecording { .. }
        | AIAgentActionType::StopRecording { .. }
        | AIAgentActionType::Narrate { .. }
        | AIAgentActionType::RunCode(_)
        | AIAgentActionType::ReadDocuments(_)
        | AIAgentActionType::EditDocuments(_)
        | AIAgentActionType::CreateDocuments(_)
        | AIAgentActionType::AskUserQuestion { .. }
        | AIAgentActionType::SendMessageToAgent { .. }
        | AIAgentActionType::FetchConversation { .. }
        | AIAgentActionType::WaitForEvents { .. }
        | AIAgentActionType::UploadArtifact(_)
        | AIAgentActionType::SuggestNewConversation { .. }
        | AIAgentActionType::SuggestPrompt(_)
        | AIAgentActionType::OpenCodeReview
        | AIAgentActionType::InsertCodeReviewComments { .. } => "Other",
    }
}
