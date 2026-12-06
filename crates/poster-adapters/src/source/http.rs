use std::collections::BTreeMap;

use async_trait::async_trait;
use poster_core::{Event, EventNotFound, EventSource};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde::Deserialize;

use super::mapping::EventMapping;
use crate::http::{read_limited, HttpClient};
use crate::BoxError;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HttpSourceConfig {
    /// URL template; `{event_id}` is replaced with the URL-encoded id.
    pub url: String,
    /// Extra request headers, e.g. `Authorization = "Bearer ${EVENTS_TOKEN}"`.
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub mapping: EventMapping,
}

/// Pulls events from any JSON REST API.
pub struct HttpEventSource {
    client: HttpClient,
    url_template: String,
    headers: HeaderMap,
    mapping: EventMapping,
}

impl HttpEventSource {
    pub fn new(client: HttpClient, cfg: HttpSourceConfig) -> Result<Self, BoxError> {
        if !cfg.url.contains("{event_id}") {
            return Err("source.url must contain the '{event_id}' placeholder".into());
        }
        let mut headers = HeaderMap::new();
        for (k, v) in &cfg.headers {
            headers.insert(HeaderName::try_from(k.as_str())?, HeaderValue::try_from(v.as_str())?);
        }
        Ok(Self { client, url_template: cfg.url, headers, mapping: cfg.mapping })
    }
}

#[async_trait]
impl EventSource for HttpEventSource {
    async fn fetch_event(&self, event_id: &str) -> Result<Event, BoxError> {
        let encoded: String = url::form_urlencoded::byte_serialize(event_id.as_bytes()).collect();
        let url = self.client.check_url(&self.url_template.replace("{event_id}", &encoded))?;
        let resp = self
            .client
            .send(self.client.get(url.clone()).headers(self.headers.clone()).header("accept", "application/json"))
            .await?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Err(Box::new(EventNotFound(event_id.to_owned())));
        }
        if !resp.status().is_success() {
            return Err(format!("GET {url} returned {}", resp.status()).into());
        }
        let (body, _) = read_limited(resp, 5 * 1024 * 1024).await?;
        let payload: serde_json::Value = serde_json::from_slice(&body)?;
        Ok(self.mapping.map(&payload)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::{local_client, MockServer};

    const EVENT: &str = r#"{"data": {"id": "rust baku/12", "title": "Rust Baku", "community": "Rust Baku",
        "talks": [{"id": "t1", "title": "Async", "speaker": {"name": "Ada", "photo_data": "AQID"}}]}}"#;

    fn source(server: &MockServer, url: &str) -> HttpEventSource {
        let cfg = HttpSourceConfig {
            url: server.url(url),
            headers: BTreeMap::from([("Authorization".to_owned(), "Bearer tok".to_owned())]),
            mapping: EventMapping { root: "/data".into(), ..EventMapping::default() },
        };
        HttpEventSource::new(local_client(), cfg).unwrap()
    }

    #[tokio::test]
    async fn fetches_and_maps_with_an_encoded_id_and_headers() {
        let server = MockServer::start(vec![(200, EVENT)]).await;
        let event = source(&server, "/events/{event_id}?expand=talks").fetch_event("rust baku/12").await.unwrap();
        assert_eq!(event.id, "rust baku/12");
        assert_eq!(event.talks[0].speaker.name, "Ada");
        assert_eq!(event.talks[0].speaker.photo_data.as_deref(), Some("AQID"));

        let req = &server.requests()[0];
        assert_eq!(req.method, "GET");
        assert_eq!(req.target, "/events/rust+baku%2F12?expand=talks", "the id can't change the path");
        assert_eq!(req.headers["authorization"], "Bearer tok");
        assert_eq!(req.headers["accept"], "application/json");
    }

    #[tokio::test]
    async fn not_found_is_distinguishable() {
        let server = MockServer::start(vec![(404, "{}")]).await;
        let err = source(&server, "/events/{event_id}").fetch_event("nope").await.unwrap_err();
        assert_eq!(err.downcast_ref::<EventNotFound>().map(|e| e.0.as_str()), Some("nope"));
    }

    #[tokio::test]
    async fn other_failures_are_plain_errors() {
        let server = MockServer::start(vec![(503, "{}"), (200, "not json"), (200, r#"{"data": {"id": "x"}}"#)]).await;
        let src = source(&server, "/events/{event_id}");
        for expected in ["returned 503", "expected ident", "required field missing"] {
            let err = src.fetch_event("e").await.unwrap_err();
            assert!(err.downcast_ref::<EventNotFound>().is_none());
            assert!(err.to_string().contains(expected), "{err} should contain {expected}");
        }
    }

    #[test]
    fn config_needs_the_placeholder_and_valid_headers() {
        let cfg = |url: &str, header: &str| HttpSourceConfig {
            url: url.into(),
            headers: BTreeMap::from([(header.to_owned(), "v".to_owned())]),
            mapping: EventMapping::default(),
        };
        let err = HttpEventSource::new(local_client(), cfg("https://x.test/events/1", "a")).err().unwrap();
        assert!(err.to_string().contains("{event_id}"));
        assert!(HttpEventSource::new(local_client(), cfg("https://x.test/{event_id}", "bad header")).is_err());
        assert!(HttpEventSource::new(local_client(), cfg("https://x.test/{event_id}", "x-ok")).is_ok());
    }
}
