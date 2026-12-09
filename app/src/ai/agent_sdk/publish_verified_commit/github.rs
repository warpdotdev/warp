use std::collections::{BTreeSet, HashSet};
use std::time::Duration;

use anyhow::{Context as _, Result, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use reqwest::header::{AUTHORIZATION, HeaderValue};
use reqwest::{Client, Method, StatusCode};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use url::Url;

use super::is_oid;
use super::local_git::{LocalGit, Mode, Snapshot};

pub(super) struct GitHub {
    client: Client,
    origin: Url,
    repository: String,
    authorization: HeaderValue,
}

#[derive(Deserialize)]
pub(super) struct Repository {
    id: u64,
    node_id: String,
    full_name: String,
}

#[derive(Deserialize)]
struct Object {
    sha: String,
}

#[derive(Serialize)]
struct TreeEntry {
    path: String,
    mode: Mode,
    #[serde(rename = "type")]
    kind: &'static str,
    sha: Option<String>,
}

#[derive(Deserialize)]
struct Commit {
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
struct GitActor {
    user: GitUser,
}

#[derive(Deserialize)]
struct GitUser {
    login: String,
}

#[derive(Deserialize)]
struct Signature {
    #[serde(rename = "isValid")]
    is_valid: bool,
    signer: GitUser,
}

impl GitHub {
    pub fn new(repository: String, token: &str) -> Result<Self> {
        Self::with_origin(repository, token, Url::parse("https://api.github.com/")?)
    }

    pub(super) fn with_origin(repository: String, token: &str, origin: Url) -> Result<Self> {
        let mut authorization = HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| anyhow::anyhow!("Invalid restricted GitHub credential"))?;
        authorization.set_sensitive(true);
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .timeout(Duration::from_secs(60))
            .build()
            .context("Could not initialize GitHub HTTPS client")?;
        Ok(Self {
            client,
            origin,
            repository,
            authorization,
        })
    }

    fn repo_path(&self, resource: &[&str]) -> Url {
        let mut url = self.origin.clone();
        url.path_segments_mut()
            .expect("GitHub API origin is hierarchical")
            .pop_if_empty()
            .push("repos")
            .extend(self.repository.split('/'))
            .extend(resource);
        url
    }

    async fn request<T: DeserializeOwned>(
        &self,
        method: Method,
        url: Url,
        body: Option<Value>,
        missing_ok: bool,
    ) -> Result<Option<T>> {
        let request = self
            .client
            .request(method, url)
            .header(AUTHORIZATION, self.authorization.clone())
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .header("User-Agent", "oz-verified-commit");
        let request = match body {
            Some(body) => request.json(&body),
            None => request,
        };
        let mut response = request
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("GitHub request failed"))?;
        let status = response.status();
        if missing_ok && status == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        ensure!(status.is_success(), "GitHub returned HTTP {status}");
        let mut data = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| anyhow::anyhow!("Could not read GitHub response"))?
        {
            ensure!(
                data.len() + chunk.len() <= 16 * 1024 * 1024,
                "GitHub response exceeded size limit"
            );
            data.extend_from_slice(&chunk);
        }
        let result = serde_json::from_slice(&data)
            .map_err(|_| anyhow::anyhow!("Invalid GitHub response"))?;
        Ok(Some(result))
    }

    async fn post<T: DeserializeOwned>(&self, url: Url, body: Value) -> Result<T> {
        self.request(Method::POST, url, Some(body), false)
            .await?
            .context("Missing GitHub response")
    }

    async fn graphql<T: DeserializeOwned>(&self, query: &str, variables: Value) -> Result<T> {
        #[derive(Deserialize)]
        struct Envelope<T> {
            data: Option<T>,
            #[serde(default)]
            errors: Vec<Value>,
        }
        let response: Envelope<T> = self
            .post(
                self.origin.join("graphql")?,
                json!({
                    "query": query, "variables": variables,
                }),
            )
            .await?;
        ensure!(
            response.errors.is_empty(),
            "GitHub rejected the GraphQL operation"
        );
        response.data.context("Missing GitHub GraphQL data")
    }

    pub async fn check_repository(&self, repository_id: u64) -> Result<Repository> {
        let repo: Repository = self
            .request(Method::GET, self.repo_path(&[]), None, false)
            .await?
            .context("Missing GitHub repository")?;
        ensure!(
            repo.id == repository_id
                && !repo.node_id.is_empty()
                && repo.full_name.eq_ignore_ascii_case(&self.repository),
            "GitHub repository differs from the restricted credential scope"
        );
        Ok(repo)
    }

    pub fn check_local_origin(&self, local: &LocalGit) -> Result<()> {
        ensure!(
            local
                .origin_repository()?
                .eq_ignore_ascii_case(&self.repository),
            "GitHub origin changed during publish"
        );
        Ok(())
    }

    pub async fn branch_tip(&self, branch_ref: &str) -> Result<Option<String>> {
        #[derive(Deserialize)]
        struct Reference {
            #[serde(rename = "ref")]
            name: String,
            object: Object,
        }
        let branch = branch_ref
            .strip_prefix("refs/heads/")
            .context("Expected GitHub branch ref")?;
        let mut path = vec!["git", "ref", "heads"];
        path.extend(branch.split('/'));
        self.request::<Reference>(Method::GET, self.repo_path(&path), None, true)
            .await?
            .map(|reference| {
                ensure!(
                    reference.name == branch_ref && is_oid(&reference.object.sha),
                    "Unexpected GitHub ref response"
                );
                Ok(reference.object.sha)
            })
            .transpose()
    }

    pub async fn upload_tree(&self, local: &LocalGit, base: String, tree: &str) -> Result<()> {
        struct Upload {
            base: Option<String>,
            oid: String,
            entries: Vec<TreeEntry>,
        }
        let mut pending = vec![(Some(base), tree.to_owned())];
        let mut uploads = Vec::new();
        let mut blobs = BTreeSet::new();
        while let Some((base, oid)) = pending.pop() {
            let old = base
                .as_deref()
                .map(|sha| local.entries(sha))
                .transpose()?
                .unwrap_or_default();
            let new = local.entries(&oid)?;
            let mut entries = Vec::new();
            for (path, entry) in &new {
                let previous = old.get(path);
                if previous == Some(entry) {
                    continue;
                }
                match entry.mode {
                    Mode::Tree => pending.push((
                        previous
                            .filter(|prev| prev.mode == Mode::Tree)
                            .map(|prev| prev.oid.clone()),
                        entry.oid.clone(),
                    )),
                    Mode::Gitlink => (),
                    Mode::Regular | Mode::Executable | Mode::Symlink => {
                        blobs.insert(entry.oid.clone());
                    }
                }
                entries.push(TreeEntry {
                    path: path.clone(),
                    mode: entry.mode,
                    kind: entry.mode.object_type(),
                    sha: Some(entry.oid.clone()),
                });
            }
            for (path, entry) in old {
                if !new.contains_key(&path) {
                    entries.push(TreeEntry {
                        path,
                        mode: entry.mode,
                        kind: entry.mode.object_type(),
                        sha: None,
                    });
                }
            }
            uploads.push(Upload { base, oid, entries });
        }
        for oid in blobs {
            let content = STANDARD.encode(local.blob(&oid)?);
            let blob: Object = self
                .post(
                    self.repo_path(&["git", "blobs"]),
                    json!({
                        "content": content, "encoding": "base64",
                    }),
                )
                .await
                .context("Could not upload staged blob")?;
            ensure!(
                blob.sha == oid,
                "GitHub blob object ID differs from the staged blob"
            );
        }
        let mut uploaded = HashSet::new();
        for Upload { base, oid, entries } in uploads.into_iter().rev() {
            if !uploaded.insert(oid.clone()) {
                continue;
            }
            let mut body = json!({"tree": entries});
            if let Some(base) = base {
                body["base_tree"] = json!(base);
            }
            let tree: Object = self
                .post(self.repo_path(&["git", "trees"]), body)
                .await
                .context("Could not create staged tree")?;
            ensure!(
                tree.sha == oid,
                "GitHub tree object ID differs from the staged tree"
            );
        }
        Ok(())
    }

    pub async fn create_verified_commit(
        &self,
        repo: &Repository,
        snapshot: &Snapshot,
        message: &str,
        bot: &str,
    ) -> Result<String> {
        let created: Object = self
            .post(
                self.repo_path(&["git", "commits"]),
                json!({
                    "tree": snapshot.tree, "parents": [&snapshot.parent], "message": message,
                }),
            )
            .await
            .context("Could not create commit object")?;
        ensure!(
            is_oid(&created.sha),
            "GitHub returned an invalid commit object ID"
        );
        let commit: Commit = self
            .request(
                Method::GET,
                self.repo_path(&["git", "commits", &created.sha]),
                None,
                false,
            )
            .await?
            .context("Missing GitHub commit readback")?;
        ensure!(
            commit.sha == created.sha
                && commit.tree.sha == snapshot.tree
                && commit.parents.len() == 1
                && commit.parents[0].sha == snapshot.parent
                && commit.message == message,
            "GitHub commit readback differs from the publish request"
        );
        ensure!(
            commit.verification.verified && commit.verification.reason == "valid",
            "GitHub did not produce a Verified commit; no branch was updated"
        );
        #[derive(Deserialize)]
        struct Data {
            node: Node,
        }
        #[derive(Deserialize)]
        struct Node {
            object: SignedCommit,
        }
        #[derive(Deserialize)]
        struct SignedCommit {
            oid: String,
            author: GitActor,
            signature: Signature,
        }
        let data: Data = self.graphql(
            "query CommitProof($repo: ID!, $sha: String!) {
                node(id: $repo) { ... on Repository { object(expression: $sha) {
                    ... on Commit { oid author { user { login } } signature { isValid signer { login } } }
                } } }
            }",
            json!({"repo": repo.node_id, "sha": commit.sha}),
        ).await.context("Could not verify GitHub App author and signature")?;
        let verified = data.node.object;
        ensure!(
            verified.oid == commit.sha
                && verified.author.user.login.eq_ignore_ascii_case(bot)
                && verified.signature.is_valid
                && verified.signature.signer.login == "web-flow",
            "GitHub did not confirm the expected App author and web-flow signature"
        );
        Ok(commit.sha)
    }

    pub async fn publish_ref(
        &self,
        repo: &Repository,
        branch_ref: &str,
        parent: &str,
        commit: &str,
        new_branch: bool,
    ) -> Result<()> {
        let update: Result<Value> = if new_branch {
            // Create-only, with no intermediate branch at an unverified base.
            self.post(
                self.repo_path(&["git", "refs"]),
                json!({"ref": branch_ref, "sha": commit}),
            )
            .await
        } else {
            self.graphql(
                "mutation PublishVerified($input: UpdateRefsInput!) {
                    updateRefs(input: $input) { clientMutationId }
                }",
                json!({"input": {"repositoryId": repo.node_id, "refUpdates": [{
                    "name": branch_ref, "beforeOid": parent, "afterOid": commit, "force": false,
                }]}}),
            )
            .await
            .and_then(|value: Value| {
                ensure!(
                    value["updateRefs"].is_object(),
                    "GitHub did not acknowledge the ref update"
                );
                Ok(value)
            })
        };
        if matches!(self.branch_tip(branch_ref).await, Ok(Some(ref tip)) if tip == commit) {
            return Ok(());
        }
        update.with_context(|| {
            format!("Ref update for {commit} was not confirmed; check the remote before retrying")
        })?;
        anyhow::bail!(
            "GitHub acknowledged {commit} but it is not the confirmed head; local branch unchanged"
        )
    }
}
