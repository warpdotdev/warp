use std::ffi::OsStr;
use std::fs;

use ai::skills::parse_code_forge;
use cloud_object_models::SourceRepo;
pub(crate) use warp_agent_sdk_env::skill_references::{
    FACTORY_CODE_FORGE_ENV, ImportedSkillReference, SkillReferenceDiscovery, SkillSourcesReport,
};
use warpui::ModelSpawner;

use super::{AgentDriver, environment};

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
        SkillReferenceDiscovery::new(
            std::env::temp_dir()
                .join("oz-skill-sources")
                .join(task_id.to_string()),
            working_dir,
            configured_dirs,
            reference_dirs,
            factory_forge,
            imports,
        )
    }

    /// Checks out the referenced repositories, links the selected skills, and adds the generated
    /// folders to this run's skill folders.
    pub(super) async fn resolve_skill_references(
        discovery: SkillReferenceDiscovery,
        workspace_repositories: &[SourceRepo],
        foreground: &ModelSpawner<Self>,
    ) -> SkillSourcesReport {
        // Starts empty so nothing from an earlier attempt in the same sandbox is reused.
        let _ = fs::remove_dir_all(&discovery.root);
        let (batch, sources) = discovery.plan_sources(workspace_repositories);
        let report = match fs::create_dir_all(&batch.working_dir) {
            Ok(()) if !batch.repositories.is_empty() => {
                let request = batch.clone();
                let checkout = foreground.spawn(move |me, ctx| {
                    me.terminal_driver.update(ctx, |_, ctx| {
                        environment::checkout_skill_sources(request, ctx)
                    })
                });
                match checkout.await {
                    Ok(checkout) => checkout.await,
                    Err(_) => None,
                }
            }
            Ok(()) | Err(_) => None,
        };
        let (skill_dirs, report, referenced_skill_sources) =
            discovery.finalize(sources, &batch, report.as_ref());
        log::info!(
            "Skill references: {} file(s), {} warning(s)",
            report.references.len(),
            report.warning_count()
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

#[cfg(test)]
#[path = "skill_references_tests.rs"]
mod tests;
