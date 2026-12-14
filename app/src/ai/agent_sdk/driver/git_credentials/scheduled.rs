use warp_graphql::queries::task_restricted_git_credentials::TaskGitCredentialProvider as Provider;

use super::{
    AIClient, Duration, GIT_CREDENTIALS_REFRESH_BACKOFF, GIT_CREDENTIALS_REFRESH_INTERVAL,
    GITHUB_HOST, GitCredential, Instant, OsStr, OsString, TaskGitCredentialsError,
    TaskGitCredentialsResponse, apply_refreshed_credentials, credentials_for_bootstrap,
    ensure_workload_token_available, is_retryable,
};

// The server's refresh threshold is strict. Jitter spreads concurrent sandboxes beyond it.
const BOUNDARY_MARGIN: Duration = Duration::from_secs(5);
const GITHUB: &[Provider] = &[Provider::Github];
const OTHER_FORGES: &[Provider] = &[
    Provider::Gitlab,
    Provider::AzureDevops,
    Provider::CodeStorage,
];

pub(crate) struct GitHubRefreshSeed {
    token: String,
    boundary: Instant,
}

pub(crate) fn hosted_schedule_supported() -> bool {
    #[cfg(not(target_family = "wasm"))]
    {
        use warp_isolation_platform::IsolationPlatformType;
        matches!(
            warp_isolation_platform::detect(),
            Some(IsolationPlatformType::Namespace | IsolationPlatformType::DockerSandbox)
        )
    }
    #[cfg(target_family = "wasm")]
    false
}

pub(crate) fn overrides_github_auth(get_env: impl Fn(&OsStr) -> Option<OsString>) -> bool {
    ["GH_TOKEN", "GITHUB_TOKEN", "GH_CONFIG_DIR"]
        .into_iter()
        .any(|key| get_env(OsStr::new(key)).is_some_and(|value| !value.is_empty()))
}

fn github_token(credentials: &[GitCredential]) -> Option<&str> {
    credentials
        .iter()
        .find(|credential| credential.host == GITHUB_HOST)
        .map(|credential| credential.token.as_str())
        .filter(|token| !token.is_empty() && !token.contains(['\n', '\r', '@', '/']))
}

struct FetchedCredentials {
    response: TaskGitCredentialsResponse,
    github_boundary: Option<Instant>,
}

async fn fetch(
    task_id: &str,
    ai_client: &dyn AIClient,
    accepts_partial: bool,
    use_factory_repositories: bool,
    request_schedule: bool,
    providers: Option<&[Provider]>,
) -> Result<Option<FetchedCredentials>, TaskGitCredentialsError> {
    ensure_workload_token_available()?;
    let workload_token =
        warp_isolation_platform::issue_workload_token(Some(Duration::from_secs(5 * 60)))
            .await
            .map_err(|error| TaskGitCredentialsError::Request(error.into()))?
            .token;
    if request_schedule {
        if let Some(scheduled) = ai_client
            .get_scheduled_task_git_credentials(
                task_id.to_owned(),
                workload_token.clone(),
                accepts_partial,
                use_factory_repositories,
                providers.map(<[Provider]>::to_vec),
            )
            .await?
        {
            let received_at = Instant::now();
            return Ok(Some(FetchedCredentials {
                response: scheduled.response,
                github_boundary: scheduled
                    .github_refresh_after
                    .map(|delay| received_at + delay),
            }));
        }
        // Do not widen a selected-provider request when a server lacks the scheduled query.
        if providers.is_some() {
            return Ok(None);
        }
    }
    let response = ai_client
        .get_task_git_credentials(
            task_id.to_owned(),
            workload_token,
            accepts_partial,
            use_factory_repositories,
        )
        .await?;
    Ok(Some(FetchedCredentials {
        response,
        github_boundary: None,
    }))
}

pub(crate) async fn fetch_bootstrap_credentials(
    task_id: &str,
    ai_client: &dyn AIClient,
    use_factory_repositories: bool,
) -> Result<(Vec<GitCredential>, Option<GitHubRefreshSeed>), TaskGitCredentialsError> {
    let fetched = fetch(
        task_id,
        ai_client,
        false,
        use_factory_repositories,
        hosted_schedule_supported() && !overrides_github_auth(|key| std::env::var_os(key)),
        None,
    )
    .await?
    .expect("unselected credential requests support the legacy fallback");
    let credentials =
        credentials_for_bootstrap(fetched.response).map_err(TaskGitCredentialsError::Request)?;
    let seed = fetched.github_boundary.and_then(|boundary| {
        Some(GitHubRefreshSeed {
            token: github_token(&credentials)?.to_owned(),
            boundary,
        })
    });
    Ok((credentials, seed))
}

struct Cadence {
    next: Instant,
    retries: usize,
}

impl Cadence {
    fn new(next: Instant) -> Self {
        Self { next, retries: 0 }
    }

    fn finish_attempt(&mut self, now: Instant, retry: bool) {
        if retry && let Some(delay) = GIT_CREDENTIALS_REFRESH_BACKOFF.get(self.retries) {
            self.next = now + *delay;
            self.retries += 1;
        } else {
            if retry {
                log::warn!("Git credential refresh exhausted its retries");
            }
            *self = Self::new(now + GIT_CREDENTIALS_REFRESH_INTERVAL);
        }
    }
}

struct GitHubCadence {
    token: String,
    cadence: Cadence,
}

impl GitHubCadence {
    fn new(seed: GitHubRefreshSeed, jitter: Duration) -> Self {
        Self {
            token: seed.token,
            cadence: Cadence::new(seed.boundary + BOUNDARY_MARGIN + jitter),
        }
    }

    fn accept(
        &mut self,
        token: Option<String>,
        boundary: Option<Instant>,
        now: Instant,
        jitter: Duration,
    ) -> bool {
        if let Some(token) = token {
            let changed = token != self.token;
            self.token = token;
            if changed && let Some(boundary) = boundary.filter(|boundary| *boundary > now) {
                self.cadence = Cadence::new(boundary + BOUNDARY_MARGIN + jitter);
                return true;
            }
        }
        false
    }
}

fn next_refresh(
    github: Option<&GitHubCadence>,
    other: &Cadence,
) -> (Instant, Option<&'static [Provider]>) {
    match github {
        Some(github) if github.cadence.next <= other.next => (github.cadence.next, Some(GITHUB)),
        Some(_) => (other.next, Some(OTHER_FORGES)),
        None => (other.next, None),
    }
}

pub(super) async fn refresh_loop(
    task_id: &str,
    ai_client: &dyn AIClient,
    use_factory_repositories: bool,
    seed: Option<GitHubRefreshSeed>,
) -> Result<(), TaskGitCredentialsError> {
    let jitter = Duration::from_secs(1 + u64::from(rand::random::<u32>() % 15));
    let mut github = seed.map(|seed| GitHubCadence::new(seed, jitter));
    let mut other = Cadence::new(Instant::now() + GIT_CREDENTIALS_REFRESH_INTERVAL);
    loop {
        let (next, providers) = next_refresh(github.as_ref(), &other);
        let github_due = providers == Some(GITHUB);
        warpui::r#async::Timer::after(next.saturating_duration_since(Instant::now())).await;
        let fetched = fetch(
            task_id,
            ai_client,
            true,
            use_factory_repositories,
            true,
            providers,
        )
        .await;
        let (token, boundary, complete, retry) = match fetched {
            Ok(Some(mut fetched)) => {
                let token = github_token(&fetched.response.credentials).map(str::to_owned);
                if (github_due && token.is_none()) || (github.is_some() && !github_due) {
                    fetched
                        .response
                        .credentials
                        .retain(|credential| credential.host != GITHUB_HOST);
                }
                match apply_refreshed_credentials(fetched.response) {
                    Ok(complete) => (token, fetched.github_boundary, complete, !complete),
                    Err(error) => {
                        log::warn!("Could not write refreshed git credentials: {error:#}");
                        (None, None, false, true)
                    }
                }
            }
            Ok(None) => {
                // Mixed server versions can temporarily lose provider selection. The next
                // unselected request uses the same schema fallback as bootstrap.
                github = None;
                other = Cadence::new(next);
                continue;
            }
            Err(error) => {
                log::warn!("Could not fetch refreshed git credentials");
                (None, None, false, is_retryable(&error))
            }
        };
        let now = Instant::now();
        if github_due {
            let github = github
                .as_mut()
                .expect("the selected GitHub deadline exists");
            if !(complete && github.accept(token, boundary, now, jitter)) {
                github.cadence.finish_attempt(now, retry || complete);
            }
        } else {
            if github.is_none()
                && let (Some(token), Some(boundary)) = (token, boundary)
            {
                github = Some(GitHubCadence::new(
                    GitHubRefreshSeed { token, boundary },
                    jitter,
                ));
            }
            other.finish_attempt(now, retry);
        }
    }
}

#[cfg(test)]
#[path = "scheduled_tests.rs"]
mod tests;
