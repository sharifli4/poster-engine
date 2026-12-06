//! Composition root: turns configuration into concrete adapters and pipelines.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use poster_adapters::context::Formatting;
use poster_adapters::copy::{AiCircuit, AiCopyConfig, ClaudeCopyWriter, TemplateCopyWriter};
use poster_adapters::http::HttpClient;
use poster_adapters::photo::{
    CachingPhotoProvider, ChainPhotoProvider, DirectPhotoProvider, LinkedInPhotoProvider, ProfilePhotoStore,
    ResolverApiPhotoProvider, UploadedPhotoProvider,
};
use poster_adapters::render::SvgPosterRenderer;
use poster_adapters::sink::{BucketSink, FanoutSink, FsSink, WebhookSink};
use poster_adapters::source::{HttpEventSource, JsonDirEventSource, SqlEventSource};
use poster_core::{ArtifactSink, BoxError, CopyWriter, Event, EventSource, PhotoProvider, Pipeline, PosterRenderer};

use crate::ai_settings::{self, AiDefaults, AiRequest, AiSettingsError};
use crate::config::{AppConfig, SourceConfig};
use crate::consent::LinkedInConsent;

/// Placeholder for push-only deployments.
struct NoSource;

#[async_trait]
impl EventSource for NoSource {
    async fn fetch_event(&self, _: &str) -> Result<Event, BoxError> {
        Err("no event source configured (source.kind = \"none\"); push events instead".into())
    }
}

/// Built adapters, shareable between pipelines.
pub struct Components {
    pub source: Arc<dyn EventSource>,
    pub trusted_photos: Arc<dyn PhotoProvider>,
    pub untrusted_photos: Arc<dyn PhotoProvider>,
    pub renderer: Arc<dyn PosterRenderer>,
    pub copy: Arc<dyn CopyWriter>,
    pub sink: Arc<dyn ArtifactSink>,
    pub concurrency: usize,
    pub require_photo: bool,
    pub consent: Option<Arc<LinkedInConsent>>,
    /// Pieces needed to build a per-call AI caption writer.
    template_copy: Arc<TemplateCopyWriter>,
    ai_default: Option<AiCopyConfig>,
    ai_http: HttpClient,
    /// Circuit breaker for the server's own API key, shared by every writer that uses it,
    /// so a revoked key or empty balance is discovered once, not once per run.
    server_ai_circuit: Arc<AiCircuit>,
    formatting: Formatting,
    max_caption_chars: usize,
}

impl Components {
    pub fn build(cfg: &AppConfig, public_base_url: Option<String>) -> Result<Self> {
        let trusted_http = HttpClient::new(&cfg.http).map_err(|e| anyhow!("http client: {e}"))?;
        let photo_http = HttpClient::new(&cfg.photos.http).map_err(|e| anyhow!("photo http client: {e}"))?;

        let source: Arc<dyn EventSource> = match &cfg.source {
            SourceConfig::Sql(sql) => {
                Arc::new(SqlEventSource::connect_lazy(sql).map_err(|e| anyhow!("sql source: {e}"))?)
            }
            SourceConfig::Http(http) => Arc::new(
                HttpEventSource::new(trusted_http.clone(), http.clone()).map_err(|e| anyhow!("http source: {e}"))?,
            ),
            SourceConfig::JsonDir { dir, mapping } => Arc::new(JsonDirEventSource::new(dir, mapping.clone())),
            SourceConfig::None => Arc::new(NoSource),
        };

        let ttl = Duration::from_secs(cfg.photos.cache_ttl_hours * 3600);
        let cached = |name: &str, p: Arc<dyn PhotoProvider>| -> Arc<dyn PhotoProvider> {
            match &cfg.photos.cache_dir {
                Some(dir) => Arc::new(CachingPhotoProvider::new(p, dir.join(name), ttl)),
                None => p,
            }
        };
        let consent_store = cfg.photos.consent_store_dir.as_ref().map(ProfilePhotoStore::new);

        let mut remote = ChainPhotoProvider::new();
        if let Some(resolver) = &cfg.photos.resolver {
            let r = ResolverApiPhotoProvider::new(photo_http.clone(), resolver.clone())
                .map_err(|e| anyhow!("photo resolver: {e}"))?;
            remote = remote.then("resolver", Arc::new(r));
        }
        if cfg.photos.linkedin {
            let linkedin = LinkedInPhotoProvider::new(photo_http.clone())
                .min_interval(Duration::from_millis(cfg.photos.linkedin_min_interval_ms));
            remote = remote.then("linkedin", Arc::new(linkedin));
        }
        let remote = cached("remote", Arc::new(remote));

        // Order: a photo uploaded with the payload (always honoured, as an explicit choice
        // that replaces LinkedIn), then LinkedIn (speaker consent → enrichment API → public
        // profile), then — unless LinkedIn-only mode is on — the organiser's photo_url.
        let linkedin_only = cfg.photos.require_linkedin_photo;
        let photos = |local: bool| -> Arc<dyn PhotoProvider> {
            let mut chain = ChainPhotoProvider::new().then("upload", Arc::new(UploadedPhotoProvider));
            if let Some(store) = &consent_store {
                chain = chain.then("linkedin-consent", Arc::new(store.clone()));
            }
            chain = chain.then("linkedin", Arc::clone(&remote));
            if cfg.photos.direct && !linkedin_only {
                let mut direct = DirectPhotoProvider::new(photo_http.clone());
                if local && cfg.photos.allow_local_files {
                    direct = direct.allow_local_files(&cfg.base_dir);
                }
                chain = chain.then("photo_url", cached("direct", Arc::new(direct)));
            }
            Arc::new(chain)
        };

        let consent = match (&cfg.linkedin_consent, &consent_store) {
            (Some(c), Some(store)) => {
                Some(Arc::new(LinkedInConsent::new(c.clone(), trusted_http.clone(), store.clone())?))
            }
            (Some(_), None) => anyhow::bail!("linkedin_consent requires photos.consent_store_dir"),
            _ => None,
        };

        let renderer = SvgPosterRenderer::new(cfg.poster.clone(), cfg.formatting.clone())
            .map_err(|e| anyhow!("poster renderer: {e}"))?;
        let template = Arc::new(
            TemplateCopyWriter::new(cfg.copy.clone(), cfg.formatting.clone())
                .map_err(|e| anyhow!("copy writer: {e}"))?,
        );
        // Optional AI captions; the template stays the fallback for every failure.
        let server_ai_circuit = Arc::new(AiCircuit::new());
        let copy: Arc<dyn CopyWriter> = match &cfg.copy.ai {
            Some(ai) => Arc::new(
                ClaudeCopyWriter::new(
                    trusted_http.clone(),
                    ai.clone(),
                    Arc::clone(&template),
                    cfg.formatting.clone(),
                    cfg.copy.max_caption_chars,
                )
                .map_err(|e| anyhow!("AI copy writer: {e}"))?
                .with_circuit(Arc::clone(&server_ai_circuit)),
            ),
            None => Arc::clone(&template) as Arc<dyn CopyWriter>,
        };

        // Later sinks win on location key clashes, so bucket URLs replace local ones.
        let mut sinks: Vec<Arc<dyn ArtifactSink>> = Vec::new();
        if cfg.output.local {
            std::fs::create_dir_all(&cfg.output.dir)
                .with_context(|| format!("creating output dir {}", cfg.output.dir.display()))?;
            sinks.push(Arc::new(FsSink::new(&cfg.output.dir, public_base_url)));
        }
        if let Some(bucket) = &cfg.output.bucket {
            sinks.push(Arc::new(BucketSink::new(bucket).map_err(|e| anyhow!("bucket sink: {e}"))?));
        }
        if let Some(webhook) = &cfg.output.webhook {
            sinks.push(Arc::new(
                WebhookSink::new(trusted_http.clone(), webhook.clone()).map_err(|e| anyhow!("webhook sink: {e}"))?,
            ));
        }

        Ok(Self {
            source,
            trusted_photos: photos(true),
            untrusted_photos: photos(false),
            renderer: Arc::new(renderer),
            copy,
            sink: Arc::new(FanoutSink::new(sinks)),
            concurrency: cfg.pipeline.concurrency,
            require_photo: cfg.photos.require_linkedin_photo,
            consent,
            template_copy: template,
            ai_default: cfg.copy.ai.clone(),
            ai_http: trusted_http,
            server_ai_circuit,
            formatting: cfg.formatting.clone(),
            max_caption_chars: cfg.copy.max_caption_chars,
        })
    }

    /// Connect links for every speaker of an event (requires `linkedin_consent`).
    pub async fn linkedin_links(&self, event_id: &str) -> Result<Vec<SpeakerLink>> {
        let consent = self.consent.as_ref().ok_or_else(|| anyhow!("linkedin_consent is not configured"))?;
        let event = self.source.fetch_event(event_id).await.map_err(|e| anyhow!("{e}"))?;
        let mut out = Vec::new();
        for talk in &event.talks {
            let s = &talk.speaker;
            let (connect_url, has_photo) = match s.linkedin_url.as_deref().filter(|u| !u.trim().is_empty()) {
                Some(u) => match consent.connect_link(u) {
                    Ok(link) => (Some(link), consent.store().get(u).await.ok().flatten().is_some()),
                    Err(_) => (None, false),
                },
                None => (None, false),
            };
            out.push(SpeakerLink {
                talk_id: talk.id.clone(),
                speaker_name: s.name.clone(),
                linkedin_url: s.linkedin_url.clone(),
                connect_url,
                has_consented_photo: has_photo,
            });
        }
        Ok(out)
    }

    /// The server's AI defaults (for `GET /v1/ai`).
    pub fn ai_defaults(&self) -> AiDefaults {
        ai_settings::defaults(self.ai_default.as_ref())
    }

    /// Pipeline for one call. `ai` carries per-call AI caption parameters; `None` (or an empty
    /// object) uses the server defaults. Cheap: only the caption writer is created per call.
    pub fn pipeline_for(&self, trusted: bool, ai: Option<&AiRequest>) -> Result<Pipeline, AiSettingsError> {
        let Some(ai) = ai.filter(|a| !a.is_empty()) else {
            return Ok(self.pipeline(trusted));
        };
        let copy: Arc<dyn CopyWriter> = match ai.resolve(self.ai_default.as_ref())? {
            Some(cfg) => {
                // Same key as the server: share its breaker. A caller's own key gets a fresh
                // one, which lives for this run only.
                let uses_server_key = self.ai_default.as_ref().is_some_and(|d| d.api_key == cfg.api_key);
                let writer = ClaudeCopyWriter::new(
                    self.ai_http.clone(),
                    cfg,
                    Arc::clone(&self.template_copy),
                    self.formatting.clone(),
                    self.max_caption_chars,
                )
                .map_err(|e| AiSettingsError(vec![poster_core::Problem::at("ai", e.to_string())]))?;
                let writer =
                    if uses_server_key { writer.with_circuit(Arc::clone(&self.server_ai_circuit)) } else { writer };
                Arc::new(writer)
            }
            None => Arc::clone(&self.template_copy) as Arc<dyn CopyWriter>,
        };
        Ok(self.assemble(trusted, copy))
    }

    /// `trusted` pipelines may read local photo files (when enabled); untrusted ones —
    /// used for payloads pushed over HTTP — never do.
    pub fn pipeline(&self, trusted: bool) -> Pipeline {
        self.assemble(trusted, Arc::clone(&self.copy))
    }

    fn assemble(&self, trusted: bool, copy: Arc<dyn CopyWriter>) -> Pipeline {
        Pipeline::builder()
            .source(Arc::clone(&self.source))
            .photos(Arc::clone(if trusted { &self.trusted_photos } else { &self.untrusted_photos }))
            .renderer(Arc::clone(&self.renderer))
            .copy_writer(copy)
            .sink(Arc::clone(&self.sink))
            .concurrency(self.concurrency)
            .require_photo(self.require_photo)
            .build()
            .expect("all components provided")
    }
}

#[derive(Debug, serde::Serialize)]
pub struct SpeakerLink {
    pub talk_id: String,
    pub speaker_name: String,
    pub linkedin_url: Option<String>,
    /// `None` when the speaker has no (valid) LinkedIn URL.
    pub connect_url: Option<String>,
    pub has_consented_photo: bool,
}
