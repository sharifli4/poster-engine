use std::path::PathBuf;

use async_trait::async_trait;
use poster_core::{Photo, PhotoProvider, Speaker};

use super::{sniff_image, MAX_PHOTO_BYTES};
use crate::http::HttpClient;
use crate::BoxError;

/// Uses `speaker.photo_url` when present: an http(s) URL, or — only when explicitly
/// allowed — a local file path (`file://…` or plain path) resolved against `base_dir`.
pub struct DirectPhotoProvider {
    client: HttpClient,
    local_files: Option<PathBuf>,
}

impl DirectPhotoProvider {
    pub fn new(client: HttpClient) -> Self {
        Self { client, local_files: None }
    }

    /// Allow local paths. Never enable this for untrusted (pushed) payloads.
    pub fn allow_local_files(mut self, base_dir: impl Into<PathBuf>) -> Self {
        self.local_files = Some(base_dir.into());
        self
    }
}

#[async_trait]
impl PhotoProvider for DirectPhotoProvider {
    async fn fetch_photo(&self, speaker: &Speaker) -> Result<Option<Photo>, BoxError> {
        let Some(raw) = speaker.photo_url.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
            return Ok(None);
        };
        let bytes = if raw.starts_with("http://") || raw.starts_with("https://") {
            self.client.download(self.client.check_url(raw)?, MAX_PHOTO_BYTES).await?.0
        } else {
            let Some(base) = &self.local_files else {
                return Err(format!("local photo paths are disabled (photo_url = '{raw}')").into());
            };
            let path = base.join(raw.strip_prefix("file://").unwrap_or(raw));
            let meta = tokio::fs::metadata(&path).await.map_err(|e| format!("{}: {e}", path.display()))?;
            if meta.len() as usize > MAX_PHOTO_BYTES {
                return Err(format!("{} is larger than {MAX_PHOTO_BYTES} bytes", path.display()).into());
            }
            tokio::fs::read(&path).await?
        };
        let content_type = sniff_image(&bytes)?.to_owned();
        Ok(Some(Photo { bytes, content_type, source: "photo_url".into() }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::HttpConfig;
    use crate::testkit::{local_client, MockServer};

    const GIF: &str = "GIF89a\x01\x00\x01\x00";

    fn speaker(photo_url: Option<&str>) -> Speaker {
        Speaker {
            name: "Ada".into(),
            job_title: String::new(),
            company: None,
            linkedin_url: None,
            photo_url: photo_url.map(str::to_owned),
            photo_data: None,
        }
    }

    #[tokio::test]
    async fn no_url_means_no_photo() {
        let p = DirectPhotoProvider::new(local_client());
        assert!(p.fetch_photo(&speaker(None)).await.unwrap().is_none());
        assert!(p.fetch_photo(&speaker(Some("  "))).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn downloads_and_sniffs_remote_photos() {
        let server = MockServer::start(vec![(200, GIF), (200, "<html>not an image</html>"), (404, "")]).await;
        let p = DirectPhotoProvider::new(local_client());
        let url = server.url("/ada.gif");

        let photo = p.fetch_photo(&speaker(Some(&url))).await.unwrap().unwrap();
        assert_eq!((photo.content_type.as_str(), photo.source.as_str()), ("image/gif", "photo_url"));
        assert!(p.fetch_photo(&speaker(Some(&url))).await.unwrap_err().to_string().contains("not a recognised image"));
        assert!(p.fetch_photo(&speaker(Some(&url))).await.unwrap_err().to_string().contains("404"));
    }

    #[tokio::test]
    async fn private_addresses_are_refused_by_default() {
        let p = DirectPhotoProvider::new(HttpClient::new(&HttpConfig::default()).unwrap());
        let err = p.fetch_photo(&speaker(Some("http://169.254.169.254/latest/meta-data"))).await.unwrap_err();
        assert!(err.to_string().contains("not public"), "{err}");
    }

    #[tokio::test]
    async fn local_files_only_when_allowed() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("ada.gif"), GIF).unwrap();
        std::fs::write(dir.path().join("notes.txt"), "hello").unwrap();

        let locked = DirectPhotoProvider::new(local_client());
        let err = locked.fetch_photo(&speaker(Some("ada.gif"))).await.unwrap_err();
        assert!(err.to_string().contains("local photo paths are disabled"), "pushed payloads can't read files");

        let open = DirectPhotoProvider::new(local_client()).allow_local_files(dir.path());
        for path in ["ada.gif", "file://ada.gif"] {
            let photo = open.fetch_photo(&speaker(Some(path))).await.unwrap().unwrap();
            assert_eq!(photo.content_type, "image/gif", "{path}");
        }
        assert!(open.fetch_photo(&speaker(Some("missing.png"))).await.unwrap_err().to_string().contains("missing.png"));
        assert!(open.fetch_photo(&speaker(Some("notes.txt"))).await.is_err(), "files must be images too");
    }
}
