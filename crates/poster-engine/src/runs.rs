//! Registry of poster runs for the async jobs API (`?async=true`, `GET /v1/runs/{id}`).
//!
//! Every HTTP run is registered, sync or async, so a sync request that times out can
//! still be followed by its `run_id`. State lives in memory: finished runs are kept for
//! `server.run_retention_secs` (at most [`MAX_RETAINED`]), unfinished runs are never evicted.
//! With several replicas, poll the replica that accepted the run, or rely on the
//! `run.completed` webhook, which carries the same `run_id`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use poster_core::{Progress, RunReport};
use serde::Serialize;
use tokio::sync::Notify;

use crate::api_error::ApiError;

/// Upper bound on finished runs kept in memory, whatever the retention.
pub const MAX_RETAINED: usize = 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    /// Accepted, waiting for a free slot (`server.max_concurrent_runs`).
    Queued,
    Running,
    /// Finished: every poster generated.
    Succeeded,
    /// Finished: some posters generated, see `report.failures`.
    Partial,
    /// Finished without posters, see `error`.
    Failed,
}

impl RunState {
    pub fn is_finished(self) -> bool {
        matches!(self, Self::Succeeded | Self::Partial | Self::Failed)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct ProgressView {
    /// `null` until the event is loaded and the talks are known.
    pub total: Option<usize>,
    pub done: usize,
    pub failed: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct Links {
    #[serde(rename = "self")]
    pub self_: String,
}

/// What `GET /v1/runs/{id}` (and the 202 of an async request) returns.
#[derive(Debug, Clone, Serialize)]
pub struct RunRecord {
    pub run_id: String,
    pub status: RunState,
    pub event_id: String,
    /// Id of the HTTP request that started the run, for matching server logs.
    pub request_id: Option<String>,
    pub created_at: DateTime<Utc>,
    pub started_at: Option<DateTime<Utc>>,
    pub finished_at: Option<DateTime<Utc>>,
    pub progress: ProgressView,
    /// Present when `status` is `succeeded` or `partial`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub report: Option<RunReport>,
    /// Present when `status` is `failed`: the same object an error response carries.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<serde_json::Value>,
    pub links: Links,
}

struct Entry {
    record: RunRecord,
    finished: Arc<Notify>,
}

/// The queue is full: `server.max_queued_runs` runs are already waiting.
#[derive(Debug)]
pub struct QueueFull;

pub struct RunRegistry {
    entries: Mutex<HashMap<String, Entry>>,
    retention: Duration,
    max_queued: usize,
}

impl RunRegistry {
    pub fn new(retention: Duration, max_queued: usize) -> Self {
        Self { entries: Mutex::new(HashMap::new()), retention, max_queued }
    }

    /// Registers a queued run and returns its id.
    pub fn create(&self, event_id: &str, request_id: Option<String>) -> Result<String, QueueFull> {
        let mut entries = self.entries.lock().unwrap();
        self.evict(&mut entries);
        if entries.values().filter(|e| e.record.status == RunState::Queued).count() >= self.max_queued {
            return Err(QueueFull);
        }
        let run_id = uuid::Uuid::new_v4().to_string();
        let record = RunRecord {
            run_id: run_id.clone(),
            status: RunState::Queued,
            event_id: event_id.to_owned(),
            request_id,
            created_at: Utc::now(),
            started_at: None,
            finished_at: None,
            progress: ProgressView::default(),
            report: None,
            error: None,
            links: Links { self_: format!("/v1/runs/{run_id}") },
        };
        entries.insert(run_id.clone(), Entry { record, finished: Arc::new(Notify::new()) });
        Ok(run_id)
    }

    /// Marks the run as running. Returns `false` if it was withdrawn meanwhile (see
    /// [`withdraw_if_queued`](Self::withdraw_if_queued)): the caller must not run it.
    pub fn start(&self, run_id: &str) -> bool {
        let mut entries = self.entries.lock().unwrap();
        match entries.get_mut(run_id) {
            Some(e) if e.record.status == RunState::Queued => {
                e.record.status = RunState::Running;
                e.record.started_at = Some(Utc::now());
                true
            }
            _ => false,
        }
    }

    /// Drops a run that hasn't started yet. Returns whether it was withdrawn.
    pub fn withdraw_if_queued(&self, run_id: &str) -> bool {
        let mut entries = self.entries.lock().unwrap();
        if entries.get(run_id).is_some_and(|e| e.record.status == RunState::Queued) {
            entries.remove(run_id);
            true
        } else {
            false
        }
    }

    pub fn progress(&self, run_id: &str, p: Progress) {
        if let Some(e) = self.entries.lock().unwrap().get_mut(run_id) {
            e.record.progress = ProgressView { total: Some(p.total), done: p.done, failed: p.failed };
        }
    }

    pub fn finish(&self, run_id: &str, outcome: &Result<RunReport, ApiError>) {
        let mut entries = self.entries.lock().unwrap();
        let Some(e) = entries.get_mut(run_id) else { return };
        let r = &mut e.record;
        r.finished_at = Some(Utc::now());
        match outcome {
            Ok(report) => {
                r.status = match report.status {
                    poster_core::RunStatus::Succeeded => RunState::Succeeded,
                    poster_core::RunStatus::Partial => RunState::Partial,
                    poster_core::RunStatus::Failed => RunState::Failed,
                };
                r.report = Some(report.clone());
            }
            Err(err) => {
                r.status = RunState::Failed;
                let mut err = err.clone();
                err.request_id = r.request_id.clone();
                r.error = Some(err.body()["error"].clone());
            }
        }
        e.finished.notify_waiters();
    }

    pub fn get(&self, run_id: &str) -> Option<RunRecord> {
        self.entries.lock().unwrap().get(run_id).map(|e| e.record.clone())
    }

    /// Returns the run once it has finished, or as it is when `timeout` expires.
    pub async fn wait_finished(&self, run_id: &str, timeout: Duration) -> Option<RunRecord> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let finished = {
                let entries = self.entries.lock().unwrap();
                let e = entries.get(run_id)?;
                if e.record.status.is_finished() || timeout.is_zero() {
                    return Some(e.record.clone());
                }
                Arc::clone(&e.finished)
            };
            let notified = finished.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            // Re-check: the run may have finished before we started listening.
            if self.get(run_id)?.status.is_finished() {
                return self.get(run_id);
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return self.get(run_id);
            }
        }
    }

    fn evict(&self, entries: &mut HashMap<String, Entry>) {
        let now = Utc::now();
        let retention = chrono::Duration::from_std(self.retention).unwrap_or(chrono::Duration::MAX);
        entries.retain(|_, e| match e.record.finished_at {
            Some(t) => now - t < retention,
            None => true,
        });
        let mut finished: Vec<(DateTime<Utc>, String)> =
            entries.iter().filter_map(|(id, e)| e.record.finished_at.map(|t| (t, id.clone()))).collect();
        if finished.len() > MAX_RETAINED {
            finished.sort();
            for (_, id) in &finished[..finished.len() - MAX_RETAINED] {
                entries.remove(id);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api_error::ErrorCode;

    fn report(status: poster_core::RunStatus) -> RunReport {
        RunReport {
            event_id: "ev".into(),
            event_title: "E".into(),
            status,
            generated_at: Utc::now(),
            posters: vec![],
            failures: vec![],
            warnings: vec![],
            run_id: None,
        }
    }

    #[test]
    fn lifecycle() {
        let reg = RunRegistry::new(Duration::from_secs(60), 10);
        let id = reg.create("ev", Some("req-1".into())).unwrap();
        assert_eq!(reg.get(&id).unwrap().status, RunState::Queued);
        assert!(reg.start(&id));
        assert!(!reg.start(&id), "starts once");
        reg.progress(&id, Progress { total: 3, done: 1, failed: 0 });
        assert_eq!(reg.get(&id).unwrap().progress.total, Some(3));
        reg.finish(&id, &Ok(report(poster_core::RunStatus::Partial)));
        let r = reg.get(&id).unwrap();
        assert_eq!(r.status, RunState::Partial);
        assert!(r.report.is_some() && r.error.is_none() && r.finished_at.is_some());
    }

    #[test]
    fn failures_carry_the_error_object() {
        let reg = RunRegistry::new(Duration::from_secs(60), 10);
        let id = reg.create("ev", Some("req-9".into())).unwrap();
        reg.start(&id);
        reg.finish(&id, &Err(ApiError::new(ErrorCode::EventNotFound, "event 'ev' not found")));
        let r = reg.get(&id).unwrap();
        assert_eq!(r.status, RunState::Failed);
        let err = r.error.unwrap();
        assert_eq!(err["code"], "event_not_found");
        assert_eq!(err["request_id"], "req-9");
    }

    #[test]
    fn queue_limit_and_withdrawal() {
        let reg = RunRegistry::new(Duration::from_secs(60), 1);
        let id = reg.create("ev", None).unwrap();
        assert!(reg.create("ev", None).is_err(), "one queued run is the limit");
        assert!(reg.withdraw_if_queued(&id));
        assert!(!reg.start(&id), "a withdrawn run must not start");
        assert!(reg.create("ev", None).is_ok());
    }

    #[test]
    fn finished_runs_expire() {
        let reg = RunRegistry::new(Duration::ZERO, 10);
        let id = reg.create("ev", None).unwrap();
        reg.start(&id);
        reg.finish(&id, &Ok(report(poster_core::RunStatus::Succeeded)));
        let running = reg.create("ev", None).unwrap();
        assert!(reg.get(&id).is_none(), "evicted on the next create");
        assert!(reg.get(&running).is_some(), "unfinished runs stay");
    }

    #[tokio::test]
    async fn wait_returns_on_finish_or_timeout() {
        let reg = Arc::new(RunRegistry::new(Duration::from_secs(60), 10));
        let id = reg.create("ev", None).unwrap();
        reg.start(&id);
        let r = reg.wait_finished(&id, Duration::from_millis(50)).await.unwrap();
        assert_eq!(r.status, RunState::Running, "times out with the current state");

        let (reg2, id2) = (reg.clone(), id.clone());
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            reg2.finish(&id2, &Ok(report(poster_core::RunStatus::Succeeded)));
        });
        let r = reg.wait_finished(&id, Duration::from_secs(5)).await.unwrap();
        assert_eq!(r.status, RunState::Succeeded);
        assert!(reg.wait_finished("nope", Duration::ZERO).await.is_none());
    }
}
