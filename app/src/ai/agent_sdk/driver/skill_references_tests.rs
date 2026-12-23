use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use ai::skills::SkillReference;
use tempfile::TempDir;
use warp_agent_sdk_env::environment_checkout_protocol::{CheckoutOutcome, CheckoutReport};
use warp_cli::agent::RepositoryForge;
use warp_multi_agent_api as api;
use warpui::{App, SingletonEntity};

use super::super::AgentDriverOptions;
use super::*;
use crate::ai::skills::SkillManager;
use crate::workspace::view::tests::initialize_app;

const AGENT_SKILLS: &str = "agents/triage/skills";
const FACTORY_SKILLS: &str = "skills";
const SKILL_FILE: &str = "SKILL.md";

fn write_skill(folder: &Path) {
    let name = folder.file_name().unwrap().to_str().unwrap();
    fs::create_dir_all(folder).unwrap();
    fs::write(
        folder.join(SKILL_FILE),
        format!("---\nname: {name}\ndescription: test\n---\nBody\n"),
    )
    .unwrap();
}

#[test]
fn skill_sources_use_the_assigned_factory_forge() {
    App::test((), |mut app| async move {
        initialize_app(&mut app);
        let temp = TempDir::new().unwrap();
        let root = temp.path().to_path_buf();
        fs::write(root.join("factory.yaml"), "").unwrap();
        fs::create_dir_all(root.join(FACTORY_SKILLS)).unwrap();
        fs::write(
            root.join("skills/shared.yaml"),
            "source: acme/shared\ninclude: [deploy]\n",
        )
        .unwrap();
        let mut options = AgentDriverOptions {
            working_dir: root,
            task_id: Some("01234567-89ab-cdef-0123-456789abcdef".parse().unwrap()),
            environment_variables: HashMap::from([(
                FACTORY_CODE_FORGE_ENV.into(),
                "GITLAB".into(),
            )]),
            snapshot_disabled: Some(true),
            ..Default::default()
        };
        options.workspace.factory_skill_dirs = Some(vec![FACTORY_SKILLS.into()]);
        let driver = app.update(|ctx| AgentDriver::create(options, ctx).unwrap());
        let foreground = driver.update(&mut app, |_, ctx| ctx.spawner());

        let discovery = AgentDriver::discover_skill_references(&foreground)
            .await
            .unwrap();
        let (batch, _) = discovery.plan_sources(&[]);

        let [request] = batch.repositories.as_slice() else {
            panic!("expected one skill source checkout: {batch:?}");
        };
        assert_eq!(request.source.code_forge, RepositoryForge::GitLab);
        assert_eq!(request.source.repo_owner, "acme");
        assert_eq!(request.source.repo_name, "shared");
    });
}

#[test]
fn skill_catalog_keeps_reference_provenance_after_another_run_loads_skills() {
    App::test((), |mut app| async move {
        initialize_app(&mut app);
        let temp = TempDir::new().unwrap();
        let root = temp.path().canonicalize().unwrap();
        fs::write(root.join("factory.yaml"), "").unwrap();
        fs::create_dir_all(root.join(FACTORY_SKILLS)).unwrap();
        fs::write(
            root.join("skills/shared.yaml"),
            "source: acme/shared\ninclude: [shared/skills/slack, shared/skills/linear]\n",
        )
        .unwrap();
        let local_path = root.join(AGENT_SKILLS).join("linear");
        let configured_dirs = vec![PathBuf::from(AGENT_SKILLS), PathBuf::from(FACTORY_SKILLS)];
        let discovery = SkillReferenceDiscovery::new(
            root.join("out"),
            root.clone(),
            configured_dirs.clone(),
            configured_dirs,
            Some(RepositoryForge::GitHub),
            Vec::new(),
        )
        .unwrap();
        let (batch, planned) = discovery.plan_sources(&[]);
        let outcomes = batch
            .repositories
            .iter()
            .enumerate()
            .map(|(index, request)| {
                let checkout = batch.working_dir.join(&request.checkout_name);
                for folder in ["shared/skills/slack", "shared/skills/linear"] {
                    write_skill(&checkout.join(folder));
                }
                let repository = git2::Repository::init(&checkout).unwrap();
                let signature = git2::Signature::now("Fixture", "fixture@example.com").unwrap();
                let tree = repository.index().unwrap().write_tree().unwrap();
                let tree = repository.find_tree(tree).unwrap();
                repository
                    .commit(Some("HEAD"), &signature, &signature, "init", &tree, &[])
                    .unwrap();
                CheckoutOutcome {
                    request_index: index,
                    failure: None,
                    diagnostics: String::new(),
                    duration_ms: 0,
                    resolved_head: None,
                }
            })
            .collect();
        let report = CheckoutReport {
            requests: Vec::new(),
            outcomes,
            identity_diagnostics: None,
        };
        let (dirs, _, sources) = discovery.finalize(planned, &batch, Some(&report));
        write_skill(&local_path);
        let runtime_path = root.join("out/skills/1/slack/SKILL.md");
        let checkout = fs::canonicalize(runtime_path.parent().unwrap()).unwrap();
        let sha = git2::Repository::discover(checkout)
            .unwrap()
            .head()
            .unwrap()
            .peel_to_commit()
            .unwrap()
            .id()
            .to_string();

        let options = AgentDriverOptions {
            working_dir: root.clone(),
            snapshot_disabled: Some(true),
            ..Default::default()
        };
        let driver = app.update(|ctx| AgentDriver::create(options, ctx).unwrap());
        let foreground = driver.update(&mut app, |driver, ctx| {
            driver.skill_dirs = dirs;
            driver.skill_dirs_first_name_wins = true;
            driver.referenced_skill_sources = sources;
            ctx.spawner()
        });
        super::super::agent_setup::load_skills_dirs(&foreground).await;

        let second_temp = TempDir::new().unwrap();
        let second_root = second_temp.path().canonicalize().unwrap();
        fs::write(second_root.join("factory.yaml"), "").unwrap();
        write_skill(&second_root.join(FACTORY_SKILLS).join("deploy"));
        let terminal_driver = driver.read(&app, |driver, _| driver.terminal_driver.clone());
        let second_driver = app.add_model(|ctx| {
            let mut driver = AgentDriver::new_for_test(second_root.clone(), terminal_driver, ctx);
            driver.skill_dirs = vec![FACTORY_SKILLS.into()];
            driver
        });
        let second_foreground = second_driver.update(&mut app, |_, ctx| ctx.spawner());
        super::super::agent_setup::load_skills_dirs(&second_foreground).await;

        let skills = SkillManager::handle(&app).read(&app, |manager, ctx| {
            manager
                .get_skills_for_working_directory(None, ctx)
                .into_iter()
                .filter(|skill| {
                    matches!(&skill.reference, SkillReference::Path(path)
                    if path.to_local_path().is_some_and(|path| {
                        path.starts_with(&root) || path.starts_with(&second_root)
                    }))
                })
                .map(api::SkillDescriptor::from)
                .collect::<Vec<_>>()
        });
        let advertised = |name: &str| {
            let matches = skills
                .iter()
                .filter(|skill| skill.name == name)
                .collect::<Vec<_>>();
            let [skill] = matches.as_slice() else {
                panic!("expected exactly one {name} skill: {matches:?}");
            };
            *skill
        };
        let slack = advertised("slack");
        assert_eq!(
            slack.skill_reference,
            Some(api::skill_descriptor::SkillReference::Path(
                runtime_path.to_string_lossy().into_owned()
            ))
        );
        assert_eq!(
            slack.referenced_source,
            Some(api::ReferencedSkillSource {
                code_forge: "GITHUB".into(),
                owner: "acme".into(),
                repo: "shared".into(),
                path: "shared/skills/slack/SKILL.md".into(),
                resolved_sha: sha,
            })
        );
        let linear = advertised("linear");
        assert_eq!(
            linear.skill_reference,
            Some(api::skill_descriptor::SkillReference::Path(
                local_path.join(SKILL_FILE).to_string_lossy().into_owned()
            ))
        );
        assert!(linear.referenced_source.is_none());
        assert!(advertised("deploy").referenced_source.is_none());
    });
}
