use reqwest::StatusCode;
use reqwest::header::{HeaderMap, HeaderValue};

use super::{
    SSO_REQUIRED_HEADER, SsoRequired, is_valid_sso_organization_id, parse_sso_required_response,
};

#[test]
fn validates_workos_organization_ids() {
    assert!(is_valid_sso_organization_id("org_01ABCxyz123"));
    assert!(is_valid_sso_organization_id("org_a"));
    assert!(is_valid_sso_organization_id(&format!(
        "org_{}",
        "A".repeat(64)
    )));

    assert!(!is_valid_sso_organization_id(""));
    assert!(!is_valid_sso_organization_id("org_"));
    assert!(!is_valid_sso_organization_id("conn_01ABC"));
    assert!(!is_valid_sso_organization_id(&format!(
        "org_{}",
        "A".repeat(65)
    )));
    assert!(!is_valid_sso_organization_id(
        "org_01ABC&redirectUrl=https://evil.example"
    ));
    assert!(!is_valid_sso_organization_id("org_01ABC/path"));
    assert!(!is_valid_sso_organization_id("org_01ABC?foo=bar"));
    assert!(!is_valid_sso_organization_id("org_01ABC-dash"));
    assert!(!is_valid_sso_organization_id("org_01ABC_underscore"));
    assert!(!is_valid_sso_organization_id("org_01ABC space"));
}

#[test]
fn parse_sso_required_response_ignores_absent_header_and_non_401() {
    let empty_headers = HeaderMap::new();
    assert_eq!(
        parse_sso_required_response(StatusCode::UNAUTHORIZED, &empty_headers),
        None
    );

    let mut headers = HeaderMap::new();
    headers.insert(SSO_REQUIRED_HEADER, HeaderValue::from_static("org_01ABC"));
    assert_eq!(
        parse_sso_required_response(StatusCode::FORBIDDEN, &headers),
        None
    );
    assert_eq!(parse_sso_required_response(StatusCode::OK, &headers), None);
}

#[test]
fn parse_sso_required_response_accepts_valid_org_id() {
    let mut headers = HeaderMap::new();
    headers.insert(
        SSO_REQUIRED_HEADER,
        HeaderValue::from_static("org_01HYZ987654321"),
    );

    assert_eq!(
        parse_sso_required_response(StatusCode::UNAUTHORIZED, &headers),
        Some(SsoRequired {
            organization_id: Some("org_01HYZ987654321".to_string()),
        })
    );
}

#[test]
fn parse_sso_required_response_sanitizes_empty_malformed_and_duplicate_headers() {
    for raw in [
        "",
        "   ",
        "org_",
        "not_an_org",
        "org_abc&redirectUrl=https://evil.example",
        "org_abc\r\nInjected: 1",
    ] {
        let mut headers = HeaderMap::new();
        if let Ok(value) = HeaderValue::from_str(raw) {
            headers.insert(SSO_REQUIRED_HEADER, value);
            assert_eq!(
                parse_sso_required_response(StatusCode::UNAUTHORIZED, &headers),
                Some(SsoRequired {
                    organization_id: None,
                }),
                "expected malformed value {raw:?} to sanitize to None"
            );
        }
    }

    let mut duplicate_headers = HeaderMap::new();
    duplicate_headers.append(SSO_REQUIRED_HEADER, HeaderValue::from_static("org_01First"));
    duplicate_headers.append(
        SSO_REQUIRED_HEADER,
        HeaderValue::from_static("org_01Second"),
    );
    assert_eq!(
        parse_sso_required_response(StatusCode::UNAUTHORIZED, &duplicate_headers),
        Some(SsoRequired {
            organization_id: None,
        })
    );
}
