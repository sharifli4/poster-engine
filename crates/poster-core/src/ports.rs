//! Ports: the only way the pipeline talks to the outside world.
//!
//! Implement one of these traits to attach a new platform, photo service, design
//! engine or publishing target. All are object safe and `Send + Sync`, so adapters can
//! be freely composed (chained, cached, fanned out) behind `Arc<dyn …>`.

use async_trait::async_trait;

use crate::domain::{
    ArtifactLocations, Event, Photo, PosterBundle, PosterJob, RenderedPoster, RunReport, SocialCopy, Speaker,
};

pub type BoxError = Box<dyn std::error::Error + Send + Sync + 'static>;

/// Loads events (with talks and speakers) from a community / event platform.
#[async_trait]
pub trait EventSource: Send + Sync {
    /// Return [`EventNotFound`](crate::EventNotFound) (boxed) when the event does not exist.
    async fn fetch_event(&self, event_id: &str) -> Result<Event, BoxError>;
}

/// Finds a profile photo for a speaker. `Ok(None)` means "no photo available" and
/// results in an initials placeholder; errors are logged and treated the same way.
#[async_trait]
pub trait PhotoProvider: Send + Sync {
    async fn fetch_photo(&self, speaker: &Speaker) -> Result<Option<Photo>, BoxError>;
}

/// Turns a job into a poster image.
#[async_trait]
pub trait PosterRenderer: Send + Sync {
    async fn render(&self, job: &PosterJob) -> Result<RenderedPoster, BoxError>;
}

/// Writes the social media caption and accessibility text for a poster.
#[async_trait]
pub trait CopyWriter: Send + Sync {
    async fn write(&self, job: &PosterJob) -> Result<SocialCopy, BoxError>;
}

/// Persists or publishes finished posters.
#[async_trait]
pub trait ArtifactSink: Send + Sync {
    async fn store(&self, bundle: &PosterBundle) -> Result<ArtifactLocations, BoxError>;

    /// Called once per run after all posters were processed.
    async fn finalize(&self, _report: &RunReport) -> Result<(), BoxError> {
        Ok(())
    }
}
