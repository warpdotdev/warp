use super::*;

#[cfg(unix)]
#[tokio::test]
async fn cloud_narration_sends_only_the_script_on_stdin() {
    let dir = tempfile::tempdir().unwrap();
    let cli = crate::test_util::fake_cli(
        dir.path(),
        r#"
        test "$(cat)" = '["Theme updated."]' || exit 1
        printf '%s' '{"audio":["YQ=="]}'
    "#,
    );
    let dest = RecordingDestination::OzRun {
        cli,
        run_id: "run-1".into(),
    };
    let (mut handle, _) = RecordingHandle::new_test(800, 600);
    let mut log = RecordingActionLog::new(Target::Screen, handle.geometry());
    let (group, _) = log.begin_group(vec!["typing…".into()]);
    log.commit_group(group);
    assert!(request_narration(&dest, &log).await.is_none());
    log.narrate(&mut handle, "Theme updated.").unwrap();
    assert!(
        request_narration(&RecordingDestination::Directory(dir.path().into()), &log)
            .await
            .is_none()
    );
    assert_eq!(
        request_narration(&dest, &log).await.unwrap(),
        vec![vec![b'a']]
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("args.txt")).unwrap(),
        "harness-support\n--run-id\nrun-1\nsynthesize-narration\n"
    );
}

#[test]
fn narration_preserves_order_and_rejects_partial_batches() {
    let response =
        || serde_json::from_str::<NarrationResponse>(r#"{"audio":["Yg==","YQ=="]}"#).unwrap();
    assert_eq!(response().decode(2).unwrap(), vec![vec![b'b'], vec![b'a']]);
    assert!(response().decode(3).is_none());
    assert!(
        NarrationResponse {
            audio: vec!["Yg==".into(), "!".into()]
        }
        .decode(2)
        .is_none()
    );
}
