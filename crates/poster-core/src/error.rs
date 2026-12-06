use serde::{Deserialize, Serialize};

use crate::ports::BoxError;

/// Adapters return this (boxed) from [`EventSource::fetch_event`](crate::EventSource) when the
/// event does not exist, so callers can distinguish "missing" from "broken".
#[derive(Debug, thiserror::Error)]
#[error("event '{0}' not found")]
pub struct EventNotFound(pub String);

/// One thing wrong with a request, tied to the field it is about when there is one.
/// `field` is a path relative to the object that was checked, e.g. `title`,
/// `talks[0].speaker.photo_data`, `photos.async-in-prod` or `ai.model`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Problem {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    pub message: String,
}

impl Problem {
    pub fn at(field: impl Into<String>, message: impl Into<String>) -> Self {
        Self { field: Some(field.into()), message: message.into() }
    }

    pub fn general(message: impl Into<String>) -> Self {
        Self { field: None, message: message.into() }
    }
}

impl std::fmt::Display for Problem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.field {
            Some(field) => write!(f, "{field}: {}", self.message),
            None => f.write_str(&self.message),
        }
    }
}

/// Joins problems for logs and CLI output.
pub fn join_problems(problems: &[Problem]) -> String {
    problems.iter().map(ToString::to_string).collect::<Vec<_>>().join("; ")
}

/// An error with a stable, machine-readable code. Adapters return it (boxed) when the
/// reason matters to clients, e.g. `ai_auth_failed` from a strict AI caption writer; the
/// pipeline copies the code into [`TalkFailure::code`](crate::TalkFailure).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct CodedError {
    pub code: String,
    pub message: String,
}

impl CodedError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self { code: code.into(), message: message.into() }
    }

    /// The code of a boxed error, if it is a `CodedError`.
    pub fn code_of(err: &BoxError) -> Option<&str> {
        err.downcast_ref::<CodedError>().map(|e| e.code.as_str())
    }
}

/// Pipeline stage in which a per-talk failure happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    Photo,
    Render,
    Copy,
    Store,
}

impl std::fmt::Display for Stage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Stage::Photo => "photo",
            Stage::Render => "render",
            Stage::Copy => "copy",
            Stage::Store => "store",
        })
    }
}

/// Run-level failures. Per-talk failures do not abort a run; they are reported in
/// [`RunReport::failures`](crate::RunReport).
#[derive(Debug, thiserror::Error)]
pub enum PipelineError {
    #[error("event '{0}' not found")]
    NotFound(String),
    #[error("failed to load event '{event_id}': {source}")]
    Source {
        event_id: String,
        #[source]
        source: BoxError,
    },
    #[error("invalid event: {}", join_problems(.0))]
    Invalid(Vec<Problem>),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn problems_display_with_their_field() {
        let problems = [Problem::at("talks[0].title", "must not be empty"), Problem::general("no talks selected")];
        assert_eq!(problems[0].to_string(), "talks[0].title: must not be empty");
        assert_eq!(problems[1].to_string(), "no talks selected");
        assert_eq!(join_problems(&problems), "talks[0].title: must not be empty; no talks selected");
        assert_eq!(join_problems(&[]), "");
    }

    #[test]
    fn problem_json_omits_a_missing_field() {
        assert_eq!(serde_json::to_value(Problem::general("x")).unwrap(), serde_json::json!({"message": "x"}));
        assert_eq!(
            serde_json::to_value(Problem::at("a", "x")).unwrap(),
            serde_json::json!({"field": "a", "message": "x"})
        );
    }

    #[test]
    fn codes_survive_boxing() {
        let coded: BoxError = Box::new(CodedError::new("ai_budget_exhausted", "out of credit"));
        assert_eq!(CodedError::code_of(&coded), Some("ai_budget_exhausted"));
        assert_eq!(coded.to_string(), "out of credit", "the code is not part of the message");
        let plain: BoxError = "boom".into();
        assert_eq!(CodedError::code_of(&plain), None);
    }

    #[test]
    fn pipeline_errors_read_well() {
        let invalid = PipelineError::Invalid(vec![Problem::at("title", "must not be empty"), Problem::general("x")]);
        assert_eq!(invalid.to_string(), "invalid event: title: must not be empty; x");
        let source = PipelineError::Source { event_id: "ev".into(), source: "connection refused".into() };
        assert_eq!(source.to_string(), "failed to load event 'ev': connection refused");
        assert_eq!(std::error::Error::source(&source).unwrap().to_string(), "connection refused");
        assert_eq!(Stage::Store.to_string(), "store");
        assert_eq!(serde_json::to_value(Stage::Photo).unwrap(), "photo");
    }
}
