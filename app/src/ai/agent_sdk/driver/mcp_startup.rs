//! Shared MCP startup for normal runs and standby preparation, with bounded readiness waits.
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::future::Future;
use std::mem;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ai_types::AmbientAgentTaskId;
use chrono::{DateTime, Utc};
use cloud_object_models::{HarnessModelConfig, JSONMCPServer, JSONTransportType, MCPServerState};
use futures::FutureExt as _;
use futures::channel::oneshot;
use futures::future::{self, Either};
use handlebars::get_arguments;
use instant::Instant;
use itertools::Itertools as _;
use oneshot::Canceled;
use uuid::Uuid;
use warp_cli::agent::Harness;
use warp_cli::mcp::MCPSpec;
use warp_cli::{
    OZ_RUN_ID_ENV, SERVER_ROOT_URL_OVERRIDE_ENV, SESSION_SHARING_SERVER_URL_OVERRIDE_ENV,
    WS_SERVER_URL_OVERRIDE_ENV,
};
use warp_core::execution_mode::AppExecutionMode;
use warp_features::FeatureFlag;
use warp_graphql::mutations::create_managed_mcp_client_config::CreateManagedMcpClientConfigOutput;
use warp_managed_secrets::ManagedSecretValue;
use warp_server_auth::auth_state::AuthStateProvider;
use warp_server_auth::credentials::Credentials;
use warp_server_client::base_client::AMBIENT_WORKLOAD_TOKEN_HEADER;
use warpui::r#async::{FutureExt as _, TimeoutError};
use warpui::{AppContext, Entity, ModelContext, ModelHandle, ModelSpawner, SingletonEntity};

use super::git_credentials::RunGitHubCredentialMode;
use super::harness::{HarnessMcpSettings, ResolvedMCPServers};
use super::managed_mcp_refresh::{self, ManagedMcpLease, ManagedMcpRefresh};
use super::{AgentDriver, AgentDriverError, git_credentials};
use crate::ai::agent_sdk::retry::{is_transient_graphql_or_http_error, with_bounded_retry_using};
use crate::ai::agent_sdk::setup_observability::{
    SetupClientEventReporter, SetupStep, SetupTimestamp,
};
use crate::ai::blocklist::{BlocklistAIPermissions, video_recording_enabled};
use crate::ai::mcp::file_based_manager::{FileBasedMCPManager, FileBasedMCPManagerEvent};
use crate::ai::mcp::parsing::{ParsedTemplatableMCPServerResult, normalize_mcp_json, resolve_json};
use crate::ai::mcp::templatable_manager::TemplatableMCPServerManagerEvent;
use crate::ai::mcp::{
    TemplatableMCPServerInstallation, TemplatableMCPServerManager, VariableType, VariableValue,
    builtin,
};
use crate::server::server_api::ServerApiProvider;
use crate::server::server_api::ai::{AgentRunClientMcpWait, TaskStatusUpdate};
use crate::server::server_api::managed_mcp::ManagedMcpClient;

/// Default readiness timeout when driver options do not supply an override.
pub(crate) const MCP_SERVER_STARTUP_TIMEOUT: Duration = Duration::from_secs(20);
/// Bounds the wait for standby MCP servers to stop before an assignment restarts them.
const MCP_SERVER_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(20);
/// A transient warp-server 5xx during managed MCP resolution otherwise fails the whole run,
/// so this needs a larger budget than the shared
/// [`crate::server::retry_strategies::MAX_ATTEMPTS`] default (~2s), which is too short
/// to ride out even a brief backend blip. Against the shared exponential backoff schedule
/// (500ms, 1s, 2s, 4s, 8s), 6 attempts sum to ~15.5s nominal (~20s with jitter): more than
/// double the shortest fully-failed window observed in a real incident (a 503 storm from
/// dying Cloud Run instances, ~6s with zero successful responses inside a ~30s degraded-
/// capacity period), while staying well under the ~35s a run had before it was marked
/// FAILED in that incident.
const MANAGED_MCP_RESOLVE_MAX_ATTEMPTS: usize = 6;
const MANAGED_MCP_RESOLVE_BATCH_SIZE: usize = 50;

/// Fixed namespace for [`ephemeral_mcp_installation_id`]. Arbitrary; never reused.
const EPHEMERAL_MCP_INSTALLATION_NAMESPACE: Uuid = Uuid::from_bytes([
    0xf9, 0x79, 0x1a, 0x88, 0xff, 0xb7, 0x41, 0x88, 0xa6, 0x39, 0xa7, 0x2d, 0xf2, 0x94, 0x22, 0x3f,
]);

/// Installation id for an ephemeral MCP server (well-known sentinel or non-local
/// managed MCP UUID) resolved from a managed MCP client config.
///
/// With `task_id` (ambient/cloud runs), the id is deterministic: hashing run id +
/// spec token + server name means a rebuilt sandbox re-resolves the same server to
/// the same id. Ids can persist in the model's conversation history across a
/// rebuild; a random id would go stale and fail as "MCP server not found".
///
/// Without `task_id` (local sessions; no rebuilds), ids stay random: hashing only
/// the spec token would collide across concurrent conversations in the same
/// process, since `TemplatableMCPServerManager` keys installations by this id
/// process-wide.
fn ephemeral_mcp_installation_id(
    task_id: Option<AmbientAgentTaskId>,
    spec_token: &str,
    server_name: &str,
) -> Uuid {
    match task_id {
        Some(task_id) => Uuid::new_v5(
            &EPHEMERAL_MCP_INSTALLATION_NAMESPACE,
            format!("{task_id}:{spec_token}:{server_name}").as_bytes(),
        ),
        None => Uuid::new_v4(),
    }
}

/// Warn that an MCP server's `{{secret_name}}` references resolved to nothing.
/// Logs secret names only; resolved values must never reach a log line.
fn log_unresolved_secret_refs(
    installation: &TemplatableMCPServerInstallation,
    unresolved_secret_names: &[String],
) {
    if unresolved_secret_names.is_empty() {
        return;
    }
    log::warn!(
        "MCP server '{}' references secret(s) that are not available to this run: {}. \
         Check that each secret exists and is attached to this agent or run.",
        installation.templatable_mcp_server().name,
        unresolved_secret_names.join(", ")
    );
}

/// Separates existing MCP installations from temporary installations that setup must create.
#[derive(Debug, Default)]
struct ResolvedMcpSpecs {
    local_uuids: Vec<Uuid>,
    ephemeral_installations: Vec<TemplatableMCPServerInstallation>,
    unrefreshable_managed_credentials: Vec<String>,
    /// The expiring credentials among `ephemeral_installations`.
    leases: Vec<ManagedMcpLease>,
}

enum ResolvedMcpSpec {
    LocalUuid(Uuid),
    EphemeralInstallations(Vec<TemplatableMCPServerInstallation>),
    /// Installations resolved from a managed MCP client config, with the leases of the
    /// credentials that config issued.
    ManagedInstallations {
        installations: Vec<TemplatableMCPServerInstallation>,
        leases: Vec<ManagedMcpLease>,
        unrefreshable_credential: bool,
    },
    Skipped,
}

impl ResolvedMcpSpec {
    fn managed(
        config: &CreateManagedMcpClientConfigOutput,
        installations: Vec<TemplatableMCPServerInstallation>,
        warp_id: &str,
    ) -> Self {
        let leases = managed_mcp_refresh::leases_for_installations(config, &installations, warp_id);
        let carries_credential =
            config.authorization_header_value.is_some() || config.expires_at.is_some();
        let unrefreshable_credential =
            carries_credential && (leases.is_empty() || leases.len() != installations.len());
        Self::ManagedInstallations {
            installations,
            leases,
            unrefreshable_credential,
        }
    }
}

enum PreparedMcpSpec {
    Resolved(ResolvedMcpSpec),
    Managed {
        uid: String,
        required_uuid: Option<Uuid>,
    },
}

/// Why an [`await_model_event`] wait resolved without a value.
#[derive(Debug)]
enum ModelEventWaitError {
    /// The subscription was torn down before the predicate matched.
    SubscriptionDropped,
    TimedOut,
}

const MAX_REPORTED_MCP_WAITS: usize = 64;

struct McpWaitTiming {
    reporter: SetupClientEventReporter,
    start: SetupTimestamp,
    observations: Mutex<McpWaitObservations>,
}

struct McpWaitObservations {
    failed: bool,
    waits: Vec<AgentRunClientMcpWait>,
}

impl McpWaitTiming {
    fn begin(
        driver: &AgentDriver,
        ids: impl Iterator<Item = Uuid>,
        required: bool,
        ctx: &ModelContext<AgentDriver>,
    ) -> Option<Arc<Self>> {
        let task_id = driver.task_id?;
        let waits = ids
            .k_smallest(MAX_REPORTED_MCP_WAITS)
            .map(|installation_id| AgentRunClientMcpWait {
                installation_id,
                required,
                latency_ms: 0,
                outcome: "",
            })
            .collect();
        Some(Arc::new(Self {
            reporter: SetupClientEventReporter::new(
                task_id,
                ServerApiProvider::as_ref(ctx).get_ai_client(),
                ctx.background_executor(),
            ),
            start: SetupTimestamp::now(),
            observations: Mutex::new(McpWaitObservations {
                failed: false,
                waits,
            }),
        }))
    }

    fn record(&self, id: Uuid, outcome: &'static str) {
        let Ok(mut observations) = self.observations.lock() else {
            return;
        };
        observations.failed |= outcome == "failed";
        if let Some(wait) = observations
            .waits
            .iter_mut()
            .find(|wait| wait.installation_id == id)
        {
            wait.latency_ms = self.start.elapsed_ms(SetupTimestamp::now());
            wait.outcome = outcome;
        }
    }

    fn finish(&self, event: &'static str, result: &Result<(), ModelEventWaitError>) {
        let Ok(mut observations) = self.observations.lock() else {
            return;
        };
        let finish = SetupTimestamp::now();
        let pending_outcome = match result {
            Ok(()) => None,
            Err(ModelEventWaitError::TimedOut) => Some("timeout"),
            Err(ModelEventWaitError::SubscriptionDropped) => Some("dropped"),
        };
        observations.waits.retain_mut(|wait| {
            if !wait.outcome.is_empty() {
                return true;
            }
            if let Some(outcome) = pending_outcome {
                wait.latency_ms = self.start.elapsed_ms(finish);
                wait.outcome = outcome;
                return true;
            }
            false
        });
        let is_error = result.is_err() || observations.failed;
        let waits = mem::take(&mut observations.waits);
        drop(observations);
        self.reporter
            .post_timing(event, self.start, finish, is_error, None, waits);
    }
}

/// Resolves with the first value `on_event` produces for an event from `handle`, or an
/// error once `timeout` elapses.
///
/// Owns the whole subscription lifecycle so callers only supply the predicate: any stale
/// subscription from `ctx`'s model to `handle` is cleared first, the subscription is removed
/// as soon as the predicate matches, and a timed-out wait removes it again before resolving so
/// a late event can't reach the stale closure and tear down a later wait's subscription.
/// `unsubscribe_from_model` removes every subscription to `handle`, so two waits on the same
/// model must never overlap.
///
/// The timeout clock starts when the returned future is first polled, not when it is
/// created, so a caller may subscribe ahead of the work that emits the event and only
/// start the clock afterwards.
fn await_model_event<S, T, F>(
    handle: &ModelHandle<S>,
    timeout: Duration,
    ctx: &mut ModelContext<AgentDriver>,
    mut on_event: F,
) -> impl Future<Output = Result<T, ModelEventWaitError>> + use<S, T, F>
where
    S: Entity,
    S::Event: 'static,
    T: Send + 'static,
    F: FnMut(&S::Event, &mut ModelContext<AgentDriver>) -> Option<T> + 'static,
{
    let (tx, rx) = oneshot::channel::<T>();
    let mut tx = Some(tx);
    ctx.unsubscribe_from_model(handle);
    ctx.subscribe_to_model(handle, move |_, handle, event, ctx| {
        let Some(value) = on_event(event, ctx) else {
            return;
        };
        if let Some(sender) = tx.take() {
            let _ = sender.send(value);
        }
        ctx.unsubscribe_from_model(&handle);
    });

    let spawner = ctx.spawner();
    let handle = handle.clone();
    async move {
        match rx.with_timeout(timeout).await {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(Canceled)) => Err(ModelEventWaitError::SubscriptionDropped),
            Err(TimeoutError) => {
                // Completes before this future resolves, so it cannot race with a
                // subsequent wait's own subscription.
                let _ = spawner
                    .spawn(move |_, ctx| ctx.unsubscribe_from_model(&handle))
                    .await;
                Err(ModelEventWaitError::TimedOut)
            }
        }
    }
}

/// Resolve MCP specs into local UUIDs and ephemeral installations. UUIDs
/// are local-first; only non-local UUIDs call managed MCP GraphQL.
async fn resolve_mcp_specs(
    specs: &[MCPSpec],
    managed_mcp_client: Arc<dyn ManagedMcpClient>,
    task_id: Option<AmbientAgentTaskId>,
    foreground: &ModelSpawner<AgentDriver>,
) -> Result<ResolvedMcpSpecs, AgentDriverError> {
    let local_installed_uuids = foreground
        .spawn(|_, ctx| {
            TemplatableMCPServerManager::as_ref(ctx)
                .get_installed_templatable_servers()
                .keys()
                .copied()
                .collect::<HashSet<_>>()
        })
        .await?;

    AgentDriver::resolve_mcp_specs_with_local_uuids(
        specs,
        &local_installed_uuids,
        managed_mcp_client,
        task_id,
    )
    .await
}

/// Resolves the ambient headers (workload token, cloud-agent ID) to attach to the
/// built-in MCP servers, so warp-server can verify the caller is this run's
/// own worker instead of soft-failing the check on a missing token. Returns an empty list
/// when this host has no active ambient task or header resolution fails. A task-ID header
/// may still be present when no isolation platform can issue a workload token.
///
/// These headers are pinned into the MCP transport for the life of the run, so the
/// workload token is resolved against the sandbox deadline: a token that would expire
/// first is left off entirely rather than pinned, because warp-server rejects an expired
/// workload token but tolerates a missing one.
async fn builtin_mcp_ambient_headers(
    task_id: Option<AmbientAgentTaskId>,
    foreground: &ModelSpawner<AgentDriver>,
) -> Vec<(String, String)> {
    let Some(task_id) = task_id else {
        return Vec::new();
    };
    let Ok(server_api) = foreground
        .spawn(|_, ctx| ServerApiProvider::as_ref(ctx).get())
        .await
    else {
        return Vec::new();
    };
    let must_outlive = foreground
        .spawn(|me, _| me.sandbox_deadline.map(DateTime::<Utc>::from))
        .await
        .ok()
        .flatten();
    server_api
        .pinned_ambient_agent_headers_for_task(&task_id, must_outlive)
        .await
        .unwrap_or_else(|err| {
            log::warn!("Failed to resolve ambient headers for the built-in MCP servers: {err:#}");
            Vec::new()
        })
}

/// Controls whether MCP startup may attach servers that keep run-specific credentials.
#[derive(Clone, Copy)]
pub(crate) enum McpStartupMode {
    /// Skips built-in servers because their transports keep credentials until shutdown.
    Standby,
    /// Allows built-in servers even if local task creation failed.
    Run,
}

/// Appends the built-in Warp-hosted MCP servers to `installations`.
///
/// Interactive clients attach built-ins via `TemplatableMCPServerManager::sync_builtin_servers`,
/// which skips CLI agent runs, so setup injects the same code-owned installations here, scoped to
/// this host.
async fn attach_builtin_mcp_servers(
    mode: McpStartupMode,
    task_id: Option<AmbientAgentTaskId>,
    local_uuids: &[Uuid],
    installations: &mut Vec<TemplatableMCPServerInstallation>,
    foreground: &ModelSpawner<AgentDriver>,
) -> Result<(), AgentDriverError> {
    if matches!(mode, McpStartupMode::Standby) {
        return Ok(());
    }
    let mut taken_server_names: HashSet<String> = installations
        .iter()
        .map(|installation| installation.templatable_mcp_server().name.clone())
        .collect();
    let local_uuids = local_uuids.to_vec();
    let credentials = foreground
        .spawn(move |_, ctx| {
            let (local_names, builtin_already_active) = {
                let manager = TemplatableMCPServerManager::as_ref(ctx);
                let local_names = local_uuids
                    .iter()
                    .filter_map(|uuid| {
                        manager
                            .get_installed_server(uuid)
                            .map(|installation| installation.templatable_mcp_server().name.clone())
                    })
                    .collect::<Vec<_>>();
                let builtin_already_active =
                    manager.is_server_active_or_pending(builtin::FACTORY_MCP_INSTALLATION_UUID);
                (local_names, builtin_already_active)
            };
            // Interactive clients (GUI/TUI) attach built-ins through `sync_builtin_servers`,
            // under the same stable installation UUID. The driver currently only runs in SDK
            // mode, where that path never spawns, but guard anyway so this injection can
            // never double-spawn the built-in if the driver is ever hosted in an interactive
            // process.
            let builtin_owned_by_manager =
                builtin_already_active || AppExecutionMode::as_ref(ctx).can_autostart_mcp_servers();
            let auth_state = AuthStateProvider::as_ref(ctx).get().clone();
            let credentials = (!builtin_owned_by_manager
                && !auth_state.is_anonymous_or_logged_out())
            .then(|| auth_state.credentials())
            .flatten();
            (credentials, local_names)
        })
        .await
        .map(|(credentials, local_names)| {
            taken_server_names.extend(local_names);
            credentials
        })?;
    let ambient_headers = builtin_mcp_ambient_headers(task_id, foreground).await;
    installations.extend(AgentDriver::builtin_factory_mcp_for_run(
        credentials.as_ref(),
        &taken_server_names,
        &ambient_headers,
    ));
    installations.extend(AgentDriver::builtin_preview_urls_mcp_for_run(
        credentials.as_ref(),
        &taken_server_names,
        &ambient_headers,
    ));
    Ok(())
}

/// Starts configured and profile-allowed MCP servers together, with the mode controlling built-ins.
pub(crate) async fn start_task_and_profile_mcp_servers(
    mcp_specs: &[MCPSpec],
    managed_mcp_client: Arc<dyn ManagedMcpClient>,
    mode: McpStartupMode,
    task_id: Option<AmbientAgentTaskId>,
    foreground: &ModelSpawner<AgentDriver>,
    setup_events: &SetupClientEventReporter,
) -> Result<(), AgentDriverError> {
    let mcp_specs = mcp_specs
        .iter()
        .filter(|spec| {
            !matches!(mode, McpStartupMode::Standby)
                || !matches!(spec, MCPSpec::WellKnown(id) if id == "github")
        })
        .cloned()
        .collect::<Vec<_>>();
    let resolved_mcp_specs = setup_events
        .record_value_with_error_flag(
            SetupStep::McpConfigResolution,
            resolve_mcp_specs(&mcp_specs, managed_mcp_client.clone(), task_id, foreground),
            Result::is_err,
        )
        .await?;
    if matches!(mode, McpStartupMode::Standby)
        && !resolved_mcp_specs
            .unrefreshable_managed_credentials
            .is_empty()
    {
        return Err(AgentDriverError::ConfigBuildFailed(anyhow::anyhow!(
            "Standby managed MCP credentials cannot be refreshed"
        )));
    }
    let mut existing_uuids = resolved_mcp_specs.local_uuids;
    let mut ephemeral_installations = resolved_mcp_specs.ephemeral_installations;
    if matches!(mode, McpStartupMode::Standby) {
        ephemeral_installations.retain(|installation| installation.warp_id() != Some("github"));
        existing_uuids = foreground
            .spawn(move |_, ctx| {
                let manager = TemplatableMCPServerManager::as_ref(ctx);
                existing_uuids
                    .into_iter()
                    .filter(|uuid| {
                        manager
                            .get_installed_server(uuid)
                            .is_none_or(|installation| installation.warp_id() != Some("github"))
                    })
                    .collect::<Vec<_>>()
            })
            .await?;
    }
    let leases = match mode {
        McpStartupMode::Run if !FeatureFlag::ManagedMcpCredentialRefresh.is_enabled() => Vec::new(),
        McpStartupMode::Run | McpStartupMode::Standby => resolved_mcp_specs.leases,
    };

    #[cfg(not(target_family = "wasm"))]
    let standby_registration = if matches!(mode, McpStartupMode::Standby) {
        foreground.spawn(|me, _| me.standby_renewal.clone()).await?
    } else {
        None
    };

    attach_builtin_mcp_servers(
        mode,
        task_id,
        &existing_uuids,
        &mut ephemeral_installations,
        foreground,
    )
    .await?;

    log::info!(
        "Starting {} existing and {} ephemeral MCP servers",
        existing_uuids.len(),
        ephemeral_installations.len()
    );
    let profile_allowlist = foreground
        .spawn(move |me, ctx| {
            let terminal_id = me.terminal_driver.as_ref(ctx).terminal_view().id();
            let allowlist =
                BlocklistAIPermissions::as_ref(ctx).get_mcp_allowlist(ctx, Some(terminal_id));
            let manager = TemplatableMCPServerManager::as_ref(ctx);
            allowlist
                .into_iter()
                .filter(|uuid| {
                    !matches!(mode, McpStartupMode::Standby)
                        || manager
                            .get_installed_server(uuid)
                            .is_none_or(|installation| installation.warp_id() != Some("github"))
                })
                .collect::<Vec<_>>()
        })
        .await?;

    if !profile_allowlist.is_empty() {
        log::info!(
            "Starting {} MCP servers allowlisted in profile",
            profile_allowlist.len()
        );
    }

    foreground
        .spawn(move |me, ctx| {
            #[cfg(not(target_family = "wasm"))]
            let result = start_mcp_servers_concurrently(
                me,
                existing_uuids,
                ephemeral_installations,
                leases,
                profile_allowlist,
                mode,
                ctx,
            );
            #[cfg(not(target_family = "wasm"))]
            {
                if let Some(registration) = standby_registration
                    && let Some(refresh) = me.managed_mcp_refresh.take()
                    && let Err(error) = registration.register(
                        refresh
                            .run_standby(
                                managed_mcp_client,
                                registration.clone(),
                                super::standby_renewal::Clock::default(),
                            )
                            .boxed(),
                    )
                {
                    return Either::Right(future::ready(Err(AgentDriverError::ConfigBuildFailed(
                        error,
                    ))));
                }
                Either::Left(result)
            }
            #[cfg(target_family = "wasm")]
            start_mcp_servers_concurrently(
                me,
                existing_uuids,
                ephemeral_installations,
                leases,
                profile_allowlist,
                mode,
                ctx,
            )
        })
        .await?
        .await
}

/// Uses one readiness subscription for all selected servers so waits cannot cancel each other.
fn start_mcp_servers_concurrently(
    me: &mut AgentDriver,
    task_uuids: Vec<Uuid>,
    ephemeral_installations: Vec<TemplatableMCPServerInstallation>,
    leases: Vec<ManagedMcpLease>,
    profile_uuids: Vec<Uuid>,
    mode: McpStartupMode,
    ctx: &mut ModelContext<AgentDriver>,
) -> impl Future<Output = Result<(), AgentDriverError>> + use<> {
    if me.github_credential_mode.is_restricted()
        && !matches!(mode, McpStartupMode::Standby)
        && !ephemeral_installations
            .iter()
            .any(|installation| installation.warp_id() == Some("github"))
        && !task_uuids.iter().any(|uuid| {
            TemplatableMCPServerManager::as_ref(ctx)
                .get_installed_server(uuid)
                .is_some_and(|installation| installation.warp_id() == Some("github"))
        })
    {
        return Either::Right(future::ready(Err(AgentDriverError::MCPStartupFailed {
            details: vec![
                "Restricted GitHub mode requires the managed GitHub MCP integration".into(),
            ],
        })));
    }
    let task_servers = match get_mcp_servers_to_start(&task_uuids, ctx) {
        Ok(servers) => servers,
        Err(error) => return Either::Right(future::ready(Err(error))),
    };
    let profile_servers = match get_mcp_servers_to_start(&profile_uuids, ctx) {
        Ok(servers) => servers,
        Err(error) => return Either::Right(future::ready(Err(error))),
    };
    let (ephemeral_installations, mut degraded) =
        AgentDriver::apply_secrets_to_ephemeral_mcp_installations(
            ephemeral_installations,
            &me.secrets,
        );

    let persistent_servers: HashSet<Uuid> =
        task_servers.into_iter().chain(profile_servers).collect();
    let mut named_servers: HashMap<Uuid, String> = {
        let manager = TemplatableMCPServerManager::as_ref(ctx);
        persistent_servers
            .iter()
            .map(|uuid| {
                let name = manager
                    .get_installed_server(uuid)
                    .map(|installation| installation.templatable_mcp_server().name.clone())
                    .unwrap_or_else(|| uuid.to_string());
                (*uuid, name)
            })
            .collect()
    };
    named_servers.extend(ephemeral_installations.iter().map(|installation| {
        (
            installation.uuid(),
            installation.templatable_mcp_server().name.clone(),
        )
    }));

    let lease_count = leases.len();
    if matches!(mode, McpStartupMode::Standby)
        && leases.iter().any(|lease| {
            !ephemeral_installations
                .iter()
                .any(|installation| installation.uuid() == lease.installation_id)
        })
    {
        return Either::Right(future::ready(Err(AgentDriverError::ConfigBuildFailed(
            anyhow::anyhow!("Standby managed MCP credential lost its installation"),
        ))));
    }
    let refresh = ManagedMcpRefresh::new(leases.into_iter().filter(|lease| {
        ephemeral_installations
            .iter()
            .any(|installation| installation.uuid() == lease.installation_id)
    }));
    let mut refreshable_headers = refresh
        .as_ref()
        .map(ManagedMcpRefresh::headers)
        .unwrap_or_default();
    if matches!(mode, McpStartupMode::Standby) && refreshable_headers.len() != lease_count {
        return Either::Right(future::ready(Err(AgentDriverError::ConfigBuildFailed(
            anyhow::anyhow!("Standby managed MCP credential cannot be refreshed"),
        ))));
    }
    me.managed_mcp_refresh = refresh;

    let timing = matches!(mode, McpStartupMode::Run)
        .then(|| {
            McpWaitTiming::begin(
                me,
                named_servers.keys().copied(),
                me.strict_mcp_startup,
                ctx,
            )
        })
        .flatten();
    let wait = wait_for_mcp_servers_started(me, named_servers, timing, ctx);
    TemplatableMCPServerManager::handle(ctx).update(ctx, move |manager, ctx| {
        for uuid in persistent_servers {
            manager.spawn_server(uuid, ctx);
        }
        for installation in ephemeral_installations {
            let refreshable_headers = refreshable_headers.remove(&installation.uuid());
            manager.spawn_cli_ephemeral_server(installation, refreshable_headers, ctx);
        }
    });

    Either::Left(async move {
        AgentDriver::collect_mcp_degradation(wait.await, &mut degraded)?;
        if degraded.is_empty() {
            Ok(())
        } else {
            degraded.sort();
            Err(AgentDriverError::MCPStartupFailed { details: degraded })
        }
    })
}

/// Selects installed servers that need startup and rejects unknown installation IDs.
fn get_mcp_servers_to_start(
    uuids: &[Uuid],
    ctx: &mut ModelContext<AgentDriver>,
) -> Result<HashSet<Uuid>, AgentDriverError> {
    let templatable_mcp_manager = TemplatableMCPServerManager::handle(ctx);

    let mut servers_to_start: HashSet<Uuid> = HashSet::new();

    for uuid in uuids.iter() {
        if templatable_mcp_manager
            .as_ref(ctx)
            .is_server_active_or_pending(*uuid)
        {
            log::debug!("MCP server {uuid} is already active or pending; skipping");
            continue;
        } else if templatable_mcp_manager
            .as_ref(ctx)
            .get_installed_server(uuid)
            .is_some()
        {
            servers_to_start.insert(*uuid);
        } else {
            return Err(AgentDriverError::MCPServerNotFound(*uuid));
        }
    }

    Ok(servers_to_start)
}

/// Wait for every server in `servers` (keyed by installation UUID, valued by display name)
/// to reach a terminal state (`Running` or `FailedToStart`), up to the configured startup
/// timeout.
///
/// Returns [`AgentDriverError::MCPStartupFailed`] naming the servers that failed to start
/// or were still starting at the deadline, leaving the caller to apply its strict startup policy.
///
/// Must be called before the servers are spawned so no state changes are missed. See
/// [`await_model_event`] for why waits on the manager must not overlap.
fn wait_for_mcp_servers_started(
    me: &AgentDriver,
    servers: HashMap<Uuid, String>,
    timing: Option<Arc<McpWaitTiming>>,
    ctx: &mut ModelContext<AgentDriver>,
) -> impl Future<Output = Result<(), AgentDriverError>> + use<> {
    if servers.is_empty() {
        return Either::Right(future::ready(Ok(())));
    }

    // Stall for user-configured timeout, else 20 seconds (configured in [`AgentDriverOptions`]).
    let timeout = me.mcp_startup_timeout;
    let pending = Arc::new(Mutex::new(servers));
    let failed: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let timing_for_subscription = timing.clone();
    let pending_for_subscription = Arc::clone(&pending);
    let failed_for_subscription = Arc::clone(&failed);

    let manager = TemplatableMCPServerManager::handle(ctx);
    let wait = await_model_event(&manager, timeout, ctx, move |event, ctx| {
        let TemplatableMCPServerManagerEvent::StateChanged { uuid, state } = event else {
            return None;
        };
        let mut pending_servers = pending_for_subscription.lock().ok()?;
        // A state change for a server that isn't awaited is ignored.
        let name = pending_servers.get(uuid).cloned()?;
        match state {
            MCPServerState::Running => {
                if let Some(timing) = &timing_for_subscription {
                    timing.record(*uuid, "ready");
                }
                pending_servers.remove(uuid);
            }
            MCPServerState::FailedToStart => {
                if let Some(timing) = &timing_for_subscription {
                    timing.record(*uuid, "failed");
                }
                pending_servers.remove(uuid);
                let error = TemplatableMCPServerManager::as_ref(ctx)
                    .get_server_error_message(*uuid)
                    .map(|message| format!(": {message}"))
                    .unwrap_or_default();
                let detail = format!("'{name}' failed to start{error}");
                log::warn!("MCP server {detail}");
                if let Ok(mut failed_servers) = failed_for_subscription.lock() {
                    failed_servers.push(detail);
                }
            }
            MCPServerState::NotRunning
            | MCPServerState::Starting
            | MCPServerState::Authenticating
            | MCPServerState::ShuttingDown => return None,
        }
        if !pending_servers.is_empty() {
            return None;
        }
        log::info!("All requested MCP servers reached a terminal state");
        Some(())
    });

    Either::Left(async move {
        let result = wait.await;
        if let Some(timing) = timing {
            timing.finish("setup_configured_mcp_wait", &result);
        }
        let mut still_starting: Vec<String> = Vec::new();
        match result {
            Ok(()) => {}
            Err(ModelEventWaitError::SubscriptionDropped) => {
                log::error!("Subscription dropped before MCP servers started");
                return Err(AgentDriverError::InvalidRuntimeState);
            }
            Err(ModelEventWaitError::TimedOut) => {
                still_starting = pending
                    .lock()
                    .map(|pending_servers| pending_servers.values().cloned().collect())
                    .unwrap_or_default();
                still_starting.sort();
            }
        }

        let mut details = failed
            .lock()
            .map(|failed_servers| failed_servers.clone())
            .unwrap_or_default();
        details.sort();
        details.extend(
            still_starting
                .iter()
                .map(|name| format!("'{name}' did not start within {}s", timeout.as_secs())),
        );

        if details.is_empty() {
            Ok(())
        } else {
            Err(AgentDriverError::MCPStartupFailed { details })
        }
    })
}

impl AgentDriver {
    pub(super) async fn replace_prewarmed_mcp_environment(
        foreground: &ModelSpawner<Self>,
        environment: HashMap<String, String>,
    ) -> Result<(), AgentDriverError> {
        let retained = Self::stop_prewarmed_mcp_servers(foreground, environment).await?;
        Self::start_retained_mcp_servers(foreground, retained).await
    }

    pub(super) async fn stop_prewarmed_mcp_servers(
        foreground: &ModelSpawner<Self>,
        mut environment: HashMap<String, String>,
    ) -> Result<Vec<TemplatableMCPServerInstallation>, AgentDriverError> {
        let protected = foreground
            .spawn(|me, _| {
                if me.github_credential_mode.is_restricted() {
                    me.credential_store_owner
                        .as_ref()
                        .map(|owner| {
                            git_credentials::restricted_child_environment(
                                owner,
                                me.github_credential_mode
                                    == RunGitHubCredentialMode::RestrictedPerHost,
                            )
                        })
                        .transpose()
                } else {
                    Ok(None)
                }
            })
            .await?
            .map_err(AgentDriverError::ConfigBuildFailed)?;
        if let Some(protected) = protected {
            environment.extend(protected.into_iter().filter_map(|(key, value)| {
                Some((key.into_string().ok()?, value.into_string().ok()?))
            }));
        }
        let (retained, stopped) = foreground
            .spawn(move |_, ctx| {
                TemplatableMCPServerManager::handle(ctx).update(ctx, |manager, ctx| {
                    manager.replace_runtime_environment(environment, ctx)
                })
            })
            .await?;
        futures::future::join_all(stopped)
            .with_timeout(MCP_SERVER_SHUTDOWN_TIMEOUT)
            .await
            .map_err(|_| {
                AgentDriverError::ConfigBuildFailed(anyhow::anyhow!(
                    "Standby MCP shutdown timed out"
                ))
            })?
            .into_iter()
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| AgentDriverError::InvalidRuntimeState)?;
        Ok(retained)
    }

    pub(super) async fn start_retained_mcp_servers(
        foreground: &ModelSpawner<Self>,
        retained: Vec<TemplatableMCPServerInstallation>,
    ) -> Result<(), AgentDriverError> {
        foreground
            .spawn(move |me, ctx| {
                let names: HashMap<_, _> = retained
                    .iter()
                    .map(|installation| {
                        (
                            installation.uuid(),
                            installation.templatable_mcp_server().name.clone(),
                        )
                    })
                    .collect();
                let timing = if me
                    .terminal_driver
                    .as_ref(ctx)
                    .shared_session_start()
                    .is_some()
                {
                    McpWaitTiming::begin(me, names.keys().copied(), me.strict_mcp_startup, ctx)
                } else {
                    None
                };
                let wait = wait_for_mcp_servers_started(me, names, timing, ctx);
                TemplatableMCPServerManager::handle(ctx).update(ctx, |manager, ctx| {
                    for installation in retained {
                        manager.spawn_ephemeral_server(installation, ctx);
                    }
                });
                wait
            })
            .await?
            .await
    }

    /// Resolve MCP specs into the MCP servers of a third-party harness run. Each spec is fully
    /// resolved (secrets applied, templates rendered) so harnesses can serialize directly into
    /// their native config format.
    pub(super) async fn resolve_mcp_specs_to_json(
        specs: &[MCPSpec],
        secrets: Arc<HashMap<String, ManagedSecretValue>>,
        managed_mcp_client: Arc<dyn ManagedMcpClient>,
        foreground: &ModelSpawner<Self>,
    ) -> Result<ResolvedMCPServers, AgentDriverError> {
        let task_id = foreground.spawn(|me, _| me.task_id).await?;
        let resolved_specs =
            resolve_mcp_specs(specs, managed_mcp_client, task_id, foreground).await?;

        let local_uuids = resolved_specs.local_uuids;
        let mut installations = foreground
            .spawn(move |_, ctx| -> Result<Vec<_>, AgentDriverError> {
                let manager = TemplatableMCPServerManager::as_ref(ctx);
                local_uuids
                    .iter()
                    .map(|uuid| {
                        manager
                            .get_installed_server(uuid)
                            .cloned()
                            .ok_or(AgentDriverError::MCPServerNotFound(*uuid))
                    })
                    .collect()
            })
            .await??;
        installations.extend(resolved_specs.ephemeral_installations);
        let credentials = foreground
            .spawn(|_, ctx| {
                let auth_state = AuthStateProvider::as_ref(ctx).get();
                (!auth_state.is_anonymous_or_logged_out())
                    .then(|| auth_state.credentials())
                    .flatten()
            })
            .await?;
        let taken_server_names: HashSet<String> = installations
            .iter()
            .map(|installation| installation.templatable_mcp_server().name.clone())
            .collect();
        let ambient_headers = builtin_mcp_ambient_headers(task_id, foreground).await;
        installations.extend(Self::builtin_factory_mcp_for_run(
            credentials.as_ref(),
            &taken_server_names,
            &ambient_headers,
        ));
        installations.extend(Self::builtin_preview_urls_mcp_for_run(
            credentials.as_ref(),
            &taken_server_names,
            &ambient_headers,
        ));
        let resolved = Self::mcp_installations_to_json(installations, secrets.as_ref())?;
        if foreground
            .spawn(|me, _| me.github_credential_mode.is_restricted())
            .await?
        {
            Self::require_managed_github_mcp(&resolved)?;
        }
        Ok(resolved)
    }

    fn require_managed_github_mcp(resolved: &ResolvedMCPServers) -> Result<(), AgentDriverError> {
        if resolved
            .warp_ids
            .iter()
            .any(|(name, warp_id)| warp_id == "github" && resolved.configs.contains_key(name))
        {
            Ok(())
        } else {
            Err(AgentDriverError::MCPStartupFailed {
                details: vec![
                    "Restricted GitHub mode requires the managed GitHub MCP integration".to_owned(),
                ],
            })
        }
    }

    fn mcp_installations_to_json(
        mut installations: Vec<TemplatableMCPServerInstallation>,
        secrets: &HashMap<String, ManagedSecretValue>,
    ) -> Result<ResolvedMCPServers, AgentDriverError> {
        let mut result = ResolvedMCPServers::default();

        for installation in installations.iter_mut() {
            let unresolved_secret_names = installation.apply_secrets(secrets);
            if !unresolved_secret_names.is_empty() {
                return Err(AgentDriverError::MCPUnresolvedSecrets {
                    server_name: installation.templatable_mcp_server().name.clone(),
                    secret_names: unresolved_secret_names,
                });
            }
            let resolved = resolve_json(installation);
            let servers: HashMap<String, JSONMCPServer> = serde_json::from_str(&resolved)
                .map_err(|e| AgentDriverError::MCPJsonParseError(e.to_string()))?;
            for name in servers.keys() {
                match installation.warp_id() {
                    Some(warp_id) => result.warp_ids.insert(name.clone(), warp_id.to_owned()),
                    // A later server of the same name replaces the earlier one's identity too.
                    None => result.warp_ids.remove(name),
                };
                result
                    .installation_ids
                    .insert(name.clone(), installation.uuid());
            }
            result.configs.extend(servers);
        }

        Ok(result)
    }

    fn apply_secrets_to_ephemeral_mcp_installations(
        installations: Vec<TemplatableMCPServerInstallation>,
        secrets: &HashMap<String, ManagedSecretValue>,
    ) -> (Vec<TemplatableMCPServerInstallation>, Vec<String>) {
        let mut ready = Vec::with_capacity(installations.len());
        let mut failures = Vec::new();

        for mut installation in installations {
            let unresolved_secret_names = installation.apply_secrets(secrets);
            if unresolved_secret_names.is_empty() {
                ready.push(installation);
                continue;
            }

            log_unresolved_secret_refs(&installation, &unresolved_secret_names);
            failures.push(format!(
                "'{}' was not started: unresolved secret reference(s): {}",
                installation.templatable_mcp_server().name,
                unresolved_secret_names.join(", ")
            ));
        }

        (ready, failures)
    }

    async fn resolve_mcp_specs_with_local_uuids(
        specs: &[MCPSpec],
        local_installed_uuids: &HashSet<Uuid>,
        managed_mcp_client: Arc<dyn ManagedMcpClient>,
        task_id: Option<AmbientAgentTaskId>,
    ) -> Result<ResolvedMcpSpecs, AgentDriverError> {
        let prepared = specs
            .iter()
            .map(|spec| {
                Ok(match spec {
                    MCPSpec::Uuid(uuid) if local_installed_uuids.contains(uuid) => {
                        PreparedMcpSpec::Resolved(ResolvedMcpSpec::LocalUuid(*uuid))
                    }
                    MCPSpec::Uuid(uuid) => PreparedMcpSpec::Managed {
                        uid: uuid.to_string(),
                        required_uuid: Some(*uuid),
                    },
                    MCPSpec::WellKnown(id) if FeatureFlag::WellKnownMcpIds.is_enabled() => {
                        PreparedMcpSpec::Managed {
                            uid: id.clone(),
                            required_uuid: None,
                        }
                    }
                    MCPSpec::WellKnown(id) => {
                        // Persisted specs may outlive the flag that enabled them.
                        log::warn!(
                            "Skipping well-known MCP server '{id}': WellKnownMcpIds is disabled"
                        );
                        PreparedMcpSpec::Resolved(ResolvedMcpSpec::Skipped)
                    }
                    MCPSpec::Json(json_str) => {
                        PreparedMcpSpec::Resolved(ResolvedMcpSpec::EphemeralInstallations(
                            Self::installations_from_user_mcp_json(json_str)?,
                        ))
                    }
                })
            })
            .collect::<Result<Vec<_>, AgentDriverError>>()?;

        let uids = prepared
            .iter()
            .filter_map(|spec| match spec {
                PreparedMcpSpec::Managed { uid, .. } => Some(uid.clone()),
                PreparedMcpSpec::Resolved(_) => None,
            })
            .collect::<Vec<_>>();
        let mut batches = uids.chunks(MANAGED_MCP_RESOLVE_BATCH_SIZE);
        let mut configs = Vec::new().into_iter();
        let mut resolved = ResolvedMcpSpecs::default();

        for spec in prepared {
            let outcome = match spec {
                PreparedMcpSpec::Resolved(outcome) => outcome,
                PreparedMcpSpec::Managed { uid, required_uuid } => {
                    if configs.len() == 0 {
                        let batch = batches
                            .next()
                            .ok_or(AgentDriverError::InvalidRuntimeState)?;
                        configs = with_bounded_retry_using(
                            "resolve managed MCP server configs",
                            MANAGED_MCP_RESOLVE_MAX_ATTEMPTS,
                            is_transient_graphql_or_http_error,
                            || managed_mcp_client.create_managed_mcp_client_configs(batch),
                        )
                        .await
                        .map_err(|err| {
                            AgentDriverError::EnvironmentSetupFailed(format!(
                                "Managed MCP batch could not be resolved: {err:#}"
                            ))
                        })?
                        .into_iter();
                    }
                    let config = configs
                        .next()
                        .ok_or(AgentDriverError::InvalidRuntimeState)?;
                    Self::resolve_managed_mcp_spec(&uid, required_uuid, config, task_id)?
                }
            };
            match outcome {
                ResolvedMcpSpec::LocalUuid(uuid) => resolved.local_uuids.push(uuid),
                ResolvedMcpSpec::EphemeralInstallations(installations) => {
                    resolved.ephemeral_installations.extend(installations);
                }
                ResolvedMcpSpec::ManagedInstallations {
                    installations,
                    leases,
                    unrefreshable_credential,
                } => {
                    if unrefreshable_credential {
                        resolved.unrefreshable_managed_credentials.extend(
                            installations.iter().map(|installation| {
                                installation.templatable_mcp_server().name.clone()
                            }),
                        );
                    }
                    resolved.ephemeral_installations.extend(installations);
                    resolved.leases.extend(leases);
                }
                ResolvedMcpSpec::Skipped => {}
            }
        }

        Ok(resolved)
    }

    fn resolve_managed_mcp_spec(
        uid: &str,
        required_uuid: Option<Uuid>,
        config: anyhow::Result<CreateManagedMcpClientConfigOutput>,
        task_id: Option<AmbientAgentTaskId>,
    ) -> Result<ResolvedMcpSpec, AgentDriverError> {
        let outcome = config.and_then(|config| {
            let installations = Self::installations_from_managed_client_config_json(
                &config.mcp_config_json,
                task_id,
                uid,
            )?;
            Ok(ResolvedMcpSpec::managed(&config, installations, uid))
        });

        match (outcome, required_uuid) {
            (Ok(outcome), _) => Ok(outcome),
            (Err(err), Some(uid)) => Err(AgentDriverError::ManagedMcpResolutionFailed {
                uid,
                message: format!("{err:#}"),
            }),
            (Err(_), None) => {
                log::warn!("Skipping well-known MCP server '{uid}': client config unavailable");
                Ok(ResolvedMcpSpec::Skipped)
            }
        }
    }

    /// Returns the built-in Factory MCP server installation to attach to this
    /// run, or `None` when it should not be attached.
    ///
    /// Interactive clients (GUI/TUI) attach built-in Warp-hosted servers via
    /// [`TemplatableMCPServerManager::sync_builtin_servers`], which skips CLI
    /// agent runs. The driver mirrors the same eligibility rules for its
    /// run-scoped ephemeral startup path: the `FactoryMcp` feature flag, a
    /// usable bearer token, and no configured server already named
    /// `warp-factory` (an explicit configuration wins over the built-in).
    ///
    /// The bearer token is pinned into the transport at spawn time and is not
    /// refreshed mid-run: cloud runs authenticate with API keys, which do not
    /// rotate, so only Firebase-authenticated local runs that outlive their
    /// token would see factory tool calls start failing. `ambient_headers`
    /// (workload token, cloud-agent ID) are resolved separately via
    /// [`builtin_mcp_ambient_headers`] since they depend on this run's
    /// active ambient task, if any, rather than on credentials.
    fn builtin_factory_mcp_for_run(
        credentials: Option<&Credentials>,
        taken_server_names: &HashSet<String>,
        ambient_headers: &[(String, String)],
    ) -> Option<TemplatableMCPServerInstallation> {
        if !FeatureFlag::FactoryMcp.is_enabled() {
            return None;
        }
        if taken_server_names.contains(builtin::FACTORY_MCP_SERVER_NAME) {
            log::info!(
                "Skipping the built-in Factory MCP server: a server named '{}' is already configured for this run",
                builtin::FACTORY_MCP_SERVER_NAME
            );
            return None;
        }
        let token = builtin::builtin_bearer_token(credentials?)?;
        log::info!("Attaching the built-in Factory MCP server to this agent run");
        Some(builtin::factory_mcp_installation(&token, ambient_headers))
    }

    /// Returns the built-in preview URLs MCP server installation to attach to this run, or
    /// `None` when it should not be attached. Requires the `PreviewUrlsMcp` flag, a pinned
    /// workload token, usable bearer credentials, and no configured name collision.
    fn builtin_preview_urls_mcp_for_run(
        credentials: Option<&Credentials>,
        taken_server_names: &HashSet<String>,
        ambient_headers: &[(String, String)],
    ) -> Option<TemplatableMCPServerInstallation> {
        if !FeatureFlag::PreviewUrlsMcp.is_enabled() {
            return None;
        }
        if !ambient_headers
            .iter()
            .any(|(name, value)| name == AMBIENT_WORKLOAD_TOKEN_HEADER && !value.is_empty())
        {
            return None;
        }
        if taken_server_names.contains(builtin::PREVIEW_URLS_MCP_SERVER_NAME) {
            log::info!(
                "Skipping the built-in preview URLs MCP server: a server named '{}' is already configured for this run",
                builtin::PREVIEW_URLS_MCP_SERVER_NAME
            );
            return None;
        }
        let token = builtin::builtin_bearer_token(credentials?)?;
        log::info!("Attaching the built-in preview URLs MCP server to this agent run");
        Some(builtin::preview_urls_mcp_installation(
            &token,
            ambient_headers,
        ))
    }

    fn installations_from_user_mcp_json(
        json_str: &str,
    ) -> Result<Vec<TemplatableMCPServerInstallation>, AgentDriverError> {
        let normalized_json = normalize_mcp_json(json_str)
            .map_err(|e| AgentDriverError::MCPJsonParseError(e.to_string()))?;
        let parsed_results = ParsedTemplatableMCPServerResult::from_user_json(&normalized_json)
            .map_err(|e| AgentDriverError::MCPJsonParseError(e.to_string()))?;

        parsed_results
            .into_iter()
            .map(|result| {
                result
                    .templatable_mcp_server_installation
                    .ok_or(AgentDriverError::MCPMissingVariables)
            })
            .collect()
    }

    fn installations_from_managed_client_config_json(
        json_str: &str,
        task_id: Option<AmbientAgentTaskId>,
        spec_token: &str,
    ) -> Result<Vec<TemplatableMCPServerInstallation>, AgentDriverError> {
        let normalized_json = normalize_mcp_json(json_str)
            .map_err(|e| AgentDriverError::MCPJsonParseError(e.to_string()))?;
        let parsed_results = ParsedTemplatableMCPServerResult::from_user_json(&normalized_json)
            .map_err(|e| AgentDriverError::MCPJsonParseError(e.to_string()))?;

        parsed_results
            .into_iter()
            .map(|result| {
                let ParsedTemplatableMCPServerResult {
                    mut templatable_mcp_server,
                    mut variable_values,
                    ..
                } = result;

                // Server-rendered literal values (no `{{...}}` ref) must be preserved verbatim.
                // Drop them from the template's variable list so `apply_secrets` never sees them —
                // its implicit key-name matching would otherwise let a colliding local secret
                // (e.g. one named `Authorization`) overwrite a server-issued proxy header.
                // They stay in `variable_values`, so `resolve_json` still renders them into the
                // config.
                templatable_mcp_server
                    .template
                    .variables
                    .retain(|variable| {
                        let is_literal = variable_values
                            .get(&variable.key)
                            .is_some_and(|v| get_arguments(&v.value).is_empty());
                        !is_literal
                    });

                // Remaining variables are explicit `{{...}}` placeholders the client fills from
                // local secrets via `apply_secrets`. Synthesize a placeholder value for any not
                // captured from env/headers (e.g. command-arg refs like `--token={{API_TOKEN}}`).
                for variable in templatable_mcp_server.template.variables.iter() {
                    variable_values
                        .entry(variable.key.clone())
                        .or_insert_with(|| VariableValue {
                            variable_type: VariableType::Text,
                            value: format!("{{{{{}}}}}", variable.key),
                        });
                }

                let installation_id = ephemeral_mcp_installation_id(
                    task_id,
                    spec_token,
                    &templatable_mcp_server.name,
                );
                // The spec token is the managed uid or well-known id the config
                // was resolved from, i.e. the run config's `warp_id`; keep it so
                // the request's MCPContext can carry it alongside the opaque
                // installation id.
                Ok(TemplatableMCPServerInstallation::new(
                    installation_id,
                    templatable_mcp_server,
                    variable_values,
                )
                .with_warp_id(Some(spec_token.to_string())))
            })
            .collect()
    }

    /// Fold an MCP startup result into `degraded`, propagating any error that
    /// is fatal regardless of the strict MCP startup setting.
    fn collect_mcp_degradation(
        result: Result<(), AgentDriverError>,
        degraded: &mut Vec<String>,
    ) -> Result<(), AgentDriverError> {
        match result {
            Ok(()) => Ok(()),
            Err(AgentDriverError::MCPStartupFailed { details }) => {
                degraded.extend(details);
                Ok(())
            }
            Err(other) => Err(other),
        }
    }

    /// Apply strict MCP startup handling to a recorded startup result.
    ///
    /// Degraded startup (`MCPStartupFailed`) is fatal only in strict mode.
    /// Otherwise the run continues without the unavailable servers: the
    /// degradation is logged and reported as a run status message.
    pub(super) async fn handle_mcp_startup_result(
        result: Result<(), AgentDriverError>,
        foreground: &ModelSpawner<Self>,
    ) -> Result<(), AgentDriverError> {
        let Err(error) = result else {
            return Ok(());
        };
        let AgentDriverError::MCPStartupFailed { details } = &error else {
            return Err(error);
        };
        let details = details.join("; ");

        let strict = foreground.spawn(|me, _| me.strict_mcp_startup).await?;
        if strict {
            return Err(error);
        }

        log::warn!(
            "MCP startup degraded ({details}); continuing without the unavailable MCP servers"
        );

        // Surface the degradation on the run itself. The server currently only
        // persists status messages on terminal state transitions, so this is
        // best-effort until message-only updates are supported.
        let (task_id, ai_client) = foreground
            .spawn(|me, ctx| {
                (
                    me.task_id,
                    ServerApiProvider::as_ref(ctx).get_ai_client().clone(),
                )
            })
            .await?;
        if let Some(task_id) = task_id {
            let message = format!(
                "Warning: some MCP servers were unavailable during startup ({details}); continuing without their tools."
            );
            if let Err(err) = ai_client
                .update_agent_task(
                    task_id,
                    None,
                    None,
                    None,
                    None,
                    Some(TaskStatusUpdate::message(message)),
                    None,
                    None,
                )
                .await
            {
                log::warn!("Failed to report MCP startup warning for task {task_id}: {err:#}");
            }
        }
        Ok(())
    }

    /// Awaits a file-based MCP `scan`, then the readiness of the servers it reports, within
    /// one shared `timeout`: the readiness wait only ever gets what the scan left of it, so
    /// the two phases can't compound into two full timeouts. `scan` is expected to bound
    /// itself by the same `timeout`.
    pub(super) async fn await_file_based_mcp_startup(
        scan_step: SetupStep,
        readiness_step: SetupStep,
        scan: impl Future<Output = Vec<Uuid>>,
        timeout: Duration,
        setup_events: &SetupClientEventReporter,
        foreground: &ModelSpawner<Self>,
    ) -> Result<(), AgentDriverError> {
        // Monotonic, so a backward wall-clock correction can't stretch the remaining budget.
        let deadline = Instant::now() + timeout;
        let wait_uuids = setup_events.record_value(scan_step, scan).await;
        if wait_uuids.is_empty() {
            return Ok(());
        }

        log::info!(
            "Checking readiness for {} file-based MCP server(s)",
            wait_uuids.len()
        );
        setup_events
            .record_result(readiness_step, async {
                foreground
                    .spawn(move |me, ctx| {
                        let remaining = deadline.saturating_duration_since(Instant::now());
                        me.wait_for_file_based_mcps_running(wait_uuids, remaining, ctx)
                    })
                    .await?
                    .await;
                Ok::<(), AgentDriverError>(())
            })
            .await
    }

    /// Awaits [`FileBasedMCPManagerEvent::CloudEnvMcpScanComplete`] for every repo in
    /// `expected_repos`, resolving with the UUIDs of servers auto-start requested while those
    /// repos were scanned. Must be called **before** `prepare_environment` so no events are
    /// missed; the `timeout` clock only starts once the returned future is polled. Non-fatal:
    /// resolves with an empty set on timeout or cancellation.
    pub(super) fn wait_for_cloud_env_file_based_mcp_scan(
        &self,
        expected_repos: Vec<PathBuf>,
        timeout: Duration,
        ctx: &mut ModelContext<Self>,
    ) -> impl Future<Output = Vec<Uuid>> + use<> {
        if expected_repos.is_empty() {
            return Either::Right(future::ready(vec![]));
        }

        log::info!(
            "Waiting for {} cloud environment repo(s) to report back file-based MCP server UUIDs...",
            expected_repos.len()
        );

        let mut pending_repos: HashSet<PathBuf> = HashSet::from_iter(expected_repos);
        let mut collected_wait_uuids = Vec::<Uuid>::new();
        let manager = FileBasedMCPManager::handle(ctx);
        let wait = await_model_event(&manager, timeout, ctx, move |event, _| {
            let FileBasedMCPManagerEvent::CloudEnvMcpScanComplete {
                repo_path,
                wait_server_uuids,
                ..
            } = event
            else {
                return None;
            };
            if !pending_repos.remove(repo_path) {
                return None;
            }
            collected_wait_uuids.extend(wait_server_uuids.iter().copied());
            if !pending_repos.is_empty() {
                return None;
            }
            log::info!(
                "Collected {} auto-started file-based MCP server(s) from cloud environment repos",
                collected_wait_uuids.len()
            );
            Some(mem::take(&mut collected_wait_uuids))
        });

        Either::Left(async move {
            match wait.await {
                Ok(wait_uuids) => wait_uuids,
                Err(ModelEventWaitError::SubscriptionDropped) => {
                    log::warn!(
                        "File-based MCP discovery subscription dropped early; proceeding without"
                    );
                    vec![]
                }
                Err(ModelEventWaitError::TimedOut) => {
                    log::warn!(
                        "Timed out waiting for file-based MCP servers to be parsed; proceeding without"
                    );
                    vec![]
                }
            }
        })
    }

    /// Whether `uuid` still needs to be awaited by [`Self::wait_for_file_based_mcps_running`]:
    /// it must still be tracked by [`FileBasedMCPManager`] (i.e. its config has not been
    /// removed) and not yet have reached a terminal state (`Running`, `FailedToStart`, or
    /// `NotRunning`). A config removed before or during the wait despawns its installation and
    /// reports `NotRunning`, which settles the wait rather than blocking it: later file changes
    /// must stay dynamic and never delay the first request.
    fn is_file_based_mcp_pending(
        templatable_manager: &TemplatableMCPServerManager,
        file_based_manager: &FileBasedMCPManager,
        uuid: Uuid,
    ) -> bool {
        file_based_manager.get_hash_by_uuid(uuid).is_some()
            && !matches!(
                templatable_manager.get_server_state(uuid),
                Some(MCPServerState::Running)
                    | Some(MCPServerState::FailedToStart)
                    | Some(MCPServerState::NotRunning)
            )
    }

    /// Wait for auto-start-requested file-based MCP servers to reach a terminal state
    /// (`Running`, `FailedToStart`, or a despawn's `NotRunning`), bounded by `timeout`.
    /// Non-fatal: always completes without returning an error.
    ///
    /// `timeout` is the caller's remaining budget rather than a fresh one: a caller that
    /// already spent part of a shared deadline on a preceding phase (e.g. awaiting scan
    /// completion) must pass only what is left of it, so the combined phases stay within one
    /// bounded window instead of compounding into multiple full timeouts.
    ///
    /// See [`await_model_event`] for why waits on the same manager must not overlap.
    fn wait_for_file_based_mcps_running(
        &self,
        uuids: Vec<Uuid>,
        timeout: Duration,
        ctx: &mut ModelContext<Self>,
    ) -> impl Future<Output = ()> + use<> {
        // Filter out UUIDs that have already reached a terminal state, or whose installation
        // is no longer tracked at all (e.g. despawned before this wait ever subscribed).
        let mut pending_uuids: HashSet<Uuid> = {
            let templatable_manager = TemplatableMCPServerManager::as_ref(ctx);
            let file_based_manager = FileBasedMCPManager::as_ref(ctx);
            uuids
                .into_iter()
                .filter(|uuid| {
                    Self::is_file_based_mcp_pending(templatable_manager, file_based_manager, *uuid)
                })
                .collect()
        };

        if pending_uuids.is_empty() {
            log::info!("All file-based MCP servers have reached a terminal state; proceeding");
            return Either::Right(future::ready(()));
        }

        let file_based_mcp_names = {
            let file_based_manager = FileBasedMCPManager::as_ref(ctx);
            pending_uuids
                .iter()
                .map(|uuid| {
                    let server_name = file_based_manager
                        .get_installation_by_uuid(*uuid)
                        .map(|installation| installation.templatable_mcp_server().name.clone())
                        .unwrap_or_else(|| "<unknown>".to_string());
                    (*uuid, server_name)
                })
                .collect::<HashMap<_, _>>()
        };
        let pending_state_details = {
            let templatable_manager = TemplatableMCPServerManager::as_ref(ctx);
            Arc::new(Mutex::new(
                pending_uuids
                    .iter()
                    .map(|uuid| {
                        let server_name = file_based_mcp_names
                            .get(uuid)
                            .map(String::as_str)
                            .unwrap_or("<unknown>");
                        let state = templatable_manager
                            .get_server_state(*uuid)
                            .map(|state| format!("{state:?}"))
                            .unwrap_or_else(|| "no state".to_string());
                        let error = templatable_manager
                            .get_server_error_message(*uuid)
                            .map(|message| format!(", error={message}"))
                            .unwrap_or_default();
                        (*uuid, format!("{server_name} ({uuid}): {state}{error}"))
                    })
                    .collect::<HashMap<_, _>>(),
            ))
        };
        log::info!(
            "Waiting for {} file-based MCP server(s) to reach a terminal state",
            pending_uuids.len()
        );

        let manager = TemplatableMCPServerManager::handle(ctx);
        let timing = McpWaitTiming::begin(self, pending_uuids.iter().copied(), false, ctx);
        let timing_for_subscription = timing.clone();
        let pending_state_details_for_subscription = Arc::clone(&pending_state_details);
        let wait = await_model_event(&manager, timeout, ctx, move |event, ctx| {
            let TemplatableMCPServerManagerEvent::StateChanged { uuid, state } = event else {
                return None;
            };
            if !pending_uuids.contains(uuid) {
                return None;
            }
            let server_name = file_based_mcp_names
                .get(uuid)
                .map(String::as_str)
                .unwrap_or("<unknown>");
            let error = TemplatableMCPServerManager::as_ref(ctx)
                .get_server_error_message(*uuid)
                .map(|message| format!(", error={message}"))
                .unwrap_or_default();
            if let Ok(mut details) = pending_state_details_for_subscription.lock() {
                details.insert(*uuid, format!("{server_name} ({uuid}): {state:?}{error}"));
            }
            match state {
                MCPServerState::Running
                | MCPServerState::FailedToStart
                | MCPServerState::NotRunning => {
                    if let Some(timing) = &timing_for_subscription {
                        let outcome = match state {
                            MCPServerState::Running => "ready",
                            MCPServerState::FailedToStart => "failed",
                            _ => "removed",
                        };
                        timing.record(*uuid, outcome);
                    }
                    pending_uuids.remove(uuid);
                    if let Ok(mut details) = pending_state_details_for_subscription.lock() {
                        details.remove(uuid);
                    }
                }
                MCPServerState::Starting
                | MCPServerState::Authenticating
                | MCPServerState::ShuttingDown => return None,
            }
            if !pending_uuids.is_empty() {
                return None;
            }
            log::info!("All file-based MCP servers reached a terminal state; proceeding");
            Some(())
        });

        Either::Left(async move {
            let result = wait.await;
            if let Some(timing) = timing {
                timing.finish("setup_file_based_mcp_wait", &result);
            }
            match result {
                Ok(()) => {}
                Err(ModelEventWaitError::SubscriptionDropped) => {
                    log::warn!(
                        "File-based MCP server readiness subscription dropped early; proceeding"
                    );
                }
                Err(ModelEventWaitError::TimedOut) => {
                    let pending_details = pending_state_details
                        .lock()
                        .map(|details| details.values().cloned().join("; "))
                        .unwrap_or_else(|_| "<unable to read pending state>".to_string());
                    log::warn!(
                        "Timed out waiting for file-based MCP servers to reach a terminal state; proceeding without. Still pending: {pending_details}"
                    );
                }
            }
        })
    }

    /// Await the one-time initial global home-config MCP scan (e.g. `~/.warp/.mcp.json`,
    /// `~/.claude.json`, `~/.codex/config.toml`), returning the UUIDs of servers that were
    /// actually auto-start requested while it ran.
    ///
    /// Checks [`FileBasedMCPManager::initial_global_scan_result`] before subscribing for the
    /// transient completion event. Non-fatal: resolves with an empty snapshot on timeout or
    /// cancellation.
    pub(super) fn wait_for_initial_global_file_based_mcp_scan(
        &self,
        timeout: Duration,
        ctx: &mut ModelContext<Self>,
    ) -> impl Future<Output = Vec<Uuid>> + use<> {
        let manager = FileBasedMCPManager::handle(ctx);
        if let Some(wait_uuids) = manager.as_ref(ctx).initial_global_scan_result() {
            return Either::Right(future::ready(wait_uuids));
        }

        log::info!("Waiting for the initial global file-based MCP scan to complete...");
        let wait = await_model_event(&manager, timeout, ctx, |event, _| {
            let FileBasedMCPManagerEvent::InitialGlobalMcpScanComplete { wait_server_uuids } =
                event
            else {
                return None;
            };
            Some(wait_server_uuids.clone())
        });

        Either::Left(async move {
            match wait.await {
                Ok(wait_uuids) => wait_uuids,
                Err(ModelEventWaitError::SubscriptionDropped) => {
                    log::warn!(
                        "Initial global file-based MCP scan subscription dropped early; proceeding without"
                    );
                    vec![]
                }
                Err(ModelEventWaitError::TimedOut) => {
                    log::warn!(
                        "Timed out waiting for the initial global file-based MCP scan to complete; proceeding without"
                    );
                    vec![]
                }
            }
        })
    }
}

/// Whether a run on `harness` carries the run's computer use configuration. Third-party harnesses
/// only use it to decide whether to get the computer use MCP server.
pub(crate) fn harness_takes_computer_use_config(harness: Harness) -> bool {
    harness == Harness::Oz
        || (FeatureFlag::ComputerUseMcp.is_enabled() && harness_hosts_computer_use_mcp(harness))
}

/// Whether `harness` can be given the computer use MCP server for the length of one run.
fn harness_hosts_computer_use_mcp(harness: Harness) -> bool {
    match harness {
        Harness::Claude | Harness::Codex | Harness::Pi | Harness::Antigravity => true,
        // Gemini only reads MCP servers from settings files that outlive the run, which would
        // leave it in control of the computer after the run ends.
        Harness::Gemini => false,
        Harness::Oz | Harness::OpenCode | Harness::Unknown => false,
    }
}

/// The model family whose conventions the computer use MCP server follows for a run of `harness`
/// on `model`, or `None` when `harness` can't be given the server.
fn computer_use_model_family(
    harness: Harness,
    model: Option<&HarnessModelConfig>,
) -> Option<&'static str> {
    match harness {
        Harness::Claude => Some("anthropic"),
        // `computer-use-mcp` only has `anthropic` and `openai` families; `anthropic` has the
        // smaller screenshot limits.
        Harness::Antigravity => Some("anthropic"),
        Harness::Codex => Some("openai"),
        Harness::Pi => Some(pi_computer_use_model_family(model)),
        Harness::Gemini | Harness::Oz | Harness::OpenCode | Harness::Unknown => None,
    }
}

/// Pi runs models from any provider, so the family follows the provider in the run's
/// `provider/model` id. Anthropic is the fallback because its screenshot limits are the smaller
/// ones: a model of an unrecognized family is never sent a larger image than either family takes.
fn pi_computer_use_model_family(model: Option<&HarnessModelConfig>) -> &'static str {
    let provider = model
        .and_then(|model| model.model_id.split_once('/'))
        .map(|(provider, _)| provider);
    match provider {
        Some("openai") => "openai",
        Some(_) | None => "anthropic",
    }
}

/// Display-server variables the computer use MCP server needs to reach the screen. Harnesses don't
/// all pass their environment through to MCP servers (Codex forwards only an allowlist), so the
/// server's config sets them explicitly.
const COMPUTER_USE_MCP_ENV_VARS: &[&str] = &[
    "DISPLAY",
    "XAUTHORITY",
    "WAYLAND_DISPLAY",
    "XDG_RUNTIME_DIR",
    "DBUS_SESSION_BUS_ADDRESS",
];

/// Variables the computer use MCP server needs from the harness's environment: the Warp CLI that
/// uploads recordings and screenshots authenticates with the API key, proves it belongs to the
/// run with the workload token on platforms that supply one through the environment, only reaches
/// a server behind IAP as the run it finds in its environment, and honors the server URL
/// overrides.
const COMPUTER_USE_MCP_FORWARDED_ENV_VARS: &[&str] = &[
    "WARP_API_KEY",
    "WARP_WORKLOAD_TOKEN",
    OZ_RUN_ID_ENV,
    SERVER_ROOT_URL_OVERRIDE_ENV,
    WS_SERVER_URL_OVERRIDE_ENV,
    SESSION_SHARING_SERVER_URL_OVERRIDE_ENV,
];

/// How long a harness waits for a computer use tool call, with headroom over the longest call.
const COMPUTER_USE_MCP_TOOL_TIMEOUT: Duration =
    Duration::from_secs(computer_use_mcp::STOP_RECORDING_TIMEOUT.as_secs() + 60);

impl AgentDriver {
    /// Adds the built-in computer use MCP server to a third-party harness's MCP servers when
    /// computer use is enabled for this run, unless a configured server already uses its name.
    pub(super) fn with_builtin_computer_use_mcp(
        &self,
        harness: Harness,
        mut servers: ResolvedMCPServers,
        ctx: &AppContext,
    ) -> ResolvedMCPServers {
        if let Some(server) = self.builtin_computer_use_mcp_for_run(harness, ctx) {
            attach_computer_use_mcp(&mut servers, server);
        }
        servers
    }

    /// Returns the computer use MCP server to give `harness`, or `None` when computer use isn't
    /// enabled for this run. This mirrors the gate Oz applies before offering its own computer use
    /// tools, with two exceptions. The run must allow computer use without asking: a third-party
    /// harness can't surface Warp's approval prompt. And a team policy can't enable computer use
    /// for a run that didn't select it: the run's selection is how the server says whether it set
    /// this run up for computer use on a third-party harness.
    fn builtin_computer_use_mcp_for_run(
        &self,
        harness: Harness,
        ctx: &AppContext,
    ) -> Option<JSONMCPServer> {
        if !FeatureFlag::ComputerUseMcp.is_enabled()
            || !FeatureFlag::AgentModeComputerUse.is_enabled()
            || !(FeatureFlag::LocalComputerUse.is_enabled() || self.task_id.is_some())
        {
            return None;
        }
        let terminal_view = self.terminal_driver.as_ref(ctx).terminal_view();
        let scope = terminal_view
            .as_ref(ctx)
            .ai_controller()
            .as_ref(ctx)
            .team_context(ctx);
        if !BlocklistAIPermissions::as_ref(ctx).computer_use_allowed_without_asking(
            terminal_view.id(),
            &scope,
            ctx,
        ) {
            return None;
        }
        if !computer_use::is_supported_on_current_platform() {
            log::warn!("Computer use is enabled for this run but isn't supported on this host");
            return None;
        }
        let cli_path = match std::env::current_exe().map(PathBuf::into_os_string) {
            Ok(path) => path.into_string().ok()?,
            Err(error) => {
                log::warn!(
                    "Can't give the harness computer use: failed to locate the CLI: {error}"
                );
                return None;
            }
        };
        let env = computer_use_mcp_env(&self.resolved_env_vars, |name| std::env::var_os(name));
        computer_use_mcp_server(
            harness,
            self.third_party_harness_model_config.as_ref(),
            cli_path,
            self.task_id.map(|task_id| task_id.to_string()),
            video_recording_enabled(),
            env,
        )
    }
}

fn attach_computer_use_mcp(servers: &mut ResolvedMCPServers, server: JSONMCPServer) {
    match servers
        .configs
        .entry(builtin::COMPUTER_USE_MCP_SERVER_NAME.to_owned())
    {
        Entry::Occupied(_) => log::info!(
            "Skipping the built-in computer use MCP server: a server named '{}' is already configured for this run",
            builtin::COMPUTER_USE_MCP_SERVER_NAME
        ),
        Entry::Vacant(entry) => {
            log::info!("Attaching the built-in computer use MCP server to this agent run");
            entry.insert(server);
            servers.installation_ids.insert(
                builtin::COMPUTER_USE_MCP_SERVER_NAME.to_owned(),
                builtin::COMPUTER_USE_MCP_INSTALLATION_UUID,
            );
            servers.harness_settings.insert(
                builtin::COMPUTER_USE_MCP_SERVER_NAME.to_owned(),
                HarnessMcpSettings {
                    forwarded_env_vars: COMPUTER_USE_MCP_FORWARDED_ENV_VARS
                        .iter()
                        .map(|name| (*name).to_owned())
                        .collect(),
                    tool_timeout: Some(COMPUTER_USE_MCP_TOOL_TIMEOUT),
                    // The server controls the computer, so it must not stay configured once the
                    // run that was allowed to use it ends.
                    run_scoped: true,
                    // Held mouse buttons, the screenshot that coordinates and `report_screenshot`
                    // refer to, and a recording in progress all live in the server process.
                    stateful: true,
                },
            );
        }
    }
}

/// Builds the stdio MCP server entry that serves computer use to a run of `harness` on `model`
/// from the CLI at `cli_path`, or `None` when `harness` can't be given the server. Screen
/// recordings and reported screenshots are attached to `run_id` when there is one; otherwise
/// recordings are saved locally and screenshots can't be reported.
fn computer_use_mcp_server(
    harness: Harness,
    model: Option<&HarnessModelConfig>,
    cli_path: String,
    run_id: Option<String>,
    recording_enabled: bool,
    env: HashMap<String, String>,
) -> Option<JSONMCPServer> {
    let model_family = computer_use_model_family(harness, model)?;
    let mut args: Vec<String> = ["computer-use-mcp", "--model-family", model_family]
        .map(str::to_owned)
        .to_vec();
    if !recording_enabled {
        args.push("--no-recording".to_owned());
    }
    if let Some(run_id) = run_id {
        args.extend(["--run-id".to_owned(), run_id]);
    }
    Some(JSONMCPServer {
        transport_type: JSONTransportType::CLIServer {
            command: cli_path,
            args,
            env,
            working_directory: None,
        },
    })
}

/// Collects [`COMPUTER_USE_MCP_ENV_VARS`] for the computer use MCP server, preferring the run's
/// resolved environment over this process's.
fn computer_use_mcp_env(
    resolved_env_vars: &HashMap<OsString, OsString>,
    process_env: impl Fn(&str) -> Option<OsString>,
) -> HashMap<String, String> {
    COMPUTER_USE_MCP_ENV_VARS
        .iter()
        .filter_map(|name| {
            let value = resolved_env_vars
                .get(OsStr::new(name))
                .cloned()
                .or_else(|| process_env(name))?;
            Some(((*name).to_owned(), value.into_string().ok()?))
        })
        .collect()
}

#[cfg(test)]
#[path = "mcp_startup_tests.rs"]
mod tests;
