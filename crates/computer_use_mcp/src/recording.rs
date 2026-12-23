//! Screen recordings of a computer-use session, published when they stop.

use std::path::PathBuf;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use command::Stdio;
use command::r#async::Command;
use computer_use::{
    Recorder, RecordingActionLog, RecordingFinalizeReason, RecordingHandle, Target,
    prepare_narrated_recording,
};
use futures_lite::io::{AsyncReadExt, AsyncWriteExt};
use serde_json::{Value, json};
use tokio::time::Instant;

use crate::{STOP_RECORDING_TIMEOUT, ToolError, publish};

/// Audio in cue order. The script and voice data must not appear in diagnostics.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct NarrationResponse {
    audio: Vec<String>,
}

impl NarrationResponse {
    pub fn decode(self, expected: usize) -> Option<Vec<Vec<u8>>> {
        if self.audio.len() != expected {
            return None;
        }
        let mut remaining = 16usize << 20;
        self.audio
            .into_iter()
            .map(|encoded| {
                if encoded.len() > 4 << 20 {
                    return None;
                }
                let wav = STANDARD.decode(encoded).ok()?;
                remaining = remaining.checked_sub(wav.len())?;
                Some(wav)
            })
            .collect()
    }
}

async fn request_narration(
    destination: &RecordingDestination,
    log: &RecordingActionLog,
) -> Option<Vec<Vec<u8>>> {
    let RecordingDestination::OzRun { cli, run_id } = destination else {
        return None;
    };
    if log.narration().is_empty() || log.entries().is_empty() {
        return None;
    }
    let lines: Vec<_> = log
        .narration()
        .iter()
        .map(|cue| cue.text.as_str())
        .collect();
    let input = serde_json::to_vec(&lines).ok()?;
    if input.len() > 65536 {
        return None;
    }
    let mut child = Command::new(cli)
        .args([
            "harness-support",
            "--run-id",
            run_id,
            "synthesize-narration",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let mut stdin = child.stdin.take()?;
    stdin.write_all(&input).await.ok()?;
    drop(stdin);
    let mut response = Vec::new();
    let limit = 24 << 20;
    child
        .stdout
        .take()?
        .take(limit)
        .read_to_end(&mut response)
        .await
        .ok()?;
    if response.len() as u64 >= limit || !child.status().await.ok()?.success() {
        return None;
    }
    serde_json::from_slice::<NarrationResponse>(&response)
        .ok()?
        .decode(lines.len())
}

/// Where finished recordings are published.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordingDestination {
    /// Uploaded as artifacts of an Oz run by the Warp CLI at `cli`.
    OzRun { cli: PathBuf, run_id: String },
    /// Moved into a local directory.
    Directory(PathBuf),
}

pub(crate) struct ActiveRecording {
    id: String,
    pub(super) handle: RecordingHandle,
    frame_rate: u32,
    /// The input batches performed while recording, used to trim idle time from the video and
    /// annotate it.
    pub action_log: RecordingActionLog,
    title: Option<String>,
    description: Option<String>,
}

impl ActiveRecording {
    pub fn new(
        id: String,
        handle: RecordingHandle,
        frame_rate: u32,
        title: Option<String>,
        description: Option<String>,
    ) -> Self {
        let action_log = RecordingActionLog::new(Target::Screen, handle.geometry());
        Self {
            id,
            handle,
            frame_rate,
            action_log,
            title,
            description,
        }
    }

    pub fn id(&self) -> &str {
        &self.id
    }
}

/// Stops `recording` and publishes its video to `destination`, returning a summary for the model.
pub(crate) async fn finish(
    recorder: &dyn Recorder,
    recording: ActiveRecording,
    destination: &RecordingDestination,
    reason: RecordingFinalizeReason,
    end_card_enabled: bool,
    narration_enabled: bool,
) -> Result<Value, ToolError> {
    let deadline = Instant::now() + STOP_RECORDING_TIMEOUT;
    let ActiveRecording {
        handle,
        frame_rate,
        action_log,
        title,
        description,
        ..
    } = recording;
    let output = recorder
        .stop(handle)
        .await
        .map_err(|error| format!("Failed to stop the recording: {error}"))?;
    // The harness may also drive the screen through other tools, so a recording without logged
    // actions is still published, just untrimmed.
    let audio = if narration_enabled {
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            request_narration(destination, &action_log),
        )
        .await
        .ok()
        .flatten()
        .unwrap_or_default()
    } else {
        Vec::new()
    };
    let video =
        prepare_narrated_recording(&output, &action_log, frame_rate, end_card_enabled, &audio)
            .await
            .map_err(|error| format!("The recording could not be finalized: {error}"))?;
    let published = publish::publish(
        &video.path,
        destination,
        title.as_deref(),
        description.as_deref(),
        deadline,
    )
    .await;
    for path in &video.intermediates {
        let _ = std::fs::remove_file(path);
    }
    let mut summary = published?;
    summary["duration_secs"] = json!(video.duration.as_secs_f64());
    summary["width_px"] = json!(output.width);
    summary["height_px"] = json!(output.height);
    summary["termination_reason"] = json!(reason.termination_reason(output.completion_status));
    Ok(summary)
}

#[cfg(test)]
#[path = "recording_tests.rs"]
mod tests;
