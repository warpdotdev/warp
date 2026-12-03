//! Hands saved passwords to `ssh` without typing them into the terminal or putting them in its
//! environment.
//!
//! `ssh` never reads passwords from its arguments, so it runs Warp's own executable as its
//! `SSH_ASKPASS` helper (see [`super::askpass_helper`]). The helper asks this process for the
//! password over a local socket, naming a one-time grant, and gets it only for the password prompt
//! of the host the grant is for.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use async_trait::async_trait;
use instant::Instant;
use ipc::ServerBuilder;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use warpui::r#async::executor::Background;
use warpui::{Entity, ModelContext, SingletonEntity};

use super::host_password::HostPassword;

/// Long enough to accept a new host key before the password is asked for.
const GRANT_LIFETIME: Duration = Duration::from_secs(5 * 60);

pub(super) const ADDRESS_ENV: &str = "WARP_SSH_ASKPASS_ADDRESS";
pub(super) const TOKEN_ENV: &str = "WARP_SSH_ASKPASS_TOKEN";
/// Set when the helper may ask the user in the terminal for anything the grant doesn't answer.
pub(super) const ASK_IN_TERMINAL_ENV: &str = "WARP_SSH_ASKPASS_ASK_IN_TERMINAL";

/// What the helper does with prompts the grant doesn't answer, such as a host key question or a
/// second factor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OtherPrompts {
    /// Ask in the terminal `ssh` runs in, as `ssh` itself would.
    AskInTerminal,
    /// Answer nothing, for `ssh` runs nobody is watching.
    Refuse,
}

/// The environment an `ssh` process needs to use a grant.
pub struct AskpassEnv {
    /// Identifies the grant, for revoking it.
    pub token: String,
    pub vars: Vec<(&'static str, OsString)>,
}

struct Grant {
    password: HostPassword,
    expires_at: Instant,
}

type Grants = Arc<Mutex<HashMap<String, Grant>>>;

/// Passwords waiting for one `ssh` login each.
pub struct PasswordGrants {
    grants: Grants,
    /// Started the first time a password is granted.
    server: Option<(ipc::Server, String)>,
}

impl Entity for PasswordGrants {
    type Event = ();
}

impl SingletonEntity for PasswordGrants {}

impl PasswordGrants {
    pub fn new() -> Self {
        Self {
            grants: Default::default(),
            server: None,
        }
    }

    /// Lets the next login to `password`'s host use it, once, within [`GRANT_LIFETIME`].
    pub fn grant(
        &mut self,
        password: HostPassword,
        other_prompts: OtherPrompts,
        ctx: &mut ModelContext<Self>,
    ) -> anyhow::Result<AskpassEnv> {
        let helper = std::env::current_exe().context("Couldn't find Warp's executable")?;
        let address = self.address(ctx)?;
        let token = Uuid::new_v4().simple().to_string();
        {
            let mut grants = self.grants.lock();
            grants.retain(|_, grant| Instant::now() < grant.expires_at);
            grants.insert(
                token.clone(),
                Grant {
                    password,
                    expires_at: Instant::now() + GRANT_LIFETIME,
                },
            );
        }
        let mut vars = vec![
            ("SSH_ASKPASS", helper.into_os_string()),
            ("SSH_ASKPASS_REQUIRE", "force".into()),
            (ADDRESS_ENV, address.into()),
            (TOKEN_ENV, token.clone().into()),
        ];
        match other_prompts {
            OtherPrompts::AskInTerminal => vars.push((ASK_IN_TERMINAL_ENV, "1".into())),
            OtherPrompts::Refuse => {}
        }
        Ok(AskpassEnv { token, vars })
    }

    pub fn revoke(&mut self, token: &str) {
        self.grants.lock().remove(token);
    }

    fn address(&mut self, ctx: &mut ModelContext<Self>) -> anyhow::Result<String> {
        if let Some((_, address)) = &self.server {
            return Ok(address.clone());
        }
        let (server, address) = start_server(self.grants.clone(), ctx.background_executor())?;
        self.server = Some((server, address.clone()));
        Ok(address)
    }
}

fn start_server(
    grants: Grants,
    background_executor: Arc<Background>,
) -> anyhow::Result<(ipc::Server, String)> {
    let (server, address) = ServerBuilder::default()
        .with_service(PasswordServiceImpl { grants })
        .build_and_run(background_executor)
        .context("Couldn't start the local password service")?;
    Ok((server, address.to_string()))
}

/// Returns the password if `token` names a live grant and `prompt` is the password prompt for its
/// host, and ends the grant. Other prompts leave the grant in place, since `ssh` may ask about the
/// host key first.
fn take_password(
    grants: &Mutex<HashMap<String, Grant>>,
    token: &str,
    prompt: &str,
) -> Option<String> {
    let mut grants = grants.lock();
    grants.retain(|_, grant| Instant::now() < grant.expires_at);
    if !grants.get(token)?.password.matches_prompt(prompt) {
        return None;
    }
    grants
        .remove(token)
        .map(|grant| grant.password.password().to_owned())
}

pub(super) struct PasswordService;

impl ipc::Service for PasswordService {
    type Request = PasswordRequest;
    type Response = PasswordResponse;
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct PasswordRequest {
    pub(super) token: String,
    pub(super) prompt: String,
}

impl fmt::Debug for PasswordRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PasswordRequest")
            .field("prompt", &self.prompt)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct PasswordResponse {
    pub(super) password: Option<String>,
}

impl fmt::Debug for PasswordResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PasswordResponse").finish_non_exhaustive()
    }
}

#[derive(Clone)]
struct PasswordServiceImpl {
    grants: Grants,
}

#[async_trait]
impl ipc::ServiceImpl for PasswordServiceImpl {
    type Service = PasswordService;

    async fn handle_request(&self, request: PasswordRequest) -> PasswordResponse {
        PasswordResponse {
            password: take_password(&self.grants, &request.token, &request.prompt),
        }
    }
}

#[cfg(test)]
#[path = "askpass_tests.rs"]
mod tests;
