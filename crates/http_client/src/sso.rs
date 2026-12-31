/// Response header warp-server sets on 401 responses when an organization enforces SSO.
pub const SSO_REQUIRED_HEADER: &str = "X-Warp-SSO-Required";

/// Returns true when the response is a 401 carrying `X-Warp-SSO-Required`.
pub fn is_sso_required_response(
    status: reqwest::StatusCode,
    headers: &reqwest::header::HeaderMap,
) -> bool {
    status == reqwest::StatusCode::UNAUTHORIZED && headers.contains_key(SSO_REQUIRED_HEADER)
}

#[cfg(test)]
#[path = "sso_tests.rs"]
mod tests;
