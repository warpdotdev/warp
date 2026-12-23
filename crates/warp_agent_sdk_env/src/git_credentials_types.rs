use std::borrow::Cow;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
#[cfg(test)]
use mockall::automock;
use warp_graphql::client::{GraphQLError, get_user_facing_error_message};
use warp_graphql::error::{UserFacingError, UserFacingErrorInterface};
use warp_graphql::platform_error::PlatformErrorInfo;
use warp_graphql::queries::task_restricted_git_credentials::{
    RestrictedTaskGitCredentialsOutput, TaskGitCredentialProvider,
};
use warp_isolation_platform::IsolationPlatformError;
use warp_server_client::HttpStatusError;
use warp_server_client::auth::UserAuthenticationError;
use warp_server_client::graphql_helpers::is_auth_rejection;

/// Narrow client seam for fetching task git credentials from the server.
#[cfg_attr(test, automock)]
#[async_trait]
pub trait GitCredentialsClient: Send + Sync {
    async fn get_task_git_credentials(
        &self,
        task_id: String,
        workload_token: String,
        accepts_partial_refresh: bool,
        use_factory_repositories: bool,
    ) -> Result<TaskGitCredentialsResponse, TaskGitCredentialsError>;

    async fn get_restricted_task_git_credentials(
        &self,
        task_id: String,
        workload_token: String,
        accepts_partial_refresh: bool,
        use_factory_repositories: bool,
        providers: Option<Vec<TaskGitCredentialProvider>>,
    ) -> Result<RestrictedTaskGitCredentialsOutput, TaskGitCredentialsError>;
}

/// Error fetching git credentials for a task, either a structured platform error
/// (potentially retryable) or a request-layer failure (workload-token issuance,
/// network transport).
#[derive(Debug, thiserror::Error)]
pub enum TaskGitCredentialsError {
    #[error("{message}")]
    Platform {
        message: String,
        detail: Option<String>,
        info: Box<PlatformErrorInfo>,
    },
    #[error("{message}")]
    Unstructured { message: String },
    #[error("{}", format_request_error(.0))]
    Request(#[source] anyhow::Error),
}

fn format_request_error(error: &anyhow::Error) -> Cow<'static, str> {
    match sanitized_request_error_category(error) {
        Some(category) => Cow::Owned(format!("Failed to fetch task git credentials ({category})")),
        None => Cow::Borrowed("Failed to fetch task git credentials"),
    }
}

fn sanitized_request_error_category(error: &anyhow::Error) -> Option<Cow<'static, str>> {
    // Check typed workload-token, GraphQL, and HTTP/transport errors first so a specific cause
    // wins over a generic outer context such as access-token acquisition.
    for cause in error.chain() {
        if let Some(err) = cause.downcast_ref::<IsolationPlatformError>() {
            return Some(Cow::Borrowed(match err {
                IsolationPlatformError::NoIsolationPlatformDetected => {
                    "no isolation platform detected"
                }
                IsolationPlatformError::GenericWorkloadTokenMissing => "workload token missing",
                IsolationPlatformError::CommandUnavailable { .. } => {
                    "workload token command unavailable"
                }
                IsolationPlatformError::CommandFailed { .. } => "workload token command failed",
                IsolationPlatformError::Other(_) => "workload token issuance failed",
            }));
        }
        if let Some(err) = cause.downcast_ref::<GraphQLError>() {
            return Some(match err {
                GraphQLError::StagingAccessBlocked => Cow::Borrowed("staging access blocked"),
                GraphQLError::IapChallengeBlocked => Cow::Borrowed("IAP challenge blocked"),
                GraphQLError::AnonymousSessionRejected => {
                    Cow::Borrowed("anonymous session rejected")
                }
                GraphQLError::HttpError { status, .. } => {
                    Cow::Owned(format!("HTTP {}", status.as_u16()))
                }
                GraphQLError::RequestError(err) => classify_reqwest_request_error(err),
                GraphQLError::ResponseError(err) => classify_reqwest_response_error(err),
            });
        }
        if let Some(err) = cause.downcast_ref::<HttpStatusError>() {
            return Some(Cow::Owned(format!("HTTP {}", err.status)));
        }
        if let Some(err) = cause.downcast_ref::<reqwest::Error>() {
            return Some(classify_reqwest_request_error(err));
        }
    }

    if is_auth_rejection(error) {
        return Some(Cow::Borrowed("authentication rejected"));
    }

    for cause in error.chain() {
        if cause.downcast_ref::<UserAuthenticationError>().is_some() {
            return Some(Cow::Borrowed("access token unavailable"));
        }
        let message = cause.to_string();
        if message == "Failed to get access token for GraphQL request"
            || message == "missing authentication credentials"
        {
            return Some(Cow::Borrowed("access token unavailable"));
        }
        if message.starts_with("missing response data for ") {
            return Some(Cow::Borrowed("GraphQL response missing data"));
        }
        if message == "Unknown taskGitCredentials response"
            || message == "Unknown restricted taskGitCredentials response"
        {
            return Some(Cow::Borrowed("unknown GraphQL response"));
        }
    }

    None
}

fn classify_reqwest_request_error(err: &reqwest::Error) -> Cow<'static, str> {
    if err.is_timeout() {
        return Cow::Borrowed("HTTP request timeout");
    }
    #[cfg(not(target_family = "wasm"))]
    if err.is_connect() {
        return Cow::Borrowed("HTTP connection error");
    }
    #[cfg(not(target_family = "wasm"))]
    if err.is_redirect() {
        return Cow::Borrowed("HTTP redirect error");
    }
    if err.is_builder() {
        return Cow::Borrowed("HTTP request build error");
    }
    if err.is_body() {
        return Cow::Borrowed("HTTP request body error");
    }
    if err.is_decode() {
        return Cow::Borrowed("HTTP response decode error");
    }
    if let Some(status) = err.status() {
        return Cow::Owned(format!("HTTP {}", status.as_u16()));
    }
    Cow::Borrowed("HTTP transport error")
}

fn classify_reqwest_response_error(err: &reqwest::Error) -> Cow<'static, str> {
    if err.is_timeout() {
        return Cow::Borrowed("HTTP response timeout");
    }
    if err.is_decode() {
        return Cow::Borrowed("HTTP response decode error");
    }
    if err.is_body() {
        return Cow::Borrowed("HTTP response body error");
    }
    Cow::Borrowed("HTTP response error")
}

impl TaskGitCredentialsError {
    pub fn from_user_facing(error: UserFacingError) -> Self {
        let UserFacingError {
            error,
            response_context,
        } = error;
        match error {
            UserFacingErrorInterface::PlatformError(error) => Self::Platform {
                message: error.message,
                detail: error.detail,
                info: Box::new(error.info.into()),
            },
            error => Self::Unstructured {
                message: get_user_facing_error_message(UserFacingError {
                    error,
                    response_context,
                }),
            },
        }
    }
}
/// Credentials for one managed Git host.
#[derive(Clone, serde::Deserialize)]
pub struct GitCredential {
    /// The provider's OAuth or installation access token.
    pub token: String,
    /// The provider-specific git username, when available.
    pub username: Option<String>,
    /// The provider account's email, when available.
    pub email: Option<String>,
    /// The managed git host, such as `"github.com"` or `"gitlab.com"`.
    pub host: String,
    /// When the server replaces the token, which stops this copy from working. `None` when the
    /// server does not replace the token on a schedule or does not report the time.
    pub refresh_after: Option<DateTime<Utc>>,
}

impl std::fmt::Debug for GitCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GitCredential")
            .field("host", &self.host)
            .field("username_present", &self.username.is_some())
            .field("email_present", &self.email.is_some())
            .field("token_present", &!self.token.is_empty())
            .field("refresh_after", &self.refresh_after)
            .finish()
    }
}

/// One credential-retrieval cycle's outcome.
#[derive(Clone, Default)]
pub struct TaskGitCredentialsResponse {
    pub credentials: Vec<GitCredential>,
    pub failed_hosts: Vec<String>,
}
