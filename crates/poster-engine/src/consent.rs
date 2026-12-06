//! "Sign in with LinkedIn" photo consent.
//!
//! LinkedIn blocks anonymous server-side profile fetches (HTTP 999), and its API only exposes
//! a member's photo to an app the member signed in to. So the reliable path is consent:
//!
//! 1. The organiser gets a signed connect link per speaker (`GET /v1/events/{id}/linkedin-links`
//!    or `poster-engine linkedin-links`).
//! 2. The speaker opens it, signs in with LinkedIn (OpenID Connect, scopes `openid profile`).
//! 3. The callback reads the `picture` claim and stores the photo against the speaker's
//!    profile handle in the [`ProfilePhotoStore`]. Every future poster uses it.

use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Result};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use hmac::{Hmac, Mac};
use poster_adapters::http::HttpClient;
use poster_adapters::photo::{normalize_profile_url, sniff_image, ProfilePhotoStore, MAX_PHOTO_BYTES};
use poster_core::{BoxError, Photo};
use serde::Deserialize;
use sha2::Sha256;
use url::Url;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LinkedInConsentConfig {
    pub client_id: String,
    pub client_secret: String,
    /// Public origin of this service, e.g. `https://posters.example.com`. The redirect URL
    /// registered in the LinkedIn app must be `<public_url>/linkedin/callback`.
    pub public_url: String,
    /// Secret for signing links (≥ 32 chars).
    pub state_secret: String,
    #[serde(default = "default_ttl")]
    pub link_ttl_days: u64,
    #[serde(default = "default_auth_url")]
    pub auth_url: String,
    #[serde(default = "default_token_url")]
    pub token_url: String,
    #[serde(default = "default_userinfo_url")]
    pub userinfo_url: String,
}

fn default_ttl() -> u64 {
    30
}
fn default_auth_url() -> String {
    "https://www.linkedin.com/oauth/v2/authorization".into()
}
fn default_token_url() -> String {
    "https://www.linkedin.com/oauth/v2/accessToken".into()
}
fn default_userinfo_url() -> String {
    "https://api.linkedin.com/v2/userinfo".into()
}

pub struct LinkedInConsent {
    cfg: LinkedInConsentConfig,
    client: HttpClient,
    store: ProfilePhotoStore,
}

#[derive(Debug, thiserror::Error)]
pub enum ConsentError {
    #[error("this link is invalid or has expired; ask the organiser for a new one")]
    BadLink,
    #[error("LinkedIn sign-in was cancelled or failed: {0}")]
    Denied(String),
    #[error("your LinkedIn account has no profile photo we can use")]
    NoPicture,
    #[error("upstream error: {0}")]
    Upstream(String),
}

impl LinkedInConsent {
    pub fn new(cfg: LinkedInConsentConfig, client: HttpClient, store: ProfilePhotoStore) -> Result<Self> {
        if cfg.state_secret.len() < 32 {
            bail!("linkedin_consent.state_secret must be at least 32 characters");
        }
        Url::parse(&cfg.public_url)?;
        Ok(Self { cfg, client, store })
    }

    pub fn store(&self) -> &ProfilePhotoStore {
        &self.store
    }

    fn redirect_uri(&self) -> String {
        format!("{}/linkedin/callback", self.cfg.public_url.trim_end_matches('/'))
    }

    fn sign(&self, payload: &str) -> String {
        let mut mac = Hmac::<Sha256>::new_from_slice(self.cfg.state_secret.as_bytes()).expect("hmac accepts any key");
        mac.update(payload.as_bytes());
        hex::encode(mac.finalize().into_bytes())
    }

    /// `<b64(profile)>.<expiry>.<sig>`
    fn token_for(&self, profile_url: &str) -> Result<String, BoxError> {
        let profile = normalize_profile_url(profile_url)?;
        let exp = now() + self.cfg.link_ttl_days * 86_400;
        let payload = format!("{}.{exp}", URL_SAFE_NO_PAD.encode(profile.as_str()));
        Ok(format!("{payload}.{}", self.sign(&payload)))
    }

    fn verify(&self, token: &str) -> Result<String, ConsentError> {
        let (payload, sig) = token.rsplit_once('.').ok_or(ConsentError::BadLink)?;
        let expected = self.sign(payload);
        if !constant_time_eq(expected.as_bytes(), sig.as_bytes()) {
            return Err(ConsentError::BadLink);
        }
        let (profile_b64, exp) = payload.split_once('.').ok_or(ConsentError::BadLink)?;
        if exp.parse::<u64>().map_err(|_| ConsentError::BadLink)? < now() {
            return Err(ConsentError::BadLink);
        }
        String::from_utf8(URL_SAFE_NO_PAD.decode(profile_b64).map_err(|_| ConsentError::BadLink)?)
            .map_err(|_| ConsentError::BadLink)
    }

    /// The link the organiser sends to the speaker.
    pub fn connect_link(&self, profile_url: &str) -> Result<String, BoxError> {
        Ok(format!("{}/linkedin/connect?t={}", self.cfg.public_url.trim_end_matches('/'), self.token_for(profile_url)?))
    }

    /// Step 1: validate the link and build the LinkedIn authorization URL.
    pub fn authorize_url(&self, token: &str) -> Result<String, ConsentError> {
        self.verify(token)?;
        let mut url = Url::parse(&self.cfg.auth_url).map_err(|e| ConsentError::Upstream(e.to_string()))?;
        url.query_pairs_mut()
            .append_pair("response_type", "code")
            .append_pair("client_id", &self.cfg.client_id)
            .append_pair("redirect_uri", &self.redirect_uri())
            .append_pair("scope", "openid profile")
            .append_pair("state", token);
        Ok(url.into())
    }

    /// Step 2: exchange the code, read the `picture` claim, store the photo.
    /// Returns (profile url, member display name).
    pub async fn complete(&self, code: &str, state: &str) -> Result<(String, String), ConsentError> {
        let profile = self.verify(state)?;
        let up = |e: BoxError| ConsentError::Upstream(e.to_string());

        #[derive(Deserialize)]
        struct Token {
            access_token: String,
        }
        #[derive(Deserialize)]
        struct UserInfo {
            #[serde(default)]
            name: Option<String>,
            #[serde(default)]
            picture: Option<String>,
        }

        let token_url = Url::parse(&self.cfg.token_url).map_err(|e| up(e.into()))?;
        let resp = self
            .client
            .send(self.client.post(token_url).form(&[
                ("grant_type", "authorization_code"),
                ("code", code),
                ("redirect_uri", &self.redirect_uri()),
                ("client_id", &self.cfg.client_id),
                ("client_secret", &self.cfg.client_secret),
            ]))
            .await
            .map_err(up)?;
        if !resp.status().is_success() {
            return Err(ConsentError::Upstream(format!("token endpoint returned {}", resp.status())));
        }
        let token: Token = resp.json().await.map_err(|e| up(e.into()))?;

        let userinfo_url = Url::parse(&self.cfg.userinfo_url).map_err(|e| up(e.into()))?;
        let resp =
            self.client.send(self.client.get(userinfo_url).bearer_auth(&token.access_token)).await.map_err(up)?;
        if !resp.status().is_success() {
            return Err(ConsentError::Upstream(format!("userinfo endpoint returned {}", resp.status())));
        }
        let info: UserInfo = resp.json().await.map_err(|e| up(e.into()))?;
        let picture = info.picture.filter(|p| !p.is_empty()).ok_or(ConsentError::NoPicture)?;

        let picture_url = Url::parse(&picture).map_err(|e| up(e.into()))?;
        let (bytes, _) = self.client.download(picture_url, MAX_PHOTO_BYTES).await.map_err(up)?;
        let content_type = sniff_image(&bytes).map_err(|_| ConsentError::NoPicture)?.to_owned();
        let photo = Photo { bytes, content_type, source: "linkedin-consent".into() };
        self.store.put(&profile, &photo).await.map_err(up)?;
        Ok((profile, info.name.unwrap_or_default()))
    }
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or_default()
}

pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use poster_adapters::http::HttpConfig;

    use super::*;

    pub fn consent(dir: &std::path::Path, base: &str) -> LinkedInConsent {
        LinkedInConsent::new(
            LinkedInConsentConfig {
                client_id: "cid".into(),
                client_secret: "csecret".into(),
                public_url: "https://posters.example.com".into(),
                state_secret: "s".repeat(32),
                link_ttl_days: 1,
                auth_url: format!("{base}/auth"),
                token_url: format!("{base}/token"),
                userinfo_url: format!("{base}/userinfo"),
            },
            HttpClient::new(&HttpConfig { block_private_networks: false, retries: 0, ..Default::default() }).unwrap(),
            ProfilePhotoStore::new(dir),
        )
        .unwrap()
    }

    #[test]
    fn links_are_signed_and_tamper_proof() {
        let dir = tempfile::tempdir().unwrap();
        let c = consent(dir.path(), "https://www.linkedin.com/oauth/v2");
        let link = c.connect_link("linkedin.com/in/ada?trk=1").unwrap();
        let token = link.split("t=").nth(1).unwrap();
        assert_eq!(c.verify(token).unwrap(), "https://linkedin.com/in/ada");
        let auth = c.authorize_url(token).unwrap();
        assert!(auth.starts_with("https://www.linkedin.com/oauth/v2/auth?response_type=code&client_id=cid"));
        assert!(auth.contains("scope=openid+profile"));

        let forged = format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode("https://linkedin.com/in/eve"),
            &token[token.find('.').unwrap() + 1..]
        );
        assert!(matches!(c.verify(&forged), Err(ConsentError::BadLink)));
        assert!(c.connect_link("https://evil.com/in/x").is_err());
    }
}

/// Integration test against a local mock of LinkedIn's OAuth/OIDC endpoints.
#[cfg(test)]
mod flow_tests {
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use serde_json::json;

    use super::tests::consent;
    use super::*;

    #[tokio::test]
    async fn full_consent_flow_stores_photo() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let pic = format!("{base}/pic.png");
        let app = Router::new()
            .route("/token", post(|| async { Json(json!({"access_token": "tok", "expires_in": 60})) }))
            .route(
                "/userinfo",
                get(move |h: axum::http::HeaderMap| {
                    let pic = pic.clone();
                    async move {
                        assert_eq!(h["authorization"], "Bearer tok");
                        Json(json!({"sub": "1", "name": "Ada Lovelace", "picture": pic}))
                    }
                }),
            )
            .route(
                "/pic.png",
                get(|| async {
                    let mut buf = std::io::Cursor::new(Vec::new());
                    image::RgbImage::new(8, 8).write_to(&mut buf, image::ImageFormat::Png).unwrap();
                    ([("content-type", "image/png")], buf.into_inner())
                }),
            );
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let dir = tempfile::tempdir().unwrap();
        let c = consent(dir.path(), &base);
        let link = c.connect_link("https://www.linkedin.com/in/ada").unwrap();
        let token = link.split("t=").nth(1).unwrap();
        let (profile, name) = c.complete("code123", token).await.unwrap();
        assert_eq!((profile.as_str(), name.as_str()), ("https://www.linkedin.com/in/ada", "Ada Lovelace"));
        assert_eq!(c.store().get("linkedin.com/in/ADA/").await.unwrap().unwrap().source, "linkedin-consent");

        assert!(matches!(c.complete("code", "garbage").await, Err(ConsentError::BadLink)));
    }
}
