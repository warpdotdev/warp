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
                    base_branch: None,
                },
                Layer {
                    pr: 42,
                    branch: "factory/upper".into(),
                    before: upper,
                    prepared: prepared_upper,
                    base_branch: None,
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

    fn effective_base(&self, index: usize) -> (&str, &str) {
        let layer = &self.plan.layers[index];
        let base_name = match &layer.base_branch {
            Some(explicit) => explicit.as_str(),
            None if index == 0 => self.plan.base_branch.as_str(),
            None => self.plan.layers[index - 1].branch.as_str(),
        };
        if base_name == self.plan.base_branch {
            (base_name, self.plan.base_oid.as_str())
        } else {
            let parent = self
                .plan
                .layers
                .iter()
                .find(|candidate| candidate.branch == base_name)
                .unwrap();
            (parent.branch.as_str(), parent.before.as_str())
        }
    }

    fn target(&self, index: usize) -> Value {
        let layer = &self.plan.layers[index];
        let (base, oid) = self.effective_base(index);
        let dependents: Vec<_> = self
            .plan
            .layers
            .iter()
            .enumerate()
            .filter(|(other_index, _)| {
                *other_index != index && self.effective_base(*other_index).0 == layer.branch
            })
            .map(|(_, other)| json!({"number": other.pr}))
            .collect();
        let commits = Self::git(
            self.dir.path(),
            &[
                "rev-list",
                "--topo-order",
                "--reverse",
                &format!("{oid}..{}", layer.before),
            ],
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
            {"name":format!("refs/heads/{}", self.plan.layers[0].branch),"beforeOid":self.plan.layers[0].before,"afterOid":SIGNED_LOWER,"force":true},
            {"name":format!("refs/heads/{}", self.plan.layers[1].branch),"beforeOid":self.plan.layers[1].before,"afterOid":SIGNED_UPPER,"force":true},
        ]}})
    }

    async fn publish(&self, server: &ServerGuard) -> Result<Vec<RefUpdate>> {
        self.publish_with_reauthor(server, false).await
    }

    async fn publish_with_reauthor(
        &self,
        server: &ServerGuard,
        allow_reauthor: bool,
    ) -> Result<Vec<RefUpdate>> {
        let github = Github::new(server.url().parse().unwrap(), "mock-token").unwrap();
        let path = self.dir.path();
        publish(
            &github,
            path,
            "warp",
            "example",
            &self.plan,
            &self.plan.prepare(path)?,
            allow_reauthor,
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
            json!({
                "allowsForcePushes":false,
                "lockBranch":false,
                "restrictsPushes":false,
                "requiresApprovingReviews":false,
                "requiresStatusChecks":false
            }),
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
        base_branch: None,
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
fn rejects_a_prepared_layer_with_no_commits() {
    let mut stack = Stack::new();
    stack.plan.layers[1].prepared = stack.plan.layers[0].prepared.clone();

    let error = stack
        .plan
        .prepare(stack.dir.path())
        .err()
        .unwrap()
        .to_string();
    assert!(
        error.contains("#42 must have at least one prepared commit"),
        "{error}"
    );
}

#[tokio::test]
async fn squashes_multiple_verified_commits_per_layer() {
    let mut stack = Stack::new();
    // Squash 3 original commits down to 1 prepared commit in each stacked PR.
    let c2 = stack.append(&stack.plan.layers[0].before, "lower second");
    let c3 = stack.append(&c2, "lower third");
    stack.plan.layers[0].before = c3.clone();
    let u1 = stack.append(&c3, "upper first");
    let u2 = stack.append(&u1, "upper second");
    stack.plan.layers[1].before = stack.append(&u2, "upper third");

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
        .with_body(json!({"data":{"updateRefs":{"clientMutationId":SIGNED_UPPER}}}).to_string())
        .create_async()
        .await;

    let updates = stack.publish(&server).await.unwrap();
    assert_eq!(updates.len(), 2);
    assert_eq!(updates[0].after_oid, SIGNED_LOWER);
    assert_eq!(updates[1].after_oid, SIGNED_UPPER);
    mutation.assert_async().await;
}

#[tokio::test]
async fn drops_squash_merged_parent_commits_when_rewriting_child_only() {
    let dir = TempDir::new().unwrap();
    let workdir = dir.path();
    let repo = git2::Repository::init(workdir).unwrap();
    repo.set_head("refs/heads/main").unwrap();
    Stack::git(workdir, &["commit", "--allow-empty", "-m", "d0"]);
    let d0 = Stack::git(workdir, &["rev-parse", "HEAD"]);
    let tree = Stack::git(workdir, &["rev-parse", "HEAD^{tree}"]);
    let p1 = Stack::git(
        workdir,
        &["commit-tree", &tree, "-p", &d0, "-m", "parent 1"],
    );
    let p2 = Stack::git(
        workdir,
        &["commit-tree", &tree, "-p", &p1, "-m", "parent 2"],
    );
    let c1 = Stack::git(workdir, &["commit-tree", &tree, "-p", &p2, "-m", "child 1"]);
    let c2 = Stack::git(workdir, &["commit-tree", &tree, "-p", &c1, "-m", "child 2"]);
    let squash_on_main = Stack::git(
        workdir,
        &["commit-tree", &tree, "-p", &d0, "-m", "parent (#41)"],
    );
    let prepared = Stack::git(
        workdir,
        &[
            "commit-tree",
            &tree,
            "-p",
            &squash_on_main,
            "-m",
            "child rebased",
        ],
    );
    let stack = Stack {
        dir,
        plan: Plan {
            base_branch: "main".into(),
            base_oid: squash_on_main.clone(),
            layers: vec![Layer {
                pr: 42,
                branch: "feature/child".into(),
                before: c2.clone(),
                prepared,
                base_branch: None,
            }],
        },
        tree: tree.clone(),
    };

    let mut server = Server::new_async().await;
    let target = stack.target(0);
    assert_eq!(target["pullRequest"]["commits"]["totalCount"], 4);
    stack.mock_target(&mut server, 0, target, 2).await;
    stack.mock_rules(&mut server, 0, 2).await;
    let commit = server
        .mock("POST", "/repositories/123/git/commits")
        .match_body(Matcher::Json(json!({
            "tree": tree,
            "parents": [squash_on_main],
            "message": "child rebased\n"
        })))
        .with_body(
            json!({
                "sha":SIGNED_LOWER,"tree":{"sha":tree},"parents":[{"sha":squash_on_main}],
                "message":"child rebased\n","verification":{"verified":true,"reason":"valid"},
                "author":{"email":BOT},"committer":{"email":"noreply@github.com"}
            })
            .to_string(),
        )
        .expect(1)
        .create_async()
        .await;
    let mutation = server
        .mock("POST", "/graphql")
        .match_body(Matcher::PartialJson(json!({"variables":{"input":{
            "repositoryId":"repo","clientMutationId":SIGNED_LOWER,"refUpdates":[
                {"name":"refs/heads/feature/child","beforeOid":c2,"afterOid":SIGNED_LOWER,"force":true}
            ]
        }}})))
        .with_body(json!({"data":{"updateRefs":{"clientMutationId":SIGNED_LOWER}}}).to_string())
        .expect(1)
        .create_async()
        .await;

    let updates = stack.publish(&server).await.unwrap();
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].after_oid, SIGNED_LOWER);
    commit.assert_async().await;
    mutation.assert_async().await;
}

#[tokio::test]
async fn rewrites_a_pr_whose_original_history_includes_a_verified_merge_commit() {
    let dir = TempDir::new().unwrap();
    let workdir = dir.path();
    let repo = git2::Repository::init(workdir).unwrap();
    repo.set_head("refs/heads/main").unwrap();
    Stack::git(workdir, &["commit", "--allow-empty", "-m", "d0"]);
    let d0 = Stack::git(workdir, &["rev-parse", "HEAD"]);
    let tree = Stack::git(workdir, &["rev-parse", "HEAD^{tree}"]);
    let d1 = Stack::git(workdir, &["commit-tree", &tree, "-p", &d0, "-m", "d1"]);
    let d2 = Stack::git(workdir, &["commit-tree", &tree, "-p", &d1, "-m", "d2"]);
    let c1 = Stack::git(workdir, &["commit-tree", &tree, "-p", &d0, "-m", "pr 1"]);
    // Simulate a previous `--merge-pr` merge of d1 into c1.
    let merge = Stack::git(
        workdir,
        &["commit-tree", &tree, "-p", &c1, "-p", &d1, "-m", "sync"],
    );
    let c2 = Stack::git(workdir, &["commit-tree", &tree, "-p", &merge, "-m", "pr 2"]);
    let prepared = Stack::git(
        workdir,
        &["commit-tree", &tree, "-p", &d2, "-m", "clean rebase"],
    );
    let stack = Stack {
        dir,
        plan: Plan {
            base_branch: "main".into(),
            base_oid: d2.clone(),
            layers: vec![Layer {
                pr: 55,
                branch: "feature/merged-sync".into(),
                before: c2.clone(),
                prepared,
                base_branch: None,
            }],
        },
        tree: tree.clone(),
    };

    let mut server = Server::new_async().await;
    let target = stack.target(0);
    assert_eq!(target["pullRequest"]["commits"]["totalCount"], 3);
    stack.mock_target(&mut server, 0, target, 2).await;
    stack.mock_rules(&mut server, 0, 2).await;
    let commit = server
        .mock("POST", "/repositories/123/git/commits")
        .match_body(Matcher::Json(json!({
            "tree": tree,
            "parents": [d2],
            "message": "clean rebase\n"
        })))
        .with_body(
            json!({
                "sha":SIGNED_LOWER,"tree":{"sha":tree},"parents":[{"sha":d2}],
                "message":"clean rebase\n","verification":{"verified":true,"reason":"valid"},
                "author":{"email":BOT},"committer":{"email":"noreply@github.com"}
            })
            .to_string(),
        )
        .expect(1)
        .create_async()
        .await;
    let mutation = server
        .mock("POST", "/graphql")
        .match_body(Matcher::PartialJson(json!({"variables":{"input":{
            "repositoryId":"repo","clientMutationId":SIGNED_LOWER,"refUpdates":[
                {"name":"refs/heads/feature/merged-sync","beforeOid":c2,"afterOid":SIGNED_LOWER,"force":true}
            ]
        }}})))
        .with_body(json!({"data":{"updateRefs":{"clientMutationId":SIGNED_LOWER}}}).to_string())
        .expect(1)
        .create_async()
        .await;

    let updates = stack.publish(&server).await.unwrap();
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].after_oid, SIGNED_LOWER);
    commit.assert_async().await;
    mutation.assert_async().await;
}

#[tokio::test]
async fn rewrites_merge_original_keeping_merge_only_blob_in_blobless_clone() {
    let source = TempDir::new().unwrap();
    let origin = git2::Repository::init_bare(source.path()).unwrap();
    origin.set_head("refs/heads/main").unwrap();
    origin
        .config()
        .unwrap()
        .set_bool("uploadpack.allowFilter", true)
        .unwrap();
    let author = git2::Signature::now("Fixture", "fixture@example.com").unwrap();

    let empty_tree = origin
        .find_tree(origin.treebuilder(None).unwrap().write().unwrap())
        .unwrap();
    let d0_oid = origin
        .commit(
            Some("refs/heads/main"),
            &author,
            &author,
            "d0",
            &empty_tree,
            &[],
        )
        .unwrap();
    let d0 = origin.find_commit(d0_oid).unwrap();

    let base_blob = origin.blob(b"base\n").unwrap();
    let mut d1_builder = origin.treebuilder(None).unwrap();
    d1_builder.insert("base.txt", base_blob, 0o100644).unwrap();
    let d1_tree = origin.find_tree(d1_builder.write().unwrap()).unwrap();
    let d1_oid = origin
        .commit(
            Some("refs/heads/main"),
            &author,
            &author,
            "d1",
            &d1_tree,
            &[&d0],
        )
        .unwrap();
    let d1 = origin.find_commit(d1_oid).unwrap();

    let d2_blob = origin.blob(b"d2\n").unwrap();
    let mut d2_builder = origin.treebuilder(Some(&d1_tree)).unwrap();
    d2_builder.insert("other.txt", d2_blob, 0o100644).unwrap();
    let d2_tree_id = d2_builder.write().unwrap();
    let d2_tree = origin.find_tree(d2_tree_id).unwrap();
    let d2_oid = origin
        .commit(
            Some("refs/heads/main"),
            &author,
            &author,
            "d2",
            &d2_tree,
            &[&d1],
        )
        .unwrap();
    let d2 = origin.find_commit(d2_oid).unwrap();

    let pr_blob = origin.blob(b"\x00\xffpr").unwrap();
    let mut c1_builder = origin.treebuilder(None).unwrap();
    c1_builder.insert("pr.bin", pr_blob, 0o100644).unwrap();
    let c1_tree = origin.find_tree(c1_builder.write().unwrap()).unwrap();
    let c1_oid = origin
        .commit(None, &author, &author, "pr 1", &c1_tree, &[&d0])
        .unwrap();
    let c1 = origin.find_commit(c1_oid).unwrap();

    let conflict_blob = origin.blob(b"\x00\xffmerge-only").unwrap();
    let mut merge_builder = origin.treebuilder(Some(&d1_tree)).unwrap();
    merge_builder.insert("pr.bin", pr_blob, 0o100644).unwrap();
    merge_builder
        .insert("conflict.bin", conflict_blob, 0o100644)
        .unwrap();
    let merge_tree = origin.find_tree(merge_builder.write().unwrap()).unwrap();
    let merge_oid = origin
        .commit(
            Some("refs/heads/feature/merged-sync"),
            &author,
            &author,
            "sync",
            &merge_tree,
            &[&c1, &d1],
        )
        .unwrap();

    let mut prepared_builder = origin.treebuilder(Some(&d2_tree)).unwrap();
    prepared_builder
        .insert("pr.bin", pr_blob, 0o100644)
        .unwrap();
    prepared_builder
        .insert("conflict.bin", conflict_blob, 0o100644)
        .unwrap();
    let prepared_tree_id = prepared_builder.write().unwrap();
    let prepared_tree = origin.find_tree(prepared_tree_id).unwrap();
    let prepared_oid = origin
        .commit(
            Some("refs/heads/prepared"),
            &author,
            &author,
            "rebased keeping conflict resolution",
            &prepared_tree,
            &[&d2],
        )
        .unwrap();

    drop((
        empty_tree,
        d0,
        d1_builder,
        d1_tree,
        d1,
        d2_builder,
        d2_tree,
        d2,
        c1_builder,
        c1_tree,
        c1,
        merge_builder,
        merge_tree,
        prepared_builder,
        prepared_tree,
    ));
    drop(origin);

    let checkout = TempDir::new().unwrap();
    let workdir = checkout.path();
    let url = url::Url::from_directory_path(source.path()).unwrap();
    let output = command::blocking::Command::new("git")
        .args(["clone", "--filter=blob:none", "--no-checkout", url.as_str()])
        .arg(workdir)
        .env("GIT_ALLOW_PROTOCOL", "file")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    // Remove the local origin so any lazy blob fetch fails immediately.
    drop(source);
    assert!(git_bytes(workdir, &["cat-file", "-s", &conflict_blob.to_string()]).is_err());

    let stack = Stack {
        dir: checkout,
        plan: Plan {
            base_branch: "main".into(),
            base_oid: d2_oid.to_string(),
            layers: vec![Layer {
                pr: 57,
                branch: "feature/merged-sync".into(),
                before: merge_oid.to_string(),
                prepared: prepared_oid.to_string(),
                base_branch: None,
            }],
        },
        tree: prepared_tree_id.to_string(),
    };

    let mut server = Server::new_async().await;
    let target = stack.target(0);
    assert_eq!(target["pullRequest"]["commits"]["totalCount"], 2);
    stack.mock_target(&mut server, 0, target, 2).await;
    stack.mock_rules(&mut server, 0, 2).await;
    let blobs = server
        .mock("POST", "/repositories/123/git/blobs")
        .expect(0)
        .create_async()
        .await;
    let tree = server
        .mock("POST", "/repositories/123/git/trees")
        .match_body(Matcher::Json(json!({
            "base_tree": d2_tree_id.to_string(),
            "tree": [
                {"path":"conflict.bin","mode":"100644","type":"blob","sha":conflict_blob.to_string()},
                {"path":"pr.bin","mode":"100644","type":"blob","sha":pr_blob.to_string()}
            ]
        })))
        .with_body(json!({"sha":prepared_tree_id.to_string()}).to_string())
        .expect(1)
        .create_async()
        .await;
    let commit = server
        .mock("POST", "/repositories/123/git/commits")
        .match_body(Matcher::Json(json!({
            "tree": prepared_tree_id.to_string(),
            "parents": [d2_oid.to_string()],
            "message": "rebased keeping conflict resolution"
        })))
        .with_body(
            json!({
                "sha":SIGNED_LOWER,"tree":{"sha":prepared_tree_id.to_string()},
                "parents":[{"sha":d2_oid.to_string()}],
                "message":"rebased keeping conflict resolution",
                "verification":{"verified":true,"reason":"valid"},
                "author":{"email":BOT},"committer":{"email":"noreply@github.com"}
            })
            .to_string(),
        )
        .expect(1)
        .create_async()
        .await;
    let mutation = server
        .mock("POST", "/graphql")
        .match_body(Matcher::PartialJson(json!({"variables":{"input":{
            "repositoryId":"repo","clientMutationId":SIGNED_LOWER,"refUpdates":[
                {"name":"refs/heads/feature/merged-sync","beforeOid":merge_oid.to_string(),"afterOid":SIGNED_LOWER,"force":true}
            ]
        }}})))
        .with_body(json!({"data":{"updateRefs":{"clientMutationId":SIGNED_LOWER}}}).to_string())
        .expect(1)
        .create_async()
        .await;

    let updates = stack.publish(&server).await.unwrap();
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].after_oid, SIGNED_LOWER);
    blobs.assert_async().await;
    tree.assert_async().await;
    commit.assert_async().await;
    mutation.assert_async().await;
}

#[tokio::test]
async fn refuses_a_human_commit_hidden_behind_a_merge_commit() {
    let dir = TempDir::new().unwrap();
    let workdir = dir.path();
    let repo = git2::Repository::init(workdir).unwrap();
    repo.set_head("refs/heads/main").unwrap();
    Stack::git(workdir, &["commit", "--allow-empty", "-m", "d0"]);
    let d0 = Stack::git(workdir, &["rev-parse", "HEAD"]);
    let tree = Stack::git(workdir, &["rev-parse", "HEAD^{tree}"]);
    let d1 = Stack::git(workdir, &["commit-tree", &tree, "-p", &d0, "-m", "d1"]);
    let side_human = Stack::git(
        workdir,
        &["commit-tree", &tree, "-p", &d0, "-m", "human side branch"],
    );
    let c1 = Stack::git(workdir, &["commit-tree", &tree, "-p", &d0, "-m", "bot 1"]);
    let merge = Stack::git(
        workdir,
        &[
            "commit-tree",
            &tree,
            "-p",
            &c1,
            "-p",
            &side_human,
            "-m",
            "bot merge",
        ],
    );
    let prepared = Stack::git(workdir, &["commit-tree", &tree, "-p", &d1, "-m", "rebased"]);
    let stack = Stack {
        dir,
        plan: Plan {
            base_branch: "main".into(),
            base_oid: d1,
            layers: vec![Layer {
                pr: 56,
                branch: "feature/merged-human".into(),
                before: merge,
                prepared,
                base_branch: None,
            }],
        },
        tree,
    };

    let mut server = Server::new_async().await;
    let mut target = stack.target(0);
    for node in target["pullRequest"]["commits"]["nodes"]
        .as_array_mut()
        .unwrap()
    {
        if node["commit"]["oid"] == side_human {
            node["commit"]["author"]["email"] = json!("human@example.com");
        }
    }
    stack.mock_target(&mut server, 0, target, 1).await;
    let commits = server
        .mock("POST", "/repositories/123/git/commits")
        .expect(0)
        .create_async()
        .await;

    let error = stack.publish(&server).await.err().unwrap().to_string();
    assert!(
        error.contains(&format!(
            "#56 commit {side_human} is not verified as bot-authored"
        )),
        "{error}"
    );
    commits.assert_async().await;
}

#[tokio::test]
async fn rewrites_a_branching_dag_stack_atomically() {
    const SIGNED_SIBLING: &str = "3333333333333333333333333333333333333333";
    let mut stack = Stack::new();
    let sibling_before = stack.append(&stack.plan.layers[0].before, "sibling branch");
    let sibling_prepared = stack.append(&stack.plan.layers[0].prepared, "sibling branch");
    stack.plan.layers.push(Layer {
        pr: 43,
        branch: "feature/sibling".into(),
        before: sibling_before.clone(),
        prepared: sibling_prepared,
        base_branch: Some(stack.plan.layers[0].branch.clone()),
    });

    let mut server = Server::new_async().await;
    for index in 0..3 {
        stack
            .mock_target(&mut server, index, stack.target(index), 2)
            .await;
        stack.mock_rules(&mut server, index, 2).await;
    }
    stack.mock_commits(&mut server, true).await;
    let sibling_commit = server
        .mock("POST", "/repositories/123/git/commits")
        .match_body(Matcher::Json(json!({
            "tree": stack.tree,
            "parents": [SIGNED_LOWER],
            "message": "sibling branch\n"
        })))
        .with_body(
            json!({
                "sha":SIGNED_SIBLING,"tree":{"sha":stack.tree},"parents":[{"sha":SIGNED_LOWER}],
                "message":"sibling branch\n","verification":{"verified":true,"reason":"valid"},
                "author":{"email":BOT},"committer":{"email":"noreply@github.com"}
            })
            .to_string(),
        )
        .expect(1)
        .create_async()
        .await;
    let mutation = server
        .mock("POST", "/graphql")
        .match_body(Matcher::PartialJson(json!({"variables":{"input":{
            "repositoryId":"repo","clientMutationId":SIGNED_SIBLING,"refUpdates":[
                {"name":"refs/heads/factory/lower","beforeOid":stack.plan.layers[0].before,"afterOid":SIGNED_LOWER,"force":true},
                {"name":"refs/heads/factory/upper","beforeOid":stack.plan.layers[1].before,"afterOid":SIGNED_UPPER,"force":true},
                {"name":"refs/heads/feature/sibling","beforeOid":sibling_before,"afterOid":SIGNED_SIBLING,"force":true}
            ]
        }}})))
        .with_body(json!({"data":{"updateRefs":{"clientMutationId":SIGNED_SIBLING}}}).to_string())
        .expect(1)
        .create_async()
        .await;

    let updates = stack.publish(&server).await.unwrap();
    assert_eq!(
        updates
            .iter()
            .map(|update| update.after_oid.as_str())
            .collect::<Vec<_>>(),
        [SIGNED_LOWER, SIGNED_UPPER, SIGNED_SIBLING]
    );
    sibling_commit.assert_async().await;
    mutation.assert_async().await;
}

#[tokio::test]
async fn rejects_a_branching_stack_that_omits_a_sibling_dependent() {
    let stack = Stack::new();
    let mut server = Server::new_async().await;
    let mut target = stack.target(0);
    target["dependents"] = json!({"totalCount": 2, "nodes": [{"number": 42}, {"number": 43}]});
    stack.mock_target(&mut server, 0, target, 1).await;
    let commits = server
        .mock("POST", "/repositories/123/git/commits")
        .expect(0)
        .create_async()
        .await;

    let error = stack.publish(&server).await.err().unwrap().to_string();
    assert!(error.contains("open PR dependency"), "{error}");
    commits.assert_async().await;
}

#[test]
fn rejects_dag_layer_referencing_a_later_or_unknown_base_branch() {
    let mut stack = Stack::new();
    stack.plan.layers[0].base_branch = Some("factory/upper".into());
    let error = stack
        .plan
        .prepare(stack.dir.path())
        .err()
        .unwrap()
        .to_string();
    assert!(error.contains("must appear in an earlier layer"), "{error}");
}

#[tokio::test]
async fn allows_non_factory_branches_and_benign_signature_rulesets() {
    let mut stack = Stack::new();
    stack.plan.layers[0].branch = "jlloyd/rev-1234-lower".into();
    stack.plan.layers[1].branch = "feature/upper".into();
    let mut server = Server::new_async().await;
    for index in 0..2 {
        let mut target = stack.target(index);
        target["pullRequest"]["headRef"]["branchProtectionRule"] = json!({
            "allowsForcePushes": true,
            "lockBranch": false,
            "restrictsPushes": false,
            "requiresApprovingReviews": false,
            "requiresStatusChecks": false
        });
        target["pullRequest"]["headRef"]["refUpdateRule"] = json!({
            "allowsForcePushes": true,
            "requiredApprovingReviewCount": null,
            "requiredStatusCheckContexts": null,
            "viewerCanPush": true
        });
        stack.mock_target(&mut server, index, target, 2).await;
        let branch =
            url::form_urlencoded::byte_serialize(stack.plan.layers[index].branch.as_bytes())
                .collect::<String>();
        server
            .mock(
                "GET",
                format!("/repos/warp/example/rules/branches/{branch}").as_str(),
            )
            .with_body(
                json!([
                    {"type":"required_signatures"},
                    {"type":"required_linear_history"},
                    {"type":"commit_message_pattern"}
                ])
                .to_string(),
            )
            .expect(2)
            .create_async()
            .await;
    }
    stack.mock_commits(&mut server, true).await;
    let mutation = server
        .mock("POST", "/graphql")
        .match_body(Matcher::PartialJson(json!({"variables":stack.batch()})))
        .with_body(json!({"data":{"updateRefs":{"clientMutationId":SIGNED_UPPER}}}).to_string())
        .create_async()
        .await;

    let result = stack.publish(&server).await.unwrap();
    assert_eq!(result.len(), 2);
    assert_eq!(result[0].name, "refs/heads/jlloyd/rev-1234-lower");
    assert_eq!(result[1].name, "refs/heads/feature/upper");
    mutation.assert_async().await;
}

#[tokio::test]
async fn rejects_rewrite_blocking_branch_ruleset_before_signing() {
    let stack = Stack::new();
    let mut server = Server::new_async().await;
    stack.mock_target(&mut server, 0, stack.target(0), 1).await;
    let branch = url::form_urlencoded::byte_serialize(stack.plan.layers[0].branch.as_bytes())
        .collect::<String>();
    server
        .mock(
            "GET",
            format!("/repos/warp/example/rules/branches/{branch}").as_str(),
        )
        .with_body(json!([{"type":"required_signatures"},{"type":"non_fast_forward"}]).to_string())
        .expect(1)
        .create_async()
        .await;
    let commit = server
        .mock("POST", "/repositories/123/git/commits")
        .expect(0)
        .create_async()
        .await;

    let error = stack.publish(&server).await.err().unwrap().to_string();
    assert!(
        error.contains("rewrite-blocking branch rule: non_fast_forward"),
        "{error}"
    );
    commit.assert_async().await;
}

#[tokio::test]
async fn allows_base_branch_to_advance_before_and_during_stack_rewrite() {
    let stack = Stack::new();
    let mut server = Server::new_async().await;
    let base_v1 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let base_v2 = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let mut target_v1 = stack.target(0);
    target_v1["pullRequest"]["baseRef"]["target"]["oid"] = json!(base_v1);
    let mut target_v2 = stack.target(0);
    target_v2["pullRequest"]["baseRef"]["target"]["oid"] = json!(base_v2);
    stack.mock_target(&mut server, 0, target_v1, 1).await;
    stack.mock_target(&mut server, 0, target_v2, 1).await;
    stack.mock_rules(&mut server, 0, 2).await;
    stack.mock_target(&mut server, 1, stack.target(1), 2).await;
    stack.mock_rules(&mut server, 1, 2).await;
    let compare_v1 = server
        .mock(
            "GET",
            format!(
                "/repositories/123/compare/{}...{base_v1}?per_page=1",
                stack.plan.base_oid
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
                stack.plan.base_oid
            )
            .as_str(),
        )
        .with_body(json!({"status":"ahead","behind_by":0}).to_string())
        .expect(1)
        .create_async()
        .await;
    stack.mock_commits(&mut server, true).await;
    let mutation = server
        .mock("POST", "/graphql")
        .match_body(Matcher::PartialJson(json!({"variables":stack.batch()})))
        .with_body(json!({"data":{"updateRefs":{"clientMutationId":SIGNED_UPPER}}}).to_string())
        .create_async()
        .await;

    let result = stack.publish(&server).await.unwrap();
    assert_eq!(result.len(), 2);
    compare_v1.assert_async().await;
    compare_v2.assert_async().await;
    mutation.assert_async().await;
}

#[tokio::test]
async fn stack_rewrite_diffs_against_new_parent_tree_and_skips_known_pr_blobs() {
    let dir = TempDir::new().unwrap();
    let workdir = dir.path();
    let repo = git2::Repository::init(workdir).unwrap();
    repo.set_head("refs/heads/main").unwrap();
    Stack::git(workdir, &["commit", "--allow-empty", "-m", "root"]);
    let root_oid = Stack::git(workdir, &["rev-parse", "HEAD"]);

    // Original PR branch adds 2 files (binary + text).
    Stack::git(workdir, &["switch", "-c", "feature/pr"]);
    std::fs::write(workdir.join("pr.bin"), b"\x00\x01\x02").unwrap();
    std::fs::write(workdir.join("pr.txt"), "feature change\n").unwrap();
    Stack::git(workdir, &["add", "."]);
    Stack::git(workdir, &["commit", "-m", "pr commit"]);
    let before_oid = Stack::git(workdir, &["rev-parse", "HEAD"]);
    let pr_bin_oid = repo.blob(b"\x00\x01\x02").unwrap().to_string();
    let pr_txt_oid = repo.blob(b"feature change\n").unwrap().to_string();

    // Upstream base advances with 20 unrelated files.
    Stack::git(workdir, &["switch", "main"]);
    for index in 0..20 {
        std::fs::write(
            workdir.join(format!("upstream-{index}.bin")),
            [index as u8, 0xff],
        )
        .unwrap();
    }
    Stack::git(workdir, &["add", "."]);
    Stack::git(workdir, &["commit", "-m", "upstream churn"]);
    let new_base = Stack::git(workdir, &["rev-parse", "HEAD"]);
    let new_base_tree = Stack::git(workdir, &["rev-parse", "HEAD^{tree}"]);

    // Prepare clean rebase onto new_base (same 2 PR blobs on top of new_base).
    Stack::git(workdir, &["switch", "--detach", &new_base]);
    std::fs::write(workdir.join("pr.bin"), b"\x00\x01\x02").unwrap();
    std::fs::write(workdir.join("pr.txt"), "feature change\n").unwrap();
    Stack::git(workdir, &["add", "."]);
    Stack::git(workdir, &["commit", "-m", "pr commit"]);
    let prepared_oid = Stack::git(workdir, &["rev-parse", "HEAD"]);
    let prepared_tree = Stack::git(workdir, &["rev-parse", "HEAD^{tree}"]);
    assert_ne!(root_oid, new_base);

    let stack = Stack {
        dir,
        plan: Plan {
            base_branch: "main".into(),
            base_oid: new_base.clone(),
            layers: vec![Layer {
                pr: 99,
                branch: "feature/pr".into(),
                before: before_oid.clone(),
                prepared: prepared_oid,
                base_branch: None,
            }],
        },
        tree: prepared_tree.clone(),
    };

    let mut server = Server::new_async().await;
    stack.mock_target(&mut server, 0, stack.target(0), 2).await;
    stack.mock_rules(&mut server, 0, 2).await;
    let blobs = server
        .mock("POST", "/repositories/123/git/blobs")
        .expect(0)
        .create_async()
        .await;
    let tree = server
        .mock("POST", "/repositories/123/git/trees")
        .match_body(Matcher::Json(json!({
            "base_tree": new_base_tree,
            "tree": [
                {"path":"pr.bin","mode":"100644","type":"blob","sha":pr_bin_oid},
                {"path":"pr.txt","mode":"100644","type":"blob","sha":pr_txt_oid}
            ]
        })))
        .with_body(json!({"sha":prepared_tree}).to_string())
        .expect(1)
        .create_async()
        .await;
    let commit = server
        .mock("POST", "/repositories/123/git/commits")
        .match_body(Matcher::Json(json!({
            "tree": prepared_tree,
            "parents": [new_base],
            "message": "pr commit\n"
        })))
        .with_body(
            json!({
                "sha":SIGNED_LOWER,"tree":{"sha":prepared_tree},"parents":[{"sha":new_base}],
                "message":"pr commit\n","verification":{"verified":true,"reason":"valid"},
                "author":{"email":BOT},"committer":{"email":"noreply@github.com"}
            })
            .to_string(),
        )
        .expect(1)
        .create_async()
        .await;
    let mutation = server
        .mock("POST", "/graphql")
        .match_body(Matcher::PartialJson(json!({"variables":{"input":{
            "repositoryId":"repo","clientMutationId":SIGNED_LOWER,"refUpdates":[
                {"name":"refs/heads/feature/pr","beforeOid":before_oid,"afterOid":SIGNED_LOWER,"force":true}
            ]
        }}})))
        .with_body(json!({"data":{"updateRefs":{"clientMutationId":SIGNED_LOWER}}}).to_string())
        .expect(1)
        .create_async()
        .await;

    let updates = stack.publish(&server).await.unwrap();
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].after_oid, SIGNED_LOWER);
    blobs.assert_async().await;
    tree.assert_async().await;
    commit.assert_async().await;
    mutation.assert_async().await;
}

#[tokio::test]
async fn allows_human_and_unsigned_ancestors_proven_by_base_force_push_and_merged_parent() {
    let dir = TempDir::new().unwrap();
    let workdir = dir.path();
    let repo = git2::Repository::init(workdir).unwrap();
    repo.set_head("refs/heads/main").unwrap();
    Stack::git(workdir, &["commit", "--allow-empty", "-m", "d0"]);
    let d0 = Stack::git(workdir, &["rev-parse", "HEAD"]);
    let tree = Stack::git(workdir, &["rev-parse", "HEAD^{tree}"]);
    let p1 = Stack::git(
        workdir,
        &["commit-tree", &tree, "-p", &d0, "-m", "pr 1 unsigned"],
    );
    let p2_bot = Stack::git(
        workdir,
        &["commit-tree", &tree, "-p", &p1, "-m", "pr 2 unsigned"],
    );
    let p2_human = Stack::git(
        workdir,
        &["commit-tree", &tree, "-p", &p2_bot, "-m", "pr 2 human"],
    );
    let p3 = Stack::git(
        workdir,
        &["commit-tree", &tree, "-p", &p2_human, "-m", "pr 3 bot"],
    );
    let pr4_head = Stack::git(
        workdir,
        &["commit-tree", &tree, "-p", &p3, "-m", "pr 4 bot"],
    );
    let pr5_head = Stack::git(
        workdir,
        &["commit-tree", &tree, "-p", &pr4_head, "-m", "pr 5 bot"],
    );
    let squash_on_main = Stack::git(
        workdir,
        &["commit-tree", &tree, "-p", &d0, "-m", "pr 3 (#40)"],
    );
    let pr4_prepared = Stack::git(
        workdir,
        &[
            "commit-tree",
            &tree,
            "-p",
            &squash_on_main,
            "-m",
            "pr 4 rebased",
        ],
    );
    let pr5_prepared = Stack::git(
        workdir,
        &[
            "commit-tree",
            &tree,
            "-p",
            &pr4_prepared,
            "-m",
            "pr 5 rebased",
        ],
    );
    let stack = Stack {
        dir,
        plan: Plan {
            base_branch: "main".into(),
            base_oid: squash_on_main.clone(),
            layers: vec![
                Layer {
                    pr: 41,
                    branch: "feature/pr4".into(),
                    before: pr4_head.clone(),
                    prepared: pr4_prepared,
                    base_branch: None,
                },
                Layer {
                    pr: 42,
                    branch: "feature/pr5".into(),
                    before: pr5_head.clone(),
                    prepared: pr5_prepared,
                    base_branch: None,
                },
            ],
        },
        tree: tree.clone(),
    };

    let mut server = Server::new_async().await;
    let mut pr4_target = stack.target(0);
    for node in pr4_target["pullRequest"]["commits"]["nodes"]
        .as_array_mut()
        .unwrap()
    {
        let oid = node["commit"]["oid"].as_str().unwrap();
        if oid == p1 || oid == p2_bot {
            node["commit"]["committer"]["email"] = json!("human@example.com");
            node["commit"]["signature"] = Value::Null;
        } else if oid == p2_human {
            node["commit"]["author"]["email"] = json!("human@example.com");
            node["commit"]["committer"]["email"] = json!("human@example.com");
            node["commit"]["signature"] = Value::Null;
        }
    }
    pr4_target["pullRequest"]["timelineItems"] = json!({
        "pageInfo": {"hasNextPage": false},
        "nodes": [
            {"__typename": "BaseRefForcePushedEvent", "beforeCommit": {"oid": p3}},
            {"__typename": "AutomaticBaseChangeSucceededEvent", "oldBase": "feature/pr3"}
        ]
    });
    stack.mock_target(&mut server, 0, pr4_target, 2).await;
    stack.mock_rules(&mut server, 0, 2).await;
    stack.mock_target(&mut server, 1, stack.target(1), 2).await;
    stack.mock_rules(&mut server, 1, 2).await;
    let merged_lookup = server
        .mock("POST", "/graphql")
        .match_body(Matcher::PartialJson(json!({
            "variables": {"owner": "warp", "name": "example", "head": "feature/pr3", "base": "main"}
        })))
        .with_body(
            json!({"data":{"repository":{"pullRequests":{"nodes":[{
                "headRefOid": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "headRepository": {"id": "repo"},
                "mergeCommit": {"oid": squash_on_main}
            }]}}}})
            .to_string(),
        )
        .expect(2)
        .create_async()
        .await;
    for (parent, message, sha) in [
        (squash_on_main.as_str(), "pr 4 rebased\n", SIGNED_LOWER),
        (SIGNED_LOWER, "pr 5 rebased\n", SIGNED_UPPER),
    ] {
        server
            .mock("POST", "/repositories/123/git/commits")
            .match_body(Matcher::Json(json!({
                "tree": tree, "parents": [parent], "message": message
            })))
            .with_body(
                json!({
                    "sha": sha, "tree": {"sha": tree}, "parents": [{"sha": parent}],
                    "message": message, "verification": {"verified": true, "reason": "valid"},
                    "author": {"email": BOT}, "committer": {"email": "noreply@github.com"}
                })
                .to_string(),
            )
            .expect(1)
            .create_async()
            .await;
    }
    let mutation = server
        .mock("POST", "/graphql")
        .match_body(Matcher::PartialJson(json!({"variables":{"input":{
            "repositoryId":"repo","clientMutationId":SIGNED_UPPER,"refUpdates":[
                {"name":"refs/heads/feature/pr4","beforeOid":pr4_head,"afterOid":SIGNED_LOWER,"force":true},
                {"name":"refs/heads/feature/pr5","beforeOid":pr5_head,"afterOid":SIGNED_UPPER,"force":true}
            ]
        }}})))
        .with_body(json!({"data":{"updateRefs":{"clientMutationId":SIGNED_UPPER}}}).to_string())
        .expect(1)
        .create_async()
        .await;

    let updates = stack.publish(&server).await.unwrap();
    assert_eq!(updates.len(), 2);
    assert_eq!(updates[0].after_oid, SIGNED_LOWER);
    assert_eq!(updates[1].after_oid, SIGNED_UPPER);
    merged_lookup.assert_async().await;
    mutation.assert_async().await;
}

#[tokio::test]
async fn allows_human_ancestors_proven_by_automatic_base_change_to_merged_pr() {
    let dir = TempDir::new().unwrap();
    let workdir = dir.path();
    let repo = git2::Repository::init(workdir).unwrap();
    repo.set_head("refs/heads/main").unwrap();
    Stack::git(workdir, &["commit", "--allow-empty", "-m", "d0"]);
    let d0 = Stack::git(workdir, &["rev-parse", "HEAD"]);
    let tree = Stack::git(workdir, &["rev-parse", "HEAD^{tree}"]);
    let p_human = Stack::git(
        workdir,
        &["commit-tree", &tree, "-p", &d0, "-m", "parent human"],
    );
    let child_before = Stack::git(
        workdir,
        &["commit-tree", &tree, "-p", &p_human, "-m", "child bot"],
    );
    let squash_on_main = Stack::git(
        workdir,
        &["commit-tree", &tree, "-p", &d0, "-m", "parent (#40)"],
    );
    let prepared = Stack::git(
        workdir,
        &[
            "commit-tree",
            &tree,
            "-p",
            &squash_on_main,
            "-m",
            "child rebased",
        ],
    );
    let remote_parent_tip = "cccccccccccccccccccccccccccccccccccccccc";
    let stack = Stack {
        dir,
        plan: Plan {
            base_branch: "main".into(),
            base_oid: squash_on_main.clone(),
            layers: vec![Layer {
                pr: 42,
                branch: "feature/child".into(),
                before: child_before.clone(),
                prepared,
                base_branch: None,
            }],
        },
        tree: tree.clone(),
    };

    let mut server = Server::new_async().await;
    let mut target = stack.target(0);
    target["pullRequest"]["commits"]["nodes"][0]["commit"]["author"]["email"] =
        json!("human@example.com");
    target["pullRequest"]["commits"]["nodes"][0]["commit"]["signature"] = Value::Null;
    target["pullRequest"]["timelineItems"] = json!({
        "pageInfo": {"hasNextPage": false},
        "nodes": [
            {"__typename": "AutomaticBaseChangeSucceededEvent", "oldBase": "feature/parent"}
        ]
    });
    stack.mock_target(&mut server, 0, target, 2).await;
    stack.mock_rules(&mut server, 0, 2).await;
    let merged_lookup = server
        .mock("POST", "/graphql")
        .match_body(Matcher::PartialJson(json!({
            "variables": {"owner": "warp", "name": "example", "head": "feature/parent", "base": "main"}
        })))
        .with_body(
            json!({"data":{"repository":{"pullRequests":{"nodes":[{
                "headRefOid": remote_parent_tip,
                "headRepository": {"id": "repo"},
                "mergeCommit": {"oid": squash_on_main}
            }]}}}})
            .to_string(),
        )
        .expect(2)
        .create_async()
        .await;
    let compare = server
        .mock(
            "GET",
            format!("/repositories/123/compare/{p_human}...{remote_parent_tip}?per_page=1")
                .as_str(),
        )
        .with_body(json!({"status":"ahead","behind_by":0}).to_string())
        .expect(2)
        .create_async()
        .await;
    let commit = server
        .mock("POST", "/repositories/123/git/commits")
        .match_body(Matcher::Json(json!({
            "tree": tree, "parents": [squash_on_main], "message": "child rebased\n"
        })))
        .with_body(
            json!({
                "sha": SIGNED_LOWER, "tree": {"sha": tree}, "parents": [{"sha": squash_on_main}],
                "message": "child rebased\n", "verification": {"verified": true, "reason": "valid"},
                "author": {"email": BOT}, "committer": {"email": "noreply@github.com"}
            })
            .to_string(),
        )
        .expect(1)
        .create_async()
        .await;
    let mutation = server
        .mock("POST", "/graphql")
        .match_body(Matcher::PartialJson(json!({"variables":{"input":{
            "repositoryId":"repo","clientMutationId":SIGNED_LOWER,"refUpdates":[
                {"name":"refs/heads/feature/child","beforeOid":child_before,"afterOid":SIGNED_LOWER,"force":true}
            ]
        }}})))
        .with_body(json!({"data":{"updateRefs":{"clientMutationId":SIGNED_LOWER}}}).to_string())
        .expect(1)
        .create_async()
        .await;

    let updates = stack.publish(&server).await.unwrap();
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].after_oid, SIGNED_LOWER);
    merged_lookup.assert_async().await;
    compare.assert_async().await;
    commit.assert_async().await;
    mutation.assert_async().await;
}

#[tokio::test]
async fn allows_human_ancestors_proven_by_merged_associated_pr_on_commit() {
    let dir = TempDir::new().unwrap();
    let workdir = dir.path();
    let repo = git2::Repository::init(workdir).unwrap();
    repo.set_head("refs/heads/main").unwrap();
    Stack::git(workdir, &["commit", "--allow-empty", "-m", "d0"]);
    let d0 = Stack::git(workdir, &["rev-parse", "HEAD"]);
    let tree = Stack::git(workdir, &["rev-parse", "HEAD^{tree}"]);
    let p_human = Stack::git(
        workdir,
        &["commit-tree", &tree, "-p", &d0, "-m", "parent human"],
    );
    let child_before = Stack::git(
        workdir,
        &["commit-tree", &tree, "-p", &p_human, "-m", "child bot"],
    );
    let squash_on_main = Stack::git(
        workdir,
        &["commit-tree", &tree, "-p", &d0, "-m", "parent (#40)"],
    );
    let prepared = Stack::git(
        workdir,
        &[
            "commit-tree",
            &tree,
            "-p",
            &squash_on_main,
            "-m",
            "child rebased",
        ],
    );
    let stack = Stack {
        dir,
        plan: Plan {
            base_branch: "main".into(),
            base_oid: squash_on_main.clone(),
            layers: vec![Layer {
                pr: 42,
                branch: "feature/child".into(),
                before: child_before.clone(),
                prepared,
                base_branch: None,
            }],
        },
        tree: tree.clone(),
    };

    let mut server = Server::new_async().await;
    let mut target = stack.target(0);
    target["pullRequest"]["commits"]["nodes"][0]["commit"]["author"]["email"] =
        json!("human@example.com");
    target["pullRequest"]["commits"]["nodes"][0]["commit"]["signature"] = Value::Null;
    target["pullRequest"]["commits"]["nodes"][0]["commit"]["associatedPullRequests"] = json!({
        "nodes": [{
            "state": "MERGED",
            "baseRefName": "main",
            "headRepository": {"id": "repo"},
            "mergeCommit": {"oid": squash_on_main}
        }]
    });
    stack.mock_target(&mut server, 0, target, 2).await;
    stack.mock_rules(&mut server, 0, 2).await;
    let commit = server
        .mock("POST", "/repositories/123/git/commits")
        .match_body(Matcher::Json(json!({
            "tree": tree, "parents": [squash_on_main], "message": "child rebased\n"
        })))
        .with_body(
            json!({
                "sha": SIGNED_LOWER, "tree": {"sha": tree}, "parents": [{"sha": squash_on_main}],
                "message": "child rebased\n", "verification": {"verified": true, "reason": "valid"},
                "author": {"email": BOT}, "committer": {"email": "noreply@github.com"}
            })
            .to_string(),
        )
        .expect(1)
        .create_async()
        .await;
    let mutation = server
        .mock("POST", "/graphql")
        .match_body(Matcher::PartialJson(json!({"variables":{"input":{
            "repositoryId":"repo","clientMutationId":SIGNED_LOWER,"refUpdates":[
                {"name":"refs/heads/feature/child","beforeOid":child_before,"afterOid":SIGNED_LOWER,"force":true}
            ]
        }}})))
        .with_body(json!({"data":{"updateRefs":{"clientMutationId":SIGNED_LOWER}}}).to_string())
        .expect(1)
        .create_async()
        .await;

    let updates = stack.publish(&server).await.unwrap();
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].after_oid, SIGNED_LOWER);
    commit.assert_async().await;
    mutation.assert_async().await;
}

#[tokio::test]
async fn refuses_forged_base_force_push_after_manual_base_ref_change() {
    let mut stack = Stack::new();
    let human = stack.append(&stack.plan.layers[0].before, "human edit");
    let bot_tip = stack.append(&human, "bot tip");
    stack.plan.layers[0].before = bot_tip.clone();
    stack.plan.layers.truncate(1);

    let mut server = Server::new_async().await;
    let mut target = stack.target(0);
    target["pullRequest"]["commits"]["nodes"][1]["commit"]["author"]["email"] =
        json!("human@example.com");
    target["pullRequest"]["commits"]["nodes"][1]["commit"]["signature"] = Value::Null;
    target["pullRequest"]["timelineItems"] = json!({
        "pageInfo": {"hasNextPage": false},
        "nodes": [
            {"__typename": "BaseRefChangedEvent", "previousRefName": "main"},
            {"__typename": "BaseRefForcePushedEvent", "beforeCommit": {"oid": human}},
            {"__typename": "BaseRefChangedEvent", "previousRefName": "tmp/forge"}
        ]
    });
    stack.mock_target(&mut server, 0, target, 1).await;
    let merged_lookup = server
        .mock("POST", "/graphql")
        .match_body(Matcher::PartialJson(json!({
            "variables": {"owner": "warp", "name": "example", "head": "tmp/forge", "base": "main"}
        })))
        .with_body(json!({"data":{"repository":{"pullRequests":{"nodes":[]}}}}).to_string())
        .expect(1)
        .create_async()
        .await;
    let commits = server
        .mock("POST", "/repositories/123/git/commits")
        .expect(0)
        .create_async()
        .await;

    let error = stack.publish(&server).await.err().unwrap().to_string();
    assert!(
        error.contains(&format!(
            "#41 commit {human} is not verified as bot-authored"
        )),
        "{error}"
    );
    merged_lookup.assert_async().await;
    commits.assert_async().await;
}

#[tokio::test]
async fn refuses_unmerged_human_commit_after_proven_former_base_tip() {
    let mut stack = Stack::new();
    let old_base_tip = stack.plan.layers[0].before.clone();
    let unmerged_human = stack.append(&old_base_tip, "unmerged human edit on PR");
    let bot_tip = stack.append(&unmerged_human, "bot tip");
    stack.plan.layers[0].before = bot_tip;
    stack.plan.layers.truncate(1);

    let mut server = Server::new_async().await;
    let mut target = stack.target(0);
    target["pullRequest"]["commits"]["nodes"][1]["commit"]["author"]["email"] =
        json!("human@example.com");
    target["pullRequest"]["commits"]["nodes"][1]["commit"]["signature"] = Value::Null;
    target["pullRequest"]["timelineItems"] = json!({
        "pageInfo": {"hasNextPage": false},
        "nodes": [
            {"__typename": "BaseRefForcePushedEvent", "beforeCommit": {"oid": old_base_tip}}
        ]
    });
    stack.mock_target(&mut server, 0, target, 1).await;
    let commits = server
        .mock("POST", "/repositories/123/git/commits")
        .expect(0)
        .create_async()
        .await;

    let error = stack.publish(&server).await.err().unwrap().to_string();
    assert!(
        error.contains(&format!(
            "#41 commit {unmerged_human} is not verified as bot-authored"
        )),
        "{error}"
    );
    commits.assert_async().await;
}

#[tokio::test]
async fn refuses_human_tip_even_when_proven_former_base_exists() {
    let mut stack = Stack::new();
    stack.plan.layers.truncate(1);
    let tip = stack.plan.layers[0].before.clone();

    let mut server = Server::new_async().await;
    let mut target = stack.target(0);
    target["pullRequest"]["commits"]["nodes"][0]["commit"]["author"]["email"] =
        json!("human@example.com");
    target["pullRequest"]["commits"]["nodes"][0]["commit"]["signature"] = Value::Null;
    target["pullRequest"]["timelineItems"] = json!({
        "pageInfo": {"hasNextPage": false},
        "nodes": [
            {"__typename": "BaseRefForcePushedEvent", "beforeCommit": {"oid": tip}}
        ]
    });
    stack.mock_target(&mut server, 0, target, 1).await;
    let commits = server
        .mock("POST", "/repositories/123/git/commits")
        .expect(0)
        .create_async()
        .await;

    let error = stack.publish(&server).await.err().unwrap().to_string();
    assert!(
        error.contains(&format!("#41 commit {tip} is not verified as bot-authored")),
        "{error}"
    );
    commits.assert_async().await;
}

#[tokio::test]
async fn allows_reauthoring_human_and_unsigned_commits_across_stack_when_opted_in() {
    let stack = Stack::new();
    let mut server = Server::new_async().await;
    let mut lower = stack.target(0);
    lower["pullRequest"]["commits"]["nodes"][0]["commit"]["author"]["email"] =
        json!("human@example.com");
    lower["pullRequest"]["commits"]["nodes"][0]["commit"]["committer"]["email"] =
        json!("human@example.com");
    lower["pullRequest"]["commits"]["nodes"][0]["commit"]["signature"] = Value::Null;
    let mut upper = stack.target(1);
    upper["pullRequest"]["commits"]["nodes"][0]["commit"]["author"]["email"] =
        json!("coworker@example.com");
    upper["pullRequest"]["commits"]["nodes"][0]["commit"]["signature"] = Value::Null;
    stack.mock_target(&mut server, 0, lower, 2).await;
    stack.mock_rules(&mut server, 0, 2).await;
    stack.mock_target(&mut server, 1, upper, 2).await;
    stack.mock_rules(&mut server, 1, 2).await;
    stack.mock_commits(&mut server, true).await;
    let mutation = server
        .mock("POST", "/graphql")
        .match_body(Matcher::PartialJson(json!({"variables": stack.batch()})))
        .with_body(json!({"data": {"updateRefs": {"clientMutationId": SIGNED_UPPER}}}).to_string())
        .expect(1)
        .create_async()
        .await;

    let result = stack.publish_with_reauthor(&server, true).await.unwrap();
    assert_eq!(
        result
            .iter()
            .map(|item| item.after_oid.as_str())
            .collect::<Vec<_>>(),
        [SIGNED_LOWER, SIGNED_UPPER]
    );
    mutation.assert_async().await;
}

#[tokio::test]
async fn allow_reauthor_still_requires_bot_signed_replacements_and_matching_commit_set() {
    let mut stack = Stack::new();
    stack.plan.layers.truncate(1);
    let mut server = Server::new_async().await;
    let mut target = stack.target(0);
    target["pullRequest"]["commits"]["nodes"][0]["commit"]["author"]["email"] =
        json!("human@example.com");
    target["pullRequest"]["commits"]["nodes"][0]["commit"]["signature"] = Value::Null;
    stack.mock_target(&mut server, 0, target, 1).await;
    stack.mock_rules(&mut server, 0, 1).await;
    server
        .mock("POST", "/repositories/123/git/commits")
        .with_body(
            json!({
                "sha": SIGNED_LOWER,
                "tree": {"sha": stack.tree},
                "parents": [{"sha": stack.plan.base_oid}],
                "message": "lower amended\n",
                "verification": {"verified": true, "reason": "valid"},
                "author": {"email": "human@example.com"},
                "committer": {"email": "noreply@github.com"}
            })
            .to_string(),
        )
        .expect(1)
        .create_async()
        .await;
    let mutation = server
        .mock("POST", "/graphql")
        .match_body(Matcher::Regex("updateRefs".into()))
        .expect(0)
        .create_async()
        .await;

    let error = stack
        .publish_with_reauthor(&server, true)
        .await
        .err()
        .unwrap()
        .to_string();
    assert!(error.contains("not signed by its Factory bot"), "{error}");
    mutation.assert_async().await;
}
