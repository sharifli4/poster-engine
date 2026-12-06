//! The HTTP API's error contract. Every non-2xx response has this body:
//!
//! ```json
//! {
//!   "error": {
//!     "code": "invalid_event",
//!     "message": "The event has 2 problems.",
//!     "status": 422,
//!     "retryable": false,
//!     "request_id": "6f1c…",
//!     "details": [
//!       { "field": "title", "message": "must not be empty" },
//!       { "field": "talks[0].speaker.photo_data", "message": "photo must be a PNG, JPEG, WebP or GIF image" }
//!     ]
//!   }
//! }
//! ```
//!
//! * `code` is stable and machine-readable: branch on it, never on `message`.
//! * `retryable` says whether repeating the same request later can succeed.
//! * `details` is always an array. Each entry has `message`, plus `field` (a path into the
//!   request) and/or `talk_id` + `stage` (for per-talk failures) when they apply.

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use poster_core::{Problem, Stage, TalkFailure};
use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// 400: the body (or the `X-Poster-Ai` header) is not valid JSON.
    InvalidJson,
    /// 400: a query parameter has the wrong type.
    InvalidQuery,
    /// 400: any other malformed request.
    BadRequest,
    /// 401: missing or wrong API key.
    Unauthorized,
    /// 404: no such endpoint or file.
    NotFound,
    /// 404: the event id is unknown to the event source.
    EventNotFound,
    /// 404: no run with this id (never existed, or expired after `server.run_retention_secs`).
    RunNotFound,
    /// 405: the endpoint exists but not with this method (see the `Allow` header).
    MethodNotAllowed,
    /// 413: the body is larger than `server.max_body_bytes`.
    PayloadTooLarge,
    /// 422: valid JSON with the wrong shape (unknown field, wrong type).
    InvalidRequest,
    /// 422: the event fails validation; `details` lists every problem.
    InvalidEvent,
    /// 422: a raw `/v1/ingest` payload doesn't match `server.ingest_mapping`.
    InvalidMapping,
    /// 422: bad per-call AI parameters.
    InvalidAiParameters,
    /// 500: every talk failed; `details` has one entry per talk with its stage.
    GenerationFailed,
    /// 500: unexpected server error.
    InternalError,
    /// 501: the feature is not configured on this server.
    NotConfigured,
    /// 502: the event source (database, platform API) failed or is unreachable.
    SourceUnavailable,
    /// 503: all `server.max_concurrent_runs` slots stayed busy; the run never started.
    ServerBusy,
    /// 504: no answer within `server.request_timeout_secs`. For poster runs that already
    /// started, the run keeps going in the background and still stores its results.
    RequestTimeout,
}

impl ErrorCode {
    pub fn status(self) -> StatusCode {
        use ErrorCode::*;
        match self {
            InvalidJson | InvalidQuery | BadRequest => StatusCode::BAD_REQUEST,
            Unauthorized => StatusCode::UNAUTHORIZED,
            NotFound | EventNotFound | RunNotFound => StatusCode::NOT_FOUND,
            MethodNotAllowed => StatusCode::METHOD_NOT_ALLOWED,
            PayloadTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            InvalidRequest | InvalidEvent | InvalidMapping | InvalidAiParameters => StatusCode::UNPROCESSABLE_ENTITY,
            GenerationFailed | InternalError => StatusCode::INTERNAL_SERVER_ERROR,
            NotConfigured => StatusCode::NOT_IMPLEMENTED,
            SourceUnavailable => StatusCode::BAD_GATEWAY,
            ServerBusy => StatusCode::SERVICE_UNAVAILABLE,
            RequestTimeout => StatusCode::GATEWAY_TIMEOUT,
        }
    }

    /// Whether the same request may succeed if sent again later (with backoff).
    pub fn retryable(self) -> bool {
        matches!(self, Self::SourceUnavailable | Self::ServerBusy | Self::RequestTimeout)
    }

    /// For framework responses that only carry a status.
    pub fn from_status(status: StatusCode) -> Self {
        match status {
            StatusCode::BAD_REQUEST => Self::BadRequest,
            StatusCode::UNAUTHORIZED => Self::Unauthorized,
            StatusCode::NOT_FOUND => Self::NotFound,
            StatusCode::METHOD_NOT_ALLOWED => Self::MethodNotAllowed,
            StatusCode::PAYLOAD_TOO_LARGE => Self::PayloadTooLarge,
            StatusCode::UNPROCESSABLE_ENTITY => Self::InvalidRequest,
            StatusCode::NOT_IMPLEMENTED => Self::NotConfigured,
            StatusCode::BAD_GATEWAY => Self::SourceUnavailable,
            StatusCode::SERVICE_UNAVAILABLE => Self::ServerBusy,
            StatusCode::GATEWAY_TIMEOUT => Self::RequestTimeout,
            _ => Self::InternalError,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ErrorDetail {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub talk_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stage: Option<Stage>,
    /// Reason code for per-talk failures, e.g. `ai_budget_exhausted`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    pub message: String,
}

impl From<Problem> for ErrorDetail {
    fn from(p: Problem) -> Self {
        Self { field: p.field, talk_id: None, stage: None, code: None, message: p.message }
    }
}

impl From<TalkFailure> for ErrorDetail {
    fn from(f: TalkFailure) -> Self {
        Self { field: None, talk_id: Some(f.talk_id), stage: Some(f.stage), code: f.code, message: f.message }
    }
}

/// An API error. Returned from handlers; the error middleware fills in `request_id`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ApiError {
    pub code: ErrorCode,
    pub message: String,
    pub details: Vec<ErrorDetail>,
    pub request_id: Option<String>,
    /// Set when the error concerns a run that exists and can be followed at
    /// `GET /v1/runs/{run_id}` (a sync request that timed out while the run continues).
    pub run_id: Option<String>,
}

impl ApiError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self { code, message: message.into(), details: Vec::new(), request_id: None, run_id: None }
    }

    pub fn with_details<D: Into<ErrorDetail>>(mut self, details: impl IntoIterator<Item = D>) -> Self {
        self.details = details.into_iter().map(Into::into).collect();
        self
    }

    /// For a list of problems: the message summarises, `details` has each one.
    pub fn problems(code: ErrorCode, what: &str, problems: Vec<Problem>) -> Self {
        let message = match problems.as_slice() {
            [one] => format!("{what}: {one}"),
            many => format!("{what}: {} problems, see details", many.len()),
        };
        Self::new(code, message).with_details(problems)
    }

    pub fn with_run_id(mut self, run_id: impl Into<String>) -> Self {
        self.run_id = Some(run_id.into());
        self
    }

    pub fn body(&self) -> serde_json::Value {
        let mut error = serde_json::json!({
            "code": self.code,
            "message": self.message,
            "status": self.code.status().as_u16(),
            "retryable": self.code.retryable(),
            "request_id": self.request_id,
            "details": self.details,
        });
        if let Some(run_id) = &self.run_id {
            error["run_id"] = run_id.as_str().into();
        }
        serde_json::json!({ "error": error })
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut res = (self.code.status(), Json(self.body())).into_response();
        // Lets the error middleware add the request id without re-parsing the body.
        res.extensions_mut().insert(self);
        res
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn body_shape() {
        let err = ApiError::problems(
            ErrorCode::InvalidEvent,
            "invalid event",
            vec![Problem::at("title", "must not be empty"), Problem::general("something else")],
        );
        let body = err.body();
        assert_eq!(body["error"]["code"], "invalid_event");
        assert_eq!(body["error"]["status"], 422);
        assert_eq!(body["error"]["retryable"], false);
        assert_eq!(body["error"]["message"], "invalid event: 2 problems, see details");
        assert_eq!(body["error"]["details"][0], serde_json::json!({"field": "title", "message": "must not be empty"}));
        assert_eq!(body["error"]["details"][1], serde_json::json!({"message": "something else"}));
        assert!(body["error"]["request_id"].is_null());
    }

    #[test]
    fn retryable_codes_are_transient_ones() {
        for code in [ErrorCode::SourceUnavailable, ErrorCode::ServerBusy, ErrorCode::RequestTimeout] {
            assert!(code.retryable(), "{code:?}");
        }
        for code in [ErrorCode::InvalidEvent, ErrorCode::Unauthorized, ErrorCode::GenerationFailed] {
            assert!(!code.retryable(), "{code:?}");
        }
    }
}
