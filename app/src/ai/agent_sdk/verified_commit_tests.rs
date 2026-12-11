use git2::{Repository, Signature};
use mockito::{Matcher, ServerGuard};
use serde_json::json;
use tempfile::TempDir;

use super::*;

const MESSAGE: &str = "Publish staged files\n\nCo-authored-by: Test User <test@example.com>\n";
const CREATED: &str = "1234567890abcdef1234567890abcdef12345678";
const ROOT: &str = "/repositories/123/git";

struct Staged {
    dir: TempDir,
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
        let git = LocalIndex::capture(dir.path()).unwrap();
        Self {
            dir,
            repo,
            git,
            blob,
            link,
        }
    }

    async fn publish(&self, server: &ServerGuard, base: Option<&str>) -> Result<Oid> {
        Github::new(server.url().parse().unwrap(), "mock-token")
            .unwrap()
            .publish(self.dir.path(), &self.git, "warp", "example", base, MESSAGE)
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
        let mut calls = Vec::new();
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
                "verification":{"verified":verified,"reason":if verified {"valid"} else {"unsigned"}}
            }).to_string())
            .create_async().await
    }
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

    let windows_message =
        "Publish staged files\r\n\r\nCo-authored-by: Test User <test@example.com>\r\n";
    let oid = Github::new(server.url().parse().unwrap(), "mock-token")
        .unwrap()
        .publish(
            staged.dir.path(),
            &staged.git,
            "warp",
            "example",
            None,
            windows_message,
        )
        .await
        .unwrap();

    assert_eq!(oid.to_string(), CREATED);
    snapshot.assert_async().await;
    for call in objects {
        call.assert_async().await;
    }
    commit.assert_async().await;
    advance.assert_async().await;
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

#[test]
fn rejects_intent_to_add_entries_instead_of_publishing_empty_files() {
    let staged = Staged::new();
    let workdir = staged.repo.workdir().unwrap();
    fs::write(workdir.join("gone"), "unstaged").unwrap();
    git_output(workdir, &["add", "--intent-to-add", "--", "gone"]).unwrap();

    let result = LocalIndex::capture(workdir);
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
        bare.path(),
        &[
            "fetch",
            workdir.to_str().unwrap(),
            &format!("{oid}:refs/heads/topic"),
        ],
    )
    .unwrap();
    assert_eq!(remote.refname_to_id("refs/heads/topic").unwrap(), oid);

    staged.git.reconcile(workdir, oid).unwrap();
    let local = LocalIndex::capture(workdir).unwrap();
    assert_eq!(local.parent, oid);
    assert_eq!(local.tree, staged.git.tree);
    assert_eq!(fs::read(workdir.join("binary")).unwrap(), b"not staged");
}

#[test]
fn reads_the_staged_tree_and_reconciles_a_commit_in_a_blobless_clone() {
    let source = TempDir::new().unwrap();
    let origin = Repository::init_bare(source.path()).unwrap();
    origin.set_head("refs/heads/topic").unwrap();
    origin
        .config()
        .unwrap()
        .set_bool("uploadpack.allowFilter", true)
        .unwrap();
    let author = Signature::now("Test", "test@example.com").unwrap();
    let mut tree = origin.treebuilder(None).unwrap();
    let omitted = origin.blob(b"historical and not checked out").unwrap();
    tree.insert("historical", omitted, 0o100644).unwrap();
    let old_tree = origin.find_tree(tree.write().unwrap()).unwrap();
    let old = origin
        .commit(Some("HEAD"), &author, &author, "history", &old_tree, &[])
        .unwrap();
    let empty = origin
        .find_tree(origin.treebuilder(None).unwrap().write().unwrap())
        .unwrap();
    let parent = origin
        .commit(
            Some("HEAD"),
            &author,
            &author,
            "parent",
            &empty,
            &[&origin.find_commit(old).unwrap()],
        )
        .unwrap();

    let checkout = TempDir::new().unwrap();
    let workdir = checkout.path();
    // The file transport negotiates the filter; Git ignores it for local clone optimization.
    let url = Url::from_directory_path(source.path()).unwrap();
    let output = Command::new("git")
        .args(["clone", "--filter=blob:none", url.as_str()])
        .arg(workdir)
        .env("GIT_ALLOW_PROTOCOL", "file")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    git_output(
        workdir,
        &["config", "--local", "extensions.partialClone", "origin"],
    )
    .unwrap();
    assert!(git_bytes(workdir, &["cat-file", "-e", &omitted.to_string()]).is_err());

    fs::create_dir(workdir.join("nested")).unwrap();
    fs::write(workdir.join("nested/staged"), b"\x00\xff").unwrap();
    git_output(workdir, &["add", "--", "nested/staged"]).unwrap();
    fs::write(workdir.join("nested/staged"), "unstaged").unwrap();
    let root = git_path(workdir, "--show-toplevel").unwrap();
    let staged = LocalIndex::capture(&root).unwrap();
    let mut objects = ObjectWrites::default();
    objects
        .compare(&root, Some(empty.id()), staged.tree)
        .unwrap();
    assert_eq!(staged.parent, parent);
    assert_eq!(
        objects.blobs,
        BTreeSet::from([origin.blob(b"\x00\xff").unwrap()])
    );
    assert_eq!(objects.trees.len(), 2);
    assert_eq!(objects.trees[0].entries[0].path, "staged");
    assert_eq!(objects.trees[1].entries[0].path, "nested");

    let oid = git_output(
        workdir,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "-c",
            "commit.gpgsign=false",
            "commit-tree",
            &staged.tree.to_string(),
            "-p",
            &parent.to_string(),
            "-m",
            MESSAGE,
        ],
    )
    .unwrap();
    let oid = parse_oid(oid.trim_end()).unwrap();
    git_output(
        source.path(),
        &[
            "fetch",
            workdir.to_str().unwrap(),
            &format!("{oid}:refs/heads/topic"),
        ],
    )
    .unwrap();
    staged.reconcile(workdir, oid).unwrap();
    let after = LocalIndex::capture(workdir).unwrap();
    assert_eq!(after.parent, oid);
    assert_eq!(after.tree, staged.tree);
    assert_eq!(
        fs::read(workdir.join("nested/staged")).unwrap(),
        b"unstaged"
    );
    assert_eq!(
        git_output(
            workdir,
            &["config", "--local", "--get", "extensions.partialClone"]
        )
        .unwrap()
        .trim_end(),
        "origin"
    );
}
