use std::fs;
use std::path::Path;

use chrono::{TimeDelta, Utc};
use command::blocking::Command;
use mockito::{Matcher, Mock, Server};
use serde_json::{Value, json};
use tempfile::TempDir;
use url::Url;
use warp_graphql::queries::task_restricted_git_credentials::{
    GitHubCredentialMode, RestrictedTaskGitCredential, RestrictedTaskGitCredentialsOutput,
};

use super::{GitHub, LocalGit, Snapshot, github_for_credentials, publish};

const REPO: &str = "example/project";
const NODE: &str = "repository-node";
const APP: &str = "warp-app[bot]";
const COMMIT: &str = "1234567890123456789012345678901234567890";
const WRONG: &str = "0000000000000000000000000000000000000001";
const BRANCH: &str = "refs/heads/factory/change";
const REF_API: &str = "/repos/example/project/git/ref/heads/factory/change";
const MESSAGE: &str =
    "Preserve the staged changes\n\nCo-authored-by: Example <example@example.com>\n";

fn git(directory: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(directory)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .unwrap()
        .trim_end()
        .to_owned()
}

fn fixture() -> (TempDir, LocalGit) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    git(path, &["init", "--initial-branch=factory/change"]);
    git(path, &["config", "user.email", "test@example.com"]);
    git(path, &["config", "user.name", "test"]);
    git(path, &["config", "commit.gpgsign", "false"]);
    git(path, &["config", "core.autocrlf", "false"]);
    git(
        path,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/example/project.git",
        ],
    );
    fs::write(path.join("delete-me"), b"old contents").unwrap();
    git(path, &["add", "delete-me"]);
    git(path, &["commit", "-m", "Base"]);
    let local = LocalGit::new(path.to_path_buf());
    (dir, local)
}

fn mock_github(server: &Server) -> GitHub {
    GitHub::with_origin(
        REPO.to_owned(),
        "not-a-real-token",
        Url::parse(&server.url()).unwrap(),
    )
    .unwrap()
}

async fn post(server: &mut Server, path: &str, request: Value, response: Value) -> Mock {
    server
        .mock("POST", path)
        .match_body(Matcher::Json(request))
        .with_status(201)
        .with_body(response.to_string())
        .create_async()
        .await
}

async fn get(server: &mut Server, path: &str, response: Value) -> Mock {
    server
        .mock("GET", path)
        .with_body(response.to_string())
        .create_async()
        .await
}

async fn repository(server: &mut Server) -> Mock {
    get(
        server,
        "/repos/example/project",
        json!({"id": 42, "node_id": NODE, "full_name": REPO}),
    )
    .await
}

async fn graphql(server: &mut Server, operation: &str, variables: Value, response: Value) -> Mock {
    server
        .mock("POST", "/graphql")
        .match_body(Matcher::AllOf(vec![
            Matcher::Regex(operation.to_owned()),
            Matcher::PartialJson(json!({"variables": variables})),
        ]))
        .with_body(response.to_string())
        .create_async()
        .await
}

fn tree_entry(path: &str, mode: &str, kind: &str, sha: Option<&str>) -> Value {
    json!({"path": path, "mode": mode, "type": kind, "sha": sha})
}

fn stage_new_file(dir: &Path) {
    fs::write(dir.join("new-file"), b"staged").unwrap();
    git(dir, &["add", "new-file"]);
}

#[test]
fn publisher_rejects_installation_wide_or_expiring_credentials() {
    for (scope, lifetime, expected_error) in [
        ("1:all", 60, "scoped to exactly one GitHub repository"),
        ("repository:42", 1, "expired restricted GitHub credential"),
    ] {
        let response = RestrictedTaskGitCredentialsOutput {
            github_credential_mode: GitHubCredentialMode::RestrictedInstallation,
            failed_hosts: vec![],
            credentials: vec![RestrictedTaskGitCredential {
                host: "github.com".into(),
                token: "not-a-real-token".into(),
                username: Some(APP.into()),
                email: None,
                expires_at: Some((Utc::now() + TimeDelta::minutes(lifetime)).into()),
                repository_scope: Some(scope.into()),
            }],
        };
        let error = github_for_credentials(REPO.into(), response)
            .err()
            .expect("credential must be rejected");
        assert!(error.to_string().contains(expected_error));
    }
}

#[tokio::test]
async fn uploads_index_objects_and_modes_without_reading_worktree_changes() {
    let (dir, local) = fixture();
    let path = dir.path();
    let parent = git(path, &["rev-parse", "HEAD"]);
    let base = git(path, &["rev-parse", "HEAD^{tree}"]);
    fs::create_dir(path.join("nested")).unwrap();
    fs::write(path.join("nested/binary"), [0, 255, 128, 10]).unwrap();
    fs::write(path.join("run"), b"run\n").unwrap();
    fs::write(path.join("link-target-bytes"), b"nested/binary").unwrap();
    let link = git(path, &["hash-object", "-w", "link-target-bytes"]);
    git(path, &["add", "--chmod=+x", "run"]);
    git(path, &["add", "nested/binary"]);
    git(
        path,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("120000,{link},link"),
        ],
    );
    git(
        path,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{parent},submodule"),
        ],
    );
    git(path, &["rm", "delete-me"]);
    let snapshot = local.snapshot().unwrap();
    let executable = git(path, &["rev-parse", ":run"]);
    let binary = git(path, &["rev-parse", ":nested/binary"]);
    let nested = git(path, &["rev-parse", &format!("{}:nested", snapshot.tree)]);
    fs::write(path.join("nested/binary"), b"unstaged").unwrap();

    let mut server = Server::new_async().await;
    let github = mock_github(&server);
    let mut expected = Vec::new();
    for (oid, encoded) in [
        (&binary, "AP+ACg=="),
        (&executable, "cnVuCg=="),
        (&link, "bmVzdGVkL2JpbmFyeQ=="),
    ] {
        expected.push(
            post(
                &mut server,
                "/repos/example/project/git/blobs",
                json!({"content": encoded, "encoding": "base64"}),
                json!({"sha": oid}),
            )
            .await,
        );
    }
    expected.push(
        post(
            &mut server,
            "/repos/example/project/git/trees",
            json!({"tree": [tree_entry("binary", "100644", "blob", Some(&binary))]}),
            json!({"sha": nested}),
        )
        .await,
    );
    expected.push(
        post(
            &mut server,
            "/repos/example/project/git/trees",
            json!({"base_tree": base, "tree": [
                tree_entry("link", "120000", "blob", Some(&link)),
                tree_entry("nested", "040000", "tree", Some(&nested)),
                tree_entry("run", "100755", "blob", Some(&executable)),
                tree_entry("submodule", "160000", "commit", Some(&parent)),
                tree_entry("delete-me", "100644", "blob", None),
            ]}),
            json!({"sha": snapshot.tree}),
        )
        .await,
    );

    github
        .upload_tree(&local, base, &snapshot.tree)
        .await
        .unwrap();
    for request in expected {
        request.assert_async().await;
    }
}

#[tokio::test]
async fn rejects_mismatched_uploaded_object_ids() {
    let (dir, local) = fixture();
    stage_new_file(dir.path());
    let snapshot = local.snapshot().unwrap();
    let base = git(dir.path(), &["rev-parse", "HEAD^{tree}"]);
    let blob = git(dir.path(), &["rev-parse", ":new-file"]);
    for bad_blob in [true, false] {
        let mut server = Server::new_async().await;
        let github = mock_github(&server);
        let uploaded_blob = post(
            &mut server,
            "/repos/example/project/git/blobs",
            json!({"content": "c3RhZ2Vk", "encoding": "base64"}),
            json!({"sha": if bad_blob { WRONG } else { &blob }}),
        )
        .await;
        let error = if bad_blob {
            github
                .upload_tree(&local, base.clone(), &snapshot.tree)
                .await
                .unwrap_err()
        } else {
            let uploaded_tree = post(&mut server, "/repos/example/project/git/trees",
                json!({"base_tree": base, "tree": [tree_entry("new-file", "100644", "blob", Some(&blob))]}),
                json!({"sha": WRONG})).await;
            let error = github
                .upload_tree(&local, base.clone(), &snapshot.tree)
                .await
                .unwrap_err();
            uploaded_tree.assert_async().await;
            error
        };
        uploaded_blob.assert_async().await;
        let kind = if bad_blob { "blob" } else { "tree" };
        assert!(
            error
                .to_string()
                .contains(&format!("GitHub {kind} object ID"))
        );
    }
}

async fn commit_requests(server: &mut Server, snapshot: &Snapshot, verified: bool) -> [Mock; 2] {
    [
        post(server, "/repos/example/project/git/commits",
            json!({"tree": snapshot.tree, "parents": [&snapshot.parent], "message": MESSAGE}),
            json!({"sha": COMMIT})).await,
        get(server, &format!("/repos/example/project/git/commits/{COMMIT}"), json!({
            "sha": COMMIT, "tree": {"sha": snapshot.tree}, "parents": [{"sha": snapshot.parent}],
            "message": MESSAGE, "verification": {
                "verified": verified, "reason": if verified { "valid" } else { "unsigned" },
            },
        })).await,
    ]
}

#[tokio::test]
async fn verified_commit_requires_expected_graphql_identity() {
    let snapshot = Snapshot {
        branch: BRANCH.to_owned(),
        parent: WRONG.to_owned(),
        tree: WRONG.to_owned(),
    };
    for (author, signer) in [
        ("other-app[bot]", "web-flow"),
        (APP, "other-signer"),
        (APP, "web-flow"),
    ] {
        let mut server = Server::new_async().await;
        let github = mock_github(&server);
        let repo_mock = repository(&mut server).await;
        let repo = github.check_repository(42).await.unwrap();
        let requests = commit_requests(&mut server, &snapshot, true).await;
        let proof = graphql(
            &mut server,
            "query CommitProof",
            json!({"repo": NODE, "sha": COMMIT}),
            json!({"data": {"node": {"object": {
                "oid": COMMIT,
                "author": {"user": {"login": author}},
                "signature": {"isValid": true, "signer": {"login": signer}},
            }}}}),
        )
        .await;
        let result = github
            .create_verified_commit(&repo, &snapshot, MESSAGE, APP)
            .await;
        if author != APP || signer != "web-flow" {
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("expected App author and web-flow signature")
            );
        } else {
            assert_eq!(result.unwrap(), COMMIT);
        }
        for request in [repo_mock, proof].into_iter().chain(requests) {
            request.assert_async().await;
        }
    }
}

#[tokio::test]
async fn unsigned_commit_never_moves_the_branch() {
    let (dir, local) = fixture();
    stage_new_file(dir.path());
    let snapshot = local.snapshot().unwrap();
    let base = git(dir.path(), &["rev-parse", "HEAD^{tree}"]);
    let blob = git(dir.path(), &["rev-parse", ":new-file"]);
    let mut server = Server::new_async().await;
    let github = mock_github(&server);
    let repo = repository(&mut server).await;
    let tip = get(
        &mut server,
        REF_API,
        json!({"ref": BRANCH, "object": {"sha": snapshot.parent}}),
    )
    .await;
    let upload_blob = post(
        &mut server,
        "/repos/example/project/git/blobs",
        json!({"content": "c3RhZ2Vk", "encoding": "base64"}),
        json!({"sha": blob}),
    )
    .await;
    let upload_tree = post(
        &mut server,
        "/repos/example/project/git/trees",
        json!({"base_tree": base, "tree": [tree_entry("new-file", "100644", "blob", Some(&blob))]}),
        json!({"sha": snapshot.tree}),
    )
    .await;
    let commits = commit_requests(&mut server, &snapshot, false).await;
    let update = server
        .mock("POST", "/graphql")
        .expect(0)
        .create_async()
        .await;

    let error = publish(&github, &local, &snapshot, 42, APP, MESSAGE, None)
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("did not produce a Verified commit")
    );
    for request in [repo, tip, upload_blob, upload_tree, update]
        .into_iter()
        .chain(commits)
    {
        request.assert_async().await;
    }
    assert_eq!(local.snapshot().unwrap(), snapshot);
}

#[tokio::test]
async fn existing_ref_uses_exact_cas_and_requires_readback() {
    for stale in [false, true] {
        let mut server = Server::new_async().await;
        let github = mock_github(&server);
        let repo_mock = repository(&mut server).await;
        let repo = github.check_repository(42).await.unwrap();
        let update = graphql(
            &mut server,
            "mutation PublishVerified",
            json!({"input": {
                "repositoryId": NODE, "refUpdates": [{
                    "name": BRANCH, "beforeOid": WRONG, "afterOid": COMMIT, "force": false,
                }],
            }}),
            if stale {
                json!({"errors": [{"message": "stale beforeOid"}]})
            } else {
                json!({"data": {"updateRefs": {"clientMutationId": null}}})
            },
        )
        .await;
        let readback = get(
            &mut server,
            REF_API,
            json!({"ref": BRANCH, "object": {"sha": if stale { WRONG } else { COMMIT }}}),
        )
        .await;
        let result = github
            .publish_ref(&repo, BRANCH, WRONG, COMMIT, false)
            .await;
        if stale {
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("was not confirmed")
            );
        } else {
            result.unwrap();
        }
        for request in [repo_mock, update, readback] {
            request.assert_async().await;
        }
    }
}

#[tokio::test]
async fn new_ref_is_created_directly_at_the_verified_commit() {
    let mut server = Server::new_async().await;
    let github = mock_github(&server);
    let repo_mock = repository(&mut server).await;
    let repo = github.check_repository(42).await.unwrap();
    let create = post(
        &mut server,
        "/repos/example/project/git/refs",
        json!({"ref": BRANCH, "sha": COMMIT}),
        json!({"ref": BRANCH}),
    )
    .await;
    let readback = get(
        &mut server,
        REF_API,
        json!({"ref": BRANCH, "object": {"sha": COMMIT}}),
    )
    .await;
    github
        .publish_ref(&repo, BRANCH, WRONG, COMMIT, true)
        .await
        .unwrap();
    for request in [repo_mock, create, readback] {
        request.assert_async().await;
    }
}

#[tokio::test]
async fn new_branch_refuses_a_base_that_does_not_match_the_local_parent() {
    let (dir, local) = fixture();
    stage_new_file(dir.path());
    let snapshot = local.snapshot().unwrap();
    let mut server = Server::new_async().await;
    let github = mock_github(&server);
    let repo = repository(&mut server).await;
    let absent = server
        .mock("GET", REF_API)
        .with_status(404)
        .create_async()
        .await;
    let base = get(
        &mut server,
        "/repos/example/project/git/ref/heads/main",
        json!({"ref": "refs/heads/main", "object": {"sha": WRONG}}),
    )
    .await;
    let upload = server
        .mock("POST", Matcher::Any)
        .expect(0)
        .create_async()
        .await;

    let error = publish(
        &github,
        &local,
        &snapshot,
        42,
        APP,
        MESSAGE,
        Some("refs/heads/main"),
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("Remote base does not match"));
    for request in [repo, absent, base, upload] {
        request.assert_async().await;
    }
}

#[test]
fn reconciliation_fetches_exact_commit_without_resetting_local_edits() {
    let (dir, local) = fixture();
    let remote = tempfile::tempdir().unwrap();
    let producer = tempfile::tempdir().unwrap();
    let remote_path = remote.path().to_str().unwrap();
    let path = dir.path();
    git(
        remote.path(),
        &["init", "--bare", "--initial-branch=factory/change"],
    );
    git(path, &["remote", "set-url", "origin", remote_path]);
    git(path, &["push", "origin", "HEAD:refs/heads/factory/change"]);
    git(producer.path(), &["clone", remote_path, "."]);
    git(
        producer.path(),
        &["config", "user.email", "test@example.com"],
    );
    git(producer.path(), &["config", "user.name", "test"]);
    git(producer.path(), &["config", "commit.gpgsign", "false"]);
    stage_new_file(producer.path());
    git(producer.path(), &["commit", "-m", "Published remotely"]);
    git(
        producer.path(),
        &["push", "origin", "HEAD:refs/heads/factory/change"],
    );
    let commit = git(producer.path(), &["rev-parse", "HEAD"]);
    stage_new_file(path);
    let snapshot = local.snapshot().unwrap();
    fs::write(path.join("new-file"), b"unstaged edit").unwrap();
    fs::write(path.join("untracked"), b"untracked contents").unwrap();

    local.reconcile(&snapshot, &commit).unwrap();

    assert_eq!(git(path, &["rev-parse", "HEAD"]), commit);
    assert_eq!(git(path, &["diff", "--cached", "--name-only"]), "");
    assert_eq!(git(path, &["diff", "--name-only"]), "new-file");
    assert_eq!(fs::read(path.join("new-file")).unwrap(), b"unstaged edit");
    assert_eq!(
        fs::read(path.join("untracked")).unwrap(),
        b"untracked contents"
    );
}
