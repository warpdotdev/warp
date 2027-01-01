// We don't directly run agent harnesses on WASM, so this code is unused.
#![cfg_attr(target_family = "wasm", expect(dead_code))]

use std::collections::HashMap;

use anyhow::{Context, Result};
use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use cynic::MutationBuilder;
#[cfg(test)]
use mockall::automock;
use warp_cli::agent::{Harness, HarnessTransport};
use warp_graphql::mutations::report_harness_transport::{
    HarnessTransport as GraphQLHarnessTransport, HarnessTransportFallbackReason,
    ReportHarnessTransport, ReportHarnessTransportInput, ReportHarnessTransportResult,
    ReportHarnessTransportVariables,
};
#[cfg(not(target_family = "wasm"))]
use warp_server_client::PresignedDownloadResponse;

#[path = "harness_usage/publication.rs"]
mod publication;
use ai_types::AmbientAgentTaskId;
pub use publication::HarnessUsageCapability;
#[cfg(test)]
use publication::parse_harness_usage_retry_after;
#[cfg(not(target_family = "wasm"))]
pub use publication::{HarnessUsageError, HarnessUsageErrorKind, HarnessUsagePublicationStatus};
use warp_graphql::client::{get_request_context, get_user_facing_error_message};

use super::ServerApi;
#[cfg(feature = "local_fs")]
pub use super::presigned_upload::FileUploadBody;
pub use super::presigned_upload::UploadBody;
use crate::ai::agent::api::ServerConversationToken;
#[cfg(not(target_family = "wasm"))]
use crate::ai::agent_sdk::retry::with_bounded_retry;
use crate::ai::artifacts::Artifact;

/// A presigned upload target returned by the server.
#[serde_with::serde_as]
#[derive(Debug, Clone, serde::Deserialize)]
pub struct UploadTarget {
    pub url: String,
    pub method: String,
    #[serde(default)]
    #[serde_as(deserialize_as = "serde_with::DefaultOnNull")]
    pub headers: HashMap<String, String>,
    /// Ordered multipart form fields for POST uploads.
    #[serde(default)]
    #[serde_as(deserialize_as = "serde_with::DefaultOnNull")]
    pub fields: Vec<UploadField>,
}

/// A single multipart form field on a POST upload target.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct UploadField {
    pub name: String,
    pub value: UploadFieldValue,
}

/// Descriptor for a field value when uploading to an [`UploadTarget`].
/// This is currently only used for `POST` requests, but may be supported
/// for HTTP headers in the future.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UploadFieldValue {
    /// Literal string value known at URL-generation time.
    Static { value: String },
    /// Client should compute CRC32C of the upload, base64-encode the 4-byte
    /// big-endian result, and send it as this field's value.
    // `snake_case` would derive `content_crc32_c`, which does not match the
    // `ContentCRC32CFieldValue` discriminator in warp-server's OpenAPI schema.
    #[serde(rename = "content_crc32c")]
    ContentCrc32C,
    /// Client should use the raw upload bytes as this field's value.
    ContentData,
}

/// Selects how the server names and accounts for a [`SnapshotUploadRequest`]'s uploads.
///
/// `Legacy` uses unprefixed names and charges the execution's cumulative attachment quota.
/// `Checkpoint` signs generation-prefixed names and is charged per attempt at commit time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotUploadMode {
    #[default]
    Legacy,
    Checkpoint,
}

/// Request body for upload-snapshot upload targets.
#[derive(Debug, Clone, serde::Serialize)]
pub struct SnapshotUploadRequest {
    /// Omitted when legacy, which the server treats as the default.
    #[serde(skip_serializing_if = "is_default_mode")]
    pub mode: SnapshotUploadMode,
    /// Required in checkpoint mode; the server uploads each file as
    /// `checkpoint_<generation>__<filename>`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub generation: Option<String>,
    pub files: Vec<SnapshotFileInfo>,
}

fn is_default_mode(mode: &SnapshotUploadMode) -> bool {
    *mode == SnapshotUploadMode::default()
}

impl SnapshotUploadRequest {
    pub fn legacy(files: Vec<SnapshotFileInfo>) -> Self {
        Self {
            mode: SnapshotUploadMode::Legacy,
            generation: None,
            files,
        }
    }

    pub fn checkpoint(generation: CheckpointGeneration, files: Vec<SnapshotFileInfo>) -> Self {
        Self {
            mode: SnapshotUploadMode::Checkpoint,
            generation: Some(generation.into_inner()),
            files,
        }
    }
}

/// Client-minted identifier for one checkpoint attempt, used to key that attempt's storage
/// objects as `checkpoint_<generation>__<logical_name>`.
///
/// A generation is a storage-keying detail and must never leak into agent-visible paths or
/// restore commands.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize)]
#[serde(transparent)]
pub struct CheckpointGeneration(String);

impl CheckpointGeneration {
    /// Test-only escape hatch; production code mints generations via
    /// `snapshot::mint_generation`. Gated to match `driver::snapshot`'s test module, which
    /// does not build on Windows.
    #[cfg(all(test, not(windows)))]
    pub(crate) fn new_for_test(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Mirrors the server's `[A-Za-z0-9._-]{1,128}` format check, including the reserved `__`
    /// separator that would make `checkpoint_<generation>__<logical_name>` ambiguous.
    fn is_valid(value: &str) -> bool {
        !value.is_empty()
            && value.len() <= 128
            && !value.contains("__")
            && value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    }

    /// Construct from a string the caller has already shaped to [`Self::is_valid`].
    /// `snapshot::mint_generation` is the only production caller and satisfies it by
    /// construction, so the invariant is a debug assertion rather than a fallible return.
    pub(crate) fn from_validated(value: String) -> Self {
        debug_assert!(
            Self::is_valid(&value),
            "checkpoint generation must match [A-Za-z0-9._-]{{1,128}} and exclude `__`: {value}"
        );
        Self(value)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    fn into_inner(self) -> String {
        self.0
    }
}

impl std::fmt::Display for CheckpointGeneration {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Request body for committing a fully uploaded checkpoint generation.
///
/// `files` are logical names, exactly as sent to `upload-snapshot`. The server derives each
/// object's storage name from the generation, so how a checkpoint is laid out in storage stays
/// entirely server-side.
///
/// Exact-set: the server commits only the objects these names resolve to, and selection later
/// returns exactly that set rather than everything sharing the generation.
#[derive(Debug, Clone, serde::Serialize)]
pub struct CommitSnapshotRequest {
    pub generation: String,
    pub files: Vec<String>,
}

#[derive(Debug, Clone, serde::Deserialize)]
pub struct CommitSnapshotResponse {
    pub generation: String,
}

/// Describes a single file in a snapshot upload request.
#[derive(Debug, Clone, serde::Serialize)]
pub struct SnapshotFileInfo {
    pub filename: String,
    pub mime_type: String,
}

/// Response from the upload-snapshot endpoint.
///
/// The `uploads` list is aligned by index with the [`SnapshotUploadRequest::files`]
/// list in the request, so callers match each upload target back to the filename
/// they requested by position. The server does not include filenames on the
/// response entries — see the `UploadSnapshotResponse` schema in
/// `warp-server`'s `public_api/openapi.yaml`.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct SnapshotUploadResponse {
    pub uploads: Vec<UploadTarget>,
}

#[derive(serde::Serialize)]
struct CreateExternalConversationRequest {
    format: String,
    harness: &'static str,
}

#[derive(serde::Deserialize)]
struct CreateExternalConversationResponse {
    conversation_id: String,
}

#[derive(serde::Serialize)]
struct GetUploadTargetRequest {
    conversation_id: String,
}

#[derive(serde::Serialize)]
struct UploadConversationDataRequest {
    conversation_id: String,
    /// Base64 of the prost-encoded `ConversationData`.
    conversation_data: String,
}

/// Skill attached to a resolve-prompt request,
/// used when invoking a third-party harness with a skill
/// via the CLI.
#[derive(serde::Serialize)]
pub struct ResolvePromptAttachedSkill {
    pub name: String,
    pub content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

#[derive(serde::Serialize)]
pub struct ResolvePromptRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skill: Option<ResolvePromptAttachedSkill>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attachments_dir: Option<String>,
}

#[derive(serde::Deserialize)]
pub struct ResolvedHarnessPrompt {
    pub prompt: String,
    #[serde(default)]
    pub system_prompt: Option<String>,
    /// Optional user-turn preamble for resumed third-party harness sessions. The harness
    /// decides how to surface this — Claude Code prepends it to the user-turn prompt fed
    /// into the CLI so the agent treats it as immediate intent rather than background
    /// system context. Empty when no resumption is in effect.
    #[serde(default)]
    pub resumption_prompt: Option<String>,
    /// Optional server-retrieved context relevant to the task prompt. Each harness
    /// decides how to inject this — typically by prepending it to the user-turn prompt
    /// after any resumption preamble.
    #[serde(default)]
    pub context: Option<String>,
    #[serde(
        default,
        deserialize_with = "publication::deserialize_harness_usage_capability"
    )]
    pub harness_usage: Option<HarnessUsageCapability>,
    /// Standard-Base64 serialized `Request.Input.UserQuery` carrying the attribution of the
    /// query that opens this execution. Absent when the server has none to give.
    #[serde(default)]
    pub user_query_b64: Option<String>,
    /// Follow-ups whose text is part of `prompt`, to confirm once the agent has received it.
    #[serde(default)]
    pub followup_ids: Vec<String>,
}

#[derive(Debug, serde::Deserialize, serde::Serialize)]
pub struct ReportArtifactResponse {
    pub artifact_uid: String,
}

#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct ScreenshotUploadTargetRequest {
    pub mime_type: String,
    pub size_bytes: u64,
}

/// A presigned upload target for a harness-captured screenshot, plus the artifact UID to
/// report through `report_artifact` once the upload completes.
#[derive(Debug, serde::Deserialize)]
pub struct ScreenshotUploadTargetResponse {
    pub artifact_uid: String,
    pub upload_target: UploadTarget,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct PlanArtifactLink {
    pub title: String,
    pub link: String,
}

/// The links and managed markdown blocks a pull request description should carry for the
/// current run, as the native `get_artifacts_for_pull_request_description` tool renders them
/// for Oz runs. Markdown fields are empty when there is nothing to render.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct PullRequestMediaMarkdown {
    pub conversation_link: String,
    #[serde(default)]
    pub run_link: String,
    #[serde(default)]
    pub plan_artifacts: Vec<PlanArtifactLink>,
    #[serde(default)]
    pub screenshot_markdown: String,
    #[serde(default)]
    pub video_markdown: String,
    #[serde(default)]
    pub regressions_markdown: String,
}

#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct MediaArtifactLinksRequest {
    pub include_embeddable_urls: bool,
}

/// Shareable links for the screenshots and video recordings the current run reported, as the
/// native `get_media_artifact_links` tool returns them for Oz runs.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct MediaArtifactLinks {
    #[serde(default)]
    pub artifacts: Vec<MediaArtifactLink>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct MediaArtifactLink {
    /// `IMAGE` or `VIDEO`. Kept as the server's string so a kind this client does not know
    /// still renders.
    pub kind: String,
    #[serde(default)]
    pub description: String,
    /// A permission-checked page for viewing the artifact.
    pub view_link: String,
    /// A direct URL for embedding the media inline, present only when embeddable URLs were
    /// requested and the team's artifact attachment policy allows embedding.
    #[serde(default)]
    pub embed_url: Option<String>,
    /// A direct URL for a video's preview frame, under the same conditions as `embed_url`.
    #[serde(default)]
    pub thumbnail_url: Option<String>,
}

#[derive(serde::Serialize)]
struct NotifyUserRequest {
    message: String,
}

#[derive(serde::Serialize)]
struct WaitForEventsRequest<'a> {
    run_ids: &'a [String],
}

#[derive(Debug, serde::Deserialize, serde::Serialize)]
pub struct WaitForEventsResponse {
    pub waiting_on_run_ids: Vec<String>,
}

#[derive(serde::Serialize)]
struct FinishTaskRequest {
    success: bool,
    summary: String,
}

#[derive(Debug, Clone, serde::Serialize)]
struct ShutdownError {
    category: String,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    exit_code: Option<u8>,
}

/// A harness transport report that sending again cannot fix: the server rejected it, answered
/// with a result this client does not know, or the report itself carried an unknown reason.
#[derive(Debug, thiserror::Error)]
#[error("harness transport report rejected: {0}")]
pub(crate) struct TransportReportRejected(pub String);

/// The `reportHarnessTransport` input: the transport the harness is actually driven over, and
/// why it differs from the requested one when it does.
fn report_harness_transport_input(
    transport: HarnessTransport,
    fallback_reason: Option<&str>,
) -> Result<ReportHarnessTransportInput, TransportReportRejected> {
    let transport = match transport {
        HarnessTransport::Acp => GraphQLHarnessTransport::Acp,
        HarnessTransport::Pty => GraphQLHarnessTransport::Pty,
    };
    let fallback_reason = fallback_reason
        .map(|reason| match reason {
            "no_sidecar" => Ok(HarnessTransportFallbackReason::NoSidecar),
            "sidecar_without_adapter" => Ok(HarnessTransportFallbackReason::SidecarWithoutAdapter),
            other => Err(TransportReportRejected(format!(
                "unknown fallback reason {other:?}"
            ))),
        })
        .transpose()?;
    Ok(ReportHarnessTransportInput {
        transport,
        fallback_reason,
    })
}

#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct ReportShutdownRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<ShutdownError>,
}

impl ReportShutdownRequest {
    /// A clean shutdown with no error payload.
    pub fn clean() -> Self {
        Self { error: None }
    }

    /// An abnormal shutdown carrying an error category and message.
    pub fn abnormal(category: String, message: String, exit_code: Option<u8>) -> Self {
        Self {
            error: Some(ShutdownError {
                category,
                message,
                exit_code,
            }),
        }
    }
}

/// Trait for API endpoints used to support third-party agent harnesses in Oz.
#[cfg_attr(test, automock)]
#[cfg_attr(not(target_family = "wasm"), async_trait)]
#[cfg_attr(target_family = "wasm", async_trait(?Send))]
pub trait HarnessSupportClient: 'static + Send + Sync {
    /// Create a new external conversation for a third-party harness. Returns a
    /// server-issued [`ServerConversationToken`], not a client-local `AIConversationId`.
    async fn create_external_conversation(
        &self,
        format: &str,
        harness: Harness,
    ) -> Result<ServerConversationToken>;

    /// Replace the stored native conversation data for an external conversation whose format
    /// is client-reduced. `conversation_data` is prost-encoded `ConversationData`.
    async fn upload_conversation_data(
        &self,
        conversation_id: &ServerConversationToken,
        conversation_data: &[u8],
    ) -> Result<()>;

    /// Get a presigned upload target for the conversation's raw transcript.
    async fn get_transcript_upload_target(
        &self,
        conversation_id: &ServerConversationToken,
    ) -> Result<UploadTarget>;

    /// Get a presigned upload target for the conversation's block snapshot.
    async fn get_block_snapshot_upload_target(
        &self,
        conversation_id: &ServerConversationToken,
    ) -> Result<UploadTarget>;

    /// Resolve the prompt for a third-party harness run for a task stored on the server.
    async fn resolve_prompt(&self, request: ResolvePromptRequest) -> Result<ResolvedHarnessPrompt>;

    /// Report an artifact created by a third-party harness back to the Oz platform.
    async fn report_artifact(&self, artifact: &Artifact) -> Result<ReportArtifactResponse>;

    /// Get a presigned upload target for a screenshot captured by a third-party harness. The
    /// returned artifact UID is reported with [`Artifact::Screenshot`] once the upload completes.
    async fn get_screenshot_upload_target(
        &self,
        mime_type: &str,
        size_bytes: u64,
    ) -> Result<ScreenshotUploadTargetResponse>;

    /// Render the links and managed media blocks the current run's pull request description
    /// should carry.
    async fn pull_request_media_markdown(&self) -> Result<PullRequestMediaMarkdown>;

    /// Get shareable links for the screenshots and video recordings the current run reported.
    /// The response is the server's JSON, in the shape of [`MediaArtifactLinks`], so that fields
    /// this client does not know about survive being passed on.
    async fn media_artifact_links(
        &self,
        include_embeddable_urls: bool,
    ) -> Result<serde_json::Value>;

    /// Send a progress notification to the task's originating platform.
    async fn notify_user(&self, message: &str) -> Result<()>;

    /// Register the runs whose lifecycle or message events this run is waiting for.
    async fn wait_for_events(&self, run_ids: &[String]) -> Result<WaitForEventsResponse>;

    /// Report task completion or failure. The server derives PR links/branches from
    /// artifacts already reported via `report_artifact`.
    async fn finish_task(&self, success: bool, summary: &str) -> Result<()>;

    /// Report the transport the run's harness is actually driven over, with the reason when
    /// the client fell back from the transport the server requested.
    async fn report_transport(
        &self,
        transport: HarnessTransport,
        fallback_reason: Option<&'static str>,
    ) -> Result<()>;

    /// Report a clean shutdown of the agent process.
    async fn report_clean_shutdown(&self) -> Result<()>;

    /// Report an error shutdown of the agent process.
    async fn report_error_shutdown(
        &self,
        error_category: String,
        error_message: String,
        exit_code: Option<u8>,
    ) -> Result<()>;

    /// Get presigned upload targets for a workspace state snapshot.
    ///
    /// The returned list is aligned by index with `request.files`. See
    /// [`SnapshotUploadResponse`] for details on the server contract.
    async fn get_snapshot_upload_targets(
        &self,
        request: &SnapshotUploadRequest,
    ) -> Result<Vec<UploadTarget>>;

    /// Make a fully uploaded checkpoint generation the selected checkpoint.
    ///
    /// Only call this once every file in `request.files` (including the manifest) has
    /// uploaded successfully; the server resolves each name to its object, verifies existence
    /// and per-attempt size limits, and rejects the whole commit otherwise.
    async fn commit_snapshot(
        &self,
        request: &CommitSnapshotRequest,
    ) -> Result<CommitSnapshotResponse>;

    /// Download the raw third-party harness transcript bytes for the current task's
    /// conversation.
    ///
    /// Resolves a signed storage URL through `GET /harness-support/transcript?redirect=false`.
    /// The conversation is resolved from the task's `agent_conversation_id` server-side,
    /// so callers do not pass a conversation id. Each harness deserializes the returned
    /// bytes into its own envelope shape (e.g. Claude Code parses
    /// `ClaudeTranscriptEnvelope`). Transient failures retry with bounded exponential
    /// backoff; permanent 4xx (e.g. 404 "no transcript") fail fast so the caller can
    /// surface a resume-specific error.
    async fn fetch_transcript(&self) -> Result<bytes::Bytes>;

    /// Get an HTTP client to use with [`UploadTarget`]s for saving blobs.
    fn external_http_client(&self) -> &http_client::Client;
}

impl ServerApi {
    pub(crate) async fn get_public_api_response_for_task(
        &self,
        task_id: &AmbientAgentTaskId,
        path: &str,
    ) -> Result<http_client::Response> {
        let auth_token = self
            .get_or_refresh_access_token()
            .await
            .context("Failed to get access token for API request")?;

        let url = format!("{}/api/v1/{}", crate::ChannelState::server_root_url(), path);

        let mut request = self.base_client.http_client().get(&url);
        if let Some(token) = auth_token.as_bearer_token() {
            request = request.bearer_auth(token);
        }

        for (name, value) in self.ambient_agent_headers_for_task(task_id).await? {
            request = request.header(name, value);
        }

        let response = request
            .send()
            .await
            .with_context(|| format!("Failed to send API request to {url}"))?;

        if response.status().is_success() {
            Ok(response)
        } else {
            Err(Self::error_from_response(response).await)
        }
    }

    #[cfg(not(target_family = "wasm"))]
    pub(crate) async fn synthesize_narration(
        &self,
        lines: &[String],
    ) -> Result<computer_use_mcp::NarrationResponse> {
        use futures::StreamExt;
        anyhow::ensure!(
            warp_features::FeatureFlag::ComputerUseNarration.is_enabled(),
            "Narration is unavailable"
        );
        anyhow::ensure!(
            !lines.is_empty() && lines.len() <= 128,
            "Invalid narration count"
        );
        let auth_token = self.get_or_refresh_access_token().await?;
        let url = format!(
            "{}/internal/computer-use/narration",
            crate::ChannelState::server_root_url()
        );
        let mut request = self
            .base_client
            .http_client()
            .post(&url)
            .json(&serde_json::json!({"lines":lines}))
            .timeout(std::time::Duration::from_secs(24));
        if let Some(token) = auth_token.as_bearer_token() {
            request = request.bearer_auth(token);
        }
        for (name, value) in self.ambient_agent_headers().await? {
            request = request.header(name, value);
        }
        let response = request.send().await?;
        anyhow::ensure!(response.status().is_success(), "Narration unavailable");
        let mut chunks = response.bytes_stream();
        let mut bytes = Vec::new();
        while let Some(chunk) = chunks.next().await {
            let chunk = chunk?;
            anyhow::ensure!(
                bytes.len() + chunk.len() <= 24 << 20,
                "Oversized narration response"
            );
            bytes.extend_from_slice(&chunk);
        }
        Ok(serde_json::from_slice(&bytes)?)
    }

    pub(crate) async fn post_public_api_response_for_task<B>(
        &self,
        task_id: &AmbientAgentTaskId,
        path: &str,
        body: &B,
    ) -> Result<http_client::Response>
    where
        B: serde::Serialize,
    {
        let auth_token = self
            .get_or_refresh_access_token()
            .await
            .context("Failed to get access token for API request")?;

        let url = format!("{}/api/v1/{}", crate::ChannelState::server_root_url(), path);

        let mut request = self.base_client.http_client().post(&url).json(body);
        if let Some(token) = auth_token.as_bearer_token() {
            request = request.bearer_auth(token);
        }

        for (name, value) in self.ambient_agent_headers_for_task(task_id).await? {
            request = request.header(name, value);
        }

        let response = request
            .send()
            .await
            .with_context(|| format!("Failed to send API request to {url}"))?;

        if response.status().is_success() {
            Ok(response)
        } else {
            Err(Self::error_from_response(response).await)
        }
    }

    pub(crate) async fn resolve_prompt_for_task(
        &self,
        task_id: &AmbientAgentTaskId,
        request: ResolvePromptRequest,
    ) -> Result<ResolvedHarnessPrompt> {
        let response = self
            .post_public_api_response_for_task(task_id, "harness-support/resolve-prompt", &request)
            .await?;
        let url = response.url().clone();
        response
            .json::<ResolvedHarnessPrompt>()
            .await
            .with_context(|| format!("Failed to deserialize response from {url}"))
    }

    pub(crate) async fn fetch_transcript_for_task(
        &self,
        task_id: &AmbientAgentTaskId,
    ) -> Result<bytes::Bytes> {
        #[cfg(not(target_family = "wasm"))]
        {
            with_bounded_retry("fetch task-scoped harness-support transcript", || async {
                let response = self
                    .get_public_api_response_for_task(
                        task_id,
                        "harness-support/transcript?redirect=false",
                    )
                    .await?;
                let download = response
                    .json::<PresignedDownloadResponse>()
                    .await
                    .map_err(reqwest::Error::without_url)
                    .context("Failed to decode task-scoped transcript download URL")?;
                self.base_client.download_presigned(&download.url).await
            })
            .await
        }
        #[cfg(target_family = "wasm")]
        {
            let _ = task_id;
            unreachable!(
                "fetch_transcript_for_task is not supported on wasm; agent_sdk is not built on this target"
            );
        }
    }
}

#[cfg_attr(not(target_family = "wasm"), async_trait)]
#[cfg_attr(target_family = "wasm", async_trait(?Send))]
impl HarnessSupportClient for ServerApi {
    async fn create_external_conversation(
        &self,
        format: &str,
        harness: Harness,
    ) -> Result<ServerConversationToken> {
        let response: CreateExternalConversationResponse = self
            .post_public_api(
                "harness-support/external-conversation",
                &CreateExternalConversationRequest {
                    format: format.to_string(),
                    harness: harness.config_name(),
                },
            )
            .await?;

        Ok(ServerConversationToken::new(response.conversation_id))
    }

    async fn upload_conversation_data(
        &self,
        conversation_id: &ServerConversationToken,
        conversation_data: &[u8],
    ) -> Result<()> {
        self.post_public_api_unit(
            "harness-support/conversation-data",
            &UploadConversationDataRequest {
                conversation_id: conversation_id.to_string(),
                conversation_data: BASE64_STANDARD.encode(conversation_data),
            },
        )
        .await
    }

    async fn get_transcript_upload_target(
        &self,
        conversation_id: &ServerConversationToken,
    ) -> Result<UploadTarget> {
        self.post_public_api(
            "harness-support/transcript",
            &GetUploadTargetRequest {
                conversation_id: conversation_id.to_string(),
            },
        )
        .await
    }

    async fn get_block_snapshot_upload_target(
        &self,
        conversation_id: &ServerConversationToken,
    ) -> Result<UploadTarget> {
        self.post_public_api(
            "harness-support/block-snapshot",
            &GetUploadTargetRequest {
                conversation_id: conversation_id.to_string(),
            },
        )
        .await
    }

    async fn resolve_prompt(&self, request: ResolvePromptRequest) -> Result<ResolvedHarnessPrompt> {
        self.post_public_api("harness-support/resolve-prompt", &request)
            .await
    }

    async fn report_artifact(&self, artifact: &Artifact) -> Result<ReportArtifactResponse> {
        self.post_public_api("harness-support/report-artifact", artifact)
            .await
    }

    async fn get_screenshot_upload_target(
        &self,
        mime_type: &str,
        size_bytes: u64,
    ) -> Result<ScreenshotUploadTargetResponse> {
        self.post_public_api(
            "harness-support/screenshot-upload-target",
            &ScreenshotUploadTargetRequest {
                mime_type: mime_type.to_string(),
                size_bytes,
            },
        )
        .await
    }

    async fn pull_request_media_markdown(&self) -> Result<PullRequestMediaMarkdown> {
        self.post_public_api(
            "harness-support/publish-pr-media",
            &serde_json::Map::<String, serde_json::Value>::new(),
        )
        .await
    }

    async fn media_artifact_links(
        &self,
        include_embeddable_urls: bool,
    ) -> Result<serde_json::Value> {
        self.post_public_api(
            "harness-support/media-artifact-links",
            &MediaArtifactLinksRequest {
                include_embeddable_urls,
            },
        )
        .await
    }

    async fn notify_user(&self, message: &str) -> Result<()> {
        self.post_public_api_unit(
            "harness-support/notify-user",
            &NotifyUserRequest {
                message: message.to_string(),
            },
        )
        .await
    }

    async fn wait_for_events(&self, run_ids: &[String]) -> Result<WaitForEventsResponse> {
        self.post_public_api(
            "harness-support/wait-for-events",
            &WaitForEventsRequest { run_ids },
        )
        .await
    }

    async fn finish_task(&self, success: bool, summary: &str) -> Result<()> {
        self.post_public_api_unit(
            "harness-support/finish-task",
            &FinishTaskRequest {
                success,
                summary: summary.to_string(),
            },
        )
        .await
    }

    async fn report_transport(
        &self,
        transport: HarnessTransport,
        fallback_reason: Option<&'static str>,
    ) -> Result<()> {
        let operation = ReportHarnessTransport::build(ReportHarnessTransportVariables {
            input: report_harness_transport_input(transport, fallback_reason)?,
            request_context: get_request_context(),
        });
        let response = self.send_graphql_request(operation, None).await?;
        match response.report_harness_transport {
            ReportHarnessTransportResult::ReportHarnessTransportOutput(_) => Ok(()),
            ReportHarnessTransportResult::UserFacingError(error) => {
                Err(TransportReportRejected(get_user_facing_error_message(error)).into())
            }
            ReportHarnessTransportResult::Unknown => Err(TransportReportRejected(
                "unknown reportHarnessTransport response".to_string(),
            )
            .into()),
        }
    }

    async fn report_clean_shutdown(&self) -> Result<()> {
        self.post_public_api_unit(
            "harness-support/report-shutdown",
            &ReportShutdownRequest::clean(),
        )
        .await
    }

    async fn report_error_shutdown(
        &self,
        error_category: String,
        error_message: String,
        exit_code: Option<u8>,
    ) -> Result<()> {
        self.post_public_api_unit(
            "harness-support/report-shutdown",
            &ReportShutdownRequest::abnormal(error_category, error_message, exit_code),
        )
        .await
    }

    async fn get_snapshot_upload_targets(
        &self,
        request: &SnapshotUploadRequest,
    ) -> Result<Vec<UploadTarget>> {
        let response: SnapshotUploadResponse = self
            .post_public_api("harness-support/upload-snapshot", request)
            .await?;
        Ok(response.uploads)
    }

    async fn commit_snapshot(
        &self,
        request: &CommitSnapshotRequest,
    ) -> Result<CommitSnapshotResponse> {
        self.post_public_api("harness-support/commit-snapshot", request)
            .await
    }

    async fn fetch_transcript(&self) -> Result<bytes::Bytes> {
        #[cfg(not(target_family = "wasm"))]
        {
            with_bounded_retry("fetch harness-support transcript", || async {
                let response = self
                    .get_public_api_response("harness-support/transcript?redirect=false")
                    .await?;
                let download = response
                    .json::<PresignedDownloadResponse>()
                    .await
                    .map_err(reqwest::Error::without_url)
                    .context("Failed to decode transcript download URL")?;
                self.base_client.download_presigned(&download.url).await
            })
            .await
        }
        #[cfg(target_family = "wasm")]
        {
            unreachable!(
                "fetch_transcript is not supported on wasm; agent_sdk is not built on this target"
            );
        }
    }

    fn external_http_client(&self) -> &http_client::Client {
        self.base_client.external_http_client()
    }
}

/// Upload a blob to a presigned upload target.
pub async fn upload_to_target(
    http_client: &http_client::Client,
    target: &UploadTarget,
    body: impl UploadBody,
) -> Result<()> {
    super::presigned_upload::upload_to_target(http_client, target, body).await
}

#[cfg(test)]
#[path = "harness_support_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "harness_usage_tests.rs"]
mod harness_usage_tests;
