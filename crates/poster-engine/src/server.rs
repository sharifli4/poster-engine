//! HTTP API — the integration surface for event platforms.
//!
//! | Method | Path                              | Purpose                                         |
//! |--------|-----------------------------------|-------------------------------------------------|
//! | GET    | `/healthz`                        | liveness                                        |
//! | POST   | `/v1/events/{event_id}/posters`   | pull: load event from the configured source     |
//! | POST   | `/v1/posters`                     | push: canonical event JSON in the body          |
//! | POST   | `/v1/ingest`                      | push: raw platform JSON, mapped by `server.ingest_mapping` |
//! | GET    | `/v1/ai`                          | AI caption defaults (per-call `ai` overrides them) |
//! | GET    | `/v1/events/{event_id}/linkedin-links` | signed photo-consent links per speaker     |
//! | GET    | `/linkedin/connect?t=…`           | speaker-facing: start "Sign in with LinkedIn"   |
//! | GET    | `/linkedin/callback`              | OAuth redirect target                           |
//! | GET    | `/artifacts/*`                    | generated files (when `server.serve_artifacts`) |

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{Path, Query, Request, State};
use axum::http::header::{CONTENT_LENGTH, CONTENT_TYPE};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use poster_adapters::source::EventMapping;
use poster_core::{Event, Pipeline, PipelineError, ProgressHook, RunOptions, RunReport, RunStatus, RunWarning, Stage};
use serde::Deserialize;
use serde_json::json;
use tower_http::catch_panic::CatchPanicLayer;
use tower_http::limit::RequestBodyLimitLayer;
use tower_http::request_id::{MakeRequestUuid, PropagateRequestIdLayer, SetRequestIdLayer};
use tower_http::services::ServeDir;
use tower_http::timeout::TimeoutLayer;
use tower_http::trace::TraceLayer;
use tracing::{error, info};

use crate::ai_settings::{AiRequest, AiSettingsError};
use crate::api_error::{ApiError, ErrorCode};
use crate::config::AppConfig;
use crate::consent::{constant_time_eq, ConsentError};
use crate::runs::RunRegistry;
use crate::wiring::Components;

#[derive(Clone)]
struct AppState {
    ingest_mapping: Arc<EventMapping>,
    api_key: Option<Arc<str>>,
    components: Arc<Components>,
    /// One permit per running generation (`server.max_concurrent_runs`). Held by the run
    /// task itself, so runs that outlive a timed-out request still count.
    slots: Arc<tokio::sync::Semaphore>,
    runs: Arc<RunRegistry>,
    run_timeout: Duration,
}

pub fn router(cfg: &AppConfig, components: Arc<Components>) -> Router {
    let state = AppState {
        ingest_mapping: Arc::new(cfg.server.ingest_mapping.clone()),
        api_key: cfg.server.api_key.as_deref().map(Arc::from),
        components: Arc::clone(&components),
        slots: Arc::new(tokio::sync::Semaphore::new(cfg.server.max_concurrent_runs.max(1))),
        runs: Arc::new(RunRegistry::new(
            Duration::from_secs(cfg.server.run_retention_secs),
            cfg.server.max_queued_runs.max(1),
        )),
        run_timeout: Duration::from_secs(cfg.server.request_timeout_secs),
    };

    let api = Router::new()
        .route("/events/{event_id}/posters", post(pull_event))
        .route("/posters", post(push_event))
        .route("/ingest", post(ingest))
        .route("/runs/{run_id}", get(get_run))
        .route("/ai", get(ai_defaults))
        .route("/events/{event_id}/linkedin-links", get(linkedin_links))
        .layer(middleware::from_fn_with_state(state.clone(), require_api_key))
        .layer(RequestBodyLimitLayer::new(cfg.server.max_body_bytes));

    let mut app = Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/linkedin/connect", get(linkedin_connect))
        .route("/linkedin/callback", get(linkedin_callback))
        .nest("/v1", api);
    if cfg.server.serve_artifacts {
        app = app.nest_service("/artifacts", ServeDir::new(&cfg.output.dir));
    }
    with_common_layers(app.with_state(state), cfg)
}

/// Layers shared by every route. Order matters (the last one added runs first):
/// request id → tracing → JSON errors → timeout → panic catcher → handler. JSON errors sits
/// outside the timeout, so it also rewrites the timeout's empty 504.
///
/// Poster runs enforce `request_timeout_secs` themselves (see [`run_detached`]) so they can
/// say what happened to the run; this layer is a backstop a little later for everything.
fn with_common_layers(app: Router, cfg: &AppConfig) -> Router {
    let limits =
        ErrorContext { max_body_bytes: cfg.server.max_body_bytes, timeout_secs: cfg.server.request_timeout_secs };
    app.layer(CatchPanicLayer::custom(panic_response))
        .layer(TimeoutLayer::with_status_code(
            StatusCode::GATEWAY_TIMEOUT,
            Duration::from_secs(cfg.server.request_timeout_secs) + BACKSTOP_MARGIN,
        ))
        .layer(middleware::from_fn_with_state(limits, json_errors))
        .layer(TraceLayer::new_for_http())
        .layer(PropagateRequestIdLayer::x_request_id())
        .layer(SetRequestIdLayer::x_request_id(MakeRequestUuid))
}

const BACKSTOP_MARGIN: Duration = Duration::from_secs(2);

#[derive(Clone, Copy)]
struct ErrorContext {
    max_body_bytes: usize,
    timeout_secs: u64,
}

/// Makes every error response follow the [`ApiError`] contract:
/// * errors raised by handlers get the request id filled in;
/// * framework responses (extractor rejections, unknown routes, wrong methods, the body
///   size limit, timeouts) that aren't JSON are converted, keeping headers like `Allow`.
///
/// HTML pages (the LinkedIn consent flow) and run reports are left alone.
async fn json_errors(State(ctx): State<ErrorContext>, req: Request, next: Next) -> Response {
    let request_id = req.headers().get("x-request-id").and_then(|v| v.to_str().ok()).map(str::to_owned);
    let mut res = next.run(req).await;
    let status = res.status();
    if !(status.is_client_error() || status.is_server_error()) {
        return res;
    }

    let mut error = match res.extensions_mut().remove::<ApiError>() {
        Some(error) => error,
        None => {
            let content_type = res.headers().get(CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or_default();
            if content_type.starts_with("application/json") || content_type.starts_with("text/html") {
                return res;
            }
            let (parts, body) = res.into_parts();
            let text = match axum::body::to_bytes(body, 4096).await {
                Ok(b) => String::from_utf8_lossy(&b).trim().to_owned(),
                Err(_) => String::new(),
            };
            res = Response::from_parts(parts, axum::body::Body::empty());
            framework_error(status, text, ctx)
        }
    };
    error.request_id = request_id;

    let (mut parts, _) = res.into_parts();
    parts.headers.remove(CONTENT_TYPE);
    parts.headers.remove(CONTENT_LENGTH);
    let mut out = error.into_response();
    out.extensions_mut().remove::<ApiError>();
    for (name, value) in parts.headers {
        if let Some(name) = name {
            out.headers_mut().entry(name).or_insert(value);
        }
    }
    out
}

fn framework_error(status: StatusCode, text: String, ctx: ErrorContext) -> ApiError {
    let code = match status {
        StatusCode::BAD_REQUEST if text.starts_with("Failed to deserialize query string") => ErrorCode::InvalidQuery,
        other => ErrorCode::from_status(other),
    };
    let message = match code {
        ErrorCode::PayloadTooLarge => format!("request body is larger than {} bytes", ctx.max_body_bytes),
        ErrorCode::RequestTimeout => format!("request timed out after {} s", ctx.timeout_secs),
        _ if !text.is_empty() => text,
        ErrorCode::NotFound => "not found".to_owned(),
        ErrorCode::MethodNotAllowed => "method not allowed".to_owned(),
        _ => status.canonical_reason().unwrap_or("request failed").to_lowercase(),
    };
    ApiError::new(code, message)
}

/// A panicking handler answers 500 instead of dropping the connection.
fn panic_response(panic: Box<dyn std::any::Any + Send + 'static>) -> Response {
    let detail = panic
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| panic.downcast_ref::<&str>().copied())
        .unwrap_or("unknown panic");
    error!(panic = detail, "handler panicked");
    ApiError::new(ErrorCode::InternalError, "internal server error").into_response()
}

pub async fn serve(cfg: AppConfig, components: Components) -> anyhow::Result<()> {
    if cfg.server.api_key.is_none() {
        tracing::warn!("server.api_key is not set: the API is unauthenticated");
    }
    let listener = tokio::net::TcpListener::bind(&cfg.server.bind).await?;
    info!(addr = %listener.local_addr()?, "poster engine listening");
    axum::serve(listener, router(&cfg, Arc::new(components))).with_graceful_shutdown(shutdown_signal()).await?;
    info!("shut down cleanly");
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        if let Ok(mut s) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            s.recv().await;
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! { _ = ctrl_c => {}, _ = term => {} }
}

async fn require_api_key(State(state): State<AppState>, headers: HeaderMap, req: Request, next: Next) -> Response {
    if let Some(expected) = &state.api_key {
        let provided = headers.get("x-api-key").and_then(|v| v.to_str().ok()).or_else(|| {
            headers.get("authorization").and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("Bearer "))
        });
        if !provided.is_some_and(|p| constant_time_eq(p.as_bytes(), expected.as_bytes())) {
            return ApiError::new(ErrorCode::Unauthorized, "missing or invalid API key").into_response();
        }
    }
    next.run(req).await
}

async fn linkedin_links(State(state): State<AppState>, Path(event_id): Path<String>) -> Response {
    if state.components.consent.is_none() {
        return ApiError::new(ErrorCode::NotConfigured, "linkedin_consent is not configured").into_response();
    }
    match state.components.linkedin_links(&event_id).await {
        Ok(links) => Json(json!({ "event_id": event_id, "speakers": links })).into_response(),
        Err(e) if e.to_string().contains("not found") => {
            ApiError::new(ErrorCode::EventNotFound, format!("event '{event_id}' not found")).into_response()
        }
        Err(e) => {
            error!(error = %e, "event source failed");
            source_unavailable(&event_id).into_response()
        }
    }
}

#[derive(Deserialize)]
struct ConnectQuery {
    t: String,
}

async fn linkedin_connect(State(state): State<AppState>, Query(q): Query<ConnectQuery>) -> Response {
    let Some(consent) = &state.components.consent else {
        return page(StatusCode::NOT_FOUND, "Not available", "LinkedIn photo consent is not enabled.");
    };
    match consent.authorize_url(&q.t) {
        Ok(url) => Redirect::to(&url).into_response(),
        Err(e) => page(StatusCode::BAD_REQUEST, "Link problem", &e.to_string()),
    }
}

#[derive(Deserialize)]
struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
    error_description: Option<String>,
}

async fn linkedin_callback(State(state): State<AppState>, Query(q): Query<CallbackQuery>) -> Response {
    let Some(consent) = &state.components.consent else {
        return page(StatusCode::NOT_FOUND, "Not available", "LinkedIn photo consent is not enabled.");
    };
    let result = match (q.code, q.state, q.error) {
        (_, _, Some(err)) => Err(ConsentError::Denied(q.error_description.unwrap_or(err))),
        (Some(code), Some(st), None) => consent.complete(&code, &st).await,
        _ => Err(ConsentError::BadLink),
    };
    match result {
        Ok((profile, name)) => {
            info!(%profile, "speaker granted LinkedIn photo");
            let who = if name.is_empty() { "there".to_owned() } else { name };
            page(
                StatusCode::OK,
                "Thank you!",
                &format!(
                    "Thanks {who} — your LinkedIn photo will be used on your speaker poster. You can close this tab."
                ),
            )
        }
        Err(e @ ConsentError::Upstream(_)) => {
            error!(error = %e, "linkedin consent failed");
            page(
                StatusCode::BAD_GATEWAY,
                "Something went wrong",
                "We could not reach LinkedIn. Please try the link again in a few minutes.",
            )
        }
        Err(e) => page(StatusCode::BAD_REQUEST, "Could not save your photo", &e.to_string()),
    }
}

fn page(status: StatusCode, title: &str, message: &str) -> Response {
    let esc = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    let html = format!(
        "<!doctype html><html><head><meta charset=utf-8><meta name=viewport content='width=device-width,initial-scale=1'>\
         <title>{t}</title><style>body{{font-family:system-ui,sans-serif;max-width:32rem;margin:15vh auto;padding:0 1rem;line-height:1.5}}</style>\
         </head><body><h1>{t}</h1><p>{m}</p></body></html>",
        t = esc(title),
        m = esc(message)
    );
    (status, Html(html)).into_response()
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct PullRequest {
    #[serde(default)]
    talk_ids: Option<Vec<String>>,
    /// Uploaded speaker photos keyed by talk id, overriding LinkedIn and the source.
    #[serde(default)]
    photos: BTreeMap<String, String>,
    /// Embed each poster PNG as base64 in the response (`posters[].image`).
    #[serde(default)]
    include_images: bool,
    /// Per-call AI caption parameters.
    #[serde(default)]
    ai: Option<AiRequest>,
}

/// `POST /v1/posters` accepts either a bare canonical event or this envelope.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PushEnvelope {
    event: Event,
    #[serde(default)]
    talk_ids: Option<Vec<String>>,
    #[serde(default)]
    photos: BTreeMap<String, String>,
    #[serde(default)]
    include_images: bool,
    #[serde(default)]
    ai: Option<AiRequest>,
}

/// Query parameters accepted by every generation endpoint. `?include_images=true` is the
/// only way to ask for images on `/v1/ingest`, whose body is the platform's raw payload.
#[derive(Default, Deserialize)]
struct RunQuery {
    #[serde(default)]
    include_images: bool,
    /// `?async=true`: answer 202 with a run id instead of waiting for the result.
    #[serde(default, rename = "async")]
    run_async: bool,
}

/// Picks the pipeline for this call.
fn pipeline(state: &AppState, trusted: bool, ai: Option<&AiRequest>) -> Result<Pipeline, AiSettingsError> {
    state.components.pipeline_for(trusted, ai)
}

fn invalid_ai(e: AiSettingsError) -> ApiError {
    ApiError::problems(ErrorCode::InvalidAiParameters, "invalid ai parameters", e.0)
}

async fn ai_defaults(State(state): State<AppState>) -> Response {
    Json(state.components.ai_defaults()).into_response()
}

async fn pull_event(
    State(state): State<AppState>,
    Path(event_id): Path<String>,
    Query(q): Query<RunQuery>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let req: PullRequest = if body.iter().all(u8::is_ascii_whitespace) {
        PullRequest::default()
    } else {
        parse_shape(parse_json(&body)?, "request body")?
    };
    let pipeline = pipeline(&state, true, req.ai.as_ref()).map_err(invalid_ai)?;
    let opts = RunOptions {
        talk_ids: req.talk_ids,
        photos: req.photos,
        include_images: req.include_images || q.include_images,
        ..Default::default()
    };
    // The event is loaded (and validated) inside the run, so async callers get 202 at once.
    let id = event_id.clone();
    let work = move |opts: RunOptions| async move { pipeline.run_for_event_id(&id, &opts).await };
    start_run(&state, &event_id, request_id(&headers), q.run_async, opts, work).await
}

async fn push_event(
    State(state): State<AppState>,
    Query(q): Query<RunQuery>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let value = parse_json(&body)?;
    let req = if value.get("event").is_some() {
        parse_shape::<PushEnvelope>(value, "request envelope")?
    } else {
        let event = parse_shape::<Event>(value, "event")?;
        PushEnvelope { event, talk_ids: None, photos: BTreeMap::new(), include_images: false, ai: None }
    };
    let pipeline = pipeline(&state, false, req.ai.as_ref()).map_err(invalid_ai)?;
    let opts = RunOptions {
        talk_ids: req.talk_ids,
        photos: req.photos,
        include_images: req.include_images || q.include_images,
        ..Default::default()
    };
    // The event is in hand, so a bad one is rejected now (422), even in async mode.
    let event = Pipeline::prepare(req.event, &opts).map_err(pipeline_error)?;
    let event_id = event.id.clone();
    let work = move |opts: RunOptions| async move { pipeline.run_prepared(event, &opts).await };
    start_run(&state, &event_id, request_id(&headers), q.run_async, opts, work).await
}

/// Raw platform webhooks can't wrap their payload, so AI parameters travel in the
/// `X-Poster-Ai` header as JSON.
async fn ingest(
    State(state): State<AppState>,
    Query(q): Query<RunQuery>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let ai: Option<AiRequest> = match headers.get("x-poster-ai") {
        None => None,
        Some(raw) => {
            let raw = raw
                .to_str()
                .map_err(|_| ApiError::new(ErrorCode::BadRequest, "X-Poster-Ai header must be ASCII JSON"))?;
            let value: serde_json::Value = serde_json::from_str(raw).map_err(|e| {
                ApiError::new(ErrorCode::InvalidJson, format!("X-Poster-Ai header is not valid JSON: {e}"))
            })?;
            Some(parse_shape(value, "X-Poster-Ai header")?)
        }
    };
    let payload = parse_json(&body)?;
    let event = state.ingest_mapping.map(&payload).map_err(|e| {
        ApiError::new(ErrorCode::InvalidMapping, format!("payload does not match the ingest mapping: {e}"))
            .with_details([poster_core::Problem::at(e.pointer(), e.to_string())])
    })?;
    let pipeline = pipeline(&state, false, ai.as_ref()).map_err(invalid_ai)?;
    let opts = RunOptions { include_images: q.include_images, ..Default::default() };
    let event = Pipeline::prepare(event, &opts).map_err(pipeline_error)?;
    let event_id = event.id.clone();
    let work = move |opts: RunOptions| async move { pipeline.run_prepared(event, &opts).await };
    start_run(&state, &event_id, request_id(&headers), q.run_async, opts, work).await
}

#[derive(Deserialize)]
struct WaitQuery {
    /// Long-poll: hold the request up to this many seconds until the run finishes.
    #[serde(default)]
    wait: u64,
}

/// `GET /v1/runs/{run_id}`: the run's status, progress and, once finished, its report or
/// error. `?wait=N` returns as soon as the run finishes, or after N seconds (capped at
/// `server.request_timeout_secs`) with the current state.
async fn get_run(
    State(state): State<AppState>,
    Path(run_id): Path<String>,
    Query(q): Query<WaitQuery>,
) -> Result<Response, ApiError> {
    let wait = Duration::from_secs(q.wait).min(state.run_timeout);
    let not_found = || ApiError::new(ErrorCode::RunNotFound, format!("run '{run_id}' not found (unknown or expired)"));
    let record = state.runs.wait_finished(&run_id, wait).await.ok_or_else(not_found)?;
    Ok(Json(record).into_response())
}

fn request_id(headers: &HeaderMap) -> Option<String> {
    headers.get("x-request-id").and_then(|v| v.to_str().ok()).map(str::to_owned)
}

/// Registers a run and executes it in its own task, which waits for a run slot
/// (`max_concurrent_runs`) and then calls `work`.
///
/// * `run_async`: answer `202 Accepted` at once with the run record and a `Location`
///   header pointing at `GET /v1/runs/{id}`.
/// * otherwise: wait up to `request_timeout_secs` and answer with the report. If the run
///   started but is late it keeps going in the background, and the 504 names its
///   `run_id`. If it never got a slot it is withdrawn (503 `server_busy`).
async fn start_run<F, Fut>(
    state: &AppState,
    event_id: &str,
    request_id: Option<String>,
    run_async: bool,
    mut opts: RunOptions,
    work: F,
) -> Result<Response, ApiError>
where
    F: FnOnce(RunOptions) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Result<RunReport, PipelineError>> + Send + 'static,
{
    let deadline = tokio::time::Instant::now() + state.run_timeout;
    let run_id = state
        .runs
        .create(event_id, request_id)
        .map_err(|_| ApiError::new(ErrorCode::ServerBusy, "too many runs are already waiting; try again later"))?;
    opts.run_id = Some(run_id.clone());
    let (registry, id) = (Arc::clone(&state.runs), run_id.clone());
    opts.progress = Some(ProgressHook::new(move |p| registry.progress(&id, p)));

    let (registry, slots, id) = (Arc::clone(&state.runs), Arc::clone(&state.slots), run_id.clone());
    let task = tokio::spawn(async move {
        let Ok(_slot) = slots.acquire_owned().await else { return None };
        if !registry.start(&id) {
            return None; // withdrawn while queued
        }
        use futures::FutureExt as _;
        let outcome = match std::panic::AssertUnwindSafe(work(opts)).catch_unwind().await {
            Ok(result) => outcome(result),
            Err(_) => {
                error!(run_id = %id, "poster run panicked");
                Err(ApiError::new(ErrorCode::InternalError, "internal server error"))
            }
        };
        registry.finish(&id, &outcome);
        Some(outcome)
    });

    let run_header = [(axum::http::HeaderName::from_static("x-run-id"), run_id.clone())];
    if run_async {
        let record = state.runs.get(&run_id).expect("just created");
        let location = (axum::http::header::LOCATION, record.links.self_.clone());
        return Ok((StatusCode::ACCEPTED, [location], run_header, Json(record)).into_response());
    }

    let secs = state.run_timeout.as_secs();
    match tokio::time::timeout_at(deadline, task).await {
        Ok(Ok(Some(Ok(report)))) => Ok((run_header, Json(report)).into_response()),
        Ok(Ok(Some(Err(err)))) => Err(err.with_run_id(run_id)),
        Ok(Ok(None)) | Ok(Err(_)) => Err(ApiError::new(ErrorCode::InternalError, "internal server error")),
        Err(_) if state.runs.withdraw_if_queued(&run_id) => {
            let message = format!("all generation slots stayed busy for {secs} s; the run was not started");
            Err(ApiError::new(ErrorCode::ServerBusy, message))
        }
        Err(_) => {
            info!(%run_id, %event_id, "run outlived its request; continuing in the background");
            let message = format!(
                "the run for event '{event_id}' did not finish within {secs} s; it continues in the background. \
                 Follow it at GET /v1/runs/{run_id}"
            );
            Err(ApiError::new(ErrorCode::RequestTimeout, message).with_run_id(run_id))
        }
    }
}

/// 400 `invalid_json` when the bytes aren't JSON at all.
fn parse_json(body: &[u8]) -> Result<serde_json::Value, ApiError> {
    serde_json::from_slice(body)
        .map_err(|e| ApiError::new(ErrorCode::InvalidJson, format!("request body is not valid JSON: {e}")))
}

/// 422 `invalid_request` when the JSON has the wrong shape (unknown field, wrong type).
fn parse_shape<T: serde::de::DeserializeOwned>(value: serde_json::Value, what: &str) -> Result<T, ApiError> {
    serde_json::from_value(value).map_err(|e| ApiError::new(ErrorCode::InvalidRequest, format!("invalid {what}: {e}")))
}

fn source_unavailable(event_id: &str) -> ApiError {
    // The underlying error (which may name hosts or queries) is logged, not returned.
    ApiError::new(ErrorCode::SourceUnavailable, format!("could not load event '{event_id}' from the event source"))
}

/// Turns a pipeline result into what the client sees: a redacted report, or an error.
/// A run in which every talk failed is an error (`generation_failed`).
fn outcome(result: Result<RunReport, PipelineError>) -> Result<RunReport, ApiError> {
    let report = result.map_err(pipeline_error)?;
    let report = redact(report);
    if report.status == RunStatus::Failed {
        let message = format!("no poster could be generated for event '{}', see details", report.event_id);
        return Err(ApiError::new(ErrorCode::GenerationFailed, message).with_details(report.failures));
    }
    Ok(report)
}

fn pipeline_error(e: PipelineError) -> ApiError {
    match e {
        PipelineError::NotFound(id) => ApiError::new(ErrorCode::EventNotFound, format!("event '{id}' not found")),
        PipelineError::Invalid(problems) => ApiError::problems(ErrorCode::InvalidEvent, "invalid event", problems),
        e @ PipelineError::Source { .. } => {
            error!(error = %e, "event source failed");
            let PipelineError::Source { event_id, .. } = e else { unreachable!() };
            source_unavailable(&event_id)
        }
    }
}

/// Storage errors can name endpoints, buckets or local paths. Clients get a generic text;
/// the full error is in the server log (the pipeline logs every failure as it happens).
fn redact(mut report: RunReport) -> RunReport {
    for f in &mut report.failures {
        if f.stage == Stage::Store {
            f.message = "could not store the poster; details are in the server log".to_owned();
        }
    }
    for w in &mut report.warnings {
        if w.code == RunWarning::FINALIZE_FAILED {
            w.message = "posters were stored, but the run summary (manifest.json or run.completed webhook) \
                         could not be delivered everywhere; details are in the server log"
                .to_owned();
        }
    }
    report
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    use super::*;

    fn setup(dir: &std::path::Path) -> (AppConfig, Arc<Components>) {
        std::fs::create_dir_all(dir.join("events")).unwrap();
        std::fs::write(
            dir.join("events/ev1.json"),
            r#"{"id":"ev1","title":"Rust Night","community":"Rust Baku","starts_at":"2026-12-10T19:00:00+04:00",
                "talks":[{"id":"t1","title":"Async","speaker":{"name":"Ada Lovelace","job_title":"Engineer"}}]}"#,
        )
        .unwrap();
        let cfg = AppConfig::parse(
            r#"
            [source]
            kind = "json_dir"
            dir = "events"
            [photos]
            linkedin = false
            cache_dir = "cache"
            [server]
            api_key = "0123456789abcdef"
            [server.ingest_mapping]
            id = "/uid"
            title = "/name"
            community_default = "Partner Community"
            talks = "/sessions"
            [server.ingest_mapping.talk.speaker]
            name = "/speaker"
            "#,
            dir,
        )
        .unwrap();
        let components = Components::build(&cfg, Some("/artifacts".into())).unwrap();
        (cfg, Arc::new(components))
    }

    async fn call(app: &Router, method: &str, uri: &str, body: &str, key: bool) -> (StatusCode, serde_json::Value) {
        let mut req = Request::builder().method(method).uri(uri).header("content-type", "application/json");
        if key {
            req = req.header("authorization", "Bearer 0123456789abcdef");
        }
        let resp = app.clone().oneshot(req.body(Body::from(body.to_owned())).unwrap()).await.unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null))
    }

    #[tokio::test]
    async fn end_to_end_over_http() {
        let dir = tempfile::tempdir().unwrap();
        let (cfg, components) = setup(dir.path());
        let app = router(&cfg, components);

        let (status, _) = call(&app, "POST", "/v1/events/ev1/posters", "", false).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        let (status, report) = call(&app, "POST", "/v1/events/ev1/posters", "", true).await;
        assert_eq!(status, StatusCode::OK, "{report}");
        assert_eq!(report["status"], "succeeded");
        let png_url = report["posters"][0]["locations"]["png"].as_str().unwrap().to_owned();
        assert_eq!(png_url, "/artifacts/ev1/t1-ada-lovelace/poster.png");
        assert!(report["posters"][0]["caption"].as_str().unwrap().contains("Ada Lovelace"));

        let resp = app.clone().oneshot(Request::get(&png_url).body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers()["content-type"], "image/png");

        let (status, _) = call(&app, "POST", "/v1/events/missing/posters", "", true).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, report) = call(
            &app,
            "POST",
            "/v1/ingest",
            r#"{"uid":"p-1","name":"Partner Day","sessions":[{"id":"s","title":"Hello","speaker":"Grace Hopper"}]}"#,
            true,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{report}");
        assert_eq!(report["posters"][0]["speaker_name"], "Grace Hopper");

        let (status, body) =
            call(&app, "POST", "/v1/posters", r#"{"id":"x","title":"","community":"c","talks":[]}"#, true).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["error"]["code"], "invalid_event");
        let fields: Vec<_> = body["error"]["details"].as_array().unwrap().iter().map(|d| d["field"].clone()).collect();
        assert_eq!(fields, ["title", "talks"], "{body}");
    }

    #[tokio::test]
    async fn pushed_events_cannot_read_local_files() {
        let dir = tempfile::tempdir().unwrap();
        let (mut cfg, _) = setup(dir.path());
        cfg.photos.allow_local_files = true;
        let components = Arc::new(Components::build(&cfg, None).unwrap());
        let app = router(&cfg, components);
        std::fs::write(dir.path().join("secret.png"), b"not really").unwrap();
        let (status, report) = call(
            &app,
            "POST",
            "/v1/posters",
            r#"{"id":"x","title":"T","community":"C","talks":[{"id":"a","title":"b","speaker":{"name":"N","photo_url":"secret.png"}}]}"#,
            true,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(report["posters"][0]["photo_source"].is_null());
    }

    #[tokio::test]
    async fn uploaded_photo_is_used_even_in_linkedin_only_mode() {
        let dir = tempfile::tempdir().unwrap();
        let (mut cfg, _) = setup(dir.path());
        cfg.photos.require_linkedin_photo = true;
        let components = Arc::new(Components::build(&cfg, None).unwrap());
        let app = router(&cfg, components);
        const PNG_1X1: &str =
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNkYAAAAAYAAjCB0C8AAAAASUVORK5CYII=";
        let event = |photo: &str| {
            format!(
                r#"{{"id":"x","title":"T","community":"C","talks":[
                    {{"id":"a","title":"b","speaker":{{"name":"N","photo_data":"{photo}"}}}}]}}"#
            )
        };

        let (status, report) =
            call(&app, "POST", "/v1/posters", &event(&format!("data:image/png;base64,{PNG_1X1}")), true).await;
        assert_eq!(status, StatusCode::OK, "{report}");
        assert_eq!(report["posters"][0]["photo_source"], "upload");
        assert!(!report.to_string().contains(PNG_1X1), "photo data must not be echoed back");

        let (status, body) = call(&app, "POST", "/v1/posters", &event("not-an-image"), true).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["error"]["code"], "invalid_event");
        assert_eq!(body["error"]["details"][0]["field"], "talks[0].speaker.photo_data", "{body}");
    }

    #[tokio::test]
    async fn pull_mode_accepts_uploaded_photos_by_talk_id() {
        let dir = tempfile::tempdir().unwrap();
        let (mut cfg, _) = setup(dir.path());
        cfg.photos.require_linkedin_photo = true;
        let components = Arc::new(Components::build(&cfg, None).unwrap());
        let app = router(&cfg, components);
        const PNG_1X1: &str =
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNkYAAAAAYAAjCB0C8AAAAASUVORK5CYII=";

        // Without an upload, LinkedIn-only mode has no photo for ev1/t1.
        let (status, report) = call(&app, "POST", "/v1/events/ev1/posters", "", true).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{report}");
        assert_eq!(report["error"]["code"], "generation_failed");
        let detail = &report["error"]["details"][0];
        assert_eq!((&detail["talk_id"], &detail["stage"]), (&serde_json::json!("t1"), &serde_json::json!("photo")));

        let body = format!(r#"{{"photos": {{"t1": "data:image/png;base64,{PNG_1X1}"}}}}"#);
        let (status, report) = call(&app, "POST", "/v1/events/ev1/posters", &body, true).await;
        assert_eq!(status, StatusCode::OK, "{report}");
        assert_eq!(report["posters"][0]["photo_source"], "upload");

        let (status, body) =
            call(&app, "POST", "/v1/events/ev1/posters", r#"{"photos": {"nope": "x", "t1": "garbage"}}"#, true).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        let mut fields: Vec<_> =
            body["error"]["details"].as_array().unwrap().iter().map(|d| d["field"].as_str().unwrap()).collect();
        fields.sort();
        assert_eq!(fields, ["photos.nope", "talks[0].speaker.photo_data"], "{body}");
    }

    fn decode_png(image: &serde_json::Value) -> Vec<u8> {
        use base64::Engine as _;
        assert_eq!(image["content_type"], "image/png");
        base64::engine::general_purpose::STANDARD.decode(image["base64"].as_str().unwrap()).unwrap()
    }

    #[tokio::test]
    async fn images_are_returned_inline_on_request() {
        let dir = tempfile::tempdir().unwrap();
        let (cfg, components) = setup(dir.path());
        let app = router(&cfg, components);

        let (_, report) = call(&app, "POST", "/v1/events/ev1/posters", "", true).await;
        assert!(report["posters"][0].get("image").is_none(), "images are opt-in");

        let (status, report) = call(&app, "POST", "/v1/events/ev1/posters", r#"{"include_images": true}"#, true).await;
        assert_eq!(status, StatusCode::OK, "{report}");
        let image = &report["posters"][0]["image"];
        assert!(decode_png(image).starts_with(b"\x89PNG"));
        assert!(image["width"].as_u64().unwrap() > 0);

        let push = r#"{"event": {"id":"x","title":"T","community":"C","talks":[{"id":"a","title":"b","speaker":{"name":"N"}}]},
                       "include_images": true}"#;
        let (_, report) = call(&app, "POST", "/v1/posters", push, true).await;
        assert!(decode_png(&report["posters"][0]["image"]).starts_with(b"\x89PNG"));

        let raw =
            r#"{"uid":"p-1","name":"Partner Day","sessions":[{"id":"s","title":"Hello","speaker":"Grace Hopper"}]}"#;
        let (status, report) = call(&app, "POST", "/v1/ingest?include_images=true", raw, true).await;
        assert_eq!(status, StatusCode::OK, "{report}");
        assert!(decode_png(&report["posters"][0]["image"]).starts_with(b"\x89PNG"));

        // The stored manifest stays lean.
        let manifest = std::fs::read_to_string(dir.path().join("out/p-1/manifest.json")).unwrap();
        assert!(!manifest.contains("base64"));
    }

    /// Minimal S3: records PUT /<bucket>/<key> with its content type.
    async fn mock_s3() -> (String, Arc<std::sync::Mutex<BTreeMap<String, (String, usize)>>>) {
        let seen: Arc<std::sync::Mutex<BTreeMap<String, (String, usize)>>> = Arc::default();
        let rec = seen.clone();
        let app = Router::new().fallback(move |req: Request<Body>| {
            let rec = rec.clone();
            async move {
                assert_eq!(req.method(), axum::http::Method::PUT);
                assert!(req.headers().contains_key("authorization"), "requests must be signed");
                let key = req.uri().path().to_owned();
                let ct = req.headers().get("content-type").map(|v| v.to_str().unwrap().to_owned()).unwrap_or_default();
                let len = req.into_body().collect().await.unwrap().to_bytes().len();
                rec.lock().unwrap().insert(key, (ct, len));
                ([("etag", "\"abc\"")], "")
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{addr}"), seen)
    }

    #[tokio::test]
    async fn posters_go_to_an_s3_bucket() {
        let (endpoint, uploads) = mock_s3().await;
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("events")).unwrap();
        std::fs::write(
            dir.path().join("events/ev1.json"),
            r#"{"id":"ev1","title":"Rust Night","community":"Rust Baku",
                "talks":[{"id":"t1","title":"Async","speaker":{"name":"Ada Lovelace"}}]}"#,
        )
        .unwrap();
        let cfg = AppConfig::parse(
            &format!(
                r#"
                [source]
                kind = "json_dir"
                dir = "events"
                [photos]
                linkedin = false
                [output]
                local = false
                [output.bucket]
                url = "s3://posters/prod"
                public_base_url = "https://cdn.example.com/prod"
                [output.bucket.options]
                endpoint = "{endpoint}"
                allow_http = "true"
                region = "auto"
                access_key_id = "test"
                secret_access_key = "test"
                [server]
                api_key = "0123456789abcdef"
                "#
            ),
            dir.path(),
        )
        .unwrap();
        let app = router(&cfg, Arc::new(Components::build(&cfg, None).unwrap()));

        let (status, report) = call(&app, "POST", "/v1/events/ev1/posters", r#"{"include_images": true}"#, true).await;
        assert_eq!(status, StatusCode::OK, "{report}");
        let poster = &report["posters"][0];
        assert_eq!(poster["locations"]["png"], "https://cdn.example.com/prod/ev1/t1-ada-lovelace/poster.png");
        assert!(decode_png(&poster["image"]).starts_with(b"\x89PNG"));

        let uploads = uploads.lock().unwrap();
        let png = &uploads["/posters/prod/ev1/t1-ada-lovelace/poster.png"];
        assert_eq!(png.0, "image/png");
        assert!(png.1 > 1000);
        for f in ["poster.svg", "caption.txt", "alt.txt", "post.json"] {
            assert!(uploads.contains_key(&format!("/posters/prod/ev1/t1-ada-lovelace/{f}")), "{f}: {uploads:?}");
        }
        assert!(uploads.contains_key("/posters/prod/ev1/manifest.json"));
        assert!(!dir.path().join("out").exists(), "output.local = false writes nothing locally");
    }

    #[test]
    fn output_must_go_somewhere() {
        let err = AppConfig::parse("[source]\nkind = \"none\"\n[output]\nlocal = false\n", std::path::Path::new("."))
            .unwrap_err();
        assert!(err.to_string().contains("posters would go nowhere"), "{err}");
    }

    async fn raw(app: &Router, req: Request<Body>) -> (StatusCode, HeaderMap, serde_json::Value) {
        let resp = app.clone().oneshot(req).await.unwrap();
        let (status, headers) = (resp.status(), resp.headers().clone());
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let body = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| panic!("{status}: body is not JSON: {:?}", String::from_utf8_lossy(&bytes)));
        (status, headers, body)
    }

    #[tokio::test]
    async fn framework_errors_are_json() {
        let dir = tempfile::tempdir().unwrap();
        let (mut cfg, _) = setup(dir.path());
        cfg.server.max_body_bytes = 1024;
        let app = router(&cfg, Arc::new(Components::build(&cfg, None).unwrap()));
        let auth = ("authorization", "Bearer 0123456789abcdef");
        let post = |uri: &str, body: Vec<u8>| {
            Request::post(uri).header(auth.0, auth.1).header("content-type", "application/json").body(Body::from(body))
        };

        let (s, h, b) = raw(&app, post("/v1/events/ev1/posters?include_images=yes", vec![]).unwrap()).await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
        assert_eq!(b["error"]["code"], "invalid_query");
        assert!(b["error"]["message"].as_str().unwrap().contains("include_images"), "{b}");
        assert_eq!(b["error"]["request_id"], h["x-request-id"].to_str().unwrap(), "body and header ids match");
        assert!(h["content-type"].to_str().unwrap().starts_with("application/json"));
        assert!(h.contains_key("x-request-id"), "request id survives the rewrite");

        let (s, _, b) = raw(&app, post("/v1/posters", vec![b'a'; 4096]).unwrap()).await;
        assert_eq!(s, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(b["error"]["code"], "payload_too_large");
        assert_eq!(b["error"]["message"], "request body is larger than 1024 bytes");

        let (s, h, b) =
            raw(&app, Request::get("/v1/posters").header(auth.0, auth.1).body(Body::empty()).unwrap()).await;
        assert_eq!(s, StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(b["error"]["code"], "method_not_allowed");
        assert_eq!(h["allow"], "POST");

        let (s, _, b) =
            raw(&app, Request::get("/v1/nothing").header(auth.0, auth.1).body(Body::empty()).unwrap()).await;
        assert_eq!(s, StatusCode::NOT_FOUND);
        assert_eq!(b["error"]["code"], "not_found");

        let (s, _, b) = raw(&app, Request::get("/artifacts/missing.png").body(Body::empty()).unwrap()).await;
        assert_eq!((s, b["error"]["code"].as_str()), (StatusCode::NOT_FOUND, Some("not_found")));

        // Handler-produced JSON errors pass through untouched.
        let (s, _, b) = raw(&app, post("/v1/events/nope/posters", vec![]).unwrap()).await;
        assert_eq!((s, b["error"]["code"].as_str()), (StatusCode::NOT_FOUND, Some("event_not_found")));
        assert!(b["error"]["request_id"].is_string(), "handler errors get the request id too");

        // Malformed JSON is 400 invalid_json; well-formed JSON of the wrong shape is 422.
        let (s, _, b) = raw(&app, post("/v1/posters", b"{oops".to_vec()).unwrap()).await;
        assert_eq!((s, b["error"]["code"].as_str()), (StatusCode::BAD_REQUEST, Some("invalid_json")));
        let (s, _, b) = raw(&app, post("/v1/events/ev1/posters", br#"{"talk_idz": []}"#.to_vec()).unwrap()).await;
        assert_eq!((s, b["error"]["code"].as_str()), (StatusCode::UNPROCESSABLE_ENTITY, Some("invalid_request")));
        assert!(b["error"]["message"].as_str().unwrap().contains("talk_idz"));

        // Every problem at once: unknown talk id together with a bad photo.
        let body = br#"{"talk_ids": ["zzz"], "photos": {"t1": "nope"}}"#.to_vec();
        let (s, _, b) = raw(&app, post("/v1/events/ev1/posters", body).unwrap()).await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
        let fields: Vec<_> = b["error"]["details"].as_array().unwrap().iter().map(|d| d["field"].clone()).collect();
        assert_eq!(fields, ["talks[0].speaker.photo_data", "talk_ids[0]"], "{b}");

        // Unauthorized.
        let req = Request::post("/v1/events/ev1/posters").body(Body::empty()).unwrap();
        let (s, _, b) = raw(&app, req).await;
        assert_eq!((s, b["error"]["code"].as_str()), (StatusCode::UNAUTHORIZED, Some("unauthorized")));

        // Ingest mapping errors point at the payload field.
        let (s, _, b) = raw(&app, post("/v1/ingest", br#"{"uid": "p", "sessions": []}"#.to_vec()).unwrap()).await;
        assert_eq!((s, b["error"]["code"].as_str()), (StatusCode::UNPROCESSABLE_ENTITY, Some("invalid_mapping")));
        assert_eq!(b["error"]["details"][0]["field"], "/name", "{b}");

        // HTML pages stay HTML.
        let resp =
            app.clone().oneshot(Request::get("/linkedin/connect?t=x").body(Body::empty()).unwrap()).await.unwrap();
        assert!(resp.headers()["content-type"].to_str().unwrap().starts_with("text/html"));
    }

    #[tokio::test]
    async fn timeouts_and_panics_are_json() {
        let dir = tempfile::tempdir().unwrap();
        let (mut cfg, _) = setup(dir.path());
        cfg.server.request_timeout_secs = 1;
        let app = with_common_layers(
            Router::new()
                .route("/slow", get(|| async { tokio::time::sleep(Duration::from_secs(5)).await }))
                .route("/boom", get(|| async { panic!("kaboom") })),
            &cfg,
        );

        let (s, _, b) = raw(&app, Request::get("/slow").body(Body::empty()).unwrap()).await;
        assert_eq!(s, StatusCode::GATEWAY_TIMEOUT);
        assert_eq!(b["error"]["code"], "request_timeout");
        assert_eq!(b["error"]["retryable"], true);
        assert_eq!(b["error"]["message"], "request timed out after 1 s");

        let (s, _, b) = raw(&app, Request::get("/boom").body(Body::empty()).unwrap()).await;
        assert_eq!(s, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(b["error"]["code"], "internal_error");
        assert_eq!(b["error"]["message"], "internal server error", "panic details are logged, not returned");
    }

    #[derive(Clone, Default)]
    struct HookBehaviour {
        delay: Duration,
        fail_posters: bool,
        fail_run: bool,
    }

    /// Mock webhook receiver: records event types, optionally slow or failing.
    async fn mock_webhook(b: HookBehaviour) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
        let seen: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
        let rec = seen.clone();
        let app = Router::new().route(
            "/hook",
            post(move |Json(body): Json<serde_json::Value>| {
                let (rec, b) = (rec.clone(), b.clone());
                async move {
                    tokio::time::sleep(b.delay).await;
                    let kind = body["type"].as_str().unwrap_or_default().to_owned();
                    rec.lock().unwrap().push(kind.clone());
                    let fail =
                        (kind == "poster.generated" && b.fail_posters) || (kind == "run.completed" && b.fail_run);
                    if fail {
                        StatusCode::INTERNAL_SERVER_ERROR
                    } else {
                        StatusCode::OK
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{addr}/hook"), seen)
    }

    /// The standard test setup plus a webhook sink and a short request timeout.
    fn with_webhook(dir: &std::path::Path, hook: &str, timeout_secs: u64, max_runs: usize) -> (AppConfig, Router) {
        let (base, _) = setup(dir);
        let cfg = AppConfig::parse(
            &format!(
                r#"
                [source]
                kind = "json_dir"
                dir = "events"
                [photos]
                linkedin = false
                [output.webhook]
                url = "{hook}"
                [http]
                retries = 0
                [server]
                api_key = "0123456789abcdef"
                request_timeout_secs = {timeout_secs}
                max_concurrent_runs = {max_runs}
                "#
            ),
            &base.base_dir,
        )
        .unwrap();
        let app = router(&cfg, Arc::new(Components::build(&cfg, None).unwrap()));
        (cfg, app)
    }

    #[tokio::test]
    async fn timed_out_runs_finish_in_the_background() {
        let (hook, seen) =
            mock_webhook(HookBehaviour { delay: Duration::from_millis(1500), ..Default::default() }).await;
        let dir = tempfile::tempdir().unwrap();
        let (_, app) = with_webhook(dir.path(), &hook, 1, 4);

        let started = std::time::Instant::now();
        let (status, body) = call(&app, "POST", "/v1/events/ev1/posters", "", true).await;
        assert_eq!(status, StatusCode::GATEWAY_TIMEOUT, "{body}");
        assert!(started.elapsed() < Duration::from_millis(2500), "answered at the run deadline, not the backstop");
        assert_eq!(body["error"]["code"], "request_timeout");
        assert_eq!(body["error"]["retryable"], true);
        assert!(body["error"]["message"].as_str().unwrap().contains("continues in the background"), "{body}");

        // The run was not cancelled: it completes and delivers everything.
        let manifest = dir.path().join("out/ev1/manifest.json");
        for _ in 0..50 {
            if seen.lock().unwrap().contains(&"run.completed".to_owned()) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(*seen.lock().unwrap(), ["poster.generated", "run.completed"]);
        assert!(manifest.exists());
    }

    #[tokio::test]
    async fn finalize_failure_returns_the_report_with_a_warning() {
        let (hook, _) = mock_webhook(HookBehaviour { fail_run: true, ..Default::default() }).await;
        let dir = tempfile::tempdir().unwrap();
        let (_, app) = with_webhook(dir.path(), &hook, 30, 4);

        let (status, report) = call(&app, "POST", "/v1/events/ev1/posters", "", true).await;
        assert_eq!(status, StatusCode::OK, "{report}");
        assert_eq!(report["status"], "succeeded");
        assert_eq!(report["posters"].as_array().unwrap().len(), 1);
        let warning = &report["warnings"][0];
        assert_eq!(warning["code"], "finalize_failed");
        assert!(!warning["message"].as_str().unwrap().contains("127.0.0.1"), "no internal URLs: {warning}");
        assert!(dir.path().join("out/ev1/manifest.json").exists(), "the other sinks still finalised");
    }

    #[tokio::test]
    async fn store_failures_are_redacted() {
        let (hook, _) = mock_webhook(HookBehaviour { fail_posters: true, ..Default::default() }).await;
        let dir = tempfile::tempdir().unwrap();
        let (_, app) = with_webhook(dir.path(), &hook, 30, 4);

        let (status, body) = call(&app, "POST", "/v1/events/ev1/posters", "", true).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        assert_eq!(body["error"]["code"], "generation_failed");
        let detail = &body["error"]["details"][0];
        assert_eq!(detail["stage"], "store");
        assert_eq!(detail["message"], "could not store the poster; details are in the server log");
    }

    #[tokio::test]
    async fn busy_server_says_so() {
        let (hook, _) = mock_webhook(HookBehaviour { delay: Duration::from_millis(2500), ..Default::default() }).await;
        let dir = tempfile::tempdir().unwrap();
        let (_, app) = with_webhook(dir.path(), &hook, 1, 1);

        // The first run takes the only slot and keeps it after its request times out.
        let (status, _) = call(&app, "POST", "/v1/events/ev1/posters", "", true).await;
        assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
        let (status, body) = call(&app, "POST", "/v1/events/ev1/posters", "", true).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
        assert_eq!(body["error"]["code"], "server_busy");
        assert_eq!(body["error"]["retryable"], true);
    }

    #[tokio::test]
    async fn async_runs_return_202_and_can_be_followed() {
        let dir = tempfile::tempdir().unwrap();
        let (cfg, components) = setup(dir.path());
        let app = router(&cfg, components);
        let auth = ("authorization", "Bearer 0123456789abcdef");

        let req =
            Request::post("/v1/events/ev1/posters?async=true").header(auth.0, auth.1).body(Body::empty()).unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
        let location = resp.headers()["location"].to_str().unwrap().to_owned();
        let run_id = resp.headers()["x-run-id"].to_str().unwrap().to_owned();
        let accepted: serde_json::Value =
            serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(accepted["run_id"], run_id.as_str());
        assert_eq!(accepted["event_id"], "ev1");
        assert!(matches!(accepted["status"].as_str(), Some("queued" | "running")), "{accepted}");
        assert_eq!(accepted["links"]["self"], location.as_str());
        assert_eq!(location, format!("/v1/runs/{run_id}"));

        let (status, run) = call(&app, "GET", &format!("{location}?wait=10"), "", true).await;
        assert_eq!(status, StatusCode::OK, "{run}");
        assert_eq!(run["status"], "succeeded");
        assert_eq!(run["progress"], serde_json::json!({"total": 1, "done": 1, "failed": 0}));
        assert!(run["started_at"].is_string() && run["finished_at"].is_string());
        assert_eq!(run["report"]["posters"][0]["talk_id"], "t1");
        assert_eq!(run["report"]["run_id"], run_id.as_str(), "the report carries the run id");
        assert!(run.get("error").is_none());

        // The manifest (and so the run.completed webhook) can be matched to the job.
        let manifest: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.path().join("out/ev1/manifest.json")).unwrap()).unwrap();
        assert_eq!(manifest["run_id"], run_id.as_str());
    }

    #[tokio::test]
    async fn async_failures_and_unknown_runs() {
        let dir = tempfile::tempdir().unwrap();
        let (cfg, components) = setup(dir.path());
        let app = router(&cfg, components);

        // Pull mode loads the event in the background: an unknown event fails the run.
        let (status, accepted) = call(&app, "POST", "/v1/events/nope/posters?async=true", "", true).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        let (_, run) =
            call(&app, "GET", &format!("/v1/runs/{}?wait=10", accepted["run_id"].as_str().unwrap()), "", true).await;
        assert_eq!(run["status"], "failed");
        assert_eq!(run["error"]["code"], "event_not_found");
        assert!(run.get("report").is_none());

        // Push mode has the event in hand: a bad one is rejected at once, no run is created.
        let bad = r#"{"id":"x","title":"","community":"c","talks":[]}"#;
        let (status, body) = call(&app, "POST", "/v1/posters?async=true", bad, true).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["error"]["code"], "invalid_event");
        assert!(body["error"].get("run_id").is_none());

        let (status, body) = call(&app, "GET", "/v1/runs/does-not-exist", "", true).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"]["code"], "run_not_found");

        let (status, _) = call(&app, "GET", "/v1/runs/whatever", "", false).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "runs need the API key too");
    }

    #[tokio::test]
    async fn sync_runs_carry_a_run_id_and_timeouts_can_be_followed() {
        let (hook, _) = mock_webhook(HookBehaviour { delay: Duration::from_millis(1500), ..Default::default() }).await;
        let dir = tempfile::tempdir().unwrap();
        let (_, app) = with_webhook(dir.path(), &hook, 1, 4);

        let (status, body) = call(&app, "POST", "/v1/events/ev1/posters", "", true).await;
        assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
        let run_id = body["error"]["run_id"].as_str().expect("timeout names the run").to_owned();
        assert!(body["error"]["message"].as_str().unwrap().contains(&format!("/v1/runs/{run_id}")));

        // `wait` is capped at request_timeout_secs (1 s here), so poll like a client would.
        let mut run = serde_json::Value::Null;
        for _ in 0..10 {
            run = call(&app, "GET", &format!("/v1/runs/{run_id}?wait=5"), "", true).await.1;
            if run["status"] != "running" {
                break;
            }
        }
        assert_eq!(run["status"], "succeeded", "{run}");
        assert_eq!(run["report"]["run_id"], run_id.as_str());
    }

    /// Mock Anthropic API that rejects every key, counting calls.
    async fn rejecting_claude() -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = calls.clone();
        let app = Router::new().route(
            "/v1/messages",
            post(move || {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async {
                    let body = json!({"type": "error", "error": {"type": "authentication_error", "message": "invalid x-api-key"}});
                    (StatusCode::UNAUTHORIZED, Json(body))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{addr}"), calls)
    }

    #[tokio::test]
    async fn ai_failures_are_reported_and_paused() {
        let (claude, calls) = rejecting_claude().await;
        let dir = tempfile::tempdir().unwrap();
        let cfg = AppConfig::parse(
            &format!(
                r#"
                [source]
                kind = "none"
                [photos]
                linkedin = false
                [copy.ai]
                api_key = "sk-revoked"
                base_url = "{claude}"
                [server]
                api_key = "0123456789abcdef"
                "#
            ),
            dir.path(),
        )
        .unwrap();
        let app = router(&cfg, Arc::new(Components::build(&cfg, None).unwrap()));
        let event = r#"{"id":"e1","title":"Rust Night","community":"Rust Baku","talks":[
            {"id":"t1","title":"Async","speaker":{"name":"Ada Lovelace"}},
            {"id":"t2","title":"Macros","speaker":{"name":"Grace Hopper"}},
            {"id":"t3","title":"Unsafe","speaker":{"name":"Linus T"}}]}"#;

        // Default: posters are made with template captions, and the report says why.
        let (status, report) = call(&app, "POST", "/v1/posters", event, true).await;
        assert_eq!(status, StatusCode::OK, "{report}");
        for p in report["posters"].as_array().unwrap() {
            assert_eq!(p["caption_generated_by"], "template");
            assert_eq!(p["caption_fallback"]["code"], "ai_auth_failed");
        }
        assert_eq!(report["warnings"][0]["code"], "ai_auth_failed");
        assert!(report["warnings"][0]["message"].as_str().unwrap().starts_with("3 of 3 captions used the template"));
        assert!(!report.to_string().contains("x-api-key"), "provider text stays in the log");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1, "the bad key is tried once, then paused");

        // The pause is shared: later runs on the server key don't call Claude either.
        call(&app, "POST", "/v1/posters", event, true).await;
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        // Strict mode: talks fail with the AI code instead of using the template.
        let strict = format!(r#"{{"event": {event}, "ai": {{"required": true}}}}"#);
        let (status, body) = call(&app, "POST", "/v1/posters", &strict, true).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        assert_eq!(body["error"]["code"], "generation_failed");
        let detail = &body["error"]["details"][0];
        assert_eq!((detail["stage"].as_str(), detail["code"].as_str()), (Some("copy"), Some("ai_auth_failed")));

        // A caller's own key gets its own breaker: it is tried (and fails) on its own.
        let byok = format!(r#"{{"event": {event}, "ai": {{"api_key": "sk-caller-typo"}}}}"#);
        let (_, report) = call(&app, "POST", "/v1/posters", &byok, true).await;
        assert_eq!(report["posters"][0]["caption_fallback"]["code"], "ai_auth_failed");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);

        let (_, defaults) = call(&app, "GET", "/v1/ai", "", true).await;
        assert_eq!((defaults["required"].as_bool(), defaults["deadline_secs"].as_u64()), (Some(false), Some(60)));
    }

    /// Mock Anthropic Messages API: records (x-api-key, body) and writes a caption that
    /// names the speaker and echoes the requested language.
    async fn mock_claude() -> (String, Arc<std::sync::Mutex<Vec<(String, serde_json::Value)>>>) {
        let seen: Arc<std::sync::Mutex<Vec<(String, serde_json::Value)>>> = Arc::default();
        let rec = seen.clone();
        let app = Router::new().route(
            "/v1/messages",
            post(move |headers: HeaderMap, Json(body): Json<serde_json::Value>| {
                let rec = rec.clone();
                async move {
                    let key = headers["x-api-key"].to_str().unwrap().to_owned();
                    let user = body["messages"][0]["content"].as_str().unwrap_or_default().to_owned();
                    let lang = user
                        .split("Write the LinkedIn post in ")
                        .nth(1)
                        .and_then(|r| r.split(' ').next())
                        .unwrap_or("?")
                        .to_owned();
                    rec.lock().unwrap().push((key, body.clone()));
                    let caption = format!("[{lang}] Ada Lovelace is speaking!");
                    Json(json!({
                        "id": "msg_1", "type": "message", "role": "assistant", "model": body["model"],
                        "content": [{ "type": "text", "text": json!({ "caption": caption }).to_string() }],
                        "stop_reason": "end_turn", "usage": { "input_tokens": 1, "output_tokens": 1 }
                    }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (base, seen)
    }

    #[tokio::test]
    async fn ai_parameters_are_set_per_call() {
        let (claude, seen) = mock_claude().await;
        let dir = tempfile::tempdir().unwrap();
        let cfg = AppConfig::parse(
            &format!(
                r#"
                [source]
                kind = "none"
                [photos]
                linkedin = false
                cache_dir = "cache"
                [copy.ai]
                api_key = "sk-server"
                base_url = "{claude}"
                language = "English"
                [server]
                api_key = "0123456789abcdef"
                [server.ingest_mapping]
                community_default = "Partner Community"
                "#
            ),
            dir.path(),
        )
        .unwrap();
        let app = router(&cfg, Arc::new(Components::build(&cfg, None).unwrap()));
        let event = r#"{"id":"e1","title":"Rust Night","community":"Rust Baku","talks":[{"id":"t1","title":"Async","speaker":{"name":"Ada Lovelace"}}]}"#;
        let caption = |r: &serde_json::Value| r["posters"][0]["caption"].as_str().unwrap().to_owned();

        // Defaults from the config file.
        let (_, defaults) = call(&app, "GET", "/v1/ai", "", true).await;
        assert_eq!(defaults["language"], "English");
        assert_eq!(defaults["server_key_configured"], true);
        assert!(defaults.get("api_key").is_none());

        // Bare event → server defaults.
        let (status, r) = call(&app, "POST", "/v1/posters", event, true).await;
        assert_eq!(status, StatusCode::OK, "{r}");
        assert!(caption(&r).starts_with("[English]"));
        assert_eq!(r["posters"][0]["caption_generated_by"], "ai:claude-opus-5-5");

        // Envelope with per-call AI parameters, including the caller's own key.
        let body = format!(
            r#"{{"event":{event},"ai":{{"language":"Azerbaijani","model":"claude-sonnet-5-5","effort":"low","api_key":"sk-caller","instructions":"Mention free pizza."}}}}"#
        );
        let (status, r) = call(&app, "POST", "/v1/posters", &body, true).await;
        assert_eq!(status, StatusCode::OK, "{r}");
        assert!(caption(&r).starts_with("[Azerbaijani]"));
        assert_eq!(r["posters"][0]["caption_generated_by"], "ai:claude-sonnet-5-5");
        {
            let seen = seen.lock().unwrap();
            let (key, req) = seen.last().unwrap();
            assert_eq!(key, "sk-caller");
            assert_eq!(req["model"], "claude-sonnet-5-5");
            assert_eq!(req["output_config"]["effort"], "low");
            assert!(req["messages"][0]["content"].as_str().unwrap().contains("Mention free pizza."));
        }

        // AI off for one call.
        let (_, r) =
            call(&app, "POST", "/v1/posters", &format!(r#"{{"event":{event},"ai":{{"enabled":false}}}}"#), true).await;
        assert_eq!(r["posters"][0]["caption_generated_by"], "template");

        // Raw webhook: parameters in the X-Poster-Ai header.
        let req = Request::post("/v1/ingest")
            .header("authorization", "Bearer 0123456789abcdef")
            .header("x-poster-ai", r#"{"language":"German"}"#)
            .body(Body::from(event))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let r: serde_json::Value =
            serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert!(caption(&r).starts_with("[German]"));

        // Invalid parameters are rejected before any work, with every problem listed.
        let (status, r) = call(
            &app,
            "POST",
            "/v1/posters",
            &format!(r#"{{"event":{event},"ai":{{"effort":"huge","model":"gpt-4"}}}}"#),
            true,
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(r["error"]["code"], "invalid_ai_parameters");
        let fields: Vec<_> = r["error"]["details"].as_array().unwrap().iter().map(|d| d["field"].clone()).collect();
        assert_eq!(fields, ["ai.model", "ai.effort"], "{r}");
        let (status, _) = call(
            &app,
            "POST",
            "/v1/posters",
            &format!(r#"{{"event":{event},"ai":{{"base_url":"https://evil.example"}}}}"#),
            true,
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(seen.lock().unwrap().len(), 3, "rejected calls never reach the AI");
    }
}
