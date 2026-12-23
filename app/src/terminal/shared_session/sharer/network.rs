//! The "sender" of a shared session represents the sharer's end.
//!
//! Currently there is no way to share a session from wasm.
#![cfg_attr(
    any(test, feature = "integration_tests", target_family = "wasm"),
    allow(dead_code)
)]

use std::collections::HashMap;
use std::future::Future;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::Context as _;
use async_channel::Receiver;
use byte_unit::{Byte, UnitType};
use futures_util::stream::AbortHandle;
use futures_util::{SinkExt, StreamExt};
use instant::Instant;
use parking_lot::FairMutex;
#[cfg(not(feature = "integration_tests"))]
use session_sharing_protocol::common::SelectedAgentModel;
#[cfg(not(any(test, feature = "integration_tests")))]
use session_sharing_protocol::common::TelemetryContext;
use session_sharing_protocol::common::{
    ActivePrompt, ActivePromptUpdate, AgentPromptFailureReason, AgentPromptRequest,
    AgentPromptRequestId, CommandExecutionFailureReason, CommandExecutionRequestId, ControlAction,
    ControlActionFailureReason, ControlActionRequestId, FeatureSupport, InputOperationId,
    InputOperationSeqNo, InputUpdate, OrderedTerminalEvent, OrderedTerminalEventType,
    ParticipantId, ParticipantList, ParticipantPresenceUpdate, Role, RoleRequestId,
    RoleRequestResponse, Scrollback, Selection, SelectionUpdate, SessionId,
    UniversalDeveloperInputContext, UniversalDeveloperInputContextUpdate, UserID, WindowSize,
    WriteToPtyFailureReason, WriteToPtyRequestId,
};
#[cfg(not(feature = "integration_tests"))]
use session_sharing_protocol::sharer::InitPayload;
use session_sharing_protocol::sharer::{
    AddGuestsResponse, DownstreamMessage, FailedToAddGuestsReason, FailedToInitializeSessionReason,
    Lifetime, LinkAccessLevelUpdateResponse, ReconnectPayload, ReconnectToken, RemoveGuestResponse,
    RoleUpdateReason, SessionEndedReason, SessionRetentionReason, SessionSourceType,
    SessionTerminatedReason, TeamAccessLevelUpdateResponse, UpdatePendingUserRoleResponse,
    UpstreamMessage,
};
use warp_errors::report_error;
use warp_features::FeatureFlag;
use warp_server_auth::auth_state::AuthStateProvider;
use warp_server_auth::user_uid::UserUid;
use warp_terminal::model::BlockId;
use warpui::r#async::{FutureExt as _, Spawnable, SpawnableOutput, Timer};
use warpui::{Entity, ModelContext, RetryOption, SingletonEntity};
use websocket::{Message, Sink, Stream, WebSocket, WebsocketMessage as _};

use crate::editor::{CrdtOperation, ReplicaId};
use crate::server::server_api::ServerApiProvider;
#[cfg(not(any(test, feature = "integration_tests")))]
use crate::server::telemetry::telemetry_context;
use crate::terminal::TerminalModel;
#[cfg(not(any(test, feature = "integration_tests")))]
use crate::terminal::shared_session::SharedSessionScrollbackType;
use crate::terminal::shared_session::{
    EventNumber, SELECTION_THROTTLE_PERIOD, SharedSessionSource, connect_endpoint,
};
use crate::throttle::throttle;

/// The amount of time we will wait to batch consecutive PTY read events before sending an event to the server.
#[cfg(not(any(test, feature = "integration_tests")))]
const PTY_READS_BATCH_THRESHOLD: Duration = Duration::from_millis(50);
/// Under `test`/`integration_tests` the threshold is larger so the transient
/// `Batching` state is reliably observable instead of racing the real ~50ms timer
/// under coarse scheduler granularity (which flaked on Windows CI); see
/// `test_handle_pty_read_event_while_not_batching`.
#[cfg(any(test, feature = "integration_tests"))]
const PTY_READS_BATCH_THRESHOLD: Duration = Duration::from_millis(250);
#[cfg_attr(any(test, feature = "integration_tests"), allow(dead_code))]
const CREATE_SESSION_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(15);
pub(crate) const AMBIENT_SESSION_STARTUP_TIMEOUT: Duration = Duration::from_secs(45);

#[derive(Debug, thiserror::Error)]
#[error("Timed out starting session sharing")]
pub(crate) struct SessionSharingStartupTimeout;
#[cfg_attr(any(test, feature = "integration_tests"), allow(dead_code))]
const AMBIENT_CREATE_SESSION_MAX_ATTEMPTS: usize = 3;
const RECONNECT_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(10);
const RECONNECT_CYCLE_TIMEOUT: Duration = Duration::from_secs(128);
const MAX_NO_PROGRESS_RECONNECTS: usize = 5;
const RECONNECT_LIMIT_REACHED_MESSAGE: &str = "Reached maximum number of session sharing reconnection attempts without making ordered event progress";
const MAX_PRE_RECONNECT_MESSAGES: usize = 256;
const MAX_PRE_RECONNECT_BYTES: usize = 1024 * 1024;
#[cfg(not(test))]
const SERVER_MAX_WEBSOCKET_MESSAGE_BYTES: usize = 200 * 1024 * 1024;
#[cfg(test)]
const SERVER_MAX_WEBSOCKET_MESSAGE_BYTES: usize = 128;
/// Exponential backoff, bounded by the reconnect cycle timeout including connection and handshake time.
/// We should be somewhat generous with the amount of retries allowed when a sharer wants to recover their session,
/// since they have the choice of giving up early by closing the window/stopping sharing.
const RECONNECT_RETRY_STRATEGY: RetryOption = RetryOption::exponential(
    Duration::from_millis(1000), /* interval */
    1.2,                         /* exponential factor */
    18,                          /* max retry count */
)
.with_jitter(0.2);
struct ConfirmedReconnection<S, T> {
    sink: S,
    stream: T,
    confirmation: Message,
    buffered_messages: Vec<Message>,
}

async fn confirm_reconnection<S: Sink, T: Stream>(
    mut sink: S,
    mut stream: T,
    payload: ReconnectPayload,
) -> anyhow::Result<ConfirmedReconnection<S, T>> {
    sink.send(Message::new(UpstreamMessage::Reconnect(payload).to_json()?))
        .await?;
    let mut buffered_messages = Vec::new();
    let mut buffered_bytes = 0;
    while let Some(message) = stream.next().await {
        let message = message?;
        let Some(text) = message.text() else {
            continue;
        };
        if matches!(
            DownstreamMessage::from_json(text),
            Ok(DownstreamMessage::SessionReconnected { .. }
                | DownstreamMessage::FailedToReconnect { .. }
                | DownstreamMessage::SessionTerminated { .. })
        ) {
            return Ok(ConfirmedReconnection {
                sink,
                stream,
                confirmation: message,
                buffered_messages,
            });
        }
        // The server can send session updates before its reconnect acknowledgement.
        if buffered_messages.len() >= MAX_PRE_RECONNECT_MESSAGES
            || text.len() > MAX_PRE_RECONNECT_BYTES - buffered_bytes
        {
            anyhow::bail!("Too many messages before shared session reconnect confirmation");
        }
        buffered_bytes += text.len();
        buffered_messages.push(message);
    }
    anyhow::bail!("Websocket closed before shared session reconnect confirmation")
}

async fn retry_reconnection<F, Fut, T>(
    mut attempt: F,
    mut retry_strategy: RetryOption,
    attempt_timeout: Duration,
    cycle_timeout: Duration,
) -> anyhow::Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = anyhow::Result<T>>,
{
    // Keep attempts and backoff in one future so cancellation also stops subsequent retries.
    async move {
        loop {
            let result = attempt()
                .with_timeout(attempt_timeout)
                .await
                .context("Timed out waiting for shared session reconnect confirmation")
                .and_then(|result| result);
            match result {
                Ok(connection) => return Ok(connection),
                Err(error) if retry_strategy.remaining_retries() == 0 => return Err(error),
                Err(error) => {
                    log::warn!("Failed to reconnect shared session, will retry: {error:#}");
                    Timer::after(retry_strategy.duration()).await;
                    retry_strategy.advance();
                }
            }
        }
    }
    .with_timeout(cycle_timeout)
    .await
    .context("Shared session reconnect deadline exceeded")?
}

macro_rules! sharer_info {
    ($network:expr_2021, $($arg:tt)+) => {{
        let (session_id, source_task_id) = $network.log_context();
        log::info!(
            "{message}; session_id={session_id:?} source_task_id={source_task_id:?}",
            message = format_args!($($arg)+),
            session_id = session_id,
            source_task_id = source_task_id,
        );
    }};
}

macro_rules! sharer_warn {
    ($network:expr_2021, $($arg:tt)+) => {{
        let (session_id, source_task_id) = $network.log_context();
        log::warn!(
            "{message}; session_id={session_id:?} source_task_id={source_task_id:?}",
            message = format_args!($($arg)+),
            session_id = session_id,
            source_task_id = source_task_id,
        );
    }};
}

macro_rules! sharer_error {
    ($network:expr_2021, $($arg:tt)+) => {{
        let (session_id, source_task_id) = $network.log_context();
        warp_errors::report_error!(
            anyhow::anyhow!("{}", format_args!($($arg)+)),
            extra: {
                "session_id" => ?session_id,
                "source_task_id" => ?source_task_id
            }
        );
    }};
}

/// How far along the starting process we are.
#[derive(Debug)]
enum Stage {
    /// The server is not ready to receive messages from us.
    BeforeStarted { startup_retry: StartupRetryState },
    /// The server is ready to receive messages from us.
    StartedSuccessfully { startup_attempt: Option<usize> },
    /// The server disconnected after the session was started successfully and we are trying to reconnect.
    Reconnecting { abort_handle: AbortHandle },
    /// The session was ended.
    Finished,
}

enum PtyBytesBatchStatus {
    /// We're not currently batching PTY read events.
    NotBatching {
        /// The last time we sent a batch of PTY read events to the server.
        last_sent_at: Instant,
    },
    /// We're currently batch PTY read events.
    Batching {
        /// The set of PTY bytes accumulated so far.
        accumulated: Vec<u8>,
        /// The abort handle for the batch timer.
        abort_handle: AbortHandle,
    },
}

/// Helper struct to group together the most up to date state that the server needs to know about.
/// Any event we send to the server where we only care about the latest value should be included here.
/// This is used to avoid sending duplicate updates, and to update the server with the latest state on reconnection.
struct CachedLatestState {
    prompt: ActivePrompt,
    selection: Selection,
    universal_developer_input_context: Option<UniversalDeveloperInputContext>,
}

#[derive(Clone)]
#[cfg_attr(any(test, feature = "integration_tests"), allow(dead_code))]
struct StartupConfig {
    #[cfg(test)]
    endpoint: String,
    scrollback: Scrollback,
    window_size: WindowSize,
    init_block_id: BlockId,
    input_replica_id: ReplicaId,
    universal_developer_input_context: UniversalDeveloperInputContext,
    lifetime: Lifetime,
    selected_model_id: String,
    share_with_team_uid: Option<cloud_objects::ids::ServerId>,
}

#[derive(Debug)]
struct StartupRetryState {
    current_attempt: usize,
    max_attempts: usize,
    started_at: Instant,
    initialization_sent: bool,
    timeout_abort_handle: Option<AbortHandle>,
    transport_abort_handle: Option<AbortHandle>,
}

impl StartupRetryState {
    #[cfg_attr(any(test, feature = "integration_tests"), allow(dead_code))]
    fn new(max_attempts: usize) -> Self {
        Self {
            current_attempt: 0,
            max_attempts,
            started_at: Instant::now(),
            initialization_sent: false,
            timeout_abort_handle: None,
            transport_abort_handle: None,
        }
    }
}

#[derive(Debug)]
#[cfg_attr(any(test, feature = "integration_tests"), allow(dead_code))]
enum StartupFailure {
    Transport,
    InitializeSend,
    InitializeTooLarge,
    WebsocketClosedBeforeStarted,
    WebsocketError,
    Timeout,
    ServerRejected(FailedToInitializeSessionReason),
}

impl StartupFailure {
    fn is_retryable(&self) -> bool {
        match self {
            Self::Transport
            | Self::InitializeSend
            | Self::WebsocketClosedBeforeStarted
            | Self::WebsocketError
            | Self::Timeout => true,
            Self::InitializeTooLarge => false,
            Self::ServerRejected(reason) => matches!(
                reason,
                FailedToInitializeSessionReason::InternalServerError { .. }
            ),
        }
    }

    fn failed_reason(&self) -> FailedToInitializeSessionReason {
        match self {
            Self::ServerRejected(reason) => reason.clone(),
            Self::WebsocketClosedBeforeStarted => {
                FailedToInitializeSessionReason::InternalServerError {
                    details: "Websocket closed before starting session".to_string(),
                }
            }
            Self::Timeout => FailedToInitializeSessionReason::InternalServerError {
                details: "Timed out creating shared session".to_string(),
            },
            Self::Transport
            | Self::InitializeSend
            | Self::InitializeTooLarge
            | Self::WebsocketError => {
                FailedToInitializeSessionReason::internal_server_error_without_details()
            }
        }
    }

    fn diagnostic_label(&self) -> &'static str {
        match self {
            Self::Transport => "transport_error",
            Self::InitializeSend => "initialize_send_error",
            Self::InitializeTooLarge => "initialize_too_large",
            Self::WebsocketClosedBeforeStarted => "websocket_closed_before_started",
            Self::WebsocketError => "websocket_error",
            Self::Timeout => "timeout",
            Self::ServerRejected(FailedToInitializeSessionReason::InternalServerError {
                ..
            }) => "server_internal_error",
            Self::ServerRejected(FailedToInitializeSessionReason::ScrollbackTooLarge {}) => {
                "scrollback_too_large"
            }
            Self::ServerRejected(FailedToInitializeSessionReason::NoUserQuotaRemaining {
                ..
            }) => "no_user_quota_remaining",
            Self::ServerRejected(FailedToInitializeSessionReason::UserNotFound) => "user_not_found",
        }
    }
}

#[cfg(test)]
fn share_with_team_uid_for_init_payload(
    scope: &(impl crate::workspaces::user_workspaces::TeamScope + ?Sized),
) -> Option<String> {
    use crate::workspaces::user_workspaces::TeamScope;

    crate::workspaces::user_workspaces::ResolvedTeamScope::from_scope(scope)
        .team_uid()
        .map(String::from)
}

#[cfg_attr(any(test, feature = "integration_tests"), allow(dead_code))]
fn startup_max_attempts(source: &SharedSessionSource) -> usize {
    if matches!(source.source_type, SessionSourceType::AmbientAgent { .. }) {
        AMBIENT_CREATE_SESSION_MAX_ATTEMPTS
    } else {
        1
    }
}

pub struct Network {
    model: Arc<FairMutex<TerminalModel>>,
    stage: Stage,
    connection_generation: usize,

    /// The next event number to use when sending an event to the server.
    event_no: EventNumber,
    /// The next event number to use when sending an presence selection update to the server.
    selection_event_no: EventNumber,
    /// Intermediate channel to queue up messages to send over
    /// over the websocket to the server.
    ws_proxy_tx: async_channel::Sender<UpstreamMessage>,
    /// The number of bytes shared for this session so far.
    num_bytes_shared: Byte,
    max_session_size: Byte,

    pty_bytes_batch_status: PtyBytesBatchStatus,

    // TODO (suraj): figure out how to better structure the
    // Network model for testing so that we don't need stuff like this.
    #[allow(dead_code)]
    ws_proxy_rx: async_channel::Receiver<UpstreamMessage>,

    selection_throttled_tx: async_channel::Sender<Selection>,

    cached_latest_state: CachedLatestState,

    // These fields are Some once we successfully connect and create the shared session.
    session_id: Option<SessionId>,
    reconnect_token: Option<ReconnectToken>,
    sharer_id: Option<ParticipantId>,
    startup_config: Option<StartupConfig>,
    source: SharedSessionSource,
    #[cfg(test)]
    test_max_websocket_message_bytes: Option<usize>,

    /// HashMap from event_no to the event. We keep these in memory to support reconnections
    /// until the server acks that they have been processed and are safe to remove.
    unacked_terminal_events: HashMap<usize, OrderedTerminalEvent>,
    last_confirmed_event_no: Option<usize>,
    no_progress_reconnects: usize,

    /// The parameters for the next input operation to send.
    next_buffer_seq_no: (BlockId, InputOperationSeqNo),

    /// Input updates buffered while disconnected, to be flushed on reconnect.
    pending_input_updates: Vec<InputUpdate>,
}

impl Network {
    /// Creates a model that artifically declares that a shared session has been started.
    #[cfg(any(test, feature = "integration_tests"))]
    pub fn new_for_test(
        model: Arc<FairMutex<TerminalModel>>,
        ordered_events_rx: Receiver<OrderedTerminalEventType>,
        active_prompt: ActivePrompt,
        selection: Selection,
        max_session_size: Byte,
        ctx: &mut ModelContext<Self>,
    ) -> Self {
        let (ws_proxy_tx, ws_proxy_rx) = async_channel::unbounded();
        let session_id = SessionId::new();
        let (selection_throttled_tx, selection_rx) = async_channel::unbounded();
        let selection_throttled_rx = throttle(SELECTION_THROTTLE_PERIOD, selection_rx);
        let init_block_id = model.lock().block_list().active_block_id().clone();
        let network = Network {
            event_no: EventNumber::new(),
            selection_event_no: EventNumber::new(),
            model: model.clone(),
            ws_proxy_tx,
            num_bytes_shared: Byte::from_u64(0),
            max_session_size,
            pty_bytes_batch_status: PtyBytesBatchStatus::NotBatching {
                last_sent_at: Instant::now(),
            },
            ws_proxy_rx,
            selection_throttled_tx,
            cached_latest_state: CachedLatestState {
                prompt: active_prompt,
                selection,
                universal_developer_input_context: None,
            },
            stage: Stage::BeforeStarted {
                startup_retry: StartupRetryState::new(1),
            },
            connection_generation: 0,
            session_id: None,
            reconnect_token: None,
            sharer_id: None,
            startup_config: None,
            source: SharedSessionSource::default(),
            #[cfg(test)]
            test_max_websocket_message_bytes: None,
            unacked_terminal_events: HashMap::new(),
            last_confirmed_event_no: None,
            no_progress_reconnects: 0,
            next_buffer_seq_no: (init_block_id, InputOperationSeqNo::zero()),
            pending_input_updates: Vec::new(),
        };
        let sharer_firebase_uid = UserUid::new("mock_firebase_uid");
        ctx.emit(NetworkEvent::SharedSessionCreatedSuccessfully {
            session_id,
            sharer_id: ParticipantId::new(),
            sharer_firebase_uid,
        });
        network.start_ordered_terminal_events_listener(ordered_events_rx, ctx);
        ctx.spawn_stream_local(
            selection_throttled_rx,
            |network, selection, _ctx| {
                let event_no = network.selection_event_no.advance();
                network.send_message_to_server(UpstreamMessage::UpdateSelection(SelectionUpdate {
                    selection,
                    event_no: event_no.into(),
                }));
            },
            |_, _| {},
        );
        network
    }

    /// Initializes the Network interface for the shared session (creator-side) and
    /// tries to establish a websocket connection against the server.
    #[cfg(not(any(test, feature = "integration_tests")))]
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        model: Arc<FairMutex<TerminalModel>>,
        ordered_events_rx: Receiver<OrderedTerminalEventType>,
        scrollback_type: SharedSessionScrollbackType,
        active_prompt: ActivePrompt,
        selection: Selection,
        input_replica_id: ReplicaId,
        terminal_view_id: warpui::EntityId,
        team_uid: Option<cloud_objects::ids::ServerId>,
        universal_developer_input_context: UniversalDeveloperInputContext,
        lifetime: Lifetime,
        source: SharedSessionSource,
        max_session_size: Byte,
        ctx: &mut ModelContext<Self>,
    ) -> Self {
        let (ws_proxy_tx, ws_proxy_rx) = async_channel::unbounded();
        let scrollback = scrollback_type.to_scrollback(&model.lock());
        let num_bytes_scrollback = scrollback.num_bytes();
        let (selection_throttled_tx, selection_rx) = async_channel::unbounded();
        let selection_throttled_rx = throttle(SELECTION_THROTTLE_PERIOD, selection_rx);
        let init_block_id = model.lock().block_list().active_block_id().clone();
        let window_size = {
            let size_info = *model.lock().block_list().size();
            WindowSize {
                num_rows: size_info.rows(),
                num_cols: size_info.columns(),
            }
        };
        let selected_model_id: String = crate::ai::llms::LLMPreferences::as_ref(ctx)
            .get_active_base_model_for_team_uid(team_uid, ctx, Some(terminal_view_id))
            .id
            .clone()
            .into();
        let startup_retry = StartupRetryState::new(startup_max_attempts(&source));
        let startup_config = StartupConfig {
            scrollback: scrollback.clone(),
            window_size,
            init_block_id: init_block_id.clone(),
            input_replica_id,
            universal_developer_input_context: universal_developer_input_context.clone(),
            lifetime,
            selected_model_id,
            share_with_team_uid: team_uid,
        };

        let mut network = Network {
            event_no: EventNumber::new(),
            selection_event_no: EventNumber::new(),
            model: model.clone(),
            ws_proxy_tx,
            ws_proxy_rx,
            selection_throttled_tx,
            num_bytes_shared: num_bytes_scrollback,
            max_session_size,
            pty_bytes_batch_status: PtyBytesBatchStatus::NotBatching {
                last_sent_at: Instant::now(),
            },
            cached_latest_state: CachedLatestState {
                prompt: active_prompt.clone(),
                selection: selection.clone(),
                universal_developer_input_context: Some(universal_developer_input_context.clone()),
            },
            stage: Stage::BeforeStarted { startup_retry },
            connection_generation: 0,
            session_id: None,
            reconnect_token: None,
            sharer_id: None,
            startup_config: Some(startup_config),
            source,
            unacked_terminal_events: HashMap::new(),
            last_confirmed_event_no: None,
            no_progress_reconnects: 0,
            next_buffer_seq_no: (init_block_id.clone(), InputOperationSeqNo::zero()),
            pending_input_updates: Vec::new(),
        };

        // We should validate the scrollback is under the limit before creating the Network, but check here just to be safe.
        if num_bytes_scrollback > network.max_session_size {
            sharer_warn!(
                network,
                "Session sharing scrollback exceeds max session size; failing startup"
            );
            ctx.emit(NetworkEvent::FailedToCreateSharedSession {
                reason: FailedToInitializeSessionReason::ScrollbackTooLarge {},
                cause: None,
            });
        } else {
            network.start_ordered_terminal_events_listener(ordered_events_rx, ctx);
            network.start_create_session_attempt(ctx);
        }
        ctx.spawn_stream_local(
            selection_throttled_rx,
            |network, selection, _ctx| {
                let event_no = network.selection_event_no.advance();
                network.send_message_to_server(UpstreamMessage::UpdateSelection(SelectionUpdate {
                    selection,
                    event_no: event_no.into(),
                }));
            },
            |_, _| {},
        );
        network
    }

    /// Close the websocket to the session-sharing-server.
    fn close(&mut self) {
        self.abort_startup_handles();
        self.connection_generation += 1;
        if let Stage::Reconnecting { abort_handle, .. } = &self.stage {
            abort_handle.abort();
        }
        // Closing this channel will close the websocket.
        self.ws_proxy_tx.close();
    }

    /// Close the websocket to the session-sharing-server,
    /// and set the stage to Finished to ensure we don't try to reconnect.
    fn close_without_reconnection(&mut self) {
        self.close();
        self.stage = Stage::Finished;
    }

    pub fn max_session_size(&self) -> Byte {
        self.max_session_size
    }

    fn log_context(&self) -> (Option<SessionId>, Option<&str>) {
        (self.session_id, self.source.orchestrator_task_id())
    }

    fn stage_label(&self) -> &'static str {
        match self.stage {
            Stage::BeforeStarted { .. } => "before_started",
            Stage::StartedSuccessfully { .. } => "started_successfully",
            Stage::Reconnecting { .. } => "reconnecting",
            Stage::Finished => "finished",
        }
    }

    /// All attempts to end a shared session must go through this API!
    /// This is important to guarantee that we correctly close the socket and
    /// notify viewers with the session ended reason.
    pub fn end_session(&mut self, reason: SessionEndedReason) {
        sharer_info!(self, "Ending shared session: reason={reason:?}");
        let message = UpstreamMessage::EndSession { reason };
        self.send_message_to_server(message);
        self.close_without_reconnection();
    }

    pub fn send_active_prompt_update_if_changed(&mut self, active_prompt: ActivePrompt) {
        if active_prompt == self.cached_latest_state.prompt {
            return;
        }

        self.send_active_prompt_update(active_prompt);
    }

    fn send_active_prompt_update(&mut self, active_prompt: ActivePrompt) {
        let message = UpstreamMessage::UpdateActivePrompt(ActivePromptUpdate {
            active_prompt: active_prompt.clone(),
            last_event_no: self.event_no.into(),
        });
        self.send_message_to_server(message);
        self.cached_latest_state.prompt = active_prompt;
    }

    /// Send the presence selection to the server if it changed, with a throttle period.
    pub fn send_presence_selection_if_changed(&mut self, selection: Selection) {
        if selection == self.cached_latest_state.selection {
            return;
        }

        self.send_presence_selection(selection);
    }

    /// Send the presence selection to the server, with a throttle period.
    fn send_presence_selection(&mut self, selection: Selection) {
        self.cached_latest_state.selection = selection.clone();
        if let Err(e) = self.selection_throttled_tx.try_send(selection) {
            sharer_warn!(
                self,
                "Failed to send message over selection_throttled_tx channel in sharer network: {e}"
            );
        }
    }

    pub fn send_role_update(&mut self, participant_id: ParticipantId, role: Role) {
        let message = UpstreamMessage::UpdateRole {
            participant_id,
            role,
        };
        self.send_message_to_server(message);
    }

    pub fn send_user_role_update(&mut self, user_uid: UserUid, role: Role) {
        let message = UpstreamMessage::UpdateUserRole {
            user_uid: user_uid.as_string(),
            role,
        };
        self.send_message_to_server(message);
    }

    pub fn send_pending_user_role_update(&mut self, email: String, role: Role) {
        let message = UpstreamMessage::UpdatePendingUserRole { email, role };
        self.send_message_to_server(message);
    }

    pub fn send_add_guests(&mut self, emails: Vec<String>, role: Role) {
        let message = UpstreamMessage::AddGuests { emails, role };
        self.send_message_to_server(message);
    }

    pub fn send_remove_guest(&mut self, user_uid: UserUid) {
        let message = UpstreamMessage::RemoveGuest {
            user_uid: user_uid.as_string(),
        };
        self.send_message_to_server(message);
    }

    pub fn send_remove_pending_guest(&mut self, email: String) {
        let message = UpstreamMessage::RemovePendingGuest { email };
        self.send_message_to_server(message);
    }

    pub fn send_make_all_participants_readers(&mut self, reason: RoleUpdateReason) {
        let message = UpstreamMessage::UpdateAllRolesToReader { reason };
        self.send_message_to_server(message);
    }

    pub fn send_role_request_response(
        &mut self,
        participant_id: ParticipantId,
        request_id: RoleRequestId,
        response: RoleRequestResponse,
    ) {
        let message = UpstreamMessage::RespondToRoleRequest {
            participant_id,
            request_id,
            response,
        };
        self.send_message_to_server(message);
    }

    pub fn send_input_update<'a>(
        &mut self,
        block_id: &BlockId,
        operations: impl Iterator<Item = &'a CrdtOperation>,
    ) {
        let Some(sharer_id) = self.sharer_id.clone() else {
            return;
        };

        // Set the right block ID. The block IDs that we call this function
        // with are monotonically increasing.
        if block_id != &self.next_buffer_seq_no.0 {
            self.next_buffer_seq_no = (block_id.clone(), InputOperationSeqNo::zero());
            // Clear buffered ops for the old block since they're now stale.
            self.pending_input_updates.clear();
        }

        let operations = operations
            .map(|o| serde_json::to_vec(o).map(session_sharing_protocol::common::CrdtOperation))
            .collect();

        let ops = match operations {
            Ok(operations) => operations,
            Err(e) => {
                sharer_warn!(
                    self,
                    "Failed to serialize CRDT operations to send to server: {e}"
                );
                return;
            }
        };

        let id = InputOperationId {
            participant_id: sharer_id,
            buffer_id: block_id.to_owned().into(),
            op_no: self.next_buffer_seq_no.1,
        };
        self.next_buffer_seq_no.1.advance();

        let update = InputUpdate { id, ops };
        if matches!(self.stage, Stage::StartedSuccessfully { .. }) {
            if let Err(e) = self
                .ws_proxy_tx
                .try_send(UpstreamMessage::UpdateInput(update))
            {
                sharer_warn!(
                    self,
                    "Failed to send input update over ws_proxy channel: {e}"
                );
            }
        } else {
            // Not connected; buffer the update to be flushed on reconnect.
            self.pending_input_updates.push(update);
        }
    }

    pub fn send_command_execution_rejection(
        &mut self,
        id: CommandExecutionRequestId,
        participant_id: ParticipantId,
        reason: CommandExecutionFailureReason,
    ) {
        let message = UpstreamMessage::RejectCommandExecutionRequest {
            id,
            participant_id,
            reason,
        };
        self.send_message_to_server(message);
    }

    pub fn send_write_to_pty_rejection(
        &mut self,
        id: WriteToPtyRequestId,
        reason: WriteToPtyFailureReason,
    ) {
        let message = UpstreamMessage::RejectWriteToPtyRequest { id, reason };
        self.send_message_to_server(message);
    }

    pub fn send_agent_prompt_rejection(
        &mut self,
        id: AgentPromptRequestId,
        participant_id: ParticipantId,
        reason: AgentPromptFailureReason,
    ) {
        let message = UpstreamMessage::RejectAgentPromptRequest {
            id,
            participant_id,
            reason,
        };
        self.send_message_to_server(message);
    }

    pub fn send_control_action_rejection(
        &mut self,
        participant_id: ParticipantId,
        request_id: ControlActionRequestId,
        reason: ControlActionFailureReason,
    ) {
        let message = UpstreamMessage::RejectControlActionRequest {
            participant_id,
            request_id,
            reason,
        };
        self.send_message_to_server(message);
    }

    pub fn send_link_permission_update(&mut self, role: Option<Role>) {
        let message = UpstreamMessage::UpdateLinkAccessLevel { role };
        self.send_message_to_server(message);
    }

    pub fn send_team_permission_update(&mut self, role: Option<Role>, team_uid: String) {
        let message = UpstreamMessage::UpdateTeamAccessLevel { team_uid, role };
        self.send_message_to_server(message);
    }

    pub fn send_universal_developer_input_context_update(
        &mut self,
        update: UniversalDeveloperInputContextUpdate,
    ) {
        // Skip update if nothing would change
        if let Some(ref cached) = self.cached_latest_state.universal_developer_input_context
            && !update.changes_cached_context(cached)
        {
            return;
        }

        sharer_info!(
            self,
            "sending universal developer input context update: {update:?}"
        );
        self.apply_context_update_to_cache(update.clone());
        self.send_message_to_server(UpstreamMessage::UpdateUniversalDeveloperInputContext(
            update,
        ));
    }

    /// Merges an update into the cached context.
    fn apply_context_update_to_cache(&mut self, update: UniversalDeveloperInputContextUpdate) {
        let current = self
            .cached_latest_state
            .universal_developer_input_context
            .take()
            .unwrap_or_default();

        self.cached_latest_state.universal_developer_input_context =
            Some(update.merge_into(current));
    }

    #[cfg(not(feature = "integration_tests"))]
    fn start_create_session_attempt(&mut self, ctx: &mut ModelContext<Self>) {
        if !matches!(self.stage, Stage::BeforeStarted { .. }) {
            return;
        }
        let Some(config) = self.startup_config.clone() else {
            sharer_error!(self, "Cannot create shared session without startup config");
            return;
        };

        self.abort_startup_handles();
        self.close_startup_transport();

        let (ws_proxy_tx, ws_proxy_rx) = async_channel::unbounded();
        self.ws_proxy_tx = ws_proxy_tx;
        self.ws_proxy_rx = ws_proxy_rx.clone();
        let (attempt, max_attempts, elapsed) = match &mut self.stage {
            Stage::BeforeStarted { startup_retry } => {
                startup_retry.current_attempt += 1;
                startup_retry.initialization_sent = false;
                (
                    startup_retry.current_attempt,
                    startup_retry.max_attempts,
                    startup_retry.started_at.elapsed(),
                )
            }
            Stage::StartedSuccessfully { .. } | Stage::Reconnecting { .. } | Stage::Finished => {
                return;
            }
        };

        if max_attempts > 1 {
            let remaining = AMBIENT_SESSION_STARTUP_TIMEOUT.saturating_sub(elapsed);
            if remaining.is_zero() {
                self.handle_startup_failure(StartupFailure::Timeout, ctx);
                return;
            }
            self.schedule_startup_timeout(
                attempt,
                remaining.min(CREATE_SESSION_ATTEMPT_TIMEOUT),
                ctx,
            );
        }

        let elapsed_ms = elapsed.as_millis();
        sharer_info!(
            self,
            "Starting shared session creation; phase=connecting attempt={attempt} max_attempts={max_attempts} elapsed_ms={elapsed_ms}"
        );
        #[cfg(not(test))]
        let auth_client = ServerApiProvider::as_ref(ctx).get_auth_client();
        #[cfg(not(test))]
        let anonymous_id = AuthStateProvider::as_ref(ctx).get().anonymous_id();
        #[cfg(test)]
        let create_endpoint = config.endpoint.clone();
        let connect_handle = ctx.spawn(
            async move {
                #[cfg(not(test))]
                let Some(create_endpoint) = connect_endpoint("/sessions/create".to_owned()) else {
                    anyhow::bail!("This channel does not support session-sharing.");
                };
                #[cfg(not(test))]
                let user_id = UserID {
                    anonymous_id,
                    access_token: auth_client
                        .get_or_refresh_access_token()
                        .await
                        .ok()
                        .and_then(|token| token.bearer_token()),
                };
                #[cfg(test)]
                let user_id = UserID::default();
                log::info!("Connecting to session sharing server");
                let socket = WebSocket::connect(&create_endpoint, None::<&str>).await?;
                log::info!("Connected to session sharing server; preparing initialization");
                anyhow::Ok((socket.split().await, user_id))
            },
            move |network, conn, ctx| match conn {
                Ok(((sink, stream), user_id)) => {
                    if !network.is_active_startup_attempt_callback(attempt) {
                        return;
                    }
                    if matches!(
                        &network.stage,
                        Stage::BeforeStarted { startup_retry }
                            if startup_retry.max_attempts > 1
                                && startup_retry.started_at.elapsed() >= AMBIENT_SESSION_STARTUP_TIMEOUT
                    ) {
                        network.handle_startup_failure(StartupFailure::Timeout, ctx);
                        return;
                    }
                    network.clear_startup_transport_handle(attempt);
                    // We don't use the `send_message_to_server` API here
                    // because we don't want to buffer this message.
                    let universal_developer_input_context = network
                        .cached_latest_state
                        .universal_developer_input_context
                        .clone()
                        .unwrap_or_else(|| config.universal_developer_input_context.clone());

                    let message = UpstreamMessage::Initialize(InitPayload {
                        scrollback: config.scrollback,
                        active_prompt: network.cached_latest_state.prompt.clone(),
                        window_size: config.window_size,
                        user_id,
                        selection: network.cached_latest_state.selection.clone(),
                        init_block_id: config.init_block_id.into(),
                        input_replica_id: config.input_replica_id.into(),
                        #[cfg(not(test))]
                        telemetry_context: Some(TelemetryContext(telemetry_context().as_value())),
                        #[cfg(test)]
                        telemetry_context: None,
                        universal_developer_input_context: Some(UniversalDeveloperInputContext {
                            selected_model: Some(SelectedAgentModel::new(config.selected_model_id)),
                            ..universal_developer_input_context
                        }),
                        lifetime: config.lifetime,
                        source_type: network.source.source_type.clone(),
                        source_task_id: network.source.source_task_id.clone(),
                        feature_support: FeatureSupport {
                            supports_agent_view: FeatureFlag::AgentView.is_enabled(),
                            supports_full_role: true,
                            supports_full_role_for_real: true,
                        },
                        share_with_team_uid: config.share_with_team_uid.map(String::from),
                    });
                    if let Err(e) = network.ws_proxy_tx.try_send(message) {
                        sharer_error!(network, "Sharer failed to send initialization message: {e}");
                        network.handle_startup_failure(StartupFailure::InitializeSend, ctx);
                        return;
                    }
                    if let Stage::BeforeStarted { startup_retry } = &mut network.stage {
                        startup_retry.initialization_sent = true;
                        if startup_retry.max_attempts > 1 {
                            let remaining = AMBIENT_SESSION_STARTUP_TIMEOUT
                                .saturating_sub(startup_retry.started_at.elapsed());
                            network.schedule_startup_timeout(attempt, remaining, ctx);
                        }
                    }
                    sharer_info!(network, "Queued session sharing initialization; phase=initializing attempt={attempt}");
                    network.on_websocket_connected(
                        Some(attempt),
                        ws_proxy_rx.clone(),
                        sink,
                        stream,
                        ctx,
                    );
                }
                Err(e) => {
                    if !network.is_active_startup_attempt_callback(attempt) {
                        return;
                    }
                    network.clear_startup_transport_handle(attempt);
                    let cause = Arc::new(e.context("Failed to create shared session"));
                    network.handle_startup_failure_with_cause(
                        StartupFailure::Transport,
                        Some(cause),
                        ctx,
                    );
                }
            },
        );
        if let Stage::BeforeStarted { startup_retry } = &mut self.stage {
            startup_retry.transport_abort_handle = Some(connect_handle.abort_handle());
        }
    }

    #[cfg(not(feature = "integration_tests"))]
    fn schedule_startup_timeout(
        &mut self,
        attempt: usize,
        timeout: Duration,
        ctx: &mut ModelContext<Self>,
    ) {
        if let Stage::BeforeStarted { startup_retry } = &mut self.stage
            && let Some(handle) = startup_retry.timeout_abort_handle.take()
        {
            handle.abort();
        }
        let handle = ctx.spawn(
            async move { Timer::after(timeout).await },
            move |network, _, ctx| network.handle_startup_attempt_timeout(attempt, ctx),
        );
        if let Stage::BeforeStarted { startup_retry } = &mut self.stage {
            startup_retry.timeout_abort_handle = Some(handle.abort_handle());
        }
    }

    #[cfg(not(feature = "integration_tests"))]
    fn handle_startup_attempt_timeout(&mut self, attempt: usize, ctx: &mut ModelContext<Self>) {
        if !self.is_active_startup_attempt_callback(attempt) {
            return;
        }
        self.handle_startup_failure(StartupFailure::Timeout, ctx);
    }
    /// Returns true only while `attempt` is still the active startup attempt.
    ///
    /// Use this for one-shot startup callbacks that are only valid while the session is
    /// still starting, such as the create-connection result, attempt timeout, or
    /// transport-handle cleanup. After `SessionInitialized` advances the stage, this
    /// intentionally returns false even for the attempt that successfully created the
    /// session.
    fn is_active_startup_attempt_callback(&self, attempt: usize) -> bool {
        matches!(
            &self.stage,
            Stage::BeforeStarted { startup_retry }
                if startup_retry.current_attempt == attempt
        )
    }

    /// Returns true when callbacks owned by a startup-created websocket should be ignored.
    ///
    /// Use this for long-lived websocket callbacks created by a startup attempt: receive
    /// message/error handling, websocket close handling, and the send task completion
    /// callback. The accepted startup websocket continues to be the live session
    /// websocket after `SessionInitialized`, so this helper also checks the winning
    /// `startup_attempt` stored in `Stage::StartedSuccessfully`.
    ///
    /// Do not use this for one-shot startup callbacks that should only run before the
    /// session starts; use `is_active_startup_attempt_callback` for those.
    fn should_ignore_startup_attempt_websocket_callback(&self, attempt: usize) -> bool {
        match &self.stage {
            Stage::BeforeStarted { startup_retry } => startup_retry.current_attempt != attempt,
            Stage::StartedSuccessfully { startup_attempt } => *startup_attempt != Some(attempt),
            Stage::Reconnecting { .. } | Stage::Finished => true,
        }
    }

    fn should_ignore_websocket_callback(
        &self,
        generation: usize,
        startup_attempt: Option<usize>,
    ) -> bool {
        self.connection_generation != generation
            || matches!(self.stage, Stage::Finished)
            || startup_attempt.is_some_and(|attempt| {
                self.should_ignore_startup_attempt_websocket_callback(attempt)
            })
    }

    fn should_retry_startup_failure(&self, failure: &StartupFailure) -> bool {
        failure.is_retryable()
            && matches!(
                &self.stage,
                Stage::BeforeStarted { startup_retry }
                    if startup_retry.current_attempt < startup_retry.max_attempts
                        && startup_retry.started_at.elapsed() < AMBIENT_SESSION_STARTUP_TIMEOUT
                        // Once Initialize is queued, a lost acknowledgment doesn't prove creation failed.
                        && (!startup_retry.initialization_sent
                            || matches!(failure, StartupFailure::ServerRejected(_)))
            )
    }

    fn abort_startup_handles(&mut self) {
        if let Stage::BeforeStarted { startup_retry } = &mut self.stage {
            if let Some(handle) = startup_retry.timeout_abort_handle.take() {
                handle.abort();
            }
            if let Some(handle) = startup_retry.transport_abort_handle.take() {
                handle.abort();
            }
        }
    }

    #[cfg_attr(any(test, feature = "integration_tests"), allow(dead_code))]
    fn clear_startup_transport_handle(&mut self, attempt: usize) {
        if !self.is_active_startup_attempt_callback(attempt) {
            return;
        }
        if let Stage::BeforeStarted { startup_retry } = &mut self.stage {
            startup_retry.transport_abort_handle.take();
        }
    }

    fn close_startup_transport(&mut self) {
        self.connection_generation += 1;
        self.ws_proxy_tx.close();
    }

    fn handle_startup_failure(&mut self, failure: StartupFailure, ctx: &mut ModelContext<Self>) {
        self.handle_startup_failure_with_cause(failure, None, ctx);
    }

    fn handle_startup_failure_with_cause(
        &mut self,
        failure: StartupFailure,
        cause: Option<Arc<anyhow::Error>>,
        ctx: &mut ModelContext<Self>,
    ) {
        let Stage::BeforeStarted { startup_retry } = &self.stage else {
            return;
        };

        let attempt = startup_retry.current_attempt;
        let max_attempts = startup_retry.max_attempts;
        let elapsed_ms = startup_retry.started_at.elapsed().as_millis();
        let phase = if startup_retry.initialization_sent {
            "initializing"
        } else {
            "connecting"
        };
        let reason = failure.diagnostic_label();
        if self.should_retry_startup_failure(&failure) {
            if let Some(cause) = cause.as_ref() {
                sharer_warn!(
                    self,
                    "Shared session creation attempt failed, will retry; attempt={attempt} max_attempts={max_attempts} phase={phase} elapsed_ms={elapsed_ms} reason={reason} cause={cause:#}"
                );
            } else {
                sharer_warn!(
                    self,
                    "Shared session creation attempt failed, will retry; attempt={attempt} max_attempts={max_attempts} phase={phase} elapsed_ms={elapsed_ms} reason={reason}"
                );
            }
            self.abort_startup_handles();
            self.close_startup_transport();

            #[cfg(not(feature = "integration_tests"))]
            self.start_create_session_attempt(ctx);
            return;
        }

        if let Some(cause) = cause.as_ref() {
            sharer_warn!(
                self,
                "Shared session creation failed, retries exhausted; attempt={attempt} max_attempts={max_attempts} phase={phase} elapsed_ms={elapsed_ms} reason={reason} cause={cause:#}"
            );
        } else {
            sharer_warn!(
                self,
                "Shared session creation failed, retries exhausted; attempt={attempt} max_attempts={max_attempts} phase={phase} elapsed_ms={elapsed_ms} reason={reason}"
            );
        }
        self.abort_startup_handles();
        self.stage = Stage::Finished;
        self.close_startup_transport();
        self.startup_config = None;

        #[cfg(not(any(test, feature = "integration_tests")))]
        if let Some(cause) = cause.as_ref() {
            report_error!(&**cause);
        }

        let cause = if matches!(failure, StartupFailure::Timeout) {
            Some(Arc::new(anyhow::Error::new(SessionSharingStartupTimeout)))
        } else {
            cause
        };
        ctx.emit(NetworkEvent::FailedToCreateSharedSession {
            reason: failure.failed_reason(),
            cause,
        });
    }

    /// Initiates attempts to reconnect to the server, with retries.
    /// Successfully connecting to the server here does not mean we reconnected to the session, since the server could reply with an error.
    /// We must wait for DownstreamMessage::SessionReconnected to confirm successful reconnection to the session and update the stage.
    /// We also will not initiate an attempt if the session has been explicitly ended or is already attempting to reconnect.
    pub fn reconnect_websocket(&mut self, ctx: &mut ModelContext<Self>) {
        if matches!(self.stage, Stage::Finished | Stage::Reconnecting { .. }) {
            return;
        }
        if !self.has_unconfirmed_terminal_events() {
            self.no_progress_reconnects = 0;
        }
        if self.no_progress_reconnects >= MAX_NO_PROGRESS_RECONNECTS {
            sharer_warn!(
                self,
                "Ending shared session before reconnecting again without ordered event progress; reconnects={}",
                self.no_progress_reconnects
            );
            self.close_without_reconnection();
            ctx.emit(NetworkEvent::ReconnectLimitReached {
                reason: RECONNECT_LIMIT_REACHED_MESSAGE,
            });
            return;
        }

        let (Some(session_id), Some(reconnect_token)) =
            (self.session_id, self.reconnect_token.clone())
        else {
            sharer_error!(
                self,
                "Cannot reconnect to session as sharer without session_id, and reconnect_token"
            );
            return;
        };
        let Some(reconnect_endpoint) = connect_endpoint(format!("/sessions/{session_id}/resume"))
        else {
            sharer_error!(self, "This channel does not support session-sharing.");
            return;
        };

        let auth_client = ServerApiProvider::as_ref(ctx).get_auth_client();
        let auth_state = AuthStateProvider::as_ref(ctx).get().clone();
        let spawner = ctx.spawner();
        self.start_reconnect_task(
            move || {
                log::info!(
                    "Attempting to reconnect shared session as sharer; session_id={session_id:?}"
                );
                let reconnect_endpoint = reconnect_endpoint.clone();
                let auth_state = auth_state.clone();
                let auth_client = auth_client.clone();
                let reconnect_token = reconnect_token.clone();
                let spawner = spawner.clone();
                async move {
                    let socket = WebSocket::connect(&reconnect_endpoint, None::<&str>).await?;
                    let user_id = UserID {
                        anonymous_id: auth_state.anonymous_id(),
                        access_token: auth_client
                            .get_or_refresh_access_token()
                            .await
                            .ok()
                            .and_then(|token| token.bearer_token()),
                    };
                    let payload = spawner
                        .spawn(move |network, _| {
                            let latest_block_id =
                                network.model.lock().block_list().active_block_id().clone();
                            ReconnectPayload {
                                session_secret: Default::default(),
                                reconnect_token,
                                user_id,
                                latest_block_id: latest_block_id.into(),
                                selection: network.cached_latest_state.selection.clone(),
                                feature_support: FeatureSupport {
                                    supports_agent_view: FeatureFlag::AgentView.is_enabled(),
                                    supports_full_role: true,
                                    supports_full_role_for_real: true,
                                },
                            }
                        })
                        .await?;
                    let (sink, stream) = socket.split().await;
                    confirm_reconnection(sink, stream, payload).await
                }
            },
            RECONNECT_RETRY_STRATEGY,
            RECONNECT_ATTEMPT_TIMEOUT,
            RECONNECT_CYCLE_TIMEOUT,
            ctx,
        );
    }

    fn start_reconnect_task<F, Fut, S, T>(
        &mut self,
        attempt: F,
        retry_strategy: RetryOption,
        attempt_timeout: Duration,
        cycle_timeout: Duration,
        ctx: &mut ModelContext<Self>,
    ) where
        F: FnMut() -> Fut + SpawnableOutput + 'static,
        Fut: Future<Output = anyhow::Result<ConfirmedReconnection<S, T>>> + Spawnable,
        S: Sink,
        T: Stream,
    {
        self.close();
        let generation = self.connection_generation;
        let abort_handle = ctx
            .spawn(
                retry_reconnection(attempt, retry_strategy, attempt_timeout, cycle_timeout),
                move |network, result, ctx| {
                    if network.connection_generation != generation
                        || !matches!(network.stage, Stage::Reconnecting { .. })
                    {
                        return;
                    }
                    match result {
                        Ok(connection) => {
                            let (ws_proxy_tx, ws_proxy_rx) = async_channel::unbounded();
                            network.ws_proxy_tx = ws_proxy_tx;
                            network.ws_proxy_rx = ws_proxy_rx.clone();
                            let buffered_progress = connection
                                .buffered_messages
                                .iter()
                                .filter_map(Self::processed_event_ack)
                                .max();
                            network.process_websocket_message_with_confirmed_progress(
                                connection.confirmation,
                                buffered_progress,
                                ctx,
                            );
                            if !matches!(network.stage, Stage::StartedSuccessfully { .. }) {
                                return;
                            }
                            for message in connection.buffered_messages {
                                network.process_websocket_message(message, ctx);
                            }
                            network.on_websocket_connected(
                                None,
                                ws_proxy_rx,
                                connection.sink,
                                connection.stream,
                                ctx,
                            );
                        }
                        Err(e) => {
                            sharer_warn!(
                                network,
                                "Failed to reconnect to shared session, and retries exhausted: {e}"
                            );
                            network.close_without_reconnection();
                            ctx.emit(NetworkEvent::FailedToReconnect);
                        }
                    }
                },
            )
            .abort_handle();
        ctx.emit(NetworkEvent::Reconnecting);
        self.stage = Stage::Reconnecting { abort_handle };
    }

    /// Prepare to send and receive messages over the websocket.
    /// ws_proxy_rx is an intermediate channel we use to buffer messages that we'll eventually send to the server through the sink.
    /// The stream is for receiving messages from the server.
    fn on_websocket_connected(
        &mut self,
        startup_attempt: Option<usize>,
        ws_proxy_rx: async_channel::Receiver<UpstreamMessage>,
        mut sink: impl Sink,
        stream: impl Stream,
        ctx: &mut ModelContext<Self>,
    ) {
        self.connection_generation += 1;
        let generation = self.connection_generation;
        let startup_send_failure_pending = Arc::new(AtomicBool::new(false));
        let receive_startup_send_failure_pending = startup_send_failure_pending.clone();
        let close_startup_send_failure_pending = startup_send_failure_pending.clone();
        let max_websocket_message_bytes = SERVER_MAX_WEBSOCKET_MESSAGE_BYTES;
        #[cfg(test)]
        let max_websocket_message_bytes = self
            .test_max_websocket_message_bytes
            .unwrap_or(max_websocket_message_bytes);
        // Handle any messages we receive over the websocket.
        ctx.spawn_stream_local(
            stream,
            move |network, message, ctx| match message {
                Ok(message) => {
                    if receive_startup_send_failure_pending.load(Ordering::Acquire) {
                        return;
                    }
                    if network.should_ignore_websocket_callback(generation, startup_attempt) {
                        return;
                    }
                    network.process_websocket_message(message, ctx);
                }
                Err(e) => {
                    if receive_startup_send_failure_pending.load(Ordering::Acquire) {
                        return;
                    }
                    if network.should_ignore_websocket_callback(generation, startup_attempt) {
                        return;
                    }
                    sharer_error!(
                        network,
                        "Got error from shared session sharer websocket: {e}"
                    );
                    if startup_attempt.is_some()
                        && matches!(network.stage, Stage::BeforeStarted { .. })
                    {
                        network.handle_startup_failure(StartupFailure::WebsocketError, ctx);
                    } else if matches!(network.stage, Stage::StartedSuccessfully { .. }) {
                        network.reconnect_websocket(ctx);
                    }
                }
            },
            move |network, ctx| {
                if close_startup_send_failure_pending.load(Ordering::Acquire) {
                    return;
                }
                if network.should_ignore_websocket_callback(generation, startup_attempt) {
                    return;
                };
                let stage = network.stage_label();
                sharer_info!(
                    network,
                    "Session sharing server closed websocket to sharer; stage={stage}"
                );
                // Close our current websocket proxy, because we may try to reconnect and that will create a new websocket proxy.
                // This must be done before trying to reconnect.
                network.close();
                // The connection may have timed out or the server restarted.
                // We don't emit this event if we haven't started successfully to avoid an infinite retry loop.
                if matches!(network.stage, Stage::StartedSuccessfully { .. }) {
                    sharer_info!(network, "Sharer reconnecting: websocket closed by server");
                    network.reconnect_websocket(ctx);
                } else if matches!(network.stage, Stage::BeforeStarted { .. }) {
                    // If the websocket is closed while we were waiting for it to start, emit an error.
                    // This is unexpected; we expect to get [`DownstreamMessage::FailedToInitializeSession`]
                    // to get a possibly-more explicit reason.
                    network
                        .handle_startup_failure(StartupFailure::WebsocketClosedBeforeStarted, ctx);
                }
            },
        );

        // Spawn a task to send messages back up the websocket to the server.
        ctx.spawn(
            async move {
                let mut startup_failure = None;
                let mut ws_proxy_rx = pin!(ws_proxy_rx);
                while let Some(message) = ws_proxy_rx.next().await {
                    let is_startup_initialize = matches!(message, UpstreamMessage::Initialize(_));
                    let serialized = message.to_json();
                    match serialized {
                        Ok(serialized) => {
                            if serialized.len() > max_websocket_message_bytes {
                                if is_startup_initialize {
                                    log::warn!(
                                        "Shared session initialization exceeds websocket message limit; bytes={} limit={}",
                                        serialized.len(),
                                        max_websocket_message_bytes,
                                    );
                                    startup_send_failure_pending.store(true, Ordering::Release);
                                    startup_failure = Some(StartupFailure::InitializeTooLarge);
                                    break;
                                }
                                log::warn!(
                                    "Skipping oversized message to shared session server; bytes={} limit={}",
                                    serialized.len(),
                                    max_websocket_message_bytes,
                                );
                                continue;
                            }
                            if let Err(e) = sink.send(Message::new(serialized)).await {
                                // Errors are not typically retryable after startup. For a case like no
                                // network connection, sink.send will succeed and the message will
                                // actually be sent when connection is restored.
                                log::warn!("Failed to send message over shared session websocket as sharer: {e}. Terminating connection.");
                                startup_failure = is_startup_initialize
                                    .then_some(StartupFailure::InitializeSend);
                                if startup_failure.is_some() {
                                    startup_send_failure_pending.store(true, Ordering::Release);
                                }
                                break;
                            }
                        }
                        Err(e) => {
                            log::warn!("Failed to serialize message to send over shared session websocket as sharer: {e}");
                            if is_startup_initialize {
                                startup_send_failure_pending.store(true, Ordering::Release);
                                startup_failure = Some(StartupFailure::InitializeSend);
                                break;
                            }
                        }
                    }
                }
                log::info!("Closing websocket to session sharing server as sharer");
                if let Err(e) = sink.close().await {
                    report_error!(anyhow::Error::new(e)
                        .context("Failed to close session sharing websocket as sharer"));
                }
                startup_failure
            },
            move |network, startup_failure, ctx| {
                let Some(startup_failure) = startup_failure else {
                    return;
                };
                if network.should_ignore_websocket_callback(generation, startup_attempt) {
                    return;
                }
                if startup_attempt.is_some() && matches!(network.stage, Stage::BeforeStarted { .. })
                {
                    network.handle_startup_failure(startup_failure, ctx);
                }
            },
        );
    }

    fn process_websocket_message(&mut self, message: Message, ctx: &mut ModelContext<Self>) {
        self.process_websocket_message_with_confirmed_progress(message, None, ctx);
    }

    fn process_websocket_message_with_confirmed_progress(
        &mut self,
        message: Message,
        additional_confirmed_event_no: Option<usize>,
        ctx: &mut ModelContext<Self>,
    ) {
        // Ignore non-text frames (e.g. ping frames sent by the server).
        let Some(text) = message.text() else {
            return;
        };
        let Some(downstream_message) = DownstreamMessage::from_json(text).ok() else {
            sharer_warn!(
                self,
                "Received unexpected message from shared session websocket as sharer"
            );
            return;
        };
        match downstream_message {
            DownstreamMessage::SessionInitialized {
                session_id,
                reconnect_token,
                sharer_id,
                sharer_firebase_uid,
                ..
            } => {
                let Stage::BeforeStarted { startup_retry } = &self.stage else {
                    sharer_warn!(
                        self,
                        "Received unexpected SessionInitialized message when we weren't in BeforeStarted stage"
                    );
                    return;
                };
                let attempt = startup_retry.current_attempt;
                let max_attempts = startup_retry.max_attempts;
                if max_attempts > 1
                    && startup_retry.started_at.elapsed() >= AMBIENT_SESSION_STARTUP_TIMEOUT
                {
                    self.handle_startup_failure(StartupFailure::Timeout, ctx);
                    return;
                }
                self.session_id = Some(session_id);
                self.reconnect_token = Some(reconnect_token);
                self.sharer_id = Some(sharer_id.clone());
                sharer_info!(
                    self,
                    "Successfully created shared session; attempt={attempt} max_attempts={max_attempts}"
                );
                self.abort_startup_handles();
                self.startup_config = None;

                self.stage = Stage::StartedSuccessfully {
                    startup_attempt: Some(attempt),
                };

                // Flush all events starting from the very first event 0, since events were buffered before the session was initialized.
                self.flush_terminal_events_to_server(0);
                // Non terminal events where we only care about the latest value were dropped before we were connected.
                self.send_latest_state_to_server();

                ctx.emit(NetworkEvent::SharedSessionCreatedSuccessfully {
                    session_id,
                    sharer_id,
                    sharer_firebase_uid: UserUid::new(sharer_firebase_uid.as_str()),
                });
            }
            DownstreamMessage::FailedToInitializeSession { reason } => {
                sharer_warn!(self, "Failed to initialize session: {reason:?}");
                self.handle_startup_failure(StartupFailure::ServerRejected(reason), ctx);
            }
            DownstreamMessage::SessionReconnected {
                last_received_event_no,
                participant_list,
            } => {
                if !matches!(self.stage, Stage::Reconnecting { .. }) {
                    sharer_warn!(
                        self,
                        "Received unexpected SessionReconnected message when we weren't reconnecting"
                    );
                    return;
                }
                let confirmed_event_no = last_received_event_no.max(additional_confirmed_event_no);
                let made_progress = self.record_confirmed_event_progress(confirmed_event_no);
                if made_progress || !self.has_unconfirmed_terminal_events() {
                    self.no_progress_reconnects = 0;
                } else {
                    self.no_progress_reconnects += 1;
                }
                sharer_info!(
                    self,
                    "Successfully reconnected to shared session server as sharer."
                );
                if let Stage::Reconnecting { abort_handle } = &self.stage {
                    abort_handle.abort();
                }
                self.stage = Stage::StartedSuccessfully {
                    startup_attempt: None,
                };

                let start_event_no = confirmed_event_no
                    .map_or(0, |last_received_event_no| last_received_event_no + 1);
                self.flush_terminal_events_to_server(start_event_no);
                self.flush_pending_input_updates_to_server();
                // Non terminal events where we only care about the latest value were dropped while disconnected.
                self.send_latest_state_to_server();
                ctx.emit(NetworkEvent::ReconnectedSuccessfully);
                ctx.emit(NetworkEvent::ParticipantListUpdated(Box::new(
                    participant_list,
                )));
            }
            DownstreamMessage::FailedToReconnect { reason } => {
                sharer_warn!(
                    self,
                    "Session sharing server rejected sharer reconnect request: reason={reason:?}"
                );
                self.close_without_reconnection();
                ctx.emit(NetworkEvent::FailedToReconnect);
            }
            DownstreamMessage::SessionTerminated { reason } => {
                let reason_label = session_terminated_reason_diagnostic_label(&reason);
                sharer_warn!(
                    self,
                    "Session sharing server terminated sharer session: reason={reason_label}"
                );
                self.close_without_reconnection();
                ctx.emit(NetworkEvent::SessionTerminated { reason });
            }
            DownstreamMessage::EventsProcessedAck {
                latest_processed_event_no,
            } => {
                if self.record_confirmed_event_progress(Some(latest_processed_event_no)) {
                    self.no_progress_reconnects = 0;
                }
                let mut event_no = latest_processed_event_no;
                // Remove all stored events before latest_processed_event_no to free up memory.
                while self.unacked_terminal_events.remove(&event_no).is_some() && event_no > 0 {
                    event_no -= 1;
                }
            }
            DownstreamMessage::ParticipantListUpdated(participant_list) => {
                ctx.emit(NetworkEvent::ParticipantListUpdated(Box::new(
                    participant_list,
                )));
            }
            DownstreamMessage::ParticipantPresenceUpdated(update) => {
                ctx.emit(NetworkEvent::ParticipantPresenceUpdated(update));
            }
            DownstreamMessage::RoleRequested {
                participant_id,
                request_id,
                role,
            } => {
                ctx.emit(NetworkEvent::RoleRequested {
                    participant_id,
                    role_request_id: request_id,
                    role,
                });
            }
            DownstreamMessage::RoleRequestCancelled {
                participant_id,
                request_id,
            } => {
                ctx.emit(NetworkEvent::RoleRequestCancelled {
                    participant_id,
                    role_request_id: request_id,
                });
            }
            DownstreamMessage::InputUpdated(update) => {
                // Deserialize the operations, failing if any of the operations can't be deserialized.
                let operations = update
                    .ops
                    .into_iter()
                    .map(|o| serde_json::from_slice(o.0.as_slice()))
                    .collect();
                let operations = match operations {
                    Ok(operations) => operations,
                    Err(e) => {
                        sharer_warn!(
                            self,
                            "Failed to deserialize CRDT operations from server: {e}"
                        );
                        return;
                    }
                };

                ctx.emit(NetworkEvent::InputUpdated {
                    block_id: update.id.buffer_id.into(),
                    operations,
                });
            }
            DownstreamMessage::InputUpdateRejectedAck { .. } => {
                // TODO
            }
            DownstreamMessage::ParticipantRoleChanged {
                participant_id,
                role,
            } => {
                ctx.emit(NetworkEvent::ParticipantRoleChanged {
                    participant_id,
                    role,
                });
            }
            DownstreamMessage::CommandExecutionRequested {
                id,
                participant_id,
                buffer_id,
                command,
            } => {
                ctx.emit(NetworkEvent::CommandExecutionRequested {
                    id,
                    participant_id,
                    block_id: buffer_id.into(),
                    command,
                });
            }
            DownstreamMessage::WriteToPtyRequested { id, bytes } => {
                ctx.emit(NetworkEvent::WriteToPtyRequested { id, bytes })
            }
            DownstreamMessage::AgentPromptRequested {
                id,
                participant_id,
                request,
            } => {
                ctx.emit(NetworkEvent::AgentPromptRequested {
                    id,
                    participant_id,
                    request,
                });
            }
            DownstreamMessage::LinkAccessLevelUpdateResponse(response) => {
                ctx.emit(NetworkEvent::LinkAccessLevelUpdateResponse { response })
            }
            DownstreamMessage::AddGuestsResponse(response) => {
                ctx.emit(NetworkEvent::AddGuestsResponse { response })
            }
            DownstreamMessage::RemoveGuestResponse(response) => {
                ctx.emit(NetworkEvent::RemoveGuestResponse { response })
            }
            DownstreamMessage::UpdatePendingUserRoleResponse(response) => {
                ctx.emit(NetworkEvent::UpdatePendingUserRoleResponse { response })
            }
            DownstreamMessage::TeamAccessLevelUpdateResponse(response) => {
                ctx.emit(NetworkEvent::TeamAccessLevelUpdateResponse { response })
            }
            DownstreamMessage::UniversalDeveloperInputContextUpdated(context_update) => {
                // Update our cache to stay in sync with what the server knows.
                self.apply_context_update_to_cache(context_update.clone());
                ctx.emit(NetworkEvent::UniversalDeveloperInputContextUpdated(
                    context_update,
                ));
            }
            DownstreamMessage::ViewerTerminalSizeReported { window_size, .. } => {
                ctx.emit(NetworkEvent::ViewerTerminalSizeReported { window_size });
            }
            DownstreamMessage::ControlActionRequested {
                participant_id,
                request_id,
                action,
            } => {
                ctx.emit(NetworkEvent::ControlActionRequested {
                    participant_id,
                    request_id,
                    action,
                });
            }
            DownstreamMessage::Pong { .. } => {}
        }
    }

    fn has_unconfirmed_terminal_events(&self) -> bool {
        self.last_confirmed_event_no < usize::from(self.event_no).checked_sub(1)
    }

    fn record_confirmed_event_progress(&mut self, event_no: Option<usize>) -> bool {
        if event_no <= self.last_confirmed_event_no {
            return false;
        }
        self.last_confirmed_event_no = event_no;
        true
    }

    fn processed_event_ack(message: &Message) -> Option<usize> {
        let text = message.text()?;
        match DownstreamMessage::from_json(text).ok()? {
            DownstreamMessage::EventsProcessedAck {
                latest_processed_event_no,
            } => Some(latest_processed_event_no),
            _ => None,
        }
    }

    fn start_ordered_terminal_events_listener(
        &self,
        events_rx: Receiver<OrderedTerminalEventType>,
        ctx: &mut ModelContext<Self>,
    ) {
        ctx.spawn_stream_local(
            events_rx,
            move |network, event_type, ctx| {
                let should_send = {
                    let model = network.model.lock();
                    !model.is_receiving_in_band_command_output()
                        && model.is_active_block_bootstrapped()
                };
                if !should_send {
                    return;
                }

                match (&mut network.pty_bytes_batch_status, event_type) {
                    (
                        PtyBytesBatchStatus::NotBatching { last_sent_at },
                        OrderedTerminalEventType::PtyBytesRead { bytes },
                    ) => {
                        // If we're not batching currently, but we get a PtyBytesRead event, we should start batching.

                        // Calculate how much time we should be batching for.
                        let next_send_time = last_sent_at
                            .checked_add(PTY_READS_BATCH_THRESHOLD)
                            .expect("Can add durations");
                        let wait_time = next_send_time.saturating_duration_since(Instant::now());
                        let spawn_handle = ctx.spawn(
                            async move {
                                Timer::after(wait_time).await;
                            },
                            |network, _, _| {
                                network.send_pty_bytes_read_message();
                            },
                        );
                        // Set the batch status to batching and initialize the accumulated bytes with the bytes from the current read event.
                        network.pty_bytes_batch_status = PtyBytesBatchStatus::Batching {
                            accumulated: bytes,
                            abort_handle: spawn_handle.abort_handle(),
                        };
                    }
                    (
                        PtyBytesBatchStatus::Batching { accumulated, .. },
                        OrderedTerminalEventType::PtyBytesRead { bytes },
                    ) => {
                        // If we're batching and this is a PtyBytesRead event, just add it to the accumulation.
                        accumulated.extend(bytes);
                    }
                    (PtyBytesBatchStatus::NotBatching { .. }, event_type) => {
                        // We're not batching so just send the event type (which is _not_ a PtyBytesRead event).
                        network.send_ordered_terminal_event_message(event_type);
                    }
                    (PtyBytesBatchStatus::Batching { .. }, event_type) => {
                        // If we're batching and we get a non-PtyBytesRead event, we should flush it
                        // and send this other event right after.
                        network.send_pty_bytes_read_message();
                        network.send_ordered_terminal_event_message(event_type);
                    }
                }
            },
            |_network, _ctx| {},
        );
    }

    /// Flushes the accumulated PTY reads into a single [`OrderedTerminalEventType::PtyBytesRead`]
    /// which is then sent to the server.
    fn send_pty_bytes_read_message(&mut self) {
        // We need to check this since we might have flushed the PTY bytes read before the timer expired
        // (for example, when a non-pty bytes read eevnt is received while we're batching).
        // Since Rust can't infer that we'll replace the batch status with a new one if we're currently batching,
        // we need to swap the status for a temporary one to take ownership of the batch status.
        let mut current_batch_status = std::mem::replace(
            &mut self.pty_bytes_batch_status,
            PtyBytesBatchStatus::NotBatching {
                last_sent_at: Instant::now(),
            },
        );

        if let PtyBytesBatchStatus::Batching {
            accumulated,
            abort_handle,
        } = current_batch_status
        {
            // Abort the existing timer if it's running.
            abort_handle.abort();

            // Send the bytes as a single event.
            // TODO: think more deeply about the best compression algorithm for our use-case.
            let compressed = lz4_flex::block::compress_prepend_size(&accumulated);
            let pty_event_type = OrderedTerminalEventType::PtyBytesRead { bytes: compressed };
            self.send_ordered_terminal_event_message(pty_event_type);

            // Since we swapped the status already, the current `pty_bytes_batch_status`
            // will be the [`PtyBytesReadBatch::NotBatching`] status, as expected.
        } else {
            // If we weren't actually batching right now, swap the status back.
            std::mem::swap(&mut self.pty_bytes_batch_status, &mut current_batch_status);
        }
    }

    fn send_ordered_terminal_event_message(&mut self, event_type: OrderedTerminalEventType) {
        // If this send is going to exceed the max number of shareable bytes,
        // let's just end the session.
        let num_bytes = event_type.num_bytes();
        self.num_bytes_shared = self.num_bytes_shared.add(num_bytes).unwrap_or(Byte::MAX);
        if self.num_bytes_shared > self.max_session_size {
            sharer_info!(self, "Stopping shared session because max bytes exceeded.");
            self.end_session(SessionEndedReason::ExceededSizeLimit);
            return;
        }

        let event_no = self.event_no.advance();
        let message = UpstreamMessage::OrderedTerminalEvent(OrderedTerminalEvent {
            event_no,
            event_type,
        });

        self.send_message_to_server(message);
    }

    /// Stores the event if it's an OrderedTerminalEvent, and sends the message to the server if we're connected.
    /// If we're not connected, the event will be flushed to the server once we've connected.
    /// TODO(roland): non OrderedTerminalEvents (like warp prompt) can be dropped if we're not connected. For non OrderedTerminalEvents,
    /// we only need the latest value and can drop old values. We can send the latest value of needed events as part of reconnection.
    fn send_message_to_server(&mut self, message: UpstreamMessage) {
        if let UpstreamMessage::OrderedTerminalEvent(event) = &message {
            self.unacked_terminal_events
                .insert(event.event_no, event.clone());
        }

        if let Stage::StartedSuccessfully { .. } = self.stage
            && let Err(e) = self.ws_proxy_tx.try_send(message)
        {
            sharer_warn!(
                self,
                "Failed to send message over ws_proxy channel in session sharer: {e}"
            );
        }
    }

    pub fn extend_session_retention(&mut self, reason: SessionRetentionReason) {
        sharer_info!(
            self,
            "Requesting extended shared session retention: {reason:?}"
        );
        self.send_message_to_server(UpstreamMessage::ExtendSessionRetention { reason });
    }

    /// Sends all input updates buffered during disconnection to the server, then clears the buffer.
    /// This is more a best-effort attempt because these events are not critical - that's why they are not ordered terminal events.
    /// With ordered terminal events we require an ack from the server before the client can remove them from the buffer, but we don't do that for these events.
    fn flush_pending_input_updates_to_server(&mut self) {
        // Take the updates out of self to avoid a borrow conflict with sharer_warn!, which
        // borrows all of self while drain() holds a mutable borrow on pending_input_updates.
        let updates = std::mem::take(&mut self.pending_input_updates);
        for update in updates {
            if let Err(e) = self
                .ws_proxy_tx
                .try_send(UpstreamMessage::UpdateInput(update))
            {
                sharer_warn!(
                    self,
                    "Failed to send pending input update over ws_proxy channel: {e}"
                );
                return;
            }
        }
    }

    /// Send all stored terminal events from [start_event_no, ...) to the server
    /// The events are not removed from memory.
    fn flush_terminal_events_to_server(&self, start_event_no: usize) {
        let mut event_no = start_event_no;
        while let Some(event) = self.unacked_terminal_events.get(&event_no) {
            if let Err(e) = self
                .ws_proxy_tx
                .try_send(UpstreamMessage::OrderedTerminalEvent(event.clone()))
            {
                // Failures to send are due to be full or closed, so it doesn't make sense to keep trying.
                sharer_warn!(
                    self,
                    "Failed to send message over ws_proxy channel in session sharer: {e}"
                );
                return;
            }
            event_no += 1;
        }
    }

    /// Send everything in `self.cached_latest_state` to the server.
    /// This is needed when we (re)connect to the server, since all values were dropped before we were connected.
    fn send_latest_state_to_server(&mut self) {
        self.send_active_prompt_update(self.cached_latest_state.prompt.clone());

        // Only send a selection update if we've sent selection updates before or the selection update is non-trivial.
        if self.selection_event_no != EventNumber::new()
            || !matches!(self.cached_latest_state.selection, Selection::None)
        {
            self.send_presence_selection(self.cached_latest_state.selection.clone())
        }

        // Flush the cached UDI context so any model/input-mode changes
        // that were dropped while the websocket was connecting are sent.
        if let Some(cached_context) = self
            .cached_latest_state
            .universal_developer_input_context
            .clone()
        {
            self.send_message_to_server(UpstreamMessage::UpdateUniversalDeveloperInputContext(
                cached_context.into(),
            ));
        }
    }

    pub fn is_connected(&self) -> bool {
        matches!(self.stage, Stage::StartedSuccessfully { .. })
    }
}

const NO_QUOTA_REMAINING_MESSAGE: &str =
    "Session sharing usage exceeded for the day. Please try again later.";
fn session_terminated_reason_diagnostic_label(reason: &SessionTerminatedReason) -> &'static str {
    match reason {
        SessionTerminatedReason::NoUserQuotaRemaining {} => "no_user_quota_remaining",
        SessionTerminatedReason::ExceededSizeLimit => "exceeded_size_limit",
        SessionTerminatedReason::InternalServerError { .. } => "internal_server_error",
    }
}

/// Converts [`SessionTerminatedReason`] to a user-facing string.
pub fn session_terminated_reason_string(
    reason: &SessionTerminatedReason,
    max_session_size: Byte,
) -> String {
    match reason {
        SessionTerminatedReason::NoUserQuotaRemaining {} => {
            // TODO: we should pass down the next refresh time to tell the user.
            NO_QUOTA_REMAINING_MESSAGE.to_string()
        }
        SessionTerminatedReason::ExceededSizeLimit => {
            let max_bytes = max_session_size.get_appropriate_unit(UnitType::Decimal);
            format!("Session limit ({max_bytes}) exceeded. Please reshare to continue.")
        }
        SessionTerminatedReason::InternalServerError { .. } => {
            "Session ended due to an internal error. Please try sharing again.".to_string()
        }
    }
}

/// Converts [`FailedToInitializeSessionReason`] to a user-facing error message.
pub fn failed_to_initialize_session_user_error(reason: &FailedToInitializeSessionReason) -> String {
    match reason {
        FailedToInitializeSessionReason::InternalServerError { .. } => {
            "An internal error occurred. Please try sharing again."
        }
        FailedToInitializeSessionReason::ScrollbackTooLarge {} => {
            "Scrollback exceeds limit. Try sharing again without scrollback."
        }
        FailedToInitializeSessionReason::NoUserQuotaRemaining { .. } => {
            // TODO: we should pass down the next refresh time to tell the user.
            NO_QUOTA_REMAINING_MESSAGE
        }
        FailedToInitializeSessionReason::UserNotFound => "You must be logged in to share sessions.",
    }
    .to_string()
}

pub fn failed_to_add_guests_user_error(reason: &FailedToAddGuestsReason) -> String {
    match reason {
        FailedToAddGuestsReason::Invalid => "Something went wrong. Please try again.",
        FailedToAddGuestsReason::NotWarpUsers => {
            "One or more emails were not associated with Warp accounts."
        }
        FailedToAddGuestsReason::GuestAlreadyAdded => {
            "One or more emails have already been added to the session."
        }
    }
    .to_string()
}

pub enum NetworkEvent {
    SharedSessionCreatedSuccessfully {
        session_id: SessionId,
        sharer_id: ParticipantId,
        sharer_firebase_uid: UserUid,
    },
    FailedToCreateSharedSession {
        reason: FailedToInitializeSessionReason,
        /// Internal error cause not suitable for displaying to the user,
        /// but useful for diagnostics (e.g. agent error messages).
        cause: Option<Arc<anyhow::Error>>,
    },
    SessionTerminated {
        reason: SessionTerminatedReason,
    },
    Reconnecting,
    ParticipantListUpdated(Box<ParticipantList>),
    ParticipantPresenceUpdated(ParticipantPresenceUpdate),
    ReconnectedSuccessfully,
    FailedToReconnect,
    ReconnectLimitReached {
        reason: &'static str,
    },
    RoleRequested {
        participant_id: ParticipantId,
        role_request_id: RoleRequestId,
        role: Role,
    },
    RoleRequestCancelled {
        participant_id: ParticipantId,
        role_request_id: RoleRequestId,
    },
    ParticipantRoleChanged {
        participant_id: ParticipantId,
        role: Role,
    },
    InputUpdated {
        block_id: BlockId,
        operations: Vec<CrdtOperation>,
    },
    CommandExecutionRequested {
        id: CommandExecutionRequestId,
        participant_id: ParticipantId,
        block_id: BlockId,
        command: String,
    },
    WriteToPtyRequested {
        id: WriteToPtyRequestId,
        bytes: Vec<u8>,
    },
    AgentPromptRequested {
        id: AgentPromptRequestId,
        participant_id: ParticipantId,
        request: AgentPromptRequest,
    },
    LinkAccessLevelUpdateResponse {
        response: LinkAccessLevelUpdateResponse,
    },
    AddGuestsResponse {
        response: AddGuestsResponse,
    },
    RemoveGuestResponse {
        response: RemoveGuestResponse,
    },
    UpdatePendingUserRoleResponse {
        response: UpdatePendingUserRoleResponse,
    },
    TeamAccessLevelUpdateResponse {
        response: TeamAccessLevelUpdateResponse,
    },
    UniversalDeveloperInputContextUpdated(UniversalDeveloperInputContextUpdate),
    ControlActionRequested {
        participant_id: ParticipantId,
        request_id: ControlActionRequestId,
        action: ControlAction,
    },
    ViewerTerminalSizeReported {
        window_size: WindowSize,
    },
}

impl Entity for Network {
    type Event = NetworkEvent;
}

impl Drop for Network {
    fn drop(&mut self) {
        let stage = self.stage_label();
        sharer_info!(
            self,
            "Dropping shared session sharer network; stage={stage}"
        );
        // This is needed to gracefully close the websocket when Network is dropped.
        self.close();
        // We keep the same selection_throttled_tx even if we reconnect and replace the internal ws_proxy_tx,
        // which is why we don't close it as part of [`Self::close`]
        self.selection_throttled_tx.close();
    }
}

#[cfg(test)]
#[path = "network_tests.rs"]
mod tests;

#[cfg(all(test, not(target_family = "wasm"), not(feature = "integration_tests")))]
#[path = "startup_loopback_tests.rs"]
mod startup_loopback_tests;
