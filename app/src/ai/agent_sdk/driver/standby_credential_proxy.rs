use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow, bail};
use base64::Engine as _;
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use url::Url;

const CLIENT_TOKEN_PATH: &str = "/internal/credential-proxy/client-token";
const PROXY_CA_PATH: &str = "/_internal/ca";
const CA_DIR: &str = "/tmp/warp-credential-proxy";
const FORWARDER_BIN: &str = "/agent/warp-proxy-forwarder";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const FORWARDER_READY_TIMEOUT: Duration = Duration::from_secs(10);

const PROXY_ENV_NAMES: &[&str] = &[
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "http_proxy",
    "https_proxy",
    "NO_PROXY",
    "no_proxy",
    "SSL_CERT_FILE",
    "CURL_CA_BUNDLE",
    "REQUESTS_CA_BUNDLE",
    "GIT_SSL_CAINFO",
    "AWS_CA_BUNDLE",
    "NODE_EXTRA_CA_CERTS",
];

const SYSTEM_CA_PATHS: &[&str] = &[
    "/etc/ssl/certs/ca-certificates.crt",
    "/etc/pki/tls/certs/ca-bundle.crt",
    "/etc/ssl/ca-bundle.pem",
    "/etc/ssl/cert.pem",
];

#[derive(Default)]
pub(crate) struct StandbyProxyHandle {
    child: Option<Child>,
}

impl StandbyProxyHandle {
    pub(crate) fn teardown(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for StandbyProxyHandle {
    fn drop(&mut self) {
        self.teardown();
    }
}

#[derive(Deserialize)]
struct ClientTokenResponse {
    token: String,
    #[serde(default)]
    ca_fingerprints: Vec<String>,
}

/// Reports whether this standby runtime has the prerequisites to bootstrap a credential proxy.
pub(crate) fn standby_credential_proxy_supported() -> bool {
    if parse_self_hosted_proxy_url().is_some() {
        return true;
    }
    if std::env::var("WARP_CREDENTIAL_PROXY_ENABLED").as_deref() == Ok("1") {
        return is_executable_file(Path::new(FORWARDER_BIN));
    }
    false
}

/// Removes credential proxy variables so non-proxied runs do not inherit standby proxy settings.
pub(crate) fn clear_credential_proxy_env(env: &mut HashMap<String, String>) {
    for name in PROXY_ENV_NAMES {
        env.remove(*name);
    }
}

/// Bootstraps credential proxy environment variables for either standby warmup or an execution.
pub(crate) async fn bootstrap_credential_proxy(
    server_root_url: &str,
    api_key: &str,
    is_standby: bool,
) -> Result<(HashMap<String, String>, StandbyProxyHandle)> {
    if let Some(proxy_url) = parse_self_hosted_proxy_url() {
        let env = bootstrap_self_hosted(server_root_url, api_key, &proxy_url).await?;
        return Ok((env, StandbyProxyHandle::default()));
    }
    if std::env::var("WARP_CREDENTIAL_PROXY_ENABLED").as_deref() == Ok("1") {
        return bootstrap_namespace_forwarder(server_root_url, api_key, is_standby).await;
    }
    bail!("Credential proxy is required but neither self-hosted nor managed proxy is configured")
}

fn parse_self_hosted_proxy_url() -> Option<Url> {
    let raw = std::env::var("WARP_CREDENTIAL_PROXY_URL").ok()?;
    parse_proxy_url(&raw)
}

fn parse_proxy_url(raw: &str) -> Option<Url> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed = Url::parse(trimmed).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    if parsed.host_str().is_none() || !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    if (parsed.path() != "" && parsed.path() != "/")
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return None;
    }
    Some(parsed)
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

async fn bootstrap_self_hosted(
    server_root_url: &str,
    api_key: &str,
    proxy_url: &Url,
) -> Result<HashMap<String, String>> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(REQUEST_TIMEOUT)
        .build()
        .context("Failed to build credential proxy HTTP client")?;

    let token_endpoint = format!(
        "{}{CLIENT_TOKEN_PATH}",
        server_root_url.trim_end_matches('/')
    );
    let resp = client
        .post(&token_endpoint)
        .bearer_auth(api_key)
        .send()
        .await
        .context("Failed to request credential proxy client token")?;
    if !resp.status().is_success() {
        bail!(
            "Credential proxy client-token request failed with status {}",
            resp.status()
        );
    }
    let token_resp: ClientTokenResponse = resp
        .json()
        .await
        .context("Failed to decode credential proxy client-token response")?;
    if token_resp.token.is_empty() || token_resp.ca_fingerprints.is_empty() {
        bail!("Incomplete credential proxy client-token response");
    }

    let ca_endpoint = format!(
        "{}{PROXY_CA_PATH}",
        proxy_url.as_str().trim_end_matches('/')
    );
    let ca_resp = client
        .get(&ca_endpoint)
        .send()
        .await
        .context("Failed to fetch self-hosted credential proxy CA")?;
    if !ca_resp.status().is_success() {
        bail!(
            "Credential proxy CA request failed with status {}",
            ca_resp.status()
        );
    }
    let ca_pem = ca_resp
        .text()
        .await
        .context("Failed to read credential proxy CA body")?;
    verify_ca_pem_fingerprint(&ca_pem, &token_resp.ca_fingerprints)?;

    let combined_ca = write_combined_ca_bundle(Path::new(CA_DIR), &ca_pem)?;
    build_self_hosted_proxy_env(proxy_url, &token_resp.token, server_root_url, &combined_ca)
}

async fn bootstrap_namespace_forwarder(
    server_root_url: &str,
    api_key: &str,
    is_standby: bool,
) -> Result<(HashMap<String, String>, StandbyProxyHandle)> {
    let ready_name = if is_standby {
        "standby-ready.env"
    } else {
        "execution-ready.env"
    };
    let ready_file = Path::new(CA_DIR).join(ready_name);
    let _ = fs::remove_file(&ready_file);
    let workload_header = if is_standby {
        "X-Warp-Prewarmed-Sandbox-Workload-Token"
    } else {
        "X-Warp-Ambient-Workload-Token"
    };

    let mut cmd = Command::new(FORWARDER_BIN);
    cmd.arg("--ready-file")
        .arg(&ready_file)
        .arg("--workload-token-header")
        .arg(workload_header)
        .env("WARP_SERVER_URL", server_root_url)
        .env("WARP_API_KEY", api_key)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    let mut child = cmd
        .spawn()
        .with_context(|| format!("Failed to spawn {FORWARDER_BIN}"))?;

    let deadline = Instant::now() + FORWARDER_READY_TIMEOUT;
    while !ready_file.exists() {
        if let Some(status) = child.try_wait()? {
            bail!("warp-proxy-forwarder exited early with status {status}");
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("Timed out waiting for warp-proxy-forwarder readiness");
        }
        warpui::r#async::Timer::after(Duration::from_millis(50)).await;
    }

    let raw = fs::read_to_string(&ready_file)
        .context("Failed to read warp-proxy-forwarder ready env file")?;
    let env = parse_forwarder_ready_env(&raw)?;
    Ok((env, StandbyProxyHandle { child: Some(child) }))
}

fn verify_ca_pem_fingerprint(ca_pem: &str, allowed_fingerprints: &[String]) -> Result<()> {
    let b64: String = ca_pem
        .lines()
        .filter(|line| {
            let trimmed = line.trim();
            !trimmed.is_empty() && !trimmed.starts_with("-----")
        })
        .collect();
    let der = base64::engine::general_purpose::STANDARD
        .decode(b64.as_bytes())
        .context("Invalid PEM certificate from credential proxy")?;
    let digest = hex::encode(Sha256::digest(&der));
    if allowed_fingerprints
        .iter()
        .any(|expected| expected.eq_ignore_ascii_case(&digest))
    {
        return Ok(());
    }
    bail!("Credential proxy CA fingerprint did not match server-authorized fingerprints")
}

fn write_combined_ca_bundle(ca_dir: &Path, ca_pem: &str) -> Result<PathBuf> {
    fs::create_dir_all(ca_dir).context("Failed to create credential proxy CA directory")?;
    let proxy_ca_path = ca_dir.join("proxy-ca.pem");
    fs::write(&proxy_ca_path, ca_pem).context("Failed to write proxy CA PEM")?;

    let mut combined = String::new();
    for sys_path in SYSTEM_CA_PATHS {
        if let Ok(contents) = fs::read_to_string(sys_path)
            && !contents.is_empty()
        {
            combined.push_str(&contents);
            if !combined.ends_with('\n') {
                combined.push('\n');
            }
            break;
        }
    }
    combined.push_str(ca_pem);
    if !combined.ends_with('\n') {
        combined.push('\n');
    }
    let combined_path = ca_dir.join("combined-ca.pem");
    fs::write(&combined_path, combined).context("Failed to write combined CA bundle")?;
    Ok(combined_path)
}

fn build_self_hosted_proxy_env(
    proxy_url: &Url,
    token: &str,
    server_root_url: &str,
    combined_ca: &Path,
) -> Result<HashMap<String, String>> {
    let mut authed = proxy_url.clone();
    authed
        .set_username("warp")
        .map_err(|_| anyhow!("Failed to set credential proxy username"))?;
    authed
        .set_password(Some(token))
        .map_err(|_| anyhow!("Failed to set credential proxy token"))?;
    let authed_str = authed.to_string().trim_end_matches('/').to_owned();

    let mut no_proxy = vec![
        "localhost".to_owned(),
        "127.0.0.1".to_owned(),
        "::1".to_owned(),
    ];
    if let Ok(parsed) = Url::parse(server_root_url)
        && let Some(host) = parsed.host_str()
    {
        no_proxy.push(host.to_owned());
    }
    if let Some(host) = proxy_url.host_str() {
        no_proxy.push(host.to_owned());
    }
    let no_proxy_val = no_proxy.join(",");
    let ca_str = combined_ca.to_string_lossy().into_owned();

    Ok(HashMap::from([
        ("HTTP_PROXY".into(), authed_str.clone()),
        ("HTTPS_PROXY".into(), authed_str.clone()),
        ("http_proxy".into(), authed_str.clone()),
        ("https_proxy".into(), authed_str),
        ("NO_PROXY".into(), no_proxy_val.clone()),
        ("no_proxy".into(), no_proxy_val),
        ("SSL_CERT_FILE".into(), ca_str.clone()),
        ("CURL_CA_BUNDLE".into(), ca_str.clone()),
        ("REQUESTS_CA_BUNDLE".into(), ca_str.clone()),
        ("GIT_SSL_CAINFO".into(), ca_str.clone()),
        ("AWS_CA_BUNDLE".into(), ca_str.clone()),
        ("NODE_EXTRA_CA_CERTS".into(), ca_str),
    ]))
}

fn parse_forwarder_ready_env(raw: &str) -> Result<HashMap<String, String>> {
    let mut env = HashMap::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix("export ") else {
            continue;
        };
        let Some((key, val)) = rest.split_once('=') else {
            continue;
        };
        let unquoted = val
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .unwrap_or(val);
        env.insert(key.to_owned(), unquoted.to_owned());
    }
    if !env.contains_key("HTTPS_PROXY") {
        bail!("warp-proxy-forwarder ready env missing HTTPS_PROXY");
    }
    Ok(env)
}

#[cfg(test)]
mod tests {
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
}
