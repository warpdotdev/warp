use warp_graphql_schema::schema;

use super::object::ObjectMetadata;
use super::object_permissions::ObjectPermissions;

#[derive(cynic::QueryFragment, Debug, Clone)]
pub struct Workflow {
    pub data: String,
    pub metadata: ObjectMetadata,
    pub permissions: ObjectPermissions,
}
