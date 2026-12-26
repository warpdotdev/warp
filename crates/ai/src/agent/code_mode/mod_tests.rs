use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tempfile::TempDir;
use tokio::sync::watch;

use super::bridge::{
    BridgeGlobRequest, BridgeGlobResponse, BridgeGrepFileMatch, BridgeGrepRequest,
    BridgeGrepResponse, BridgeReadFileRequest, BridgeReadFileResponse, BridgeSearchCodebaseFile,
    BridgeSearchCodebaseRequest, BridgeSearchCodebaseResponse, CodeModeToolBridge, TOOL_GLOB,
    TOOL_GREP, TOOL_READ_FILE, TOOL_SEARCH_CODEBASE,
};
use super::{
    CodeModeLimits, CodeModeRuntime, DEFAULT_TIMEOUT_MS, MAX_TIMEOUT_MS, NodeSubprocessRuntime,
    effective_timeout_ms, normalize_language, truncate_utf8_bytes,
};
use crate::agent::action::RunCodeRequest;
use crate::agent::action_result::{RunCodeErrorKind, RunCodeResult};

struct TempDirBridge {
    root: PathBuf,
}

impl TempDirBridge {
    fn new(root: PathBuf) -> Self {
        Self { root }
    }

    fn resolve(&self, path: &str) -> PathBuf {
        let p = PathBuf::from(path);
        if p.is_absolute() {
            p
        } else {
            self.root.join(p)
        }
    }
}

#[async_trait]
impl CodeModeToolBridge for TempDirBridge {
    async fn read_file(
        &self,
        request: BridgeReadFileRequest,
    ) -> Result<BridgeReadFileResponse, String> {
        let resolved = self.resolve(&request.path);
        let raw = std::fs::read_to_string(&resolved)
            .map_err(|err| format!("Failed to read {}: {err}", request.path))?;
        let lines: Vec<&str> = raw.lines().collect();
        let total_lines = lines.len();
        let start = request.start_line.unwrap_or(1).max(1);
        let end = request.end_line.unwrap_or(total_lines).min(total_lines);
        let content = if total_lines == 0 || start > end {
            String::new()
        } else {
            lines[(start - 1)..end].join("\n")
        };
        Ok(BridgeReadFileResponse {
            path: request.path,
            content,
            start_line: start,
            end_line: end,
            total_lines: Some(total_lines),
            truncated: Some(false),
        })
    }

    async fn grep(&self, request: BridgeGrepRequest) -> Result<BridgeGrepResponse, String> {
        let base = request
            .path
            .as_deref()
            .map(|p| self.resolve(p))
            .unwrap_or_else(|| self.root.clone());
        let mut matches = Vec::new();
        for entry in ignore::WalkBuilder::new(&base)
            .standard_filters(false)
            .build()
            .filter_map(Result::ok)
            .filter(|e| e.file_type().is_some_and(|ft| ft.is_file()))
        {
            let Ok(content) = std::fs::read_to_string(entry.path()) else {
                continue;
            };
            let mut line_numbers = Vec::new();
            for (idx, line) in content.lines().enumerate() {
                if request.queries.iter().any(|q| line.contains(q)) {
                    line_numbers.push((idx + 1) as u32);
                }
            }
            if !line_numbers.is_empty() {
                let rel = entry
                    .path()
                    .strip_prefix(&self.root)
                    .unwrap_or(entry.path())
                    .to_string_lossy()
                    .into_owned();
                matches.push(BridgeGrepFileMatch {
                    file_path: rel,
                    line_numbers,
                });
            }
        }
        matches.sort_by(|a, b| a.file_path.cmp(&b.file_path));
        Ok(BridgeGrepResponse { matches })
    }

    async fn glob(&self, request: BridgeGlobRequest) -> Result<BridgeGlobResponse, String> {
        let base = request
            .search_dir
            .as_deref()
            .map(|p| self.resolve(p))
            .unwrap_or_else(|| self.root.clone());
        let mut builder = globset::GlobSetBuilder::new();
        for pattern in &request.patterns {
            let glob = globset::Glob::new(pattern)
                .map_err(|err| format!("Invalid glob pattern '{pattern}': {err}"))?;
            builder.add(glob);
        }
        let set = builder
            .build()
            .map_err(|err| format!("Failed to compile globset: {err}"))?;

        let mut files = Vec::new();
        for entry in ignore::WalkBuilder::new(&base)
            .standard_filters(false)
            .build()
            .filter_map(Result::ok)
            .filter(|e| e.file_type().is_some_and(|ft| ft.is_file()))
        {
            let rel = entry
                .path()
                .strip_prefix(&self.root)
                .unwrap_or(entry.path())
                .to_string_lossy()
                .into_owned();
            if set.is_match(&rel) {
                files.push(rel);
            }
        }
        files.sort();
        if let Some(max) = request.max_matches {
            files.truncate(max);
        }
        Ok(BridgeGlobResponse {
            files,
            warnings: None,
        })
    }

    async fn search_codebase(
        &self,
        request: BridgeSearchCodebaseRequest,
    ) -> Result<BridgeSearchCodebaseResponse, String> {
        Ok(BridgeSearchCodebaseResponse {
            files: vec![BridgeSearchCodebaseFile {
                path: "src/lib.rs".to_string(),
                content: format!("// matched query: {}", request.query),
                start_line: Some(1),
                end_line: Some(1),
            }],
        })
    }
}

fn make_request(code: &str, cwd: &TempDir) -> RunCodeRequest {
    RunCodeRequest {
        code: code.to_string(),
        language: String::new(),
        timeout_ms: 0,
        working_directory: cwd.path().to_string_lossy().into_owned(),
    }
}

#[test]
fn timeout_and_language_normalization() {
    let limits = CodeModeLimits::default();
    assert_eq!(effective_timeout_ms(0, &limits), DEFAULT_TIMEOUT_MS);
    assert_eq!(effective_timeout_ms(5_000, &limits), 5_000);
    assert_eq!(effective_timeout_ms(999_999, &limits), MAX_TIMEOUT_MS);

    assert_eq!(normalize_language(""), "javascript");
    assert_eq!(normalize_language("  JavaScript "), "javascript");
    assert_eq!(normalize_language("JS"), "js");
}

#[test]
fn truncate_utf8_respects_char_boundaries() {
    let s = "hello🦀world";
    // "hello" is 5 bytes, "🦀" is 4 bytes (bytes 5..9).
    let (truncated, was_truncated) = truncate_utf8_bytes(s, 7);
    assert!(was_truncated);
    assert_eq!(truncated, "hello");

    let (exact, not_truncated) = truncate_utf8_bytes(s, s.len());
    assert!(!not_truncated);
    assert_eq!(exact, s);
}

#[tokio::test]
async fn batched_tools_filtering_and_stats() {
    let dir = TempDir::new().unwrap();
    std::fs::create_dir_all(dir.path().join("src")).unwrap();
    std::fs::write(
        dir.path().join("src/a.rs"),
        "fn alpha() {}\n// TODO: fix alpha\nfn beta() {}\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("src/b.rs"),
        "fn gamma() {}\n// TODO: fix gamma\n",
    )
    .unwrap();
    std::fs::write(dir.path().join("README.md"), "# docs\n").unwrap();

    let runtime = NodeSubprocessRuntime::default();
    let bridge: Arc<dyn CodeModeToolBridge> =
        Arc::new(TempDirBridge::new(dir.path().to_path_buf()));
    let (_tx, rx) = watch::channel(false);

    let code = r#"
        const { files } = await tools.glob("**/*.rs");
        const { matches } = await tools.grep("TODO");
        const snippets = await Promise.all(
            matches.map((m) =>
                tools.read_file(m.file_path, {
                    start_line: m.line_numbers[0],
                    end_line: m.line_numbers[0],
                })
            )
        );
        const search = await tools.search_codebase("alpha");
        console.log("found", files.length, "rs files");
        return {
            files,
            todos: snippets.map((s) => ({ path: s.path, line: s.content })),
            searchCount: search.files.length,
        };
    "#;

    let result = runtime.execute(&make_request(code, &dir), bridge, rx).await;
    match result {
        RunCodeResult::Success {
            output,
            stderr,
            truncated,
            stats,
        } => {
            assert!(!truncated);
            assert!(stderr.is_empty());
            assert!(output.contains("found 2 rs files"));
            assert!(output.contains("TODO: fix alpha"));
            assert!(output.contains("TODO: fix gamma"));
            assert_eq!(stats.total_bridged_tool_calls, 5);
            assert_eq!(
                stats.bridged_tool_call_counts,
                HashMap::from([
                    (TOOL_GLOB.to_string(), 1),
                    (TOOL_GREP.to_string(), 1),
                    (TOOL_READ_FILE.to_string(), 2),
                    (TOOL_SEARCH_CODEBASE.to_string(), 1),
                ])
            );
            assert_eq!(stats.raw_output_bytes, output.len() as u64);
            assert_eq!(stats.returned_output_bytes, output.len() as u64);
        }
        other => panic!("expected Success, got {other:?}"),
    }
}

#[tokio::test]
async fn captures_console_log_stderr_and_truncates_output() {
    let dir = TempDir::new().unwrap();
    let limits = CodeModeLimits {
        max_output_bytes: 64,
        max_stderr_bytes: 32,
        ..Default::default()
    };
    let runtime = NodeSubprocessRuntime::new(limits);
    let bridge: Arc<dyn CodeModeToolBridge> =
        Arc::new(TempDirBridge::new(dir.path().to_path_buf()));
    let (_tx, rx) = watch::channel(false);

    let code = r#"
        console.log("A".repeat(200));
        console.error("E".repeat(100));
        return "done";
    "#;

    let result = runtime.execute(&make_request(code, &dir), bridge, rx).await;
    match result {
        RunCodeResult::Success {
            output,
            stderr,
            truncated,
            stats,
        } => {
            assert!(truncated);
            assert_eq!(output.len(), 64);
            assert_eq!(stderr.len(), 32);
            assert!(stats.raw_output_bytes > 200);
            assert_eq!(stats.returned_output_bytes, 64);
        }
        other => panic!("expected Success, got {other:?}"),
    }
}

#[tokio::test]
async fn classifies_syntax_runtime_bridge_unsupported_unavailable_and_resource_limit_errors() {
    let dir = TempDir::new().unwrap();
    let bridge: Arc<dyn CodeModeToolBridge> =
        Arc::new(TempDirBridge::new(dir.path().to_path_buf()));

    // Syntax error
    let runtime = NodeSubprocessRuntime::default();
    let (_tx, rx) = watch::channel(false);
    let res = runtime
        .execute(
            &make_request("const x = {{{;", &dir),
            Arc::clone(&bridge),
            rx,
        )
        .await;
    assert!(matches!(
        res,
        RunCodeResult::Error {
            kind: RunCodeErrorKind::Syntax,
            ..
        }
    ));

    // Runtime error with partial_output
    let (_tx, rx) = watch::channel(false);
    let res = runtime
        .execute(
            &make_request(
                "console.log('before crash'); throw new Error('boom');",
                &dir,
            ),
            Arc::clone(&bridge),
            rx,
        )
        .await;
    match res {
        RunCodeResult::Error {
            kind,
            message,
            partial_output,
            traceback,
            ..
        } => {
            assert_eq!(kind, RunCodeErrorKind::Runtime);
            assert!(message.contains("boom"));
            assert!(partial_output.contains("before crash"));
            assert!(!traceback.is_empty());
        }
        other => panic!("expected Runtime error, got {other:?}"),
    }

    // Bridge error
    let (_tx, rx) = watch::channel(false);
    let res = runtime
        .execute(
            &make_request("await tools.read_file('does-not-exist.txt');", &dir),
            Arc::clone(&bridge),
            rx,
        )
        .await;
    assert!(matches!(
        res,
        RunCodeResult::Error {
            kind: RunCodeErrorKind::Bridge,
            ..
        }
    ));

    // Unsupported language
    let (_tx, rx) = watch::channel(false);
    let mut py_req = make_request("print('hi')", &dir);
    py_req.language = "python".to_string();
    let res = runtime.execute(&py_req, Arc::clone(&bridge), rx).await;
    assert!(matches!(
        res,
        RunCodeResult::Error {
            kind: RunCodeErrorKind::UnsupportedLanguage,
            ..
        }
    ));

    // Runtime unavailable
    let missing_runtime = NodeSubprocessRuntime::with_binary(
        "/nonexistent/warp-node-binary",
        CodeModeLimits::default(),
    );
    let (_tx, rx) = watch::channel(false);
    let res = missing_runtime
        .execute(&make_request("return 1;", &dir), Arc::clone(&bridge), rx)
        .await;
    assert!(matches!(
        res,
        RunCodeResult::Error {
            kind: RunCodeErrorKind::RuntimeUnavailable,
            ..
        }
    ));

    // Resource limit (max_bridged_tool_calls)
    let limited_runtime = NodeSubprocessRuntime::new(CodeModeLimits {
        max_bridged_tool_calls: 1,
        ..Default::default()
    });
    let (_tx, rx) = watch::channel(false);
    let res = limited_runtime
        .execute(
            &make_request("await tools.glob('*'); await tools.glob('*');", &dir),
            Arc::clone(&bridge),
            rx,
        )
        .await;
    assert!(matches!(
        res,
        RunCodeResult::Error {
            kind: RunCodeErrorKind::ResourceLimit,
            ..
        }
    ));
}

#[tokio::test]
async fn enforces_timeout_and_cancellation() {
    let dir = TempDir::new().unwrap();
    let runtime = NodeSubprocessRuntime::default();
    let bridge: Arc<dyn CodeModeToolBridge> =
        Arc::new(TempDirBridge::new(dir.path().to_path_buf()));

    // Timeout
    let (_tx, rx) = watch::channel(false);
    let mut req = make_request(
        "console.log('starting'); await new Promise((r) => setTimeout(r, 10000));",
        &dir,
    );
    req.timeout_ms = 200;
    let res = runtime.execute(&req, Arc::clone(&bridge), rx).await;
    match res {
        RunCodeResult::Error {
            kind,
            partial_output,
            ..
        } => {
            assert_eq!(kind, RunCodeErrorKind::Timeout);
            assert!(partial_output.contains("starting"));
        }
        other => panic!("expected Timeout error, got {other:?}"),
    }

    // Cancellation
    let (tx, rx) = watch::channel(false);
    let cancel_req = make_request("await new Promise((r) => setTimeout(r, 10000));", &dir);
    let cancel_task = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(150)).await;
        let _ = tx.send(true);
    });
    let res = runtime.execute(&cancel_req, bridge, rx).await;
    let _ = cancel_task.await;
    assert_eq!(res, RunCodeResult::Cancelled);
}

#[tokio::test]
#[serial_test::serial]
async fn redacts_secrets_in_output() {
    struct ResetSecretRegexes;
    impl Drop for ResetSecretRegexes {
        fn drop(&mut self) {
            secret_redaction::set_user_and_enterprise_secret_regexes(&[], &[]);
        }
    }

    let _reset = ResetSecretRegexes;
    let token_re =
        regex::Regex::new(secret_redaction::regexes::GITHUB_CLASSIC_PERSONAL_ACCESS_TOKEN).unwrap();
    secret_redaction::set_user_and_enterprise_secret_regexes(&[token_re], &[]);
    let dir = TempDir::new().unwrap();
    let runtime = NodeSubprocessRuntime::default();
    let bridge: Arc<dyn CodeModeToolBridge> =
        Arc::new(TempDirBridge::new(dir.path().to_path_buf()));
    let (_tx, rx) = watch::channel(false);

    // Construct a realistic secret pattern dynamically so no literal secret lives in source.
    let code = r#"
        const prefix = "ghp_";
        const body = "99mhH2NTWOIPM76mplKN0YmoHKpro41H1VBe";
        return "token=" + prefix + body;
    "#;

    let res = runtime.execute(&make_request(code, &dir), bridge, rx).await;
    match res {
        RunCodeResult::Success { output, .. } => {
            assert!(!output.contains("99mhH2NTWOIPM76mplKN0YmoHKpro41H1VBe"));
        }
        other => panic!("expected Success, got {other:?}"),
    }
}

#[test]
fn proto_roundtrip_for_run_code_action_and_result() {
    use warp_multi_agent_api as api;

    use crate::agent::action::AIAgentActionType;
    use crate::agent::action_result::RunCodeExecutionStats;
    use crate::agent::convert::ConvertToAPITypeError;

    let proto_call = api::message::tool_call::RunCode {
        code: "return 42;".to_string(),
        language: "javascript".to_string(),
        timeout_ms: 15_000,
        working_directory: "/tmp/work".to_string(),
    };
    let action: AIAgentActionType = proto_call.into();
    assert_eq!(
        action,
        AIAgentActionType::RunCode(RunCodeRequest {
            code: "return 42;".to_string(),
            language: "javascript".to_string(),
            timeout_ms: 15_000,
            working_directory: "/tmp/work".to_string(),
        })
    );

    let success = RunCodeResult::Success {
        output: "42".to_string(),
        stderr: String::new(),
        truncated: false,
        stats: RunCodeExecutionStats {
            duration_ms: 12,
            total_bridged_tool_calls: 2,
            bridged_tool_call_counts: HashMap::from([(TOOL_READ_FILE.to_string(), 2)]),
            raw_output_bytes: 2,
            returned_output_bytes: 2,
        },
    };
    let wire: api::request::input::tool_call_result::Result =
        success.clone().try_into().expect("success converts");
    let api::request::input::tool_call_result::Result::RunCode(wire_res) = wire else {
        panic!("expected RunCode wire variant");
    };
    assert_eq!(RunCodeResult::from(wire_res), success);

    let err = RunCodeResult::Error {
        message: "limit".to_string(),
        kind: RunCodeErrorKind::ResourceLimit,
        traceback: "trace".to_string(),
        partial_output: "part".to_string(),
        truncated: true,
        stats: RunCodeExecutionStats::default(),
    };
    let wire_err: api::request::input::tool_call_result::Result =
        err.clone().try_into().expect("error converts");
    let api::request::input::tool_call_result::Result::RunCode(wire_err_res) = wire_err else {
        panic!("expected RunCode wire variant");
    };
    assert_eq!(RunCodeResult::from(wire_err_res), err);

    let cancelled: Result<api::request::input::tool_call_result::Result, _> =
        RunCodeResult::Cancelled.try_into();
    assert!(matches!(cancelled, Err(ConvertToAPITypeError::Ignore)));
}
