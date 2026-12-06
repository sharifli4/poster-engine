//! # poster-adapters
//!
//! Ready-made implementations of the `poster-core` ports. Each module is independent
//! and can be swapped for your own implementation of the same trait.
//!
//! | Port            | Adapters                                                                 |
//! |-----------------|--------------------------------------------------------------------------|
//! | `EventSource`   | [`source::SqlEventSource`], [`source::HttpEventSource`], [`source::JsonDirEventSource`] |
//! | `PhotoProvider` | [`photo::DirectPhotoProvider`], [`photo::LinkedInPhotoProvider`], [`photo::ChainPhotoProvider`], [`photo::CachingPhotoProvider`] |
//! | `PosterRenderer`| [`render::SvgPosterRenderer`] (Jinja SVG templates → PNG via resvg)      |
//! | `CopyWriter`    | [`copy::TemplateCopyWriter`]                                             |
//! | `ArtifactSink`  | [`sink::FsSink`], [`sink::WebhookSink`], [`sink::FanoutSink`]            |

pub mod context;
pub mod copy;
pub mod http;
pub mod photo;
pub mod render;
pub mod sink;
pub mod source;
#[cfg(test)]
pub(crate) mod testkit;

pub use poster_core::BoxError;
