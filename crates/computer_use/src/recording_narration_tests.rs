use super::*;
use crate::{
    ActionLogEntry, RecordingActionLog, RecordingCompletionStatus, RecordingHandle,
    RecordingOutput, Target, prepare_narrated_recording, prepare_recording,
};

fn tone(rate: u32, millis: u32) -> Vec<u8> {
    let samples = rate * millis / 1000;
    let mut data = b"RIFF".to_vec();
    data.extend((36 + samples * 2).to_le_bytes());
    data.extend(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
    data.extend(rate.to_le_bytes());
    data.extend((rate * 2).to_le_bytes());
    data.extend(b"\x02\0\x10\0data");
    data.extend((samples * 2).to_le_bytes());
    for i in 0..samples {
        let phase = i as f64 * std::f64::consts::TAU * 440.0 / rate as f64;
        data.extend(((phase.sin() * 10000.0) as i16).to_le_bytes());
    }
    data
}

fn cue(ms: u64) -> NarrationCue {
    NarrationCue {
        offset: Duration::from_millis(ms),
        text: String::new(),
    }
}

fn action(ms: u64) -> ActionLogEntry {
    ActionLogEntry {
        offset: Duration::from_millis(ms),
        finish_offset: Duration::from_millis(ms + 250),
        labels: vec!["Return".into()],
        pointer_events: vec![],
    }
}

#[test]
fn rejects_malformed_or_inconsistent_waves() {
    let wave = tone(24000, 500);
    assert!(parse_wave(&wave[..wave.len() - 1]).is_none());
    for index in [0, 8, 16, 20, 22, 28, 32, 34, 40] {
        let mut bad = wave.clone();
        bad[index] ^= 1;
        assert!(parse_wave(&bad).is_none(), "corruption at {index}");
    }
    let duration = Duration::from_secs(2);
    let mut segments = crate::overlay::build_keep_segments(&[action(0)], duration, 20);
    let cues = [cue(0), cue(100)];
    assert!(
        Narration::schedule(
            &mut segments,
            duration,
            20,
            &cues,
            &[wave.clone(), tone(16000, 500)]
        )
        .is_none()
    );
    assert!(Narration::schedule(&mut segments, duration, 20, &cues, &[wave]).is_none());
}

#[test]
fn extending_a_cut_keeps_gap_cues_and_overlays_with_the_following_action() {
    let duration = Duration::from_secs(6);
    let entries = [action(250), action(4250)];
    let mut segments = crate::overlay::build_keep_segments(&entries, duration, 20);
    let waves = [tone(24000, 2000), tone(24000, 600), tone(24000, 500)];
    let track = Narration::schedule(
        &mut segments,
        duration,
        20,
        &[cue(250), cue(1800), cue(4100)],
        &waves,
    )
    .unwrap();
    assert_eq!(segments[0].source_end, Duration::from_millis(2250));
    assert_eq!(segments[1].output_start, Duration::from_millis(2250));
    assert_eq!(track.end, Duration::from_millis(3350));
    assert_eq!(track.hold, Duration::ZERO);
    let ass = crate::overlay::build_overlay_ass_for_segments(
        &entries,
        (640, 360),
        duration,
        20,
        &segments,
    );
    assert!(ass.contains("Dialogue: 0,0:00:02.50,"));
}

#[test]
fn gap_speech_reclaims_footage_before_holding_the_last_frame() {
    let duration = Duration::from_secs(6);
    let entries = [action(250), action(4250)];
    let mut segments = crate::overlay::build_keep_segments(&entries, duration, 20);
    let waves = [tone(24000, 3500)];
    let track = Narration::schedule(&mut segments, duration, 20, &[cue(2500)], &waves).unwrap();
    assert_eq!(track.hold, Duration::ZERO);
    assert_eq!(segments[1].source_start, Duration::from_millis(2500));
    assert_eq!(segments[1].output_start, Duration::from_millis(1500));
    assert_eq!(track.end, Duration::from_secs(5));
    let ass = crate::overlay::build_overlay_ass_for_segments(
        &entries,
        (640, 360),
        duration,
        20,
        &segments,
    );
    assert!(ass.contains("Dialogue: 0,0:00:03.25,"));
}

#[test]
fn late_cues_keep_both_clips_even_when_speech_overruns_by_seconds() {
    let duration = Duration::from_secs(10);
    let mut segments = [KeepSegment {
        source_start: Duration::ZERO,
        source_end: duration,
        output_start: Duration::ZERO,
    }];
    let waves = [tone(24000, 15000), tone(24000, 9000)];
    let track =
        Narration::schedule(&mut segments, duration, 30, &[cue(2000), cue(9540)], &waves).unwrap();
    assert_eq!(track.clips.len(), 2);
    assert_eq!(track.clips[1].silence_samples, 0);
    assert_eq!(track.end, Duration::from_secs(26));
    assert_eq!(track.hold, Duration::from_secs(16));
}

async fn fixture() -> Option<(tempfile::TempDir, RecordingOutput)> {
    for tool in ["ffmpeg", "ffprobe"] {
        Command::new(tool).arg("-version").output().await.ok()?;
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("raw.mp4");
    let generated = Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=size=320x180:rate=20:duration=6",
            "-c:v",
            "libx264",
        ])
        .arg(&path)
        .output()
        .await
        .unwrap();
    assert!(
        generated.status.success(),
        "{}",
        String::from_utf8_lossy(&generated.stderr)
    );
    Some((
        dir,
        RecordingOutput {
            width: 320,
            height: 180,
            duration: Duration::from_secs(6),
            size_bytes: path.metadata().unwrap().len(),
            path,
            completion_status: RecordingCompletionStatus::Completed,
        },
    ))
}

async fn probe_audio(path: &Path) -> String {
    let probe = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "a",
            "-show_entries",
            "stream=codec_name",
            "-of",
            "csv=p=0",
        ])
        .arg(path)
        .output()
        .await
        .unwrap();
    assert!(probe.status.success());
    String::from_utf8(probe.stdout).unwrap().trim().to_owned()
}

#[tokio::test]
async fn aac_starts_at_remapped_gap_and_finishes_before_end_card() {
    let Some((_dir, raw)) = fixture().await else {
        return;
    };
    let path = crate::recording_post_process::render(
        &raw.path,
        &[action(250), action(4250)],
        (320, 180),
        raw.duration,
        20,
        true,
        Some((&[cue(3000)], &[tone(24000, 2500)])),
    )
    .await
    .unwrap();
    assert_eq!(probe_audio(&path).await, "aac");
    let duration = crate::finalized_video_duration(&path).await.unwrap();
    let expected = if cfg!(macos) { 4.0 } else { 6.0 };
    assert!(
        (duration.as_secs_f64() - expected).abs() < 0.06,
        "{duration:?}"
    );
    let decoded = Command::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(path)
        .args(["-map", "0:a", "-f", "s16le", "pipe:1"])
        .output()
        .await
        .unwrap();
    assert!(decoded.status.success());
    let samples: Vec<_> = decoded
        .stdout
        .as_chunks::<2>()
        .0
        .iter()
        .map(|s| i16::from_le_bytes(*s).unsigned_abs())
        .collect();
    assert!(samples[..34000].iter().all(|&s| s < 100));
    assert!(samples[36000..38000].iter().any(|&s| s > 5000));
    assert!(samples[94000..96000].iter().any(|&s| s > 5000));
}

#[tokio::test]
async fn fractional_cuts_retain_enough_frames_for_speech() {
    let Some((_dir, raw)) = fixture().await else {
        return;
    };
    let path = crate::recording_post_process::render(
        &raw.path,
        &[action(281), action(4279)],
        (320, 180),
        raw.duration,
        20,
        false,
        Some((&[cue(3000)], &[tone(24000, 1710)])),
    )
    .await
    .unwrap();
    assert_eq!(probe_audio(&path).await, "aac");
    assert_eq!(
        crate::finalized_video_duration(&path).await.unwrap(),
        Duration::from_millis(3300)
    );
}

#[tokio::test]
async fn shorter_encoded_capture_preserves_the_speech_tail() {
    let Some((_dir, raw)) = fixture().await else {
        return;
    };
    let path = crate::recording_post_process::render(
        &raw.path,
        &[action(0)],
        (320, 180),
        raw.duration + Duration::from_millis(150),
        20,
        false,
        Some((&[cue(0)], &[tone(24000, 7000)])),
    )
    .await
    .unwrap();
    assert_eq!(probe_audio(&path).await, "aac");
    assert!(crate::finalized_video_duration(&path).await.unwrap() >= Duration::from_secs(7));
}

#[tokio::test]
async fn missing_or_invalid_narration_preserves_silent_edit() {
    let Some((dir, raw)) = fixture().await else {
        return;
    };
    let (mut handle, _) = RecordingHandle::new_test(320, 180);
    let mut log = RecordingActionLog::new(Target::Screen, handle.geometry());
    let (group, _) = log.begin_group(vec![]);
    log.commit_group_at(group, Duration::from_millis(500));
    let silent = prepare_recording(&raw, &log, 20, false).await.unwrap();
    assert_eq!(silent.duration, Duration::from_millis(1500));
    assert_eq!(
        prepare_narrated_recording(&raw, &log, 20, false, &[])
            .await
            .unwrap(),
        silent
    );
    let mut log = RecordingActionLog::new(Target::Screen, handle.geometry());
    log.narrate(&mut handle, "test").unwrap();
    let (group, _) = log.begin_group(vec![]);
    log.commit_group_at(group, Duration::from_millis(500));
    let edit = prepare_narrated_recording(&raw, &log, 20, false, &[vec![1]])
        .await
        .unwrap();
    assert_eq!(edit, silent);
    assert_eq!(probe_audio(&edit.path).await, "");
    let edit = prepare_narrated_recording(&raw, &log, 20, false, &[tone(24000, 9000)])
        .await
        .unwrap();
    assert_eq!(probe_audio(&edit.path).await, "aac");
    assert!(edit.duration >= Duration::from_secs(9));
    let tail = Command::new("ffmpeg")
        .args(["-v", "error", "-ss", "8.8", "-i"])
        .arg(&edit.path)
        .args(["-map", "0:a", "-f", "s16le", "pipe:1"])
        .output()
        .await
        .unwrap();
    assert!(tail.status.success());
    assert!(
        tail.stdout
            .as_chunks::<2>()
            .0
            .iter()
            .any(|s| i16::from_le_bytes(*s).unsigned_abs() > 5000)
    );
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
}

#[tokio::test]
async fn failed_mux_removes_partial_output() {
    let dir = tempfile::tempdir().unwrap();
    let waves = [tone(24000, 100)];
    let duration = Duration::from_secs(1);
    let mut segments = crate::overlay::build_keep_segments(&[action(0)], duration, 20);
    let track = Narration::schedule(&mut segments, duration, 20, &[cue(0)], &waves).unwrap();
    assert!(track.mux(&dir.path().join("missing.mp4")).await.is_err());
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}
