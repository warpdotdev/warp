use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Stdio;

use anyhow::{Context as _, Result, bail, ensure};
use command::blocking::Command;
use serde::Serialize;
use url::Url;

use super::is_oid;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub(super) enum Mode {
    #[serde(rename = "100644")]
    Regular,
    #[serde(rename = "100755")]
    Executable,
    #[serde(rename = "120000")]
    Symlink,
    #[serde(rename = "160000")]
    Gitlink,
    #[serde(rename = "040000")]
    Tree,
}

impl Mode {
    pub(super) fn object_type(self) -> &'static str {
        match self {
            Self::Regular | Self::Executable | Self::Symlink => "blob",
            Self::Gitlink => "commit",
            Self::Tree => "tree",
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
pub(super) struct Entry {
    pub mode: Mode,
    pub oid: String,
}

pub(super) struct LocalGit {
    directory: PathBuf,
}

#[derive(Debug, Eq, PartialEq)]
pub(super) struct Snapshot {
    pub branch: String,
    pub parent: String,
    pub tree: String,
}

impl LocalGit {
    pub fn new(directory: PathBuf) -> Self {
        Self { directory }
    }

    fn output(&self, args: &[&str]) -> Result<Vec<u8>> {
        let output = Command::new("git")
            .current_dir(&self.directory)
            .arg("--no-replace-objects")
            .args(args)
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .context("Could not run Git")?;
        ensure!(output.status.success(), "Git {} failed", args[0]);
        Ok(output.stdout)
    }

    fn text(&self, args: &[&str]) -> Result<String> {
        let output = String::from_utf8(self.output(args)?).context("Git output was not UTF-8")?;
        Ok(output.trim_end_matches(['\r', '\n']).to_owned())
    }

    fn oid(&self, args: &[&str]) -> Result<String> {
        let oid = self.text(args)?;
        ensure!(is_oid(&oid), "Git did not return a SHA-1 object ID");
        Ok(oid)
    }

    pub fn origin_repository(&self) -> Result<String> {
        let origin = self.text(&["remote", "get-url", "origin"])?;
        let origin = if let Some(path) = origin.strip_prefix("git@github.com:") {
            format!("ssh://git@github.com/{path}")
        } else {
            origin
        };
        let url = Url::parse(&origin).map_err(|_| anyhow::anyhow!("Invalid origin URL"))?;
        ensure!(
            url.host_str() == Some("github.com")
                && url.password().is_none()
                && url.port().is_none()
                && url.query().is_none()
                && url.fragment().is_none()
                && matches!(
                    (url.scheme(), url.username()),
                    ("https", "") | ("ssh", "git")
                ),
            "Origin must be a GitHub repository with no embedded credentials"
        );
        let path = url.path().strip_prefix('/').unwrap_or_default();
        let parts = path.strip_suffix(".git").unwrap_or(path);
        let (owner, repo) = parts
            .split_once('/')
            .context("Origin must name a GitHub repository")?;
        let valid = |value: &str, punctuation: &[u8]| {
            !value.is_empty()
                && value != "."
                && value != ".."
                && value
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || punctuation.contains(&byte))
        };
        ensure!(
            valid(owner, b"-") && valid(repo, b"-_."),
            "Invalid GitHub repository name"
        );
        Ok(format!("{owner}/{repo}"))
    }

    pub fn snapshot(&self) -> Result<Snapshot> {
        let branch = self
            .text(&["symbolic-ref", "--no-recurse", "HEAD"])
            .context("A checked-out local branch is required")?;
        self.check_branch(&branch)?;
        for marker in [
            "MERGE_HEAD",
            "CHERRY_PICK_HEAD",
            "REVERT_HEAD",
            "rebase-merge",
            "rebase-apply",
            "sequencer",
        ] {
            let path = self.text(&["rev-parse", "--path-format=absolute", "--git-path", marker])?;
            ensure!(
                !PathBuf::from(path).try_exists()?,
                "Finish the in-progress Git operation first"
            );
        }
        Ok(Snapshot {
            parent: self.oid(&["rev-parse", "--verify", &branch])?,
            tree: self.oid(&["write-tree"])?,
            branch,
        })
    }

    pub fn check_branch(&self, branch: &str) -> Result<()> {
        ensure!(branch.starts_with("refs/heads/"), "Expected a branch ref");
        self.output(&["check-ref-format", branch])?;
        Ok(())
    }

    pub fn parent_tree(&self, parent: &str) -> Result<String> {
        self.oid(&["rev-parse", "--verify", &format!("{parent}^{{tree}}")])
    }

    pub fn entries(&self, tree: &str) -> Result<BTreeMap<String, Entry>> {
        let output = self.output(&["ls-tree", "-z", tree])?;
        if output.is_empty() {
            return Ok(BTreeMap::new());
        }
        output
            .strip_suffix(b"\0")
            .context("Truncated Git tree listing")?
            .split(|byte| *byte == 0)
            .map(parse_entry)
            .collect()
    }

    pub fn blob(&self, oid: &str) -> Result<Vec<u8>> {
        let size = self
            .text(&["cat-file", "-s", oid])?
            .parse::<usize>()
            .context("Could not determine staged blob size")?;
        ensure!(
            size <= 40 * 1024 * 1024,
            "Staged blob exceeds GitHub's Git Data API limit"
        );
        let blob = self.output(&["cat-file", "blob", oid])?;
        ensure!(
            blob.len() == size,
            "Git did not return the expected blob content"
        );
        Ok(blob)
    }

    pub fn reconcile(&self, snapshot: &Snapshot, commit: &str) -> Result<()> {
        self.ensure_unchanged(snapshot)?;
        self.output(&[
            "fetch",
            "--no-write-fetch-head",
            "--no-tags",
            "--no-recurse-submodules",
            "--refmap=",
            "origin",
            commit,
        ])?;
        ensure!(
            self.parent_tree(commit)? == snapshot.tree,
            "Fetched commit tree differs from the staged tree"
        );
        self.ensure_unchanged(snapshot)?;
        // The index already equals the new commit tree; resetting would overwrite unstaged edits.
        self.output(&[
            "update-ref",
            "--no-deref",
            &snapshot.branch,
            commit,
            &snapshot.parent,
        ])?;
        Ok(())
    }

    pub fn ensure_unchanged(&self, snapshot: &Snapshot) -> Result<()> {
        ensure!(
            self.snapshot()? == *snapshot,
            "Local branch or index changed during publish"
        );
        Ok(())
    }
}

fn parse_entry(record: &[u8]) -> Result<(String, Entry)> {
    let split = record
        .iter()
        .position(|byte| *byte == b'\t')
        .context("Invalid Git tree entry")?;
    let (header, name) = (&record[..split], &record[split + 1..]);
    let name =
        std::str::from_utf8(name).context("GitHub Git Data does not support non-UTF-8 paths")?;
    let header = std::str::from_utf8(header).context("Invalid Git tree header")?;
    let mut fields = header.split(' ');
    let mode = match fields.next() {
        Some("100644") => Mode::Regular,
        Some("100755") => Mode::Executable,
        Some("120000") => Mode::Symlink,
        Some("160000") => Mode::Gitlink,
        Some("040000") => Mode::Tree,
        _ => bail!("Unsupported Git tree entry mode"),
    };
    let kind = fields.next().context("Missing Git object type")?;
    let oid = fields
        .next()
        .filter(|oid| is_oid(oid))
        .context("Invalid Git tree entry object ID")?;
    ensure!(
        kind == mode.object_type()
            && fields.next().is_none()
            && !name.is_empty()
            && !name.contains('/'),
        "Invalid Git tree entry"
    );
    Ok((
        name.to_owned(),
        Entry {
            mode,
            oid: oid.to_owned(),
        },
    ))
}
