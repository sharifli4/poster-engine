use std::time::{Duration, Instant};

use async_trait::async_trait;
use poster_core::{Photo, PhotoProvider, Speaker};
use scraper::{Html, Selector};
use tokio::sync::Mutex;
use tracing::{debug, warn};
use url::Url;

use super::{sniff_image, MAX_PHOTO_BYTES};
use crate::http::{read_limited, HttpClient};
use crate::BoxError;

/// LinkedIn's non-standard "request denied" status: returned for unknown/hidden profiles and
/// when a client is being rate limited.
const LINKEDIN_DENIED: u16 = 999;

/// Fetches the public LinkedIn profile page and downloads its `og:image` — the profile photo
/// LinkedIn publishes for link previews (`media.licdn.com/…/profile-displayphoto…`).
///
/// * Requests are serialised and spaced by `min_interval` to stay under LinkedIn's rate limits.
/// * HTTP 999 (throttled) is retried with exponential backoff before giving up.
/// * Members whose profile photo is not public have no `og:image` photo → `Ok(None)`.
pub struct LinkedInPhotoProvider {
    client: HttpClient,
    min_interval: Duration,
    retries_on_denied: u32,
    last_request: Mutex<Option<Instant>>,
    test_origins: Option<(Url, Url)>,
}

impl LinkedInPhotoProvider {
    pub fn new(client: HttpClient) -> Self {
        Self {
            client,
            min_interval: Duration::from_millis(1500),
            retries_on_denied: 2,
            last_request: Mutex::new(None),
            test_origins: None,
        }
    }

    /// Minimum spacing between requests to linkedin.com (default 1.5 s).
    pub fn min_interval(mut self, d: Duration) -> Self {
        self.min_interval = d;
        self
    }

    /// Extra attempts after an HTTP 999 (default 2, backoff 3 s, 6 s, …).
    pub fn retries_on_denied(mut self, n: u32) -> Self {
        self.retries_on_denied = n;
        self
    }

    /// Test hook: serve profile pages and images from local mock origins.
    #[doc(hidden)]
    pub fn with_test_origins(mut self, profiles: Url, images: Url) -> Self {
        self.test_origins = Some((profiles, images));
        self
    }

    fn rewrite(&self, url: Url, image: bool) -> Url {
        match &self.test_origins {
            Some((p, i)) => {
                let origin = if image { i } else { p };
                let mut u = origin.clone();
                u.set_path(url.path());
                u.set_query(url.query());
                u
            }
            None => url,
        }
    }

    async fn throttle(&self) {
        let mut last = self.last_request.lock().await;
        if let Some(prev) = *last {
            let wait = self.min_interval.saturating_sub(prev.elapsed());
            if !wait.is_zero() {
                tokio::time::sleep(wait).await;
            }
        }
        *last = Some(Instant::now());
    }

    async fn fetch_profile_html(&self, profile: &Url) -> Result<String, BoxError> {
        let target = self.rewrite(profile.clone(), false);
        let mut attempt = 0;
        loop {
            self.throttle().await;
            let resp = self
                .client
                .send(
                    self.client
                        .get(target.clone())
                        .header("accept", "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8")
                        .header("accept-language", "en-US,en;q=0.9"),
                )
                .await?;
            let status = resp.status();
            if status.is_success() {
                let (body, _) = read_limited(resp, 4 * 1024 * 1024).await?;
                return Ok(String::from_utf8_lossy(&body).into_owned());
            }
            if status.as_u16() == LINKEDIN_DENIED && attempt < self.retries_on_denied {
                attempt += 1;
                let backoff = Duration::from_secs(3 * 2u64.pow(attempt - 1));
                warn!(%profile, attempt, ?backoff, "LinkedIn returned 999 (throttled or unavailable); retrying");
                tokio::time::sleep(backoff).await;
                continue;
            }
            return Err(match status.as_u16() {
                LINKEDIN_DENIED => format!(
                    "LinkedIn denied {profile} (HTTP 999): the profile does not exist, is not public, or requests are rate limited"
                ),
                404 => format!("LinkedIn profile {profile} not found"),
                _ => format!("LinkedIn returned {status} for {profile}"),
            }
            .into());
        }
    }
}

/// Normalises and validates a LinkedIn profile URL (`linkedin.com/in/<handle>`).
pub fn normalize_profile_url(raw: &str) -> Result<Url, BoxError> {
    let with_scheme = if raw.contains("://") { raw.to_owned() } else { format!("https://{raw}") };
    let mut url = Url::parse(&with_scheme).map_err(|e| format!("invalid LinkedIn URL '{raw}': {e}"))?;
    let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
    if host != "linkedin.com" && !host.ends_with(".linkedin.com") {
        return Err(format!("'{raw}' is not a linkedin.com URL").into());
    }
    if !url.path().starts_with("/in/") {
        return Err(format!("'{raw}' is not a LinkedIn profile (/in/…) URL").into());
    }
    url.set_scheme("https").ok();
    url.set_query(None);
    url.set_fragment(None);
    Ok(url)
}

/// Stable identity of a profile regardless of URL variant: the lower-cased `/in/<handle>`.
pub fn profile_handle(raw: &str) -> Result<String, BoxError> {
    let url = normalize_profile_url(raw)?;
    let handle = url
        .path_segments()
        .and_then(|mut s| s.nth(1))
        .filter(|h| !h.is_empty())
        .ok_or_else(|| format!("'{raw}' has no profile handle"))?;
    Ok(format!("in/{}", handle.to_lowercase()))
}

/// Extracts the profile image URL from LinkedIn profile HTML. Ignores LinkedIn's generic
/// "ghost" placeholders and static brand assets.
pub fn extract_profile_image(html: &str) -> Option<String> {
    let doc = Html::parse_document(html);
    let selectors = [r#"meta[property="og:image"]"#, r#"meta[name="twitter:image"]"#, r#"meta[itemprop="image"]"#];
    selectors
        .iter()
        .filter_map(|s| Selector::parse(s).ok())
        .flat_map(|sel| {
            doc.select(&sel).filter_map(|el| el.value().attr("content")).map(str::to_owned).collect::<Vec<_>>()
        })
        .find(|u| {
            u.starts_with("https://")
                && u.contains("licdn.com")
                && !u.contains("static.licdn.com")
                && !u.contains("ghost")
        })
}

#[async_trait]
impl PhotoProvider for LinkedInPhotoProvider {
    async fn fetch_photo(&self, speaker: &Speaker) -> Result<Option<Photo>, BoxError> {
        let Some(raw) = speaker.linkedin_url.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
            return Ok(None);
        };
        let profile = normalize_profile_url(raw)?;
        let html = self.fetch_profile_html(&profile).await?;
        let Some(image_url) = extract_profile_image(&html) else {
            debug!(%profile, "LinkedIn profile has no public photo");
            return Ok(None);
        };
        let image_url = self.rewrite(self.client.check_url(&image_url)?, true);
        let (bytes, _) = self.client.download(image_url, MAX_PHOTO_BYTES).await?;
        let content_type = sniff_image(&bytes)?.to_owned();
        Ok(Some(Photo { bytes, content_type, source: format!("linkedin:{profile}") }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_profile_urls() {
        assert_eq!(
            normalize_profile_url("linkedin.com/in/ada-lovelace?trk=x").unwrap().as_str(),
            "https://linkedin.com/in/ada-lovelace"
        );
        assert!(normalize_profile_url("https://www.linkedin.com/in/ada/").is_ok());
        assert!(normalize_profile_url("https://evil.com/in/ada").is_err());
        assert!(normalize_profile_url("https://linkedin.com.evil.com/in/ada").is_err());
        assert!(normalize_profile_url("https://www.linkedin.com/company/acme").is_err());
        assert_eq!(profile_handle("https://www.linkedin.com/in/Ada/").unwrap(), "in/ada");
        assert_eq!(profile_handle("linkedin.com/in/ada?x=1").unwrap(), "in/ada");
        assert!(profile_handle("https://linkedin.com/in/").is_err());
    }

    #[test]
    fn extracts_og_image_and_skips_placeholders() {
        let html = r#"<html><head>
            <meta property="og:image" content="https://static.licdn.com/aero-v1/sc/h/ghost.png">
            <meta name="twitter:image" content="https://media.licdn.com/dms/image/v2/abc/profile-displayphoto-shrink_800_800/0/1?e=1&amp;v=beta">
            </head></html>"#;
        assert_eq!(
            extract_profile_image(html).as_deref(),
            Some("https://media.licdn.com/dms/image/v2/abc/profile-displayphoto-shrink_800_800/0/1?e=1&v=beta")
        );
        assert_eq!(extract_profile_image("<html></html>"), None);
    }

    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use mock_linkedin::spawn;

    /// Mock that mirrors LinkedIn's real public-profile response: HTML whose `og:image`
    /// (with `&amp;`-escaped query) points at media.licdn.com; the first request is throttled.
    #[tokio::test]
    async fn fetches_photo_from_profile_page_with_999_retry() {
        let hits = Arc::new(AtomicUsize::new(0));
        let base = spawn(hits.clone()).await;
        let client = HttpClient::new(&crate::http::HttpConfig {
            block_private_networks: false,
            retries: 0,
            ..Default::default()
        })
        .unwrap();
        let provider = LinkedInPhotoProvider::new(client)
            .min_interval(Duration::from_millis(10))
            .with_test_origins(base.clone(), base.clone());
        // shorten backoff for the test by allowing a single retry
        let provider = provider.retries_on_denied(1);

        let speaker = Speaker {
            name: "Ada".into(),
            job_title: String::new(),
            company: None,
            linkedin_url: Some("https://www.linkedin.com/in/ada-lovelace".into()),
            photo_url: None,
            photo_data: None,
        };
        let photo = provider.fetch_photo(&speaker).await.unwrap().expect("photo");
        assert_eq!(photo.content_type, "image/jpeg");
        assert_eq!(photo.source, "linkedin:https://www.linkedin.com/in/ada-lovelace");
        assert_eq!(hits.load(Ordering::SeqCst), 2, "one throttled + one successful profile request");

        let hidden = Speaker { linkedin_url: Some("https://www.linkedin.com/in/no-photo".into()), ..speaker.clone() };
        assert!(provider.fetch_photo(&hidden).await.unwrap().is_none());

        let missing = Speaker { linkedin_url: Some("https://www.linkedin.com/in/does-not-exist".into()), ..speaker };
        let err = provider.retries_on_denied(0).fetch_photo(&missing).await.unwrap_err().to_string();
        assert!(err.contains("HTTP 999"), "{err}");
    }

    mod mock_linkedin {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use url::Url;

        /// Minimal HTTP/1.1 server (no extra deps) emulating linkedin.com + media.licdn.com.
        pub async fn spawn(hits: Arc<AtomicUsize>) -> Url {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = listener.accept().await else { return };
                    let hits = hits.clone();
                    tokio::spawn(async move {
                        let mut buf = vec![0u8; 8192];
                        let n = sock.read(&mut buf).await.unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]).to_string();
                        let path = req.split_whitespace().nth(1).unwrap_or("/").to_owned();
                        let (status, ctype, body): (&str, &str, Vec<u8>) = if path == "/in/ada-lovelace" {
                            if hits.fetch_add(1, Ordering::SeqCst) == 0 {
                                ("999 Request denied", "text/html", b"".to_vec())
                            } else {
                                ("200 OK", "text/html; charset=utf-8", br#"<!DOCTYPE html><html><head>
<meta property="og:image" content="https://media.licdn.com/dms/image/v2/D4D03AQ/profile-displayphoto-shrink_800_800/0/1?e=2147483647&amp;v=beta&amp;t=x">
</head><body>Ada Lovelace | LinkedIn</body></html>"#.to_vec())
                            }
                        } else if path == "/in/no-photo" {
                            ("200 OK", "text/html", br#"<html><head><meta property="og:image" content="https://static.licdn.com/aero-v1/sc/h/ghost-person.png"></head></html>"#.to_vec())
                        } else if path.starts_with("/dms/image/") {
                            assert!(path.contains("e=2147483647&v=beta"), "query must be HTML-unescaped: {path}");
                            let mut img = std::io::Cursor::new(Vec::new());
                            image::RgbImage::from_pixel(40, 40, image::Rgb([200, 100, 50]))
                                .write_to(&mut img, image::ImageFormat::Jpeg)
                                .unwrap();
                            ("200 OK", "image/jpeg", img.into_inner())
                        } else {
                            ("999 Request denied", "text/html", b"".to_vec())
                        };
                        let head = format!("HTTP/1.1 {status}\r\ncontent-type: {ctype}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", body.len());
                        let _ = sock.write_all(head.as_bytes()).await;
                        let _ = sock.write_all(&body).await;
                    });
                }
            });
            Url::parse(&format!("http://{addr}")).unwrap()
        }
    }
}
