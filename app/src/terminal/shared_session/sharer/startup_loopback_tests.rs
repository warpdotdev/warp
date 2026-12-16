use std::io::Read as _;
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use byte_unit::Byte;
use futures::FutureExt as _;
use futures::channel::oneshot;
use instant::Instant;
use parking_lot::FairMutex;
use session_sharing_protocol::common::{
    ActivePrompt, ParticipantId, Scrollback, Selection, SessionId, UniversalDeveloperInputContext,
    WindowSize,
};
use session_sharing_protocol::sharer::{
    DownstreamMessage, FailedToInitializeSessionReason, Lifetime, ReconnectToken,
    SessionEndedReason, UpstreamMessage,
};
use warp_server_auth::auth_state::AuthStateProvider;
use warpui::r#async::{FutureExt as _, Timer};
use warpui::{App, ModelHandle};
use websocket::tungstenite::{self, Message as TungsteniteMessage};

use super::{
    AMBIENT_CREATE_SESSION_MAX_ATTEMPTS, Network, NetworkEvent, SessionSharingStartupTimeout,
    Stage, StartupConfig, StartupRetryState,
};
use crate::auth::auth_manager::AuthManager;
use crate::editor::ReplicaId;
use crate::server::server_api::ServerApiProvider;
use crate::server::telemetry::context_provider::AppTelemetryContextProvider;
use crate::terminal::TerminalModel;
use crate::terminal::shared_session::{MAX_BYTES_SHAREABLE, SharedSessionSource};

#[derive(Clone)]
enum ServerBehavior {
    DelayInitialize(Duration),
    DelayFirstHandshakeThenSucceed(Duration),
    StallInitialize,
    HoldHandshake,
}

struct LoopbackServer {
    endpoint: String,
    connections: Arc<AtomicUsize>,
    initializations: Arc<AtomicUsize>,
    closed_connections: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl LoopbackServer {
    fn start(behavior: ServerBehavior) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback listener");
        listener
            .set_nonblocking(true)
            .expect("set listener nonblocking");
        let addr = listener.local_addr().expect("listener local_addr");
        let connections = Arc::new(AtomicUsize::new(0));
        let initializations = Arc::new(AtomicUsize::new(0));
        let closed_connections = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));

        let connections_bg = connections.clone();
        let initializations_bg = initializations.clone();
        let closed_connections_bg = closed_connections.clone();
        let stop_bg = stop.clone();

        let handle = thread::spawn(move || {
            let mut workers = Vec::new();
            while !stop_bg.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let connection_index = connections_bg.fetch_add(1, Ordering::SeqCst) + 1;
                        let behavior = behavior.clone();
                        let initializations = initializations_bg.clone();
                        let closed_connections = closed_connections_bg.clone();
                        let stop = stop_bg.clone();
                        workers.push(thread::spawn(move || {
                            handle_connection(
                                stream,
                                connection_index,
                                behavior,
                                initializations,
                                closed_connections,
                                stop,
                            );
                        }));
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
            for worker in workers {
                let _ = worker.join();
            }
        });

        Self {
            endpoint: format!("ws://{addr}/sessions/create"),
            connections,
            initializations,
            closed_connections,
            stop,
            handle: Some(handle),
        }
    }

    fn connections(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }

    fn initializations(&self) -> usize {
        self.initializations.load(Ordering::SeqCst)
    }

    fn closed_connections(&self) -> usize {
        self.closed_connections.load(Ordering::SeqCst)
    }

    fn wait_for_closed_connections(&self, expected: usize, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self.closed_connections() >= expected {
                return true;
            }
            thread::sleep(Duration::from_millis(10));
        }
        self.closed_connections() >= expected
    }
}

impl Drop for LoopbackServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn sleep_until_stopped(duration: Duration, stop: &AtomicBool) -> bool {
    let deadline = Instant::now() + duration;
    while !stop.load(Ordering::Acquire) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return false;
        }
        thread::sleep(remaining.min(Duration::from_millis(25)));
    }
    true
}

fn wait_for_client_disconnect(
    mut stream: std::net::TcpStream,
    closed_connections: &AtomicUsize,
    stop: &AtomicBool,
) {
    let mut buf = [0u8; 256];
    let _ = stream.set_read_timeout(Some(Duration::from_millis(25)));
    while !stop.load(Ordering::Acquire) {
        match stream.read(&mut buf) {
            Ok(0) => {
                closed_connections.fetch_add(1, Ordering::SeqCst);
                return;
            }
            Ok(_) => {}
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(_) => {
                closed_connections.fetch_add(1, Ordering::SeqCst);
                return;
            }
        }
    }
}

fn handle_connection(
    stream: std::net::TcpStream,
    connection_index: usize,
    behavior: ServerBehavior,
    initializations: Arc<AtomicUsize>,
    closed_connections: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));

    match behavior {
        ServerBehavior::HoldHandshake => {
            wait_for_client_disconnect(stream, &closed_connections, &stop);
            return;
        }
        ServerBehavior::DelayFirstHandshakeThenSucceed(delay) if connection_index == 1 => {
            if sleep_until_stopped(delay, &stop) {
                return;
            }
        }
        ServerBehavior::DelayInitialize(_)
        | ServerBehavior::DelayFirstHandshakeThenSucceed(_)
        | ServerBehavior::StallInitialize => {}
    }

    let Ok(mut ws) = tungstenite::accept(stream) else {
        closed_connections.fetch_add(1, Ordering::SeqCst);
        return;
    };

    while !stop.load(Ordering::Acquire) {
        match ws.read() {
            Ok(TungsteniteMessage::Text(text)) => {
                if matches!(
                    UpstreamMessage::from_json(&text),
                    Ok(UpstreamMessage::Initialize(_))
                ) {
                    initializations.fetch_add(1, Ordering::SeqCst);
                    match behavior {
                        ServerBehavior::DelayInitialize(delay) => {
                            if sleep_until_stopped(delay, &stop) {
                                return;
                            }
                            send_session_initialized(&mut ws, &stop);
                            return;
                        }
                        ServerBehavior::DelayFirstHandshakeThenSucceed(_) => {
                            send_session_initialized(&mut ws, &stop);
                            return;
                        }
                        ServerBehavior::StallInitialize => {
                            while !stop.load(Ordering::Acquire) {
                                match ws.read() {
                                    Ok(TungsteniteMessage::Close(_)) => break,
                                    Ok(_) => {}
                                    Err(tungstenite::Error::Io(ref err))
                                        if matches!(
                                            err.kind(),
                                            std::io::ErrorKind::WouldBlock
                                                | std::io::ErrorKind::TimedOut
                                        ) => {}
                                    Err(_) => break,
                                }
                            }
                            closed_connections.fetch_add(1, Ordering::SeqCst);
                            return;
                        }
                        ServerBehavior::HoldHandshake => return,
                    }
                }
            }
            Ok(TungsteniteMessage::Close(_)) => {
                closed_connections.fetch_add(1, Ordering::SeqCst);
                return;
            }
            Ok(_) => {}
            Err(tungstenite::Error::Io(ref err))
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(_) => {
                closed_connections.fetch_add(1, Ordering::SeqCst);
                return;
            }
        }
    }
}

fn send_session_initialized(
    ws: &mut tungstenite::WebSocket<std::net::TcpStream>,
    stop: &AtomicBool,
) {
    let response = DownstreamMessage::SessionInitialized {
        session_id: SessionId::new(),
        session_secret: Default::default(),
        reconnect_token: ReconnectToken::new(),
        sharer_id: ParticipantId::new(),
        sharer_firebase_uid: "loopback_firebase_uid".to_string(),
    }
    .to_json()
    .expect("serialize SessionInitialized");
    let _ = ws.send(TungsteniteMessage::Text(response));
    let _ = sleep_until_stopped(Duration::from_secs(5), stop);
}

enum StartupOutcome {
    Created(SessionId),
    Failed {
        reason: FailedToInitializeSessionReason,
        cause: Option<Arc<anyhow::Error>>,
    },
}

fn start_ambient_network(
    app: &mut App,
    endpoint: String,
) -> (ModelHandle<Network>, oneshot::Receiver<StartupOutcome>) {
    app.add_singleton_model(|_| ServerApiProvider::new_for_test());
    app.add_singleton_model(|_| AuthStateProvider::new_for_test());
    app.add_singleton_model(AppTelemetryContextProvider::new_context_provider);
    app.add_singleton_model(AuthManager::new_for_test);

    let (_ordered_events_tx, ordered_events_rx) = async_channel::unbounded();
    let terminal_model = Arc::new(FairMutex::new(TerminalModel::mock(None, None)));
    let init_block_id = terminal_model.lock().block_list().active_block_id().clone();
    let network = app.add_model(|ctx| {
        Network::new_for_test(
            terminal_model,
            ordered_events_rx,
            ActivePrompt::default(),
            Selection::None,
            Byte::from_u64(MAX_BYTES_SHAREABLE as u64),
            ctx,
        )
    });

    let (outcome_tx, outcome_rx) = oneshot::channel();
    let outcome_tx = std::cell::RefCell::new(Some(outcome_tx));
    app.update(|ctx| {
        ctx.subscribe_to_model(&network, move |_, event, _| match event {
            NetworkEvent::SharedSessionCreatedSuccessfully { session_id, .. } => {
                if let Some(tx) = outcome_tx.borrow_mut().take() {
                    let _ = tx.send(StartupOutcome::Created(*session_id));
                }
            }
            NetworkEvent::FailedToCreateSharedSession { reason, cause } => {
                if let Some(tx) = outcome_tx.borrow_mut().take() {
                    let _ = tx.send(StartupOutcome::Failed {
                        reason: reason.clone(),
                        cause: cause.clone(),
                    });
                }
            }
            _ => {}
        });
    });

    network.update(app, |network, ctx| {
        network.source = SharedSessionSource::ambient_agent(Some("remote-3988-task".to_string()));
        network.test_max_websocket_message_bytes = Some(1024 * 1024);
        network.startup_config = Some(StartupConfig {
            scrollback: Scrollback {
                blocks: vec![],
                is_alt_screen_active: false,
            },
            window_size: WindowSize {
                num_rows: 24,
                num_cols: 80,
            },
            init_block_id,
            input_replica_id: ReplicaId::new(1),
            universal_developer_input_context: UniversalDeveloperInputContext::default(),
            lifetime: Lifetime::default(),
            selected_model_id: "test-model".to_string(),
            share_with_team_uid: None,
            endpoint: Some(endpoint),
        });
        network.stage = Stage::BeforeStarted {
            startup_retry: StartupRetryState::new(AMBIENT_CREATE_SESSION_MAX_ATTEMPTS),
        };
        network.start_create_session_attempt(ctx);
    });

    (network, outcome_rx)
}

async fn wait_for_connections(server: &LoopbackServer, expected: usize, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if server.connections() >= expected {
            return;
        }
        Timer::after(Duration::from_millis(10)).await;
    }
    panic!(
        "timed out waiting for {expected} connections; saw {}",
        server.connections()
    );
}

#[test]
fn cancel_pending_startup_aborts_timer_and_transport() {
    App::test((), |mut app| async move {
        let server = LoopbackServer::start(ServerBehavior::HoldHandshake);
        let (network, outcome_rx) = start_ambient_network(&mut app, server.endpoint.clone());

        wait_for_connections(&server, 1, Duration::from_secs(2)).await;
        network.read(&app, |network, _| match &network.stage {
            Stage::BeforeStarted { startup_retry } => {
                assert!(startup_retry.timeout_abort_handle.is_some());
                assert!(startup_retry.transport_abort_handle.is_some());
            }
            other => panic!("expected Stage::BeforeStarted, got {other:?}"),
        });

        network.update(&mut app, |network, _| {
            network.end_session(SessionEndedReason::EndedBySharer);
        });

        network.read(&app, |network, _| {
            assert!(matches!(network.stage, Stage::Finished));
        });
        assert!(
            server.wait_for_closed_connections(1, Duration::from_secs(2)),
            "ending a pending startup should abort the in-flight connect transport"
        );
        assert_eq!(server.connections(), 1);
        assert!(outcome_rx.now_or_never().is_none());
    });
}

#[test]
fn dropping_pending_startup_aborts_timer_and_transport() {
    let server = LoopbackServer::start(ServerBehavior::HoldHandshake);
    let endpoint = server.endpoint.clone();
    let connections = server.connections.clone();

    App::test((), |mut app| async move {
        let (network, _outcome_rx) = start_ambient_network(&mut app, endpoint);
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && connections.load(Ordering::SeqCst) < 1 {
            Timer::after(Duration::from_millis(10)).await;
        }
        assert_eq!(connections.load(Ordering::SeqCst), 1);
        network.read(&app, |network, _| match &network.stage {
            Stage::BeforeStarted { startup_retry } => {
                assert!(startup_retry.timeout_abort_handle.is_some());
                assert!(startup_retry.transport_abort_handle.is_some());
            }
            other => panic!("expected Stage::BeforeStarted, got {other:?}"),
        });
    });

    assert!(
        server.wait_for_closed_connections(1, Duration::from_secs(2)),
        "dropping Network during pending startup should abort the in-flight connect transport"
    );
    assert_eq!(server.connections(), 1);
}

#[test]
fn ambient_startup_succeeds_when_initialization_exceeds_five_seconds() {
    App::test((), |mut app| async move {
        let server = LoopbackServer::start(ServerBehavior::DelayInitialize(Duration::from_secs(6)));
        let (_network, outcome_rx) = start_ambient_network(&mut app, server.endpoint.clone());

        let outcome = outcome_rx
            .with_timeout(Duration::from_secs(25))
            .await
            .expect("startup should resolve before test timeout")
            .expect("outcome channel should receive result");

        match outcome {
            StartupOutcome::Created(_) => {}
            StartupOutcome::Failed { reason, cause } => {
                panic!(
                    "expected startup to succeed when init takes 6s, got failure: reason={reason:?} cause={cause:?} connections={} initializations={}",
                    server.connections(),
                    server.initializations()
                );
            }
        }
        assert_eq!(server.connections(), 1);
        assert_eq!(server.initializations(), 1);
    });
}

#[test]
#[ignore = "exercises real 15s-20s startup timers; run explicitly with --run-ignored only"]
fn delayed_handshake_recovers_on_retry() {
    App::test((), |mut app| async move {
        let server = LoopbackServer::start(ServerBehavior::DelayFirstHandshakeThenSucceed(
            Duration::from_secs(20),
        ));
        let (_network, outcome_rx) = start_ambient_network(&mut app, server.endpoint.clone());

        let outcome = outcome_rx
            .with_timeout(Duration::from_secs(30))
            .await
            .expect("startup should resolve before test timeout")
            .expect("outcome channel should receive result");

        assert!(matches!(outcome, StartupOutcome::Created(_)));
        assert_eq!(server.connections(), 2);
        assert_eq!(server.initializations(), 1);
    });
}

#[test]
#[ignore = "exercises real 20s startup timer; run explicitly with --run-ignored only"]
fn delayed_initialization_succeeds_without_duplicate_sessions() {
    App::test((), |mut app| async move {
        let server =
            LoopbackServer::start(ServerBehavior::DelayInitialize(Duration::from_secs(20)));
        let (_network, outcome_rx) = start_ambient_network(&mut app, server.endpoint.clone());

        let outcome = outcome_rx
            .with_timeout(Duration::from_secs(30))
            .await
            .expect("startup should resolve before test timeout")
            .expect("outcome channel should receive result");

        assert!(matches!(outcome, StartupOutcome::Created(_)));
        assert_eq!(server.connections(), 1);
        assert_eq!(server.initializations(), 1);
    });
}

#[test]
#[ignore = "exercises real 45s startup deadline; run explicitly with --run-ignored only"]
fn stalled_initialization_exhausts_deadline_without_retry() {
    App::test((), |mut app| async move {
        let server = LoopbackServer::start(ServerBehavior::StallInitialize);
        let started_at = Instant::now();
        let (_network, outcome_rx) = start_ambient_network(&mut app, server.endpoint.clone());

        let outcome = outcome_rx
            .with_timeout(Duration::from_secs(55))
            .await
            .expect("startup should time out before test timeout")
            .expect("outcome channel should receive result");

        let elapsed = started_at.elapsed();
        assert!(
            elapsed >= Duration::from_secs(44) && elapsed < Duration::from_secs(52),
            "expected ~45s deadline, elapsed={elapsed:?}"
        );
        match outcome {
            StartupOutcome::Failed { reason, cause } => {
                assert!(matches!(
                    reason,
                    FailedToInitializeSessionReason::InternalServerError { details }
                        if details == "Timed out creating shared session"
                ));
                assert!(
                    cause
                        .as_ref()
                        .is_some_and(|cause| cause.is::<SessionSharingStartupTimeout>()),
                    "expected SessionSharingStartupTimeout cause, got {cause:?}"
                );
            }
            StartupOutcome::Created(session_id) => {
                panic!("expected timeout failure, got Created({session_id:?})");
            }
        }
        assert_eq!(server.connections(), 1);
        assert_eq!(server.initializations(), 1);
    });
}

#[test]
#[ignore = "exercises real 45s startup deadline; run explicitly with --run-ignored only"]
fn unavailable_handshake_exhausts_deadline_across_three_attempts() {
    App::test((), |mut app| async move {
        let server = LoopbackServer::start(ServerBehavior::HoldHandshake);
        let started_at = Instant::now();
        let (_network, outcome_rx) = start_ambient_network(&mut app, server.endpoint.clone());

        let outcome = outcome_rx
            .with_timeout(Duration::from_secs(55))
            .await
            .expect("startup should time out before test timeout")
            .expect("outcome channel should receive result");

        let elapsed = started_at.elapsed();
        assert!(
            elapsed >= Duration::from_secs(44) && elapsed < Duration::from_secs(52),
            "expected ~45s deadline, elapsed={elapsed:?}"
        );
        match outcome {
            StartupOutcome::Failed { reason, cause } => {
                assert!(matches!(
                    reason,
                    FailedToInitializeSessionReason::InternalServerError { details }
                        if details == "Timed out creating shared session"
                ));
                assert!(
                    cause
                        .as_ref()
                        .is_some_and(|cause| cause.is::<SessionSharingStartupTimeout>()),
                    "expected SessionSharingStartupTimeout cause, got {cause:?}"
                );
            }
            StartupOutcome::Created(session_id) => {
                panic!("expected timeout failure, got Created({session_id:?})");
            }
        }
        assert_eq!(server.connections(), 3);
        assert_eq!(server.initializations(), 0);
    });
}
