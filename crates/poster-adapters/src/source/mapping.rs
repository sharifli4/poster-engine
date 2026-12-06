//! Declarative JSON → [`Event`] mapping using JSON Pointers (RFC 6901).
//!
//! Defaults match the canonical schema, so an empty mapping accepts the engine's own
//! JSON format. Override individual pointers to attach a different platform:
//!
//! ```toml
//! [source.mapping]
//! title = "/name/text"
//! community = "/organizer/name"
//! starts_at = "/start/utc"
//! talks = "/sessions"
//! [source.mapping.talk]
//! speakers = "/speakers"          # one poster per speaker of a session
//! [source.mapping.talk.speaker]
//! name = "/fullName"
//! job_title = "/tagLine"
//! ```

use chrono::{DateTime, FixedOffset, NaiveDateTime, TimeZone, Utc};
use poster_core::{Event, Speaker, Talk};
use serde::Deserialize;
use serde_json::Value;

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EventMapping {
    /// Pointer to the event object inside the payload (e.g. "/data" for wrapped responses).
    pub root: String,
    pub id: String,
    pub title: String,
    pub community: Option<String>,
    /// Used when `community` is unset or missing in the payload.
    pub community_default: Option<String>,
    pub starts_at: Option<String>,
    pub venue: Option<String>,
    pub url: Option<String>,
    /// Pointer to the array of talks/sessions.
    pub talks: String,
    pub talk: TalkMapping,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TalkMapping {
    pub id: String,
    pub title: String,
    pub description: Option<String>,
    pub starts_at: Option<String>,
    /// When set, points at an array of speakers inside each talk; one poster is produced per
    /// speaker and `speaker.*` pointers are relative to each array element.
    pub speakers: Option<String>,
    pub speaker: SpeakerMapping,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SpeakerMapping {
    pub name: String,
    pub job_title: Option<String>,
    pub company: Option<String>,
    pub linkedin_url: Option<String>,
    pub photo_url: Option<String>,
    /// Base64 / data-URI image uploaded with the payload.
    pub photo_data: Option<String>,
}

impl Default for EventMapping {
    fn default() -> Self {
        Self {
            root: String::new(),
            id: "/id".into(),
            title: "/title".into(),
            community: Some("/community".into()),
            community_default: None,
            starts_at: Some("/starts_at".into()),
            venue: Some("/venue".into()),
            url: Some("/url".into()),
            talks: "/talks".into(),
            talk: TalkMapping::default(),
        }
    }
}

impl Default for TalkMapping {
    fn default() -> Self {
        Self {
            id: "/id".into(),
            title: "/title".into(),
            description: Some("/description".into()),
            starts_at: Some("/starts_at".into()),
            speakers: None,
            speaker: SpeakerMapping {
                name: "/speaker/name".into(),
                job_title: Some("/speaker/job_title".into()),
                company: Some("/speaker/company".into()),
                linkedin_url: Some("/speaker/linkedin_url".into()),
                photo_url: Some("/speaker/photo_url".into()),
                photo_data: Some("/speaker/photo_data".into()),
            },
        }
    }
}

impl Default for SpeakerMapping {
    fn default() -> Self {
        Self {
            name: "/name".into(),
            job_title: Some("/job_title".into()),
            company: Some("/company".into()),
            linkedin_url: Some("/linkedin_url".into()),
            photo_url: Some("/photo_url".into()),
            photo_data: Some("/photo_data".into()),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum MappingError {
    #[error("required field missing at '{0}'")]
    Missing(String),
    #[error("field at '{0}' is not a string or number")]
    NotScalar(String),
    #[error("field at '{0}' is not an array")]
    NotArray(String),
    #[error("field at '{pointer}' is not a valid date-time: '{value}'")]
    BadDate { pointer: String, value: String },
}

impl MappingError {
    /// The JSON pointer (into the incoming payload) that failed.
    pub fn pointer(&self) -> &str {
        match self {
            Self::Missing(p) | Self::NotScalar(p) | Self::NotArray(p) => p,
            Self::BadDate { pointer, .. } => pointer,
        }
    }
}

impl EventMapping {
    pub fn map(&self, payload: &Value) -> Result<Event, MappingError> {
        let root = if self.root.is_empty() {
            payload
        } else {
            payload.pointer(&self.root).ok_or_else(|| MappingError::Missing(self.root.clone()))?
        };
        let talks_val = root.pointer(&self.talks).ok_or_else(|| MappingError::Missing(self.talks.clone()))?;
        let talk_items = talks_val.as_array().ok_or_else(|| MappingError::NotArray(self.talks.clone()))?;

        let mut talks = Vec::new();
        for (i, item) in talk_items.iter().enumerate() {
            let at = |p: &str| format!("{}/{i}{p}", self.talks);
            let m = &self.talk;
            let id = required(item, &m.id).map_err(|_| MappingError::Missing(at(&m.id)))?;
            let title = required(item, &m.title).map_err(|_| MappingError::Missing(at(&m.title)))?;
            let description = optional(item, &m.description)?.unwrap_or_default();
            let starts_at = date(item, &m.starts_at)?;

            match &m.speakers {
                None => talks.push(Talk { id, title, description, starts_at, speaker: map_speaker(item, &m.speaker)? }),
                Some(ptr) => {
                    let Some(list) = item.pointer(ptr) else { continue };
                    let list = list.as_array().ok_or_else(|| MappingError::NotArray(at(ptr)))?;
                    let many = list.len() > 1;
                    for (j, sp) in list.iter().enumerate() {
                        talks.push(Talk {
                            id: if many { format!("{id}-{}", j + 1) } else { id.clone() },
                            title: title.clone(),
                            description: description.clone(),
                            starts_at,
                            speaker: map_speaker(sp, &m.speaker)?,
                        });
                    }
                }
            }
        }

        Ok(Event {
            id: required(root, &self.id)?,
            title: required(root, &self.title)?,
            community: optional(root, &self.community)?
                .or_else(|| self.community_default.clone())
                .ok_or_else(|| MappingError::Missing(self.community.clone().unwrap_or_else(|| "community".into())))?,
            starts_at: date(root, &self.starts_at)?,
            venue: optional(root, &self.venue)?,
            url: optional(root, &self.url)?,
            talks,
        })
    }
}

fn map_speaker(v: &Value, m: &SpeakerMapping) -> Result<Speaker, MappingError> {
    Ok(Speaker {
        name: required(v, &m.name)?,
        job_title: optional(v, &m.job_title)?.unwrap_or_default(),
        company: optional(v, &m.company)?,
        linkedin_url: optional(v, &m.linkedin_url)?,
        photo_url: optional(v, &m.photo_url)?,
        photo_data: optional(v, &m.photo_data)?,
    })
}

fn scalar(v: &Value, pointer: &str) -> Result<Option<String>, MappingError> {
    match v.pointer(pointer) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.trim().to_owned()).filter(|s| !s.is_empty())),
        Some(Value::Number(n)) => Ok(Some(n.to_string())),
        Some(Value::Bool(b)) => Ok(Some(b.to_string())),
        Some(_) => Err(MappingError::NotScalar(pointer.to_owned())),
    }
}

fn required(v: &Value, pointer: &str) -> Result<String, MappingError> {
    scalar(v, pointer)?.ok_or_else(|| MappingError::Missing(pointer.to_owned()))
}

fn optional(v: &Value, pointer: &Option<String>) -> Result<Option<String>, MappingError> {
    match pointer {
        Some(p) => scalar(v, p),
        None => Ok(None),
    }
}

fn date(v: &Value, pointer: &Option<String>) -> Result<Option<DateTime<FixedOffset>>, MappingError> {
    let Some(raw) = optional(v, pointer)? else { return Ok(None) };
    parse_datetime(&raw)
        .map(Some)
        .ok_or_else(|| MappingError::BadDate { pointer: pointer.clone().unwrap_or_default(), value: raw })
}

/// Accepts RFC 3339, `YYYY-MM-DD HH:MM[:SS]` / `YYYY-MM-DDTHH:MM[:SS]` (assumed UTC),
/// bare dates, and unix timestamps (seconds or milliseconds).
pub fn parse_datetime(raw: &str) -> Option<DateTime<FixedOffset>> {
    let raw = raw.trim();
    if let Ok(d) = DateTime::parse_from_rfc3339(raw) {
        return Some(d);
    }
    for fmt in ["%Y-%m-%d %H:%M:%S", "%Y-%m-%dT%H:%M:%S", "%Y-%m-%d %H:%M", "%Y-%m-%dT%H:%M", "%Y-%m-%d %H:%M:%S%.f"] {
        if let Ok(n) = NaiveDateTime::parse_from_str(raw, fmt) {
            return Some(Utc.from_utc_datetime(&n).fixed_offset());
        }
    }
    if let Ok(d) = chrono::NaiveDate::parse_from_str(raw, "%Y-%m-%d") {
        return Some(Utc.from_utc_datetime(&d.and_hms_opt(0, 0, 0)?).fixed_offset());
    }
    if let Ok(n) = raw.parse::<i64>() {
        let secs = if n > 100_000_000_000 { n / 1000 } else { n };
        return DateTime::from_timestamp(secs, 0).map(|d| d.fixed_offset());
    }
    None
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn canonical_payload_with_default_mapping() {
        let payload = json!({
            "id": "ev1", "title": "Rust Night", "community": "Rust Baku",
            "starts_at": "2026-12-10T19:00:00+04:00", "venue": "Hub", "url": null,
            "talks": [{ "id": 7, "title": "Async", "description": "deep dive",
                        "speaker": { "name": "Ada", "job_title": "Eng", "linkedin_url": "https://linkedin.com/in/ada" } }]
        });
        let ev = EventMapping::default().map(&payload).unwrap();
        assert_eq!(ev.id, "ev1");
        assert_eq!(ev.talks[0].id, "7");
        assert_eq!(ev.talks[0].speaker.linkedin_url.as_deref(), Some("https://linkedin.com/in/ada"));
        assert_eq!(ev.url, None);
        assert_eq!(ev.starts_at.unwrap().to_rfc3339(), "2026-12-10T19:00:00+04:00");
    }

    #[test]
    fn custom_platform_with_speaker_arrays() {
        let payload = json!({ "data": {
            "uid": "x", "name": { "text": "Cloud Day" }, "start": { "utc": "2026-12-10 15:00:00" },
            "sessions": [
                { "sid": "s1", "headline": "Panel", "people": [ { "fullName": "A B", "tagLine": "CTO" }, { "fullName": "C D" } ] },
                { "sid": "s2", "headline": "Solo",  "people": [ { "fullName": "E F" } ] },
                { "sid": "s3", "headline": "Break" }
            ]
        }});
        let mapping: EventMapping = serde_json::from_value(json!({
            "root": "/data", "id": "/uid", "title": "/name/text", "community": null,
            "community_default": "Cloud Community", "starts_at": "/start/utc", "talks": "/sessions",
            "talk": { "id": "/sid", "title": "/headline", "speakers": "/people",
                      "speaker": { "name": "/fullName", "job_title": "/tagLine" } }
        }))
        .unwrap();
        let ev = mapping.map(&payload).unwrap();
        assert_eq!(ev.community, "Cloud Community");
        let ids: Vec<_> = ev.talks.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, ["s1-1", "s1-2", "s2"]);
        assert_eq!(ev.talks[0].speaker.job_title, "CTO");
        assert_eq!(ev.starts_at.unwrap().to_rfc3339(), "2026-12-10T15:00:00+00:00");
    }

    #[test]
    fn missing_required_field_names_the_pointer() {
        let err = EventMapping::default()
            .map(&json!({"id": "1", "title": "t", "community": "c", "talks": [{"id": "a"}]}))
            .unwrap_err();
        assert_eq!(err.to_string(), "required field missing at '/talks/0/title'");
    }

    #[test]
    fn parses_many_date_shapes() {
        assert!(parse_datetime("2026-01-02").is_some());
        assert!(parse_datetime("1767225600").is_some());
        assert!(parse_datetime("1767225600000").is_some());
        assert!(parse_datetime("next tuesday").is_none());
    }
}
