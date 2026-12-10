use std::fs;
use std::path::{Path, PathBuf};

use globset::Glob;

/// OpenSSH refuses to nest `Include` directives deeper than this.
const MAX_INCLUDE_DEPTH: usize = 16;

/// A connectable host alias declared by a `Host` block in an OpenSSH client config.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SshHost {
    pub alias: String,
    pub hostname: Option<String>,
    pub user: Option<String>,
    pub port: Option<u16>,
}

impl SshHost {
    fn new(alias: String) -> Self {
        Self {
            alias,
            ..Default::default()
        }
    }

    /// A `user@host:port` summary of where the alias points, omitting unset parts.
    pub fn connection_summary(&self) -> Option<String> {
        if self.hostname.is_none() && self.user.is_none() && self.port.is_none() {
            return None;
        }
        let host = self.hostname.as_deref().unwrap_or(&self.alias);
        let mut summary = match &self.user {
            Some(user) => format!("{user}@{host}"),
            None => host.to_string(),
        };
        if let Some(port) = self.port {
            summary.push_str(&format!(":{port}"));
        }
        Some(summary)
    }

    /// The shell command that connects to this host. Connecting by alias lets `ssh` apply every
    /// option in the config, not only the ones parsed here.
    pub fn ssh_command(&self) -> String {
        format!("ssh {}", shell_words::quote(&self.alias))
    }
}

/// Path of the user's OpenSSH client config directory (`~/.ssh`).
pub fn default_ssh_dir() -> Option<PathBuf> {
    dirs::home_dir().map(|home| home.join(".ssh"))
}

/// Reads `<ssh_dir>/config`, following `Include` directives, and returns its host aliases in
/// declaration order. A missing or unreadable config yields no hosts.
pub fn load_hosts(ssh_dir: &Path) -> Vec<SshHost> {
    let Ok(contents) = fs::read_to_string(ssh_dir.join("config")) else {
        return Vec::new();
    };
    parse_config(&contents, &mut |pattern| read_include(pattern, ssh_dir))
}

/// Parses OpenSSH client config text. `read_include` receives each `Include` argument and
/// returns the contents of the files it refers to.
pub fn parse_config(
    contents: &str,
    read_include: &mut dyn FnMut(&str) -> Vec<String>,
) -> Vec<SshHost> {
    let mut hosts = Vec::new();
    parse_into(contents, read_include, 0, &mut hosts);
    hosts
}

fn parse_into(
    contents: &str,
    read_include: &mut dyn FnMut(&str) -> Vec<String>,
    depth: usize,
    hosts: &mut Vec<SshHost>,
) {
    // Indices into `hosts` that the current `Host` block applies to.
    let mut current: Vec<usize> = Vec::new();

    for line in contents.lines() {
        let Some((keyword, args)) = split_directive(line) else {
            continue;
        };
        match keyword.to_ascii_lowercase().as_str() {
            "host" => {
                current.clear();
                for pattern in args.into_iter().filter(|p| is_literal_alias(p)) {
                    let index = match hosts.iter().position(|h| h.alias == pattern) {
                        Some(index) => index,
                        None => {
                            hosts.push(SshHost::new(pattern));
                            hosts.len() - 1
                        }
                    };
                    if !current.contains(&index) {
                        current.push(index);
                    }
                }
            }
            "match" => current.clear(),
            "include" => {
                if depth >= MAX_INCLUDE_DEPTH {
                    continue;
                }
                for pattern in &args {
                    for included in read_include(pattern) {
                        parse_into(&included, read_include, depth + 1, hosts);
                    }
                }
            }
            // OpenSSH uses the first value it obtains for each option, so later values never
            // override earlier ones.
            "hostname" => {
                if let Some(value) = args.first() {
                    for &i in &current {
                        hosts[i].hostname.get_or_insert_with(|| value.clone());
                    }
                }
            }
            "user" => {
                if let Some(value) = args.first() {
                    for &i in &current {
                        hosts[i].user.get_or_insert_with(|| value.clone());
                    }
                }
            }
            "port" => {
                if let Some(port) = args.first().and_then(|p| p.parse().ok()) {
                    for &i in &current {
                        hosts[i].port.get_or_insert(port);
                    }
                }
            }
            _ => {}
        }
    }
}

/// Splits a config line into its keyword and arguments. Keywords may be separated from their
/// arguments by whitespace and/or a single `=`; arguments may be double-quoted.
fn split_directive(line: &str) -> Option<(&str, Vec<String>)> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let keyword_end = line
        .find(|c: char| c.is_whitespace() || c == '=')
        .unwrap_or(line.len());
    let (keyword, rest) = line.split_at(keyword_end);
    let rest = rest.trim_start();
    let rest = rest.strip_prefix('=').unwrap_or(rest);
    Some((keyword, tokenize_args(rest)))
}

fn tokenize_args(input: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut has_token = false;
    for c in input.chars() {
        match c {
            '"' => {
                in_quotes = !in_quotes;
                has_token = true;
            }
            c if c.is_whitespace() && !in_quotes => {
                if has_token {
                    args.push(std::mem::take(&mut current));
                    has_token = false;
                }
            }
            c => {
                current.push(c);
                has_token = true;
            }
        }
    }
    if has_token {
        args.push(current);
    }
    args
}

/// Wildcard and negated patterns match many hosts and can't be connected to directly.
fn is_literal_alias(pattern: &str) -> bool {
    !pattern.is_empty() && !pattern.contains(['*', '?', '!'])
}

/// Resolves an `Include` argument the way OpenSSH does for user configs: `~` is expanded,
/// relative paths are relative to `~/.ssh`, and wildcards in the file name match files in
/// lexical order.
fn read_include(pattern: &str, ssh_dir: &Path) -> Vec<String> {
    let expanded = PathBuf::from(shellexpand::tilde(pattern).into_owned());
    let path = if expanded.is_absolute() {
        expanded
    } else {
        ssh_dir.join(expanded)
    };

    let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
        return Vec::new();
    };
    if !file_name.contains(['*', '?', '[']) {
        return fs::read_to_string(&path).into_iter().collect();
    }

    let (Some(parent), Ok(glob)) = (path.parent(), Glob::new(file_name)) else {
        return Vec::new();
    };
    let matcher = glob.compile_matcher();
    let Ok(entries) = fs::read_dir(parent) else {
        return Vec::new();
    };
    let mut matches: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|candidate| {
            candidate.is_file()
                && candidate
                    .file_name()
                    .is_some_and(|name| matcher.is_match(name))
        })
        .collect();
    matches.sort();
    matches
        .into_iter()
        .filter_map(|path| fs::read_to_string(path).ok())
        .collect()
}

#[cfg(test)]
#[path = "config_tests.rs"]
mod tests;
