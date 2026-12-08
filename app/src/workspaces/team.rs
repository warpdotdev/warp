use std::cmp::Ordering;

use cloud_objects::ids::ServerId;
use serde::{Deserialize, Serialize};
use warp_server_auth::user_uid::UserUid;

use super::workspace::{
    BillingMetadata, EmailInvite, InviteLinkDomainRestriction, TeamSettings, WorkspaceUid,
};
use crate::ai::llms::ModelsByFeature;

#[derive(Clone, Copy, Eq, PartialEq, Debug, Serialize, Deserialize)]
pub enum MembershipRole {
    Owner,
    Admin,
    User,
}

/// Governs which workspace members can discover and join a team. Orthogonal to
/// workspace-level discoverability. Only `Open` teams support an invite link;
/// `Private` and `Hidden` teams rely on admin-sent email invites instead.
#[derive(Clone, Copy, Eq, PartialEq, Debug, Default)]
pub enum TeamVisibility {
    #[default]
    Open,
    Private,
    Hidden,
}

impl TeamVisibility {
    pub fn supports_invite_link(&self) -> bool {
        matches!(self, TeamVisibility::Open)
    }
}

impl MembershipRole {
    pub fn is_admin_or_owner(&self) -> bool {
        matches!(self, MembershipRole::Admin | MembershipRole::Owner)
    }

    pub fn is_owner(&self) -> bool {
        matches!(self, MembershipRole::Owner)
    }
}

#[derive(Clone, Eq, PartialEq, Debug, Serialize, Deserialize)]
pub struct TeamMember {
    pub uid: UserUid,
    pub email: String,
    pub role: MembershipRole,
    pub is_disabled: bool,
}

impl PartialOrd for TeamMember {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for TeamMember {
    fn cmp(&self, other: &Self) -> Ordering {
        self.email.cmp(&other.email)
    }
}

#[derive(Clone, Debug)]
pub struct DiscoverableTeam {
    pub team_uid: String,
    pub num_members: i64,
    pub name: String,
    pub team_accepting_invites: bool,
}

#[derive(Clone, Debug)]
pub struct DiscoverableWorkspace {
    pub workspace_uid: WorkspaceUid,
    pub name: String,
    pub open_teams: Vec<DiscoverableTeam>,
    pub member_count: i64,
}

#[derive(Clone, Debug, Default)]
pub struct DiscoveryOptions {
    pub workspaces: Vec<DiscoverableWorkspace>,
    pub legacy_teams: Vec<DiscoverableTeam>,
}

#[derive(PartialEq, Eq, Clone)]
pub enum TeamDeleteDisabledReason {
    ActivePaidSubscription,
    RemainingBonusCredits,
    OtherMembers,
}

impl TeamDeleteDisabledReason {
    pub fn user_facing_message(&self) -> &str {
        match self {
            TeamDeleteDisabledReason::ActivePaidSubscription => {
                "Your team cannot be deleted with an active subscription."
            }
            TeamDeleteDisabledReason::RemainingBonusCredits => {
                "Your team cannot be deleted with unused add-on credits."
            }
            TeamDeleteDisabledReason::OtherMembers => {
                "Your team cannot be deleted with other team members."
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct Team {
    pub uid: ServerId,
    pub name: String,
    /// The team's brand color as a hex string (e.g. "#7c3aed"), if set by the team admin.
    pub color: Option<String>,
    pub invite_link: Option<String>,
    pub members: Vec<TeamMember>,
    pub pending_email_invites: Vec<EmailInvite>,
    pub invite_link_domain_restrictions: Vec<InviteLinkDomainRestriction>,
    pub billing_metadata: BillingMetadata,
    pub stripe_customer_id: Option<String>,
    /// The team's effective settings, sourced from the server's `Team.settings`.
    pub settings: TeamSettings,
    pub feature_model_choice: ModelsByFeature,
    /// If the team is eligible for discovery, then show toggle for setting discoverability to the team's admin
    pub is_eligible_for_discovery: bool,
    pub has_billing_history: bool,
    pub visibility: TeamVisibility,
}

impl Team {
    pub fn from_local_cache(
        uid: ServerId,
        name: String,
        settings: Option<TeamSettings>,
        billing_metadata: Option<BillingMetadata>,
        members: Option<Vec<TeamMember>>,
        feature_model_choice: Option<ModelsByFeature>,
    ) -> Self {
        Self {
            uid,
            name,
            color: None,
            invite_link: Default::default(),
            members: members.unwrap_or_default(),
            pending_email_invites: Default::default(),
            invite_link_domain_restrictions: Default::default(),
            billing_metadata: billing_metadata.unwrap_or_default(),
            stripe_customer_id: Default::default(),
            settings: settings.unwrap_or_default(),
            feature_model_choice: feature_model_choice.unwrap_or_default(),
            is_eligible_for_discovery: false,
            has_billing_history: false,
            visibility: TeamVisibility::default(),
        }
    }

    fn get_member_by_email(&self, email: &str) -> Option<&TeamMember> {
        self.members.iter().find(|member| member.email == email)
    }

    pub fn has_owner_permissions(&self, user_email: &str) -> bool {
        self.get_member_by_email(user_email)
            .is_some_and(|member| member.role.is_owner())
    }

    pub fn is_multi_admin_enabled(&self) -> bool {
        self.billing_metadata
            .tier
            .multi_admin_policy
            .is_some_and(|policy| policy.enabled)
    }

    pub fn has_admin_permissions(&self, user_email: &str) -> bool {
        self.get_member_by_email(user_email).is_some_and(|member| {
            member.role.is_owner()
                || (member.role == MembershipRole::Admin && self.is_multi_admin_enabled())
        })
    }

    pub fn get_delete_disabled_reason(
        &self,
        current_user_email: &str,
        remaining_workspace_and_team_credits: i32,
    ) -> Option<TeamDeleteDisabledReason> {
        if self.members.len() > 1
            || self
                .members
                .first()
                .is_none_or(|m| m.email != current_user_email)
        {
            return Some(TeamDeleteDisabledReason::OtherMembers);
        }
        if self.billing_metadata.is_user_on_paid_plan() {
            return Some(TeamDeleteDisabledReason::ActivePaidSubscription);
        }
        if remaining_workspace_and_team_credits > 0 {
            return Some(TeamDeleteDisabledReason::RemainingBonusCredits);
        }
        None // No reason found, team can be deleted
    }

    pub fn is_custom_llm_enabled(&self) -> bool {
        self.settings.llm_settings.enabled
    }
}
