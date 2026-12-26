use std::collections::HashMap;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use ai::agent::FileLocations;
use ai::agent::action::{AIAgentActionType, RunCodeRequest};
use ai::agent::action_result::{
    AIAgentActionResultType, AnyFileContent, FileGlobV2Result, GrepResult, SearchCodebaseResult,
};
use ai::agent::code_mode::{
    BridgeGlobRequest, BridgeGlobResponse, BridgeGrepFileMatch, BridgeGrepRequest,
    BridgeGrepResponse, BridgeReadFileRequest, BridgeReadFileResponse, BridgeSearchCodebaseFile,
    BridgeSearchCodebaseRequest, BridgeSearchCodebaseResponse, CodeModeRuntime, CodeModeToolBridge,
    NodeSubprocessRuntime,
};
use ai::paths::{host_native_absolute_path, shell_native_absolute_path};
use ai_types::{AIAgentActionId, AIConversationId};
use async_trait::async_trait;
use futures::FutureExt;
use futures::future::BoxFuture;
use itertools::Itertools;
use secret_redaction::redact_secrets;
use tokio::sync::{mpsc, oneshot, watch};
use warp_terminal::shell::ShellLaunchData;
use warpui::r#async::FutureExt as AsyncFutureExt;
use warpui::{Entity, EntityId, ModelContext, ModelHandle, SingletonEntity};

use super::file_glob::run_file_glob;
use super::grep::run_grep;
use super::{
    ActionExecution, AnyActionExecution, ExecuteActionInput, PreprocessActionInput,
    describe_failed_files, read_local_file_context,
};
use crate::ai::agent::AIAgentAction;
use crate::ai::blocklist::BlocklistAIPermissions;
use crate::ai::get_relevant_files::controller::{
    GetRelevantFilesController, GetRelevantFilesControllerEvent, GetRelevantFilesControllerResult,
    GetRelevantFilesRequestTarget,
};
use crate::server::team_scope::RequestTeamScope;
use crate::terminal::model::session::Session;
use crate::terminal::model::session::active_session::ActiveSession;
use crate::workspaces::user_workspaces::{TeamContext, TeamContextResolver};

const BRIDGED_SEARCH_TIMEOUT: Duration = Duration::from_secs(10);

enum MainThreadBridgeRequest {
    CheckReadPermission {
        conversation_id: AIConversationId,
        paths: Vec<PathBuf>,
        reply_tx: oneshot::Sender<bool>,
    },
    SearchCodebase {
        conversation_id: AIConversationId,
        request: BridgeSearchCodebaseRequest,
        effective_cwd: Option<String>,
        team_scope: RequestTeamScope,
        reply_tx: oneshot::Sender<Result<BridgeSearchCodebaseResponse, String>>,
    },
}

pub struct RunCodeExecutor {
    active_session: ModelHandle<ActiveSession>,
    get_relevant_files_controller: ModelHandle<GetRelevantFilesController>,
    terminal_view_id: EntityId,
    team_context_resolver: TeamContextResolver,
    runtime: Arc<dyn CodeModeRuntime>,
    active_cancellations: HashMap<AIAgentActionId, watch::Sender<bool>>,
    active_searches:
        HashMap<AIAgentActionId, oneshot::Sender<Result<BridgeSearchCodebaseResponse, String>>>,
}

impl RunCodeExecutor {
    pub fn new(
        active_session: ModelHandle<ActiveSession>,
        get_relevant_files_controller: ModelHandle<GetRelevantFilesController>,
        terminal_view_id: EntityId,
        team_context_resolver: TeamContextResolver,
        ctx: &mut ModelContext<Self>,
    ) -> Self {
        Self::with_runtime(
            active_session,
            get_relevant_files_controller,
            terminal_view_id,
            team_context_resolver,
            Arc::new(NodeSubprocessRuntime::default()),
            ctx,
        )
    }

    pub fn with_runtime(
        active_session: ModelHandle<ActiveSession>,
        get_relevant_files_controller: ModelHandle<GetRelevantFilesController>,
        terminal_view_id: EntityId,
        team_context_resolver: TeamContextResolver,
        runtime: Arc<dyn CodeModeRuntime>,
        ctx: &mut ModelContext<Self>,
    ) -> Self {
        ctx.subscribe_to_model(&get_relevant_files_controller, |me, _, event, ctx| {
            if !me.active_searches.contains_key(event.action_id()) {
                return;
            }

            match event {
                GetRelevantFilesControllerEvent::Success {
                    action_id,
                    result: GetRelevantFilesControllerResult::SearchResult(search_result),
                } => {
                    let Some(reply_tx) = me.active_searches.remove(action_id) else {
                        return;
                    };
                    let _ = reply_tx.send(search_codebase_result_to_bridge(search_result));
                }
                GetRelevantFilesControllerEvent::Success {
                    result: GetRelevantFilesControllerResult::Locations(fragments),
                    ..
                } => {
                    let action_id = event.action_id().clone();
                    let locations = fragments.iter().map(Into::into).collect_vec();
                    let current_working_directory = me
                        .active_session
                        .as_ref(ctx)
                        .current_working_directory()
                        .cloned();
                    let shell = me.active_session.as_ref(ctx).shell_launch_data(ctx);
                    ctx.spawn(
                        async move {
                            let result = read_local_file_context(
                                &locations,
                                current_working_directory,
                                shell,
                                None,
                                None,
                            )
                            .await
                            .map_err(|e| e.to_string())?;
                            if !result.failed_files.is_empty() && result.file_contexts.is_empty() {
                                let failed = describe_failed_files(&result.failed_files);
                                return Err(format!("Failed to read files: {failed}"));
                            }
                            Ok(file_contexts_to_search_response(result.file_contexts))
                        },
                        move |me, response, _| {
                            if let Some(reply_tx) = me.active_searches.remove(&action_id) {
                                let _ = reply_tx.send(response);
                            }
                        },
                    );
                }
                GetRelevantFilesControllerEvent::Error { action_id } => {
                    if let Some(reply_tx) = me.active_searches.remove(action_id) {
                        let _ = reply_tx.send(Err(
                            "The codebase search failed. Try another way to locate the relevant files."
                                .to_string(),
                        ));
                    }
                }
            }
        });

        Self {
            active_session,
            get_relevant_files_controller,
            terminal_view_id,
            team_context_resolver,
            runtime,
            active_cancellations: HashMap::new(),
            active_searches: HashMap::new(),
        }
    }

    pub(super) fn should_autoexecute(
        &self,
        input: ExecuteActionInput,
        scope: &TeamContext<'_>,
        ctx: &ModelContext<Self>,
    ) -> bool {
        let ExecuteActionInput {
            action:
                AIAgentAction {
                    action:
                        AIAgentActionType::RunCode(RunCodeRequest {
                            working_directory, ..
                        }),
                    ..
                },
            conversation_id,
        } = input
        else {
            return false;
        };

        let current_working_directory = self
            .active_session
            .as_ref(ctx)
            .current_working_directory()
            .cloned();
        let shell = self.active_session.as_ref(ctx).shell_launch_data(ctx);
        let target = if working_directory.is_empty() {
            "."
        } else {
            working_directory.as_str()
        };
        let absolute_cwd = host_native_absolute_path(target, &shell, &current_working_directory);

        BlocklistAIPermissions::as_ref(ctx)
            .can_read_files_with_conversation(
                &conversation_id,
                vec![PathBuf::from(absolute_cwd)],
                Some(self.terminal_view_id),
                scope,
                ctx,
            )
            .is_allowed()
    }

    pub(super) fn execute(
        &mut self,
        input: ExecuteActionInput,
        team_scope: RequestTeamScope,
        ctx: &mut ModelContext<Self>,
    ) -> impl Into<AnyActionExecution> + use<> {
        let ExecuteActionInput {
            action,
            conversation_id,
        } = input;
        let AIAgentAction {
            id,
            action: AIAgentActionType::RunCode(request),
            ..
        } = action
        else {
            return ActionExecution::InvalidAction;
        };

        let current_working_directory = self
            .active_session
            .as_ref(ctx)
            .current_working_directory()
            .cloned();
        let shell_launch_data = self.active_session.as_ref(ctx).shell_launch_data(ctx);
        let session = self.active_session.as_ref(ctx).session(ctx);

        let effective_cwd = if request.working_directory.is_empty() {
            current_working_directory.clone()
        } else {
            Some(host_native_absolute_path(
                &request.working_directory,
                &shell_launch_data,
                &current_working_directory,
            ))
        };

        if let Some(cwd) = effective_cwd.as_deref() {
            BlocklistAIPermissions::handle(ctx).update(ctx, |model, _ctx| {
                model.add_temporary_file_read_permissions(conversation_id, [Path::new(cwd)]);
            });
        }

        let mut resolved_request = request.clone();
        if let Some(cwd) = &effective_cwd {
            resolved_request.working_directory = cwd.clone();
        }

        let (cancel_tx, cancel_rx) = watch::channel(false);
        self.active_cancellations.insert(id.clone(), cancel_tx);

        let (main_tx, main_rx) = mpsc::unbounded_channel();
        self.pump_bridge_requests(main_rx, ctx);

        let bridge: Arc<dyn CodeModeToolBridge> = Arc::new(WarpCodeModeToolBridge {
            conversation_id,
            effective_cwd,
            shell_launch_data,
            session,
            team_scope,
            main_tx,
        });

        let runtime = Arc::clone(&self.runtime);
        let action_id = id.clone();
        let executor_handle = ctx.handle().clone();

        ActionExecution::new_async(
            async move { runtime.execute(&resolved_request, bridge, cancel_rx).await },
            move |result, ctx| {
                if let Some(handle) = executor_handle.upgrade(ctx) {
                    handle.update(ctx, |executor, _| {
                        executor.active_cancellations.remove(&action_id);
                    });
                }
                AIAgentActionResultType::RunCode(result)
            },
        )
    }

    pub(super) fn cancel_execution(&mut self, action_id: &AIAgentActionId) {
        if let Some(cancel_tx) = self.active_cancellations.remove(action_id) {
            let _ = cancel_tx.send(true);
        }
    }

    pub(super) fn preprocess_action(
        &mut self,
        _input: PreprocessActionInput,
        _ctx: &mut ModelContext<Self>,
    ) -> BoxFuture<'static, ()> {
        futures::future::ready(()).boxed()
    }

    fn pump_bridge_requests(
        &self,
        mut rx: mpsc::UnboundedReceiver<MainThreadBridgeRequest>,
        ctx: &mut ModelContext<Self>,
    ) {
        ctx.spawn(
            async move { rx.recv().await.map(|req| (req, rx)) },
            |me, next, ctx| {
                if let Some((req, rx)) = next {
                    me.handle_main_thread_bridge_request(req, ctx);
                    me.pump_bridge_requests(rx, ctx);
                }
            },
        );
    }

    fn handle_main_thread_bridge_request(
        &mut self,
        request: MainThreadBridgeRequest,
        ctx: &mut ModelContext<Self>,
    ) {
        match request {
            MainThreadBridgeRequest::CheckReadPermission {
                conversation_id,
                paths,
                reply_tx,
            } => {
                let scope = (self.team_context_resolver)(ctx);
                let allowed = BlocklistAIPermissions::as_ref(ctx)
                    .can_read_files_with_conversation(
                        &conversation_id,
                        paths,
                        Some(self.terminal_view_id),
                        &scope,
                        ctx,
                    )
                    .is_allowed();
                let _ = reply_tx.send(allowed);
            }
            MainThreadBridgeRequest::SearchCodebase {
                conversation_id,
                request,
                effective_cwd,
                team_scope,
                reply_tx,
            } => {
                let target_dir = request
                    .codebase_path
                    .as_deref()
                    .filter(|p| !p.is_empty() && *p != ".")
                    .map(PathBuf::from)
                    .or_else(|| effective_cwd.map(PathBuf::from));
                let Some(target_dir) = target_dir else {
                    let _ = reply_tx.send(Err(
                        "Cannot run search_codebase without a working directory".to_string(),
                    ));
                    return;
                };

                let scope = (self.team_context_resolver)(ctx);
                let allowed = BlocklistAIPermissions::as_ref(ctx)
                    .can_read_files_with_conversation(
                        &conversation_id,
                        vec![target_dir.clone()],
                        Some(self.terminal_view_id),
                        &scope,
                        ctx,
                    )
                    .is_allowed();
                if !allowed {
                    let _ = reply_tx.send(Err(format!(
                        "Permission denied to search codebase at {}",
                        target_dir.display()
                    )));
                    return;
                }

                let partial_paths = if request.path_filters.is_empty() {
                    None
                } else {
                    Some(request.path_filters)
                };
                let synthetic_action_id = AIAgentActionId::from(uuid::Uuid::new_v4().to_string());
                self.active_searches
                    .insert(synthetic_action_id.clone(), reply_tx);

                let send_res = self
                    .get_relevant_files_controller
                    .update(ctx, |controller, ctx| {
                        controller.send_request(
                            GetRelevantFilesRequestTarget::Local {
                                directory: target_dir,
                            },
                            request.query,
                            partial_paths.as_ref(),
                            synthetic_action_id.clone(),
                            team_scope,
                            ctx,
                        )
                    });
                if let Err(err) = send_res
                    && let Some(reply_tx) = self.active_searches.remove(&synthetic_action_id)
                {
                    let _ = reply_tx.send(Err(format!("Codebase search unavailable: {err:?}")));
                }
            }
        }
    }
}

impl Entity for RunCodeExecutor {
    type Event = ();
}

struct WarpCodeModeToolBridge {
    conversation_id: AIConversationId,
    effective_cwd: Option<String>,
    shell_launch_data: Option<ShellLaunchData>,
    session: Option<Arc<Session>>,
    team_scope: RequestTeamScope,
    main_tx: mpsc::UnboundedSender<MainThreadBridgeRequest>,
}

impl WarpCodeModeToolBridge {
    async fn ensure_read_permission(&self, paths: Vec<PathBuf>) -> Result<(), String> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.main_tx
            .send(MainThreadBridgeRequest::CheckReadPermission {
                conversation_id: self.conversation_id,
                paths,
                reply_tx,
            })
            .map_err(|_| "Code mode permission bridge closed".to_string())?;
        let allowed = reply_rx
            .await
            .map_err(|_| "Code mode permission check cancelled".to_string())?;
        if allowed {
            Ok(())
        } else {
            Err("Permission denied to read the requested path".to_string())
        }
    }
}

#[async_trait]
impl CodeModeToolBridge for WarpCodeModeToolBridge {
    async fn read_file(
        &self,
        request: BridgeReadFileRequest,
    ) -> Result<BridgeReadFileResponse, String> {
        let absolute_path =
            host_native_absolute_path(&request.path, &self.shell_launch_data, &self.effective_cwd);
        self.ensure_read_permission(vec![PathBuf::from(&absolute_path)])
            .await?;

        let lines = build_line_ranges(request.start_line, request.end_line)?;
        let locations = vec![FileLocations {
            name: absolute_path.clone(),
            lines,
        }];

        let result = read_local_file_context(
            &locations,
            self.effective_cwd.clone(),
            self.shell_launch_data.clone(),
            None,
            None,
        )
        .await
        .map_err(|err| err.to_string())?;

        if let Some(fc) = result.file_contexts.into_iter().next() {
            let mut content = match fc.content {
                AnyFileContent::StringContent(text) => text,
                AnyFileContent::BinaryContent(_) => {
                    return Err(format!("File '{}' is binary", request.path));
                }
            };
            redact_secrets(&mut content);
            let total_lines = fc.line_count;
            let (start_line, end_line) = match fc.line_range {
                Some(range) => (range.start, range.end),
                None => (if total_lines == 0 { 0 } else { 1 }, total_lines),
            };
            let truncated = request.start_line.is_none()
                && request.end_line.is_none()
                && end_line < total_lines;
            Ok(BridgeReadFileResponse {
                path: fc.file_name,
                content,
                start_line,
                end_line,
                total_lines: Some(total_lines),
                truncated: Some(truncated),
            })
        } else {
            let failed = describe_failed_files(&result.failed_files);
            Err(format!("Failed to read file '{}': {failed}", request.path))
        }
    }

    async fn grep(&self, request: BridgeGrepRequest) -> Result<BridgeGrepResponse, String> {
        let target_path = request.path.as_deref().unwrap_or(".");
        let host_abs =
            host_native_absolute_path(target_path, &self.shell_launch_data, &self.effective_cwd);
        self.ensure_read_permission(vec![PathBuf::from(&host_abs)])
            .await?;

        let shell_abs = shell_native_absolute_path(
            target_path,
            self.shell_launch_data.as_ref(),
            self.effective_cwd.as_ref(),
        );

        let grep_result = run_grep(
            request.queries,
            shell_abs,
            self.session.clone(),
            self.shell_launch_data.clone(),
        )
        .with_timeout(BRIDGED_SEARCH_TIMEOUT)
        .await
        .map_err(|_| "Grep operation timed out".to_string())?
        .map_err(|err| err.error_for_conversation())?;

        match grep_result {
            GrepResult::Success { matched_files } => {
                let matches = matched_files
                    .into_iter()
                    .map(|file_match| BridgeGrepFileMatch {
                        file_path: file_match.file_path,
                        line_numbers: file_match
                            .matched_lines
                            .into_iter()
                            .map(|line| line.line_number as u32)
                            .collect(),
                    })
                    .collect();
                Ok(BridgeGrepResponse { matches })
            }
            GrepResult::Error(message) => Err(message),
            GrepResult::Cancelled => Err("Grep operation cancelled".to_string()),
        }
    }

    async fn glob(&self, request: BridgeGlobRequest) -> Result<BridgeGlobResponse, String> {
        let search_dir = request.search_dir.as_deref().unwrap_or(".");
        let host_abs =
            host_native_absolute_path(search_dir, &self.shell_launch_data, &self.effective_cwd);
        self.ensure_read_permission(vec![PathBuf::from(&host_abs)])
            .await?;

        let shell_abs = shell_native_absolute_path(
            search_dir,
            self.shell_launch_data.as_ref(),
            self.effective_cwd.as_ref(),
        );

        let glob_result = run_file_glob(
            request.patterns,
            shell_abs,
            self.session.clone(),
            self.shell_launch_data.clone(),
        )
        .with_timeout(BRIDGED_SEARCH_TIMEOUT)
        .await
        .map_err(|_| "File glob operation timed out".to_string())?
        .map_err(|err| err.to_string())?;

        match glob_result {
            FileGlobV2Result::Success {
                matched_files,
                warnings,
            } => {
                let base_path = Path::new(&host_abs);
                let mut files: Vec<String> = matched_files
                    .into_iter()
                    .map(|m| m.file_path)
                    .filter(|file_path| {
                        matches_depth_bounds(
                            base_path,
                            Path::new(file_path),
                            request.min_depth,
                            request.max_depth,
                        )
                    })
                    .collect();
                if let Some(max_matches) = request.max_matches {
                    files.truncate(max_matches);
                }
                Ok(BridgeGlobResponse { files, warnings })
            }
            FileGlobV2Result::Error(message) => Err(message),
            FileGlobV2Result::Cancelled => Err("File glob operation cancelled".to_string()),
        }
    }

    async fn search_codebase(
        &self,
        request: BridgeSearchCodebaseRequest,
    ) -> Result<BridgeSearchCodebaseResponse, String> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.main_tx
            .send(MainThreadBridgeRequest::SearchCodebase {
                conversation_id: self.conversation_id,
                request,
                effective_cwd: self.effective_cwd.clone(),
                team_scope: self.team_scope,
                reply_tx,
            })
            .map_err(|_| "Code mode search bridge closed".to_string())?;
        reply_rx
            .await
            .map_err(|_| "Codebase search bridge cancelled".to_string())?
    }
}

fn build_line_ranges(
    start_line: Option<usize>,
    end_line: Option<usize>,
) -> Result<Vec<Range<usize>>, String> {
    match (start_line, end_line) {
        (None, None) => Ok(Vec::new()),
        (Some(start), Some(end)) => {
            if start == 0 || end < start {
                return Err(format!(
                    "Invalid line range: start_line={start}, end_line={end}"
                ));
            }
            Ok(vec![Range { start, end }])
        }
        (Some(start), None) => {
            if start == 0 {
                return Err("start_line must be >= 1".to_string());
            }
            Ok(vec![Range {
                start,
                end: usize::MAX,
            }])
        }
        (None, Some(end)) => {
            if end == 0 {
                return Err("end_line must be >= 1".to_string());
            }
            Ok(vec![Range { start: 1, end }])
        }
    }
}

fn matches_depth_bounds(
    base_dir: &Path,
    file_path: &Path,
    min_depth: Option<usize>,
    max_depth: Option<usize>,
) -> bool {
    if min_depth.is_none() && max_depth.is_none() {
        return true;
    }
    let rel = file_path.strip_prefix(base_dir).unwrap_or(file_path);
    let depth = rel.components().count();
    if min_depth.is_some_and(|min| depth < min) {
        return false;
    }
    if max_depth.is_some_and(|max| depth > max) {
        return false;
    }
    true
}

fn search_codebase_result_to_bridge(
    result: &SearchCodebaseResult,
) -> Result<BridgeSearchCodebaseResponse, String> {
    match result {
        SearchCodebaseResult::Success { files } => {
            Ok(file_contexts_to_search_response(files.clone()))
        }
        SearchCodebaseResult::Failed { message, .. } => Err(message.clone()),
        SearchCodebaseResult::Cancelled => Err("Codebase search cancelled".to_string()),
    }
}

fn file_contexts_to_search_response(
    file_contexts: Vec<ai::agent::action_result::FileContext>,
) -> BridgeSearchCodebaseResponse {
    let files = file_contexts
        .into_iter()
        .filter_map(|fc| {
            let AnyFileContent::StringContent(mut content) = fc.content else {
                return None;
            };
            redact_secrets(&mut content);
            Some(BridgeSearchCodebaseFile {
                path: fc.file_name,
                content,
                start_line: fc.line_range.as_ref().map(|r| r.start),
                end_line: fc.line_range.as_ref().map(|r| r.end),
            })
        })
        .collect();
    BridgeSearchCodebaseResponse { files }
}
