//! Social copy (caption + alt text): Jinja templates, optionally upgraded by an LLM
//! ([`ClaudeCopyWriter`]) with the template as a guaranteed fallback.

mod claude;

pub use claude::{AiCircuit, AiCopyConfig, AiFailureKind, ClaudeCopyWriter};

use std::path::PathBuf;

use async_trait::async_trait;
use minijinja::{context, Environment};
use poster_core::{CopyWriter, PosterJob, SocialCopy};
use serde::Deserialize;

use crate::context::{register_helpers, Formatting, TemplateContext};
use crate::BoxError;

const CAPTION: &str = include_str!("caption.txt.j2");
const ALT: &str = include_str!("alt.txt.j2");

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CopyConfig {
    /// Custom caption template (plain-text Jinja).
    pub caption_template: Option<PathBuf>,
    pub alt_template: Option<PathBuf>,
    /// Hard limit; LinkedIn allows 3000 characters per post.
    pub max_caption_chars: usize,
    /// Optional AI caption writer (falls back to the template on any problem).
    pub ai: Option<AiCopyConfig>,
}

impl Default for CopyConfig {
    fn default() -> Self {
        Self { caption_template: None, alt_template: None, max_caption_chars: 3000, ai: None }
    }
}

pub struct TemplateCopyWriter {
    env: Environment<'static>,
    formatting: Formatting,
    max_chars: usize,
}

impl TemplateCopyWriter {
    pub fn new(cfg: CopyConfig, formatting: Formatting) -> Result<Self, BoxError> {
        let load = |p: &Option<PathBuf>, default: &str| -> Result<String, BoxError> {
            match p {
                Some(path) => std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()).into()),
                None => Ok(default.to_owned()),
            }
        };
        let mut env = Environment::new();
        env.set_keep_trailing_newline(false);
        env.set_undefined_behavior(minijinja::UndefinedBehavior::Strict);
        register_helpers(&mut env);
        env.add_template_owned("caption", load(&cfg.caption_template, CAPTION)?)?;
        env.add_template_owned("alt", load(&cfg.alt_template, ALT)?)?;
        let writer = Self { env, formatting, max_chars: cfg.max_caption_chars.max(100) };
        writer.render(&crate::context::sample_job()).map_err(|e| format!("caption template self-test failed: {e}"))?;
        Ok(writer)
    }

    fn render(&self, job: &PosterJob) -> Result<SocialCopy, minijinja::Error> {
        let base = TemplateContext::build(job, &self.formatting);
        let ctx = context! { photo => job.photo.is_some(), ..minijinja::Value::from_serialize(&base) };
        let caption = tidy(&self.env.get_template("caption")?.render(&ctx)?);
        let alt_text = tidy(&self.env.get_template("alt")?.render(&ctx)?).replace('\n', " ");
        let caption = if caption.chars().count() > self.max_chars {
            let mut c: String = caption.chars().take(self.max_chars - 1).collect();
            c.push('…');
            c
        } else {
            caption
        };
        Ok(SocialCopy { caption, alt_text, generated_by: "template".into(), fallback: None })
    }
}

#[async_trait]
impl CopyWriter for TemplateCopyWriter {
    async fn write(&self, job: &PosterJob) -> Result<SocialCopy, BoxError> {
        Ok(self.render(job)?)
    }
}

/// Trim trailing spaces, collapse 3+ newlines to a blank line, trim ends.
fn tidy(s: &str) -> String {
    let mut out = String::new();
    let mut blank = 0;
    for line in s.lines().map(str::trim_end) {
        if line.is_empty() {
            blank += 1;
            if blank > 1 {
                continue;
            }
        } else {
            blank = 0;
        }
        out.push_str(line);
        out.push('\n');
    }
    out.trim().to_owned()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use poster_core::{Event, Speaker, Talk};

    use super::*;

    fn job() -> PosterJob {
        PosterJob {
            event: Arc::new(Event {
                id: "e".into(),
                title: "Rust Night".into(),
                community: "Rust Baku".into(),
                starts_at: chrono::DateTime::parse_from_rfc3339("2026-12-10T19:00:00+04:00").ok(),
                venue: Some("Tech Hub".into()),
                url: Some("https://example.com/rsvp".into()),
                talks: vec![],
            }),
            talk: Talk {
                id: "t".into(),
                title: "Async <Rust>".into(),
                description: "How   futures\n work.".into(),
                starts_at: None,
                speaker: Speaker {
                    name: "Ada Lovelace".into(),
                    job_title: "Engineer".into(),
                    company: Some("Acme".into()),
                    linkedin_url: Some("https://linkedin.com/in/ada".into()),
                    photo_url: None,
                    photo_data: None,
                },
            },
            photo: None,
        }
    }

    #[tokio::test]
    async fn default_caption_contains_everything() {
        let fmt = Formatting {
            hashtags: vec!["rust".into(), "#Meetup".into(), "tech community".into()],
            ..Default::default()
        };
        let w = TemplateCopyWriter::new(CopyConfig::default(), fmt).unwrap();
        let copy = w.write(&job()).await.unwrap();
        let c = &copy.caption;
        assert!(c.starts_with("🎤 Meet our speaker: Ada Lovelace — Engineer @ Acme"), "{c}");
        assert!(c.contains("“Async <Rust>”"), "no HTML escaping in plain text: {c}");
        assert!(c.contains("How futures work."));
        assert!(c.contains("📅 Thursday, December 10, 2026 · 19:00"));
        assert!(c.contains("🎟️ Register: https://example.com/rsvp"));
        assert!(c.ends_with("#rust #Meetup #techcommunity"));
        assert!(!c.contains("\n\n\n"));
        assert!(copy
            .alt_text
            .starts_with("Event poster for Rust Night by Rust Baku. Initials of speaker Ada Lovelace"));
    }

    #[test]
    fn broken_caption_template_fails_at_startup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.j2");
        std::fs::write(&path, "{{ speaker.missing.field }}").unwrap();
        let cfg = CopyConfig { caption_template: Some(path), ..Default::default() };
        assert!(TemplateCopyWriter::new(cfg, Formatting::default()).is_err());
    }

    #[tokio::test]
    async fn caption_is_capped() {
        let cfg = CopyConfig { max_caption_chars: 120, ..Default::default() };
        let copy = TemplateCopyWriter::new(cfg, Formatting::default()).unwrap().write(&job()).await.unwrap();
        assert_eq!(copy.caption.chars().count(), 120);
        assert!(copy.caption.ends_with('…'));
    }
}
