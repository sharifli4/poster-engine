//! `poster-engine demo`: scaffolds a self-contained, runnable setup (SQLite database,
//! sample photos, logo, config and a push-mode JSON payload).

use std::path::Path;

use anyhow::{bail, Context, Result};
use poster_adapters::source::DEFAULT_SCHEMA;

pub const EVENT_ID: &str = "rust-baku-2026-12";

const CONFIG: &str = r##"# Event Poster Engine configuration (demo).
# Every string supports ${ENV_VAR} and ${ENV_VAR:-default}. Relative paths are relative to this file.

[source]
kind = "sql"                      # sql | http | json_dir | none
url = "sqlite://events.db"        # postgres://… and mysql://… work too (see README)

[photos]
# Photos come from LinkedIn first: speaker consent → public profile og:image.
# The demo speakers' LinkedIn URLs are placeholders, so LinkedIn fetching is off here.
# Put real profile URLs in events.db (talks.speaker_linkedin_url) and set linkedin = true.
linkedin = false
require_linkedin_photo = false    # true = LinkedIn-only: no photo_url fallback, no initials
linkedin_min_interval_ms = 1500   # spacing between linkedin.com requests (rate limits)
direct = true                     # fall back to speaker.photo_url
allow_local_files = true          # demo photos are local files (never used for pushed payloads)
cache_dir = ".cache/photos"
cache_ttl_hours = 168

[formatting]
date_format = "%A, %B %-d, %Y"
time_format = "%H:%M"
hashtags = ["RustBaku", "Rust", "TechCommunity", "Meetup"]

[poster]
layout = "square"                 # square (1200×1200) | landscape (1200×627) | template = "my.svg.j2"
scale = 1.0
logo = "logo.svg"

[poster.theme]
background = "#0B1020"
background_alt = "#1C2457"
primary = "#6D5BFF"
accent = "#2DD4BF"
text = "#FFFFFF"
muted = "#B9C2E0"
footer = "#070B18"

[poster.labels]
speaker = "SPEAKER"
talk = "TALK"

[copy]
max_caption_chars = 3000
# caption_template = "caption.txt.j2"

# AI captions with Claude (optional). The template caption above is used whenever the AI
# call fails, is declined, or its caption fails validation.
# [copy.ai]
# api_key = "${ANTHROPIC_API_KEY}"
# model = "claude-opus-5-5"
# effort = "medium"              # low | medium | high | xhigh | max
# tone = "warm, professional and community-first"
# language = "English"
# instructions = "Mention that pizza is served."

[output]
dir = "out"
# public_base_url = "https://posters.example.com/artifacts"
# [output.webhook]
# url = "https://hooks.example.com/posters"
# secret = "${POSTER_WEBHOOK_SECRET}"

[pipeline]
concurrency = 4

[server]
bind = "127.0.0.1:8080"
# api_key = "${POSTER_API_KEY}"
"##;

const SEED: &str = r#"
INSERT INTO events (id, title, community, starts_at, venue, url) VALUES
 ('rust-baku-2026-12', 'Rust Baku Winter Meetup', 'Rust Baku Community', '2026-12-18T19:00:00+04:00',
  'ADA University, Baku', 'https://community.example.com/events/rust-baku-2026-12');
INSERT INTO talks (id, event_id, position, title, description, starts_at, speaker_name, speaker_job_title,
                   speaker_company, speaker_linkedin_url, speaker_photo_url) VALUES
 ('async-in-prod', 'rust-baku-2026-12', 1, 'Async Rust in Production: Lessons from 3 Years of Tokio',
  'Backpressure, cancellation safety and observability — what we learned running async Rust services at scale, and the patterns we would use again.',
  '2026-12-18T19:15:00+04:00', 'Leyla Mammadova', 'Staff Backend Engineer', 'PayFlow',
  'https://www.linkedin.com/in/example-leyla', 'photos/leyla.png'),
 ('zero-copy', 'rust-baku-2026-12', 2, 'Zero-Copy Parsing with Serde and Nom',
  'How to parse gigabytes of logs per second without allocating, and when it is not worth it.',
  '2026-12-18T20:00:00+04:00', 'Orkhan Aliyev', 'Principal Engineer', 'DataLake AZ',
  'https://www.linkedin.com/in/example-orkhan', 'photos/orkhan.png'),
 ('wasm-edge', 'rust-baku-2026-12', 3, 'Rust + WebAssembly at the Edge',
  'Shipping the same Rust code to browsers, edge workers and IoT devices.',
  '2026-12-18T20:45:00+04:00', 'Nigar Hasanli', 'Developer Advocate', NULL,
  NULL, NULL);
"#;

const LOGO: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" width="300" height="100" viewBox="0 0 300 100">
  <rect x="4" y="18" width="64" height="64" rx="16" fill="#2DD4BF"/>
  <text x="36" y="63" font-family="sans-serif" font-size="34" font-weight="700" text-anchor="middle" fill="#0B1020">R</text>
  <text x="84" y="64" font-family="sans-serif" font-size="34" font-weight="700" fill="#FFFFFF">Rust Baku</text>
</svg>
"##;

pub async fn scaffold(dir: &Path, force: bool) -> Result<()> {
    let config_path = dir.join("poster-engine.toml");
    if config_path.exists() && !force {
        bail!("{} already exists (use --force to overwrite)", config_path.display());
    }
    std::fs::create_dir_all(dir.join("photos"))?;
    std::fs::create_dir_all(dir.join("events"))?;
    std::fs::write(&config_path, CONFIG)?;
    std::fs::write(dir.join("logo.svg"), LOGO)?;
    portrait([236, 72, 153], [251, 191, 36]).save(dir.join("photos/leyla.png"))?;
    portrait([59, 130, 246], [45, 212, 191]).save(dir.join("photos/orkhan.png"))?;

    let db_path = dir.join("events.db");
    if db_path.exists() {
        std::fs::remove_file(&db_path)?;
    }
    sqlx::any::install_default_drivers();
    let url = format!("sqlite://{}?mode=rwc", db_path.display());
    let pool =
        sqlx::any::AnyPoolOptions::new().max_connections(1).connect(&url).await.context("creating demo database")?;
    sqlx::raw_sql(DEFAULT_SCHEMA).execute(&pool).await?;
    sqlx::raw_sql(SEED).execute(&pool).await?;
    pool.close().await;

    std::fs::write(
        dir.join("events/push-example.json"),
        serde_json::to_string_pretty(&serde_json::json!({
            "id": "cloud-day-2027",
            "title": "Cloud Native Day",
            "community": "Cloud Native Baku",
            "starts_at": "2027-01-22T10:00:00+04:00",
            "venue": "Port Baku Towers",
            "url": "https://community.example.com/events/cloud-day-2027",
            "talks": [{
                "id": "k8s-cost",
                "title": "Cutting Kubernetes Costs by 40%",
                "description": "Right-sizing, spot nodes and autoscaling that actually works.",
                "speaker": { "name": "Rashad Guliyev", "job_title": "Platform Lead", "company": "Kapital Cloud",
                             "linkedin_url": "https://www.linkedin.com/in/example-rashad" }
            }]
        }))?,
    )?;
    Ok(())
}

/// A simple stylised portrait (gradient backdrop, head and shoulders) for the demo.
fn portrait(a: [u8; 3], b: [u8; 3]) -> image::RgbImage {
    let (w, h) = (600u32, 750u32);
    image::RgbImage::from_fn(w, h, |x, y| {
        let t = y as f32 / h as f32;
        let mut px = [0u8; 3];
        for i in 0..3 {
            px[i] = (a[i] as f32 * (1.0 - t) + b[i] as f32 * t) as u8;
        }
        let (fx, fy) = (x as f32 - 300.0, y as f32);
        let head = (fx / 120.0).powi(2) + ((fy - 300.0) / 150.0).powi(2) <= 1.0;
        let body = (fx / 260.0).powi(2) + ((fy - 760.0) / 260.0).powi(2) <= 1.0;
        if head {
            image::Rgb([241, 214, 190])
        } else if body {
            image::Rgb([30, 41, 59])
        } else {
            image::Rgb(px)
        }
    })
}
