use anyhow::{Result, anyhow};
use async_trait::async_trait;
use cloud_objects::cloud_object::CloudObjectEventEntrypoint;
use cloud_objects::ids::ServerId;
use cynic::{MutationBuilder, QueryBuilder};
#[cfg(test)]
use mockall::{automock, predicate::*};
use warp_graphql::client::{get_request_context, get_user_facing_error_message};
use warp_graphql::error::UserFacingErrorInterface;
use warp_graphql::mutations::purchase_usage::{
    PurchaseUsage, PurchaseUsageInput, PurchaseUsageResult, PurchaseUsageVariables,
};
use warp_graphql::mutations::remove_user_from_workspace::{
    RemoveUserFromWorkspace, RemoveUserFromWorkspaceInput, RemoveUserFromWorkspaceResult,
    RemoveUserFromWorkspaceVariables,
};
use warp_graphql::mutations::stripe_billing_portal::{
    StripeBillingPortal, StripeBillingPortalInput, StripeBillingPortalResult,
    StripeBillingPortalVariables,
};
use warp_graphql::mutations::update_workspace_settings::{
    AddonCreditsSettingsInput, UpdateWorkspaceSettings, UpdateWorkspaceSettingsInput,
    UpdateWorkspaceSettingsResult, UpdateWorkspaceSettingsVariables,
    UsageBasedPricingSettingsInput,
};
use warp_graphql::queries::get_ai_overages_for_workspace::{
    GetAiOveragesForWorkspace, GetAiOveragesForWorkspaceVariables, UserResult,
};
use warp_server_auth::user_uid::UserUid;

use super::ServerApi;
use super::team::TeamClient;
use crate::workspaces::user_workspaces::{
    WorkspacesMetadataResponse, WorkspacesMetadataWithPricing,
};
use crate::workspaces::workspace::{AiOverages, WorkspaceUid};

/// Outcome of a successful `purchaseUsage` mutation.
pub enum PurchaseUsageOutcome {
    /// The saved payment method was charged synchronously and usage was granted immediately.
    /// Carries refreshed workspace metadata.
    Completed(Box<WorkspacesMetadataResponse>),
    /// There was no saved payment method to charge. The user must complete the purchase in the
    /// browser at `checkout_url`; a webhook grants usage shortly after checkout completes.
    CheckoutRequired { checkout_url: String },
}

#[cfg_attr(test, automock)]
#[cfg_attr(not(target_family = "wasm"), async_trait)]
#[cfg_attr(target_family = "wasm", async_trait(?Send))]
pub trait WorkspaceClient: 'static + Send + Sync {
    async fn generate_stripe_billing_portal_link(&self, team_uid: ServerId) -> Result<String>;
    async fn remove_user_from_workspace(
        &self,
        user_uid: UserUid,
        workspace_uid: WorkspaceUid,
        entrypoint: CloudObjectEventEntrypoint,
    ) -> Result<WorkspacesMetadataWithPricing>;

    async fn update_usage_based_pricing_settings(
        &self,
        team_uid: ServerId,
        usage_based_pricing_enabled: bool,
        max_monthly_spend_cents: Option<u32>,
    ) -> Result<WorkspacesMetadataResponse>;

    async fn refresh_ai_overages(&self) -> Result<AiOverages>;

    async fn purchase_usage(&self, usage_cents: i32) -> Result<PurchaseUsageOutcome>;

    async fn update_addon_credits_settings(
        &self,
        team_uid: ServerId,
        auto_reload_enabled: Option<bool>,
        max_monthly_spend_cents: Option<i32>,
        selected_auto_reload_credit_denomination: Option<i32>,
    ) -> Result<WorkspacesMetadataResponse>;
}

#[cfg_attr(not(target_family = "wasm"), async_trait)]
#[cfg_attr(target_family = "wasm", async_trait(?Send))]
impl WorkspaceClient for ServerApi {
    async fn generate_stripe_billing_portal_link(&self, team_uid: ServerId) -> Result<String> {
        let variables = StripeBillingPortalVariables {
            input: StripeBillingPortalInput {
                team_uid: team_uid.into(),
            },
            request_context: get_request_context(),
        };
        let operation = StripeBillingPortal::build(variables);
        let response = self.send_graphql_request(operation, None).await?;

        match response.stripe_billing_portal {
            StripeBillingPortalResult::StripeBillingPortalOutput(output) => Ok(output.url),
            StripeBillingPortalResult::UserFacingError(error) => {
                Err(anyhow!(get_user_facing_error_message(error)))
            }
            StripeBillingPortalResult::Unknown => Err(anyhow!("Unknown error")),
        }
    }

    async fn remove_user_from_workspace(
        &self,
        user_uid: UserUid,
        workspace_uid: WorkspaceUid,
        entrypoint: CloudObjectEventEntrypoint,
    ) -> Result<WorkspacesMetadataWithPricing> {
        let variables = RemoveUserFromWorkspaceVariables {
            input: RemoveUserFromWorkspaceInput {
                user_uid: user_uid.as_str().into(),
                workspace_uid: String::from(workspace_uid).into(),
                entrypoint: entrypoint.into(),
            },
            request_context: get_request_context(),
        };
        let operation = RemoveUserFromWorkspace::build(variables);
        let result = self
            .send_graphql_request(operation, None)
            .await?
            .remove_user_from_workspace;

        match result {
            RemoveUserFromWorkspaceResult::RemoveUserFromWorkspaceOutput(output) => {
                if output.success {
                    self.workspaces_metadata().await
                } else {
                    Err(anyhow!("failed to remove user from workspace"))
                }
            }
            RemoveUserFromWorkspaceResult::UserFacingError(error) => {
                Err(anyhow!(get_user_facing_error_message(error)))
            }
            RemoveUserFromWorkspaceResult::Unknown => {
                Err(anyhow!("unknown error while removing user from workspace"))
            }
        }
    }

    async fn update_usage_based_pricing_settings(
        &self,
        team_uid: ServerId,
        usage_based_pricing_enabled: bool,
        max_monthly_spend_cents: Option<u32>,
    ) -> Result<WorkspacesMetadataResponse> {
        if let Some(cents) = max_monthly_spend_cents
            && cents > i32::MAX as u32
        {
            return Err(anyhow!(
                "Maximum monthly spend cannot exceed {} cents",
                i32::MAX
            ));
        }

        let variables = UpdateWorkspaceSettingsVariables {
            input: UpdateWorkspaceSettingsInput {
                workspace_uid: team_uid.to_string(),
                set_usage_based_pricing_settings: Some(UsageBasedPricingSettingsInput {
                    enabled: Some(usage_based_pricing_enabled),
                    max_monthly_spend_cents: max_monthly_spend_cents.map(|cents| cents as i32),
                }),
                set_addon_credits_settings: None,
            },
            request_context: get_request_context(),
        };
        let operation = UpdateWorkspaceSettings::build(variables);
        let response = self.send_graphql_request(operation, None).await?;

        match response.update_workspace_settings {
            UpdateWorkspaceSettingsResult::UpdateWorkspaceSettingsOutput(_) => {
                TeamClient::workspaces_metadata(self)
                    .await
                    .map(|w| w.metadata)
            }
            UpdateWorkspaceSettingsResult::UserFacingError(error) => {
                Err(anyhow!(get_user_facing_error_message(error)))
            }
            UpdateWorkspaceSettingsResult::Unknown => Err(anyhow!("Unknown error")),
        }
    }

    async fn refresh_ai_overages(&self) -> Result<AiOverages> {
        let variables = GetAiOveragesForWorkspaceVariables {
            request_context: get_request_context(),
        };
        let operation = GetAiOveragesForWorkspace::build(variables);
        let response = self.send_graphql_request(operation, None).await?;

        match response.user {
            UserResult::UserOutput(user_output) => user_output
                .user
                .workspaces
                .first()
                .as_ref()
                .ok_or_else(|| anyhow!("No workspace found"))?
                .billing_metadata
                .ai_overages
                .as_ref()
                .ok_or_else(|| anyhow!("No AI overages found"))
                .map(|overages| AiOverages {
                    current_monthly_request_cost_cents: overages.current_monthly_request_cost_cents,
                    current_monthly_requests_used: overages.current_monthly_requests_used,
                    current_period_end: overages.current_period_end.utc(),
                }),
            UserResult::Unknown => Err(anyhow!("Unknown error")),
        }
    }

    async fn purchase_usage(&self, usage_cents: i32) -> Result<PurchaseUsageOutcome> {
        const UNCONFIRMED_PURCHASE: &str =
            "Could not confirm the purchase. Check billing before retrying.";
        let variables = PurchaseUsageVariables {
            input: PurchaseUsageInput { usage_cents },
            request_context: get_request_context(),
        };
        let operation = PurchaseUsage::build(variables);
        let response = self
            .send_graphql_request(operation, None)
            .await
            .map_err(|_| anyhow!(UNCONFIRMED_PURCHASE))?;

        match response.purchase_usage {
            PurchaseUsageResult::PurchaseUsageOutput(output) if output.success => {
                TeamClient::workspaces_metadata(self)
                    .await
                    .map(|w| PurchaseUsageOutcome::Completed(Box::new(w.metadata)))
                    .map_err(|_| anyhow!("Payment complete, but your balance could not be refreshed. Check billing before retrying."))
            }
            PurchaseUsageResult::PurchaseUsageCheckoutOutput(output) => {
                Ok(PurchaseUsageOutcome::CheckoutRequired {
                    checkout_url: output.checkout_url,
                })
            }
            PurchaseUsageResult::UserFacingError(error) => match error.error {
                UserFacingErrorInterface::BudgetExceededError(budget_error) => {
                    Err(budget_error.into())
                }
                UserFacingErrorInterface::PaymentMethodDeclinedError(payment_declined_error) => {
                    Err(payment_declined_error.into())
                }
                _ => Err(anyhow!(get_user_facing_error_message(error))),
            },
            PurchaseUsageResult::PurchaseUsageOutput(_) | PurchaseUsageResult::Unknown => {
                Err(anyhow!(UNCONFIRMED_PURCHASE))
            }
        }
    }

    async fn update_addon_credits_settings(
        &self,
        team_uid: ServerId,
        auto_reload_enabled: Option<bool>,
        max_monthly_spend_cents: Option<i32>,
        selected_auto_reload_credit_denomination: Option<i32>,
    ) -> Result<WorkspacesMetadataResponse> {
        let variables = UpdateWorkspaceSettingsVariables {
            input: UpdateWorkspaceSettingsInput {
                workspace_uid: team_uid.to_string(),
                set_usage_based_pricing_settings: None,
                set_addon_credits_settings: Some(AddonCreditsSettingsInput {
                    auto_reload_enabled,
                    max_monthly_spend_cents,
                    selected_auto_reload_credit_denomination,
                }),
            },
            request_context: get_request_context(),
        };
        let operation = UpdateWorkspaceSettings::build(variables);
        let response = self.send_graphql_request(operation, None).await?;

        match response.update_workspace_settings {
            UpdateWorkspaceSettingsResult::UpdateWorkspaceSettingsOutput(_) => {
                TeamClient::workspaces_metadata(self)
                    .await
                    .map(|w| w.metadata)
            }
            UpdateWorkspaceSettingsResult::UserFacingError(error) => {
                Err(anyhow!(get_user_facing_error_message(error)))
            }
            UpdateWorkspaceSettingsResult::Unknown => Err(anyhow!("Unknown error")),
        }
    }
}
