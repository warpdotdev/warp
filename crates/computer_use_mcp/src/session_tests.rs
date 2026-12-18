use std::path::Path;

use computer_use::{Action, Key, MouseButton, Vector2I};

use super::*;
use crate::coords::{Point, ScreenGeometry};
use crate::keys::{KeyDialect, parse_chord};
use crate::test_util::{FakeActorLog, FakeRecorder, synthetic_screenshot, test_config};
use crate::{RecordingDestination, ScreenshotDestination};

fn session(log: &FakeActorLog) -> Session {
    Session::new(test_config(), log.factory(), Box::new(FakeRecorder))
}

fn full_screen_geometry() -> ScreenGeometry {
    let constraints = test_config().image_constraints;
    ScreenGeometry::from_screenshot(
        &synthetic_screenshot(constraints.screenshot_params(None)),
        constraints,
    )
}

fn click(x: i32, y: i32) -> ToolRequest {
    ToolRequest::Click {
        at: Point { x, y },
        button: MouseButton::Left,
        count: 1,
        modifiers: None,
    }
}

#[tokio::test]
async fn first_coordinate_tool_captures_the_screen_to_learn_its_geometry() {
    let log = FakeActorLog::default();
    let mut session = session(&log);
    session.handle(click(100, 200), true).await.unwrap();

    let batches = log.batches();
    assert_eq!(batches.len(), 2);
    assert!(batches[0].actions.is_empty());
    assert!(batches[0].screenshot_params.is_some());
    assert_eq!(
        batches[1].actions[0].action,
        Action::MouseDown {
            button: MouseButton::Left,
            at: Some(
                full_screen_geometry()
                    .to_native(Point { x: 100, y: 200 })
                    .unwrap()
            ),
        }
    );
}

#[tokio::test]
async fn screenshots_describe_their_size_and_return_the_image() {
    let log = FakeActorLog::default();
    let output = session(&log)
        .handle(ToolRequest::Screenshot, true)
        .await
        .unwrap();
    let (width, height) = full_screen_geometry().image_size();
    assert!(
        output.text.starts_with(&format!(
            "Screenshot is {width}x{height} px (native screen 2940x1912 px)"
        )),
        "{}",
        output.text
    );
    assert!(output.image.is_some());
}

#[tokio::test]
async fn input_returns_a_screenshot_unless_opted_out() {
    let log = FakeActorLog::default();
    let mut session = session(&log);
    session.handle(ToolRequest::Screenshot, true).await.unwrap();

    let with_screenshot = session.handle(click(1, 1), true).await.unwrap();
    assert!(with_screenshot.image.is_some());
    assert_eq!(with_screenshot.text, "Left click at (1, 1).");

    let without_screenshot = session.handle(click(1, 1), false).await.unwrap();
    assert!(without_screenshot.image.is_none());
    assert!(log.batches().last().unwrap().screenshot_params.is_none());
}

#[tokio::test]
async fn zoom_does_not_change_the_coordinate_space() {
    let log = FakeActorLog::default();
    let mut session = session(&log);
    session.handle(ToolRequest::Screenshot, true).await.unwrap();
    let zoom = session
        .handle(
            ToolRequest::Zoom {
                top_left: Point { x: 0, y: 0 },
                bottom_right: Point { x: 50, y: 50 },
            },
            false,
        )
        .await
        .unwrap();
    assert!(
        zoom.text
            .contains("coordinates still refer to the last full screenshot")
    );
    assert!(
        log.batches()
            .last()
            .unwrap()
            .screenshot_params
            .unwrap()
            .region
            .is_some(),
        "zoom should capture a region"
    );

    session.handle(click(100, 200), false).await.unwrap();
    assert_eq!(
        log.batches().last().unwrap().actions[0].action,
        Action::MouseDown {
            button: MouseButton::Left,
            at: Some(
                full_screen_geometry()
                    .to_native(Point { x: 100, y: 200 })
                    .unwrap()
            ),
        }
    );
}

#[tokio::test]
async fn the_actor_is_reused_across_calls() {
    let log = FakeActorLog::default();
    let mut session = session(&log);
    session.handle(ToolRequest::Screenshot, true).await.unwrap();
    session.handle(click(1, 1), true).await.unwrap();
    session
        .handle(
            ToolRequest::TypeText {
                text: "hi".to_owned(),
            },
            true,
        )
        .await
        .unwrap();
    assert_eq!(log.actors_created(), 1);
}

#[tokio::test]
async fn failed_input_releases_pressed_keys() {
    let log = FakeActorLog::default();
    let mut session = session(&log);
    log.fail_next_input("display went away");
    let error = session
        .handle(
            ToolRequest::Key {
                keys: "ctrl+c".to_owned(),
                repeat: 1,
            },
            true,
        )
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "Computer use failed: display went away");

    let release = log.batches().last().unwrap().clone();
    let released: Vec<_> = release
        .actions
        .into_iter()
        .map(|targeted| targeted.action)
        .collect();
    let control =
        parse_chord("ctrl", KeyPlatform::current(), KeyDialect::Anthropic).unwrap()[0].clone();
    assert_eq!(
        released,
        vec![
            Action::KeyUp {
                key: Key::Char('c')
            },
            Action::KeyUp { key: control },
        ]
    );
}

fn last_batch_actions(log: &FakeActorLog) -> Vec<Action> {
    log.batches()
        .last()
        .unwrap()
        .actions
        .iter()
        .map(|targeted| targeted.action.clone())
        .collect()
}

#[tokio::test]
async fn failed_drag_releases_the_mouse_button_and_modifiers() {
    let log = FakeActorLog::default();
    let mut session = session(&log);
    session
        .handle(ToolRequest::Screenshot, false)
        .await
        .unwrap();
    log.fail_next_input("mouse move timed out");
    session
        .handle(
            ToolRequest::Drag {
                from: Point { x: 10, y: 10 },
                to: Point { x: 50, y: 50 },
                button: MouseButton::Left,
                modifiers: Some("shift".to_owned()),
            },
            false,
        )
        .await
        .unwrap_err();

    let shift =
        parse_chord("shift", KeyPlatform::current(), KeyDialect::Anthropic).unwrap()[0].clone();
    assert_eq!(
        last_batch_actions(&log),
        vec![
            Action::MouseUp {
                button: MouseButton::Left
            },
            Action::KeyUp { key: shift },
        ]
    );
    let batches = log.batches().len();
    session.release_held_input().await;
    assert_eq!(log.batches().len(), batches, "nothing is left held");
}

#[tokio::test]
async fn a_held_mouse_button_is_released_when_the_session_ends() {
    let log = FakeActorLog::default();
    let mut session = session(&log);
    session
        .handle(
            ToolRequest::MouseDown {
                at: None,
                button: MouseButton::Left,
            },
            false,
        )
        .await
        .unwrap();

    session.release_held_input().await;
    assert_eq!(
        last_batch_actions(&log),
        vec![Action::MouseUp {
            button: MouseButton::Left
        }]
    );

    let batches = log.batches().len();
    session.release_held_input().await;
    assert_eq!(log.batches().len(), batches, "input is released only once");
}

#[tokio::test]
async fn completed_input_leaves_nothing_to_release() {
    let log = FakeActorLog::default();
    let mut session = session(&log);
    session
        .handle(
            ToolRequest::MouseDown {
                at: None,
                button: MouseButton::Left,
            },
            false,
        )
        .await
        .unwrap();
    session
        .handle(
            ToolRequest::MouseUp {
                button: MouseButton::Left,
            },
            false,
        )
        .await
        .unwrap();
    session.handle(click(5, 5), false).await.unwrap();

    let batches = log.batches().len();
    session.release_held_input().await;
    assert_eq!(log.batches().len(), batches);
}

#[tokio::test]
async fn cursor_position_is_reported_in_screenshot_coordinates() {
    let log = FakeActorLog::default();
    let output = session(&log)
        .handle(ToolRequest::CursorPosition, false)
        .await
        .unwrap();
    let expected = full_screen_geometry().to_model(Vector2I::new(1470, 956));
    assert_eq!(
        output.text,
        serde_json::json!({ "x": expected.x, "y": expected.y }).to_string()
    );
    assert!(output.image.is_none());
}

fn recording_session(log: &FakeActorLog, recordings: &Path) -> Session {
    let config = ComputerUseMcpConfig {
        recording: Some(RecordingDestination::Directory(recordings.to_owned())),
        ..test_config()
    };
    Session::new(config, log.factory(), Box::new(FakeRecorder))
}

fn start_recording() -> SessionCommand {
    SessionCommand::StartRecording {
        title: Some("Demo".to_owned()),
        description: None,
    }
}

fn stop_recording(recording_id: &str, discard: bool) -> SessionCommand {
    SessionCommand::StopRecording {
        recording_id: recording_id.to_owned(),
        discard,
    }
}

#[tokio::test]
async fn recording_requires_a_destination() {
    let log = FakeActorLog::default();
    let error = session(&log).execute(start_recording()).await.unwrap_err();
    assert_eq!(error.to_string(), "Recording is disabled.");
}

#[tokio::test]
async fn input_is_logged_while_recording() {
    let log = FakeActorLog::default();
    let recordings = tempfile::tempdir().unwrap();
    let mut session = recording_session(&log, recordings.path());

    let started = session.execute(start_recording()).await.unwrap();
    assert_eq!(
        started.text,
        serde_json::json!({ "recording_id": "recording-1", "width_px": 1920, "height_px": 1080 })
            .to_string()
    );
    let already_started = session.execute(start_recording()).await.unwrap_err();
    assert!(already_started.to_string().contains("already in progress"));

    session.handle(ToolRequest::Screenshot, true).await.unwrap();
    session
        .handle(
            ToolRequest::Key {
                keys: "ctrl+s".to_owned(),
                repeat: 1,
            },
            true,
        )
        .await
        .unwrap();
    log.fail_next_input("display went away");
    session.handle(click(1, 1), true).await.unwrap_err();

    let recorded: Vec<_> = log.batches().iter().map(|batch| batch.recorded).collect();
    // The screenshot isn't input and the release after the failed click isn't the model's, so
    // only the key press and the click are recorded.
    assert_eq!(recorded, [false, true, true, false]);
    let actions = session.active_recording().unwrap().action_log.entries();
    let [entry] = actions else {
        panic!("only the successful key press should be logged, got {actions:?}");
    };
    assert_eq!(entry.labels, ["ctrl+s"]);
}

#[tokio::test]
async fn stopping_requires_the_recording_id_and_can_discard() {
    let log = FakeActorLog::default();
    let recordings = tempfile::tempdir().unwrap();
    let mut session = recording_session(&log, recordings.path());
    session.execute(start_recording()).await.unwrap();

    let wrong_id = session
        .execute(stop_recording("recording-7", false))
        .await
        .unwrap_err();
    assert_eq!(
        wrong_id.to_string(),
        "No recording has ID \"recording-7\"; the recording in progress is \"recording-1\"."
    );
    assert!(session.active_recording().is_some());

    let discarded = session
        .execute(stop_recording("recording-1", true))
        .await
        .unwrap();
    assert_eq!(discarded.text, r#"{"status":"discarded"}"#);
    assert!(session.active_recording().is_none());
    assert_eq!(
        session
            .execute(stop_recording("recording-1", false))
            .await
            .unwrap_err()
            .to_string(),
        "No recording is in progress."
    );
}

#[tokio::test]
async fn failing_to_stop_a_recording_ends_it() {
    let log = FakeActorLog::default();
    let recordings = tempfile::tempdir().unwrap();
    let mut session = recording_session(&log, recordings.path());
    session.execute(start_recording()).await.unwrap();

    let error = session
        .execute(stop_recording("recording-1", false))
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Failed to stop the recording: Recording failed to finalize: test recordings have no video"
    );
    assert!(session.active_recording().is_none());
    assert!(session.finish_recording().await.is_none());
}

fn report_screenshot() -> SessionCommand {
    SessionCommand::ReportScreenshot {
        description: "Settings page".to_owned(),
    }
}

fn reporting_session(log: &FakeActorLog, cli: &Path) -> Session {
    let config = ComputerUseMcpConfig {
        screenshots: Some(ScreenshotDestination {
            cli: cli.to_owned(),
            run_id: "run-1".to_owned(),
        }),
        ..test_config()
    };
    Session::new(config, log.factory(), Box::new(FakeRecorder))
}

#[tokio::test]
async fn reporting_a_screenshot_requires_a_run() {
    let log = FakeActorLog::default();
    let mut session = session(&log);
    session.handle(ToolRequest::Screenshot, true).await.unwrap();

    let error = session.execute(report_screenshot()).await.unwrap_err();

    assert_eq!(error.to_string(), "Reporting screenshots is disabled.");
}

#[tokio::test]
async fn reporting_before_any_image_was_returned_finds_no_screenshot() {
    let log = FakeActorLog::default();
    let mut session = reporting_session(&log, Path::new("/nonexistent/oz"));
    // The click captures the screen to learn its geometry, but returns no image to the model.
    session.handle(click(1, 1), false).await.unwrap();

    let error = session.execute(report_screenshot()).await.unwrap_err();

    assert_eq!(
        error.to_string(),
        "No screenshot found: no tool call in this session has returned an image yet. Take a \
         screenshot, then report it."
    );
}

#[cfg(unix)]
#[tokio::test]
async fn reporting_publishes_the_last_image_returned_even_from_zoom() {
    use crate::test_util::{REGION_IMAGE, REPORT_SCREENSHOT_CLI_BODY, fake_cli};

    let temp = tempfile::tempdir().unwrap();
    let cli = fake_cli(temp.path(), REPORT_SCREENSHOT_CLI_BODY);
    let log = FakeActorLog::default();
    let mut session = reporting_session(&log, &cli);
    session.handle(ToolRequest::Screenshot, true).await.unwrap();
    session
        .handle(
            ToolRequest::Zoom {
                top_left: Point { x: 0, y: 0 },
                bottom_right: Point { x: 50, y: 50 },
            },
            false,
        )
        .await
        .unwrap();
    // A call that returns no image leaves the zoom as the last image the model saw.
    session.handle(click(1, 1), false).await.unwrap();

    let reported = session.execute(report_screenshot()).await.unwrap();

    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&reported.text).unwrap(),
        serde_json::json!({ "status": "uploaded", "artifact_uid": "artifact-123" })
    );
    assert!(reported.image.is_none());
    assert_eq!(
        std::fs::read(temp.path().join("reported-image")).unwrap(),
        REGION_IMAGE
    );
}

#[tokio::test]
async fn narration_is_scoped_to_one_capture() {
    let log = FakeActorLog::default();
    let dir = tempfile::tempdir().unwrap();
    let mut s = recording_session(&log, dir.path());
    let cue = || SessionCommand::Narrate {
        text: " Hello ".into(),
    };
    assert!(s.execute(cue()).await.is_err());
    s.execute(start_recording()).await.unwrap();
    let result = s.execute(cue()).await.unwrap();
    let actions = &s.active_recording().unwrap().action_log;
    assert!(actions.entries().is_empty());
    assert_eq!(actions.narration()[0].text, "Hello");
    assert_eq!(
        result.text,
        serde_json::json!({"offset_ms": actions.narration()[0].offset.as_millis()}).to_string()
    );
    s.execute(stop_recording("recording-1", true))
        .await
        .unwrap();
    assert!(s.execute(cue()).await.is_err());
    s.execute(start_recording()).await.unwrap();
    assert!(
        s.active_recording()
            .unwrap()
            .action_log
            .narration()
            .is_empty()
    );
    assert!(
        s.execute(stop_recording("recording-2", false))
            .await
            .is_err()
    );
    assert!(s.execute(cue()).await.is_err());
}
