#[cfg(unix)]
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use computer_use::{
    ActionResult, Actor, Options, Platform, Recorder, RecordingConfig, RecordingError,
    RecordingHandle, RecordingOutput, Screenshot, ScreenshotParams, TargetedAction, Vector2I,
};

use crate::session::ActorFactory;
use crate::{ComputerUseMcpConfig, ImageConstraints, KeyDialect};

pub(crate) const NATIVE_SIZE: (u32, u32) = (2940, 1912);

pub(crate) fn test_config() -> ComputerUseMcpConfig {
    ComputerUseMcpConfig {
        image_constraints: ImageConstraints::ANTHROPIC,
        key_dialect: KeyDialect::Anthropic,
        settle_delay: Duration::from_millis(500),
        recording: None,
        recording_end_card: false,
        narration_enabled: false,
        screenshots: None,
    }
}

/// Writes an executable that stands in for the Warp CLI: it records its arguments next to itself
/// and then runs `body`.
#[cfg(unix)]
pub(crate) fn fake_cli(directory: &Path, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt as _;

    let cli = directory.join("oz");
    std::fs::write(
        &cli,
        format!("#!/bin/sh\nprintf '%s\\n' \"$@\" >> \"$(dirname \"$0\")/args.txt\"\n{body}\n"),
    )
    .unwrap();
    std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
    cli
}

/// A [`fake_cli`] body for `harness-support report-artifact screenshot`: it keeps a copy of the
/// reported image as `reported-image` next to the CLI and reports it as `artifact-123`.
#[cfg(unix)]
pub(crate) const REPORT_SCREENSHOT_CLI_BODY: &str = r#"cp "$7" "$(dirname "$0")/reported-image"
echo '{"artifact_uid":"artifact-123"}'"#;

/// A recorder whose recordings start but can't be finalized, since that needs real video.
pub(crate) struct FakeRecorder;

#[async_trait]
impl Recorder for FakeRecorder {
    async fn start(&self, _config: RecordingConfig) -> Result<RecordingHandle, RecordingError> {
        Ok(RecordingHandle::new_test(1920, 1080).0)
    }

    async fn stop(&self, _handle: RecordingHandle) -> Result<RecordingOutput, RecordingError> {
        Err(RecordingError::Finalize {
            reason: "test recordings have no video".to_owned(),
        })
    }
}

/// A batch of actions the fake actor was asked to perform.
#[derive(Debug, Clone)]
pub(crate) struct RecordedBatch {
    pub actions: Vec<TargetedAction>,
    pub screenshot_params: Option<ScreenshotParams>,
    /// Whether the batch was performed with a recording's pointer sink.
    pub recorded: bool,
}

/// Shared view of everything performed by the actors a [`FakeActorFactory`] creates.
#[derive(Clone, Default)]
pub(crate) struct FakeActorLog {
    pub batches: Arc<Mutex<Vec<RecordedBatch>>>,
    pub actors_created: Arc<Mutex<usize>>,
    /// When set, the next batch with input actions fails with this error.
    pub fail_next_input: Arc<Mutex<Option<String>>>,
}

impl FakeActorLog {
    pub fn batches(&self) -> Vec<RecordedBatch> {
        self.batches.lock().unwrap().clone()
    }

    pub fn actors_created(&self) -> usize {
        *self.actors_created.lock().unwrap()
    }

    pub fn fail_next_input(&self, error: &str) {
        *self.fail_next_input.lock().unwrap() = Some(error.to_owned());
    }

    pub fn factory(&self) -> ActorFactory {
        let log = self.clone();
        Box::new(move || {
            *log.actors_created.lock().unwrap() += 1;
            Box::new(FakeActor { log: log.clone() })
        })
    }
}

struct FakeActor {
    log: FakeActorLog,
}

#[async_trait]
impl Actor for FakeActor {
    fn platform(&self) -> Option<Platform> {
        Some(Platform::LinuxX11)
    }

    async fn perform_actions(
        &mut self,
        actions: &[TargetedAction],
        options: Options,
    ) -> Result<ActionResult, String> {
        self.log.batches.lock().unwrap().push(RecordedBatch {
            actions: actions.to_vec(),
            screenshot_params: options.screenshot_params,
            recorded: options.pointer_sink.is_some(),
        });
        if !actions.is_empty()
            && let Some(error) = self.log.fail_next_input.lock().unwrap().take()
        {
            return Err(error);
        }
        let screenshot = options.screenshot_params.map(synthetic_screenshot);
        Ok(ActionResult::legacy(
            screenshot,
            Some(Vector2I::new(1470, 956)),
        ))
    }
}

pub(crate) const FULL_SCREEN_IMAGE: &[u8] = b"\x89PNG fake";
pub(crate) const REGION_IMAGE: &[u8] = b"\x89PNG fake region";

/// Builds a screenshot with the dimensions the real actors would produce for `params`.
pub(crate) fn synthetic_screenshot(params: ScreenshotParams) -> Screenshot {
    let (native_width, native_height) = match params.region {
        Some(region) => {
            let size = region.bottom_right - region.top_left;
            (size.x() as u32, size.y() as u32)
        }
        None => NATIVE_SIZE,
    };
    let scale = computer_use::screenshot_scale_factor(
        native_width,
        native_height,
        params.max_long_edge_px,
        params.max_total_px,
    );
    let scaled = |value: u32| (value as f64 * scale).max(1.0).round() as usize;
    let data = match params.region {
        Some(_) => REGION_IMAGE,
        None => FULL_SCREEN_IMAGE,
    };
    Screenshot {
        width: scaled(native_width),
        height: scaled(native_height),
        original_width: native_width as usize,
        original_height: native_height as usize,
        data: data.to_vec(),
        mime_type: "image/png".into(),
    }
}
