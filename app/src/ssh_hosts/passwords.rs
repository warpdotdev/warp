//! Saved SSH passwords, kept in the OS secure storage (Keychain on macOS, the Secret Service on
//! Linux, DPAPI-encrypted files on Windows) and never in the hosts file.

use warpui::AppContext;
use warpui_extras::secure_storage::{self, AppContextExt as _};
use zeroize::Zeroizing;

const KEY_PREFIX: &str = "SshHostPassword-";

/// The secure storage key for a host's password.
///
/// On Windows the key becomes part of a file name, so ids from a hand-edited hosts file that
/// contain anything beyond `[A-Za-z0-9_-]` are hex-encoded rather than used as-is.
fn storage_key(host_id: &str) -> String {
    let is_safe = !host_id.is_empty()
        && host_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'));
    if is_safe {
        format!("{KEY_PREFIX}{host_id}")
    } else {
        let hex: String = host_id.bytes().map(|byte| format!("{byte:02x}")).collect();
        format!("{KEY_PREFIX}x{hex}")
    }
}

/// Fails rather than saving the password somewhere weaker when the OS store is unavailable.
pub fn store(host_id: &str, password: &str, ctx: &AppContext) -> Result<(), secure_storage::Error> {
    ctx.secure_storage()
        .write_value_without_file_fallback(&storage_key(host_id), password)
}

/// Returns the saved password, or `None` if there isn't one or it can't be read.
pub fn read(host_id: &str, ctx: &AppContext) -> Option<Zeroizing<String>> {
    match ctx.secure_storage().read_value(&storage_key(host_id)) {
        Ok(password) => Some(Zeroizing::new(password)).filter(|password| !password.is_empty()),
        Err(secure_storage::Error::NotFound) => None,
        Err(err) => {
            log::warn!("Failed to read saved SSH password: {err}");
            None
        }
    }
}

pub fn forget(host_id: &str, ctx: &AppContext) {
    match ctx.secure_storage().remove_value(&storage_key(host_id)) {
        Ok(()) | Err(secure_storage::Error::NotFound) => {}
        Err(err) => log::warn!("Failed to remove saved SSH password: {err}"),
    }
}

#[cfg(test)]
#[path = "passwords_tests.rs"]
mod tests;
