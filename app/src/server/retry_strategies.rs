use std::fmt::Display;
use std::future::Future;
use std::time::Duration;

use anyhow::Result;
use warp_graphql::client::GraphQLError;
use warp_server_client::HttpStatusError;
use warpui::r#async::Timer;
use warpui::{RetryOption, duration_with_jitter};

/// Common duration for a periodic poll. In our app, we generally have the following to update the same data:
/// - RTC messages
/// - Out-of-band queries based on user actions (i.e. fetch team info when user opens the settings page, user
/// starts the app)
/// However, we also periodically poll for updates in case RTC is down, the user's websocket
/// is borked, etc.
/// For team memberships, we also don't yet process messages for joining or leaving a team, so the user would see these
/// updates only after a periodic poll.
pub const PERIODIC_POLL: Duration = Duration::from_secs(60 * 10);

/// For a periodic poll, it's fine to wait for longer period of time between retries. However, we don't want this to be so
/// long that it's around the same as the overall periodic poll interval.
pub const PERIODIC_POLL_RETRY_STRATEGY: RetryOption = RetryOption::exponential(
    Duration::from_secs(2), /* interval */
    2.,                     /* exponential factor */
    3,                      /* max retry count */
)
.with_jitter(0.2 /* max_jitter_percentage */);

/// When there's an out-of-band request for a periodic poll, we want to retry quickly, because the UI is depending on the
/// request succeeding in a timely way. These are things like loading all object updates upon startup, checking the team
/// metadata when we visit the team page, etc.
pub const OUT_OF_BAND_REQUEST_RETRY_STRATEGY: RetryOption = RetryOption::exponential(
    Duration::from_millis(100), /* interval */
    5.,                         /* exponential factor */
    3,                          /* max retry count */
)
.with_jitter(0.5 /* max_jitter_percentage */);

// For listeners, retry up to 5 times, waiting between 10-40 seconds between retries.
pub const LISTENER_RETRY_STRATEGY: RetryOption = RetryOption::linear(
    Duration::from_secs(25), /* interval */
    5,                       /* max retry count */
)
.with_jitter(0.6 /* max_jitter_multiplier */);

/// Classify an HTTP-backed error as transient (worth retrying) or permanent (fail fast).
///
/// Transient: 5xx responses, 408, 429, or any error whose chain does not carry an
/// [`HttpStatusError`] (connection reset, timeout, DNS failure, etc.).
/// Permanent: other 4xx responses (bad signature, 404, 403, etc.).
pub(crate) fn is_transient_http_error(e: &anyhow::Error) -> bool {
    // Callers typically wrap an `HttpStatusError` cause with a `.context(...)` message for
    // human-friendly Display, so the typed error sits somewhere in the chain rather than as
    // the top-level error object — walk the chain.
    for cause in e.chain() {
        if let Some(http_err) = cause.downcast_ref::<HttpStatusError>() {
            return is_transient_status(http_err.status);
        }
    }
    true
}

/// Classify GraphQL/public-API status errors as transient or permanent.
///
/// Unlike [`is_transient_http_error`], errors without a typed HTTP/GraphQL transport
/// cause are treated as permanent. This is intended for GraphQL operations where
/// user-facing GraphQL errors are converted into plain `anyhow` errors at the
/// operation layer and should not be retried or placed into transient cooldowns.
pub(crate) fn is_transient_graphql_or_http_error(e: &anyhow::Error) -> bool {
    for cause in e.chain() {
        if let Some(graphql_err) = cause.downcast_ref::<GraphQLError>() {
            return match graphql_err {
                GraphQLError::RequestError(_) => true,
                GraphQLError::HttpError { status, .. } => is_transient_status(status.as_u16()),
                GraphQLError::StagingAccessBlocked
                | GraphQLError::IapChallengeBlocked
                | GraphQLError::AnonymousSessionRejected
                | GraphQLError::SsoRequired { .. }
                | GraphQLError::ResponseError(_) => false,
            };
        }

        if let Some(http_err) = cause.downcast_ref::<HttpStatusError>() {
            return is_transient_status(http_err.status);
        }
    }

    false
}

fn is_transient_status(status: u16) -> bool {
    matches!(status, 408 | 429 | 500..=599)
}

/// Returns `true` if the error chain carries an [`HttpStatusError`] with an
/// authentication/authorization status (401 or 403).
///
/// Used by long-lived listeners to distinguish "credentials are permanently
/// invalid" (for example, a cloud-agent task whose token stops working once the
/// task ends) from generic permanent errors, so they can stop retrying instead
/// of reconnecting forever.
pub(crate) fn is_auth_error(e: &anyhow::Error) -> bool {
    for cause in e.chain() {
        if let Some(http_err) = cause.downcast_ref::<HttpStatusError>() {
            return matches!(http_err.status, 401 | 403);
        }
    }
    false
}

/// Maximum total attempts per operation (initial attempt plus retries on transient errors).
pub(crate) const MAX_ATTEMPTS: usize = 3;

/// Base backoff between retry attempts; each subsequent attempt multiplies by [`BACKOFF_FACTOR`].
const INITIAL_BACKOFF: Duration = Duration::from_millis(500);

/// Exponential growth factor for retry backoff.
const BACKOFF_FACTOR: f32 = 2.0;

/// Maximum jitter as a fraction of the backoff interval.
const BACKOFF_JITTER: f32 = 0.3;

/// Ceiling on the backoff exponent, so a caller with a larger budget than
/// [`MAX_ATTEMPTS`] can't grow the interval without bound (or overflow the
/// multiplication). At [`BACKOFF_FACTOR`] this caps a single wait at ~32s.
const BACKOFF_MAX_EXPONENT: i32 = 6;

/// Jittered exponential backoff to wait after `attempts_made` failed attempts, before
/// making the next one.
///
/// `attempts_made` is 1-based: the wait after the first failure is [`INITIAL_BACKOFF`],
/// and each subsequent wait multiplies by [`BACKOFF_FACTOR`].
pub(crate) fn backoff_after_attempts(attempts_made: usize) -> Duration {
    let exponent = i32::try_from(attempts_made.saturating_sub(1))
        .unwrap_or(i32::MAX)
        .min(BACKOFF_MAX_EXPONENT);
    let delay = INITIAL_BACKOFF.mul_f32(BACKOFF_FACTOR.powi(exponent));
    duration_with_jitter(delay, BACKOFF_JITTER)
}

/// Run `attempt_fn` with bounded exponential-backoff retries on transient failures.
///
/// `operation` is included in retry logs so concurrent callers can be distinguished.
///
/// `attempt_fn` is called repeatedly with a fresh `Future` per attempt, so callers that need
/// per-attempt state (e.g. cloning a request body) own that inside their closure.
///
/// Transient errors (per [`is_transient_http_error`]) are retried up to [`MAX_ATTEMPTS`]
/// total. Permanent errors return immediately. A warning is logged between attempts so
/// retries are visible in logs.
pub(crate) async fn with_bounded_retry<T, F, Fut>(operation: &str, attempt_fn: F) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T>>,
{
    with_bounded_retry_using(operation, MAX_ATTEMPTS, is_transient_http_error, attempt_fn).await
}

/// General form of [`with_bounded_retry`] for callers that need a different transient-error
/// classifier than [`is_transient_http_error`] (e.g. [`is_transient_graphql_or_http_error`] for
/// GraphQL operations), a different attempt budget than [`MAX_ATTEMPTS`], or both.
///
/// Otherwise behaves identically: exponential backoff between attempts (see
/// [`backoff_after_attempts`]), a warning logged before each retry, and the last error
/// returned once `max_attempts` is reached.
pub(crate) async fn with_bounded_retry_using<T, F, Fut>(
    operation: &str,
    max_attempts: usize,
    is_transient: impl Fn(&anyhow::Error) -> bool,
    attempt_fn: F,
) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T>>,
{
    with_retry(
        operation,
        attempt_fn,
        |err| is_transient(err),
        |delay| async move {
            Timer::after(delay).await;
        },
        |attempts_made| {
            (attempts_made + 1 < max_attempts).then(|| backoff_after_attempts(attempts_made + 1))
        },
    )
    .await
}

/// Generalized retry function that gives callers control over retry classification and backoff.
///
/// The retry loop calls `attempt_fn` until:
/// * It succeeds
/// * It returns a non-retryable error, according to `retryable_fn`
/// * Attempts are exhausted due to `backoff_fn` returning `None`
///
/// `retryable_fn` classifies errors as retryable or not. It should return `true` if the failure
/// can be retried, `false` if it should abort the operation.
///
/// `backoff_fn` returns the backoff delay to use after N attempts.
pub(crate) async fn with_retry<T, E, F, S, B, R, Fut, SF>(
    operation: &str,
    mut attempt_fn: F,
    mut retryable_fn: R,
    mut sleep_fn: S,
    mut backoff_fn: B,
) -> Result<T, E>
where
    F: FnMut() -> Fut,
    E: Display,
    R: FnMut(&E) -> bool,
    B: FnMut(usize) -> Option<Duration>,
    S: FnMut(Duration) -> SF,
    Fut: Future<Output = Result<T, E>>,
    SF: Future<Output = ()>,
{
    let mut attempt = 1usize;
    loop {
        match attempt_fn().await {
            Ok(value) => break Ok(value),
            Err(err) if retryable_fn(&err) => {
                let delay = backoff_fn(attempt - 1);
                log::warn!(
                    "{operation}: transient error on attempt {attempt}, {}: {err:#}",
                    if delay.is_some() {
                        "retrying"
                    } else {
                        "retries exhausted"
                    }
                );

                match delay {
                    Some(delay) => {
                        sleep_fn(delay).await;
                        attempt += 1;
                    }
                    None => break Err(err),
                }
            }
            Err(err) => {
                log::warn!("{operation}: fatal error on attempt {attempt}: {err:#}");
                break Err(err);
            }
        }
    }
}

#[cfg(test)]
#[path = "retry_strategies_tests.rs"]
mod tests;
