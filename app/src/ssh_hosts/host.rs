use std::borrow::Cow;
use std::fmt;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::host_icon::{self, HostAvatar, HostIcon};

const DEFAULT_SSH_PORT: u16 = 22;

/// A saved SSH connection that can be opened in a new tab.
///
/// Passwords never go in the hosts file. A saved password lives in the OS secure storage (see
/// [`super::passwords`]) and this struct only records that one exists.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SshHost {
    /// Stable identifier. Generated when missing so hand-written entries stay editable.
    #[serde(default = "new_host_id")]
    pub id: String,
    /// Display name. The destination is shown instead when empty.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub label: String,
    pub hostname: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    /// Private key passed to `ssh -i`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity_file: Option<String>,
    /// Jump host(s) passed to `ssh -J`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy_jump: Option<String>,
    /// Hosts with the same group are listed together.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    /// Appended verbatim to the `ssh` command line, e.g. `-L 8080:localhost:80`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra_args: Option<String>,
    /// Whether a password for this host is kept in the OS secure storage.
    #[serde(default, skip_serializing_if = "is_false")]
    pub password_saved: bool,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "host_icon::deserialize_lenient"
    )]
    pub icon: Option<HostIcon>,
    /// An image file shown instead of `icon`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon_image: Option<String>,
}

fn is_false(value: &bool) -> bool {
    !value
}

pub fn new_host_id() -> String {
    Uuid::new_v4().to_string()
}

impl SshHost {
    pub fn display_name(&self) -> &str {
        if self.label.is_empty() {
            &self.hostname
        } else {
            &self.label
        }
    }

    pub fn chosen_avatar(&self) -> Option<HostAvatar> {
        match (&self.icon_image, self.icon) {
            (Some(path), _) => Some(HostAvatar::Image(path.clone())),
            (None, Some(icon)) => Some(HostAvatar::Icon(icon)),
            (None, None) => None,
        }
    }

    pub fn avatar(&self) -> HostAvatar {
        self.chosen_avatar().unwrap_or_default()
    }

    pub fn destination(&self) -> String {
        match &self.user {
            Some(user) => format!("{user}@{}", self.hostname),
            None => self.hostname.clone(),
        }
    }

    /// Short `user@host:port` description, omitting the default port.
    pub fn summary(&self) -> String {
        let destination = self.destination();
        match self.port.filter(|port| *port != DEFAULT_SSH_PORT) {
            Some(port) => format!("{destination}:{port}"),
            None => destination,
        }
    }

    /// The command line that connects to this host. It is valid in POSIX shells and PowerShell.
    pub fn ssh_command(&self) -> String {
        let mut args: Vec<Cow<'_, str>> = vec![Cow::Borrowed("ssh")];
        if let Some(port) = self.port.filter(|port| *port != DEFAULT_SSH_PORT) {
            args.push(Cow::Borrowed("-p"));
            args.push(Cow::Owned(port.to_string()));
        }
        if let Some(identity_file) = &self.identity_file {
            args.push(Cow::Borrowed("-i"));
            args.push(quote_arg(identity_file));
        }
        if let Some(proxy_jump) = &self.proxy_jump {
            args.push(Cow::Borrowed("-J"));
            args.push(quote_arg(proxy_jump));
        }
        if let Some(extra_args) = &self.extra_args {
            args.push(Cow::Borrowed(extra_args.as_str()));
        }
        args.push(Cow::Owned(quote_arg(&self.destination()).into_owned()));
        args.join(" ")
    }

    /// Case-insensitive match against the fields shown in the list.
    pub fn matches_query(&self, lowercase_query: &str) -> bool {
        [
            Some(self.label.as_str()),
            Some(self.hostname.as_str()),
            self.user.as_deref(),
            self.group.as_deref(),
        ]
        .into_iter()
        .flatten()
        .any(|field| field.to_lowercase().contains(lowercase_query))
    }
}

/// Quotes `arg` for the shell when it contains anything beyond a conservative safe set.
///
/// Single quotes behave the same in POSIX shells and PowerShell. Values containing a single quote
/// are rejected by [`SshHostDraft::validate`], so no escaping is needed. `~` is quoted too, which
/// is fine because `ssh` expands it itself in `-i` paths.
pub fn quote_arg(arg: &str) -> Cow<'_, str> {
    let is_safe = !arg.is_empty()
        && !arg.starts_with('@')
        && arg.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '@' | '.' | '_' | '/' | ':' | '=' | '+' | '-')
        });
    if is_safe {
        Cow::Borrowed(arg)
    } else {
        Cow::Owned(format!("'{arg}'"))
    }
}

/// The fields of the add/edit form, as typed.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct SshHostDraft {
    pub label: String,
    pub hostname: String,
    pub user: String,
    pub port: String,
    pub identity_file: String,
    pub proxy_jump: String,
    pub group: String,
    pub extra_args: String,
    /// A new password to save. Empty keeps whatever is already saved.
    pub password: String,
    /// `None` shows the default icon.
    pub avatar: Option<HostAvatar>,
}

impl fmt::Debug for SshHostDraft {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SshHostDraft")
            .field("label", &self.label)
            .field("hostname", &self.hostname)
            .field("user", &self.user)
            .field("port", &self.port)
            .field("identity_file", &self.identity_file)
            .field("proxy_jump", &self.proxy_jump)
            .field("group", &self.group)
            .field("extra_args", &self.extra_args)
            .field("has_password", &!self.password.is_empty())
            .field("avatar", &self.avatar)
            .finish()
    }
}

impl From<&SshHost> for SshHostDraft {
    fn from(host: &SshHost) -> Self {
        Self {
            label: host.label.clone(),
            hostname: host.hostname.clone(),
            user: host.user.clone().unwrap_or_default(),
            port: host.port.map(|port| port.to_string()).unwrap_or_default(),
            identity_file: host.identity_file.clone().unwrap_or_default(),
            proxy_jump: host.proxy_jump.clone().unwrap_or_default(),
            group: host.group.clone().unwrap_or_default(),
            extra_args: host.extra_args.clone().unwrap_or_default(),
            password: String::new(),
            avatar: host.chosen_avatar(),
        }
    }
}

impl SshHostDraft {
    /// Trims and checks the draft, returning a host with the given `id` or a user-facing error.
    ///
    /// The password isn't part of the returned host; `password_saved` is left `false` for the
    /// caller to set once the password is stored.
    pub fn validate(&self, id: String) -> Result<SshHost, String> {
        let hostname = self.hostname.trim();
        if hostname.is_empty() {
            return Err("Host is required.".to_string());
        }
        check_token("Host", hostname)?;

        let user = optional(&self.user);
        if let Some(user) = user {
            check_token("User", user)?;
            if user.contains('@') {
                return Err("User can't contain '@'. Put the host in the Host field.".to_string());
            }
        }

        let port = match optional(&self.port) {
            None => None,
            Some(port) => match port.parse::<u16>() {
                Ok(port) if port > 0 => Some(port),
                _ => return Err("Port must be a number between 1 and 65535.".to_string()),
            },
        };

        let identity_file = optional(&self.identity_file);
        if let Some(identity_file) = identity_file {
            check_no_quote_or_newline("Identity file", identity_file)?;
        }

        let proxy_jump = optional(&self.proxy_jump);
        if let Some(proxy_jump) = proxy_jump {
            check_token("Jump host", proxy_jump)?;
        }

        let extra_args = optional(&self.extra_args);
        if let Some(extra_args) = extra_args
            && extra_args.contains(['\n', '\r'])
        {
            return Err("Extra arguments must be on one line.".to_string());
        }

        // `ssh` reads the password only up to the first line break.
        if self.password.contains(['\n', '\r']) {
            return Err("Password can't contain line breaks.".to_string());
        }

        let (icon, icon_image) = match &self.avatar {
            None => (None, None),
            Some(HostAvatar::Icon(icon)) => (Some(*icon), None),
            Some(HostAvatar::Image(path)) => (None, Some(path.clone())),
        };

        Ok(SshHost {
            id,
            label: self.label.trim().to_string(),
            hostname: hostname.to_string(),
            user: user.map(str::to_string),
            port,
            identity_file: identity_file.map(str::to_string),
            proxy_jump: proxy_jump.map(str::to_string),
            group: optional(&self.group).map(str::to_string),
            extra_args: extra_args.map(str::to_string),
            password_saved: false,
            icon,
            icon_image,
        })
    }
}

fn optional(value: &str) -> Option<&str> {
    Some(value.trim()).filter(|value| !value.is_empty())
}

/// Rejects values that would be split into several arguments or read as an `ssh` option.
fn check_token(field: &str, value: &str) -> Result<(), String> {
    if value.chars().any(char::is_whitespace) {
        return Err(format!("{field} can't contain spaces."));
    }
    if value.starts_with('-') {
        return Err(format!("{field} can't start with '-'."));
    }
    check_no_quote_or_newline(field, value)
}

fn check_no_quote_or_newline(field: &str, value: &str) -> Result<(), String> {
    if value.contains(['\'', '\n', '\r']) {
        return Err(format!(
            "{field} can't contain single quotes or line breaks."
        ));
    }
    Ok(())
}

#[cfg(test)]
#[path = "host_tests.rs"]
mod tests;
