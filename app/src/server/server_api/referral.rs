use anyhow::{Result, anyhow};
use async_trait::async_trait;
use cynic::QueryBuilder;
#[cfg(test)]
use mockall::{automock, predicate::*};
use warp_graphql::client::get_request_context;
use warp_graphql::queries::get_referral_info::{GetReferralInfo, GetReferralInfoVariables};

use super::ServerApi;

/// Referral information for the logged-in user
pub struct ReferralInfo {
    /// Number of other users who have signed up with this user's referral code
    pub number_claimed: usize,
    /// Whether the user has been referred by another user
    pub is_referred: bool,
}

#[cfg_attr(test, automock)]
#[cfg_attr(not(target_family = "wasm"), async_trait)]
#[cfg_attr(target_family = "wasm", async_trait(?Send))]
pub trait ReferralsClient: 'static + Send + Sync {
    /// Gets the user's referral information.
    async fn get_referral_info(&self) -> Result<ReferralInfo>;
}

#[cfg_attr(not(target_family = "wasm"), async_trait)]
#[cfg_attr(target_family = "wasm", async_trait(?Send))]
impl ReferralsClient for ServerApi {
    async fn get_referral_info(&self) -> Result<ReferralInfo> {
        let variables = GetReferralInfoVariables {
            request_context: get_request_context(),
        };
        let operation = GetReferralInfo::build(variables);
        let response = self.send_graphql_request(operation, None).await?;

        match response.user {
            warp_graphql::queries::get_referral_info::UserResult::UserOutput(user_output) => {
                Ok(ReferralInfo {
                    number_claimed: usize::try_from(user_output.user.referrals.number_claimed)
                        .expect("Negative referral count"),
                    is_referred: user_output.user.referrals.is_referred,
                })
            }
            warp_graphql::queries::get_referral_info::UserResult::Unknown => {
                Err(anyhow!("Unable to fetch referral info"))
            }
        }
    }
}
