use std::collections::BTreeSet;

use reqwest::Response;
use reqwest::header::HeaderMap;
use serde::Deserialize;
use serde_json::Value;

pub(super) fn rejection_codes(errors: &[Value]) -> BTreeSet<&'static str> {
    const KNOWN_CODES: [&str; 7] = [
        "FORBIDDEN",
        "INSUFFICIENT_SCOPES",
        "RATE_LIMITED",
        "NOT_FOUND",
        "UNPROCESSABLE",
        "GRAPHQL_VALIDATION_FAILED",
        "VALIDATION_FAILED",
    ];
    errors
        .iter()
        .map(|error| {
            ["/type", "/code", "/extensions/code"]
                .into_iter()
                .filter_map(|path| error.pointer(path).and_then(Value::as_str))
                .find_map(|code| KNOWN_CODES.into_iter().find(|known| *known == code))
                .unwrap_or("UNKNOWN")
        })
        .collect()
}

pub(super) fn describe_rejection(summary: &str, codes: BTreeSet<&str>) -> String {
    if codes.is_empty() {
        summary.to_owned()
    } else {
        let codes = codes.into_iter().collect::<Vec<_>>().join(", ");
        format!("{summary}; GitHub error codes: {codes}")
    }
}

pub(super) async fn http_error_codes(mut response: Response) -> BTreeSet<&'static str> {
    #[derive(Deserialize)]
    struct ErrorBody {
        message: Option<String>,
        #[serde(default)]
        errors: Value,
    }

    const MAX_ERROR_BYTES: usize = 8 * 1024;
    let mut body = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) if chunk.len() <= MAX_ERROR_BYTES - body.len() => {
                body.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Ok(Some(_)) | Err(_) => return BTreeSet::new(),
        }
    }

    let Ok(error) = serde_json::from_slice::<ErrorBody>(&body) else {
        return BTreeSet::new();
    };
    let mut codes = error
        .errors
        .as_array()
        .map_or_else(BTreeSet::new, |errors| rejection_codes(errors));
    match error.message.as_deref() {
        Some(
            "Resource not accessible by integration"
            | "Resource not accessible by personal access token",
        ) => {
            codes.insert("FORBIDDEN");
        }
        Some(message) if message.starts_with("API rate limit exceeded") => {
            codes.insert("RATE_LIMITED");
        }
        Some(message) if message.starts_with("You have exceeded a secondary rate limit") => {
            codes.insert("SECONDARY_RATE_LIMITED");
        }
        Some(_) | None => {}
    }
    codes
}

fn accepted_permissions(value: &str) -> Option<String> {
    if value.len() > 256 {
        return None;
    }
    let groups = value
        .split(';')
        .map(|group| {
            group
                .split(',')
                .map(|permission| {
                    let (name, level) = permission.trim().split_once('=')?;
                    if !matches!(
                        name,
                        "administration"
                            | "contents"
                            | "issues"
                            | "metadata"
                            | "pull_requests"
                            | "workflows"
                    ) || !matches!(level, "read" | "write" | "admin")
                    {
                        return None;
                    }
                    Some(permission.trim())
                })
                .collect::<Option<Vec<_>>>()
                .map(|permissions| permissions.join(","))
        })
        .collect::<Option<Vec<_>>>()?;
    Some(groups.join(";"))
}

pub(super) fn response_summary(response: &Response) -> String {
    fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
        headers.get(name)?.to_str().ok()
    }

    let headers = response.headers();
    let mut details = vec![format!("HTTP {}", response.status())];
    if let Some(id) = header(headers, "x-github-request-id").filter(|id| {
        id.len() <= 64
            && id.split(':').count() == 5
            && id
                .split(':')
                .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_hexdigit()))
    }) {
        details.push(format!("x-github-request-id={id}"));
    }
    if let Some(permissions) =
        header(headers, "x-accepted-github-permissions").and_then(accepted_permissions)
    {
        details.push(format!("x-accepted-github-permissions={permissions}"));
    }
    for name in [
        "retry-after",
        "x-ratelimit-limit",
        "x-ratelimit-remaining",
        "x-ratelimit-reset",
    ] {
        if let Some(value) = header(headers, name).and_then(|value| value.parse::<u64>().ok()) {
            details.push(format!("{name}={value}"));
        }
    }
    details.join(", ")
}
