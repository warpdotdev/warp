use std::fs;
use std::path::{Path, PathBuf};

use ai::skills::SkillReference;
use cloud_object_models::CodeForge;
use futures::FutureExt;
use serde_json::json;
use tempfile::TempDir;
use warp_cli::agent::{RepositoryForge, RepositoryHeadRef};
use warp_multi_agent_api as api;
use warpui::{App, SingletonEntity};

use super::super::AgentDriverOptions;
use super::super::environment_checkout_protocol::{CheckoutFailureKind, CheckoutOutcome};
use super::*;
use crate::ai::skills::SkillManager;
use crate::workspace::view::tests::initialize_app;

const AGENT_SKILLS: &str = "agents/triage/skills";
const FACTORY_SKILLS: &str = "skills";
const GITHUB: Option<RepositoryForge> = Some(RepositoryForge::GitHub);

/// What the fake checkout helper does for a source repository, keyed by repository name.
enum Source {
    /// Succeeds with a skill in each folder, named after the folder; a trailing `!` writes an
    /// invalid `SKILL.md` instead.
    Skills(&'static [&'static str]),
    Shared(
        &'static [&'static str],
        &'static [(&'static str, &'static str)],
    ),
    /// Like `Skills`, but the helper reports no outcome, as when it was interrupted; `true`
    /// leaves HEAD detached.
    Unreported(&'static [&'static str], bool),
    Fails(CheckoutFailureKind),
}

struct Fixture {
    _temp: TempDir,
    root: PathBuf,
    imports: Vec<ImportedSkillReference>,
}

impl Fixture {
    fn new(files: &[(&str, &str)]) -> Self {
        let temp = TempDir::new().unwrap();
        let fixture = Self {
            root: temp.path().canonicalize().unwrap(),
            _temp: temp,
            imports: Vec::new(),
        };
        fs::write(fixture.root.join(FACTORY_FILE), "").unwrap();
        for (path, contents) in files {
            let path = fixture.root.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, contents).unwrap();
        }
        fixture
    }

    fn discovery(&self, forge: Option<RepositoryForge>) -> SkillReferenceDiscovery {
        let configured_dirs = vec![PathBuf::from(AGENT_SKILLS), PathBuf::from(FACTORY_SKILLS)];
        let resolved_dirs = resolve_skills_dirs(&self.root, configured_dirs.clone());
        SkillReferenceDiscovery {
            root: self.root.join("out"),
            workspace_root: self.root.clone(),
            factory_forge: forge,
            levels: discover(&resolved_dirs, &resolved_dirs, forge, self.imports.clone()),
            configured_dirs,
            resolved_dirs,
        }
    }

    /// Resolves the reference files, standing in for the checkout helper with `sources`. A source
    /// without an entry produces no outcome. Only public checkouts report their HEAD.
    fn resolve(
        &self,
        forge: Option<RepositoryForge>,
        sources: &[(&str, Source)],
    ) -> (Vec<PathBuf>, SkillSourcesReport) {
        let (dirs, report, _) = self.resolve_with_sources(forge, sources);
        (dirs, report)
    }

    fn resolve_with_sources(
        &self,
        forge: Option<RepositoryForge>,
        sources: &[(&str, Source)],
    ) -> (
        Vec<PathBuf>,
        SkillSourcesReport,
        HashMap<PathBuf, ReferencedSkillSource>,
    ) {
        let mut discovery = self.discovery(forge);
        let (resolved, _) = discovery
            .checkout_sources(&[], |batch| {
                std::future::ready(Some(fake_checkout(&batch, sources)))
            })
            .now_or_never()
            .unwrap();
        materialize(&discovery, &resolved)
    }

    fn generated(&self, index: usize) -> PathBuf {
        self.root.join("out/skills").join(index.to_string())
    }
}

fn fake_checkout(batch: &CheckoutBatch, sources: &[(&str, Source)]) -> CheckoutReport {
    let outcomes = batch
        .repositories
        .iter()
        .enumerate()
        .filter_map(|(index, request)| {
            let (_, source) = sources
                .iter()
                .find(|(name, _)| *name == request.source.repo_name)?;
            let mut resolved_head = None;
            let failure = match source {
                Source::Skills(folders)
                | Source::Unreported(folders, _)
                | Source::Shared(folders, _) => {
                    let checkout = batch.working_dir.join(&request.checkout_name);
                    if let Source::Shared(_, files) = source {
                        for (path, contents) in *files {
                            let path = checkout.join(path);
                            fs::create_dir_all(path.parent().unwrap()).unwrap();
                            fs::write(path, contents).unwrap();
                        }
                    }
                    for folder in *folders {
                        write_skill(&checkout.join(folder));
                    }
                    let detached =
                        request.anonymous_public || matches!(source, Source::Unreported(_, true));
                    let sha = init_checkout(&checkout, detached);
                    if matches!(source, Source::Unreported(..)) {
                        return None;
                    }
                    resolved_head = request.anonymous_public.then_some(sha);
                    None
                }
                Source::Fails(kind) => Some(*kind),
            };
            Some(CheckoutOutcome {
                request_index: index,
                failure,
                diagnostics: String::new(),
                duration_ms: 0,
                resolved_head,
            })
        });
    CheckoutReport {
        requests: Vec::new(),
        outcomes: outcomes.collect(),
        identity_diagnostics: None,
    }
}

fn init_checkout(checkout: &Path, detached: bool) -> String {
    let repo = git2::Repository::init(checkout).unwrap();
    let signature =
        git2::Signature::new("Fixture", "fixture@example.com", &git2::Time::new(0, 0)).unwrap();
    let tree = repo
        .find_tree(repo.index().unwrap().write_tree().unwrap())
        .unwrap();
    let commit = repo
        .commit(Some("HEAD"), &signature, &signature, "init", &tree, &[])
        .unwrap();
    if detached {
        repo.set_head_detached(commit).unwrap();
    }
    commit.to_string()
}

fn write_skill(folder: &Path) {
    let (folder, contents) = match folder.to_str().unwrap().strip_suffix('!') {
        Some(folder) => (
            Path::new(folder),
            "---\nname: [unterminated\n---\n".to_owned(),
        ),
        None => {
            let name = folder.file_name().unwrap().to_str().unwrap();
            (
                folder,
                format!("---\nname: {name}\ndescription: test\n---\nBody\n"),
            )
        }
    };
    fs::create_dir_all(folder).unwrap();
    fs::write(folder.join(SKILL_FILE), contents).unwrap();
}

fn loaded(report: &ReferenceFileReport) -> Vec<&str> {
    report
        .loaded
        .iter()
        .map(|skill| skill.path.as_str())
        .collect()
}

fn unresolved(report: &ReferenceFileReport) -> Vec<(&str, UnresolvedReason)> {
    report
        .unresolved
        .iter()
        .map(|entry| (entry.entry.as_str(), entry.reason))
        .collect()
}

#[test]
fn skill_sources_use_the_assigned_factory_forge() {
    App::test((), |mut app| async move {
        initialize_app(&mut app);
        let fixture = Fixture::new(&[(
            "skills/shared.yaml",
            "source: acme/shared\ninclude: [deploy]\n",
        )]);
        let mut options = AgentDriverOptions {
            working_dir: fixture.root.clone(),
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
        let (batch, _) = discovery.plan_sources(&[], &HashMap::new());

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
        let fixture = Fixture::new(&[(
            "skills/shared.yaml",
            "source: acme/shared\ninclude: [shared/skills/slack, shared/skills/linear]\n",
        )]);
        let local_path = fixture.root.join(AGENT_SKILLS).join("linear");
        let (dirs, _, sources) = fixture.resolve_with_sources(
            GITHUB,
            &[(
                "shared",
                Source::Skills(&["shared/skills/slack", "shared/skills/linear"]),
            )],
        );
        write_skill(&local_path);
        let runtime_path = fixture.generated(1).join("slack/SKILL.md");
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
            working_dir: fixture.root.clone(),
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

        let second_fixture = Fixture::new(&[]);
        write_skill(&second_fixture.root.join(FACTORY_SKILLS).join("deploy"));
        let terminal_driver = driver.read(&app, |driver, _| driver.terminal_driver.clone());
        let second_driver = app.add_model(|ctx| {
            let mut driver =
                AgentDriver::new_for_test(second_fixture.root.clone(), terminal_driver, ctx);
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
                        path.starts_with(&fixture.root) || path.starts_with(&second_fixture.root)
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

#[test]
fn workspace_reuse_requires_a_matching_forge_and_repository_owner() {
    let fixture = Fixture::new(&[
        (
            "skills/a.yaml",
            "source: github.com:acme/shared\ninclude: [deploy]\n",
        ),
        (
            "skills/b.yaml",
            "source: github.com:other/shared\ninclude: [deploy]\n",
        ),
        (
            "skills/c.yaml",
            "source: gitlab.com:acme/shared\ninclude: [deploy]\n",
        ),
    ]);
    let discovery = fixture.discovery(GITHUB);
    let workspace = [SourceRepo::new(
        CodeForge::GitHub,
        "Acme".into(),
        "Shared".into(),
    )];

    let (batch, _) = discovery.plan_sources(&workspace, &HashMap::new());

    assert_eq!(
        batch
            .repositories
            .into_iter()
            .map(|request| request.reuse_objects_from)
            .collect::<Vec<_>>(),
        [Some(fixture.root.join("Shared")), None, None]
    );
}

#[test]
fn entries_resolve_by_name_path_and_glob_and_excludes_apply_last() {
    let fixture = Fixture::new(&[
        (
            "skills/shared.yaml",
            "source: acme/shared@v1.4.0\ninclude: [safe, tools/notes/SKILL.md, \"web/*\", \"old-*\", \
             ./SKILL.md]\nexclude: [old-b, web/forms]\n",
        ),
        // YAML nested inside a skill folder is part of that skill, not a reference file.
        (
            "skills/deploy/config.yaml",
            "source: acme/other\ninclude: [x]\n",
        ),
    ]);
    let (skill_dirs, report) = fixture.resolve(
        GITHUB,
        &[(
            "shared",
            // Names search the standard folders in provider order, not path order.
            // `""` is the root skill, which only an explicit path selects.
            Source::Skills(&[
                "",
                ".claude/skills/safe",
                ".warp/skills/safe",
                "tools/notes",
                "web/buttons",
                "web/forms",
                "web/nested/deep",
                ".claude/skills/old-a",
                ".claude/skills/old-b",
            ]),
        )],
    );
    let [file] = report.references.as_slice() else {
        panic!("{report:?}");
    };
    assert_eq!(
        (file.reference_file.as_str(), file.level),
        ("skills/shared.yaml", ReferenceLevel::Factory)
    );
    assert_eq!(
        loaded(file),
        [
            ".warp/skills/safe",
            "tools/notes",
            "web/buttons",
            ".claude/skills/old-a",
            "."
        ]
    );
    assert!(file.unresolved.is_empty());
    let source = file.source.as_ref().unwrap();
    assert_eq!(source.requested_ref.as_deref(), Some("v1.4.0"));
    assert_eq!(source.resolved_sha.as_ref().map(String::len), Some(40));
    assert_eq!(
        skill_dirs,
        [
            AGENT_SKILLS.into(),
            FACTORY_SKILLS.into(),
            fixture.generated(1)
        ]
    );
    assert!(fixture.generated(1).join("notes/SKILL.md").is_file());
    assert!(fixture.generated(1).join("0-shared/SKILL.md").is_file());
}

#[test]
fn only_factory_definition_levels_hold_reference_files() {
    let yaml = "source: acme/shared\ninclude: [x]\n";
    let nested = "defs/agents/nested";
    let fixture = Fixture::new(&[
        ("skills/a.yaml", yaml),
        ("self-improvement/skills/a.yaml", yaml),
        ("configured/factory.yaml", ""),
        ("configured/skills/a.yaml", yaml),
        (&format!("{nested}/factory.yaml"), ""),
        (&format!("{nested}/skills/a.yaml"), yaml),
        (&format!("{nested}/agents/review/skills/a.yaml"), yaml),
    ]);
    let skill_dirs = [
        "skills",
        "self-improvement/skills",
        &format!("{nested}/agents/review/skills"),
        &format!("{nested}/skills"),
        "configured/skills",
    ]
    .map(|dir| fixture.root.join(dir));
    // `configured/skills` is a configured-skill folder, not one of the definition's.
    let levels = discover(&skill_dirs, &skill_dirs[..4], GITHUB, Vec::new());
    let found = levels
        .iter()
        .map(|level| {
            (
                level.index,
                level.agent.as_deref(),
                level.files[0].reference_file.as_str(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        found,
        [
            (0, None, "skills/a.yaml"),
            (2, Some("review"), "agents/review/skills/a.yaml"),
            (3, None, "skills/a.yaml"),
        ]
    );
    fs::remove_file(fixture.root.join(FACTORY_FILE)).unwrap();
    assert!(discover(&skill_dirs[..1], &skill_dirs[..1], GITHUB, Vec::new()).is_empty());
}

#[test]
fn worker_references_load_at_agent_level_with_definition_relative_labels() {
    let reference_file = "workers/foreman/skills/shared.yaml";
    let fixture = Fixture::new(&[(
        reference_file,
        "source: acme/shared\ninclude: [shared, missing]\n",
    )]);
    let configured_dirs = vec![PathBuf::from("workers/foreman/skills")];
    let resolved_dirs = resolve_skills_dirs(&fixture.root, configured_dirs.clone());
    assert_eq!(
        definition_level(&resolved_dirs[0]),
        Some(Some("foreman".to_owned()))
    );
    let discovery = SkillReferenceDiscovery {
        root: fixture.root.join("out"),
        workspace_root: fixture.root.clone(),
        factory_forge: GITHUB,
        levels: discover(&resolved_dirs, &resolved_dirs, GITHUB, Vec::new()),
        configured_dirs,
        resolved_dirs,
    };
    let checkout = fixture.root.join("source");
    write_skill(&checkout.join(".agents/skills/shared"));
    let source = &discovery.levels[0].files[0].parsed.as_ref().unwrap().source;
    let checkouts = HashMap::from([(identity(source, false), Ok((checkout, None)))]);
    let (skill_dirs, report, _) = materialize(&discovery, &checkouts);
    let [file] = report.references.as_slice() else {
        panic!("{report:?}");
    };
    assert_eq!(file.level, ReferenceLevel::Agent);
    assert_eq!(file.agent.as_deref(), Some("foreman"));
    assert_eq!(file.reference_file, reference_file);
    assert_eq!(loaded(file), [".agents/skills/shared"]);
    assert_eq!(unresolved(file), [("missing", UnresolvedReason::NoMatch)]);
    assert_eq!(read_skills(&skill_dirs[1])[0].name, "shared");
    assert_eq!(
        report.timeline_payload()["references"][0]["reference_file"],
        reference_file
    );
}

#[test]
fn levels_and_files_apply_in_order_and_earlier_names_win() {
    let star = "include: [\"*\"]\n";
    let fixture = Fixture::new(&[
        (
            &format!("{AGENT_SKILLS}/agent.yaml"),
            &format!("source: acme/agent\n{star}"),
        ),
        ("skills/b.yml", &format!("source: acme/second\n{star}")),
        ("skills/a.yaml", &format!("source: acme/first\n{star}")),
    ]);
    write_skill(&fixture.root.join(AGENT_SKILLS).join("own"));
    let (skill_dirs, report) = fixture.resolve(
        GITHUB,
        &[
            (
                "agent",
                Source::Skills(&[".agents/skills/own", ".agents/skills/shared"]),
            ),
            (
                "first",
                Source::Skills(&[
                    ".agents/skills/shared",
                    ".agents/skills/lint",
                    ".agents/skills/docs",
                ]),
            ),
            (
                "second",
                Source::Skills(&[
                    ".agents/skills/lint",
                    ".agents/skills/docs",
                    ".agents/skills/extra",
                ]),
            ),
        ],
    );
    let [agent, first, second] = report.references.as_slice() else {
        panic!("{report:?}");
    };
    assert_eq!(
        (agent.reference_file.as_str(), agent.agent.as_deref()),
        ("agents/triage/skills/agent.yaml", Some("triage"))
    );
    // The agent's own folder wins over its references, which win over the Factory's. Losing on
    // name isn't a warning; two files at one level selecting the same name is, once per entry.
    assert_eq!(loaded(agent), [".agents/skills/shared"]);
    assert_eq!(first.reference_file, "skills/a.yaml");
    assert_eq!(
        (loaded(first), unresolved(first)),
        (vec![".agents/skills/docs", ".agents/skills/lint"], vec![])
    );
    assert_eq!(loaded(second), [".agents/skills/extra"]);
    assert_eq!(unresolved(second), [("*", UnresolvedReason::Collision)]);
    assert_eq!(
        skill_dirs,
        [
            AGENT_SKILLS.into(),
            fixture.generated(0),
            FACTORY_SKILLS.into(),
            fixture.generated(1),
        ]
    );
}

#[test]
fn every_failure_is_recorded_and_the_rest_still_loads() {
    let file = |source: &str, include: &str| format!("source: {source}\ninclude: [{include}]\n");
    let fixture = Fixture::new(&[
        (
            "skills/a.yaml",
            &format!("{}bad: 1\n", file("acme/broken", "x")),
        ),
        ("skills/b.yaml", &file("github.com:acme/down", "one, two")),
        ("skills/c.yaml", &file("github.com:acme/pinned@v9", "one")),
        ("skills/d.yaml", &file("github.com:acme/silent", "one")),
        ("skills/e.yaml", &file("acme/no-forge", "one, two")),
        (
            "skills/f.yaml",
            &file(
                "github.com:acme/partial",
                "good, gone, bad, skills/bad, \"none-*\"",
            ),
        ),
    ]);
    let (_, report) = fixture.resolve(
        None,
        &[
            ("down", Source::Fails(CheckoutFailureKind::Clone)),
            ("pinned", Source::Fails(CheckoutFailureKind::Checkout)),
            (
                "partial",
                Source::Skills(&[".agents/skills/good", ".agents/skills/bad!", "skills/bad!"]),
            ),
        ],
    );
    use UnresolvedReason::*;
    let expected: [&[(&str, UnresolvedReason)]; 6] = [
        &[("", InvalidReferenceFile)],
        &[("one", CloneFailed), ("two", CloneFailed)],
        &[("one", RefNotFound)],
        &[("one", CloneFailed)],
        &[("one", UnknownForge), ("two", UnknownForge)],
        // An unparseable `SKILL.md` has no name to match.
        &[
            ("gone", NoMatch),
            ("bad", NoMatch),
            ("skills/bad", InvalidSkill),
            ("none-*", NoMatch),
        ],
    ];
    for (file, expected) in report.references.iter().zip(expected) {
        assert_eq!(unresolved(file), expected, "{}", file.reference_file);
    }
    assert!(report.references[0].source.is_none());
    let no_forge = report.references[4].source.as_ref().unwrap();
    assert_eq!((no_forge.code_forge, &no_forge.resolved_sha), (None, &None));
    assert_eq!(loaded(&report.references[5]), [".agents/skills/good"]);
}

#[cfg(unix)]
#[test]
fn skills_that_reach_outside_their_checkout_are_rejected() {
    use std::os::unix::fs::symlink;
    let fixture = Fixture::new(&[(
        "skills/shared.yaml",
        "source: acme/shared\ninclude: [skills/inside, skills/escape, absolute/SKILL.md, \
         relative/SKILL.md, nested/SKILL.md, outside]\n",
    )]);
    let outside = fixture.root.join("outside");
    write_skill(&outside);
    let checkout = fixture.root.join("out/sources/0-shared");
    for folder in ["skills/inside", "nested"] {
        write_skill(&checkout.join(folder));
    }
    for folder in [
        "absolute",
        "relative",
        "nested/docs",
        ".agents/skills/outside",
    ] {
        fs::create_dir_all(checkout.join(folder)).unwrap();
    }
    let outside_skill = outside.join(SKILL_FILE);
    for (target, link) in [
        // A link that stays inside the skill is fine.
        (Path::new(SKILL_FILE), "skills/inside/alias.md"),
        (&outside, "skills/escape"),
        (&outside_skill, "absolute/SKILL.md"),
        (
            Path::new("../../../../outside/SKILL.md"),
            "relative/SKILL.md",
        ),
        (&outside_skill, "nested/docs/secret.md"),
        // Name lookup never reads a `SKILL.md` from outside.
        (&outside_skill, ".agents/skills/outside/SKILL.md"),
    ] {
        symlink(target, checkout.join(link)).unwrap();
    }
    assert!(checkout.join("relative/SKILL.md").is_file());
    let (_, report) = fixture.resolve(GITHUB, &[("shared", Source::Skills(&[]))]);
    assert_eq!(loaded(&report.references[0]), ["skills/inside"]);
    let escaped = [
        "skills/escape",
        "absolute/SKILL.md",
        "relative/SKILL.md",
        "nested/SKILL.md",
        "outside",
    ]
    .map(|entry| (entry, UnresolvedReason::NoMatch));
    assert_eq!(unresolved(&report.references[0]), escaped);
}

const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

fn sample_report() -> SkillSourcesReport {
    SkillSourcesReport {
        references: vec![
            ReferenceFileReport {
                reference_file: "agents/triage/skills/broken.yaml".to_owned(),
                level: ReferenceLevel::Agent,
                agent: Some("triage".to_owned()),
                source: None,
                loaded: Vec::new(),
                unresolved: vec![UnresolvedEntry {
                    entry: String::new(),
                    reason: UnresolvedReason::InvalidReferenceFile,
                }],
            },
            ReferenceFileReport {
                reference_file: "skills/shared.yaml".to_owned(),
                level: ReferenceLevel::Factory,
                agent: None,
                source: Some(ReferencedSource {
                    code_forge: Some(RepositoryForge::GitHub),
                    owner: "acme".to_owned(),
                    repo: "shared-skills".to_owned(),
                    requested_ref: Some("v1.4.0".to_owned()),
                    pinned_sha: None,
                    resolved_sha: Some(SHA.to_owned()),
                }),
                loaded: vec![LoadedSkill {
                    // The payload drops control characters.
                    name: "safe-\u{0}secrets\n".to_owned(),
                    path: ".agents/skills/safe-secrets".to_owned(),
                }],
                unresolved: vec![UnresolvedEntry {
                    entry: "legacy-*".to_owned(),
                    reason: UnresolvedReason::NoMatch,
                }],
            },
        ],
    }
}

#[test]
fn timeline_payload_has_the_agreed_shape() {
    let mut report = sample_report();
    assert_eq!(
        report.timeline_payload(),
        json!({"file_count": 2, "references": [
            {
                "reference_file": "agents/triage/skills/broken.yaml",
                "level": "agent",
                "agent": "triage",
                "loaded": [],
                "loaded_count": 0,
                "unresolved": [{"entry": "", "reason": "invalid_reference_file"}],
                "unresolved_count": 1,
            },
            {
                "reference_file": "skills/shared.yaml",
                "level": "factory",
                "source": {
                    "code_forge": "GITHUB",
                    "owner": "acme",
                    "repo": "shared-skills",
                    "requested_ref": "v1.4.0",
                    "resolved_sha": SHA,
                },
                "loaded": [{"name": "safe-secrets", "path": ".agents/skills/safe-secrets"}],
                "loaded_count": 1,
                "unresolved": [{"entry": "legacy-*", "reason": "no_match"}],
                "unresolved_count": 1,
            },
        ]})
    );
    let source = report.references[1].source.as_mut().unwrap();
    (source.code_forge, source.requested_ref, source.resolved_sha) = (None, None, None);
    assert_eq!(
        report.timeline_payload()["references"][1]["source"],
        json!({"owner": "acme", "repo": "shared-skills"})
    );
}

#[test]
fn timeline_payload_stays_bounded_keeps_counts_and_drops_loaded_skills_first() {
    let mut file = sample_report().references.remove(1);
    file.reference_file = "x".repeat(4 * MAX_RECORDED_STRING_BYTES);
    file.loaded = vec![file.loaded[0].clone(); 2 * MAX_RECORDED_ENTRIES];
    file.unresolved = vec![file.unresolved[0].clone(); 10];
    let loaded_lengths = |files| {
        let payload = SkillSourcesReport {
            references: vec![file.clone(); files],
        }
        .timeline_payload();
        assert!(payload.to_string().len() <= MAX_RECORDED_PAYLOAD_BYTES);
        assert_eq!(payload["file_count"], files);
        let references = payload["references"].as_array().unwrap();
        references
            .iter()
            .map(|file| {
                let reference_file = file["reference_file"].as_str().unwrap();
                assert_eq!(reference_file.len(), MAX_RECORDED_STRING_BYTES);
                assert_eq!(file["unresolved"].as_array().unwrap().len(), 10);
                assert_eq!(file["loaded_count"], 2 * MAX_RECORDED_ENTRIES);
                assert_eq!(file["unresolved_count"], 10);
                file["loaded"].as_array().unwrap().len()
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(loaded_lengths(3), [MAX_RECORDED_ENTRIES; 3]);
    assert_eq!(loaded_lengths(4), [0; 4]);
    let many = loaded_lengths(400);
    assert!(
        many.len() > 10 && many.iter().all(|&length| length == 0),
        "{many:?}"
    );
}

#[test]
fn unreported_checkouts_count_only_once_finished() {
    let sha = "0123456789abcdef".repeat(3)[..40].to_owned();
    let file = |source: &str| format!("source: github.com:acme/{source}\ninclude: [\"*\"]\n");
    let fixture = Fixture::new(&[
        ("skills/a.yaml", &file("detached@v1")),
        ("skills/b.yaml", &file("attached@v1")),
        ("skills/c.yaml", &file("default")),
        ("skills/d.yaml", &file(&format!("pinned@{sha}"))),
    ]);
    let (_, report) = fixture.resolve(
        None,
        &[
            ("detached", Source::Unreported(&[".agents/skills/a"], true)),
            ("attached", Source::Unreported(&[".agents/skills/b"], false)),
            ("default", Source::Unreported(&[".agents/skills/c"], false)),
            ("pinned", Source::Unreported(&[".agents/skills/d"], true)),
        ],
    );
    let outcomes = report
        .references
        .iter()
        .map(|file| (loaded(file), unresolved(file)))
        .collect::<Vec<_>>();
    let failed = vec![("*", UnresolvedReason::CloneFailed)];
    assert_eq!(
        outcomes,
        [
            (vec![".agents/skills/a"], vec![]),
            (vec![], failed.clone()),
            (vec![".agents/skills/c"], vec![]),
            (vec![], failed),
        ]
    );
}

#[test]
fn checkouts_stop_at_the_helper_batch_limit() {
    let files = (0..=MAX_CHECKOUT_REQUESTS)
        .map(|index| {
            (
                format!("skills/{index:03}.yaml"),
                format!("source: acme/repo-{index}\ninclude: [x]\n"),
            )
        })
        .collect::<Vec<_>>();
    let files = files
        .iter()
        .map(|(path, contents)| (path.as_str(), contents.as_str()))
        .collect::<Vec<_>>();
    let discovery = Fixture::new(&files).discovery(GITHUB);
    let (batch, planned) = discovery.plan_sources(&[], &HashMap::new());
    assert_eq!(batch.repositories.len(), MAX_CHECKOUT_REQUESTS);
    assert!(batch.validate().is_ok());
    let last = (
        GITHUB,
        "acme".to_owned(),
        format!("repo-{MAX_CHECKOUT_REQUESTS}"),
        None,
        false,
    );
    assert_eq!(planned[&last], Err(UnresolvedReason::CloneFailed));
}

#[test]
fn sources_are_checked_out_once_per_identity_and_ref() {
    let sha = "0123456789abcdef".repeat(3)[..40].to_owned();
    let file = |source: &str| format!("source: {source}\ninclude: [x]\n");
    let fixture = Fixture::new(&[
        (&format!("{AGENT_SKILLS}/a.yaml"), &file("Acme/Shared@v1")),
        ("skills/a.yaml", &file("acme/shared@v1")),
        ("skills/b.yaml", &file("github.com:ACME/shared@v1")),
        ("skills/c.yaml", &file(&format!("acme/shared@{sha}"))),
        ("skills/d.yaml", &file("gitlab.com:acme/shared@v1")),
        ("skills/e.yaml", &file("platform/backend/skills")),
    ]);
    let discovery = fixture.discovery(GITHUB);
    let (batch, planned) = discovery.plan_sources(&[], &HashMap::new());
    let requests = batch
        .repositories
        .iter()
        .map(|request| {
            let source = &request.source;
            (
                source.code_forge,
                source.repo_owner.as_str(),
                request.head.clone(),
            )
        })
        .collect::<Vec<_>>();
    let branch = Some(RepositoryHeadRef::Branch("v1".to_owned()));
    assert_eq!(
        requests,
        [
            (RepositoryForge::GitHub, "Acme", branch.clone()),
            (
                RepositoryForge::GitHub,
                "acme",
                Some(RepositoryHeadRef::CommitSha(sha))
            ),
            (RepositoryForge::GitLab, "acme", branch),
        ]
    );
    assert!(batch.validate().is_ok());
    // A GitHub owner can't contain `/`, so that request is rejected without failing the batch.
    let nested = (
        GITHUB,
        "platform/backend".to_owned(),
        "skills".to_owned(),
        None,
        false,
    );
    assert_eq!(planned[&nested], Err(UnresolvedReason::CloneFailed));
}

const APPLIED_COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

/// An import's references as the server sends them; each entry is `(value, glob, label)`.
fn imported(
    import_file: &str,
    repo: &str,
    include: &[(&str, bool, &str)],
    exclude: &[(&str, bool)],
) -> ImportedSkillReference {
    ImportedSkillReference {
        import_file: import_file.to_owned(),
        anonymous_public: false,
        reference: Ok(SkillReferenceFile {
            source: SkillSource {
                code_forge: GITHUB,
                owner: "acme".to_owned(),
                repo: repo.to_owned(),
                reference: SkillSourceRef::sha(APPLIED_COMMIT),
            },
            include: include
                .iter()
                .map(|(value, glob, _)| SkillReferenceEntry::from_path(value, *glob).unwrap())
                .collect(),
            exclude: exclude
                .iter()
                .map(|(value, glob)| SkillReferenceEntry::from_path(value, *glob).unwrap())
                .collect(),
        }),
        requested_ref: Some("main".to_owned()),
        labels: include
            .iter()
            .map(|(_, _, label)| (*label).to_owned())
            .collect(),
    }
}

#[test]
fn a_shared_yaml_uses_the_same_loader_as_a_direct_reference() {
    const YAML: &str =
        "source: acme/tools@develop\ninclude: [review, 'qa-*', scripts/deploy]\nexclude: [qa-old]";
    let sources = [
        (
            "library",
            Source::Shared(&[], &[("shared/skills/check.yaml", YAML)]),
        ),
        (
            "tools",
            Source::Skills(&[
                ".agents/skills/review",
                ".agents/skills/qa-one",
                ".agents/skills/qa-old",
                "scripts/deploy",
            ]),
        ),
    ];
    let direct = Fixture::new(&[("skills/check.yaml", YAML)]);
    let mut shared = Fixture::new(&[]);
    shared.imports = vec![imported(
        "imports/lib.yaml",
        "library",
        &[
            ("shared/skills/check", false, "check"),
            ("shared/skills/*.yaml", true, "skills/*.yaml"),
        ],
        &[],
    )];

    let (_, expected) = direct.resolve(GITHUB, &sources);
    let (_, actual) = shared.resolve(GITHUB, &sources);

    assert_eq!(actual.warning_count(), 0);
    assert_eq!(actual.references.len(), 1);
    let target = &actual.references[0];
    assert_eq!(target.loaded, expected.references[0].loaded);
    assert_eq!(target.loaded.len(), 3);
    assert_eq!(
        target.reference_file,
        "imports/lib.yaml -> shared/skills/check.yaml"
    );
    let source = target.source.as_ref().unwrap();
    assert_eq!(source.requested_ref.as_deref(), Some("develop"));
    assert_eq!(source.pinned_sha, None);
}

#[test]
fn a_mixed_import_applies_excludes_before_loading_shared_references() {
    let mut fixture = Fixture::new(&[]);
    fixture.imports = vec![imported(
        "imports/lib.yaml",
        "library",
        &[("skills/*", true, "*")],
        &[("skills/*.yaml", true), ("skills/other", false)],
    )];
    let (_, report) = fixture.resolve(
        GITHUB,
        &[
            (
                "library",
                Source::Shared(
                    &["skills/local"],
                    &[
                        ("skills/review.yml", "source: acme/tools\ninclude: [review]"),
                        ("skills/invalid.yaml", "not: [yaml"),
                        ("skills/other.yml", "source: acme/private\ninclude: [skip]"),
                        ("skills/local/resource.yaml", "not: [yaml"),
                    ],
                ),
            ),
            (
                "tools",
                Source::Shared(
                    &[".agents/skills/review"],
                    &[("skills/nested.yaml", "not: [yaml")],
                ),
            ),
        ],
    );

    assert_eq!(report.warning_count(), 0);
    assert_eq!(report.references.len(), 2);
    assert_eq!(loaded(&report.references[0]), ["skills/local"]);
    assert_eq!(
        report.references[0]
            .source
            .as_ref()
            .unwrap()
            .pinned_sha
            .as_deref(),
        Some(APPLIED_COMMIT)
    );
    assert_eq!(loaded(&report.references[1]), [".agents/skills/review"]);
    assert_eq!(
        report.references[1].source.as_ref().unwrap().requested_ref,
        None
    );
}

#[test]
fn shared_reference_errors_do_not_prevent_other_skills_from_loading() {
    let mut fixture = Fixture::new(&[]);
    fixture.imports = vec![imported(
        "imports/lib.yaml",
        "library",
        &[
            ("skills/broken.yaml", false, "./skills/broken.yaml"),
            ("skills/unavailable", false, "unavailable"),
            ("skills/good", false, "good"),
        ],
        &[],
    )];
    let (_, report) = fixture.resolve(
        GITHUB,
        &[
            (
                "library",
                Source::Shared(
                    &["skills/good"],
                    &[
                        ("skills/broken.yaml", "not: [yaml"),
                        (
                            "skills/unavailable.yml",
                            "source: acme/tools@missing\ninclude: [deploy]",
                        ),
                    ],
                ),
            ),
            ("tools", Source::Fails(CheckoutFailureKind::Checkout)),
        ],
    );
    assert_eq!(loaded(&report.references[0]), ["skills/good"]);
    assert_eq!(
        unresolved(&report.references[1]),
        [("", UnresolvedReason::InvalidReferenceFile)]
    );
    assert_eq!(
        unresolved(&report.references[2]),
        [("deploy", UnresolvedReason::RefNotFound)]
    );
}

#[test]
fn ambiguous_shared_names_do_not_load_an_external_target() {
    let mut fixture = Fixture::new(&[]);
    fixture.imports = vec![imported(
        "imports/lib.yaml",
        "library",
        &[("skills/*", true, "*")],
        &[],
    )];
    const YAML: &str = "source: acme/tools\ninclude: [deploy]";
    let (_, report) = fixture.resolve(
        GITHUB,
        &[
            (
                "library",
                Source::Shared(
                    &["skills/local"],
                    &[
                        ("skills/local.yaml", YAML),
                        ("skills/duplicate.yaml", YAML),
                        ("skills/duplicate.yml", YAML),
                    ],
                ),
            ),
            ("tools", Source::Skills(&[".agents/skills/deploy"])),
        ],
    );
    assert_eq!(loaded(&report.references[0]), ["skills/local"]);
    assert_eq!(report.warning_count(), 3);
    assert!(report.references[1..].iter().all(|r| r.source.is_none()));
}

#[test]
fn shared_targets_reuse_direct_checkouts_but_not_different_revisions() {
    let mut fixture = Fixture::new(&[(
        "skills/tools.yml",
        "source: acme/tools@main\ninclude: [original]",
    )]);
    fixture.imports = vec![imported(
        "imports/lib.yaml",
        "library",
        &[("team[[]1[]]/skills/*", true, "*")],
        &[],
    )];
    let sources = [
        (
            "tools",
            Source::Skills(&[".agents/skills/original", ".agents/skills/check"]),
        ),
        (
            "library",
            Source::Shared(
                &[],
                &[
                    (
                        "team[1]/skills/a.yaml",
                        "source: acme/tools@main\ninclude: [original, check]",
                    ),
                    (
                        "team[1]/skills/b.yaml",
                        "source: acme/tools@0123456789abcdef0123456789abcdef01234567\ninclude: [extra]",
                    ),
                    (
                        "team[1]/skills/c.yaml",
                        "source: acme/tools@main\ninclude: [check]",
                    ),
                ],
            ),
        ),
    ];
    let mut discovery = fixture.discovery(GITHUB);
    let (batch, planned) = discovery.plan_sources(&[], &HashMap::new());
    let mut resolved = checkouts(planned, &batch, Some(&fake_checkout(&batch, &sources)));
    assert!(discovery.expand_imports(&resolved));
    let (targets, planned) = discovery.plan_sources(&[], &resolved);
    assert_eq!(targets.repositories.len(), 1);
    assert_eq!(
        targets.repositories[0].head,
        Some(RepositoryHeadRef::CommitSha(SHA.into()))
    );
    let result = fake_checkout(
        &targets,
        &[("tools", Source::Skills(&[".agents/skills/extra"]))],
    );
    resolved.extend(checkouts(planned, &targets, Some(&result)));
    let (_, report, _) = materialize(&discovery, &resolved);
    assert_eq!(loaded(&report.references[0]), [".agents/skills/original"]);
    assert_eq!(loaded(&report.references[1]), [".agents/skills/check"]);
    assert_eq!(loaded(&report.references[2]), [".agents/skills/extra"]);
    assert_eq!(
        unresolved(&report.references[3]),
        [("check", UnresolvedReason::Collision)]
    );
}

fn public_import(path: &str, sha: &str) -> ImportedSkillReference {
    let mut reference = imported(
        "imports/warp.yaml",
        "factory-components",
        &[(path, false, path)],
        &[],
    );
    reference.anonymous_public = true;
    let source = &mut reference.reference.as_mut().unwrap().source;
    source.owner = "warpdotdev".into();
    source.reference = SkillSourceRef::sha(sha);
    reference
}

#[test]
fn hosted_imports_stay_isolated_and_rank_last_even_at_the_same_commit() {
    let mut fixture = Fixture::new(&[]);
    let sha = init_checkout(&fixture.root.join("origin"), false);
    write_skill(&fixture.root.join("skills/local"));
    let mut customer = public_import("skills/check", &sha);
    customer.import_file = "imports/lib.yaml".into();
    customer.anonymous_public = false;
    fixture.imports = vec![
        public_import("skills/local", &sha),
        public_import("skills/review", &sha),
        customer,
    ];
    let repo = SourceRepo::new(
        CodeForge::GitHub,
        "warpdotdev".into(),
        "factory-components".into(),
    );
    let (batch, _) = fixture
        .discovery(GITHUB)
        .plan_sources(&[repo], &HashMap::new());
    let [configured, public] = batch.repositories.as_slice() else {
        panic!("{batch:?}")
    };
    assert!(!configured.anonymous_public && configured.reuse_objects_from.is_some());
    assert!(public.anonymous_public && public.reuse_objects_from.is_none());
    assert_eq!(public.expected_sha.as_ref(), Some(&sha));
    batch.validate().unwrap();

    let components = Source::Shared(
        &["skills/local", "skills/review"],
        &[
            (
                "skills/check.yaml",
                "source: acme/tools@develop\ninclude: [review]",
            ),
            (
                "skills/review.yaml",
                "source: acme/unexpected\ninclude: [extra]",
            ),
        ],
    );
    let (_, report) = fixture.resolve(
        GITHUB,
        &[
            ("factory-components", components),
            ("tools", Source::Skills(&[".agents/skills/review"])),
        ],
    );

    assert_eq!(report.warning_count(), 0);
    let [customer, local, review] = report.references.as_slice() else {
        panic!("{report:?}")
    };
    assert_eq!(loaded(customer), [".agents/skills/review"]);
    assert!(local.loaded.is_empty() && review.loaded.is_empty());
}

#[test]
fn public_skills_load_only_the_verified_folder_without_a_definition_checkout() {
    let fixture = Fixture::new(&[]);
    let sha = init_checkout(&fixture.root.join("origin"), false);
    let discovery = SkillReferenceDiscovery {
        root: fixture.root.join("out"),
        workspace_root: fixture.root.clone(),
        factory_forge: None,
        configured_dirs: vec![],
        resolved_dirs: vec![],
        levels: discover(&[], &[], None, vec![public_import("skills/review", &sha)]),
    };
    let (batch, planned) = discovery.plan_sources(&[], &HashMap::new());
    let mut report = fake_checkout(
        &batch,
        &[(
            "factory-components",
            Source::Skills(&["skills/review", "skills/other"]),
        )],
    );
    let (dirs, result, sources) = materialize(
        &discovery,
        &checkouts(planned.clone(), &batch, Some(&report)),
    );
    assert_eq!(dirs, [fixture.generated(0)]);
    let reference = &result.references[0];
    assert_eq!(reference.reference_file, "imports/warp.yaml");
    assert_eq!(
        reference.source.as_ref().unwrap().pinned_sha.as_ref(),
        Some(&sha)
    );
    assert_eq!(loaded(reference), ["skills/review"]);
    assert_eq!(sources[&dirs[0].join("review/SKILL.md")].resolved_sha, sha);
    assert!(!dirs[0].join("other").exists());

    report.outcomes[0].resolved_head = Some(APPLIED_COMMIT.to_owned());
    for outcome in [Some(&report), None] {
        let resolved = checkouts(planned.clone(), &batch, outcome);
        assert!(resolved.values().all(Result::is_err));
    }
}

#[cfg(unix)]
#[test]
fn shared_yaml_cannot_follow_a_symlink_outside_the_checkout() {
    let mut fixture = Fixture::new(&[("outside.yaml", "source: acme/tools\ninclude: [review]")]);
    fixture.imports = vec![imported(
        "imports/lib.yaml",
        "library",
        &[("skills/review", false, "review")],
        &[],
    )];
    let dir = fixture.root.join("out/sources/0-library/skills");
    fs::create_dir_all(&dir).unwrap();
    std::os::unix::fs::symlink(fixture.root.join("outside.yaml"), dir.join("review.yaml")).unwrap();
    let (_, report) = fixture.resolve(GITHUB, &[("library", Source::Skills(&[]))]);
    assert_eq!(report.references.len(), 1);
    assert_eq!(
        unresolved(&report.references[0]),
        [("review", UnresolvedReason::NoMatch)]
    );
}

#[test]
fn shared_targets_share_the_initial_checkout_limit() {
    let mut fixture = Fixture::new(&[]);
    fixture.imports = vec![imported(
        "imports/lib.yaml",
        "library",
        &[("skills/review", false, "review")],
        &[],
    )];
    let mut discovery = fixture.discovery(GITHUB);
    let (batch, planned) = discovery.plan_sources(&[], &HashMap::new());
    let result = fake_checkout(
        &batch,
        &[(
            "library",
            Source::Shared(
                &[],
                &[(
                    "skills/review.yaml",
                    "source: acme/tools\ninclude: [review]",
                )],
            ),
        )],
    );
    let mut resolved = checkouts(planned, &batch, Some(&result));
    resolved.extend((1..MAX_CHECKOUT_REQUESTS).map(|i| {
        (
            (GITHUB, "acme".into(), format!("repo-{i}"), None, false),
            Err(UnresolvedReason::CloneFailed),
        )
    }));
    assert!(discovery.expand_imports(&resolved));
    let (targets, planned) = discovery.plan_sources(&[], &resolved);
    assert!(targets.repositories.is_empty());
    assert_eq!(
        planned[&(GITHUB, "acme".into(), "tools".into(), None, false)],
        Err(UnresolvedReason::CloneFailed)
    );
}

#[cfg(unix)]
#[test]
fn public_skill_cannot_link_to_a_sibling_component() {
    let fixture = Fixture::new(&[]);
    write_skill(&fixture.root.join("skills/other"));
    std::os::unix::fs::symlink("other", fixture.root.join("skills/alias")).unwrap();
    assert!(public_skill_at(&fixture.root, "skills/alias").is_err());
    write_skill(&fixture.root.join("skills/review"));
    std::os::unix::fs::symlink("../other", fixture.root.join("skills/review/link")).unwrap();
    assert!(public_skill_at(&fixture.root, "skills/review").is_err());
}

#[test]
fn imported_skills_load_after_the_factory_level_and_report_their_selectors() {
    let mut fixture = Fixture::new(&[(
        "skills/a.yaml",
        "source: acme/referenced\ninclude: [extra]\n",
    )]);
    write_skill(&fixture.root.join(FACTORY_SKILLS).join("guard"));
    fixture.imports = vec![
        imported(
            "imports/slim.yaml",
            "shared",
            &[
                ("shared/skills/*", true, "*"),
                ("shared/skills/missing", false, "missing"),
                ("shared/skills/missing", false, "skills/missing"),
            ],
            &[("shared/skills/dropped", false)],
        ),
        imported(
            "imports/tools.yaml",
            "tools",
            &[("tools/skills/new", false, "new")],
            &[],
        ),
    ];
    let (skill_dirs, report) = fixture.resolve(
        GITHUB,
        &[
            ("referenced", Source::Skills(&[".agents/skills/extra"])),
            (
                "shared",
                Source::Skills(&[
                    "shared/skills/guard",
                    "shared/skills/extra",
                    "shared/skills/new",
                    "shared/skills/dropped",
                ]),
            ),
            ("tools", Source::Skills(&["tools/skills/new"])),
        ],
    );
    let [referenced, slim, tools] = report.references.as_slice() else {
        panic!("{report:?}");
    };
    assert_eq!(loaded(referenced), [".agents/skills/extra"]);
    // Losing on name to the Factory's own skill or its reference file isn't a warning, while two
    // imports selecting the same name is. Entries are reported as the import or bundle wrote them.
    assert_eq!(
        (slim.reference_file.as_str(), slim.level),
        ("imports/slim.yaml", ReferenceLevel::Factory)
    );
    assert_eq!(loaded(slim), ["shared/skills/new"]);
    // Selectors that resolve to the same path keep their own labels.
    assert_eq!(
        unresolved(slim),
        [
            ("missing", UnresolvedReason::NoMatch),
            ("skills/missing", UnresolvedReason::NoMatch)
        ]
    );
    assert_eq!(unresolved(tools), [("new", UnresolvedReason::Collision)]);
    let source = slim.source.as_ref().unwrap();
    assert_eq!(source.requested_ref.as_deref(), Some("main"));
    assert!(source.resolved_sha.is_some());
    assert_eq!(
        skill_dirs,
        [
            AGENT_SKILLS.into(),
            FACTORY_SKILLS.into(),
            fixture.generated(1)
        ]
    );
}

#[test]
fn imported_skills_check_out_the_applied_commit_not_the_named_ref() {
    let mut fixture = Fixture::new(&[(
        "skills/a.yaml",
        "source: acme/shared@main\ninclude: [extra]\n",
    )]);
    fixture.imports = vec![imported(
        "imports/slim.yaml",
        "shared",
        &[("shared/skills/*", true, "*")],
        &[],
    )];
    let discovery = fixture.discovery(GITHUB);
    let (batch, _) = discovery.plan_sources(&[], &HashMap::new());
    let heads = batch
        .repositories
        .iter()
        .map(|request| request.head.clone())
        .collect::<Vec<_>>();
    assert_eq!(
        heads,
        [
            Some(RepositoryHeadRef::Branch("main".to_owned())),
            Some(RepositoryHeadRef::CommitSha(APPLIED_COMMIT.to_owned())),
        ]
    );
}

#[test]
fn imported_skills_load_without_a_factory_skills_folder() {
    let mut fixture = Fixture::new(&[]);
    fixture.imports = vec![imported(
        "imports/slim.yaml",
        "shared",
        &[("shared/skills/*", true, "*")],
        &[],
    )];
    let (skill_dirs, report) = fixture.resolve(
        GITHUB,
        &[("shared", Source::Skills(&["shared/skills/new"]))],
    );
    let [slim] = report.references.as_slice() else {
        panic!("{report:?}");
    };
    assert_eq!(loaded(slim), ["shared/skills/new"]);
    assert_eq!(
        skill_dirs,
        [
            AGENT_SKILLS.into(),
            FACTORY_SKILLS.into(),
            fixture.generated(1)
        ]
    );
}

#[test]
fn a_failed_pinned_checkout_reports_the_commit_and_each_selector() {
    let mut fixture = Fixture::new(&[]);
    fixture.imports = vec![imported(
        "imports/slim.yaml",
        "shared",
        &[
            ("shared/skills/guard", false, "guard"),
            ("shared/skills/guard", false, "skills/guard"),
        ],
        &[],
    )];
    let (_, report) = fixture.resolve(
        GITHUB,
        &[("shared", Source::Fails(CheckoutFailureKind::Checkout))],
    );
    let [slim] = report.references.as_slice() else {
        panic!("{report:?}");
    };
    let source = slim.source.as_ref().unwrap();
    assert_eq!(
        (
            source.requested_ref.as_deref(),
            source.pinned_sha.as_deref()
        ),
        (Some("main"), Some(APPLIED_COMMIT))
    );
    assert_eq!(
        unresolved(slim),
        [
            ("guard", UnresolvedReason::RefNotFound),
            ("skills/guard", UnresolvedReason::RefNotFound)
        ]
    );
}

#[test]
fn plan_checkouts_computes_sparse_paths_and_falls_back_for_root_or_unprefixed_globs() {
    let fixture = Fixture::new(&[
        (
            "skills/paths.yaml",
            "source: acme/paths\ninclude: [skills/a, skills/b/SKILL.md, shared/skills/*, shared/skills/sub]\n",
        ),
        (
            "skills/names.yaml",
            "source: acme/names\ninclude: [review]\n",
        ),
        (
            "skills/root-glob.yaml",
            "source: acme/root-glob\ninclude: [\"**/SKILL.md\"]\n",
        ),
        (
            "skills/root-path.yaml",
            "source: acme/root-path\ninclude: [./SKILL.md]\n",
        ),
    ]);
    let discovery = fixture.discovery(GITHUB);
    let (batch, _) = plan_checkouts(
        &discovery.levels,
        &fixture.root.join("out"),
        &HashMap::new(),
    );
    let by_repo: HashMap<_, _> = batch
        .repositories
        .iter()
        .map(|request| {
            (
                request.source.repo_name.as_str(),
                request.sparse_paths.clone(),
            )
        })
        .collect();

    assert_eq!(
        by_repo["paths"],
        vec!["shared/skills", "skills/a", "skills/b"]
    );
    assert!(
        !by_repo["names"].is_empty() && by_repo["names"].contains(&".agents/skills".to_owned()),
        "name references should restrict to standard skill provider paths: {:?}",
        by_repo["names"]
    );
    assert!(by_repo["root-glob"].is_empty());
    assert!(by_repo["root-path"].is_empty());
}

#[test]
fn pass2_expanded_reference_rechecks_out_when_sparse_pass1_does_not_cover_new_paths() {
    let mut fixture = Fixture::new(&[]);
    fixture.imports = vec![imported(
        "imports/bundle.yaml",
        "shared",
        &[("bundle/skills/*", true, "*")],
        &[],
    )];
    let mut discovery = fixture.discovery(GITHUB);
    let batches = std::cell::RefCell::new(Vec::new());
    let (resolved, timings) = discovery
        .checkout_sources(&[], |batch| {
            batches.borrow_mut().push(batch.clone());
            let mut outcomes = Vec::new();
            for (index, request) in batch.repositories.iter().enumerate() {
                let dir = batch.working_dir.join(&request.checkout_name);
                if batch.working_dir.ends_with("sources") {
                    let skills_dir = dir.join("bundle/skills");
                    fs::create_dir_all(&skills_dir).unwrap();
                    fs::write(
                        skills_dir.join("extra.yaml"),
                        format!(
                            "source: acme/shared@{APPLIED_COMMIT}\ninclude: [other/skills/helper]\n"
                        ),
                    )
                    .unwrap();
                } else {
                    write_skill(&dir.join("other/skills/helper"));
                }
                outcomes.push(CheckoutOutcome {
                    request_index: index,
                    failure: None,
                    diagnostics: String::new(),
                    duration_ms: 1,
                    resolved_head: Some(APPLIED_COMMIT.to_owned()),
                });
            }
            std::future::ready(Some(CheckoutReport {
                requests: batch.repositories,
                outcomes,
                identity_diagnostics: None,
            }))
        })
        .now_or_never()
        .unwrap();

    let batches = batches.into_inner();
    assert_eq!(batches.len(), 2);
    assert_eq!(
        batches[0].repositories[0].sparse_paths,
        vec!["bundle/skills"]
    );
    assert_eq!(
        batches[1].repositories[0].sparse_paths,
        vec!["bundle/skills", "other/skills/helper"]
    );
    assert_eq!(timings.sources_repos, 1);
    assert_eq!(timings.sources_sparse, 1);
    assert_eq!(timings.targets_repos, 1);
    assert_eq!(timings.targets_sparse, 1);

    let (_, report, _) = materialize(&discovery, &resolved);
    let extra = report
        .references
        .iter()
        .find(|file| file.reference_file.ends_with("bundle/skills/extra.yaml"))
        .unwrap();
    assert_eq!(loaded(extra), ["other/skills/helper"]);
}
