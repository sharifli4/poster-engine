use std::collections::BTreeMap;
use std::sync::Arc;

use chrono::{DateTime, FixedOffset, Utc};
use serde::{Deserialize, Serialize};

/// A community event as understood by the engine. Every event platform is mapped into
/// this canonical shape by an [`EventSource`](crate::ports::EventSource) adapter.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub id: String,
    pub title: String,
    pub community: String,
    #[serde(default)]
    pub starts_at: Option<DateTime<FixedOffset>>,
    #[serde(default)]
    pub venue: Option<String>,
    /// Registration / landing page of the event.
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub talks: Vec<Talk>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Talk {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub description: String,
    /// Talk-specific start time; falls back to the event start when absent.
    #[serde(default)]
    pub starts_at: Option<DateTime<FixedOffset>>,
    pub speaker: Speaker,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Speaker {
    pub name: String,
    /// Professional title, e.g. "Staff Engineer".
    #[serde(default)]
    pub job_title: String,
    #[serde(default)]
    pub company: Option<String>,
    #[serde(default)]
    pub linkedin_url: Option<String>,
    /// Explicit photo override (URL or, when allowed, a local path). Takes precedence
    /// over LinkedIn.
    #[serde(default)]
    pub photo_url: Option<String>,
    /// Uploaded photo: base64 image bytes, optionally as a `data:image/…;base64,` URI.
    /// Takes precedence over every other photo source (LinkedIn included). Never
    /// serialised back out, so it can't leak into reports, webhooks or AI prompts.
    #[serde(default, skip_serializing)]
    pub photo_data: Option<String>,
}

/// Upper bound for a speaker photo, uploaded or downloaded (decoded bytes).
pub const MAX_PHOTO_BYTES: usize = 10 * 1024 * 1024;

impl Speaker {
    /// Decodes [`photo_data`](Self::photo_data). `Ok(None)` when no photo was uploaded.
    /// Checks size and that the bytes look like a PNG, JPEG, WebP or GIF image.
    pub fn decode_photo_data(&self) -> Result<Option<Vec<u8>>, String> {
        use base64::Engine as _;

        let Some(raw) = self.photo_data.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
            return Ok(None);
        };
        let b64 = match raw.strip_prefix("data:") {
            Some(uri) => {
                let (meta, data) = uri.split_once(',').ok_or("data URI has no ',' separator")?;
                if !meta.ends_with(";base64") {
                    return Err("data URI must be base64 encoded (';base64,')".into());
                }
                data
            }
            None => raw,
        };
        if b64.len() > MAX_PHOTO_BYTES / 3 * 4 + 8 {
            return Err(format!("photo is larger than {} MiB", MAX_PHOTO_BYTES / (1024 * 1024)));
        }
        let compact: String = b64.chars().filter(|c| !c.is_ascii_whitespace()).collect();
        let engine = base64::engine::GeneralPurpose::new(
            &base64::alphabet::STANDARD,
            base64::engine::GeneralPurposeConfig::new()
                .with_decode_padding_mode(base64::engine::DecodePaddingMode::Indifferent),
        );
        let bytes = engine.decode(compact).map_err(|e| format!("photo is not valid base64: {e}"))?;
        if bytes.len() > MAX_PHOTO_BYTES {
            return Err(format!("photo is larger than {} MiB", MAX_PHOTO_BYTES / (1024 * 1024)));
        }
        let is_image = bytes.starts_with(b"\x89PNG\r\n\x1a\n")
            || bytes.starts_with(&[0xFF, 0xD8, 0xFF])
            || bytes.starts_with(b"GIF87a")
            || bytes.starts_with(b"GIF89a")
            || (bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP");
        if !is_image {
            return Err("photo must be a PNG, JPEG, WebP or GIF image".into());
        }
        Ok(Some(bytes))
    }
}

/// Raw image bytes for a speaker, plus a human readable note about where it came from.
#[derive(Debug, Clone, PartialEq)]
pub struct Photo {
    pub bytes: Vec<u8>,
    pub content_type: String,
    pub source: String,
}

/// Everything a renderer or copy writer needs for one poster.
#[derive(Debug, Clone)]
pub struct PosterJob {
    pub event: Arc<Event>,
    pub talk: Talk,
    pub photo: Option<Photo>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RenderedPoster {
    pub png: Vec<u8>,
    pub svg: String,
    pub width: u32,
    pub height: u32,
}

/// Text that goes alongside the poster on social platforms.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SocialCopy {
    pub caption: String,
    pub alt_text: String,
    /// Which writer produced the caption, e.g. `"template"` or `"ai:claude-opus-5-5"`.
    #[serde(default)]
    pub generated_by: String,
    /// Why the template caption was used although AI captions were on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback: Option<CaptionFallback>,
}

/// Why an AI caption fell back to the template, e.g. `ai_auth_failed`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptionFallback {
    pub code: String,
    /// Safe to show to clients: never contains keys or raw provider responses.
    pub message: String,
}

/// A fully produced poster, ready to be stored / published.
#[derive(Debug, Clone)]
pub struct PosterBundle {
    pub event_id: String,
    pub event_slug: String,
    pub talk_id: String,
    pub slug: String,
    pub speaker_name: String,
    pub poster: RenderedPoster,
    pub copy: SocialCopy,
    pub photo_source: Option<String>,
}

/// Where a sink stored the artefacts of one bundle, e.g. `{"png": "https://…/poster.png"}`.
pub type ArtifactLocations = BTreeMap<String, String>;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PosterOutput {
    pub talk_id: String,
    pub slug: String,
    pub speaker_name: String,
    pub caption: String,
    pub alt_text: String,
    /// Which writer produced the caption (`template`, `ai:<model>`).
    pub caption_generated_by: String,
    /// Set when AI captions were on but this caption fell back to the template.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caption_fallback: Option<CaptionFallback>,
    /// `None` means the initials placeholder was used.
    pub photo_source: Option<String>,
    pub locations: ArtifactLocations,
    /// The poster PNG itself, only when the caller asked for it
    /// ([`RunOptions::include_images`](crate::RunOptions::include_images)). Attached after
    /// the sinks ran, so it never ends up in `manifest.json` or `run.completed` webhooks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<InlineImage>,
}

/// A poster image embedded in the run report.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InlineImage {
    pub content_type: String,
    pub width: u32,
    pub height: u32,
    pub base64: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TalkFailure {
    pub talk_id: String,
    pub stage: crate::Stage,
    /// Stable reason code when the stage provides one, e.g. `ai_budget_exhausted`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Succeeded,
    Partial,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunReport {
    pub event_id: String,
    pub event_title: String,
    pub status: RunStatus,
    pub generated_at: DateTime<Utc>,
    pub posters: Vec<PosterOutput>,
    pub failures: Vec<TalkFailure>,
    /// Problems that didn't stop any poster, e.g. the run summary (manifest, webhook)
    /// could not be delivered everywhere. Posters listed above were stored.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<RunWarning>,
    /// The run's id when it has one (async jobs, HTTP runs), for correlating webhooks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunWarning {
    /// Stable code, e.g. `finalize_failed`.
    pub code: String,
    pub message: String,
}

impl RunWarning {
    /// The run summary could not be delivered to every sink.
    pub const FINALIZE_FAILED: &'static str = "finalize_failed";
}

impl RunReport {
    pub(crate) fn status_for(posters: usize, failures: usize) -> RunStatus {
        match (posters, failures) {
            (_, 0) => RunStatus::Succeeded,
            (0, _) => RunStatus::Failed,
            _ => RunStatus::Partial,
        }
    }
}

impl Event {
    /// Checks the invariants the pipeline relies on. Returns every problem at once so
    /// integrators can fix their mapping in one go.
    pub fn validate(&self) -> Result<(), Vec<crate::Problem>> {
        use crate::Problem;
        const EMPTY: &str = "must not be empty";
        let mut problems = Vec::new();
        if self.id.trim().is_empty() {
            problems.push(Problem::at("id", EMPTY));
        }
        if self.id.len() > 128 {
            problems.push(Problem::at("id", "must be at most 128 characters"));
        }
        if self.title.trim().is_empty() {
            problems.push(Problem::at("title", EMPTY));
        }
        if self.community.trim().is_empty() {
            problems.push(Problem::at("community", EMPTY));
        }
        if self.talks.is_empty() {
            problems.push(Problem::at("talks", "must contain at least one talk"));
        }
        let mut seen = std::collections::HashSet::new();
        for (i, talk) in self.talks.iter().enumerate() {
            if talk.id.trim().is_empty() {
                problems.push(Problem::at(format!("talks[{i}].id"), EMPTY));
            } else if !seen.insert(talk.id.as_str()) {
                problems.push(Problem::at(format!("talks[{i}].id"), format!("'{}' is used by another talk", talk.id)));
            }
            if talk.title.trim().is_empty() {
                problems.push(Problem::at(format!("talks[{i}].title"), EMPTY));
            }
            if talk.speaker.name.trim().is_empty() {
                problems.push(Problem::at(format!("talks[{i}].speaker.name"), EMPTY));
            }
            if let Err(e) = talk.speaker.decode_photo_data() {
                problems.push(Problem::at(format!("talks[{i}].speaker.photo_data"), e));
            }
        }
        if problems.is_empty() {
            Ok(())
        } else {
            Err(problems)
        }
    }
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;

    use super::*;
    use crate::Problem;

    const PNG_1X1: &str =
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNkYAAAAAYAAjCB0C8AAAAASUVORK5CYII=";

    fn speaker(photo_data: Option<&str>) -> Speaker {
        Speaker {
            name: "Ada".into(),
            job_title: String::new(),
            company: None,
            linkedin_url: None,
            photo_url: None,
            photo_data: photo_data.map(str::to_owned),
        }
    }

    fn talk(id: &str) -> Talk {
        Talk {
            id: id.into(),
            title: "Async".into(),
            description: String::new(),
            starts_at: None,
            speaker: speaker(None),
        }
    }

    fn event(talks: Vec<Talk>) -> Event {
        Event {
            id: "ev".into(),
            title: "Rust Baku".into(),
            community: "Rust Baku".into(),
            starts_at: None,
            venue: None,
            url: None,
            talks,
        }
    }

    fn b64(bytes: &[u8]) -> String {
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    #[test]
    fn photo_data_accepts_bare_base64_data_uris_and_sloppy_input() {
        assert_eq!(speaker(None).decode_photo_data(), Ok(None));
        assert_eq!(speaker(Some("  ")).decode_photo_data(), Ok(None), "blank means no upload");

        let png = speaker(Some(PNG_1X1)).decode_photo_data().unwrap().unwrap();
        assert!(png.starts_with(b"\x89PNG"));
        let uri = format!("data:image/png;base64,{PNG_1X1}");
        assert_eq!(speaker(Some(&uri)).decode_photo_data().unwrap().unwrap(), png);
        let wrapped: String =
            PNG_1X1.as_bytes().chunks(20).map(|c| std::str::from_utf8(c).unwrap()).collect::<Vec<_>>().join("\n");
        assert_eq!(speaker(Some(&wrapped)).decode_photo_data().unwrap().unwrap(), png, "line-wrapped base64");
        let unpadded = PNG_1X1.trim_end_matches('=');
        assert_eq!(speaker(Some(unpadded)).decode_photo_data().unwrap().unwrap(), png, "missing padding");
    }

    #[test]
    fn photo_data_recognises_each_image_format() {
        let mut webp = b"RIFF\0\0\0\0WEBP".to_vec();
        webp.extend_from_slice(b"VP8 ");
        for (name, bytes) in [
            ("jpeg", vec![0xFF, 0xD8, 0xFF, 0xE0]),
            ("gif87", b"GIF87a..".to_vec()),
            ("gif89", b"GIF89a..".to_vec()),
            ("webp", webp),
        ] {
            assert!(speaker(Some(&b64(&bytes))).decode_photo_data().is_ok(), "{name}");
        }
    }

    #[test]
    fn photo_data_errors_say_what_is_wrong() {
        let err = |data: &str| speaker(Some(data)).decode_photo_data().unwrap_err();
        assert_eq!(err("data:image/png;base64"), "data URI has no ',' separator");
        assert!(err("data:image/svg+xml,<svg/>").contains("must be base64 encoded"));
        assert!(err("not base64 !!").contains("not valid base64"));
        assert_eq!(err(&b64(b"%PDF-1.7")), "photo must be a PNG, JPEG, WebP or GIF image");
        assert!(err(&b64(b"RIFF\0\0\0\0WAVE")).contains("must be a PNG"), "RIFF but not WebP");
        let huge = "A".repeat(MAX_PHOTO_BYTES / 3 * 4 + 12);
        assert_eq!(err(&huge), "photo is larger than 10 MiB", "rejected before decoding");
    }

    #[test]
    fn photo_data_is_never_serialised() {
        let json = serde_json::to_value(speaker(Some(PNG_1X1))).unwrap();
        assert!(json.get("photo_data").is_none());
        let back: Speaker = serde_json::from_str(r#"{"name":"Ada","photo_data":"AQID"}"#).unwrap();
        assert_eq!(back.photo_data.as_deref(), Some("AQID"), "but it is read");
    }

    #[test]
    fn a_valid_event_passes() {
        assert_eq!(event(vec![talk("t1"), talk("t2")]).validate(), Ok(()));
    }

    #[test]
    fn validation_reports_every_problem_with_its_path() {
        let mut bad_talk = talk(" ");
        bad_talk.title = String::new();
        bad_talk.speaker = speaker(Some(&b64(b"plain text")));
        bad_talk.speaker.name = "\t".into();
        let mut e = event(vec![talk("t1"), bad_talk, talk("t1")]);
        e.title = " ".into();
        e.community = String::new();

        let problems = e.validate().unwrap_err();
        let fields: Vec<_> = problems.iter().map(|p| p.field.as_deref().unwrap()).collect();
        assert_eq!(
            fields,
            [
                "title",
                "community",
                "talks[1].id",
                "talks[1].title",
                "talks[1].speaker.name",
                "talks[1].speaker.photo_data",
                "talks[2].id"
            ]
        );
        assert_eq!(problems[6], Problem::at("talks[2].id", "'t1' is used by another talk"));
    }

    #[test]
    fn event_needs_an_id_of_sane_length_and_a_talk() {
        let mut e = event(vec![]);
        e.id = String::new();
        assert_eq!(
            e.validate().unwrap_err(),
            [Problem::at("id", "must not be empty"), Problem::at("talks", "must contain at least one talk")]
        );
        e = event(vec![talk("t1")]);
        e.id = "x".repeat(129);
        assert_eq!(e.validate().unwrap_err(), [Problem::at("id", "must be at most 128 characters")]);
        e.id = "x".repeat(128);
        assert!(e.validate().is_ok());
    }

    #[test]
    fn run_status_from_counts() {
        assert_eq!(RunReport::status_for(3, 0), RunStatus::Succeeded);
        assert_eq!(RunReport::status_for(0, 0), RunStatus::Succeeded);
        assert_eq!(RunReport::status_for(2, 1), RunStatus::Partial);
        assert_eq!(RunReport::status_for(0, 2), RunStatus::Failed);
    }

    #[test]
    fn optional_report_fields_stay_out_of_json() {
        let report = RunReport {
            event_id: "ev".into(),
            event_title: "E".into(),
            status: RunStatus::Succeeded,
            generated_at: chrono::Utc::now(),
            posters: vec![],
            failures: vec![TalkFailure {
                talk_id: "t".into(),
                stage: crate::Stage::Copy,
                code: None,
                message: "m".into(),
            }],
            warnings: vec![],
            run_id: None,
        };
        let json = serde_json::to_value(&report).unwrap();
        assert!(json.get("warnings").is_none() && json.get("run_id").is_none());
        assert!(json["failures"][0].get("code").is_none());
        assert_eq!(json["failures"][0]["stage"], "copy");
        assert_eq!(serde_json::from_value::<RunReport>(json).unwrap(), report, "round-trips");
    }
}
