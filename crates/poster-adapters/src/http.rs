//! Shared HTTP plumbing: client construction, SSRF guard, bounded downloads, retries.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::{Client, RequestBuilder, Response, StatusCode};
use serde::Deserialize;
use tracing::debug;
use url::Url;

use crate::BoxError;

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HttpConfig {
    pub timeout_secs: u64,
    pub connect_timeout_secs: u64,
    pub user_agent: String,
    pub retries: u32,
    /// Refuse to connect to loopback / private / link-local addresses. Keep this on for any
    /// client that fetches user supplied URLs (photos).
    pub block_private_networks: bool,
}

impl Default for HttpConfig {
    fn default() -> Self {
        Self {
            timeout_secs: 20,
            connect_timeout_secs: 5,
            user_agent: concat!("event-poster-engine/", env!("CARGO_PKG_VERSION")).to_owned(),
            retries: 2,
            block_private_networks: true,
        }
    }
}

/// A reqwest client paired with its retry/SSRF policy.
#[derive(Clone)]
pub struct HttpClient {
    pub(crate) inner: Client,
    retries: u32,
    block_private: bool,
}

impl HttpClient {
    pub fn new(cfg: &HttpConfig) -> Result<Self, BoxError> {
        let block_private = cfg.block_private_networks;
        let mut builder = Client::builder()
            .timeout(Duration::from_secs(cfg.timeout_secs))
            .connect_timeout(Duration::from_secs(cfg.connect_timeout_secs))
            .user_agent(&cfg.user_agent)
            .redirect(reqwest::redirect::Policy::custom(move |attempt| {
                if attempt.previous().len() >= 5 {
                    attempt.error("too many redirects")
                } else if block_private && check_literal(attempt.url()).is_err() {
                    attempt.error("redirect to a private network address blocked")
                } else {
                    attempt.follow()
                }
            }));
        if block_private {
            builder = builder.dns_resolver(Arc::new(PublicOnlyResolver));
        }
        Ok(Self { inner: builder.build()?, retries: cfg.retries, block_private })
    }

    /// Validates scheme (http/https) and, when enabled, rejects private IP literals.
    pub fn check_url(&self, raw: &str) -> Result<Url, BoxError> {
        let url = Url::parse(raw).map_err(|e| format!("invalid URL '{raw}': {e}"))?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(format!("unsupported URL scheme '{}'", url.scheme()).into());
        }
        if self.block_private {
            check_literal(&url)?;
        }
        Ok(url)
    }

    pub fn get(&self, url: Url) -> RequestBuilder {
        self.inner.get(url)
    }

    pub fn post(&self, url: Url) -> RequestBuilder {
        self.inner.post(url)
    }

    /// The same client without automatic retries, for callers with their own retry policy.
    pub fn without_retries(&self) -> Self {
        Self { retries: 0, ..self.clone() }
    }

    /// Sends the request, retrying on connect/timeout errors, 429 and 5xx with backoff.
    pub async fn send(&self, req: RequestBuilder) -> Result<Response, BoxError> {
        let mut attempt = 0;
        loop {
            let this = req.try_clone().ok_or("request body is not cloneable")?;
            let retryable = match this.send().await {
                Ok(resp) if resp.status() == StatusCode::TOO_MANY_REQUESTS || resp.status().is_server_error() => {
                    if attempt >= self.retries {
                        return Ok(resp);
                    }
                    format!("status {}", resp.status())
                }
                Ok(resp) => return Ok(resp),
                Err(e) if (e.is_timeout() || e.is_connect()) && attempt < self.retries => e.to_string(),
                Err(e) => return Err(e.into()),
            };
            attempt += 1;
            let delay = Duration::from_millis(250 * 2u64.pow(attempt));
            debug!(attempt, ?delay, reason = %retryable, "retrying request");
            tokio::time::sleep(delay).await;
        }
    }

    /// GET a URL and read at most `max_bytes` of the body.
    pub async fn download(&self, url: Url, max_bytes: usize) -> Result<(Vec<u8>, Option<String>), BoxError> {
        let resp = self.send(self.get(url.clone())).await?;
        if !resp.status().is_success() {
            return Err(format!("GET {url} returned {}", resp.status()).into());
        }
        read_limited(resp, max_bytes).await
    }
}

pub(crate) async fn read_limited(mut resp: Response, max_bytes: usize) -> Result<(Vec<u8>, Option<String>), BoxError> {
    if resp.content_length().is_some_and(|len| len as usize > max_bytes) {
        return Err(format!("response larger than {max_bytes} bytes").into());
    }
    let content_type =
        resp.headers().get(reqwest::header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).map(str::to_owned);
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        if body.len() + chunk.len() > max_bytes {
            return Err(format!("response larger than {max_bytes} bytes").into());
        }
        body.extend_from_slice(&chunk);
    }
    Ok((body, content_type))
}

fn check_literal(url: &Url) -> Result<(), BoxError> {
    match url.host() {
        Some(url::Host::Ipv4(ip)) if !is_public(IpAddr::V4(ip)) => Err(format!("address {ip} is not public").into()),
        Some(url::Host::Ipv6(ip)) if !is_public(IpAddr::V6(ip)) => Err(format!("address {ip} is not public").into()),
        Some(url::Host::Domain(d)) if d.eq_ignore_ascii_case("localhost") || d.ends_with(".localhost") => {
            Err("localhost is not allowed".into())
        }
        None => Err("URL has no host".into()),
        _ => Ok(()),
    }
}

/// Returns true for globally routable addresses.
pub fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_documentation()
                || v4.is_unspecified()
                || v4.is_multicast()
                || o[0] == 0
                || (o[0] == 100 && (64..128).contains(&o[1])) // CGNAT
                || (o[0] == 192 && o[1] == 0 && o[2] == 0)
                || (o[0] == 198 && (18..20).contains(&o[1]))
                || o[0] >= 240)
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public(IpAddr::V4(v4));
            }
            let seg0 = v6.segments()[0];
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (seg0 & 0xfe00) == 0xfc00 // unique local
                || (seg0 & 0xffc0) == 0xfe80 // link local
                || seg0 == 0x2001 && v6.segments()[1] == 0x0db8)
        }
    }
}

/// DNS resolver that drops non-public addresses, defeating DNS-based SSRF (incl. rebinding,
/// since the filtered addresses are the ones actually connected to).
struct PublicOnlyResolver;

impl Resolve for PublicOnlyResolver {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            let host = name.as_str().to_owned();
            let addrs: Vec<SocketAddr> =
                tokio::net::lookup_host((host.as_str(), 0)).await?.filter(|a| is_public(a.ip())).collect();
            if addrs.is_empty() {
                return Err(format!("'{host}' does not resolve to a public address").into());
            }
            Ok(Box::new(addrs.into_iter()) as Addrs)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_addresses() {
        for private in [
            "127.0.0.1",
            "10.1.2.3",
            "192.168.0.1",
            "169.254.169.254",
            "100.64.0.1",
            "::1",
            "fd00::1",
            "fe80::1",
            "::ffff:10.0.0.1",
        ] {
            assert!(!is_public(private.parse().unwrap()), "{private}");
        }
        for public in ["8.8.8.8", "151.101.1.1", "2606:4700::1111"] {
            assert!(is_public(public.parse().unwrap()), "{public}");
        }
    }

    #[test]
    fn check_url_rejects_bad_targets() {
        let c = HttpClient::new(&HttpConfig::default()).unwrap();
        assert!(c.check_url("ftp://example.com/a").is_err());
        assert!(c.check_url("http://169.254.169.254/latest/meta-data").is_err());
        assert!(c.check_url("http://localhost:8080/").is_err());
        assert!(c.check_url("https://example.com/a.png").is_ok());
    }
}
