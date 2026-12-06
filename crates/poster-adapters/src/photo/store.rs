use std::path::PathBuf;

use async_trait::async_trait;
use poster_core::{Photo, PhotoProvider, Speaker};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::linkedin::profile_handle;
use super::sniff_image;
use crate::sink::write_atomic;
use crate::BoxError;

/// Durable store of photos speakers provided themselves (e.g. via "Sign in with LinkedIn"),
/// keyed by LinkedIn profile handle. Entries never expire; a new consent overwrites.
#[derive(Clone)]
pub struct ProfilePhotoStore {
    dir: PathBuf,
}

#[derive(Serialize, Deserialize)]
struct Meta {
    profile: String,
    content_type: String,
    source: String,
    stored_at: chrono::DateTime<chrono::Utc>,
}

impl ProfilePhotoStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    fn key(linkedin_url: &str) -> Result<String, BoxError> {
        Ok(hex::encode(Sha256::digest(profile_handle(linkedin_url)?.as_bytes())))
    }

    pub async fn put(&self, linkedin_url: &str, photo: &Photo) -> Result<(), BoxError> {
        sniff_image(&photo.bytes)?;
        let key = Self::key(linkedin_url)?;
        tokio::fs::create_dir_all(&self.dir).await?;
        let meta = Meta {
            profile: linkedin_url.to_owned(),
            content_type: photo.content_type.clone(),
            source: photo.source.clone(),
            stored_at: chrono::Utc::now(),
        };
        write_atomic(&self.dir.join(format!("{key}.img")), &photo.bytes).await?;
        write_atomic(&self.dir.join(format!("{key}.json")), &serde_json::to_vec_pretty(&meta)?).await?;
        Ok(())
    }

    pub async fn get(&self, linkedin_url: &str) -> Result<Option<Photo>, BoxError> {
        let key = Self::key(linkedin_url)?;
        let img = self.dir.join(format!("{key}.img"));
        let bytes = match tokio::fs::read(&img).await {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let meta: Meta = serde_json::from_slice(&tokio::fs::read(self.dir.join(format!("{key}.json"))).await?)?;
        Ok(Some(Photo { bytes, content_type: meta.content_type, source: meta.source }))
    }
}

#[async_trait]
impl PhotoProvider for ProfilePhotoStore {
    async fn fetch_photo(&self, speaker: &Speaker) -> Result<Option<Photo>, BoxError> {
        match speaker.linkedin_url.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(url) => self.get(url).await,
            None => Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn stores_by_handle_across_url_variants() {
        let dir = tempfile::tempdir().unwrap();
        let store = ProfilePhotoStore::new(dir.path());
        let mut png = std::io::Cursor::new(Vec::new());
        image::RgbImage::new(4, 4).write_to(&mut png, image::ImageFormat::Png).unwrap();
        let photo =
            Photo { bytes: png.into_inner(), content_type: "image/png".into(), source: "linkedin-consent".into() };
        store.put("https://www.linkedin.com/in/Ada-Lovelace/", &photo).await.unwrap();
        let got = store.get("linkedin.com/in/ada-lovelace?trk=abc").await.unwrap().unwrap();
        assert_eq!(got.source, "linkedin-consent");
        assert!(store.get("https://linkedin.com/in/someone-else").await.unwrap().is_none());
    }
}
