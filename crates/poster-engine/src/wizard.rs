//! `poster-engine new`: an interactive wizard that builds an event from prompts, so posters
//! can be made without a database, an API or a hand-written JSON file.
//!
//! Prompts go to stderr, so `--json` output on stdout stays machine-readable. Input is any
//! [`BufRead`], which keeps the wizard testable.

use std::collections::BTreeMap;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

use anyhow::{bail, Result};
use base64::Engine as _;
use poster_adapters::source::mapping::parse_datetime;
use poster_core::text::slugify;
use poster_core::{Event, Speaker, Talk};

/// What the wizard collected.
pub struct Answers {
    pub event: Event,
    /// Uploaded photos as base64, keyed by talk id (for `RunOptions::photos`).
    pub photos: BTreeMap<String, String>,
    /// The photo files those came from, for printing a re-run command.
    pub photo_files: BTreeMap<String, PathBuf>,
}

pub struct Prompter<R, W> {
    input: R,
    out: W,
}

impl<R: BufRead, W: Write> Prompter<R, W> {
    pub fn new(input: R, out: W) -> Self {
        Self { input, out }
    }

    pub fn say(&mut self, text: &str) -> Result<()> {
        writeln!(self.out, "{text}")?;
        Ok(())
    }

    fn read_line(&mut self, label: &str) -> Result<String> {
        write!(self.out, "? {label}: ")?;
        self.out.flush()?;
        let mut line = String::new();
        if self.input.read_line(&mut line)? == 0 {
            bail!("input ended before the wizard finished");
        }
        Ok(line.trim().to_owned())
    }

    /// Asks until `parse` accepts the answer. An empty answer becomes `default` (if any)
    /// or `None` when the field is optional.
    pub fn ask<T>(
        &mut self,
        label: &str,
        required: bool,
        default: Option<&str>,
        mut parse: impl FnMut(&str) -> Result<T, String>,
    ) -> Result<Option<T>> {
        let shown = match (default, required) {
            (Some(d), _) => format!("{label} [{d}]"),
            (None, false) => format!("{label} (optional)"),
            (None, true) => label.to_owned(),
        };
        loop {
            let mut answer = self.read_line(&shown)?;
            if answer.is_empty() {
                match default {
                    Some(d) => answer = d.to_owned(),
                    None if required => {
                        self.say("  this field is required")?;
                        continue;
                    }
                    None => return Ok(None),
                }
            }
            match parse(&answer) {
                Ok(v) => return Ok(Some(v)),
                Err(e) => self.say(&format!("  {e}"))?,
            }
        }
    }

    pub fn text(&mut self, label: &str, required: bool) -> Result<Option<String>> {
        self.ask(label, required, None, |s| Ok(s.to_owned()))
    }

    pub fn required(&mut self, label: &str) -> Result<String> {
        Ok(self.text(label, true)?.expect("required answers are always present"))
    }

    pub fn confirm(&mut self, label: &str, default: bool) -> Result<bool> {
        let hint = if default { "Y/n" } else { "y/N" };
        loop {
            match self.read_line(&format!("{label} ({hint})"))?.to_lowercase().as_str() {
                "" => return Ok(default),
                "y" | "yes" => return Ok(true),
                "n" | "no" => return Ok(false),
                _ => self.say("  please answer y or n")?,
            }
        }
    }
}

/// Runs the prompts and returns a validated event plus any uploaded photos.
pub fn collect<R: BufRead, W: Write>(p: &mut Prompter<R, W>) -> Result<Answers> {
    p.say("Let's make speaker posters. Press Enter to skip optional fields.\n")?;
    let title = p.required("Event title")?;
    let community = p.required("Community / organiser")?;
    let starts_at = p.ask("Date & time (e.g. 2026-12-18 19:00 or 2026-12-18T19:00:00+04:00)", false, None, |s| {
        parse_datetime(s).ok_or_else(|| "not a date I understand; try YYYY-MM-DD HH:MM".to_owned())
    })?;
    let venue = p.text("Venue", false)?;
    let url = p.ask("Registration URL", false, None, |s| {
        if s.starts_with("https://") || s.starts_with("http://") {
            Ok(s.to_owned())
        } else {
            Err("must start with http:// or https://".to_owned())
        }
    })?;

    let date_part = starts_at.map(|d| d.format("%Y-%m-%d").to_string()).unwrap_or_default();
    let default_id = slugify(&format!("{title} {date_part}"));
    let id = p.ask("Event id", true, Some(&default_id), |s| {
        let id = slugify(s);
        if id.is_empty() {
            Err("the id needs at least one letter or digit".to_owned())
        } else {
            Ok(id)
        }
    })?;
    let id = id.expect("required answers are always present");

    let mut talks: Vec<Talk> = Vec::new();
    let mut photos = BTreeMap::new();
    let mut photo_files = BTreeMap::new();
    loop {
        p.say(&format!("\nTalk #{}", talks.len() + 1))?;
        let talk_title = p.required("Talk title")?;
        let description = p.text("Short description", false)?.unwrap_or_default();
        let name = p.required("Speaker name")?;
        let job_title = p.text("Speaker job title", false)?.unwrap_or_default();
        let company = p.text("Speaker company", false)?;
        let linkedin_url = p.ask("Speaker LinkedIn URL", false, None, |s| {
            if s.contains("linkedin.com/") {
                Ok(s.to_owned())
            } else {
                Err("expected a linkedin.com/in/… URL".to_owned())
            }
        })?;
        let photo =
            p.ask("Speaker photo file (PNG/JPEG/WebP/GIF; empty = LinkedIn or initials)", false, None, |s| {
                load_photo(s)
            })?;

        let talk_id = unique_id(&slugify(&talk_title), &talks);
        if let Some((path, data)) = photo {
            photos.insert(talk_id.clone(), data);
            photo_files.insert(talk_id.clone(), path);
        }
        talks.push(Talk {
            id: talk_id,
            title: talk_title,
            description,
            starts_at: None,
            speaker: Speaker { name, job_title, company, linkedin_url, photo_url: None, photo_data: None },
        });
        if !p.confirm("Add another talk?", false)? {
            break;
        }
    }

    let event = Event { id, title, community, starts_at, venue, url, talks };
    if let Err(problems) = event.validate() {
        bail!("the event is not valid: {}", poster_core::join_problems(&problems));
    }
    Ok(Answers { event, photos, photo_files })
}

/// Offers to save the event as JSON and returns the file written, if any. A folder gets
/// `<event id>.json` inside it. A failed write asks again, so the answers are never lost.
pub fn save_event<R: BufRead, W: Write>(p: &mut Prompter<R, W>, event: &Event) -> Result<Option<PathBuf>> {
    let json = serde_json::to_vec_pretty(event)?;
    p.ask("Save the event as JSON to re-run later (file or folder)", false, None, |s| {
        let mut path = expand_home(s);
        if path.is_dir() {
            path.push(format!("{}.json", event.id));
            // The user didn't type this name, so don't overwrite it silently.
            if path.exists() {
                return Err(format!("{} already exists; enter a full file path to overwrite it", path.display()));
            }
        }
        std::fs::write(&path, &json).map_err(|e| format!("can't write {}: {e}", path.display()))?;
        Ok(path)
    })
}

/// Reads and checks a photo file. Returns its path and base64 contents.
fn load_photo(raw: &str) -> Result<(PathBuf, String), String> {
    let path = expand_home(raw);
    let bytes = std::fs::read(&path).map_err(|e| format!("can't read {}: {e}", path.display()))?;
    let data = base64::engine::general_purpose::STANDARD.encode(bytes);
    let probe = Speaker {
        name: String::new(),
        job_title: String::new(),
        company: None,
        linkedin_url: None,
        photo_url: None,
        photo_data: Some(data),
    };
    probe.decode_photo_data()?;
    Ok((path, probe.photo_data.unwrap_or_default()))
}

fn expand_home(raw: &str) -> PathBuf {
    let raw = raw.trim_matches(|c| c == '"' || c == '\'');
    match (raw.strip_prefix("~/"), std::env::var_os("HOME")) {
        (Some(rest), Some(home)) => Path::new(&home).join(rest),
        _ => PathBuf::from(raw),
    }
}

fn unique_id(base: &str, talks: &[Talk]) -> String {
    let base = if base.is_empty() { "talk" } else { base };
    let taken = |id: &str| talks.iter().any(|t| t.id == id);
    if !taken(base) {
        return base.to_owned();
    }
    (2..).map(|n| format!("{base}-{n}")).find(|id| !taken(id)).expect("unbounded range")
}

/// Shell-quotes a value for the printed re-run command.
pub fn shell_quote(s: &str) -> String {
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "-_./=:".contains(c)) {
        s.to_owned()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    const PNG_1X1: &str =
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNkYAAAAAYAAjCB0C8AAAAASUVORK5CYII=";

    fn run(input: &str) -> (Result<Answers>, String) {
        let mut out = Vec::new();
        let result = collect(&mut Prompter::new(Cursor::new(input.to_owned()), &mut out));
        (result, String::from_utf8(out).unwrap())
    }

    #[test]
    fn builds_event_with_photo_and_reprompts_bad_answers() {
        let dir = tempfile::tempdir().unwrap();
        let photo = dir.path().join("leyla.png");
        std::fs::write(&photo, base64::engine::general_purpose::STANDARD.decode(PNG_1X1).unwrap()).unwrap();
        let junk = dir.path().join("junk.txt");
        std::fs::write(&junk, "not an image").unwrap();

        let input = [
            "",                         // title: required → re-asked
            "Rust Baku Winter Meetup",  // title
            "Rust Baku",                // community
            "next friday",              // date: invalid → re-asked
            "2026-12-18 19:00",         // date
            "ADA University",           // venue
            "",                         // url: skipped
            "",                         // id: default
            "Async Rust in Production", // talk title
            "",                         // description
            "Leyla Mammadova",          // speaker
            "Staff Engineer",           // job title
            "PayFlow",                  // company
            "",                         // linkedin
            junk.to_str().unwrap(),     // photo: not an image → re-asked
            photo.to_str().unwrap(),    // photo
            "y",                        // another talk
            "Async Rust in Production", // same title → unique id
            "",
            "Orkhan Aliyev",
            "",
            "",
            "",
            "", // no photo
            "n",
        ]
        .join("\n")
            + "\n";
        let (answers, out) = run(&input);
        let a = answers.unwrap();
        assert!(out.contains("this field is required"));
        assert!(out.contains("not a date I understand"));
        assert!(out.contains("must be a PNG, JPEG, WebP or GIF image"));
        assert_eq!(a.event.id, "rust-baku-winter-meetup-2026-12-18");
        assert_eq!(a.event.venue.as_deref(), Some("ADA University"));
        assert_eq!(a.event.url, None);
        let ids: Vec<_> = a.event.talks.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, ["async-rust-in-production", "async-rust-in-production-2"]);
        assert_eq!(a.event.talks[0].speaker.company.as_deref(), Some("PayFlow"));
        assert_eq!(a.photos.keys().collect::<Vec<_>>(), ["async-rust-in-production"]);
        assert_eq!(a.photos["async-rust-in-production"], PNG_1X1);
        assert_eq!(a.photo_files["async-rust-in-production"], photo);
    }

    #[test]
    fn eof_is_an_error_not_a_hang() {
        let (answers, _) = run("Only a title\n");
        let Err(err) = answers else { panic!("expected an error") };
        assert!(err.to_string().contains("input ended"));
    }

    #[test]
    fn saving_accepts_a_folder_and_reprompts_on_failure() {
        let dir = tempfile::tempdir().unwrap();
        let (answers, _) = run("Meetup\nRust Baku\n\n\n\n\nTalk\n\nLeyla\n\n\n\n\nn\n");
        let event = answers.unwrap().event;
        let save = |input: String| {
            let mut out = Vec::new();
            let path = save_event(&mut Prompter::new(Cursor::new(input), &mut out), &event).unwrap();
            (path, String::from_utf8(out).unwrap())
        };
        let folder = dir.path().display();
        let expected = dir.path().join("meetup.json");

        let (path, out) = save(format!("{folder}/missing/event.json\n{folder}\n"));
        assert!(out.contains("can't write"));
        assert_eq!(path.as_ref(), Some(&expected));
        let saved: Event = serde_json::from_slice(&std::fs::read(&expected).unwrap()).unwrap();
        assert_eq!(saved.id, event.id);

        let (path, out) = save(format!("{folder}\n\n"));
        assert!(out.contains("already exists"));
        assert_eq!(path, None);
    }

    #[test]
    fn quoting() {
        assert_eq!(shell_quote("out/a-b.json"), "out/a-b.json");
        assert_eq!(shell_quote("my photo's.png"), r"'my photo'\''s.png'");
    }
}
