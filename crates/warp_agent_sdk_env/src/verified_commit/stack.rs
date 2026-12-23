use std::collections::{BTreeMap, BTreeSet};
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
    RepositoryId, commit_tree, existing_publish_token, git_bytes, git_command, git_output,
    git_path, parse_oid, verified_origin,
};

const MAX_LAYERS: usize = 10;
const MAX_COMMITS: usize = 100;
const MAX_PLAN_BYTES: u64 = 16 * 1024;
const BOT_AUTHOR_EMAIL_SUFFIX: &str = "[bot]@users.noreply.github.com";
const GITHUB_COMMITTER_EMAIL: &str = "noreply@github.com";

pub(crate) fn rewrite_stack(path: &Path, allow_reauthor: bool) -> Result<()> {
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
        .block_on(publish(
            &github,
            &workdir,
            &owner,
            &name,
            &plan,
            &prepared,
            allow_reauthor,
        ))?;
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
    #[serde(default)]
    base_branch: Option<String>,
}

struct PreparedCommit {
    tree: Oid,
    message: String,
    objects: ObjectWrites,
}

struct PreparedLayer {
    base_branch: String,
    base_before: Option<Oid>,
    originals: Vec<Oid>,
    replacements: Vec<PreparedCommit>,
}

struct PreparedPlan {
    layers: Vec<PreparedLayer>,
    dependents_by_branch: BTreeMap<String, BTreeSet<i32>>,
    known_remote_blobs: BTreeSet<Oid>,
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
            .context("A prepared stack commit must have one parent")?;
        ensure!(
            !headers.any(|line| line.starts_with("parent ")),
            "A prepared stack commit must have one parent"
        );
        Ok(Self {
            parent: parse_oid(parent)?,
            tree: parse_oid(tree)?,
            message: message.to_owned(),
        })
    }
}

fn first_parent_and_tree(workdir: &Path, oid: Oid) -> Result<(Option<Oid>, Oid)> {
    let raw = git_bytes(workdir, &["cat-file", "commit", &oid.to_string()])?;
    let raw = std::str::from_utf8(&raw)?;
    let (headers, _) = raw.split_once("\n\n").context("Invalid commit object")?;
    let mut headers = headers.lines();
    let tree = headers
        .next()
        .and_then(|line| line.strip_prefix("tree "))
        .context("Commit has no tree")?;
    let first_parent = headers
        .find_map(|line| line.strip_prefix("parent "))
        .map(parse_oid)
        .transpose()?;
    Ok((first_parent, parse_oid(tree)?))
}

fn collect_tree_diff_blobs(
    workdir: &Path,
    old_tree: Option<Oid>,
    new_tree: Oid,
    blobs: &mut BTreeSet<Oid>,
) -> Result<()> {
    if old_tree == Some(new_tree) {
        return Ok(());
    }
    const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
    let old = old_tree
        .map(|oid| oid.to_string())
        .unwrap_or_else(|| EMPTY_TREE.to_owned());
    let new = new_tree.to_string();
    let output = git_bytes(
        workdir,
        &[
            "diff-tree",
            "-r",
            "--no-renames",
            "--no-commit-id",
            "--no-abbrev",
            "--raw",
            "-z",
            &old,
            &new,
        ],
    )?;
    let mut fields = output.split(|&byte| byte == b'\0');
    while let Some(header) = fields.next() {
        if header.is_empty() {
            break;
        }
        fields.next().context("Missing Git diff-tree path")?;
        let header = std::str::from_utf8(header)?;
        let mut parts = header
            .strip_prefix(':')
            .context("Invalid Git diff-tree header")?
            .split(' ');
        let new_mode = parts.nth(1).context("Missing Git diff-tree new mode")?;
        let new_oid = parts.nth(1).context("Missing Git diff-tree new OID")?;
        if matches!(new_mode, "100644" | "100755" | "120000") {
            blobs.insert(parse_oid(new_oid)?);
        }
    }
    Ok(())
}

fn original_range(workdir: &Path, stop_base: Oid, tip: Oid, limit: usize) -> Result<Vec<Oid>> {
    let merge_base = git_output(
        workdir,
        &[
            "merge-base",
            "--all",
            &stop_base.to_string(),
            &tip.to_string(),
        ],
    )?;
    ensure!(
        !merge_base.trim().is_empty(),
        "Commit range does not share history with its base"
    );
    let range = format!("{stop_base}..{tip}");
    let max_count = format!("--max-count={}", limit + 1);
    let output = git_output(
        workdir,
        &["rev-list", "--topo-order", "--reverse", &max_count, &range],
    )?;
    let commits: Vec<Oid> = output
        .lines()
        .filter(|line| !line.is_empty())
        .map(parse_oid)
        .collect::<Result<_>>()?;
    ensure!(
        !commits.is_empty() && commits.len() <= limit,
        "Commit range is empty or exceeds its limit"
    );
    Ok(commits)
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
        let mut prs = BTreeSet::new();
        let mut branches = BTreeSet::from([self.base_branch.as_str()]);
        let mut before_by_branch: BTreeMap<String, Oid> = BTreeMap::new();
        let mut prepared_by_branch: BTreeMap<String, Oid> =
            BTreeMap::from([(self.base_branch.clone(), base)]);
        let mut dependents_by_branch: BTreeMap<String, BTreeSet<i32>> = BTreeMap::new();
        let mut remaining_originals = MAX_COMMITS;
        let mut remaining_replacements = MAX_COMMITS;
        let mut known_remote_blobs = BTreeSet::new();
        let mut layers = Vec::with_capacity(self.layers.len());
        for (index, layer) in self.layers.iter().enumerate() {
            ensure!(
                layer.pr > 0 && prs.insert(layer.pr),
                "Stack PR numbers must be positive and unique"
            );
            ensure!(
                git2::Reference::is_valid_name(&format!("{HEADS}{}", layer.branch))
                    && branches.insert(&layer.branch),
                "Stack heads must be distinct valid branch names"
            );
            let effective_base = match &layer.base_branch {
                Some(explicit) => explicit.clone(),
                None if index == 0 => self.base_branch.clone(),
                None => self.layers[index - 1].branch.clone(),
            };
            ensure!(
                effective_base != layer.branch,
                "Stack PR #{} cannot target itself as base",
                layer.pr
            );
            let (stop_base, base_before) = if effective_base == self.base_branch {
                (base, None)
            } else {
                let parent_before = *before_by_branch.get(&effective_base).with_context(|| {
                    format!(
                        "Stack PR #{} base branch `{effective_base}` must appear in an earlier layer",
                        layer.pr
                    )
                })?;
                dependents_by_branch
                    .entry(effective_base.clone())
                    .or_default()
                    .insert(layer.pr);
                (parent_before, Some(parent_before))
            };
            let parent_prepared = *prepared_by_branch.get(&effective_base).with_context(|| {
                format!(
                    "Stack PR #{} missing prepared head for base branch `{effective_base}`",
                    layer.pr
                )
            })?;
            let before = parse_oid(&layer.before)?;
            let prepared = parse_oid(&layer.prepared)?;
            let originals = original_range(workdir, stop_base, before, remaining_originals)
                .with_context(|| {
                    format!(
                        "Stack PR #{} original commits must form a nonempty range from its base (maximum {MAX_COMMITS} commits per stack)",
                        layer.pr
                    )
                })?;
            let replacements =
                linear_range(workdir, parent_prepared, prepared, remaining_replacements)
                    .with_context(|| {
                        format!(
                            "Stack PR #{} prepared commits must form a linear range from the planned parent (maximum {MAX_COMMITS} commits per stack)",
                            layer.pr
                        )
                    })?;
            ensure!(
                !replacements.is_empty(),
                "Stack PR #{} must have at least one prepared commit",
                layer.pr
            );
            remaining_originals -= originals.len();
            remaining_replacements -= replacements.len();
            for &orig_oid in &originals {
                let (orig_parent, orig_tree) = first_parent_and_tree(workdir, orig_oid)?;
                let orig_parent_tree = orig_parent
                    .map(|parent| commit_tree(workdir, parent))
                    .transpose()?;
                collect_tree_diff_blobs(
                    workdir,
                    orig_parent_tree,
                    orig_tree,
                    &mut known_remote_blobs,
                )?;
            }
            let mut previous_replacement_tree = commit_tree(workdir, parent_prepared)?;
            let mut prepared_commits = Vec::with_capacity(replacements.len());
            for replacement in replacements {
                ensure!(
                    !replacement.message.trim().is_empty() && !replacement.message.contains('\0'),
                    "Invalid prepared commit message in stack PR #{}",
                    layer.pr
                );
                let mut objects = ObjectWrites::default();
                objects.compare(workdir, Some(previous_replacement_tree), replacement.tree)?;
                previous_replacement_tree = replacement.tree;
                prepared_commits.push(PreparedCommit {
                    tree: replacement.tree,
                    message: replacement.message,
                    objects,
                });
            }
            before_by_branch.insert(layer.branch.clone(), before);
            prepared_by_branch.insert(layer.branch.clone(), prepared);
            layers.push(PreparedLayer {
                base_branch: effective_base,
                base_before,
                originals,
                replacements: prepared_commits,
            });
        }
        Ok(PreparedPlan {
            layers,
            dependents_by_branch,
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
    #[serde(default)]
    timeline_items: TimelineItems,
    is_in_merge_queue: bool,
    auto_merge_request: Value,
}

#[derive(Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct PageInfo {
    #[serde(default)]
    has_next_page: bool,
}

#[derive(Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct TimelineItems {
    #[serde(default)]
    page_info: PageInfo,
    #[serde(default)]
    nodes: Vec<Option<TimelineItem>>,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(tag = "__typename")]
enum TimelineItem {
    #[serde(rename_all = "camelCase")]
    BaseRefForcePushedEvent { before_commit: Option<RefTarget> },
    #[serde(rename_all = "camelCase")]
    AutomaticBaseChangeSucceededEvent { old_base: String },
    #[serde(rename_all = "camelCase")]
    BaseRefChangedEvent { previous_ref_name: String },
    #[serde(other)]
    Other,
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
#[serde(rename_all = "camelCase")]
struct OriginalCommit {
    oid: String,
    author: Option<CommitIdentity>,
    committer: Option<CommitIdentity>,
    signature: Option<Signature>,
    #[serde(default)]
    associated_pull_requests: AssociatedPullRequests,
}

#[derive(Deserialize, Default, PartialEq, Eq)]
struct AssociatedPullRequests {
    #[serde(default)]
    nodes: Vec<Option<AssociatedPullRequest>>,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct AssociatedPullRequest {
    state: String,
    base_ref_name: String,
    head_repository: Option<RepositoryId>,
    merge_commit: Option<RefTarget>,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct MergedPullRequest {
    head_ref_oid: String,
    head_repository: Option<RepositoryId>,
    merge_commit: Option<RefTarget>,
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
        (author.email.ends_with(BOT_AUTHOR_EMAIL_SUFFIX)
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
        totalCount nodes{commit{oid author{email} committer{email} signature{isValid wasSignedByGitHub} associatedPullRequests(first:10){nodes{state baseRefName headRepository{id} mergeCommit{oid}}}}}
      }
      timelineItems(first:100,itemTypes:[BASE_REF_FORCE_PUSHED_EVENT,AUTOMATIC_BASE_CHANGE_SUCCEEDED_EVENT,BASE_REF_CHANGED_EVENT]){
        pageInfo{hasNextPage}
        nodes{
          __typename
          ... on BaseRefForcePushedEvent{beforeCommit{oid}}
          ... on AutomaticBaseChangeSucceededEvent{oldBase}
          ... on BaseRefChangedEvent{previousRefName}
        }
      }
      isInMergeQueue autoMergeRequest{enabledAt}
      headRef{
        branchProtectionRule{allowsForcePushes lockBranch restrictsPushes requiresApprovingReviews requiresStatusChecks}
        refUpdateRule{allowsForcePushes requiredApprovingReviewCount requiredStatusCheckContexts viewerCanPush}
        target{oid}
      }
    }
    heads:pullRequests(headRefName:$head,states:OPEN,first:1){totalCount nodes{number}}
    dependents:pullRequests(baseRefName:$head,states:OPEN,first:20){totalCount nodes{number}}
  }
}";

const MERGED_BASE_PULLS: &str = "
query($owner:String!,$name:String!,$head:String!,$base:String!){
  repository(owner:$owner,name:$name){
    pullRequests(headRefName:$head,baseRefName:$base,states:MERGED,last:5){
      nodes{headRefOid headRepository{id} mergeCommit{oid}}
    }
  }
}";

fn local_is_ancestor(workdir: &Path, ancestor: Oid, descendant: Oid) -> Result<Option<bool>> {
    if ancestor == descendant {
        return Ok(Some(true));
    }
    let output = git_command(
        workdir,
        &[
            "merge-base",
            "--is-ancestor",
            &ancestor.to_string(),
            &descendant.to_string(),
        ],
    )
    .output()?;
    match output.status.code() {
        Some(0) => Ok(Some(true)),
        Some(1) => Ok(Some(false)),
        _ => Ok(None),
    }
}

async fn collect_former_base_oids(
    github: &Github,
    owner: &str,
    name: &str,
    target: &Target,
    pull: &Pull,
    plan: &Plan,
    before: Oid,
) -> Result<BTreeSet<Oid>> {
    #[derive(Deserialize)]
    struct MergedResponse {
        repository: Option<MergedRepo>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct MergedRepo {
        pull_requests: MergedPullList,
    }
    #[derive(Deserialize)]
    struct MergedPullList {
        nodes: Vec<Option<MergedPullRequest>>,
    }

    let mut former_bases = BTreeSet::new();
    let mut old_base_branches = BTreeSet::new();
    // Only trust BaseRefForcePushedEvent before any manual BaseRefChangedEvent when the full
    // filtered timeline was returned so a manual base swap cannot forge a former base commit.
    let mut trust_force_push = !pull.timeline_items.page_info.has_next_page;
    for item in pull.timeline_items.nodes.iter().flatten() {
        match item {
            TimelineItem::BaseRefForcePushedEvent {
                before_commit: Some(commit),
            } => {
                if trust_force_push {
                    former_bases.insert(parse_oid(&commit.oid)?);
                }
            }
            TimelineItem::BaseRefForcePushedEvent {
                before_commit: None,
            }
            | TimelineItem::Other => {}
            TimelineItem::AutomaticBaseChangeSucceededEvent { old_base } => {
                if old_base != &plan.base_branch {
                    old_base_branches.insert(old_base.as_str());
                }
            }
            TimelineItem::BaseRefChangedEvent { previous_ref_name } => {
                if previous_ref_name != &plan.base_branch {
                    old_base_branches.insert(previous_ref_name.as_str());
                }
                trust_force_push = false;
            }
        }
    }

    for old_base in old_base_branches {
        let response: MergedResponse = github
            .graphql(
                "Read merged base PRs",
                MERGED_BASE_PULLS,
                json!({
                    "owner": owner,
                    "name": name,
                    "head": old_base,
                    "base": plan.base_branch,
                }),
            )
            .await?;
        let Some(repo) = response.repository else {
            continue;
        };
        for merged in repo.pull_requests.nodes.into_iter().flatten() {
            let same_repo = merged
                .head_repository
                .as_ref()
                .is_some_and(|head_repo| head_repo.id == target.id);
            if !same_repo {
                continue;
            }
            if let Some(merge_commit) = merged.merge_commit.as_ref()
                && github
                    .is_ancestor(target.database_id, &merge_commit.oid, &plan.base_oid)
                    .await?
            {
                former_bases.insert(parse_oid(&merged.head_ref_oid)?);
            }
        }
    }

    for PullCommit { commit } in &pull.commits.nodes {
        let oid = parse_oid(&commit.oid)?;
        if oid == before {
            continue;
        }
        for associated in commit.associated_pull_requests.nodes.iter().flatten() {
            let merged_into_base = associated.state == "MERGED"
                && associated.base_ref_name == plan.base_branch
                && associated
                    .head_repository
                    .as_ref()
                    .is_some_and(|head_repo| head_repo.id == target.id);
            if !merged_into_base {
                continue;
            }
            if let Some(merge_commit) = associated.merge_commit.as_ref()
                && github
                    .is_ancestor(target.database_id, &merge_commit.oid, &plan.base_oid)
                    .await?
            {
                former_bases.insert(oid);
                break;
            }
        }
    }

    Ok(former_bases)
}

#[allow(clippy::too_many_arguments)]
async fn verified_layer_author(
    github: &Github,
    workdir: &Path,
    owner: &str,
    name: &str,
    target: &Target,
    pull: &Pull,
    plan: &Plan,
    layer: &Layer,
    prepared_layer: &PreparedLayer,
    allow_reauthor: bool,
) -> Result<Option<String>> {
    let pr = layer.pr;
    let originals = &prepared_layer.originals;
    ensure!(
        pull.commits.total_count == originals.len()
            && pull.commits.nodes.len() == pull.commits.total_count,
        "Stack PR #{pr} commit count does not match the local plan"
    );
    let before = parse_oid(&layer.before)?;
    let mut expected: BTreeSet<_> = originals.iter().copied().collect();
    let mut bot: Option<&str> = None;
    let mut unverified = Vec::new();
    for PullCommit { commit } in &pull.commits.nodes {
        let oid = parse_oid(&commit.oid)?;
        ensure!(
            expected.remove(&oid),
            "Stack PR #{pr} original commit IDs do not match the local plan"
        );
        if allow_reauthor {
            continue;
        }
        // A PR attribution comment proves who posted it, not who authored a commit.
        if let Some(author) = commit.verified_bot_author() {
            ensure!(
                bot.is_none_or(|bot| bot == author),
                "Stack PR #{pr} has commits from more than one bot"
            );
            bot = Some(author);
        } else {
            unverified.push(oid);
        }
    }

    if allow_reauthor {
        return Ok(None);
    }

    if !unverified.is_empty() {
        if prepared_layer.base_before.is_some() {
            bail!(
                "Stack PR #{pr} commit {} is not verified as bot-authored; refusing to rewrite",
                unverified[0]
            );
        }
        if unverified.contains(&before) {
            bail!(
                "Stack PR #{pr} commit {before} is not verified as bot-authored; refusing to rewrite"
            );
        }
        let former_bases =
            collect_former_base_oids(github, owner, name, target, pull, plan, before).await?;
        for oid in unverified {
            let mut proven_former_base = false;
            let mut remote_only = Vec::new();
            for &former_base in &former_bases {
                match local_is_ancestor(workdir, oid, former_base)? {
                    Some(true) => {
                        proven_former_base = true;
                        break;
                    }
                    Some(false) => {}
                    None => remote_only.push(former_base),
                }
            }
            if !proven_former_base {
                for former_base in remote_only {
                    if github
                        .is_ancestor(
                            target.database_id,
                            &oid.to_string(),
                            &former_base.to_string(),
                        )
                        .await?
                    {
                        proven_former_base = true;
                        break;
                    }
                }
            }
            ensure!(
                proven_former_base,
                "Stack PR #{pr} commit {oid} is not verified as bot-authored; refusing to rewrite"
            );
        }
    }

    bot.map(|email| Some(email.to_owned()))
        .context("Stack PR has no verified original commits")
}

impl PullList {
    fn matches(&self, only: Option<i32>) -> bool {
        self.total_count == usize::from(only.is_some())
            && self.nodes.iter().map(|node| node.number).eq(only)
    }

    fn matches_set(&self, expected: &BTreeSet<i32>) -> bool {
        self.total_count == expected.len()
            && self.nodes.len() == self.total_count
            && self
                .nodes
                .iter()
                .map(|node| node.number)
                .collect::<BTreeSet<_>>()
                == *expected
    }
}

#[derive(PartialEq, Eq)]
struct TargetSnapshot {
    target: Target,
    author: Option<String>,
    rules: Vec<BranchRule>,
}

async fn targets(
    github: &Github,
    workdir: &Path,
    owner: &str,
    name: &str,
    plan: &Plan,
    prepared: &PreparedPlan,
    allow_reauthor: bool,
) -> Result<Vec<TargetSnapshot>> {
    #[derive(Deserialize)]
    struct Response {
        repository: Option<Target>,
    }

    let empty_dependents = BTreeSet::new();
    let mut targets: Vec<TargetSnapshot> = Vec::new();
    for (layer, prepared_layer) in plan.layers.iter().zip(&prepared.layers) {
        let response: Response = github
            .graphql(
                "Read stack PR",
                STACK_TARGET,
                json!({
                    "owner":owner,"name":name,"pr":layer.pr,"head":layer.branch,
                    "commitCount":prepared_layer.originals.len(),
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
                && pull.base_ref_name == prepared_layer.base_branch
                && head.target.oid == layer.before,
            "Stack PR #{} no longer matches the same-repository plan",
            layer.pr
        );
        if let Some(expected_base_oid) = prepared_layer.base_before {
            ensure!(
                pull_base_oid == expected_base_oid.to_string(),
                "Stack PR #{} no longer matches the same-repository plan",
                layer.pr
            );
        } else {
            ensure!(
                github
                    .is_ancestor(target.database_id, &plan.base_oid, pull_base_oid)
                    .await?,
                "Stack PR #{} base branch does not contain planned base_oid",
                layer.pr
            );
        }
        ensure!(
            !pull.is_in_merge_queue && pull.auto_merge_request.is_null(),
            "Stack PR #{} is queued or has auto-merge enabled",
            layer.pr
        );
        let expected_dependents = prepared
            .dependents_by_branch
            .get(&layer.branch)
            .unwrap_or(&empty_dependents);
        ensure!(
            target.heads.matches(Some(layer.pr))
                && target.dependents.matches_set(expected_dependents),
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
        let author = verified_layer_author(
            github,
            workdir,
            owner,
            name,
            &target,
            pull,
            plan,
            layer,
            prepared_layer,
            allow_reauthor,
        )
        .await?;
        if !allow_reauthor {
            ensure!(
                targets.first().is_none_or(|first| first.author == author),
                "All stack commits must be authored by the same Factory bot"
            );
        }
        if prepared_layer.base_before.is_none() {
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
    allow_reauthor: bool,
) -> Result<Vec<RefUpdate>> {
    let snapshot = targets(github, workdir, owner, name, plan, prepared, allow_reauthor).await?;
    let repo = &snapshot[0].target;
    let prefix = format!("/repositories/{}/git", repo.database_id);
    let mut signed_heads: BTreeMap<String, String> =
        BTreeMap::from([(plan.base_branch.clone(), plan.base_oid.clone())]);
    let mut updates = Vec::with_capacity(plan.layers.len());
    let mut known_remote_blobs = prepared.known_remote_blobs.clone();
    let mut signing_bot: Option<String> = None;
    for ((layer, prepared_layer), target_snapshot) in
        plan.layers.iter().zip(&prepared.layers).zip(&snapshot)
    {
        let mut parent = signed_heads
            .get(&prepared_layer.base_branch)
            .with_context(|| {
                format!(
                    "Missing signed parent for stack PR #{} base `{}`",
                    layer.pr, prepared_layer.base_branch
                )
            })?
            .clone();
        for replacement in &prepared_layer.replacements {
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
            let created_author = commit
                .author
                .as_ref()
                .map(|identity| identity.email.as_str());
            let author_matches = match target_snapshot.author.as_deref() {
                Some(expected) => created_author == Some(expected),
                None => created_author.is_some_and(|email| {
                    email.ends_with(BOT_AUTHOR_EMAIL_SUFFIX)
                        && signing_bot.as_deref().is_none_or(|bot| bot == email)
                }),
            };
            ensure!(
                author_matches
                    && commit
                        .committer
                        .as_ref()
                        .is_some_and(|identity| identity.email == GITHUB_COMMITTER_EMAIL),
                "Stack PR #{} was not signed by its Factory bot",
                layer.pr
            );
            if signing_bot.is_none()
                && let Some(email) = created_author
            {
                signing_bot = Some(email.to_owned());
            }
            parent = commit.sha;
        }
        ensure!(
            parent != layer.before,
            "Stack PR #{} would not change",
            layer.pr
        );
        signed_heads.insert(layer.branch.clone(), parent.clone());
        updates.push(RefUpdate {
            name: format!("{HEADS}{}", layer.branch),
            before_oid: layer.before.clone(),
            after_oid: parent,
            force: true,
        });
    }
    ensure!(
        targets(github, workdir, owner, name, plan, prepared, allow_reauthor).await? == snapshot,
        "The stack target changed during publication"
    );
    let mutation_id = updates
        .last()
        .context("Stack plan produced no updates")?
        .after_oid
        .clone();
    github.update_refs(&repo.id, &mutation_id, &updates).await.with_context(|| {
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
