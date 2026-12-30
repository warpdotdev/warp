use warp_graphql_schema::schema;

use crate::error::UserFacingError;
use crate::request_context::RequestContext;
use crate::response_context::ResponseContext;

#[derive(cynic::InputObject, Debug)]
pub struct PurchaseUsageInput {
    pub usage_cents: i32,
}

#[derive(cynic::QueryVariables, Debug)]
pub struct PurchaseUsageVariables {
    pub input: PurchaseUsageInput,
    pub request_context: RequestContext,
}

#[derive(cynic::QueryFragment, Debug)]
#[cynic(graphql_type = "RootMutation", variables = "PurchaseUsageVariables")]
pub struct PurchaseUsage {
    #[arguments(input: $input, requestContext: $request_context)]
    pub purchase_usage: PurchaseUsageResult,
}
crate::client::define_operation! {
    purchase_usage(PurchaseUsageVariables) -> PurchaseUsage;
}

#[derive(cynic::InlineFragments, Debug)]
pub enum PurchaseUsageResult {
    PurchaseUsageOutput(PurchaseUsageOutput),
    PurchaseUsageCheckoutOutput(PurchaseUsageCheckoutOutput),
    UserFacingError(UserFacingError),
    #[cynic(fallback)]
    Unknown,
}

#[derive(cynic::QueryFragment, Debug)]
pub struct PurchaseUsageOutput {
    pub success: bool,
    pub response_context: ResponseContext,
}

#[derive(cynic::QueryFragment, Debug)]
pub struct PurchaseUsageCheckoutOutput {
    pub checkout_url: String,
    pub response_context: ResponseContext,
}

#[cfg(test)]
#[path = "purchase_usage_tests.rs"]
mod tests;
