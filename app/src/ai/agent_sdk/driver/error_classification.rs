use warp_graphql::ai::{AgentTaskState, PlatformErrorCode};
use warp_graphql::platform_error::{PlatformErrorInfo, PlatformErrorMessageFormat};

use super::AgentDriverError;
use super::terminal::ShareSessionError;
use crate::ai::blocklist::local_agent_task_sync_model::classify_renderable_error;
use crate::server::server_api::ai::{TaskGitCredentialsError, TaskStatusUpdate};

/// Classify an `AgentDriverError` into a task state and a `TaskStatusUpdate`
/// suitable for reporting via `update_agent_task`.
pub fn classify_driver_error(error: &AgentDriverError) -> (AgentTaskState, TaskStatusUpdate) {
    match error {
        // --- Warp-side errors (task → ERROR) ---
        AgentDriverError::TerminalUnavailable | AgentDriverError::InvalidRuntimeState => (
            AgentTaskState::Error,
            TaskStatusUpdate::with_error_code(
                "An internal error occurred. Please try running your task again. If the issue persists, contact support.",
                PlatformErrorCode::InternalError,
            ),
        ),
        AgentDriverError::BootstrapFailed { error } => (
            AgentTaskState::Error,
            TaskStatusUpdate::with_error_code(
                format!("Terminal session failed to start: {error}"),
                PlatformErrorCode::InternalError,
            ),
        ),
        AgentDriverError::ShareSessionFailed { error: share_err } => {
            let message = match share_err {
                ShareSessionError::Internal(_) => {
                    "Failed to share agent session due to an internal error. Please try running your task again.".to_string()
                }
                ShareSessionError::Failed(reason) => {
                    // The reason string comes from the session-sharing layer and is aimed at
                    // interactive users (e.g. "try sharing again"). Provide a cloud-agent-
                    // appropriate message instead of wrapping it, which would produce
                    // repetitive "try again" text.
                    format!("Failed to share agent session: {reason}")
                }
                ShareSessionError::Disabled => {
                    "Session sharing is not enabled for your account. This is likely because \
                     an administrator has disabled session sharing for your team. Please \
                     verify that session sharing is enabled in your team settings, or try \
                     running without the --share flag."
                    .to_string()
                }
                ShareSessionError::Timeout => {
                    "Failed to share agent session: timed out waiting for the session sharing \
                     server to respond. Please check your network connection and try again."
                    .to_string()
                }
                ShareSessionError::Interrupted => {
                    "Session sharing was interrupted before it could complete. Please try running your task again.".to_string()
                }
            };
            (
                AgentTaskState::Error,
                TaskStatusUpdate::with_error_code(
                    message,
                    match share_err {
                        ShareSessionError::Disabled => PlatformErrorCode::FeatureNotAvailable,
                        _ => PlatformErrorCode::InternalError,
                    },
                ),
            )
        }
        AgentDriverError::WarpDriveSyncFailed => (
            AgentTaskState::Error,
            TaskStatusUpdate::with_error_code(
                "Warp Drive failed to sync. Please check your network connection and try again.",
                PlatformErrorCode::InternalError,
            ),
        ),
        AgentDriverError::NotLoggedIn => {
            let bin = warp_cli::binary_name().unwrap_or_else(|| "warp".to_string());
            (
                AgentTaskState::Error,
                TaskStatusUpdate::with_error_code(
                    format!(
                        "Authentication required. Log in via '{bin} login', provide an API key via '--api-key', or set the WARP_API_KEY environment variable."
                    ),
                    PlatformErrorCode::AuthenticationRequired,
                ),
            )
        }
        AgentDriverError::CloudProviderSetupFailed(err) => (
            AgentTaskState::Error,
            TaskStatusUpdate::with_error_code(
                format!("Error configuring cloud access: {err:#}"),
                PlatformErrorCode::InternalError,
            ),
        ),

        // --- User-side errors (task → FAILED) ---
        AgentDriverError::MCPServerNotFound(uuid) => (
            AgentTaskState::Failed,
            TaskStatusUpdate::with_error_code(
                format!(
                    "MCP server {uuid} was not found. Verify the server exists in your Warp Drive and the UUID is correct."
                ),
                PlatformErrorCode::EnvironmentSetupFailed,
            ),
        ),
        AgentDriverError::ManagedMcpResolutionFailed { uid, message } => (
            AgentTaskState::Failed,
            TaskStatusUpdate::with_error_code(
                format!("Managed MCP server {uid} could not be resolved: {message}"),
                PlatformErrorCode::EnvironmentSetupFailed,
            ),
        ),
        AgentDriverError::MCPStartupFailed { details } => {
            let server_lines = details
                .iter()
                .map(|detail| format!("- {detail}"))
                .collect::<Vec<_>>()
                .join("\n");
            (
                AgentTaskState::Failed,
                TaskStatusUpdate::with_error_code(
                    format!(
                        "One or more MCP servers failed to start:\n\n{server_lines}\n\nCheck that each server's configuration is valid and that it is reachable from the agent's environment."
                    ),
                    PlatformErrorCode::EnvironmentSetupFailed,
                ),
            )
        }
        AgentDriverError::HookSourcesUnavailable { details } => {
            let source_lines = details
                .iter()
                .map(|detail| format!("- {detail}"))
                .collect::<Vec<_>>()
                .join("\n");
            (
                AgentTaskState::Failed,
                TaskStatusUpdate::with_error_code(
                    format!(
                        "One or more agent hook sources marked strict could not be loaded:\n\n{source_lines}\n\nCheck that each hook directory is in a repository attached to the factory, or exists on the machine running the agent, and holds a valid hooks.json."
                    ),
                    PlatformErrorCode::EnvironmentSetupFailed,
                ),
            )
        }
        AgentDriverError::HooksRequireOzHarness { harness } => (
            AgentTaskState::Failed,
            TaskStatusUpdate::with_error_code(
                format!(
                    "This run's agent has hooks, but its harness ({harness}) does not run Warp agent hooks. Use the Oz harness or remove the hooks."
                ),
                PlatformErrorCode::EnvironmentSetupFailed,
            ),
        ),
        AgentDriverError::HooksUnsupportedByThisBuild => (
            AgentTaskState::Error,
            TaskStatusUpdate::with_error_code(
                "This run has hooks, but this build of Warp cannot run hooks. The run was stopped so that its hooks are not skipped.",
                PlatformErrorCode::InternalError,
            ),
        ),
        AgentDriverError::MCPJsonParseError(msg) => (
            AgentTaskState::Failed,
            TaskStatusUpdate::with_error_code(
                format!("Failed to parse MCP server JSON configuration: {msg}"),
                PlatformErrorCode::EnvironmentSetupFailed,
            ),
        ),
        AgentDriverError::MCPMissingVariables => (
            AgentTaskState::Failed,
            TaskStatusUpdate::with_error_code(
                "MCP server configuration is missing required variables. Provide all required environment variables or template values.",
                PlatformErrorCode::EnvironmentSetupFailed,
            ),
        ),
        AgentDriverError::MCPUnresolvedSecrets {
            server_name,
            secret_names,
        } => (
            AgentTaskState::Failed,
            TaskStatusUpdate::with_error_code(
                format!(
                    "MCP server '{server_name}' references secret(s) that are not available to this run: {}. Check that each secret exists and is attached to this agent or run.",
                    secret_names.join(", ")
                ),
                PlatformErrorCode::EnvironmentSetupFailed,
            ),
        ),
        AgentDriverError::ProfileError(name) => (
            AgentTaskState::Failed,
            TaskStatusUpdate::with_error_code(
                format!(
                    "Agent profile \"{name}\" not found. Check the profile ID and ensure it exists in your team's Warp Drive."
                ),
                PlatformErrorCode::ResourceNotFound,
            ),
        ),
        AgentDriverError::AIWorkflowNotFound(id) => (
            AgentTaskState::Failed,
            TaskStatusUpdate::with_error_code(
                format!(
                    "Saved prompt not found for ID {id}. Verify the prompt exists in your Warp Drive."
                ),
                PlatformErrorCode::ResourceNotFound,
            ),
        ),
        AgentDriverError::EnvironmentNotFound(id) => (
            AgentTaskState::Failed,
            TaskStatusUpdate::with_error_code(
                format!(
                    "Environment '{id}' not found. Verify the environment ID and ensure it exists in your team settings."
                ),
                PlatformErrorCode::ResourceNotFound,
            ),
        ),
        AgentDriverError::EnvironmentSetupFailed(msg) => (
            AgentTaskState::Failed,
            TaskStatusUpdate::with_error_code(
                format!(
                    "Environment setup failed: {msg}. Check your repository URLs and setup commands."
                ),
                PlatformErrorCode::EnvironmentSetupFailed,
            ),
        ),
        AgentDriverError::SetupCommandFailed {
            command, output, ..
        }
        | AgentDriverError::AssignmentCommandFailed {
            command, output, ..
        } => (
            AgentTaskState::Failed,
            setup_command_status_update(error, command, output.as_deref()),
        ),
        AgentDriverError::SetupCommandTimedOut { .. }
        | AgentDriverError::AssignmentCommandTimedOut { .. } => (
            AgentTaskState::Failed,
            TaskStatusUpdate::with_error_code(
                error.to_string(),
                PlatformErrorCode::EnvironmentSetupFailed,
            ),
        ),
        AgentDriverError::SetupCommandExitedShell { command, output }
        | AgentDriverError::AssignmentCommandExitedShell { command, output } => (
            AgentTaskState::Failed,
            shell_exited_status_update(error, command, output.as_deref()),
        ),
        AgentDriverError::InvalidWorkingDirectory { path, .. } => (
            AgentTaskState::Failed,
            TaskStatusUpdate::with_error_code(
                format!(
                    "Working directory '{}' does not exist or is not a directory. Verify the path in your environment configuration.",
                    path.display()
                ),
                PlatformErrorCode::EnvironmentSetupFailed,
            ),
        ),

        // --- Conversation errors ---
        // Delegate to classify_renderable_error for proper ERROR vs FAILED
        // distinction and PlatformErrorCode. This is a belt-and-suspenders
        // fallback — LocalAgentTaskSyncModel handles most conversation errors,
        // but the driver catches them too if the conversation ends with an error.
        AgentDriverError::ConversationError { error } => {
            let (state, update) = classify_renderable_error(error);
            (
                state,
                update.unwrap_or_else(|| {
                    TaskStatusUpdate::with_error_code(
                        error.to_string(),
                        PlatformErrorCode::InternalError,
                    )
                }),
            )
        }

        // --- Cancellation / Blocked (no error code) ---
        AgentDriverError::ConversationCancelled { .. } => (
            AgentTaskState::Cancelled,
            TaskStatusUpdate::message("Task cancelled."),
        ),
        AgentDriverError::ConversationBlocked { blocked_action } => (
            AgentTaskState::Blocked,
            TaskStatusUpdate::message(format!(
                "The agent got stuck waiting for user confirmation on the action: {blocked_action}"
            )),
        ),

        // --- Setup errors ---
        AgentDriverError::TeamMetadataRefreshFailed(err) => (
            AgentTaskState::Error,
            TaskStatusUpdate::with_error_code(
                format!("Failed to refresh team metadata: {err:#}"),
                PlatformErrorCode::InternalError,
            ),
        ),
        AgentDriverError::SkillResolutionFailed(msg) => (
            AgentTaskState::Failed,
            TaskStatusUpdate::with_error_code(
                format!("Skill resolution failed: {msg}"),
                PlatformErrorCode::ResourceNotFound,
            ),
        ),
        AgentDriverError::GitCredentialsFetchFailed(error) => classify_git_credentials_error(error),
        AgentDriverError::ConfigBuildFailed(err) => (
            AgentTaskState::Failed,
            TaskStatusUpdate::with_error_code(
                format!("Failed to build agent configuration: {err}"),
                PlatformErrorCode::EnvironmentSetupFailed,
            ),
        ),
        AgentDriverError::PromptResolutionFailed(err) => (
            AgentTaskState::Error,
            TaskStatusUpdate::with_error_code(
                format!("Failed to resolve prompt for the run: {err}"),
                PlatformErrorCode::InternalError,
            ),
        ),
        AgentDriverError::SecretsFetchFailed(err) => (
            AgentTaskState::Error,
            TaskStatusUpdate::with_error_code(
                format!("Failed to fetch task secrets: {err}"),
                PlatformErrorCode::InternalError,
            ),
        ),
        AgentDriverError::TaskMetadataFetchFailed(err) => (
            AgentTaskState::Error,
            TaskStatusUpdate::with_error_code(
                format!("Failed to fetch task metadata: {err}"),
                PlatformErrorCode::InternalError,
            ),
        ),
        AgentDriverError::AwsBedrockCredentialsFailed(msg) => (
            AgentTaskState::Failed,
            TaskStatusUpdate::with_error_code(
                format!("Failed to initialize AWS Bedrock credentials: {msg}"),
                PlatformErrorCode::EnvironmentSetupFailed,
            ),
        ),
        AgentDriverError::ConversationLoadFailed(msg) => (
            AgentTaskState::Error,
            TaskStatusUpdate::with_error_code(
                format!("Failed to load conversation: {msg}"),
                PlatformErrorCode::InternalError,
            ),
        ),
        AgentDriverError::ConversationHarnessMismatch {
            conversation_id,
            expected,
            got,
        } => (
            AgentTaskState::Failed,
            TaskStatusUpdate::with_error_code(
                format!(
                    "Conversation {conversation_id} was produced by the {expected} harness, but --harness {got} was requested. \
                     Re-run with --harness {expected} (or omit --harness) to continue this conversation."
                ),
                PlatformErrorCode::EnvironmentSetupFailed,
            ),
        ),
        AgentDriverError::TaskHarnessMismatch {
            task_id,
            expected,
            got,
        } => (
            AgentTaskState::Failed,
            TaskStatusUpdate::with_error_code(
                format!(
                    "Task {task_id} was created with the {expected} harness, but --harness {got} was requested. \
                     Re-run with --harness {expected} (or omit --harness) to continue this task."
                ),
                PlatformErrorCode::EnvironmentSetupFailed,
            ),
        ),
        AgentDriverError::ConversationResumeStateMissing {
            harness,
            conversation_id,
        } => (
            AgentTaskState::Failed,
            TaskStatusUpdate::with_error_code(
                format!(
                    "Conversation {conversation_id} has no stored transcript for the {harness} harness. \
                     The prior run may have crashed before saving any state."
                ),
                PlatformErrorCode::ResourceNotFound,
            ),
        ),
        AgentDriverError::HarnessCommandFailed { exit_code, output } => {
            let mut platform_error =
                PlatformErrorInfo::new(PlatformErrorCode::InternalError, false);
            platform_error.detail.clone_from(output);
            (
                AgentTaskState::Failed,
                TaskStatusUpdate {
                    message: format!("Harness command exited with code {exit_code}"),
                    error_code: Some(PlatformErrorCode::InternalError),
                    platform_error: Some(Box::new(platform_error)),
                },
            )
        }
        AgentDriverError::HarnessConversationSaveFailed { harness, detail } => {
            let mut platform_error =
                PlatformErrorInfo::new(PlatformErrorCode::InternalError, false);
            platform_error.detail = Some(detail.clone());
            (
                AgentTaskState::Failed,
                TaskStatusUpdate {
                    message: format!(
                        "The '{harness}' agent finished its work successfully, but its conversation \
                         could not be saved. Follow-ups may be unavailable. Details: {detail}"
                    ),
                    error_code: Some(PlatformErrorCode::InternalError),
                    platform_error: Some(Box::new(platform_error)),
                },
            )
        }
        AgentDriverError::HarnessSetupFailed {
            harness,
            stage,
            reason,
        } => {
            let mut update = TaskStatusUpdate::with_error_code(
                format!("Harness '{harness}' setup failed: {reason}"),
                PlatformErrorCode::EnvironmentSetupFailed,
            );
            if let Some(stage) = stage {
                let info = update.platform_error.as_mut().expect("platform error");
                info.metadata
                    .insert("harness_stage".to_owned(), stage.as_str().to_owned());
                info.metrics_category = Some(format!("acp_{}_failed", stage.as_str()));
            }
            (AgentTaskState::Failed, update)
        }
        AgentDriverError::HarnessConfigSetupFailed { harness, error } => (
            AgentTaskState::Failed,
            TaskStatusUpdate::with_error_code(
                format!("Harness '{harness}' config setup failed: {error}"),
                PlatformErrorCode::EnvironmentSetupFailed,
            ),
        ),
        AgentDriverError::HarnessAuthCheckFailed { harness, detail } => {
            let detail_separator = match detail.chars().last() {
                Some('.' | '!' | '?') => " ",
                _ => ". ",
            };
            let message = format!(
                "Harness '{harness}' authentication check failed: {detail}{detail_separator}\
                 Verify that the authentication secret configured for this harness is correct."
            );
            let mut update = TaskStatusUpdate::with_error_code(
                message,
                PlatformErrorCode::AuthenticationRequired,
            );
            update
                .platform_error
                .as_mut()
                .expect("platform error")
                .metrics_category = Some("acp_auth_failed".to_owned());
            (AgentTaskState::Failed, update)
        }
        AgentDriverError::HarnessRuntimeFailureDetected {
            harness,
            pattern,
            excerpt,
        } => {
            let message = format!(
                "Harness '{harness}' could not make a successful API request. \
                 Matched failure pattern '{pattern}' in harness output: \"{excerpt}\". \
                 This usually means the API key is invalid, out of credits, or the \
                 account is misconfigured."
            );
            (
                AgentTaskState::Failed,
                TaskStatusUpdate::with_error_code(
                    message,
                    PlatformErrorCode::AuthenticationRequired,
                ),
            )
        }

        AgentDriverError::AcpTurnTimedOut { .. } => (
            AgentTaskState::Error,
            TaskStatusUpdate::with_error_code(
                error.to_string(),
                PlatformErrorCode::AgentStreamFailure,
            ),
        ),

        // The harness didn't respond to any graceful exit attempt and had to
        // be forcibly killed. This is a Warp/CLI interaction gap rather than
        // something the user misconfigured, but the run's own outcome was
        // already decided before shutdown, so classify like other harness
        // command-failure variants (FAILED) rather than an internal ERROR.
        AgentDriverError::HarnessExitTimedOut { harness } => (
            AgentTaskState::Failed,
            TaskStatusUpdate::with_error_code(
                format!("Harness '{harness}' did not exit gracefully and was forcibly terminated."),
                PlatformErrorCode::InternalError,
            ),
        ),

        // The sandbox deadline is either a fixed limit (free plan) the user can
        // remove by upgrading, or a configurable limit (paid plan) they can adjust.
        // Either way, it's a task outcome: the user's work didn't fit in the allowed
        // time, so report as FAILED with no error code.
        AgentDriverError::SandboxDeadlineReached { .. } => (
            AgentTaskState::Failed,
            TaskStatusUpdate::message(error.to_string()),
        ),
    }
}

pub(super) fn setup_command_status_update(
    error: &AgentDriverError,
    command: &str,
    output: Option<&str>,
) -> TaskStatusUpdate {
    let (kind, guidance) = match error {
        AgentDriverError::AssignmentCommandFailed { .. } => {
            ("assignment", "Check your assignment commands.")
        }
        _ => ("setup", "Check your repository URLs and setup commands."),
    };
    let plain_text = format!("{error}. {guidance}");
    let mut update = TaskStatusUpdate::with_error_code(
        plain_text.clone(),
        PlatformErrorCode::EnvironmentSetupFailed,
    );

    if let Some(output) = output {
        // Indentation keeps arbitrary backticks in the output from closing a fenced code block.
        let markdown = format!(
            "Failed to run {kind} command {}:\n\n    {}\n\n{guidance}",
            markdown_code_span(command),
            output.replace('\n', "\n    "),
        );
        let info = update.platform_error.as_mut().expect("platform error");
        info.user_facing_messages
            .insert(PlatformErrorMessageFormat::PlainText, plain_text);
        info.user_facing_messages
            .insert(PlatformErrorMessageFormat::Markdown, markdown);
    }
    update
}

pub(super) fn shell_exited_status_update(
    error: &AgentDriverError,
    command: &str,
    output: Option<&str>,
) -> TaskStatusUpdate {
    let (kind, check_guidance) = match error {
        AgentDriverError::AssignmentCommandExitedShell { .. } => {
            ("assignment", "Check your assignment commands.")
        }
        _ => ("setup", "Check the setup commands for this environment."),
    };
    let plain_text = error.to_string();
    let mut update = TaskStatusUpdate::with_error_code(
        plain_text.clone(),
        PlatformErrorCode::EnvironmentSetupFailed,
    );

    if let Some(output) = output.filter(|output| !output.is_empty()) {
        // Indentation keeps arbitrary backticks in the output from closing a fenced code block.
        let markdown = format!(
            "The shell exited during {kind} command {}, so the run could not continue.\n\n    {}\n\nCommands that run `exit` or fail under `set -e` terminate the persistent setup shell; run fallible steps in a subshell or check why the command exited. {check_guidance}",
            markdown_code_span(command),
            output.replace('\n', "\n    "),
        );
        let info = update.platform_error.as_mut().expect("platform error");
        info.user_facing_messages
            .insert(PlatformErrorMessageFormat::PlainText, plain_text);
        info.user_facing_messages
            .insert(PlatformErrorMessageFormat::Markdown, markdown);
    }
    update
}

fn markdown_code_span(text: &str) -> String {
    let longest_run = text
        .split(|character| character != '`')
        .map(str::len)
        .max()
        .unwrap_or(0);
    let fence = "`".repeat(longest_run + 1);
    let text = text.replace("\r\n", " ").replace(&['\r', '\n'][..], " ");
    let padding = if text.starts_with('`') || text.ends_with('`') {
        " "
    } else {
        ""
    };
    format!("{fence}{padding}{text}{padding}{fence}")
}

/// Map a `PlatformErrorCode` to the `AgentTaskState` it implies. Not specific
/// to any one error source: callers translate their own error into a
/// `PlatformErrorCode` first, then share this mapping.
fn task_state_for_platform_error_code(code: PlatformErrorCode) -> AgentTaskState {
    match code {
        PlatformErrorCode::AgentStreamFailure
        | PlatformErrorCode::AgentStreamNetworkError
        | PlatformErrorCode::AuthenticationRequired
        | PlatformErrorCode::InternalError
        | PlatformErrorCode::ResourceUnavailable => AgentTaskState::Error,
        PlatformErrorCode::BudgetExceeded
        | PlatformErrorCode::ContentPolicyViolation
        | PlatformErrorCode::EnvironmentSetupFailed
        | PlatformErrorCode::ExternalAuthenticationRequired
        | PlatformErrorCode::FeatureNotAvailable
        | PlatformErrorCode::InsufficientCredits
        | PlatformErrorCode::IntegrationDisabled
        | PlatformErrorCode::IntegrationNotConfigured
        | PlatformErrorCode::InvalidRequest
        | PlatformErrorCode::NotAuthorized
        | PlatformErrorCode::ResourceNotFound
        | PlatformErrorCode::OperationNotSupported => AgentTaskState::Failed,
    }
}

/// Classify a `TaskGitCredentialsError` into a task state and a `TaskStatusUpdate`.
fn classify_git_credentials_error(
    error: &TaskGitCredentialsError,
) -> (AgentTaskState, TaskStatusUpdate) {
    match error {
        TaskGitCredentialsError::Platform {
            message,
            detail,
            info,
        } => {
            let message = match detail {
                Some(detail) if !detail.is_empty() => format!("{message} ({detail})"),
                _ => message.clone(),
            };
            (
                task_state_for_platform_error_code(info.code),
                TaskStatusUpdate {
                    message,
                    error_code: Some(info.code),
                    platform_error: Some(info.clone()),
                },
            )
        }
        TaskGitCredentialsError::Unstructured { message } => (
            AgentTaskState::Failed,
            TaskStatusUpdate {
                message: message.clone(),
                error_code: Some(PlatformErrorCode::InvalidRequest),
                platform_error: Some(Box::new(PlatformErrorInfo::new(
                    PlatformErrorCode::InvalidRequest,
                    false,
                ))),
            },
        ),
        TaskGitCredentialsError::Request(_) => (
            AgentTaskState::Error,
            TaskStatusUpdate {
                message: error.to_string(),
                error_code: Some(PlatformErrorCode::InternalError),
                platform_error: Some(Box::new(PlatformErrorInfo::new(
                    PlatformErrorCode::InternalError,
                    true,
                ))),
            },
        ),
    }
}

#[cfg(test)]
#[path = "error_classification_tests.rs"]
mod tests;
