//! Hook sources selected by the resolved agent or factory configuration.

use std::path::PathBuf;

use crate::hooks::adapters::{HookDirectory, source_layout};
use crate::hooks::model::{HookDiagnostic, HookFormat, HookSourceKind, HookSourcePolicy};

/// A hook configuration file the resolved configuration selected, with everything needed to load
/// it and run its hooks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExplicitHookSource {
    pub config_file: PathBuf,
    pub format: HookFormat,
    pub kind: HookSourceKind,
    /// The directory the source's commands run in and resolve relative paths against.
    pub working_directory: PathBuf,
    /// The project directory the source's hooks are told they run for, when the source fixes one.
    pub project_dir: Option<PathBuf>,
    pub policy: HookSourcePolicy,
}

impl ExplicitHookSource {
    /// The source `format` reads from `directory`, with the configuration file, working directory,
    /// and project directory that format derives from it.
    pub fn from_directory(
        format: HookFormat,
        directory: &HookDirectory,
        kind: HookSourceKind,
        policy: HookSourcePolicy,
    ) -> Self {
        let layout = source_layout(format, directory);
        Self {
            config_file: layout.config_file,
            format,
            kind,
            working_directory: layout.working_directory,
            project_dir: layout.project_dir,
            policy,
        }
    }
}

/// A selected source that could not take part in the run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceLoadFailure {
    pub diagnostic: HookDiagnostic,
    /// Whether the source was strict, which makes the failure end the run before it starts.
    pub strict: bool,
}

#[cfg(feature = "local_fs")]
pub use loader::{
    DeferredActivationOutcome, activate_deferred_sources, load_explicit_sources, load_manifest,
    validate_explicit_source,
};

#[cfg(feature = "local_fs")]
mod loader {
    use std::collections::HashSet;
    use std::path::{Path, PathBuf};

    use super::{ExplicitHookSource, SourceLoadFailure};
    use crate::hooks::adapters::HookConfigError;
    use crate::hooks::model::{
        DiagnosticSeverity, HookBoundary, HookDiagnostic, HookSourceId, HookSourceLocation,
    };
    use crate::hooks::registry::{HookRegistry, ManifestSource};

    /// Result of activating one or more deferred manifest slots after startup.
    #[derive(Debug, Default)]
    pub struct DeferredActivationOutcome {
        /// Sources that loaded during this activation pass.
        pub activated_sources: Vec<HookSourceId>,
        /// Load or parse failures from the newly activated sources.
        pub failures: Vec<SourceLoadFailure>,
        /// Non-error diagnostics produced for the newly activated sources (including skipped
        /// `session.start` notices and duplicate-location warnings).
        pub diagnostics: Vec<HookDiagnostic>,
    }

    /// Loads and freezes the complete source list selected for a worker run.
    ///
    /// Entries that reach the same canonical file load once. The first entry in list order decides
    /// the source's kind, working directory, and project directory; its policy is the stricter of
    /// every such entry's. The registry is finalized even when the list is empty or some sources
    /// fail, so the returned failures let the caller decide whether the run may continue. Returns
    /// an error only when the registry was already finalized.
    pub fn load_explicit_sources(
        sources: &[ExplicitHookSource],
        registry: &mut HookRegistry,
    ) -> Result<Vec<SourceLoadFailure>, HookConfigError> {
        load_manifest(sources.iter().cloned().map(Some).collect(), registry)
    }

    /// Freezes the ordered manifest of eager (`Some`) and pending deferred (`None`) source slots,
    /// loads all eager sources, and finalizes the registry.
    pub fn load_manifest(
        manifest: Vec<Option<ExplicitHookSource>>,
        registry: &mut HookRegistry,
    ) -> Result<Vec<SourceLoadFailure>, HookConfigError> {
        if registry.is_finalized() {
            return Err(HookConfigError::Invalid(
                "the resolved hook source set is already finalized".to_owned(),
            ));
        }

        *registry.manifest_mut() = manifest
            .into_iter()
            .map(|slot| {
                slot.map(|source| ManifestSource {
                    source,
                    deferred: false,
                })
            })
            .collect();

        let outcome = rebuild_snapshot_from_manifest(registry, None);
        registry.finalize()?;
        Ok(outcome.failures)
    }

    /// Activates one or more pending deferred manifest slots by index and rebuilds the registry
    /// snapshot in original declared order, bumping the revision.
    pub fn activate_deferred_sources(
        activations: Vec<(usize, ExplicitHookSource)>,
        registry: &mut HookRegistry,
    ) -> Result<DeferredActivationOutcome, HookConfigError> {
        if !registry.is_finalized() {
            return Err(HookConfigError::Invalid(
                "deferred hook sources can only activate after the registry is finalized"
                    .to_owned(),
            ));
        }

        let manifest_len = registry.manifest().len();
        let mut newly_activated = HashSet::with_capacity(activations.len());
        for (index, _) in &activations {
            if *index >= manifest_len {
                return Err(HookConfigError::Invalid(format!(
                    "deferred hook manifest index {index} is out of bounds (manifest length {manifest_len})"
                )));
            }
            if registry.manifest()[*index].is_some() || !newly_activated.insert(*index) {
                return Err(HookConfigError::Invalid(format!(
                    "deferred hook manifest index {index} is already active"
                )));
            }
        }

        for (index, source) in activations {
            registry.manifest_mut()[index] = Some(ManifestSource {
                source,
                deferred: true,
            });
        }

        Ok(rebuild_snapshot_from_manifest(
            registry,
            Some(&newly_activated),
        ))
    }

    /// Validates that `source`'s configuration file exists, is readable, and parses without errors.
    pub fn validate_explicit_source(source: &ExplicitHookSource) -> Result<(), String> {
        let (_, _, diagnostics) =
            HookRegistry::parse_explicit_source(source).map_err(|error| error.to_string())?;
        let errors = diagnostics
            .into_iter()
            .filter(|diagnostic| diagnostic.severity == DiagnosticSeverity::Error)
            .map(|diagnostic| diagnostic.message)
            .collect::<Vec<_>>();
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }

    /// Re-merges all active entries in `registry.manifest()` in original declared order and
    /// publishes a fresh snapshot. When `newly_activated` is `Some`, only failures and diagnostics
    /// from merged sources touched by those indices are returned in the outcome.
    fn rebuild_snapshot_from_manifest(
        registry: &mut HookRegistry,
        newly_activated: Option<&HashSet<usize>>,
    ) -> DeferredActivationOutcome {
        let active_entries = registry
            .manifest()
            .iter()
            .enumerate()
            .filter_map(|(index, slot)| slot.as_ref().map(|entry| (index, entry)))
            .collect::<Vec<_>>();
        let merged_sources = merge_duplicates(&active_entries, newly_activated);

        let mut all_bindings = Vec::new();
        let mut all_diagnostics = Vec::new();
        let mut outcome = DeferredActivationOutcome::default();

        for merged in merged_sources {
            let source = &merged.source;
            let source_id = source_id(source, merged.canonical.as_ref());
            let report_in_outcome = newly_activated.is_none() || merged.touched_by_new;

            match HookRegistry::parse_explicit_source(source) {
                Ok((parsed_source_id, mut bindings, mut diagnostics)) => {
                    if merged.deferred {
                        let before = bindings.len();
                        bindings
                            .retain(|active| active.binding.boundary != HookBoundary::SessionStart);
                        let skipped = before - bindings.len();
                        if skipped > 0 {
                            diagnostics.push(HookDiagnostic {
                                source: parsed_source_id.clone(),
                                severity: DiagnosticSeverity::Warning,
                                message: format!(
                                    "skipped {skipped} session.start hook(s) from deferred \
                                     repository because the session has already started"
                                ),
                            });
                        }
                    }
                    if !merged.other_working_directories.is_empty() {
                        diagnostics.push(conflicting_locations_warning(
                            &parsed_source_id,
                            source,
                            &merged.other_working_directories,
                        ));
                    }
                    if report_in_outcome {
                        outcome.activated_sources.push(parsed_source_id);
                        for diagnostic in &diagnostics {
                            if diagnostic.severity == DiagnosticSeverity::Error {
                                outcome.failures.push(SourceLoadFailure {
                                    diagnostic: diagnostic.clone(),
                                    strict: source.policy.strict,
                                });
                            } else {
                                outcome.diagnostics.push(diagnostic.clone());
                            }
                        }
                    }
                    all_bindings.extend(bindings);
                    all_diagnostics.extend(diagnostics);
                }
                Err(error) => {
                    let diagnostic = HookDiagnostic {
                        source: source_id,
                        severity: DiagnosticSeverity::Error,
                        message: format!("could not load configured hook source: {error}"),
                    };
                    if report_in_outcome {
                        outcome.failures.push(SourceLoadFailure {
                            diagnostic: diagnostic.clone(),
                            strict: source.policy.strict,
                        });
                    }
                    all_diagnostics.push(diagnostic);
                }
            }
        }

        if newly_activated.is_some() || !all_bindings.is_empty() || !all_diagnostics.is_empty() {
            registry.publish_snapshot(all_bindings, all_diagnostics);
        }

        outcome
    }

    /// One source to install after entries that reach the same file were merged.
    struct MergedSource {
        source: ExplicitHookSource,
        /// The canonical configuration file, when it resolves.
        canonical: Option<PathBuf>,
        /// Working directories later entries for the same file asked for that differ from the one
        /// in effect.
        other_working_directories: Vec<PathBuf>,
        /// True only when every entry contributing to this merged source is deferred.
        deferred: bool,
        /// True when any entry contributing to this merged source was activated in this pass.
        touched_by_new: bool,
    }

    fn merge_duplicates(
        entries: &[(usize, &ManifestSource)],
        newly_activated: Option<&HashSet<usize>>,
    ) -> Vec<MergedSource> {
        let mut merged: Vec<MergedSource> = Vec::new();
        for &(index, entry) in entries {
            let source = &entry.source;
            let is_new = newly_activated.is_some_and(|set| set.contains(&index));
            let canonical = dunce::canonicalize(&source.config_file).ok();
            let existing = canonical.as_ref().and_then(|canonical| {
                merged
                    .iter_mut()
                    .find(|candidate| candidate.canonical.as_ref() == Some(canonical))
            });
            match existing {
                Some(existing) => {
                    existing.source.policy = existing.source.policy.stricter(source.policy);
                    existing.deferred &= entry.deferred;
                    existing.touched_by_new |= is_new;
                    if !same_directory(
                        &source.working_directory,
                        &existing.source.working_directory,
                    ) && !existing
                        .other_working_directories
                        .contains(&source.working_directory)
                    {
                        existing
                            .other_working_directories
                            .push(source.working_directory.clone());
                    }
                }
                None => merged.push(MergedSource {
                    source: source.clone(),
                    canonical,
                    other_working_directories: Vec::new(),
                    deferred: entry.deferred,
                    touched_by_new: is_new,
                }),
            }
        }
        merged
    }

    fn same_directory(a: &Path, b: &Path) -> bool {
        let resolve = |path: &Path| dunce::canonicalize(path).unwrap_or_else(|_| path.to_owned());
        a == b || resolve(a) == resolve(b)
    }

    fn source_id(source: &ExplicitHookSource, canonical: Option<&PathBuf>) -> HookSourceId {
        let location = match canonical {
            Some(path) => HookSourceLocation::CanonicalPath(path.clone()),
            None => HookSourceLocation::Named(source.config_file.display().to_string()),
        };
        HookSourceId {
            kind: source.kind,
            location,
        }
    }

    fn conflicting_locations_warning(
        source_id: &HookSourceId,
        source: &ExplicitHookSource,
        others: &[PathBuf],
    ) -> HookDiagnostic {
        let others = others
            .iter()
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>()
            .join(", ");
        HookDiagnostic {
            source: source_id.clone(),
            severity: DiagnosticSeverity::Warning,
            message: format!(
                "this hooks file was selected more than once with different locations; its hooks \
                 run from {} (also selected to run from {others})",
                source.working_directory.display()
            ),
        }
    }
}

#[cfg(test)]
#[path = "sources_tests.rs"]
mod tests;
