/// Response header warp-server sets on 401 responses when an organization enforces SSO.
pub const SSO_REQUIRED_HEADER: &str = "X-Warp-SSO-Required";

/// Maximum suffix length after the `org_` prefix accepted for a WorkOS organization ID.
const MAX_ORG_ID_SUFFIX_LEN: usize = 64;

/// Parsed result of a 401 response carrying the `X-Warp-SSO-Required` header.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SsoRequired {
    /// Validated WorkOS organization ID (`org_[0-9A-Za-z]{1,64}`), or `None` when the header was
    /// present but empty, duplicated, or malformed.
    pub organization_id: Option<String>,
}

/// Returns true when `value` matches `org_[0-9A-Za-z]{1,64}`.
pub fn is_valid_sso_organization_id(value: &str) -> bool {
    let Some(suffix) = value.strip_prefix("org_") else {
        return false;
    };
    !suffix.is_empty()
        && suffix.len() <= MAX_ORG_ID_SUFFIX_LEN
        && suffix.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// Inspects an HTTP response for a 401 carrying `X-Warp-SSO-Required`.
///
/// Returns `None` when the status is not `401` or the header is absent so non-SSO 401 handling is
/// unaffected. When the header is present with an empty, duplicate, or invalid value, returns
/// `Some(SsoRequired { organization_id: None })` so callers fall back to the standard login URL.
pub fn parse_sso_required_response(
    status: reqwest::StatusCode,
    headers: &reqwest::header::HeaderMap,
) -> Option<SsoRequired> {
    if status != reqwest::StatusCode::UNAUTHORIZED {
        return None;
    }

    let mut values = headers.get_all(SSO_REQUIRED_HEADER).iter();
    let first = values.next()?;
    if values.next().is_some() {
        return Some(SsoRequired {
            organization_id: None,
        });
    }

    let organization_id = first
        .to_str()
        .ok()
        .map(str::trim)
        .filter(|value| is_valid_sso_organization_id(value))
        .map(str::to_owned);

    Some(SsoRequired { organization_id })
}

#[cfg(test)]
#[path = "sso_tests.rs"]
mod tests;
