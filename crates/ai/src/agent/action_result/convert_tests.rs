use prost::Message as _;
use serde_json::{Value, json};
use warp_multi_agent_api::call_mcp_tool_result::{self, success};
use warp_multi_agent_api::mcp_resource_content;
use warp_terminal::event::ObservedExitStatus;

use super::*;

fn convert_mcp_success(response: Value) -> Vec<success::Result> {
    let result = serde_json::from_value(response).expect("valid MCP response");
    let result =
        api::request::input::tool_call_result::Result::try_from(CallMCPToolResult::Success {
            result,
        })
        .expect("MCP response should convert");
    let api::request::input::tool_call_result::Result::CallMcpTool(result) = result else {
        panic!("expected MCP tool result");
    };
    let Some(call_mcp_tool_result::Result::Success(success)) = result.result else {
        panic!("expected successful MCP tool result");
    };
    success.results
}

#[test]
fn mcp_success_preserves_structured_records_alongside_content() {
    let records = json!({"runs": [{"id": "example-run-1"}, {"id": "example-run-2"}]});
    let results = convert_mcp_success(json!({
        "content": [
            {"type": "text", "text": "Found two runs."},
            {"type": "image", "data": "aW1hZ2U=", "mimeType": "image/png"},
            {"type": "resource", "resource": {
                "uri": "test://run-log", "text": "Complete", "mimeType": "text/plain"
            }}
        ],
        "structuredContent": records,
    }));

    use success::result::{Image, Result, Text};
    let [summary, image, resource, structured] = results.as_slice() else {
        panic!("expected four results, got {results:?}");
    };
    assert_eq!(
        summary.result,
        Some(Result::Text(Text {
            text: "Found two runs.".into(),
        })),
    );
    assert_eq!(
        image.result,
        Some(Result::Image(Image {
            data: b"aW1hZ2U=".to_vec(),
            mime_type: "image/png".into(),
        })),
    );
    assert_eq!(
        resource.result,
        Some(Result::Resource(api::McpResourceContent {
            uri: "test://run-log".into(),
            content_type: Some(mcp_resource_content::ContentType::Text(
                mcp_resource_content::Text {
                    content: "Complete".into(),
                    mime_type: "text/plain".into(),
                },
            )),
        })),
    );
    let Some(Result::Text(text)) = &structured.result else {
        panic!("expected structured records as text");
    };
    assert_eq!(serde_json::from_str::<Value>(&text.text).unwrap(), records);
}

#[test]
fn mcp_success_with_only_structured_content_produces_a_text_result() {
    let results = convert_mcp_success(json!({
        "content": [],
        "structuredContent": {"id": "example-run-1"},
    }));

    assert_eq!(
        results,
        vec![success::Result {
            result: Some(success::result::Result::Text(success::result::Text {
                text: r#"{"id":"example-run-1"}"#.into(),
            })),
        }],
    );
}

#[test]
fn terminal_busy_is_a_recoverable_serialized_tool_error() {
    let result = RequestCommandOutputResult::TerminalBusy {
        command: "ls".into(),
        block_id: "running-command".to_owned().into(),
    };
    let action_result = AIAgentActionResultType::RequestCommandOutput(result.clone());
    assert!(action_result.is_failed());
    assert!(!action_result.is_successful());
    assert!(!action_result.is_cancelled());
    assert!(action_result.should_trigger_request_upon_completion());
    assert!(result.to_string().contains("not started"));
    let api::request::input::tool_call_result::Result::RunShellCommand(result) =
        api::request::input::tool_call_result::Result::try_from(result).unwrap()
    else {
        panic!("expected run-shell result");
    };
    assert_eq!(result.command, "ls");
    assert!(matches!(result.result,
        Some(api::run_shell_command_result::Result::TerminalBusy(busy))
            if busy.running_command_id == "running-command"));
}

#[test]
fn read_files_partial_success_converts_failed_files() {
    let result =
        api::request::input::tool_call_result::Result::try_from(ReadFilesResult::Success {
            files: vec![FileContext::new(
                "/tmp/success.txt".to_string(),
                AnyFileContent::StringContent("hello".to_string()),
                None,
                None,
            )],
            failed_files: vec![ReadFilesFailedFile {
                path: "/tmp/missing.txt".to_string(),
                message: "File not found or could not be read".to_string(),
            }],
        })
        .expect("read_files success should convert");

    let api::request::input::tool_call_result::Result::ReadFiles(result) = result else {
        panic!("expected read_files result");
    };

    let Some(api::read_files_result::Result::AnyFilesSuccess(success)) = result.result else {
        panic!("expected any files success result");
    };

    assert_eq!(success.files.len(), 1);
    assert_eq!(success.failed_reads.len(), 1);
    assert_eq!(success.failed_reads[0].path, "/tmp/missing.txt");
    assert_eq!(
        success.failed_reads[0].message,
        "File not found or could not be read"
    );
}

#[test]
fn ask_user_question_skipped_by_auto_approve_converts_to_skipped_answers() {
    let result = api::request::input::tool_call_result::Result::from(
        AskUserQuestionResult::SkippedByAutoApprove {
            question_ids: vec!["q1".to_string(), "q2".to_string()],
        },
    );

    let api::request::input::tool_call_result::Result::AskUserQuestion(result) = result else {
        panic!("expected ask_user_question result");
    };

    let Some(api::ask_user_question_result::Result::Success(success)) = result.result else {
        panic!("expected success result");
    };

    assert_eq!(success.answers.len(), 2);
    assert_eq!(success.answers[0].question_id, "q1");
    assert_eq!(success.answers[1].question_id, "q2");
    assert!(matches!(
        success.answers[0].answer,
        Some(AskUserQuestionAnswer::Skipped(()))
    ));
    assert!(matches!(
        success.answers[1].answer,
        Some(AskUserQuestionAnswer::Skipped(()))
    ));
}

fn converted_recovered_command(
    status: ObservedExitStatus,
    output: &str,
) -> api::ShellCommandFinished {
    let converted = api::request::input::tool_call_result::Result::try_from(
        RequestCommandOutputResult::ShellRecovered {
            block_id: BlockId::new(),
            command: "exit".to_owned(),
            output: output.to_owned(),
            status,
            restored_working_directory: "/home/agent".to_owned(),
            used_fallback_directory: false,
            start_ts: None,
            completed_ts: None,
        },
    )
    .expect("recovered result should convert");
    let api::request::input::tool_call_result::Result::RunShellCommand(result) = converted else {
        panic!("expected run shell command result");
    };
    let Some(api::run_shell_command_result::Result::CommandFinished(result)) = result.result else {
        panic!("expected completed shell command");
    };
    result
}
fn converted_read_recovered_command(
    status: ObservedExitStatus,
    output: &str,
) -> api::ShellCommandFinished {
    let converted = api::request::input::tool_call_result::Result::try_from(
        ReadShellCommandOutputResult::ShellRecovered {
            block_id: BlockId::new(),
            command: "exit".to_owned(),
            output: output.to_owned(),
            status,
            start_ts: None,
            completed_ts: None,
        },
    )
    .expect("recovered read result should convert");
    let api::request::input::tool_call_result::Result::ReadShellCommandOutput(result) = converted
    else {
        panic!("expected read shell command result");
    };
    let Some(api::read_shell_command_output_result::Result::CommandFinished(result)) =
        result.result
    else {
        panic!("expected completed shell command");
    };
    result
}

#[test]
fn recovered_signal_and_unavailable_never_report_success_on_the_wire() {
    for (status, expected_exit_code) in [
        (ObservedExitStatus::Signal(9), 137),
        (ObservedExitStatus::Unavailable, 1),
    ] {
        for result in [
            converted_recovered_command(status, ""),
            converted_read_recovered_command(status, ""),
        ] {
            assert_eq!(result.exit_code, expected_exit_code);
        }
    }
}

#[test]
fn recovered_nonzero_exit_code_is_serialized() {
    let result = converted_recovered_command(ObservedExitStatus::Code(42), "");

    assert_eq!(result.exit_code, 42);
    assert!(
        result
            .encode_to_vec()
            .windows(2)
            .any(|bytes| bytes == [0x10, 42])
    );
    let read_result = converted_read_recovered_command(ObservedExitStatus::Code(42), "");
    assert_eq!(read_result.exit_code, 42);
    assert!(
        read_result
            .encode_to_vec()
            .windows(2)
            .any(|bytes| bytes == [0x10, 42])
    );
}
