use std::path::PathBuf;

use async_trait::async_trait;
use poster_core::{ArtifactLocations, ArtifactSink, PosterBundle, RunReport};
use serde_json::json;

use super::write_atomic;
use crate::BoxError;

/// Writes `<root>/<event>/<talk-slug>/{poster.png, poster.svg, caption.txt, alt.txt, post.json}`
/// plus `<root>/<event>/manifest.json` per run.
///
/// Locations are reported relative to `root`, prefixed with `public_base_url` when set
/// (e.g. `https://posters.example.com/artifacts`).
pub struct FsSink {
    root: PathBuf,
    public_base_url: Option<String>,
}

impl FsSink {
    pub fn new(root: impl Into<PathBuf>, public_base_url: Option<String>) -> Self {
        Self { root: root.into(), public_base_url: public_base_url.map(|u| u.trim_end_matches('/').to_owned()) }
    }

    fn locate(&self, rel: &str) -> String {
        match &self.public_base_url {
            Some(base) => format!("{base}/{rel}"),
            None => self.root.join(rel).display().to_string(),
        }
    }
}

#[async_trait]
impl ArtifactSink for FsSink {
    async fn store(&self, b: &PosterBundle) -> Result<ArtifactLocations, BoxError> {
        let rel_dir = format!("{}/{}", b.event_slug, b.slug);
        let dir = self.root.join(&rel_dir);
        tokio::fs::create_dir_all(&dir).await.map_err(|e| format!("create {}: {e}", dir.display()))?;

        let post = json!({
            "event_id": b.event_id,
            "talk_id": b.talk_id,
            "speaker_name": b.speaker_name,
            "caption": b.copy.caption,
            "alt_text": b.copy.alt_text,
            "caption_generated_by": b.copy.generated_by,
            "caption_fallback": b.copy.fallback,
            "photo_source": b.photo_source,
            "image": { "file": "poster.png", "width": b.poster.width, "height": b.poster.height },
        });
        write_atomic(&dir.join("poster.png"), &b.poster.png).await?;
        write_atomic(&dir.join("poster.svg"), b.poster.svg.as_bytes()).await?;
        write_atomic(&dir.join("caption.txt"), b.copy.caption.as_bytes()).await?;
        write_atomic(&dir.join("alt.txt"), b.copy.alt_text.as_bytes()).await?;
        write_atomic(&dir.join("post.json"), &serde_json::to_vec_pretty(&post)?).await?;

        Ok(["png", "svg", "caption", "post"]
            .into_iter()
            .zip(["poster.png", "poster.svg", "caption.txt", "post.json"])
            .map(|(k, f)| (k.to_owned(), self.locate(&format!("{rel_dir}/{f}"))))
            .collect())
    }

    async fn finalize(&self, report: &RunReport) -> Result<(), BoxError> {
        let dir = self.root.join(poster_core::text::slugify(&report.event_id));
        tokio::fs::create_dir_all(&dir).await?;
        write_atomic(&dir.join("manifest.json"), &serde_json::to_vec_pretty(report)?).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::{bundle, bundle_with_fallback, report};

    #[tokio::test]
    async fn writes_every_artifact_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let sink = FsSink::new(dir.path(), None);
        let locations = sink.store(&bundle()).await.unwrap();

        let talk_dir = dir.path().join("ev-1/t1-ada");
        assert_eq!(std::fs::read(talk_dir.join("poster.png")).unwrap(), [1, 2, 3]);
        assert_eq!(std::fs::read_to_string(talk_dir.join("poster.svg")).unwrap(), "<svg/>");
        assert_eq!(std::fs::read_to_string(talk_dir.join("caption.txt")).unwrap(), "Hi Ada");
        assert_eq!(std::fs::read_to_string(talk_dir.join("alt.txt")).unwrap(), "alt");
        let leftovers: Vec<_> = std::fs::read_dir(&talk_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n.contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "temp files left behind: {leftovers:?}");

        assert_eq!(locations.keys().collect::<Vec<_>>(), ["caption", "png", "post", "svg"]);
        assert_eq!(locations["png"], talk_dir.join("poster.png").display().to_string());
    }

    #[tokio::test]
    async fn post_json_describes_the_poster_and_any_caption_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let sink = FsSink::new(dir.path(), None);
        let post = |dir: &std::path::Path| -> serde_json::Value {
            serde_json::from_slice(&std::fs::read(dir.join("ev-1/t1-ada/post.json")).unwrap()).unwrap()
        };

        sink.store(&bundle()).await.unwrap();
        let p = post(dir.path());
        assert_eq!(p["talk_id"], "t1");
        assert_eq!(p["caption_generated_by"], "template");
        assert!(p["caption_fallback"].is_null());
        assert_eq!(p["image"], serde_json::json!({"file": "poster.png", "width": 10, "height": 10}));

        sink.store(&bundle_with_fallback()).await.unwrap();
        assert_eq!(post(dir.path())["caption_fallback"]["code"], "ai_auth_failed", "overwritten in place");
    }

    #[tokio::test]
    async fn public_base_url_is_used_for_locations() {
        let dir = tempfile::tempdir().unwrap();
        let sink = FsSink::new(dir.path(), Some("https://cdn.example.com/artifacts/".into()));
        let locations = sink.store(&bundle()).await.unwrap();
        assert_eq!(locations["png"], "https://cdn.example.com/artifacts/ev-1/t1-ada/poster.png");
        assert_eq!(locations["post"], "https://cdn.example.com/artifacts/ev-1/t1-ada/post.json");
    }

    #[tokio::test]
    async fn manifest_is_the_run_report_under_the_event_slug() {
        let dir = tempfile::tempdir().unwrap();
        let mut r = report();
        r.event_id = "Rust Baku 2026".into();
        FsSink::new(dir.path(), None).finalize(&r).await.unwrap();
        let manifest: RunReport =
            serde_json::from_slice(&std::fs::read(dir.path().join("rust-baku-2026/manifest.json")).unwrap()).unwrap();
        assert_eq!(manifest, r);
    }

    #[tokio::test]
    async fn unwritable_root_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("not-a-dir");
        std::fs::write(&file, "x").unwrap();
        let err = FsSink::new(&file, None).store(&bundle()).await.unwrap_err();
        assert!(err.to_string().contains("create"), "{err}");
    }
}
