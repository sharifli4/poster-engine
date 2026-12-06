use std::collections::BTreeMap;

use async_trait::async_trait;
use poster_core::{Photo, PhotoProvider, Speaker};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde::Deserialize;

use super::{sniff_image, MAX_PHOTO_BYTES};
use crate::http::{read_limited, HttpClient};
use crate::BoxError;

/// Vendor-neutral profile enrichment API (any service that takes a LinkedIn URL and returns
/// JSON containing a profile image URL).
///
/// ```toml
/// [photos.resolver]
/// url = "https://api.vendor.example/v1/person?linkedin_url={linkedin_url}"
/// headers = { Authorization = "Bearer ${ENRICHMENT_API_KEY}" }
/// image_pointer = "/profile_pic_url"
/// ```
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolverConfig {
    /// `{linkedin_url}` is replaced by the URL-encoded profile URL.
    pub url: String,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// JSON Pointer to the image URL in the response.
    pub image_pointer: String,
}

pub struct ResolverApiPhotoProvider {
    client: HttpClient,
    url: String,
    headers: HeaderMap,
    pointer: String,
}

impl ResolverApiPhotoProvider {
    pub fn new(client: HttpClient, cfg: ResolverConfig) -> Result<Self, BoxError> {
        if !cfg.url.contains("{linkedin_url}") {
            return Err("photos.resolver.url must contain '{linkedin_url}'".into());
        }
        let mut headers = HeaderMap::new();
        for (k, v) in &cfg.headers {
            headers.insert(HeaderName::try_from(k.as_str())?, HeaderValue::try_from(v.as_str())?);
        }
        Ok(Self { client, url: cfg.url, headers, pointer: cfg.image_pointer })
    }
}

#[async_trait]
impl PhotoProvider for ResolverApiPhotoProvider {
    async fn fetch_photo(&self, speaker: &Speaker) -> Result<Option<Photo>, BoxError> {
        let Some(profile) = speaker.linkedin_url.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
            return Ok(None);
        };
        let encoded: String = url::form_urlencoded::byte_serialize(profile.as_bytes()).collect();
        let api = self.client.check_url(&self.url.replace("{linkedin_url}", &encoded))?;
        let resp = self.client.send(self.client.get(api).headers(self.headers.clone())).await?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !resp.status().is_success() {
            return Err(format!("profile resolver returned {}", resp.status()).into());
        }
        let (body, _) = read_limited(resp, 2 * 1024 * 1024).await?;
        let json: serde_json::Value = serde_json::from_slice(&body)?;
        let Some(image_url) = json.pointer(&self.pointer).and_then(|v| v.as_str()).filter(|s| !s.is_empty()) else {
            return Ok(None);
        };
        let (bytes, _) = self.client.download(self.client.check_url(image_url)?, MAX_PHOTO_BYTES).await?;
        let content_type = sniff_image(&bytes)?.to_owned();
        Ok(Some(Photo { bytes, content_type, source: "resolver".into() }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::{local_client, MockServer};

    fn speaker(linkedin_url: Option<&str>) -> Speaker {
        Speaker {
            name: "Ada".into(),
            job_title: String::new(),
            company: None,
            linkedin_url: linkedin_url.map(str::to_owned),
            photo_url: None,
            photo_data: None,
        }
    }

    fn provider(server: &MockServer) -> ResolverApiPhotoProvider {
        let cfg = ResolverConfig {
            url: server.url("/v1/person?url={linkedin_url}"),
            headers: BTreeMap::from([("Authorization".to_owned(), "Bearer key".to_owned())]),
            image_pointer: "/profile/pic".into(),
        };
        ResolverApiPhotoProvider::new(local_client(), cfg).unwrap()
    }

    #[tokio::test]
    async fn looks_up_the_profile_then_downloads_the_image() {
        let server =
            MockServer::start(vec![(200, r#"{"profile": {"pic": "{base}/img/ada.gif"}}"#), (200, "GIF89a..")]).await;
        let photo = provider(&server)
            .fetch_photo(&speaker(Some("https://www.linkedin.com/in/ada?x=1")))
            .await
            .unwrap()
            .unwrap();
        assert_eq!((photo.content_type.as_str(), photo.source.as_str()), ("image/gif", "resolver"));

        let [lookup, image] = server.requests().try_into().unwrap();
        assert_eq!(lookup.target, "/v1/person?url=https%3A%2F%2Fwww.linkedin.com%2Fin%2Fada%3Fx%3D1");
        assert_eq!(lookup.headers["authorization"], "Bearer key");
        assert_eq!(image.target, "/img/ada.gif");
        assert!(!image.headers.contains_key("authorization"), "the vendor key isn't sent to the image host");
    }

    #[tokio::test]
    async fn unknown_profiles_mean_no_photo() {
        // No LinkedIn URL: no request at all.
        let server = MockServer::start(vec![(404, "")]).await;
        assert!(provider(&server).fetch_photo(&speaker(None)).await.unwrap().is_none());
        assert!(server.requests().is_empty());
        // 404, or a profile without a picture.
        assert!(provider(&server).fetch_photo(&speaker(Some("https://linkedin.com/in/x"))).await.unwrap().is_none());
        for body in [r#"{"profile": {}}"#, r#"{"profile": {"pic": ""}}"#, r#"{"profile": {"pic": 42}}"#] {
            let server = MockServer::start(vec![(200, body)]).await;
            let got = provider(&server).fetch_photo(&speaker(Some("https://linkedin.com/in/x"))).await.unwrap();
            assert!(got.is_none(), "{body}");
        }
    }

    #[tokio::test]
    async fn vendor_failures_are_errors() {
        let server = MockServer::start(vec![(401, "{}"), (200, "not json")]).await;
        let p = provider(&server);
        let s = speaker(Some("https://linkedin.com/in/x"));
        assert!(p.fetch_photo(&s).await.unwrap_err().to_string().contains("returned 401"));
        assert!(p.fetch_photo(&s).await.is_err());
    }

    #[test]
    fn config_needs_the_placeholder() {
        let cfg =
            ResolverConfig { url: "https://x.test/v1".into(), headers: BTreeMap::new(), image_pointer: "/p".into() };
        let err = ResolverApiPhotoProvider::new(local_client(), cfg).err().unwrap();
        assert!(err.to_string().contains("{linkedin_url}"));
    }
}
