use persistence::model::{ContextWindowSegment, ModelTokenUsage};

pub struct ConversationUsageInfo {
    pub credits_spent: f32,
    pub platform_credits_spent: f32,
    // Credits spent over the last block, where the block comprises
    // all agent outputs since the most recent user input.
    pub credits_spent_for_last_block: Option<f32>,
    pub tool_calls: i32,
    pub models: Vec<ModelTokenUsage>,
    pub context_window_usage: f32,
    /// Per-segment breakdown of the context window. Scaled so the segments
    /// sum to `context_window_usage`. Empty when the server did not emit it.
    pub context_window_segments: Vec<ContextWindowSegment>,
    pub files_changed: i32,
    pub lines_added: i32,
    pub lines_removed: i32,
    pub commands_executed: i32,
    /// Total cost billed to the customer across the whole conversation so
    /// far, in US cents. `None` when the server has not established one.
    pub total_cost_in_cents: Option<f32>,
    /// Total cost billed to the customer over the last block, in US cents.
    /// `None` when the server streamed no charges for it.
    pub cost_in_cents_for_last_block: Option<f32>,
}
