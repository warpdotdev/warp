use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use ai_types::AmbientAgentTaskId;
use anyhow::{Error, Result, anyhow};
use warp_harness_usage::api::HarnessSessionOrigin;
use warpui::r#async::executor::Background;

use super::save_coordinator::{SaveCoordinator, SaveOperation, final_save_budget};
use super::transcript_persistence::UploadedTranscriptUsage;
use super::usage_reporting::{CaptureIdentity, UsageReporter};
use crate::{HarnessUsageCapability, SavePoint, UsagePublisher};

pub struct PersistenceOutcome {
    // Transcript and block persistence determine save success. Usage publication is best-effort
    // and therefore does not contribute to this result.
    result: Result<()>,
    // This is present only when the raw transcript upload succeeded, so derived usage is never
    // published without its corresponding transcript.
    uploaded_usage: Option<UploadedTranscriptUsage>,
}

impl PersistenceOutcome {
    pub fn skipped() -> Self {
        // Intentional no-ops are successful without implying that either artifact was saved.
        Self {
            result: Ok(()),
            uploaded_usage: None,
        }
    }

    pub fn failed(error: Error) -> Self {
        // Failures before persistence starts cannot make derived usage eligible for publication.
        Self {
            result: Err(error),
            uploaded_usage: None,
        }
    }

    pub fn without_transcript(result: Result<()>) -> Self {
        // Harnesses without transcript persistence still report the result of their other
        // artifact (a block snapshot or native conversation data).
        Self {
            result,
            uploaded_usage: None,
        }
    }

    #[cfg(test)]
    pub fn into_result(self) -> Result<()> {
        self.result
    }
}

#[derive(Default)]
pub struct HarnessPersistence {
    // Coalesces frequent save requests and ensures transcript/block saves run serially.
    saves: SaveCoordinator,
    // Publishes the newest eligible usage snapshot independently of durable artifact saves.
    usage: UsageReporter,
}

impl HarnessPersistence {
    /// Overrides how long a save request is held for coalescing before it runs.
    pub fn with_save_debounce(mut self, interval: Duration) -> Self {
        self.saves = SaveCoordinator::new(interval);
        self
    }

    pub fn initialize(
        &self,
        client: Arc<dyn UsagePublisher>,
        task_id: Option<AmbientAgentTaskId>,
        capability: Option<HarnessUsageCapability>,
    ) {
        // Usage reporting is enabled only when startup supplied both a task and an
        // execution-bound server capability. Transcript and block persistence remain enabled.
        self.usage.initialize(client, task_id, capability);
    }

    pub fn set_session_origin(&self, origin: HarnessSessionOrigin) {
        self.usage.set_session_origin(origin);
    }

    pub fn is_reporting_enabled(&self) -> bool {
        self.usage.is_enabled()
    }

    pub fn begin_capture(&self) -> Option<CaptureIdentity> {
        // Reserve the execution and monotonic sequence identity before extraction. None tells the
        // caller to persist the transcript without producing a usage request.
        self.usage.begin_capture()
    }

    pub fn enqueue(
        &self,
        save_point: SavePoint,
        background: &Arc<Background>,
        operation: SaveOperation,
    ) {
        // SaveCoordinator installs only the first operation; subsequent calls enqueue work against
        // the same runner-scoped closure.
        self.saves.set_worker_operation(operation);
        self.saves.enqueue(save_point, background);
    }

    pub async fn finalize(&self, final_save: impl Future<Output = Result<()>>) -> Result<()> {
        let budget = final_save_budget();
        // One deadline covers the entire shutdown sequence: drain or cancel an ordinary save, run
        // the final capture/upload, then give any remaining time to usage publication.
        self.saves
            .finalize(final_save, self.usage.close_and_drain(budget), budget)
            .await
    }

    pub fn complete(&self, outcome: PersistenceOutcome, background: &Background) -> Result<()> {
        // UploadedTranscriptUsage can only be constructed after the raw transcript upload
        // succeeds. Stage it even if the parallel block snapshot failed.
        if let Some(uploaded_usage) = outcome.uploaded_usage {
            self.usage.stage_uploaded(uploaded_usage, background);
        }
        // Publication continues on its own worker and never changes durable save success.
        outcome.result
    }
}

pub async fn save_transcript_and_block(
    transcript: impl Future<Output = Result<UploadedTranscriptUsage>>,
    block: impl Future<Output = Result<()>>,
) -> PersistenceOutcome {
    save_transcript_and_artifact(transcript, block, "block snapshot").await
}

pub async fn save_transcript_and_conversation_data(
    transcript: impl Future<Output = Result<UploadedTranscriptUsage>>,
    conversation_data: impl Future<Output = Result<()>>,
) -> PersistenceOutcome {
    save_transcript_and_artifact(transcript, conversation_data, "conversation data").await
}

async fn save_transcript_and_artifact(
    transcript: impl Future<Output = Result<UploadedTranscriptUsage>>,
    artifact: impl Future<Output = Result<()>>,
    artifact_name: &str,
) -> PersistenceOutcome {
    // The transcript and the other artifact are independent, so neither upload should delay
    // starting the other.
    let (transcript, artifact) = futures::join!(transcript, artifact);
    match (transcript, artifact) {
        (Ok(uploaded_usage), Ok(())) => PersistenceOutcome {
            result: Ok(()),
            uploaded_usage: Some(uploaded_usage),
        },
        // Preserve eligible usage from the successfully uploaded transcript while still surfacing
        // the artifact failure to the save coordinator.
        (Ok(uploaded_usage), Err(error)) => PersistenceOutcome {
            result: Err(error.context(format!("Harness {artifact_name} save failed"))),
            uploaded_usage: Some(uploaded_usage),
        },
        // A failed transcript upload makes its derived usage ineligible, regardless of whether the
        // independent artifact succeeded.
        (Err(error), Ok(())) => PersistenceOutcome {
            result: Err(error.context("Harness transcript save failed")),
            uploaded_usage: None,
        },
        // Concurrent uploads do not short-circuit, so retain both causes when neither artifact was
        // persisted.
        (Err(transcript), Err(artifact)) => PersistenceOutcome {
            result: Err(anyhow!(
                "Harness transcript and {artifact_name} saves failed: \
                 transcript={transcript:#}; {artifact_name}={artifact:#}"
            )),
            uploaded_usage: None,
        },
    }
}

#[cfg(test)]
#[path = "harness_persistence_tests.rs"]
mod tests;
