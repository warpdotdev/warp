//! `warp harness-support` CLI dispatch and the singleton model all subcommands run async work on.
//!
//! Subcommands:
//! - [`ping`] — fetches the current run by task ID and prints its info.
//! - [`report_artifact`] — reports an artifact (a PR, a screenshot, or a video recording)
//!   back to the Oz platform.
//! - [`pr_media_markdown`] — prints the managed artifacts block for the run's pull request
//!   description.
//! - [`media_artifact_links`] — prints shareable links for the run's reported media.

use std::path::Path;

use ai_types::AmbientAgentTaskId;
use anyhow::{Context as _, Result};
#[cfg(target_os = "linux")]
use command::blocking::Command;
use warp_cli::GlobalOptions;
use warp_cli::agent::OutputFormat;
use warp_cli::harness_support::{
    FinishTaskArgs, HarnessSupportArgs, HarnessSupportCommand, MediaArtifactLinksArgs,
    NotifyUserArgs, ReportArtifactArgs, ReportArtifactCommand, ReportExternalReferenceArgs,
    ReportShutdownArgs, ScreenshotArtifactArgs, TaskStatus, VideoArtifactArgs, WaitForEventsArgs,
};
use warp_cli::self_improvement::{
    SelfImprovementArgs, SelfImprovementCommand, SelfImprovementReport,
};
use warp_features::FeatureFlag;
use warpui::platform::TerminationMode;
use warpui::{AppContext, ModelHandle, SingletonEntity};

use super::ambient::is_http_status;
use super::artifact_upload::{
    FileArtifactUploadRequest, FileArtifactUploader, file_size_and_prefix_for_path,
};
use super::common::set_ambient_task_context_from_run_id;
use crate::ai::artifacts::Artifact;
use crate::server::server_api::ServerApiProvider;
use crate::server::server_api::harness_support::{
    HarnessSupportClient, MediaArtifactLinks, PullRequestMediaMarkdown, ReportArtifactResponse,
    UploadTarget,
};
use crate::server::server_api::presigned_upload::{FileUploadBody, upload_to_target};
use crate::util::image::{MIME_SNIFF_BYTES, infer_mime_type};

/// Run harness-support commands.
pub fn run(
    ctx: &mut AppContext,
    global_options: GlobalOptions,
    args: HarnessSupportArgs,
) -> Result<()> {
    if !FeatureFlag::AgentHarness.is_enabled() {
        return Err(anyhow::anyhow!("This feature is not enabled"));
    }

    // Store the run ID so that it's included on all server requests, along with a workload token.
    let task_id = set_ambient_task_context_from_run_id(ctx, &args.run_id)?;
    let runner = ctx.add_singleton_model(|_| HarnessSupportRunner);

    match args.command {
        HarnessSupportCommand::Ping => ping(ctx, runner, task_id, global_options.output_format),
        HarnessSupportCommand::ReportArtifact(report_args) => report_artifact(
            ctx,
            runner,
            task_id,
            report_args,
            global_options.output_format,
        ),
        HarnessSupportCommand::PrMediaMarkdown => {
            pr_media_markdown(ctx, runner, global_options.output_format)
        }
        HarnessSupportCommand::MediaArtifactLinks(links_args) => {
            media_artifact_links(runner, links_args, global_options.output_format, ctx)
        }
        HarnessSupportCommand::ReportExternalReference(args) => {
            report_external_reference(ctx, runner, args, global_options.output_format)
        }
        HarnessSupportCommand::NotifyUser(notify_args) => {
            notify_user(ctx, runner, notify_args, global_options.output_format)
        }
        HarnessSupportCommand::WaitForEvents(wait_args) => {
            wait_for_events(runner, wait_args, global_options.output_format, ctx)
        }
        HarnessSupportCommand::FinishTask(finish_args) => {
            finish_task(ctx, runner, finish_args, global_options.output_format)
        }
        HarnessSupportCommand::ReportShutdown(shutdown_args) => {
            report_shutdown(ctx, runner, shutdown_args, global_options.output_format)
        }
    }
}

pub fn run_self_improvement(
    ctx: &mut AppContext,
    global_options: GlobalOptions,
    args: SelfImprovementArgs,
) -> Result<()> {
    if !FeatureFlag::AgentHarness.is_enabled() {
        anyhow::bail!("This feature is not enabled");
    }
    set_ambient_task_context_from_run_id(ctx, &args.run_id)?;
    let runner = ctx.add_singleton_model(|_| HarnessSupportRunner);
    runner.update(ctx, |_, ctx| {
        let client = ServerApiProvider::as_ref(ctx).get_harness_support_client();
        ctx.spawn(
            async move {
                let SelfImprovementCommand::Report { file } = args.command;
                let report = if file == Path::new("-") {
                    SelfImprovementReport::from_reader(std::io::stdin().lock())?
                } else {
                    SelfImprovementReport::from_reader(
                        std::fs::File::open(&file)
                            .context("Could not open Self-improvement report")?,
                    )?
                };
                client.report_self_improvement(&report).await
            },
            move |_, result, ctx| match result {
                Ok(()) => {
                    match global_options.output_format {
                        OutputFormat::Json | OutputFormat::Ndjson => {
                            println!("{{\"reported\":true}}")
                        }
                        OutputFormat::Pretty | OutputFormat::Text => {
                            println!("Self-improvement assessment reported.");
                        }
                    }
                    ctx.terminate_app(TerminationMode::ForceTerminate, None);
                }
                Err(err) => super::report_fatal_error(err, ctx),
            },
        );
    });
    Ok(())
}

/// Fetch the current run by ID and print its info.
fn ping(
    ctx: &mut AppContext,
    runner: ModelHandle<HarnessSupportRunner>,
    task_id: AmbientAgentTaskId,
    output_format: OutputFormat,
) -> Result<()> {
    runner.update(ctx, |_, ctx| {
        let ai_client = ServerApiProvider::as_ref(ctx).get_ai_client();

        ctx.spawn(
            async move {
                let task = ai_client.get_ambient_agent_task(&task_id).await?;
                Ok(task)
            },
            move |_, result, ctx| match result {
                Ok(task) => {
                    match output_format {
                        OutputFormat::Json | OutputFormat::Ndjson => {
                            let json = serde_json::to_string(&task).unwrap_or_else(|e| {
                                serde_json::json!({"error": e.to_string()}).to_string()
                            });
                            println!("{json}");
                        }
                        OutputFormat::Pretty | OutputFormat::Text => {
                            super::ambient::print_tasks(&[task]);
                        }
                    }
                    ctx.terminate_app(TerminationMode::ForceTerminate, None);
                }
                Err(err) => {
                    super::report_fatal_error(err, ctx);
                }
            },
        );
    });

    Ok(())
}

/// Report an artifact back to the Oz platform.
///
/// Pull requests are reported directly. Screenshots and video recordings are uploaded first:
/// a screenshot goes to a presigned target and becomes a run-scoped SCREENSHOT artifact, like
/// a native `report_screenshot` capture, so pull request descriptions embed it inline; a video
/// becomes a FILE artifact with a thumbnail, like a native `stop_recording` upload.
fn report_artifact(
    ctx: &mut AppContext,
    runner: ModelHandle<HarnessSupportRunner>,
    task_id: AmbientAgentTaskId,
    args: ReportArtifactArgs,
    output_format: OutputFormat,
) -> Result<()> {
    runner.update(ctx, |_, ctx| {
        let provider = ServerApiProvider::as_ref(ctx);
        let client = provider.get_harness_support_client();
        let server_api = provider.get();
        let ai_client = provider.get_ai_client();

        ctx.spawn(
            async move {
                match args.command {
                    ReportArtifactCommand::PullRequest(pr_args) => {
                        let artifact = Artifact::PullRequest {
                            url: pr_args.url,
                            branch: pr_args.branch,
                            repo: None,
                            number: None,
                        };
                        client.report_artifact(&artifact).await
                    }
                    ReportArtifactCommand::Screenshot(screenshot_args) => {
                        report_screenshot(client.as_ref(), screenshot_args).await
                    }
                    ReportArtifactCommand::Video(video_args) => {
                        let uploader = FileArtifactUploader::new(ai_client, server_api);
                        report_video(&uploader, task_id, video_args).await
                    }
                }
            },
            move |_, result, ctx| match result {
                Ok(response) => {
                    match output_format {
                        OutputFormat::Json | OutputFormat::Ndjson => {
                            let json = serde_json::to_string(&response).unwrap_or_else(|e| {
                                serde_json::json!({"error": e.to_string()}).to_string()
                            });
                            println!("{json}");
                        }
                        OutputFormat::Pretty | OutputFormat::Text => {
                            println!("Artifact reported: {}", response.artifact_uid);
                        }
                    }
                    ctx.terminate_app(TerminationMode::ForceTerminate, None);
                }
                Err(err) => {
                    super::report_fatal_error(err, ctx);
                }
            },
        );
    });

    Ok(())
}

/// Upload a screenshot to a presigned target and report it as a SCREENSHOT artifact.
async fn report_screenshot(
    client: &dyn HarnessSupportClient,
    args: ScreenshotArtifactArgs,
) -> Result<ReportArtifactResponse> {
    let (size_bytes, sniff_bytes) = file_size_and_prefix_for_path(&args.path, MIME_SNIFF_BYTES)?;
    if size_bytes == 0 {
        anyhow::bail!("Screenshot '{}' is empty", args.path.display());
    }
    let mime_type = infer_mime_type(&args.path, &sniff_bytes);
    let target = client
        .get_screenshot_upload_target(&mime_type, size_bytes)
        .await
        .context("Failed to get a screenshot upload target")?;
    let upload_target = with_content_type(&target.upload_target, &mime_type);
    upload_to_target(
        client.external_http_client(),
        &upload_target,
        FileUploadBody::new(args.path.clone()),
    )
    .await
    .with_context(|| format!("Failed to upload screenshot '{}'", args.path.display()))?;
    client
        .report_artifact(&Artifact::Screenshot {
            artifact_uid: target.artifact_uid,
            mime_type,
            description: args.description,
        })
        .await
}

/// Upload a video recording as a FILE artifact scoped to the run, then a best-effort
/// `{artifact_uid}-thumb.png` thumbnail the server links to it by filename, mirroring the native
/// recording upload so pull request descriptions render the video as a clickable thumbnail.
async fn report_video(
    uploader: &FileArtifactUploader,
    task_id: AmbientAgentTaskId,
    args: VideoArtifactArgs,
) -> Result<ReportArtifactResponse> {
    let request = FileArtifactUploadRequest {
        path: args.path.clone(),
        run_id: Some(task_id),
        conversation_id: None,
        title: args.title,
        description: args.description,
    };
    let association = uploader.resolve_upload_association(&request).await?;
    let uploaded = uploader
        .upload_with_association(request, association.clone())
        .await
        .with_context(|| format!("Failed to upload video '{}'", args.path.display()))?;
    let artifact_uid = uploaded.artifact.artifact_uid;

    if let Err(err) = upload_video_thumbnail(uploader, task_id, &args.path, &artifact_uid).await {
        log::warn!("Video {artifact_uid} was reported without a thumbnail: {err:#}");
    }

    Ok(ReportArtifactResponse { artifact_uid })
}

async fn upload_video_thumbnail(
    uploader: &FileArtifactUploader,
    task_id: AmbientAgentTaskId,
    video_path: &Path,
    video_artifact_uid: &str,
) -> Result<()> {
    let thumbnail_path =
        computer_use::generate_video_thumbnail(video_path, video_artifact_uid).await?;
    let upload_result = async {
        let request = FileArtifactUploadRequest {
            path: thumbnail_path.clone(),
            run_id: Some(task_id),
            conversation_id: None,
            title: None,
            description: None,
        };
        let association = uploader.resolve_upload_association(&request).await?;
        uploader.upload_with_association(request, association).await
    }
    .await;
    // The thumbnail file is ephemeral regardless of upload outcome.
    let _ = std::fs::remove_file(&thumbnail_path);
    upload_result?;
    Ok(())
}

/// Clone `target` with a `Content-Type` header matching `mime_type` unless the server already
/// set one, so the stored object carries the type the artifact is reported with.
fn with_content_type(target: &UploadTarget, mime_type: &str) -> UploadTarget {
    let mut headers = target.headers.clone();
    if !headers
        .keys()
        .any(|name| name.eq_ignore_ascii_case("content-type"))
    {
        headers.insert("Content-Type".to_string(), mime_type.to_string());
    }
    UploadTarget {
        url: target.url.clone(),
        method: target.method.clone(),
        headers,
        fields: target.fields.clone(),
    }
}

/// Print the managed artifacts block the pull request description should carry.
fn pr_media_markdown(
    ctx: &mut AppContext,
    runner: ModelHandle<HarnessSupportRunner>,
    output_format: OutputFormat,
) -> Result<()> {
    runner.update(ctx, |_, ctx| {
        let client = ServerApiProvider::as_ref(ctx).get_harness_support_client();

        ctx.spawn(
            async move { client.pull_request_media_markdown().await },
            move |_, result, ctx| match result {
                Ok(media) => {
                    match output_format {
                        OutputFormat::Json | OutputFormat::Ndjson => {
                            let json = serde_json::to_string(&media).unwrap_or_else(|e| {
                                serde_json::json!({"error": e.to_string()}).to_string()
                            });
                            println!("{json}");
                        }
                        OutputFormat::Pretty | OutputFormat::Text => {
                            print!("{}", render_pr_media_markdown(&media));
                        }
                    }
                    ctx.terminate_app(TerminationMode::ForceTerminate, None);
                }
                Err(err) => {
                    report_media_command_error(
                        err,
                        "Pull request media is",
                        "pr-media-markdown",
                        ctx,
                    );
                }
            },
        );
    });

    Ok(())
}

/// Ends a media command that failed. A server that predates the command's endpoint, or has the
/// feature turned off, is expected while this rolls out, so it gets a plain message instead of
/// the fatal-error report.
fn report_media_command_error(
    err: anyhow::Error,
    subject: &str,
    command: &str,
    ctx: &mut AppContext,
) {
    match unavailable_on_server_error(&err, subject, command) {
        Some(unavailable) => {
            ctx.terminate_app(TerminationMode::ForceTerminate, Some(Err(unavailable)));
        }
        None => super::report_fatal_error(err, ctx),
    }
}

/// The error to show in place of `err` when it is the server answering 404 for `command`, which
/// both a server without the endpoint and one with the feature turned off do. `subject` names
/// what is unavailable, with its verb (for example "Media artifact links are").
fn unavailable_on_server_error(
    err: &anyhow::Error,
    subject: &str,
    command: &str,
) -> Option<anyhow::Error> {
    is_http_status(err, 404).then(|| {
        anyhow::anyhow!(
            "{subject} not available: this Warp server answered 404 Not Found, which usually \
             means it predates `harness-support {command}` or has the feature turned off."
        )
    })
}

const PR_DESCRIPTION_ARTIFACTS_START: &str = "<!-- warp:pr-description-artifacts start -->";
const PR_DESCRIPTION_ARTIFACTS_END: &str = "<!-- warp:pr-description-artifacts end -->";

/// Lay out the pull request description content the way Oz runs are told to assemble it from
/// the native `get_artifacts_for_pull_request_description` result: one outer artifacts block,
/// present even when empty, holding videos, then screenshots, then plans, with regression
/// context after the block as the final content.
fn render_pr_media_markdown(media: &PullRequestMediaMarkdown) -> String {
    let mut sections = vec![PR_DESCRIPTION_ARTIFACTS_START.to_owned()];
    for block in [&media.video_markdown, &media.screenshot_markdown] {
        if !block.trim().is_empty() {
            sections.push(block.trim_end().to_owned());
        }
    }
    if !media.plan_artifacts.is_empty() {
        let mut plans = String::from("_Plans_:");
        for plan in &media.plan_artifacts {
            plans.push_str(&format!("\n- _[{}]({})_", plan.title, plan.link));
        }
        sections.push(plans);
    }
    sections.push(PR_DESCRIPTION_ARTIFACTS_END.to_owned());
    // warp-server's self-improvement PR validator rejects a description with anything after the
    // last line of the regressions section, a blank line included, so the output ends on it.
    if !media.regressions_markdown.trim().is_empty() {
        sections.push(media.regressions_markdown.trim_end().to_owned());
    }
    let mut out = sections.join("\n\n");
    out.push('\n');
    out
}

/// Print shareable links for the screenshots and video recordings the run reported.
fn media_artifact_links(
    runner: ModelHandle<HarnessSupportRunner>,
    args: MediaArtifactLinksArgs,
    output_format: OutputFormat,
    ctx: &mut AppContext,
) -> Result<()> {
    runner.update(ctx, |_, ctx| {
        let client = ServerApiProvider::as_ref(ctx).get_harness_support_client();

        ctx.spawn(
            async move {
                let response = client
                    .media_artifact_links(args.include_embeddable_urls)
                    .await?;
                match output_format {
                    OutputFormat::Json | OutputFormat::Ndjson => Ok(response.to_string()),
                    OutputFormat::Pretty | OutputFormat::Text => {
                        let links: MediaArtifactLinks = serde_json::from_value(response)
                            .context("Unexpected media artifact links response")?;
                        Ok(render_media_artifact_links(&links))
                    }
                }
            },
            move |_, result: Result<String>, ctx| match result {
                Ok(output) => {
                    println!("{output}");
                    ctx.terminate_app(TerminationMode::ForceTerminate, None);
                }
                Err(err) => {
                    report_media_command_error(
                        err,
                        "Media artifact links are",
                        "media-artifact-links",
                        ctx,
                    );
                }
            },
        );
    });

    Ok(())
}

/// List each artifact under the field names the JSON output uses, omitting fields the server
/// left out.
fn render_media_artifact_links(links: &MediaArtifactLinks) -> String {
    if links.artifacts.is_empty() {
        return "No screenshots or video recordings have been reported for this run.".to_owned();
    }
    let mut lines = Vec::new();
    for artifact in &links.artifacts {
        lines.push(format!("- kind: {}", artifact.kind));
        if !artifact.description.is_empty() {
            lines.push(format!("  description: {}", artifact.description));
        }
        lines.push(format!("  view_link: {}", artifact.view_link));
        if let Some(embed_url) = &artifact.embed_url {
            lines.push(format!("  embed_url: {embed_url}"));
        }
        if let Some(thumbnail_url) = &artifact.thumbnail_url {
            lines.push(format!("  thumbnail_url: {thumbnail_url}"));
        }
    }
    lines.join("\n")
}

/// Report a URL-addressable external reference back to the Oz platform.
///
/// Validates that `--metadata` (when provided) parses as a JSON object before any
/// network call, then builds an `Artifact::ExternalReference` and reports it via
/// the same `report-artifact` endpoint used by pull requests.
fn report_external_reference(
    ctx: &mut AppContext,
    runner: ModelHandle<HarnessSupportRunner>,
    args: ReportExternalReferenceArgs,
    output_format: OutputFormat,
) -> Result<()> {
    let metadata = match args.metadata {
        Some(raw) => {
            let parsed: serde_json::Value = serde_json::from_str(&raw)
                .map_err(|_| anyhow::anyhow!("--metadata must be a JSON object"))?;
            if !parsed.is_object() {
                anyhow::bail!("--metadata must be a JSON object");
            }
            Some(parsed)
        }
        None => None,
    };

    let artifact = Artifact::ExternalReference {
        reference_type: args.reference_type,
        url: args.url,
        title: args.title,
        metadata,
    };

    runner.update(ctx, |_, ctx| {
        let client = ServerApiProvider::as_ref(ctx).get_harness_support_client();

        ctx.spawn(
            async move { client.report_artifact(&artifact).await },
            move |_, result, ctx| match result {
                Ok(response) => {
                    match output_format {
                        OutputFormat::Json | OutputFormat::Ndjson => {
                            let json = serde_json::to_string(&response).unwrap_or_else(|e| {
                                serde_json::json!({"error": e.to_string()}).to_string()
                            });
                            println!("{json}");
                        }
                        OutputFormat::Pretty | OutputFormat::Text => {
                            println!("Artifact reported: {}", response.artifact_uid);
                        }
                    }
                    ctx.terminate_app(TerminationMode::ForceTerminate, None);
                }
                Err(err) => {
                    super::report_fatal_error(err, ctx);
                }
            },
        );
    });

    Ok(())
}

/// Send a progress notification to the task's originating platform.
fn notify_user(
    ctx: &mut AppContext,
    runner: ModelHandle<HarnessSupportRunner>,
    args: NotifyUserArgs,
    output_format: OutputFormat,
) -> Result<()> {
    runner.update(ctx, |_, ctx| {
        let client = ServerApiProvider::as_ref(ctx).get_harness_support_client();

        ctx.spawn(
            async move { client.notify_user(&args.message).await },
            move |_, result, ctx| match result {
                Ok(()) => {
                    match output_format {
                        OutputFormat::Json | OutputFormat::Ndjson => {
                            println!("{{}}");
                        }
                        OutputFormat::Pretty | OutputFormat::Text => {
                            println!("Notification sent.");
                        }
                    }
                    ctx.terminate_app(TerminationMode::ForceTerminate, None);
                }
                Err(err) => {
                    super::report_fatal_error(err, ctx);
                }
            },
        );
    });

    Ok(())
}

fn wait_for_events(
    runner: ModelHandle<HarnessSupportRunner>,
    args: WaitForEventsArgs,
    output_format: OutputFormat,
    ctx: &mut AppContext,
) -> Result<()> {
    runner.update(ctx, |_, ctx| {
        let client = ServerApiProvider::as_ref(ctx).get_harness_support_client();

        ctx.spawn(
            async move { client.wait_for_events(&args.run_ids).await },
            move |_, result, ctx| match result {
                Ok(response) => {
                    match output_format {
                        OutputFormat::Json | OutputFormat::Ndjson => {
                            println!("{}", serde_json::to_string(&response).unwrap());
                        }
                        OutputFormat::Pretty | OutputFormat::Text => {
                            println!(
                                "Waiting on runs: {}",
                                response.waiting_on_run_ids.join(", ")
                            );
                        }
                    }
                    ctx.terminate_app(TerminationMode::ForceTerminate, None);
                }
                Err(err) => super::report_fatal_error(err, ctx),
            },
        );
    });

    Ok(())
}

/// Report task completion or failure.
fn finish_task(
    ctx: &mut AppContext,
    runner: ModelHandle<HarnessSupportRunner>,
    args: FinishTaskArgs,
    output_format: OutputFormat,
) -> Result<()> {
    runner.update(ctx, |_, ctx| {
        let client = ServerApiProvider::as_ref(ctx).get_harness_support_client();

        ctx.spawn(
            async move {
                let success = args.status == TaskStatus::Success;
                client.finish_task(success, &args.summary).await
            },
            move |_, result, ctx| match result {
                Ok(()) => {
                    match output_format {
                        OutputFormat::Json | OutputFormat::Ndjson => {
                            println!("{{}}");
                        }
                        OutputFormat::Pretty | OutputFormat::Text => {
                            println!("Task finished.");
                        }
                    }
                    ctx.terminate_app(TerminationMode::ForceTerminate, None);
                }
                Err(err) => {
                    super::report_fatal_error(err, ctx);
                }
            },
        );
    });

    Ok(())
}

/// Report that the agent process is shutting down.
///
/// Routes to `report_clean_shutdown` or `report_error_shutdown` on the API client
/// depending on whether error arguments were provided.
fn report_shutdown(
    ctx: &mut AppContext,
    runner: ModelHandle<HarnessSupportRunner>,
    mut args: ReportShutdownArgs,
    output_format: OutputFormat,
) -> Result<()> {
    if let Some(evidence) = detect_oom_shutdown(args.exit_code, args.pid) {
        apply_oom_classification(&mut args, evidence);
    }
    runner.update(ctx, |_, ctx| {
        let client = ServerApiProvider::as_ref(ctx).get_harness_support_client();

        ctx.spawn(
            async move {
                match (args.error_category, args.error_message, args.exit_code) {
                    (Some(category), Some(message), exit_code) => {
                        client
                            .report_error_shutdown(category, message, exit_code)
                            .await
                    }
                    (None, None, None) => client.report_clean_shutdown().await,
                    _ => anyhow::bail!(
                        "--error-category and --error-message must be provided together; --exit-code is only valid for abnormal shutdown"
                    ),
                }
            },
            move |_, result, ctx| match result {
                Ok(()) => {
                    match output_format {
                        OutputFormat::Json | OutputFormat::Ndjson => {
                            println!("{{}}");
                        }
                        OutputFormat::Pretty | OutputFormat::Text => {
                            println!("Shutdown reported.");
                        }
                    }
                    ctx.terminate_app(TerminationMode::ForceTerminate, None);
                }
                Err(err) => {
                    super::report_fatal_error(err, ctx);
                }
            },
        );
    });

    Ok(())
}

/// Results of attempting to infer whether or not the Warp agent process was OOM-killed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct OomDetectionResult {
    /// The process exited with status 137, conventionally reserved for the OOM killer.
    exit_status: bool,
    /// Kernel logs include a reference to the OOM killer terminating the process.
    kernel_logs: bool,
}

impl OomDetectionResult {
    fn was_oom(&self) -> bool {
        self.exit_status || self.kernel_logs
    }
}

fn apply_oom_classification(args: &mut ReportShutdownArgs, result: OomDetectionResult) {
    if !result.was_oom() {
        return;
    }

    log::info!(
        "Classifying shutdown as OOM: exit status 137 = {}, kernel logs = {}",
        result.exit_status,
        result.kernel_logs
    );
    tracing::info!(
        exit_status_137 = result.exit_status,
        kernel_logs = result.kernel_logs,
        "Classifying shutdown as OOM"
    );

    args.error_category = Some("oom".to_string());
    args.error_message = Some("The agent sandbox ran out of memory.".to_string());
}

fn detect_oom_shutdown(exit_code: Option<u8>, pid: Option<u32>) -> Option<OomDetectionResult> {
    let mut result = OomDetectionResult {
        exit_status: exit_code.is_some_and(|code| code == 137),
        kernel_logs: false,
    };

    // Only check kernel logs (potentially expensive) if the process failed.
    if exit_code.is_some_and(|code| code != 0) {
        result.kernel_logs = pid.is_some_and(kernel_logs_contain_oom_for_pid);
    }

    if result.was_oom() { Some(result) } else { None }
}

#[cfg(target_os = "linux")]
fn kernel_log_commands() -> [(&'static str, &'static [&'static str]); 2] {
    const DMESG_ARGS: &[&str] = &["--level=info,warn,err,crit,alert,emerg", "--color=never"];
    const JOURNALCTL_ARGS: &[&str] = &[
        "-k",
        "--priority=0..6",
        "--no-pager",
        "--grep=(?i)(oom-kill:|out of memory: killed process)",
    ];

    [("dmesg", DMESG_ARGS), ("journalctl", JOURNALCTL_ARGS)]
}

#[cfg(target_os = "linux")]
fn kernel_logs_contain_oom_for_pid(pid: u32) -> bool {
    kernel_log_commands()
        .into_iter()
        .filter_map(|(program, args)| Command::new(program).args(args).output().ok())
        .filter(|output| output.status.success())
        .any(|output| {
            String::from_utf8_lossy(&output.stdout)
                .lines()
                .any(|line| oom_kill_line_matches_pid(line, pid))
        })
}

#[cfg(not(target_os = "linux"))]
fn kernel_logs_contain_oom_for_pid(_: u32) -> bool {
    false
}

#[cfg(any(target_os = "linux", test))]
fn oom_kill_line_matches_pid(line: &str, pid: u32) -> bool {
    let pid = pid.to_string();
    // Linux emits this victim format in `oom_kill_process`:
    // https://github.com/torvalds/linux/blob/fc5def2c2ad049588c875d86c7408537300ee43e/mm/oom_kill.c#L949-L950
    let killed_process = (line.contains("Out of memory:") || line.contains("out of memory:"))
        && line
            .match_indices("Killed process ")
            .any(|(index, prefix)| {
                let suffix = &line[index + prefix.len()..];
                suffix
                    .strip_prefix(&pid)
                    .is_some_and(|suffix| suffix.starts_with(" ("))
            });
    if killed_process {
        return true;
    }

    // Linux emits this victim format in `dump_oom_victim`:
    // https://github.com/torvalds/linux/blob/fc5def2c2ad049588c875d86c7408537300ee43e/mm/oom_kill.c#L442-L451
    line.contains("oom-kill:")
        && line.match_indices("pid=").any(|(index, prefix)| {
            let field_start = index + prefix.len();
            let valid_start = index == 0
                || line[..index].chars().next_back().is_some_and(|character| {
                    character == ',' || character == ':' || character.is_ascii_whitespace()
                });
            valid_start
                && line[field_start..]
                    .strip_prefix(&pid)
                    .is_some_and(|suffix| {
                        suffix.chars().next().is_none_or(|character| {
                            character == ',' || character.is_ascii_whitespace()
                        })
                    })
        })
}

/// Singleton model for running async harness-support operations.
struct HarnessSupportRunner;

impl warpui::Entity for HarnessSupportRunner {
    type Event = ();
}

impl SingletonEntity for HarnessSupportRunner {}

#[cfg(test)]
#[path = "harness_support_tests.rs"]
mod tests;
