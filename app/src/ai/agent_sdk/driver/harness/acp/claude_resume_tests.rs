use serde_json::json;
use tempfile::TempDir;
use uuid::Uuid;
use warp_graphql::ai::AgentTaskState;

use super::*;
use crate::ai::agent_sdk::driver::report_driver_error;
use crate::server::server_api::ai::{AIClient, MockAIClient};
use crate::server::server_api::harness_support::MockHarnessSupportClient;

fn saved(cwd: &Path, kind: Option<ClaudeLaunchProvenance>) -> ClaudeTranscriptEnvelope {
    ClaudeTranscriptEnvelope {
        cwd: cwd.to_owned(),
        uuid: Uuid::new_v4(),
        launch_provenance: kind,
        claude_version: None,
        entries: vec![json!({"type": "user", "message": {"content": "fixture prior turn"}})],
        subagents: Default::default(),
        todos: Default::default(),
    }
}

fn restored() -> RestoredConversation {
    RestoredConversation {
        local_id: ai_types::AIConversationId::new(),
        server_id: crate::ai::agent::api::ServerConversationToken::new("private-id".to_owned()),
        root_task_id: "private-task".to_owned(),
    }
}

#[tokio::test]
async fn a_missing_claude_save_keeps_the_fresh_session_directory() {
    let root = TempDir::new().unwrap();
    let mut client = MockHarnessSupportClient::new();
    client
        .expect_fetch_transcript()
        .once()
        .returning(|| Err(anyhow::anyhow!("upstream returned status 404")));
    let launch = CloudClaudeLaunch::prepare(
        root.path(),
        root.path(),
        &[],
        Some(restored()),
        Arc::new(client),
    )
    .await
    .unwrap();
    assert_eq!(launch.cwd, root.path());
    assert_eq!(
        launch.provenance,
        Some(ClaudeLaunchProvenance::WorkspaceRoot)
    );
    assert!(!launch.directory_overridden);
    assert!(launch.envelope.lock().is_none());
}

async fn assert_reported_status(error: &AgentDriverError, expected: &'static str) {
    let mut client = MockAIClient::new();
    let task_id = "550e8400-e29b-41d4-a716-446655440000".parse().unwrap();
    client
        .expect_update_agent_task()
        .once()
        .returning(move |run, state, _, _, _, status, _, _| {
            assert_eq!(run, task_id);
            assert_eq!(state, Some(AgentTaskState::Failed));
            assert_eq!(status.unwrap().message, expected);
            Ok(())
        });
    let client: Arc<dyn AIClient> = Arc::new(client);
    report_driver_error(task_id, error, &client).await;
}

#[tokio::test]
async fn other_resume_failures_report_fixed_status_messages() {
    for (kind, message) in [
        (
            ClaudeResumeFailure::WorkspaceUnavailable,
            "Couldn’t resume Claude Code: Warp couldn’t find or verify the working directory where the previous session started.",
        ),
        (
            ClaudeResumeFailure::LegacyDirectoryMismatch,
            "Couldn’t resume Claude Code: the previous session started in a different working directory, and the save doesn’t have enough information to verify the original location.",
        ),
        (
            ClaudeResumeFailure::OverrideReopenFailed,
            "Couldn’t resume Claude Code: Warp verified the original working directory, but Claude Code couldn’t reopen the saved session.",
        ),
    ] {
        assert_reported_status(&kind.into(), message).await;
    }
}

#[cfg(unix)]
#[test]
fn resume_verifies_the_logical_and_clone_source_before_using_the_original_checkout() {
    use crate::ai::agent_sdk::driver::environment::prepared_checkout_fixture;

    let root = TempDir::new().unwrap();
    let app = root.path().join("app");
    std::fs::create_dir_all(app.join(".git")).unwrap();
    let source = |owner: &str| {
        SourceRepo::new(
            cloud_object_models::CodeForge::GitHub,
            owner.to_owned(),
            "app".to_owned(),
        )
    };
    let evidence = |owner: &str, clone_owner: &str| {
        [prepared_checkout_fixture(
            root.path(),
            source(owner),
            source(clone_owner),
        )]
    };
    let approved = evidence("Original", "Fork");
    let provenance = launch_provenance(root.path(), &app, &approved).unwrap();
    let envelope = saved(&app, Some(provenance));
    assert_eq!(
        resolve_cwd(root.path(), root.path(), &approved, &envelope).unwrap(),
        app
    );
    for checkouts in [evidence("Other", "Fork"), evidence("Original", "Other")] {
        assert!(matches!(
            resolve_cwd(root.path(), &app, &checkouts, &envelope),
            Err(ClaudeResumeFailure::RepositoryUnavailable)
        ));
    }
    std::fs::remove_dir_all(&app).unwrap();
    assert!(matches!(
        resolve_cwd(root.path(), &app, &approved, &envelope),
        Err(ClaudeResumeFailure::RepositoryUnavailable)
    ));
}

#[cfg(unix)]
#[test]
fn checkout_evidence_does_not_survive_directory_or_dot_git_replacement() {
    use crate::ai::agent_sdk::driver::environment::prepared_checkout_fixture;

    let root = TempDir::new().unwrap();
    let app = root.path().join("app");
    let git = app.join(".git");
    let source = SourceRepo::new(
        cloud_object_models::CodeForge::GitHub,
        "team".into(),
        "app".into(),
    );
    std::fs::create_dir_all(&git).unwrap();
    let checkout = || prepared_checkout_fixture(root.path(), source.clone(), source.clone());
    let original = checkout();
    std::fs::remove_dir_all(&git).unwrap();
    std::fs::create_dir(&git).unwrap();
    assert!(!original.is_verified(root.path()));

    let original = checkout();
    let outside = TempDir::new().unwrap();
    let moved = outside.path().join("app");
    std::fs::rename(&app, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, &app).unwrap();
    assert!(!original.is_verified(root.path()));
    std::fs::remove_file(&app).unwrap();
    std::fs::create_dir(&app).unwrap();
    std::fs::rename(moved.join(".git"), &git).unwrap();
    assert!(!original.is_verified(root.path()));
}

#[test]
fn a_root_save_overrides_a_single_checkout_default() {
    let root = TempDir::new().unwrap();
    let default = root.path().join("app");
    let envelope = saved(root.path(), Some(ClaudeLaunchProvenance::WorkspaceRoot));

    assert_eq!(
        resolve_cwd(root.path(), &default, &[], &envelope).unwrap(),
        root.path()
    );
}

#[test]
fn legacy_cwd_must_match_the_default_literally() {
    let root = TempDir::new().unwrap();
    let default = root.path().join("app");
    let legacy = saved(&default, None);
    let changed = saved(&default.join("."), None);

    assert_eq!(
        resolve_cwd(root.path(), &default, &[], &legacy).unwrap(),
        default
    );
    assert!(matches!(
        resolve_cwd(root.path(), &default, &[], &changed),
        Err(ClaudeResumeFailure::LegacyDirectoryMismatch)
    ));
}

#[tokio::test]
async fn an_unverified_checkout_fails_before_project_or_transcript_setup() {
    let root = TempDir::new().unwrap();
    let private_path = root.path().join("private-checkout");
    std::fs::create_dir_all(private_path.join(".git")).unwrap();
    let envelope = saved(
        &private_path,
        Some(ClaudeLaunchProvenance::ManagedCheckout {
            repository: normalized_identity(&SourceRepo::new(
                cloud_object_models::CodeForge::GitHub,
                "private-owner".to_owned(),
                "private-checkout".to_owned(),
            ))
            .unwrap(),
            clone_source: None,
        }),
    );
    let bytes = bytes::Bytes::from(serde_json::to_vec(&envelope).unwrap());
    let mut client = MockHarnessSupportClient::new();
    client
        .expect_fetch_transcript()
        .once()
        .returning(move || Ok(bytes.clone()));
    let result = CloudClaudeLaunch::prepare(
        root.path(),
        &private_path,
        &[],
        Some(restored()),
        Arc::new(client),
    )
    .await;

    let Err(
        error @ AgentDriverError::ClaudeResumeFailed(ClaudeResumeFailure::RepositoryUnavailable),
    ) = result
    else {
        panic!("unverified directory must not produce a Claude launch");
    };
    assert_reported_status(
        &error,
        "Couldn’t resume Claude Code: Warp couldn’t find or verify the repository where the previous session started. Check that the original repository is configured for this run."
    ).await;
    let diagnostics = format!("{error:?} {error:#}");
    for private in [
        "private-checkout",
        "private-owner",
        "private-id",
        "fixture prior turn",
    ] {
        assert!(!diagnostics.contains(private));
    }
    assert!(!private_path.join(".claude").exists());
}
