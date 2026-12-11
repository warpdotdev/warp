use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use base64::Engine as _;
use command::blocking::Command;
use git2::Oid;
use reqwest::{Client, Method, Url};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::driver::git_credentials::restricted::existing_publish_token;

const API_ORIGIN: &str = "https://api.github.com";
const HEADS: &str = "refs/heads/";

pub(crate) fn run(message_file: &Path, base: Option<&str>) -> Result<()> {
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
    let api = Github::new(API_ORIGIN.parse()?, &token)?;
    let oid = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(api.publish(&workdir, &git, &owner, &name, base.as_deref(), &message))?;
    git.reconcile(&workdir, oid)
        .with_context(|| format!("GitHub accepted {oid}, but local reconciliation failed; inspect the branch before retrying"))?;
    println!("{oid}");
    Ok(())
}

fn git_output(workdir: &Path, args: &[&str]) -> Result<String> {
    Ok(String::from_utf8(git_bytes(workdir, args)?)?)
}

fn git_bytes(workdir: &Path, args: &[&str]) -> Result<Vec<u8>> {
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
    let output = command.output()?;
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
    tree: Oid,
}

impl LocalIndex {
    fn capture(workdir: &Path) -> Result<Self> {
        let git_dir = git_path(workdir, "--absolute-git-dir")?;
        for marker in [
            "MERGE_HEAD",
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
            tree,
        })
    }

    fn ensure_unchanged(&self, workdir: &Path) -> Result<()> {
        let current = Self::capture(workdir)?;
        ensure!(
            current == *self,
            "Local branch or staged tree changed during publication"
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
        let parent = format!("parent {}", self.parent);
        ensure!(
            headers.next() == Some(tree.as_bytes())
                && headers.next() == Some(parent.as_bytes())
                && headers
                    .next()
                    .is_some_and(|header| !header.starts_with(b"parent ")),
            "Fetched commit does not match the staged tree and parent"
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
        Ok(())
    }
}

#[derive(Serialize)]
struct Entry {
    path: String,
    mode: &'static str,
    #[serde(rename = "type")]
    object_type: &'static str,
    sha: Option<String>,
}

struct TreeWrite {
    local: Oid,
    base: Option<Oid>,
    entries: Vec<Entry>,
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

fn tree_entry(name: &[u8], entry: TreeChild<'_>, present: bool) -> Result<Entry> {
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
    Ok(Entry {
        path,
        mode,
        object_type,
        sha: present.then(|| entry.oid.to_string()),
    })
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
}

#[derive(Deserialize)]
struct Verification {
    verified: bool,
    reason: String,
}

#[derive(Deserialize)]
struct RefInfo {
    target: RefTarget,
}

#[derive(Deserialize)]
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

    async fn post<T: DeserializeOwned>(&self, path: &str, body: Value) -> Result<T> {
        let response = self
            .client
            .request(Method::POST, self.api.join(path)?)
            .header(reqwest::header::ACCEPT, "application/vnd.github+json")
            .json(&body)
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("GitHub request failed"))?;
        ensure!(
            response.status().is_success(),
            "GitHub returned HTTP {}",
            response.status()
        );
        response
            .json()
            .await
            .map_err(|_| anyhow::anyhow!("Invalid GitHub response"))
    }

    async fn graphql<T: DeserializeOwned>(&self, query: &str, variables: Value) -> Result<T> {
        #[derive(Deserialize)]
        struct Response<T> {
            data: Option<T>,
            #[serde(default)]
            errors: Vec<serde::de::IgnoredAny>,
        }
        let response: Response<T> = self
            .post(
                "/graphql",
                json!({ "query": query, "variables": variables }),
            )
            .await?;
        ensure!(
            response.errors.is_empty(),
            "GitHub rejected the GraphQL operation"
        );
        response.data.context("GitHub did not return GraphQL data")
    }

    async fn target(
        &self,
        owner: &str,
        name: &str,
        branch: &str,
        base: Option<&str>,
    ) -> Result<RemoteRepository> {
        #[derive(Deserialize)]
        struct Response {
            repository: Option<RemoteRepository>,
        }
        let response: Response = self.graphql(
            "query($owner:String!,$name:String!,$branch:String!,$base:String!){repository(owner:$owner,name:$name){id databaseId nameWithOwner branch:ref(qualifiedName:$branch){target{oid}} base:ref(qualifiedName:$base){target{oid}}}}",
            json!({"owner":owner,"name":name,"branch":branch,"base":base.unwrap_or(branch)}),
        ).await?;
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

    async fn write_objects(
        &self,
        workdir: &Path,
        prefix: &str,
        objects: ObjectWrites,
    ) -> Result<()> {
        for oid in objects.blobs {
            let oid = oid.to_string();
            let size = git_output(workdir, &["cat-file", "-s", &oid])?
                .trim_end()
                .parse::<u64>()?;
            ensure!(
                size <= 100 * 1024 * 1024,
                "Staged blob exceeds GitHub's 100 MiB limit"
            );
            let blob = git_bytes(workdir, &["cat-file", "blob", &oid])?;
            let object: Object = self
                .post(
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
        }
        for tree in objects.trees {
            let mut body = json!({"tree":tree.entries});
            if let Some(base) = tree.base {
                body["base_tree"] = json!(base.to_string());
            }
            let object: Object = self.post(&format!("{prefix}/trees"), body).await?;
            ensure!(
                object.sha == tree.local.to_string(),
                "GitHub tree does not match its local object ID"
            );
        }
        Ok(())
    }

    async fn publish(
        &self,
        workdir: &Path,
        git: &LocalIndex,
        owner: &str,
        name: &str,
        base: Option<&str>,
        message: &str,
    ) -> Result<Oid> {
        let revision = format!("{}^{{tree}}", git.parent);
        let old_tree =
            parse_oid(git_output(workdir, &["rev-parse", "--verify", &revision])?.trim_end())?;
        ensure!(git.tree != old_tree, "No staged changes");
        let mut objects = ObjectWrites::default();
        objects.compare(workdir, Some(old_tree), git.tree)?;
        let target = self.target(owner, name, &git.branch, base).await?;
        let before = git.parent.to_string();
        let create = match (target.branch.as_ref(), base) {
            (Some(branch), None) if branch.target.oid == before => false,
            (Some(_), None) => bail!("Remote branch does not match local HEAD"),
            (Some(_), Some(_)) => bail!("The remote branch already exists; omit --base"),
            (None, Some(_)) if target.base.is_some_and(|base| base.target.oid == before) => true,
            (None, Some(_)) => bail!("Remote base branch does not match local HEAD"),
            (None, None) => bail!("Use --base to publish a new remote branch"),
        };
        let prefix = format!("/repositories/{}/git", target.database_id);
        self.write_objects(workdir, &prefix, objects).await?;
        let tree = git.tree.to_string();
        let message = message.replace("\r\n", "\n");
        let commit: CreatedCommit = self
            .post(
                &format!("{prefix}/commits"),
                json!({
                    "message": message, "tree": tree, "parents": [&before],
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
                && commit.parents.len() == 1
                && commit.parents[0].sha == before
                && commit.message.trim_end_matches('\n') == message.trim_end_matches('\n'),
            "GitHub commit does not match the requested tree, parent, and message"
        );
        let oid = parse_oid(&commit.sha).context("Invalid created commit ID")?;
        git.ensure_unchanged(workdir)?;
        self.move_branch(&target.id, &git.branch, &before, &commit.sha, create)
            .await
            .with_context(|| format!("Could not confirm publication of {oid}; inspect the remote branch before retrying"))?;
        Ok(oid)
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
                    "mutation($input:CreateRefInput!){createRef(input:$input){ref{target{oid}}}}",
                    json!({"input":{"repositoryId":repo_id,"name":branch,"oid":after}}),
                )
                .await?;
            ensure!(
                result.created.reference.target.oid == after,
                "GitHub did not confirm the new branch head"
            );
        } else {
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
                    "mutation($input:UpdateRefsInput!){updateRefs(input:$input){clientMutationId}}",
                    json!({"input":{"repositoryId":repo_id,"clientMutationId":after,"refUpdates":[
                        {"name":branch,"beforeOid":before,"afterOid":after,"force":false}
                    ]}}),
                )
                .await?;
            ensure!(
                result.update_refs.client_mutation_id == after,
                "GitHub did not confirm the branch update"
            );
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "verified_commit_tests.rs"]
mod tests;
