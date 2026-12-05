use super::*;

#[test]
fn token_replacement_keeps_a_stable_private_path_and_cleanup_removes_it() {
    let provider = AwsCloudProvider::new(
        &AwsProviderConfig {
            role_arn: "arn:aws:iam::123:role/Test".into(),
        },
        None,
    )
    .unwrap();
    let path = provider.token_file.path().to_owned();
    replace_token_file(&path, "first").unwrap();
    replace_token_file(&path, "second").unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "second");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    futures::executor::block_on(Box::new(provider).cleanup()).unwrap();
    assert!(!path.exists());
}
