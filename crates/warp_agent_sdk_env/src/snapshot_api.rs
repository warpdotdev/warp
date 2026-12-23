use std::collections::HashMap;

use anyhow::Result;
use async_trait::async_trait;

/// Narrow server-client seam for harness-support snapshot uploads and commits.
#[async_trait]
pub trait SnapshotClient: Send + Sync {
    async fn get_snapshot_upload_targets(
        &self,
        request: &SnapshotUploadRequest,
    ) -> Result<Vec<UploadTarget>>;

    async fn commit_snapshot(
        &self,
        request: &CommitSnapshotRequest,
    ) -> Result<CommitSnapshotResponse>;

    fn external_http_client(&self) -> &http_client::Client;
}

/// Narrow server-client seam for local-to-cloud handoff snapshot uploads.
#[async_trait]
pub trait HandoffSnapshotClient: Send + Sync {
    async fn upload_local_handoff_snapshot(
        &self,
        request: UploadLocalHandoffSnapshotRequest,
    ) -> Result<UploadLocalHandoffSnapshotResponse>;
}

/// Server-minted token returned by `POST /agent/handoff/upload-snapshot` that scopes a batch
/// of presigned upload URLs to `handoff/{token}/`. The client passes it
/// back via `SpawnAgentRequest.initial_snapshot_token`; the server stores it on the new run's
/// queued execution input so rehydration discovery can read the same prefix.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct InitialSnapshotToken(String);

impl InitialSnapshotToken {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Request body for `POST /agent/handoff/upload-snapshot`. Used by the local-to-cloud
/// handoff flow to allocate a token and presigned upload URLs scoped to
/// `handoff/{token}/` before any task exists.
#[derive(Debug, Clone, serde::Serialize)]
pub struct UploadLocalHandoffSnapshotRequest {
    pub files: Vec<SnapshotUploadFileInfo>,
}

/// Describes a single file the client wants to upload as part of a handoff snapshot.
/// Wire-compatible with the server's `SnapshotUploadFileInfo` schema (also used by the
/// existing harness-side `/harness-support/upload-snapshot` endpoint).
#[derive(Debug, Clone, serde::Serialize)]
pub struct SnapshotUploadFileInfo {
    pub filename: String,
    pub mime_type: String,
}

/// Response body for `POST /agent/handoff/upload-snapshot`. The `uploads` array is aligned
/// by index with the request `files` array; the client matches each `UploadTarget` back
/// to the requested filename by index.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct UploadLocalHandoffSnapshotResponse {
    pub initial_snapshot_token: InitialSnapshotToken,
    pub expires_at: String,
    pub uploads: Vec<UploadTarget>,
}
#[derive(Debug, Clone)]
pub struct FileArtifactUploadHeaderInfo {
    pub name: String,
    pub value: String,
}

#[derive(Debug, Clone)]
pub struct FileArtifactUploadTargetInfo {
    pub url: String,
    pub method: String,
    pub headers: Vec<FileArtifactUploadHeaderInfo>,
    /// Ordered multipart form fields for presigned POST uploads.
    pub fields: Vec<UploadField>,
}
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
    #[cfg(any(all(test, not(windows)), feature = "test-util"))]
    pub fn new_for_test(value: impl Into<String>) -> Self {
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
    pub fn from_validated(value: String) -> Self {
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
