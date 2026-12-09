use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Wake, Waker};

use futures::StreamExt;
use futures::channel::oneshot;
use warpui_core::r#async::executor::Background;

use super::*;

/// A test error type.
#[derive(Debug, thiserror::Error)]
#[error("test error")]
struct TestError;

impl IsTransientError for TestError {
    fn is_transient(&self) -> bool {
        false
    }
}

struct CancellationWake {
    queue: SyncQueue<TestTask>,
    woke: AtomicBool,
}

impl Wake for CancellationWake {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        assert!(
            !self.queue.has_queued_task(|_| true),
            "pending tasks must be removed before cancellation wakes the processor"
        );
        self.woke.store(true, Ordering::SeqCst);
    }
}

#[test]
fn cancel_all_removes_pending_tasks_before_waking_processor() {
    let (sender, receiver) = mpsc::channel(DEFAULT_BUFFER_SIZE);
    let queue = SyncQueue {
        sender: Arc::new(sender),
        state: Arc::new(Mutex::new(SyncQueueState {
            task_map: HashMap::new(),
            active_task_handle: None,
        })),
        mode: SyncQueueMode::PerTask,
    };
    let (blocker, _gate_tx) = gated_task(1);
    let running_rx =
        futures::executor::block_on(queue.enqueue_with_result(blocker, None, "running-task"));
    let queued_rx = futures::executor::block_on(queue.enqueue_with_result(
        ungated_task(2),
        None,
        "queued-task",
    ));
    let wake = Arc::new(CancellationWake {
        queue: queue.clone(),
        woke: AtomicBool::new(false),
    });
    let waker = Waker::from(wake.clone());
    let mut ctx = Context::from_waker(&waker);
    let mut processor = Box::pin(SyncQueue::process_queue(
        receiver,
        None,
        queue.state.clone(),
        None,
    ));
    assert!(processor.as_mut().poll(&mut ctx).is_pending());

    queue.cancel_all();

    assert!(wake.woke.load(Ordering::SeqCst));
    assert!(processor.as_mut().poll(&mut ctx).is_pending());
    assert!(futures::executor::block_on(running_rx).is_err());
    assert!(futures::executor::block_on(queued_rx).is_err());
}

/// A test task that has an identifier and can optionally block on a signal
/// before completing.
struct TestTask {
    id: u32,
    /// If set, the task waits for this signal before returning.
    gate: Option<oneshot::Receiver<()>>,
    started: Option<oneshot::Sender<()>>,
}

impl SyncQueueTaskTrait for TestTask {
    type Error = TestError;
    type Result = u32;
    type Fut = std::pin::Pin<Box<dyn Future<Output = Result<u32, TestError>> + Send>>;

    fn run(&mut self) -> Self::Fut {
        let id = self.id;
        let gate = self.gate.take();
        let started = self.started.take();
        Box::pin(async move {
            if let Some(started) = started {
                let _ = started.send(());
            }
            if let Some(gate) = gate {
                let _ = gate.await;
            }
            Ok(id)
        })
    }
}

fn create_queue() -> (SyncQueue<TestTask>, Arc<Background>) {
    let executor = Arc::new(Background::default());
    let queue = SyncQueue::new(&executor);
    (queue, executor)
}

fn ungated_task(id: u32) -> TestTask {
    TestTask {
        id,
        gate: None,
        started: None,
    }
}

fn gated_task(id: u32) -> (TestTask, oneshot::Sender<()>) {
    let (tx, rx) = oneshot::channel();
    (
        TestTask {
            id,
            gate: Some(rx),
            started: None,
        },
        tx,
    )
}

#[test]
fn has_queued_task_finds_matching_task() {
    let (queue, _executor) = create_queue();

    // Enqueue a blocking task to hold the processor so subsequent tasks stay queued.
    let (blocker, gate_tx) = gated_task(0);
    drop(futures::executor::block_on(
        queue.enqueue_with_result(blocker, None, "blocker"),
    ));

    // Enqueue the tasks we want to check.
    drop(futures::executor::block_on(queue.enqueue_with_result(
        ungated_task(1),
        None,
        "task-1",
    )));
    drop(futures::executor::block_on(queue.enqueue_with_result(
        ungated_task(2),
        None,
        "task-2",
    )));

    // Give the processor time to start executing the blocker.
    std::thread::sleep(Duration::from_millis(50));

    // Tasks 1 and 2 should be queued (not executing).
    assert!(queue.has_queued_task(|task| task.id == 1));
    assert!(queue.has_queued_task(|task| task.id == 2));
    assert!(!queue.has_queued_task(|task| task.id == 99));

    // Unblock so the test cleans up.
    let _ = gate_tx.send(());
}

#[test]
fn has_queued_task_does_not_match_executing_task() {
    let (queue, _executor) = create_queue();

    // Enqueue a task that will block — it will be picked up by the processor.
    let (blocker, gate_tx) = gated_task(1);
    drop(futures::executor::block_on(queue.enqueue_with_result(
        blocker,
        None,
        "blocking-task",
    )));

    // Give the background processor time to pick up the task.
    std::thread::sleep(Duration::from_millis(50));

    // The task should be executing (removed from the map), not queued.
    assert!(!queue.has_queued_task(|task| task.id == 1));

    let _ = gate_tx.send(());
}

#[test]
fn cancel_all_cancels_running_and_queued_tasks() {
    let (queue, _executor) = create_queue();

    // Enqueue a task that blocks — this will be the "running" task.
    let (mut blocker, _gate_tx) = gated_task(1);
    let (started_tx, started_rx) = oneshot::channel();
    blocker.started = Some(started_tx);
    let running_rx =
        futures::executor::block_on(queue.enqueue_with_result(blocker, None, "running-task"));

    // Enqueue a second task that will sit in the queue waiting.
    let queued_rx = futures::executor::block_on(queue.enqueue_with_result(
        ungated_task(2),
        None,
        "queued-task",
    ));

    futures::executor::block_on(started_rx).unwrap();

    // Cancel everything.
    queue.cancel_all();

    // Both receivers should resolve to Err(Canceled) since their senders
    // were dropped without sending a result.
    assert!(
        futures::executor::block_on(running_rx).is_err(),
        "running task receiver should be cancelled"
    );
    assert!(
        futures::executor::block_on(queued_rx).is_err(),
        "queued task receiver should be cancelled"
    );

    let next_rx = futures::executor::block_on(queue.enqueue_with_result(
        ungated_task(3),
        None,
        "after-cancellation",
    ));
    assert_eq!(futures::executor::block_on(next_rx).unwrap().unwrap(), 3);
}

fn create_streaming_queue() -> (SyncQueue<TestTask>, Arc<Background>) {
    let executor = Arc::new(Background::default());
    let queue = SyncQueue::new_streaming(&executor);
    (queue, executor)
}

#[test]
fn streaming_subscribe_receives_all_results() {
    let (queue, _executor) = create_streaming_queue();
    let mut rx1 = queue.subscribe();
    let mut rx2 = queue.subscribe();

    queue.enqueue(ungated_task(1), None, "task-1");
    queue.enqueue(ungated_task(2), None, "task-2");

    // Both receivers should get both results.
    let r1_a = futures::executor::block_on(rx1.next()).unwrap();
    let r1_b = futures::executor::block_on(rx1.next()).unwrap();
    let r2_a = futures::executor::block_on(rx2.next()).unwrap();
    let r2_b = futures::executor::block_on(rx2.next()).unwrap();

    assert_eq!(*r1_a.unwrap(), 1);
    assert_eq!(*r1_b.unwrap(), 2);
    assert_eq!(*r2_a.unwrap(), 1);
    assert_eq!(*r2_b.unwrap(), 2);
}

#[test]
#[should_panic(expected = "subscribe() called on a per-task queue")]
fn subscribe_panics_on_per_task_queue() {
    let (queue, _executor) = create_queue();
    let _ = queue.subscribe();
}

#[test]
#[should_panic(expected = "enqueue() called on a per-task queue")]
fn enqueue_panics_on_per_task_queue() {
    let (queue, _executor) = create_queue();
    queue.enqueue(ungated_task(1), None, "task-1");
}

#[test]
#[should_panic(expected = "enqueue_with_result() called on a streaming queue")]
fn enqueue_with_result_panics_on_streaming_queue() {
    let (queue, _executor) = create_streaming_queue();
    // Use drop() instead of `let _ =` to satisfy clippy::let_underscore_future.
    // The test panics inside enqueue_with_result before this value is used.
    drop(futures::executor::block_on(queue.enqueue_with_result(
        ungated_task(1),
        None,
        "task-1",
    )));
}

#[test]
fn streaming_cancel_all_clears_queued_tasks() {
    let (queue, _executor) = create_streaming_queue();
    let _rx = queue.subscribe();

    // Enqueue a blocking task so subsequent tasks stay queued.
    let (blocker, _gate_tx) = gated_task(0);
    queue.enqueue(blocker, None, "blocker");
    queue.enqueue(ungated_task(1), None, "task-1");

    // Give the processor time to start the blocker.
    std::thread::sleep(Duration::from_millis(50));

    assert!(queue.has_queued_task(|task| task.id == 1));
    queue.cancel_all();
    assert!(!queue.has_queued_task(|task| task.id == 1));
}
