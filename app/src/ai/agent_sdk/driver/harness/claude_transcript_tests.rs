use std::collections::HashMap;
use std::fs;
use std::path::Path;

use tempfile::TempDir;
use uuid::Uuid;
use warp_harness_usage::api::{CoverageStatus, HarnessUsageSnapshot};
use warp_harness_usage::{ExtractionOutcome, JsonlReadStatus, extract_claude};

use super::*;
#[test]
fn captured_metrics_and_raw_bytes_share_records_before_late_append() {
    let tmp = TempDir::new().unwrap();
    let cwd = Path::new("/synthetic/project");
    let session = Uuid::new_v4();
    let directory = tmp.path().join("projects").join(encode_cwd(cwd));
    fs::create_dir_all(&directory).unwrap();
    let filename = format!("{session}.jsonl");
    write_file(
        &directory,
        &filename,
        "{\"type\":\"assistant\",\"message\":{\"id\":\"a\",\"usage\":{\"input_tokens\":10}}}\n{\"type\":",
    );
    let (envelope, diagnostics) =
        read_envelope_with_diagnostics(session, cwd, tmp.path(), true).unwrap();
    let raw = serde_json::to_vec(&envelope).unwrap();
    write_file(
        &directory,
        &filename,
        "{\"type\":\"assistant\",\"message\":{\"id\":\"b\",\"usage\":{\"input_tokens\":999}}}\n",
    );
    let ExtractionOutcome::Usable(extracted) =
        extract_claude(&session.to_string(), &envelope.entries, [], &diagnostics)
    else {
        panic!("expected observed tokens");
    };
    let HarnessUsageSnapshot::ClaudeCode(snapshot) = extracted.snapshot else {
        unreachable!()
    };
    assert_eq!(snapshot.coverage.token_status, CoverageStatus::Partial);
    assert_eq!(
        serde_json::to_value(snapshot.payload).unwrap()["usage"]["input_tokens"],
        10
    );
    let uploaded: ClaudeTranscriptEnvelope = serde_json::from_slice(&raw).unwrap();
    assert_eq!(uploaded.entries, envelope.entries);
    assert!(diagnostics.root.incomplete_trailing_record);
}

fn write_file(dir: &Path, name: &str, content: &str) {
    fs::write(dir.join(name), content).unwrap();
}

#[test]
fn encode_cwd_matches_claude_project_keys() {
    for (cwd, expected) in [
        ("/Users/ben/src/foo", "-Users-ben-src-foo"),
        ("/", "-"),
        ("/a/b", "-a-b"),
        ("/Users/ben/.config/foo", "-Users-ben--config-foo"),
        ("/a.b/c.d", "-a-b-c-d"),
        (
            r"C:\Users\runneradmin\workspace",
            "C--Users-runneradmin-workspace",
        ),
        (
            "C:/Users/runneradmin/workspace",
            "C--Users-runneradmin-workspace",
        ),
        (r"\\server\share\project", "--server-share-project"),
        (r"C:\Users\a.b\my_project", "C--Users-a-b-my-project"),
        ("/Users/ben/my_project", "-Users-ben-my-project"),
        ("/tmp/my project_@#", "-tmp-my-project---"),
        ("/tmp/é/项目", "-tmp-----"),
        ("/tmp/café/😀", "-tmp-caf----"),
    ] {
        let encoded = encode_cwd(Path::new(cwd));
        assert_eq!(encoded, expected, "cwd: {cwd}");
        assert!(!encoded.contains(['/', '\\', ':', '.']));
        assert!(!Path::new(&encoded).has_root());
    }
}

#[test]
fn encode_cwd_matches_claude_long_path_hashes() {
    let prefix = format!("/{}", "a".repeat(199));
    let expected_prefix = format!("-{}", "a".repeat(199));
    for (cwd, expected) in [
        (prefix.clone(), expected_prefix.clone()),
        (format!("{prefix}a"), format!("{expected_prefix}-b6ymvl")),
        (format!("{prefix}😀"), format!("{expected_prefix}-86sic5")),
        (
            format!("/{}Gjox13", "a".repeat(203)),
            format!("{expected_prefix}-zik0zk"),
        ),
    ] {
        assert_eq!(encode_cwd(Path::new(&cwd)), expected, "cwd: {cwd}");
    }
}

#[test]
fn capture_reads_literal_windows_claude_layout() {
    let config = TempDir::new().unwrap();
    let cwd = Path::new(r"C:\Users\runneradmin\workspace");
    let session = Uuid::new_v4();
    let project = config
        .path()
        .join("projects")
        .join("C--Users-runneradmin-workspace");
    fs::create_dir_all(&project).unwrap();
    write_file(
        &project,
        &format!("{session}.jsonl"),
        "{\"type\":\"user\"}\n",
    );
    let subagents = project.join(session.to_string()).join("subagents");
    fs::create_dir_all(&subagents).unwrap();
    write_file(&subagents, "agent-test.jsonl", "{\"type\":\"assistant\"}\n");

    let (envelope, diagnostics) =
        read_envelope_with_diagnostics(session, cwd, config.path(), true).unwrap();
    assert_eq!(envelope.entries, vec![serde_json::json!({"type": "user"})]);
    assert_eq!(
        envelope.subagents["agent-test"],
        vec![serde_json::json!({"type": "assistant"})],
    );
    assert_eq!(envelope.cwd, cwd);
    assert_eq!(diagnostics.root.status, JsonlReadStatus::Readable);
}

#[test]
fn write_envelope_uses_literal_windows_claude_layout() {
    let config = TempDir::new().unwrap();
    let cwd = Path::new(r"C:\Users\runneradmin\workspace");
    let key = encode_cwd(cwd);
    assert!(!key.contains(['/', '\\', ':', '.']));
    assert!(!Path::new(&key).has_root());
    let session = Uuid::new_v4();
    let envelope = ClaudeTranscriptEnvelope {
        launch_provenance: None,
        cwd: cwd.to_path_buf(),
        uuid: session,
        claude_version: None,
        entries: vec![serde_json::json!({"type": "user", "cwd": cwd})],
        subagents: HashMap::from([(
            "agent-test".to_owned(),
            vec![serde_json::json!({"type": "assistant"})],
        )]),
        todos: HashMap::new(),
    };

    write_envelope(&envelope, config.path()).unwrap();
    let project = config
        .path()
        .join("projects")
        .join("C--Users-runneradmin-workspace");
    assert_eq!(
        read_jsonl_capture(&project.join(format!("{session}.jsonl")))
            .unwrap()
            .entries,
        envelope.entries,
    );
    assert_eq!(
        read_jsonl_capture(
            &project
                .join(session.to_string())
                .join("subagents/agent-test.jsonl")
        )
        .unwrap()
        .entries,
        envelope.subagents["agent-test"],
    );
    assert_eq!(envelope.cwd, cwd);
}
#[test]
fn local_continuation_places_windows_files_without_rewriting_cwd() {
    let config = TempDir::new().unwrap();
    let storage_cwd = Path::new(r"C:\Users\runneradmin\local_project");
    let key = encode_cwd(storage_cwd);
    assert!(!key.contains(['/', '\\', ':', '.']));
    assert!(!Path::new(&key).has_root());
    let session = Uuid::new_v4();
    let cloud_cwd = Path::new(r"C:\cloud\workspace");
    let envelope = ClaudeTranscriptEnvelope {
        launch_provenance: None,
        cwd: cloud_cwd.to_path_buf(),
        uuid: session,
        claude_version: None,
        entries: vec![serde_json::json!({"type": "user", "cwd": cloud_cwd})],
        subagents: HashMap::new(),
        todos: HashMap::new(),
    };

    write_envelope_for_local_continuation(&envelope, storage_cwd, config.path()).unwrap();
    let session_file = config
        .path()
        .join("projects")
        .join("C--Users-runneradmin-local-project")
        .join(format!("{session}.jsonl"));
    assert_eq!(
        read_jsonl_capture(&session_file).unwrap().entries,
        envelope.entries
    );
    assert_eq!(envelope.cwd, cloud_cwd);
}

#[test]
fn read_envelope_main_only() {
    let tmp = TempDir::new().unwrap();
    let cwd = Path::new("/my/project");
    let uuid = Uuid::new_v4();

    let encoded = encode_cwd(cwd);
    let projects_dir = tmp.path().join("projects").join(&encoded);
    fs::create_dir_all(&projects_dir).unwrap();
    write_file(
        &projects_dir,
        &format!("{uuid}.jsonl"),
        "{\"type\":\"user\"}\n{\"type\":\"assistant\"}\n",
    );

    let (envelope, _) = read_envelope_with_diagnostics(uuid, cwd, tmp.path(), false).unwrap();
    assert_eq!(
        envelope.entries,
        vec![
            serde_json::json!({"type": "user"}),
            serde_json::json!({"type": "assistant"}),
        ]
    );
    assert_eq!(envelope.uuid, uuid);
    assert_eq!(envelope.cwd, cwd);
    assert!(envelope.subagents.is_empty());
    assert!(envelope.todos.is_empty());
}

#[test]
fn read_envelope_with_subagents() {
    let tmp = TempDir::new().unwrap();
    let cwd = Path::new("/my/project");
    let uuid = Uuid::new_v4();

    let encoded = encode_cwd(cwd);
    let projects_dir = tmp.path().join("projects").join(&encoded);
    fs::create_dir_all(&projects_dir).unwrap();
    write_file(&projects_dir, &format!("{uuid}.jsonl"), "");

    let subagents_dir = projects_dir.join(uuid.to_string()).join("subagents");
    fs::create_dir_all(&subagents_dir).unwrap();
    write_file(
        &subagents_dir,
        "agent-abc123def456.jsonl",
        "{\"type\":\"user\"}\n",
    );

    let (envelope, _) = read_envelope_with_diagnostics(uuid, cwd, tmp.path(), false).unwrap();
    assert_eq!(
        envelope.subagents["agent-abc123def456"],
        vec![serde_json::json!({"type": "user"})]
    );
}

#[test]
fn read_envelope_missing_session_file() {
    let tmp = TempDir::new().unwrap();
    let cwd = Path::new("/my/project");
    let uuid = Uuid::new_v4();

    let (envelope, diagnostics) =
        read_envelope_with_diagnostics(uuid, cwd, tmp.path(), false).unwrap();
    assert!(envelope.entries.is_empty());
    assert!(envelope.subagents.is_empty());
    assert!(envelope.todos.is_empty());
    assert_eq!(diagnostics.root.status, JsonlReadStatus::Missing);
    assert!(read_envelope_with_diagnostics(uuid, cwd, tmp.path(), true).is_err());
}

#[test]
fn write_envelope_creates_files() {
    let tmp = TempDir::new().unwrap();
    let cwd = Path::new("/my/project");
    let uuid = Uuid::new_v4();
    let todo_stem = format!("{uuid}-agent-{uuid}");

    let envelope = ClaudeTranscriptEnvelope {
        launch_provenance: None,
        cwd: cwd.to_path_buf(),
        uuid,
        claude_version: None,
        entries: vec![serde_json::json!({"type": "user"})],
        subagents: HashMap::from([(
            "agent-abc".to_string(),
            vec![serde_json::json!({"type": "assistant"})],
        )]),
        todos: HashMap::from([(
            todo_stem.clone(),
            serde_json::json!([{"id": "1", "title": "Do it"}]),
        )]),
    };

    write_envelope(&envelope, tmp.path()).unwrap();

    let encoded = encode_cwd(cwd);
    let projects_dir = tmp.path().join("projects").join(&encoded);

    // Main session JSONL.
    let session_file = projects_dir.join(format!("{uuid}.jsonl"));
    assert!(session_file.exists(), "session JSONL missing");
    assert_eq!(
        read_jsonl_capture(&session_file).unwrap().entries,
        envelope.entries
    );

    // Subagent JSONL.
    let subagent_file = projects_dir
        .join(uuid.to_string())
        .join("subagents")
        .join("agent-abc.jsonl");
    assert!(subagent_file.exists(), "subagent JSONL missing");
    assert_eq!(
        read_jsonl_capture(&subagent_file).unwrap().entries,
        envelope.subagents["agent-abc"]
    );

    // Todo JSON.
    let todo_file = tmp.path().join("todos").join(format!("{todo_stem}.json"));
    assert!(todo_file.exists(), "todo JSON missing");
    let todo_on_disk: serde_json::Value =
        serde_json::from_slice(&fs::read(&todo_file).unwrap()).unwrap();
    assert_eq!(todo_on_disk, envelope.todos[&todo_stem]);
}

#[test]
fn write_envelope_round_trip() {
    let tmp = TempDir::new().unwrap();
    let cwd = Path::new("/test/dir");
    let uuid = Uuid::new_v4();

    let original = ClaudeTranscriptEnvelope {
        launch_provenance: None,
        cwd: cwd.to_path_buf(),
        uuid,
        claude_version: None,
        entries: vec![serde_json::json!({"type": "user"})],
        subagents: HashMap::new(),
        todos: HashMap::new(),
    };

    write_envelope(&original, tmp.path()).unwrap();

    let (decoded, _) = read_envelope_with_diagnostics(uuid, cwd, tmp.path(), false).unwrap();
    assert_eq!(decoded, original);
}

#[test]
#[serial_test::serial]
fn rehydrate_claude_transcript_fails_on_cwd_mismatch() {
    let config_dir = TempDir::new().unwrap();
    let old_config_dir = std::env::var_os("CLAUDE_CONFIG_DIR");
    // SAFETY: `#[serial_test::serial]` ensures no other thread reads or writes the process
    // environment concurrently with this test.
    unsafe { std::env::set_var("CLAUDE_CONFIG_DIR", config_dir.path()) };

    let uuid = Uuid::new_v4();
    let envelope = ClaudeTranscriptEnvelope {
        launch_provenance: None,
        cwd: Path::new("/original/cwd").to_path_buf(),
        uuid,
        claude_version: None,
        entries: vec![serde_json::json!({"type": "user"})],
        subagents: HashMap::new(),
        todos: HashMap::new(),
    };

    let err = rehydrate_claude_transcript(&envelope, Path::new("/different/cwd")).unwrap_err();
    assert!(
        err.to_string().contains("Unable to resume Claude session"),
        "unexpected error message: {err:#}"
    );
    // Nothing should have been written when the cwd doesn't match.
    assert!(!config_dir.path().join("projects").exists());
    assert!(!config_dir.path().join(SESSIONS_INDEX_FILENAME).exists());

    match old_config_dir {
        // SAFETY: `#[serial_test::serial]` ensures no other thread reads or writes the process
        // environment concurrently with this test.
        Some(dir) => unsafe { std::env::set_var("CLAUDE_CONFIG_DIR", dir) },
        // SAFETY: See above.
        None => unsafe { std::env::remove_var("CLAUDE_CONFIG_DIR") },
    }
}

#[test]
#[serial_test::serial]
fn rehydrate_claude_transcript_succeeds_when_cwd_matches() {
    let config_dir = TempDir::new().unwrap();
    let cwd = Path::new(r"C:\Users\runneradmin\workspace");
    let key = encode_cwd(cwd);
    assert!(!key.contains(['/', '\\', ':', '.']));
    assert!(!Path::new(&key).has_root());
    let old_config_dir = std::env::var_os("CLAUDE_CONFIG_DIR");
    // SAFETY: `#[serial_test::serial]` ensures no other thread reads or writes the process
    // environment concurrently with this test.
    unsafe { std::env::set_var("CLAUDE_CONFIG_DIR", config_dir.path()) };

    let uuid = Uuid::new_v4();
    let envelope = ClaudeTranscriptEnvelope {
        launch_provenance: None,
        cwd: cwd.to_path_buf(),
        uuid,
        claude_version: None,
        entries: vec![serde_json::json!({"type": "user"})],
        subagents: HashMap::new(),
        todos: HashMap::new(),
    };

    let continuation = rehydrate_claude_transcript(&envelope, cwd).unwrap();
    assert_eq!(continuation.command, format!("claude --resume {uuid}"));

    let session_file = config_dir
        .path()
        .join("projects")
        .join("C--Users-runneradmin-workspace")
        .join(format!("{uuid}.jsonl"));
    assert!(session_file.exists(), "session JSONL missing");
    assert_eq!(envelope.cwd, cwd);
    assert_eq!(
        read_jsonl_capture(&session_file).unwrap().entries,
        envelope.entries
    );

    let index: serde_json::Value =
        serde_json::from_slice(&fs::read(config_dir.path().join(SESSIONS_INDEX_FILENAME)).unwrap())
            .unwrap();
    assert_eq!(index[uuid.to_string()]["sessionId"], uuid.to_string());
    assert_eq!(
        index[uuid.to_string()]["cwd"],
        cwd.to_string_lossy().as_ref()
    );
    assert_eq!(
        index[uuid.to_string()]["projectPath"],
        "C--Users-runneradmin-workspace"
    );
    assert_eq!(
        index[uuid.to_string()]["transcriptPath"],
        format!("projects/C--Users-runneradmin-workspace/{uuid}.jsonl"),
    );

    match old_config_dir {
        // SAFETY: `#[serial_test::serial]` ensures no other thread reads or writes the process
        // environment concurrently with this test.
        Some(dir) => unsafe { std::env::set_var("CLAUDE_CONFIG_DIR", dir) },
        // SAFETY: See above.
        None => unsafe { std::env::remove_var("CLAUDE_CONFIG_DIR") },
    }
}

#[test]
fn launch_provenance_is_optional_and_round_trips_both_repository_identities() {
    let old = serde_json::json!({
        "cwd": "/workspace/app",
        "uuid": Uuid::new_v4(),
        "entries": [],
        "subagents": {},
        "todos": {}
    });
    let legacy: ClaudeTranscriptEnvelope = serde_json::from_value(old.clone()).unwrap();
    assert_eq!(serde_json::to_value(legacy).unwrap(), old);

    let mut tagged = old;
    tagged["launch_provenance"] = serde_json::json!({
        "kind": "managed_checkout",
        "repository": {"code_forge": "GITHUB", "owner": "org", "repo": "app"},
        "clone_source": {"code_forge": "GITHUB", "owner": "fork", "repo": "app"}
    });
    let current: ClaudeTranscriptEnvelope = serde_json::from_value(tagged.clone()).unwrap();
    assert_eq!(serde_json::to_value(current).unwrap(), tagged);
}

#[test]
fn write_session_index_entry_fails_when_index_path_is_a_directory() {
    let tmp = TempDir::new().unwrap();
    fs::create_dir_all(tmp.path().join(SESSIONS_INDEX_FILENAME)).unwrap();

    let uuid = Uuid::new_v4();
    let err = write_session_index_entry(uuid, Path::new("/my/project"), tmp.path()).unwrap_err();
    assert!(
        err.to_string().contains(SESSIONS_INDEX_FILENAME),
        "unexpected error message: {err:#}"
    );
}

#[test]
fn write_session_index_entry_creates_missing_file() {
    let tmp = TempDir::new().unwrap();
    let uuid = Uuid::new_v4();
    let cwd = Path::new("/my/project");

    write_session_index_entry(uuid, cwd, tmp.path()).unwrap();

    let index: serde_json::Value =
        serde_json::from_slice(&fs::read(tmp.path().join("sessions-index.json")).unwrap()).unwrap();
    let entry = &index[uuid.to_string()];
    assert_eq!(entry["sessionId"], uuid.to_string());
    assert_eq!(entry["cwd"], "/my/project");
    assert_eq!(entry["projectPath"], "-my-project");
    assert_eq!(
        entry["transcriptPath"],
        format!("projects/-my-project/{uuid}.jsonl")
    );
}

#[test]
fn write_session_index_entry_preserves_other_entries() {
    let tmp = TempDir::new().unwrap();
    let other_uuid = Uuid::new_v4();
    fs::write(
        tmp.path().join("sessions-index.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            other_uuid.to_string(): {"sessionId": other_uuid.to_string(), "custom_field": 42},
        }))
        .unwrap(),
    )
    .unwrap();

    let new_uuid = Uuid::new_v4();
    write_session_index_entry(new_uuid, Path::new("/my/project"), tmp.path()).unwrap();

    let index: serde_json::Value =
        serde_json::from_slice(&fs::read(tmp.path().join("sessions-index.json")).unwrap()).unwrap();
    // New entry landed.
    assert_eq!(
        index[new_uuid.to_string()]["sessionId"],
        new_uuid.to_string()
    );
    // Old entry preserved verbatim, including unknown fields.
    assert_eq!(
        index[other_uuid.to_string()]["sessionId"],
        other_uuid.to_string()
    );
    assert_eq!(index[other_uuid.to_string()]["custom_field"], 42);
}

#[test]
fn write_session_index_entry_overwrites_same_session() {
    let tmp = TempDir::new().unwrap();
    let uuid = Uuid::new_v4();

    write_session_index_entry(uuid, Path::new("/old/cwd"), tmp.path()).unwrap();
    write_session_index_entry(uuid, Path::new("/new/cwd"), tmp.path()).unwrap();

    let index: serde_json::Value =
        serde_json::from_slice(&fs::read(tmp.path().join("sessions-index.json")).unwrap()).unwrap();
    // Only one entry for this session id, with the newer cwd.
    assert_eq!(index.as_object().unwrap().len(), 1);
    assert_eq!(index[uuid.to_string()]["cwd"], "/new/cwd");
}

#[test]
fn write_session_index_entry_overwrites_malformed_file() {
    let tmp = TempDir::new().unwrap();
    fs::write(tmp.path().join("sessions-index.json"), b"not json").unwrap();

    let uuid = Uuid::new_v4();
    write_session_index_entry(uuid, Path::new("/my/project"), tmp.path()).unwrap();

    let index: serde_json::Value =
        serde_json::from_slice(&fs::read(tmp.path().join("sessions-index.json")).unwrap()).unwrap();
    assert_eq!(index[uuid.to_string()]["sessionId"], uuid.to_string());
}
