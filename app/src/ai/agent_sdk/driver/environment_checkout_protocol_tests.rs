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
fn anonymous_checkout_requires_a_pin_on_the_warp_catalog_without_object_reuse() {
    let mut value = batch();
    let sha = "0123456789abcdef0123456789abcdef01234567";
    value["repositories"][0] = json!({
        "source": {"code_forge": "GITHUB", "owner": HOSTED_SKILLS_OWNER, "repo": HOSTED_SKILLS_REPO},
        "checkout_name": "hosted",
        "head": {"type": "COMMIT_SHA", "value": sha},
        "fetch_branch_only": false,
        "expected_sha": sha,
        "auth": "anonymous_public",
    });
    let parse =
        |value: &serde_json::Value| CheckoutBatch::parse(&serde_json::to_vec(value).unwrap());
    assert!(parse(&value).is_ok());
    for (key, replacement) in [
        ("/head", json!({"type": "BRANCH", "value": "main"})),
        ("/expected_sha", json!(null)),
        ("/source/repo", json!("other")),
        (
            "/reuse_objects_from",
            json!(std::env::current_dir().unwrap()),
        ),
        ("/remove_origin", json!(true)),
    ] {
        let mut invalid = value.clone();
        let request = &mut invalid["repositories"][0];
        if let Some(field) = request.pointer_mut(key) {
            *field = replacement;
        } else {
            request[key.strip_prefix('/').unwrap()] = replacement;
        }
        assert!(parse(&invalid).is_err(), "{key}");
    }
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
