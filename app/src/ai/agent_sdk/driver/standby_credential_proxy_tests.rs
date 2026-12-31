use super::*;

#[test]
fn validates_self_hosted_proxy_url() {
    assert!(parse_proxy_url("http://cred-proxy:3128").is_some());
    assert!(parse_proxy_url("https://proxy.internal:8443/").is_some());
    assert!(parse_proxy_url("http://user:pass@cred-proxy:3128").is_none());
    assert!(parse_proxy_url("ftp://cred-proxy:3128").is_none());
    assert!(parse_proxy_url("http://cred-proxy:3128/path").is_none());
}

#[test]
fn verifies_ca_pem_sha256_fingerprint() {
    let der = b"test-certificate-bytes";
    let pem = format!(
        "-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n",
        base64::engine::general_purpose::STANDARD.encode(der)
    );
    let expected = hex::encode(Sha256::digest(der));
    assert!(verify_ca_pem_fingerprint(&pem, std::slice::from_ref(&expected)).is_ok());
    assert!(verify_ca_pem_fingerprint(&pem, &["00".repeat(32)]).is_err());
}

#[test]
fn clears_proxy_env_vars_for_non_proxied_runs() {
    let mut env = HashMap::from([
        ("HTTPS_PROXY".into(), "http://127.0.0.1:3128".into()),
        ("SSL_CERT_FILE".into(), "/tmp/ca.pem".into()),
        ("KEEP_ME".into(), "yes".into()),
    ]);
    clear_credential_proxy_env(&mut env);
    assert!(!env.contains_key("HTTPS_PROXY"));
    assert!(!env.contains_key("SSL_CERT_FILE"));
    assert_eq!(env.get("KEEP_ME").map(String::as_str), Some("yes"));
}

#[test]
fn parses_forwarder_ready_env_file() {
    let raw = "export HTTPS_PROXY=\"http://127.0.0.1:3128\"\nexport SSL_CERT_FILE=\"/tmp/combined-ca.pem\"\n";
    let env = parse_forwarder_ready_env(raw).unwrap();
    assert_eq!(
        env.get("HTTPS_PROXY").map(String::as_str),
        Some("http://127.0.0.1:3128")
    );
    assert_eq!(
        env.get("SSL_CERT_FILE").map(String::as_str),
        Some("/tmp/combined-ca.pem")
    );
}
