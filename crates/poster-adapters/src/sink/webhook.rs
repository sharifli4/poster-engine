use std::collections::BTreeMap;

use async_trait::async_trait;
use base64::Engine;
use hmac::{Hmac, Mac};
use poster_core::{ArtifactLocations, ArtifactSink, PosterBundle, RunReport};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde::Deserialize;
use serde_json::json;
use sha2::Sha256;
use url::Url;

use crate::http::HttpClient;
use crate::BoxError;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebhookSinkConfig {
    pub url: String,
    /// When set, every request carries `X-Poster-Signature: sha256=<hex hmac of body>`.
    #[serde(default)]
    pub secret: Option<String>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// Embed the PNG as base64 in `poster.generated` events (default true).
    #[serde(default = "yes")]
    pub include_image: bool,
}

fn yes() -> bool {
    true
}

/// Pushes results to a platform (CMS, Slack bridge, scheduler, Zapier/Make/n8n …).
///
/// Events: `{"type":"poster.generated", …}` per poster and `{"type":"run.completed", "report":…}`.
pub struct WebhookSink {
    client: HttpClient,
    url: Url,
    secret: Option<Vec<u8>>,
    headers: HeaderMap,
    include_image: bool,
}

impl WebhookSink {
    pub fn new(client: HttpClient, cfg: WebhookSinkConfig) -> Result<Self, BoxError> {
        let url = Url::parse(&cfg.url)?;
        let mut headers = HeaderMap::new();
        for (k, v) in &cfg.headers {
            headers.insert(HeaderName::try_from(k.as_str())?, HeaderValue::try_from(v.as_str())?);
        }
        Ok(Self { client, url, secret: cfg.secret.map(String::into_bytes), headers, include_image: cfg.include_image })
    }

    async fn post(&self, body: serde_json::Value) -> Result<(), BoxError> {
        let bytes = serde_json::to_vec(&body)?;
        let mut req = self
            .client
            .post(self.url.clone())
            .headers(self.headers.clone())
            .header("content-type", "application/json")
            .body(bytes.clone());
        if let Some(secret) = &self.secret {
            let mut mac = Hmac::<Sha256>::new_from_slice(secret)?;
            mac.update(&bytes);
            req = req.header("x-poster-signature", format!("sha256={}", hex::encode(mac.finalize().into_bytes())));
        }
        let resp = self.client.send(req).await?;
        if !resp.status().is_success() {
            return Err(format!("webhook {} returned {}", self.url, resp.status()).into());
        }
        Ok(())
    }
}

#[async_trait]
impl ArtifactSink for WebhookSink {
    async fn store(&self, b: &PosterBundle) -> Result<ArtifactLocations, BoxError> {
        self.post(json!({
            "type": "poster.generated",
            "event_id": b.event_id,
            "talk_id": b.talk_id,
            "slug": b.slug,
            "speaker_name": b.speaker_name,
            "caption": b.copy.caption,
            "alt_text": b.copy.alt_text,
            "caption_generated_by": b.copy.generated_by,
            "caption_fallback": b.copy.fallback,
            "image": {
                "content_type": "image/png",
                "width": b.poster.width,
                "height": b.poster.height,
                "base64": self.include_image.then(|| base64::engine::general_purpose::STANDARD.encode(&b.poster.png)),
            },
        }))
        .await?;
        Ok(ArtifactLocations::from([("webhook".to_owned(), self.url.to_string())]))
    }

    async fn finalize(&self, report: &RunReport) -> Result<(), BoxError> {
        self.post(json!({ "type": "run.completed", "report": report })).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::{bundle, bundle_with_fallback, local_client, report, MockServer};

    fn sink(server: &MockServer, secret: Option<&str>, include_image: bool) -> WebhookSink {
        let cfg = WebhookSinkConfig {
            url: server.url("/hooks/posters"),
            secret: secret.map(str::to_owned),
            headers: BTreeMap::from([("X-Tenant".to_owned(), "rust-baku".to_owned())]),
            include_image,
        };
        WebhookSink::new(local_client(), cfg).unwrap()
    }

    #[tokio::test]
    async fn poster_generated_event_carries_the_poster() {
        let server = MockServer::start(vec![(204, "")]).await;
        let locations = sink(&server, None, true).store(&bundle_with_fallback()).await.unwrap();
        assert_eq!(locations["webhook"], server.url("/hooks/posters"));

        let [req] = server.requests().try_into().unwrap();
        assert_eq!((req.method.as_str(), req.target.as_str()), ("POST", "/hooks/posters"));
        assert_eq!(req.headers["content-type"], "application/json");
        assert_eq!(req.headers["x-tenant"], "rust-baku", "configured headers are sent");
        assert!(!req.headers.contains_key("x-poster-signature"), "no secret, no signature");
        let body = req.json();
        assert_eq!(body["type"], "poster.generated");
        assert_eq!(body["talk_id"], "t1");
        assert_eq!(body["caption_fallback"]["code"], "ai_auth_failed");
        assert_eq!(body["image"]["base64"], "AQID", "PNG bytes [1,2,3]");
    }

    #[tokio::test]
    async fn image_can_be_left_out() {
        let server = MockServer::start(vec![(200, "{}")]).await;
        sink(&server, None, false).store(&bundle()).await.unwrap();
        let body = server.requests()[0].json();
        assert!(body["image"]["base64"].is_null());
        assert_eq!(body["image"]["width"], 10);
    }

    #[tokio::test]
    async fn signature_is_an_hmac_of_the_exact_body() {
        let server = MockServer::start(vec![(200, "{}")]).await;
        sink(&server, Some("s3cret"), true).finalize(&report()).await.unwrap();
        let req = &server.requests()[0];

        let mut mac = Hmac::<Sha256>::new_from_slice(b"s3cret").unwrap();
        mac.update(&req.body);
        let expected = format!("sha256={}", hex::encode(mac.finalize().into_bytes()));
        assert_eq!(req.headers["x-poster-signature"], expected);

        let body = req.json();
        assert_eq!(body["type"], "run.completed");
        assert_eq!(body["report"]["run_id"], "run-1");
    }

    #[tokio::test]
    async fn non_2xx_is_an_error() {
        let server = MockServer::start(vec![(500, "{}")]).await;
        let err = sink(&server, None, true).store(&bundle()).await.unwrap_err();
        assert!(err.to_string().contains("returned 500"), "{err}");
    }

    #[test]
    fn bad_config_is_rejected() {
        let cfg = |url: &str, header: (&str, &str)| WebhookSinkConfig {
            url: url.into(),
            secret: None,
            headers: BTreeMap::from([(header.0.to_owned(), header.1.to_owned())]),
            include_image: true,
        };
        assert!(WebhookSink::new(local_client(), cfg("not a url", ("a", "b"))).is_err());
        assert!(WebhookSink::new(local_client(), cfg("https://x.test/h", ("bad header", "b"))).is_err());
        assert!(WebhookSink::new(local_client(), cfg("https://x.test/h", ("a", "line\nbreak"))).is_err());
    }
}
