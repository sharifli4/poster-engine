//! The variables exposed to poster and caption templates. Both renderers share this so a
//! template author sees the same names everywhere.

use chrono::{DateTime, FixedOffset};
use poster_core::text::initials;
use poster_core::PosterJob;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Formatting {
    /// chrono strftime format, e.g. "%A, %B %-d, %Y".
    pub date_format: String,
    pub time_format: String,
    /// Added to the caption; `#` is prepended when missing.
    pub hashtags: Vec<String>,
}

impl Default for Formatting {
    fn default() -> Self {
        Self { date_format: "%A, %B %-d, %Y".into(), time_format: "%H:%M".into(), hashtags: vec![] }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct TemplateContext {
    pub event: EventCtx,
    pub talk: TalkCtx,
    pub speaker: SpeakerCtx,
    /// Space separated, normalised hashtags.
    pub hashtags: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct EventCtx {
    pub id: String,
    pub title: String,
    pub community: String,
    pub date: Option<String>,
    pub time: Option<String>,
    pub venue: Option<String>,
    pub url: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TalkCtx {
    pub id: String,
    pub title: String,
    pub description: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct SpeakerCtx {
    pub name: String,
    pub first_name: String,
    pub job_title: String,
    pub company: Option<String>,
    /// "Job Title @ Company" (or whichever part exists).
    pub headline: String,
    pub initials: String,
    pub linkedin_url: Option<String>,
}

impl TemplateContext {
    pub fn build(job: &PosterJob, fmt: &Formatting) -> Self {
        let event = &job.event;
        let talk = &job.talk;
        let speaker = &talk.speaker;
        let when: Option<DateTime<FixedOffset>> = talk.starts_at.or(event.starts_at);

        let company = speaker.company.as_deref().map(str::trim).filter(|c| !c.is_empty()).map(str::to_owned);
        let headline = match (speaker.job_title.trim(), company.as_deref()) {
            ("", None) => String::new(),
            ("", Some(c)) => c.to_owned(),
            (t, None) => t.to_owned(),
            (t, Some(c)) if t.to_lowercase().contains(&c.to_lowercase()) => t.to_owned(),
            (t, Some(c)) => format!("{t} @ {c}"),
        };

        Self {
            event: EventCtx {
                id: event.id.clone(),
                title: event.title.trim().to_owned(),
                community: event.community.trim().to_owned(),
                date: when.map(|d| d.format(&fmt.date_format).to_string()),
                time: when.map(|d| d.format(&fmt.time_format).to_string()),
                venue: non_empty(&event.venue),
                url: non_empty(&event.url),
            },
            talk: TalkCtx {
                id: talk.id.clone(),
                title: talk.title.trim().to_owned(),
                description: talk.description.split_whitespace().collect::<Vec<_>>().join(" "),
            },
            speaker: SpeakerCtx {
                name: speaker.name.trim().to_owned(),
                first_name: speaker.name.split_whitespace().next().unwrap_or_default().to_owned(),
                job_title: speaker.job_title.trim().to_owned(),
                company,
                headline,
                initials: initials(&speaker.name),
                linkedin_url: non_empty(&speaker.linkedin_url),
            },
            hashtags: fmt
                .hashtags
                .iter()
                .map(|h| h.trim().trim_start_matches('#').replace(char::is_whitespace, ""))
                .filter(|h| !h.is_empty())
                .map(|h| format!("#{h}"))
                .collect::<Vec<_>>()
                .join(" "),
        }
    }
}

fn non_empty(v: &Option<String>) -> Option<String> {
    v.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned)
}

/// Registers helpers available in every template:
/// * `wrap(text, width, max_lines=3)` → list of lines
/// * `truncate_chars(text, n)` filter
pub(crate) fn register_helpers(env: &mut minijinja::Environment<'static>) {
    env.add_function("wrap", |text: String, width: usize, max_lines: Option<usize>| {
        poster_core::text::wrap(&text, width, max_lines.unwrap_or(3))
    });
    env.add_filter("truncate_chars", |text: String, n: usize| {
        if text.chars().count() <= n {
            text
        } else {
            let mut s: String = text.chars().take(n.saturating_sub(1)).collect();
            s = s.trim_end().to_owned();
            s.push('…');
            s
        }
    });
}

/// A representative job used to self-test templates at startup.
pub(crate) fn sample_job() -> PosterJob {
    use std::sync::Arc;

    use poster_core::{Event, Speaker, Talk};
    PosterJob {
        event: Arc::new(Event {
            id: "self-test".into(),
            title: "Self test".into(),
            community: "Community".into(),
            starts_at: DateTime::parse_from_rfc3339("2026-01-01T18:00:00Z").ok(),
            venue: Some("Venue".into()),
            url: Some("https://example.com".into()),
            talks: vec![],
        }),
        talk: Talk {
            id: "t".into(),
            title: "Talk".into(),
            description: "Description".into(),
            starts_at: None,
            speaker: Speaker {
                name: "Ada Lovelace".into(),
                job_title: "Engineer".into(),
                company: Some("Acme".into()),
                linkedin_url: Some("https://www.linkedin.com/in/ada".into()),
                photo_url: None,
                photo_data: None,
            },
        },
        photo: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(edit: impl FnOnce(&mut PosterJob)) -> PosterJob {
        let mut j = sample_job();
        edit(&mut j);
        j
    }

    fn ctx(j: &PosterJob) -> TemplateContext {
        TemplateContext::build(j, &Formatting::default())
    }

    #[test]
    fn sample_job_context() {
        let c = ctx(&sample_job());
        assert_eq!(c.event.date.as_deref(), Some("Thursday, January 1, 2026"));
        assert_eq!(c.event.time.as_deref(), Some("18:00"));
        assert_eq!(c.speaker.first_name, "Ada");
        assert_eq!(c.speaker.initials, "AL");
        assert_eq!(c.speaker.headline, "Engineer @ Acme");
        assert_eq!(c.hashtags, "");
    }

    #[test]
    fn headline_combines_whatever_exists() {
        let headline = |title: &str, company: Option<&str>| {
            ctx(&job(|j| {
                j.talk.speaker.job_title = title.into();
                j.talk.speaker.company = company.map(str::to_owned);
            }))
            .speaker
            .headline
        };
        assert_eq!(headline("", None), "");
        assert_eq!(headline(" ", Some("  ")), "", "blank company is no company");
        assert_eq!(headline("", Some("Acme")), "Acme");
        assert_eq!(headline("CTO", None), "CTO");
        assert_eq!(headline("CTO at ACME", Some("Acme")), "CTO at ACME", "company not repeated");
    }

    #[test]
    fn talk_time_wins_and_no_time_means_no_date() {
        let c = ctx(&job(|j| j.talk.starts_at = DateTime::parse_from_rfc3339("2026-03-05T09:30:00+04:00").ok()));
        assert_eq!(
            (c.event.date.as_deref(), c.event.time.as_deref()),
            (Some("Thursday, March 5, 2026"), Some("09:30"))
        );
        let c = ctx(&job(|j| std::sync::Arc::make_mut(&mut j.event).starts_at = None));
        assert_eq!((c.event.date, c.event.time), (None, None));
    }

    #[test]
    fn text_is_tidied() {
        let c = ctx(&job(|j| {
            j.talk.title = "  Async Rust  ".into();
            j.talk.description = "line one\n\n   line   two".into();
            std::sync::Arc::make_mut(&mut j.event).venue = Some("   ".into());
            j.talk.speaker.linkedin_url = Some(String::new());
        }));
        assert_eq!(c.talk.title, "Async Rust");
        assert_eq!(c.talk.description, "line one line two");
        assert_eq!(c.event.venue, None);
        assert_eq!(c.speaker.linkedin_url, None);
    }

    #[test]
    fn hashtags_are_normalised() {
        let fmt = Formatting {
            hashtags: vec!["rust".into(), "#Baku".into(), " open source ".into(), "#".into(), String::new()],
            ..Formatting::default()
        };
        assert_eq!(TemplateContext::build(&sample_job(), &fmt).hashtags, "#rust #Baku #opensource");
    }

    #[test]
    fn template_helpers() {
        let mut env = minijinja::Environment::new();
        register_helpers(&mut env);
        let render = |src: &str| env.render_str(src, ()).unwrap();
        assert_eq!(render("{{ 'abcdef' | truncate_chars(4) }}"), "abc…");
        assert_eq!(render("{{ 'abc' | truncate_chars(4) }}"), "abc");
        assert_eq!(render("{{ 'ab cdef' | truncate_chars(4) }}"), "ab…", "no dangling space");
        assert_eq!(render("{{ wrap('one two three four', 7) | length }}"), "3");
        assert_eq!(render("{{ wrap('one two three four', 7, 1) | length }}"), "1");
    }
}
