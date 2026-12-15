use std::collections::BTreeSet;
use std::fs::File;
use std::io::Read as _;
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use git2::Oid;
use reqwest::Method;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{
    API_ORIGIN, CommitIdentity, Github, HEADS, ObjectWrites, RefInfo, RefTarget, RefUpdate,
    RepositoryId, commit_tree, existing_publish_token, git_bytes, git_output, git_path, parse_oid,
    verified_origin,
};

const MAX_LAYERS: usize = 10;
const MAX_COMMITS: usize = 100;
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
    original: Oid,
    tree: Oid,
    message: String,
    objects: ObjectWrites,
}

struct PreparedLayer {
    commits: Vec<Prepared>,
}

struct PreparedPlan {
    layers: Vec<PreparedLayer>,
    known_remote_blobs: BTreeSet<Oid>,
}

struct LocalCommit {
    oid: Oid,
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
            oid,
            parent: parse_oid(parent)?,
            tree: parse_oid(tree)?,
            message: message.to_owned(),
        })
    }
}

fn linear_range(workdir: &Path, base: Oid, mut tip: Oid, limit: usize) -> Result<Vec<LocalCommit>> {
    let mut commits = Vec::new();
    while tip != base {
        ensure!(
            commits.len() < limit,
            "Commit range exceeds its limit or does not reach its base"
        );
        let commit = LocalCommit::read(workdir, tip)?;
        tip = commit.parent;
        commits.push(commit);
    }
    commits.reverse();
    Ok(commits)
}

impl Plan {
    fn prepare(&self, workdir: &Path) -> Result<PreparedPlan> {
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
        let mut previous_replacement_tree = commit_tree(workdir, base)?;
        let mut previous_before: Option<Oid> = None;
        let mut prs = BTreeSet::new();
        let mut branches = BTreeSet::from([self.base_branch.as_str()]);
        let mut remaining = MAX_COMMITS;
        let mut known_remote_blobs = BTreeSet::new();
        let mut layers = Vec::with_capacity(self.layers.len());
        for layer in &self.layers {
            ensure!(
                layer.pr > 0 && prs.insert(layer.pr),
                "Stack PR numbers must be positive and unique"
            );
            ensure!(
                git2::Reference::is_valid_name(&format!("{HEADS}{}", layer.branch))
                    && branches.insert(&layer.branch),
                "Stack heads must be distinct valid branch names"
            );
            let before = parse_oid(&layer.before)?;
            let prepared = parse_oid(&layer.prepared)?;
            let original_base = if let Some(previous) = previous_before {
                previous
            } else {
                let merge_base = git_output(
                    workdir,
                    &["merge-base", "--all", &self.base_oid, &layer.before],
                )?;
                parse_oid(merge_base.trim_end()).context("Stack must have one merge base")?
            };
            let original = linear_range(workdir, original_base, before, remaining)
                .with_context(|| format!("Stack PR #{} original commits must form a linear range from the planned parent (maximum {MAX_COMMITS} commits per stack)", layer.pr))?;
            let replacements = linear_range(workdir, previous_prepared, prepared, original.len())
                .with_context(|| format!("Stack PR #{} prepared commits must form a linear range from the planned parent with {} commits", layer.pr, original.len()))?;
            ensure!(
                !original.is_empty() && original.len() == replacements.len(),
                "Stack PR #{} needs one prepared commit per original commit",
                layer.pr
            );
            remaining -= original.len();
            previous_before = Some(before);
            previous_prepared = prepared;
            let mut commits = Vec::with_capacity(original.len());
            for (original, replacement) in original.into_iter().zip(replacements) {
                ensure!(
                    !replacement.message.trim().is_empty() && !replacement.message.contains('\0'),
                    "Invalid prepared commit message in stack PR #{}",
                    layer.pr
                );
                let orig_parent_tree = commit_tree(workdir, original.parent)?;
                let mut orig_diff = ObjectWrites::default();
                orig_diff.compare(workdir, Some(orig_parent_tree), original.tree)?;
                known_remote_blobs.extend(orig_diff.blobs);
                let mut objects = ObjectWrites::default();
                objects.compare(workdir, Some(previous_replacement_tree), replacement.tree)?;
                previous_replacement_tree = replacement.tree;
                commits.push(Prepared {
                    original: original.oid,
                    tree: replacement.tree,
                    message: replacement.message,
                    objects,
                });
            }
            layers.push(PreparedLayer { commits });
        }
        Ok(PreparedPlan {
            layers,
            known_remote_blobs,
        })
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
    commits: PullCommits,
    is_in_merge_queue: bool,
    auto_merge_request: Value,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct Head {
    target: RefTarget,
    branch_protection_rule: Option<BranchProtection>,
    ref_update_rule: Option<RefUpdateRule>,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct BranchProtection {
    allows_force_pushes: bool,
    lock_branch: bool,
    restricts_pushes: bool,
    requires_approving_reviews: bool,
    requires_status_checks: bool,
}

impl BranchProtection {
    fn blocks_rewrite(&self) -> bool {
        !self.allows_force_pushes
            || self.lock_branch
            || self.restricts_pushes
            || self.requires_approving_reviews
            || self.requires_status_checks
    }
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct RefUpdateRule {
    allows_force_pushes: bool,
    required_approving_review_count: Option<u64>,
    #[serde(default)]
    required_status_check_contexts: Option<Vec<Option<String>>>,
    viewer_can_push: bool,
}

impl RefUpdateRule {
    fn blocks_rewrite(&self) -> bool {
        !self.allows_force_pushes
            || !self.viewer_can_push
            || self.required_approving_review_count.unwrap_or(0) > 0
            || self
                .required_status_check_contexts
                .as_ref()
                .is_some_and(|contexts| !contexts.is_empty())
    }
}

#[derive(Deserialize, PartialEq, Eq)]
struct BranchRule {
    #[serde(rename = "type")]
    rule_type: String,
}

fn allows_branch_rule(rule_type: &str) -> bool {
    matches!(
        rule_type,
        "required_signatures"
            | "required_linear_history"
            | "commit_message_pattern"
            | "commit_author_email_pattern"
            | "committer_email_pattern"
            | "branch_name_pattern"
            | "file_path_restriction"
            | "max_file_path_length"
            | "file_extension_restriction"
            | "max_file_size"
            | "code_scanning"
            | "code_quality"
            | "code_coverage"
            | "copilot_code_review"
            | "license_compliance_scanning"
            | "secret_scanning"
            | "max_ref_updates"
    )
}

#[derive(Deserialize, PartialEq, Eq)]
struct OriginalCommit {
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

impl OriginalCommit {
    fn verified_bot_author(&self) -> Option<&str> {
        let author = self.author.as_ref()?;
        let signature = self.signature.as_ref()?;
        (author.email.ends_with("[bot]@users.noreply.github.com")
            && signature.is_valid
            && signature.was_signed_by_git_hub
            && self
                .committer
                .as_ref()
                .is_some_and(|identity| identity.email == GITHUB_COMMITTER_EMAIL))
        .then_some(author.email.as_str())
    }
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct PullCommits {
    total_count: usize,
    nodes: Vec<PullCommit>,
}

#[derive(Deserialize, PartialEq, Eq)]
struct PullCommit {
    commit: OriginalCommit,
}

impl PullCommits {
    fn verified_author(&self, pr: i32, prepared: &PreparedLayer) -> Result<&str> {
        ensure!(
            self.total_count == prepared.commits.len() && self.nodes.len() == self.total_count,
            "Stack PR #{pr} commit count does not match the local plan"
        );
        let mut expected: BTreeSet<_> = prepared
            .commits
            .iter()
            .map(|commit| commit.original)
            .collect();
        let mut bot = None;
        for PullCommit { commit } in &self.nodes {
            let oid = parse_oid(&commit.oid)?;
            ensure!(
                expected.remove(&oid),
                "Stack PR #{pr} original commit IDs do not match the local plan"
            );
            // A PR attribution comment proves who posted it, not who authored a commit.
            let author = commit.verified_bot_author().with_context(|| {
                format!("Stack PR #{pr} commit {oid} is not verified as bot-authored; refusing to rewrite")
            })?;
            ensure!(
                bot.is_none_or(|bot| bot == author),
                "Stack PR #{pr} has commits from more than one bot"
            );
            bot = Some(author);
        }
        bot.context("Stack PR has no verified original commits")
    }
}

#[derive(Deserialize, PartialEq, Eq)]
struct PullNumber {
    number: i32,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct PullList {
    total_count: usize,
    nodes: Vec<PullNumber>,
}

const STACK_TARGET: &str = "
query($owner:String!,$name:String!,$pr:Int!,$head:String!,$commitCount:Int!){
  repository(owner:$owner,name:$name){
    id databaseId nameWithOwner defaultBranchRef{name}
    pullRequest(number:$pr){
      state headRepository{id} headRefName baseRefName baseRef{target{oid}}
      commits(first:$commitCount){
        totalCount nodes{commit{oid author{email} committer{email} signature{isValid wasSignedByGitHub}}}
      }
      isInMergeQueue autoMergeRequest{enabledAt}
      headRef{
        branchProtectionRule{allowsForcePushes lockBranch restrictsPushes requiresApprovingReviews requiresStatusChecks}
        refUpdateRule{allowsForcePushes requiredApprovingReviewCount requiredStatusCheckContexts viewerCanPush}
        target{oid}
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

#[derive(PartialEq, Eq)]
struct TargetSnapshot {
    target: Target,
    author: String,
    rules: Vec<BranchRule>,
}

async fn targets(
    github: &Github,
    owner: &str,
    name: &str,
    plan: &Plan,
    prepared: &[PreparedLayer],
) -> Result<Vec<TargetSnapshot>> {
    #[derive(Deserialize)]
    struct Response {
        repository: Option<Target>,
    }

    let mut base_branch = plan.base_branch.as_str();
    let mut base_oid = plan.base_oid.as_str();
    let mut targets: Vec<TargetSnapshot> = Vec::new();
    for (index, (layer, prepared)) in plan.layers.iter().zip(prepared).enumerate() {
        let response: Response = github
            .graphql(
                "Read stack PR",
                STACK_TARGET,
                json!({
                    "owner":owner,"name":name,"pr":layer.pr,"head":layer.branch,
                    "commitCount":prepared.commits.len(),
                }),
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
                && targets
                    .first()
                    .is_none_or(|first| first.target.id == target.id
                        && first.target.database_id == target.database_id),
            "GitHub repository does not match origin"
        );
        let pull = target
            .pull_request
            .as_ref()
            .context("Stack PR unavailable")?;
        let head = pull
            .head_ref
            .as_ref()
            .context("Stack PR head unavailable")?;
        let pull_base_oid = pull
            .base_ref
            .as_ref()
            .context("Stack PR base unavailable")?
            .target
            .oid
            .as_str();
        ensure!(
            pull.state == "OPEN"
                && pull
                    .head_repository
                    .as_ref()
                    .is_some_and(|repo| repo.id == target.id)
                && pull.head_ref_name == layer.branch
                && pull.head_ref_name != target.default_branch_ref.name
                && pull.base_ref_name == base_branch
                && head.target.oid == layer.before,
            "Stack PR #{} no longer matches the same-repository plan",
            layer.pr
        );
        if index == 0 {
            ensure!(
                github
                    .is_ancestor(target.database_id, base_oid, pull_base_oid)
                    .await?,
                "Stack PR #{} base branch does not contain planned base_oid",
                layer.pr
            );
        } else {
            ensure!(
                pull_base_oid == base_oid,
                "Stack PR #{} no longer matches the same-repository plan",
                layer.pr
            );
        }
        ensure!(
            !pull.is_in_merge_queue && pull.auto_merge_request.is_null(),
            "Stack PR #{} is queued or has auto-merge enabled",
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
            !head
                .branch_protection_rule
                .as_ref()
                .is_some_and(BranchProtection::blocks_rewrite)
                && !head
                    .ref_update_rule
                    .as_ref()
                    .is_some_and(RefUpdateRule::blocks_rewrite),
            "Stack PR #{} has a protected head",
            layer.pr
        );
        let author = pull.commits.verified_author(layer.pr, prepared)?;
        ensure!(
            targets.first().is_none_or(|first| first.author == author),
            "All stack commits must be authored by the same Factory bot"
        );
        let author = author.to_owned();
        if index == 0 {
            // Allow the base branch to advance between pre- and post-signing reads while still
            // requiring base_oid to remain an ancestor above.
            if let Some(pull) = target.pull_request.as_mut() {
                pull.base_ref = None;
            }
        }
        let branch =
            url::form_urlencoded::byte_serialize(layer.branch.as_bytes()).collect::<String>();
        let rules: Vec<BranchRule> = github
            .request(
                "Read branch rules (GET /repos/{owner}/{repo}/rules/branches/{branch})",
                Method::GET,
                &format!("/repos/{owner}/{name}/rules/branches/{branch}"),
                None,
            )
            .await
            .with_context(|| format!("Could not check rules for stack PR #{}", layer.pr))?;
        if let Some(blocking) = rules
            .iter()
            .find(|rule| !allows_branch_rule(&rule.rule_type))
        {
            bail!(
                "Stack PR #{} has rewrite-blocking branch rule: {}",
                layer.pr,
                blocking.rule_type
            );
        }
        base_branch = &layer.branch;
        base_oid = &layer.before;
        targets.push(TargetSnapshot {
            target,
            author,
            rules,
        });
    }
    Ok(targets)
}

async fn publish(
    github: &Github,
    workdir: &Path,
    owner: &str,
    name: &str,
    plan: &Plan,
    prepared: &PreparedPlan,
) -> Result<Vec<RefUpdate>> {
    let snapshot = targets(github, owner, name, plan, &prepared.layers).await?;
    let repo = &snapshot[0].target;
    let prefix = format!("/repositories/{}/git", repo.database_id);
    let mut parent = plan.base_oid.clone();
    let mut updates = Vec::new();
    let mut known_remote_blobs = prepared.known_remote_blobs.clone();
    for ((layer, prepared_layer), target_snapshot) in
        plan.layers.iter().zip(&prepared.layers).zip(&snapshot)
    {
        for replacement in &prepared_layer.commits {
            github
                .write_objects(
                    workdir,
                    &prefix,
                    &replacement.objects,
                    &mut known_remote_blobs,
                )
                .await?;
            let commit = github
                .create_verified_commit(&prefix, replacement.tree, &[parent], &replacement.message)
                .await?;
            parse_oid(&commit.sha).context("Invalid created commit ID")?;
            ensure!(
                commit
                    .author
                    .as_ref()
                    .is_some_and(|identity| identity.email == target_snapshot.author)
                    && commit
                        .committer
                        .as_ref()
                        .is_some_and(|identity| identity.email == GITHUB_COMMITTER_EMAIL),
                "Stack PR #{} was not signed by its Factory bot",
                layer.pr
            );
            parent = commit.sha;
        }
        ensure!(
            parent != layer.before,
            "Stack PR #{} would not change",
            layer.pr
        );
        updates.push(RefUpdate {
            name: format!("{HEADS}{}", layer.branch),
            before_oid: layer.before.clone(),
            after_oid: parent.clone(),
            force: true,
        });
    }
    ensure!(
        targets(github, owner, name, plan, &prepared.layers).await? == snapshot,
        "The stack target changed during publication"
    );
    github.update_refs(&repo.id, &parent, &updates).await.with_context(|| {
        format!(
            "Could not confirm stack publication; inspect all remote heads before retrying. Planned updates: {}",
            json!(updates)
        )
    })?;
    Ok(updates)
}

#[cfg(test)]
#[path = "stack_tests.rs"]
mod tests;
