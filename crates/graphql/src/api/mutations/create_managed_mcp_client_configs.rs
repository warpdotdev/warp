use warp_graphql_schema::schema;

use super::create_managed_mcp_client_config::CreateManagedMcpClientConfigResult;
use crate::error::UserFacingError;
use crate::request_context::RequestContext;
use crate::response_context::ResponseContext;

#[derive(cynic::QueryVariables, Debug)]
pub struct CreateManagedMcpClientConfigsVariables {
    pub input: CreateManagedMcpClientConfigsInput,
    pub request_context: RequestContext,
}

#[derive(cynic::QueryFragment, Debug)]
#[cynic(
    graphql_type = "RootMutation",
    variables = "CreateManagedMcpClientConfigsVariables"
)]
pub struct CreateManagedMcpClientConfigs {
    #[arguments(input: $input, requestContext: $request_context)]
    pub create_managed_mcp_client_configs: CreateManagedMcpClientConfigsResult,
}

crate::client::define_operation! {
    create_managed_mcp_client_configs(CreateManagedMcpClientConfigsVariables) -> CreateManagedMcpClientConfigs;
}

#[derive(cynic::InputObject, Debug)]
pub struct CreateManagedMcpClientConfigsInput {
    pub uids: Vec<String>,
}

#[derive(cynic::QueryFragment, Debug)]
pub struct CreateManagedMcpClientConfigsOutput {
    pub results: Vec<CreateManagedMcpClientConfigItem>,
    pub response_context: ResponseContext,
}

#[derive(cynic::QueryFragment, Debug)]
pub struct CreateManagedMcpClientConfigItem {
    pub uid: String,
    pub result: CreateManagedMcpClientConfigResult,
}

#[derive(cynic::InlineFragments, Debug)]
pub enum CreateManagedMcpClientConfigsResult {
    CreateManagedMcpClientConfigsOutput(CreateManagedMcpClientConfigsOutput),
    UserFacingError(UserFacingError),
    #[cynic(fallback)]
    Unknown,
}
