// We don't resolve managed MCPs from agent run CLI flows on WASM, so this code is unused there.
#![cfg_attr(target_family = "wasm", expect(dead_code))]

use anyhow::{Result, anyhow};
use async_trait::async_trait;
use cynic::MutationBuilder;
#[cfg(test)]
use mockall::automock;
use warp_graphql::client::{get_request_context, get_user_facing_error_message};
use warp_graphql::mutations::create_managed_mcp_client_config::{
    CreateManagedMcpClientConfig, CreateManagedMcpClientConfigInput,
    CreateManagedMcpClientConfigOutput, CreateManagedMcpClientConfigResult,
    CreateManagedMcpClientConfigVariables,
};
use warp_graphql::mutations::create_managed_mcp_client_configs::{
    CreateManagedMcpClientConfigs, CreateManagedMcpClientConfigsInput,
    CreateManagedMcpClientConfigsResult, CreateManagedMcpClientConfigsVariables,
};

use super::ServerApi;

/// The server's refusal to issue a managed MCP client config, which asking again cannot change.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct ManagedMcpClientConfigRejected(pub String);

#[cfg_attr(test, automock)]
#[cfg_attr(not(target_family = "wasm"), async_trait)]
#[cfg_attr(target_family = "wasm", async_trait(?Send))]
pub trait ManagedMcpClient: 'static + Send + Sync {
    /// `uid` is a managed MCP server UUID or a well-known integration id
    /// (e.g. "linear") — the GraphQL input is an opaque `ID!`.
    async fn create_managed_mcp_client_config(
        &self,
        uid: String,
    ) -> Result<CreateManagedMcpClientConfigOutput>;

    /// Returns one config or error per UID in input order. `uids` must contain 1–50 entries.
    async fn create_managed_mcp_client_configs(
        &self,
        uids: &[String],
    ) -> Result<Vec<Result<CreateManagedMcpClientConfigOutput>>>;
}

#[cfg_attr(not(target_family = "wasm"), async_trait)]
#[cfg_attr(target_family = "wasm", async_trait(?Send))]
impl ManagedMcpClient for ServerApi {
    async fn create_managed_mcp_client_config(
        &self,
        uid: String,
    ) -> Result<CreateManagedMcpClientConfigOutput> {
        let variables = CreateManagedMcpClientConfigVariables {
            input: CreateManagedMcpClientConfigInput {
                uid: cynic::Id::new(uid),
            },
            request_context: get_request_context(),
        };
        let operation = CreateManagedMcpClientConfig::build(variables);
        let response = self.send_graphql_request(operation, None).await?;

        resolve_client_config_result(response.create_managed_mcp_client_config)
    }

    async fn create_managed_mcp_client_configs(
        &self,
        uids: &[String],
    ) -> Result<Vec<Result<CreateManagedMcpClientConfigOutput>>> {
        let variables = CreateManagedMcpClientConfigsVariables {
            input: CreateManagedMcpClientConfigsInput {
                uids: uids.to_vec(),
            },
            request_context: get_request_context(),
        };
        let operation = CreateManagedMcpClientConfigs::build(variables);
        let response = self.send_graphql_request(operation, None).await?;

        match response.create_managed_mcp_client_configs {
            CreateManagedMcpClientConfigsResult::CreateManagedMcpClientConfigsOutput(output) => {
                anyhow::ensure!(
                    output.results.iter().map(|item| &item.uid).eq(uids),
                    "Managed MCP client config results do not match requested UIDs"
                );
                Ok(output
                    .results
                    .into_iter()
                    .map(|item| resolve_client_config_result(item.result))
                    .collect())
            }
            CreateManagedMcpClientConfigsResult::UserFacingError(error) => {
                Err(ManagedMcpClientConfigRejected(get_user_facing_error_message(error)).into())
            }
            CreateManagedMcpClientConfigsResult::Unknown => Err(anyhow!(
                "Unknown error while creating managed MCP client configs"
            )),
        }
    }
}

fn resolve_client_config_result(
    result: CreateManagedMcpClientConfigResult,
) -> Result<CreateManagedMcpClientConfigOutput> {
    match result {
        CreateManagedMcpClientConfigResult::CreateManagedMcpClientConfigOutput(output) => {
            Ok(output)
        }
        CreateManagedMcpClientConfigResult::UserFacingError(error) => {
            Err(ManagedMcpClientConfigRejected(get_user_facing_error_message(error)).into())
        }
        CreateManagedMcpClientConfigResult::Unknown => Err(anyhow!(
            "Unknown error while creating managed MCP client config"
        )),
    }
}

#[cfg(test)]
#[path = "managed_mcp_tests.rs"]
mod tests;
