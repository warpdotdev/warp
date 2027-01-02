//! Shared disk-to-disk smart-cut and overlay processing for recorded video.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::process::Command;

use crate::RecordingError;
use crate::recording_narration::Narration;

/// Cuts `input` to only the retained action segments and returns the path to
/// the trimmed file (a sibling of `input` with extension `cut.mp4`). The
/// original 1x master is left untouched; the caller owns cleanup of both.
///
/// Each retained segment is extracted via ffmpeg `trim`/`setpts=PTS-STARTPTS`
/// and the strips are concatenated (`concat=n=N:v=1:a=0`, video-only). Source
/// gaps between segments are removed entirely, producing a compact 1x video
/// that contains only the real action windows. This step is deliberately free
/// of overlay logic; overlays are applied separately in `burn_overlays_into_cut`.
async fn cut_to_segments(
    input: &Path,
    segments: &[crate::overlay::KeepSegment],
    frame_rate: u32,
    hold: Duration,
) -> Result<PathBuf, RecordingError> {
    let output_path = input.with_extension("cut.mp4");
    let mut filter = build_cut_only_filtergraph(segments);
    let mut label = "[vout]";
    if !hold.is_zero() {
        let frames = (hold.as_secs_f64() * f64::from(frame_rate)).ceil() as u64;
        filter.push_str(&format!(
            ";[vout]fps={frame_rate},tpad=stop_mode=clone:stop={frames}[held]"
        ));
        label = "[held]";
    }
    let status = Command::new("ffmpeg")
        .arg("-y")
        .arg("-i")
        .arg(input)
        .arg("-filter_complex")
        .arg(&filter)
        .arg("-map")
        .arg(label)
        // Force a constant output frame rate so every retained frame — including
        // the cut's final frame, which would otherwise have no defined duration
        // and be dropped by the muxer — is written. The source master is
        // captured at `frame_rate`, so this matches its cadence without
        // duplicating or dropping frames.
        .args(["-r", &frame_rate.to_string()])
        .args(["-c:v", "libx264"])
        .args(["-preset", "ultrafast"])
        .args(["-pix_fmt", "yuv420p"])
        .args(["-movflags", "+faststart"])
        .arg(&output_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await;
    match status {
        Ok(status) if status.success() => Ok(output_path),
        Ok(status) => {
            let _ = std::fs::remove_file(&output_path);
            Err(RecordingError::Finalize {
                reason: format!("ffmpeg segment cut exited with status {status}"),
            })
        }
        Err(e) => {
            let _ = std::fs::remove_file(&output_path);
            Err(RecordingError::Finalize {
                reason: format!("failed to run ffmpeg for segment cut: {e}"),
            })
        }
    }
}

#[cfg(any(linux, windows))]
fn subtitles_filter_context(ass_path: &Path) -> Result<(&Path, String), RecordingError> {
    let directory = ass_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let filename = ass_path
        .file_name()
        .and_then(|filename| filename.to_str())
        .ok_or_else(|| RecordingError::Finalize {
            reason: "overlay subtitle path has no UTF-8 filename".to_string(),
        })?;
    Ok((directory, format!("subtitles=filename='{filename}'")))
}

/// Burns the remapped ASS overlays and optional end card into `input`, returning a sibling with
/// extension `overlay.mp4`. Leaves the cut input untouched; the caller owns cleanup of both.
#[cfg(any(linux, windows))]
async fn burn_overlays_into_cut(
    input: &Path,
    ass_path: &Path,
    frame_rate: u32,
    end_card_path: Option<&Path>,
) -> Result<PathBuf, RecordingError> {
    let input = if input.is_absolute() {
        input.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|error| RecordingError::Finalize {
                reason: format!("failed to resolve the current directory: {error}"),
            })?
            .join(input)
    };
    let output_path = input.with_extension("overlay.mp4");
    let (subtitle_directory, subtitles_filter) = subtitles_filter_context(ass_path)?;
    let filter = if let Some(end_card_path) = end_card_path {
        let (_, end_card_filter) = subtitles_filter_context(end_card_path)?;
        format!(
            "{subtitles_filter},tpad=stop_mode=clone:stop_duration={},{end_card_filter}",
            crate::overlay::end_card::DURATION.as_secs_f64(),
        )
    } else {
        subtitles_filter
    };
    let status = Command::new("ffmpeg")
        .arg("-y")
        .arg("-i")
        .arg(input)
        .args(["-vf", &filter])
        .args(["-r", &frame_rate.to_string()])
        .args(["-c:v", "libx264"])
        .args(["-preset", "ultrafast"])
        .args(["-pix_fmt", "yuv420p"])
        .args(["-movflags", "+faststart"])
        .arg(&output_path)
        .current_dir(subtitle_directory)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await;
    match status {
        Ok(status) if status.success() => Ok(output_path),
        Ok(status) => {
            let _ = std::fs::remove_file(&output_path);
            Err(RecordingError::Finalize {
                reason: format!("ffmpeg overlay burn-in exited with status {status}"),
            })
        }
        Err(e) => {
            let _ = std::fs::remove_file(&output_path);
            Err(RecordingError::Finalize {
                reason: format!("failed to run ffmpeg for overlay burn-in: {e}"),
            })
        }
    }
}

/// Cuts the 1x source to retained action segments, with overlays and optional end-card burn-in on
/// Linux and Windows.
/// Returns a sibling of `input` and leaves the source untouched; the caller owns cleanup of both.
/// Returns an error when there are no qualifying segments or processing fails.
pub(crate) async fn post_process_recording(
    input: &Path,
    entries: &[crate::ActionLogEntry],
    dimensions: (u32, u32),
    source_duration: Duration,
    frame_rate: u32,
    end_card_enabled: bool,
) -> Result<PathBuf, RecordingError> {
    render(
        input,
        entries,
        dimensions,
        source_duration,
        frame_rate,
        end_card_enabled,
        None,
    )
    .await
}

pub(crate) async fn render(
    input: &Path,
    entries: &[crate::ActionLogEntry],
    dimensions: (u32, u32),
    source_duration: Duration,
    frame_rate: u32,
    end_card_enabled: bool,
    audio: Option<(&[crate::NarrationCue], &[Vec<u8>])>,
) -> Result<PathBuf, RecordingError> {
    let mut segments = crate::overlay::build_keep_segments(entries, source_duration, frame_rate);
    if segments.is_empty() {
        return Err(RecordingError::Finalize {
            reason: "recording has no qualifying action segments to keep".to_string(),
        });
    }

    let narration = audio
        .map(|(cues, waves)| {
            Narration::schedule(&mut segments, source_duration, frame_rate, cues, waves).ok_or_else(
                || RecordingError::Finalize {
                    reason: "invalid narration".into(),
                },
            )
        })
        .transpose()?;
    let hold = narration
        .as_ref()
        .map_or(Duration::ZERO, |track| track.hold);
    let mut cut_path = cut_to_segments(input, &segments, frame_rate, hold).await?;
    let cut_duration = if narration.is_some() || (cfg!(any(linux, windows)) && end_card_enabled) {
        let mut measured = crate::finalized_video_duration(&cut_path).await;
        // The captured stream can end a few frames before the recorder clock.
        if let (Ok(actual), Some(track)) = (&measured, &narration)
            && *actual < track.end
        {
            let padding =
                hold + (track.end - *actual) + Duration::from_secs_f64(1.0 / f64::from(frame_rate));
            let _ = std::fs::remove_file(&cut_path);
            cut_path = cut_to_segments(input, &segments, frame_rate, padding).await?;
            measured = crate::finalized_video_duration(&cut_path).await;
        }
        match measured {
            Ok(duration) if narration.as_ref().is_none_or(|track| duration >= track.end) => {
                duration
            }
            _ => {
                let _ = std::fs::remove_file(cut_path);
                return Err(RecordingError::Finalize {
                    reason: "invalid or insufficient action footage".into(),
                });
            }
        }
    } else {
        Duration::ZERO
    };

    #[cfg(macos)]
    let video = {
        let _ = (dimensions, cut_duration);
        cut_path
    };
    #[cfg(any(linux, windows))]
    let video = {
        // Step 2: write the remapped ASS and burn overlays into the cut video.
        let ass_path = std::env::temp_dir().join(format!(
            "warp-recording-overlay-{}.ass",
            uuid::Uuid::new_v4()
        ));
        let end_card_path = ass_path.with_extension("end-card.ass");
        let overlay_result = async {
            let ass = crate::overlay::build_overlay_ass_for_segments(
                entries,
                dimensions,
                source_duration,
                frame_rate,
                &segments,
            );
            std::fs::write(&ass_path, ass).map_err(|error| RecordingError::Finalize {
                reason: format!("failed to write overlay subtitle file: {error}"),
            })?;
            if end_card_enabled {
                let mut ass =
                    crate::overlay::build_overlay_ass(&[], dimensions, cut_duration, frame_rate);
                crate::overlay::end_card::append(&mut ass, dimensions, cut_duration);
                std::fs::write(&end_card_path, ass).map_err(|error| RecordingError::Finalize {
                    reason: format!("failed to write end-card subtitle file: {error}"),
                })?;
            }
            burn_overlays_into_cut(
                &cut_path,
                &ass_path,
                frame_rate,
                end_card_enabled.then_some(end_card_path.as_path()),
            )
            .await
        }
        .await;
        // The subtitle file is an implementation detail; drop it regardless of outcome.
        let _ = std::fs::remove_file(&ass_path);
        let _ = std::fs::remove_file(&end_card_path);
        // The intermediate cut file is no longer needed once overlays are applied
        // (or failed); the caller uploads the overlay output or falls back to the
        // original source on any error.
        let _ = std::fs::remove_file(&cut_path);

        overlay_result?
    };
    if let Some(track) = narration {
        let result = track.mux(&video).await;
        let _ = std::fs::remove_file(video);
        result
    } else {
        Ok(video)
    }
}

/// Builds the ffmpeg `filter_complex` for the segment-cut step only (no
/// overlays). For each retained segment the input video is `trim`med to its
/// source `[start, end)` window and reset to a zero-based PTS
/// (`setpts=PTS-STARTPTS`); the trimmed strips are concatenated in source
/// order (`concat=n=N:v=1:a=0`, video-only). The result is mapped to the
/// `[vout]` label by the caller. This removes only the dead source frames
/// and preserves the 1x frame cadence inside each retained segment.
pub(crate) fn build_cut_only_filtergraph(segments: &[crate::overlay::KeepSegment]) -> String {
    let mut parts: Vec<String> = Vec::with_capacity(segments.len() + 1);
    for (index, segment) in segments.iter().enumerate() {
        let start = segment.source_start.as_secs_f64();
        let end = segment.source_end.as_secs_f64();
        // `trim` selects the source frame range; `setpts=PTS-STARTPTS` relabels
        // the strip's first frame as time zero so the old gap timestamp is not
        // carried into the concatenated output.
        parts.push(format!(
            "[0:v]trim=start={start:.6}:end={end:.6},setpts=PTS-STARTPTS[v{index}]"
        ));
    }
    let inputs: String = (0..segments.len())
        .map(|index| format!("[v{index}]"))
        .collect::<Vec<_>>()
        .join("");
    let n = segments.len();
    parts.push(format!("{inputs}concat=n={n}:v=1:a=0[vout]"));
    parts.join(";")
}

#[cfg(test)]
#[path = "recording_post_process_tests.rs"]
mod tests;
