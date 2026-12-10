use warp_graphql_schema::schema;

use crate::ai::{AgentTaskState, PlatformErrorCode};
use crate::error::UserFacingError;
pub use crate::platform_error::{
    PlatformErrorInput, PlatformErrorMessageInput, PlatformErrorMetadataInput,
};
use crate::request_context::RequestContext;
use crate::response_context::ResponseContext;

#[derive(cynic::QueryVariables, Debug)]
pub struct UpdateAgentTaskVariables {
    pub input: UpdateAgentTaskInput,
    pub request_context: RequestContext,
}

#[derive(cynic::InputObject, Debug)]
pub struct UpdateAgentTaskInput {
    pub task_id: cynic::Id,

    // Important: for our server-side changeset logic to work, any fields which we aren't trying to
    // update must be omitted, NOT set to null.
    #[cynic(skip_serializing_if = "Option::is_none")]
    pub task_state: Option<AgentTaskState>,
    #[cynic(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<cynic::Id>,
    #[cynic(skip_serializing_if = "Option::is_none")]
    pub session_started_at: Option<crate::scalars::Time>,
    #[cynic(skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<cynic::Id>,
    #[cynic(skip_serializing_if = "Option::is_none")]
    pub status_message: Option<AgentTaskStatusMessageInput>,
    /// Deadline of an open post-failure debug window. Sent on its own during a refresh, so it
    /// must never be paired with a `status_message` that would overwrite the failure text.
    #[cynic(skip_serializing_if = "Option::is_none")]
    pub session_debug_until: Option<crate::scalars::Time>,
    /// Whether a REMOTE-2661 debug turn is actively pinning the post-failure debug window. Like
    /// `session_debug_until`, sent on its own so a pin/unpin update never overwrites the failure
    /// text in `status_message`.
    #[cynic(skip_serializing_if = "Option::is_none")]
    pub debug_agent_active: Option<bool>,
}

#[derive(cynic::InputObject, Debug)]
pub struct AgentTaskStatusMessageInput {
    #[cynic(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<PlatformErrorCode>,
    pub message: String,
    #[cynic(skip_serializing_if = "Option::is_none")]
    pub error: Option<PlatformErrorInput>,
}

#[derive(cynic::QueryFragment, Debug)]
#[cynic(graphql_type = "RootMutation", variables = "UpdateAgentTaskVariables")]
pub struct UpdateAgentTask {
    #[arguments(input: $input, requestContext: $request_context)]
    pub update_agent_task: UpdateAgentTaskResult,
}

crate::client::define_operation! {
    update_agent_task(UpdateAgentTaskVariables) -> UpdateAgentTask;
}

#[derive(cynic::InlineFragments, Debug)]
pub enum UpdateAgentTaskResult {
    UpdateAgentTaskOutput(UpdateAgentTaskOutput),
    UserFacingError(UserFacingError),
    #[cynic(fallback)]
    Unknown,
}

#[derive(cynic::QueryFragment, Debug)]
pub struct UpdateAgentTaskOutput {
    pub response_context: ResponseContext,
}

#[cfg(test)]
#[path = "update_agent_task_tests.rs"]
mod tests;
