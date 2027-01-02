use super::*;
use crate::request_context::{ClientContext, OsContext};

fn variables(version: i32) -> RestrictedTaskGitCredentialsVariables {
    RestrictedTaskGitCredentialsVariables {
        input: RestrictedTaskGitCredentialsInput {
            task_id: cynic::Id::new("task"),
            workload_token: "test-workload".into(),
            accepts_partial_refresh: Some(true),
            use_factory_repositories: Some(true),
            github_credential_contract_version: Some(version),
            supports_code_forge_instances: (version == 2).then_some(true),
            providers: None,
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
    }
}

#[test]
fn per_host_contract_requests_modes_and_removals() {
    let operation = RestrictedTaskGitCredentials::build_with_capabilities(variables(2)).unwrap();
    let variables = serde_json::to_value(&operation.variables).unwrap();
    assert_eq!(variables["input"]["githubCredentialContractVersion"], 2);
    assert_eq!(variables["input"]["supportsCodeForgeInstances"], true);
    assert_eq!(operation.query.matches("githubCredentialMode").count(), 2);
    assert!(operation.query.contains("codeForge"));
    assert!(operation.query.contains("removedHosts"));
}

#[test]
fn provider_selection_is_optional_without_changing_the_restricted_query() {
    for providers in [
        None,
        Some(vec![
            TaskGitCredentialProvider::Gitlab,
            TaskGitCredentialProvider::AzureDevops,
        ]),
    ] {
        let mut request = variables(1);
        request.input.providers = providers.clone();
        let operation = RestrictedTaskGitCredentials::build_with_capabilities(request).unwrap();
        let variables = serde_json::to_value(&operation.variables).unwrap();
        assert!(
            variables["input"]
                .get("supportsCodeForgeInstances")
                .is_none()
        );
        assert_eq!(operation.query.matches("githubCredentialMode").count(), 1);
        assert!(!operation.query.contains("codeForge"));
        assert!(!operation.query.contains("removedHosts"));
        if providers.is_some() {
            assert_eq!(
                variables["input"]["providers"],
                serde_json::json!(["GITLAB", "AZURE_DEVOPS"])
            );
        } else {
            assert!(variables["input"].get("providers").is_none());
        }
        assert_eq!(variables["input"]["githubCredentialContractVersion"], 1);
        assert_eq!(variables["input"]["useFactoryRepositories"], true);
        for field in [
            "failedHosts",
            "githubCredentialMode",
            "expiresAt",
            "repositoryScope",
        ] {
            assert!(operation.query.contains(field));
        }
        assert!(!operation.query.contains("TaskGitCredentialProvider"));
    }
}
