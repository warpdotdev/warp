use super::*;

#[test]
fn warp_host_capability_requires_protocol_and_client_versions() {
    let protocol_version = OsStr::new("1");
    let client_version = OsStr::new("local");
    let empty = OsStr::new("");

    assert!(has_warp_host_capability(
        Some(protocol_version),
        Some(client_version)
    ));
    assert!(!has_warp_host_capability(None, Some(client_version)));
    assert!(!has_warp_host_capability(Some(protocol_version), None));
    assert!(!has_warp_host_capability(Some(empty), Some(client_version)));
    assert!(!has_warp_host_capability(
        Some(protocol_version),
        Some(empty)
    ));
}

#[test]
fn status_events_ignore_background_conversations_and_restorations() {
    let selected_conversation_id = AIConversationId::new();

    assert_eq!(
        status_osc_event(
            Some(selected_conversation_id),
            AIConversationId::new(),
            &ConversationStatusUpdate::Changed {
                prev_status: ConversationStatus::InProgress,
            },
            &ConversationStatus::Success,
        ),
        None
    );
    assert_eq!(
        status_osc_event(
            Some(selected_conversation_id),
            selected_conversation_id,
            &ConversationStatusUpdate::Restored,
            &ConversationStatus::Success,
        ),
        None
    );
}

#[test]
fn notification_excerpt_is_trimmed_and_bounded() {
    assert_eq!(
        notification_excerpt("  Finished\n\nupdating   the parser. "),
        Some("Finished updating the parser.".to_owned())
    );

    let long = "x".repeat(MAX_NOTIFICATION_DESCRIPTION_CHARS + 1);
    let excerpt = notification_excerpt(&long).expect("non-empty text should produce an excerpt");
    assert_eq!(
        excerpt.chars().count(),
        MAX_NOTIFICATION_DESCRIPTION_CHARS + 1
    );
    assert!(excerpt.ends_with('…'));
}

#[test]
fn terminal_statuses_map_to_stop_events() {
    let conversation_id = AIConversationId::new();
    let update = ConversationStatusUpdate::Changed {
        prev_status: ConversationStatus::InProgress,
    };

    assert_eq!(
        status_osc_event(
            Some(conversation_id),
            conversation_id,
            &update,
            &ConversationStatus::Success,
        ),
        Some(StatusOscEvent {
            event: "stop",
            error_type: None,
        })
    );
    assert_eq!(
        status_osc_event(
            Some(conversation_id),
            conversation_id,
            &update,
            &ConversationStatus::Error,
        ),
        Some(StatusOscEvent {
            event: "stop_failure",
            error_type: Some("error"),
        })
    );
    assert_eq!(
        status_osc_event(
            Some(conversation_id),
            conversation_id,
            &update,
            &ConversationStatus::Cancelled,
        ),
        Some(StatusOscEvent {
            event: "stop_failure",
            error_type: Some("cancelled"),
        })
    );
}

#[test]
fn leaving_blocked_status_publishes_permission_replied() {
    let conversation_id = AIConversationId::new();

    assert_eq!(
        status_osc_event(
            Some(conversation_id),
            conversation_id,
            &ConversationStatusUpdate::Changed {
                prev_status: ConversationStatus::Blocked {
                    blocked_action: "Approve?".to_owned(),
                },
            },
            &ConversationStatus::InProgress,
        ),
        Some(StatusOscEvent {
            event: "permission_replied",
            error_type: None,
        })
    );
}

#[test]
fn osc_7501_formats_lifecycle_events() {
    let osc = C1::to_utf8(C1::OSC);
    let st = C1::to_utf8(C1::ST);

    let start = CLIAgentNotification::new(WARP_TUI_AGENT_NAME, "session_start");
    assert_eq!(
        format_osc_7501_for_notification(&start),
        Some(format!("{osc}7501;state=idle:app=warp-tui{st}"))
    );

    let mut prompt = CLIAgentNotification::new(WARP_TUI_AGENT_NAME, "prompt_submit");
    prompt.query = Some("Fix tests".to_owned());
    let expected_msg = BASE64_STANDARD.encode("Fix tests");
    assert_eq!(
        format_osc_7501_for_notification(&prompt),
        Some(format!(
            "{osc}7501;state=working:app=warp-tui:msg={expected_msg}{st}"
        ))
    );

    let tool_complete = CLIAgentNotification::new(WARP_TUI_AGENT_NAME, "tool_complete");
    assert_eq!(
        format_osc_7501_for_notification(&tool_complete),
        Some(format!("{osc}7501;state=working:app=warp-tui{st}"))
    );

    let permission_replied = CLIAgentNotification::new(WARP_TUI_AGENT_NAME, "permission_replied");
    assert_eq!(
        format_osc_7501_for_notification(&permission_replied),
        Some(format!("{osc}7501;state=working:app=warp-tui{st}"))
    );

    let mut question = CLIAgentNotification::new(WARP_TUI_AGENT_NAME, "question_asked");
    question.summary = Some("Which branch?".to_owned());
    let expected_question = BASE64_STANDARD.encode("Which branch?");
    assert_eq!(
        format_osc_7501_for_notification(&question),
        Some(format!(
            "{osc}7501;state=blocked:kind=question:app=warp-tui:msg={expected_question}{st}"
        ))
    );

    let mut permission = CLIAgentNotification::new(WARP_TUI_AGENT_NAME, "permission_request");
    permission.summary = Some("Run `cargo test`".to_owned());
    let expected_permission = BASE64_STANDARD.encode("Run `cargo test`");
    assert_eq!(
        format_osc_7501_for_notification(&permission),
        Some(format!(
            "{osc}7501;state=blocked:kind=permission:app=warp-tui:msg={expected_permission}{st}"
        ))
    );

    let mut done = CLIAgentNotification::new(WARP_TUI_AGENT_NAME, "stop");
    done.response = Some("All tests pass.".to_owned());
    let expected_done = BASE64_STANDARD.encode("All tests pass.");
    assert_eq!(
        format_osc_7501_for_notification(&done),
        Some(format!(
            "{osc}7501;state=done:app=warp-tui:msg={expected_done}{st}"
        ))
    );

    let mut cancelled = CLIAgentNotification::new(WARP_TUI_AGENT_NAME, "stop_failure");
    cancelled.error_type = Some("cancelled".to_owned());
    assert_eq!(
        format_osc_7501_for_notification(&cancelled),
        Some(format!("{osc}7501;state=idle:app=warp-tui{st}"))
    );

    let mut errored = CLIAgentNotification::new(WARP_TUI_AGENT_NAME, "stop_failure");
    errored.error_type = Some("error".to_owned());
    errored.response = Some("Request timed out".to_owned());
    let expected_error = BASE64_STANDARD.encode("Request timed out");
    assert_eq!(
        format_osc_7501_for_notification(&errored),
        Some(format!(
            "{osc}7501;state=error:app=warp-tui:msg={expected_error}{st}"
        ))
    );

    assert_eq!(
        format_osc_7501_clear(),
        format!("{osc}7501;state=clear{st}")
    );
}

#[test]
fn osc_7501_msg_strips_control_characters() {
    assert_eq!(
        sanitize_osc_7501_msg("hello\x00\x1b\tworld\n\x7f\u{0085}!"),
        Some("hello world !".to_owned())
    );
    assert_eq!(sanitize_osc_7501_msg("\x00\x1b\n\t"), None);
}
