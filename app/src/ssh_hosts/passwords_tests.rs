use super::*;

#[test]
fn storage_key_uses_safe_ids_as_is() {
    assert_eq!(
        storage_key("0f8fad5b-d9cb-469f-a165-70867728950e"),
        "SshHostPassword-0f8fad5b-d9cb-469f-a165-70867728950e"
    );
}

#[test]
fn storage_key_encodes_ids_that_could_escape_a_file_name() {
    assert_eq!(storage_key(r"..\x"), "SshHostPassword-x2e2e5c78");
    assert_eq!(storage_key(""), "SshHostPassword-x");
    assert_ne!(storage_key("a/b"), storage_key("a_b"));
}
