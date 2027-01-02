use cloud_objects::cloud_object::{
    CloudObjectGuest, CloudObjectMetadata, CloudObjectPermissions, GenericStringObjectFormat,
    JsonObjectType, ObjectIdType, ObjectType, Owner, ServerObjectContainer,
};
use cloud_objects::drive::sharing::{
    LinkSharingSubjectType, SharingAccessLevel, Subject, TeamKind, UserKind,
};
use cloud_objects::ids::{ServerId, SyncId};
use diesel::SqliteConnection;
use diesel::prelude::*;
use diesel_migrations::MigrationHarness;
use lazy_static::lazy_static;
use persistence::schema::generic_string_objects::dsl as content;
use persistence::schema::object_metadata::dsl as metadata;
use persistence::schema::object_permissions::dsl as permissions;
use session_sharing_protocol::common::{InputReplicaId, ProfileData};
use warp_server_auth::user_uid::UserUid;

use super::{
    GenericStringObjectPersistenceData, delete_cloud_object, read_generic_string_object_rows,
    upsert_generic_string_objects,
};

#[test]
fn test_roundtrip_guests() {
    let guests = vec![
        CloudObjectGuest {
            subject: Subject::User(UserKind::Account(UserUid::new("firebase_uid"))),
            access_level: SharingAccessLevel::Edit,
            source: None,
        },
        CloudObjectGuest {
            subject: Subject::PendingUser {
                email: Some("pending@warp.dev".to_string()),
            },
            access_level: SharingAccessLevel::View,
            source: Some(ServerObjectContainer::Folder {
                folder_uid: 123.into(),
            }),
        },
        CloudObjectGuest {
            subject: Subject::Team(TeamKind::Team {
                team_uid: ServerId::from(99),
            }),
            access_level: SharingAccessLevel::Edit,
            source: None,
        },
    ];

    let encoded = super::encode_guests(&guests).expect("encode should succeed");
    let decoded = super::decode_guests(&encoded).expect("decode should succeed");

    assert_eq!(guests, decoded);
}

lazy_static! {
    /// By construction, [`CloudObjectGuest`] only accepts `'static`-lifetime [`Subject`]s.
    ///
    /// In most cases, this would prevent persisting a shared session subject, but we work around
    /// it here for completeness;
    static ref PROFILE_DATA: ProfileData = ProfileData {
        firebase_uid: "2YP93GScglXJMdEr2Id12dI7HCG3".to_string(),
        display_name: "Some User".to_string(),
        photo_url: Some("http://example.com/some-image".to_string()),
        email: Some("user@warp.dev".to_string()),
        input_replica_id: InputReplicaId::from("some-id".to_string()),
    };
}

#[test]
fn test_fail_unsupported_subjects() {
    let result = super::encode_guests(&[CloudObjectGuest {
        subject: Subject::AnyoneWithLink(LinkSharingSubjectType::Anyone),
        access_level: SharingAccessLevel::View,
        source: None,
    }]);
    assert!(result.is_err());

    let result = super::encode_guests(&[CloudObjectGuest {
        subject: Subject::User(UserKind::SharedSessionParticipant(PROFILE_DATA.clone())),
        access_level: SharingAccessLevel::View,
        source: None,
    }]);
    assert!(result.is_err());
}

fn test_connection() -> SqliteConnection {
    let mut conn = SqliteConnection::establish(":memory:").expect("in-memory database should open");
    conn.run_pending_migrations(persistence::MIGRATIONS)
        .expect("migrations should run");
    conn
}

fn insert_content_row(conn: &mut SqliteConnection, value: &str) -> i32 {
    diesel::insert_into(content::generic_string_objects)
        .values(content::data.eq(value))
        .execute(conn)
        .expect("content row should insert");
    content::generic_string_objects
        .select(content::id)
        .order(content::id.desc())
        .first(conn)
        .expect("content row id should load")
}

/// Mirrors the duplicate produced when a server insert races the client-id ack: two metadata rows
/// sharing one server id.
fn insert_metadata_row(
    conn: &mut SqliteConnection,
    content_id: i32,
    server_id: &str,
    client_id: Option<&str>,
) -> i32 {
    let object_type = ObjectType::GenericStringObject(GenericStringObjectFormat::Json(
        JsonObjectType::Preference,
    ))
    .sqlite_object_type_as_str()
    .into_owned();
    diesel::insert_into(metadata::object_metadata)
        .values((
            metadata::is_pending.eq(false),
            metadata::object_type.eq(object_type),
            metadata::shareable_object_id.eq(content_id),
            metadata::retry_count.eq(0),
            metadata::is_welcome_object.eq(false),
            metadata::server_id.eq(Some(server_id)),
            metadata::client_id.eq(client_id.map(str::to_owned)),
        ))
        .execute(conn)
        .expect("metadata row should insert");
    metadata::object_metadata
        .select(metadata::id)
        .order(metadata::id.desc())
        .first(conn)
        .expect("metadata row id should load")
}

fn insert_permissions_row(conn: &mut SqliteConnection, metadata_id: i32, subject_uid: &str) {
    diesel::insert_into(permissions::object_permissions)
        .values((
            permissions::object_metadata_id.eq(metadata_id),
            permissions::subject_type.eq("USER"),
            permissions::subject_id.eq(Some(subject_uid)),
            permissions::subject_uid.eq(subject_uid),
        ))
        .execute(conn)
        .expect("permissions row should insert");
}

#[test]
fn upsert_writes_content_to_every_row_sharing_a_server_id() {
    warp_features::mark_initialized();
    let mut conn = test_connection();
    let sync_id = SyncId::ServerId(ServerId::from_string_lossy("duplicate-cloud-object"));
    let hashed = sync_id.sqlite_uid_hash(ObjectIdType::GenericStringObject);

    let client_content_id = insert_content_row(&mut conn, "stale-client");
    let server_content_id = insert_content_row(&mut conn, "stale-server");
    let client_metadata_id =
        insert_metadata_row(&mut conn, client_content_id, &hashed, Some("client-hash"));
    let server_metadata_id = insert_metadata_row(&mut conn, server_content_id, &hashed, None);
    insert_permissions_row(&mut conn, client_metadata_id, "stale-user");
    insert_permissions_row(&mut conn, server_metadata_id, "stale-user");

    let mut updated_permissions = CloudObjectPermissions::mock_personal();
    updated_permissions.owner = Owner::Team {
        team_uid: ServerId::from_string_lossy("fresh-team-permissions"),
    };

    upsert_generic_string_objects(
        &mut conn,
        vec![GenericStringObjectPersistenceData {
            id: sync_id,
            format: GenericStringObjectFormat::Json(JsonObjectType::Preference),
            metadata: CloudObjectMetadata::mock(),
            permissions: updated_permissions,
            data: "fresh".to_string(),
        }],
    )
    .expect("upsert should succeed");

    let rows = read_generic_string_object_rows(&mut conn).expect("rows should load");
    assert_eq!(
        rows.len(),
        2,
        "upsert leaves duplicate rows for the dedupe path"
    );
    assert!(
        rows.iter().all(|row| row.data == "fresh"),
        "every row must receive the new content, got {:?}",
        rows.iter().map(|row| row.data.as_str()).collect::<Vec<_>>()
    );
    let subject_uids: Vec<String> = permissions::object_permissions
        .select(permissions::subject_uid)
        .load(&mut conn)
        .expect("permissions rows should load");
    assert_eq!(
        subject_uids,
        vec!["fresh-team-permissions", "fresh-team-permissions"],
        "every duplicate metadata row must receive updated permissions"
    );
}

#[test]
fn delete_removes_every_row_sharing_a_server_id() {
    warp_features::mark_initialized();
    let mut conn = test_connection();
    let sync_id = SyncId::ServerId(ServerId::from_string_lossy("duplicate-cloud-object"));
    let hashed = sync_id.sqlite_uid_hash(ObjectIdType::GenericStringObject);

    let client_content_id = insert_content_row(&mut conn, "stale-client");
    let server_content_id = insert_content_row(&mut conn, "stale-server");
    insert_metadata_row(&mut conn, client_content_id, &hashed, Some("client-hash"));
    insert_metadata_row(&mut conn, server_content_id, &hashed, None);

    delete_cloud_object(
        &mut conn,
        sync_id,
        ObjectIdType::GenericStringObject,
        Box::new(super::delete_generic_string_object),
    )
    .expect("delete should succeed");

    let content_rows = read_generic_string_object_rows(&mut conn).expect("rows should load");
    assert_eq!(content_rows.len(), 0, "every content row must be deleted");
    let metadata_rows: i64 = metadata::object_metadata
        .count()
        .get_result(&mut conn)
        .expect("metadata count should load");
    assert_eq!(metadata_rows, 0, "every metadata row must be deleted");
}
