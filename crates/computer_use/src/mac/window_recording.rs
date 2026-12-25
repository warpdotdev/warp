use std::ffi::{CStr, CString, c_char, c_void};
use std::ptr::NonNull;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use instant::Instant;

use crate::{
    RecordingCompletionStatus, RecordingConfig, RecordingError, RecordingExitKind, RecordingHandle,
    RecordingOutput, Target, Vector2I,
};

const START_TIMEOUT: Duration = Duration::from_secs(15);
const STOP_TIMEOUT: Duration = Duration::from_secs(15);
const POLL_INTERVAL: Duration = Duration::from_millis(50);

#[repr(C)]
struct CaptureSnapshot {
    phase: u32,
    reason: u32,
    width: u32,
    height: u32,
    error: [c_char; 512],
    duration: f64,
}

unsafe extern "C" {
    fn warp_window_capture_start(
        output: *const c_char,
        window_id: u32,
        pid: i32,
        fps: u32,
        duration: f64,
        max_size: u64,
    ) -> *mut c_void;
    fn warp_window_capture_snapshot(handle: *mut c_void, result: *mut CaptureSnapshot);
    fn warp_window_capture_stop(handle: *mut c_void);
    fn warp_window_capture_dispose(handle: *mut c_void);
}

pub(crate) struct NativeRecording(NonNull<c_void>);

// The bridge serializes every operation, including destruction, on its private dispatch queue.
unsafe impl Send for NativeRecording {}
unsafe impl Sync for NativeRecording {}

impl NativeRecording {
    fn snapshot(&self) -> CaptureSnapshot {
        let mut snapshot = CaptureSnapshot {
            phase: 0,
            reason: 0,
            width: 0,
            height: 0,
            error: [0; 512],
            duration: 0.0,
        };
        unsafe { warp_window_capture_snapshot(self.0.as_ptr(), &mut snapshot) };
        snapshot
    }

    pub(crate) fn poll_exit(&self) -> Option<RecordingExitKind> {
        let snapshot = self.snapshot();
        if snapshot.phase < 2 {
            return None;
        }
        match snapshot.reason {
            1 => Some(RecordingExitKind::LimitReached),
            2 => Some(RecordingExitKind::TargetUnavailable),
            3 => Some(RecordingExitKind::Crashed),
            _ => None,
        }
    }
}

impl Drop for NativeRecording {
    fn drop(&mut self) {
        unsafe { warp_window_capture_dispose(self.0.as_ptr()) };
    }
}

fn error_message(snapshot: &CaptureSnapshot) -> String {
    // The bridge always NUL-terminates this fixed-size diagnostic buffer.
    unsafe { CStr::from_ptr(snapshot.error.as_ptr()) }
        .to_string_lossy()
        .into_owned()
}

pub(super) async fn start(config: RecordingConfig) -> Result<RecordingHandle, RecordingError> {
    let Target::Window { window_id, pid } = config.target else {
        return Err(RecordingError::Start {
            reason: "native window capture requires an explicit window target".to_string(),
        });
    };
    if window_id == 0
        || pid <= 0
        || config.frame_rate == 0
        || config.frame_rate > 240
        || config.max_duration.is_zero()
        || config.max_size_bytes == 0
    {
        return Err(RecordingError::Start {
            reason: "window capture requires a valid window, owner, frame rate (1–240), and limits"
                .to_string(),
        });
    }
    let (path, log_path, log_file) = crate::recording_paths::new_recording_path()?;
    drop(log_file);
    let _ = std::fs::remove_file(log_path);
    let output = CString::new(path.as_os_str().as_encoded_bytes()).map_err(|error| {
        RecordingError::Start {
            reason: format!("invalid recording output path: {error}"),
        }
    })?;
    let capture = NativeRecording(
        NonNull::new(unsafe {
            warp_window_capture_start(
                output.as_ptr(),
                window_id,
                pid,
                config.frame_rate,
                config.max_duration.as_secs_f64(),
                config.max_size_bytes,
            )
        })
        .ok_or_else(|| RecordingError::Environment {
            reason: "native window recording requires ScreenCaptureKit on macOS 12.3 or later; \
                 screen capture was not started"
                .to_string(),
        })?,
    );
    let mut handle = RecordingHandle {
        width: 0,
        height: 0,
        capture_origin: Vector2I::new(0, 0),
        exit_state: Arc::new(Mutex::new(None)),
        path,
        started_at: Instant::now(),
        process: None,
        native: Some(capture),
        cleanup_on_drop: true,
    };
    let deadline = Instant::now() + START_TIMEOUT;
    loop {
        let snapshot = handle.native.as_ref().unwrap().snapshot();
        match snapshot.phase {
            0 => {}
            1 => {
                handle.width = snapshot.width;
                handle.height = snapshot.height;
                handle.started_at = Instant::now();
                return Ok(handle);
            }
            _ => {
                return Err(RecordingError::Start {
                    reason: error_message(&snapshot),
                });
            }
        }
        if Instant::now() >= deadline {
            return Err(RecordingError::Start {
                reason: "timed out waiting for the selected window's first encoded frame"
                    .to_string(),
            });
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

pub(super) async fn stop(mut handle: RecordingHandle) -> Result<RecordingOutput, RecordingError> {
    let capture = handle.native.as_ref().unwrap();
    unsafe { warp_window_capture_stop(capture.0.as_ptr()) };
    let deadline = Instant::now() + STOP_TIMEOUT;
    let (completion_status, duration) = loop {
        let snapshot = capture.snapshot();
        match snapshot.phase {
            3 => {
                break (
                    if snapshot.reason == 0 {
                        RecordingCompletionStatus::Completed
                    } else {
                        RecordingCompletionStatus::StoppedEarly
                    },
                    Duration::from_secs_f64(snapshot.duration),
                );
            }
            4 => {
                return Err(RecordingError::Finalize {
                    reason: error_message(&snapshot),
                });
            }
            _ => {}
        }
        if Instant::now() >= deadline {
            return Err(RecordingError::Finalize {
                reason: "native window recording did not finalize in time".to_string(),
            });
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    };
    let size_bytes = std::fs::metadata(&handle.path)
        .map(|m| m.len())
        .unwrap_or(0);
    if size_bytes == 0 {
        return Err(RecordingError::Finalize {
            reason: "window recording produced an empty file".to_string(),
        });
    }
    handle.cleanup_on_drop = false;
    Ok(RecordingOutput {
        path: handle.path.clone(),
        duration,
        width: handle.width,
        height: handle.height,
        size_bytes,
        completion_status,
    })
}
