use super::{ExecutionBootstrap, ExecutionBootstrapVariables};
use crate::api::queries::task_attachments::TaskInput;
use crate::api::queries::task_secrets::TaskSecretsInput;
use crate::request_context::{ClientContext, OsContext, RequestContext};

#[test]
fn bootstrap_fetches_all_task_data_in_one_operation() {
    for supports_deferred_repositories in [false, true] {
        let supports_assignment_commands = !supports_deferred_repositories;
        for supports_session_lifecycle_events in [false, true] {
            let supports_factory_skill_references = supports_session_lifecycle_events;
            let operation = ExecutionBootstrap::build_with_capabilities(
                ExecutionBootstrapVariables {
                    execution_id: "execution".into(),
                    supports_assignment_commands,
                    supports_deferred_repositories,
                    supports_session_agent_messages: supports_deferred_repositories,
                    supports_session_lifecycle_events,
                    supports_runtime_skill_references: supports_factory_skill_references,
                    secrets_input: TaskSecretsInput {
                        include_gateway: Some(true),
                        task_id: "task".into(),
                        workload_token: "token".to_owned(),
                    },
                    task_input: TaskInput {
                        task_id: "task".into(),
                    },
                    request_context: RequestContext {
                        client_context: ClientContext { version: None },
                        os_context: OsContext {
                            category: None,
                            linux_kernel_version: None,
                            name: None,
                            version: None,
                        },
                    },
                },
                supports_factory_skill_references,
            )
            .unwrap();
            let query = operation.query;
            assert_eq!(query.matches("executionConfig(").count(), 1);
            assert!(query.contains("supportsDeferredRepositories: $supportsDeferredRepositories"));
            assert!(query.contains("supportsAssignmentCommands: $supportsAssignmentCommands"));
            assert_eq!(
                query
                    .lines()
                    .any(|line| line.trim() == "assignmentCommands"),
                supports_assignment_commands
            );
            assert!(
                query.contains("supportsSessionLifecycleEvents: $supportsSessionLifecycleEvents")
                    && query.contains(
                        "supportsRuntimeSkillReferences: $supportsRuntimeSkillReferences"
                    )
            );
            assert_eq!(query.matches("taskSecrets(").count(), 1);
            assert!(query.contains("gateway {"));
            assert_eq!(query.matches("task(").count(), 1);
            for field in [
                "mcpServersJson",
                "teamId",
                "factorySkillDirs",
                "factoryBranch",
                "sourceSha",
                "preserveOrigin",
                "cloneFrom",
                "sessionSharingAcls",
                "snapshotDisabled",
                "awsSessionToken",
                "downloadUrl",
                "mimeType",
            ] {
                assert!(query.contains(field), "missing {field}");
            }
            assert_eq!(
                query.contains("expectedSha"),
                supports_deferred_repositories
            );
            assert_eq!(
                query.contains("deferredRepositories"),
                supports_deferred_repositories
            );
            assert!(query.contains("supportsAgentHooks: true"));
            assert!(query.contains("supportsDeferredAgentHooks: $supportsDeferredRepositories"));
            assert_eq!(
                query
                    .lines()
                    .any(|line| line.trim() == "sessionAgentMessages"),
                supports_deferred_repositories
            );
            assert_eq!(
                query
                    .lines()
                    .any(|line| line.trim() == "sessionLifecycleEvents"),
                supports_session_lifecycle_events
            );
            // Servers released before this field reject a query that selects it.
            for field in ["factorySkillReferences", "commitSha", "requestedRef"] {
                assert_eq!(
                    query.contains(field),
                    supports_factory_skill_references,
                    "{field}"
                );
            }
            for field in ["agentHookSources", "onAsk", "strict", "allowDeferred"] {
                assert!(query.contains(field), "missing {field}");
            }
            assert!(!query.contains("@skip"));
            let variables = serde_json::to_value(&operation.variables).unwrap();
            assert_eq!(variables["executionId"], "execution");
            assert_eq!(
                variables["supportsAssignmentCommands"],
                supports_assignment_commands
            );
            assert_eq!(
                variables["supportsDeferredRepositories"],
                supports_deferred_repositories
            );
            assert_eq!(
                variables["supportsSessionLifecycleEvents"],
                supports_session_lifecycle_events
            );
            assert_eq!(variables["secretsInput"]["taskId"], "task");
            assert_eq!(variables["secretsInput"]["includeGateway"], true);
            assert_eq!(variables["secretsInput"]["workloadToken"], "token");
            assert_eq!(variables["taskInput"]["taskId"], "task");
            assert!(!query.contains("executionConfig(input:"));
        }
    }
}

#[test]
fn assignment_commands_are_optional_for_older_servers() {
    let config: super::ExecutionConfiguration =
        serde_json::from_value(configuration_json()).unwrap();
    assert_eq!(config.assignment_commands, None);
}

#[test]
fn factory_skill_references_decode_and_are_optional_for_older_servers() {
    let config: super::ExecutionConfiguration =
        serde_json::from_value(configuration_json()).unwrap();
    assert!(config.factory_skill_references.is_none());

    let mut json = configuration_json();
    json["factorySkillReferences"] = serde_json::json!([{
        "importFile": "imports/slim.yaml",
        "forge": "GITHUB",
        "owner": "acme",
        "repo": "shared",
        "commitSha": "0123456789abcdef0123456789abcdef01234567",
        "requestedRef": null,
        "include": [{"kind": "PATH_GLOB", "value": "components/skills/*", "label": "*"}],
        "exclude": [],
    }]);
    let config: super::ExecutionConfiguration = serde_json::from_value(json).unwrap();
    let [reference] = config.factory_skill_references.unwrap().try_into().unwrap();
    assert_eq!(reference.import_file, "imports/slim.yaml");
    assert_eq!(reference.forge, super::CodeForge::GitHub);
    assert_eq!(
        reference.include[0].kind,
        super::FactorySkillSelectorKind::PathGlob
    );
}

#[test]
fn assignment_commands_decode_in_declared_order() {
    let mut json = configuration_json();
    json["assignmentCommands"] = serde_json::json!(["configure-worker", "configure-run"]);

    let config: super::ExecutionConfiguration = serde_json::from_value(json).unwrap();
    assert_eq!(
        config.assignment_commands,
        Some(vec!["configure-worker".into(), "configure-run".into()])
    );
}

fn configuration_json() -> serde_json::Value {
    serde_json::json!({
        "taskId": "task",
        "executionId": "execution",
        "conversationId": null,
        "parentRunId": null,
        "teamId": null,
        "harness": "OZ",
        "modelId": null,
        "reasoningLevel": null,
        "profileId": null,
        "mcpServersJson": "{}",
        "skills": [],
        "factorySkillDirs": [],
        "factoryBranch": null,
        "computerUseEnabled": false,
        "computerUseModelId": null,
        "inferenceProviders": null,
        "repositories": [],
        "deferredRepositories": [],
        "setupCommands": [],
        "providers": null,
        "sessionSharingAcls": [],
        "skipInitialTurn": false,
        "idleOnCompleteSeconds": null,
        "idleOnFailSeconds": null,
        "snapshotDisabled": false,
        "agentHookSources": []
    })
}

/// A pre-warmed assignment carries every field the server knows, including ones added after this
/// client was built, so a field the fragment does not select must not fail decoding.
#[test]
fn a_field_this_client_does_not_select_is_ignored() {
    let mut json = configuration_json();
    json["addedByANewerServer"] = serde_json::json!("value");
    serde_json::from_value::<super::ExecutionConfiguration>(json).expect("decodes");
}

#[test]
fn hook_sources_decode_and_an_unknown_value_is_kept_as_unknown() {
    let mut json = configuration_json();
    json["agentHookSources"] = serde_json::json!([
        {
            "format": "CURSOR",
            "repository": { "forge": "GITHUB", "owner": "acme", "name": "api" },
            "path": ".cursor",
            "level": "AGENT",
            "strict": true,
            "onAsk": "FAIL_RUN",
            "allowDeferred": true
        },
        {
            "format": "CLAUDE_CODE",
            "repository": null,
            "path": "/etc/hooks",
            "level": "SOMETHING_NEW",
            "strict": false,
            "onAsk": "ESCALATE",
            "allowDeferred": false
        }
    ]);
    let config: super::ExecutionConfiguration = serde_json::from_value(json).expect("decodes");
    let sources = config.agent_hook_sources;
    assert_eq!(sources[0].format, super::AgentHookFormat::Cursor);
    assert_eq!(sources[0].level, super::AgentHookLevel::Agent);
    assert_eq!(sources[0].on_ask, super::AgentHookOnAsk::FailRun);
    assert!(sources[0].allow_deferred);
    assert_eq!(
        sources[0].repository.as_ref().map(|repo| repo.forge),
        Some(super::CodeForge::GitHub)
    );
    assert_eq!(sources[1].format, super::AgentHookFormat::Unknown);
    assert_eq!(sources[1].level, super::AgentHookLevel::Unknown);
    assert_eq!(sources[1].on_ask, super::AgentHookOnAsk::Unknown);
    assert!(!sources[1].allow_deferred);
    assert!(sources[1].repository.is_none());
}

#[test]
fn factory_skill_references_decode_nullable_commit_and_all_selector_kinds() {
    let mut json = configuration_json();
    json["factorySkillReferences"] = serde_json::json!([{
        "importFile": "imports/shared.yaml",
        "forge": "GITHUB",
        "owner": "warpdotdev",
        "repo": "warp-server",
        "commitSha": null,
        "requestedRef": "develop",
        "include": [
            {"kind": "NAME", "value": "review", "label": "review"},
            {"kind": "NAME_GLOB", "value": "qa-*", "label": "qa-*"},
            {"kind": "PATH", "value": ".agents/skills/add-acp-harness", "label": ".agents/skills/add-acp-harness"},
            {"kind": "PATH_GLOB", "value": ".agents/skills/*", "label": ".agents/skills/*"}
        ],
        "exclude": [{"kind": "NAME", "value": "legacy", "label": "legacy"}],
    }]);
    let config: super::ExecutionConfiguration = serde_json::from_value(json).unwrap();
    let [reference] = config.factory_skill_references.unwrap().try_into().unwrap();
    assert_eq!(reference.commit_sha, None);
    assert_eq!(reference.requested_ref.as_deref(), Some("develop"));
    assert_eq!(
        reference.include.iter().map(|s| s.kind).collect::<Vec<_>>(),
        vec![
            super::FactorySkillSelectorKind::Name,
            super::FactorySkillSelectorKind::NameGlob,
            super::FactorySkillSelectorKind::Path,
            super::FactorySkillSelectorKind::PathGlob,
        ]
    );
}
