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
        let mode = base.map_or(PublishMode::Existing, |base| PublishMode::Create { base });
        Github::new(server.url().parse().unwrap(), "mock-token")
            .unwrap()
            .publish(self.dir.path(), &self.git, "warp", "example", mode, MESSAGE)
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
            PublishMode::Existing,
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
async fn reports_a_denied_pr_lookup_without_echoing_remote_data() {
    let merge = Merge::new();
    let mut server = mockito::Server::new_async().await;
    let denied = server.mock("POST", "/graphql")
        .with_status(403)
        .with_header("x-github-request-id", "ABCD:1234:ABC12:DEF345:0123ABCD")
        .with_header("x-accepted-github-permissions", "contents=read,pull_requests=read")
        .with_header("set-cookie", "private-cookie")
        .with_body(r#"{"message":"Resource not accessible by integration","documentation_url":"https://example.com/private-url"}"#)
        .create_async().await;

    let error = format!("{:#}", merge.publish(&server).await.unwrap_err());

    assert!(error.contains("Read merge PR (POST /graphql)"), "{error}");
    assert!(error.contains("HTTP 403"), "{error}");
    assert!(error.contains("ABCD:1234:ABC12:DEF345:0123ABCD"), "{error}");
    assert!(
        error.contains("contents=read,pull_requests=read"),
        "{error}"
    );
    assert!(error.contains("FORBIDDEN"), "{error}");
    for private in [
        "warp/example",
        "refs/heads/topic",
        "mock-token",
        "private-url",
        "private-cookie",
        "Resource not accessible",
    ] {
        assert!(!error.contains(private), "{error}");
    }
    denied.assert_async().await;
}

#[tokio::test]
async fn identifies_throttled_commit_creation_without_retrying() {
    let merge = Merge::new();
    let mut server = mockito::Server::new_async().await;
    let _target = Merge::expect_target(&mut server, merge.remote(), 1).await;
    let throttled = server
        .mock("POST", format!("{ROOT}/commits").as_str())
        .with_status(429)
        .with_header("retry-after", "60")
        .with_header("x-ratelimit-remaining", "0")
        .with_header("x-github-request-id", "invalid-private-id")
        .with_header(
            "x-accepted-github-permissions",
            "contents=private-permission",
        )
        .with_body("private-body")
        .expect(1)
        .create_async()
        .await;

    let error = format!("{:#}", merge.publish(&server).await.unwrap_err());

    assert!(
        error.contains("Create signed commit (POST /repositories/{id}/git/commits)"),
        "{error}"
    );
    assert!(error.contains("HTTP 429"), "{error}");
    assert!(error.contains("retry-after=60"), "{error}");
    assert!(error.contains("x-ratelimit-remaining=0"), "{error}");
    assert!(!error.contains("private"), "{error}");
    throttled.assert_async().await;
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
        "GitHub commit does not match the requested tree, parents, and message"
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

struct Merge {
    dir: TempDir,
    repo: Repository,
    git: LocalIndex,
    base: Oid,
}

impl Merge {
    fn new() -> Self {
        Self::with_base_files(0)
    }

    fn with_base_files(count: usize) -> Self {
        let dir = TempDir::new().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        repo.set_head("refs/heads/topic").unwrap();
        Self::git(dir.path(), &["commit", "--allow-empty", "-m", "head"]);
        Self::git(dir.path(), &["switch", "-c", "integration"]);
        for file in 0..count {
            fs::write(dir.path().join(format!("base-{file}")), file.to_string()).unwrap();
        }
        Self::git(dir.path(), &["add", "."]);
        Self::git(dir.path(), &["commit", "--allow-empty", "-m", "base"]);
        let base = repo.refname_to_id("refs/heads/integration").unwrap();
        Self::git(dir.path(), &["switch", "topic"]);
        Self::git(
            dir.path(),
            &[
                "merge",
                "--no-commit",
                "--no-ff",
                "--no-autostash",
                &base.to_string(),
            ],
        );
        let git = LocalIndex::capture(dir.path()).unwrap();
        Self {
            dir,
            repo,
            git,
            base,
        }
    }

    fn git(workdir: &Path, args: &[&str]) -> String {
        let mut command = vec![
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.autocrlf=false",
        ];
        command.extend_from_slice(args);
        git_output(workdir, &command).unwrap()
    }

    fn remote(&self) -> Value {
        json!({
            "id":"repo", "databaseId":123, "nameWithOwner":"warp/example",
            "branch":{"target":{"oid":self.git.parent.to_string()}},
            "defaultBranchRef":{"name":"main"},
            "pullRequest":{
                "state":"OPEN", "headRepository":{"id":"repo"}, "headRefName":"topic",
                "baseRefName":"integration", "baseRef":{"target":{"oid":self.base.to_string()}},
                "isInMergeQueue":false, "autoMergeRequest":null
            }
        })
    }

    async fn expect_target(server: &mut ServerGuard, remote: Value, reads: usize) -> mockito::Mock {
        server.mock("POST", "/graphql")
            .match_body(Matcher::PartialJson(json!({
                "variables":{"owner":"warp","name":"example","branch":"refs/heads/topic","number":42}
            })))
            .with_body(json!({"data":{"repository":remote}}).to_string())
            .expect(reads)
            .create_async().await
    }

    async fn expect_commit(&self, server: &mut ServerGuard, parents: [Oid; 2]) -> mockito::Mock {
        let tree = self.git.tree.to_string();
        server.mock("POST", format!("{ROOT}/commits").as_str())
            .match_body(Matcher::Json(json!({
                "tree":tree,"parents":[self.git.parent.to_string(),self.base.to_string()],"message":MESSAGE
            })))
            .with_body(json!({
                "sha":CREATED,"tree":{"sha":tree},
                "parents":parents.map(|oid| json!({"sha":oid.to_string()})),
                "message":MESSAGE,"verification":{"verified":true,"reason":"valid"}
            }).to_string())
            .create_async().await
    }

    async fn publish(&self, server: &ServerGuard) -> Result<Oid> {
        Github::new(server.url().parse().unwrap(), "mock-token")
            .unwrap()
            .publish(
                self.dir.path(),
                &self.git,
                "warp",
                "example",
                PublishMode::Merge { pull_request: 42 },
                MESSAGE,
            )
            .await
    }
}

#[tokio::test]
async fn publishes_a_merge_without_reuploading_files_from_its_second_parent() {
    let mut merge = Merge::with_base_files(32);
    fs::write(merge.dir.path().join("resolution"), "resolved").unwrap();
    Merge::git(merge.dir.path(), &["add", "resolution"]);
    merge.git = LocalIndex::capture(merge.dir.path()).unwrap();
    let base_tree = merge.repo.find_commit(merge.base).unwrap().tree_id();
    let mut server = mockito::Server::new_async().await;
    let target = Merge::expect_target(&mut server, merge.remote(), 2).await;
    let blob = server
        .mock("POST", format!("{ROOT}/blobs").as_str())
        .expect(0)
        .create_async()
        .await;
    let tree = server
        .mock("POST", format!("{ROOT}/trees").as_str())
        .match_body(Matcher::Json(json!({
            "base_tree":base_tree.to_string(),
            "tree":[{"path":"resolution","type":"blob","mode":"100644","content":"resolved"}]
        })))
        .with_body(json!({"sha":merge.git.tree.to_string()}).to_string())
        .create_async()
        .await;
    let commit = merge
        .expect_commit(&mut server, [merge.git.parent, merge.base])
        .await;
    let advance = server.mock("POST", "/graphql")
        .match_body(Matcher::PartialJson(json!({"variables":{"input":{
            "repositoryId":"repo","clientMutationId":CREATED,"refUpdates":[{
                "name":"refs/heads/topic","beforeOid":merge.git.parent.to_string(),"afterOid":CREATED,"force":false
            }]
        }}})))
        .with_body(json!({"data":{"updateRefs":{"clientMutationId":CREATED}}}).to_string())
        .create_async().await;

    assert_eq!(merge.publish(&server).await.unwrap().to_string(), CREATED);
    target.assert_async().await;
    blob.assert_async().await;
    tree.assert_async().await;
    commit.assert_async().await;
    advance.assert_async().await;
}

#[tokio::test]
async fn rejects_unsafe_pull_request_targets_before_creating_a_commit() {
    let merge = Merge::new();
    for (pointer, value, reason) in [
        ("/pullRequest/headRepository/id", json!("fork"), "in origin"),
        ("/pullRequest/state", json!("CLOSED"), "not open"),
        (
            "/pullRequest/headRefName",
            json!("other"),
            "local branch must match",
        ),
        (
            "/defaultBranchRef/name",
            json!("topic"),
            "not its base or the default branch",
        ),
        (
            "/pullRequest/isInMergeQueue",
            json!(true),
            "queued or has auto-merge",
        ),
        (
            "/pullRequest/autoMergeRequest",
            json!({}),
            "queued or has auto-merge",
        ),
        (
            "/pullRequest/baseRef/target/oid",
            json!(CREATED),
            "not an ancestor",
        ),
        ("/branch", Value::Null, "no longer exists"),
    ] {
        let mut server = mockito::Server::new_async().await;
        let mut remote = merge.remote();
        *remote.pointer_mut(pointer).unwrap() = value;
        let target = Merge::expect_target(&mut server, remote, 1).await;
        let _compare = server
            .mock(
                "GET",
                format!(
                    "/repositories/123/compare/{}...{CREATED}?per_page=1",
                    merge.base
                )
                .as_str(),
            )
            .with_body(json!({"status":"diverged","behind_by":1}).to_string())
            .create_async()
            .await;
        let commit = server
            .mock("POST", format!("{ROOT}/commits").as_str())
            .expect(0)
            .create_async()
            .await;
        let error = merge.publish(&server).await.unwrap_err();
        assert!(error.to_string().contains(reason), "{pointer}: {error:#}");
        target.assert_async().await;
        commit.assert_async().await;
    }
}

#[tokio::test]
async fn rejects_reordered_merge_parents_without_moving_the_branch() {
    let merge = Merge::new();
    let mut server = mockito::Server::new_async().await;
    let _target = Merge::expect_target(&mut server, merge.remote(), 1).await;
    let _commit = merge
        .expect_commit(&mut server, [merge.base, merge.git.parent])
        .await;
    let advance = server
        .mock("POST", "/graphql")
        .match_body(Matcher::Regex("updateRefs".to_string()))
        .expect(0)
        .create_async()
        .await;
    assert!(
        merge
            .publish(&server)
            .await
            .unwrap_err()
            .to_string()
            .contains("does not match the requested")
    );
    advance.assert_async().await;
}

#[tokio::test]
async fn rejects_a_diverged_base_after_signing_without_moving_the_head() {
    let merge = Merge::new();
    let mut server = mockito::Server::new_async().await;
    let initial = Merge::expect_target(&mut server, merge.remote(), 1).await;
    let mut remote = merge.remote();
    remote["pullRequest"]["baseRef"]["target"]["oid"] = json!(CREATED);
    let current = Merge::expect_target(&mut server, remote, 1).await;
    let compare = server
        .mock(
            "GET",
            format!(
                "/repositories/123/compare/{}...{CREATED}?per_page=1",
                merge.base
            )
            .as_str(),
        )
        .with_status(404)
        .expect(1)
        .create_async()
        .await;
    let _commit = merge
        .expect_commit(&mut server, [merge.git.parent, merge.base])
        .await;
    let advance = server
        .mock("POST", "/graphql")
        .match_body(Matcher::Regex("updateRefs".to_string()))
        .expect(0)
        .create_async()
        .await;
    assert!(
        merge
            .publish(&server)
            .await
            .unwrap_err()
            .to_string()
            .contains("not an ancestor")
    );
    initial.assert_async().await;
    current.assert_async().await;
    compare.assert_async().await;
    advance.assert_async().await;
}

#[tokio::test]
async fn allows_a_fast_forwarded_base_when_creating_a_branch() {
    let staged = Staged::new();
    let mut server = mockito::Server::new_async().await;
    let moved_base = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let snapshot = server
        .mock("POST", "/graphql")
        .match_body(Matcher::PartialJson(json!({
            "variables":{"owner":"warp","name":"example","branch":"refs/heads/topic","base":"refs/heads/main"}
        })))
        .with_body(
            json!({"data":{"repository":{
                "id":"repo","databaseId":123,"nameWithOwner":"warp/example",
                "branch":null,"base":{"target":{"oid":moved_base}}
            }}})
            .to_string(),
        )
        .create_async()
        .await;
    let compare = server
        .mock(
            "GET",
            format!(
                "/repositories/123/compare/{}...{moved_base}?per_page=1",
                staged.git.parent
            )
            .as_str(),
        )
        .with_body(json!({"status":"ahead","behind_by":0}).to_string())
        .expect(1)
        .create_async()
        .await;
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
    snapshot.assert_async().await;
    compare.assert_async().await;
    create.assert_async().await;
}

#[tokio::test]
async fn rejects_create_branch_when_local_head_is_not_in_remote_base() {
    let staged = Staged::new();
    let mut server = mockito::Server::new_async().await;
    let moved_base = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let _snapshot = server
        .mock("POST", "/graphql")
        .with_body(
            json!({"data":{"repository":{
                "id":"repo","databaseId":123,"nameWithOwner":"warp/example",
                "branch":null,"base":{"target":{"oid":moved_base}}
            }}})
            .to_string(),
        )
        .create_async()
        .await;
    let compare = server
        .mock(
            "GET",
            format!(
                "/repositories/123/compare/{}...{moved_base}?per_page=1",
                staged.git.parent
            )
            .as_str(),
        )
        .with_status(404)
        .expect(1)
        .create_async()
        .await;
    let blob = server
        .mock("POST", format!("{ROOT}/blobs").as_str())
        .expect(0)
        .create_async()
        .await;

    let error = staged
        .publish(&server, Some("refs/heads/main"))
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("does not contain local HEAD"), "{error}");
    compare.assert_async().await;
    blob.assert_async().await;
}

#[tokio::test]
async fn allows_a_fast_forwarded_base_before_and_after_merge_signing() {
    let merge = Merge::new();
    let mut server = mockito::Server::new_async().await;
    let base_v1 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let base_v2 = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let mut remote_v1 = merge.remote();
    remote_v1["pullRequest"]["baseRef"]["target"]["oid"] = json!(base_v1);
    let mut remote_v2 = merge.remote();
    remote_v2["pullRequest"]["baseRef"]["target"]["oid"] = json!(base_v2);
    let initial = Merge::expect_target(&mut server, remote_v1, 1).await;
    let current = Merge::expect_target(&mut server, remote_v2, 1).await;
    let compare_v1 = server
        .mock(
            "GET",
            format!(
                "/repositories/123/compare/{}...{base_v1}?per_page=1",
                merge.base
            )
            .as_str(),
        )
        .with_body(json!({"status":"ahead","behind_by":0}).to_string())
        .expect(1)
        .create_async()
        .await;
    let compare_v2 = server
        .mock(
            "GET",
            format!(
                "/repositories/123/compare/{}...{base_v2}?per_page=1",
                merge.base
            )
            .as_str(),
        )
        .with_body(json!({"status":"ahead","behind_by":0}).to_string())
        .expect(1)
        .create_async()
        .await;
    let commit = merge
        .expect_commit(&mut server, [merge.git.parent, merge.base])
        .await;
    let advance = server
        .mock("POST", "/graphql")
        .match_body(Matcher::PartialJson(json!({"variables":{"input":{
            "repositoryId":"repo","clientMutationId":CREATED,"refUpdates":[{
                "name":"refs/heads/topic","beforeOid":merge.git.parent.to_string(),"afterOid":CREATED,"force":false
            }]
        }}})))
        .with_body(json!({"data":{"updateRefs":{"clientMutationId":CREATED}}}).to_string())
        .create_async()
        .await;

    assert_eq!(merge.publish(&server).await.unwrap().to_string(), CREATED);
    initial.assert_async().await;
    current.assert_async().await;
    compare_v1.assert_async().await;
    compare_v2.assert_async().await;
    commit.assert_async().await;
    advance.assert_async().await;
}

#[tokio::test]
async fn merge_skips_blobs_present_in_either_parent_and_uses_smaller_tree_diff() {
    let dir = TempDir::new().unwrap();
    let repo = Repository::init(dir.path()).unwrap();
    repo.set_head("refs/heads/topic").unwrap();
    Merge::git(dir.path(), &["commit", "--allow-empty", "-m", "root"]);
    Merge::git(dir.path(), &["switch", "-c", "integration"]);
    fs::write(dir.path().join("base-only.bin"), b"\x00\x01").unwrap();
    Merge::git(dir.path(), &["add", "."]);
    Merge::git(dir.path(), &["commit", "-m", "base"]);
    let base = repo.refname_to_id("refs/heads/integration").unwrap();
    Merge::git(dir.path(), &["switch", "topic"]);
    for index in 0..4 {
        let subdir = dir.path().join(format!("dir-{index}"));
        fs::create_dir_all(&subdir).unwrap();
        fs::write(subdir.join("pr.bin"), format!("pr-{index}\x00").as_bytes()).unwrap();
    }
    Merge::git(dir.path(), &["add", "."]);
    Merge::git(dir.path(), &["commit", "-m", "head"]);
    Merge::git(
        dir.path(),
        &[
            "merge",
            "--no-commit",
            "--no-ff",
            "--no-autostash",
            &base.to_string(),
        ],
    );
    let git = LocalIndex::capture(dir.path()).unwrap();
    let head_tree = repo.find_commit(git.parent).unwrap().tree_id();
    let base_blob = repo.blob(b"\x00\x01").unwrap().to_string();
    let merge = Merge {
        dir,
        repo,
        git,
        base,
    };

    let mut server = mockito::Server::new_async().await;
    let target = Merge::expect_target(&mut server, merge.remote(), 2).await;
    let blobs = server
        .mock("POST", format!("{ROOT}/blobs").as_str())
        .expect(0)
        .create_async()
        .await;
    // head_tree diff has 1 tree (root) vs merge_tree diff having 5 trees (4 subdirs + root).
    let tree = server
        .mock("POST", format!("{ROOT}/trees").as_str())
        .match_body(Matcher::Json(json!({
            "base_tree": head_tree.to_string(),
            "tree": [{"path":"base-only.bin","type":"blob","mode":"100644","sha":base_blob}]
        })))
        .with_body(json!({"sha":merge.git.tree.to_string()}).to_string())
        .expect(1)
        .create_async()
        .await;
    let commit = merge
        .expect_commit(&mut server, [merge.git.parent, merge.base])
        .await;
    let advance = server
        .mock("POST", "/graphql")
        .match_body(Matcher::PartialJson(json!({"variables":{"input":{
            "repositoryId":"repo","clientMutationId":CREATED,"refUpdates":[{
                "name":"refs/heads/topic","beforeOid":merge.git.parent.to_string(),"afterOid":CREATED,"force":false
            }]
        }}})))
        .with_body(json!({"data":{"updateRefs":{"clientMutationId":CREATED}}}).to_string())
        .create_async()
        .await;

    assert_eq!(merge.publish(&server).await.unwrap().to_string(), CREATED);
    target.assert_async().await;
    blobs.assert_async().await;
    tree.assert_async().await;
    commit.assert_async().await;
    advance.assert_async().await;
}

#[tokio::test]
async fn merge_falls_back_to_representable_parent_diff_without_inferring_remote_blobs() {
    let dir = TempDir::new().unwrap();
    let repo = Repository::init(dir.path()).unwrap();
    let author = Signature::now("Test", "test@example.com").unwrap();
    let empty_tree = repo
        .find_tree(repo.treebuilder(None).unwrap().write().unwrap())
        .unwrap();
    let root = repo
        .commit(
            Some("refs/heads/topic"),
            &author,
            &author,
            "root",
            &empty_tree,
            &[],
        )
        .unwrap();
    let root_commit = repo.find_commit(root).unwrap();

    let bad_blob = repo.blob(b"from-base").unwrap();
    let mut base_builder = repo.treebuilder(None).unwrap();
    base_builder
        .insert(&b"bad-\xff.txt"[..], bad_blob, 0o100644)
        .unwrap();
    let merge_tree_id = base_builder.write().unwrap();
    let merge_tree = repo.find_tree(merge_tree_id).unwrap();
    let base = repo
        .commit(
            Some("refs/heads/integration"),
            &author,
            &author,
            "base",
            &merge_tree,
            &[&root_commit],
        )
        .unwrap();

    let pr_blob = repo.blob(b"\x00\xff").unwrap();
    let mut head_builder = repo.treebuilder(None).unwrap();
    head_builder.insert("pr.bin", pr_blob, 0o100644).unwrap();
    let head_tree = repo.find_tree(head_builder.write().unwrap()).unwrap();
    repo.commit(
        Some("refs/heads/topic"),
        &author,
        &author,
        "head",
        &head_tree,
        &[&root_commit],
    )
    .unwrap();
    repo.set_head("refs/heads/topic").unwrap();

    let resolved_blob = repo.blob(b"\x01\xff").unwrap();
    let mut index = repo.index().unwrap();
    for (path, oid) in [
        (b"bad-\xff.txt".as_slice(), bad_blob),
        (b"pr.bin".as_slice(), pr_blob),
        (b"resolved.bin".as_slice(), resolved_blob),
    ] {
        index
            .add(&git2::IndexEntry {
                ctime: git2::IndexTime::new(0, 0),
                mtime: git2::IndexTime::new(0, 0),
                dev: 0,
                ino: 0,
                mode: 0o100644,
                uid: 0,
                gid: 0,
                file_size: 0,
                id: oid,
                flags: 0,
                flags_extended: 0,
                path: path.to_vec(),
            })
            .unwrap();
    }
    index.write().unwrap();
    fs::write(dir.path().join(".git/MERGE_HEAD"), format!("{base}\n")).unwrap();
    drop((
        empty_tree,
        root_commit,
        base_builder,
        merge_tree,
        head_builder,
        head_tree,
        index,
    ));

    let git = LocalIndex::capture(dir.path()).unwrap();
    let merge = Merge {
        dir,
        repo,
        git,
        base,
    };

    let mut server = mockito::Server::new_async().await;
    let target = Merge::expect_target(&mut server, merge.remote(), 2).await;
    let pr_upload = server
        .mock("POST", format!("{ROOT}/blobs").as_str())
        .match_body(Matcher::Json(json!({"content":"AP8=","encoding":"base64"})))
        .with_body(json!({"sha":pr_blob.to_string()}).to_string())
        .expect(1)
        .create_async()
        .await;
    let resolved_upload = server
        .mock("POST", format!("{ROOT}/blobs").as_str())
        .match_body(Matcher::Json(json!({"content":"Af8=","encoding":"base64"})))
        .with_body(json!({"sha":resolved_blob.to_string()}).to_string())
        .expect(1)
        .create_async()
        .await;
    let tree = server
        .mock("POST", format!("{ROOT}/trees").as_str())
        .match_body(Matcher::Json(json!({
            "base_tree": merge_tree_id.to_string(),
            "tree": [
                {"path":"pr.bin","type":"blob","mode":"100644","sha":pr_blob.to_string()},
                {"path":"resolved.bin","type":"blob","mode":"100644","sha":resolved_blob.to_string()}
            ]
        })))
        .with_body(json!({"sha":merge.git.tree.to_string()}).to_string())
        .expect(1)
        .create_async()
        .await;
    let commit = merge
        .expect_commit(&mut server, [merge.git.parent, merge.base])
        .await;
    let advance = server
        .mock("POST", "/graphql")
        .match_body(Matcher::PartialJson(json!({"variables":{"input":{
            "repositoryId":"repo","clientMutationId":CREATED,"refUpdates":[{
                "name":"refs/heads/topic","beforeOid":merge.git.parent.to_string(),"afterOid":CREATED,"force":false
            }]
        }}})))
        .with_body(json!({"data":{"updateRefs":{"clientMutationId":CREATED}}}).to_string())
        .create_async()
        .await;

    assert_eq!(merge.publish(&server).await.unwrap().to_string(), CREATED);
    target.assert_async().await;
    pr_upload.assert_async().await;
    resolved_upload.assert_async().await;
    tree.assert_async().await;
    commit.assert_async().await;
    advance.assert_async().await;
}

#[tokio::test]
async fn inlines_lf_utf8_blobs_and_uploads_crlf_and_binary_blobs() {
    let dir = TempDir::new().unwrap();
    let repo = Repository::init(dir.path()).unwrap();
    repo.set_head("refs/heads/topic").unwrap();
    Merge::git(dir.path(), &["commit", "--allow-empty", "-m", "parent"]);
    fs::write(dir.path().join("plain.txt"), "hello\nworld\n").unwrap();
    fs::write(dir.path().join("crlf.txt"), "hello\r\n").unwrap();
    fs::write(dir.path().join("bin.dat"), b"\x00\xff").unwrap();
    Merge::git(dir.path(), &["add", "."]);
    let git = LocalIndex::capture(dir.path()).unwrap();
    let parent_tree = repo.find_commit(git.parent).unwrap().tree_id();
    let crlf_oid = repo.blob(b"hello\r\n").unwrap().to_string();
    let bin_oid = repo.blob(b"\x00\xff").unwrap().to_string();

    let mut server = mockito::Server::new_async().await;
    let _snapshot = server
        .mock("POST", "/graphql")
        .with_body(
            json!({"data":{"repository":{
                "id":"repo","databaseId":123,"nameWithOwner":"warp/example",
                "branch":{"target":{"oid":git.parent.to_string()}},
                "base":{"target":{"oid":git.parent.to_string()}}
            }}})
            .to_string(),
        )
        .create_async()
        .await;
    let crlf_blob = server
        .mock("POST", format!("{ROOT}/blobs").as_str())
        .match_body(Matcher::Json(
            json!({"content":"aGVsbG8NCg==","encoding":"base64"}),
        ))
        .with_body(json!({"sha":crlf_oid}).to_string())
        .expect(1)
        .create_async()
        .await;
    let bin_blob = server
        .mock("POST", format!("{ROOT}/blobs").as_str())
        .match_body(Matcher::Json(json!({"content":"AP8=","encoding":"base64"})))
        .with_body(json!({"sha":bin_oid}).to_string())
        .expect(1)
        .create_async()
        .await;
    let tree = server
        .mock("POST", format!("{ROOT}/trees").as_str())
        .match_body(Matcher::Json(json!({
            "base_tree": parent_tree.to_string(),
            "tree": [
                {"path":"bin.dat","mode":"100644","type":"blob","sha":bin_oid},
                {"path":"crlf.txt","mode":"100644","type":"blob","sha":crlf_oid},
                {"path":"plain.txt","mode":"100644","type":"blob","content":"hello\nworld\n"}
            ]
        })))
        .with_body(json!({"sha":git.tree.to_string()}).to_string())
        .expect(1)
        .create_async()
        .await;
    let _commit = server
        .mock("POST", format!("{ROOT}/commits").as_str())
        .with_body(
            json!({
                "sha":CREATED,"tree":{"sha":git.tree.to_string()},
                "parents":[{"sha":git.parent.to_string()}],
                "message":MESSAGE,"verification":{"verified":true,"reason":"valid"}
            })
            .to_string(),
        )
        .create_async()
        .await;
    let _advance = server
        .mock("POST", "/graphql")
        .match_body(Matcher::Regex("updateRefs".into()))
        .with_body(json!({"data":{"updateRefs":{"clientMutationId":CREATED}}}).to_string())
        .create_async()
        .await;

    let oid = Github::new(server.url().parse().unwrap(), "mock-token")
        .unwrap()
        .publish(
            dir.path(),
            &git,
            "warp",
            "example",
            PublishMode::Existing,
            MESSAGE,
        )
        .await
        .unwrap();
    assert_eq!(oid.to_string(), CREATED);
    crlf_blob.assert_async().await;
    bin_blob.assert_async().await;
    tree.assert_async().await;
}

#[test]
fn reconciles_a_merge_without_overwriting_the_worktree() {
    let merge = Merge::new();
    let workdir = merge.dir.path();
    fs::write(workdir.join("local"), "resolved").unwrap();
    git_output(workdir, &["add", "--", "local"]).unwrap();
    let staged = LocalIndex::capture(workdir).unwrap();
    let bare = TempDir::new().unwrap();
    let origin = Repository::init_bare(bare.path()).unwrap();
    let remote_path = bare.path().to_str().unwrap();
    merge.repo.remote("origin", remote_path).unwrap();
    let result = Merge::git(
        workdir,
        &[
            "commit-tree",
            &staged.tree.to_string(),
            "-p",
            &merge.git.parent.to_string(),
            "-p",
            &merge.base.to_string(),
            "-m",
            MESSAGE,
        ],
    );
    let oid = Oid::from_str(result.trim()).unwrap();
    git_output(
        bare.path(),
        &[
            "fetch",
            workdir.to_str().unwrap(),
            &format!("{oid}:refs/heads/topic"),
        ],
    )
    .unwrap();
    assert_eq!(origin.refname_to_id("refs/heads/topic").unwrap(), oid);
    fs::write(workdir.join("local"), "unstaged").unwrap();

    staged.reconcile(workdir, oid).unwrap();
    let local = LocalIndex::capture(workdir).unwrap();
    assert!(local.merge_parent.is_none());
    assert_eq!(local.parent, oid);
    assert_eq!(local.tree, staged.tree);
    assert_eq!(fs::read(workdir.join("local")).unwrap(), b"unstaged");
}
