use std::collections::HashSet;
use std::path::{Path, PathBuf};

use globset::Glob;

use super::host::{SshHost, new_host_id, quote_arg};

/// Guards against runaway `Include` chains; OpenSSH uses the same limit.
const MAX_INCLUDE_DEPTH: usize = 16;

/// A concrete `Host` alias found in the user's OpenSSH client config.
///
/// Connecting runs `ssh <alias>`, so `ssh` itself applies every option from the config.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SshConfigHost {
    pub alias: String,
    pub hostname: Option<String>,
    pub user: Option<String>,
    pub port: Option<u16>,
    pub identity_file: Option<String>,
    pub proxy_jump: Option<String>,
}

impl SshConfigHost {
    pub fn ssh_command(&self) -> String {
        format!("ssh {}", quote_arg(&self.alias))
    }

    /// `user@hostname:port` for whatever the config sets, or `None` if it sets nothing useful.
    pub fn summary(&self) -> Option<String> {
        if self.hostname.is_none() && self.user.is_none() && self.port.is_none() {
            return None;
        }
        let mut summary = String::new();
        if let Some(user) = &self.user {
            summary.push_str(user);
            summary.push('@');
        }
        summary.push_str(self.hostname.as_deref().unwrap_or(&self.alias));
        if let Some(port) = self.port {
            summary.push_str(&format!(":{port}"));
        }
        Some(summary)
    }

    pub fn matches_query(&self, lowercase_query: &str) -> bool {
        [
            Some(self.alias.as_str()),
            self.hostname.as_deref(),
            self.user.as_deref(),
        ]
        .into_iter()
        .flatten()
        .any(|field| field.to_lowercase().contains(lowercase_query))
    }

    /// A saved host prefilled from this entry.
    pub fn to_saved_host(&self) -> SshHost {
        SshHost {
            id: new_host_id(),
            label: self.alias.clone(),
            hostname: self.hostname.clone().unwrap_or_else(|| self.alias.clone()),
            user: self.user.clone(),
            port: self.port,
            identity_file: self.identity_file.clone(),
            proxy_jump: self.proxy_jump.clone(),
            group: None,
            extra_args: None,
            password_saved: false,
            icon: None,
            icon_image: None,
        }
    }
}

pub fn default_ssh_config_path() -> Option<PathBuf> {
    dirs::home_dir().map(|home| home.join(".ssh").join("config"))
}

/// Reads `config_path` and the files it includes. A missing or unreadable file yields no hosts.
pub fn discover_hosts(config_path: &Path) -> Vec<SshConfigHost> {
    let include_base = config_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default();
    let mut parser = Parser {
        include_base,
        visited: HashSet::new(),
        hosts: Vec::new(),
    };
    parser.parse_file(config_path, 0);
    parser.hosts
}

/// Parses config text without following `Include` directives.
#[cfg(test)]
fn parse_hosts(contents: &str) -> Vec<SshConfigHost> {
    let mut parser = Parser {
        include_base: PathBuf::new(),
        visited: HashSet::new(),
        hosts: Vec::new(),
    };
    parser.parse_contents(contents, None);
    parser.hosts
}

struct Parser {
    /// Relative `Include` paths resolve against this directory (`~/.ssh` for the user config).
    include_base: PathBuf,
    visited: HashSet<PathBuf>,
    hosts: Vec<SshConfigHost>,
}

impl Parser {
    fn parse_file(&mut self, path: &Path, depth: usize) {
        if depth > MAX_INCLUDE_DEPTH {
            return;
        }
        let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        if !self.visited.insert(canonical) {
            return;
        }
        let Ok(contents) = std::fs::read_to_string(path) else {
            return;
        };
        self.parse_contents(&contents, Some(depth));
    }

    /// `depth` is `None` when includes should be ignored.
    fn parse_contents(&mut self, contents: &str, depth: Option<usize>) {
        // Indices into `self.hosts` that the current `Host` block applies to.
        let mut current_block: Vec<usize> = Vec::new();

        for line in contents.lines() {
            let Some((keyword, args)) = split_directive(line) else {
                continue;
            };
            match keyword.to_ascii_lowercase().as_str() {
                "host" => {
                    current_block = args
                        .iter()
                        .filter(|pattern| is_concrete_alias(pattern))
                        .map(|alias| self.add_alias(alias))
                        .collect();
                }
                "match" => current_block.clear(),
                "include" => {
                    if let Some(depth) = depth {
                        for pattern in &args {
                            for path in self.expand_include(pattern) {
                                self.parse_file(&path, depth + 1);
                            }
                        }
                    }
                }
                "hostname" => self.set_first(&current_block, &args, |host| &mut host.hostname),
                "user" => self.set_first(&current_block, &args, |host| &mut host.user),
                "identityfile" => {
                    self.set_first(&current_block, &args, |host| &mut host.identity_file)
                }
                "proxyjump" => self.set_first(&current_block, &args, |host| &mut host.proxy_jump),
                "port" => {
                    if let Some(port) = args.first().and_then(|port| port.parse::<u16>().ok()) {
                        for &index in &current_block {
                            let existing = &mut self.hosts[index].port;
                            if existing.is_none() {
                                *existing = Some(port);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// Returns the index of `alias`, registering it on first sight.
    fn add_alias(&mut self, alias: &str) -> usize {
        if let Some(index) = self.hosts.iter().position(|host| host.alias == alias) {
            return index;
        }
        self.hosts.push(SshConfigHost {
            alias: alias.to_string(),
            ..Default::default()
        });
        self.hosts.len() - 1
    }

    /// OpenSSH keeps the first value it reads for each option, so later values never override.
    fn set_first(
        &mut self,
        block: &[usize],
        args: &[String],
        field: impl Fn(&mut SshConfigHost) -> &mut Option<String>,
    ) {
        let Some(value) = args.first() else {
            return;
        };
        for &index in block {
            let existing = field(&mut self.hosts[index]);
            if existing.is_none() {
                *existing = Some(value.clone());
            }
        }
    }

    fn expand_include(&self, pattern: &str) -> Vec<PathBuf> {
        let expanded = expand_tilde(pattern);
        let path = if expanded.is_absolute() {
            expanded
        } else {
            self.include_base.join(expanded)
        };
        let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
            return vec![path];
        };
        if !file_name.contains(['*', '?', '[']) {
            return vec![path];
        }
        let Ok(matcher) = Glob::new(file_name).map(|glob| glob.compile_matcher()) else {
            return Vec::new();
        };
        let Some(dir) = path.parent() else {
            return Vec::new();
        };
        let Ok(entries) = std::fs::read_dir(dir) else {
            return Vec::new();
        };
        let mut matches: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .filter(|entry| matcher.is_match(entry.file_name()))
            .map(|entry| entry.path())
            .filter(|path| path.is_file())
            .collect();
        // OpenSSH processes glob matches in lexical order.
        matches.sort();
        matches
    }
}

fn expand_tilde(path: &str) -> PathBuf {
    match path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\")) {
        Some(rest) => dirs::home_dir()
            .map(|home| home.join(rest))
            .unwrap_or_else(|| PathBuf::from(path)),
        None => PathBuf::from(path),
    }
}

/// Wildcard and negated patterns match many hosts, so they can't be connected to by name.
fn is_concrete_alias(pattern: &str) -> bool {
    !pattern.is_empty()
        && !pattern.starts_with('!')
        && !pattern.contains(['*', '?', '\''])
        && !pattern.chars().any(char::is_whitespace)
}

/// Splits a config line into its keyword and arguments, following ssh_config(5): the keyword is
/// separated by whitespace or a single `=`, and arguments may be double-quoted.
fn split_directive(line: &str) -> Option<(&str, Vec<String>)> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let keyword_end = line
        .find(|c: char| c.is_whitespace() || c == '=')
        .unwrap_or(line.len());
    let keyword = &line[..keyword_end];
    let rest = line[keyword_end..].trim_start();
    let rest = rest.strip_prefix('=').unwrap_or(rest);
    Some((keyword, split_args(rest)))
}

fn split_args(input: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut has_arg = false;
    for c in input.chars() {
        match c {
            '"' => {
                in_quotes = !in_quotes;
                has_arg = true;
            }
            c if c.is_whitespace() && !in_quotes => {
                if has_arg {
                    args.push(std::mem::take(&mut current));
                    has_arg = false;
                }
            }
            c => {
                current.push(c);
                has_arg = true;
            }
        }
    }
    if has_arg {
        args.push(current);
    }
    args
}

#[cfg(test)]
#[path = "ssh_config_tests.rs"]
mod tests;
