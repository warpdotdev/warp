use std::collections::HashMap;
use std::io;
use std::sync::Arc;

use http::{HeaderName, HeaderValue};
use http_client::iap::{IAP_OPT_IN_HEADER, IAP_PROXY_AUTH_HEADER};
use rmcp::transport::AuthError;
use rmcp::transport::auth::{
    OAuthHttpClient, OAuthHttpClientFuture, OAuthHttpRedirectPolicy, OAuthHttpRequest,
    default_oauth_http_client,
};
use url::{Origin, Url};

use crate::refreshable_headers::RefreshableHeaders;

impl IapOAuthHttpClient {
    pub(super) fn new(
        resource_url: &Url,
        configured_headers: &HashMap<String, String>,
        refreshable_headers: Option<&RefreshableHeaders>,
    ) -> Result<Option<Self>, AuthError> {
        let headers = match refreshable_headers {
            Some(headers) => headers.applied_to(configured_headers).0,
            None => configured_headers.clone(),
        };
        if !headers.keys().any(|name| is_iap_header(name)) {
            return Ok(None);
        }

        Ok(Some(Self {
            origin: resource_url.origin(),
            configured_headers: configured_headers.clone(),
            refreshable_headers: refreshable_headers.cloned(),
            inner: Arc::new(default_oauth_http_client()?),
        }))
    }
}

fn is_iap_header(name: &str) -> bool {
    name.eq_ignore_ascii_case(IAP_OPT_IN_HEADER) || name.eq_ignore_ascii_case(IAP_PROXY_AUTH_HEADER)
}

pub(super) struct IapOAuthHttpClient {
    origin: Origin,
    configured_headers: HashMap<String, String>,
    refreshable_headers: Option<RefreshableHeaders>,
    inner: Arc<dyn OAuthHttpClient>,
}

impl OAuthHttpClient for IapOAuthHttpClient {
    fn execute(&self, mut request: OAuthHttpRequest) -> OAuthHttpClientFuture<'_> {
        Box::pin(async move {
            let url = Url::parse(&request.request.uri().to_string())?;
            // Discovery cannot grant a different origin access to staging's IAP credentials.
            if url.origin() != self.origin {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "IAP OAuth requests must stay on the MCP resource origin",
                )
                .into());
            }

            let headers = match &self.refreshable_headers {
                Some(headers) => headers.applied_to(&self.configured_headers).0,
                None => self.configured_headers.clone(),
            };
            for (name, value) in headers.iter().filter(|(name, _)| is_iap_header(name)) {
                let name = HeaderName::from_bytes(name.as_bytes())?;
                let mut value = HeaderValue::from_str(value)?;
                value.set_sensitive(true);
                request.request.headers_mut().insert(name, value);
            }
            // Automatic redirects would bypass the origin check and could forward IAP credentials.
            request.redirect_policy = OAuthHttpRedirectPolicy::Stop;
            self.inner.execute(request).await
        })
    }
}

#[cfg(test)]
#[path = "iap_tests.rs"]
mod tests;
