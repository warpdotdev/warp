//! Makes Warp-provided skills available to third-party harnesses (Claude Code,
//! Codex, Gemini) by symlinking them into a skill root each harness already searches
//! on its own.
//!
//! Oz reads `WARP_SKILL_DIRS` directly (see
//! `crate::ai::agent_sdk::driver::AgentDriver::load_skills_dirs`). Third-party
//! harnesses discover skills from their own skill roots instead, so this
//! module receives the same skill directories and symlinks each
//! skill folder into the harness's skill root, under the skill's own name.
//! The published name must match the real skill name (rather than some
//! namespaced alias) because an agent prompt, or another skill, may
//! reference a skill by that name. Skill frontmatter is never rewritten.
//! The feature-gated Factory MCP bootstrap is appended after these configured
//! sources, so a configured `factory-mcp` skill retains precedence. Oz's
//! harness-support skills (`oz-finish-task` and friends) follow when the run's
//! transport has no plugin install step to supply them (see
//! [`HarnessSupportSkills`]).
//! A task's deferred-repository skill is reserved at its canonical name:
//! configured sources cannot shadow it, and a non-sandbox conflict fails
//! harness setup instead of silently publishing an unusable alias.
//!
//! A publish target already counts as ours only when it is a symlink whose
//! canonical destination is this exact source directory — publishing is then
//! a no-op. A publish target's working directory is not guaranteed to be
//! fresh: a dormant harness session can wake for a follow-up and re-publish
//! into the same working directory it used before, so "is a symlink" alone
//! does not imply "is ours" (a foreign symlink can exist too, and repeated
//! runs need a real identity check, not an assumption). Anything else at the
//! target — a real file or directory, or a symlink pointing elsewhere or
//! nowhere — is a genuine conflict, resolved according to whether this run is
//! sandboxed (see `warp_isolation_platform::detect`):
//! - In a sandbox, we own the whole filesystem, so the published skill wins:
//!   the conflicting entry is renamed aside with a `.backup` suffix rather
//!   than deleted, so nothing is lost.
//! - Outside a sandbox (for example the self-hosted direct backend, which
//!   runs on a host we do not own) we never modify an entry that predates
//!   us. The skill is instead published under a `warp-<name>` alias (subject
//!   to the same ownership check), unless that alias also conflicts, in
//!   which case the skill is not published at all.
//!
//! Ordinary skill conflicts are logged (see `logging-and-error-reporting`).
//! A required skill conflict outside a sandbox is returned to harness setup.
//!
//! A symlink — never a copy — keeps a skill's relative paths (for example a
//! helper script the skill invokes) pointing at the real, versioned skill
//! tree.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

use ai::skills::resolve_skills_dirs;
use anyhow::{Context, Result};
use warp_core::paths::bundled_resources_dir;
use warp_core::safe_warn;
use warp_features::FeatureFlag;

use crate::ai::skills::{
    FACTORY_DEFERRED_REPOSITORIES_SKILL, factory_deferred_repositories_skill_path,
};

/// Suffix appended to a real (non-symlink) file or directory this module
/// moves aside, in a sandbox, so a published skill can take over its name.
/// The original content is preserved under this name rather than deleted.
const SANDBOX_BACKUP_SUFFIX: &str = ".backup";

/// Prefix used to publish a skill under an alternate name outside a sandbox,
/// when a real, non-symlink entry already occupies its real name.
const NON_SANDBOX_ALTERNATE_NAME_PREFIX: &str = "warp-";

pub(crate) const EXECUTION_FEATURE_FACTORY_THIRD_PARTY_MCP_MESSAGING: &str =
    "factory_third_party_mcp_messaging";
pub(crate) const EXECUTION_FEATURE_FACTORY_MCP_WAIT_FOR_EVENTS: &str =
    "factory_mcp_wait_for_events";

const CHILD_AGENT_ORCHESTRATION_SKILL: &str = "oz-child-agent-orchestration";
const WAIT_FOR_EVENTS_SKILL: &str = "wait-for-events";

/// Bundled harness-support skills to omit when the run supplies MCP equivalents.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct BundledHarnessSkillExclusions {
    pub(crate) omit_child_agent_orchestration: bool,
    pub(crate) omit_wait_for_events: bool,
}

impl BundledHarnessSkillExclusions {
    pub(crate) fn from_enabled_features(features: &[String]) -> Self {
        Self {
            omit_child_agent_orchestration: features
                .iter()
                .any(|f| f == EXECUTION_FEATURE_FACTORY_THIRD_PARTY_MCP_MESSAGING),
            omit_wait_for_events: features
                .iter()
                .any(|f| f == EXECUTION_FEATURE_FACTORY_MCP_WAIT_FOR_EVENTS),
        }
    }

    fn omits_skill(&self, source_dir: &Path) -> bool {
        let Some(name) = source_dir.file_name().and_then(|n| n.to_str()) else {
            return false;
        };
        (self.omit_child_agent_orchestration && name == CHILD_AGENT_ORCHESTRATION_SKILL)
            || (self.omit_wait_for_events && name == WAIT_FOR_EVENTS_SKILL)
    }
}

/// Where a run's Oz harness-support skills (`oz-finish-task`, `oz-report-pr`, ...) come from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HarnessSupportSkills {
    /// The harness's own plugin manager installs them from its marketplace at run start.
    Plugin,
    /// Published from the copies shipped in Warp's bundled resources, for transports that
    /// never run a plugin install.
    Bundled(BundledHarnessSkillExclusions),
}

/// The bundled directory holding Oz's harness-support skills, when the bundled resources are
/// available.
fn bundled_harness_support_skills_dir() -> Option<PathBuf> {
    bundled_resources_dir()
        .map(|root| root.join("bundled").join("harness_skills"))
        .filter(|dir| dir.is_dir())
}

pub(super) fn publish_skills_for_harness(
    skill_root: &Path,
    working_dir: &Path,
    is_sandbox: bool,
    configured_source_dirs: &[PathBuf],
    factory_repository_contract: bool,
    harness_support_skills: HarnessSupportSkills,
) -> Result<Vec<PathBuf>> {
    let source_dirs = resolve_skills_dirs(working_dir, configured_source_dirs.to_vec());
    let mut bundled_skill_dirs = bundled_factory_mcp_skill_dirs(bundled_resources_dir());
    if let HarnessSupportSkills::Bundled(exclusions) = harness_support_skills {
        bundled_skill_dirs.extend(
            skill_dirs_from_source_dirs(bundled_harness_support_skills_dir())
                .into_iter()
                .filter(|dir| !exclusions.omits_skill(dir)),
        );
    }
    let configured_skill_dirs = skill_dirs_from_source_dirs(&source_dirs);
    let deferred_skill_dir = if factory_repository_contract {
        Some(
            factory_deferred_repositories_skill_path()
                .context("bundled deferred repositories skill is unavailable")?,
        )
    } else {
        None
    };
    publish_skill_sources(
        skill_root,
        &configured_skill_dirs,
        &bundled_skill_dirs,
        deferred_skill_dir.as_deref(),
        is_sandbox,
    )
}

fn publish_skill_sources(
    skill_root: &Path,
    configured_skill_dirs: &[PathBuf],
    bundled_skill_dirs: &[PathBuf],
    deferred_skill_dir: Option<&Path>,
    is_sandbox: bool,
) -> Result<Vec<PathBuf>> {
    let mut published = Vec::new();
    if let Some(source) = deferred_skill_dir {
        let target = skill_root.join(FACTORY_DEFERRED_REPOSITORIES_SKILL);
        if !is_sandbox && matches!(inspect_target(&target, source)?, TargetOutcome::Foreign) {
            anyhow::bail!(
                "required deferred repositories skill conflicts at {}",
                target.display()
            );
        }
        let path = publish_skill(
            skill_root,
            FACTORY_DEFERRED_REPOSITORIES_SKILL,
            source,
            is_sandbox,
        )?
        .context("required deferred repositories skill was not published")?;
        if path != target {
            anyhow::bail!(
                "required deferred repositories skill was not published under its canonical name"
            );
        }
        published.push(path);
    }
    published.extend(publish_skill_dirs(
        skill_root,
        configured_skill_dirs
            .iter()
            .chain(bundled_skill_dirs)
            .filter(|source| {
                deferred_skill_dir.is_none()
                    || source.file_name() != Some(OsStr::new(FACTORY_DEFERRED_REPOSITORIES_SKILL))
            }),
        is_sandbox,
    ));
    Ok(published)
}

fn bundled_factory_mcp_skill_dirs(resources_dir: Option<PathBuf>) -> Vec<PathBuf> {
    if !FeatureFlag::FactoryMcp.is_enabled() {
        return Vec::new();
    }
    resources_dir
        .map(|resources_dir| {
            resources_dir
                .join("bundled")
                .join("skills")
                .join("factory-mcp")
        })
        .into_iter()
        .collect()
}

fn skill_dirs_from_source_dirs<I, P>(source_dirs: I) -> Vec<PathBuf>
where
    I: IntoIterator<Item = P>,
    P: AsRef<Path>,
{
    let mut skill_dirs = Vec::new();
    for source_dir in source_dirs {
        let source_dir = source_dir.as_ref();
        let entries = match fs::read_dir(source_dir) {
            Ok(entries) => entries,
            Err(err) => {
                safe_warn!(
                    safe: ("WARP_SKILL_DIRS publish: skipping an unreadable source directory"),
                    full: ("WARP_SKILL_DIRS publish: skipping '{}' — {err}", source_dir.display())
                );
                continue;
            }
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(err) => {
                    safe_warn!(
                        safe: ("WARP_SKILL_DIRS publish: failed to read a directory entry"),
                        full: (
                            "WARP_SKILL_DIRS publish: failed to read an entry in '{}': {err}",
                            source_dir.display()
                        )
                    );
                    continue;
                }
            };
            let skill_dir = entry.path();
            if skill_dir.is_dir() && skill_dir.join("SKILL.md").is_file() {
                skill_dirs.push(skill_dir);
            }
        }
    }
    skill_dirs
}

/// Publish every directory yielded by `skill_dirs` into `skill_root` as a
/// symlink under the skill's own name, pointing at the real skill folder.
/// Returns the paths of the published symlinks. See [`publish_skill`] for the
/// conflict-resolution behavior `is_sandbox` selects.
///
/// `skill_dirs` is most-specific-first: when two directories have the same
/// skill name, only the first is published under that name. This precedence
/// choice among our own sources is not logged as a conflict; only a conflict
/// with an entry that did not come from this pass is (see [`publish_skill`]).
///
/// A failure to publish one skill is logged and does not stop the rest. Does
/// nothing (not even creating `skill_root`) when `skill_dirs` is empty.
fn publish_skill_dirs<I, P>(skill_root: &Path, skill_dirs: I, is_sandbox: bool) -> Vec<PathBuf>
where
    I: IntoIterator<Item = P>,
    P: AsRef<Path>,
{
    let mut skill_dirs = skill_dirs.into_iter().peekable();
    if skill_dirs.peek().is_none() {
        return Vec::new();
    }

    let mut published_names = HashSet::new();
    let mut published = Vec::new();
    for source_path in skill_dirs {
        let source_path = source_path.as_ref();
        let Some(name) = source_path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !published_names.insert(name.to_owned()) {
            continue;
        }
        match publish_skill(skill_root, name, source_path, is_sandbox) {
            Ok(Some(path)) => published.push(path),
            Ok(None) => {}
            Err(err) => {
                safe_warn!(
                    safe: ("Harness skill publish: failed to publish a skill"),
                    full: ("Harness skill publish: failed to publish '{name}': {err:#}")
                );
            }
        }
    }
    published
}

/// Add the published skill symlinks to the repository-local Git exclude file.
///
/// Each pattern names one generated path relative to the repository root. This
/// avoids hiding unrelated files elsewhere under the harness's skill root.
/// Does nothing when `working_dir` is not in a Git worktree.
pub(super) fn exclude_published_skill_paths_from_git(
    working_dir: &Path,
    published_paths: &[PathBuf],
) {
    if published_paths.is_empty() {
        return;
    }
    if let Err(err) = write_published_skill_paths_to_git_exclude(working_dir, published_paths) {
        safe_warn!(
            safe: ("WARP_SKILL_DIRS publish: failed to exclude generated skill links from Git"),
            full: (
                "WARP_SKILL_DIRS publish: failed to exclude generated skill links under '{}': {err:#}",
                working_dir.display()
            )
        );
    }
}

fn write_published_skill_paths_to_git_exclude(
    working_dir: &Path,
    published_paths: &[PathBuf],
) -> Result<()> {
    let Ok(repository) = git2::Repository::discover(working_dir) else {
        return Ok(());
    };
    let Some(repository_root) = repository.workdir() else {
        return Ok(());
    };
    let exclude_path = repository.commondir().join("info").join("exclude");
    let existing = match fs::read_to_string(&exclude_path) {
        Ok(existing) => existing,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(err) => {
            return Err(err).with_context(|| {
                format!("failed to read Git exclude file {}", exclude_path.display())
            });
        }
    };
    let existing_patterns = existing.lines().collect::<HashSet<_>>();
    let mut additions = Vec::new();
    for path in published_paths {
        let relative_path = path.strip_prefix(repository_root).with_context(|| {
            format!(
                "published skill path {} is outside repository {}",
                path.display(),
                repository_root.display()
            )
        })?;
        let pattern = git_exclude_pattern(relative_path)?;
        if !existing_patterns.contains(pattern.as_str()) {
            additions.push(pattern);
        }
    }
    if additions.is_empty() {
        return Ok(());
    }

    if let Some(parent) = exclude_path.parent() {
        fs::create_dir_all(parent).with_context(|| {
            format!(
                "failed to create Git exclude directory {}",
                parent.display()
            )
        })?;
    }
    let mut appended = String::new();
    if !existing.is_empty() && !existing.ends_with('\n') {
        appended.push('\n');
    }
    for pattern in additions {
        appended.push_str(&pattern);
        appended.push('\n');
    }
    let mut exclude = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&exclude_path)
        .with_context(|| format!("failed to open Git exclude file {}", exclude_path.display()))?;
    exclude.write_all(appended.as_bytes()).with_context(|| {
        format!(
            "failed to update Git exclude file {}",
            exclude_path.display()
        )
    })
}

fn git_exclude_pattern(relative_path: &Path) -> Result<String> {
    let relative_path = relative_path.to_str().ok_or_else(|| {
        anyhow::anyhow!(
            "published skill path {} is not valid UTF-8",
            relative_path.display()
        )
    })?;
    if relative_path
        .chars()
        .any(|character| matches!(character, '\n' | '\r'))
    {
        anyhow::bail!("published skill path contains a line separator");
    }
    let mut pattern = String::from("/");
    for character in relative_path.chars() {
        if character == std::path::MAIN_SEPARATOR {
            pattern.push('/');
        } else if matches!(character, '\\' | ' ' | '*' | '?' | '[' | ']') {
            pattern.push('\\');
            pattern.push(character);
        } else {
            pattern.push(character);
        }
    }
    Ok(pattern)
}
/// Whether a publish target is already ours, missing, or occupied by
/// something foreign to us.
enum TargetOutcome {
    Missing,
    /// A symlink whose canonical destination is exactly `source_dir` — this
    /// target is already correctly published; nothing to do.
    Ours,
    /// A real file or directory, or a symlink pointing somewhere else (or
    /// nowhere, if broken) — a genuine conflict with something that
    /// predates this publish pass.
    Foreign,
}

/// Classify the filesystem entry, if any, at `target` relative to `source_dir`.
///
/// A working directory is not guaranteed to be fresh for every publish pass —
/// a dormant harness session can wake for a follow-up and re-publish into a
/// working directory it already used — so a repeat publish must recognize its
/// own earlier symlink by where it actually points, not merely by the fact
/// that *something* is a symlink there. Canonicalizing both sides makes the
/// comparison robust to a relative link, a `..` segment, or a symlinked
/// parent directory. A symlink whose destination no longer resolves (broken)
/// is treated as foreign, not ours.
fn inspect_target(target: &Path, source_dir: &Path) -> Result<TargetOutcome> {
    match fs::symlink_metadata(target) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            if points_at_our_source(target, source_dir) {
                Ok(TargetOutcome::Ours)
            } else {
                Ok(TargetOutcome::Foreign)
            }
        }
        Ok(_) => Ok(TargetOutcome::Foreign),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(TargetOutcome::Missing),
        Err(err) => {
            Err(anyhow::Error::from(err).context(format!("failed to inspect {}", target.display())))
        }
    }
}

/// Whether the symlink at `existing_symlink` resolves to the exact same real
/// path as `source_dir`. Returns `false` (not ours) for a broken symlink, or
/// if either path fails to canonicalize.
fn points_at_our_source(existing_symlink: &Path, source_dir: &Path) -> bool {
    let Ok(canonical_existing) = existing_symlink.canonicalize() else {
        return false;
    };
    let Ok(canonical_source) = source_dir.canonicalize() else {
        return false;
    };
    canonical_existing == canonical_source
}

fn create_symlink_at(source_dir: &Path, target: &Path) -> Result<Option<PathBuf>> {
    create_symlink(source_dir, target).with_context(|| {
        format!(
            "failed to symlink {} -> {}",
            target.display(),
            source_dir.display()
        )
    })?;
    Ok(Some(target.to_path_buf()))
}

/// Publish a single skill folder as `<skill_root>/<skill_name>`, symlinked to
/// `source_dir`. Returns the published symlink path, or `None` when the skill
/// was deliberately not published (see the non-sandbox double-conflict case
/// below) — that is not an error.
///
/// A target that is already a symlink resolving to `source_dir` is left
/// exactly as it is — a harmless no-op, correct whether this is the first
/// publish or a repeat pass into a reused working directory (see the module
/// docs). Anything else at the target is a genuine conflict, resolved
/// according to `is_sandbox`:
/// - In a sandbox, the published skill wins: the conflicting entry is moved
///   aside to `<skill_root>/<skill_name>.backup` (or a numbered variant if
///   that's already taken) rather than deleted, so nothing is lost.
/// - Outside a sandbox, the conflicting entry is left untouched, and the
///   skill is instead published as `<skill_root>/warp-<skill_name>` (subject
///   to the same ownership check). If that alternate name is itself
///   occupied by something foreign, the skill is not published under either
///   name.
///
/// Every conflict is logged via `safe_warn!` for later debugging — there is
/// no user-facing channel for this today.
pub(super) fn publish_skill(
    skill_root: &Path,
    skill_name: &str,
    source_dir: &Path,
    is_sandbox: bool,
) -> Result<Option<PathBuf>> {
    if !source_dir.join("SKILL.md").is_file() {
        anyhow::bail!(
            "source skill directory {} has no SKILL.md",
            source_dir.display()
        );
    }
    fs::create_dir_all(skill_root)
        .with_context(|| format!("failed to create skill root {}", skill_root.display()))?;
    let target = skill_root.join(skill_name);

    match inspect_target(&target, source_dir)? {
        TargetOutcome::Missing => return create_symlink_at(source_dir, &target),
        TargetOutcome::Ours => return Ok(Some(target)),
        TargetOutcome::Foreign => {}
    }

    // A foreign entry occupies `skill_name` — something that predates this
    // publish pass and isn't already our own symlink to this source.
    if is_sandbox {
        let backup = reserve_conflict_backup_path(&target)?;
        fs::rename(&target, &backup).with_context(|| {
            format!(
                "failed to move existing skill entry {} aside to {}",
                target.display(),
                backup.display()
            )
        })?;
        safe_warn!(
            safe: ("WARP_SKILL_DIRS publish: replaced a conflicting skill entry in a sandbox, backing up the original"),
            full: (
                "WARP_SKILL_DIRS publish: replaced skill '{skill_name}' at {} with {}, backing up the original to {}",
                target.display(), source_dir.display(), backup.display()
            )
        );
        return create_symlink_at(source_dir, &target);
    }

    // Outside a sandbox: never modify an entry that predates us. Try the
    // `warp-<name>` alternate name instead.
    let alt_name = format!("{NON_SANDBOX_ALTERNATE_NAME_PREFIX}{skill_name}");
    let alt_target = skill_root.join(&alt_name);
    match inspect_target(&alt_target, source_dir)? {
        TargetOutcome::Foreign => {
            safe_warn!(
                safe: ("WARP_SKILL_DIRS publish: a skill conflict outside a sandbox also collided under its alternate name; the skill was not published"),
                full: (
                    "WARP_SKILL_DIRS publish: skill '{skill_name}' conflicts with an existing entry at {} (left untouched); the alternate name {} is also occupied, so the skill from {} was not published under either name",
                    target.display(), alt_target.display(), source_dir.display()
                )
            );
            Ok(None)
        }
        TargetOutcome::Ours => {
            // Already correctly published as the alternate name from an
            // earlier pass into this same working directory — a no-op.
            Ok(Some(alt_target))
        }
        TargetOutcome::Missing => {
            safe_warn!(
                safe: ("WARP_SKILL_DIRS publish: a skill conflicted outside a sandbox; the original was left as-is and the skill was published under an alternate name"),
                full: (
                    "WARP_SKILL_DIRS publish: skill '{skill_name}' conflicts with an existing entry at {} (left untouched); published {} as {} instead",
                    target.display(), source_dir.display(), alt_target.display()
                )
            );
            create_symlink_at(source_dir, &alt_target)
        }
    }
}

/// Find an unused path to move an overridden skill entry aside to, by
/// appending [`SANDBOX_BACKUP_SUFFIX`] to `target`'s file name, then a
/// numeric suffix if that's already taken. Bails rather than risk silently
/// colliding with (and losing) an earlier backup.
///
/// Uses [`fs::symlink_metadata`] rather than [`Path::exists`] to detect an
/// occupied candidate, so a dangling symlink (which `exists` reports as
/// absent) still counts as taken.
fn reserve_conflict_backup_path(target: &Path) -> Result<PathBuf> {
    let name = target.file_name().and_then(|n| n.to_str()).ok_or_else(|| {
        anyhow::anyhow!("skill target path {} has no file name", target.display())
    })?;
    let is_occupied = |path: &Path| fs::symlink_metadata(path).is_ok();
    let first_choice = target.with_file_name(format!("{name}{SANDBOX_BACKUP_SUFFIX}"));
    if !is_occupied(&first_choice) {
        return Ok(first_choice);
    }
    const MAX_BACKUP_ATTEMPTS: u32 = 20;
    for suffix in 2..=MAX_BACKUP_ATTEMPTS {
        let candidate = target.with_file_name(format!("{name}{SANDBOX_BACKUP_SUFFIX}-{suffix}"));
        if !is_occupied(&candidate) {
            return Ok(candidate);
        }
    }
    anyhow::bail!(
        "could not find a free backup path for {} after {MAX_BACKUP_ATTEMPTS} attempts",
        target.display()
    )
}

#[cfg(unix)]
pub(crate) fn create_symlink(source: &Path, target: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(source, target)
}

#[cfg(windows)]
pub(crate) fn create_symlink(source: &Path, target: &Path) -> std::io::Result<()> {
    std::os::windows::fs::symlink_dir(source, target)
}

#[cfg(test)]
#[path = "skill_dirs_publish_tests.rs"]
mod tests;
