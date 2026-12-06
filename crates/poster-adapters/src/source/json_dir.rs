use std::path::PathBuf;

use async_trait::async_trait;
use poster_core::{Event, EventNotFound, EventSource};

use super::mapping::EventMapping;
use crate::BoxError;

/// Reads `<dir>/<event_id>.json`, mapped with an [`EventMapping`] (canonical by default).
pub struct JsonDirEventSource {
    dir: PathBuf,
    mapping: EventMapping,
}

impl JsonDirEventSource {
    pub fn new(dir: impl Into<PathBuf>, mapping: EventMapping) -> Self {
        Self { dir: dir.into(), mapping }
    }
}

#[async_trait]
impl EventSource for JsonDirEventSource {
    async fn fetch_event(&self, event_id: &str) -> Result<Event, BoxError> {
        let safe = !event_id.is_empty()
            && event_id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
            && !event_id.starts_with('.');
        if !safe {
            return Err(format!("event id '{event_id}' contains characters not allowed in file names").into());
        }
        let path = self.dir.join(format!("{event_id}.json"));
        let bytes = match tokio::fs::read(&path).await {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(Box::new(EventNotFound(event_id.into()))),
            Err(e) => return Err(format!("reading {}: {e}", path.display()).into()),
        };
        let payload: serde_json::Value = serde_json::from_slice(&bytes)?;
        Ok(self.mapping.map(&payload)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reads_and_rejects_traversal() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("e1.json"),
            r#"{"id":"e1","title":"T","community":"C","talks":[{"id":"a","title":"x","speaker":{"name":"N"}}]}"#,
        )
        .unwrap();
        let src = JsonDirEventSource::new(dir.path(), EventMapping::default());
        assert_eq!(src.fetch_event("e1").await.unwrap().talks.len(), 1);
        assert!(src.fetch_event("missing").await.unwrap_err().downcast_ref::<EventNotFound>().is_some());
        assert!(src.fetch_event("../etc/passwd").await.is_err());
    }
}
