use std::str::FromStr;

use warp_graphql_schema::schema;

use crate::object::ObjectMetadata;
use crate::object_permissions::ObjectPermissions;
use crate::queries::get_conversation_usage::{
    TokenUsage, ToolUsageMetadata, convert_token_usage, total_billed_cost_in_cents,
};
use crate::scalars::Time;
use crate::user::PublicUserProfile;

#[derive(cynic::Enum, Clone, Copy, Debug)]
pub enum RequestLimitRefreshDuration {
    Monthly,
    Weekly,
    EveryTwoWeeks,
}

#[derive(cynic::Enum, Clone, Debug, PartialEq, Eq)]
pub enum AICreditAvailabilityDenialReason {
    None,
    OutOfCredits,
    Delinquent,
    EnterpriseTeamSpendLimitHit,
    EnterprisePerUserSpendLimitHit,
    EnterprisePerUnassignedUserSpendLimitHit,
    EnterpriseWorkspaceSpendLimitHit,
    #[cynic(fallback)]
    Other(String),
}

#[derive(cynic::Enum, Clone, Debug, PartialEq, Eq)]
pub enum AICreditAvailabilitySource {
    BaseLimit,
    BonusGrant,
    Payg,
    Overage,
    AmbientBonusGrant,
    #[cynic(fallback)]
    Other(String),
}

#[derive(cynic::QueryFragment, Debug, Clone)]
pub struct AICreditAvailability {
    pub available: bool,
    pub denial_reason: AICreditAvailabilityDenialReason,
    pub credit_source: Option<AICreditAvailabilitySource>,
}

#[derive(cynic::QueryFragment, Debug)]
pub struct RequestLimitInfo {
    pub is_unlimited: bool,
    pub next_refresh_time: Time,
    pub request_limit: i32,
    pub requests_used_since_last_refresh: i32,
    pub included_usage_cents: Option<f64>,
    pub usage_cents_used_since_last_refresh: Option<f64>,
    pub request_limit_refresh_duration: RequestLimitRefreshDuration,
    pub is_unlimited_voice: bool,
    pub voice_request_limit: i32,
    pub voice_requests_used_since_last_refresh: i32,
    pub is_unlimited_codebase_indices: bool,
    pub max_codebase_indices: i32,
    pub max_files_per_repo: i32,
    pub embedding_generation_batch_size: i32,
}

#[derive(cynic::Enum, Clone, Copy, Debug, PartialEq)]
pub enum AgentTaskState {
    #[cynic(rename = "BLOCKED")]
    Blocked,
    #[cynic(rename = "CANCELLED")]
    Cancelled,
    #[cynic(rename = "CLAIMED")]
    Claimed,
    #[cynic(rename = "ERROR")]
    Error,
    #[cynic(rename = "IN_PROGRESS")]
    InProgress,
    #[cynic(rename = "SUCCEEDED")]
    Succeeded,
    #[cynic(rename = "FAILED")]
    Failed,
}

/// Machine-readable error code from the platform error catalog.
/// Used in task status messages to identify the class of error.
/// See platformerrors package for the canonical definitions.
#[derive(cynic::Enum, Clone, Copy, Debug, PartialEq)]
pub enum PlatformErrorCode {
    #[cynic(rename = "AGENT_STREAM_FAILURE")]
    AgentStreamFailure,
    #[cynic(rename = "AGENT_STREAM_NETWORK_ERROR")]
    AgentStreamNetworkError,
    #[cynic(rename = "AUTHENTICATION_REQUIRED")]
    AuthenticationRequired,
    #[cynic(rename = "BUDGET_EXCEEDED")]
    BudgetExceeded,
    #[cynic(rename = "CONTENT_POLICY_VIOLATION")]
    ContentPolicyViolation,
    #[cynic(rename = "ENVIRONMENT_SETUP_FAILED")]
    EnvironmentSetupFailed,
    #[cynic(rename = "EXTERNAL_AUTHENTICATION_REQUIRED")]
    ExternalAuthenticationRequired,
    #[cynic(rename = "FEATURE_NOT_AVAILABLE")]
    FeatureNotAvailable,
    #[cynic(rename = "INSUFFICIENT_CREDITS")]
    InsufficientCredits,
    #[cynic(rename = "INTEGRATION_DISABLED")]
    IntegrationDisabled,
    #[cynic(rename = "INTEGRATION_NOT_CONFIGURED")]
    IntegrationNotConfigured,
    #[cynic(rename = "INTERNAL_ERROR")]
    InternalError,
    #[cynic(rename = "INVALID_REQUEST")]
    InvalidRequest,
    #[cynic(rename = "NOT_AUTHORIZED")]
    NotAuthorized,
    #[cynic(rename = "OPERATION_NOT_SUPPORTED")]
    OperationNotSupported,
    #[cynic(rename = "RESOURCE_UNAVAILABLE")]
    ResourceUnavailable,
    #[cynic(rename = "RESOURCE_NOT_FOUND")]
    ResourceNotFound,
}

impl FromStr for PlatformErrorCode {
    type Err = ();

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "authentication_required" => Ok(Self::AuthenticationRequired),
            "budget_exceeded" => Ok(Self::BudgetExceeded),
            "content_policy_violation" => Ok(Self::ContentPolicyViolation),
            "environment_setup_failed" => Ok(Self::EnvironmentSetupFailed),
            "external_authentication_required" => Ok(Self::ExternalAuthenticationRequired),
            "feature_not_available" => Ok(Self::FeatureNotAvailable),
            "insufficient_credits" => Ok(Self::InsufficientCredits),
            "integration_disabled" => Ok(Self::IntegrationDisabled),
            "integration_not_configured" => Ok(Self::IntegrationNotConfigured),
            "internal_error" => Ok(Self::InternalError),
            "invalid_request" => Ok(Self::InvalidRequest),
            "not_authorized" => Ok(Self::NotAuthorized),
            "operation_not_supported" => Ok(Self::OperationNotSupported),
            "resource_unavailable" => Ok(Self::ResourceUnavailable),
            "resource_not_found" => Ok(Self::ResourceNotFound),
            _ => Err(()),
        }
    }
}

#[derive(cynic::QueryFragment, Debug, Clone)]
pub struct PlanArtifact {
    pub document_uid: cynic::Id,
    pub notebook_uid: Option<cynic::Id>,
    pub title: Option<String>,
}

#[derive(cynic::QueryFragment, Debug, Clone)]
pub struct PullRequestArtifact {
    pub url: String,
    pub branch: String,
}

#[derive(cynic::QueryFragment, Debug, Clone)]
pub struct ScreenshotArtifact {
    pub artifact_uid: cynic::Id,
    pub mime_type: String,
    pub description: Option<String>,
}

#[derive(cynic::QueryFragment, Debug, Clone)]
pub struct FileArtifact {
    pub artifact_uid: cynic::Id,
    pub filepath: String,
    pub mime_type: String,
    pub description: Option<String>,
    pub size_bytes: Option<i32>,
}

#[derive(cynic::InlineFragments, Debug, Clone)]
pub enum AIConversationArtifact {
    PlanArtifact(PlanArtifact),
    PullRequestArtifact(PullRequestArtifact),
    ScreenshotArtifact(ScreenshotArtifact),
    FileArtifact(FileArtifact),
    #[cynic(fallback)]
    Unknown,
}

#[derive(cynic::Enum, Clone, Debug, PartialEq)]
pub enum AgentHarness {
    Oz,
    ClaudeCode,
    Gemini,
    Pi,
    Antigravity,
    Codex,
    #[cynic(fallback)]
    Other(String),
}

#[derive(cynic::Enum, Clone, Copy, Debug, PartialEq)]
pub enum SerializedBlockFormat {
    JsonV1,
}

#[derive(cynic::QueryFragment, Debug, Clone)]
pub struct AIConversationFormat {
    pub has_task_list: bool,
    pub block_snapshot: Option<SerializedBlockFormat>,
}

#[derive(cynic::QueryFragment, Debug, Clone)]
#[cynic(graphql_type = "AIConversation")]
pub struct AIConversation {
    pub conversation_id: cynic::Id,
    pub final_task_list: String,
    pub harness: AgentHarness,
    pub title: String,
    pub working_directory: Option<String>,
    pub usage: ConversationUsage,
    pub metadata: ObjectMetadata,
    pub creator: Option<PublicUserProfile>,
    pub permissions: ObjectPermissions,
    pub ambient_agent_task_id: Option<cynic::Id>,
    pub artifacts: Option<Vec<AIConversationArtifact>>,
}

#[derive(cynic::QueryFragment, Debug, Clone)]
pub struct ConversationUsage {
    pub conversation_id: String,
    pub last_updated: Time,
    pub title: String,
    pub usage_metadata: ConversationUsageMetadata,
}

#[derive(cynic::QueryFragment, Debug, Clone)]
pub struct ConversationUsageMetadata {
    pub context_window_usage: f64,
    pub context_window_segments: Vec<ContextWindowSegment>,
    pub credits_spent: f64,
    pub platform_credits_spent: f64,
    pub total_billed_cost_in_cents: Option<f64>,
    pub total_platform_cost_in_cents: Option<f64>,
    pub summarized: bool,
    pub warp_token_usage: Vec<TokenUsage>,
    pub byok_token_usage: Vec<TokenUsage>,
    pub tool_usage_metadata: ToolUsageMetadata,
}

impl From<&ConversationUsageMetadata> for persistence::model::ConversationUsageMetadata {
    fn from(gql: &ConversationUsageMetadata) -> Self {
        Self {
            was_summarized: gql.summarized,
            context_window_usage: gql.context_window_usage as f32,
            credits_spent: gql.credits_spent as f32,
            platform_credits_spent: gql.platform_credits_spent as f32,
            total_billed_cost_in_cents: total_billed_cost_in_cents(
                gql.total_billed_cost_in_cents,
                gql.total_platform_cost_in_cents,
            ),
            credits_spent_for_last_block: None,
            // Not yet fetched by this GraphQL query (persisted-history
            // vertical, milestone 3) -- left `None` rather than fabricated.
            charged_usage_for_last_block: None,
            total_charged_usage: None,
            token_usage: convert_token_usage(&gql.warp_token_usage, &gql.byok_token_usage),
            tool_usage_metadata: (&gql.tool_usage_metadata).into(),
            context_window_segments: gql.context_window_segments.iter().map(Into::into).collect(),
        }
    }
}

#[derive(cynic::Enum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContextWindowSegmentType {
    Unknown,
    SystemPrompt,
    ToolDefinitions,
    ConversationHistory,
    LatestInput,
    Images,
    Other,
}

#[derive(cynic::QueryFragment, Debug, Clone)]
pub struct ContextWindowSegment {
    pub segment_type: ContextWindowSegmentType,
    pub token_count: i32,
}

impl From<ContextWindowSegmentType> for persistence::model::ContextWindowSegmentType {
    fn from(value: ContextWindowSegmentType) -> Self {
        match value {
            ContextWindowSegmentType::Unknown => Self::Unknown,
            ContextWindowSegmentType::SystemPrompt => Self::SystemPrompt,
            ContextWindowSegmentType::ToolDefinitions => Self::ToolDefinitions,
            ContextWindowSegmentType::ConversationHistory => Self::ConversationHistory,
            ContextWindowSegmentType::LatestInput => Self::LatestInput,
            ContextWindowSegmentType::Images => Self::Images,
            ContextWindowSegmentType::Other => Self::Other,
        }
    }
}

impl From<&ContextWindowSegment> for persistence::model::ContextWindowSegment {
    fn from(gql: &ContextWindowSegment) -> Self {
        Self {
            segment_type: gql.segment_type.into(),
            token_count: u32::try_from(gql.token_count).unwrap_or_default(),
        }
    }
}

#[cfg(test)]
#[path = "ai_tests.rs"]
mod tests;
