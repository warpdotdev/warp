use std::collections::{HashMap, HashSet};
#[cfg(feature = "local_fs")]
use std::ffi::OsStr;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use ai::hooks::HookFormat;
#[cfg(feature = "local_fs")]
use anyhow::bail;
use anyhow::{Context as _, ensure};
use serde::{Deserialize, Serialize};
use warp_cli::agent::RepositoryIdentity;

#[cfg(any(test, feature = "local_fs"))]
use super::environment_checkout_protocol::CheckoutBatch;
use super::environment_checkout_protocol::CheckoutRequest;

pub(super) const MODE_ENV: &str = "OZ_REPOSITORY_PREPARATION_MODE";
pub(super) const FILE_ENV: &str = "OZ_REPOSITORY_PREPARATION_FILE";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DeferredHookSpec {
    pub repo: RepositoryIdentity,
    pub path: String,
    pub format: HookFormat,
    pub strict: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CheckoutMarker {
    pub repo: RepositoryIdentity,
    pub checkout_path: PathBuf,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PreparationRepository {
    pub source: RepositoryIdentity,
    pub request: CheckoutRequest,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PreparationPolicy {
    pub task_id: String,
    pub execution_id: String,
    pub working_dir: PathBuf,
    pub supports_deferred_repositories: bool,
    pub eager: Vec<PreparationRepository>,
    pub deferred: Vec<PreparationRepository>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deferred_git_identities: Option<HashMap<String, (String, String)>>,
    #[serde(default)]
    pub deferred_hooks: Vec<DeferredHookSpec>,
}

impl PreparationPolicy {
    pub(super) fn bind_deferred_git_identities(&mut self) -> anyhow::Result<()> {
        let mut identities = HashMap::new();
        for record in &self.deferred {
            let host = record.request.source.host();
            let identity = super::git_credentials::recorded_identity_for_host(host)
                .context("Missing Git identity for deferred checkout host")?;
            identities.insert(host.to_owned(), identity);
        }
        self.deferred_git_identities = Some(identities);
        Ok(())
    }

    pub(super) fn validate(&self) -> anyhow::Result<()> {
        ensure!(
            !self.task_id.is_empty() && !self.execution_id.is_empty(),
            "missing execution preparation binding"
        );
        ensure!(
            self.working_dir.is_absolute(),
            "preparation root must be absolute"
        );
        ensure!(
            self.supports_deferred_repositories || self.deferred.is_empty(),
            "disabled deferred preparation has repositories"
        );
        ensure!(
            self.supports_deferred_repositories || self.deferred_hooks.is_empty(),
            "disabled deferred preparation has deferred hooks"
        );
        ensure!(
            self.eager.len() <= 128 && self.deferred.len() <= 128,
            "preparation repository limit exceeded"
        );
        let mut identities = HashSet::new();
        if let Some(authors) = &self.deferred_git_identities {
            ensure!(
                self.deferred
                    .iter()
                    .all(|entry| authors.contains_key(entry.request.source.host())),
                "missing Git identity for deferred checkout host"
            );
        }
        for record in self.eager.iter().chain(&self.deferred) {
            record.request.validate().map_err(anyhow::Error::msg)?;
            let original = CheckoutRequest {
                source: record.source.clone(),
                checkout_name: record.source.repo_name.clone(),
                ..record.request.clone()
            };
            original.validate().map_err(anyhow::Error::msg)?;
            ensure!(
                record.request.checkout_name == record.source.repo_name,
                "preparation checkout must retain source name"
            );
            ensure!(
                identities.insert(record.source.identity()),
                "duplicate preparation identity"
            );
        }
        let deferred_identities = self
            .deferred
            .iter()
            .map(|record| record.source.identity())
            .collect::<HashSet<_>>();
        for hook in &self.deferred_hooks {
            ensure!(
                deferred_identities.contains(&hook.repo.identity()),
                "deferred hook references repository not in deferred preparation"
            );
        }
        Ok(())
    }

    #[cfg(any(test, feature = "local_fs"))]
    pub(super) fn resolve(
        &self,
        batch: &mut CheckoutBatch,
        strict: bool,
        cleanup: bool,
    ) -> anyhow::Result<Vec<Option<RepositoryIdentity>>> {
        self.validate()?;
        ensure!(
            batch.working_dir == self.working_dir,
            "checkout root does not match execution preparation"
        );
        ensure!(
            !strict || !cleanup,
            "strict checkout cannot clean up origins"
        );
        let mut logical_sources = Vec::with_capacity(batch.repositories.len());
        for request in &mut batch.repositories {
            if strict {
                let record = self
                    .deferred
                    .iter()
                    .find(|record| record.source.identity() == request.source.identity())
                    .context("repository is not in execution deferred preparation")?;
                let checkout_name = request.checkout_name.clone();
                *request = record.request.clone();
                request.checkout_name = checkout_name;
                logical_sources.push(Some(record.source.clone()));
            } else {
                let permitted = self.eager.iter().any(|record| {
                    let mut eager = record.request.clone();
                    eager.remove_origin = false;
                    eager == *request && (!cleanup || record.request.remove_origin)
                });
                ensure!(
                    permitted,
                    "explicit checkout does not match execution eager preparation"
                );
                logical_sources.push(None);
            }
        }
        batch.validate().map_err(anyhow::Error::msg)?;
        Ok(logical_sources)
    }
}

pub(super) struct PreparationFile {
    directory: tempfile::TempDir,
}

impl PreparationFile {
    pub(super) fn create(
        policy: &PreparationPolicy,
        task_id: &str,
        working_dir: &Path,
    ) -> anyhow::Result<Self> {
        policy.validate()?;
        ensure!(
            policy.task_id == task_id && policy.working_dir == working_dir,
            "execution preparation launch binding mismatch"
        );
        #[cfg(unix)]
        let directory = {
            use std::os::unix::fs::PermissionsExt as _;
            tempfile::Builder::new()
                .permissions(std::fs::Permissions::from_mode(0o700))
                .tempdir()?
        };
        #[cfg(not(unix))]
        let directory = tempfile::tempdir()?;
        let file = Self { directory };
        std::fs::create_dir(file.checkouts_dir())?;
        std::fs::write(file.path(), serde_json::to_vec(policy)?)?;
        Ok(file)
    }

    fn path(&self) -> PathBuf {
        self.directory.path().join("preparation.json")
    }

    pub(super) fn checkouts_dir(&self) -> PathBuf {
        self.directory.path().join("checkouts")
    }
}

pub(super) fn launch_environment(
    policy: Option<&PreparationPolicy>,
    task_id: Option<&str>,
    working_dir: &Path,
    env: &mut HashMap<OsString, OsString>,
) -> anyhow::Result<Option<PreparationFile>> {
    for name in ["OZ_WORKSPACE_ROOT", "WARP_WORKSPACE_ROOT"] {
        env.insert(name.into(), working_dir.as_os_str().to_owned());
    }
    for name in ["OZ_RUN_ID", "WARP_RUN_ID"] {
        env.insert(name.into(), task_id.unwrap_or_default().into());
    }
    let file = match policy {
        Some(policy) => {
            let file = PreparationFile::create(
                policy,
                task_id.context("execution preparation requires a task")?,
                working_dir,
            )?;
            env.insert(MODE_ENV.into(), "execution".into());
            env.insert(FILE_ENV.into(), file.path().into_os_string());
            env.insert(
                "WARP_EXECUTION_ID".into(),
                policy.execution_id.clone().into(),
            );
            Some(file)
        }
        None => {
            env.insert(MODE_ENV.into(), "legacy".into());
            env.insert(FILE_ENV.into(), OsString::new());
            env.insert("WARP_EXECUTION_ID".into(), OsString::new());
            None
        }
    };
    Ok(file)
}

#[cfg(feature = "local_fs")]
pub(super) struct ResolvedPreparation {
    pub policy: PreparationPolicy,
    pub checkouts_dir: PathBuf,
    pub logical_sources: Vec<Option<RepositoryIdentity>>,
}

#[cfg(feature = "local_fs")]
pub(super) fn write_checkout_marker(
    checkouts_dir: &Path,
    marker: &CheckoutMarker,
) -> anyhow::Result<()> {
    use std::io::Write as _;

    let bytes = serde_json::to_vec(marker)?;
    let mut temp = tempfile::Builder::new()
        .prefix(".marker-")
        .suffix(".tmp")
        .tempfile_in(checkouts_dir)
        .context("could not create temporary checkout marker")?;
    temp.write_all(&bytes)
        .context("could not write checkout marker")?;
    temp.as_file()
        .sync_all()
        .context("could not sync checkout marker")?;
    let target = checkouts_dir.join(format!("{}.json", uuid::Uuid::new_v4()));
    temp.persist(&target)
        .map_err(|error| error.error)
        .context("could not persist checkout marker")?;
    Ok(())
}

#[cfg(feature = "local_fs")]
pub(super) fn resolve_from_environment(
    batch: &mut CheckoutBatch,
    strict: bool,
    cleanup: bool,
) -> anyhow::Result<Option<ResolvedPreparation>> {
    let env: HashMap<_, _> = std::env::vars_os().collect();
    let value = |name: &str| env.get(OsStr::new(name)).filter(|value| !value.is_empty());
    let mode = value(MODE_ENV)
        .map(|value| value.to_str().context("invalid preparation mode encoding"))
        .transpose()?;
    match mode {
        Some("execution") => {
            let path = value(FILE_ENV).context("execution preparation file is missing")?;
            let policy_path = Path::new(path);
            ensure!(
                policy_path.is_absolute(),
                "execution preparation path must be absolute"
            );
            let bytes =
                std::fs::read(policy_path).context("could not read execution preparation")?;
            let policy: PreparationPolicy =
                serde_json::from_slice(&bytes).context("invalid execution preparation")?;
            for name in ["OZ_RUN_ID", "WARP_RUN_ID"] {
                ensure!(
                    value(name) == Some(&OsString::from(&policy.task_id)),
                    "execution preparation task mismatch"
                );
            }
            ensure!(
                value("WARP_EXECUTION_ID") == Some(&OsString::from(&policy.execution_id)),
                "execution preparation execution mismatch"
            );
            for name in ["OZ_WORKSPACE_ROOT", "WARP_WORKSPACE_ROOT"] {
                ensure!(
                    value(name).map(PathBuf::from).as_ref() == Some(&policy.working_dir),
                    "execution preparation root mismatch"
                );
            }
            ensure!(
                dunce::canonicalize(&policy.working_dir)? == policy.working_dir,
                "execution preparation root is not canonical"
            );
            let logical_sources = policy.resolve(batch, strict, cleanup)?;
            let checkouts_dir = policy_path
                .parent()
                .context("execution preparation path has no parent directory")?
                .join("checkouts");
            Ok(Some(ResolvedPreparation {
                policy,
                checkouts_dir,
                logical_sources,
            }))
        }
        Some("legacy") => {
            ensure!(
                value(FILE_ENV).is_none() && value("WARP_EXECUTION_ID").is_none(),
                "legacy preparation inherited execution state"
            );
            Ok(None)
        }
        None if value(FILE_ENV).is_none() && value("WARP_EXECUTION_ID").is_none() => Ok(None),
        Some(_) | None => bail!("execution preparation mode is missing or invalid"),
    }
}

#[cfg(test)]
#[path = "environment_preparation_tests.rs"]
mod tests;
