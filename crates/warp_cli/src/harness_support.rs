use std::path::PathBuf;

use clap::{Args, Subcommand, ValueEnum};

/// Commands to support third-party agent harnesses running within Oz.
///
/// These commands are invoked by external agent harnesses (e.g. Claude Code)
/// during a cloud agent run to interact with Oz platform APIs.
#[derive(Debug, Clone, Args)]
pub struct HarnessSupportArgs {
    /// The run ID to associate with harness-support API calls.
    #[arg(long = "run-id", env = "OZ_RUN_ID")]
    pub run_id: String,

    #[command(subcommand)]
    pub command: HarnessSupportCommand,
}

impl HarnessSupportCommand {
    pub(crate) fn as_str_for_tracing(&self) -> &'static str {
        match self {
            HarnessSupportCommand::SynthesizeNarration => "harness-support synthesize-narration",
            HarnessSupportCommand::Ping => "harness-support ping",
            HarnessSupportCommand::ReportArtifact(_) => "harness-support report-artifact",
            HarnessSupportCommand::ReportExternalReference(_) => {
                "harness-support report-external-reference"
            }
            HarnessSupportCommand::NotifyUser(_) => "harness-support notify-user",
            HarnessSupportCommand::WaitForEvents(_) => "harness-support wait-for-events",
            HarnessSupportCommand::FinishTask(_) => "harness-support finish-task",
            HarnessSupportCommand::ReportShutdown(_) => "harness-support report-shutdown",
            HarnessSupportCommand::PrMediaMarkdown => "harness-support pr-media-markdown",
            HarnessSupportCommand::MediaArtifactLinks(_) => "harness-support media-artifact-links",
        }
    }
}

#[derive(Debug, Clone, Subcommand)]
pub enum HarnessSupportCommand {
    /// Verify connectivity by fetching and displaying the current run.
    #[command(hide = true)]
    Ping,
    /// Synthesize a JSON array of narration lines supplied on stdin.
    #[command(hide = true)]
    SynthesizeNarration,

    /// Report an artifact back to the Oz platform.
    ReportArtifact(ReportArtifactArgs),

    /// Report a URL-addressable external reference (e.g. a filed Linear issue, a spec
    /// document, a deployed preview) back to the Oz platform as an `EXTERNAL_REFERENCE`
    /// artifact.
    ReportExternalReference(ReportExternalReferenceArgs),

    /// Send a progress notification to the task's originating platform (Slack, Linear, etc.).
    NotifyUser(NotifyUserArgs),

    /// Wait for inbound lifecycle or message events from other agents.
    WaitForEvents(WaitForEventsArgs),

    /// Report task completion or failure, as well as a summary of the task.
    FinishTask(FinishTaskArgs),

    /// Report that the agent process is shutting down.
    ReportShutdown(ReportShutdownArgs),

    /// Print the links and managed media blocks (screenshots and video recordings reported
    /// by this run) that the pull request description should carry.
    PrMediaMarkdown,

    /// Print shareable links for the screenshots and video recordings reported by this run, for
    /// posting anywhere other than a pull request description.
    MediaArtifactLinks(MediaArtifactLinksArgs),
}

#[derive(Debug, Clone, Args)]
pub struct ReportArtifactArgs {
    #[command(subcommand)]
    pub command: ReportArtifactCommand,
}

#[derive(Debug, Clone, Subcommand)]
pub enum ReportArtifactCommand {
    /// Report a pull request artifact.
    PullRequest(PullRequestArtifactArgs),

    /// Upload a screenshot captured in the sandbox and report it as a run artifact, so pull
    /// request descriptions embed it inline.
    Screenshot(ScreenshotArtifactArgs),

    /// Upload a video recording captured in the sandbox and report it as a run artifact.
    Video(VideoArtifactArgs),
}

#[derive(Debug, Clone, Args)]
pub struct PullRequestArtifactArgs {
    /// URL of the pull request.
    #[arg(long)]
    pub url: String,

    /// Branch name associated with the pull request.
    #[arg(long)]
    pub branch: String,
}

#[derive(Debug, Clone, Args)]
pub struct ScreenshotArtifactArgs {
    /// Path to the screenshot image (PNG, JPEG, WebP, or GIF).
    #[arg(long)]
    pub path: PathBuf,

    /// What the screenshot shows; used as its caption.
    #[arg(long)]
    pub description: Option<String>,
}

#[derive(Debug, Clone, Args)]
pub struct VideoArtifactArgs {
    /// Path to the video recording.
    #[arg(long)]
    pub path: PathBuf,

    /// Short human-readable title for the recording.
    #[arg(long)]
    pub title: Option<String>,

    /// One or two sentences describing what happens in the recording.
    #[arg(long)]
    pub description: Option<String>,
}

#[derive(Debug, Clone, Args)]
pub struct MediaArtifactLinksArgs {
    /// Also request direct URLs for embedding the media inline, which makes the run's media
    /// publicly accessible to anyone with the link. They are returned only when the team's
    /// artifact attachment policy allows embedding.
    #[arg(long)]
    pub include_embeddable_urls: bool,
}

#[derive(Debug, Clone, Args)]
pub struct ReportExternalReferenceArgs {
    /// Component reporting a Factory review branch; omitted values remain unknown.
    #[arg(long, value_parser = ["factory_ui", "factory_agent", "unknown"])]
    pub origin: Option<String>,

    /// URL of the external reference (required, max 2048 chars).
    #[arg(long)]
    pub url: String,

    /// Reference type (required, max 256 chars, e.g. "LINEAR_ISSUE", "GITHUB_PR").
    #[arg(long = "reference-type")]
    pub reference_type: String,

    /// Optional human-readable title.
    #[arg(long)]
    pub title: Option<String>,

    /// Optional metadata as a JSON object string (e.g. '{"key":"val"}').
    #[arg(long)]
    pub metadata: Option<String>,
}

#[derive(Debug, Clone, Args)]
pub struct NotifyUserArgs {
    /// The message to send as a progress update.
    #[arg(long)]
    pub message: String,
}

#[derive(Debug, Clone, Args)]
pub struct WaitForEventsArgs {
    /// Run IDs whose work you are waiting on. Any inbound event can resume the run.
    #[arg(long, required = true, num_args = 1..)]
    pub run_ids: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum TaskStatus {
    Success,
    Failure,
}

#[derive(Debug, Clone, Args)]
pub struct FinishTaskArgs {
    /// Whether the task succeeded or failed.
    #[arg(long)]
    pub status: TaskStatus,

    /// A summary of the task outcome.
    #[arg(long)]
    pub summary: String,
}

#[derive(Debug, Clone, Args)]
pub struct ReportShutdownArgs {
    /// Error category for abnormal shutdown (e.g. "oom", "timeout").
    /// Omit for clean shutdown.
    #[arg(long)]
    pub error_category: Option<String>,

    /// Human-readable error message for abnormal shutdown.
    /// Omit for clean shutdown.
    #[arg(long)]
    pub error_message: Option<String>,

    /// PID of the agent process that exited.
    #[arg(long)]
    pub pid: Option<u32>,
    /// Process exit code for abnormal shutdown.
    /// Omit for clean shutdown or when the exit code is unavailable.
    #[arg(long, value_parser = clap::value_parser!(u8).range(1..))]
    pub exit_code: Option<u8>,
}
