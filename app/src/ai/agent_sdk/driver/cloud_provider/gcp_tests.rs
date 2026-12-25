use std::time::Duration;

use super::*;

/// Regression test for the `gcloud auth login` timeout: a best-effort command
/// that runs past its timeout must be killed so it cannot outlive setup.
///
/// We run a shell that writes a `started` marker, sleeps well past the timeout,
/// then writes a `done` marker. With `kill_on_drop(true)` (set by
/// `run_best_effort_with_timeout`) the shell is killed when the timeout drops
/// the wait future, so `done` is never written. Without the kill — the old
/// behavior, where `with_timeout` only stopped waiting on `output()` while the
/// spawned process kept running — the shell survives, wakes up after the sleep,
/// and writes `done`, which this test detects.
#[cfg(unix)]
#[test]
fn best_effort_command_is_killed_on_timeout() {
    let dir = tempfile::tempdir().expect("tempdir");
    let marker = dir.path().join("marker");
    let script = format!(
        "echo started > {}; sleep 2; echo done >> {}",
        marker.display(),
        marker.display()
    );
    // Build the command with separate statements: `Command::new(..).arg(..)`
    // returns `&mut Command` (arg takes `&mut self`), so a chained initializer
    // would bind a reference to a temporary rather than an owned `Command`.
    let mut command = command::r#async::Command::new("sh");
    command.arg("-c").arg(script);

    let outcome = warpui::r#async::block_on(async {
        run_best_effort_with_timeout(command, Duration::from_millis(500)).await
    });
    assert!(
        matches!(outcome, BestEffortOutcome::Timeout),
        "expected timeout, got {outcome:?}"
    );

    // Wait past the `sleep 2` so a surviving (not-killed) shell would have
    // written `done` by now.
    std::thread::sleep(Duration::from_millis(2500));

    let contents = std::fs::read_to_string(&marker).expect("read marker");
    assert!(
        contents.contains("started"),
        "marker should contain 'started': {contents:?}"
    );
    assert!(
        !contents.contains("done"),
        "shell survived the timeout and wrote 'done' (kill_on_drop not working): {contents:?}"
    );
}

/// A command that exits within the timeout completes normally (Success) and is
/// not killed.
#[cfg(unix)]
#[test]
fn best_effort_command_completes_within_timeout() {
    let outcome = warpui::r#async::block_on(async {
        run_best_effort_with_timeout(
            command::r#async::Command::new("true"),
            Duration::from_secs(5),
        )
        .await
    });
    assert!(
        matches!(outcome, BestEffortOutcome::Success),
        "expected success, got {outcome:?}"
    );
}

/// A missing binary is reported as `NotFound` rather than a generic spawn
/// failure, so the caller can treat "not installed" as expected.
#[test]
fn best_effort_command_missing_binary_is_not_found() {
    let outcome = warpui::r#async::block_on(async {
        run_best_effort_with_timeout(
            command::r#async::Command::new("definitely-not-a-real-binary-xyz"),
            Duration::from_secs(5),
        )
        .await
    });
    assert!(
        matches!(outcome, BestEffortOutcome::NotFound),
        "expected NotFound, got {outcome:?}"
    );
}

#[test]
fn vertex_inference_provider_sets_claude_code_env_and_adc() {
    let config = VertexInferenceConfig {
        project_id: "demo-project".into(),
        location: "us-east5".into(),
        project_number: "123456789".into(),
        pool_id: "warp-pool".into(),
        provider_id: "warp-oidc".into(),
        service_account_email: Some("vertex@demo-project.iam.gserviceaccount.com".into()),
    };
    let provider = VertexInferenceCloudProvider::new(&config, Harness::Claude)
        .expect("provider should construct")
        .expect("Claude Code should produce a Vertex provider");
    let vars = provider.env_vars().expect("env_vars should succeed");
    assert_eq!(
        vars.get(std::ffi::OsStr::new("CLAUDE_CODE_USE_VERTEX")),
        Some(&OsString::from("1"))
    );
    assert_eq!(
        vars.get(std::ffi::OsStr::new("ANTHROPIC_VERTEX_PROJECT_ID")),
        Some(&OsString::from("demo-project"))
    );
    assert_eq!(
        vars.get(std::ffi::OsStr::new("CLOUD_ML_REGION")),
        Some(&OsString::from("us-east5"))
    );
    assert_eq!(
        vars.get(std::ffi::OsStr::new("CLAUDE_CODE_USE_BEDROCK")),
        Some(&OsString::from(""))
    );
    assert_eq!(
        vars.get(std::ffi::OsStr::new("CLAUDE_CODE_USE_FOUNDRY")),
        Some(&OsString::from(""))
    );
    assert_eq!(
        vars.get(std::ffi::OsStr::new(
            "GOOGLE_EXTERNAL_ACCOUNT_ALLOW_EXECUTABLES"
        )),
        Some(&OsString::from("1"))
    );
    let cred_path = vars
        .get(std::ffi::OsStr::new("GOOGLE_APPLICATION_CREDENTIALS"))
        .expect("GOOGLE_APPLICATION_CREDENTIALS must be set");
    let cred_json: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(cred_path).expect("ADC config file should exist"),
    )
    .expect("ADC config should be valid JSON");
    assert_eq!(cred_json["type"], "external_account");
    assert_eq!(
        cred_json["audience"],
        "//iam.googleapis.com/projects/123456789/locations/global/workloadIdentityPools/warp-pool/providers/warp-oidc"
    );
    assert_eq!(
        cred_json["service_account_impersonation_url"],
        "https://iamcredentials.googleapis.com/v1/projects/-/serviceAccounts/vertex@demo-project.iam.gserviceaccount.com:generateAccessToken"
    );
}

#[test]
fn vertex_inference_provider_sets_codex_env_and_skips_oz() {
    let config = VertexInferenceConfig {
        project_id: "demo-project".into(),
        location: "global".into(),
        project_number: "123456789".into(),
        pool_id: "warp-pool".into(),
        provider_id: "warp-oidc".into(),
        service_account_email: None,
    };
    let codex = VertexInferenceCloudProvider::new(&config, Harness::Codex)
        .expect("provider should construct")
        .expect("Codex should produce a Vertex provider");
    let vars = codex.env_vars().expect("env_vars should succeed");
    assert_eq!(
        vars.get(std::ffi::OsStr::new("GOOGLE_CLOUD_PROJECT")),
        Some(&OsString::from("demo-project"))
    );
    assert_eq!(
        vars.get(std::ffi::OsStr::new("GOOGLE_CLOUD_LOCATION")),
        Some(&OsString::from("global"))
    );
    assert_eq!(
        vars.get(std::ffi::OsStr::new(WARP_CODEX_VERTEX_PROVIDER_ENV)),
        Some(&OsString::from("1"))
    );
    assert!(vars.contains_key(std::ffi::OsStr::new("GOOGLE_APPLICATION_CREDENTIALS")));

    assert!(
        VertexInferenceCloudProvider::new(&config, Harness::Oz)
            .expect("Oz should not error")
            .is_none()
    );
}
