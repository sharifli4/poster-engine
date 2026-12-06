use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use poster_core::{Photo, PhotoProvider, Speaker};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tracing::{debug, warn};

use super::sniff_image;
use crate::BoxError;

/// Disk cache in front of another provider, keyed by the speaker's photo identity
/// (photo_url / linkedin_url). Avoids hammering LinkedIn on re-runs and survives
/// transient upstream failures by serving stale entries.
pub struct CachingPhotoProvider {
    inner: Arc<dyn PhotoProvider>,
    dir: PathBuf,
    ttl: Duration,
}

#[derive(Serialize, Deserialize)]
struct Meta {
    source: String,
    content_type: String,
}

impl CachingPhotoProvider {
    pub fn new(inner: Arc<dyn PhotoProvider>, dir: impl Into<PathBuf>, ttl: Duration) -> Self {
        Self { inner, dir: dir.into(), ttl }
    }

    fn key(speaker: &Speaker) -> Option<String> {
        let identity = format!(
            "{}|{}",
            speaker.photo_url.as_deref().unwrap_or_default().trim(),
            speaker.linkedin_url.as_deref().unwrap_or_default().trim().trim_end_matches('/').to_lowercase()
        );
        (identity != "|").then(|| hex::encode(Sha256::digest(identity.as_bytes())))
    }

    async fn read(&self, key: &str) -> Option<(Photo, SystemTime)> {
        let img = self.dir.join(format!("{key}.img"));
        let meta_path = self.dir.join(format!("{key}.json"));
        let modified = tokio::fs::metadata(&img).await.ok()?.modified().ok()?;
        let bytes = tokio::fs::read(&img).await.ok()?;
        let meta: Meta = serde_json::from_slice(&tokio::fs::read(&meta_path).await.ok()?).ok()?;
        sniff_image(&bytes).ok()?;
        Some((Photo { bytes, content_type: meta.content_type, source: meta.source }, modified))
    }

    async fn write(&self, key: &str, photo: &Photo) -> Result<(), BoxError> {
        tokio::fs::create_dir_all(&self.dir).await?;
        let meta =
            serde_json::to_vec(&Meta { source: photo.source.clone(), content_type: photo.content_type.clone() })?;
        crate::sink::write_atomic(&self.dir.join(format!("{key}.json")), &meta).await?;
        crate::sink::write_atomic(&self.dir.join(format!("{key}.img")), &photo.bytes).await?;
        Ok(())
    }
}

#[async_trait]
impl PhotoProvider for CachingPhotoProvider {
    async fn fetch_photo(&self, speaker: &Speaker) -> Result<Option<Photo>, BoxError> {
        let Some(key) = Self::key(speaker) else {
            return self.inner.fetch_photo(speaker).await;
        };
        let cached = self.read(&key).await;
        if let Some((photo, modified)) = &cached {
            if modified.elapsed().unwrap_or(Duration::MAX) < self.ttl {
                debug!(speaker = %speaker.name, "photo cache hit");
                return Ok(Some(photo.clone()));
            }
        }
        match self.inner.fetch_photo(speaker).await {
            Ok(Some(photo)) => {
                if let Err(e) = self.write(&key, &photo).await {
                    warn!(error = %e, "failed to write photo cache");
                }
                Ok(Some(photo))
            }
            // Upstream unavailable → serve stale cache rather than a placeholder.
            Ok(None) | Err(_) if cached.is_some() => {
                warn!(speaker = %speaker.name, "serving stale cached photo");
                Ok(cached.map(|(p, _)| p))
            }
            other => other,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    struct Counting(AtomicUsize, bool);
    #[async_trait]
    impl PhotoProvider for Counting {
        async fn fetch_photo(&self, _: &Speaker) -> Result<Option<Photo>, BoxError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            if self.1 {
                return Err("down".into());
            }
            let png = {
                let mut buf = std::io::Cursor::new(Vec::new());
                image::RgbImage::new(2, 2).write_to(&mut buf, image::ImageFormat::Png).unwrap();
                buf.into_inner()
            };
            Ok(Some(Photo { bytes: png, content_type: "image/png".into(), source: "test".into() }))
        }
    }

    #[tokio::test]
    async fn caches_and_serves_stale() {
        let dir = tempfile::tempdir().unwrap();
        let speaker = Speaker {
            name: "A".into(),
            job_title: String::new(),
            company: None,
            linkedin_url: Some("https://linkedin.com/in/a".into()),
            photo_url: None,
            photo_data: None,
        };

        let inner = Arc::new(Counting(AtomicUsize::new(0), false));
        let cache = CachingPhotoProvider::new(inner.clone(), dir.path(), Duration::from_secs(3600));
        cache.fetch_photo(&speaker).await.unwrap().unwrap();
        cache.fetch_photo(&speaker).await.unwrap().unwrap();
        assert_eq!(inner.0.load(Ordering::SeqCst), 1);

        let failing = Arc::new(Counting(AtomicUsize::new(0), true));
        let stale = CachingPhotoProvider::new(failing, dir.path(), Duration::ZERO);
        assert_eq!(stale.fetch_photo(&speaker).await.unwrap().unwrap().source, "test");
    }
}
