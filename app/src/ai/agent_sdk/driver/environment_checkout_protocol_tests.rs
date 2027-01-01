use serde_json::json;

use super::*;

fn batch() -> serde_json::Value {
    json!({
        "working_dir": std::env::current_dir().unwrap(),
        "repositories": [{
            "source": {"code_forge": "GITHUB", "owner": "warpdotdev", "repo": "warp"},
            "checkout_name": "warp",
            "head": null,
            "fetch_branch_only": false
        }]
    })
}

#[test]
fn anonymous_public_requires_the_pinned_components_repository() {
    let mut value = batch();
    let sha = "0123456789abcdef0123456789abcdef01234567";
    let request = &mut value["repositories"][0];
    request["source"]["repo"] = json!("factory-components");
    request["head"] = json!({"type":"COMMIT_SHA", "value":sha});
    request["expected_sha"] = json!(sha);
    request["reuse_objects_from"] = json!(null);
    request["anonymous_public"] = json!(true);
    CheckoutBatch::parse(&serde_json::to_vec(&value).unwrap()).unwrap();
    for (pointer, invalid) in [
        ("/source/code_forge", json!("GITLAB")),
        ("/source/owner", json!("other")),
        ("/source/repo", json!("other")),
        ("/head", json!({"type": "BRANCH", "value": "main"})),
        ("/expected_sha", json!(null)),
        (
            "/reuse_objects_from",
            json!(std::env::current_dir().unwrap()),
        ),
    ] {
        let mut changed = value.clone();
        *changed["repositories"][0]
            .pointer_mut(pointer)
            .unwrap_or_else(|| panic!("{pointer}")) = invalid;
        assert!(
            CheckoutBatch::parse(&serde_json::to_vec(&changed).unwrap()).is_err(),
            "{pointer}"
        );
    }
}

#[test]
fn expected_sha_requires_a_valid_matching_pin() {
    let sha = "0123456789abcdef0123456789abcdef01234567";
    for (head, expected) in [
        (json!(null), sha),
        (json!({"type":"BRANCH", "value":"frozen"}), "not-a-sha"),
        (
            json!({"type":"COMMIT_SHA", "value":sha}),
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        ),
    ] {
        let mut value = batch();
        value["repositories"][0]["head"] = head;
        value["repositories"][0]["expected_sha"] = json!(expected);
        assert!(CheckoutBatch::parse(&serde_json::to_vec(&value).unwrap()).is_err());
    }
}

#[test]
fn batch_rejects_malformed_and_untrusted_payloads() {
    assert!(CheckoutBatch::parse(b"{").is_err());
    for (pointer, value) in [
        ("/repositories/0/source/code_forge", json!("UNKNOWN")),
        ("/repositories/0/source/owner", json!("../owner")),
        ("/repositories/0/source/repo", json!("repo?token=secret")),
        ("/repositories/0/checkout_name", json!("../outside")),
        ("/repositories/0/checkout_name", json!("C:\\outside")),
        ("/repositories/0/checkout_name", json!("CON.txt")),
        (
            "/repositories/0/head",
            json!({"type": "BRANCH", "value": "--upload-pack=bad"}),
        ),
        (
            "/repositories/0/head",
            json!({"type": "COMMIT_SHA", "value": "not-a-sha"}),
        ),
        (
            "/repositories/0/head",
            json!({"type": "BRANCH", "value": "main", "url": "untrusted"}),
        ),
        ("/repositories/0/fetch_branch_only", json!(true)),
    ] {
        let mut batch = batch();
        *batch.pointer_mut(pointer).unwrap() = value;
        assert!(
            CheckoutBatch::parse(&serde_json::to_vec(&batch).unwrap()).is_err(),
            "{pointer}"
        );
    }
    let mut batch = batch();
    batch["repositories"][0]["url"] = json!("https://user:password@example.com/repo");
    assert!(CheckoutBatch::parse(&serde_json::to_vec(&batch).unwrap()).is_err());
}

#[test]
fn duplicate_targets_are_rejected_before_any_checkout() {
    let mut batch = batch();
    let mut second = batch["repositories"][0].clone();
    second["checkout_name"] = json!("WARP");
    batch["repositories"].as_array_mut().unwrap().push(second);
    assert_eq!(
        CheckoutBatch::parse(&serde_json::to_vec(&batch).unwrap())
            .unwrap_err()
            .to_string(),
        "duplicate checkout target"
    );
}

#[test]
fn nested_gitlab_and_azure_identities_and_tag_pins_are_accepted() {
    for (forge, owner, repo) in [
        ("GITLAB", "platform/backend", "api"),
        ("AZURE_DEVOPS", "organization/My Project", "My Repo"),
    ] {
        let mut batch = batch();
        batch["repositories"][0]["source"] =
            json!({"code_forge": forge, "owner": owner, "repo": repo});
        batch["repositories"][0]["head"] = json!({"type": "BRANCH", "value": "refs/tags/v1"});
        CheckoutBatch::parse(&serde_json::to_vec(&batch).unwrap()).unwrap();
    }
}

#[test]
fn sparse_paths_validation_accepts_relative_cones_and_rejects_unsafe_values() {
    let mut valid = batch();
    valid["repositories"][0]["sparse_paths"] = json!([".agents/skills/admin-curl", "skills/a"]);
    let parsed = CheckoutBatch::parse(&serde_json::to_vec(&valid).unwrap()).unwrap();
    assert_eq!(
        parsed.repositories[0].sparse_paths,
        vec![".agents/skills/admin-curl", "skills/a"]
    );

    for invalid in [
        json!([""]),
        json!(["-skills"]),
        json!(["/skills"]),
        json!(["skills/"]),
        json!(["skills/../other"]),
        json!(["."]),
        json!([".git/hooks"]),
        json!(["skills\\a"]),
        json!(
            (0..=MAX_SPARSE_PATHS)
                .map(|i| format!("skills/s{i}"))
                .collect::<Vec<_>>()
        ),
    ] {
        let mut candidate = batch();
        candidate["repositories"][0]["sparse_paths"] = invalid;
        assert!(
            CheckoutBatch::parse(&serde_json::to_vec(&candidate).unwrap()).is_err(),
            "expected sparse_paths rejection"
        );
    }

    let mut branch_only = batch();
    branch_only["repositories"][0]["head"] = json!({"type": "BRANCH", "value": "main"});
    branch_only["repositories"][0]["fetch_branch_only"] = json!(true);
    branch_only["repositories"][0]["sparse_paths"] = json!(["skills/a"]);
    assert!(CheckoutBatch::parse(&serde_json::to_vec(&branch_only).unwrap()).is_err());
}
