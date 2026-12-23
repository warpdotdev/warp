use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use base64::Engine as _;
use command::blocking::Command;
use git2::Oid;
use reqwest::{Client, Method, Response, Url};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use serde_json::{Value, json};

use self::diagnostics::{describe_rejection, http_error_codes, rejection_codes, response_summary};
use super::driver::git_credentials::restricted::existing_publish_token;

mod diagnostics;
mod stack;
pub(crate) use stack::rewrite_stack;

const API_ORIGIN: &str = "https://api.github.com";
const HEADS: &str = "refs/heads/";
const MAX_INLINE_BLOB_BYTES: u64 = 64 * 1024;
const MAX_INLINE_TREE_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Clone, Copy)]
enum PublishMode<'a> {
    Existing,
    Create { base: &'a str },
    Merge { pull_request: i32 },
}

#[derive(Deserialize, PartialEq, Eq)]
struct CommitIdentity {
    email: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RefUpdate {
    name: String,
    before_oid: String,
    after_oid: String,
    force: bool,
}

pub(crate) fn run(message_file: &Path, base: Option<&str>, merge_pr: Option<i32>) -> Result<()> {
    let token = existing_publish_token()?;
    let workdir = git_path(Path::new("."), "--show-toplevel")?;
    let (owner, name) = verified_origin(&workdir)?;
    let git = LocalIndex::capture(&workdir)?;
    let message = fs::read_to_string(message_file)?;
    ensure!(
        !message.trim().is_empty() && !message.contains('\0'),
        "Invalid commit message"
    );
    let base = base.map(|name| format!("{HEADS}{name}"));
    if let Some(base) = &base {
        ensure!(
            git2::Reference::is_valid_name(base) && base != &git.branch,
            "The remote base must be a different branch"
        );
    }
    let mode = match (base.as_deref(), merge_pr) {
        (None, None) => PublishMode::Existing,
        (Some(base), None) => PublishMode::Create { base },
        (None, Some(pull_request)) => PublishMode::Merge { pull_request },
        (Some(_), Some(_)) => bail!("--base and --merge-pr cannot be combined"),
    };
    let api = Github::new(API_ORIGIN.parse()?, &token)?;
    let oid = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(api.publish(&workdir, &git, &owner, &name, mode, &message))?;
    git.reconcile(&workdir, oid)
        .with_context(|| format!("GitHub accepted {oid}, but local reconciliation failed; inspect the branch before retrying"))?;
    println!("{oid}");
    Ok(())
}

fn git_output(workdir: &Path, args: &[&str]) -> Result<String> {
    Ok(String::from_utf8(git_bytes(workdir, args)?)?)
}

fn git_command(workdir: &Path, args: &[&str]) -> Command {
    let mut command = Command::new("git");
    command
        .current_dir(workdir)
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
        ])
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_NO_LAZY_FETCH", "1");
    for var in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_NAMESPACE",
        "GIT_QUARANTINE_PATH",
    ] {
        command.env_remove(var);
    }
    // Local object reads must not contact a repository-configured promisor remote.
    if args[0] != "fetch" {
        command.env("GIT_ALLOW_PROTOCOL", "");
    }
    command
}

fn git_bytes(workdir: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let output = git_command(workdir, args).output()?;
    ensure!(output.status.success(), "Git {} failed", args[0]);
    Ok(output.stdout)
}

fn git_path(workdir: &Path, option: &str) -> Result<PathBuf> {
    let output = git_bytes(workdir, &["rev-parse", option])?;
    let path = output
        .strip_suffix(b"\n")
        .context("Invalid Git path output")?;
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt as _;

        Ok(PathBuf::from(std::ffi::OsStr::from_bytes(path)))
    }
    #[cfg(windows)]
    {
        let path = path.strip_suffix(b"\r").unwrap_or(path);
        Ok(PathBuf::from(std::str::from_utf8(path)?))
    }
}

fn parse_oid(value: &str) -> Result<Oid> {
    let oid = Oid::from_str(value)?;
    ensure!(
        !oid.is_zero() && oid.to_string() == value,
        "Invalid Git object ID"
    );
    Ok(oid)
}

fn verified_origin(workdir: &Path) -> Result<(String, String)> {
    let fetch = git_output(workdir, &["remote", "get-url", "origin"])?;
    let push = git_output(workdir, &["remote", "get-url", "--push", "--all", "origin"])?;
    let parse = |url: &str| {
        let path = url
            .trim_end_matches(['\r', '\n'])
            .strip_prefix("https://github.com/")
            .context("Origin must use the managed GitHub HTTPS transport")?;
        let path = path.strip_suffix(".git").unwrap_or(path);
        let (owner, name) = path.split_once('/').context("Invalid GitHub origin")?;
        ensure!(
            [owner, name].into_iter().all(|part| {
                !part.is_empty()
                    && part != "."
                    && part != ".."
                    && part.bytes().all(|byte| {
                        byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')
                    })
            }),
            "Invalid GitHub origin"
        );
        Ok((owner.to_owned(), name.to_owned()))
    };
    let target = parse(&fetch)?;
    ensure!(
        parse(&push)? == target,
        "Origin fetch and push targets differ"
    );
    Ok(target)
}

#[derive(PartialEq, Eq)]
struct LocalIndex {
    branch: String,
    parent: Oid,
    merge_parent: Option<Oid>,
    tree: Oid,
}

impl LocalIndex {
    fn capture(workdir: &Path) -> Result<Self> {
        let git_dir = git_path(workdir, "--absolute-git-dir")?;
        ensure!(
            !git_dir.join("MERGE_AUTOSTASH").try_exists()?,
            "A merge prepared with autostash cannot be published"
        );
        for marker in [
            "rebase-merge",
            "rebase-apply",
            "CHERRY_PICK_HEAD",
            "REVERT_HEAD",
            "sequencer",
            "BISECT_LOG",
        ] {
            ensure!(
                !git_dir.join(marker).try_exists()?,
                "Git operation in progress"
            );
        }
        let head = git_output(workdir, &["symbolic-ref", "HEAD"])
            .context("A named local branch is required")?;
        let branch = head.trim_end().to_owned();
        ensure!(
            branch.starts_with(HEADS),
            "A named local branch is required"
        );
        let parent = git_output(workdir, &["rev-parse", "--verify", "HEAD^{commit}"])
            .context("A local branch with a commit is required")?;
        let parent = parse_oid(parent.trim_end())?;
        let merge_parent = match fs::read_to_string(git_dir.join("MERGE_HEAD")) {
            Ok(merge_head) => {
                let mut heads = merge_head.lines();
                let head = heads.next().context("MERGE_HEAD is empty")?;
                ensure!(
                    heads.next().is_none(),
                    "A merge must have exactly one MERGE_HEAD"
                );
                let head = parse_oid(head).context("Invalid MERGE_HEAD")?;
                ensure!(head != parent, "Merge parents must differ");
                let kind = git_output(workdir, &["cat-file", "-t", &head.to_string()])?;
                ensure!(kind.trim_end() == "commit", "MERGE_HEAD must be a commit");
                Some(head)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error).context("Could not read MERGE_HEAD"),
        };
        ensure!(
            git_bytes(workdir, &["ls-files", "--unmerged", "-z"])?.is_empty(),
            "The Git index has unresolved conflicts"
        );
        let staged_diff = |visibility| {
            git_bytes(
                workdir,
                &[
                    "diff-index",
                    "--cached",
                    "--no-ext-diff",
                    "--no-renames",
                    "--ignore-submodules=none",
                    "--raw",
                    visibility,
                    "-z",
                    &parent.to_string(),
                    "--",
                ],
            )
        };
        ensure!(
            staged_diff("--ita-visible-in-index")? == staged_diff("--ita-invisible-in-index")?,
            "Stage or remove intent-to-add entries before publishing"
        );
        let tree = parse_oid(git_output(workdir, &["write-tree"])?.trim_end())?;
        Ok(Self {
            branch,
            parent,
            merge_parent,
            tree,
        })
    }

    fn parents(&self) -> impl Iterator<Item = Oid> + '_ {
        std::iter::once(self.parent).chain(self.merge_parent)
    }

    fn ensure_unchanged(&self, workdir: &Path) -> Result<()> {
        ensure!(
            *self == Self::capture(workdir)?,
            "Local branch, merge state, or staged tree changed during publication"
        );
        Ok(())
    }

    fn reconcile(&self, workdir: &Path, oid: Oid) -> Result<()> {
        git_output(
            workdir,
            &[
                "fetch",
                "--no-tags",
                "--no-write-fetch-head",
                "--no-recurse-submodules",
                "--refmap=",
                "origin",
                &oid.to_string(),
            ],
        )?;
        let commit = git_bytes(workdir, &["cat-file", "commit", &oid.to_string()])?;
        let mut headers = commit.split(|&byte| byte == b'\n');
        let tree = format!("tree {}", self.tree);
        ensure!(
            headers.next() == Some(tree.as_bytes())
                && self.parents().all(|parent| {
                    headers.next() == Some(format!("parent {parent}").as_bytes())
                })
                && headers
                    .next()
                    .is_some_and(|header| !header.starts_with(b"parent ")),
            "Fetched commit does not match the staged tree and parents"
        );
        self.ensure_unchanged(workdir)?;
        git_output(
            workdir,
            &[
                "update-ref",
                "--no-deref",
                "-m",
                "publish verified commit",
                &self.branch,
                &oid.to_string(),
                &self.parent.to_string(),
            ],
        )?;
        if self.merge_parent.is_some() {
            git_output(workdir, &["merge", "--quit"])?;
        }
        Ok(())
    }
}

#[derive(Serialize)]
#[serde(untagged)]
enum EntryPayload {
    Sha { sha: Option<String> },
    Content { content: String },
}

#[derive(Serialize)]
struct Entry {
    path: String,
    mode: &'static str,
    #[serde(rename = "type")]
    object_type: &'static str,
    #[serde(flatten)]
    payload: EntryPayload,
}

struct TreeEntrySpec {
    path: String,
    mode: &'static str,
    object_type: &'static str,
    oid: Option<Oid>,
}

struct TreeWrite {
    local: Oid,
    base: Option<Oid>,
    entries: Vec<TreeEntrySpec>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct TreeChild<'a> {
    mode: &'a str,
    oid: Oid,
}

#[derive(Default)]
struct ObjectWrites {
    blobs: BTreeSet<Oid>,
    trees: Vec<TreeWrite>,
}

impl ObjectWrites {
    fn compare(&mut self, workdir: &Path, old: Option<Oid>, new: Oid) -> Result<()> {
        if old == Some(new) {
            return Ok(());
        }
        let old_entries = old.map(|tree| list_tree(workdir, tree)).transpose()?;
        let new_entries = list_tree(workdir, new)?;
        let prior = old_entries
            .as_deref()
            .map(tree_entries)
            .transpose()?
            .unwrap_or_default();
        let current = tree_entries(&new_entries)?;
        let mut entries = Vec::new();
        for (&name, &entry) in &current {
            let before = prior.get(name);
            if before == Some(&entry) {
                continue;
            }
            let update = tree_entry(name, entry, true)?;
            match update.object_type {
                "tree" => {
                    let old = before
                        .filter(|child| child.mode == "040000")
                        .map(|child| child.oid);
                    self.compare(workdir, old, entry.oid)?;
                }
                "blob" => {
                    self.blobs.insert(entry.oid);
                }
                _ => {}
            }
            entries.push(update);
        }
        for (name, entry) in prior {
            if !current.contains_key(name) {
                entries.push(tree_entry(name, entry, false)?);
            }
        }
        self.trees.push(TreeWrite {
            local: new,
            base: old,
            entries,
        });
        Ok(())
    }
}

fn list_tree(workdir: &Path, tree: Oid) -> Result<Vec<u8>> {
    git_bytes(workdir, &["ls-tree", "-z", &tree.to_string()])
}

fn tree_entries(output: &[u8]) -> Result<BTreeMap<&[u8], TreeChild<'_>>> {
    output
        .split(|&byte| byte == b'\0')
        .filter(|entry| !entry.is_empty())
        .map(|entry| {
            let mut fields = entry.splitn(2, |&byte| byte == b'\t');
            let header = std::str::from_utf8(fields.next().context("Missing Git tree header")?)?;
            let name = fields.next().context("Missing Git tree entry name")?;
            let mut header = header.split(' ');
            let mode = header.next().context("Missing Git tree entry mode")?;
            let oid = header.nth(1).context("Missing Git tree entry ID")?;
            Ok((
                name,
                TreeChild {
                    mode,
                    oid: parse_oid(oid)?,
                },
            ))
        })
        .collect()
}

fn tree_entry(name: &[u8], entry: TreeChild<'_>, present: bool) -> Result<TreeEntrySpec> {
    let (mode, object_type) = match entry.mode {
        "100644" => ("100644", "blob"),
        "100755" => ("100755", "blob"),
        "120000" => ("120000", "blob"),
        "160000" => ("160000", "commit"),
        "040000" => ("040000", "tree"),
        _ => bail!("Unsupported Git tree entry mode"),
    };
    let path = std::str::from_utf8(name)
        .context("Non-UTF-8 Git paths cannot be published")?
        .to_owned();
    Ok(TreeEntrySpec {
        path,
        mode,
        object_type,
        oid: present.then_some(entry.oid),
    })
}

fn commit_tree(workdir: &Path, commit: Oid) -> Result<Oid> {
    let revision = format!("{commit}^{{tree}}");
    parse_oid(git_output(workdir, &["rev-parse", "--verify", &revision])?.trim_end())
}

struct Github {
    api: Url,
    client: Client,
}

#[derive(Deserialize)]
struct Object {
    sha: String,
}

#[derive(Deserialize)]
struct CreatedCommit {
    sha: String,
    tree: Object,
    parents: Vec<Object>,
    message: String,
    verification: Verification,
    author: Option<CommitIdentity>,
    committer: Option<CommitIdentity>,
}

#[derive(Deserialize)]
struct Verification {
    verified: bool,
    reason: String,
}

#[derive(Deserialize, PartialEq, Eq)]
struct RefInfo {
    target: RefTarget,
}

#[derive(Deserialize, PartialEq, Eq)]
struct RefTarget {
    oid: String,
}

#[derive(Deserialize)]
struct RemoteRepository {
    id: String,
    #[serde(rename = "databaseId")]
    database_id: u64,
    #[serde(rename = "nameWithOwner")]
    name_with_owner: String,
    branch: Option<RefInfo>,
    base: Option<RefInfo>,
    #[serde(rename = "defaultBranchRef")]
    default_branch: Option<NamedRef>,
    #[serde(rename = "pullRequest")]
    pull_request: Option<RemotePullRequest>,
}

#[derive(Deserialize)]
struct NamedRef {
    name: String,
}

#[derive(Deserialize, PartialEq, Eq)]
struct RepositoryId {
    id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RemotePullRequest {
    state: String,
    head_repository: Option<RepositoryId>,
    head_ref_name: String,
    base_ref_name: String,
    base_ref: Option<RefInfo>,
    is_in_merge_queue: bool,
    auto_merge_request: Value,
}

impl RemoteRepository {
    fn validate_merge(&self, git: &LocalIndex) -> Result<(&str, &str)> {
        let pr = self
            .pull_request
            .as_ref()
            .context("Pull request unavailable")?;
        ensure!(pr.state == "OPEN", "The pull request is not open");
        ensure!(
            pr.head_repository
                .as_ref()
                .is_some_and(|head| head.id == self.id),
            "The pull request must have its head and base in origin"
        );
        ensure!(
            !pr.is_in_merge_queue && pr.auto_merge_request.is_null(),
            "The pull request is queued or has auto-merge enabled"
        );
        let default = self
            .default_branch
            .as_ref()
            .context("Default branch unavailable")?;
        let branch = git
            .branch
            .strip_prefix(HEADS)
            .context("A local branch is required")?;
        ensure!(
            branch == pr.head_ref_name && branch != pr.base_ref_name && branch != default.name,
            "The local branch must match the pull request head, not its base or the default branch"
        );
        let base_oid = pr
            .base_ref
            .as_ref()
            .context("Pull request base branch unavailable")?
            .target
            .oid
            .as_str();
        Ok((&pr.base_ref_name, base_oid))
    }
}

impl Github {
    fn new(api: Url, token: &str) -> Result<Self> {
        let mut auth = reqwest::header::HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| anyhow::anyhow!("Invalid GitHub authorization header"))?;
        auth.set_sensitive(true);
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(reqwest::header::AUTHORIZATION, auth);
        let client = Client::builder()
            .default_headers(headers)
            .user_agent("oz-verified-commit")
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .timeout(Duration::from_secs(60))
            .build()?;
        Ok(Self { api, client })
    }

    async fn post<T: DeserializeOwned>(
        &self,
        operation: &'static str,
        path: &str,
        body: Value,
    ) -> Result<T> {
        self.request(operation, Method::POST, path, Some(body))
            .await
    }

    async fn request<T: DeserializeOwned>(
        &self,
        operation: &'static str,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<T> {
        let response = self.send(operation, method, path, body).await?;
        let summary = response_summary(&response);
        response
            .json()
            .await
            .map_err(|_| anyhow::anyhow!("{operation}: invalid GitHub response ({summary})"))
    }

    async fn send(
        &self,
        operation: &str,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<Response> {
        let url = self
            .api
            .join(path)
            .map_err(|_| anyhow::anyhow!("{operation}: invalid GitHub request URL"))?;
        let response = self
            .client
            .request(method, url)
            .header(reqwest::header::ACCEPT, "application/vnd.github+json");
        let response = match body {
            Some(body) => response.json(&body),
            None => response,
        }
        .send()
        .await
        .map_err(|_| anyhow::anyhow!("{operation}: GitHub request failed"))?;
        if !response.status().is_success() {
            let summary = response_summary(&response);
            let details = describe_rejection(&summary, http_error_codes(response).await);
            bail!("{operation}: GitHub rejected the request ({details})");
        }
        Ok(response)
    }

    async fn graphql<T: DeserializeOwned>(
        &self,
        operation: &'static str,
        query: &str,
        variables: Value,
    ) -> Result<T> {
        #[derive(Deserialize)]
        struct Envelope {
            data: Option<Box<RawValue>>,
            #[serde(default)]
            errors: Vec<Value>,
        }
        let operation = format!("{operation} (POST /graphql)");
        let response = self
            .send(
                &operation,
                Method::POST,
                "/graphql",
                Some(json!({ "query": query, "variables": variables })),
            )
            .await?;
        let summary = response_summary(&response);
        let envelope: Envelope = response
            .json()
            .await
            .map_err(|_| anyhow::anyhow!("{operation}: invalid GitHub response ({summary})"))?;
        if !envelope.errors.is_empty() {
            let details = describe_rejection(&summary, rejection_codes(&envelope.errors));
            bail!("{operation}: GitHub rejected the GraphQL operation ({details})");
        }
        let data = envelope.data.with_context(|| {
            format!("{operation}: GitHub did not return GraphQL data ({summary})")
        })?;
        serde_json::from_str(data.get())
            .map_err(|_| anyhow::anyhow!("{operation}: invalid GitHub GraphQL data ({summary})"))
    }

    async fn target(
        &self,
        owner: &str,
        name: &str,
        branch: &str,
        mode: PublishMode<'_>,
    ) -> Result<RemoteRepository> {
        #[derive(Deserialize)]
        struct Response {
            repository: Option<RemoteRepository>,
        }
        let mut variables = json!({"owner":owner,"name":name,"branch":branch});
        let response: Response = match mode {
            PublishMode::Merge { pull_request } => {
                variables["number"] = json!(pull_request);
                self.graphql(
                    "Read merge PR",
                    "query($owner:String!,$name:String!,$branch:String!,$number:Int!){repository(owner:$owner,name:$name){id databaseId nameWithOwner branch:ref(qualifiedName:$branch){target{oid}} defaultBranchRef{name} pullRequest(number:$number){state headRepository{id} headRefName baseRefName baseRef{target{oid}} isInMergeQueue autoMergeRequest{enabledAt}}}}",
                    variables,
                ).await?
            }
            PublishMode::Existing | PublishMode::Create { .. } => {
                variables["base"] = json!(match mode {
                    PublishMode::Create { base } => base,
                    PublishMode::Existing | PublishMode::Merge { .. } => branch,
                });
                self.graphql(
                    "Read publication target",
                    "query($owner:String!,$name:String!,$branch:String!,$base:String!){repository(owner:$owner,name:$name){id databaseId nameWithOwner branch:ref(qualifiedName:$branch){target{oid}} base:ref(qualifiedName:$base){target{oid}}}}",
                    variables,
                ).await?
            }
        };
        let target = response
            .repository
            .context("GitHub repository unavailable")?;
        ensure!(
            target.database_id != 0
                && !target.id.is_empty()
                && target
                    .name_with_owner
                    .eq_ignore_ascii_case(&format!("{owner}/{name}")),
            "GitHub repository does not match origin"
        );
        Ok(target)
    }

    async fn is_ancestor(&self, repo_db_id: u64, ancestor: &str, tip: &str) -> Result<bool> {
        if ancestor == tip {
            return Ok(true);
        }
        #[derive(Deserialize)]
        struct Compare {
            status: String,
            behind_by: u64,
        }
        let operation = "Compare commits (GET /repositories/{id}/compare/{base}...{head})";
        let path = format!("/repositories/{repo_db_id}/compare/{ancestor}...{tip}?per_page=1");
        let url = self
            .api
            .join(&path)
            .map_err(|_| anyhow::anyhow!("{operation}: invalid GitHub request URL"))?;
        let response = self
            .client
            .request(Method::GET, url)
            .header(reqwest::header::ACCEPT, "application/vnd.github+json")
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("{operation}: GitHub request failed"))?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(false);
        }
        if !response.status().is_success() {
            let summary = response_summary(&response);
            let details = describe_rejection(&summary, http_error_codes(response).await);
            bail!("{operation}: GitHub rejected the request ({details})");
        }
        let summary = response_summary(&response);
        let compare: Compare = response
            .json()
            .await
            .map_err(|_| anyhow::anyhow!("{operation}: invalid GitHub response ({summary})"))?;
        Ok(matches!(compare.status.as_str(), "ahead" | "identical") && compare.behind_by == 0)
    }

    async fn upload_blob(&self, prefix: &str, oid: Oid, blob: Vec<u8>) -> Result<()> {
        let oid = oid.to_string();
        let object: Object = self
            .post(
                "Upload blob (POST /repositories/{id}/git/blobs)",
                &format!("{prefix}/blobs"),
                json!({
                    "content": base64::engine::general_purpose::STANDARD.encode(blob),
                    "encoding": "base64",
                }),
            )
            .await?;
        ensure!(
            object.sha == oid,
            "GitHub blob does not match its local object ID"
        );
        Ok(())
    }

    async fn write_objects(
        &self,
        workdir: &Path,
        prefix: &str,
        objects: &ObjectWrites,
        known_remote_blobs: &mut BTreeSet<Oid>,
    ) -> Result<()> {
        for tree in &objects.trees {
            let mut tree_inline_bytes: u64 = 0;
            let mut inlined_blobs = Vec::new();
            let mut entries = Vec::with_capacity(tree.entries.len());
            for spec in &tree.entries {
                let payload = match (spec.object_type, spec.oid) {
                    (_, None) => EntryPayload::Sha { sha: None },
                    ("blob", Some(oid)) if !known_remote_blobs.contains(&oid) => {
                        let oid_str = oid.to_string();
                        let size = git_output(workdir, &["cat-file", "-s", &oid_str])?
                            .trim_end()
                            .parse::<u64>()?;
                        ensure!(
                            size <= 100 * 1024 * 1024,
                            "Staged blob exceeds GitHub's 100 MiB limit"
                        );
                        let blob = git_bytes(workdir, &["cat-file", "blob", &oid_str])?;
                        let can_inline = matches!(spec.mode, "100644" | "100755")
                            && size <= MAX_INLINE_BLOB_BYTES
                            && tree_inline_bytes + size <= MAX_INLINE_TREE_BYTES
                            && !blob.contains(&b'\r');
                        if can_inline && let Ok(content) = String::from_utf8(blob.clone()) {
                            tree_inline_bytes += size;
                            inlined_blobs.push(oid);
                            EntryPayload::Content { content }
                        } else {
                            self.upload_blob(prefix, oid, blob).await?;
                            known_remote_blobs.insert(oid);
                            EntryPayload::Sha { sha: Some(oid_str) }
                        }
                    }
                    (_, Some(oid)) => EntryPayload::Sha {
                        sha: Some(oid.to_string()),
                    },
                };
                entries.push(Entry {
                    path: spec.path.clone(),
                    mode: spec.mode,
                    object_type: spec.object_type,
                    payload,
                });
            }
            let mut body = json!({"tree": entries});
            if let Some(base) = tree.base {
                body["base_tree"] = json!(base.to_string());
            }
            let object: Object = self
                .post(
                    "Upload tree (POST /repositories/{id}/git/trees)",
                    &format!("{prefix}/trees"),
                    body,
                )
                .await?;
            ensure!(
                object.sha == tree.local.to_string(),
                "GitHub tree does not match its local object ID"
            );
            known_remote_blobs.extend(inlined_blobs);
        }
        Ok(())
    }

    async fn publish(
        &self,
        workdir: &Path,
        git: &LocalIndex,
        owner: &str,
        name: &str,
        mode: PublishMode<'_>,
        message: &str,
    ) -> Result<Oid> {
        match (mode, git.merge_parent) {
            (PublishMode::Merge { .. }, None) => {
                bail!("--merge-pr requires a resolved merge in progress")
            }
            (PublishMode::Existing | PublishMode::Create { .. }, Some(_)) => {
                bail!("A merge is in progress; use --merge-pr to publish it")
            }
            (PublishMode::Merge { .. }, Some(_))
            | (PublishMode::Existing | PublishMode::Create { .. }, None) => {}
        }
        let head_tree = commit_tree(workdir, git.parent)?;
        ensure!(
            git.merge_parent.is_some() || git.tree != head_tree,
            "No staged changes"
        );
        let target = self.target(owner, name, &git.branch, mode).await?;
        let merge_target = if let Some(merge_parent) = git.merge_parent {
            let (base_name, base_tip) = target.validate_merge(git)?;
            ensure!(
                self.is_ancestor(target.database_id, &merge_parent.to_string(), base_tip)
                    .await?,
                "MERGE_HEAD is not an ancestor of the current pull request base"
            );
            Some((base_name.to_owned(), base_tip.to_owned()))
        } else {
            None
        };
        let before = git.parent.to_string();
        let create = match (target.branch.as_ref(), mode) {
            (Some(_), PublishMode::Create { .. }) => {
                bail!("The remote branch already exists; omit --base")
            }
            (None, PublishMode::Create { .. }) => {
                let base_tip = target
                    .base
                    .as_ref()
                    .context("Remote base branch does not exist")?
                    .target
                    .oid
                    .as_str();
                ensure!(
                    self.is_ancestor(target.database_id, &before, base_tip)
                        .await?,
                    "Remote base branch does not contain local HEAD"
                );
                true
            }
            (Some(branch), PublishMode::Existing | PublishMode::Merge { .. })
                if branch.target.oid == before =>
            {
                false
            }
            (Some(_), PublishMode::Existing | PublishMode::Merge { .. }) => {
                bail!("Remote branch does not match local HEAD")
            }
            (None, PublishMode::Existing) => bail!("Use --base to publish a new remote branch"),
            (None, PublishMode::Merge { .. }) => {
                bail!("The pull request head branch no longer exists")
            }
        };
        let prefix = format!("/repositories/{}/git", target.database_id);
        if git.tree != head_tree {
            let mut known_remote_blobs = BTreeSet::new();
            let objects = if let Some(merge_parent) = git.merge_parent {
                let merge_tree = commit_tree(workdir, merge_parent)?;
                let mut from_merge = ObjectWrites::default();
                let merge_diff = from_merge.compare(workdir, Some(merge_tree), git.tree);
                let mut from_head = ObjectWrites::default();
                let head_diff = from_head.compare(workdir, Some(head_tree), git.tree);
                match (merge_diff, head_diff) {
                    (Ok(()), Ok(())) => {
                        // Any blob missing from one parent's diff already exists in that parent on GitHub.
                        let (chosen, other_blobs) =
                            if from_merge.trees.len() <= from_head.trees.len() {
                                (from_merge, from_head.blobs)
                            } else {
                                (from_head, from_merge.blobs)
                            };
                        for oid in &chosen.blobs {
                            if !other_blobs.contains(oid) {
                                known_remote_blobs.insert(*oid);
                            }
                        }
                        chosen
                    }
                    // Preserve whichever parent diff is representable without inferring remote blobs
                    // from an incomplete diff on the other parent.
                    (Ok(()), Err(_)) => from_merge,
                    (Err(_), Ok(())) => from_head,
                    (Err(err), Err(_)) => return Err(err),
                }
            } else {
                let mut objects = ObjectWrites::default();
                objects.compare(workdir, Some(head_tree), git.tree)?;
                objects
            };
            self.write_objects(workdir, &prefix, &objects, &mut known_remote_blobs)
                .await?;
        }
        let parents = git.parents().map(|oid| oid.to_string()).collect::<Vec<_>>();
        let commit = self
            .create_verified_commit(&prefix, git.tree, &parents, message)
            .await?;
        let oid = parse_oid(&commit.sha).context("Invalid created commit ID")?;
        if let (Some(parent), Some((merge_base, initial_base_tip))) =
            (git.merge_parent, merge_target.as_ref())
        {
            let current = self.target(owner, name, &git.branch, mode).await?;
            let (current_base_name, current_base_tip) = current.validate_merge(git)?;
            ensure!(
                current_base_name == merge_base
                    && current.id == target.id
                    && current
                        .branch
                        .as_ref()
                        .is_some_and(|branch| branch.target.oid == before),
                "The pull request target changed during publication"
            );
            if current_base_tip != initial_base_tip {
                ensure!(
                    self.is_ancestor(current.database_id, &parent.to_string(), current_base_tip)
                        .await?,
                    "MERGE_HEAD is not an ancestor of the current pull request base"
                );
            }
        }
        git.ensure_unchanged(workdir)?;
        self.move_branch(&target.id, &git.branch, &before, &commit.sha, create)
            .await
            .with_context(|| format!("Could not confirm publication of {oid}; inspect the remote branch before retrying"))?;
        Ok(oid)
    }
    async fn create_verified_commit(
        &self,
        prefix: &str,
        tree: Oid,
        parents: &[String],
        message: &str,
    ) -> Result<CreatedCommit> {
        let tree = tree.to_string();
        let message = message.replace("\r\n", "\n");
        let commit: CreatedCommit = self
            .post(
                "Create signed commit (POST /repositories/{id}/git/commits)",
                &format!("{prefix}/commits"),
                json!({
                    "message": message, "tree": tree, "parents": parents,
                }),
            )
            .await?;
        ensure!(
            commit.verification.verified && commit.verification.reason == "valid",
            "GitHub did not verify the commit; the branch was not moved"
        );
        // GitHub's commit creation response can omit trailing newlines from the message.
        ensure!(
            commit.tree.sha == tree
                && parents
                    .iter()
                    .eq(commit.parents.iter().map(|parent| &parent.sha))
                && commit.message.trim_end_matches('\n') == message.trim_end_matches('\n'),
            "GitHub commit does not match the requested tree, parents, and message"
        );
        Ok(commit)
    }

    async fn move_branch(
        &self,
        repo_id: &str,
        branch: &str,
        before: &str,
        after: &str,
        create: bool,
    ) -> Result<()> {
        if create {
            #[derive(Deserialize)]
            struct Response {
                #[serde(rename = "createRef")]
                created: Created,
            }
            #[derive(Deserialize)]
            struct Created {
                #[serde(rename = "ref")]
                reference: RefInfo,
            }
            let result: Response = self
                .graphql(
                    "Create branch",
                    "mutation($input:CreateRefInput!){createRef(input:$input){ref{target{oid}}}}",
                    json!({"input":{"repositoryId":repo_id,"name":branch,"oid":after}}),
                )
                .await?;
            ensure!(
                result.created.reference.target.oid == after,
                "GitHub did not confirm the new branch head"
            );
        } else {
            self.update_refs(
                repo_id,
                after,
                &[RefUpdate {
                    name: branch.to_owned(),
                    before_oid: before.to_owned(),
                    after_oid: after.to_owned(),
                    force: false,
                }],
            )
            .await?;
        }
        Ok(())
    }
}

impl Github {
    async fn update_refs(
        &self,
        repo_id: &str,
        mutation_id: &str,
        updates: &[RefUpdate],
    ) -> Result<()> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Response {
            update_refs: Updated,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Updated {
            client_mutation_id: String,
        }
        let result: Response = self
            .graphql(
                "Update refs",
                "mutation($input:UpdateRefsInput!){updateRefs(input:$input){clientMutationId}}",
                json!({"input":{"repositoryId":repo_id,"clientMutationId":mutation_id,"refUpdates":updates}}),
            )
            .await?;
        ensure!(
            result.update_refs.client_mutation_id == mutation_id,
            "GitHub did not confirm the branch update"
        );
        Ok(())
    }
}

#[cfg(test)]
#[path = "verified_commit_tests.rs"]
mod tests;
