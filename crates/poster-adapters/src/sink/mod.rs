//! Artifact sinks: where finished posters go.

mod bucket;
mod fs;
mod webhook;

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
pub use bucket::{BucketSink, BucketSinkConfig};
pub use fs::FsSink;
use poster_core::{ArtifactLocations, ArtifactSink, PosterBundle, RunReport};
pub use webhook::{WebhookSink, WebhookSinkConfig};

use crate::BoxError;

/// Stores every bundle in all sinks; locations are merged (later sinks win on key clashes).
/// `finalize` is attempted on every sink, even after one fails, and all failures are reported.
pub struct FanoutSink {
    sinks: Vec<Arc<dyn ArtifactSink>>,
}

impl FanoutSink {
    pub fn new(sinks: Vec<Arc<dyn ArtifactSink>>) -> Self {
        Self { sinks }
    }
}

#[async_trait]
impl ArtifactSink for FanoutSink {
    async fn store(&self, bundle: &PosterBundle) -> Result<ArtifactLocations, BoxError> {
        let mut all = ArtifactLocations::new();
        for sink in &self.sinks {
            all.extend(sink.store(bundle).await?);
        }
        Ok(all)
    }

    async fn finalize(&self, report: &RunReport) -> Result<(), BoxError> {
        let mut errors = Vec::new();
        for sink in &self.sinks {
            if let Err(e) = sink.finalize(report).await {
                errors.push(e.to_string());
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; ").into())
        }
    }
}

/// Write via a temp file + rename so readers never observe half-written files.
pub(crate) async fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension(format!(
        "{}.tmp-{}",
        path.extension().and_then(|e| e.to_str()).unwrap_or(""),
        std::process::id()
    ));
    tokio::fs::write(&tmp, bytes).await?;
    tokio::fs::rename(&tmp, path).await
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::testkit::{bundle, report};

    /// A sink that records calls and fails on demand.
    #[derive(Default)]
    struct Probe {
        name: &'static str,
        fail_store: bool,
        fail_finalize: bool,
        calls: Mutex<Vec<&'static str>>,
    }

    impl Probe {
        fn new(name: &'static str, fail_store: bool, fail_finalize: bool) -> Arc<Self> {
            Arc::new(Self { name, fail_store, fail_finalize, calls: Mutex::default() })
        }
    }

    #[async_trait]
    impl ArtifactSink for Probe {
        async fn store(&self, _: &PosterBundle) -> Result<ArtifactLocations, BoxError> {
            self.calls.lock().unwrap().push("store");
            if self.fail_store {
                return Err(format!("{} store failed", self.name).into());
            }
            Ok(ArtifactLocations::from([
                (self.name.to_owned(), "x".to_owned()),
                ("png".to_owned(), format!("{}/poster.png", self.name)),
            ]))
        }

        async fn finalize(&self, _: &RunReport) -> Result<(), BoxError> {
            self.calls.lock().unwrap().push("finalize");
            if self.fail_finalize {
                return Err(format!("{} down", self.name).into());
            }
            Ok(())
        }
    }

    fn fanout(sinks: &[&Arc<Probe>]) -> FanoutSink {
        FanoutSink::new(sinks.iter().map(|s| Arc::clone(s) as Arc<dyn ArtifactSink>).collect())
    }

    #[tokio::test]
    async fn locations_are_merged_and_later_sinks_win() {
        let (a, b) = (Probe::new("fs", false, false), Probe::new("bucket", false, false));
        let locations = fanout(&[&a, &b]).store(&bundle()).await.unwrap();
        assert_eq!(locations["fs"], "x");
        assert_eq!(locations["bucket"], "x");
        assert_eq!(locations["png"], "bucket/poster.png");
    }

    #[tokio::test]
    async fn a_store_failure_stops_at_that_sink() {
        let (a, b) = (Probe::new("fs", true, false), Probe::new("hook", false, false));
        let err = fanout(&[&a, &b]).store(&bundle()).await.unwrap_err();
        assert_eq!(err.to_string(), "fs store failed");
        assert!(b.calls.lock().unwrap().is_empty(), "the poster is not announced if it wasn't stored");
    }

    #[tokio::test]
    async fn finalize_tries_every_sink_and_reports_all_failures() {
        let (a, b, c) =
            (Probe::new("fs", false, true), Probe::new("bucket", false, false), Probe::new("hook", false, true));
        let err = fanout(&[&a, &b, &c]).finalize(&report()).await.unwrap_err();
        assert_eq!(err.to_string(), "fs down; hook down");
        for p in [&a, &b, &c] {
            assert_eq!(*p.calls.lock().unwrap(), ["finalize"], "{}", p.name);
        }
        assert!(fanout(&[&b]).finalize(&report()).await.is_ok());
    }

    #[tokio::test]
    async fn write_atomic_replaces_existing_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("manifest.json");
        write_atomic(&path, b"old").await.unwrap();
        write_atomic(&path, b"new").await.unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
