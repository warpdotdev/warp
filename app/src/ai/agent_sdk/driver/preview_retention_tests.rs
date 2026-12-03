use std::collections::VecDeque;
use std::future::Future;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use futures::channel::oneshot;
use futures::executor::block_on;
use futures::poll;
use serde_json::json;
use uuid::Uuid;

use super::super::{
    CLIAgentSessionStatus, DebugWindowController, HarnessIdleAction, IdleTimeoutSender,
    SDKConversationOutputStatus, harness_idle_action_for_conversation_status,
    idle_window_for_cli_session_status, idle_window_for_terminal_status,
};
use super::*;
use crate::ai::agent::RenderableAIError;
use crate::ai::agent::conversation::ConversationStatus;

fn response(preview_count: usize) -> ListRunPreviewsResponse {
    serde_json::from_value(json!({
        "execution_id": 42,
        "previews": vec![json!({"port":3000}); preview_count],
    }))
    .unwrap()
}

#[test]
fn preview_retention_rejects_malformed_launch_execution_id() {
    let _flag = FeatureFlag::PreviewUrlsMcp.override_enabled(true);
    let task_id = "550e8400-e29b-41d4-a716-446655440000".parse().unwrap();
    for raw in ["", "not-an-id", "0", "-1", "9223372036854775808"] {
        assert!(
            PreviewRetention::new(
                task_id,
                Some(raw),
                Arc::new(crate::server::server_api::ai::MockAIClient::new()),
                Arc::new(Background::new(1, |_| "preview-retention-test".into())),
                None,
            )
            .is_none()
        );
    }
}
#[test]
fn preview_retention_disabled_without_preview_urls_flag() {
    let _flag = FeatureFlag::PreviewUrlsMcp.override_enabled(false);
    let task_id = "550e8400-e29b-41d4-a716-446655440000".parse().unwrap();

    assert!(
        PreviewRetention::new(
            task_id,
            Some("42"),
            Arc::new(crate::server::server_api::ai::MockAIClient::new()),
            Arc::new(Background::new(1, |_| "preview-retention-test".into())),
            None,
        )
        .is_none()
    );
}

#[test]
fn preview_retention_monitor_failure_allows_exit() {
    let (monitor, requests) = ::preview_proxy::PreviewMonitor::channel();
    drop(requests);

    assert_eq!(
        block_on(check_previews(
            monitor.has_previews(),
            PREVIEW_CHECK_TIMEOUT
        )),
        None
    );
}

struct MonitorPreviewSource {
    previews: Vec<::preview_proxy::PreviewRecord>,
    fail: bool,
}

impl ::preview_proxy::PortSource for MonitorPreviewSource {
    fn previews(
        &self,
    ) -> impl Future<Output = anyhow::Result<Vec<::preview_proxy::PreviewRecord>>> + Send {
        let result = if self.fail {
            Err(anyhow::anyhow!("preview source failed"))
        } else {
            Ok(self.previews.clone())
        };
        std::future::ready(result)
    }
}

fn check_preview_monitor_from_proxy(
    previews: Vec<::preview_proxy::PreviewRecord>,
    fail: bool,
) -> Option<Duration> {
    let (monitor, requests) = ::preview_proxy::PreviewMonitor::channel();
    let (started_tx, started_rx) = std::sync::mpsc::sync_channel(1);
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
    let proxy_thread = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async move {
            let source = Arc::new(MonitorPreviewSource { previews, fail });
            let mut proxy = ::preview_proxy::Proxy::bind_with_monitor(0, source, requests)
                .await
                .unwrap();
            started_tx.send(()).unwrap();
            let _ = shutdown_rx.await;
            proxy.shutdown().await;
        });
    });
    started_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("proxy runtime should start");

    let _flag = FeatureFlag::PreviewUrlsMcp.override_enabled(true);
    let task_id = "550e8400-e29b-41d4-a716-446655440000".parse().unwrap();
    let retention = PreviewRetention::new(
        task_id,
        Some("42"),
        Arc::new(crate::server::server_api::ai::MockAIClient::new()),
        Arc::new(Background::new(1, |_| "preview-retention-test".into())),
        Some(monitor),
    )
    .unwrap();
    let result = block_on((retention.check)());

    let _ = shutdown_tx.send(());
    proxy_thread.join().unwrap();
    result
}

#[test]
fn preview_retention_monitor_consumes_live_proxy_snapshots_across_runtimes() {
    let preview = ::preview_proxy::PreviewRecord {
        id: Uuid::from_u128(1),
        port: 3000,
        origin: "https://preview.example".into(),
    };

    assert_eq!(
        check_preview_monitor_from_proxy(vec![preview], false),
        Some(Duration::from_secs(60))
    );
    assert_eq!(check_preview_monitor_from_proxy(Vec::new(), false), None);
}

#[test]
fn preview_retention_monitor_source_error_allows_exit() {
    assert_eq!(check_preview_monitor_from_proxy(Vec::new(), true), None);
}

#[test]
fn preview_retention_monitor_timeout_allows_exit() {
    let (monitor, _requests) = ::preview_proxy::PreviewMonitor::channel();
    assert_eq!(
        block_on(check_previews(monitor.has_previews(), Duration::ZERO)),
        None
    );
}

#[test]
fn preview_retention_enabled_with_preview_urls_flag() {
    let _flag = FeatureFlag::PreviewUrlsMcp.override_enabled(true);
    let task_id = "550e8400-e29b-41d4-a716-446655440000".parse().unwrap();

    assert!(
        PreviewRetention::new(
            task_id,
            Some("42"),
            Arc::new(crate::server::server_api::ai::MockAIClient::new()),
            Arc::new(Background::new(1, |_| "preview-retention-test".into())),
            None,
        )
        .is_some()
    );
}

#[test]
#[cfg(not(target_family = "wasm"))]
fn preview_retention_only_applies_to_namespace() {
    assert!(!is_namespace_sandbox(None));
    assert!(!is_namespace_sandbox(Some(IsolationPlatformType::Docker)));
    assert!(!is_namespace_sandbox(Some(
        IsolationPlatformType::Kubernetes
    )));
    assert!(is_namespace_sandbox(Some(IsolationPlatformType::Namespace)));
    assert!(!is_namespace_sandbox(Some(
        IsolationPlatformType::DockerSandbox
    )));
}

fn retention(
    check: impl Fn() -> BoxFuture<'static, Option<Duration>> + Send + Sync + 'static,
    wait: impl Fn(Duration) -> BoxFuture<'static, ()> + Send + Sync + 'static,
) -> PreviewRetention {
    PreviewRetention {
        background: Arc::new(Background::new(1, |_| "preview-retention-test".into())),
        check: Arc::new(check),
        wait: Arc::new(wait),
    }
}

#[test]
fn preview_retention_uses_server_filtered_presence_and_fixed_wait() {
    for (preview_count, expected) in [
        (0, None),
        (1, Some(Duration::from_secs(60))),
        (3, Some(Duration::from_secs(60))),
    ] {
        assert_eq!(
            retention_delay(&response(preview_count), Some(42)),
            expected
        );
    }
    let mut no_execution = response(1);
    no_execution.execution_id = None;
    assert_eq!(retention_delay(&no_execution, None), None);
    for execution_id in [Some(0), Some(-1), Some(43)] {
        let mut other_execution = response(1);
        other_execution.execution_id = execution_id;
        assert_eq!(retention_delay(&other_execution, Some(42)), None);
    }
    assert_eq!(
        retention_delay(&response(1), None),
        Some(Duration::from_secs(60))
    );
}

#[test]
fn preview_retention_rechecks_after_wait_before_commit() {
    block_on(async {
        let (tx, mut rx) = oneshot::channel();
        let committed = Arc::new(AtomicUsize::new(0));
        let count = committed.clone();
        let sender = IdleTimeoutSender::new(tx).with_on_commit(move || {
            count.fetch_add(1, Ordering::SeqCst);
        });
        let checks = Arc::new(Mutex::new(VecDeque::from([
            Some(Duration::from_secs(60)),
            None,
        ])));
        let (release, gate) = oneshot::channel();
        let gate = Mutex::new(Some(gate));
        let retention = retention(
            move || {
                let result = checks.lock().unwrap().pop_front().unwrap();
                Box::pin(async move { result })
            },
            move |duration| {
                assert_eq!(duration, Duration::from_secs(60));
                let gate = gate.lock().unwrap().take().unwrap();
                Box::pin(async move {
                    gate.await.unwrap();
                })
            },
        );
        let mut finish = Box::pin(sender.finish_retained_idle(0, 7, retention));
        assert!(poll!(finish.as_mut()).is_pending());
        assert_eq!(rx.try_recv().unwrap(), None);
        assert_eq!(committed.load(Ordering::SeqCst), 0);
        release.send(()).unwrap();
        finish.await;
        assert_eq!(rx.try_recv().unwrap(), Some(7));
        assert_eq!(committed.load(Ordering::SeqCst), 1);
    });
}

#[test]
fn preview_retention_followup_invalidates_in_flight_response() {
    for response in [None, Some(Duration::from_secs(60))] {
        block_on(async {
            let (tx, mut rx) = oneshot::channel::<i32>();
            let committed = Arc::new(AtomicUsize::new(0));
            let count = committed.clone();
            let sender = IdleTimeoutSender::new(tx).with_on_commit(move || {
                count.fetch_add(1, Ordering::SeqCst);
            });
            let (release, gate) = oneshot::channel();
            let gate = Mutex::new(Some(gate));
            let retention = retention(
                move || {
                    let gate = gate.lock().unwrap().take().unwrap();
                    Box::pin(async move { gate.await.unwrap() })
                },
                |_| panic!("stale response must not retain a superseded turn"),
            );
            let mut finish = Box::pin(sender.finish_retained_idle(0, 1, retention));
            assert!(poll!(finish.as_mut()).is_pending());
            sender.cancel_idle_timeout();
            release.send(response).unwrap();
            finish.await;
            assert_eq!(rx.try_recv().unwrap(), None);
            assert_eq!(committed.load(Ordering::SeqCst), 0);
            sender.commit_idle_timeout(0, 2);
            assert_eq!(rx.try_recv().unwrap(), None);
            sender.end_run_now(3);
            assert_eq!(rx.try_recv().unwrap(), Some(3));
        });
    }
}

#[test]
fn preview_retention_explicit_exit_bypasses_in_flight_query() {
    block_on(async {
        let (tx, mut rx) = oneshot::channel();
        let sender = IdleTimeoutSender::new(tx);
        let retention = retention(|| Box::pin(futures::future::pending()), |_| unreachable!());
        let mut finish = Box::pin(sender.finish_retained_idle(0, 1, retention));
        assert!(poll!(finish.as_mut()).is_pending());
        sender.end_run_now(2);
        assert_eq!(rx.try_recv().unwrap(), Some(2));
    });
}

#[test]
fn preview_retention_none_zero_and_automatic_recovery_bypass_check() {
    for timeout in [None, Some(Duration::ZERO)] {
        let (tx, rx) = oneshot::channel();
        let mut sender = IdleTimeoutSender::new(tx);
        sender.preview_retention = Some(retention(
            || panic!("must bypass check"),
            |_| unreachable!(),
        ));
        sender.complete_with_optional_idle(timeout, 5);
        assert_eq!(block_on(rx).unwrap(), 5);
    }
    let (tx, rx) = oneshot::channel();
    let mut sender = IdleTimeoutSender::new(tx);
    sender.preview_retention = Some(retention(
        || panic!("must bypass check"),
        |_| unreachable!(),
    ));
    sender.end_run_after(Duration::ZERO, 6);
    assert_eq!(block_on(rx).unwrap(), 6);
}

#[test]
fn runtime_failure_policies_bypass_preview_retention() {
    let completion_idle = Some(Duration::from_secs(900));
    let error = SDKConversationOutputStatus::Error {
        error: RenderableAIError::InternalWarpError,
    };
    let harness_idle = match harness_idle_action_for_conversation_status(
        &ConversationStatus::Error,
        completion_idle,
        false,
    ) {
        HarnessIdleAction::Exit { window, .. } => window,
        HarnessIdleAction::CancelIdle | HarnessIdleAction::Ignore => {
            panic!("runtime harness error must exit")
        }
    };
    for idle in [
        idle_window_for_terminal_status(&error, completion_idle),
        idle_window_for_cli_session_status(
            &CLIAgentSessionStatus::Failed {
                error_type: None,
                message: None,
            },
            completion_idle,
        ),
        harness_idle,
    ] {
        let (tx, mut rx) = oneshot::channel();
        let mut sender = IdleTimeoutSender::new(tx);
        sender.preview_retention = Some(retention(
            || panic!("runtime failure must bypass previews"),
            |_| unreachable!(),
        ));
        sender.complete_with_optional_idle(idle, ());
        assert_eq!(rx.try_recv().unwrap(), Some(()));
    }
}

#[test]
fn setup_failure_retention_does_not_wait_for_previews() {
    let (tx, rx) = oneshot::channel();
    let mut sender = IdleTimeoutSender::new(tx);
    sender.wait = Arc::new(NoIdleWait);
    sender.preview_retention = Some(retention(
        || panic!("setup inspection expiry must bypass previews"),
        |_| unreachable!(),
    ));
    let retention = DebugWindowController::new(sender);
    retention.refresh_idle((), Duration::from_secs(900));
    block_on(rx).unwrap();
}

struct NoIdleWait;

impl super::super::IdleWait for NoIdleWait {
    fn wait(&self, _: Duration) {}
}

struct SynchronizedIdleWait(std::sync::Barrier);

impl super::super::IdleWait for SynchronizedIdleWait {
    fn wait(&self, _: Duration) {
        self.0.wait();
    }
}

#[test]
fn preview_retention_zero_failure_window_bypasses_check() {
    let (tx, rx) = oneshot::channel();
    let mut sender = IdleTimeoutSender::new(tx);
    sender.wait = Arc::new(NoIdleWait);
    sender.preview_retention = Some(retention(
        || panic!("zero window must bypass check"),
        |_| unreachable!(),
    ));

    sender.arm_refreshable(Duration::ZERO, 7);

    assert_eq!(block_on(rx).unwrap(), 7);
}

#[test]
fn preview_retention_zero_failure_window_remains_refreshable_without_check() {
    let (tx, mut rx) = oneshot::channel();
    let mut sender = IdleTimeoutSender::new(tx);
    let wait = Arc::new(SynchronizedIdleWait(std::sync::Barrier::new(3)));
    sender.wait = wait.clone();
    sender.preview_retention = Some(retention(
        || panic!("refreshed zero window must bypass check"),
        |_| unreachable!(),
    ));

    sender.arm_refreshable(Duration::ZERO, 7);

    assert_eq!(rx.try_recv().unwrap(), None);
    assert_eq!(sender.refresh(), Some(Duration::ZERO));
    wait.0.wait();
    assert_eq!(block_on(rx).unwrap(), 7);
}

#[test]
fn preview_retention_refreshed_failure_window_checks_before_commit() {
    let (tx, rx) = oneshot::channel();
    let checks = Arc::new(AtomicUsize::new(0));
    let checks_for_commit = checks.clone();
    let mut sender = IdleTimeoutSender::new(tx).with_on_commit(move || {
        assert_eq!(checks_for_commit.load(Ordering::SeqCst), 1);
    });
    let wait = Arc::new(SynchronizedIdleWait(std::sync::Barrier::new(3)));
    sender.wait = wait.clone();
    sender.preview_retention = Some(retention(
        move || {
            checks.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { None })
        },
        |_| unreachable!(),
    ));
    sender.arm_refreshable(Duration::from_secs(10), 7);
    assert_eq!(sender.refresh(), Some(Duration::from_secs(10)));
    wait.0.wait();
    assert_eq!(block_on(rx).unwrap(), 7);
}

#[test]
fn preview_retention_completion_and_failure_idle_check_before_commit() {
    for failure_window in [false, true] {
        let (tx, rx) = oneshot::channel();
        let checks = Arc::new(AtomicUsize::new(0));
        let checks_for_commit = checks.clone();
        let mut sender = IdleTimeoutSender::new(tx).with_on_commit(move || {
            assert_eq!(checks_for_commit.load(Ordering::SeqCst), 1);
        });
        sender.wait = Arc::new(NoIdleWait);
        sender.preview_retention = Some(retention(
            move || {
                checks.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { None })
            },
            |_| unreachable!(),
        ));
        if failure_window {
            sender.arm_refreshable(Duration::from_secs(10), 7);
        } else {
            sender.complete_with_optional_idle(Some(Duration::from_secs(10)), 7);
        }
        assert_eq!(block_on(rx).unwrap(), 7);
    }
}
#[test]
fn preview_retention_query_failure_and_timeout_allow_exit() {
    let failed = futures::future::ready(Err(anyhow::anyhow!("404 older server")));
    assert_eq!(
        block_on(check_previews(failed, PREVIEW_CHECK_TIMEOUT)),
        None
    );
    assert_eq!(
        block_on(check_previews(futures::future::pending(), Duration::ZERO)),
        None
    );
}
