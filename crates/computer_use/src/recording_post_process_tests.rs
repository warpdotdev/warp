use std::path::Path;
use std::time::Duration;

#[cfg(any(linux, windows))]
use tokio::process::Command;

use super::post_process_recording;
#[cfg(any(linux, windows))]
use super::{burn_overlays_into_cut, subtitles_filter_context};
use crate::RecordingError;

#[cfg(any(linux, windows))]
#[test]
fn keeps_subtitle_directory_characters_out_of_filtergraph() {
    let path = Path::new("runner's temp").join("warp-recording-overlay-123.ass");
    let (directory, filter) = subtitles_filter_context(&path).unwrap();

    assert_eq!(directory, Path::new("runner's temp"));
    assert_eq!(
        filter,
        "subtitles=filename='warp-recording-overlay-123.ass'"
    );
}

#[cfg(any(linux, windows))]
#[tokio::test]
async fn burns_subtitles_from_directory_with_filter_special_characters() {
    if Command::new("ffmpeg")
        .arg("-version")
        .output()
        .await
        .is_err()
    {
        return;
    }

    let root = std::env::temp_dir()
        .join(format!("warp-overlay-test-{}", uuid::Uuid::new_v4()))
        .join("runner's temp");
    std::fs::create_dir_all(&root).unwrap();
    let input = root.join("cut.mp4");
    let ass = root.join("warp-recording-overlay-123.ass");
    let source = Command::new("ffmpeg")
        .args([
            "-y",
            "-hide_banner",
            "-f",
            "lavfi",
            "-i",
            "color=size=64x64:rate=1:duration=1",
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
    std::fs::write(
        &ass,
        "[Script Info]\n\
         ScriptType: v4.00+\n\
         PlayResX: 64\n\
         PlayResY: 64\n\
         [V4+ Styles]\n\
         Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, \
         BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, \
         BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
         Style: Default,Arial,12,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,\
         100,0,0,1,1,0,2,10,10,10,1\n\
         [Events]\n\
         Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
         Dialogue: 0,0:00:00.00,0:00:00.50,Default,,0,0,0,,ok\n",
    )
    .unwrap();

    let output = burn_overlays_into_cut(&input, &ass, 1, None).await.unwrap();

    assert!(output.exists());
    let _ = std::fs::remove_dir_all(root.parent().unwrap());
}

#[cfg(any(linux, windows))]
#[tokio::test]
async fn appends_fading_end_card_after_retained_footage() {
    if Command::new("ffmpeg")
        .arg("-version")
        .output()
        .await
        .is_err()
    {
        return;
    }

    let root = std::env::temp_dir().join(format!("warp-end-card-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    for (name, dimensions, source_duration, start, finish, retained_frames) in [
        ("trimmed", (640, 360), 4.0, 1.0, 1.5, 35),
        ("one-frame", (320, 180), 0.05, 0.0, 0.05, 1),
    ] {
        let (width, height) = dimensions;
        let input = root.join(format!("{name}.mp4"));
        let source = Command::new("ffmpeg")
            .args(["-y", "-hide_banner", "-f", "lavfi", "-i"])
            .arg(format!(
                "color=red:size={width}x{height}:rate=20:duration={source_duration}"
            ))
            .args(["-c:v", "libx264", "-pix_fmt", "yuv420p"])
            .arg(&input)
            .output()
            .await
            .unwrap();
        assert!(
            source.status.success(),
            "{}",
            String::from_utf8_lossy(&source.stderr)
        );

        let entries = [crate::ActionLogEntry {
            offset: Duration::from_secs_f64(start),
            finish_offset: Duration::from_secs_f64(finish),
            labels: vec!["Return".to_string()],
            pointer_events: Vec::new(),
        }];
        let output = post_process_recording(
            &input,
            &entries,
            dimensions,
            Duration::from_secs_f64(source_duration),
            20,
            true,
        )
        .await
        .unwrap();
        let decoded = Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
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
        let frame_bytes = (width * height * 3) as usize;
        assert_eq!(
            decoded.stdout.len() / frame_bytes,
            retained_frames + 40,
            "{name}"
        );
        let frame = |index: usize| &decoded.stdout[index * frame_bytes..(index + 1) * frame_bytes];
        let first = frame(0);
        assert!(first[0] > 240 && first[1] < 10 && first[2] < 10, "{name}");
        let seam_difference = frame(retained_frames - 1)
            .iter()
            .zip(frame(retained_frames))
            .filter(|(before, after)| before.abs_diff(**after) > 20)
            .count();
        assert!(
            seam_difference < 20,
            "{name}: {seam_difference} channels jump at the seam"
        );

        let peak = frame(retained_frames + 20);
        assert!((i32::from(peak[0]) - 42).abs() < 5, "{name}");
        assert!((i32::from(peak[1]) - 30).abs() < 5, "{name}");
        assert!(peak[2] > 245, "{name}");
        let white_pixels: Vec<_> = peak
            .as_chunks::<3>()
            .0
            .iter()
            .enumerate()
            .filter(|(_, pixel)| pixel.iter().all(|value| *value > 230))
            .map(|(index, _)| index)
            .collect();
        assert!(
            white_pixels.len() > (width * height / 1500) as usize,
            "{name}"
        );
        let min_x = white_pixels
            .iter()
            .map(|index| *index % width as usize)
            .min()
            .unwrap();
        let max_x = white_pixels
            .iter()
            .map(|index| *index % width as usize)
            .max()
            .unwrap();
        let min_y = white_pixels
            .iter()
            .map(|index| *index / width as usize)
            .min()
            .unwrap();
        let max_y = white_pixels
            .iter()
            .map(|index| *index / width as usize)
            .max()
            .unwrap();
        assert!((min_x + max_x).abs_diff(width as usize) < 10, "{name}");
        assert!((min_y + max_y).abs_diff(height as usize) < 10, "{name}");
        assert!(
            (width as usize / 5..width as usize / 4).contains(&(max_x - min_x)),
            "{name}"
        );
        assert!(max_y - min_y < height as usize / 4, "{name}");
        let appearing = frame(retained_frames + 10);
        assert!(
            (40..220).contains(&appearing[0]) && (60..220).contains(&appearing[2]),
            "{name}"
        );
        let appearing_green = white_pixels
            .iter()
            .map(|index| u64::from(appearing[index * 3 + 1]))
            .sum::<u64>()
            / white_pixels.len() as u64;
        assert!(
            (60..200).contains(&appearing_green),
            "{name}: {appearing_green}"
        );
        let last = frame(retained_frames + 39);
        let average_green = white_pixels
            .iter()
            .map(|index| u64::from(last[index * 3 + 1]))
            .sum::<u64>()
            / white_pixels.len() as u64;
        assert!(average_green > 230, "{name}: {average_green}");
        let unbranded = post_process_recording(
            &input,
            &entries,
            dimensions,
            Duration::from_secs_f64(source_duration),
            20,
            false,
        )
        .await
        .unwrap();
        assert_eq!(
            crate::finalized_video_duration(&unbranded).await.unwrap(),
            Duration::from_secs_f64(retained_frames as f64 / 20.0),
            "{name}: disabling branding must not pad the recording",
        );
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn rejects_recordings_without_qualifying_segments_before_running_ffmpeg() {
    let error = post_process_recording(
        Path::new("unused.mp4"),
        &[],
        (1280, 720),
        Duration::from_secs(10),
        15,
        false,
    )
    .await
    .unwrap_err();

    assert!(matches!(error, RecordingError::Finalize { .. }));
    assert!(error.to_string().contains("no qualifying action segments"));
}
