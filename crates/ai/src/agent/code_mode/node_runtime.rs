use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use instant::Instant;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::process::Command;
use tokio::sync::{Mutex, mpsc, watch};

use super::bridge::{
    BridgeGlobRequest, BridgeGrepRequest, BridgeReadFileRequest, BridgeSearchCodebaseRequest,
    CodeModeToolBridge, TOOL_GLOB, TOOL_GREP, TOOL_READ_FILE, TOOL_SEARCH_CODEBASE,
};
use super::{
    CodeModeLimits, CodeModeRuntime, effective_timeout_ms, normalize_language,
    redact_run_code_result, truncate_utf8_bytes,
};
use crate::agent::action::RunCodeRequest;
use crate::agent::action_result::{RunCodeErrorKind, RunCodeExecutionStats, RunCodeResult};

const NODE_HARNESS_JS: &str = include_str!("node_harness.js");
const SUPPORTED_LANGUAGES: &[&str] = &["javascript", "js"];
const CHILD_EXIT_GRACE_PERIOD: Duration = Duration::from_secs(2);
const STREAM_CAPTURE_SLACK_BYTES: usize = 4_096;

/// Option 1 [`CodeModeRuntime`] backed by a local Node.js subprocess communicating over an
/// authenticated loopback TCP JSON-RPC channel.
#[derive(Debug, Clone)]
pub struct NodeSubprocessRuntime {
    node_binary: PathBuf,
    limits: CodeModeLimits,
}

impl Default for NodeSubprocessRuntime {
    fn default() -> Self {
        Self::new(CodeModeLimits::default())
    }
}

impl NodeSubprocessRuntime {
    pub fn new(limits: CodeModeLimits) -> Self {
        Self {
            node_binary: PathBuf::from("node"),
            limits,
        }
    }

    pub fn with_binary(node_binary: impl Into<PathBuf>, limits: CodeModeLimits) -> Self {
        Self {
            node_binary: node_binary.into(),
            limits,
        }
    }

    pub fn limits(&self) -> CodeModeLimits {
        self.limits
    }
}

#[derive(Serialize)]
struct BootstrapPayload<'a> {
    code: &'a str,
    ipc_port: u16,
    ipc_token: &'a str,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ClientFrame {
    Auth {
        token: String,
    },
    Rpc {
        id: u64,
        tool: String,
        params: serde_json::Value,
    },
    Done {
        ok: bool,
        #[serde(default)]
        return_value: Option<String>,
        #[serde(default)]
        kind: Option<String>,
        #[serde(default)]
        message: Option<String>,
        #[serde(default)]
        traceback: Option<String>,
    },
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ServerFrame {
    AuthOk,
    AuthErr {
        message: String,
    },
    RpcResponse {
        id: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        result: Option<serde_json::Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<RpcErrorPayload>,
    },
}

#[derive(Serialize)]
struct RpcErrorPayload {
    kind: &'static str,
    message: String,
}

#[derive(Default)]
struct CapturedStream {
    text: String,
    raw_bytes: u64,
}

#[derive(Default)]
struct StatsTracker {
    total_bridged_tool_calls: u32,
    bridged_tool_call_counts: HashMap<String, u32>,
}

enum DoneOutcome {
    Success {
        return_value: Option<String>,
    },
    Error {
        kind: RunCodeErrorKind,
        message: String,
        traceback: String,
    },
}

#[async_trait]
impl CodeModeRuntime for NodeSubprocessRuntime {
    fn supported_languages(&self) -> &[&str] {
        SUPPORTED_LANGUAGES
    }

    async fn execute(
        &self,
        request: &RunCodeRequest,
        bridge: Arc<dyn CodeModeToolBridge>,
        mut cancel_rx: watch::Receiver<bool>,
    ) -> RunCodeResult {
        if *cancel_rx.borrow() {
            return RunCodeResult::Cancelled;
        }

        let started_at = Instant::now();
        let language = normalize_language(&request.language);
        if !self.supported_languages().contains(&language.as_str()) {
            let mut result = RunCodeResult::Error {
                message: format!(
                    "Unsupported language '{language}'. Supported languages: {}",
                    self.supported_languages().join(", ")
                ),
                kind: RunCodeErrorKind::UnsupportedLanguage,
                traceback: String::new(),
                partial_output: String::new(),
                truncated: false,
                stats: RunCodeExecutionStats {
                    duration_ms: started_at.elapsed().as_millis() as u64,
                    ..Default::default()
                },
            };
            redact_run_code_result(&mut result);
            return result;
        }

        let listener = match TcpListener::bind("127.0.0.1:0").await {
            Ok(listener) => listener,
            Err(err) => {
                let mut result = RunCodeResult::Error {
                    message: format!("Failed to bind code-mode IPC listener: {err}"),
                    kind: RunCodeErrorKind::Runtime,
                    traceback: String::new(),
                    partial_output: String::new(),
                    truncated: false,
                    stats: RunCodeExecutionStats {
                        duration_ms: started_at.elapsed().as_millis() as u64,
                        ..Default::default()
                    },
                };
                redact_run_code_result(&mut result);
                return result;
            }
        };
        let ipc_port = match listener.local_addr() {
            Ok(addr) => addr.port(),
            Err(err) => {
                let mut result = RunCodeResult::Error {
                    message: format!("Failed to inspect code-mode IPC address: {err}"),
                    kind: RunCodeErrorKind::Runtime,
                    traceback: String::new(),
                    partial_output: String::new(),
                    truncated: false,
                    stats: RunCodeExecutionStats {
                        duration_ms: started_at.elapsed().as_millis() as u64,
                        ..Default::default()
                    },
                };
                redact_run_code_result(&mut result);
                return result;
            }
        };

        let token_bytes: [u8; 16] = rand::random();
        let ipc_token = hex::encode(token_bytes);

        let mut command = Command::new(&self.node_binary);
        command
            .arg("-e")
            .arg(NODE_HARNESS_JS)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        if !request.working_directory.is_empty() {
            let cwd = Path::new(&request.working_directory);
            if cwd.is_dir() {
                command.current_dir(cwd);
            }
        }

        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(err) => {
                let (kind, message) = if err.kind() == std::io::ErrorKind::NotFound {
                    (
                        RunCodeErrorKind::RuntimeUnavailable,
                        format!(
                            "Node.js runtime '{}' was not found in PATH",
                            self.node_binary.display()
                        ),
                    )
                } else {
                    (
                        RunCodeErrorKind::Runtime,
                        format!("Failed to spawn Node.js runtime: {err}"),
                    )
                };
                let mut result = RunCodeResult::Error {
                    message,
                    kind,
                    traceback: String::new(),
                    partial_output: String::new(),
                    truncated: false,
                    stats: RunCodeExecutionStats {
                        duration_ms: started_at.elapsed().as_millis() as u64,
                        ..Default::default()
                    },
                };
                redact_run_code_result(&mut result);
                return result;
            }
        };

        let stdout_cap = self
            .limits
            .max_output_bytes
            .saturating_add(STREAM_CAPTURE_SLACK_BYTES);
        let stderr_cap = self
            .limits
            .max_stderr_bytes
            .saturating_add(STREAM_CAPTURE_SLACK_BYTES);

        let stdout_task = child
            .stdout
            .take()
            .map(|stdout| tokio::spawn(capture_stream(stdout, stdout_cap)));
        let stderr_task = child
            .stderr
            .take()
            .map(|stderr| tokio::spawn(capture_stream(stderr, stderr_cap)));

        if let Some(mut stdin) = child.stdin.take() {
            let payload = BootstrapPayload {
                code: &request.code,
                ipc_port,
                ipc_token: &ipc_token,
            };
            if let Ok(bytes) = serde_json::to_vec(&payload) {
                let _ = stdin.write_all(&bytes).await;
            }
            drop(stdin);
        }

        let timeout_ms = effective_timeout_ms(request.timeout_ms, &self.limits);
        let stats_tracker = Arc::new(Mutex::new(StatsTracker::default()));
        let ipc_fut = run_ipc_session(
            listener,
            ipc_token,
            bridge,
            Arc::clone(&stats_tracker),
            self.limits.max_bridged_tool_calls,
        );
        tokio::pin!(ipc_fut);

        let timeout_sleep = tokio::time::sleep(Duration::from_millis(u64::from(timeout_ms)));
        tokio::pin!(timeout_sleep);

        enum SessionEvent {
            IpcFinished(Result<Option<DoneOutcome>, String>),
            TimedOut,
            Cancelled,
        }

        let event = tokio::select! {
            res = &mut ipc_fut => SessionEvent::IpcFinished(res),
            _ = &mut timeout_sleep => SessionEvent::TimedOut,
            _ = wait_for_cancel(&mut cancel_rx) => SessionEvent::Cancelled,
        };

        let mut result = match event {
            SessionEvent::Cancelled => {
                let _ = child.kill().await;
                let _ = child.wait().await;
                return RunCodeResult::Cancelled;
            }
            SessionEvent::TimedOut => {
                let _ = child.kill().await;
                let _ = child.wait().await;
                let stdout = join_captured_stream(stdout_task).await;
                let stderr = join_captured_stream(stderr_task).await;
                let (partial_output, out_truncated) =
                    truncate_utf8_bytes(&stdout.text, self.limits.max_output_bytes);
                let (traceback, tb_truncated) =
                    truncate_utf8_bytes(&stderr.text, self.limits.max_traceback_bytes);
                let stats = build_stats(
                    started_at,
                    &stats_tracker,
                    stdout.raw_bytes,
                    partial_output.len() as u64,
                )
                .await;
                RunCodeResult::Error {
                    message: format!("Script execution timed out after {timeout_ms} ms"),
                    kind: RunCodeErrorKind::Timeout,
                    traceback,
                    partial_output,
                    truncated: out_truncated || tb_truncated,
                    stats,
                }
            }
            SessionEvent::IpcFinished(ipc_result) => {
                let exit_status =
                    match tokio::time::timeout(CHILD_EXIT_GRACE_PERIOD, child.wait()).await {
                        Ok(Ok(status)) => Some(status),
                        _ => {
                            let _ = child.kill().await;
                            child.wait().await.ok()
                        }
                    };
                let stdout = join_captured_stream(stdout_task).await;
                let stderr = join_captured_stream(stderr_task).await;

                match ipc_result {
                    Ok(Some(DoneOutcome::Success { return_value })) => {
                        let (combined, raw_output_bytes) =
                            combine_output(&stdout, return_value.as_deref());
                        let (output, out_truncated) =
                            truncate_utf8_bytes(&combined, self.limits.max_output_bytes);
                        let (stderr_text, err_truncated) =
                            truncate_utf8_bytes(&stderr.text, self.limits.max_stderr_bytes);
                        let stats = build_stats(
                            started_at,
                            &stats_tracker,
                            raw_output_bytes,
                            output.len() as u64,
                        )
                        .await;
                        RunCodeResult::Success {
                            output,
                            stderr: stderr_text,
                            truncated: out_truncated
                                || err_truncated
                                || raw_output_bytes > self.limits.max_output_bytes as u64
                                || stderr.raw_bytes > self.limits.max_stderr_bytes as u64,
                            stats,
                        }
                    }
                    Ok(Some(DoneOutcome::Error {
                        kind,
                        message,
                        traceback,
                    })) => {
                        let (partial_output, out_truncated) =
                            truncate_utf8_bytes(&stdout.text, self.limits.max_output_bytes);
                        let combined_tb = if traceback.is_empty() {
                            stderr.text.clone()
                        } else {
                            traceback
                        };
                        let (traceback_text, tb_truncated) =
                            truncate_utf8_bytes(&combined_tb, self.limits.max_traceback_bytes);
                        let stats = build_stats(
                            started_at,
                            &stats_tracker,
                            stdout.raw_bytes,
                            partial_output.len() as u64,
                        )
                        .await;
                        RunCodeResult::Error {
                            message,
                            kind,
                            traceback: traceback_text,
                            partial_output,
                            truncated: out_truncated || tb_truncated,
                            stats,
                        }
                    }
                    Ok(None) => {
                        if exit_status.is_some_and(|status| status.success()) {
                            let (output, out_truncated) =
                                truncate_utf8_bytes(&stdout.text, self.limits.max_output_bytes);
                            let (stderr_text, err_truncated) =
                                truncate_utf8_bytes(&stderr.text, self.limits.max_stderr_bytes);
                            let stats = build_stats(
                                started_at,
                                &stats_tracker,
                                stdout.raw_bytes,
                                output.len() as u64,
                            )
                            .await;
                            RunCodeResult::Success {
                                output,
                                stderr: stderr_text,
                                truncated: out_truncated || err_truncated,
                                stats,
                            }
                        } else {
                            let code_desc = exit_status
                                .and_then(|s| s.code())
                                .map(|c| format!("exit code {c}"))
                                .unwrap_or_else(|| "signal".to_string());
                            let (partial_output, out_truncated) =
                                truncate_utf8_bytes(&stdout.text, self.limits.max_output_bytes);
                            let (traceback, tb_truncated) =
                                truncate_utf8_bytes(&stderr.text, self.limits.max_traceback_bytes);
                            let stats = build_stats(
                                started_at,
                                &stats_tracker,
                                stdout.raw_bytes,
                                partial_output.len() as u64,
                            )
                            .await;
                            RunCodeResult::Error {
                                message: format!("Script exited unexpectedly ({code_desc})"),
                                kind: RunCodeErrorKind::Runtime,
                                traceback,
                                partial_output,
                                truncated: out_truncated || tb_truncated,
                                stats,
                            }
                        }
                    }
                    Err(ipc_err) => {
                        let (partial_output, out_truncated) =
                            truncate_utf8_bytes(&stdout.text, self.limits.max_output_bytes);
                        let (traceback, tb_truncated) =
                            truncate_utf8_bytes(&stderr.text, self.limits.max_traceback_bytes);
                        let stats = build_stats(
                            started_at,
                            &stats_tracker,
                            stdout.raw_bytes,
                            partial_output.len() as u64,
                        )
                        .await;
                        RunCodeResult::Error {
                            message: ipc_err,
                            kind: RunCodeErrorKind::Runtime,
                            traceback,
                            partial_output,
                            truncated: out_truncated || tb_truncated,
                            stats,
                        }
                    }
                }
            }
        };

        redact_run_code_result(&mut result);
        result
    }
}

async fn run_ipc_session(
    listener: TcpListener,
    expected_token: String,
    bridge: Arc<dyn CodeModeToolBridge>,
    stats_tracker: Arc<Mutex<StatsTracker>>,
    max_bridged_tool_calls: u32,
) -> Result<Option<DoneOutcome>, String> {
    let (stream, _) = listener
        .accept()
        .await
        .map_err(|err| format!("Failed to accept code-mode IPC connection: {err}"))?;
    let _ = stream.set_nodelay(true);

    let (read_half, mut write_half) = stream.into_split();
    let mut lines = BufReader::new(read_half).lines();

    let Some(first_line) = lines
        .next_line()
        .await
        .map_err(|err| format!("Failed reading IPC auth frame: {err}"))?
    else {
        return Ok(None);
    };

    match serde_json::from_str::<ClientFrame>(&first_line) {
        Ok(ClientFrame::Auth { token }) if token == expected_token => {
            write_server_frame(&mut write_half, &ServerFrame::AuthOk).await?;
        }
        _ => {
            let _ = write_server_frame(
                &mut write_half,
                &ServerFrame::AuthErr {
                    message: "Invalid IPC token".to_string(),
                },
            )
            .await;
            return Err("Code-mode IPC authentication failed".to_string());
        }
    }

    let (tx, mut rx) = mpsc::unbounded_channel::<ServerFrame>();
    let writer_task = tokio::spawn(async move {
        while let Some(frame) = rx.recv().await {
            if write_server_frame(&mut write_half, &frame).await.is_err() {
                break;
            }
        }
    });

    let mut done_outcome = None;
    loop {
        let next = lines
            .next_line()
            .await
            .map_err(|err| format!("Failed reading IPC frame: {err}"))?;
        let Some(line) = next else {
            break;
        };
        if line.is_empty() {
            continue;
        }
        let frame: ClientFrame = serde_json::from_str(&line)
            .map_err(|err| format!("Invalid code-mode IPC frame: {err}"))?;
        match frame {
            ClientFrame::Auth { .. } => {}
            ClientFrame::Rpc { id, tool, params } => {
                let canonical_tool = match tool.as_str() {
                    TOOL_READ_FILE | TOOL_GREP | TOOL_GLOB | TOOL_SEARCH_CODEBASE => tool.clone(),
                    other => {
                        let _ = tx.send(ServerFrame::RpcResponse {
                            id,
                            result: None,
                            error: Some(RpcErrorPayload {
                                kind: "bridge",
                                message: format!("Unknown bridged tool '{other}'"),
                            }),
                        });
                        continue;
                    }
                };

                {
                    let mut tracker = stats_tracker.lock().await;
                    if tracker.total_bridged_tool_calls >= max_bridged_tool_calls {
                        let _ = tx.send(ServerFrame::RpcResponse {
                            id,
                            result: None,
                            error: Some(RpcErrorPayload {
                                kind: "resource_limit",
                                message: format!(
                                    "Bridged tool call limit exceeded ({max_bridged_tool_calls})"
                                ),
                            }),
                        });
                        continue;
                    }
                    tracker.total_bridged_tool_calls += 1;
                    *tracker
                        .bridged_tool_call_counts
                        .entry(canonical_tool.clone())
                        .or_insert(0) += 1;
                }

                let bridge = Arc::clone(&bridge);
                let tx = tx.clone();
                tokio::spawn(async move {
                    let response =
                        dispatch_bridge_call(bridge.as_ref(), &canonical_tool, params).await;
                    let frame = match response {
                        Ok(result) => ServerFrame::RpcResponse {
                            id,
                            result: Some(result),
                            error: None,
                        },
                        Err(message) => ServerFrame::RpcResponse {
                            id,
                            result: None,
                            error: Some(RpcErrorPayload {
                                kind: "bridge",
                                message,
                            }),
                        },
                    };
                    let _ = tx.send(frame);
                });
            }
            ClientFrame::Done {
                ok,
                return_value,
                kind,
                message,
                traceback,
            } => {
                done_outcome = Some(if ok {
                    DoneOutcome::Success { return_value }
                } else {
                    DoneOutcome::Error {
                        kind: parse_error_kind(kind.as_deref()),
                        message: message.unwrap_or_else(|| "Script execution failed".to_string()),
                        traceback: traceback.unwrap_or_default(),
                    }
                });
                break;
            }
        }
    }

    drop(tx);
    let _ = writer_task.await;
    Ok(done_outcome)
}

async fn dispatch_bridge_call(
    bridge: &dyn CodeModeToolBridge,
    tool: &str,
    params: serde_json::Value,
) -> Result<serde_json::Value, String> {
    match tool {
        TOOL_READ_FILE => {
            let req: BridgeReadFileRequest = serde_json::from_value(params)
                .map_err(|err| format!("Invalid read_file params: {err}"))?;
            let resp = bridge.read_file(req).await?;
            serde_json::to_value(resp).map_err(|err| format!("Failed serializing response: {err}"))
        }
        TOOL_GREP => {
            let req: BridgeGrepRequest = serde_json::from_value(params)
                .map_err(|err| format!("Invalid grep params: {err}"))?;
            let resp = bridge.grep(req).await?;
            serde_json::to_value(resp).map_err(|err| format!("Failed serializing response: {err}"))
        }
        TOOL_GLOB => {
            let req: BridgeGlobRequest = serde_json::from_value(params)
                .map_err(|err| format!("Invalid glob params: {err}"))?;
            let resp = bridge.glob(req).await?;
            serde_json::to_value(resp).map_err(|err| format!("Failed serializing response: {err}"))
        }
        TOOL_SEARCH_CODEBASE => {
            let req: BridgeSearchCodebaseRequest = serde_json::from_value(params)
                .map_err(|err| format!("Invalid search_codebase params: {err}"))?;
            let resp = bridge.search_codebase(req).await?;
            serde_json::to_value(resp).map_err(|err| format!("Failed serializing response: {err}"))
        }
        other => Err(format!("Unknown bridged tool '{other}'")),
    }
}

async fn write_server_frame(
    writer: &mut tokio::net::tcp::OwnedWriteHalf,
    frame: &ServerFrame,
) -> Result<(), String> {
    let mut bytes =
        serde_json::to_vec(frame).map_err(|err| format!("Failed serializing IPC frame: {err}"))?;
    bytes.push(b'\n');
    writer
        .write_all(&bytes)
        .await
        .map_err(|err| format!("Failed writing IPC frame: {err}"))
}

async fn capture_stream<R: AsyncRead + Unpin>(mut reader: R, capture_cap: usize) -> CapturedStream {
    let mut captured = Vec::new();
    let mut raw_bytes: u64 = 0;
    let mut buf = [0u8; 4096];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                raw_bytes = raw_bytes.saturating_add(n as u64);
                if captured.len() < capture_cap {
                    let remaining = capture_cap - captured.len();
                    let take = n.min(remaining);
                    captured.extend_from_slice(&buf[..take]);
                }
            }
        }
    }
    CapturedStream {
        text: String::from_utf8_lossy(&captured).into_owned(),
        raw_bytes,
    }
}

async fn join_captured_stream(
    task: Option<tokio::task::JoinHandle<CapturedStream>>,
) -> CapturedStream {
    match task {
        Some(handle) => handle.await.unwrap_or_default(),
        None => CapturedStream::default(),
    }
}

fn combine_output(stdout: &CapturedStream, return_value: Option<&str>) -> (String, u64) {
    match return_value {
        None => (stdout.text.clone(), stdout.raw_bytes),
        Some(ret) => {
            if stdout.raw_bytes == 0 && stdout.text.is_empty() {
                (ret.to_string(), ret.len() as u64)
            } else {
                let needs_newline = !stdout.text.ends_with('\n');
                let extra_sep: u64 = if needs_newline { 1 } else { 0 };
                let mut combined = stdout.text.clone();
                if needs_newline {
                    combined.push('\n');
                }
                combined.push_str(ret);
                let raw_bytes = stdout
                    .raw_bytes
                    .saturating_add(extra_sep)
                    .saturating_add(ret.len() as u64);
                (combined, raw_bytes)
            }
        }
    }
}

async fn build_stats(
    started_at: Instant,
    stats_tracker: &Mutex<StatsTracker>,
    raw_output_bytes: u64,
    returned_output_bytes: u64,
) -> RunCodeExecutionStats {
    let tracker = stats_tracker.lock().await;
    RunCodeExecutionStats {
        duration_ms: started_at.elapsed().as_millis() as u64,
        total_bridged_tool_calls: tracker.total_bridged_tool_calls,
        bridged_tool_call_counts: tracker.bridged_tool_call_counts.clone(),
        raw_output_bytes,
        returned_output_bytes,
    }
}

async fn wait_for_cancel(cancel_rx: &mut watch::Receiver<bool>) {
    if *cancel_rx.borrow() {
        return;
    }
    while cancel_rx.changed().await.is_ok() {
        if *cancel_rx.borrow() {
            return;
        }
    }
    std::future::pending::<()>().await;
}

fn parse_error_kind(kind: Option<&str>) -> RunCodeErrorKind {
    match kind {
        Some("syntax") => RunCodeErrorKind::Syntax,
        Some("runtime") => RunCodeErrorKind::Runtime,
        Some("timeout") => RunCodeErrorKind::Timeout,
        Some("bridge") => RunCodeErrorKind::Bridge,
        Some("runtime_unavailable") => RunCodeErrorKind::RuntimeUnavailable,
        Some("unsupported_language") => RunCodeErrorKind::UnsupportedLanguage,
        Some("resource_limit") => RunCodeErrorKind::ResourceLimit,
        _ => RunCodeErrorKind::Runtime,
    }
}
