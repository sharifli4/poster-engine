//! Photo providers, composed by the engine into (first hit wins):
//!
//! 1. [`UploadedPhotoProvider`] – image uploaded in the payload (`speaker.photo_data`)
//! 2. [`ProfilePhotoStore`]   – photos speakers granted via "Sign in with LinkedIn"
//! 3. [`ResolverApiPhotoProvider`] – licensed enrichment API (cached, optional)
//! 4. [`LinkedInPhotoProvider`] – public profile `og:image`, best effort (cached)
//! 5. [`DirectPhotoProvider`] – organiser supplied `photo_url` (cached)

mod cache;
mod chain;
mod direct;
mod linkedin;
mod resolver;
mod store;
mod upload;

pub use cache::CachingPhotoProvider;
pub use chain::ChainPhotoProvider;
pub use direct::DirectPhotoProvider;
pub use linkedin::{extract_profile_image, normalize_profile_url, profile_handle, LinkedInPhotoProvider};
pub use resolver::{ResolverApiPhotoProvider, ResolverConfig};
pub use store::ProfilePhotoStore;
pub use upload::UploadedPhotoProvider;

use crate::BoxError;

/// Upper bound for a downloaded/loaded photo.
pub use poster_core::MAX_PHOTO_BYTES;

/// Verifies the bytes are a supported raster image and returns its MIME type.
pub fn sniff_image(bytes: &[u8]) -> Result<&'static str, BoxError> {
    let format = image::guess_format(bytes).map_err(|_| "data is not a recognised image")?;
    Ok(match format {
        image::ImageFormat::Png => "image/png",
        image::ImageFormat::Jpeg => "image/jpeg",
        image::ImageFormat::WebP => "image/webp",
        image::ImageFormat::Gif => "image/gif",
        other => return Err(format!("unsupported image format {other:?}").into()),
    })
}
