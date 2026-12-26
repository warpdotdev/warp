//! Saved SSH hosts: a TOML-backed list plus hosts discovered in `~/.ssh/config`, shown in the
//! left panel and opened in new terminal tabs.

mod askpass;
#[cfg(not(target_family = "wasm"))]
mod askpass_helper;
mod connection_test;
mod host;
mod host_icon;
mod host_password;
mod panel;
mod passwords;
mod ssh_config;
mod store;

pub use askpass::PasswordGrants;
#[cfg(not(target_family = "wasm"))]
pub use askpass_helper::run_and_exit_if_requested as run_askpass_helper_and_exit_if_requested;
pub use host_icon::HostAvatar;
pub use panel::{SshHostsPanel, SshHostsPanelEvent};
pub use store::SshHostsModel;
