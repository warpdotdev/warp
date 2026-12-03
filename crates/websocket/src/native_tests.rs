use rustls::NamedGroup;

/// Warp's TLS connections should lead with the hybrid post-quantum key
/// exchange, so traffic recorded today can't be decrypted later by a quantum
/// computer. That holds only while rustls is built with its `aws_lc_rs` and
/// `prefer-post-quantum` features (see the workspace Cargo.toml). If a second
/// provider such as `ring` were enabled, `ClientConfig::builder()` would panic
/// here instead. `CLIENT_CONFIG` gets its provider the same way.
#[test]
fn tls_client_prefers_post_quantum_key_exchange() {
    let config = rustls::ClientConfig::builder()
        .with_root_certificates(rustls::RootCertStore::empty())
        .with_no_client_auth();
    let groups: Vec<NamedGroup> = config
        .crypto_provider()
        .kx_groups
        .iter()
        .map(|group| group.name())
        .collect();

    assert_eq!(
        groups.first(),
        Some(&NamedGroup::X25519MLKEM768),
        "key exchange groups in preference order: {groups:?}"
    );
}
