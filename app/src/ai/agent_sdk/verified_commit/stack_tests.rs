use std::path::Path;

use mockito::{Matcher, Server, ServerGuard};
use serde_json::{Value, json};
use tempfile::TempDir;

use super::*;

const BOT: &str = "123+factory[bot]@users.noreply.github.com";
const SIGNED_LOWER: &str = "1111111111111111111111111111111111111111";
const SIGNED_UPPER: &str = "2222222222222222222222222222222222222222";
const UPPER_MESSAGE: &str = "upper\n\nCo-Authored-By: Example <example@example.com>\n";
const MARKER: &str = "<!-- warp:pr-artifacts-comment start -->\n<!-- warp:attribution start -->\n<!-- warp:attribution end -->\n<!-- warp:pr-artifacts-comment end -->";

struct Stack {
    dir: TempDir,
    plan: Plan,
    tree: String,
}

#[tokio::test]
async fn refuses_an_unsigned_bot_commit_even_with_a_matching_factory_marker() {
    let stack = Stack::new();
    let mut server = Server::new_async().await;
    let mut target = stack.target(0);
    let pull = &mut target["pullRequest"];
    pull["commits"]["nodes"][0]["commit"]["signature"] = Value::Null;
    pull["commits"]["nodes"][0]["commit"]["committer"]["email"] = json!(BOT);
    pull["comments"]["nodes"] = json!([{"body":MARKER,"author":{"databaseId":123}}]);
    stack.mock_target(&mut server, 0, target, 1).await;
    let commit = server
        .mock("POST", "/repositories/123/git/commits")
        .expect(0)
        .create_async()
        .await;

    let error = stack.publish(&server).await.err().unwrap().to_string();
    assert!(error.contains("not verified as bot-authored"), "{error}");
    commit.assert_async().await;
}

impl Stack {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let workdir = dir.path();
        let repo = git2::Repository::init(workdir).unwrap();
        repo.set_head("refs/heads/main").unwrap();
        Self::git(workdir, &["commit", "--allow-empty", "-m", "base"]);
        let base_oid = Self::git(workdir, &["rev-parse", "HEAD"]);
        let tree = Self::git(workdir, &["rev-parse", "HEAD^{tree}"]);
        let commit = |parent: &str, message: &str| {
            Self::git(
                workdir,
                &["commit-tree", &tree, "-p", parent, "-m", message],
            )
        };
        let lower = commit(&base_oid, "lower");
        let upper = commit(&lower, UPPER_MESSAGE);
        let new_base = commit(&base_oid, "updated base");
        let prepared_lower = commit(&new_base, "lower amended");
        let prepared_upper = commit(&prepared_lower, UPPER_MESSAGE);
        let plan = Plan {
            base_branch: "main".into(),
            base_oid: new_base,
            layers: vec![
                Layer {
                    pr: 41,
                    branch: "factory/lower".into(),
                    before: lower,
                    prepared: prepared_lower,
                },
                Layer {
                    pr: 42,
                    branch: "factory/upper".into(),
                    before: upper,
                    prepared: prepared_upper,
                },
            ],
        };
        Self { dir, plan, tree }
    }

    fn git(workdir: &Path, args: &[&str]) -> String {
        let mut command = vec![
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.com",
            "-c",
            "commit.gpgsign=false",
        ];
        command.extend_from_slice(args);
        git_output(workdir, &command).unwrap().trim_end().to_owned()
    }

    fn append(&self, parent: &str, message: &str) -> String {
        Self::git(
            self.dir.path(),
            &["commit-tree", &self.tree, "-p", parent, "-m", message],
        )
    }

    fn target(&self, index: usize) -> Value {
        let layer = &self.plan.layers[index];
        let (base, oid) = if index == 0 {
            (&self.plan.base_branch, &self.plan.base_oid)
        } else {
            let previous = &self.plan.layers[index - 1];
            (&previous.branch, &previous.before)
        };
        let dependents = self
            .plan
            .layers
            .get(index + 1)
            .map(|next| vec![json!({"number":next.pr})])
            .unwrap_or_default();
        let commits = Self::git(
            self.dir.path(),
            &["rev-list", "--reverse", &format!("{oid}..{}", layer.before)],
        );
        let commits: Vec<_> = commits
            .lines()
            .map(|oid| {
                json!({"commit":{
                    "oid":oid,"author":{"email":BOT},"committer":{"email":"noreply@github.com"},
                    "signature":{"isValid":true,"wasSignedByGitHub":true}
                }})
            })
            .collect();
        json!({"id":"repo","databaseId":123,"nameWithOwner":"warp/example",
        "defaultBranchRef":{"name":"main"},
        "heads":{"totalCount":1,"nodes":[{"number":layer.pr}]},
        "dependents":{"totalCount":dependents.len(),"nodes":dependents},
        "pullRequest":{
            "state":"OPEN","headRepository":{"id":"repo"},"headRefName":layer.branch,
            "baseRefName":base,"baseRef":{"target":{"oid":oid}},
            "commits":{"totalCount":commits.len(),"nodes":commits},"isInMergeQueue":false,"autoMergeRequest":null,
            "headRef":{"branchProtectionRule":null,"refUpdateRule":null,"target":{"oid":layer.before}}
        }})
    }

    async fn mock_target(
        &self,
        server: &mut ServerGuard,
        index: usize,
        target: Value,
        reads: usize,
    ) {
        let layer = &self.plan.layers[index];
        server
            .mock("POST", "/graphql")
            .match_body(Matcher::PartialJson(json!({"variables":{
                "owner":"warp","name":"example","pr":layer.pr,"head":layer.branch
            }})))
            .with_body(json!({"data":{"repository":target}}).to_string())
            .expect(reads)
            .create_async()
            .await;
    }

    async fn mock_rules(&self, server: &mut ServerGuard, index: usize, reads: usize) {
        let branch = &self.plan.layers[index].branch;
        let branch = url::form_urlencoded::byte_serialize(branch.as_bytes()).collect::<String>();
        server
            .mock(
                "GET",
                format!("/repos/warp/example/rules/branches/{branch}").as_str(),
            )
            .with_body("[]")
            .expect(reads)
            .create_async()
            .await;
    }

    async fn mock_commits(&self, server: &mut ServerGuard, upper_verified: bool) {
        for (parent, message, sha, verified) in [
            (
                self.plan.base_oid.as_str(),
                "lower amended\n",
                SIGNED_LOWER,
                true,
            ),
            (SIGNED_LOWER, UPPER_MESSAGE, SIGNED_UPPER, upper_verified),
        ] {
            server
                .mock("POST", "/repositories/123/git/commits")
                .match_body(Matcher::Json(json!({
                    "tree":self.tree, "parents":[parent], "message":message
                })))
                .with_body(
                    json!({
                        "sha":sha,"tree":{"sha":self.tree},"parents":[{"sha":parent}],
                        "message":message,"verification":{"verified":verified,"reason":"valid"},
                        "author":{"email":BOT},"committer":{"email":"noreply@github.com"}
                    })
                    .to_string(),
                )
                .create_async()
                .await;
        }
    }

    fn batch(&self) -> Value {
        json!({"input":{"repositoryId":"repo","clientMutationId":SIGNED_UPPER,"refUpdates":[
            {"name":"refs/heads/factory/lower","beforeOid":self.plan.layers[0].before,"afterOid":SIGNED_LOWER,"force":true},
            {"name":"refs/heads/factory/upper","beforeOid":self.plan.layers[1].before,"afterOid":SIGNED_UPPER,"force":true},
            {"name":"refs/heads/main","beforeOid":self.plan.base_oid,"afterOid":self.plan.base_oid,"force":false},
        ]}})
    }

    async fn publish(&self, server: &ServerGuard) -> Result<Vec<RefUpdate>> {
        let github = Github::new(server.url().parse().unwrap(), "mock-token").unwrap();
        let path = self.dir.path();
        publish(
            &github,
            path,
            "warp",
            "example",
            &self.plan,
            &self.plan.prepare(path)?,
        )
        .await
    }
}

#[tokio::test]
async fn reparents_and_signs_each_layer_before_one_exact_head_update() {
    let stack = Stack::new();
    let mut server = Server::new_async().await;
    stack.mock_target(&mut server, 0, stack.target(0), 2).await;
    stack.mock_rules(&mut server, 0, 2).await;
    stack.mock_target(&mut server, 1, stack.target(1), 2).await;
    stack.mock_rules(&mut server, 1, 2).await;
    stack.mock_commits(&mut server, true).await;
    let mutation = server
        .mock("POST", "/graphql")
        .match_body(Matcher::PartialJson(json!({"variables":stack.batch()})))
        .with_body(json!({"data":{"updateRefs":{"clientMutationId":SIGNED_UPPER}}}).to_string())
        .create_async()
        .await;

    let before = Stack::git(stack.dir.path(), &["show-ref"]);
    let result = stack.publish(&server).await.unwrap();
    assert_eq!(
        result
            .iter()
            .map(|item| item.after_oid.as_str())
            .collect::<Vec<_>>(),
        [SIGNED_LOWER, SIGNED_UPPER,]
    );
    assert_eq!(Stack::git(stack.dir.path(), &["show-ref"]), before);
    mutation.assert_async().await;
}

#[tokio::test]
async fn refuses_to_publish_any_ref_when_a_downstream_signature_fails() {
    let stack = Stack::new();
    let mut server = Server::new_async().await;
    for index in 0..2 {
        stack
            .mock_target(&mut server, index, stack.target(index), 1)
            .await;
        stack.mock_rules(&mut server, index, 1).await;
    }
    stack.mock_commits(&mut server, false).await;
    let mutation = server
        .mock("POST", "/graphql")
        .match_body(Matcher::Regex("updateRefs".into()))
        .expect(0)
        .create_async()
        .await;

    assert!(
        stack
            .publish(&server)
            .await
            .err()
            .unwrap()
            .to_string()
            .contains("did not verify")
    );
    mutation.assert_async().await;
}

#[tokio::test]
async fn does_not_retry_or_split_a_rejected_batch() {
    let stack = Stack::new();
    let mut server = Server::new_async().await;
    for index in 0..2 {
        stack
            .mock_target(&mut server, index, stack.target(index), 2)
            .await;
        stack.mock_rules(&mut server, index, 2).await;
    }
    stack.mock_commits(&mut server, true).await;
    let mutation = server
        .mock("POST", "/graphql")
        .match_body(Matcher::PartialJson(json!({"variables":stack.batch()})))
        .with_header("x-github-request-id", "ABCD:1234:ABC12:DEF345:0123ABCD")
        .with_body(r#"{"data":{"updateRefs":{"clientMutationId":"2222222222222222222222222222222222222222"}},"errors":[{"type":"UNPROCESSABLE","message":"private stale-head detail"},{"extensions":{"code":"private extension"}}]}"#)
        .expect(1)
        .create_async()
        .await;

    let error = format!("{:#}", stack.publish(&server).await.err().unwrap());
    assert!(error.contains("inspect all remote heads"), "{error}");
    assert!(error.contains(SIGNED_LOWER) && error.contains(SIGNED_UPPER));
    assert!(error.contains("Update refs (POST /graphql)"), "{error}");
    assert!(error.contains("HTTP 200"), "{error}");
    assert!(error.contains("ABCD:1234:ABC12:DEF345:0123ABCD"), "{error}");
    assert!(error.contains("UNPROCESSABLE"), "{error}");
    assert!(!error.contains("private"), "{error}");
    mutation.assert_async().await;
}

#[tokio::test]
async fn refuses_to_update_refs_if_a_dependent_queues_during_signing() {
    let stack = Stack::new();
    let mut server = Server::new_async().await;
    stack.mock_target(&mut server, 0, stack.target(0), 2).await;
    stack.mock_rules(&mut server, 0, 2).await;
    stack.mock_target(&mut server, 1, stack.target(1), 1).await;
    stack.mock_rules(&mut server, 1, 1).await;
    let mut queued = stack.target(1);
    queued["pullRequest"]["isInMergeQueue"] = json!(true);
    stack.mock_target(&mut server, 1, queued, 1).await;
    stack.mock_commits(&mut server, true).await;
    let mutation = server
        .mock("POST", "/graphql")
        .match_body(Matcher::Regex("updateRefs".into()))
        .expect(0)
        .create_async()
        .await;

    let error = stack.publish(&server).await.err().unwrap().to_string();
    assert!(error.contains("#42 is queued"), "{error}");
    mutation.assert_async().await;
}

#[tokio::test]
async fn refuses_unsafe_remote_stack_targets_before_signing() {
    let stack = Stack::new();
    for (pointer, value, message) in [
        ("/dependents/totalCount", json!(2), "dependency"),
        (
            "/pullRequest/headRepository/id",
            json!("fork"),
            "same-repository",
        ),
        (
            "/pullRequest/headRef/target/oid",
            json!(SIGNED_LOWER),
            "same-repository",
        ),
        ("/pullRequest/isInMergeQueue", json!(true), "queued"),
        (
            "/pullRequest/commits/totalCount",
            json!(2),
            "commit count does not match",
        ),
        (
            "/pullRequest/headRef/branchProtectionRule",
            json!({"id":"rule"}),
            "protected",
        ),
        (
            "/pullRequest/commits/nodes/0/commit/signature/wasSignedByGitHub",
            json!(false),
            "not verified as bot-authored",
        ),
        (
            "/pullRequest/commits/nodes/0/commit/oid",
            json!(SIGNED_LOWER),
            "original commit IDs do not match",
        ),
    ] {
        let mut server = Server::new_async().await;
        let mut target = stack.target(0);
        *target.pointer_mut(pointer).unwrap() = value;
        stack.mock_target(&mut server, 0, target, 1).await;
        let commit = server
            .mock("POST", "/repositories/123/git/commits")
            .expect(0)
            .create_async()
            .await;
        let error = stack.publish(&server).await.err().unwrap().to_string();
        assert!(error.contains(message), "{pointer}: {error}");
        commit.assert_async().await;
    }
}

#[test]
fn rejects_prepared_commits_parented_to_the_old_stack() {
    let mut stack = Stack::new();
    stack.plan.layers[1].prepared = Stack::git(
        stack.dir.path(),
        &[
            "commit-tree",
            &stack.tree,
            "-p",
            &stack.plan.layers[0].before,
            "-m",
            "wrong parent",
        ],
    );
    let error = stack
        .plan
        .prepare(stack.dir.path())
        .err()
        .unwrap()
        .to_string();
    assert!(error.contains("planned parent"), "{error}");
}

#[tokio::test]
async fn publishes_every_commit_in_a_three_layer_stack() {
    const MIDDLE_TIP: &str = "4444444444444444444444444444444444444444";
    const TOP_TIP: &str = "7777777777777777777777777777777777777777";
    const MIDDLE_MESSAGE: &str = "middle third\n\nCo-authored-by: Human <human@example.com>\n";
    let mut stack = Stack::new();
    let before = stack.append(&stack.plan.layers[1].before, "middle second");
    let prepared = stack.append(&stack.plan.layers[1].prepared, "middle second");
    stack.plan.layers[1].before = stack.append(&before, MIDDLE_MESSAGE);
    stack.plan.layers[1].prepared = stack.append(&prepared, MIDDLE_MESSAGE);
    let mut before = stack.plan.layers[1].before.clone();
    let mut prepared = stack.plan.layers[1].prepared.clone();
    for message in ["top first", "top second", "top third"] {
        before = stack.append(&before, message);
        prepared = stack.append(&prepared, message);
    }
    stack.plan.layers.push(Layer {
        pr: 43,
        branch: "factory/top".into(),
        before,
        prepared,
    });

    let mut server = Server::new_async().await;
    for index in 0..3 {
        stack
            .mock_target(&mut server, index, stack.target(index), 2)
            .await;
        stack.mock_rules(&mut server, index, 2).await;
    }
    for (parent, message, sha) in [
        (
            stack.plan.base_oid.as_str(),
            "lower amended\n",
            SIGNED_LOWER,
        ),
        (SIGNED_LOWER, UPPER_MESSAGE, SIGNED_UPPER),
        (
            SIGNED_UPPER,
            "middle second\n",
            "3333333333333333333333333333333333333333",
        ),
        (
            "3333333333333333333333333333333333333333",
            MIDDLE_MESSAGE,
            MIDDLE_TIP,
        ),
        (
            MIDDLE_TIP,
            "top first\n",
            "5555555555555555555555555555555555555555",
        ),
        (
            "5555555555555555555555555555555555555555",
            "top second\n",
            "6666666666666666666666666666666666666666",
        ),
        (
            "6666666666666666666666666666666666666666",
            "top third\n",
            TOP_TIP,
        ),
    ] {
        server.mock("POST", "/repositories/123/git/commits")
            .match_body(Matcher::Json(json!({"tree":stack.tree,"parents":[parent],"message":message})))
            .with_body(json!({
                "sha":sha,"tree":{"sha":stack.tree},"parents":[{"sha":parent}],"message":message,
                "verification":{"verified":true,"reason":"valid"},
                "author":{"email":BOT},"committer":{"email":"noreply@github.com"}
            }).to_string())
            .create_async().await;
    }
    let mutation = server.mock("POST", "/graphql")
        .match_body(Matcher::PartialJson(json!({"variables":{"input":{
            "repositoryId":"repo","clientMutationId":TOP_TIP,"refUpdates":[
                {"name":"refs/heads/factory/lower","beforeOid":stack.plan.layers[0].before,"afterOid":SIGNED_LOWER,"force":true},
                {"name":"refs/heads/factory/upper","beforeOid":stack.plan.layers[1].before,"afterOid":MIDDLE_TIP,"force":true},
                {"name":"refs/heads/factory/top","beforeOid":stack.plan.layers[2].before,"afterOid":TOP_TIP,"force":true},
                {"name":"refs/heads/main","beforeOid":stack.plan.base_oid,"afterOid":stack.plan.base_oid,"force":false},
            ]
        }}})))
        .with_body(json!({"data":{"updateRefs":{"clientMutationId":TOP_TIP}}}).to_string())
        .create_async().await;

    let updates = stack.publish(&server).await.unwrap();
    assert_eq!(
        updates
            .iter()
            .map(|update| update.after_oid.as_str())
            .collect::<Vec<_>>(),
        [SIGNED_LOWER, MIDDLE_TIP, TOP_TIP]
    );
    mutation.assert_async().await;
}

#[tokio::test]
async fn refuses_a_human_original_behind_a_verified_bot_tip_before_signing_any_layer() {
    let mut stack = Stack::new();
    let human = stack.append(&stack.plan.layers[1].before, "human edit");
    let prepared = stack.append(&stack.plan.layers[1].prepared, "human edit");
    stack.plan.layers[1].before = stack.append(&human, "bot tip");
    stack.plan.layers[1].prepared = stack.append(&prepared, "bot tip");

    let mut server = Server::new_async().await;
    stack.mock_target(&mut server, 0, stack.target(0), 1).await;
    stack.mock_rules(&mut server, 0, 1).await;
    let mut target = stack.target(1);
    target["pullRequest"]["commits"]["nodes"][1]["commit"]["author"]["email"] =
        json!("human@example.com");
    stack.mock_target(&mut server, 1, target, 1).await;
    let writes = server
        .mock("POST", Matcher::Regex("/repositories/123/git/".into()))
        .expect(0)
        .create_async()
        .await;
    let mutation = server
        .mock("POST", "/graphql")
        .match_body(Matcher::Regex("updateRefs".into()))
        .expect(0)
        .create_async()
        .await;

    let error = stack.publish(&server).await.err().unwrap().to_string();
    assert!(
        error.contains(&format!(
            "#42 commit {human} is not verified as bot-authored"
        )),
        "{error}"
    );
    writes.assert_async().await;
    mutation.assert_async().await;
}

#[test]
fn rejects_a_prepared_layer_that_drops_an_original_commit() {
    let mut stack = Stack::new();
    stack.plan.layers[1].before =
        stack.append(&stack.plan.layers[1].before, "second original commit");

    let error = stack
        .plan
        .prepare(stack.dir.path())
        .err()
        .unwrap()
        .to_string();
    assert!(
        error.contains("#42 needs one prepared commit per original commit"),
        "{error}"
    );
}
