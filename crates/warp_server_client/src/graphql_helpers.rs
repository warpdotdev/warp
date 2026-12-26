use std::borrow::Cow;

use anyhow::{Result, anyhow};
use http::StatusCode;
use instant::Duration;
use warp_errors::report_error;
use warp_graphql::client::{GraphQLError, Operation, RequestOptions};
use warpui_core::r#async::BoxFuture;

use crate::auth::AuthEvent;
use crate::base_client::{
    AmbientHeaderPolicy, BaseClient, PREWARMED_SANDBOX_ID_HEADER,
    PREWARMED_SANDBOX_WORKLOAD_TOKEN_HEADER, TEAM_UID_HEADER,
};

/// The message of the plain error a request fails with when the server rejects the client's
/// credentials (401, 403, or a disabled account) and the client may not refresh them. Callers
/// that classify failures match on it, since no [`GraphQLError`] is left in the chain.
pub const AUTH_REJECTED_MESSAGE: &str = "server rejected authentication credentials";

/// Whether `error` is the server rejecting the credentials a request was sent with: the plain
/// [`AUTH_REJECTED_MESSAGE`] error, or the 401 or 403 itself when the client may refresh them.
pub fn is_auth_rejection(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause.to_string() == AUTH_REJECTED_MESSAGE
            || matches!(
                cause.downcast_ref::<GraphQLError>(),
                Some(GraphQLError::AnonymousSessionRejected | GraphQLError::SsoRequired { .. })
            )
            || matches!(
                cause.downcast_ref::<GraphQLError>(),
                Some(GraphQLError::HttpError { status, .. }) if is_auth_rejection_status(*status)
            )
    })
}

fn is_auth_rejection_status(status: StatusCode) -> bool {
    matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN)
}

/// Sends a GraphQL operation through a base client supplied by the application.
///
/// This function is deliberately generic so concrete endpoint operation
/// instantiations occur in server client crates rather than in the app crate.
pub fn send_graphql_request<'a, QF: 'a, O>(
    base_client: &'a BaseClient,
    operation: O,
    timeout: Option<Duration>,
) -> BoxFuture<'a, Result<QF>>
where
    O: Operation<QF> + Send + 'a,
{
    Box::pin(async move {
        let options = base_client.graphql_request_options(timeout).await?;
        send_graphql_request_with_options(base_client, operation, options).await
    })
}

pub fn send_team_scoped_graphql_request<'a, QF: 'a, O>(
    base_client: &'a BaseClient,
    operation: O,
    timeout: Option<Duration>,
    team_uid: String,
) -> BoxFuture<'a, Result<QF>>
where
    O: Operation<QF> + Send + 'a,
{
    Box::pin(async move {
        let mut options = base_client.graphql_request_options(timeout).await?;
        options
            .headers
            .insert(TEAM_UID_HEADER.to_string(), team_uid);
        send_graphql_request_with_options(base_client, operation, options).await
    })
}

/// Scopes one authenticated operation to a run without changing the client's ambient identity.
pub fn send_task_scoped_graphql_request<'a, QF: 'a, O>(
    base_client: &'a BaseClient,
    operation: O,
    timeout: Option<Duration>,
    task_id: String,
) -> BoxFuture<'a, Result<QF>>
where
    O: Operation<QF> + Send + 'a,
{
    Box::pin(async move {
        anyhow::ensure!(!task_id.trim().is_empty(), "Task ID is required");
        let mut options = base_client.graphql_request_options(timeout).await?;
        anyhow::ensure!(
            !options.headers.contains_key(PREWARMED_SANDBOX_ID_HEADER)
                && !options
                    .headers
                    .contains_key(PREWARMED_SANDBOX_WORKLOAD_TOKEN_HEADER),
            "A standby request cannot be scoped to a run"
        );
        options.headers.extend(
            base_client
                .ambient_headers(AmbientHeaderPolicy::for_task(task_id))
                .await?,
        );
        send_graphql_request_with_options(base_client, operation, options).await
    })
}

pub(crate) async fn send_graphql_request_with_options<QF, O>(
    base_client: &BaseClient,
    operation: O,
    options: RequestOptions,
) -> Result<QF>
where
    O: Operation<QF> + Send,
{
    let operation_name = operation.operation_name().map(Cow::into_owned);
    let response = match operation
        .send_request(base_client.owned_http_client(), options)
        .await
    {
        Ok(response) => response,
        Err(GraphQLError::StagingAccessBlocked) => {
            let _ = base_client.send_auth_event(AuthEvent::StagingAccessBlocked);
            anyhow::bail!(GraphQLError::StagingAccessBlocked);
        }
        Err(GraphQLError::IapChallengeBlocked) => {
            let _ = base_client.send_auth_event(AuthEvent::IapChallengeReceived);
            anyhow::bail!(GraphQLError::IapChallengeBlocked);
        }
        Err(GraphQLError::AnonymousSessionRejected) => {
            if !base_client.is_auth_refresh_allowed() {
                anyhow::bail!(AUTH_REJECTED_MESSAGE);
            }
            let _ = base_client.send_auth_event(AuthEvent::NeedsReauth);
            anyhow::bail!(GraphQLError::AnonymousSessionRejected);
        }
        Err(GraphQLError::SsoRequired { organization_id }) => {
            if !base_client.is_auth_refresh_allowed() {
                anyhow::bail!(AUTH_REJECTED_MESSAGE);
            }
            let _ = base_client.send_auth_event(AuthEvent::SsoRequired {
                organization_id: organization_id.clone(),
            });
            anyhow::bail!(GraphQLError::SsoRequired { organization_id });
        }
        Err(err) => {
            let auth_rejected = match &err {
                GraphQLError::HttpError { status, .. } => is_auth_rejection_status(*status),
                GraphQLError::AnonymousSessionRejected | GraphQLError::SsoRequired { .. } => true,
                GraphQLError::RequestError(_)
                | GraphQLError::StagingAccessBlocked
                | GraphQLError::IapChallengeBlocked
                | GraphQLError::ResponseError(_) => false,
            };
            if !base_client.is_auth_refresh_allowed() && auth_rejected {
                anyhow::bail!(AUTH_REJECTED_MESSAGE);
            }
            anyhow::bail!(err);
        }
    };

    if let Some(errors) = response.errors.as_ref() {
        warp_core::safe_error!(
            safe: ("graphql response for {:?} had errors", operation_name),
            full: ("graphql response for {:?} had errors {:?}", operation_name, errors)
        );
        // The "User not in context: Not found" response indicates that warp-server
        // could not resolve the required user because the user's account was disabled
        // or deleted.
        if errors
            .iter()
            .any(|error| error.message.contains("User not in context: Not found"))
        {
            if base_client.is_auth_refresh_allowed() {
                report_error!("GraphQL request failed due to unauthenticated user");
                let _ = base_client.send_auth_event(AuthEvent::UserAccountDisabled);
            } else {
                anyhow::bail!(AUTH_REJECTED_MESSAGE);
            }
        }
    }

    response.data.ok_or_else(|| {
        let operation_label = operation_name
            .as_deref()
            .unwrap_or("unknown GraphQL operation");
        let error_messages = response
            .errors
            .as_ref()
            .map(|errors| {
                errors
                    .iter()
                    .filter_map(|error| {
                        let message = error.message.trim();
                        (!message.is_empty()).then(|| message.to_string())
                    })
                    .collect::<Vec<_>>()
                    .join("; ")
            })
            .filter(|messages| !messages.is_empty());
        match error_messages {
            Some(messages) => {
                anyhow!("missing response data for {operation_label}: {messages}")
            }
            None => anyhow!("missing response data for {operation_label}"),
        }
    })
}

#[cfg(test)]
#[path = "graphql_helpers_tests.rs"]
mod tests;
