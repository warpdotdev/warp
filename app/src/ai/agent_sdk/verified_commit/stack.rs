use std::collections::BTreeSet;
use std::fs::File;
use std::io::Read as _;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use git2::Oid;
use reqwest::Method;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{
    API_ORIGIN, CommitIdentity, Github, HEADS, ObjectWrites, RefInfo, RefUpdate, RepositoryId,
    existing_publish_token, git_bytes, git_output, git_path, parse_oid, verified_origin,
};

const MAX_LAYERS: usize = 10;
const MAX_PLAN_BYTES: u64 = 16 * 1024;
const GITHUB_COMMITTER_EMAIL: &str = "noreply@github.com";

pub(crate) fn rewrite_stack(path: &Path) -> Result<()> {
    let token = existing_publish_token()?;
    let mut bytes = Vec::new();
    File::open(path)?
        .take(MAX_PLAN_BYTES + 1)
        .read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= MAX_PLAN_BYTES, "Stack plan too large");
    let plan: Plan = serde_json::from_slice(&bytes).context("Invalid stack plan")?;
    let workdir = git_path(Path::new("."), "--show-toplevel")?;
    let (owner, name) = verified_origin(&workdir)?;
    let prepared = plan.prepare(&workdir)?;
    let github = Github::new(API_ORIGIN.parse()?, &token)?;
    let updated = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(publish(&github, &workdir, &owner, &name, &plan, &prepared))?;
    println!("{}", serde_json::to_string(&updated)?);
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Plan {
    base_branch: String,
    base_oid: String,
    layers: Vec<Layer>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Layer {
    pr: i32,
    branch: String,
    before: String,
    prepared: String,
}

struct Prepared {
    tree: Oid,
    message: String,
    objects: ObjectWrites,
}

struct LocalCommit {
    parent: Oid,
    tree: Oid,
    message: String,
}

impl LocalCommit {
    fn read(workdir: &Path, oid: Oid) -> Result<Self> {
        let raw = git_bytes(workdir, &["cat-file", "commit", &oid.to_string()])?;
        let raw = std::str::from_utf8(&raw)?;
        let (headers, message) = raw.split_once("\n\n").context("Invalid commit object")?;
        let mut headers = headers.lines();
        let tree = headers
            .next()
            .and_then(|line| line.strip_prefix("tree "))
            .context("Commit has no tree")?;
        let parent = headers
            .next()
            .and_then(|line| line.strip_prefix("parent "))
            .context("A stack commit must have one parent")?;
        ensure!(
            !headers.any(|line| line.starts_with("parent ")),
            "A stack commit must have one parent"
        );
        Ok(Self {
            parent: parse_oid(parent)?,
            tree: parse_oid(tree)?,
            message: message.to_owned(),
        })
    }
}

impl Plan {
    fn prepare(&self, workdir: &Path) -> Result<Vec<Prepared>> {
        ensure!(
            (1..=MAX_LAYERS).contains(&self.layers.len()),
            "Supply between 1 and {MAX_LAYERS} stack layers"
        );
        ensure!(
            git2::Reference::is_valid_name(&format!("{HEADS}{}", self.base_branch)),
            "Invalid stack base branch"
        );
        let base = parse_oid(&self.base_oid)?;
        let mut previous_prepared = base;
        let mut previous_before: Option<Oid> = None;
        let mut prs = BTreeSet::new();
        let mut branches = BTreeSet::from([self.base_branch.as_str()]);
        let mut objects_seen = BTreeSet::from([base]);
        self.layers
            .iter()
            .map(|layer| {
                ensure!(
                    layer.pr > 0 && prs.insert(layer.pr),
                    "Stack PR numbers must be positive and unique"
                );
                ensure!(
                    layer.branch.starts_with("factory/")
                        && git2::Reference::is_valid_name(&format!("{HEADS}{}", layer.branch))
                        && branches.insert(&layer.branch),
                    "Stack heads must be distinct Factory branches"
                );
                let before = parse_oid(&layer.before)?;
                let prepared = parse_oid(&layer.prepared)?;
                ensure!(
                    objects_seen.insert(before) && objects_seen.insert(prepared),
                    "Stack commit IDs must be distinct"
                );
                let original = LocalCommit::read(workdir, before)?;
                if let Some(expected_parent) = previous_before {
                    ensure!(
                        original.parent == expected_parent,
                        "Each original layer must have the preceding head as its sole parent"
                    );
                } else {
                    let merge_base =
                        git_output(workdir, &["merge-base", &self.base_oid, &layer.before])?;
                    ensure!(
                        merge_base.trim_end() == original.parent.to_string(),
                        "The first layer must be one commit ahead of its base"
                    );
                }
                let replacement = LocalCommit::read(workdir, prepared)?;
                ensure!(
                    replacement.parent == previous_prepared,
                    "Each prepared layer must have the planned parent"
                );
                ensure!(
                    !replacement.message.trim().is_empty() && !replacement.message.contains('\0'),
                    "Invalid prepared commit message"
                );
                let mut objects = ObjectWrites::default();
                objects.compare(workdir, Some(original.tree), replacement.tree)?;
                previous_before = Some(before);
                previous_prepared = prepared;
                Ok(Prepared {
                    tree: replacement.tree,
                    message: replacement.message,
                    objects,
                })
            })
            .collect()
    }
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct Target {
    id: String,
    database_id: u64,
    name_with_owner: String,
    default_branch_ref: BranchName,
    pull_request: Option<Pull>,
    heads: PullList,
    dependents: PullList,
}

#[derive(Deserialize, PartialEq, Eq)]
struct BranchName {
    name: String,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct Pull {
    state: String,
    head_repository: Option<RepositoryId>,
    head_ref_name: String,
    head_ref: Option<Head>,
    base_ref_name: String,
    base_ref: Option<RefInfo>,
    commits: CommitCount,
    comments: AttributionComments,
    is_in_merge_queue: bool,
    auto_merge_request: Value,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct Head {
    target: CommitHead,
    branch_protection_rule: Value,
    ref_update_rule: Value,
}

#[derive(Deserialize, PartialEq, Eq)]
struct CommitHead {
    oid: String,
    author: Option<CommitIdentity>,
    committer: Option<CommitIdentity>,
    signature: Option<Signature>,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct Signature {
    is_valid: bool,
    was_signed_by_git_hub: bool,
}

#[derive(Default, Deserialize, PartialEq, Eq)]
struct AttributionComments {
    nodes: Vec<AttributionComment>,
}

#[derive(Deserialize, PartialEq, Eq)]
struct AttributionComment {
    body: String,
    author: Option<CommentAuthor>,
}

#[derive(Deserialize, PartialEq, Eq)]
struct CommentAuthor {
    #[serde(rename = "databaseId")]
    bot_id: Option<u64>,
}

impl CommitHead {
    fn is_factory_head(&self, comments: &AttributionComments) -> bool {
        let Some(author) = self.author.as_ref() else {
            return false;
        };
        let Some(bot) = author.email.strip_suffix("[bot]@users.noreply.github.com") else {
            return false;
        };
        match &self.signature {
            Some(signature) => {
                signature.is_valid
                    && signature.was_signed_by_git_hub
                    && self
                        .committer
                        .as_ref()
                        .is_some_and(|identity| identity.email == GITHUB_COMMITTER_EMAIL)
            }
            None => {
                if self.committer.as_ref() != Some(author) {
                    return false;
                }
                let Some(bot_id) = bot
                    .split_once('+')
                    .and_then(|(id, _)| id.parse::<u64>().ok())
                else {
                    return false;
                };
                // A Git author can be forged; require a GitHub-authenticated Factory marker
                // on the exact PR before trusting a legacy unsigned head.
                comments.nodes.iter().any(|comment| {
                    comment.author.as_ref().and_then(|author| author.bot_id) == Some(bot_id)
                        && comment
                            .body
                            .contains("<!-- warp:pr-artifacts-comment start -->")
                        && comment
                            .body
                            .contains("<!-- warp:pr-artifacts-comment end -->")
                        && comment.body.contains("<!-- warp:attribution start -->")
                        && comment.body.contains("<!-- warp:attribution end -->")
                })
            }
        }
    }
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct PullList {
    total_count: usize,
    nodes: Vec<PullNumber>,
}

#[derive(Deserialize, PartialEq, Eq)]
struct PullNumber {
    number: i32,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct CommitCount {
    total_count: usize,
}

const STACK_TARGET: &str = "
query($owner:String!,$name:String!,$pr:Int!,$head:String!){
  repository(owner:$owner,name:$name){
    id databaseId nameWithOwner defaultBranchRef{name}
    pullRequest(number:$pr){
      state headRepository{id} headRefName baseRefName baseRef{target{oid}}
      commits(first:1){totalCount} isInMergeQueue autoMergeRequest{enabledAt}
      comments(first:10){nodes{body author{... on Bot{databaseId}}}}
      headRef{
        branchProtectionRule{id} refUpdateRule{pattern}
        target{oid ... on Commit{author{email} committer{email} signature{isValid wasSignedByGitHub}}}
      }
    }
    heads:pullRequests(headRefName:$head,states:OPEN,first:1){totalCount nodes{number}}
    dependents:pullRequests(baseRefName:$head,states:OPEN,first:1){totalCount nodes{number}}
  }
}";

impl PullList {
    fn matches(&self, only: Option<i32>) -> bool {
        self.total_count == usize::from(only.is_some())
            && self.nodes.iter().map(|node| node.number).eq(only)
    }
}

async fn targets(github: &Github, owner: &str, name: &str, plan: &Plan) -> Result<Vec<Target>> {
    #[derive(Deserialize)]
    struct Response {
        repository: Option<Target>,
    }

    let mut base_branch = plan.base_branch.as_str();
    let mut base_oid = plan.base_oid.as_str();
    let mut targets: Vec<Target> = Vec::new();
    for (index, layer) in plan.layers.iter().enumerate() {
        let response: Response = github
            .graphql(
                "Read stack PR",
                STACK_TARGET,
                json!({"owner":owner,"name":name,"pr":layer.pr,"head":layer.branch}),
            )
            .await?;
        let mut target = response
            .repository
            .context("GitHub repository unavailable")?;
        ensure!(
            !target.id.is_empty()
                && target.database_id != 0
                && target
                    .name_with_owner
                    .eq_ignore_ascii_case(&format!("{owner}/{name}"))
                && targets.first().is_none_or(
                    |first| first.id == target.id && first.database_id == target.database_id
                ),
            "GitHub repository does not match origin"
        );
        let pull = target
            .pull_request
            .as_mut()
            .context("Stack PR unavailable")?;
        let head = pull
            .head_ref
            .as_ref()
            .context("Stack PR head unavailable")?;
        ensure!(
            pull.state == "OPEN"
                && pull
                    .head_repository
                    .as_ref()
                    .is_some_and(|repo| repo.id == target.id)
                && pull.head_ref_name == layer.branch
                && pull.head_ref_name != target.default_branch_ref.name
                && pull.base_ref_name == base_branch
                && pull
                    .base_ref
                    .as_ref()
                    .is_some_and(|base| base.target.oid == base_oid)
                && head.target.oid == layer.before,
            "Stack PR #{} no longer matches the same-repository plan",
            layer.pr
        );
        ensure!(
            !pull.is_in_merge_queue && pull.auto_merge_request.is_null(),
            "Stack PR #{} is queued or has auto-merge enabled",
            layer.pr
        );
        ensure!(
            pull.commits.total_count == 1,
            "Stack PR #{} must contain exactly one commit",
            layer.pr
        );
        ensure!(
            target.heads.matches(Some(layer.pr))
                && target
                    .dependents
                    .matches(plan.layers.get(index + 1).map(|next| next.pr)),
            "Stack PR #{} has a missing or unrelated open PR dependency",
            layer.pr
        );
        ensure!(
            head.branch_protection_rule.is_null() && head.ref_update_rule.is_null(),
            "Stack PR #{} has a protected head",
            layer.pr
        );
        ensure!(
            head.target
                .is_factory_head(&std::mem::take(&mut pull.comments)),
            "Stack PR #{} does not have a verified Factory head",
            layer.pr
        );
        let branch =
            url::form_urlencoded::byte_serialize(layer.branch.as_bytes()).collect::<String>();
        let rules: Vec<serde::de::IgnoredAny> = github
            .request(
                "Read branch rules (GET /repos/{owner}/{repo}/rules/branches/{branch})",
                Method::GET,
                &format!("/repos/{owner}/{name}/rules/branches/{branch}"),
                None,
            )
            .await
            .with_context(|| format!("Could not check rules for stack PR #{}", layer.pr))?;
        ensure!(
            rules.is_empty(),
            "Stack PR #{} has active branch rules",
            layer.pr
        );
        base_branch = &layer.branch;
        base_oid = &layer.before;
        targets.push(target);
    }
    Ok(targets)
}

async fn publish(
    github: &Github,
    workdir: &Path,
    owner: &str,
    name: &str,
    plan: &Plan,
    prepared: &[Prepared],
) -> Result<Vec<RefUpdate>> {
    let snapshot = targets(github, owner, name, plan).await?;
    let repo = &snapshot[0];
    let prefix = format!("/repositories/{}/git", repo.database_id);
    let mut parent = plan.base_oid.clone();
    let mut updates = Vec::new();
    for ((layer, replacement), target) in plan.layers.iter().zip(prepared).zip(&snapshot) {
        let old = &target
            .pull_request
            .as_ref()
            .and_then(|pull| pull.head_ref.as_ref())
            .context("Stack head unavailable")?
            .target;
        github
            .write_objects(workdir, &prefix, &replacement.objects)
            .await?;
        let commit = github
            .create_verified_commit(&prefix, replacement.tree, &[parent], &replacement.message)
            .await?;
        parse_oid(&commit.sha).context("Invalid created commit ID")?;
        ensure!(
            commit.author == old.author
                && commit
                    .committer
                    .as_ref()
                    .is_some_and(|identity| { identity.email == GITHUB_COMMITTER_EMAIL }),
            "Stack PR #{} was not signed by this installation's bot",
            layer.pr
        );
        ensure!(
            commit.sha != layer.before,
            "Stack PR #{} would not change",
            layer.pr
        );
        parent = commit.sha;
        updates.push(RefUpdate {
            name: format!("{HEADS}{}", layer.branch),
            before_oid: layer.before.clone(),
            after_oid: parent.clone(),
            force: true,
        });
    }
    ensure!(
        targets(github, owner, name, plan).await? == snapshot,
        "The stack target changed during publication"
    );
    updates.push(RefUpdate {
        name: format!("{HEADS}{}", plan.base_branch),
        before_oid: plan.base_oid.clone(),
        after_oid: plan.base_oid.clone(),
        force: false,
    });
    github.update_refs(&repo.id, &parent, &updates).await.with_context(|| {
        format!(
            "Could not confirm stack publication; inspect all remote heads before retrying. Planned updates: {}",
            json!(updates)
        )
    })?;
    updates.pop();
    Ok(updates)
}

#[cfg(test)]
#[path = "stack_tests.rs"]
mod tests;
