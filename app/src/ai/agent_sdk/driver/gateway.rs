use std::collections::HashMap;
use std::ffi::OsString;

pub(crate) use crate::server::server_api::gateway::*;

pub(crate) struct GatewayLaunchConfig {
    pub model: String,
    pub skip_auth_preflight: bool,
    pub env: HashMap<OsString, OsString>,
}

#[cfg(test)]
#[path = "gateway_tests.rs"]
mod tests;
