use warp_graphql::queries::execution_config::{
    ExecutionRepositoryRef, FactoryBranchExecutionConfig, SessionSharingAccessLevel,
    SessionSharingSubjectType,
};

use super::*;
use crate::workspaces::user_workspaces::TeamScope;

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
fn execution_repository_requires_an_instance_for_self_managed_gitlab() {
    let mut source = ConfigSourceRepo {
        code_forge: CodeForge::GitLab,
        git_host: Some("gitlab.example.net".into()),
        code_forge_instance_uid: None,
        owner: "group/subgroup".into(),
        repo: "repo".into(),
    };
    assert!(source_repo(source.clone()).is_err());

    source.code_forge_instance_uid = Some(cynic::Id::new("gitlab-instance"));
    assert_eq!(
        source_repo(source).unwrap().https_clone_url(),
        "https://gitlab.example.net/group/subgroup/repo.git"
    );
}

#[test]
fn execution_repository_and_fork_keep_their_own_github_hosts() {
    let resolved = repositories(vec![ExecutionRepository {
        git_host: Some("github.company.com".into()),
        code_forge_instance_uid: Some(cynic::Id::new("enterprise")),
        forge: CodeForge::GitHub,
        owner: "owner".into(),
        name: "repo".into(),
        ref_: None,
        clone_from: Some(ConfigSourceRepo {
            code_forge: CodeForge::GitHub,
            git_host: Some("github.other.com".into()),
            code_forge_instance_uid: Some(cynic::Id::new("other")),
            owner: "fork".into(),
            repo: "repo".into(),
        }),
        preserve_origin: true,
        expected_sha: None,
    }])
    .unwrap();
    assert_eq!(
        resolved[0].source.https_clone_url(),
        "https://github.company.com/owner/repo.git"
    );
    assert_eq!(
        resolved[0].clone_from.as_ref().unwrap().https_clone_url(),
        "https://github.other.com/fork/repo.git"
    );
}

#[test]
fn execution_repository_rejects_an_unresolved_or_malformed_instance_host() {
    assert!(
        source_repo(ConfigSourceRepo {
            code_forge: CodeForge::GitHub,
            git_host: None,
            code_forge_instance_uid: Some(cynic::Id::new("enterprise")),
            owner: "owner".into(),
            repo: "repo".into(),
        })
        .is_err()
    );
    for host in [
        "github.company.com@github.com",
        "github.company.com/path",
        "github.company.com?query",
        "github.company.com#fragment",
        "github.company.com\n",
        "https://github.company.com",
    ] {
        assert!(
            source_repo(ConfigSourceRepo {
                code_forge: CodeForge::GitHub,
                git_host: Some(host.into()),
                code_forge_instance_uid: Some(cynic::Id::new("enterprise")),
                owner: "owner".into(),
                repo: "repo".into(),
            })
            .is_err(),
            "accepted {host:?}"
        );
    }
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
            git_host: None,
            code_forge_instance_uid: None,
            expected_sha: None,

            forge: CodeForge::GitHub,
            owner: "owner".into(),
            name: "first".into(),
            ref_: None,
            clone_from: None,
            preserve_origin: true,
        },
        ExecutionRepository {
            git_host: None,
            code_forge_instance_uid: None,
            expected_sha: Some("0123456789abcdef0123456789abcdef01234567".into()),

            forge: CodeForge::GitLab,
            owner: "owner".into(),
            name: "second".into(),
            ref_: Some(ExecutionRepositoryRef {
                type_: ExecutionRepositoryRefType::CommitSha,
                value: "abcdef".into(),
            }),
            clone_from: Some(ConfigSourceRepo {
                git_host: None,
                code_forge_instance_uid: None,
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
            git_host: None,
            code_forge_instance_uid: None,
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
