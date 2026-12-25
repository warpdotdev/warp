#[cfg(test)]
pub(crate) use warp_agent_sdk_harness::gateway::GatewayCredential;
pub(crate) use warp_agent_sdk_harness::gateway::{
    GatewayLaunchConfig, GatewayProtocol, ResolvedGateway,
};

#[cfg(test)]
#[path = "gateway_tests.rs"]
mod tests;
