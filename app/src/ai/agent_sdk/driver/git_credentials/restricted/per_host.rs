use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail, ensure};
use chrono::{DateTime, Utc};
use cloud_object_models::{CodeForge as RuntimeForge, SourceRepo};
use instant::Instant;
use serde_yaml::Value;
use warp_cli::agent::validate_git_host;
use warp_graphql::queries::execution_config::CodeForge;
use warp_graphql::queries::task_restricted_git_credentials::{
    GitHubCredentialMode, RestrictedTaskGitCredential, RestrictedTaskGitCredentialsOutput,
    TaskGitCredentialProvider as Provider,
};

use super::super::{
    DEFAULT_GIT_EMAIL, DEFAULT_GIT_NAME, GH_HOSTS_FILENAME, git_credentials_line, home_dir,
    read_cli_configuration, record_host_identities, remove_credentials_for_hosts,
    replace_secret_file, unique_credentials_by_host, update_assignment_git_identity,
    write_gh_hosts_yml, write_git_credentials,
};
use super::{
    CredentialStoreCleanupError, ManagedStore, ManagedStoreOwner, REFRESH_FALLBACK_INTERVAL,
    SUPPORTED_PROVIDERS, apply_refresh, check_store_directory, git_config, install_host_helper,
    install_rewrites, managed_expiry, provider_for_host, refresh_interval, update_refresh_at,
    with_store,
};
use crate::server::server_api::ai::{GitCredential, TaskGitCredentialsError, credential_forge};

pub(super) type HostPolicies = HashMap<String, HostPolicy>;

pub(super) struct HostPolicy {
    provider: Provider,
    managed: Option<ManagedIdentity>,
    git_file: Option<PathBuf>,
    expires_at: Option<Instant>,
    revoked: bool,
}

#[derive(PartialEq)]
struct ManagedIdentity {
    username: String,
    email: String,
    scope: String,
}

struct Batch {
    credentials: Vec<GitCredential>,
    policies: HostPolicies,
    refresh_at: HashMap<Provider, Instant>,
    failed: Vec<String>,
    removed: Vec<String>,
}

fn provider(credential: &RestrictedTaskGitCredential) -> Result<Provider> {
    let known = provider_for_host(&credential.host);
    let provider = match credential.code_forge {
        Some(CodeForge::GitHub) => Provider::Github,
        Some(CodeForge::GitLab) if known == Some(Provider::Gitlab) => Provider::Gitlab,
        Some(CodeForge::AzureDevOps) if known == Some(Provider::AzureDevops) => {
            Provider::AzureDevops
        }
        None if known == Some(Provider::CodeStorage) => Provider::CodeStorage,
        None if known == Some(Provider::Gitlab) => Provider::Gitlab,
        None if known == Some(Provider::AzureDevops) => Provider::AzureDevops,
        None | Some(CodeForge::Unknown | CodeForge::GitLab | CodeForge::AzureDevOps) => {
            bail!("Missing or invalid code forge in per-host Git credentials")
        }
    };
    ensure!(
        known.is_none_or(|known| known == provider)
            && (provider == Provider::Github) == credential.github_credential_mode.is_some(),
        "Git credential host, forge and GitHub mode do not agree"
    );
    Ok(provider)
}

fn validate(
    response: RestrictedTaskGitCredentialsOutput,
    previous: Option<&HostPolicies>,
    providers: &[Provider],
    wall_now: DateTime<Utc>,
    now: Instant,
) -> Result<Batch> {
    ensure!(
        response.github_credential_mode == GitHubCredentialMode::RestrictedInstallation,
        "Expected restricted GitHub credentials"
    );
    let removed = response
        .removed_hosts
        .context("Missing per-host credential removals")?;
    let mut seen = HashSet::new();
    for host in response
        .credentials
        .iter()
        .map(|c| &c.host)
        .chain(&response.failed_hosts)
        .chain(&removed)
    {
        validate_git_host(host).map_err(anyhow::Error::msg)?;
        ensure!(
            !host.contains('*') && seen.insert(host),
            "Invalid or conflicting per-host credential outcomes"
        );
        if let Some(previous) = previous {
            ensure!(
                previous
                    .get(host)
                    .is_some_and(|policy| providers.contains(&policy.provider)),
                "Unexpected host in per-host credential refresh"
            );
        }
    }
    let mut policies = HashMap::new();
    let mut credentials = Vec::new();
    let mut refresh_at = HashMap::new();
    for credential in response.credentials {
        let provider = provider(&credential)?;
        let (managed, expires_at) = match credential.github_credential_mode {
            Some(GitHubCredentialMode::RestrictedInstallation) => {
                let expiry = managed_expiry(&credential, wall_now, now)?;
                let identity = ManagedIdentity {
                    username: credential.username.clone().context("Missing bot name")?,
                    email: credential.email.clone().context("Missing bot email")?,
                    scope: credential
                        .repository_scope
                        .clone()
                        .context("Missing repository scope")?,
                };
                (Some(identity), Some(expiry))
            }
            Some(GitHubCredentialMode::Legacy) | None => (None, None),
        };
        if let Some(previous) = previous {
            let expected = &previous[&credential.host];
            ensure!(
                !expected.revoked && expected.provider == provider && expected.managed == managed,
                "Git credential refresh changed host policy, repository scope or bot identity"
            );
        }
        let deadline = now + refresh_interval(&credential, wall_now);
        refresh_at
            .entry(provider)
            .and_modify(|old: &mut Instant| *old = (*old).min(deadline))
            .or_insert(deadline);
        policies.insert(
            credential.host.clone(),
            HostPolicy {
                provider,
                managed,
                expires_at,
                git_file: None,
                revoked: false,
            },
        );
        credentials.push(GitCredential {
            code_forge: credential.code_forge.map(credential_forge),
            host: credential.host,
            token: credential.token,
            username: credential.username,
            email: credential.email,
            refresh_after: None,
        });
    }
    if previous.is_none() {
        ensure!(
            response.failed_hosts.is_empty()
                && removed.is_empty()
                && policies.values().any(|policy| policy.managed.is_some()),
            "Per-host bootstrap requires all managed GitHub credentials"
        );
    }
    Ok(Batch {
        credentials: unique_credentials_by_host(&credentials)?,
        policies,
        refresh_at,
        failed: response.failed_hosts,
        removed,
    })
}

pub(super) fn require_checkout_hosts<'a>(
    policies: &HostPolicies,
    repositories: impl IntoIterator<Item = &'a SourceRepo>,
) -> Result<()> {
    for repo in repositories {
        let expected = match repo.code_forge {
            Some(RuntimeForge::GitHub) => Provider::Github,
            Some(RuntimeForge::GitLab) => Provider::Gitlab,
            Some(RuntimeForge::AzureDevOps) => Provider::AzureDevops,
            Some(RuntimeForge::None | RuntimeForge::Unknown) | None => {
                bail!("Unsupported checkout forge")
            }
        };
        let requires_managed =
            expected == Provider::Github && repo.code_forge_instance_uid.is_some();
        ensure!(
            policies.get(repo.host()).is_some_and(|policy| {
                !policy.revoked
                    && policy.provider == expected
                    && (!requires_managed || policy.managed.is_some())
            }),
            "Missing or mismatched Git credentials for checkout host {}",
            repo.host()
        );
    }
    Ok(())
}

pub(super) fn bootstrap(
    store: &mut ManagedStore,
    response: RestrictedTaskGitCredentialsOutput,
    repositories: &[SourceRepo],
    prepared_checkouts: Option<&[(PathBuf, &str)]>,
) -> Result<()> {
    let mut batch = validate(
        response,
        None,
        &SUPPORTED_PROVIDERS,
        Utc::now(),
        Instant::now(),
    )?;
    require_checkout_hosts(&batch.policies, repositories)?;
    git_config(&["--replace-all", "credential.helper", ""])?;
    let other_file = home_dir()?.join(".git-credentials");
    for (index, credential) in batch.credentials.iter().enumerate() {
        let host = &credential.host;
        let policy = batch
            .policies
            .get_mut(host)
            .context("Missing host policy")?;
        if policy.provider == Provider::Github {
            // Use indexes instead of hostnames so ports and other authority syntax never become paths.
            policy.git_file = Some(store.directory.join(format!("host-{index}")));
        }
        install_host_helper(host, policy.git_file.as_deref().unwrap_or(&other_file))?;
        install_rewrites(host)?;
    }
    store.per_host = Some(batch.policies);
    store.provider_refresh_at = batch.refresh_at;
    update_refresh_at(store, Instant::now());
    write(store, &batch.credentials)?;
    if let Some(checkouts) = prepared_checkouts {
        update_assignment_git_identity(&batch.credentials, checkouts);
    } else {
        git_config(&["--replace-all", "user.name", DEFAULT_GIT_NAME])?;
        git_config(&["--replace-all", "user.email", DEFAULT_GIT_EMAIL])?;
    }
    record_host_identities(&batch.credentials);
    Ok(())
}

fn write(store: &mut ManagedStore, credentials: &[GitCredential]) -> Result<()> {
    let policies = store.per_host.as_ref().context("Missing per-host store")?;
    check_store_directory(&store.directory)?;
    check_store_directory(&store.directory.join("gh"))?;
    let mut other = Vec::new();
    for credential in credentials {
        let policy = &policies[&credential.host];
        if let Some(path) = &policy.git_file {
            let mut git = credential.clone();
            if policy.managed.is_some() {
                ensure!(
                    policy
                        .expires_at
                        .is_some_and(|expiry| expiry > Instant::now()),
                    "Restricted GitHub credential expired before installation"
                );
                git.username = None;
            }
            replace_secret_file(path, &format!("{}\n", git_credentials_line(&git)))?;
        } else {
            other.push(credential.clone());
        }
    }
    write_gh_hosts_yml(credentials, &store.directory.join("gh"))?;
    write_git_credentials(&other)?;
    store.expires_at = policies
        .values()
        .filter_map(|policy| policy.expires_at)
        .min();
    Ok(())
}

fn remove_file(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn clear_gh_hosts(directory: &Path, hosts: &[&str]) -> Result<()> {
    let gh = directory.join("gh");
    check_store_directory(&gh)?;
    let path = gh.join(GH_HOSTS_FILENAME);
    let mut configuration = read_cli_configuration(&path)?;
    for host in hosts {
        configuration.remove(&Value::String((*host).to_owned()));
    }
    remove_file(&gh.join("hosts.yml.tmp"))?;
    if configuration.is_empty() {
        remove_file(&path)
    } else {
        replace_secret_file(&path, &serde_yaml::to_string(&configuration)?)
    }
}

pub(super) fn clear(
    store: &mut ManagedStore,
    should_clear: impl Fn(&str, Option<Instant>) -> bool,
) -> Result<()> {
    let policies = store.per_host.as_mut().context("Missing per-host store")?;
    check_store_directory(&store.directory).map_err(CredentialStoreCleanupError)?;
    let mut error = None;
    let mut github = Vec::new();
    let mut others = Vec::new();
    for (host, policy) in policies.iter() {
        if !should_clear(host, policy.expires_at) {
            continue;
        }
        if let Some(path) = &policy.git_file {
            github.push(host.as_str());
            if let Err(err) = remove_file(path) {
                error = Some(err);
            }
        } else {
            others.push(host.clone());
        }
    }
    if !github.is_empty()
        && let Err(err) = clear_gh_hosts(&store.directory, &github)
    {
        error = Some(err);
    }
    if let Err(err) = remove_credentials_for_hosts(&others) {
        error = Some(err);
    }
    if let Some(error) = error {
        return Err(CredentialStoreCleanupError(error).into());
    }
    for (host, policy) in policies.iter_mut() {
        if should_clear(host, policy.expires_at) {
            policy.expires_at = None;
        }
    }
    store.expires_at = policies
        .values()
        .filter_map(|policy| policy.expires_at)
        .min();
    Ok(())
}

pub(super) fn refresh(
    owner: &ManagedStoreOwner,
    response: RestrictedTaskGitCredentialsOutput,
    providers: &[Provider],
) -> Result<(), TaskGitCredentialsError> {
    let now = Instant::now();
    let result = with_store(owner, |store| {
        let policies = store.per_host.as_ref().context("Missing per-host store")?;
        let batch = validate(response, Some(policies), providers, Utc::now(), now)?;
        let clear_hosts: HashSet<_> = policies
            .iter()
            .filter(|(host, policy)| {
                providers.contains(&policy.provider)
                    && !batch.policies.contains_key(*host)
                    && (policy.managed.is_some() || !batch.failed.contains(host))
            })
            .map(|(host, _)| host.clone())
            .collect();
        clear(store, |host, _| clear_hosts.contains(host))?;
        let policies = store.per_host.as_mut().context("Missing per-host store")?;
        for host in batch.removed {
            policies
                .get_mut(&host)
                .context("Missing removed host policy")?
                .revoked = true;
        }
        for (host, current) in batch.policies {
            policies
                .get_mut(&host)
                .context("Missing host policy")?
                .expires_at = current.expires_at;
        }
        store
            .provider_refresh_at
            .retain(|provider, _| !providers.contains(provider));
        store.provider_refresh_at.extend(batch.refresh_at);
        for host in &batch.failed {
            store
                .provider_refresh_at
                .insert(policies[host].provider, now + REFRESH_FALLBACK_INTERVAL);
        }
        update_refresh_at(store, now);
        write(store, &batch.credentials)?;
        Ok(batch.failed.is_empty())
    });
    match result {
        Ok(true) => Ok(()),
        Ok(false) => Err(TaskGitCredentialsError::Request(anyhow!(
            "Some Git credentials failed to refresh"
        ))),
        Err(error) => apply_refresh(owner, Err(TaskGitCredentialsError::Request(error))),
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
#[path = "per_host_tests.rs"]
mod tests;
