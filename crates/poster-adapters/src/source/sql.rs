use async_trait::async_trait;
use poster_core::{Event, EventNotFound, EventSource, Speaker, Talk};
use serde::Deserialize;
use sqlx::any::{AnyPoolOptions, AnyRow};
use sqlx::{AnyPool, Row};

use super::mapping::parse_datetime;
use crate::BoxError;

/// Reference schema used by the default queries (and by `poster-engine demo`).
pub const DEFAULT_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS events (
    id         TEXT PRIMARY KEY,
    title      TEXT NOT NULL,
    community  TEXT NOT NULL,
    starts_at  TEXT,
    venue      TEXT,
    url        TEXT
);
CREATE TABLE IF NOT EXISTS talks (
    id                   TEXT PRIMARY KEY,
    event_id             TEXT NOT NULL REFERENCES events(id),
    position             INTEGER NOT NULL DEFAULT 0,
    title                TEXT NOT NULL,
    description          TEXT NOT NULL DEFAULT '',
    starts_at            TEXT,
    speaker_name         TEXT NOT NULL,
    speaker_job_title    TEXT NOT NULL DEFAULT '',
    speaker_company      TEXT,
    speaker_linkedin_url TEXT,
    speaker_photo_url    TEXT
);
"#;

const DEFAULT_EVENT_QUERY: &str = "SELECT id, title, community, starts_at, venue, url FROM events WHERE id = $1";
const DEFAULT_TALKS_QUERY: &str = "SELECT id, title, description, starts_at, speaker_name, speaker_job_title, \
     speaker_company, speaker_linkedin_url, speaker_photo_url FROM talks WHERE event_id = $1 ORDER BY position, id";

/// Works with any existing schema: write queries that alias your columns to the names used
/// by the defaults. Every selected column must be text (cast timestamps/ids, e.g.
/// `CAST(id AS TEXT) AS id`, `to_char(...)`). The single bind parameter is the event id
/// (`$1` for Postgres/SQLite, `?` for MySQL).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SqlSourceConfig {
    /// e.g. `postgres://user:pass@host/db`, `mysql://…`, `sqlite://events.db`.
    pub url: String,
    #[serde(default)]
    pub event_query: Option<String>,
    #[serde(default)]
    pub talks_query: Option<String>,
    #[serde(default = "default_max_connections")]
    pub max_connections: u32,
}

fn default_max_connections() -> u32 {
    5
}

pub struct SqlEventSource {
    pool: AnyPool,
    event_query: String,
    talks_query: String,
}

impl SqlEventSource {
    /// Connects lazily, so the engine can start even while the database is briefly down.
    pub fn connect_lazy(cfg: &SqlSourceConfig) -> Result<Self, BoxError> {
        sqlx::any::install_default_drivers();
        let pool = AnyPoolOptions::new()
            .max_connections(cfg.max_connections)
            .acquire_timeout(std::time::Duration::from_secs(10))
            .connect_lazy(&cfg.url)?;
        Ok(Self::from_pool(pool, cfg))
    }

    pub fn from_pool(pool: AnyPool, cfg: &SqlSourceConfig) -> Self {
        Self {
            pool,
            event_query: cfg.event_query.clone().unwrap_or_else(|| DEFAULT_EVENT_QUERY.into()),
            talks_query: cfg.talks_query.clone().unwrap_or_else(|| DEFAULT_TALKS_QUERY.into()),
        }
    }

    pub fn pool(&self) -> &AnyPool {
        &self.pool
    }
}

fn text(row: &AnyRow, col: &str) -> Result<Option<String>, BoxError> {
    let v: Option<String> = row.try_get(col).map_err(|e| format!("column '{col}': {e}"))?;
    Ok(v.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()))
}

fn req(row: &AnyRow, col: &str) -> Result<String, BoxError> {
    text(row, col)?.ok_or_else(|| format!("column '{col}' is NULL/empty").into())
}

fn when(row: &AnyRow, col: &str) -> Result<Option<chrono::DateTime<chrono::FixedOffset>>, BoxError> {
    match text(row, col)? {
        None => Ok(None),
        Some(raw) => {
            parse_datetime(&raw).map(Some).ok_or_else(|| format!("column '{col}' has unparseable date '{raw}'").into())
        }
    }
}

#[async_trait]
impl EventSource for SqlEventSource {
    async fn fetch_event(&self, event_id: &str) -> Result<Event, BoxError> {
        let Some(ev) = sqlx::query(&self.event_query).bind(event_id).fetch_optional(&self.pool).await? else {
            return Err(Box::new(EventNotFound(event_id.to_owned())));
        };
        let rows = sqlx::query(&self.talks_query).bind(event_id).fetch_all(&self.pool).await?;
        let talks = rows
            .iter()
            .map(|r| {
                Ok(Talk {
                    id: req(r, "id")?,
                    title: req(r, "title")?,
                    description: text(r, "description")?.unwrap_or_default(),
                    starts_at: when(r, "starts_at")?,
                    speaker: Speaker {
                        name: req(r, "speaker_name")?,
                        job_title: text(r, "speaker_job_title")?.unwrap_or_default(),
                        company: text(r, "speaker_company")?,
                        linkedin_url: text(r, "speaker_linkedin_url")?,
                        photo_url: text(r, "speaker_photo_url")?,
                        photo_data: None,
                    },
                })
            })
            .collect::<Result<Vec<_>, BoxError>>()?;
        Ok(Event {
            id: req(&ev, "id")?,
            title: req(&ev, "title")?,
            community: req(&ev, "community")?,
            starts_at: when(&ev, "starts_at")?,
            venue: text(&ev, "venue")?,
            url: text(&ev, "url")?,
            talks,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn loads_event_from_sqlite() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = SqlSourceConfig {
            url: format!("sqlite://{}?mode=rwc", dir.path().join("t.db").display()),
            event_query: None,
            talks_query: None,
            max_connections: 1,
        };
        let src = SqlEventSource::connect_lazy(&cfg).unwrap();
        sqlx::raw_sql(DEFAULT_SCHEMA).execute(src.pool()).await.unwrap();
        sqlx::raw_sql(
            "INSERT INTO events VALUES ('e1','Rust Night','Rust Baku','2026-12-10T19:00:00+04:00','Hub',NULL);
             INSERT INTO talks VALUES ('t2','e1',2,'Second','','2026-12-10 20:00','Bob','',NULL,NULL,NULL);
             INSERT INTO talks VALUES ('t1','e1',1,'First','Desc',NULL,'Ada','Eng','Acme','https://www.linkedin.com/in/ada',NULL);",
        )
        .execute(src.pool())
        .await
        .unwrap();

        let ev = src.fetch_event("e1").await.unwrap();
        assert_eq!(ev.community, "Rust Baku");
        assert_eq!(ev.talks.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["t1", "t2"]);
        assert_eq!(ev.talks[0].speaker.company.as_deref(), Some("Acme"));
        assert!(ev.talks[1].starts_at.is_some());
        assert!(src.fetch_event("nope").await.unwrap_err().downcast_ref::<EventNotFound>().is_some());
    }
}
