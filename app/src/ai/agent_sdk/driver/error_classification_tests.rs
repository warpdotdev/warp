use std::collections::BTreeMap;
use std::time::Duration;

use warp_cli::agent::Harness;
use warp_graphql::ai::{AgentTaskState, PlatformErrorCode};
use warp_graphql::platform_error::{PlatformErrorInfo, PlatformErrorMessageFormat};

use super::{classify_driver_error, markdown_code_span};
use crate::ai::agent::{RenderableAIError, TransientNetworkErrorKind};
use crate::ai::agent_sdk::driver::environment::{PrepareEnvironmentError, SetupCommandPhase};
use crate::ai::agent_sdk::driver::environment_checkout_protocol::{
    CloneFailureCredentialIdentity, CloneFailureIdentityDiagnostics,
};
use crate::ai::agent_sdk::driver::terminal::{BootstrapError, ShareSessionError};
use crate::ai::agent_sdk::driver::{AgentDriverError, HarnessSetupStage};
use crate::server::server_api::ai::TaskGitCredentialsError;

fn assert_state_and_code(
    error: AgentDriverError,
    expected_state: AgentTaskState,
    expected_code: Option<PlatformErrorCode>,
) {
    let (state, update) = classify_driver_error(&error);
    assert_eq!(state, expected_state, "unexpected state for {error}");
    assert_eq!(
        update.error_code, expected_code,
        "unexpected error_code for {error}"
    );
}

#[test]
fn assignment_failure_status_names_assignment_commands() {
    let error = AgentDriverError::from(PrepareEnvironmentError::AssignmentCommand {
        command: "./configure".into(),
        output: Some("permission denied".into()),
    });
    let (state, update) = classify_driver_error(&error);
    assert_eq!(state, AgentTaskState::Failed);
    assert_eq!(
        update.error_code,
        Some(PlatformErrorCode::EnvironmentSetupFailed)
    );
    assert!(update.message.contains("Failed to run assignment command"));
    let messages = &update.platform_error.unwrap().user_facing_messages;
    assert_eq!(
        messages[&PlatformErrorMessageFormat::Markdown],
        "Failed to run assignment command `./configure`:\n\n    permission denied\n\nCheck your assignment commands."
    );
    assert_eq!(
        crate::ai::agent_sdk::driver::setup_failure_status_update(&error).message,
        update.message
    );
}

#[test]
fn assignment_timeout_and_shell_exit_are_configuration_failures() {
    assert_state_and_code(
        AgentDriverError::from(PrepareEnvironmentError::AssignmentCommandTimedOut {
            command_index: 1,
            command: "./configure".into(),
            phase: SetupCommandPhase::Execute,
            timeout_seconds: 1800,
        }),
        AgentTaskState::Failed,
        Some(PlatformErrorCode::EnvironmentSetupFailed),
    );
    assert_state_and_code(
        AgentDriverError::from(PrepareEnvironmentError::AssignmentCommandExitedShell {
            command: "./configure".into(),
            output: None,
        }),
        AgentTaskState::Failed,
        Some(PlatformErrorCode::EnvironmentSetupFailed),
    );
}

#[test]
fn setup_timeout_reports_failed_with_command_and_duration() {
    for (phase, timeout_seconds) in [
        (SetupCommandPhase::Execute, 1800),
        (SetupCommandPhase::ResetWorkingDirectory, 30),
    ] {
        let error = AgentDriverError::from(PrepareEnvironmentError::SetupCommandTimedOut {
            command_index: 2,
            command: "./setup.sh".to_string(),
            phase,
            timeout_seconds,
        });
        assert!(matches!(
            &error,
            AgentDriverError::SetupCommandTimedOut { .. }
        ));
        let (state, update) = classify_driver_error(&error);
        assert_eq!(state, AgentTaskState::Failed);
        assert_eq!(
            update.error_code,
            Some(PlatformErrorCode::EnvironmentSetupFailed)
        );
        assert!(update.message.contains("Setup command #2"));
        assert!(update.message.contains("./setup.sh"));
        assert!(update.message.contains(&format!("{timeout_seconds}s")));
    }
}

#[test]
fn retryable_dependency_credentials_failure_is_error_with_structured_metadata() {
    let info = PlatformErrorInfo {
        error_message: Some("GitHub is temporarily unavailable.".to_string()),
        code: PlatformErrorCode::ResourceUnavailable,
        http_status: Some(503),
        user_facing_messages: BTreeMap::from([
            (
                PlatformErrorMessageFormat::PlainText,
                "GitHub is temporarily unavailable.".to_string(),
            ),
            (
                PlatformErrorMessageFormat::Markdown,
                "**GitHub** is temporarily unavailable.".to_string(),
            ),
        ]),
        detail: Some("Repository access could not be resolved.".to_string()),
        retryable: true,
        is_user_error: Some(false),
        metadata: BTreeMap::from([
            ("provider".to_string(), "github".to_string()),
            ("resource".to_string(), "installation".to_string()),
        ]),
        debug: Some("request-id=dogfood-only".to_string()),
        metrics_category: Some("dependency_unavailable".to_string()),
        trace_id: Some("0123456789abcdef".to_string()),
    };
    let (state, update) = classify_driver_error(&AgentDriverError::GitCredentialsFetchFailed(
        TaskGitCredentialsError::Platform {
            message: "External dependency is unavailable.".to_string(),
            detail: Some("Repository access could not be resolved.".to_string()),
            info: Box::new(info.clone()),
        },
    ));

    assert_eq!(state, AgentTaskState::Error);
    assert_eq!(
        update.error_code,
        Some(PlatformErrorCode::ResourceUnavailable)
    );
    let platform_error = update.platform_error.expect("structured platform error");
    assert_eq!(*platform_error, info);
    assert!(
        update
            .message
            .contains("Repository access could not be resolved")
    );
}

#[test]
fn user_credentials_failure_remains_failed() {
    let (state, update) = classify_driver_error(&AgentDriverError::GitCredentialsFetchFailed(
        TaskGitCredentialsError::Platform {
            message: "Repository was not found.".to_string(),
            detail: None,
            info: Box::new(PlatformErrorInfo {
                error_message: Some("Repository was not found.".to_string()),
                code: PlatformErrorCode::ResourceNotFound,
                http_status: Some(404),
                user_facing_messages: BTreeMap::from([(
                    PlatformErrorMessageFormat::PlainText,
                    "Repository was not found.".to_string(),
                )]),
                detail: None,
                retryable: false,
                is_user_error: Some(true),
                metadata: BTreeMap::from([
                    ("provider".to_string(), "github".to_string()),
                    ("resource".to_string(), "repository".to_string()),
                ]),
                debug: None,
                metrics_category: Some("resource_not_found".to_string()),
                trace_id: None,
            }),
        },
    ));

    assert_eq!(state, AgentTaskState::Failed);
    assert_eq!(update.error_code, Some(PlatformErrorCode::ResourceNotFound));
    assert!(!update.platform_error.unwrap().retryable);
}

#[test]
fn credential_request_error_redacts_internal_cause_from_status() {
    let internal = "token=not-for-production";
    let (state, update) = classify_driver_error(&AgentDriverError::GitCredentialsFetchFailed(
        TaskGitCredentialsError::Request(anyhow::anyhow!(internal)),
    ));

    assert_eq!(state, AgentTaskState::Error);
    assert_eq!(update.error_code, Some(PlatformErrorCode::InternalError));
    assert!(update.platform_error.unwrap().retryable);
    assert_eq!(update.message, "Failed to fetch task git credentials");
    assert!(!update.message.contains(internal));
}

#[test]
fn credential_request_error_surfaces_sanitized_category_in_status_message() {
    use warp_graphql::client::GraphQLError;
    use warp_isolation_platform::IsolationPlatformError;

    let (state, update) = classify_driver_error(&AgentDriverError::GitCredentialsFetchFailed(
        TaskGitCredentialsError::Request(
            IsolationPlatformError::NoIsolationPlatformDetected.into(),
        ),
    ));
    assert_eq!(state, AgentTaskState::Error);
    assert_eq!(update.error_code, Some(PlatformErrorCode::InternalError));
    assert!(update.platform_error.unwrap().retryable);
    assert_eq!(
        update.message,
        "Failed to fetch task git credentials (no isolation platform detected)"
    );

    let secret = "secret-response-body-token";
    let (state, update) = classify_driver_error(&AgentDriverError::GitCredentialsFetchFailed(
        TaskGitCredentialsError::Request(
            GraphQLError::HttpError {
                status: http::StatusCode::BAD_GATEWAY,
                body: secret.to_string(),
            }
            .into(),
        ),
    ));
    assert_eq!(state, AgentTaskState::Error);
    assert_eq!(update.error_code, Some(PlatformErrorCode::InternalError));
    assert!(update.platform_error.unwrap().retryable);
    assert_eq!(
        update.message,
        "Failed to fetch task git credentials (HTTP 502)"
    );
    assert!(!update.message.contains(secret));
}

#[test]
fn unstructured_credentials_failure_is_failed_with_invalid_request() {
    let (state, update) = classify_driver_error(&AgentDriverError::GitCredentialsFetchFailed(
        TaskGitCredentialsError::Unstructured {
            message: "Unable to access task git credentials".to_string(),
        },
    ));

    assert_eq!(state, AgentTaskState::Failed);
    assert_eq!(update.error_code, Some(PlatformErrorCode::InvalidRequest));
    let platform_error = update.platform_error.expect("structured platform error");
    assert!(!platform_error.retryable);
    assert!(platform_error.metadata.is_empty());
    assert_eq!(platform_error.debug, None);
}

// --- Infrastructure errors → ERROR ---

#[test]
fn bootstrap_pty_spawn_failed_with_reason_includes_reason_in_message() {
    let (state, update) = classify_driver_error(&AgentDriverError::BootstrapFailed {
        error: BootstrapError::PtySpawnFailed {
            reason: Some("Argument list too long (os error 7)".to_string()),
        },
    });
    assert_eq!(state, AgentTaskState::Error);
    assert_eq!(update.error_code, Some(PlatformErrorCode::InternalError));
    assert!(
        update.message.contains("Argument list too long"),
        "message should include the specific failure reason: {:?}",
        update.message
    );
}

#[test]
fn bootstrap_pty_spawn_failed_without_reason_is_generic() {
    let (state, update) = classify_driver_error(&AgentDriverError::BootstrapFailed {
        error: BootstrapError::PtySpawnFailed { reason: None },
    });
    assert_eq!(state, AgentTaskState::Error);
    assert_eq!(update.error_code, Some(PlatformErrorCode::InternalError));
    assert!(
        update.message.contains("Shell spawn failed"),
        "message should describe the spawn failure: {:?}",
        update.message
    );
}

#[test]
fn bootstrap_timed_out_is_error_with_internal() {
    let (state, update) = classify_driver_error(&AgentDriverError::BootstrapFailed {
        error: BootstrapError::TimedOut,
    });
    assert_eq!(state, AgentTaskState::Error);
    assert_eq!(update.error_code, Some(PlatformErrorCode::InternalError));
    assert!(
        update.message.contains("did not start within"),
        "message should describe the timeout: {:?}",
        update.message
    );
}

#[test]
fn bootstrap_internal_error_is_error_with_internal() {
    let (state, update) = classify_driver_error(&AgentDriverError::BootstrapFailed {
        error: BootstrapError::InternalError,
    });
    assert_eq!(state, AgentTaskState::Error);
    assert_eq!(update.error_code, Some(PlatformErrorCode::InternalError));
}

#[test]
fn terminal_unavailable_is_error_with_internal() {
    assert_state_and_code(
        AgentDriverError::TerminalUnavailable,
        AgentTaskState::Error,
        Some(PlatformErrorCode::InternalError),
    );
}

#[test]
fn not_logged_in_is_error_with_auth_required() {
    let (state, update) = classify_driver_error(&AgentDriverError::NotLoggedIn);
    assert_eq!(state, AgentTaskState::Error);
    assert_eq!(
        update.error_code,
        Some(PlatformErrorCode::AuthenticationRequired)
    );
    assert!(
        update.message.contains("WARP_API_KEY"),
        "message should mention WARP_API_KEY: {:?}",
        update.message
    );
}

#[test]
fn warp_drive_sync_failed_is_error() {
    assert_state_and_code(
        AgentDriverError::WarpDriveSyncFailed,
        AgentTaskState::Error,
        Some(PlatformErrorCode::InternalError),
    );
}

// --- Config/user errors → FAILED ---

#[test]
fn mcp_server_not_found_is_failed_with_env_setup() {
    assert_state_and_code(
        AgentDriverError::MCPServerNotFound(uuid::Uuid::nil()),
        AgentTaskState::Failed,
        Some(PlatformErrorCode::EnvironmentSetupFailed),
    );
}

#[test]
fn managed_mcp_resolution_failed_is_failed_with_env_setup() {
    assert_state_and_code(
        AgentDriverError::ManagedMcpResolutionFailed {
            uid: uuid::Uuid::nil(),
            message: "not active".into(),
        },
        AgentTaskState::Failed,
        Some(PlatformErrorCode::EnvironmentSetupFailed),
    );
}

#[test]
fn mcp_startup_failed_is_failed_with_env_setup_and_per_server_details() {
    let (state, update) = classify_driver_error(&AgentDriverError::MCPStartupFailed {
        details: vec![
            "'devin' failed to start: connection refused".to_string(),
            "'datadog' did not start within 20s".to_string(),
        ],
    });
    assert_eq!(state, AgentTaskState::Failed);
    assert_eq!(
        update.error_code,
        Some(PlatformErrorCode::EnvironmentSetupFailed)
    );
    // Each unavailable server is rendered as its own bullet line.
    assert!(
        update
            .message
            .contains("- 'devin' failed to start: connection refused")
    );
    assert!(
        update
            .message
            .contains("- 'datadog' did not start within 20s")
    );
}

#[test]
fn environment_setup_failed_is_failed() {
    assert_state_and_code(
        AgentDriverError::EnvironmentSetupFailed("bad repo".into()),
        AgentTaskState::Failed,
        Some(PlatformErrorCode::EnvironmentSetupFailed),
    );
}
#[test]
fn setup_command_failure_has_plain_text_and_markdown_status_messages() {
    let error = AgentDriverError::from(PrepareEnvironmentError::SetupCommand {
        command: "echo '```'".to_string(),
        output: Some("```\npermission denied".to_string()),
    });
    let (state, update) = classify_driver_error(&error);

    assert_eq!(state, AgentTaskState::Failed);
    assert_eq!(
        update.error_code,
        Some(PlatformErrorCode::EnvironmentSetupFailed)
    );
    let plain_text = "Environment setup failed: Failed to run setup command: echo '```'\nCommand output:\n```\npermission denied. Check your repository URLs and setup commands.";
    assert_eq!(update.message, plain_text);
    let messages = &update.platform_error.as_ref().unwrap().user_facing_messages;
    assert_eq!(messages[&PlatformErrorMessageFormat::PlainText], plain_text);
    assert_eq!(
        messages[&PlatformErrorMessageFormat::Markdown],
        "Failed to run setup command ````echo '```'````:\n\n    ```\n    permission denied\n\nCheck your repository URLs and setup commands."
    );
}

#[test]
fn setup_command_markdown_quotes_backticks_at_command_boundaries() {
    assert_eq!(markdown_code_span("`echo`"), "`` `echo` ``");
}

#[test]
fn setup_command_failure_without_output_retains_plain_text_fallback() {
    let error = AgentDriverError::from(PrepareEnvironmentError::SetupCommand {
        command: "./setup.sh".to_string(),
        output: None,
    });
    let (_, update) = classify_driver_error(&error);
    assert_eq!(
        update.message,
        "Environment setup failed: Failed to run setup command: ./setup.sh. Check your repository URLs and setup commands."
    );
    assert!(
        update
            .platform_error
            .unwrap()
            .user_facing_messages
            .is_empty()
    );
}

#[test]
fn setup_command_exited_shell_is_failed_with_env_setup_and_names_command() {
    let (state, update) = classify_driver_error(&AgentDriverError::SetupCommandExitedShell {
        command: "./setup.sh".into(),
        output: None,
    });
    assert_eq!(state, AgentTaskState::Failed);
    assert_eq!(
        update.error_code,
        Some(PlatformErrorCode::EnvironmentSetupFailed)
    );
    // The message must name the setup command that exited the shell and
    // point the user at the environment's setup commands.
    assert!(update.message.contains("./setup.sh"), "{}", update.message);
    assert!(
        update
            .message
            .contains("Check the setup commands for this environment"),
        "{}",
        update.message
    );
}

#[test]
fn profile_error_is_failed_with_resource_not_found() {
    assert_state_and_code(
        AgentDriverError::ProfileError("my-profile".into()),
        AgentTaskState::Failed,
        Some(PlatformErrorCode::ResourceNotFound),
    );
}

#[test]
fn environment_not_found_is_failed_with_resource_not_found() {
    assert_state_and_code(
        AgentDriverError::EnvironmentNotFound("env-123".into()),
        AgentTaskState::Failed,
        Some(PlatformErrorCode::ResourceNotFound),
    );
}

#[test]
fn conversation_harness_mismatch_is_failed_with_env_setup() {
    let (state, update) = classify_driver_error(&AgentDriverError::ConversationHarnessMismatch {
        conversation_id: "conv-123".into(),
        expected: "claude".into(),
        got: "oz".into(),
    });
    assert_eq!(state, AgentTaskState::Failed);
    assert_eq!(
        update.error_code,
        Some(PlatformErrorCode::EnvironmentSetupFailed)
    );
    assert!(update.message.contains("conv-123"));
    assert!(update.message.contains("--harness claude"));
}

#[test]
fn conversation_resume_state_missing_is_failed_with_resource_not_found() {
    let (state, update) =
        classify_driver_error(&AgentDriverError::ConversationResumeStateMissing {
            harness: "claude".into(),
            conversation_id: "conv-123".into(),
        });
    assert_eq!(state, AgentTaskState::Failed);
    assert_eq!(update.error_code, Some(PlatformErrorCode::ResourceNotFound));
    assert!(update.message.contains("conv-123"));
    assert!(update.message.contains("claude"));
}

// --- ShareSessionFailed variants ---

#[test]
fn share_session_disabled_gets_feature_not_available() {
    let (state, update) = classify_driver_error(&AgentDriverError::ShareSessionFailed {
        error: ShareSessionError::Disabled,
    });
    assert_eq!(state, AgentTaskState::Error);
    assert_eq!(
        update.error_code,
        Some(PlatformErrorCode::FeatureNotAvailable)
    );
    assert!(update.message.contains("not enabled"));
    assert!(update.message.contains("--share flag"));
}

#[test]
fn share_session_timeout_gets_internal_error() {
    let (state, update) = classify_driver_error(&AgentDriverError::ShareSessionFailed {
        error: ShareSessionError::Timeout,
    });
    assert_eq!(state, AgentTaskState::Error);
    assert_eq!(update.error_code, Some(PlatformErrorCode::InternalError));
    assert!(update.message.contains("timed out"));
}

#[test]
fn share_session_failed_includes_reason() {
    let reason = "Reached maximum number of session sharing reconnection attempts without making ordered event progress";
    let (state, update) = classify_driver_error(&AgentDriverError::ShareSessionFailed {
        error: ShareSessionError::Failed(reason.into()),
    });
    assert_eq!(state, AgentTaskState::Error);
    assert!(update.message.contains(reason));
}

// --- Conversation-level outcomes ---

#[test]
fn conversation_error_classifies_network_failure() {
    let error = AgentDriverError::ConversationError {
        error: RenderableAIError::transient_network_error(
            false,
            false,
            TransientNetworkErrorKind::UnfinishedExchange,
        ),
    };

    let (state, update) = classify_driver_error(&error);
    assert_eq!(state, AgentTaskState::Error);
    assert_eq!(
        update.error_code,
        Some(PlatformErrorCode::AgentStreamNetworkError)
    );
    assert!(!update.platform_error.unwrap().retryable);
}

#[test]
fn conversation_error_classifies_server_stream_failure() {
    let error = AgentDriverError::ConversationError {
        error: RenderableAIError::AgentStreamFailure {
            error_message: "Response stream finished with an internal error.".into(),
        },
    };

    let (state, update) = classify_driver_error(&error);
    assert_eq!(state, AgentTaskState::Error);
    assert_eq!(
        update.error_code,
        Some(PlatformErrorCode::AgentStreamFailure)
    );
    assert!(!update.platform_error.unwrap().retryable);
}

#[test]
fn acp_turn_timeout_names_the_harness_without_claiming_a_network_denial() {
    let (state, update) = classify_driver_error(&AgentDriverError::AcpTurnTimedOut {
        harness: Harness::Claude,
        timeout: Duration::from_secs(900),
    });

    assert_eq!(state, AgentTaskState::Error);
    assert_eq!(
        update.error_code,
        Some(PlatformErrorCode::AgentStreamFailure)
    );
    assert!(!update.platform_error.unwrap().retryable);
    assert_eq!(
        update.message,
        "Claude Code did not make progress for 15 minutes. Check that the sandbox can reach your model provider, then retry."
    );
}

#[test]
fn conversation_cancelled_is_cancelled() {
    let (state, update) = classify_driver_error(&AgentDriverError::ConversationCancelled {
        reason: crate::ai::agent::CancellationReason::ManuallyCancelled,
    });
    assert_eq!(state, AgentTaskState::Cancelled);
    assert!(update.error_code.is_none());
}

#[test]
fn conversation_blocked_is_blocked() {
    let (state, update) = classify_driver_error(&AgentDriverError::ConversationBlocked {
        blocked_action: "rm -rf /".into(),
    });
    assert_eq!(state, AgentTaskState::Blocked);
    assert!(update.message.contains("rm -rf /"));
}

// --- Harness auth preflight errors ---

#[test]
fn harness_auth_check_failed_is_failed_with_auth_required() {
    let (state, update) = classify_driver_error(&AgentDriverError::HarnessAuthCheckFailed {
        harness: "claude".into(),
        detail: "exit code 1".into(),
    });
    assert_eq!(state, AgentTaskState::Failed);
    assert_eq!(
        update.error_code,
        Some(PlatformErrorCode::AuthenticationRequired)
    );
    assert_eq!(
        update.message,
        "Harness 'claude' authentication check failed: exit code 1. Verify that the \
         authentication secret configured for this harness is correct."
    );
}

#[test]
fn harness_auth_check_failed_does_not_double_punctuate_detail() {
    let detail = "Authentication required: Configure an API key or log in with an OAuth provider.";
    let (state, update) = classify_driver_error(&AgentDriverError::HarnessAuthCheckFailed {
        harness: "pi".into(),
        detail: detail.into(),
    });
    assert_eq!(state, AgentTaskState::Failed);
    assert_eq!(
        update.error_code,
        Some(PlatformErrorCode::AuthenticationRequired)
    );
    assert_eq!(
        update.message,
        "Harness 'pi' authentication check failed: Authentication required: Configure an API \
         key or log in with an OAuth provider. Verify that the authentication secret \
         configured for this harness is correct."
    );
}

#[test]
fn harness_auth_check_failed_is_categorized_for_metrics() {
    let (_, update) = classify_driver_error(&AgentDriverError::HarnessAuthCheckFailed {
        harness: "claude".into(),
        detail: "exit code 1".into(),
    });
    let platform_error = update.platform_error.expect("structured platform error");
    assert_eq!(
        platform_error.metrics_category.as_deref(),
        Some("acp_auth_failed")
    );
}

// --- Harness setup failures ---

#[test]
fn harness_setup_failed_is_failed_with_reason() {
    let (state, update) = classify_driver_error(&AgentDriverError::HarnessSetupFailed {
        harness: "pi".into(),
        stage: None,
        reason: "the agent did not complete its handshake within 60s".into(),
    });
    assert_eq!(state, AgentTaskState::Failed);
    assert_eq!(
        update.error_code,
        Some(PlatformErrorCode::EnvironmentSetupFailed)
    );
    assert_eq!(
        update.message,
        "Harness 'pi' setup failed: the agent did not complete its handshake within 60s"
    );
    let platform_error = update.platform_error.expect("structured platform error");
    assert!(platform_error.metadata.is_empty());
    assert_eq!(platform_error.metrics_category, None);
}

#[test]
fn harness_setup_failed_at_an_acp_stage_carries_the_stage_for_metrics() {
    let stages = [
        (HarnessSetupStage::Manifest, "manifest"),
        (HarnessSetupStage::Validate, "validate"),
        (HarnessSetupStage::BridgeSpawn, "bridge_spawn"),
        (HarnessSetupStage::BridgeAccept, "bridge_accept"),
        (HarnessSetupStage::Initialize, "initialize"),
        (HarnessSetupStage::SessionOpen, "session_open"),
        (HarnessSetupStage::ModelConfig, "model_config"),
        (
            HarnessSetupStage::ExternalConversation,
            "external_conversation",
        ),
        (HarnessSetupStage::BeginTurn, "begin_turn"),
    ];
    for (stage, label) in stages {
        let (state, update) = classify_driver_error(&AgentDriverError::HarnessSetupFailed {
            harness: "codex".into(),
            stage: Some(stage),
            reason: "boom".into(),
        });
        assert_eq!(state, AgentTaskState::Failed);
        assert_eq!(
            update.error_code,
            Some(PlatformErrorCode::EnvironmentSetupFailed)
        );
        let platform_error = update.platform_error.expect("structured platform error");
        assert_eq!(
            platform_error
                .metadata
                .get("harness_stage")
                .map(String::as_str),
            Some(label),
            "{stage:?}"
        );
        assert_eq!(
            platform_error.metrics_category,
            Some(format!("acp_{label}_failed")),
            "{stage:?}"
        );
    }
}

// --- Runtime failure detection ---

#[test]
fn harness_runtime_failure_detected_is_failed_with_auth_required() {
    let (state, update) = classify_driver_error(&AgentDriverError::HarnessRuntimeFailureDetected {
        harness: "claude".into(),
        pattern: "credit balance is too low".into(),
        excerpt: "Error: Your credit balance is too low to make this request.".into(),
    });
    assert_eq!(state, AgentTaskState::Failed);
    assert_eq!(
        update.error_code,
        Some(PlatformErrorCode::AuthenticationRequired)
    );
    // The user-visible message must surface both the matched pattern and
    // the excerpt so on-call/users have actionable context.
    assert!(update.message.contains("claude"));
    assert!(update.message.contains("credit balance is too low"));
    assert!(update.message.contains("Your credit balance is too low"));
}

// --- Harness exit escalation ---

#[test]
fn harness_exit_timed_out_is_failed_with_internal_and_names_harness() {
    let (state, update) = classify_driver_error(&AgentDriverError::HarnessExitTimedOut {
        harness: "claude".into(),
    });
    assert_eq!(state, AgentTaskState::Failed);
    assert_eq!(update.error_code, Some(PlatformErrorCode::InternalError));
    assert!(update.message.contains("claude"));
    assert!(update.message.contains("forcibly terminated"));
}

// --- Sandbox runtime limit (QUALITY-1759) ---

#[test]
fn sandbox_deadline_reached_is_failed_with_exact_message_and_no_error_code() {
    let (state, update) = classify_driver_error(&AgentDriverError::SandboxDeadlineReached {
        on_free_plan: false,
    });
    assert_eq!(state, AgentTaskState::Failed);
    assert!(update.error_code.is_none());
    assert_eq!(update.message, "Sandbox maximum runtime reached.");
}

/// The limit is only fixed on the free plan, so the upgrade hint must be
/// scoped to it — paid plans can configure the limit instead.
#[test]
fn sandbox_deadline_reached_on_free_plan_suggests_upgrading() {
    let (state, update) =
        classify_driver_error(&AgentDriverError::SandboxDeadlineReached { on_free_plan: true });
    assert_eq!(state, AgentTaskState::Failed);
    assert!(update.error_code.is_none());
    assert_eq!(
        update.message,
        "Sandbox maximum runtime reached. Upgrade to a paid plan to remove this limit."
    );
}

#[test]
fn setup_command_exited_shell_includes_shell_exit_guidance_and_markdown_output() {
    let error = AgentDriverError::SetupCommandExitedShell {
        command: "echo '```'".into(),
        output: Some("```\nfatal: missing tool".into()),
    };
    let (state, update) = classify_driver_error(&error);
    assert_eq!(state, AgentTaskState::Failed);
    assert_eq!(
        update.error_code,
        Some(PlatformErrorCode::EnvironmentSetupFailed)
    );
    assert!(update.message.contains("exit") && update.message.contains("set -e"));
    assert!(
        update
            .message
            .contains("Command output:\n```\nfatal: missing tool")
    );

    let messages = &update.platform_error.as_ref().unwrap().user_facing_messages;
    assert_eq!(
        messages[&PlatformErrorMessageFormat::PlainText],
        update.message
    );
    assert_eq!(
        messages[&PlatformErrorMessageFormat::Markdown],
        "The shell exited during setup command ````echo '```'````, so the run could not continue.\n\n    ```\n    fatal: missing tool\n\nCommands that run `exit` or fail under `set -e` terminate the persistent setup shell; run fallible steps in a subshell or check why the command exited. Check the setup commands for this environment."
    );
    assert_eq!(
        crate::ai::agent_sdk::driver::setup_failure_status_update(&error).message,
        update.message
    );

    let without_output = AgentDriverError::SetupCommandExitedShell {
        command: "./setup.sh".into(),
        output: None,
    };
    let (_, plain_update) = classify_driver_error(&without_output);
    assert!(
        plain_update
            .platform_error
            .unwrap()
            .user_facing_messages
            .is_empty()
    );
}

#[test]
fn assignment_command_exited_shell_includes_guidance_and_markdown_output() {
    let error = AgentDriverError::from(PrepareEnvironmentError::AssignmentCommandExitedShell {
        command: "./configure".into(),
        output: Some("config error".into()),
    });
    let (state, update) = classify_driver_error(&error);
    assert_eq!(state, AgentTaskState::Failed);
    assert_eq!(
        update.error_code,
        Some(PlatformErrorCode::EnvironmentSetupFailed)
    );
    assert!(update.message.contains("assignment command `./configure`"));
    assert!(update.message.contains("set -e"));
    assert!(update.message.contains("Command output:\nconfig error"));
    let messages = &update.platform_error.as_ref().unwrap().user_facing_messages;
    assert_eq!(
        messages[&PlatformErrorMessageFormat::Markdown],
        "The shell exited during assignment command `./configure`, so the run could not continue.\n\n    config error\n\nCommands that run `exit` or fail under `set -e` terminate the persistent setup shell; run fallible steps in a subshell or check why the command exited. Check your assignment commands."
    );
    assert_eq!(
        crate::ai::agent_sdk::driver::setup_failure_status_update(&error).message,
        update.message
    );
}

#[test]
fn clone_repo_missing_credentials_stays_environment_setup_failed_with_guidance() {
    let error = AgentDriverError::from(PrepareEnvironmentError::CloneRepo {
        repo_name: "org/private-repo".to_string(),
        output: Some("remote: Repository not found.".to_string()),
        identity_diagnostics: CloneFailureIdentityDiagnostics {
            author: None,
            credentials: vec![CloneFailureCredentialIdentity {
                host: "github.com".to_string(),
                checkout_name: Some("private-repo".to_string()),
                username: None,
            }],
        },
    });
    let (state, update) = classify_driver_error(&error);
    assert_eq!(state, AgentTaskState::Failed);
    assert_eq!(
        update.error_code,
        Some(PlatformErrorCode::EnvironmentSetupFailed)
    );
    assert!(
        update.message.contains(
            "No Git credentials are configured for github.com on this environment or run."
        )
    );
    assert!(update.message.contains("Connect your GitHub integration"));
}
