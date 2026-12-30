use std::path::Path;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use rmcp::model::{CallToolRequestParams, CallToolResult};
use rmcp::service::{RoleClient, RunningService};
use rmcp::{ServiceError, ServiceExt};
use serde_json::{Value, json};

use super::*;
use crate::test_util::{FULL_SCREEN_IMAGE, FakeActorLog, FakeRecorder, test_config};
use crate::{RecordingDestination, ScreenshotDestination};

async fn connect(log: &FakeActorLog) -> RunningService<RoleClient, ()> {
    connect_with_config(test_config(), log).await
}

async fn connect_with_config(
    config: ComputerUseMcpConfig,
    log: &FakeActorLog,
) -> RunningService<RoleClient, ()> {
    let (client_stream, server_stream) = tokio::io::duplex(1 << 20);
    let server = ComputerUseMcpServer::with_platform(config, log.factory(), Box::new(FakeRecorder));
    tokio::spawn(async move {
        let running = server.serve(server_stream).await.unwrap();
        running.waiting().await.unwrap();
    });
    ().serve(client_stream).await.unwrap()
}

async fn call(
    client: &RunningService<RoleClient, ()>,
    tool: &'static str,
    arguments: Value,
) -> Result<CallToolResult, ServiceError> {
    let Value::Object(arguments) = arguments else {
        panic!("tool arguments must be an object");
    };
    client
        .call_tool(CallToolRequestParams::new(tool).with_arguments(arguments))
        .await
}

fn text(result: &CallToolResult) -> &str {
    &result.content[0].as_text().expect("text content").text
}

#[tokio::test]
async fn lists_every_tool() {
    let client = connect(&FakeActorLog::default()).await;
    let mut names: Vec<_> = client
        .list_all_tools()
        .await
        .unwrap()
        .into_iter()
        .map(|tool| tool.name.to_string())
        .collect();
    names.sort();
    assert_eq!(
        names,
        [
            "click",
            "cursor_position",
            "drag",
            "key",
            "mouse_down",
            "mouse_move",
            "mouse_up",
            "screenshot",
            "scroll",
            "type_text",
            "wait",
            "zoom",
        ]
    );
}

#[tokio::test]
async fn recording_tools_are_listed_when_recording_is_enabled() {
    let config = ComputerUseMcpConfig {
        recording: Some(RecordingDestination::Directory(std::env::temp_dir())),
        ..test_config()
    };
    let client = connect_with_config(config, &FakeActorLog::default()).await;
    let names: Vec<_> = client
        .list_all_tools()
        .await
        .unwrap()
        .into_iter()
        .map(|tool| tool.name.to_string())
        .collect();
    assert!(names.contains(&"start_recording".to_owned()));
    assert!(names.contains(&"stop_recording".to_owned()));
    assert!(!names.contains(&"narrate".to_owned()));
}

fn reporting_config(cli: &Path) -> ComputerUseMcpConfig {
    ComputerUseMcpConfig {
        screenshots: Some(ScreenshotDestination {
            cli: cli.to_owned(),
            run_id: "run-1".to_owned(),
        }),
        ..test_config()
    }
}

#[tokio::test]
async fn report_screenshot_is_listed_when_there_is_a_run_to_publish_to() {
    let config = reporting_config(Path::new("/nonexistent/oz"));
    let client = connect_with_config(config, &FakeActorLog::default()).await;
    let names: Vec<_> = client
        .list_all_tools()
        .await
        .unwrap()
        .into_iter()
        .map(|tool| tool.name.to_string())
        .collect();
    assert!(names.contains(&"report_screenshot".to_owned()));
}

/// Transcript viewers outside this repository title tool calls from these names, so renaming
/// a tool or an argument means updating `tool_contract.json` and those viewers together.
#[tokio::test]
async fn tools_match_the_published_contract() {
    let config = ComputerUseMcpConfig {
        narration_enabled: true,
        recording: Some(RecordingDestination::OzRun {
            cli: "/nonexistent/oz".into(),
            run_id: "run-1".into(),
        }),
        ..reporting_config(Path::new("/nonexistent/oz"))
    };
    let client = connect_with_config(config, &FakeActorLog::default()).await;
    let sorted_strings = |value: Option<&Value>, read: fn(&Value) -> Vec<String>| {
        let mut strings = value.map(read).unwrap_or_default();
        strings.sort();
        strings
    };
    let tools: serde_json::Map<String, Value> = client
        .list_all_tools()
        .await
        .unwrap()
        .into_iter()
        .map(|tool| {
            let arguments = sorted_strings(tool.input_schema.get("properties"), |properties| {
                properties
                    .as_object()
                    .map(|properties| properties.keys().cloned().collect())
                    .unwrap_or_default()
            });
            let required = sorted_strings(tool.input_schema.get("required"), |required| {
                required
                    .as_array()
                    .map(|names| {
                        names
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default()
            });
            (
                tool.name.to_string(),
                json!({ "arguments": arguments, "required": required }),
            )
        })
        .collect();
    let server = client
        .peer_info()
        .and_then(|info| info.server_info.clone())
        .expect("server info")
        .name;
    let contract: Value = serde_json::from_str(include_str!("../tool_contract.json")).unwrap();
    assert_eq!(json!({ "server": server, "tools": tools }), contract);
}

#[tokio::test]
async fn click_requires_coordinates() {
    let client = connect(&FakeActorLog::default()).await;
    let tools = client.list_all_tools().await.unwrap();
    let click = tools.iter().find(|tool| tool.name == "click").unwrap();
    assert_eq!(click.input_schema.get("required"), Some(&json!(["x", "y"])));
}

#[tokio::test]
async fn screenshot_returns_text_and_a_png() {
    let client = connect(&FakeActorLog::default()).await;
    let result = call(&client, "screenshot", json!({})).await.unwrap();
    assert_eq!(result.is_error, Some(false));
    assert!(text(&result).starts_with("Screenshot is "));
    let image = result.content[1].as_image().expect("image content");
    assert_eq!(image.mime_type, "image/png");
    assert_eq!(STANDARD.decode(&image.data).unwrap(), FULL_SCREEN_IMAGE);
}

#[tokio::test]
async fn reporting_without_a_screenshot_is_a_tool_error() {
    let config = reporting_config(Path::new("/nonexistent/oz"));
    let client = connect_with_config(config, &FakeActorLog::default()).await;
    let result = call(
        &client,
        "report_screenshot",
        json!({ "description": "Settings page" }),
    )
    .await
    .unwrap();
    assert_eq!(result.is_error, Some(true));
    assert!(text(&result).starts_with("No screenshot found"));
}

#[cfg(unix)]
#[tokio::test]
async fn report_screenshot_publishes_the_image_the_screenshot_tool_returned() {
    use crate::test_util::{REPORT_SCREENSHOT_CLI_BODY, fake_cli};

    let temp = tempfile::tempdir().unwrap();
    let cli = fake_cli(temp.path(), REPORT_SCREENSHOT_CLI_BODY);
    let client = connect_with_config(reporting_config(&cli), &FakeActorLog::default()).await;
    let screenshot = call(&client, "screenshot", json!({})).await.unwrap();
    let returned = screenshot.content[1].as_image().expect("image content");

    let result = call(
        &client,
        "report_screenshot",
        json!({ "description": "Settings page" }),
    )
    .await
    .unwrap();

    assert_eq!(result.is_error, Some(false));
    assert_eq!(result.content.len(), 1, "the result is text only");
    assert_eq!(
        serde_json::from_str::<Value>(text(&result)).unwrap(),
        json!({ "status": "uploaded", "artifact_uid": "artifact-123" })
    );
    assert_eq!(
        std::fs::read(temp.path().join("reported-image")).unwrap(),
        STANDARD.decode(&returned.data).unwrap()
    );
}

#[tokio::test]
async fn invalid_keys_are_tool_errors() {
    let client = connect(&FakeActorLog::default()).await;
    let result = call(&client, "key", json!({ "keys": "BackSpace BackSpace" }))
        .await
        .unwrap();
    assert_eq!(result.is_error, Some(true));
    assert!(text(&result).contains("is not a valid key"));
}

#[tokio::test]
async fn out_of_bounds_clicks_are_tool_errors() {
    let client = connect(&FakeActorLog::default()).await;
    let result = call(&client, "click", json!({ "x": 100000, "y": 5 }))
        .await
        .unwrap();
    assert_eq!(result.is_error, Some(true));
    assert!(text(&result).contains("is outside the"));
}

#[tokio::test]
async fn partial_mouse_down_coordinates_are_tool_errors() {
    let log = FakeActorLog::default();
    let client = connect(&log).await;
    let result = call(&client, "mouse_down", json!({ "x": 5 }))
        .await
        .unwrap();
    assert_eq!(result.is_error, Some(true));
    assert!(log.batches().is_empty());
}

#[tokio::test]
async fn malformed_arguments_are_tool_errors() {
    let client = connect(&FakeActorLog::default()).await;
    let result = call(&client, "click", json!({ "x": "left", "y": 5 }))
        .await
        .unwrap();
    assert_eq!(result.is_error, Some(true));
    assert!(text(&result).contains("failed to deserialize parameters"));
}

#[tokio::test]
async fn cloud_recording_without_narration_keeps_video_tools() {
    let config = ComputerUseMcpConfig {
        recording: Some(RecordingDestination::OzRun {
            cli: "/nonexistent/oz".into(),
            run_id: "run-1".into(),
        }),
        ..test_config()
    };
    let client = connect_with_config(config, &FakeActorLog::default()).await;
    let tools = client.list_all_tools().await.unwrap();
    assert!(tools.iter().any(|t| t.name == "start_recording"));
    assert!(!tools.iter().any(|t| t.name == "narrate"));
}
