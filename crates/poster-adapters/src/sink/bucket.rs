//! Object storage sink: S3 and anything S3-compatible (Cloudflare R2, MinIO, DigitalOcean
//! Spaces, Backblaze B2, Wasabi…), Google Cloud Storage and Azure Blob Storage.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use object_store::aws::{AmazonS3Builder, AmazonS3ConfigKey};
use object_store::azure::{AzureConfigKey, MicrosoftAzureBuilder};
use object_store::gcp::{GoogleCloudStorageBuilder, GoogleConfigKey};
use object_store::path::Path;
use object_store::signer::Signer;
use object_store::{Attribute, AttributeValue, Attributes, ObjectStore, ObjectStoreScheme, PutOptions, PutPayload};
use poster_core::{ArtifactLocations, ArtifactSink, PosterBundle, RunReport};
use serde::Deserialize;
use url::Url;

use crate::BoxError;

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BucketSinkConfig {
    /// `s3://bucket/prefix`, `gs://bucket/prefix` or `az://container/prefix`. For
    /// S3-compatible services use `s3://` plus `options.endpoint`.
    pub url: String,
    /// Public URL that maps to `url` (CDN, public bucket, custom domain). When set, the
    /// report links to `<public_base_url>/<event>/<poster>/poster.png`.
    #[serde(default)]
    pub public_base_url: Option<String>,
    /// For private buckets without `public_base_url`: link to pre-signed GET URLs that
    /// expire after this many seconds. Otherwise the report holds `s3://…` style URLs.
    #[serde(default)]
    pub presign_ttl_secs: Option<u64>,
    /// Provider options, e.g. `region`, `endpoint`, `access_key_id`, `secret_access_key`
    /// (S3), `service_account_key` (GCS), `account_name`, `access_key` (Azure). Standard
    /// environment credentials (`AWS_*`, `GOOGLE_*`, `AZURE_*`) are used too.
    #[serde(default)]
    pub options: BTreeMap<String, String>,
}

impl std::fmt::Debug for BucketSinkConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BucketSinkConfig")
            .field("url", &self.url)
            .field("public_base_url", &self.public_base_url)
            .field("presign_ttl_secs", &self.presign_ttl_secs)
            .field("options", &self.options.keys().collect::<Vec<_>>())
            .finish()
    }
}

/// Uploads every poster's files (and `manifest.json` per run) to a bucket.
pub struct BucketSink {
    store: Arc<dyn ObjectStore>,
    signer: Option<Arc<dyn Signer>>,
    prefix: Path,
    base_url: String,
    public_base_url: Option<String>,
    presign_ttl: Option<Duration>,
}

impl BucketSink {
    pub fn new(cfg: &BucketSinkConfig) -> Result<Self, BoxError> {
        let url = Url::parse(&cfg.url).map_err(|e| format!("bucket url '{}': {e}", cfg.url))?;
        let (scheme, prefix) = ObjectStoreScheme::parse(&url)
            .map_err(|e| format!("unsupported bucket url '{}' ({e}); use s3://, gs:// or az://", cfg.url))?;
        let (store, signer): (Arc<dyn ObjectStore>, Arc<dyn Signer>) = match scheme {
            ObjectStoreScheme::AmazonS3 => {
                let mut b = AmazonS3Builder::from_env().with_url(url.as_str());
                for (k, v) in &cfg.options {
                    b = b.with_config(option_key::<AmazonS3ConfigKey>(k)?, v);
                }
                let s = Arc::new(b.build()?);
                (s.clone(), s)
            }
            ObjectStoreScheme::GoogleCloudStorage => {
                let mut b = GoogleCloudStorageBuilder::from_env().with_url(url.as_str());
                for (k, v) in &cfg.options {
                    b = b.with_config(option_key::<GoogleConfigKey>(k)?, v);
                }
                let s = Arc::new(b.build()?);
                (s.clone(), s)
            }
            ObjectStoreScheme::MicrosoftAzure => {
                let mut b = MicrosoftAzureBuilder::from_env().with_url(url.as_str());
                for (k, v) in &cfg.options {
                    b = b.with_config(option_key::<AzureConfigKey>(k)?, v);
                }
                let s = Arc::new(b.build()?);
                (s.clone(), s)
            }
            other => return Err(format!("unsupported bucket scheme {other:?}; use s3://, gs:// or az://").into()),
        };
        let mut sink = Self::with_store(store, prefix, &cfg.url, cfg.public_base_url.clone());
        if let Some(ttl) = cfg.presign_ttl_secs {
            if !(1..=7 * 24 * 3600).contains(&ttl) {
                return Err("presign_ttl_secs must be between 1 and 604800 (7 days)".into());
            }
            sink.signer = Some(signer);
            sink.presign_ttl = Some(Duration::from_secs(ttl));
        }
        Ok(sink)
    }

    /// Any [`ObjectStore`] (also handy for tests with `InMemory`). `base_url` is what
    /// locations are reported under when there is no public URL, e.g. `s3://bucket/prefix`.
    pub fn with_store(
        store: Arc<dyn ObjectStore>,
        prefix: Path,
        base_url: &str,
        public_base_url: Option<String>,
    ) -> Self {
        Self {
            store,
            signer: None,
            prefix,
            base_url: base_url.trim_end_matches('/').to_owned(),
            public_base_url: public_base_url.map(|u| u.trim_end_matches('/').to_owned()),
            presign_ttl: None,
        }
    }

    fn key(&self, rel: &str) -> Path {
        rel.split('/').fold(self.prefix.clone(), |p, part| p.child(part))
    }

    async fn put(&self, rel: String, bytes: Vec<u8>, content_type: &'static str) -> Result<String, BoxError> {
        let key = self.key(&rel);
        let opts = PutOptions {
            attributes: Attributes::from_iter([(Attribute::ContentType, AttributeValue::from(content_type))]),
            ..Default::default()
        };
        self.store.put_opts(&key, PutPayload::from(bytes), opts).await.map_err(|e| format!("uploading {key}: {e}"))?;
        self.locate(&rel, &key).await
    }

    async fn locate(&self, rel: &str, key: &Path) -> Result<String, BoxError> {
        if let Some(base) = &self.public_base_url {
            return Ok(format!("{base}/{rel}"));
        }
        if let (Some(signer), Some(ttl)) = (&self.signer, self.presign_ttl) {
            let url = signer.signed_url(reqwest::Method::GET, key, ttl).await?;
            return Ok(url.to_string());
        }
        Ok(format!("{}/{rel}", self.base_url))
    }
}

fn option_key<K: std::str::FromStr>(key: &str) -> Result<K, BoxError> {
    key.parse().map_err(|_| format!("unknown bucket option '{key}'").into())
}

#[async_trait]
impl ArtifactSink for BucketSink {
    async fn store(&self, b: &PosterBundle) -> Result<ArtifactLocations, BoxError> {
        let dir = format!("{}/{}", b.event_slug, b.slug);
        let post = serde_json::json!({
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
        let (png, svg, caption, _alt, post) = futures::try_join!(
            self.put(format!("{dir}/poster.png"), b.poster.png.clone(), "image/png"),
            self.put(format!("{dir}/poster.svg"), b.poster.svg.clone().into_bytes(), "image/svg+xml"),
            self.put(format!("{dir}/caption.txt"), b.copy.caption.clone().into_bytes(), "text/plain; charset=utf-8"),
            self.put(format!("{dir}/alt.txt"), b.copy.alt_text.clone().into_bytes(), "text/plain; charset=utf-8"),
            self.put(format!("{dir}/post.json"), serde_json::to_vec_pretty(&post)?, "application/json"),
        )?;
        Ok(ArtifactLocations::from([
            ("png".to_owned(), png),
            ("svg".to_owned(), svg),
            ("caption".to_owned(), caption),
            ("post".to_owned(), post),
        ]))
    }

    async fn finalize(&self, report: &RunReport) -> Result<(), BoxError> {
        let rel = format!("{}/manifest.json", poster_core::text::slugify(&report.event_id));
        self.put(rel, serde_json::to_vec_pretty(report)?, "application/json").await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::{bundle, report};
    use object_store::memory::InMemory;

    #[tokio::test]
    async fn uploads_files_with_content_types_and_reports_locations() {
        let mem = Arc::new(InMemory::new());
        let sink = BucketSink::with_store(mem.clone(), Path::from("posters"), "s3://bkt/posters/", None);
        let locations = sink.store(&bundle()).await.unwrap();
        assert_eq!(locations["png"], "s3://bkt/posters/ev-1/t1-ada/poster.png");

        let got = mem.get(&Path::from("posters/ev-1/t1-ada/poster.png")).await.unwrap();
        assert_eq!(got.attributes.get(&Attribute::ContentType).unwrap().as_ref(), "image/png");
        assert_eq!(got.bytes().await.unwrap().as_ref(), [1, 2, 3]);
        assert!(mem.head(&Path::from("posters/ev-1/t1-ada/alt.txt")).await.is_ok());

        sink.finalize(&report()).await.unwrap();
        assert!(mem.head(&Path::from("posters/ev-1/manifest.json")).await.is_ok());
    }

    #[tokio::test]
    async fn public_base_url_wins() {
        let sink = BucketSink::with_store(
            Arc::new(InMemory::new()),
            Path::default(),
            "s3://bkt",
            Some("https://cdn.example.com/p/".into()),
        );
        let locations = sink.store(&bundle()).await.unwrap();
        assert_eq!(locations["png"], "https://cdn.example.com/p/ev-1/t1-ada/poster.png");
    }

    #[test]
    fn config_errors_are_reported() {
        let cfg = |url: &str, opts: &[(&str, &str)]| BucketSinkConfig {
            url: url.into(),
            public_base_url: None,
            presign_ttl_secs: None,
            options: opts.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
        };
        let err = |c| BucketSink::new(&c).err().unwrap().to_string();
        assert!(err(cfg("ftp://x/y", &[])).contains("unsupported"));
        assert!(err(cfg("s3://bkt/p", &[("regoin", "eu-central-1")])).contains("unknown bucket option 'regoin'"));
        // Valid S3-compatible config builds without network access.
        let ok = cfg("s3://bkt/p", &[("region", "auto"), ("endpoint", "https://acc.r2.cloudflarestorage.com")]);
        assert!(BucketSink::new(&ok).is_ok());
    }

    #[tokio::test]
    async fn presigned_urls_for_private_buckets() {
        let mut c = BucketSinkConfig {
            url: "s3://bkt/p".into(),
            public_base_url: None,
            presign_ttl_secs: Some(600),
            options: [("region", "eu-central-1"), ("access_key_id", "AKIDEXAMPLE"), ("secret_access_key", "secret")]
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        };
        let sink = BucketSink::new(&c).unwrap();
        let url = sink.locate("ev-1/t/poster.png", &sink.key("ev-1/t/poster.png")).await.unwrap();
        assert!(url.starts_with("https://") && url.contains("bkt") && url.contains("/p/ev-1/t/poster.png?"), "{url}");
        assert!(url.contains("X-Amz-Expires=600") && url.contains("X-Amz-Signature="), "{url}");
        c.presign_ttl_secs = Some(0);
        assert!(BucketSink::new(&c).is_err());
    }
}
