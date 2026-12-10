use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use base64::Engine as _;
use command::blocking::Command;
use git2::{IndexEntryExtendedFlag, Oid, Repository, RepositoryState, Tree, TreeEntry};
use reqwest::{Client, Method, Url};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::driver::git_credentials::restricted::existing_publish_credential;

const API_ORIGIN: &str = "https://api.github.com";
const HEADS: &str = "refs/heads/";
const INSTALLATION_REPOS_PAGE_SIZE: usize = 100;
const INSTALLATION_REPOS_MAX_PAGES: usize = 100;

pub(crate) fn run(message_file: &Path, base: Option<&str>) -> Result<()> {
    let credential = existing_publish_credential()?;
    let repo = Repository::discover(".")?;
    let git = LocalIndex::capture(&repo)?;
    let workdir = repo.workdir().context("A working tree is required")?;
    let (owner, name) = verified_origin(workdir)?;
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
    let api = Github::new(
        API_ORIGIN.parse()?,
        &credential.token,
        CommitAuthor {
            name: credential.author_name,
            email: credential.author_email,
        },
    )?;
    let oid = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(api.publish(&repo, &git, &owner, &name, base.as_deref(), &message))?;
    git.reconcile(&repo, workdir, oid)
        .with_context(|| format!("GitHub accepted {oid}, but local reconciliation failed; inspect the branch before retrying"))?;
    println!("{oid}");
    Ok(())
}

#[derive(Deserialize, PartialEq)]
struct CommitAuthor {
    name: String,
    email: String,
}

fn git_output(workdir: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .current_dir(workdir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()?;
    ensure!(output.status.success(), "Git {} failed", args[0]);
    Ok(String::from_utf8(output.stdout)?)
}

fn verified_origin(workdir: &Path) -> Result<(String, String)> {
    let fetch = git_output(workdir, &["remote", "get-url", "origin"])?;
    let push = git_output(workdir, &["remote", "get-url", "--push", "--all", "origin"])?;
    let parse = |url: &str| {
        let path = url
            .trim_end_matches('\n')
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

struct LocalIndex {
    branch: String,
    parent: Oid,
    tree: Oid,
}

impl LocalIndex {
    fn capture(repo: &Repository) -> Result<Self> {
        ensure!(
            repo.state() == RepositoryState::Clean,
            "Git operation in progress"
        );
        let head = repo
            .head()
            .context("A local branch with a commit is required")?;
        let branch = head
            .name()
            .filter(|name| name.starts_with(HEADS))
            .context("A named local branch is required")?
            .to_owned();
        let parent = head.peel_to_commit()?.id();
        let mut index = repo.index()?;
        index.read(true)?;
        ensure!(
            !index.has_conflicts(),
            "The Git index has unresolved conflicts"
        );
        ensure!(
            !index
                .iter()
                .any(
                    |entry| IndexEntryExtendedFlag::from_bits_truncate(entry.flags_extended)
                        .is_intent_to_add()
                ),
            "Stage or remove intent-to-add entries before publishing"
        );
        let tree = index.write_tree()?;
        Ok(Self {
            branch,
            parent,
            tree,
        })
    }

    fn ensure_unchanged(&self, repo: &Repository) -> Result<()> {
        let current = Self::capture(repo)?;
        ensure!(
            current.branch == self.branch
                && current.parent == self.parent
                && current.tree == self.tree,
            "Local branch or staged tree changed during publication"
        );
        Ok(())
    }

    fn reconcile(&self, repo: &Repository, workdir: &Path, oid: Oid) -> Result<()> {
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
        let commit = repo.find_commit(oid)?;
        ensure!(
            commit.tree_id() == self.tree
                && commit.parent_count() == 1
                && commit.parent_id(0)? == self.parent,
            "Fetched commit does not match the staged tree and parent"
        );
        self.ensure_unchanged(repo)?;
        repo.reference_matching(
            &self.branch,
            oid,
            true,
            self.parent,
            "publish verified commit",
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

#[derive(Default)]
struct ObjectWrites {
    blobs: BTreeSet<Oid>,
    trees: Vec<TreeWrite>,
}

impl ObjectWrites {
    fn compare(&mut self, repo: &Repository, old: Option<&Tree<'_>>, new: &Tree<'_>) -> Result<()> {
        let prior: BTreeMap<_, _> = old
            .iter()
            .flat_map(|tree| tree.iter())
            .map(|entry| (entry.name_bytes().to_vec(), entry))
            .collect();
        let mut entries = Vec::new();
        for entry in new {
            let before = prior.get(entry.name_bytes());
            if before.is_some_and(|before| {
                before.id() == entry.id() && before.filemode_raw() == entry.filemode_raw()
            }) {
                continue;
            }
            let update = tree_entry(&entry, Some(entry.id()))?;
            match update.object_type {
                "tree" => {
                    let old = before
                        .filter(|before| before.filemode_raw() == 0o040000)
                        .map(|entry| repo.find_tree(entry.id()))
                        .transpose()?;
                    self.compare(repo, old.as_ref(), &repo.find_tree(entry.id())?)?;
                }
                "blob" => {
                    self.blobs.insert(entry.id());
                }
                _ => {}
            }
            entries.push(update);
        }
        for (name, entry) in prior {
            if new.get_name_bytes(&name).is_none() {
                entries.push(tree_entry(&entry, None)?);
            }
        }
        self.trees.push(TreeWrite {
            local: new.id(),
            base: old.map(Tree::id),
            entries,
        });
        Ok(())
    }
}

fn tree_entry(entry: &TreeEntry<'_>, oid: Option<Oid>) -> Result<Entry> {
    let (mode, object_type) = match entry.filemode_raw() {
        0o100644 => ("100644", "blob"),
        0o100755 => ("100755", "blob"),
        0o120000 => ("120000", "blob"),
        0o160000 => ("160000", "commit"),
        0o040000 => ("040000", "tree"),
        _ => bail!("Unsupported Git tree entry mode"),
    };
    let path = entry
        .name()
        .context("Non-UTF-8 Git paths cannot be published")?
        .to_owned();
    Ok(Entry {
        path,
        mode,
        object_type,
        sha: oid.map(|oid| oid.to_string()),
    })
}

struct Github {
    api: Url,
    client: Client,
    expected_author: CommitAuthor,
}

#[derive(Deserialize)]
struct Object {
    sha: String,
}

#[derive(Deserialize)]
struct CreatedCommit {
    sha: String,
    author: CommitAuthor,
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
    fn new(api: Url, token: &str, expected_author: CommitAuthor) -> Result<Self> {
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
        Ok(Self {
            api,
            client,
            expected_author,
        })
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

    async fn require_installation_repository(&self, database_id: u64) -> Result<()> {
        #[derive(Deserialize)]
        struct Page {
            repositories: Vec<RepositoryId>,
        }
        #[derive(Deserialize)]
        struct RepositoryId {
            id: u64,
        }
        tokio::time::timeout(Duration::from_secs(30), async {
            let mut url = self.api.join("/installation/repositories")?;
            for page in 1..=INSTALLATION_REPOS_MAX_PAGES {
                url.set_query(Some(&format!(
                    "per_page={INSTALLATION_REPOS_PAGE_SIZE}&page={page}"
                )));
                let response = self
                    .client
                    .get(url.clone())
                    .header(reqwest::header::ACCEPT, "application/vnd.github+json")
                    .send()
                    .await
                    .map_err(|_| anyhow::anyhow!("GitHub installation repository lookup failed"))?;
                ensure!(
                    response.status().is_success(),
                    "GitHub installation repository lookup returned HTTP {}",
                    response.status()
                );
                let page: Page = response
                    .json()
                    .await
                    .map_err(|_| anyhow::anyhow!("Invalid GitHub installation repository list"))?;
                if page.repositories.iter().any(|repo| repo.id == database_id) {
                    return Ok(());
                }
                if page.repositories.len() < INSTALLATION_REPOS_PAGE_SIZE {
                    break;
                }
            }
            bail!("GitHub destination was not found within the current installation token's repository access")
        })
        .await
        .context("GitHub installation repository lookup timed out")?
    }

    async fn write_objects(
        &self,
        repo: &Repository,
        prefix: &str,
        objects: ObjectWrites,
    ) -> Result<()> {
        for oid in objects.blobs {
            let blob = repo.find_blob(oid)?;
            ensure!(
                blob.size() <= 100 * 1024 * 1024,
                "Staged blob exceeds GitHub's 100 MiB limit"
            );
            let object: Object = self
                .post(
                    &format!("{prefix}/blobs"),
                    json!({
                        "content": base64::engine::general_purpose::STANDARD.encode(blob.content()),
                        "encoding": "base64",
                    }),
                )
                .await?;
            ensure!(
                object.sha == oid.to_string(),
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
        repo: &Repository,
        git: &LocalIndex,
        owner: &str,
        name: &str,
        base: Option<&str>,
        message: &str,
    ) -> Result<Oid> {
        let old_tree = repo.find_commit(git.parent)?.tree()?;
        ensure!(git.tree != old_tree.id(), "No staged changes");
        let mut objects = ObjectWrites::default();
        objects.compare(repo, Some(&old_tree), &repo.find_tree(git.tree)?)?;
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
        self.require_installation_repository(target.database_id)
            .await?;
        let prefix = format!("/repositories/{}/git", target.database_id);
        self.write_objects(repo, &prefix, objects).await?;
        let tree = git.tree.to_string();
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
        ensure!(
            commit.author == self.expected_author,
            "GitHub commit author does not match the installation identity; the branch was not moved"
        );
        // GitHub's commit creation response can omit trailing newlines from the message.
        ensure!(
            commit.tree.sha == tree
                && commit.parents.len() == 1
                && commit.parents[0].sha == before
                && commit.message.trim_end_matches('\n') == message.trim_end_matches('\n'),
            "GitHub commit does not match the requested tree, parent, and message"
        );
        let oid = Oid::from_str(&commit.sha).context("Invalid created commit ID")?;
        ensure!(
            !oid.is_zero() && oid.to_string() == commit.sha,
            "Invalid created commit ID"
        );
        git.ensure_unchanged(repo)?;
        let mutation = self
            .move_branch(&target.id, &git.branch, &before, &commit.sha, create)
            .await;
        let observed = self
            .branch_head(&target.id, &git.branch)
            .await
            .with_context(|| {
                format!("Could not read the remote branch after attempting to publish {oid}; inspect it before retrying")
            })?;
        if observed == Some(oid) {
            return Ok(oid);
        }
        let state = observed.map_or_else(|| "absent".to_owned(), |head| head.to_string());
        let detail =
            format!("Remote branch is at {state}, not candidate {oid}; inspect it before retrying");
        match mutation {
            Ok(()) => bail!("{detail}"),
            Err(error) => Err(error.context(detail)),
        }
    }

    async fn branch_head(&self, repo_id: &str, branch: &str) -> Result<Option<Oid>> {
        #[derive(Deserialize)]
        struct Response {
            node: Option<Node>,
        }
        #[derive(Deserialize)]
        struct Node {
            #[serde(rename = "ref")]
            reference: Option<RefInfo>,
        }
        let response: Response = self
            .graphql(
                "query($id:ID!,$branch:String!){node(id:$id){... on Repository{ref(qualifiedName:$branch){target{oid}}}}}",
                json!({"id":repo_id,"branch":branch}),
            )
            .await?;
        response
            .node
            .context("GitHub repository unavailable")?
            .reference
            .map(|reference| {
                let value = reference.target.oid;
                let oid = Oid::from_str(&value).context("Invalid remote branch head")?;
                ensure!(
                    !oid.is_zero() && oid.to_string() == value,
                    "Invalid remote branch head"
                );
                Ok(oid)
            })
            .transpose()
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
