//! Resolves the skill reference files in a Factory definition's skill folders, and the references
//! the server resolved from the Factory's imports. Sources are checked out outside the working
//! directory, and the selected skills are linked into a generated skill folder placed right after
//! the folder that owns the references. Resolution never fails a run: each problem is recorded as
//! an unresolved entry and the rest still loads.

use std::collections::{HashMap, HashSet, hash_map};
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

use ai::skills::{
    ReferencedSkillSource, SKILL_PROVIDER_DEFINITIONS, SkillGlobMatcher, SkillReferenceEntry,
    SkillReferenceFile, SkillReferenceParseError, SkillSource, SkillSourceRef,
    is_skill_reference_file_name, parse_code_forge, parse_skill, parse_skill_reference_file,
    read_skills, resolve_skills_dirs,
};
use cloud_object_models::SourceRepo;
use instant::Instant;
use serde::Serialize;
use serde_json::{Value, json};
use tracing::Instrument as _;
use walkdir::WalkDir;
use warp_cli::agent::{RepositoryForge, RepositoryHeadRef, RepositoryIdentity};
use warpui::ModelSpawner;

use super::environment_checkout_protocol::{
    CheckoutBatch, CheckoutFailureKind, CheckoutReport, CheckoutRequest, MAX_CHECKOUT_REQUESTS,
    MAX_SPARSE_PATHS, is_valid_sparse_path,
};
use super::harness::create_symlink;
use super::{AgentDriver, environment};

/// Names the Factory's code forge; set only when the Factory has exactly one.
const FACTORY_CODE_FORGE_ENV: &str = "WARP_FACTORY_CODE_FORGE";
const SKILL_FILE: &str = "SKILL.md";
const FACTORY_FILE: &str = "factory.yaml";
/// Bounds how much of a source repository a path glob walks.
const MAX_WALKED_ENTRIES: usize = 200_000;

/// Bounds on the run record, kept within what the server stores for one timeline event.
const MAX_RECORDED_REFERENCE_FILES: usize = 200;
const MAX_RECORDED_ENTRIES: usize = 256;
const MAX_RECORDED_STRING_BYTES: usize = 512;
const MAX_RECORDED_PAYLOAD_BYTES: usize = 60 * 1024;

/// Whether a reference file applies to the whole Factory or to one agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ReferenceLevel {
    Factory,
    Agent,
}

/// Why an entry, or a whole reference file, didn't load.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum UnresolvedReason {
    CloneFailed,
    RefNotFound,
    /// Neither the source nor the run names the source's code forge.
    UnknownForge,
    NoMatch,
    InvalidSkill,
    InvalidReferenceFile,
    Collision,
}

/// What a run resolved from its reference files.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub(crate) struct SkillSourcesReport {
    /// In skill folder order, then file-name order.
    pub references: Vec<ReferenceFileReport>,
}

impl SkillSourcesReport {
    pub fn warning_count(&self) -> usize {
        self.references
            .iter()
            .map(|file| file.unresolved.len())
            .sum()
    }

    /// The `skill_sources_resolved` timeline payload. Strings lose control characters and strings
    /// and lists are capped, while the counts keep every file, loaded skill and unresolved entry.
    /// If the record is still too large, every file's loaded skills are dropped, then trailing
    /// files.
    pub fn timeline_payload(&self) -> Value {
        let mut references = self
            .references
            .iter()
            .take(MAX_RECORDED_REFERENCE_FILES)
            .map(|file| {
                let mut recorded = file.clone();
                recorded.loaded.truncate(MAX_RECORDED_ENTRIES);
                recorded.unresolved.truncate(MAX_RECORDED_ENTRIES);
                let mut value = serde_json::to_value(recorded).unwrap_or_default();
                value["loaded_count"] = file.loaded.len().into();
                value["unresolved_count"] = file.unresolved.len().into();
                sanitize_strings(&mut value);
                value
            })
            .collect::<Vec<_>>();
        let payload = |references: &[Value]| json!({ "file_count": self.references.len(), "references": references });
        let mut size = payload(&references).to_string().len();
        if size > MAX_RECORDED_PAYLOAD_BYTES {
            for file in &mut references {
                file["loaded"] = json!([]);
            }
            size = payload(&references).to_string().len();
        }
        while size > MAX_RECORDED_PAYLOAD_BYTES {
            let Some(file) = references.pop() else {
                break;
            };
            size -= file.to_string().len();
        }
        payload(&references)
    }
}

/// The server rejects control characters, which skill names from a source's frontmatter can hold.
fn sanitize_strings(value: &mut Value) {
    match value {
        Value::String(string) => {
            string.retain(|character| !character.is_control());
            string.truncate(string.floor_char_boundary(MAX_RECORDED_STRING_BYTES));
        }
        Value::Array(items) => items.iter_mut().for_each(sanitize_strings),
        Value::Object(fields) => fields.values_mut().for_each(sanitize_strings),
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

/// The outcome for one reference file.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct ReferenceFileReport {
    /// Relative to the definition root.
    pub reference_file: String,
    pub level: ReferenceLevel,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// Absent when the file itself couldn't be parsed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<ReferencedSource>,
    pub loaded: Vec<LoadedSkill>,
    pub unresolved: Vec<UnresolvedEntry>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct ReferencedSource {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code_forge: Option<RepositoryForge>,
    pub owner: String,
    pub repo: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requested_ref: Option<String>,
    /// The commit an imported reference checks out instead of `requested_ref`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pinned_sha: Option<String>,
    /// Absent when the checkout failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_sha: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct LoadedSkill {
    pub name: String,
    /// The skill folder, relative to the source repository root.
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct UnresolvedEntry {
    /// The `include` entry, or empty when the whole file is invalid.
    pub entry: String,
    pub reason: UnresolvedReason,
}

/// The skills one Factory import selects from its shared source, as the server resolved them at
/// the commit the Factory applied.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ImportedSkillReference {
    /// The import file's path in the Factory definition.
    pub import_file: String,
    pub anonymous_public: bool,
    /// Pinned to the applied commit. An error when the server's description is unusable.
    pub reference: Result<SkillReferenceFile, SkillReferenceParseError>,
    /// The ref the import names; `None` for the source's default branch.
    pub requested_ref: Option<String>,
    /// The selector the import or its bundle wrote for each include entry, in the same order.
    pub labels: Vec<String>,
}

/// Reference files found in a run's skill folders.
pub(super) struct SkillReferenceDiscovery {
    /// Holds the source checkouts and generated skill folders.
    root: PathBuf,
    workspace_root: PathBuf,
    factory_forge: Option<RepositoryForge>,
    configured_dirs: Vec<PathBuf>,
    resolved_dirs: Vec<PathBuf>,
    levels: Vec<Level>,
}

#[derive(Default)]
struct CheckoutTimings {
    sources_ms: u64,
    sources_repos: usize,
    sources_sparse: usize,
    expand_ms: u64,
    targets_ms: u64,
    targets_repos: usize,
    targets_sparse: usize,
}

impl SkillReferenceDiscovery {
    async fn checkout_sources<F: Future<Output = Option<CheckoutReport>> + Send>(
        &mut self,
        workspace_repositories: &[SourceRepo],
        checkout: impl Fn(CheckoutBatch) -> F,
    ) -> (HashMap<SourceIdentity, Checkout>, CheckoutTimings) {
        let mut resolved = HashMap::new();
        let mut timings = CheckoutTimings::default();
        // Only the pinned shared source can export references. Its targets are not shared sources.
        let (batch, planned) = self.plan_sources_in("sources", workspace_repositories, &resolved);
        let pass1_sparse: HashMap<SourceIdentity, Vec<String>> = planned
            .iter()
            .filter_map(|(key, index)| {
                let index = (*index).ok()?;
                Some((key.clone(), batch.repositories[index].sparse_paths.clone()))
            })
            .collect();
        timings.sources_repos = batch.repositories.len();
        timings.sources_sparse = batch
            .repositories
            .iter()
            .filter(|request| !request.sparse_paths.is_empty())
            .count();
        let started = Instant::now();
        let report = checkout(batch.clone())
            .instrument(tracing::info_span!(
                "skill_references_checkout_sources",
                tags.cloud_agent = true,
                repo_count = timings.sources_repos,
                sparse_count = timings.sources_sparse,
            ))
            .await;
        timings.sources_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        resolved.extend(checkouts(planned, &batch, report.as_ref()));

        let expand_started = Instant::now();
        let expanded = {
            let span = tracing::info_span!(
                "skill_references_expand_imports",
                tags.cloud_agent = true,
                expanded = tracing::field::Empty,
            );
            let _entered = span.enter();
            let expanded = self.expand_imports(&resolved);
            span.record("expanded", expanded);
            expanded
        };
        timings.expand_ms = u64::try_from(expand_started.elapsed().as_millis()).unwrap_or(u64::MAX);

        if expanded {
            // If an expanded reference targets the same source identity as a sparse pass-1
            // checkout with additional paths, drop it so pass 2 checks out the union.
            let expanded_paths = planned_sparse_paths(&self.levels);
            for (key, existing_paths) in &pass1_sparse {
                if existing_paths.is_empty() {
                    continue;
                }
                if let Some(needed) = expanded_paths.get(key)
                    && !sparse_paths_cover(existing_paths, needed)
                {
                    resolved.remove(key);
                }
            }
            let (batch, planned) =
                self.plan_sources_in("targets", workspace_repositories, &resolved);
            timings.targets_repos = batch.repositories.len();
            timings.targets_sparse = batch
                .repositories
                .iter()
                .filter(|request| !request.sparse_paths.is_empty())
                .count();
            let started = Instant::now();
            let report = checkout(batch.clone())
                .instrument(tracing::info_span!(
                    "skill_references_checkout_targets",
                    tags.cloud_agent = true,
                    repo_count = timings.targets_repos,
                    sparse_count = timings.targets_sparse,
                ))
                .await;
            timings.targets_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            resolved.extend(checkouts(planned, &batch, report.as_ref()));
        }
        (resolved, timings)
    }

    #[cfg(test)]
    fn plan_sources(
        &self,
        workspace_repositories: &[SourceRepo],
        existing: &HashMap<SourceIdentity, Checkout>,
    ) -> (CheckoutBatch, Planned) {
        let dir = if existing.is_empty() {
            "sources"
        } else {
            "targets"
        };
        self.plan_sources_in(dir, workspace_repositories, existing)
    }

    fn plan_sources_in(
        &self,
        dir: &str,
        workspace_repositories: &[SourceRepo],
        existing: &HashMap<SourceIdentity, Checkout>,
    ) -> (CheckoutBatch, Planned) {
        let (mut batch, sources) = plan_checkouts(&self.levels, &self.root.join(dir), existing);
        if !batch.repositories.is_empty() && self.workspace_root.is_absolute() {
            let workspace_paths: HashMap<_, _> = workspace_repositories
                .iter()
                .filter_map(|repo| {
                    let forge = environment::repository_forge_for_repo(repo)?;
                    let name = OsStr::new(&repo.repo);
                    (Path::new(name).file_name() == Some(name)).then(|| {
                        (
                            RepositoryIdentity {
                                code_forge: forge,
                                git_host: repo.git_host.clone(),
                                code_forge_instance_uid: repo.code_forge_instance_uid.clone(),
                                repo_owner: repo.owner.clone(),
                                repo_name: repo.repo.clone(),
                            }
                            .identity(),
                            self.workspace_root.join(name),
                        )
                    })
                })
                .collect();
            for request in &mut batch.repositories {
                if !request.anonymous_public {
                    request.reuse_objects_from =
                        workspace_paths.get(&request.source.identity()).cloned();
                }
            }
        }
        (batch, sources)
    }

    fn expand_imports(&mut self, checkouts: &HashMap<SourceIdentity, Checkout>) -> bool {
        let mut expanded = false;
        for level in self.levels.iter_mut().filter(|level| level.agent.is_none()) {
            for mut file in std::mem::take(&mut level.files) {
                let targets = shared_references(&mut file, checkouts, self.factory_forge);
                expanded |= !targets.is_empty();
                level.files.push(file);
                level.files.extend(targets);
            }
        }
        expanded
    }
}

/// The references of one skill folder: the reference files directly in it, in file-name order,
/// then, at the Factory level, the imports' references in import file order.
struct Level {
    /// The owning folder's index, or the number of folders for fallback imports.
    index: usize,
    agent: Option<String>,
    files: Vec<LevelFile>,
}

struct LevelFile {
    /// Definition-relative path, including the shared path for an imported YAML file.
    reference_file: String,
    parsed: Result<SkillReferenceFile, SkillReferenceParseError>,
    /// Set for an import's references, which rank below the level's reference files.
    import: Option<ImportProvenance>,
}

enum ImportProvenance {
    Bundle {
        requested_ref: Option<String>,
        labels: Vec<String>,
        matched_yaml: HashSet<String>,
    },
    Reference,
    WarpHosted {
        requested_ref: Option<String>,
        labels: Vec<String>,
    },
}

impl LevelFile {
    fn is_warp_hosted(&self) -> bool {
        matches!(self.import, Some(ImportProvenance::WarpHosted { .. }))
    }
}

impl From<ImportedSkillReference> for LevelFile {
    fn from(import: ImportedSkillReference) -> Self {
        let provenance = if import.anonymous_public {
            ImportProvenance::WarpHosted {
                requested_ref: import.requested_ref,
                labels: import.labels,
            }
        } else {
            ImportProvenance::Bundle {
                requested_ref: import.requested_ref,
                labels: import.labels,
                matched_yaml: HashSet::new(),
            }
        };
        Self {
            reference_file: import.import_file,
            parsed: import.reference,
            import: Some(provenance),
        }
    }
}

/// A configured checkout must never supply objects for an anonymous one, even at the same commit.
type SourceIdentity = (
    Option<RepositoryForge>,
    String,
    String,
    Option<SkillSourceRef>,
    bool,
);

/// Each source's request index in the checkout batch, or why it has no request.
type Planned = HashMap<SourceIdentity, Result<usize, UnresolvedReason>>;

/// A source's checkout directory and commit, or why it has none.
type Checkout = Result<(PathBuf, Option<String>), UnresolvedReason>;

impl AgentDriver {
    /// Finds the reference files in this run's Factory definition skill folders. `None` for runs
    /// without a task or without reference files, which then behave as if references didn't exist.
    pub(super) async fn discover_skill_references(
        foreground: &ModelSpawner<Self>,
    ) -> Option<SkillReferenceDiscovery> {
        let (task_id, working_dir, configured_dirs, reference_dirs, factory_forge, imports) =
            foreground
                .spawn(|me, _| {
                    let factory_forge = me
                        .resolved_env_vars
                        .get(OsStr::new(FACTORY_CODE_FORGE_ENV))
                        .cloned()
                        .or_else(|| std::env::var_os(FACTORY_CODE_FORGE_ENV))
                        .and_then(|value| {
                            value
                                .to_str()
                                .and_then(|value| parse_code_forge(value.trim()))
                        });
                    (
                        me.task_id,
                        me.working_dir.clone(),
                        me.skill_dirs.clone(),
                        me.skill_reference_dirs.clone(),
                        factory_forge,
                        me.imported_skill_references.clone(),
                    )
                })
                .await
                .ok()?;
        let task_id = task_id?;
        let resolved_dirs = resolve_skills_dirs(&working_dir, configured_dirs.clone());
        let reference_dirs = resolve_skills_dirs(&working_dir, reference_dirs);
        let levels = discover(&resolved_dirs, &reference_dirs, factory_forge, imports);
        (!levels.is_empty()).then(|| SkillReferenceDiscovery {
            root: std::env::temp_dir()
                .join("oz-skill-sources")
                .join(task_id.to_string()),
            workspace_root: working_dir,
            factory_forge,
            configured_dirs,
            resolved_dirs,
            levels,
        })
    }

    /// Checks out the referenced repositories, links the selected skills, and adds the generated
    /// folders to this run's skill folders.
    pub(super) async fn resolve_skill_references(
        mut discovery: SkillReferenceDiscovery,
        workspace_repositories: &[SourceRepo],
        foreground: &ModelSpawner<Self>,
    ) -> SkillSourcesReport {
        // Starts empty so nothing from an earlier attempt in the same sandbox is reused.
        let _ = fs::remove_dir_all(&discovery.root);
        let (resolved, timings) = discovery
            .checkout_sources(workspace_repositories, |request| async move {
                if request.repositories.is_empty() {
                    return None;
                }
                fs::create_dir_all(&request.working_dir).ok()?;
                foreground
                    .spawn(move |me, ctx| {
                        me.terminal_driver.update(ctx, |_, ctx| {
                            environment::checkout_skill_sources(request, ctx)
                        })
                    })
                    .await
                    .ok()?
                    .await
            })
            .await;
        let materialize_started = Instant::now();
        let (skill_dirs, report, referenced_skill_sources) = {
            let span = tracing::info_span!(
                "skill_references_materialize",
                tags.cloud_agent = true,
                file_count = tracing::field::Empty,
                loaded_count = tracing::field::Empty,
                warning_count = tracing::field::Empty,
            );
            let _entered = span.enter();
            let result = materialize(&discovery, &resolved);
            let loaded_count: usize = result
                .1
                .references
                .iter()
                .map(|file| file.loaded.len())
                .sum();
            span.record("file_count", result.1.references.len());
            span.record("loaded_count", loaded_count);
            span.record("warning_count", result.1.warning_count());
            result
        };
        let materialize_ms =
            u64::try_from(materialize_started.elapsed().as_millis()).unwrap_or(u64::MAX);
        log::info!(
            "Skill references: {} file(s), {} warning(s) (sources={}ms [{} repo(s), {} sparse], expand={}ms, targets={}ms [{} repo(s), {} sparse], materialize={}ms)",
            report.references.len(),
            report.warning_count(),
            timings.sources_ms,
            timings.sources_repos,
            timings.sources_sparse,
            timings.expand_ms,
            timings.targets_ms,
            timings.targets_repos,
            timings.targets_sparse,
            materialize_ms,
        );
        let _ = foreground
            .spawn(move |me, _| {
                me.skill_dirs = skill_dirs;
                me.skill_dirs_first_name_wins = true;
                me.referenced_skill_sources = referenced_skill_sources;
            })
            .await;
        report
    }
}

fn read_reference(
    path: &Path,
    factory_forge: Option<RepositoryForge>,
) -> Result<SkillReferenceFile, SkillReferenceParseError> {
    let contents = fs::read_to_string(path).map_err(|_| SkillReferenceParseError::InvalidYaml)?;
    let mut file = parse_skill_reference_file(&contents)?;
    file.source.code_forge = file.source.code_forge.or(factory_forge);
    Ok(file)
}

// The wire format has no separate source root. A selector contains the root followed by the
// authored path, or by skills/<name> for a bare name. Glob selectors escape the literal root.
fn shared_skills_dir(entry: &SkillReferenceEntry, label: &str) -> Option<PathBuf> {
    let suffix = if label.contains('/') {
        label
            .split('/')
            .filter(|s| !s.is_empty() && *s != ".")
            .collect::<Vec<_>>()
            .join("/")
    } else {
        format!("skills/{label}")
    };
    let prefix = entry.value().strip_suffix(&suffix)?;
    let root = if matches!(entry, SkillReferenceEntry::PathGlob(_)) {
        prefix
            .replace("[*]", "*")
            .replace("[?]", "?")
            .replace("[]]", "]")
            .replace("[[]", "[")
    } else {
        prefix.to_owned()
    };
    Some(Path::new(&root).join("skills"))
}

fn reference_matcher(entry: &SkillReferenceEntry) -> impl Fn(&str) -> bool + '_ {
    let glob = entry.glob_matcher();
    move |path| {
        let stem = path.rsplit_once('.').map_or(path, |(stem, _)| stem);
        match &glob {
            Some(glob) => glob.is_match(path) || glob.is_match(stem),
            None => entry.value() == path || entry.value() == stem,
        }
    }
}

fn shared_references(
    parent: &mut LevelFile,
    checkouts: &HashMap<SourceIdentity, Checkout>,
    factory_forge: Option<RepositoryForge>,
) -> Vec<LevelFile> {
    let (
        Some(ImportProvenance::Bundle {
            labels,
            matched_yaml,
            ..
        }),
        Ok(file),
    ) = (&mut parent.import, &parent.parsed)
    else {
        return Vec::new();
    };
    let Some(Ok((root, _))) = checkouts.get(&identity(&file.source, false)) else {
        return Vec::new();
    };
    let Some(dir) = file
        .include
        .iter()
        .zip(labels.iter())
        .find_map(|(entry, label)| shared_skills_dir(entry, label))
    else {
        return Vec::new();
    };
    let dir = root.join(dir);
    let Ok(canonical_root) = root.canonicalize() else {
        return Vec::new();
    };
    if !dir
        .canonicalize()
        .is_ok_and(|path| path.starts_with(&canonical_root))
    {
        return Vec::new();
    }
    let mut files = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| is_skill_reference_file_name(name) && !name.contains('\\'))
        })
        .filter_map(|entry| relative(root, &entry.path()))
        .collect::<Vec<_>>();
    files.sort();
    let exclusions = file
        .exclude
        .iter()
        .map(reference_matcher)
        .collect::<Vec<_>>();
    let mut selected = Vec::new();
    let mut seen = HashSet::new();
    for (entry, label) in file.include.iter().zip(labels) {
        let includes = reference_matcher(entry);
        for path in &files {
            if !includes(path) {
                continue;
            }
            matched_yaml.insert(label.clone());
            if !seen.insert(path) || exclusions.iter().any(|exclude| exclude(path)) {
                continue;
            }
            let target = root.join(path);
            let other_extension = if path.ends_with(".yaml") {
                "yml"
            } else {
                "yaml"
            };
            let parsed = if target.with_extension("").is_dir()
                || target.with_extension(other_extension).is_file()
            {
                Err(SkillReferenceParseError::InvalidYaml)
            } else {
                read_reference(&target, factory_forge)
            };
            selected.push(LevelFile {
                reference_file: format!("{} -> {path}", parent.reference_file),
                parsed,
                import: Some(ImportProvenance::Reference),
            });
        }
    }
    selected
}

/// Reads the reference files directly in each of `skill_dirs` that is one of `reference_dirs` and
/// a definition level, and adds `imports` to the Factory level. `factory_forge` fills in the forge
/// of reference files that don't name one.
fn discover(
    skill_dirs: &[PathBuf],
    reference_dirs: &[PathBuf],
    factory_forge: Option<RepositoryForge>,
    imports: Vec<ImportedSkillReference>,
) -> Vec<Level> {
    let (mut imports, public): (Vec<_>, Vec<_>) = imports
        .into_iter()
        .map(LevelFile::from)
        .partition(|file| !file.is_warp_hosted());
    let mut seen = HashSet::new();
    let mut levels = Vec::new();
    for (index, skills_dir) in skill_dirs.iter().enumerate() {
        if !reference_dirs.contains(skills_dir) {
            continue;
        }
        let Some(agent) = definition_level(skills_dir) else {
            continue;
        };
        let Some(root) = skills_dir
            .ancestors()
            .nth(if agent.is_some() { 3 } else { 1 })
        else {
            continue;
        };
        let Some(reference_dir) = relative(root, skills_dir) else {
            continue;
        };
        if !seen.insert(skills_dir) {
            continue;
        }
        // The Factory's own skills folder need not exist for its imports to load.
        let mut file_names = fs::read_dir(skills_dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| entry.path().is_file())
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| is_skill_reference_file_name(name))
            .collect::<Vec<_>>();
        file_names.sort();
        let mut files = file_names
            .into_iter()
            .map(|name| {
                let parsed = read_reference(&skills_dir.join(&name), factory_forge);
                LevelFile {
                    reference_file: format!("{reference_dir}/{name}"),
                    parsed,
                    import: None,
                }
            })
            .collect::<Vec<_>>();
        if agent.is_none() {
            files.append(&mut imports);
        }
        if files.is_empty() {
            continue;
        }
        levels.push(Level {
            index,
            agent,
            files,
        });
    }
    // Public components rank below all configured skills, even without a definition checkout.
    imports.extend(public);
    if !imports.is_empty() {
        levels.push(Level {
            index: skill_dirs.len(),
            agent: None,
            files: imports,
        });
    }
    levels
}

/// `Some(None)` for `<root>/skills` and `Some(Some(name))` for `<root>/agents/<name>/skills` or
/// `<root>/workers/<name>/skills`, where `<root>` holds `factory.yaml`. No other folder holds references.
fn definition_level(skills_dir: &Path) -> Option<Option<String>> {
    let is_root = |root: &Path| root.join(FACTORY_FILE).is_file();
    if skills_dir.file_name()? != "skills" {
        return None;
    }
    let parent = skills_dir.parent()?;
    let agents = parent.parent().filter(|agents| {
        matches!(
            agents.file_name().and_then(OsStr::to_str),
            Some("agents" | "workers")
        )
    });
    if let Some(root) = agents.and_then(Path::parent)
        && is_root(root)
    {
        return Some(Some(parent.file_name()?.to_str()?.to_owned()));
    }
    is_root(parent).then_some(None)
}

fn identity(source: &SkillSource, anonymous_public: bool) -> SourceIdentity {
    (
        source.code_forge,
        source.owner.to_lowercase(),
        source.repo.to_lowercase(),
        source.reference.clone(),
        anonymous_public,
    )
}

/// Returns the literal directory prefix of a path glob before any glob metacharacter,
/// or `None` when the glob can match anywhere at the repository root.
fn glob_literal_prefix(glob: &str) -> Option<String> {
    let mut segments = Vec::new();
    for segment in glob
        .split('/')
        .filter(|segment| !segment.is_empty() && *segment != ".")
    {
        if segment.contains(['*', '?', '[', ']', '{', '}', '\\']) {
            break;
        }
        segments.push(segment);
    }
    if segments.last() == Some(&SKILL_FILE) {
        segments.pop();
    }
    (!segments.is_empty()).then(|| segments.join("/"))
}

/// Computes deduplicated cone sparse-checkout prefixes covering every file in `files`,
/// or an empty list when any entry requires a full checkout.
fn sparse_paths_for_source(files: &[(&LevelFile, &SkillReferenceFile)]) -> Vec<String> {
    if files.is_empty() {
        return Vec::new();
    }
    let mut paths = Vec::new();
    for &(level_file, parsed) in files {
        if let Some(ImportProvenance::Bundle { labels, .. }) = &level_file.import
            && let Some(dir) = parsed
                .include
                .iter()
                .zip(labels.iter())
                .find_map(|(entry, label)| shared_skills_dir(entry, label))
        {
            let dir = dir.to_string_lossy().replace('\\', "/");
            let dir = normalized_path(&dir);
            if dir == "." {
                return Vec::new();
            }
            paths.push(dir);
        }
        for entry in &parsed.include {
            match entry {
                SkillReferenceEntry::Path(path) => {
                    let dir = normalized_path(path);
                    if dir == "." {
                        return Vec::new();
                    }
                    paths.push(dir);
                }
                SkillReferenceEntry::Name(_) | SkillReferenceEntry::NameGlob(_) => {
                    for provider in SKILL_PROVIDER_DEFINITIONS.iter() {
                        let dir = provider.skills_path.to_string_lossy().replace('\\', "/");
                        let dir = normalized_path(&dir);
                        if dir == "." {
                            return Vec::new();
                        }
                        paths.push(dir);
                    }
                }
                SkillReferenceEntry::PathGlob(glob) => {
                    let Some(prefix) = glob_literal_prefix(glob) else {
                        return Vec::new();
                    };
                    paths.push(prefix);
                }
            }
        }
    }
    if paths.is_empty() || !paths.iter().all(|path| is_valid_sparse_path(path)) {
        return Vec::new();
    }
    paths.sort();
    paths.dedup();
    let mut pruned: Vec<String> = Vec::with_capacity(paths.len());
    for path in paths {
        let covered = pruned.iter().any(|prefix| {
            path.strip_prefix(prefix.as_str())
                .is_some_and(|rest| rest.starts_with('/'))
        });
        if !covered {
            pruned.push(path);
        }
    }
    if pruned.len() > MAX_SPARSE_PATHS {
        return Vec::new();
    }
    pruned
}

/// Maps each distinct source identity in `levels` to its cone sparse-checkout prefixes.
fn planned_sparse_paths(levels: &[Level]) -> HashMap<SourceIdentity, Vec<String>> {
    let mut grouped: HashMap<SourceIdentity, Vec<(&LevelFile, &SkillReferenceFile)>> =
        HashMap::new();
    for file in levels.iter().flat_map(|level| &level.files) {
        if let Ok(parsed) = &file.parsed {
            grouped
                .entry(identity(&parsed.source, file.is_warp_hosted()))
                .or_default()
                .push((file, parsed));
        }
    }
    grouped
        .into_iter()
        .map(|(key, files)| (key, sparse_paths_for_source(&files)))
        .collect()
}

/// Whether `existing` cone paths cover every path in `needed` (empty means full checkout).
fn sparse_paths_cover(existing: &[String], needed: &[String]) -> bool {
    if existing.is_empty() {
        return true;
    }
    if needed.is_empty() {
        return false;
    }
    needed.iter().all(|path| {
        existing.iter().any(|prefix| {
            path == prefix
                || path
                    .strip_prefix(prefix.as_str())
                    .is_some_and(|rest| rest.starts_with('/'))
        })
    })
}

/// One checkout request per distinct source, checked out into `sources_dir`.
fn plan_checkouts(
    levels: &[Level],
    sources_dir: &Path,
    existing: &HashMap<SourceIdentity, Checkout>,
) -> (CheckoutBatch, Planned) {
    let sparse_by_source = planned_sparse_paths(levels);
    let mut repositories = Vec::new();
    let mut planned = HashMap::new();
    let sources = levels
        .iter()
        .flat_map(|level| &level.files)
        .filter_map(|file| Some((&file.parsed.as_ref().ok()?.source, file.is_warp_hosted())));
    for (source, anonymous_public) in sources {
        let key = identity(source, anonymous_public);
        if existing.contains_key(&key) {
            continue;
        }
        let sparse_paths = sparse_by_source.get(&key).cloned().unwrap_or_default();
        let hash_map::Entry::Vacant(slot) = planned.entry(key) else {
            continue;
        };
        let Some(forge) = source.code_forge else {
            slot.insert(Err(UnresolvedReason::UnknownForge));
            continue;
        };
        let repo = source
            .repo
            .replace(|character: char| !character.is_ascii_alphanumeric(), "-");
        let request = CheckoutRequest {
            source: RepositoryIdentity {
                git_host: None,
                code_forge_instance_uid: None,
                code_forge: forge,
                repo_owner: source.owner.clone(),
                repo_name: source.repo.clone(),
            },
            checkout_name: format!("{}-{repo}", repositories.len()),
            // Tags ride branch heads; the checkout helper falls back to a tag of the same name.
            head: source.reference.as_ref().map(|reference| match reference {
                SkillSourceRef::Sha(sha) => RepositoryHeadRef::CommitSha(sha.clone()),
                SkillSourceRef::Named(name) => RepositoryHeadRef::Branch(name.clone()),
            }),
            fetch_branch_only: false,
            anonymous_public,
            expected_sha: source
                .reference
                .as_ref()
                .filter(|_| anonymous_public)
                .map(|head| head.value().to_owned()),
            remove_origin: false,
            reuse_objects_from: None,
            sparse_paths,
        };
        // An invalid request would fail the helper's whole batch, so it's rejected here alone.
        slot.insert(match request.validate() {
            Ok(()) if existing.len() + repositories.len() < MAX_CHECKOUT_REQUESTS => {
                repositories.push(request);
                Ok(repositories.len() - 1)
            }
            Ok(()) => Err(UnresolvedReason::CloneFailed),
            Err("invalid checkout ref" | "invalid checkout commit") => {
                Err(UnresolvedReason::RefNotFound)
            }
            Err(_) => Err(UnresolvedReason::CloneFailed),
        });
    }
    let batch = CheckoutBatch {
        working_dir: sources_dir.to_owned(),
        repositories,
    };
    (batch, planned)
}

/// Pairs each planned source with its outcome in the helper's report. Without an outcome, as when
/// the helper failed or was interrupted, a checkout counts only if it finished.
fn checkouts(
    planned: Planned,
    batch: &CheckoutBatch,
    report: Option<&CheckoutReport>,
) -> HashMap<SourceIdentity, Checkout> {
    let checkout = |index: usize| {
        let request = &batch.repositories[index];
        let dir = batch.working_dir.join(&request.checkout_name);
        let outcomes = report.map_or(&[][..], |report| &report.outcomes);
        let Some(outcome) = outcomes
            .iter()
            .find(|outcome| outcome.request_index == index)
        else {
            if request.anonymous_public {
                return Err(UnresolvedReason::CloneFailed);
            }
            let sha = finished_head(&dir, request.head.as_ref());
            return sha
                .map(|sha| (dir, Some(sha)))
                .ok_or(UnresolvedReason::CloneFailed);
        };
        match outcome.failure {
            None if request.anonymous_public => finished_head(&dir, request.head.as_ref())
                .filter(|sha| outcome.resolved_head.as_ref() == Some(sha))
                .map(|sha| (dir, Some(sha)))
                .ok_or(UnresolvedReason::RefNotFound),
            None => {
                let sha = outcome.resolved_head.clone();
                let sha = sha.or_else(|| read_head(&dir).map(|(sha, _)| sha));
                Ok((dir, sha))
            }
            Some(CheckoutFailureKind::Checkout) if request.head.is_some() => {
                Err(UnresolvedReason::RefNotFound)
            }
            Some(
                CheckoutFailureKind::Clone
                | CheckoutFailureKind::Checkout
                | CheckoutFailureKind::RemoveOrigin
                | CheckoutFailureKind::RemoveTarget
                | CheckoutFailureKind::VerifyHead
                | CheckoutFailureKind::HookValidation,
            ) => Err(UnresolvedReason::CloneFailed),
        }
    };
    planned
        .into_iter()
        .map(|(identity, planned)| (identity, planned.and_then(checkout)))
        .collect()
}

/// `dir`'s HEAD commit, and whether HEAD is detached.
fn read_head(dir: &Path) -> Option<(String, bool)> {
    let repository = git2::Repository::open(dir).ok()?;
    let sha = repository
        .head()
        .ok()?
        .peel_to_commit()
        .ok()?
        .id()
        .to_string();
    Some((sha, repository.head_detached().ok()?))
}

/// The commit of a finished checkout of `head` in `dir`. The helper ends every requested head with
/// a detached checkout, and an interrupted clone removes its directory.
fn finished_head(dir: &Path, head: Option<&RepositoryHeadRef>) -> Option<String> {
    let (sha, detached) = read_head(dir)?;
    let finished = match head {
        None => !detached,
        Some(RepositoryHeadRef::Branch(_)) => detached,
        Some(RepositoryHeadRef::CommitSha(expected)) => detached && *expected == sha,
    };
    finished.then_some(sha)
}

/// Selects each reference's skills, links them into a generated folder per level, and returns the
/// run's skill folders with each generated folder after the folder that owns it. A skill whose name
/// an earlier folder or level already provides is skipped, as is an imported skill whose name a
/// reference file at the same level provides.
fn materialize(
    discovery: &SkillReferenceDiscovery,
    checkouts: &HashMap<SourceIdentity, Checkout>,
) -> (
    Vec<PathBuf>,
    SkillSourcesReport,
    HashMap<PathBuf, ReferencedSkillSource>,
) {
    let mut skill_dirs = Vec::new();
    let mut referenced_skill_sources = HashMap::new();
    let mut claimed = HashSet::new();
    let mut references = Vec::new();
    let mut levels = discovery.levels.iter().peekable();
    for index in 0..=discovery.configured_dirs.len() {
        if let Some(configured) = discovery.configured_dirs.get(index) {
            skill_dirs.push(configured.clone());
            claimed.extend(
                read_skills(&discovery.resolved_dirs[index])
                    .into_iter()
                    .map(|skill| skill.name),
            );
        }
        let Some(level) = levels.next_if(|level| level.index == index) else {
            continue;
        };
        let generated = discovery.root.join("skills").join(index.to_string());
        let mut referenced_names = HashSet::new();
        let mut imported_names = HashSet::new();
        for entry in &level.files {
            let import = &entry.import;
            let mut report = ReferenceFileReport {
                reference_file: entry.reference_file.clone(),
                level: match level.agent {
                    Some(_) => ReferenceLevel::Agent,
                    None => ReferenceLevel::Factory,
                },
                agent: level.agent.clone(),
                source: None,
                loaded: Vec::new(),
                unresolved: Vec::new(),
            };
            let unresolve = |entry: &str, reason| UnresolvedEntry {
                entry: entry.to_owned(),
                reason,
            };
            let Ok(file) = &entry.parsed else {
                report
                    .unresolved
                    .push(unresolve("", UnresolvedReason::InvalidReferenceFile));
                references.push(report);
                continue;
            };
            let checkout = checkouts
                .get(&identity(&file.source, entry.is_warp_hosted()))
                .cloned()
                .unwrap_or(Err(UnresolvedReason::CloneFailed));
            let source_ref = file.source.reference.as_ref().map(|r| r.value().to_owned());
            let (labels, requested_ref, pinned_sha) = match import {
                Some(
                    ImportProvenance::Bundle {
                        requested_ref,
                        labels,
                        ..
                    }
                    | ImportProvenance::WarpHosted {
                        requested_ref,
                        labels,
                    },
                ) => (labels.as_slice(), requested_ref.clone(), source_ref),
                None | Some(ImportProvenance::Reference) => (&[][..], source_ref, None),
            };
            report.source = Some(ReferencedSource {
                code_forge: file.source.code_forge,
                owner: file.source.owner.clone(),
                repo: file.source.repo.clone(),
                requested_ref,
                pinned_sha,
                resolved_sha: checkout.as_ref().ok().and_then(|(_, sha)| sha.clone()),
            });
            let (checkout_dir, resolved_sha) = match checkout {
                Ok(checkout) => checkout,
                Err(reason) => {
                    report.unresolved = file
                        .include
                        .iter()
                        .enumerate()
                        .map(|(index, entry)| unresolve(&entry_label(labels, index, entry), reason))
                        .collect();
                    references.push(report);
                    continue;
                }
            };
            let (candidates, unresolved) =
                select_skills(file, labels, &checkout_dir, import.as_ref());
            report.unresolved = unresolved;
            if let Some(ImportProvenance::Bundle { matched_yaml, .. }) = import
                && !matched_yaml.is_empty()
            {
                report.unresolved.retain(|entry| {
                    entry.reason != UnresolvedReason::NoMatch
                        || !matched_yaml.contains(&entry.entry)
                });
                if candidates.is_empty() && report.unresolved.is_empty() {
                    continue;
                }
            }
            let (tier_names, outranked) = match import {
                Some(_) => (&mut imported_names, Some(&referenced_names)),
                None => (&mut referenced_names, None),
            };
            for candidate in candidates {
                let skill_dir = checkout_dir.join(&candidate.rel_dir);
                let reason = if tier_names.contains(&candidate.name) {
                    Some(UnresolvedReason::Collision)
                } else if claimed.contains(&candidate.name)
                    || outranked.is_some_and(|names| names.contains(&candidate.name))
                {
                    continue;
                } else if !is_valid_link_name(&candidate.name)
                    || fs::create_dir_all(&generated)
                        .and_then(|()| create_symlink(&skill_dir, &generated.join(&candidate.name)))
                        .is_err()
                {
                    Some(UnresolvedReason::InvalidSkill)
                } else {
                    None
                };
                match reason {
                    Some(reason) => report.unresolved.push(unresolve(&candidate.entry, reason)),
                    None => {
                        if let (Some(code_forge), Some(resolved_sha)) =
                            (file.source.code_forge, &resolved_sha)
                        {
                            referenced_skill_sources.insert(
                                generated.join(&candidate.name).join(SKILL_FILE),
                                ReferencedSkillSource {
                                    repository: RepositoryIdentity {
                                        git_host: None,
                                        code_forge_instance_uid: None,
                                        code_forge,
                                        repo_owner: file.source.owner.clone(),
                                        repo_name: file.source.repo.clone(),
                                    },
                                    path: match candidate.rel_dir.as_str() {
                                        "." => SKILL_FILE.to_owned(),
                                        dir => format!("{dir}/{SKILL_FILE}"),
                                    },
                                    resolved_sha: resolved_sha.clone(),
                                },
                            );
                        }
                        tier_names.insert(candidate.name.clone());
                        report.loaded.push(LoadedSkill {
                            name: candidate.name,
                            path: candidate.rel_dir,
                        });
                    }
                }
            }
            references.push(report);
        }
        let level_names = referenced_names
            .into_iter()
            .chain(imported_names)
            .collect::<Vec<_>>();
        if !level_names.is_empty() {
            skill_dirs.push(generated);
        }
        claimed.extend(level_names);
    }
    for report in &mut references {
        let mut seen = HashSet::new();
        report
            .unresolved
            .retain(|entry| seen.insert((entry.entry.clone(), entry.reason)));
    }
    (
        skill_dirs,
        SkillSourcesReport { references },
        referenced_skill_sources,
    )
}

/// A skill folder selected by an `include` entry.
struct Candidate {
    name: String,
    rel_dir: String,
    entry: String,
}

/// Resolves `file`'s includes in the checkout at `root`, then applies its excludes. Candidates are
/// in `include` order, without repeats of the same folder.
/// `labels` names each include entry in diagnostics, by position; an entry without one is named by
/// its value.
fn select_skills(
    file: &SkillReferenceFile,
    labels: &[String],
    root: &Path,
    import: Option<&ImportProvenance>,
) -> (Vec<Candidate>, Vec<UnresolvedEntry>) {
    let mut standard = None;
    let mut walked = None;
    let mut candidates = Vec::new();
    let mut unresolved = Vec::new();
    for (index, entry) in file.include.iter().enumerate() {
        let label = entry_label(labels, index, entry);
        let matcher = entry.glob_matcher();
        let results: Vec<_> = match entry {
            SkillReferenceEntry::Name(_) | SkillReferenceEntry::NameGlob(_) => standard
                .get_or_insert_with(|| standard_skills(root))
                .iter()
                .filter(|(name, rel_dir)| selects(entry, matcher.as_ref(), name, rel_dir))
                .map(|skill| Ok(skill.clone()))
                .collect(),
            SkillReferenceEntry::Path(path)
                if matches!(import, Some(ImportProvenance::WarpHosted { .. })) =>
            {
                vec![public_skill_at(root, path)]
            }
            SkillReferenceEntry::Path(path) => vec![skill_at(root, normalized_path(path))],
            SkillReferenceEntry::PathGlob(_) => walked
                .get_or_insert_with(|| skill_folders(root))
                .iter()
                .filter(|rel_dir| selects(entry, matcher.as_ref(), "", rel_dir))
                .map(|rel_dir| skill_at(root, rel_dir.clone()))
                .collect(),
        };
        let results = match results.is_empty() {
            true => vec![Err(UnresolvedReason::NoMatch)],
            false => results,
        };
        for result in results {
            match result {
                Ok((name, rel_dir)) => candidates.push(Candidate {
                    name,
                    rel_dir,
                    entry: label.clone(),
                }),
                Err(reason) => unresolved.push(UnresolvedEntry {
                    entry: label.clone(),
                    reason,
                }),
            }
        }
    }
    let excludes = file
        .exclude
        .iter()
        .map(|entry| (entry, entry.glob_matcher()))
        .collect::<Vec<_>>();
    let mut folders = HashSet::new();
    candidates.retain(|candidate| {
        folders.insert(candidate.rel_dir.clone())
            && !excludes.iter().any(|(entry, matcher)| {
                selects(entry, matcher.as_ref(), &candidate.name, &candidate.rel_dir)
            })
    });
    (candidates, unresolved)
}

fn entry_label(labels: &[String], index: usize, entry: &SkillReferenceEntry) -> String {
    labels
        .get(index)
        .map_or_else(|| entry.value().to_owned(), Clone::clone)
}

/// Valid skills in the standard skill folders as `(name, folder)`, keeping the first of each name
/// in provider order.
fn standard_skills(root: &Path) -> Vec<(String, String)> {
    let mut names = HashSet::new();
    let mut skills = Vec::new();
    for provider in SKILL_PROVIDER_DEFINITIONS.iter() {
        let Ok(entries) = fs::read_dir(root.join(&provider.skills_path)) else {
            continue;
        };
        let mut dirs = entries
            .flatten()
            .map(|entry| entry.path())
            .collect::<Vec<_>>();
        dirs.sort();
        skills.extend(dirs.into_iter().filter_map(|dir| {
            is_contained(root, &dir).then_some(())?;
            let name = parse_skill(&dir.join(SKILL_FILE)).ok()?.name;
            names.insert(name.clone()).then_some(())?;
            Some((name, relative(root, &dir)?))
        }));
    }
    skills
}

fn public_skill_at(root: &Path, path: &str) -> Result<(String, String), UnresolvedReason> {
    let mut package = root.to_owned();
    for part in path.split('/') {
        package.push(part);
        if !fs::symlink_metadata(&package).is_ok_and(|metadata| metadata.is_dir()) {
            return Err(UnresolvedReason::NoMatch);
        }
    }
    // Public imports grant access to one folder, not to its siblings in the same checkout.
    let (name, _) = skill_at(&package, ".".to_owned())?;
    Ok((name, path.to_owned()))
}

/// The skill in `rel_dir`, as `(name, folder)`.
fn skill_at(root: &Path, rel_dir: String) -> Result<(String, String), UnresolvedReason> {
    let skill_file = root.join(&rel_dir).join(SKILL_FILE);
    if !skill_file.is_file() || !is_contained(root, &root.join(&rel_dir)) {
        return Err(UnresolvedReason::NoMatch);
    }
    let skill = parse_skill(&skill_file).map_err(|_| UnresolvedReason::InvalidSkill)?;
    Ok((skill.name, rel_dir))
}

/// Every folder in the checkout that holds a `SKILL.md`, relative to its root.
fn skill_folders(root: &Path) -> Vec<String> {
    WalkDir::new(root)
        .min_depth(1)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|entry| entry.file_name() != ".git")
        .take(MAX_WALKED_ENTRIES)
        .flatten()
        .filter(|entry| entry.file_type().is_dir() && entry.path().join(SKILL_FILE).is_file())
        .filter_map(|entry| relative(root, entry.path()))
        .collect()
}

/// Whether `entry` selects the skill `name` in folder `rel_dir`; `matcher` is its compiled glob.
fn selects(
    entry: &SkillReferenceEntry,
    matcher: Option<&SkillGlobMatcher>,
    name: &str,
    rel_dir: &str,
) -> bool {
    match entry {
        SkillReferenceEntry::Name(entry_name) => entry_name == name,
        SkillReferenceEntry::Path(path) => normalized_path(path) == rel_dir,
        SkillReferenceEntry::NameGlob(_) => matcher.is_some_and(|matcher| matcher.is_match(name)),
        // A path glob selects a skill by its folder or its `SKILL.md`.
        SkillReferenceEntry::PathGlob(_) => matcher.is_some_and(|matcher| {
            matcher.is_match(rel_dir) || matcher.is_match(&format!("{rel_dir}/{SKILL_FILE}"))
        }),
    }
}

/// A path entry as a skill folder relative to the repository root, which is `.`.
fn normalized_path(path: &str) -> String {
    let mut segments = path
        .split('/')
        .filter(|segment| !segment.is_empty() && *segment != ".")
        .collect::<Vec<_>>();
    if segments.last() == Some(&SKILL_FILE) {
        segments.pop();
    }
    match segments.is_empty() {
        true => ".".to_owned(),
        false => segments.join("/"),
    }
}

fn relative(root: &Path, path: &Path) -> Option<String> {
    Some(path.strip_prefix(root).ok()?.to_str()?.replace('\\', "/"))
}

/// Whether the skill folder `dir` and every symlink reachable in it resolve inside `root`, so a
/// source can't expose files from elsewhere on the machine. A folder too large to check, or with
/// a dangling or looping link, doesn't count.
fn is_contained(root: &Path, dir: &Path) -> bool {
    let Ok(root) = root.canonicalize() else {
        return false;
    };
    let inside = |path: &Path| {
        path.canonicalize()
            .is_ok_and(|path| path.starts_with(&root))
    };
    let mut entries = WalkDir::new(dir)
        .follow_links(true)
        .into_iter()
        .filter_entry(|entry| entry.file_name() != ".git");
    inside(dir)
        && entries
            .by_ref()
            .take(MAX_WALKED_ENTRIES)
            .all(|entry| entry.is_ok_and(|entry| !entry.path_is_symlink() || inside(entry.path())))
        && entries.next().is_none()
}

/// Whether a skill name can name a folder; names come from untrusted frontmatter.
fn is_valid_link_name(name: &str) -> bool {
    !matches!(name, "" | "." | "..")
        && name.len() <= 255
        && !name
            .contains(|character: char| character.is_control() || matches!(character, '/' | '\\'))
}

#[cfg(test)]
#[path = "skill_references_tests.rs"]
mod tests;
