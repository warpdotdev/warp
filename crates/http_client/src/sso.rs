use reqwest::Url;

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

/// Builds the browser sign-in URL for desktop SSO re-authentication.
///
/// When `organization_id` is a valid WorkOS organization ID, targets `/auth/sso/start` with a
/// `redirectUrl` pointing back to `/logged_in/remote` carrying `scheme` and `state`. Otherwise
/// falls back to the standard desktop `/login/remote` URL.
pub fn build_sso_sign_in_url(
    server_root_url: &str,
    url_scheme: &str,
    state: &str,
    organization_id: Option<&str>,
) -> String {
    if let Some(org_id) = organization_id.filter(|id| is_valid_sso_organization_id(id))
        && let Ok(mut landing) = Url::parse(server_root_url)
        && let Ok(mut start) = Url::parse(server_root_url)
    {
        landing.set_path("/logged_in/remote");
        landing.set_query(None);
        landing.set_fragment(None);
        landing
            .query_pairs_mut()
            .append_pair("scheme", url_scheme)
            .append_pair("state", state);

        start.set_path("/auth/sso/start");
        start.set_query(None);
        start.set_fragment(None);
        start
            .query_pairs_mut()
            .append_pair("org", org_id)
            .append_pair("redirectUrl", landing.as_str());
        return start.to_string();
    }

    if let Ok(mut fallback) = Url::parse(server_root_url) {
        fallback.set_path("/login/remote");
        fallback.set_query(None);
        fallback.set_fragment(None);
        fallback
            .query_pairs_mut()
            .append_pair("scheme", url_scheme)
            .append_pair("state", state);
        return fallback.to_string();
    }

    format!(
        "{}/login/remote?scheme={}&state={}",
        server_root_url.trim_end_matches('/'),
        url_scheme,
        state,
    )
}

#[cfg(test)]
#[path = "sso_tests.rs"]
mod tests;
