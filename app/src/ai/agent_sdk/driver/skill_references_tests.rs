use std::fs;
use std::path::{Path, PathBuf};

use cloud_object_models::CodeForge;
use serde_json::json;
use tempfile::TempDir;
use warp_cli::agent::{RepositoryForge, RepositoryHeadRef};
use warp_graphql::queries::execution_config::{
    CodeForge as ConfigForge, FactoryImportedSkillReference, FactorySkillSelector,
    FactorySkillSelectorKind,
};
use warpui::App;

use super::super::AgentDriverOptions;
use super::super::environment_checkout_protocol::{CheckoutFailureKind, CheckoutOutcome};
use super::*;
use crate::ai::agent_sdk::execution_config::imported_skill_references;
use crate::workspace::view::tests::initialize_app;

const AGENT_SKILLS: &str = "agents/triage/skills";
const FACTORY_SKILLS: &str = "skills";
const GITHUB: Option<RepositoryForge> = Some(RepositoryForge::GitHub);

/// What the fake checkout helper does for a source repository, keyed by repository name.
enum Source {
    /// Succeeds with a skill in each folder, named after the folder; a trailing `!` writes an
    /// invalid `SKILL.md` instead.
    Skills(&'static [&'static str]),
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
            levels: discover(&resolved_dirs, &resolved_dirs, forge, self.imports.clone()),
            configured_dirs,
            resolved_dirs,
        }
    }

    /// Resolves the reference files, standing in for the checkout helper with `sources`. A source
    /// without an entry produces no outcome; successful checkouts are git repositories whose HEAD
    /// the helper doesn't report.
    fn resolve(
        &self,
        forge: Option<RepositoryForge>,
        sources: &[(&str, Source)],
    ) -> (Vec<PathBuf>, SkillSourcesReport) {
        let discovery = self.discovery(forge);
        let (batch, planned) = plan_checkouts(&discovery.levels, &discovery.root.join("sources"));
        let outcomes = batch
            .repositories
            .iter()
            .enumerate()
            .filter_map(|(index, request)| {
                let (_, source) = sources
                    .iter()
                    .find(|(name, _)| *name == request.source.repo_name)?;
                let failure = match source {
                    Source::Skills(folders) | Source::Unreported(folders, _) => {
                        let checkout = batch.working_dir.join(&request.checkout_name);
                        for folder in *folders {
                            write_skill(&checkout.join(folder));
                        }
                        let repository = git2::Repository::init(&checkout).unwrap();
                        let signature =
                            git2::Signature::now("Fixture", "fixture@example.com").unwrap();
                        let tree = repository.index().unwrap().write_tree().unwrap();
                        let tree = repository.find_tree(tree).unwrap();
                        let commit = repository
                            .commit(Some("HEAD"), &signature, &signature, "init", &tree, &[])
                            .unwrap();
                        if let Source::Unreported(_, detached) = source {
                            if *detached {
                                repository.set_head_detached(commit).unwrap();
                            }
                            return None;
                        }
                        None
                    }
                    Source::Fails(kind) => Some(*kind),
                };
                Some(CheckoutOutcome {
                    request_index: index,
                    failure,
                    diagnostics: String::new(),
                    duration_ms: 0,
                    resolved_head: None,
                })
            });
        let report = CheckoutReport {
            requests: Vec::new(),
            outcomes: outcomes.collect(),
            identity_diagnostics: None,
        };
        materialize(&discovery, &checkouts(planned, &batch, Some(&report)))
    }

    fn generated(&self, index: usize) -> PathBuf {
        self.root.join("out/skills").join(index.to_string())
    }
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
        let (batch, _) = plan_checkouts(&discovery.levels, &fixture.root.join("sources"));

        let [request] = batch.repositories.as_slice() else {
            panic!("expected one skill source checkout: {batch:?}");
        };
        assert_eq!(request.source.code_forge, RepositoryForge::GitLab);
        assert_eq!(request.source.repo_owner, "acme");
        assert_eq!(request.source.repo_name, "shared");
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

    let (batch, _) = discovery.plan_sources(&workspace);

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
        levels: discover(&resolved_dirs, &resolved_dirs, GITHUB, Vec::new()),
        configured_dirs,
        resolved_dirs,
    };
    let checkout = fixture.root.join("source");
    write_skill(&checkout.join(".agents/skills/shared"));
    let source = &discovery.levels[0].files[0].parsed.as_ref().unwrap().source;
    let checkouts = HashMap::from([(
        identity(source, CheckoutAuth::Configured),
        Ok((checkout, None)),
    )]);
    let (skill_dirs, report) = materialize(&discovery, &checkouts);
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
                    hosted: None,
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
    let (batch, planned) = plan_checkouts(&discovery.levels, &discovery.root.join("sources"));
    assert_eq!(batch.repositories.len(), MAX_CHECKOUT_REQUESTS);
    assert!(batch.validate().is_ok());
    let last = (
        GITHUB,
        "acme".to_owned(),
        format!("repo-{MAX_CHECKOUT_REQUESTS}"),
        None,
        CheckoutAuth::Configured,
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
    let (batch, planned) = plan_checkouts(&discovery.levels, &discovery.root.join("sources"));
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
        CheckoutAuth::Configured,
    );
    assert_eq!(planned[&nested], Err(UnresolvedReason::CloneFailed));
}

const APPLIED_COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

const HOSTED_REF: &str = "warp/shared@^1.0";
const HOSTED_YAML: &str = "source: {warp: 'warp/shared@^1.0'}\n";

fn hosted_descriptor(
    reference_file: &str,
    worker: Option<&str>,
    path: &str,
) -> FactoryImportedSkillReference {
    FactoryImportedSkillReference {
        import_file: reference_file.to_owned(),
        reference_file: Some(reference_file.to_owned()),
        worker: worker.map(str::to_owned),
        requested_ref: Some(HOSTED_REF.to_owned()),
        forge: ConfigForge::GitHub,
        owner: HOSTED_SKILLS_OWNER.to_owned(),
        repo: HOSTED_SKILLS_REPO.to_owned(),
        commit_sha: APPLIED_COMMIT.to_owned(),
        include: vec![FactorySkillSelector {
            kind: FactorySkillSelectorKind::Path,
            value: path.to_owned(),
            label: path.to_owned(),
        }],
        exclude: Vec::new(),
        anonymous_public: Some(true),
        catalog_ref: Some("warp/shared@1.2.0".to_owned()),
        catalog_version: Some("1.2.0".to_owned()),
    }
}

#[test]
fn hosted_skill_requires_the_applied_path_scope_worker_and_exact_authored_ref() {
    let path = "workers/triage/skills/shared.yaml";
    let fixture = Fixture::new(&[(path, HOSTED_YAML), ("skills/root.yaml", HOSTED_YAML)]);
    let dirs = [
        fixture.root.join("workers/triage/skills"),
        fixture.root.join("skills"),
    ];
    let expected = hosted_descriptor(path, Some("triage"), "skills/shared");
    let levels = |descriptors| {
        discover(
            &dirs,
            &dirs,
            GITHUB,
            imported_skill_references(Some(descriptors)),
        )
    };
    assert!(levels(vec![expected.clone()])[0].files[0].parsed.is_ok());
    let mut wrong_scope = expected.clone();
    wrong_scope.worker = None;
    let mut wrong_worker = expected.clone();
    wrong_worker.worker = Some("foreman".into());
    let mut stale = expected.clone();
    stale.requested_ref = Some("warp/shared@1".into());
    let mut wrong_path = expected.clone();
    wrong_path.reference_file = Some("agents/triage/skills/shared.yaml".into());
    let mut unsafe_package = expected.clone();
    unsafe_package.include[0].value = "skills/../shared".into();
    let mut glob = expected.clone();
    glob.include[0].kind = FactorySkillSelectorKind::PathGlob;
    let mut extra_package = expected.clone();
    extra_package.include.push(expected.include[0].clone());
    let mut configured_auth = expected.clone();
    configured_auth.anonymous_public = Some(false);
    let mut legacy_projection = expected.clone();
    legacy_projection.reference_file = None;
    legacy_projection.worker = None;
    legacy_projection.anonymous_public = None;
    legacy_projection.catalog_ref = None;
    legacy_projection.catalog_version = None;
    for descriptors in [
        vec![],
        vec![wrong_scope],
        vec![wrong_worker],
        vec![stale],
        vec![wrong_path],
        vec![unsafe_package],
        vec![glob],
        vec![extra_package],
        vec![configured_auth],
        vec![legacy_projection],
        vec![expected.clone(), expected],
    ] {
        let levels = levels(descriptors);
        let reason = levels[0].files[0].parsed.as_ref().unwrap_err().reason;
        assert_eq!(reason, UnresolvedReason::CatalogNotApplied);
        let (batch, _) = plan_checkouts(&levels, &fixture.root.join("sources"));
        assert!(batch.repositories.is_empty());
    }
}

#[test]
fn hosted_skill_checkouts_deduplicate_only_within_the_anonymous_mode() {
    let customer_yaml =
        format!("source: warpdotdev/factory-components@{APPLIED_COMMIT}\ninclude: [shared]\n");
    let mut fixture = Fixture::new(&[
        ("agents/triage/skills/hosted.yaml", HOSTED_YAML),
        ("skills/hosted.yaml", HOSTED_YAML),
        ("skills/customer.yaml", &customer_yaml),
    ]);
    fixture.imports = imported_skill_references(Some(vec![
        hosted_descriptor(
            "agents/triage/skills/hosted.yaml",
            Some("triage"),
            "worker/shared",
        ),
        hosted_descriptor("skills/hosted.yaml", None, "factory/shared"),
    ]));
    let discovery = fixture.discovery(GITHUB);
    let workspace = [SourceRepo::new(
        CodeForge::GitHub,
        HOSTED_SKILLS_OWNER.into(),
        HOSTED_SKILLS_REPO.into(),
    )];
    let (batch, _) = discovery.plan_sources(&workspace);
    let [hosted, customer] = batch.repositories.as_slice() else {
        panic!("expected one checkout per auth mode: {batch:?}");
    };
    assert_eq!(hosted.auth, CheckoutAuth::AnonymousPublic);
    assert_eq!(hosted.head, customer.head);
    assert_eq!(hosted.expected_sha.as_deref(), Some(APPLIED_COMMIT));
    assert_eq!(hosted.reuse_objects_from, None);
    assert_eq!(customer.auth, CheckoutAuth::Configured);
    assert_eq!(
        customer.reuse_objects_from,
        Some(fixture.root.join(HOSTED_SKILLS_REPO))
    );
    assert!(batch.validate().is_ok());
}

#[test]
fn hosted_skill_uses_exact_package_and_preserves_worker_precedence_and_provenance() {
    let mut fixture = Fixture::new(&[
        ("agents/triage/skills/hosted.yaml", HOSTED_YAML),
        ("skills/a-hosted.yaml", HOSTED_YAML),
        ("skills/b-missing.yaml", HOSTED_YAML),
    ]);
    fixture.imports = imported_skill_references(Some(vec![
        hosted_descriptor(
            "agents/triage/skills/hosted.yaml",
            Some("triage"),
            "worker/shared",
        ),
        hosted_descriptor("skills/a-hosted.yaml", None, "factory/shared"),
        hosted_descriptor("skills/b-missing.yaml", None, "missing/shared"),
    ]));
    let discovery = fixture.discovery(GITHUB);
    let checkout = fixture.root.join("checkout");
    write_skill(&checkout.join("worker/shared"));
    write_skill(&checkout.join("factory/shared"));
    write_skill(&fixture.root.join("skills/shared"));
    let source = &discovery.levels[0].files[0].parsed.as_ref().unwrap().source;
    let checkouts = HashMap::from([(
        identity(source, CheckoutAuth::AnonymousPublic),
        Ok((checkout, Some(APPLIED_COMMIT.to_owned()))),
    )]);
    let (dirs, report) = materialize(&discovery, &checkouts);
    assert_eq!(
        dirs,
        [
            PathBuf::from(AGENT_SKILLS),
            fixture.generated(0),
            FACTORY_SKILLS.into()
        ]
    );
    let [worker, factory, missing] = report.references.as_slice() else {
        panic!("unexpected report: {report:?}");
    };
    assert_eq!(loaded(worker), ["worker/shared"]);
    assert!(loaded(factory).is_empty());
    assert_eq!(
        unresolved(missing),
        [(HOSTED_REF, UnresolvedReason::NoMatch)]
    );
    let timeline = report.timeline_payload();
    let source = &timeline["references"][0]["source"];
    assert_eq!(source["requested_ref"], HOSTED_REF);
    assert_eq!(source["catalog_ref"], "warp/shared@1.2.0");
    assert_eq!(source["catalog_version"], "1.2.0");
    assert_eq!(source["expected_sha"], APPLIED_COMMIT);
    assert_eq!(source["resolved_sha"], APPLIED_COMMIT);
    assert_eq!(source["catalog_path"], "worker/shared");

    write_skill(&fixture.root.join(AGENT_SKILLS).join("shared"));
    let (dirs, report) = materialize(&discovery, &checkouts);
    assert_eq!(dirs, [PathBuf::from(AGENT_SKILLS), FACTORY_SKILLS.into()]);
    assert!(loaded(&report.references[0]).is_empty());
}

#[test]
fn hosted_skill_requires_a_success_report_and_the_exact_detached_head() {
    let fixture = Fixture::new(&[("skills/hosted.yaml", HOSTED_YAML)]);
    let (checkout, oid) = {
        let checkout = fixture.root.join("checkout");
        let repo = git2::Repository::init(&checkout).unwrap();
        let signature = git2::Signature::now("Fixture", "fixture@example.com").unwrap();
        let tree = repo
            .find_tree(repo.index().unwrap().write_tree().unwrap())
            .unwrap();
        let oid = repo
            .commit(Some("HEAD"), &signature, &signature, "init", &tree, &[])
            .unwrap();
        (checkout, oid)
    };
    let mut descriptor = hosted_descriptor("skills/hosted.yaml", None, "skills/shared");
    descriptor.commit_sha = oid.to_string();
    let dirs = [fixture.root.join("skills")];
    let levels = discover(
        &dirs,
        &dirs,
        GITHUB,
        imported_skill_references(Some(vec![descriptor])),
    );
    let source = &levels[0].files[0].parsed.as_ref().unwrap().source;
    let key = identity(source, CheckoutAuth::AnonymousPublic);
    let (batch, planned) = plan_checkouts(&levels, &fixture.root.join("sources"));
    let target = batch.working_dir.join(&batch.repositories[0].checkout_name);
    fs::create_dir_all(&batch.working_dir).unwrap();
    fs::rename(checkout, &target).unwrap();
    let mut report = CheckoutReport {
        requests: batch.repositories.clone(),
        outcomes: vec![CheckoutOutcome {
            request_index: 0,
            failure: None,
            diagnostics: String::new(),
            duration_ms: 0,
            resolved_head: Some(oid.to_string()),
        }],
        identity_diagnostics: None,
    };
    assert_eq!(
        checkouts(planned.clone(), &batch, None)[&key],
        Err(UnresolvedReason::CloneFailed)
    );
    assert_eq!(
        checkouts(planned.clone(), &batch, Some(&report))[&key],
        Err(UnresolvedReason::VerifyHeadFailed)
    );
    git2::Repository::open(&target)
        .unwrap()
        .set_head_detached(oid)
        .unwrap();
    assert_eq!(
        checkouts(planned.clone(), &batch, Some(&report))[&key],
        Ok((target, Some(oid.to_string())))
    );
    report.outcomes[0].resolved_head = Some(APPLIED_COMMIT.to_owned());
    assert_eq!(
        checkouts(planned, &batch, Some(&report))[&key],
        Err(UnresolvedReason::VerifyHeadFailed)
    );
}

/// An import's references as the server sends them; each entry is `(value, glob, label)`.
fn imported(
    import_file: &str,
    repo: &str,
    include: &[(&str, bool, &str)],
    exclude: &[(&str, bool)],
) -> ImportedSkillReference {
    ImportedSkillReference {
        import_file: import_file.to_owned(),
        reference: Ok(GitSkillReference {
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
        worker: None,
        reference_file: None,
        anonymous_public: false,
        catalog_ref: None,
        catalog_version: None,
    }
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
    let (batch, _) = plan_checkouts(&discovery.levels, &discovery.root.join("sources"));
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
