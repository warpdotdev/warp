use reqwest::StatusCode;
use reqwest::header::{HeaderMap, HeaderValue};

use super::{SSO_REQUIRED_HEADER, is_sso_required_response};

#[test]
fn detects_401_with_sso_required_header() {
    let empty_headers = HeaderMap::new();
    assert!(!is_sso_required_response(
        StatusCode::UNAUTHORIZED,
        &empty_headers
    ));

    let mut headers = HeaderMap::new();
    headers.insert(SSO_REQUIRED_HEADER, HeaderValue::from_static("org_01ABC"));
    assert!(is_sso_required_response(StatusCode::UNAUTHORIZED, &headers));
    assert!(!is_sso_required_response(StatusCode::FORBIDDEN, &headers));
    assert!(!is_sso_required_response(StatusCode::OK, &headers));
}
