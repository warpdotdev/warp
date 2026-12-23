use std::fmt::Display;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use ai_types::AmbientAgentTaskId;
use chrono::{DateTime, Utc};
use enum_iterator::Sequence;
use futures::FutureExt as _;
use futures::future::lazy;
use instant::Instant;
use tracing::Instrument as _;
use warp_cli::agent::HarnessTransport;
use warpui::r#async::executor::Background;

use crate::server::server_api::ai::{
    AIClient, AgentRunClientEventPayload, AgentRunClientEventRequest, AgentRunClientMcpWait,
    AgentRunClientSetupMetricPayload,
};

#[derive(Clone, Copy)]
pub(crate) struct SetupTimestamp {
    pub(crate) wall: DateTime<Utc>,
    pub(crate) monotonic: Instant,
}

impl SetupTimestamp {
    pub(crate) fn now() -> Self {
        Self {
            wall: Utc::now(),
            monotonic: Instant::now(),
        }
    }

    pub(crate) fn elapsed_ms(self, finish: Self) -> i64 {
        i64::try_from(
            finish
                .monotonic
                .saturating_duration_since(self.monotonic)
                .as_millis(),
        )
        .unwrap_or(i64::MAX)
    }
}

/// A first-turn observation shared between clones of a native request, including retries.
#[derive(Clone)]
pub(crate) struct NativeFirstTurnSend {
    reporter: SetupClientEventReporter,
    sent: Arc<AtomicBool>,
}

impl std::fmt::Debug for NativeFirstTurnSend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NativeFirstTurnSend")
            .finish_non_exhaustive()
    }
}

impl NativeFirstTurnSend {
    pub(crate) fn record(self) {
        if !self.sent.swap(true, Ordering::Relaxed) {
            self.reporter
                .post_first_turn_send("setup_native_first_turn_send", SetupTimestamp::now());
        }
    }
}

/// Records setup spans and optional run events, with an agent-only scope for standby.
#[derive(Clone)]
pub(crate) struct SetupClientEventReporter {
    run_id: Option<AmbientAgentTaskId>,
    /// Keeps execution scope separate from the run ID that controls event reporting.
    scope: SetupScope,
    /// Stamped on every metric event, so harness steps can be split by how the harness is driven.
    transport: Option<HarnessTransport>,
    shared_session_start: Option<SetupTimestamp>,
    ai_client: Arc<dyn AIClient>,
    background: Arc<Background>,
}

impl SetupClientEventReporter {
    /// Constructs a reporter for setup events associated with an existing Oz run.
    pub(crate) fn new(
        run_id: AmbientAgentTaskId,
        ai_client: Arc<dyn AIClient>,
        background: Arc<Background>,
    ) -> Self {
        Self {
            run_id: Some(run_id),
            scope: SetupScope::Run,
            transport: None,
            shared_session_start: None,
            ai_client,
            background,
        }
    }

    /// Disables run events without disabling setup tracing spans.
    pub(crate) fn noop(ai_client: Arc<dyn AIClient>, background: Arc<Background>) -> Self {
        Self {
            run_id: None,
            scope: SetupScope::Run,
            transport: None,
            shared_session_start: None,
            ai_client,
            background,
        }
    }

    /// A reporter for the same run whose metric events carry `transport`.
    pub(crate) fn with_transport(&self, transport: HarnessTransport) -> Self {
        Self {
            transport: Some(transport),
            ..self.clone()
        }
    }

    pub(crate) fn set_shared_session_start(&mut self, start: Option<SetupTimestamp>) {
        self.shared_session_start = start;
    }

    pub(crate) fn native_first_turn_send(&self) -> Option<NativeFirstTurnSend> {
        (self.run_id.is_some() && self.shared_session_start.is_some()).then(|| {
            NativeFirstTurnSend {
                reporter: self.clone(),
                sent: Arc::new(AtomicBool::new(false)),
            }
        })
    }

    pub(crate) fn post_first_turn_send(&self, event_name: &'static str, sent: SetupTimestamp) {
        if let Some(start) = self.shared_session_start {
            self.post_timing(event_name, start, sent, false, None, Vec::new());
        }
    }

    /// Restricts setup to agent-scoped steps and disables run event reporting.
    #[cfg_attr(all(target_family = "wasm", not(test)), expect(dead_code))]
    pub(crate) fn standby(ai_client: Arc<dyn AIClient>, background: Arc<Background>) -> Self {
        Self {
            scope: SetupScope::Agent,
            ..Self::noop(ai_client, background)
        }
    }

    fn start_step(&self, step: SetupStep) -> (&'static str, tracing::Span) {
        assert!(
            self.scope == SetupScope::Run || step.scope() == SetupScope::Agent,
            "Run-scoped setup step {step:?} cannot run during standby preparation",
        );
        step.to_event_name_and_span()
    }

    /// Records a setup step's duration and error state without changing its result.
    pub(crate) fn record_result<T, E: Display>(
        &self,
        step: SetupStep,
        future: impl Future<Output = Result<T, E>>,
    ) -> impl Future<Output = Result<T, E>> {
        self.record_result_with_outcome(step, future, |_| None)
    }

    /// Like [`Self::record_result`], with a bounded outcome label derived from a successful
    /// value. A failed step reports no outcome; its error flag says what happened.
    pub(crate) fn record_result_with_outcome<T, E: Display>(
        &self,
        step: SetupStep,
        future: impl Future<Output = Result<T, E>>,
        outcome: impl FnOnce(&T) -> Option<&'static str>,
    ) -> impl Future<Output = Result<T, E>> {
        let logged = future.map(|result| {
            result.inspect_err(|err| {
                tracing::error!(error = %err);
            })
        });
        self.record_value_with_error_flag_and_outcome(step, logged, |result| {
            (result.is_err(), result.as_ref().ok().and_then(outcome))
        })
    }

    /// Records a setup step's duration without interpreting its return value as an error.
    pub(crate) fn record_value<T>(
        &self,
        step: SetupStep,
        future: impl Future<Output = T>,
    ) -> impl Future<Output = T> {
        self.record_value_with_error_flag(step, future, |_| false)
    }

    /// Like [`Self::record_value`], with the metric's error flag derived from the value.
    pub(crate) fn record_value_with_error_flag<T>(
        &self,
        step: SetupStep,
        future: impl Future<Output = T>,
        is_error: impl FnOnce(&T) -> bool,
    ) -> impl Future<Output = T> {
        self.record_value_with_error_flag_and_outcome(step, future, |value| (is_error(value), None))
    }

    /// Every recorded step is built from combinators rather than an `async fn`: an `async fn`
    /// keeps its by-value `future` argument alive for its whole lifetime alongside the state
    /// that awaits it, so the wrapped future is stored twice, and that doubling compounds
    /// through the nested steps of standby preparation until it overflows the 1 MiB thread
    /// stack on Windows.
    fn record_value_with_error_flag_and_outcome<T>(
        &self,
        step: SetupStep,
        future: impl Future<Output = T>,
        classify: impl FnOnce(&T) -> (bool, Option<&'static str>),
    ) -> impl Future<Output = T> {
        let (step_name, span) = self.start_step(step);
        let instrumented = future.instrument(span);
        lazy(|_| SetupTimestamp::now()).then(move |start| {
            instrumented.map(move |value| {
                let finish = SetupTimestamp::now();
                let (is_error, outcome) = classify(&value);
                self.post_timing(step_name, start, finish, is_error, outcome, Vec::new());
                value
            })
        })
    }

    /// Records setup work in the background without making startup wait for it.
    pub(crate) fn record_value_detached<T>(
        &self,
        step: SetupStep,
        future: impl Future<Output = T> + Send + 'static,
    ) where
        T: Send + 'static,
    {
        let (step_name, span) = self.start_step(step);

        let reporter = self.clone();
        self.background
            .spawn(async move {
                let start = SetupTimestamp::now();
                future.instrument(span).await;
                reporter.post_timing(
                    step_name,
                    start,
                    SetupTimestamp::now(),
                    false,
                    None,
                    Vec::new(),
                );
            })
            .detach();
    }

    /// Reports how an ACP action that began at `started` turned out, in the background.
    pub(crate) fn post_action_event(
        &self,
        event: AcpActionEvent,
        outcome: &'static str,
        started: DateTime<Utc>,
        is_error: bool,
    ) {
        let event_name = event.as_event_name();
        tracing::info!(event_name, outcome, is_error, tags.cloud_agent = true);
        let finish = Utc::now();
        self.post_metric_event_best_effort(
            event_name,
            AgentRunClientSetupMetricPayload {
                start_ts: started,
                finish_ts: finish,
                latency_ms: (finish - started).num_milliseconds().max(0),
                monotonic: false,
                is_error,
                outcome: Some(outcome.to_owned()),
                transport: self.transport.map(transport_label).map(str::to_owned),
                mcp_waits: Vec::new(),
            },
        );
    }

    /// Reports a run milestone without making delivery failures fatal.
    pub(crate) async fn post_timeline_event(&self, event: OzRunTimelineEvent) {
        let Some(run_id) = self.run_id else {
            return;
        };
        let timestamp = Utc::now();
        let event_name = event.as_event_name();
        let request = AgentRunClientEventRequest::timeline_event(event_name, timestamp);
        Self::post_client_event(run_id, self.ai_client.clone(), event_name, request).await;
    }

    /// Like [`Self::post_timeline_event`], with an event-specific JSON payload, posted in the
    /// background so it never delays the run.
    pub(crate) fn post_timeline_event_with_payload(
        &self,
        event: OzRunTimelineEvent,
        payload: serde_json::Value,
    ) {
        let Some(run_id) = self.run_id else {
            return;
        };
        let event_name = event.as_event_name();
        let request = AgentRunClientEventRequest {
            payload: Some(AgentRunClientEventPayload::Timeline(payload)),
            ..AgentRunClientEventRequest::timeline_event(event_name, Utc::now())
        };
        let post = Self::post_client_event(run_id, self.ai_client.clone(), event_name, request);
        self.background.spawn(post).detach();
    }

    pub(crate) fn post_timing(
        &self,
        event_name: &'static str,
        start: SetupTimestamp,
        finish: SetupTimestamp,
        is_error: bool,
        outcome: Option<&'static str>,
        mcp_waits: Vec<AgentRunClientMcpWait>,
    ) {
        self.post_metric_event_best_effort(
            event_name,
            AgentRunClientSetupMetricPayload {
                start_ts: start.wall,
                finish_ts: finish.wall,
                latency_ms: start.elapsed_ms(finish),
                monotonic: true,
                is_error,
                outcome: outcome.map(str::to_owned),
                transport: self.transport.map(transport_label).map(str::to_owned),
                mcp_waits,
            },
        );
    }

    fn post_metric_event_best_effort(
        &self,
        event_name: &'static str,
        payload: AgentRunClientSetupMetricPayload,
    ) {
        let Some(run_id) = self.run_id else {
            return;
        };

        let ai_client = self.ai_client.clone();
        self.background
            .spawn(async move {
                let request = AgentRunClientEventRequest::setup_metric_event(event_name, payload);
                Self::post_client_event(run_id, ai_client, event_name, request).await;
            })
            .detach();
    }

    async fn post_client_event(
        run_id: AmbientAgentTaskId,
        ai_client: Arc<dyn AIClient>,
        event_name: &'static str,
        request: AgentRunClientEventRequest,
    ) {
        tracing::info!(event_name, tags.cloud_agent = true);

        if let Err(err) = ai_client
            .post_agent_run_client_event(&run_id, request)
            .await
        {
            log::warn!("Failed to post setup client event {event_name} for run {run_id}: {err:#}");
        }
    }
}

/// The `transport` label the server records on metric events.
fn transport_label(transport: HarnessTransport) -> &'static str {
    match transport {
        HarnessTransport::Acp => "acp",
        HarnessTransport::Pty => "pty",
    }
}

/// Names run milestones that have a timestamp rather than a setup duration.
#[derive(Clone, Copy)]
pub(crate) enum OzRunTimelineEvent {
    AgentStarted,
    WorkerContainerReady,
    SkillSourcesResolved,
}

impl OzRunTimelineEvent {
    fn as_event_name(self) -> &'static str {
        match self {
            Self::AgentStarted => "agent_started",
            Self::WorkerContainerReady => "worker_container_ready",
            Self::SkillSourcesResolved => "skill_sources_resolved",
        }
    }
}

/// Names ACP actions whose latency and outcome are reported as client events.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AcpActionEvent {
    /// A follow-up steered into the running turn.
    Steer,
    /// A `session/cancel` of the running turn.
    Cancel,
    /// A prompt turn, from its prompt to its response.
    Turn,
    /// Held follow-ups that could not be sent; counted through the error flag.
    FollowupsDropped,
}

impl AcpActionEvent {
    fn as_event_name(self) -> &'static str {
        match self {
            Self::Steer => "acp_steer",
            Self::Cancel => "acp_cancel",
            Self::Turn => "acp_turn",
            Self::FollowupsDropped => "acp_followups_dropped",
        }
    }
}

/// Identifies which setup steps standby may execute before a run exists.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SetupScope {
    /// Inputs are limited to team, agent service account, agent config snapshot,
    /// environment, and runner.
    Agent,
    /// Inputs include task ID, execution ID, conversation ID, requester identity, or prompt.
    Run,
}

/// Names setup operations so normal runs and standby preparation use the same tracing labels.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Sequence)]
pub(crate) enum SetupStep {
    TeamMetadataRefresh,
    WarpDriveSync,
    TaskDataFetch,
    /// Applies standby credentials without the task-keyed APIs of `TaskDataFetch`.
    AgentCredentialsFetch,
    EnvironmentResolution,
    SkillRepoClone,
    TerminalBootstrap,
    CloudProviderSetup,
    McpServerStartup,
    McpConfigResolution,
    AgentProfileConfiguration,
    SharedSessionEstablishment,
    GlobalSkillResolution,
    GlobalSkillRepoClone,
    EnvironmentRepoClone,
    CacheSetup,
    EnvironmentSetupCommands,
    AssignmentCommands,
    EnvironmentCodebaseIndexing,
    FileBasedMcpDiscovery,
    FileBasedMcpReadiness,
    InitialGlobalMcpScan,
    InitialGlobalMcpReadiness,
    EnvironmentSkillLoading,
    GlobalSkillLoading,
    SkillsDirsLoading,
    /// Registers skill files a standby already read, under the assigned run's listing mode.
    SkillRegistration,
    SkillReferenceResolution,
    ConversationResumeLoading,
    /// Reading a third-party harness's launch files into the file cache, in the background
    /// while the workspace is prepared.
    HarnessLaunchFileWarmup,
    ThirdPartyHarnessPreparation,
    /// Launching the harness through command startup and ACP runner initialization, including
    /// conversation binding and first-turn setup for ACP harnesses.
    ThirdPartyHarnessStart,
    ThirdPartyHarnessExternalConversation,
    ClaudeMessageBridge,
    ClaudeCommandStart,
    /// Sub-steps of [`SetupStep::ThirdPartyHarnessPreparation`] that track plugin
    /// install/update latency and reliability individually.
    ThirdPartyHarnessPreparationNotificationPluginInstall,
    ThirdPartyHarnessPreparationNotificationPluginUpdate,
    ThirdPartyHarnessPreparationPlatformPluginInstall,
    ThirdPartyHarnessPreparationPlatformPluginUpdate,
    /// Sub-steps of [`SetupStep::ThirdPartyHarnessPreparation`] and
    /// [`SetupStep::ThirdPartyHarnessStart`] that time each stage of bringing up a harness
    /// over ACP.
    AcpAuthPreflight,
    AcpBridgeAccept,
    AcpInitialize,
    AcpSessionOpen,
    AcpModelConfig,
    AcpBeginTurn,
    EnvironmentVarsInitialize,
    EnvironmentVarsHydrate,
    RunHooks,
    NativeSubtreePrepare,
}

macro_rules! span_and_name {
    ($name:literal) => {
        ($name, tracing::info_span!($name, tags.cloud_agent = true))
    };
}

impl SetupStep {
    /// Declares each step's setup scope with no default for new steps.
    pub(crate) fn scope(self) -> SetupScope {
        match self {
            Self::TeamMetadataRefresh
            | Self::WarpDriveSync
            | Self::AgentCredentialsFetch
            | Self::EnvironmentResolution
            | Self::SkillRepoClone
            | Self::TerminalBootstrap
            | Self::CloudProviderSetup
            | Self::McpServerStartup
            | Self::McpConfigResolution
            | Self::AgentProfileConfiguration
            | Self::GlobalSkillResolution
            | Self::GlobalSkillRepoClone
            | Self::EnvironmentRepoClone
            | Self::CacheSetup
            | Self::EnvironmentSetupCommands
            | Self::EnvironmentCodebaseIndexing
            | Self::FileBasedMcpDiscovery
            | Self::FileBasedMcpReadiness
            | Self::InitialGlobalMcpScan
            | Self::InitialGlobalMcpReadiness
            | Self::EnvironmentSkillLoading
            | Self::GlobalSkillLoading
            | Self::SkillsDirsLoading
            | Self::HarnessLaunchFileWarmup => SetupScope::Agent,
            // Task metadata and attachments are run-scoped, and this step reaches secrets and
            // git credentials through task-keyed APIs even though the server resolves both
            // from agent-scoped inputs. `AgentCredentialsFetch` is the pre-warmed equivalent.
            Self::TaskDataFetch
            | Self::AssignmentCommands
            // Session ACLs name the requester, who is unknown before a claim.
            | Self::SharedSessionEstablishment
            | Self::ConversationResumeLoading
            // The listing mode comes from the assigned run's configuration.
            | Self::SkillRegistration
            // Skill references are checked out with the claimed task's credentials.
            | Self::SkillReferenceResolution
            // Third-party harness setup needs the assigned run, so standby defers these steps.
            | Self::ThirdPartyHarnessPreparation
            | Self::ThirdPartyHarnessStart
            | Self::ThirdPartyHarnessExternalConversation
            | Self::ClaudeMessageBridge
            | Self::ClaudeCommandStart
            | Self::ThirdPartyHarnessPreparationNotificationPluginInstall
            | Self::ThirdPartyHarnessPreparationNotificationPluginUpdate
            | Self::ThirdPartyHarnessPreparationPlatformPluginInstall
            | Self::ThirdPartyHarnessPreparationPlatformPluginUpdate
            | Self::AcpAuthPreflight
            | Self::AcpBridgeAccept
            | Self::AcpInitialize
            | Self::AcpSessionOpen
            | Self::AcpModelConfig
            | Self::AcpBeginTurn
            | Self::EnvironmentVarsInitialize
            | Self::EnvironmentVarsHydrate
            | Self::RunHooks
            | Self::NativeSubtreePrepare => SetupScope::Run,
        }
    }

    fn to_event_name_and_span(self) -> (&'static str, tracing::Span) {
        log::debug!("Starting {:?} setup step: {self:?}", self.scope());
        match self {
            Self::TeamMetadataRefresh => {
                span_and_name!("setup_team_metadata_refresh")
            }
            Self::WarpDriveSync => {
                span_and_name!("setup_warp_drive_sync")
            }
            Self::TaskDataFetch => {
                span_and_name!("setup_task_metadata_secrets_attachments_git_credentials_fetch")
            }
            Self::AgentCredentialsFetch => {
                span_and_name!("setup_agent_secrets_git_credentials_fetch")
            }
            Self::EnvironmentResolution => {
                span_and_name!("setup_environment_resolution")
            }
            Self::SkillRepoClone => {
                span_and_name!("setup_skill_repo_clone")
            }
            Self::TerminalBootstrap => {
                span_and_name!("setup_terminal_bootstrap")
            }
            Self::CloudProviderSetup => {
                span_and_name!("setup_cloud_provider_setup")
            }
            Self::McpConfigResolution => span_and_name!("setup_mcp_config_resolution"),
            Self::McpServerStartup => {
                span_and_name!("setup_mcp_server_startup")
            }
            Self::AgentProfileConfiguration => {
                span_and_name!("setup_agent_profile_configuration")
            }
            Self::SharedSessionEstablishment => {
                span_and_name!("setup_shared_session_establishment")
            }
            Self::GlobalSkillResolution => {
                span_and_name!("setup_global_skill_resolution")
            }
            Self::GlobalSkillRepoClone => {
                span_and_name!("setup_global_skill_repo_clone")
            }
            Self::EnvironmentRepoClone => {
                span_and_name!("setup_environment_repo_clone")
            }
            Self::CacheSetup => {
                span_and_name!("setup_caches")
            }
            Self::EnvironmentSetupCommands => {
                span_and_name!("setup_environment_setup_commands")
            }
            Self::AssignmentCommands => {
                span_and_name!("setup_assignment_commands")
            }
            Self::EnvironmentCodebaseIndexing => {
                span_and_name!("setup_environment_codebase_indexing")
            }
            Self::FileBasedMcpDiscovery => {
                span_and_name!("setup_file_based_mcp_discovery")
            }
            Self::FileBasedMcpReadiness => {
                span_and_name!("setup_file_based_mcp_readiness")
            }
            Self::InitialGlobalMcpScan => {
                span_and_name!("setup_initial_global_mcp_scan")
            }
            Self::InitialGlobalMcpReadiness => {
                span_and_name!("setup_initial_global_mcp_readiness")
            }
            Self::EnvironmentSkillLoading => {
                span_and_name!("setup_environment_skill_loading")
            }
            Self::GlobalSkillLoading => {
                span_and_name!("setup_global_skill_loading")
            }
            Self::SkillsDirsLoading => {
                span_and_name!("setup_skills_dirs_loading")
            }
            Self::SkillRegistration => {
                span_and_name!("setup_skill_registration")
            }
            Self::SkillReferenceResolution => {
                span_and_name!("setup_skill_reference_resolution")
            }
            Self::ConversationResumeLoading => {
                span_and_name!("setup_conversation_resume_loading")
            }
            Self::HarnessLaunchFileWarmup => {
                span_and_name!("setup_harness_launch_file_warmup")
            }
            Self::ThirdPartyHarnessPreparation => {
                span_and_name!("setup_third_party_harness_preparation")
            }
            Self::ThirdPartyHarnessStart => {
                span_and_name!("setup_third_party_harness_start")
            }
            Self::ThirdPartyHarnessExternalConversation => {
                span_and_name!("setup_third_party_harness_external_conversation")
            }
            Self::ClaudeMessageBridge => span_and_name!("setup_claude_message_bridge"),
            Self::ClaudeCommandStart => span_and_name!("setup_claude_command_start"),
            Self::ThirdPartyHarnessPreparationNotificationPluginInstall => {
                span_and_name!("setup_third_party_harness_preparation_notification_plugin_install")
            }
            Self::ThirdPartyHarnessPreparationNotificationPluginUpdate => {
                span_and_name!("setup_third_party_harness_preparation_notification_plugin_update")
            }
            Self::ThirdPartyHarnessPreparationPlatformPluginInstall => {
                span_and_name!("setup_third_party_harness_preparation_platform_plugin_install")
            }
            Self::ThirdPartyHarnessPreparationPlatformPluginUpdate => {
                span_and_name!("setup_third_party_harness_preparation_platform_plugin_update")
            }
            Self::AcpAuthPreflight => span_and_name!("setup_acp_auth_preflight"),
            Self::AcpBridgeAccept => span_and_name!("setup_acp_bridge_accept"),
            Self::AcpInitialize => span_and_name!("setup_acp_initialize"),
            Self::AcpSessionOpen => span_and_name!("setup_acp_session_open"),
            Self::AcpModelConfig => span_and_name!("setup_acp_model_config"),
            Self::AcpBeginTurn => span_and_name!("setup_acp_begin_turn"),
            Self::EnvironmentVarsInitialize => span_and_name!("setup_environment_vars_initialize"),
            Self::EnvironmentVarsHydrate => span_and_name!("setup_environment_vars_hydrate"),
            Self::RunHooks => span_and_name!("setup_run_hooks"),
            Self::NativeSubtreePrepare => span_and_name!("setup_native_subtree_prepare"),
        }
    }
}

#[cfg(test)]
#[path = "setup_observability_tests.rs"]
mod tests;
