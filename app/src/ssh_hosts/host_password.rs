//! A saved SSH password together with the one host it may be given to.

use std::fmt;

use zeroize::Zeroizing;

pub struct HostPassword {
    password: Zeroizing<String>,
    /// Lowercase. `None` accepts any user, since `ssh` then logs in as the local user.
    user: Option<String>,
    /// Lowercase names `ssh` may show for the host: what was typed, plus the `HostName` an
    /// `~/.ssh/config` alias points to.
    hostnames: Vec<String>,
}

impl fmt::Debug for HostPassword {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostPassword")
            .field("user", &self.user)
            .field("hostnames", &self.hostnames)
            .finish_non_exhaustive()
    }
}

impl HostPassword {
    pub fn new(password: Zeroizing<String>, user: Option<&str>, hostnames: &[&str]) -> Self {
        Self {
            password,
            user: user.map(str::to_lowercase),
            hostnames: hostnames.iter().map(|host| host.to_lowercase()).collect(),
        }
    }

    pub fn password(&self) -> &str {
        &self.password
    }

    /// Whether `prompt` is `ssh`'s password prompt for this host: `user@host's password:` for
    /// password logins, or `(user@host) Password:` for keyboard-interactive ones.
    ///
    /// Prompts that don't name the host, such as a bare `Password:`, a key passphrase or a jump
    /// host's prompt, never match, so the password only goes to the host it was saved for.
    pub fn matches_prompt(&self, prompt: &str) -> bool {
        let Some(line) = prompt.lines().map(str::trim).rfind(|line| !line.is_empty()) else {
            return false;
        };
        let line = line.to_lowercase();
        let Some(before) = line.strip_suffix("password:") else {
            return false;
        };
        let before = before.trim_end();
        let identity = if let Some(identity) = before.strip_suffix("'s") {
            identity
        } else if let Some(identity) = before
            .strip_prefix('(')
            .and_then(|rest| rest.strip_suffix(')'))
        {
            identity
        } else {
            return false;
        };
        let Some((user, host)) = identity.rsplit_once('@') else {
            return false;
        };
        let user_matches = match &self.user {
            Some(expected) => user == expected,
            None => !user.is_empty(),
        };
        user_matches && self.hostnames.iter().any(|expected| expected == host)
    }
}

#[cfg(test)]
#[path = "host_password_tests.rs"]
mod tests;
