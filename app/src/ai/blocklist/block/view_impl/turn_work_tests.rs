use std::time::Duration;

use super::*;
use crate::ai::agent::task::TaskId;
use crate::ai::agent::{
    AIAgentActionId, AIAgentTextSection, AgentOutputText, CreateDocumentsRequest, MessageId,
};
use crate::settings::ThinkingDisplayMode;

fn make_action_msg(id: &str, action: AIAgentActionType) -> AIAgentOutputMessage {
    AIAgentOutputMessage {
        id: MessageId::new(id.to_string()),
        message: AIAgentOutputMessageType::Action(AIAgentAction {
            id: AIAgentActionId::from(id.to_string()),
            task_id: TaskId::new("task-1".to_string()),
            action,
            requires_result: true,
        }),
        citations: vec![],
    }
}

fn make_command_msg(id: &str) -> AIAgentOutputMessage {
    make_action_msg(
        id,
        AIAgentActionType::RequestCommandOutput {
            command: "ls".to_string(),
            is_read_only: Some(true),
            is_risky: Some(false),
            wait_until_completion: true,
            uses_pager: Some(false),
            rationale: None,
            citations: vec![],
        },
    )
}

#[test]
fn test_format_worked_duration() {
    assert_eq!(format_worked_duration(Duration::from_secs(0)), "0s");
    assert_eq!(format_worked_duration(Duration::from_secs(12)), "12s");
    assert_eq!(format_worked_duration(Duration::from_secs(60)), "1m");
    assert_eq!(format_worked_duration(Duration::from_secs(171)), "2m 51s");
    assert_eq!(format_worked_duration(Duration::from_secs(3600)), "1h");
    assert_eq!(format_worked_duration(Duration::from_secs(3785)), "1h 3m");
}

#[test]
fn test_format_turn_work_header() {
    assert_eq!(
        format_turn_work_header(true, Duration::from_secs(0)),
        "Working..."
    );
    assert_eq!(
        format_turn_work_header(true, Duration::from_secs(9)),
        "Working for 9s"
    );
    assert_eq!(
        format_turn_work_header(false, Duration::from_secs(0)),
        "Worked for 1s"
    );
    assert_eq!(
        format_turn_work_header(false, Duration::from_secs(171)),
        "Worked for 2m 51s"
    );
}

#[test]
fn test_classification_rules() {
    let cmd = make_command_msg("1");
    assert!(is_collapsible_tool_message(&cmd, false));
    assert!(is_collapsible_work_message(&cmd, false));
    // Blocked actions stay visible outside the collapsed work section.
    assert!(!is_collapsible_tool_message(&cmd, true));
    assert!(!is_collapsible_work_message(&cmd, true));

    let edit = make_action_msg(
        "2",
        AIAgentActionType::RequestFileEdits {
            file_edits: vec![],
            title: None,
        },
    );
    assert!(!is_collapsible_tool_message(&edit, false));
    assert!(!is_collapsible_work_message(&edit, false));

    let plan = make_action_msg(
        "3",
        AIAgentActionType::CreateDocuments(CreateDocumentsRequest { documents: vec![] }),
    );
    assert!(!is_collapsible_work_message(&plan, false));

    let reasoning = AIAgentOutputMessage {
        id: MessageId::new("4".to_string()),
        message: AIAgentOutputMessageType::Reasoning {
            text: AIAgentText {
                sections: vec![AIAgentTextSection::PlainText {
                    text: AgentOutputText::from("thinking...".to_string()),
                }],
            },
            finished_duration: Some(Duration::from_secs(2)),
        },
        citations: vec![],
    };
    assert!(!is_collapsible_tool_message(&reasoning, false));
    assert!(is_collapsible_work_message(&reasoning, false));
}

#[test]
fn test_is_intermediate_text_message() {
    let cmd = make_command_msg("1");
    // Any text in a non-final exchange is intermediate.
    assert!(is_intermediate_text_message(false, &[]));
    // Text in the final exchange followed by a tool call is intermediate.
    assert!(is_intermediate_text_message(true, &[cmd]));
    // Text in the final exchange with no following tool call is the final answer.
    assert!(!is_intermediate_text_message(true, &[]));
}

#[test]
fn test_thinking_display_mode_collapse_turn_work() {
    let mode = ThinkingDisplayMode::CollapseTurnWork;
    assert_eq!(mode.display_name(), "Collapse work");
    assert!(mode.should_render());
    assert!(!mode.should_keep_expanded());
    assert!(mode.should_collapse_turn_work());
    assert!(!ThinkingDisplayMode::ShowAndCollapse.should_collapse_turn_work());
}
