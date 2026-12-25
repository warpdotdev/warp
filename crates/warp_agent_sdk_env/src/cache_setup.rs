use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use build_cache::{RepoIdentity, RepositoryCacheSource};
use cloud_object_models::SourceRepo;
use warp_isolation_platform::IsolationPlatformType;

const BUILD_CACHE_ROOT_ENV: &str = "WARP_BUILD_CACHE_ROOT";
/// Returns whether or not build caching should be set up for the given platform and environment-sourced
/// cache location.
pub fn should_setup_cache(
    platform: Option<IsolationPlatformType>,
    cache_root: Option<&OsStr>,
) -> bool {
    platform == Some(IsolationPlatformType::Namespace)
        && cache_root.is_some_and(|root| !root.is_empty())
}

/// Returns the persistent cache location, if enabled.
pub fn enabled_cache_root() -> Option<PathBuf> {
    let root = std::env::var_os(BUILD_CACHE_ROOT_ENV);
    if should_setup_cache(warp_isolation_platform::detect(), root.as_deref()) {
        root.map(Into::into)
    } else {
        None
    }
}

/// Convert a [`SourceRepo`] from the configured environment into the [`build_cache`] crate's
/// [`RepositoryCacheSource`] type.
pub fn repository_cache_source(
    repo: &SourceRepo,
    checkout_name: &str,
    working_dir: &Path,
) -> RepositoryCacheSource {
    let forge_host = repo.code_forge.unwrap_or_default().host();
    RepositoryCacheSource {
        name: format!("{}/{}", repo.owner, repo.repo),
        identity: RepoIdentity::new(forge_host, &repo.owner, &repo.repo),
        cwd: working_dir.join(checkout_name),
    }
}
