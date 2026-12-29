use warp_graphql::queries::execution_config::{
    ExecutionRepositoryRef, FactoryBranchExecutionConfig, SessionSharingAccessLevel,
    SessionSharingSubjectType,
};

use super::*;
use crate::workspaces::user_workspaces::TeamScope;

#[test]
fn antigravity_execution_uses_the_server_harness() {
    let value: AgentHarness = serde_json::from_str(r#""ANTIGRAVITY""#).unwrap();
    assert_eq!(harness(&value).unwrap(), Harness::Antigravity);
}

#[test]
fn execution_scope_uses_configuration_team_uid() {
    let team_id = ServerId::from(7);
    assert_eq!(
        team_scope(Some(&cynic::Id::new(team_id.to_string())))
            .unwrap()
            .team_uid(),
        Some(team_id)
    );
    assert_eq!(team_scope(None).unwrap().team_uid(), None);
    assert!(team_scope(Some(&cynic::Id::new("invalid-uid"))).is_err());
}

#[test]
fn execution_mcp_config_preserves_literal_environment_and_headers() {
    let json = r#"{"literal":{"url":"https://example.com/mcp","headers":{"Authorization":"Bearer literal-value"},"env":{"TOKEN":"literal-value"}}}"#;
    let specs = mcp_specs(json).unwrap();
    assert_eq!(specs.len(), 1);
    let MCPSpec::Json(spec) = &specs[0] else {
        panic!("expected inline MCP config");
    };
    let map: Map<String, Value> = serde_json::from_str(spec).unwrap();
    assert_eq!(map["literal"]["env"]["TOKEN"], "literal-value");
    assert_eq!(
        map["literal"]["headers"]["Authorization"],
        "Bearer literal-value"
    );
    assert!(mcp_specs("[]").is_err());
    assert!(mcp_specs(r#"{"invalid":{"url":4}}"#).is_err());
}

#[test]
fn execution_repositories_keep_individual_origin_policy_and_refs() {
    let resolved = repositories(vec![
        ExecutionRepository {
            expected_sha: None,

            forge: CodeForge::GitHub,
            owner: "owner".into(),
            name: "first".into(),
            ref_: None,
            clone_from: None,
            preserve_origin: true,
        },
        ExecutionRepository {
            expected_sha: Some("0123456789abcdef0123456789abcdef01234567".into()),

            forge: CodeForge::GitLab,
            owner: "owner".into(),
            name: "second".into(),
            ref_: Some(ExecutionRepositoryRef {
                type_: ExecutionRepositoryRefType::CommitSha,
                value: "abcdef".into(),
            }),
            clone_from: Some(ConfigSourceRepo {
                code_forge: CodeForge::GitLab,
                owner: "source".into(),
                repo: "second".into(),
            }),
            preserve_origin: false,
        },
    ])
    .unwrap();
    assert!(resolved[0].preserve_origin);
    assert!(!resolved[1].preserve_origin);
    assert!(matches!(
        &resolved[1].checkout,
        Some(RepositoryHeadRef::CommitSha(sha)) if sha == "abcdef"
    ));
    assert_eq!(resolved[1].clone_from.as_ref().unwrap().owner, "source");
    assert_eq!(
        resolved[1].expected_sha.as_deref(),
        Some("0123456789abcdef0123456789abcdef01234567")
    );
}

#[test]
fn execution_repositories_reject_unknown_forges() {
    assert!(
        repositories(vec![ExecutionRepository {
            forge: CodeForge::Unknown,
            owner: "owner".into(),
            name: "repo".into(),
            ref_: None,
            clone_from: None,
            expected_sha: None,
            preserve_origin: true,
        }])
        .is_err()
    );
}

#[test]
fn execution_acls_reject_missing_email_and_unknown_access() {
    assert!(
        sharing_acls(vec![SessionSharingAclSpec {
            subject_type: SessionSharingSubjectType::UserEmail,
            email: None,
            access: SessionSharingAccessLevel::Edit,
        }])
        .is_err()
    );
    assert!(
        sharing_acls(vec![SessionSharingAclSpec {
            subject_type: SessionSharingSubjectType::Public,
            email: None,
            access: SessionSharingAccessLevel::Unknown,
        }])
        .is_err()
    );
}

#[test]
fn execution_factory_skill_directories_are_relative_and_unambiguous() {
    assert_eq!(
        factory_skill_dirs(vec![".agents/skills".into(), "repo/skills".into()]).unwrap(),
        vec![
            PathBuf::from(".agents/skills"),
            PathBuf::from("repo/skills")
        ]
    );
    assert!(factory_skill_dirs(vec!["/absolute/skills".into()]).is_err());
    assert!(factory_skill_dirs(vec!["one,two".into()]).is_err());
    assert!(factory_skill_dirs(vec!["../other/skills".into()]).is_err());
    assert!(factory_skill_dirs(vec!["~/skills".into()]).is_err());
}

#[test]
fn a_repository_hook_path_stays_inside_its_repository() {
    for valid in [".", ".cursor", "tools/hooks", "./hooks"] {
        assert!(hook_repository_path(valid).is_ok(), "{valid}");
    }
    for invalid in ["", " .cursor", "../hooks", "hooks/../../x", "/etc/hooks"] {
        assert!(hook_repository_path(invalid).is_err(), "{invalid:?}");
    }
}

#[test]
fn a_worker_hook_path_is_absolute() {
    let absolute_path = std::env::current_dir()
        .unwrap()
        .join("acme")
        .join("hooks")
        .to_string_lossy()
        .into_owned();
    assert!(hook_worker_path(&absolute_path).is_ok());
    for invalid in ["", "etc/hooks", "./hooks", " /etc/hooks"] {
        assert!(hook_worker_path(invalid).is_err(), "{invalid:?}");
    }
}

#[test]
fn execution_factory_definition_sha_accepts_only_full_commit_ids() {
    let branch = |sha: &str| {
        Some(FactoryBranchExecutionConfig {
            source_sha: sha.into(),
        })
    };
    let sha = "0123456789abcdef0123456789abcdef01234567";
    assert_eq!(factory_definition_sha(None).unwrap(), None);
    assert_eq!(
        factory_definition_sha(branch(sha)).unwrap().as_deref(),
        Some(sha)
    );
    assert!(factory_definition_sha(branch(&sha[..12])).is_err());
    assert!(factory_definition_sha(branch(&sha.to_uppercase())).is_err());
    assert!(factory_definition_sha(branch(&format!("{}; rm", &sha[..36]))).is_err());
}

#[test]
fn public_skill_references_require_one_exact_folder() {
    let reference = |kind, path: &str| FactoryImportedSkillReference {
        import_file: "imports/warp.yaml".into(),
        anonymous_public: Some(true),
        forge: CodeForge::GitHub,
        owner: "warpdotdev".into(),
        repo: "factory-components".into(),
        commit_sha: "0123456789abcdef0123456789abcdef01234567".into(),
        requested_ref: None,
        include: vec![FactorySkillSelector {
            kind,
            value: path.into(),
            label: "qa".into(),
        }],
        exclude: vec![],
    };
    let path = FactorySkillSelectorKind::Path;
    let parse = |reference| imported_skill_references(Some(vec![reference])).remove(0);
    let valid = parse(reference(path, "skills/qa@2"));
    assert!(valid.anonymous_public);
    assert!(valid.reference.is_ok());
    assert!(
        parse(reference(FactorySkillSelectorKind::PathGlob, "skills/qa"))
            .reference
            .is_err()
    );
    for value in [
        "skills/*",
        "skills/",
        "skills/../qa",
        "skills/qa/SKILL.md",
        "skills/a\\b",
        "other/qa",
    ] {
        assert!(parse(reference(path, value)).reference.is_err(), "{value}");
    }
    let mut multiple = reference(path, "skills/qa");
    multiple.include.push(multiple.include[0].clone());
    assert!(parse(multiple).reference.is_err());
    let mut excluded = reference(path, "skills/qa");
    excluded.exclude.clone_from(&excluded.include);
    assert!(parse(excluded).reference.is_err());
}

#[test]
fn imported_skill_references_convert_and_keep_unusable_ones_as_errors() {
    let selector = |kind, value: &str, label: &str| FactorySkillSelector {
        kind,
        value: value.to_owned(),
        label: label.to_owned(),
    };
    let reference = |forge, commit_sha: &str| FactoryImportedSkillReference {
        import_file: "imports/slim.yaml".to_owned(),
        anonymous_public: None,
        forge,
        owner: "acme".to_owned(),
        repo: "shared".to_owned(),
        commit_sha: commit_sha.to_owned(),
        requested_ref: None,
        include: vec![selector(
            FactorySkillSelectorKind::PathGlob,
            "shared[[]1]/skills/qa-*",
            "qa-*",
        )],
        exclude: vec![selector(
            FactorySkillSelectorKind::Path,
            "shared[1]/skills/old",
            "old",
        )],
    };
    let commit = "0123456789abcdef0123456789abcdef01234567";
    let [loaded] = imported_skill_references(Some(vec![reference(CodeForge::GitHub, commit)]))
        .try_into()
        .unwrap();
    let file = loaded.reference.unwrap();
    assert!(!loaded.anonymous_public);
    assert_eq!(file.source.reference, SkillSourceRef::sha(commit));
    assert_eq!(
        file.include,
        [SkillReferenceEntry::PathGlob(
            "shared[[]1]/skills/qa-*".to_owned()
        )]
    );
    assert_eq!(
        file.exclude,
        [SkillReferenceEntry::Path("shared[1]/skills/old".to_owned())]
    );
    assert_eq!(loaded.labels, ["qa-*"]);
    assert!(imported_skill_references(None).is_empty());

    // An unusable reference is kept so the run reports it under its import file.
    for (forge, commit_sha) in [(CodeForge::Unknown, commit), (CodeForge::GitHub, "main")] {
        let [invalid] = imported_skill_references(Some(vec![reference(forge, commit_sha)]))
            .try_into()
            .unwrap();
        assert_eq!(invalid.import_file, "imports/slim.yaml");
        assert!(invalid.reference.is_err());
    }
}
