//! Deterministic discovery of repository roots that may need independent build caches.
//!
//! Repositories are scanned in cache-key order. Each repository root is emitted before marked
//! descendants selected by a sorted depth-first walk, so scan limits always retain the same roots.
//! Cargo workspace members are excluded as standalone Rust roots so workspace crates share their
//! enclosing workspace cache.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};
use std::{fs, mem};

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use toml_edit::{DocumentMut, Item, Value};
use walkdir::{DirEntry, WalkDir};

use crate::{RepoCacheKey, RepositoryCacheSource};

pub(super) const DETECTION_CONCURRENCY: usize = 8;

const MAX_WALK_DEPTH: usize = 7;
const MAX_VISITED_DIRECTORIES: usize = 10_000;
const MAX_CHILD_CANDIDATES: usize = 32;
const CARGO_MANIFEST_FILENAME: &str = "Cargo.toml";
const MAX_CARGO_MANIFEST_BYTES: u64 = 1024 * 1024;

const IGNORED_DIRECTORIES: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    "Pods",
    "vendor",
    "dist",
    "build",
    ".venv",
    ".tox",
    "DerivedData",
];

const CODEBASE_MARKER_FILENAMES: &[&str] = &[
    "Brewfile",
    "bun.lock",
    "Podfile",
    "composer.json",
    "deno.lock",
    "go.mod",
    "go.work",
    ".golangci.yml",
    ".golangci.yaml",
    "gradlew",
    "build.gradle",
    "pom.xml",
    "mise.toml",
    ".mise.toml",
    ".tool-versions",
    "flake.nix",
    "shell.nix",
    "default.nix",
    "package-lock.json",
    "pnpm-lock.yaml",
    "poetry.lock",
    "requirements.txt",
    "Gemfile",
    "Cargo.toml",
    "Package.swift",
    "Tuist.swift",
    "tuist.toml",
    "uv.lock",
    "yarn.lock",
];

const CODEBASE_MARKER_PATHS: &[&[&str]] = &[
    &["mise", "config.toml"],
    &[".mise", "config.toml"],
    &[".config", "mise.toml"],
    &[".config", "mise", "config.toml"],
];

/// Canonical detection order: repository key, then root before normalized descendant paths.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(super) struct CandidateKey {
    pub repo_key: RepoCacheKey,
    pub normalized_relative_path: Option<PathBuf>,
}

#[derive(Clone, Debug)]
pub(super) struct CacheCandidate {
    pub key: CandidateKey,
    pub source: RepositoryCacheSource,
    /// Checkout root of the repository containing `source.cwd`.
    pub repository_root: PathBuf,
    pub relative_cache_dir: PathBuf,
    pub stable_child_id: Option<String>,
    /// True when the candidate directory is a Cargo workspace member discovered via another
    /// ecosystem's marker, so `"rust"` should be stripped from its planned cache modes.
    pub suppress_rust_mode: bool,
}

/// Emits one repository root followed by its distinct marked descendants.
///
/// Returning `false` means the receiver was dropped and all discovery must stop.
fn produce_repository_candidates(
    key: RepoCacheKey,
    source: RepositoryCacheSource,
    sender: &mpsc::Sender<CacheCandidate>,
) -> bool {
    let span = tracing::info_span!(
        target: "build_cache",
        "discover_repository_cache_roots",
        tags.cloud_agent = true,
        repo_key = %key,
        visited_directory_count = tracing::field::Empty,
        selected_child_count = tracing::field::Empty,
        skipped_cargo_workspace_member_count = tracing::field::Empty,
        truncation_reason = tracing::field::Empty,
    );
    let _guard = span.enter();
    let mut selected_paths = BTreeSet::new();
    let mut visited_directories = 1;
    let mut skipped_cargo_workspace_members = 0u64;
    let mut truncation = None;
    let mut receiver_open = sender
        .blocking_send(root_candidate(key.clone(), source.clone()))
        .is_ok();

    if receiver_open {
        let mut cargo_workspaces = CargoWorkspaces::default();
        cargo_workspaces.inspect_dir(PathBuf::new(), &source.cwd);
        let walker = WalkDir::new(&source.cwd)
            .min_depth(1)
            .max_depth(MAX_WALK_DEPTH)
            .follow_links(false)
            .follow_root_links(false)
            .sort_by_file_name()
            .into_iter()
            .filter_entry(|entry| {
                !(entry.file_type().is_symlink()
                    || entry.file_type().is_dir()
                        && IGNORED_DIRECTORIES
                            .iter()
                            .any(|ignored| entry.file_name() == *ignored))
            });

        'walk: for entry in walker {
            if sender.is_closed() {
                receiver_open = false;
                break;
            }
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    tracing::warn!(
                        target: "build_cache",
                        ?error,
                        "build cache root discovery skipped unreadable entry"
                    );
                    continue;
                }
            };
            if entry.file_type().is_dir() {
                if visited_directories == MAX_VISITED_DIRECTORIES {
                    truncation = Some(TruncationReason::DirectoryLimit);
                    break;
                }
                visited_directories += 1;
                // Files inside a depth-MAX_WALK_DEPTH directory exceed MAX_WALK_DEPTH and are never visited.
                if entry.depth() < MAX_WALK_DEPTH
                    && let Some(dir_rel) = normalize_relative_path(&source.cwd, entry.path())
                {
                    cargo_workspaces.inspect_dir(dir_rel, entry.path());
                }
            }
            let Some(path) = find_candidate_for_entry(&entry, &source.cwd) else {
                continue;
            };
            let Some(normalized_relative_path) = normalize_relative_path(&source.cwd, &path) else {
                continue;
            };
            let is_cargo_workspace_member = cargo_workspaces.is_member(&normalized_relative_path);
            if is_cargo_workspace_member && is_cargo_manifest_entry(&entry) {
                skipped_cargo_workspace_members += 1;
                continue;
            }
            if selected_paths.contains(&normalized_relative_path) {
                continue;
            }
            if selected_paths.len() == MAX_CHILD_CANDIDATES {
                truncation = Some(TruncationReason::CandidateLimit);
                break 'walk;
            }

            selected_paths.insert(normalized_relative_path.clone());
            let candidate = child_candidate(
                key.clone(),
                source.clone(),
                path,
                normalized_relative_path,
                is_cargo_workspace_member,
            );
            if sender.blocking_send(candidate).is_err() {
                receiver_open = false;
                break 'walk;
            }
        }
    }

    span.record("visited_directory_count", visited_directories as u64);
    span.record("selected_child_count", selected_paths.len() as u64);
    span.record(
        "skipped_cargo_workspace_member_count",
        skipped_cargo_workspace_members,
    );
    if let Some(reason) = truncation {
        span.record("truncation_reason", reason.as_str());
        tracing::warn!(
            target: "build_cache",
            truncation_reason = reason.as_str(),
            "build cache root discovery was truncated"
        );
    }
    receiver_open
}

#[derive(Clone, Copy, Debug)]
enum TruncationReason {
    DirectoryLimit,
    CandidateLimit,
}

impl TruncationReason {
    fn as_str(self) -> &'static str {
        match self {
            Self::DirectoryLimit => "directory_limit",
            Self::CandidateLimit => "candidate_limit",
        }
    }
}

/// A child of the current cache-setup span is entered on the blocking thread so per-repository
/// diagnostics retain the correct trace parent. Dropping the receiver unblocks a pending send and
/// cancels further scans.
pub(super) fn candidate_receiver(
    repositories: Vec<RepositoryCacheSource>,
) -> mpsc::Receiver<CacheCandidate> {
    let (sender, receiver) = mpsc::channel(DETECTION_CONCURRENCY);
    let discovery_span = tracing::info_span!(
        target: "build_cache",
        "discover_cache_roots",
        tags.cloud_agent = true,
    );
    tokio::task::spawn_blocking(move || {
        let _guard = discovery_span.enter();
        produce_candidates(repositories, sender);
    });
    receiver
}

pub(super) fn produce_candidates(
    repositories: Vec<RepositoryCacheSource>,
    sender: mpsc::Sender<CacheCandidate>,
) {
    let mut repositories = repositories
        .into_iter()
        .map(|source| (RepoCacheKey::derive(&source.identity), source))
        .collect::<Vec<_>>();
    repositories.sort();
    for (key, source) in repositories {
        if !produce_repository_candidates(key, source, &sender) {
            return;
        }
    }
}

fn root_candidate(key: RepoCacheKey, source: RepositoryCacheSource) -> CacheCandidate {
    CacheCandidate {
        relative_cache_dir: PathBuf::from("repos").join(key.as_str()),
        key: CandidateKey {
            repo_key: key,
            normalized_relative_path: None,
        },
        repository_root: source.cwd.clone(),
        source,
        stable_child_id: None,
        suppress_rust_mode: false,
    }
}

fn child_candidate(
    key: RepoCacheKey,
    mut source: RepositoryCacheSource,
    cwd: PathBuf,
    normalized_relative_path: PathBuf,
    suppress_rust_mode: bool,
) -> CacheCandidate {
    let stable_child_id = stable_child_id(&normalized_relative_path);
    let repository_root = mem::replace(&mut source.cwd, cwd);
    CacheCandidate {
        repository_root,
        relative_cache_dir: PathBuf::from("repos")
            .join(key.as_str())
            .join("nested")
            .join(&stable_child_id),
        key: CandidateKey {
            repo_key: key,
            normalized_relative_path: Some(normalized_relative_path),
        },
        source,
        stable_child_id: Some(stable_child_id),
        suppress_rust_mode,
    }
}

/// Hashes normalized path bytes so child cache identities are stable across Linux and macOS.
fn stable_child_id(normalized_relative_path: &Path) -> String {
    hex::encode(Sha256::digest(
        normalized_relative_path.as_os_str().as_encoded_bytes(),
    ))
}

/// Returns a non-empty, relative UTF-8 path containing only normal components.
fn normalize_relative_path(root: &Path, path: &Path) -> Option<PathBuf> {
    let relative = path.strip_prefix(root).ok()?;
    let mut normalized = PathBuf::new();
    for component in relative.components() {
        let Component::Normal(component) = component else {
            return None;
        };
        component.to_str()?;
        normalized.push(component);
    }
    if normalized.as_os_str().is_empty() {
        return None;
    }
    Some(normalized)
}

/// Returns the root for the most-specific codebase marker matched by `entry`.
fn find_candidate_for_entry(entry: &DirEntry, root: &Path) -> Option<PathBuf> {
    if entry.file_type().is_dir()
        && (entry.file_name() == "Tuist"
            || entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.ends_with(".xcodeproj") || name.ends_with(".xcworkspace")))
    {
        return entry.path().parent().map(Path::to_path_buf);
    }
    if !entry.file_type().is_file() {
        return None;
    }

    let relative = entry.path().strip_prefix(root).ok()?;
    let components = relative
        .components()
        .map(|component| match component {
            Component::Normal(component) => Some(component),
            Component::Prefix(_)
            | Component::RootDir
            | Component::CurDir
            | Component::ParentDir => None,
        })
        .collect::<Option<Vec<_>>>()?;
    let relative_marker_length = CODEBASE_MARKER_PATHS
        .iter()
        .filter(|marker| {
            components.len() >= marker.len()
                && components[components.len() - marker.len()..]
                    .iter()
                    .zip(**marker)
                    .all(|(component, marker)| component == marker)
        })
        .map(|marker| marker.len());
    let direct_marker_length = CODEBASE_MARKER_FILENAMES
        .iter()
        .any(|marker| entry.file_name() == *marker)
        .then_some(1);
    let marker_length = relative_marker_length.chain(direct_marker_length).max()?;
    let mut candidate = root.to_path_buf();
    for component in &components[..components.len() - marker_length] {
        candidate.push(component);
    }
    Some(candidate)
}

fn is_cargo_manifest_entry(entry: &DirEntry) -> bool {
    entry.file_type().is_file() && entry.file_name() == CARGO_MANIFEST_FILENAME
}

struct CargoWorkspace {
    members: GlobSet,
    exclude: Vec<PathBuf>,
}

impl CargoWorkspace {
    fn is_excluded(&self, relative_path: &Path) -> bool {
        self.exclude
            .iter()
            .any(|excluded| relative_path.starts_with(excluded))
    }

    fn includes_member(&self, relative_path: &Path) -> bool {
        self.members.is_match(relative_path) && !self.is_excluded(relative_path)
    }
}

struct ParsedCargoManifest {
    workspace: Option<CargoWorkspace>,
    package_workspace: Option<String>,
}

/// Tracks Cargo workspace membership during a single repository walk.
#[derive(Default)]
struct CargoWorkspaces {
    workspaces: BTreeMap<PathBuf, CargoWorkspace>,
    member_dirs: BTreeSet<PathBuf>,
}

impl CargoWorkspaces {
    /// Inspects `dir/Cargo.toml` on directory entry so enclosing workspaces and membership are
    /// known before visiting sibling entries that sort before `Cargo.toml`.
    fn inspect_dir(&mut self, dir_rel: PathBuf, dir: &Path) {
        let Some(manifest) = parse_cargo_manifest(&dir.join(CARGO_MANIFEST_FILENAME)) else {
            return;
        };
        if let Some(workspace) = manifest.workspace {
            self.workspaces.insert(dir_rel, workspace);
            return;
        }
        if !dir_rel.as_os_str().is_empty()
            && self.resolves_as_member(&dir_rel, manifest.package_workspace.as_deref())
        {
            self.member_dirs.insert(dir_rel);
        }
    }

    fn is_member(&self, normalized_relative_path: &Path) -> bool {
        self.member_dirs.contains(normalized_relative_path)
    }

    fn resolves_as_member(&self, dir_rel: &Path, package_workspace: Option<&str>) -> bool {
        if let Some(relative_workspace) = package_workspace {
            return resolve_repo_relative_path(dir_rel, relative_workspace).is_some_and(
                |target_root| {
                    self.workspaces.get(&target_root).is_some_and(|workspace| {
                        dir_rel.strip_prefix(&target_root).ok().is_some_and(|rel| {
                            !rel.as_os_str().is_empty() && !workspace.is_excluded(rel)
                        })
                    })
                },
            );
        }

        let Some((workspace_root, workspace)) = self.nearest_enclosing_workspace(dir_rel) else {
            return false;
        };
        dir_rel
            .strip_prefix(workspace_root)
            .ok()
            .is_some_and(|rel| !rel.as_os_str().is_empty() && workspace.includes_member(rel))
    }

    fn nearest_enclosing_workspace(&self, dir_rel: &Path) -> Option<(&Path, &CargoWorkspace)> {
        dir_rel.ancestors().skip(1).find_map(|ancestor| {
            self.workspaces
                .get_key_value(ancestor)
                .map(|(root, workspace)| (root.as_path(), workspace))
        })
    }
}

fn parse_cargo_manifest(path: &Path) -> Option<ParsedCargoManifest> {
    let metadata = fs::symlink_metadata(path).ok()?;
    if !metadata.file_type().is_file() || metadata.len() > MAX_CARGO_MANIFEST_BYTES {
        return None;
    }
    let contents = fs::read_to_string(path).ok()?;
    let document = contents.parse::<DocumentMut>().ok()?;
    let workspace = document
        .get("workspace")
        .and_then(Item::as_table_like)
        .map(|table| {
            let members = table
                .get("members")
                .and_then(Item::as_array)
                .into_iter()
                .flat_map(|array| array.iter().filter_map(Value::as_str));
            let exclude = table
                .get("exclude")
                .and_then(Item::as_array)
                .into_iter()
                .flat_map(|array| array.iter().filter_map(Value::as_str))
                .filter_map(normalize_exclude_path)
                .collect();
            CargoWorkspace {
                members: build_workspace_globset(members),
                exclude,
            }
        });
    let package_workspace = document
        .get("package")
        .and_then(Item::as_table_like)
        .and_then(|table| table.get("workspace"))
        .and_then(Item::as_str)
        .map(str::to_owned);
    Some(ParsedCargoManifest {
        workspace,
        package_workspace,
    })
}

fn build_workspace_globset<'a>(patterns: impl Iterator<Item = &'a str>) -> GlobSet {
    let mut builder = GlobSetBuilder::new();
    for pattern in patterns {
        let Some(normalized) = normalize_workspace_pattern(pattern) else {
            continue;
        };
        if let Ok(glob) = GlobBuilder::new(&normalized)
            .literal_separator(true)
            .build()
        {
            builder.add(glob);
        }
    }
    builder.build().unwrap_or_else(|_| GlobSet::empty())
}

fn normalize_workspace_pattern(pattern: &str) -> Option<String> {
    if pattern.starts_with('/') || pattern.starts_with('\\') {
        return None;
    }
    let mut parts = Vec::new();
    for part in pattern.split('/') {
        match part {
            "" | "." => continue,
            ".." => {
                parts.pop()?;
            }
            segment => parts.push(segment),
        }
    }
    if parts.is_empty() {
        return None;
    }
    Some(parts.join("/"))
}

fn normalize_exclude_path(path: &str) -> Option<PathBuf> {
    if path.starts_with('/') || path.starts_with('\\') {
        return None;
    }
    let mut normalized = PathBuf::new();
    for component in Path::new(path).components() {
        match component {
            Component::CurDir => {}
            Component::Normal(part) => normalized.push(part),
            Component::Prefix(_) | Component::RootDir | Component::ParentDir => return None,
        }
    }
    if normalized.as_os_str().is_empty() {
        return None;
    }
    Some(normalized)
}

fn resolve_repo_relative_path(base: &Path, relative: &str) -> Option<PathBuf> {
    let relative_path = Path::new(relative);
    if relative_path.is_absolute() {
        return None;
    }
    let mut resolved = base.to_path_buf();
    for component in relative_path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !resolved.pop() {
                    return None;
                }
            }
            Component::Normal(part) => resolved.push(part),
            Component::Prefix(_) | Component::RootDir => return None,
        }
    }
    Some(resolved)
}

#[cfg(test)]
#[path = "discovery_tests.rs"]
mod tests;
