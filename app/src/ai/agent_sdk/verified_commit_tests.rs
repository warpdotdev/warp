use git2::Signature;
use mockito::{Matcher, ServerGuard};
use serde_json::json;
use tempfile::TempDir;

use super::*;

const MESSAGE: &str = "Publish staged files\n\nCo-authored-by: Test User <test@example.com>\n";
const CREATED: &str = "1234567890abcdef1234567890abcdef12345678";
const ROOT: &str = "/repositories/123/git";
const APP_NAME: &str = "test-app[bot]";
const APP_EMAIL: &str = "42+test-app[bot]@users.noreply.github.com";

struct Staged {
    _dir: TempDir,
    repo: Repository,
    git: LocalIndex,
    blob: Oid,
    link: Oid,
}

impl Staged {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        repo.set_head("refs/heads/topic").unwrap();
        let mut builder = repo.treebuilder(None).unwrap();
        let blob = repo.blob(b"\x00\xff").unwrap();
        let link = repo.blob(b"binary").unwrap();
        builder.insert("gone", blob, 0o100644).unwrap();
        let old_tree = repo.find_tree(builder.write().unwrap()).unwrap();
        let author = Signature::now("Test", "test@example.com").unwrap();
        let parent = repo
            .commit(Some("HEAD"), &author, &author, "parent", &old_tree, &[])
            .unwrap();
        drop(old_tree);
        drop(builder);

        let mut index = repo.index().unwrap();
        for (path, mode, oid) in [
            ("binary", 0o100644, blob),
            ("exec", 0o100755, blob),
            ("link", 0o120000, link),
            ("submodule", 0o160000, parent),
        ] {
            index
                .add(&git2::IndexEntry {
                    ctime: git2::IndexTime::new(0, 0),
                    mtime: git2::IndexTime::new(0, 0),
                    dev: 0,
                    ino: 0,
                    mode,
                    uid: 0,
                    gid: 0,
                    file_size: 0,
                    id: oid,
                    flags: 0,
                    flags_extended: 0,
                    path: path.as_bytes().to_vec(),
                })
                .unwrap();
        }
        index.write().unwrap();
        fs::write(dir.path().join("binary"), "not staged").unwrap();
        let git = LocalIndex::capture(&repo).unwrap();
        Self {
            _dir: dir,
            repo,
            git,
            blob,
            link,
        }
    }

    async fn publish(&self, server: &ServerGuard, base: Option<&str>) -> Result<Oid> {
        Github::new(
            server.url().parse().unwrap(),
            "mock-token",
            CommitAuthor {
                name: APP_NAME.into(),
                email: APP_EMAIL.into(),
            },
        )
        .unwrap()
        .publish(&self.repo, &self.git, "warp", "example", base, MESSAGE)
        .await
    }

    async fn expect_snapshot(&self, server: &mut ServerGuard, new_branch: bool) -> mockito::Mock {
        let parent = json!({"target":{"oid":self.git.parent.to_string()}});
        let branch = if new_branch {
            Value::Null
        } else {
            parent.clone()
        };
        let base = if new_branch {
            "refs/heads/main"
        } else {
            "refs/heads/topic"
        };
        server.mock("POST", "/graphql").match_body(Matcher::PartialJson(json!({
            "variables":{"owner":"warp","name":"example","branch":"refs/heads/topic","base":base}
        }))).match_header("Authorization", "Bearer mock-token")
            .with_body(json!({"data":{"repository":{"id":"repo","databaseId":123,"nameWithOwner":"warp/example","branch":branch,"base":parent}}}).to_string())
            .create_async().await
    }

    async fn expect_objects(&self, server: &mut ServerGuard) -> Vec<mockito::Mock> {
        let mut calls =
            vec![expect_installation_repositories(server, 1, json!([{"id":123}])).await];
        for (content, oid) in [("AP8=", self.blob), ("YmluYXJ5", self.link)] {
            calls.push(
                server
                    .mock("POST", format!("{ROOT}/blobs").as_str())
                    .match_body(Matcher::Json(
                        json!({"content":content,"encoding":"base64"}),
                    ))
                    .match_header("Authorization", "Bearer mock-token")
                    .with_body(json!({"sha":oid.to_string()}).to_string())
                    .create_async()
                    .await,
            );
        }
        calls.push(server.mock("POST", format!("{ROOT}/trees").as_str())
            .match_body(Matcher::Json(json!({
                "base_tree": self.repo.find_commit(self.git.parent).unwrap().tree_id().to_string(),
                "tree": [
                    {"path":"binary","mode":"100644","type":"blob","sha":self.blob.to_string()},
                    {"path":"exec","mode":"100755","type":"blob","sha":self.blob.to_string()},
                    {"path":"link","mode":"120000","type":"blob","sha":self.link.to_string()},
                    {"path":"submodule","mode":"160000","type":"commit","sha":self.git.parent.to_string()},
                    {"path":"gone","mode":"100644","type":"blob","sha":null},
                ]
            })))
            .with_body(json!({"sha":self.git.tree.to_string()}).to_string())
            .create_async().await);
        calls
    }

    async fn expect_commit(
        &self,
        server: &mut ServerGuard,
        created: &str,
        verified: bool,
        response_message: &str,
    ) -> mockito::Mock {
        let sha = self.git.tree.to_string();
        let parent = self.git.parent.to_string();
        server.mock("POST", format!("{ROOT}/commits").as_str())
            .match_body(Matcher::Json(json!({"tree":sha,"parents":[parent],"message":MESSAGE})))
            .with_body(json!({
                "sha":created,"tree":{"sha":sha},"parents":[{"sha":parent}],"message":response_message,
                "author":{"name":APP_NAME,"email":APP_EMAIL},
                "verification":{"verified":verified,"reason":if verified {"valid"} else {"unsigned"}}
            }).to_string())
            .create_async().await
    }
}

async fn expect_installation_repositories(
    server: &mut ServerGuard,
    page: usize,
    repositories: Value,
) -> mockito::Mock {
    server
        .mock("GET", "/installation/repositories")
        .match_query(format!("per_page=100&page={page}").as_str())
        .match_header("Authorization", "Bearer mock-token")
        .with_body(json!({"repositories":repositories}).to_string())
        .create_async()
        .await
}

async fn mock_observed_head(server: &mut ServerGuard, head: Oid) -> mockito::Mock {
    server
        .mock("POST", "/graphql")
        .match_body(Matcher::PartialJson(json!({
            "variables": {"id":"repo","branch":"refs/heads/topic"}
        })))
        .with_body(json!({"data":{"node":{"ref":{"target":{"oid":head.to_string()}}}}}).to_string())
        .create_async()
        .await
}

#[tokio::test]
async fn publishes_only_staged_content_and_guards_the_existing_ref() {
    let staged = Staged::new();
    let mut server = mockito::Server::new_async().await;
    let snapshot = staged.expect_snapshot(&mut server, false).await;
    let objects = staged.expect_objects(&mut server).await;
    let commit = staged
        .expect_commit(
            &mut server,
            CREATED,
            true,
            "Publish staged files\n\nCo-authored-by: Test User <test@example.com>",
        )
        .await;
    let advance = server.mock("POST", "/graphql")
        .match_body(Matcher::PartialJson(json!({"variables":{"input":{
            "repositoryId":"repo","clientMutationId":CREATED,"refUpdates":[{
                "name":"refs/heads/topic","beforeOid":staged.git.parent.to_string(),"afterOid":CREATED,"force":false
            }]
        }}})))
        .with_body(json!({"data":{"updateRefs":{"clientMutationId":CREATED}}}).to_string())
        .create_async().await;
    let _observed = mock_observed_head(&mut server, Oid::from_str(CREATED).unwrap()).await;

    assert_eq!(
        staged.publish(&server, None).await.unwrap().to_string(),
        CREATED
    );
    snapshot.assert_async().await;
    for call in objects {
        call.assert_async().await;
    }
    commit.assert_async().await;
    advance.assert_async().await;
}

#[tokio::test]
async fn recovers_a_lost_ref_write_response_when_the_candidate_is_current() {
    let staged = Staged::new();
    let mut server = mockito::Server::new_async().await;
    let _snapshot = staged.expect_snapshot(&mut server, false).await;
    let _objects = staged.expect_objects(&mut server).await;
    let _commit = staged
        .expect_commit(&mut server, CREATED, true, MESSAGE)
        .await;
    let write = server
        .mock("POST", "/graphql")
        .match_body(Matcher::Regex("updateRefs".to_owned()))
        .with_status(503)
        .expect(1)
        .create_async()
        .await;
    let candidate = Oid::from_str(CREATED).unwrap();
    let _observed = mock_observed_head(&mut server, candidate).await;

    assert_eq!(staged.publish(&server, None).await.unwrap(), candidate);
    write.assert_async().await;
}

#[tokio::test]
async fn does_not_report_success_when_the_acknowledged_candidate_is_not_current() {
    let staged = Staged::new();
    let mut server = mockito::Server::new_async().await;
    let _snapshot = staged.expect_snapshot(&mut server, false).await;
    let _objects = staged.expect_objects(&mut server).await;
    let _commit = staged
        .expect_commit(&mut server, CREATED, true, MESSAGE)
        .await;
    let write = server
        .mock("POST", "/graphql")
        .match_body(Matcher::Regex("updateRefs".to_owned()))
        .with_body(json!({"data":{"updateRefs":{"clientMutationId":CREATED}}}).to_string())
        .expect(1)
        .create_async()
        .await;
    let _observed = mock_observed_head(&mut server, staged.git.parent).await;

    let error = staged.publish(&server, None).await.unwrap_err();
    assert_eq!(
        error.to_string(),
        format!(
            "Remote branch is at {}, not candidate {CREATED}; inspect it before retrying",
            staged.git.parent
        ),
    );
    write.assert_async().await;
}

#[tokio::test]
async fn rejects_a_changed_commit_message_without_moving_the_branch() {
    let staged = Staged::new();
    let mut server = mockito::Server::new_async().await;
    let _snapshot = staged.expect_snapshot(&mut server, false).await;
    let _objects = staged.expect_objects(&mut server).await;
    let _commit = staged
        .expect_commit(&mut server, CREATED, true, "Publish staged files")
        .await;
    let mutation = server
        .mock("POST", "/graphql")
        .match_body(Matcher::Regex("updateRefs".to_string()))
        .expect(0)
        .create_async()
        .await;

    let error = staged.publish(&server, None).await.unwrap_err();

    assert_eq!(
        error.to_string(),
        "GitHub commit does not match the requested tree, parent, and message"
    );
    mutation.assert_async().await;
}

#[tokio::test]
async fn rejects_a_verified_commit_from_a_different_app_before_moving_the_branch() {
    let staged = Staged::new();
    let mut server = mockito::Server::new_async().await;
    let _snapshot = staged.expect_snapshot(&mut server, false).await;
    let _objects = staged.expect_objects(&mut server).await;
    let commit = server
        .mock("POST", format!("{ROOT}/commits").as_str())
        .with_body(
            json!({
                "sha":CREATED,"tree":{"sha":staged.git.tree.to_string()},
                "parents":[{"sha":staged.git.parent.to_string()}],"message":MESSAGE,
                "author":{"name":"different-app[bot]","email":"99+different-app[bot]@users.noreply.github.com"},
                "verification":{"verified":true,"reason":"valid"},
            }).to_string()
        )
        .create_async()
        .await;
    let mutation = server
        .mock("POST", "/graphql")
        .match_body(Matcher::Regex("updateRefs".into()))
        .expect(0)
        .create_async()
        .await;

    let error = staged.publish(&server, None).await.unwrap_err();

    assert!(error.to_string().contains("author does not match"));
    commit.assert_async().await;
    mutation.assert_async().await;
}

#[tokio::test]
async fn rejects_an_unverified_commit_without_moving_the_branch() {
    let staged = Staged::new();
    let mut server = mockito::Server::new_async().await;
    let _snapshot = staged.expect_snapshot(&mut server, false).await;
    let _objects = staged.expect_objects(&mut server).await;
    let commit = staged
        .expect_commit(&mut server, CREATED, false, MESSAGE)
        .await;
    let mutation = server
        .mock("POST", "/graphql")
        .match_body(Matcher::Regex("updateRefs".to_string()))
        .expect(0)
        .create_async()
        .await;

    let error = staged.publish(&server, None).await.unwrap_err();
    assert!(error.to_string().contains("did not verify"));
    commit.assert_async().await;
    mutation.assert_async().await;
}

#[tokio::test]
async fn rejects_an_abbreviated_commit_oid_before_moving_the_branch() {
    let staged = Staged::new();
    let mut server = mockito::Server::new_async().await;
    let _snapshot = staged.expect_snapshot(&mut server, false).await;
    let _objects = staged.expect_objects(&mut server).await;
    let _commit = staged
        .expect_commit(&mut server, "1234567", true, MESSAGE)
        .await;
    let mutation = server
        .mock("POST", "/graphql")
        .match_body(Matcher::Regex("updateRefs".to_string()))
        .expect(0)
        .create_async()
        .await;
    let error = staged.publish(&server, None).await.unwrap_err();
    assert!(error.to_string().contains("Invalid created commit ID"));
    mutation.assert_async().await;
}

#[tokio::test]
async fn creates_a_new_branch_only_at_the_verified_commit() {
    let staged = Staged::new();
    let mut server = mockito::Server::new_async().await;
    let _snapshot = staged.expect_snapshot(&mut server, true).await;
    let _objects = staged.expect_objects(&mut server).await;
    let _commit = staged
        .expect_commit(&mut server, CREATED, true, MESSAGE)
        .await;
    let create = server
        .mock("POST", "/graphql")
        .match_body(Matcher::PartialJson(json!({"variables":{"input":{
            "repositoryId":"repo","name":"refs/heads/topic","oid":CREATED
        }}})))
        .with_body(json!({"data":{"createRef":{"ref":{"target":{"oid":CREATED}}}}}).to_string())
        .create_async()
        .await;
    let _observed = mock_observed_head(&mut server, Oid::from_str(CREATED).unwrap()).await;
    assert_eq!(
        staged
            .publish(&server, Some("refs/heads/main"))
            .await
            .unwrap()
            .to_string(),
        CREATED
    );
    create.assert_async().await;
}

#[tokio::test]
async fn rejects_a_different_remote_head_before_uploading_objects() {
    let staged = Staged::new();
    let mut server = mockito::Server::new_async().await;
    let _read = server.mock("POST", "/graphql")
        .with_body(json!({"data":{"repository":{"id":"repo","databaseId":123,"nameWithOwner":"warp/example",
            "branch":{"target":{"oid":CREATED}},"base":null}}}).to_string())
        .create_async().await;
    let blob = server
        .mock("POST", format!("{ROOT}/blobs").as_str())
        .expect(0)
        .create_async()
        .await;
    let error = staged.publish(&server, None).await.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("Remote branch does not match local HEAD")
    );
    blob.assert_async().await;
}

#[tokio::test]
async fn rejects_visible_same_named_repository_outside_the_installation_token_scope() {
    let staged = Staged::new();
    let mut server = mockito::Server::new_async().await;
    let _snapshot = staged.expect_snapshot(&mut server, false).await;
    let first_page = expect_installation_repositories(
        &mut server,
        1,
        json!((1000..1100).map(|id| json!({"id":id})).collect::<Vec<_>>()),
    )
    .await;
    let last_page = expect_installation_repositories(
        &mut server,
        2,
        json!([{"id":456,"full_name":"warp/example"}]),
    )
    .await;
    let object_write = server
        .mock("POST", Matcher::Regex(format!("^{ROOT}/")))
        .expect(0)
        .create_async()
        .await;

    let error = staged.publish(&server, None).await.unwrap_err();

    assert!(
        error
            .to_string()
            .contains("installation token's repository access")
    );
    first_page.assert_async().await;
    last_page.assert_async().await;
    object_write.assert_async().await;
}

#[test]
fn rejects_intent_to_add_entries_instead_of_publishing_empty_files() {
    let staged = Staged::new();
    let workdir = staged.repo.workdir().unwrap();
    fs::write(workdir.join("intent"), "unstaged").unwrap();
    git_output(workdir, &["add", "--intent-to-add", "--", "intent"]).unwrap();

    let result = LocalIndex::capture(&staged.repo);
    assert!(matches!(result, Err(error) if error.to_string().contains("intent-to-add")));
}

#[test]
fn reconciles_exact_commit_without_overwriting_unstaged_files() {
    let staged = Staged::new();
    let workdir = staged.repo.workdir().unwrap();
    let bare = TempDir::new().unwrap();
    let remote = Repository::init_bare(bare.path()).unwrap();
    let remote_path = bare.path().to_str().unwrap();
    staged.repo.remote("origin", remote_path).unwrap();
    let commit = git_output(
        workdir,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit-tree",
            &staged.git.tree.to_string(),
            "-p",
            &staged.git.parent.to_string(),
            "-m",
            "publish",
        ],
    )
    .unwrap();
    let oid = Oid::from_str(commit.trim()).unwrap();
    git_output(
        workdir,
        &["push", remote_path, &format!("{oid}:refs/heads/topic")],
    )
    .unwrap();
    assert_eq!(remote.refname_to_id("refs/heads/topic").unwrap(), oid);

    staged.git.reconcile(&staged.repo, workdir, oid).unwrap();
    let local = LocalIndex::capture(&staged.repo).unwrap();
    assert_eq!(local.parent, oid);
    assert_eq!(local.tree, staged.git.tree);
    assert_eq!(fs::read(workdir.join("binary")).unwrap(), b"not staged");
}
