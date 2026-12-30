use super::*;

#[test]
fn observes_synthetic_recording_exit() {
    let (mut handle, exit_state) = RecordingHandle::new_test(1, 1);
    assert_eq!(handle.poll_exit(), None);

    *exit_state.lock().unwrap() = Some(RecordingExitKind::LimitReached);

    assert_eq!(handle.poll_exit(), Some(RecordingExitKind::LimitReached));
}

#[cfg(macos)]
#[tokio::test]
async fn trims_idle_gaps_without_overlays_or_speedup() {
    use tokio::process::Command;

    if Command::new("ffmpeg")
        .arg("-version")
        .output()
        .await
        .is_err()
    {
        eprintln!("skipped: ffmpeg is not available");
        return;
    }
    let root = std::env::temp_dir().join(format!("warp-smart-cut-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let input = root.join("source.mp4");
    let source = Command::new("ffmpeg")
        .args([
            "-y",
            "-f",
            "lavfi",
            "-i",
            "color=red:size=64x64:rate=4:duration=3",
            "-f",
            "lavfi",
            "-i",
            "color=black:size=64x64:rate=4:duration=4.75",
            "-f",
            "lavfi",
            "-i",
            "color=blue:size=64x64:rate=4:duration=2.25",
            "-filter_complex",
            "[0:v][1:v][2:v]concat=n=3:v=1:a=0",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
        ])
        .arg(&input)
        .output()
        .await
        .unwrap();
    assert!(
        source.status.success(),
        "{}",
        String::from_utf8_lossy(&source.stderr)
    );
    let entries = [(1, 2), (8, 9)].map(|(start, finish)| ActionLogEntry {
        offset: Duration::from_secs(start),
        finish_offset: Duration::from_secs(finish),
        labels: vec!["Return".to_string()],
        pointer_events: Vec::new(),
    });

    let output = post_process_recording(
        &input,
        &entries,
        (64, 64),
        Duration::from_secs(10),
        4,
        false,
    )
    .await
    .unwrap();

    assert_eq!(output, input.with_extension("cut.mp4"));
    assert_eq!(
        finalized_video_duration(&output).await.unwrap(),
        Duration::from_millis(4500)
    );
    let decoded = Command::new("ffmpeg")
        .args(["-i"])
        .arg(&output)
        .args(["-f", "rawvideo", "-pix_fmt", "rgb24", "pipe:1"])
        .output()
        .await
        .unwrap();
    assert!(
        decoded.status.success(),
        "{}",
        String::from_utf8_lossy(&decoded.stderr)
    );
    let frame_bytes = 64 * 64 * 3;
    assert_eq!(decoded.stdout.len(), 18 * frame_bytes);
    for (index, frame) in decoded.stdout.chunks_exact(frame_bytes).enumerate() {
        let expected = if index < 9 {
            [255_i16, 0, 0]
        } else {
            [0, 0, 255]
        };
        for pixel in frame.as_chunks::<3>().0 {
            assert!(
                pixel
                    .iter()
                    .zip(expected)
                    .all(|(&value, expected)| (i16::from(value) - expected).abs() < 10),
                "frame {index} contains idle or overlay pixels: {pixel:?}"
            );
        }
    }
    assert!(input.exists());
    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(linux)]
#[test]
fn removes_unclaimed_output_when_handle_is_dropped() {
    let path =
        std::env::temp_dir().join(format!("warp-recording-drop-test-{}", std::process::id()));
    std::fs::write(&path, b"video").unwrap();
    let handle = RecordingHandle {
        width: 1,
        height: 1,
        capture_origin: Vector2I::new(0, 0),
        exit_state: Arc::new(Mutex::new(None)),
        path: path.clone(),
        started_at: instant::Instant::now(),
        process: None,
        cleanup_on_drop: true,
    };

    drop(handle);

    assert!(!path.exists());
}
#[cfg(windows)]
#[test]
fn removes_unclaimed_output_when_handle_is_dropped_windows() {
    let path =
        std::env::temp_dir().join(format!("warp-recording-drop-test-{}", std::process::id()));
    let log_path = path.with_extension("log");
    std::fs::write(&path, b"video").unwrap();
    std::fs::write(&log_path, b"log").unwrap();
    let handle = RecordingHandle {
        width: 1,
        height: 1,
        capture_origin: Vector2I::new(0, 0),
        exit_state: Arc::new(Mutex::new(None)),
        path: path.clone(),
        started_at: instant::Instant::now(),
        process: None,
        cleanup_on_drop: true,
    };

    drop(handle);

    assert!(!path.exists());
    assert!(!log_path.exists());
}

#[cfg(macos)]
#[test]
fn removes_unclaimed_output_when_handle_is_dropped_macos() {
    // Mirrors the Linux drop test: the macOS `Drop` impl (widened to
    // `any(linux, macos)`) must remove a handle's partial output when it is
    // abandoned without `Recorder::stop`.
    let path =
        std::env::temp_dir().join(format!("warp-recording-drop-test-{}", std::process::id()));
    std::fs::write(&path, b"video").unwrap();
    let handle = RecordingHandle {
        width: 1,
        height: 1,
        capture_origin: Vector2I::new(0, 0),
        exit_state: Arc::new(Mutex::new(None)),
        path: path.clone(),
        started_at: instant::Instant::now(),
        process: None,
        native: None,
        cleanup_on_drop: true,
    };

    drop(handle);

    assert!(!path.exists());
}

#[cfg(macos)]
#[tokio::test]
async fn start_reports_unsupported_when_ffmpeg_absent() {
    // The stable macOS sidecar ships without ffmpeg, so `Recorder::start` must
    // fail fast with `RecordingError::Environment` naming ffmpeg rather than
    // silently producing nothing. Force ffmpeg to be unresolvable for this spawn
    // by pointing PATH at an empty directory; `main_display_dimensions` uses
    // CoreGraphics (not PATH), so it is unaffected. Mutates the process env, so
    // run under `cargo nextest` (process-per-test) or in isolation.
    // SAFETY: these env mutations are process-local; this test runs in process
    // isolation under `cargo nextest`, so no other task observes them.
    unsafe {
        std::env::remove_var("WARP_MOCK_RECORDER");
    }
    let saved_path = std::env::var_os("PATH");
    unsafe {
        std::env::set_var("PATH", "/var/empty");
    }

    // Drive the real macOS recorder directly rather than `create_recorder()`: the
    // latter routes to the noop recorder under the `test-util` feature
    // (auto-enabled by the crate's `[dev-dependencies]` self-reference), whose
    // "video recording is not supported on this platform" error never names
    // ffmpeg — so the assertion below would fail on a macOS runner and the test
    // could not verify spec criterion 3. `imp` is `mac::recording::Recorder` on
    // macOS (the `noop as imp` alias is only set for non-mac/linux/windows
    // targets), so this exercises the real ffmpeg-absent path.
    let result = crate::imp::Recorder::new()
        .start(RecordingConfig::default())
        .await;

    if let Some(path) = saved_path {
        // SAFETY: process-local env restore under an isolated test process.
        unsafe {
            std::env::set_var("PATH", path);
        }
    }

    let err = result
        .err()
        .expect("expected RecordingError::Environment when ffmpeg is not on PATH");
    match err {
        // A headless macOS host has no display, so `main_display_dimensions`
        // returns (0, 0) and `start` errors before ffmpeg is ever invoked. The
        // feature requires a display and the target macOS runners (Namespace VMs
        // / GitHub Actions macOS) have one; skip rather than false-fail on a
        // host that can't exercise the ffmpeg-absent path.
        RecordingError::Environment { reason } if reason.contains("invalid display dimensions") => {
            eprintln!("skipped: no display on this host ({reason})");
            return;
        }
        RecordingError::Environment { reason } => {
            assert!(
                reason.contains("ffmpeg"),
                "expected the error to name ffmpeg, got: {reason}"
            );
        }
        other => panic!("expected RecordingError::Environment, got {other:?}"),
    }
}

#[test]
fn termination_reasons_explain_why_the_recording_stopped() {
    assert_eq!(
        RecordingFinalizeReason::StoppedByAgent
            .termination_reason(RecordingCompletionStatus::Completed),
        "Stopped by agent"
    );
    assert_eq!(
        RecordingFinalizeReason::StoppedByAgent
            .termination_reason(RecordingCompletionStatus::StoppedEarly),
        "Recording stopped before the agent requested it"
    );
    assert_eq!(
        RecordingFinalizeReason::RunEnded.termination_reason(RecordingCompletionStatus::Completed),
        "Finalized because the agent run ended without stopping the recording"
    );
    assert_eq!(
        RecordingFinalizeReason::TargetUnavailable
            .termination_reason(RecordingCompletionStatus::StoppedEarly),
        "The selected window closed or became unavailable for capture; \
         the recording was not widened to the screen"
    );
}
