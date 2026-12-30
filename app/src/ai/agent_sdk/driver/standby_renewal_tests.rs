use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use chrono::TimeDelta;
use futures::channel::oneshot;
use futures::executor::LocalPool;
use futures::task::LocalSpawnExt as _;

use super::*;

struct ClockState {
    now: DateTime<Utc>,
    sleeps: Vec<(DateTime<Utc>, oneshot::Sender<()>)>,
}

#[test]
fn repeated_renewal_keeps_credentials_usable_for_twelve_hours_on_both_hosts() {
    for margin in [
        Duration::from_secs(30),
        Duration::from_secs(60),
        Duration::from_secs(120),
        Duration::from_secs(300),
    ] {
        let clock = TestClock::new();
        let mut pool = LocalPool::new();
        let deadline = clock.now() + TimeDelta::hours(12);
        let initial_expiry = clock.now() + TimeDelta::minutes(10);
        let (registration, _supervisor) = registry(deadline, margin);
        let installed_expiry = Arc::new(Mutex::new(initial_expiry));
        let recorded_expiry = installed_expiry.clone();
        let replacements = Arc::new(AtomicUsize::new(0));
        let counted = replacements.clone();
        let test_clock = clock.clone();
        pool.spawner()
            .spawn_local(async move {
                let issuer_clock = test_clock.clone();
                renew(
                    CredentialFamily::Git,
                    initial_expiry,
                    &registration,
                    &test_clock.clock(),
                    move || {
                        futures::future::ready(Ok(issuer_clock.now() + TimeDelta::minutes(10)))
                            .boxed()
                    },
                    |expiry| Ok(*expiry),
                    move |expiry| {
                        *recorded_expiry.lock().unwrap() = expiry;
                        counted.fetch_add(1, Ordering::SeqCst);
                        Ok(())
                    },
                    |_| false,
                )
                .await
                .unwrap();
            })
            .unwrap();
        pool.run_until_stalled();

        while clock.now() < deadline - margin - Duration::from_secs(15) {
            clock.advance(5);
            pool.run_until_stalled();
            assert!(
                *installed_expiry.lock().unwrap() >= clock.now() + margin + Duration::from_secs(15)
            );
        }

        assert!(replacements.load(Ordering::SeqCst) > 1);
        assert!(*installed_expiry.lock().unwrap() >= deadline);
    }
}

#[derive(Clone)]
struct TestClock(Arc<Mutex<ClockState>>);

impl TestClock {
    fn new() -> Self {
        Self(Arc::new(Mutex::new(ClockState {
            now: DateTime::from_timestamp(1_800_000_000, 0).unwrap(),
            sleeps: Vec::new(),
        })))
    }

    fn now(&self) -> DateTime<Utc> {
        self.0.lock().unwrap().now
    }

    fn clock(&self) -> Clock {
        let now = self.clone();
        let sleep = self.clone();
        Clock {
            now: Arc::new(move || now.now()),
            sleep: Arc::new(move |duration| {
                let (sender, receiver) = oneshot::channel();
                let mut state = sleep.0.lock().unwrap();
                let deadline = state.now + duration;
                if duration.is_zero() {
                    sender.send(()).unwrap();
                } else {
                    state.sleeps.push((deadline, sender));
                }
                async move {
                    let _ = receiver.await;
                }
                .boxed()
            }),
        }
    }

    fn advance(&self, seconds: i64) {
        let mut state = self.0.lock().unwrap();
        state.now += TimeDelta::seconds(seconds);
        let now = state.now;
        for (deadline, sender) in std::mem::take(&mut state.sleeps) {
            if deadline <= now {
                let _ = sender.send(());
            } else if !sender.is_canceled() {
                state.sleeps.push((deadline, sender));
            }
        }
    }
}

#[test]
fn refresh_lead_tracks_issuer_lifetime_and_assignment_margin() {
    let now = TestClock::new().now();
    let hosted_reduced =
        Schedule::issued(now, now + TimeDelta::minutes(10), Duration::from_secs(30)).unwrap();
    assert_eq!(hosted_reduced.refresh_at, now + TimeDelta::minutes(7));
    assert_eq!(hosted_reduced.safe_until, now + TimeDelta::seconds(555));
    let self_hosted_reduced =
        Schedule::issued(now, now + TimeDelta::minutes(10), Duration::from_secs(60)).unwrap();
    assert_eq!(self_hosted_reduced.refresh_at, now + TimeDelta::minutes(7));
    assert_eq!(
        self_hosted_reduced.safe_until,
        now + TimeDelta::seconds(525)
    );
    let short =
        Schedule::issued(now, now + TimeDelta::minutes(10), Duration::from_secs(300)).unwrap();
    assert_eq!(short.refresh_at, now + TimeDelta::seconds(265));
    assert_eq!(short.safe_until, now + TimeDelta::seconds(285));
    let default =
        Schedule::issued(now, now + TimeDelta::minutes(30), Duration::from_secs(120)).unwrap();
    assert_eq!(default.refresh_at, now + TimeDelta::minutes(24));
    let long = Schedule::issued(now, now + TimeDelta::hours(2), Duration::from_secs(300)).unwrap();
    assert_eq!(long.refresh_at, now + TimeDelta::minutes(110));
    let longest =
        Schedule::issued(now, now + TimeDelta::hours(12), Duration::from_secs(300)).unwrap();
    assert_eq!(longest.refresh_at, now + TimeDelta::minutes(710));
    assert!(
        Schedule::issued(now, now + TimeDelta::seconds(355), Duration::from_secs(300)).is_err()
    );
}

#[test]
fn renewal_installs_replacement_then_stops_fetching_when_it_outlives_standby() {
    let clock = TestClock::new();
    let mut pool = LocalPool::new();
    let deadline = clock.now() + TimeDelta::hours(2);
    let (registration, _supervisor) = registry(deadline, Duration::from_secs(300));
    let installed = Arc::new(Mutex::new(None));
    let recorded = installed.clone();
    let test_clock = clock.clone();
    pool.spawner()
        .spawn_local(async move {
            renew(
                CredentialFamily::Git,
                test_clock.now() + TimeDelta::minutes(30),
                &registration,
                &test_clock.clock(),
                move || futures::future::ready(Ok(deadline)).boxed(),
                |expiry| Ok(*expiry),
                move |expiry| {
                    *recorded.lock().unwrap() = Some(expiry);
                    Ok(())
                },
                |_| false,
            )
            .await
            .unwrap();
        })
        .unwrap();
    pool.run_until_stalled();
    clock.advance(1439);
    pool.run_until_stalled();
    assert_eq!(*installed.lock().unwrap(), None);
    clock.advance(1);
    pool.run_until_stalled();
    assert_eq!(*installed.lock().unwrap(), Some(deadline));
    clock.advance(7200);
    pool.run_until_stalled();
    assert_eq!(*installed.lock().unwrap(), Some(deadline));
}

#[test]
fn transient_failure_retries_before_installing_replacement() {
    let clock = TestClock::new();
    let mut pool = LocalPool::new();
    let deadline = clock.now() + TimeDelta::hours(12);
    let (registration, _supervisor) = registry(deadline, Duration::from_secs(120));
    let attempts = Arc::new(AtomicUsize::new(0));
    let counted = attempts.clone();
    let installed = Arc::new(Mutex::new(None));
    let recorded = installed.clone();
    let test_clock = clock.clone();
    pool.spawner()
        .spawn_local(async move {
            renew(
                CredentialFamily::Aws,
                test_clock.now() + TimeDelta::hours(1),
                &registration,
                &test_clock.clock(),
                move || {
                    let result = if counted.fetch_add(1, Ordering::SeqCst) == 0 {
                        Err(std::io::Error::from(std::io::ErrorKind::TimedOut).into())
                    } else {
                        Ok(deadline)
                    };
                    futures::future::ready(result).boxed()
                },
                |expiry| Ok(*expiry),
                move |expiry| {
                    *recorded.lock().unwrap() = Some(expiry);
                    Ok(())
                },
                |_| true,
            )
            .await
            .unwrap();
        })
        .unwrap();
    pool.run_until_stalled();
    clock.advance(3000);
    pool.run_until_stalled();
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
    assert_eq!(*installed.lock().unwrap(), None);
    clock.advance(15);
    pool.run_until_stalled();
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    assert_eq!(*installed.lock().unwrap(), Some(deadline));
}

#[test]
fn hung_request_exits_before_assignment_safety_floor() {
    let clock = TestClock::new();
    let mut pool = LocalPool::new();
    let (registration, _supervisor) =
        registry(clock.now() + TimeDelta::hours(2), Duration::from_secs(300));
    let result = Arc::new(Mutex::new(None));
    let recorded = result.clone();
    let test_clock = clock.clone();
    pool.spawner()
        .spawn_local(async move {
            let outcome = renew::<DateTime<Utc>>(
                CredentialFamily::ManagedMcp,
                test_clock.now() + TimeDelta::minutes(10),
                &registration,
                &test_clock.clock(),
                || futures::future::pending().boxed(),
                |expiry| Ok(*expiry),
                |_| panic!("timed-out credential must not be installed"),
                |_| true,
            )
            .await;
            *recorded.lock().unwrap() = Some(outcome.is_err());
        })
        .unwrap();
    pool.run_until_stalled();
    clock.advance(265);
    pool.run_until_stalled();
    clock.advance(20);
    pool.run_until_stalled();
    assert_eq!(*result.lock().unwrap(), Some(true));
}

#[test]
fn registry_polls_late_registrations_and_drops_pending_requests() {
    let now = TestClock::new().now();
    let (registration, supervisor) = registry(now + TimeDelta::hours(12), Duration::from_secs(120));
    let polled = Arc::new(AtomicUsize::new(0));
    let recorded = polled.clone();
    let (sender, receiver) = oneshot::channel::<()>();
    let mut supervisor = Box::pin(supervisor);
    assert!(supervisor.as_mut().now_or_never().is_none());
    registration
        .register(
            async move {
                recorded.fetch_add(1, Ordering::SeqCst);
                let _ = receiver.await;
                Ok(())
            }
            .boxed(),
        )
        .unwrap();
    assert!(supervisor.as_mut().now_or_never().is_none());
    assert_eq!(polled.load(Ordering::SeqCst), 1);
    drop(supervisor);
    assert!(sender.is_canceled());
    assert!(
        registration
            .register(futures::future::pending().boxed())
            .is_err()
    );
}
