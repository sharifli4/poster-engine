use async_trait::async_trait;
use poster_core::{Photo, PhotoProvider, Speaker};

use super::sniff_image;
use crate::BoxError;

/// Uses the image uploaded with the request (`speaker.photo_data`, base64 or data URI).
/// No network access; safe for untrusted payloads.
pub struct UploadedPhotoProvider;

#[async_trait]
impl PhotoProvider for UploadedPhotoProvider {
    async fn fetch_photo(&self, speaker: &Speaker) -> Result<Option<Photo>, BoxError> {
        let Some(bytes) = speaker.decode_photo_data()? else {
            return Ok(None);
        };
        let content_type = sniff_image(&bytes)?.to_owned();
        Ok(Some(Photo { bytes, content_type, source: "upload".into() }))
    }
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;

    use super::*;

    fn speaker(photo_data: Option<String>) -> Speaker {
        Speaker {
            name: "A".into(),
            job_title: String::new(),
            company: None,
            linkedin_url: None,
            photo_url: None,
            photo_data,
        }
    }

    fn png() -> Vec<u8> {
        let mut out = std::io::Cursor::new(Vec::new());
        image::RgbImage::new(4, 4).write_to(&mut out, image::ImageFormat::Png).unwrap();
        out.into_inner()
    }

    #[tokio::test]
    async fn decodes_bare_base64_and_data_uri() {
        let b64 = base64::engine::general_purpose::STANDARD.encode(png());
        for raw in [b64.clone(), format!("data:image/png;base64,{b64}")] {
            let photo = UploadedPhotoProvider.fetch_photo(&speaker(Some(raw))).await.unwrap().unwrap();
            assert_eq!(photo.content_type, "image/png");
            assert_eq!(photo.source, "upload");
            assert_eq!(photo.bytes, png());
        }
    }

    #[tokio::test]
    async fn none_when_absent_error_when_garbage() {
        assert!(UploadedPhotoProvider.fetch_photo(&speaker(None)).await.unwrap().is_none());
        assert!(UploadedPhotoProvider.fetch_photo(&speaker(Some("!!!".into()))).await.is_err());
        let not_image = base64::engine::general_purpose::STANDARD.encode(b"hello world");
        assert!(UploadedPhotoProvider.fetch_photo(&speaker(Some(not_image))).await.is_err());
    }
}
