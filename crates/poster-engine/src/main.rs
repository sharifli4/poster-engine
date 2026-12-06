//! `poster-engine` — CLI and HTTP service.

mod ai_settings;
mod api_error;
mod config;
mod consent;
mod demo;
mod runs;
mod server;
mod wiring;
mod wizard;

use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use poster_adapters::source::{EventMapping, DEFAULT_SCHEMA};
use poster_core::{RunOptions, RunReport, RunStatus};

use crate::config::AppConfig;
use crate::wiring::Components;

#[derive(Parser)]
#[command(
    name = "poster-engine",
    version,
    about = "Generate ready-to-post LinkedIn speaker posters for community events"
)]
struct Cli {
    /// Path to the TOML configuration file.
    #[arg(short, long, global = true, env = "POSTER_CONFIG", default_value = "poster-engine.toml")]
    config: PathBuf,
    /// Log format.
    #[arg(long, global = true, env = "LOG_FORMAT", default_value = "pretty", value_parser = ["pretty", "json"])]
    log_format: String,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Pull an event from the configured source and generate its posters.
    Run {
        #[arg(short, long)]
        event: String,
        /// Restrict to specific talk ids (repeatable).
        #[arg(short, long = "talk")]
        talks: Vec<String>,
        /// Use an image file as a talk's speaker photo instead of LinkedIn (repeatable):
        /// --photo async-in-prod=photos/leyla.jpg
        #[arg(long = "photo", value_name = "TALK_ID=FILE")]
        photos: Vec<String>,
        /// Print the full JSON report instead of a summary.
        #[arg(long)]
        json: bool,
        /// Per-run AI caption parameters as JSON, e.g. '{"language":"Azerbaijani","effort":"low"}'.
        #[arg(long)]
        ai: Option<String>,
    },
    /// Generate posters for an event JSON file (canonical format, or raw with --mapping).
    Render {
        #[arg(short, long)]
        input: PathBuf,
        /// TOML file containing an EventMapping, for raw platform payloads.
        #[arg(long)]
        mapping: Option<PathBuf>,
        /// Use an image file as a talk's speaker photo instead of LinkedIn (repeatable).
        #[arg(long = "photo", value_name = "TALK_ID=FILE")]
        photos: Vec<String>,
        #[arg(long)]
        json: bool,
        /// Per-run AI caption parameters as JSON.
        #[arg(long)]
        ai: Option<String>,
    },
    /// Interactive wizard: answer a few questions, get posters. No database or JSON needed.
    New {
        /// Print the full JSON report instead of a summary.
        #[arg(long)]
        json: bool,
        /// Per-run AI caption parameters as JSON.
        #[arg(long)]
        ai: Option<String>,
    },
    /// Run the HTTP API.
    Serve {
        /// Overrides server.bind.
        #[arg(long, env = "POSTER_BIND")]
        bind: Option<String>,
    },
    /// Print signed "Sign in with LinkedIn" photo-consent links for an event's speakers.
    LinkedinLinks {
        #[arg(short, long)]
        event: String,
        #[arg(long)]
        json: bool,
    },
    /// Validate the configuration (templates, fonts, logo) without generating anything.
    Check,
    /// Scaffold a runnable demo (SQLite DB, photos, logo, config).
    Demo {
        #[arg(long, default_value = "demo")]
        dir: PathBuf,
        #[arg(long)]
        force: bool,
    },
    /// Print the reference SQL schema used by the default SQL queries.
    Schema,
}

fn init_tracing(format: &str) {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info,sqlx=warn,tower_http=info,fontdb=error"));
    let builder = tracing_subscriber::fmt().with_env_filter(filter).with_writer(std::io::stderr);
    if format == "json" {
        builder.json().init();
    } else {
        builder.init();
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    init_tracing(&cli.log_format);
    match execute(cli).await {
        Ok(code) => code,
        Err(err) => {
            eprintln!("error: {err:#}");
            ExitCode::FAILURE
        }
    }
}

async fn execute(cli: Cli) -> Result<ExitCode> {
    match cli.command {
        Command::Demo { dir, force } => {
            demo::scaffold(&dir, force).await?;
            println!(
                "Demo ready in {}.\nNext:\n  poster-engine -c {}/poster-engine.toml run --event {}",
                dir.display(),
                dir.display(),
                demo::EVENT_ID
            );
            Ok(ExitCode::SUCCESS)
        }
        Command::Schema => {
            println!("{}", DEFAULT_SCHEMA.trim());
            Ok(ExitCode::SUCCESS)
        }
        Command::Check => {
            let cfg = AppConfig::load(&cli.config)?;
            Components::build(&cfg, None)?;
            println!("configuration OK ({})", cli.config.display());
            Ok(ExitCode::SUCCESS)
        }
        Command::Run { event, talks, photos, json, ai } => {
            let cfg = AppConfig::load(&cli.config)?;
            let components = Components::build(&cfg, cfg.output.public_base_url.clone())?;
            let opts = RunOptions {
                talk_ids: (!talks.is_empty()).then_some(talks),
                photos: read_photos(&photos)?,
                ..Default::default()
            };
            let pipeline = components.pipeline_for(true, parse_ai(ai)?.as_ref())?;
            let report = pipeline.run_for_event_id(&event, &opts).await?;
            Ok(print_report(&report, json, &cfg))
        }
        Command::New { json, ai } => {
            let ai = parse_ai(ai)?;
            let cfg = load_config_or_defaults(&cli.config)?;
            let components = Components::build(&cfg, cfg.output.public_base_url.clone())?;
            let pipeline = components.pipeline_for(true, ai.as_ref())?;

            let mut prompter = wizard::Prompter::new(std::io::stdin().lock(), std::io::stderr());
            let answers = wizard::collect(&mut prompter)?;
            let save = prompter.text("Save the event as JSON to re-run later (file path)", false)?;
            if let Some(path) = save {
                std::fs::write(&path, serde_json::to_vec_pretty(&answers.event)?)
                    .with_context(|| format!("writing {path}"))?;
                let mut cmd = String::from("poster-engine");
                if cli.config.exists() {
                    cmd += &format!(" -c {}", wizard::shell_quote(&cli.config.display().to_string()));
                }
                cmd += &format!(" render --input {}", wizard::shell_quote(&path));
                for (talk, file) in &answers.photo_files {
                    cmd += &format!(" --photo {}", wizard::shell_quote(&format!("{talk}={}", file.display())));
                }
                prompter.say(&format!("saved {path}; re-run with:\n  {cmd}"))?;
            }
            prompter.say("\nGenerating posters…")?;

            let opts = RunOptions { photos: answers.photos, ..Default::default() };
            let report = pipeline.run_for_event(answers.event, &opts).await?;
            Ok(print_report(&report, json, &cfg))
        }
        Command::Render { input, mapping, photos, json, ai } => {
            let cfg = load_config_or_defaults(&cli.config)?;
            let mapping: EventMapping = match mapping {
                Some(p) => {
                    toml::from_str(&std::fs::read_to_string(&p).with_context(|| format!("reading {}", p.display()))?)?
                }
                None => EventMapping::default(),
            };
            let payload: serde_json::Value = serde_json::from_slice(
                &std::fs::read(&input).with_context(|| format!("reading {}", input.display()))?,
            )?;
            let event = mapping.map(&payload)?;
            let components = Components::build(&cfg, cfg.output.public_base_url.clone())?;
            let pipeline = components.pipeline_for(true, parse_ai(ai)?.as_ref())?;
            let opts = RunOptions { photos: read_photos(&photos)?, ..Default::default() };
            let report = pipeline.run_for_event(event, &opts).await?;
            Ok(print_report(&report, json, &cfg))
        }
        Command::LinkedinLinks { event, json } => {
            let cfg = AppConfig::load(&cli.config)?;
            let links = Components::build(&cfg, None)?.linkedin_links(&event).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&links)?);
            } else {
                for l in &links {
                    let status = if l.has_consented_photo { "✔ photo granted" } else { "… pending" };
                    match &l.connect_url {
                        Some(url) => println!("{:<28} {status:<16} {url}", l.speaker_name),
                        None => println!("{:<28} {:<16} (no valid LinkedIn URL)", l.speaker_name, "-"),
                    }
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Serve { bind } => {
            let mut cfg = AppConfig::load(&cli.config)?;
            if let Some(bind) = bind {
                cfg.server.bind = bind;
            }
            let public = cfg
                .output
                .public_base_url
                .clone()
                .or_else(|| cfg.server.serve_artifacts.then(|| "/artifacts".to_owned()));
            let components = Components::build(&cfg, public)?;
            server::serve(cfg, components).await?;
            Ok(ExitCode::SUCCESS)
        }
    }
}

/// `new` and `render` work out of the box: without a config file it uses the built-in defaults
/// (posters in `./out`). An explicitly named config that doesn't exist is still an error.
fn load_config_or_defaults(path: &std::path::Path) -> Result<AppConfig> {
    if path.exists() || path != std::path::Path::new("poster-engine.toml") {
        return AppConfig::load(path);
    }
    eprintln!("note: no {} here; using built-in defaults (posters go to ./out)", path.display());
    AppConfig::parse("[source]\nkind = \"none\"\n", std::path::Path::new("."))
}

fn parse_ai(raw: Option<String>) -> Result<Option<ai_settings::AiRequest>> {
    raw.map(|r| serde_json::from_str(&r).context("--ai must be a JSON object of AI parameters")).transpose()
}

/// Exit codes: 0 all posters generated, 2 partial, 1 nothing generated.
fn print_report(report: &RunReport, json: bool, cfg: &AppConfig) -> ExitCode {
    if json {
        println!("{}", serde_json::to_string_pretty(report).expect("report serialises"));
    } else {
        println!(
            "{} — {:?}: {} poster(s), {} failure(s)",
            report.event_title,
            report.status,
            report.posters.len(),
            report.failures.len()
        );
        for p in &report.posters {
            let photo = p.photo_source.as_deref().unwrap_or("initials placeholder");
            if let Some(f) = &p.caption_fallback {
                println!("  ⚠ {}: template caption ({}: {})", p.speaker_name, f.code, f.message);
            }
            println!(
                "  ✔ {:<28} {}  (photo: {photo})",
                p.speaker_name,
                p.locations.get("png").map(String::as_str).unwrap_or("-")
            );
        }
        for f in &report.failures {
            println!("  ✘ {} failed at {}: {}", f.talk_id, f.stage, f.message);
        }
        for w in &report.warnings {
            println!("  ⚠ {}: {}", w.code, w.message);
        }
        if cfg.output.local {
            println!(
                "manifest: {}",
                cfg.output.dir.join(poster_core::text::slugify(&report.event_id)).join("manifest.json").display()
            );
        }
    }
    match report.status {
        RunStatus::Succeeded => ExitCode::SUCCESS,
        RunStatus::Partial => ExitCode::from(2),
        RunStatus::Failed => ExitCode::FAILURE,
    }
}

/// Reads `--photo TALK_ID=FILE` arguments into base64 photo data keyed by talk id.
fn read_photos(args: &[String]) -> anyhow::Result<std::collections::BTreeMap<String, String>> {
    use base64::Engine as _;
    args.iter()
        .map(|arg| {
            let (talk_id, path) =
                arg.split_once('=').with_context(|| format!("--photo '{arg}' must look like TALK_ID=FILE"))?;
            let bytes = std::fs::read(path).with_context(|| format!("reading photo {path}"))?;
            Ok((talk_id.to_owned(), base64::engine::general_purpose::STANDARD.encode(bytes)))
        })
        .collect()
}
