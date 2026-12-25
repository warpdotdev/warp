use cloud_objects::ids::ServerId;
use warpui::{AppContext, SingletonEntity};

use crate::user_workspaces::UserWorkspaces;

#[derive(Default, Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum Space {
    /// The current user's personal drive.
    #[default]
    Personal,
    /// A team that the current user belongs to.
    Team { team_uid: ServerId },
    /// An object shared from a drive the user is not a member of.
    Shared,
}

impl Space {
    pub fn name(&self, app: &AppContext) -> String {
        match self {
            Space::Personal => "Personal".to_string(),
            Space::Team { team_uid, .. } => {
                let user_workspaces = UserWorkspaces::as_ref(app);
                if let Some(team) = user_workspaces.team_from_uid(*team_uid) {
                    team.name.clone()
                } else {
                    "Team".to_string()
                }
            }
            Space::Shared => "Shared with me".to_string(),
        }
    }
}
