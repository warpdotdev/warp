use std::path::{Path, PathBuf};

use anyhow::{Context as _, anyhow};
use serde::{Deserialize, Serialize};
use warpui::{Entity, ModelContext, SingletonEntity};

use super::host::SshHost;
use super::passwords;
use super::ssh_config::{SshConfigHost, default_ssh_config_path, discover_hosts};

const FILE_HEADER: &str = "# Saved SSH hosts for Warp.\n\
# Edit them from the SSH Hosts panel, or here by hand. Passwords are never written to this\n\
# file: saved ones are kept in your system's secure storage.\n\n";

#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
struct SshHostsFile {
    #[serde(default)]
    hosts: Vec<SshHost>,
}

pub enum SshHostsEvent {
    Changed,
}

/// The user's saved SSH hosts, persisted as TOML, plus the hosts found in `~/.ssh/config`.
pub struct SshHostsModel {
    hosts_file: PathBuf,
    ssh_config_file: Option<PathBuf>,
    hosts: Vec<SshHost>,
    config_hosts: Vec<SshConfigHost>,
    /// Set when the hosts file exists but can't be read. Saving is refused while set so a typo
    /// in a hand-edited file never gets overwritten.
    load_error: Option<String>,
}

impl Entity for SshHostsModel {
    type Event = SshHostsEvent;
}

impl SingletonEntity for SshHostsModel {}

impl SshHostsModel {
    /// Creates an empty model. Files are read on [`Self::reload`] so startup does no I/O.
    pub fn new(hosts_file: PathBuf, ssh_config_file: Option<PathBuf>) -> Self {
        Self {
            hosts_file,
            ssh_config_file,
            hosts: Vec::new(),
            config_hosts: Vec::new(),
            load_error: None,
        }
    }

    pub fn new_with_default_paths() -> Self {
        Self::new(
            crate::user_config::ssh_hosts_file_path(),
            default_ssh_config_path(),
        )
    }

    pub fn hosts(&self) -> &[SshHost] {
        &self.hosts
    }

    pub fn config_hosts(&self) -> &[SshConfigHost] {
        &self.config_hosts
    }

    pub fn host(&self, id: &str) -> Option<&SshHost> {
        self.hosts.iter().find(|host| host.id == id)
    }

    pub fn hosts_file(&self) -> &Path {
        &self.hosts_file
    }

    pub fn load_error(&self) -> Option<&str> {
        self.load_error.as_deref()
    }

    /// Re-reads the hosts file and the OpenSSH config, picking up edits made outside Warp.
    pub fn reload(&mut self, ctx: &mut ModelContext<Self>) {
        match read_hosts_file(&self.hosts_file) {
            Ok((hosts, needs_ids_written)) => {
                self.hosts = hosts;
                self.load_error = None;
                if needs_ids_written && let Err(err) = self.save() {
                    log::warn!("Failed to write ids to SSH hosts file: {err:#}");
                }
            }
            Err(err) => {
                log::warn!("Failed to read SSH hosts file: {err:#}");
                self.load_error = Some(format!("{err:#}"));
            }
        }
        self.config_hosts = self
            .ssh_config_file
            .as_deref()
            .map(discover_hosts)
            .unwrap_or_default();
        ctx.emit(SshHostsEvent::Changed);
        ctx.notify();
    }

    /// Adds `host`, or replaces the saved host with the same id, and writes the file.
    pub fn upsert(&mut self, host: SshHost, ctx: &mut ModelContext<Self>) -> anyhow::Result<()> {
        self.ensure_writable()?;
        let previous = self.hosts.clone();
        match self
            .hosts
            .iter_mut()
            .find(|existing| existing.id == host.id)
        {
            Some(existing) => *existing = host,
            None => self.hosts.push(host),
        }
        self.save_or_restore(previous, ctx)
    }

    /// Removes the host and its saved password.
    pub fn delete(&mut self, id: &str, ctx: &mut ModelContext<Self>) -> anyhow::Result<()> {
        self.ensure_writable()?;
        let had_password = self.host(id).is_some_and(|host| host.password_saved);
        let previous = self.hosts.clone();
        self.hosts.retain(|host| host.id != id);
        self.save_or_restore(previous, ctx)?;
        if had_password {
            passwords::forget(id, ctx);
        }
        Ok(())
    }

    fn ensure_writable(&self) -> anyhow::Result<()> {
        match &self.load_error {
            Some(_) => Err(anyhow!(
                "{} has an error. Fix or remove it, then refresh.",
                self.hosts_file.display()
            )),
            None => Ok(()),
        }
    }

    fn save_or_restore(
        &mut self,
        previous: Vec<SshHost>,
        ctx: &mut ModelContext<Self>,
    ) -> anyhow::Result<()> {
        if let Err(err) = self.save() {
            self.hosts = previous;
            return Err(err);
        }
        ctx.emit(SshHostsEvent::Changed);
        ctx.notify();
        Ok(())
    }

    fn save(&self) -> anyhow::Result<()> {
        write_hosts_file(&self.hosts_file, &self.hosts)
    }
}

/// Returns the saved hosts and whether any entry was missing an id (and so got a new one).
fn read_hosts_file(path: &Path) -> anyhow::Result<(Vec<SshHost>, bool)> {
    let contents = match std::fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok((Vec::new(), false)),
        Err(err) => return Err(err).with_context(|| format!("reading {}", path.display())),
    };
    let file: SshHostsFile =
        toml::from_str(&contents).with_context(|| format!("parsing {}", path.display()))?;
    let raw_id_count = toml::from_str::<toml::Value>(&contents)
        .ok()
        .and_then(|value| value.get("hosts")?.as_array().cloned())
        .map(|hosts| hosts.iter().filter(|host| host.get("id").is_some()).count())
        .unwrap_or_default();
    let needs_ids_written = raw_id_count < file.hosts.len();
    Ok((file.hosts, needs_ids_written))
}

/// Writes through a temporary file so a crash mid-write can't leave a truncated file behind.
fn write_hosts_file(path: &Path, hosts: &[SshHost]) -> anyhow::Result<()> {
    let file = SshHostsFile {
        hosts: hosts.to_vec(),
    };
    let body = toml::to_string_pretty(&file).context("serializing SSH hosts")?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    let tmp_path = path.with_extension("toml.tmp");
    std::fs::write(&tmp_path, format!("{FILE_HEADER}{body}"))
        .with_context(|| format!("writing {}", tmp_path.display()))?;
    std::fs::rename(&tmp_path, path).with_context(|| format!("replacing {}", path.display()))
}

#[cfg(test)]
#[path = "store_tests.rs"]
mod tests;
