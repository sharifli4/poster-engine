use std::sync::Arc;

use chrono::Utc;
use futures::stream::{self, StreamExt};
use tracing::{info, instrument, warn};

use crate::domain::{
    Event, InlineImage, PosterBundle, PosterJob, PosterOutput, RunReport, RunWarning, Talk, TalkFailure,
};
use crate::error::{EventNotFound, PipelineError, Problem, Stage};
use crate::ports::{ArtifactSink, CopyWriter, EventSource, PhotoProvider, PosterRenderer};
use crate::text::slugify;

/// Per-run options.
#[derive(Debug, Clone, Default)]
pub struct RunOptions {
    /// Only produce posters for these talk ids (all talks when `None`).
    pub talk_ids: Option<Vec<String>>,
    /// Uploaded speaker photos keyed by talk id (base64 or `data:image/…;base64,` URI).
    /// Each one sets that talk's `speaker.photo_data`, overriding what the source returned.
    pub photos: std::collections::BTreeMap<String, String>,
    /// Embed each poster PNG (base64) in the returned report as `posters[].image`.
    pub include_images: bool,
    /// Correlation id copied into the report (and so into `manifest.json` and the
    /// `run.completed` webhook), e.g. the async job id.
    pub run_id: Option<String>,
    /// Called with the running totals once the talks are known and after each talk.
    pub progress: Option<ProgressHook>,
}

/// Running totals of a run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Progress {
    /// Talks to process.
    pub total: usize,
    /// Talks finished so far, successfully or not.
    pub done: usize,
    /// Of `done`, how many failed.
    pub failed: usize,
}

/// Progress callback for [`RunOptions::progress`]. Must be quick and must not block.
#[derive(Clone)]
pub struct ProgressHook(pub Arc<dyn Fn(Progress) + Send + Sync>);

impl ProgressHook {
    pub fn new(f: impl Fn(Progress) + Send + Sync + 'static) -> Self {
        Self(Arc::new(f))
    }
}

impl std::fmt::Debug for ProgressHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ProgressHook")
    }
}

/// The end-to-end flow: event → (photo → render ∥ copy → store) per talk → finalize.
///
/// Build with [`Pipeline::builder`]. Cheap to share (`Arc` everything) and safe to run
/// concurrently for different events.
#[derive(Clone)]
pub struct Pipeline {
    source: Arc<dyn EventSource>,
    photos: Arc<dyn PhotoProvider>,
    renderer: Arc<dyn PosterRenderer>,
    copy: Arc<dyn CopyWriter>,
    sink: Arc<dyn ArtifactSink>,
    concurrency: usize,
    require_photo: bool,
}

#[derive(Default)]
pub struct PipelineBuilder {
    source: Option<Arc<dyn EventSource>>,
    photos: Option<Arc<dyn PhotoProvider>>,
    renderer: Option<Arc<dyn PosterRenderer>>,
    copy: Option<Arc<dyn CopyWriter>>,
    sink: Option<Arc<dyn ArtifactSink>>,
    concurrency: Option<usize>,
    require_photo: bool,
}

impl PipelineBuilder {
    pub fn source(mut self, v: Arc<dyn EventSource>) -> Self {
        self.source = Some(v);
        self
    }
    pub fn photos(mut self, v: Arc<dyn PhotoProvider>) -> Self {
        self.photos = Some(v);
        self
    }
    pub fn renderer(mut self, v: Arc<dyn PosterRenderer>) -> Self {
        self.renderer = Some(v);
        self
    }
    pub fn copy_writer(mut self, v: Arc<dyn CopyWriter>) -> Self {
        self.copy = Some(v);
        self
    }
    pub fn sink(mut self, v: Arc<dyn ArtifactSink>) -> Self {
        self.sink = Some(v);
        self
    }
    /// Maximum number of talks processed in parallel (default 4).
    pub fn concurrency(mut self, n: usize) -> Self {
        self.concurrency = Some(n.max(1));
        self
    }

    /// When true, a talk without a photo fails at the `photo` stage instead of falling back
    /// to an initials placeholder.
    pub fn require_photo(mut self, yes: bool) -> Self {
        self.require_photo = yes;
        self
    }

    /// Fails with the name of the first missing component.
    pub fn build(self) -> Result<Pipeline, &'static str> {
        Ok(Pipeline {
            source: self.source.ok_or("event source")?,
            photos: self.photos.ok_or("photo provider")?,
            renderer: self.renderer.ok_or("poster renderer")?,
            copy: self.copy.ok_or("copy writer")?,
            sink: self.sink.ok_or("artifact sink")?,
            concurrency: self.concurrency.unwrap_or(4),
            require_photo: self.require_photo,
        })
    }
}

impl Pipeline {
    pub fn builder() -> PipelineBuilder {
        PipelineBuilder::default()
    }

    /// Pull mode: load the event from the configured source, then run.
    #[instrument(skip(self, opts))]
    pub async fn run_for_event_id(&self, event_id: &str, opts: &RunOptions) -> Result<RunReport, PipelineError> {
        let event = self.source.fetch_event(event_id).await.map_err(|source| {
            if source.downcast_ref::<EventNotFound>().is_some() {
                PipelineError::NotFound(event_id.to_owned())
            } else {
                PipelineError::Source { event_id: event_id.to_owned(), source }
            }
        })?;
        self.run_for_event(event, opts).await
    }

    /// Push mode: run for an event supplied by the caller (webhook, file, …).
    #[instrument(skip_all, fields(event_id = %event.id))]
    pub async fn run_for_event(&self, event: Event, opts: &RunOptions) -> Result<RunReport, PipelineError> {
        let event = Self::prepare(event, opts)?;
        self.run_prepared(event, opts).await
    }

    /// Checks a request without doing any work: applies uploaded photos, validates the
    /// event and the requested talk ids (reporting every problem at once), and keeps only
    /// the requested talks. Lets callers reject bad input before queuing a run.
    pub fn prepare(mut event: Event, opts: &RunOptions) -> Result<Event, PipelineError> {
        // Everything wrong with the request is reported at once.
        let mut problems = Vec::new();
        for (talk_id, data) in &opts.photos {
            match event.talks.iter_mut().find(|t| &t.id == talk_id) {
                Some(talk) => talk.speaker.photo_data = Some(data.clone()),
                None => problems.push(Problem::at(format!("photos.{talk_id}"), format!("no talk with id '{talk_id}'"))),
            }
        }
        if let Err(mut invalid) = event.validate() {
            problems.append(&mut invalid);
        }
        for (i, id) in opts.talk_ids.iter().flatten().enumerate() {
            if !event.talks.iter().any(|t| &t.id == id) {
                problems.push(Problem::at(format!("talk_ids[{i}]"), format!("no talk with id '{id}'")));
            }
        }
        if !problems.is_empty() {
            return Err(PipelineError::Invalid(problems));
        }
        if let Some(wanted) = &opts.talk_ids {
            event.talks.retain(|t| wanted.contains(&t.id));
        }
        Ok(event)
    }

    /// Runs an event that went through [`prepare`](Self::prepare).
    #[instrument(skip_all, fields(event_id = %event.id))]
    pub async fn run_prepared(&self, mut event: Event, opts: &RunOptions) -> Result<RunReport, PipelineError> {
        let talks = std::mem::take(&mut event.talks);
        let order: Vec<String> = talks.iter().map(|t| t.id.clone()).collect();
        let event = Arc::new(Event { talks: talks.clone(), ..event });
        info!(talks = talks.len(), "generating posters");

        let mut progress = Progress { total: talks.len(), ..Progress::default() };
        let report_progress = |p: Progress| {
            if let Some(hook) = &opts.progress {
                (hook.0)(p);
            }
        };
        report_progress(progress);
        let results: Vec<Result<(PosterOutput, Option<InlineImage>), TalkFailure>> = stream::iter(talks)
            .map(|talk| self.process_talk(Arc::clone(&event), talk, opts.include_images))
            .buffer_unordered(self.concurrency)
            .inspect(|r| {
                progress.done += 1;
                progress.failed += usize::from(r.is_err());
                report_progress(progress);
            })
            .collect()
            .await;

        let (mut posters, mut failures, mut images) = (Vec::new(), Vec::new(), Vec::new());
        for r in results {
            match r {
                Ok((p, image)) => {
                    images.push((p.talk_id.clone(), image));
                    posters.push(p);
                }
                Err(f) => failures.push(f),
            }
        }
        let position = |id: &str| order.iter().position(|o| o == id).unwrap_or(usize::MAX);
        posters.sort_by_key(|p| position(&p.talk_id));
        failures.sort_by_key(|f| position(&f.talk_id));
        let warnings = caption_fallback_warnings(&posters);

        let report = RunReport {
            event_id: event.id.clone(),
            event_title: event.title.clone(),
            status: RunReport::status_for(posters.len(), failures.len()),
            generated_at: Utc::now(),
            posters,
            failures,
            warnings,
            run_id: opts.run_id.clone(),
        };
        // The posters are already stored, so a failing summary (manifest, run webhook)
        // must not turn a successful run into an error. It becomes a warning instead.
        let mut report = report;
        if let Err(err) = self.sink.finalize(&report).await {
            warn!(error = %err, "run finalisation failed; posters were stored");
            report.warnings.push(RunWarning { code: RunWarning::FINALIZE_FAILED.into(), message: err.to_string() });
        }
        info!(status = ?report.status, posters = report.posters.len(), failures = report.failures.len(), "run finished");

        // Images are attached only now, after the sinks saw the report.
        for (talk_id, image) in images {
            if let Some(p) = report.posters.iter_mut().find(|p| p.talk_id == talk_id) {
                p.image = image;
            }
        }
        Ok(report)
    }

    #[instrument(skip_all, fields(talk_id = %talk.id))]
    async fn process_talk(
        &self,
        event: Arc<Event>,
        talk: Talk,
        include_image: bool,
    ) -> Result<(PosterOutput, Option<InlineImage>), TalkFailure> {
        let fail = |stage: Stage, err: crate::BoxError| {
            warn!(%stage, error = %err, "talk failed");
            let code = crate::CodedError::code_of(&err).map(str::to_owned);
            TalkFailure { talk_id: talk.id.clone(), stage, code, message: err.to_string() }
        };

        // Unless photos are required, photo problems are not fatal: the renderer falls back
        // to initials.
        let photo = match self.photos.fetch_photo(&talk.speaker).await {
            Ok(Some(photo)) => Some(photo),
            Ok(None) if self.require_photo => {
                return Err(fail(Stage::Photo, format!("no photo found for speaker '{}'", talk.speaker.name).into()))
            }
            Err(err) if self.require_photo => return Err(fail(Stage::Photo, err)),
            Ok(None) => None,
            Err(err) => {
                warn!(error = %err, "photo lookup failed; using placeholder");
                None
            }
        };

        let job = PosterJob { event: Arc::clone(&event), talk: talk.clone(), photo };
        let (poster, copy) = futures::join!(self.renderer.render(&job), self.copy.write(&job));
        let poster = poster.map_err(|e| fail(Stage::Render, e))?;
        let copy = copy.map_err(|e| fail(Stage::Copy, e))?;

        let bundle = PosterBundle {
            event_id: event.id.clone(),
            event_slug: slugify(&event.id),
            talk_id: talk.id.clone(),
            slug: slugify(&format!("{}-{}", talk.id, talk.speaker.name)),
            speaker_name: talk.speaker.name.clone(),
            poster,
            copy,
            photo_source: job.photo.as_ref().map(|p| p.source.clone()),
        };
        let locations = self.sink.store(&bundle).await.map_err(|e| fail(Stage::Store, e))?;
        let image = include_image.then(|| {
            use base64::Engine as _;
            InlineImage {
                content_type: "image/png".into(),
                width: bundle.poster.width,
                height: bundle.poster.height,
                base64: base64::engine::general_purpose::STANDARD.encode(&bundle.poster.png),
            }
        });

        let output = PosterOutput {
            talk_id: bundle.talk_id,
            slug: bundle.slug,
            speaker_name: bundle.speaker_name,
            caption: bundle.copy.caption,
            alt_text: bundle.copy.alt_text,
            caption_generated_by: bundle.copy.generated_by,
            caption_fallback: bundle.copy.fallback,
            photo_source: bundle.photo_source,
            locations,
            image: None,
        };
        Ok((output, image))
    }
}

/// One warning per fallback reason, e.g. "3 of 5 captions used the template: …".
fn caption_fallback_warnings(posters: &[PosterOutput]) -> Vec<RunWarning> {
    let mut by_code: std::collections::BTreeMap<&str, (usize, &str)> = std::collections::BTreeMap::new();
    for f in posters.iter().filter_map(|p| p.caption_fallback.as_ref()) {
        by_code.entry(f.code.as_str()).or_insert((0, f.message.as_str())).0 += 1;
    }
    by_code
        .into_iter()
        .map(|(code, (n, message))| RunWarning {
            code: code.to_owned(),
            message: format!("{n} of {} captions used the template: {message}", posters.len()),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    use async_trait::async_trait;

    use super::*;
    use crate::domain::*;
    use crate::ports::BoxError;

    struct MemSource(Option<Event>);
    #[async_trait]
    impl EventSource for MemSource {
        async fn fetch_event(&self, id: &str) -> Result<Event, BoxError> {
            self.0.clone().ok_or_else(|| Box::new(EventNotFound(id.into())) as BoxError)
        }
    }

    struct Photos;
    #[async_trait]
    impl PhotoProvider for Photos {
        async fn fetch_photo(&self, s: &Speaker) -> Result<Option<Photo>, BoxError> {
            match s.name.as_str() {
                "Broken Photo" => Err("linkedin blocked".into()),
                _ => Ok(Some(Photo { bytes: vec![1], content_type: "image/png".into(), source: "fake".into() })),
            }
        }
    }

    struct Renderer;
    #[async_trait]
    impl PosterRenderer for Renderer {
        async fn render(&self, job: &PosterJob) -> Result<RenderedPoster, BoxError> {
            if job.talk.title == "explode" {
                return Err("boom".into());
            }
            Ok(RenderedPoster { png: vec![0], svg: "<svg/>".into(), width: 1, height: 1 })
        }
    }

    struct Copy;
    #[async_trait]
    impl CopyWriter for Copy {
        async fn write(&self, job: &PosterJob) -> Result<SocialCopy, BoxError> {
            if job.talk.title == "strict" {
                return Err(Box::new(crate::CodedError::new("ai_auth_failed", "Claude rejected the API key")));
            }
            let fallback = (job.talk.title == "fallback")
                .then(|| CaptionFallback { code: "ai_unavailable".into(), message: "Claude is unavailable".into() });
            Ok(SocialCopy {
                caption: format!("Hi {}", job.talk.speaker.name),
                alt_text: "alt".into(),
                generated_by: "test".into(),
                fallback,
            })
        }
    }

    #[derive(Default)]
    struct Sink {
        stored: Mutex<Vec<String>>,
        finalized: Mutex<bool>,
        fail_finalize: bool,
    }
    #[async_trait]
    impl ArtifactSink for Sink {
        async fn store(&self, b: &PosterBundle) -> Result<ArtifactLocations, BoxError> {
            self.stored.lock().unwrap().push(b.slug.clone());
            Ok(BTreeMap::from([("png".into(), format!("mem://{}", b.slug))]))
        }
        async fn finalize(&self, r: &RunReport) -> Result<(), BoxError> {
            assert!(r.posters.iter().all(|p| p.image.is_none()), "sinks must never see inline images");
            *self.finalized.lock().unwrap() = true;
            if self.fail_finalize {
                return Err("manifest upload refused".into());
            }
            Ok(())
        }
    }

    fn talk(id: &str, title: &str, speaker: &str) -> Talk {
        Talk {
            id: id.into(),
            title: title.into(),
            description: String::new(),
            starts_at: None,
            speaker: Speaker {
                name: speaker.into(),
                job_title: "Engineer".into(),
                company: None,
                linkedin_url: None,
                photo_url: None,
                photo_data: None,
            },
        }
    }

    fn event(talks: Vec<Talk>) -> Event {
        Event {
            id: "ev-1".into(),
            title: "Rust Meetup".into(),
            community: "Rustaceans".into(),
            starts_at: None,
            venue: None,
            url: None,
            talks,
        }
    }

    fn pipeline(ev: Option<Event>, sink: Arc<Sink>) -> Pipeline {
        Pipeline::builder()
            .source(Arc::new(MemSource(ev)))
            .photos(Arc::new(Photos))
            .renderer(Arc::new(Renderer))
            .copy_writer(Arc::new(Copy))
            .sink(sink)
            .concurrency(2)
            .build()
            .unwrap()
    }

    #[tokio::test]
    async fn happy_path_preserves_talk_order() {
        let sink = Arc::new(Sink::default());
        let ev = event(vec![talk("t1", "A", "Ada"), talk("t2", "B", "Grace"), talk("t3", "C", "Linus")]);
        let report = pipeline(Some(ev), sink.clone()).run_for_event_id("ev-1", &RunOptions::default()).await.unwrap();
        assert_eq!(report.status, RunStatus::Succeeded);
        let ids: Vec<_> = report.posters.iter().map(|p| p.talk_id.as_str()).collect();
        assert_eq!(ids, ["t1", "t2", "t3"]);
        assert_eq!(report.posters[0].caption, "Hi Ada");
        assert_eq!(report.posters[0].locations["png"], "mem://t1-ada");
        assert!(*sink.finalized.lock().unwrap());
    }

    #[tokio::test]
    async fn photo_errors_are_soft_and_render_errors_are_isolated() {
        let sink = Arc::new(Sink::default());
        let ev = event(vec![talk("t1", "A", "Broken Photo"), talk("t2", "explode", "Grace")]);
        let report = pipeline(None, sink).run_for_event(ev, &RunOptions::default()).await.unwrap();
        assert_eq!(report.status, RunStatus::Partial);
        assert_eq!(report.posters.len(), 1);
        assert_eq!(report.posters[0].photo_source, None);
        assert_eq!(report.failures[0].talk_id, "t2");
        assert_eq!(report.failures[0].stage, Stage::Render);
    }

    #[tokio::test]
    async fn required_photo_fails_the_talk() {
        let p = Pipeline::builder()
            .source(Arc::new(MemSource(None)))
            .photos(Arc::new(Photos))
            .renderer(Arc::new(Renderer))
            .copy_writer(Arc::new(Copy))
            .sink(Arc::new(Sink::default()))
            .require_photo(true)
            .build()
            .unwrap();
        let ev = event(vec![talk("t1", "A", "Broken Photo"), talk("t2", "B", "Grace")]);
        let report = p.run_for_event(ev, &RunOptions::default()).await.unwrap();
        assert_eq!(report.status, RunStatus::Partial);
        assert_eq!(report.failures[0].stage, Stage::Photo);
        assert_eq!(report.failures[0].message, "linkedin blocked");
    }

    #[tokio::test]
    async fn missing_event_maps_to_not_found() {
        let err = pipeline(None, Arc::new(Sink::default()))
            .run_for_event_id("nope", &RunOptions::default())
            .await
            .unwrap_err();
        assert!(matches!(err, PipelineError::NotFound(id) if id == "nope"));
    }

    #[tokio::test]
    async fn run_photos_are_validated_and_unknown_talks_rejected() {
        let ev = event(vec![talk("t1", "Talk", "Ada Lovelace")]);
        let opts = RunOptions {
            photos: [("t1".to_owned(), "not base64!".to_owned()), ("zzz".to_owned(), String::new())].into(),
            ..Default::default()
        };
        let err = pipeline(Some(ev), Arc::new(Sink::default())).run_for_event_id("ev-1", &opts).await.unwrap_err();
        let PipelineError::Invalid(problems) = err else { panic!() };
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert!(problems.contains(&Problem::at("photos.zzz", "no talk with id 'zzz'")), "{problems:?}");
        assert!(problems.iter().any(|p| p.field.as_deref() == Some("talks[0].speaker.photo_data")));
    }

    #[tokio::test]
    async fn caption_fallbacks_and_coded_failures_surface() {
        let ev = event(vec![
            talk("t1", "fallback", "Ada"),
            talk("t2", "fallback", "Bob"),
            talk("t3", "Talk", "Cy"),
            talk("t4", "strict", "Di"),
        ]);
        let report = pipeline(Some(ev), Arc::new(Sink::default()))
            .run_for_event_id("ev-1", &RunOptions::default())
            .await
            .unwrap();
        assert_eq!(report.posters[0].caption_fallback.as_ref().unwrap().code, "ai_unavailable");
        assert!(report.posters[2].caption_fallback.is_none());
        assert_eq!(
            report.warnings,
            [RunWarning {
                code: "ai_unavailable".into(),
                message: "2 of 3 captions used the template: Claude is unavailable".into()
            }]
        );
        let failure = &report.failures[0];
        assert_eq!((failure.stage, failure.code.as_deref()), (Stage::Copy, Some("ai_auth_failed")));
    }

    #[tokio::test]
    async fn progress_is_reported_and_run_id_copied() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let rec = seen.clone();
        let opts = RunOptions {
            run_id: Some("run-1".into()),
            progress: Some(ProgressHook::new(move |p| rec.lock().unwrap().push(p))),
            ..Default::default()
        };
        let ev = event(vec![talk("t1", "Talk", "Ada"), talk("t2", "explode", "Bob")]);
        let report = pipeline(Some(ev), Arc::new(Sink::default())).run_for_event_id("ev-1", &opts).await.unwrap();
        assert_eq!(report.run_id.as_deref(), Some("run-1"));
        let seen = seen.lock().unwrap();
        assert_eq!(seen.first(), Some(&Progress { total: 2, done: 0, failed: 0 }));
        assert_eq!(seen.last(), Some(&Progress { total: 2, done: 2, failed: 1 }));
        assert_eq!(seen.len(), 3);
    }

    #[tokio::test]
    async fn finalize_failure_is_a_warning_not_an_error() {
        let sink = Arc::new(Sink { fail_finalize: true, ..Default::default() });
        let report = pipeline(Some(event(vec![talk("t1", "Talk", "Ada")])), sink.clone())
            .run_for_event_id("ev-1", &RunOptions::default())
            .await
            .unwrap();
        assert_eq!(report.status, RunStatus::Succeeded);
        assert_eq!(report.posters.len(), 1);
        assert_eq!(report.warnings[0].code, "finalize_failed");
        assert!(report.warnings[0].message.contains("manifest upload refused"));
    }

    #[tokio::test]
    async fn images_are_inlined_only_when_asked() {
        let ev = event(vec![talk("t1", "Talk", "Ada Lovelace"), talk("t2", "explode", "Bob")]);
        let p = pipeline(Some(ev), Arc::new(Sink::default()));

        let plain = p.run_for_event_id("ev-1", &RunOptions::default()).await.unwrap();
        assert!(plain.posters[0].image.is_none());
        assert!(!serde_json::to_string(&plain).unwrap().contains("\"image\""));

        let opts = RunOptions { include_images: true, ..Default::default() };
        let report = p.run_for_event_id("ev-1", &opts).await.unwrap();
        let image = report.posters[0].image.as_ref().unwrap();
        assert_eq!((image.content_type.as_str(), image.base64.as_str()), ("image/png", "AA=="));
        assert_eq!(report.failures.len(), 1, "a failed talk has no poster and no image");
    }

    #[tokio::test]
    async fn invalid_event_reports_all_problems() {
        let ev = event(vec![talk("t1", "", ""), talk("t1", "x", "y")]);
        let err =
            pipeline(None, Arc::new(Sink::default())).run_for_event(ev, &RunOptions::default()).await.unwrap_err();
        let PipelineError::Invalid(problems) = err else { panic!() };
        assert_eq!(problems.len(), 3, "{problems:?}");
    }

    #[tokio::test]
    async fn talk_filter_selects_and_validates() {
        let sink = Arc::new(Sink::default());
        let p = pipeline(None, sink.clone());
        let ev = event(vec![talk("t1", "A", "Ada"), talk("t2", "B", "Grace")]);
        let opts = RunOptions { talk_ids: Some(vec!["t2".into()]), ..Default::default() };
        let report = p.run_for_event(ev.clone(), &opts).await.unwrap();
        assert_eq!(report.posters.len(), 1);
        assert_eq!(report.posters[0].talk_id, "t2");

        let bad = RunOptions { talk_ids: Some(vec!["zzz".into()]), ..Default::default() };
        assert!(matches!(p.run_for_event(ev, &bad).await, Err(PipelineError::Invalid(_))));
    }

    #[test]
    fn builder_names_missing_component() {
        assert_eq!(Pipeline::builder().build().err(), Some("event source"));
    }
}
