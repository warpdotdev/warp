use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use crate::overlay::KeepSegment;
use crate::{NarrationCue, RecordingError};

pub(crate) struct Narration<'a> {
    rate: u32,
    clips: Vec<Clip<'a>>,
    pub(crate) end: Duration,
    pub(crate) hold: Duration,
}

struct Clip<'a> {
    silence_samples: u64,
    pcm: &'a [u8],
}

impl<'a> Narration<'a> {
    pub(crate) fn schedule(
        segments: &mut [KeepSegment],
        duration: Duration,
        frame_rate: u32,
        cues: &[NarrationCue],
        waves: &'a [Vec<u8>],
    ) -> Option<Self> {
        if cues.len() != waves.len() || segments.is_empty() || frame_rate == 0 {
            return None;
        }
        let original = segments.to_vec();
        let track = Self::layout(segments, duration, frame_rate, cues, waves)?;
        if track.hold.is_zero() {
            return Some(track);
        }

        // Only the uninterrupted run of speech at the end can benefit from earlier footage.
        // Expanding a gap before a later silence would merely move that silence.
        let first = track
            .clips
            .iter()
            .rposition(|clip| clip.silence_samples > 0)
            .unwrap_or(0);
        let offset = cues[first].offset;
        let mut previous_end = Duration::ZERO;
        for (index, segment) in segments.iter().enumerate() {
            if offset < segment.source_start && previous_end < segment.source_start {
                let start = offset.max(segment.source_start.saturating_sub(track.hold));
                // Start from the unextended windows so gap cues stay with the following action.
                segments.copy_from_slice(&original);
                segments[index].source_start = start.max(previous_end);
                return Self::layout(segments, duration, frame_rate, cues, waves);
            }
            if offset < segment.source_end {
                break;
            }
            previous_end = segment.source_end;
        }
        Some(track)
    }

    fn layout(
        segments: &mut [KeepSegment],
        duration: Duration,
        frame_rate: u32,
        cues: &[NarrationCue],
        waves: &'a [Vec<u8>],
    ) -> Option<Self> {
        let (rate, _) = parse_wave(waves.first()?)?;
        let mut clips = Vec::with_capacity(cues.len());
        let mut pending = cues.iter().zip(waves).peekable();
        let mut video_end = Duration::ZERO;
        let mut speech_end = 0_u64;
        let mut end = Duration::ZERO;
        // Account for frame quantization at every cut, not just at the end. Otherwise fractional
        // frame losses can accumulate until the overlays drift and the last words no longer fit.
        let fps = f64::from(frame_rate);
        let floor_frame =
            |time: Duration| Duration::from_secs_f64((time.as_secs_f64() * fps).floor() / fps);
        let ceil_frame =
            |time: Duration| Duration::from_secs_f64((time.as_secs_f64() * fps).ceil() / fps);
        for index in 0..segments.len() {
            let next = segments
                .get(index + 1)
                .map(|segment| floor_frame(segment.source_start));
            let segment = &mut segments[index];
            segment.source_start = floor_frame(segment.source_start);
            segment.output_start = video_end;
            // Assign gaps to the following action *before* extending the previous segment.
            // With no following action, start at the end of the last retained window.
            while let Some((cue, wave)) =
                pending.next_if(|(cue, _)| next.is_none() || cue.offset < segment.source_end)
            {
                let (sample_rate, pcm) = parse_wave(wave)?;
                if sample_rate != rate {
                    return None;
                }
                let anchor = cue.offset.clamp(segment.source_start, segment.source_end);
                let start = video_end + (anchor - segment.source_start);
                let sample =
                    u64::try_from(start.as_nanos() * u128::from(rate) / 1_000_000_000).ok()?;
                clips.push(Clip {
                    silence_samples: sample.saturating_sub(speech_end),
                    pcm,
                });
                speech_end = sample.max(speech_end).checked_add((pcm.len() / 2) as u64)?;
                end = Duration::from_secs_f64(speech_end as f64 / f64::from(rate));
            }
            let needed = segment.source_start + end.saturating_sub(video_end);
            segment.source_end =
                ceil_frame(segment.source_end.max(needed)).min(next.unwrap_or(duration));
            video_end += segment.source_end - segment.source_start;
        }
        let hold = end.saturating_sub(video_end);
        Some(Self {
            rate,
            clips,
            end,
            hold,
        })
    }

    pub(crate) async fn mux(&self, video: &Path) -> Result<PathBuf, RecordingError> {
        let failed = || RecordingError::Finalize {
            reason: "failed to mux narration".into(),
        };
        // Cancellation must not leave a partial recording containing speech on disk.
        let output = tempfile::Builder::new()
            .prefix("warp-narration-")
            .suffix(".mp4")
            .tempfile_in(video.parent().ok_or_else(failed)?)
            .map_err(|_| failed())?
            .into_temp_path();
        let result =
            tokio::time::timeout(Duration::from_secs(120), self.encode(video, &output)).await;
        if !matches!(result, Ok(Ok(()))) {
            return Err(failed());
        }
        output.keep().map_err(|_| failed())
    }

    async fn encode(&self, video: &Path, output: &Path) -> std::io::Result<()> {
        let mut child = Command::new("ffmpeg")
            .args(["-y", "-i"])
            .arg(video)
            .args([
                "-f",
                "s16le",
                "-ar",
                &self.rate.to_string(),
                "-ac",
                "1",
                "-i",
                "pipe:0",
            ])
            .args([
                "-map",
                "0:v:0",
                "-map",
                "1:a:0",
                "-c:v",
                "copy",
                "-c:a",
                "aac",
                "-movflags",
                "+faststart",
            ])
            .arg(output)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| std::io::Error::other("no audio pipe"))?;
        // Stream silence in chunks instead of allocating a recording-length PCM buffer.
        const SILENCE: [u8; 8192] = [0; 8192];
        for clip in &self.clips {
            let mut remaining = clip.silence_samples;
            while remaining > 0 {
                let samples = remaining.min((SILENCE.len() / 2) as u64);
                stdin.write_all(&SILENCE[..samples as usize * 2]).await?;
                remaining -= samples;
            }
            stdin.write_all(clip.pcm).await?;
        }
        drop(stdin);
        if !child.wait().await?.success() {
            return Err(std::io::Error::other("audio encoding failed"));
        }
        Ok(())
    }
}

/// Accept little-endian mono PCM16, skipping padded ancillary chunks such as LIST.
fn parse_wave(bytes: &[u8]) -> Option<(u32, &[u8])> {
    let word = |bytes: &[u8]| Some(u32::from_le_bytes(bytes.get(..4)?.try_into().ok()?));
    if bytes.get(..4)? != b"RIFF"
        || bytes.get(8..12)? != b"WAVE"
        || word(&bytes[4..])? as usize != bytes.len() - 8
    {
        return None;
    }
    let mut chunks = &bytes[12..];
    let mut rate = None;
    let mut pcm = None;
    while !chunks.is_empty() {
        let id = chunks.get(..4)?;
        let len = word(&chunks[4..])? as usize;
        let (chunk, rest) = chunks.get(8..)?.split_at_checked(len)?;
        chunks = rest.get(len % 2..)?;
        match id {
            b"fmt " => {
                if rate.is_some()
                    || chunk.get(..4)? != [1, 0, 1, 0]
                    || chunk.get(12..16)? != [2, 0, 16, 0]
                {
                    return None;
                }
                let hz = word(&chunk[4..])?;
                if !(8000..=192000).contains(&hz) || word(&chunk[8..])? != hz * 2 {
                    return None;
                }
                rate = Some(hz);
            }
            b"data" => {
                if rate.is_none() || pcm.is_some() || chunk.is_empty() || !len.is_multiple_of(2) {
                    return None;
                }
                pcm = Some(chunk);
            }
            _ => {}
        }
    }
    Some((rate?, pcm?))
}

#[cfg(test)]
#[path = "recording_narration_tests.rs"]
mod tests;
