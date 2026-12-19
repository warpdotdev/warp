use std::time::Duration;

use ai::agent::action::{CreateDocumentsRequest, RunAgentsExecutionMode, RunAgentsRequest};
use ai_types::{AIAgentActionId, AIConversationId, TaskId};
use warp_multi_agent_api as api;

use super::*;
use crate::ai::agent::{AIAgentTextSection, AgentOutputText, MessageId};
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

fn make_text_msg(id: &str, body: &str) -> AIAgentOutputMessage {
    AIAgentOutputMessage {
        id: MessageId::new(id.to_string()),
        message: AIAgentOutputMessageType::Text(AIAgentText {
            sections: vec![AIAgentTextSection::PlainText {
                text: AgentOutputText::from(body.to_string()),
            }],
        }),
        citations: vec![],
    }
}

fn make_reasoning_msg(id: &str, body: &str, secs: Option<u64>) -> AIAgentOutputMessage {
    AIAgentOutputMessage {
        id: MessageId::new(id.to_string()),
        message: AIAgentOutputMessageType::Reasoning {
            text: AIAgentText {
                sections: vec![AIAgentTextSection::PlainText {
                    text: AgentOutputText::from(body.to_string()),
                }],
            },
            finished_duration: secs.map(Duration::from_secs),
        },
        citations: vec![],
    }
}

fn proto_ts(seconds: i64) -> Option<prost_types::Timestamp> {
    Some(prost_types::Timestamp { seconds, nanos: 0 })
}

fn proto_user_query(id: &str, request_id: &str, query: &str, ts: i64) -> api::Message {
    api::Message {
        id: id.to_string(),
        task_id: "root-task".to_string(),
        message: Some(api::message::Message::UserQuery(api::message::UserQuery {
            query: query.to_string(),
            ..Default::default()
        })),
        request_id: request_id.to_string(),
        timestamp: proto_ts(ts),
        ..Default::default()
    }
}

fn proto_reasoning(id: &str, request_id: &str, text: &str, ts: i64) -> api::Message {
    api::Message {
        id: id.to_string(),
        task_id: "root-task".to_string(),
        message: Some(api::message::Message::AgentReasoning(
            api::message::AgentReasoning {
                reasoning: text.to_string(),
                ..Default::default()
            },
        )),
        request_id: request_id.to_string(),
        timestamp: proto_ts(ts),
        ..Default::default()
    }
}

fn proto_agent_output(id: &str, request_id: &str, text: &str, ts: i64) -> api::Message {
    api::Message {
        id: id.to_string(),
        task_id: "root-task".to_string(),
        message: Some(api::message::Message::AgentOutput(
            api::message::AgentOutput {
                text: text.to_string(),
            },
        )),
        request_id: request_id.to_string(),
        timestamp: proto_ts(ts),
        ..Default::default()
    }
}

fn proto_run_shell_command(
    id: &str,
    request_id: &str,
    call_id: &str,
    command: &str,
    ts: i64,
) -> api::Message {
    api::Message {
        id: id.to_string(),
        task_id: "root-task".to_string(),
        message: Some(api::message::Message::ToolCall(api::message::ToolCall {
            tool_call_id: call_id.to_string(),
            tool: Some(api::message::tool_call::Tool::RunShellCommand(
                api::message::tool_call::RunShellCommand {
                    command: command.to_string(),
                    is_read_only: true,
                    ..Default::default()
                },
            )),
        })),
        request_id: request_id.to_string(),
        timestamp: proto_ts(ts),
        ..Default::default()
    }
}

fn proto_shell_result(id: &str, request_id: &str, call_id: &str, ts: i64) -> api::Message {
    api::Message {
        id: id.to_string(),
        task_id: "root-task".to_string(),
        message: Some(api::message::Message::ToolCallResult(
            api::message::ToolCallResult {
                tool_call_id: call_id.to_string(),
                context: None,
                result: Some(api::message::tool_call_result::Result::RunShellCommand(
                    api::RunShellCommandResult {
                        result: Some(api::run_shell_command_result::Result::CommandFinished(
                            api::ShellCommandFinished {
                                output: "ok".to_string(),
                                exit_code: 0,
                                ..Default::default()
                            },
                        )),
                        ..Default::default()
                    },
                )),
            },
        )),
        request_id: request_id.to_string(),
        timestamp: proto_ts(ts),
        ..Default::default()
    }
}

fn proto_wait_for_events(id: &str, request_id: &str, call_id: &str, ts: i64) -> api::Message {
    api::Message {
        id: id.to_string(),
        task_id: "root-task".to_string(),
        message: Some(api::message::Message::ToolCall(api::message::ToolCall {
            tool_call_id: call_id.to_string(),
            tool: Some(api::message::tool_call::Tool::WaitForEvents(
                api::message::tool_call::WaitForEvents {
                    run_ids: vec!["child-1".to_string()],
                    ..Default::default()
                },
            )),
        })),
        request_id: request_id.to_string(),
        timestamp: proto_ts(ts),
        ..Default::default()
    }
}

fn proto_events_from_agents(id: &str, request_id: &str, ts: i64) -> api::Message {
    api::Message {
        id: id.to_string(),
        task_id: "root-task".to_string(),
        message: Some(api::message::Message::EventsFromAgents(
            api::message::EventsFromAgents {
                agent_events: vec![],
            },
        )),
        request_id: request_id.to_string(),
        timestamp: proto_ts(ts),
        ..Default::default()
    }
}

fn restored_conversation(messages: Vec<api::Message>) -> AIConversation {
    AIConversation::new_restored(
        AIConversationId::new(),
        vec![api::Task {
            id: "root-task".to_string(),
            messages,
            dependencies: None,
            description: String::new(),
            summary: String::new(),
            server_data: String::new(),
        }],
        None,
    )
    .unwrap()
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
    assert_eq!(classify_message(&cmd, false), WorkItemClass::Groupable);
    // Blocked actions break out so confirmation cards stay visible outside any work group.
    assert_eq!(classify_message(&cmd, true), WorkItemClass::Breakout);

    let edit = make_action_msg(
        "2",
        AIAgentActionType::RequestFileEdits {
            file_edits: vec![],
            title: None,
        },
    );
    // Matches Factory's `applyFileDiffs` in `GROUPABLE_TOOL_CASES`, breaking out only when
    // blocked for confirmation.
    assert_eq!(classify_message(&edit, false), WorkItemClass::Groupable);
    assert_eq!(classify_message(&edit, true), WorkItemClass::Breakout);

    let plan = make_action_msg(
        "3",
        AIAgentActionType::CreateDocuments(CreateDocumentsRequest { documents: vec![] }),
    );
    assert_eq!(classify_message(&plan, false), WorkItemClass::Breakout);

    let run_agents = make_action_msg(
        "4",
        AIAgentActionType::RunAgents(Box::new(RunAgentsRequest {
            delegated_github_coauthor_user_uid: None,
            metadata: Default::default(),
            summary: "launch".to_string(),
            base_prompt: String::new(),
            skills: vec![],
            model_id: String::new(),
            harness_type: String::new(),
            execution_mode: RunAgentsExecutionMode::Local,
            agent_run_configs: vec![],
            plan_id: String::new(),
            harness_auth_secret_name: None,
        })),
    );
    assert_eq!(
        classify_message(&run_agents, false),
        WorkItemClass::Breakout
    );

    let wait = make_action_msg(
        "5",
        AIAgentActionType::WaitForEvents {
            tool_call_id: "wait-1".to_string(),
            idle_timeout_seconds: 0,
        },
    );
    assert_eq!(classify_message(&wait, false), WorkItemClass::Hidden);

    let text = make_text_msg("6", "Verdict: do not land.");
    assert_eq!(classify_message(&text, false), WorkItemClass::Boundary);

    let empty_text = make_text_msg("7", "   ");
    assert_eq!(classify_message(&empty_text, false), WorkItemClass::Hidden);

    let reasoning = make_reasoning_msg("8", "thinking...", Some(2));
    assert_eq!(
        classify_message(&reasoning, false),
        WorkItemClass::Groupable
    );

    let empty_reasoning = make_reasoning_msg("9", "  ", None);
    assert_eq!(
        classify_message(&empty_reasoning, false),
        WorkItemClass::Hidden
    );
}

#[test]
fn test_agent_output_never_folded_and_splits_work_runs() {
    // Exchange 1: user query -> reasoning + cmd -> text (status update) -> cmd
    // Exchange 2: tool result -> reasoning + cmd -> text (final verdict)
    // Exchange 3: late child wakeup (eventsFromAgents) with no text
    let conv = restored_conversation(vec![
        proto_user_query("u1", "req-1", "whats the verdict", 100),
        proto_reasoning("r1", "req-1", "Checking first", 101),
        proto_run_shell_command("c1", "req-1", "call-1", "git status", 102),
        proto_shell_result("res1", "req-2", "call-1", 108),
        proto_agent_output("t1", "req-2", "First update", 109),
        proto_reasoning("r2", "req-2", "Checking second", 110),
        proto_run_shell_command("c2", "req-2", "call-2", "git diff", 111),
        proto_shell_result("res2", "req-3", "call-2", 120),
        proto_agent_output("t2", "req-3", "Verdict: replace with 8-line filter", 121),
        proto_wait_for_events("w1", "req-3", "wait-1", 122),
        proto_events_from_agents("ev1", "req-4", 130),
    ]);

    let exchange_ids: Vec<_> = conv.root_task_exchanges().map(|e| e.id).collect();
    assert_eq!(exchange_ids.len(), 4);

    let plan = compute_turn_work_plan_with(&conv, exchange_ids[0], |_| false);

    // Two distinct work groups, separated by "First update".
    assert_eq!(plan.groups.len(), 2);

    // Group 1 spans r1 (101) through c1's result (108) = 7s.
    assert_eq!(plan.groups[0].anchor, (exchange_ids[0], 0));
    assert_eq!(plan.groups[0].duration, Duration::from_secs(7));
    assert!(!plan.groups[0].is_working);
    assert!(plan.member_group(exchange_ids[0], 0).is_some()); // r1
    assert!(plan.member_group(exchange_ids[0], 1).is_some()); // c1

    // "First update" at (exchange_ids[1], 0) is a Boundary — NEVER inside a work group.
    assert!(plan.member_group(exchange_ids[1], 0).is_none());

    // Group 2 spans r2 (110) through c2's result (120) = 10s.
    assert_eq!(plan.groups[1].anchor, (exchange_ids[1], 1));
    assert_eq!(plan.groups[1].duration, Duration::from_secs(10));
    assert!(!plan.groups[1].is_working);
    assert!(plan.member_group(exchange_ids[1], 1).is_some()); // r2
    assert!(plan.member_group(exchange_ids[1], 2).is_some()); // c2

    // "Verdict: replace with 8-line filter" at (exchange_ids[2], 0) is NEVER folded, even
    // though WaitForEvents and a trailing EventsFromAgents exchange follow it.
    assert!(plan.member_group(exchange_ids[2], 0).is_none());
}

#[test]
fn test_lone_reasoning_stays_standalone_singleton() {
    // Matches Factory's `isStandaloneSingleton`: a single reasoning message followed by text
    // renders as its own reasoning block rather than a "Worked for" wrapper.
    let conv = restored_conversation(vec![
        proto_user_query("u1", "req-1", "whats the verdict", 100),
        proto_reasoning("r1", "req-1", "Reflecting on progress", 101),
        proto_agent_output("t1", "req-1", "Verdict: do not land", 105),
    ]);
    let exchange_id = conv.root_task_exchanges().next().unwrap().id;
    let plan = compute_turn_work_plan_with(&conv, exchange_id, |_| false);

    assert!(plan.groups.is_empty());
    assert!(plan.member_group(exchange_id, 0).is_none());
    assert!(plan.member_group(exchange_id, 1).is_none());
}

#[test]
fn test_multi_exchange_work_run_collapses_into_single_group() {
    // Continuous tool calls across exchanges with no intervening text fold into one group.
    let conv = restored_conversation(vec![
        proto_user_query("u1", "req-1", "investigate", 100),
        proto_reasoning("r1", "req-1", "Step 1", 101),
        proto_run_shell_command("c1", "req-1", "call-1", "ls", 102),
        proto_shell_result("res1", "req-2", "call-1", 105),
        proto_reasoning("r2", "req-2", "Step 2", 106),
        proto_run_shell_command("c2", "req-2", "call-2", "pwd", 107),
        proto_shell_result("res2", "req-3", "call-2", 115),
        proto_agent_output("t1", "req-3", "All done.", 116),
    ]);
    let exchange_ids: Vec<_> = conv.root_task_exchanges().map(|e| e.id).collect();
    let plan = compute_turn_work_plan_with(&conv, exchange_ids[0], |_| false);

    assert_eq!(plan.groups.len(), 1);
    assert_eq!(plan.groups[0].anchor, (exchange_ids[0], 0));
    // Spans from r1 (101) to call-2's result (115) = 14s.
    assert_eq!(plan.groups[0].duration, Duration::from_secs(14));
    assert!(plan.member_group(exchange_ids[0], 0).is_some());
    assert!(plan.member_group(exchange_ids[0], 1).is_some());
    assert!(plan.member_group(exchange_ids[1], 0).is_some());
    assert!(plan.member_group(exchange_ids[1], 1).is_some());
    // Final answer stays visible.
    assert!(plan.member_group(exchange_ids[2], 0).is_none());
}

#[test]
fn test_blocked_action_breaks_out_of_work_group() {
    let conv = restored_conversation(vec![
        proto_user_query("u1", "req-1", "run deploy", 100),
        proto_reasoning("r1", "req-1", "Checking", 101),
        proto_run_shell_command("c1", "req-1", "call-1", "ls", 102),
        proto_run_shell_command("c2", "req-1", "call-2", "rm -rf /tmp/foo", 103),
    ]);
    let exchange_id = conv.root_task_exchanges().next().unwrap().id;
    let plan = compute_turn_work_plan_with(&conv, exchange_id, |msg| &*msg.id == "c2");

    // r1 + c1 fold into a group; blocked c2 breaks out and stays visible.
    assert_eq!(plan.groups.len(), 1);
    assert!(plan.member_group(exchange_id, 0).is_some());
    assert!(plan.member_group(exchange_id, 1).is_some());
    assert!(plan.member_group(exchange_id, 2).is_none());
}

#[test]
fn test_only_trailing_group_is_working_when_in_progress() {
    let mut conv = restored_conversation(vec![
        proto_user_query("u1", "req-1", "do work", 100),
        proto_run_shell_command("c1", "req-1", "call-1", "ls", 101),
        proto_shell_result("res1", "req-2", "call-1", 104),
        proto_agent_output("t1", "req-2", "Halfway there", 105),
        proto_run_shell_command("c2", "req-2", "call-2", "cargo test", 106),
        proto_shell_result("res2", "req-3", "call-2", 110),
        proto_reasoning("r3", "req-3", "Analyzing test output", 111),
    ]);
    conv.set_status_for_test(ConversationStatus::InProgress);
    let exchange_ids: Vec<_> = conv.root_task_exchanges().map(|e| e.id).collect();
    let plan = compute_turn_work_plan_with(&conv, exchange_ids[0], |_| false);

    assert_eq!(plan.groups.len(), 2);
    assert!(!plan.groups[0].is_working);
    assert!(plan.groups[1].is_working);
    assert!(!plan.has_active_work_group_anchored_on(exchange_ids[0]));
    assert!(plan.has_active_work_group_anchored_on(exchange_ids[1]));

    // WaitingForEvents and Blocked should NOT keep the work group ticking as Working.
    conv.set_status_for_test(ConversationStatus::WaitingForEvents);
    let waiting_plan = compute_turn_work_plan_with(&conv, exchange_ids[0], |_| false);
    assert!(!waiting_plan.groups[1].is_working);

    conv.set_status_for_test(ConversationStatus::Blocked {
        blocked_action: "command".to_string(),
    });
    let blocked_plan = compute_turn_work_plan_with(&conv, exchange_ids[0], |_| false);
    assert!(!blocked_plan.groups[1].is_working);
}

#[test]
fn test_preceded_by_collapsed_group_skips_hidden_and_respects_boundaries() {
    // Exchange 0: user query + cmd (group 0)
    // Exchange 1: hidden-only eventsFromAgents + waitForEvents
    // Exchange 2: tool result + cmd (group 0 continues) + Text (boundary at end of exchange)
    // Exchange 3: another exchange after the Text boundary
    let conv = restored_conversation(vec![
        proto_user_query("u1", "req-1", "check", 100),
        proto_run_shell_command("c1", "req-1", "call-1", "ls", 101),
        proto_events_from_agents("ev1", "req-2", 102),
        proto_wait_for_events("w1", "req-2", "wait-1", 103),
        proto_shell_result("res1", "req-3", "call-1", 104),
        proto_run_shell_command("c2", "req-3", "call-2", "pwd", 105),
        proto_agent_output("t1", "req-3", "Done checking", 106),
        proto_shell_result("res2", "req-4", "call-2", 108),
        proto_agent_output("t2", "req-4", "Follow-up note", 109),
    ]);
    let exchange_ids: Vec<_> = conv.root_task_exchanges().map(|e| e.id).collect();
    assert_eq!(exchange_ids.len(), 4);

    let plan = compute_turn_work_plan_with(&conv, exchange_ids[0], |_| false);
    assert_eq!(plan.groups.len(), 1);

    // Exchange 2 skips over hidden Exchange 1 and sees Exchange 0's collapsed group.
    assert!(plan.is_preceded_by_collapsed_group(exchange_ids[2], |_| false));
    assert!(!plan.is_preceded_by_collapsed_group(exchange_ids[2], |_| true));

    // Exchange 3 is preceded by Exchange 2 which ended on a Text boundary, NOT a collapsed group.
    assert!(!plan.is_preceded_by_collapsed_group(exchange_ids[3], |_| false));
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
