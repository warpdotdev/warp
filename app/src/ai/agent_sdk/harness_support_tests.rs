use warp_cli::harness_support::ReportShutdownArgs;
use warp_server_client::HttpStatusError;

#[cfg(target_os = "linux")]
use super::kernel_log_commands;
use super::{
    OomDetectionResult, apply_oom_classification, detect_oom_shutdown, oom_kill_line_matches_pid,
    render_media_artifact_links, render_pr_media_markdown, unavailable_on_server_error,
};
use crate::server::server_api::harness_support::{
    MediaArtifactLink, MediaArtifactLinks, PlanArtifactLink, PullRequestMediaMarkdown,
};

fn server_error(status: u16, body: &str) -> anyhow::Error {
    anyhow::Error::new(HttpStatusError::new(status, body.to_string())).context("API request failed")
}

#[test]
fn a_404_from_the_server_is_reported_as_the_command_being_unavailable() {
    let err = server_error(404, "404 page not found");

    let unavailable =
        unavailable_on_server_error(&err, "Media artifact links are", "media-artifact-links")
            .expect("a 404 means the server does not offer the command");

    assert_eq!(
        unavailable.to_string(),
        "Media artifact links are not available: this Warp server answered 404 Not Found, which \
         usually means it predates `harness-support media-artifact-links` or has the feature \
         turned off."
    );
}

#[test]
fn other_server_errors_are_not_reported_as_the_command_being_unavailable() {
    let err = server_error(403, r#"{"error":"forbidden"}"#);

    assert!(
        unavailable_on_server_error(&err, "Media artifact links are", "media-artifact-links")
            .is_none()
    );
}

fn pr_media(
    video_markdown: &str,
    screenshot_markdown: &str,
    regressions_markdown: &str,
    plan_artifacts: Vec<PlanArtifactLink>,
) -> PullRequestMediaMarkdown {
    PullRequestMediaMarkdown {
        conversation_link: "https://app.warp.dev/conversation/c1".to_string(),
        run_link: "https://app.warp.dev/runs/r1".to_string(),
        plan_artifacts,
        screenshot_markdown: screenshot_markdown.to_string(),
        video_markdown: video_markdown.to_string(),
        regressions_markdown: regressions_markdown.to_string(),
    }
}

#[test]
fn pr_media_block_orders_videos_screenshots_and_plans_with_regressions_after_it() {
    let media = pr_media(
        "<!-- videos -->\n",
        "<!-- screenshots -->\n",
        "<!-- regressions -->\n",
        vec![
            PlanArtifactLink {
                title: "Plan A".to_string(),
                link: "https://app.warp.dev/drive/notebook/a".to_string(),
            },
            PlanArtifactLink {
                title: "Plan B".to_string(),
                link: "https://app.warp.dev/drive/notebook/b".to_string(),
            },
        ],
    );

    assert_eq!(
        render_pr_media_markdown(&media),
        "<!-- warp:pr-description-artifacts start -->\n\
         \n\
         <!-- videos -->\n\
         \n\
         <!-- screenshots -->\n\
         \n\
         _Plans_:\n\
         - _[Plan A](https://app.warp.dev/drive/notebook/a)_\n\
         - _[Plan B](https://app.warp.dev/drive/notebook/b)_\n\
         \n\
         <!-- warp:pr-description-artifacts end -->\n\
         \n\
         <!-- regressions -->\n"
    );
}

#[test]
fn pr_media_output_ends_on_the_last_line_of_the_regressions_section() {
    let media = pr_media(
        "",
        "",
        "## Runs addressed\n\
         \n\
         Self-improvement runs investigate scorer failures and may update agent instructions. \
         Counts are consumed failure scores, not measured improvements.\n\
         \n\
         | Scorer | Consumed failures | Failed runs addressed |\n\
         | --- | ---: | --- |\n\
         | Accuracy | 2 | run-a, run-b |\n\
         \n\
         \n",
        Vec::new(),
    );

    assert_eq!(
        render_pr_media_markdown(&media),
        "<!-- warp:pr-description-artifacts start -->\n\
         \n\
         <!-- warp:pr-description-artifacts end -->\n\
         \n\
         ## Runs addressed\n\
         \n\
         Self-improvement runs investigate scorer failures and may update agent instructions. \
         Counts are consumed failure scores, not measured improvements.\n\
         \n\
         | Scorer | Consumed failures | Failed runs addressed |\n\
         | --- | ---: | --- |\n\
         | Accuracy | 2 | run-a, run-b |\n"
    );
}

#[test]
fn pr_media_block_is_present_when_there_is_nothing_to_put_in_it() {
    let media = pr_media("", "", "", Vec::new());

    assert_eq!(
        render_pr_media_markdown(&media),
        "<!-- warp:pr-description-artifacts start -->\n\
         \n\
         <!-- warp:pr-description-artifacts end -->\n"
    );
}

#[test]
fn media_artifact_links_list_each_artifact_under_the_json_field_names() {
    let links = MediaArtifactLinks {
        artifacts: vec![
            MediaArtifactLink {
                kind: "IMAGE".to_string(),
                description: "Login page after submit".to_string(),
                view_link: "https://app.warp.dev/artifacts/a1".to_string(),
                embed_url: None,
                thumbnail_url: None,
            },
            MediaArtifactLink {
                kind: "VIDEO".to_string(),
                description: String::new(),
                view_link: "https://app.warp.dev/artifacts/v1".to_string(),
                embed_url: Some("https://app.warp.dev/api/v1/artifacts/v1/download".to_string()),
                thumbnail_url: Some(
                    "https://app.warp.dev/api/v1/artifacts/t1/download".to_string(),
                ),
            },
        ],
    };

    assert_eq!(
        render_media_artifact_links(&links),
        "- kind: IMAGE\n\
         \x20 description: Login page after submit\n\
         \x20 view_link: https://app.warp.dev/artifacts/a1\n\
         - kind: VIDEO\n\
         \x20 view_link: https://app.warp.dev/artifacts/v1\n\
         \x20 embed_url: https://app.warp.dev/api/v1/artifacts/v1/download\n\
         \x20 thumbnail_url: https://app.warp.dev/api/v1/artifacts/t1/download"
    );
}

#[test]
fn media_artifact_links_say_when_nothing_has_been_reported() {
    let links = MediaArtifactLinks {
        artifacts: Vec::new(),
    };

    assert_eq!(
        render_media_artifact_links(&links),
        "No screenshots or video recordings have been reported for this run."
    );
}

#[test]
fn matches_out_of_memory_killed_process_line_for_pid() {
    assert!(oom_kill_line_matches_pid(
        "[123.456] Out of memory: Killed process 4242 (warp) total-vm:1000kB",
        4242
    ));
}

#[test]
fn matches_memory_cgroup_killed_process_line_for_pid() {
    assert!(oom_kill_line_matches_pid(
        "[123.456] Memory cgroup out of memory: Killed process 4242 (oz) total-vm:1000kB",
        4242
    ));
}

#[test]
fn matches_compact_oom_kill_pid_field() {
    assert!(oom_kill_line_matches_pid(
        "[123.456] oom-kill:constraint=CONSTRAINT_MEMCG,task=oz,pid=4242,uid=1000",
        4242
    ));
}

#[test]
fn matches_spaced_oom_kill_pid_field() {
    assert!(oom_kill_line_matches_pid(
        "[123.456] oom-kill: task=oz-dev, pid=4242, uid=1000",
        4242
    ));
}

#[test]
fn rejects_killed_process_line_without_oom_marker() {
    assert!(!oom_kill_line_matches_pid(
        "[123.456] Killed process 4242 (warp) with signal SIGKILL",
        4242
    ));
}

#[test]
fn rejects_generic_pid_field() {
    assert!(!oom_kill_line_matches_pid(
        "[123.456] agent pid=4242 exited",
        4242
    ));
}

#[test]
fn rejects_oom_killer_invocation_without_victim() {
    assert!(!oom_kill_line_matches_pid(
        "[123.456] invoked oom-killer: gfp_mask=0x0",
        4242
    ));
}

#[test]
fn rejects_killed_process_line_for_longer_pid() {
    assert!(!oom_kill_line_matches_pid(
        "[123.456] Out of memory: Killed process 42420 (warp) total-vm:1000kB",
        4242
    ));
}

#[test]
fn rejects_oom_kill_field_for_longer_pid() {
    assert!(!oom_kill_line_matches_pid(
        "[123.456] oom-kill:constraint=CONSTRAINT_MEMCG,task=oz,pid=42420,uid=1000",
        4242
    ));
}

#[test]
fn rejects_oom_kill_pid_with_non_delimiter_suffix() {
    assert!(!oom_kill_line_matches_pid(
        "[123.456] oom-kill:constraint=CONSTRAINT_MEMCG,task=oz,pid=4242foo,uid=1000",
        4242
    ));
}

#[test]
fn rejects_similarly_named_oom_kill_field() {
    assert!(!oom_kill_line_matches_pid(
        "[123.456] oom-kill:constraint=CONSTRAINT_MEMCG,task=oz,cpid=4242,uid=1000",
        4242
    ));
}

#[test]
fn oom_classification_populates_an_absent_error_pair() {
    let mut args = ReportShutdownArgs {
        error_category: None,
        error_message: None,
        pid: Some(4242),
        exit_code: Some(137),
    };

    apply_oom_classification(
        &mut args,
        OomDetectionResult {
            exit_status: true,
            kernel_logs: false,
        },
    );

    assert_eq!(args.error_category.as_deref(), Some("oom"));
    assert_eq!(
        args.error_message.as_deref(),
        Some("The agent sandbox ran out of memory.")
    );
}

#[test]
fn oom_classification_replaces_a_malformed_error_pair() {
    let mut args = ReportShutdownArgs {
        error_category: Some("process_exit".to_string()),
        error_message: None,
        pid: Some(4242),
        exit_code: Some(137),
    };

    apply_oom_classification(
        &mut args,
        OomDetectionResult {
            exit_status: true,
            kernel_logs: false,
        },
    );

    assert_eq!(args.error_category.as_deref(), Some("oom"));
    assert_eq!(
        args.error_message.as_deref(),
        Some("The agent sandbox ran out of memory.")
    );
}

#[test]
fn oom_classification_replaces_a_different_error_pair() {
    let mut args = ReportShutdownArgs {
        error_category: Some("process_exit".to_string()),
        error_message: Some("agent exited".to_string()),
        pid: Some(4242),
        exit_code: Some(137),
    };

    apply_oom_classification(
        &mut args,
        OomDetectionResult {
            exit_status: false,
            kernel_logs: true,
        },
    );

    assert_eq!(args.error_category.as_deref(), Some("oom"));
    assert_eq!(
        args.error_message.as_deref(),
        Some("The agent sandbox ran out of memory.")
    );
}

#[cfg(target_os = "linux")]
#[test]
fn kernel_log_commands_filter_to_oom_messages() {
    assert_eq!(
        kernel_log_commands(),
        [
            (
                "dmesg",
                &["--level=info,warn,err,crit,alert,emerg", "--color=never"][..]
            ),
            (
                "journalctl",
                &[
                    "-k",
                    "--priority=0..6",
                    "--no-pager",
                    "--grep=(?i)(oom-kill:|out of memory: killed process)"
                ][..]
            )
        ]
    );
}

#[test]
fn skips_oom_detection_for_clean_exit() {
    assert!(detect_oom_shutdown(Some(0), Some(4242)).is_none());
}

#[test]
fn skips_oom_detection_without_exit_status() {
    assert!(detect_oom_shutdown(None, Some(4242)).is_none());
}
