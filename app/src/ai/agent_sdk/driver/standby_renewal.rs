use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, bail, ensure};
use chrono::{DateTime, Utc};
use futures::future::BoxFuture;
use futures::stream::FuturesUnordered;
use futures::{FutureExt as _, StreamExt as _};
use warpui::r#async::Timer;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const EXIT_MARGIN: Duration = Duration::from_secs(15);
const BACKOFF: [Duration; 3] = [
    Duration::from_secs(15),
    Duration::from_secs(30),
    Duration::from_secs(60),
];

#[derive(Clone, Copy)]
pub(crate) enum CredentialFamily {
    Git,
    Aws,
    ManagedMcp,
}

impl CredentialFamily {
    fn as_str(self) -> &'static str {
        match self {
            Self::Git => "git",
            Self::Aws => "aws",
            Self::ManagedMcp => "managed_mcp",
        }
    }
}

#[derive(Clone)]
pub(crate) struct Clock {
    pub(crate) now: Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>,
    pub(crate) sleep: Arc<dyn Fn(Duration) -> BoxFuture<'static, ()> + Send + Sync>,
}

impl Default for Clock {
    fn default() -> Self {
        Self {
            now: Arc::new(Utc::now),
            sleep: Arc::new(|duration| {
                async move {
                    Timer::after(duration).await;
                }
                .boxed()
            }),
        }
    }
}

#[derive(Clone)]
pub(crate) struct Registration {
    sender: async_channel::Sender<BoxFuture<'static, Result<()>>>,
    pub(crate) deadline: DateTime<Utc>,
    pub(crate) assignment_margin: Duration,
}

impl Registration {
    pub(crate) fn register(&self, renewal: BoxFuture<'static, Result<()>>) -> Result<()> {
        self.sender
            .try_send(renewal)
            .map_err(|_| anyhow::anyhow!("Standby credential supervisor is closed"))
    }
}

pub(crate) fn registry(
    deadline: DateTime<Utc>,
    assignment_margin: Duration,
) -> (Registration, impl Future<Output = Result<()>>) {
    let (sender, receiver) = async_channel::unbounded();
    let registration = Registration {
        sender,
        deadline,
        assignment_margin,
    };
    let supervise = async move {
        let mut renewals = FuturesUnordered::new();
        loop {
            futures::select_biased! {
                result = renewals.next().fuse() => {
                    if let Some(result) = result {
                        result?;
                        bail!("Standby credential renewal ended");
                    }
                    let renewal = receiver.recv().await
                        .map_err(|_| anyhow::anyhow!("Standby credential registry closed"))?;
                    renewals.push(renewal);
                },
                renewal = receiver.recv().fuse() => {
                    renewals.push(renewal.map_err(|_| anyhow::anyhow!("Standby credential registry closed"))?);
                },
            }
        }
    };
    (registration, supervise)
}

#[derive(Clone, Copy)]
struct Schedule {
    refresh_at: DateTime<Utc>,
    safe_until: DateTime<Utc>,
}

impl Schedule {
    fn issued(now: DateTime<Utc>, expires_at: DateTime<Utc>, margin: Duration) -> Result<Self> {
        let lifetime = (expires_at - now).to_std().unwrap_or_default();
        let floor = margin + EXIT_MARGIN;
        let lead = (lifetime / 5)
            .clamp(Duration::from_secs(3 * 60), Duration::from_secs(10 * 60))
            .max(floor + REQUEST_TIMEOUT);
        ensure!(
            lifetime > lead + REQUEST_TIMEOUT,
            "Issued standby credential has insufficient remaining lifetime"
        );
        Ok(Self {
            refresh_at: expires_at - lead,
            safe_until: expires_at - floor,
        })
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn renew<T>(
    family: CredentialFamily,
    initial_expiry: DateTime<Utc>,
    registration: &Registration,
    clock: &Clock,
    mut fetch: impl FnMut() -> BoxFuture<'static, Result<T>>,
    expiry: impl Fn(&T) -> Result<DateTime<Utc>>,
    mut install: impl FnMut(T) -> Result<()>,
    is_transient: impl Fn(&anyhow::Error) -> bool,
) -> Result<()> {
    let mut expires_at = initial_expiry;
    loop {
        if expires_at >= registration.deadline {
            return futures::future::pending().await;
        }
        let schedule = Schedule::issued((clock.now)(), expires_at, registration.assignment_margin)?;
        (clock.sleep)(
            (schedule.refresh_at - (clock.now)())
                .to_std()
                .unwrap_or_default(),
        )
        .await;
        let mut attempt = 0;
        loop {
            let remaining = (schedule.safe_until - (clock.now)())
                .to_std()
                .unwrap_or_default();
            ensure!(
                !remaining.is_zero(),
                "Standby credential renewal safety window closed"
            );
            let timeout = (clock.sleep)(REQUEST_TIMEOUT.min(remaining)).fuse();
            let fetched = fetch().fuse();
            futures::pin_mut!(timeout, fetched);
            let result = futures::select_biased! {
                () = timeout => Err(std::io::Error::from(std::io::ErrorKind::TimedOut).into()),
                result = fetched => result,
            };
            match result {
                Ok(value) => {
                    ensure!(
                        (clock.now)() < schedule.safe_until,
                        "Standby credential renewal arrived outside its safety window"
                    );
                    let replacement_expiry = expiry(&value)?;
                    Schedule::issued((clock.now)(), replacement_expiry, registration.assignment_margin)?;
                    install(value)?;
                    expires_at = replacement_expiry;
                    tracing::info!(credential_family = family.as_str(), outcome = "renewed", "Standby credential renewal");
                    break;
                }
                Err(error) if crate::server::server_api::prewarmed_sandbox::is_prewarmed_sandbox_unavailable(&error) => {
                    (clock.sleep)((schedule.safe_until - (clock.now)()).to_std().unwrap_or_default()).await;
                    bail!("Standby credential renewal safety window closed after configuration became unavailable");
                }
                Err(error) if is_transient(&error) => {
                    let delay = BACKOFF[attempt.min(BACKOFF.len() - 1)];
                    attempt += 1;
                    ensure!(
                        delay + REQUEST_TIMEOUT < (schedule.safe_until - (clock.now)()).to_std().unwrap_or_default(),
                        "Standby credential renewal exhausted its safety window"
                    );
                    tracing::warn!(credential_family = family.as_str(), outcome = "retry", "Standby credential renewal");
                    (clock.sleep)(delay).await;
                }
                Err(_) => bail!("Standby credential renewal was rejected"),
            }
        }
    }
}

#[cfg(test)]
#[path = "standby_renewal_tests.rs"]
mod tests;
