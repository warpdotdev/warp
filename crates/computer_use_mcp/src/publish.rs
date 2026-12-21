//! Publishing finished recordings and reported screenshots.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use command::Stdio;
use command::r#async::Command;
use computer_use::Screenshot;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::time::Instant;

use crate::recording::RecordingDestination;

/// The most time to spend on a recording's thumbnail, which is optional.
const THUMBNAIL_TIMEOUT: Duration = Duration::from_secs(60);

/// The Oz run that reported screenshots are published to, by the Warp CLI at `cli`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreenshotDestination {
    pub cli: PathBuf,
    pub run_id: String,
}

/// Publishes `image` to `destination` by `deadline` as a screenshot artifact of the run,
/// returning how it was published.
pub(crate) async fn publish_screenshot(
    image: &Screenshot,
    destination: &ScreenshotDestination,
    description: &str,
    deadline: Instant,
) -> Result<Value, String> {
    let saving_error = |error: std::io::Error| format!("Failed to save the screenshot: {error}.");
    // Closing the handle lets the CLI open the file on every platform; the path still deletes
    // the file when dropped.
    let file = tempfile::Builder::new()
        .prefix("warp-computer-use-screenshot-")
        .suffix(image_file_suffix(&image.mime_type))
        .tempfile()
        .map_err(saving_error)?
        .into_temp_path();
    tokio::fs::write(&file, &image.data)
        .await
        .map_err(saving_error)?;
    let artifact_uid = upload_artifact(
        &destination.cli,
        report_screenshot_args(&file, &destination.run_id, description),
        deadline,
        "screenshot",
    )
    .await?;
    Ok(json!({ "status": "uploaded", "artifact_uid": artifact_uid }))
}

/// The file extension for an image of `mime_type`, which the CLI falls back on when it can't
/// tell the image's type from its contents.
fn image_file_suffix(mime_type: &str) -> &'static str {
    match mime_type {
        "image/png" => ".png",
        "image/jpeg" => ".jpg",
        "image/webp" => ".webp",
        "image/gif" => ".gif",
        _ => "",
    }
}

/// Arguments for `harness-support report-artifact screenshot`, which authenticates with the
/// `WARP_API_KEY` in its environment.
pub(crate) fn report_screenshot_args(
    file: &Path,
    run_id: &str,
    description: &str,
) -> Vec<OsString> {
    vec![
        "harness-support".into(),
        "--run-id".into(),
        run_id.into(),
        "report-artifact".into(),
        "screenshot".into(),
        "--path".into(),
        file.into(),
        // Joined with `=` so a description that starts with a dash isn't read as a flag.
        format!("--description={description}").into(),
        "--output-format".into(),
        "json".into(),
    ]
}

/// Publishes `video` to `destination` by `deadline`, returning how it was published. On failure
/// the video is left in place and its path is included in the error.
pub(crate) async fn publish(
    video: &Path,
    destination: &RecordingDestination,
    title: Option<&str>,
    description: Option<&str>,
    deadline: Instant,
) -> Result<Value, String> {
    let published = match destination {
        RecordingDestination::OzRun { cli, run_id } => {
            upload_to_run(video, cli, run_id, title, description, deadline).await
        }
        RecordingDestination::Directory(directory) => move_into(video, directory)
            .await
            .map(|path| json!({ "status": "saved", "path": path })),
    };
    published.map_err(|error| format!("{error} The recording was kept at {}.", video.display()))
}

async fn upload_to_run(
    video: &Path,
    cli: &Path,
    run_id: &str,
    title: Option<&str>,
    description: Option<&str>,
    deadline: Instant,
) -> Result<Value, String> {
    let artifact_uid = upload_artifact(
        cli,
        upload_args(video, run_id, title, description),
        deadline,
        "recording",
    )
    .await?;
    let mut published = json!({ "status": "uploaded", "artifact_uid": artifact_uid });
    let thumbnail_deadline = deadline.min(Instant::now() + THUMBNAIL_TIMEOUT);
    match upload_thumbnail(video, cli, run_id, &artifact_uid, thumbnail_deadline).await {
        Ok(thumbnail_uid) => published["thumbnail_artifact_uid"] = json!(thumbnail_uid),
        Err(error) => log::warn!("Failed to upload the recording's thumbnail: {error}"),
    }
    let _ = std::fs::remove_file(video);
    Ok(published)
}

/// Uploads a preview frame for the video uploaded as `video_uid`. The server pairs the two by the
/// thumbnail's `{video_uid}-thumb.png` file name.
async fn upload_thumbnail(
    video: &Path,
    cli: &Path,
    run_id: &str,
    video_uid: &str,
    deadline: Instant,
) -> Result<String, String> {
    let thumbnail = tokio::time::timeout_at(
        deadline,
        computer_use::generate_video_thumbnail(video, video_uid),
    )
    .await
    .map_err(|_| "Timed out generating the thumbnail.".to_owned())?
    .map_err(|error| error.to_string())?;
    let uploaded = upload_artifact(
        cli,
        upload_args(&thumbnail, run_id, None, None),
        deadline,
        "recording",
    )
    .await;
    let _ = std::fs::remove_file(&thumbnail);
    uploaded
}

/// Arguments for `artifact upload`, which authenticates with the `WARP_API_KEY` in its
/// environment.
pub(crate) fn upload_args(
    file: &Path,
    run_id: &str,
    title: Option<&str>,
    description: Option<&str>,
) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec![
        "artifact".into(),
        "upload".into(),
        file.into(),
        "--run-id".into(),
        run_id.into(),
        "--output-format".into(),
        "json".into(),
    ];
    for (flag, value) in [("--title", title), ("--description", description)] {
        if let Some(value) = value {
            args.extend([flag.into(), value.into()]);
        }
    }
    args
}

/// Runs the Warp CLI at `cli` with `args` to upload a `subject`, which names what is being
/// uploaded in errors, and returns the uploaded artifact's ID.
async fn upload_artifact(
    cli: &Path,
    args: Vec<OsString>,
    deadline: Instant,
    subject: &str,
) -> Result<String, String> {
    let mut command = Command::new(cli);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let output = tokio::time::timeout_at(deadline, command.output())
        .await
        .map_err(|_| format!("Timed out uploading the {subject}."))?
        .map_err(|error| format!("Failed to run the Warp CLI to upload the {subject}: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "Uploading the {subject} failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    parse_artifact_uid(&output.stdout)
}

/// Reads the uploaded artifact's ID from the CLI's `--output-format json` output.
pub(crate) fn parse_artifact_uid(stdout: &[u8]) -> Result<String, String> {
    #[derive(Deserialize)]
    struct UploadOutput {
        artifact_uid: String,
    }

    String::from_utf8_lossy(stdout)
        .lines()
        .rev()
        .find_map(|line| serde_json::from_str::<UploadOutput>(line.trim()).ok())
        .map(|output| output.artifact_uid)
        .ok_or_else(|| "The Warp CLI didn't report the uploaded artifact's ID.".to_owned())
}

async fn move_into(video: &Path, directory: &Path) -> Result<PathBuf, String> {
    let saving_error = |error: std::io::Error| format!("Failed to save the recording: {error}.");
    tokio::fs::create_dir_all(directory)
        .await
        .map_err(saving_error)?;
    let file_name = video
        .file_name()
        .ok_or_else(|| "The recording has no file name.".to_owned())?;
    let target = directory.join(file_name);
    // Renaming fails across filesystems, so fall back to copying.
    if tokio::fs::rename(video, &target).await.is_err() {
        tokio::fs::copy(video, &target)
            .await
            .map_err(saving_error)?;
        let _ = tokio::fs::remove_file(video).await;
    }
    Ok(target)
}

#[cfg(test)]
#[path = "publish_tests.rs"]
mod tests;
