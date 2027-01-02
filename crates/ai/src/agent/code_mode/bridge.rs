use async_trait::async_trait;
use serde::{Deserialize, Serialize};

pub const TOOL_READ_FILE: &str = "read_file";
pub const TOOL_GREP: &str = "grep";
pub const TOOL_GLOB: &str = "glob";
pub const TOOL_SEARCH_CODEBASE: &str = "search_codebase";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BridgeReadFileRequest {
    pub path: String,
    #[serde(default)]
    pub start_line: Option<usize>,
    #[serde(default)]
    pub end_line: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BridgeReadFileResponse {
    pub path: String,
    pub content: String,
    pub start_line: usize,
    pub end_line: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_lines: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BridgeGrepRequest {
    pub queries: Vec<String>,
    #[serde(default)]
    pub path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BridgeGrepFileMatch {
    pub file_path: String,
    pub line_numbers: Vec<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BridgeGrepResponse {
    pub matches: Vec<BridgeGrepFileMatch>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BridgeGlobRequest {
    pub patterns: Vec<String>,
    #[serde(default)]
    pub search_dir: Option<String>,
    #[serde(default)]
    pub max_matches: Option<usize>,
    #[serde(default)]
    pub max_depth: Option<usize>,
    #[serde(default)]
    pub min_depth: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BridgeGlobResponse {
    pub files: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warnings: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BridgeSearchCodebaseRequest {
    pub query: String,
    #[serde(default)]
    pub path_filters: Vec<String>,
    #[serde(default)]
    pub codebase_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BridgeSearchCodebaseFile {
    pub path: String,
    pub content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_line: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_line: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BridgeSearchCodebaseResponse {
    pub files: Vec<BridgeSearchCodebaseFile>,
}

/// Bridges read and search operations from a Code Mode script runtime to Warp's executor and
/// policy layer.
#[async_trait]
pub trait CodeModeToolBridge: Send + Sync {
    async fn read_file(
        &self,
        request: BridgeReadFileRequest,
    ) -> Result<BridgeReadFileResponse, String>;

    async fn grep(&self, request: BridgeGrepRequest) -> Result<BridgeGrepResponse, String>;

    async fn glob(&self, request: BridgeGlobRequest) -> Result<BridgeGlobResponse, String>;

    async fn search_codebase(
        &self,
        request: BridgeSearchCodebaseRequest,
    ) -> Result<BridgeSearchCodebaseResponse, String>;
}
