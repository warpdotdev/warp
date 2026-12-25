use cloud_object_client::ObjectActionType;
pub use warp_workspaces::object_action_history::object_action_history_from_gql;

pub fn action_type_to_gql_action_type(
    action: ObjectActionType,
) -> warp_graphql::object_actions::ActionType {
    match action {
        ObjectActionType::Execute => warp_graphql::object_actions::ActionType::Executed,
    }
}
