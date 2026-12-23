use warp_graphql::billing::BonusGrantType;

use crate::workspace::WorkspaceUid;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BonusGrantScope {
    User,
    Team(WorkspaceUid),
    Workspace(WorkspaceUid),
}

impl BonusGrantScope {
    pub fn workspace_uid(&self) -> Option<WorkspaceUid> {
        match self {
            BonusGrantScope::User => None,
            BonusGrantScope::Team(uid) | BonusGrantScope::Workspace(uid) => Some(*uid),
        }
    }
}
#[derive(Clone, Debug)]
pub struct BonusGrant {
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub cost_cents: i32,
    pub expiration: Option<chrono::DateTime<chrono::Utc>>,
    pub grant_type: BonusGrantType,
    pub reason: String,
    pub user_facing_message: Option<String>,
    pub request_credits_granted: i32,
    pub request_credits_remaining: i32,
    /// The grant's `usageCentsGranted`: the usage it granted, in US cents, as recorded on the
    /// grant ledger. `None` when the server does not send it.
    pub usage_cents_granted: Option<f64>,
    /// The grant's `usageCentsRemaining`: the usage left on it, in US cents, as recorded on the
    /// grant ledger. `None` when the server does not send it.
    pub usage_cents_remaining: Option<f64>,
    pub scope: BonusGrantScope,
}
