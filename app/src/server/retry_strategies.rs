use std::time::Duration;

pub(crate) use warp_agent_sdk_env::retry::{
    MAX_ATTEMPTS, backoff_after_attempts, is_auth_error, is_transient_graphql_or_http_error,
    is_transient_http_error, with_bounded_retry, with_bounded_retry_using,
};
pub use warp_workspaces::retry::{
    OUT_OF_BAND_REQUEST_RETRY_STRATEGY, PERIODIC_POLL, PERIODIC_POLL_RETRY_STRATEGY, with_retry,
};
use warpui::RetryOption;

// For listeners, retry up to 5 times, waiting between 10-40 seconds between retries.
pub const LISTENER_RETRY_STRATEGY: RetryOption = RetryOption::linear(
    Duration::from_secs(25), /* interval */
    5,                       /* max retry count */
)
.with_jitter(0.6 /* max_jitter_multiplier */);

#[cfg(test)]
#[path = "retry_strategies_tests.rs"]
mod tests;
