//! Test helpers shared by the adapter tests: fixtures and a tiny scripted HTTP server.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use poster_core::{CaptionFallback, PosterBundle, RenderedPoster, RunReport, RunStatus, SocialCopy};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::http::{HttpClient, HttpConfig};

pub fn bundle() -> PosterBundle {
    PosterBundle {
        event_id: "ev-1".into(),
        event_slug: "ev-1".into(),
        talk_id: "t1".into(),
        slug: "t1-ada".into(),
        speaker_name: "Ada".into(),
        poster: RenderedPoster { png: vec![1, 2, 3], svg: "<svg/>".into(), width: 10, height: 10 },
        copy: SocialCopy {
            caption: "Hi Ada".into(),
            alt_text: "alt".into(),
            generated_by: "template".into(),
            fallback: None,
        },
        photo_source: None,
    }
}

pub fn bundle_with_fallback() -> PosterBundle {
    let mut b = bundle();
    b.copy.fallback = Some(CaptionFallback { code: "ai_auth_failed".into(), message: "bad key".into() });
    b
}

pub fn report() -> RunReport {
    RunReport {
        event_id: "ev-1".into(),
        event_title: "E".into(),
        status: RunStatus::Succeeded,
        generated_at: chrono::Utc::now(),
        posters: vec![],
        failures: vec![],
        warnings: vec![],
        run_id: Some("run-1".into()),
    }
}

/// A client that may talk to the loopback mock server and doesn't retry, so tests are fast
/// and every request is seen exactly once.
pub fn local_client() -> HttpClient {
    HttpClient::new(&HttpConfig { block_private_networks: false, retries: 0, ..HttpConfig::default() }).unwrap()
}

#[derive(Debug, Clone)]
pub struct SeenRequest {
    pub method: String,
    /// Path and query, as sent.
    pub target: String,
    /// Lower-cased header names.
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}

impl SeenRequest {
    pub fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.body).expect("request body is JSON")
    }
}

/// A scripted HTTP/1.1 server on 127.0.0.1. Request *n* gets reply *n* (the last reply
/// repeats). `{base}` in a reply becomes the server's own base URL, for replies that link
/// back to it. Every request is recorded.
pub struct MockServer {
    pub base: String,
    seen: Arc<Mutex<Vec<SeenRequest>>>,
}

impl MockServer {
    pub async fn start(replies: Vec<(u16, &str)>) -> Self {
        assert!(!replies.is_empty());
        let replies: Vec<(u16, String)> = replies.into_iter().map(|(s, b)| (s, b.to_owned())).collect();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen: Arc<Mutex<Vec<SeenRequest>>> = Arc::default();
        let seen2 = seen.clone();
        let base2 = base.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { return };
                let Some(req) = read_request(&mut sock).await else { continue };
                let (status, body) = {
                    let mut seen = seen2.lock().unwrap();
                    seen.push(req);
                    let (status, body) = &replies[(seen.len() - 1).min(replies.len() - 1)];
                    (*status, body.replace("{base}", &base2))
                };
                let resp = format!(
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });
        Self { base, seen }
    }

    pub fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    pub fn requests(&self) -> Vec<SeenRequest> {
        self.seen.lock().unwrap().clone()
    }
}

async fn read_request(sock: &mut tokio::net::TcpStream) -> Option<SeenRequest> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let n = sock.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") else { continue };
        let head = String::from_utf8_lossy(&buf[..pos]).into_owned();
        let mut lines = head.lines();
        let mut start = lines.next()?.split(' ');
        let (method, target) = (start.next()?.to_owned(), start.next()?.to_owned());
        let headers: BTreeMap<String, String> = lines
            .filter_map(|l| l.split_once(':'))
            .map(|(k, v)| (k.trim().to_lowercase(), v.trim().to_owned()))
            .collect();
        let len: usize = headers.get("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
        if buf.len() >= pos + 4 + len {
            let body = buf[pos + 4..pos + 4 + len].to_vec();
            return Some(SeenRequest { method, target, headers, body });
        }
    }
}
