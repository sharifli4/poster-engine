//! Application configuration (TOML). String values support `${VAR}` and `${VAR:-default}`
//! environment expansion so secrets never live in the file. Relative paths are resolved
//! against the directory containing the config file.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use poster_adapters::context::Formatting;
use poster_adapters::copy::CopyConfig;
use poster_adapters::http::HttpConfig;
use poster_adapters::photo::ResolverConfig;
use poster_adapters::render::RenderConfig;
use poster_adapters::sink::{BucketSinkConfig, WebhookSinkConfig};
use poster_adapters::source::{EventMapping, HttpSourceConfig, SqlSourceConfig};
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppConfig {
    pub source: SourceConfig,
    #[serde(default)]
    pub photos: PhotosConfig,
    #[serde(default)]
    pub formatting: Formatting,
    #[serde(default)]
    pub poster: RenderConfig,
    #[serde(default)]
    pub copy: CopyConfig,
    #[serde(default)]
    pub output: OutputConfig,
    #[serde(default)]
    pub pipeline: PipelineConfig,
    #[serde(default)]
    pub server: ServerConfig,
    /// Enables "Sign in with LinkedIn" photo consent links (see README).
    #[serde(default)]
    pub linkedin_consent: Option<crate::consent::LinkedInConsentConfig>,
    /// HTTP settings for trusted, operator-configured endpoints (event API, webhooks).
    #[serde(default = "trusted_http")]
    pub http: HttpConfig,
    #[serde(skip)]
    pub base_dir: PathBuf,
}

fn trusted_http() -> HttpConfig {
    HttpConfig { block_private_networks: false, ..HttpConfig::default() }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SourceConfig {
    /// Postgres / MySQL / SQLite.
    Sql(SqlSourceConfig),
    /// Any JSON REST API.
    Http(HttpSourceConfig),
    /// `<dir>/<event_id>.json`.
    JsonDir {
        dir: PathBuf,
        #[serde(default)]
        mapping: EventMapping,
    },
    /// Push-only deployments (webhook / `render` command).
    None,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PhotosConfig {
    /// Fetch the profile photo from the speaker's public LinkedIn profile (`og:image`).
    pub linkedin: bool,
    /// LinkedIn-only mode: never use `photo_url` and fail a talk (stage `photo`) when no
    /// LinkedIn photo can be obtained, instead of rendering initials.
    pub require_linkedin_photo: bool,
    /// Minimum spacing between requests to linkedin.com, to stay under rate limits.
    pub linkedin_min_interval_ms: u64,
    /// Fall back to `speaker.photo_url` when LinkedIn yields no photo.
    pub direct: bool,
    /// Allow `photo_url` to be a local path (relative to the config dir). Only honoured for
    /// pull mode and the CLI — never for payloads pushed to the HTTP API.
    pub allow_local_files: bool,
    pub cache_dir: Option<PathBuf>,
    pub cache_ttl_hours: u64,
    /// Durable store of photos speakers granted via LinkedIn sign-in.
    pub consent_store_dir: Option<PathBuf>,
    /// Optional licensed profile-enrichment API.
    pub resolver: Option<ResolverConfig>,
    pub http: HttpConfig,
}

impl Default for PhotosConfig {
    fn default() -> Self {
        Self {
            linkedin: true,
            require_linkedin_photo: false,
            linkedin_min_interval_ms: 1500,
            direct: true,
            allow_local_files: false,
            cache_dir: Some(".cache/photos".into()),
            cache_ttl_hours: 24 * 7,
            consent_store_dir: Some("data/linkedin-photos".into()),
            resolver: None,
            http: HttpConfig {
                // Browser-like UA: LinkedIn serves the public profile (with og:image) to browsers.
                user_agent:
                    "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0 Safari/537.36"
                        .into(),
                ..HttpConfig::default()
            },
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OutputConfig {
    /// Write posters to `dir` on local disk (default true). Turn off for stateless
    /// replicas that store everything in `bucket`.
    pub local: bool,
    pub dir: PathBuf,
    /// Public URL under which `dir` is reachable (the server exposes it at `/artifacts`).
    pub public_base_url: Option<String>,
    /// Object storage: S3 / S3-compatible (R2, MinIO, Spaces…), GCS or Azure Blob.
    pub bucket: Option<BucketSinkConfig>,
    pub webhook: Option<WebhookSinkConfig>,
}

impl Default for OutputConfig {
    fn default() -> Self {
        Self { local: true, dir: "out".into(), public_base_url: None, bucket: None, webhook: None }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PipelineConfig {
    pub concurrency: usize,
}

impl Default for PipelineConfig {
    fn default() -> Self {
        Self { concurrency: 4 }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ServerConfig {
    pub bind: String,
    /// Required on `/v1/*` as `Authorization: Bearer <key>` or `X-Api-Key`. Strongly
    /// recommended outside local development. The `POSTER_API_KEY` env var overrides it.
    pub api_key: Option<String>,
    /// Mapping for raw platform payloads sent to `POST /v1/ingest`.
    pub ingest_mapping: EventMapping,
    pub request_timeout_secs: u64,
    pub max_concurrent_runs: usize,
    /// Runs allowed to wait for a free slot; beyond that, requests get 503 `server_busy`.
    pub max_queued_runs: usize,
    /// How long finished runs stay readable at `GET /v1/runs/{id}`.
    pub run_retention_secs: u64,
    pub max_body_bytes: usize,
    pub serve_artifacts: bool,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            bind: "0.0.0.0:8080".into(),
            api_key: None,
            ingest_mapping: EventMapping::default(),
            request_timeout_secs: 180,
            max_concurrent_runs: 8,
            max_queued_runs: 100,
            run_retention_secs: 3600,
            max_body_bytes: 2 * 1024 * 1024,
            serve_artifacts: true,
        }
    }
}

impl AppConfig {
    pub fn load(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path).with_context(|| format!("reading config {}", path.display()))?;
        let base = path.parent().map(Path::to_path_buf).unwrap_or_default();
        Self::parse(&raw, &base).with_context(|| format!("invalid config {}", path.display()))
    }

    pub fn parse(raw: &str, base_dir: &Path) -> Result<Self> {
        let mut value: toml::Value = toml::from_str(raw)?;
        expand_env(&mut value)?;
        let mut cfg: AppConfig = value.try_into()?;
        cfg.base_dir = if base_dir.as_os_str().is_empty() { PathBuf::from(".") } else { base_dir.to_path_buf() };
        cfg.resolve_paths();
        if let Some(key) = std::env::var("POSTER_API_KEY").ok().filter(|k| !k.is_empty()) {
            cfg.server.api_key = Some(key);
        }
        cfg.validate()?;
        Ok(cfg)
    }

    fn resolve_paths(&mut self) {
        let base = self.base_dir.clone();
        let fix = |p: &mut PathBuf| {
            if p.is_relative() {
                *p = base.join(&*p);
            }
        };
        match &mut self.source {
            SourceConfig::JsonDir { dir, .. } => fix(dir),
            SourceConfig::Sql(sql) => {
                if let Some(rest) = sql.url.strip_prefix("sqlite://") {
                    let (path, query) = rest.split_once('?').map_or((rest, None), |(p, q)| (p, Some(q)));
                    if !path.starts_with('/') && !path.starts_with(":memory:") {
                        let joined = base.join(path).display().to_string();
                        sql.url = match query {
                            Some(q) => format!("sqlite://{joined}?{q}"),
                            None => format!("sqlite://{joined}"),
                        };
                    }
                }
            }
            _ => {}
        }
        if let Some(p) = &mut self.photos.cache_dir {
            fix(p);
        }
        if let Some(p) = &mut self.photos.consent_store_dir {
            fix(p);
        }
        if let Some(p) = &mut self.poster.template {
            fix(p);
        }
        if let Some(p) = &mut self.poster.logo {
            fix(p);
        }
        self.poster.font_dirs.iter_mut().for_each(fix);
        if let Some(p) = &mut self.copy.caption_template {
            fix(p);
        }
        if let Some(p) = &mut self.copy.alt_template {
            fix(p);
        }
        fix(&mut self.output.dir);
    }

    fn validate(&self) -> Result<()> {
        if !self.output.local && self.output.bucket.is_none() && self.output.webhook.is_none() {
            bail!("output.local = false needs [output.bucket] or [output.webhook], or posters would go nowhere");
        }
        if self.pipeline.concurrency == 0 || self.pipeline.concurrency > 64 {
            bail!("pipeline.concurrency must be between 1 and 64");
        }
        if self.photos.require_linkedin_photo
            && !self.photos.linkedin
            && self.photos.resolver.is_none()
            && self.linkedin_consent.is_none()
        {
            bail!("photos.require_linkedin_photo needs photos.linkedin, photos.resolver or [linkedin_consent]");
        }
        if self.server.api_key.as_deref().is_some_and(|k| k.len() < 16) {
            bail!("server.api_key must be at least 16 characters");
        }
        Ok(())
    }
}

fn expand_env(value: &mut toml::Value) -> Result<()> {
    match value {
        toml::Value::String(s) => *s = expand_str(s)?,
        toml::Value::Array(items) => items.iter_mut().try_for_each(expand_env)?,
        toml::Value::Table(t) => t.iter_mut().try_for_each(|(_, v)| expand_env(v))?,
        _ => {}
    }
    Ok(())
}

fn expand_str(s: &str) -> Result<String> {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let end = after.find('}').with_context(|| format!("unterminated '${{' in '{s}'"))?;
        let expr = &after[..end];
        let (name, default) = match expr.split_once(":-") {
            Some((n, d)) => (n, Some(d)),
            None => (expr, None),
        };
        match (std::env::var(name).ok().filter(|v| !v.is_empty()), default) {
            (Some(v), _) => out.push_str(&v),
            (None, Some(d)) => out.push_str(d),
            (None, None) => bail!("environment variable '{name}' is not set"),
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_minimal_and_resolves_paths() {
        let cfg = AppConfig::parse(
            "[source]\nkind = \"sql\"\nurl = \"sqlite://events.db?mode=ro\"\n",
            Path::new("/srv/posters"),
        )
        .unwrap();
        let SourceConfig::Sql(sql) = &cfg.source else { panic!() };
        assert_eq!(sql.url, "sqlite:///srv/posters/events.db?mode=ro");
        assert_eq!(cfg.output.dir, PathBuf::from("/srv/posters/out"));
        assert!(cfg.photos.linkedin);
    }

    #[test]
    fn expands_env_and_rejects_unknown_keys() {
        std::env::set_var("POSTER_TEST_TOKEN", "abc");
        let cfg = AppConfig::parse(
            r#"
            [source]
            kind = "http"
            url = "https://api.example.com/events/{event_id}"
            headers = { Authorization = "Bearer ${POSTER_TEST_TOKEN}", X-Env = "${POSTER_TEST_UNSET:-dev}" }
            "#,
            Path::new("."),
        )
        .unwrap();
        let SourceConfig::Http(http) = &cfg.source else { panic!() };
        assert_eq!(http.headers["Authorization"], "Bearer abc");
        assert_eq!(http.headers["X-Env"], "dev");

        assert!(AppConfig::parse("[source]\nkind=\"none\"\n[poster]\ncolour=\"red\"\n", Path::new(".")).is_err());

        std::env::set_var("POSTER_TEST_ANTHROPIC", "sk-ant-test");
        let cfg = AppConfig::parse(
            "[source]\nkind=\"none\"\n[copy.ai]\napi_key=\"${POSTER_TEST_ANTHROPIC}\"\nlanguage=\"Azerbaijani\"\n",
            Path::new("."),
        )
        .unwrap();
        let ai = cfg.copy.ai.unwrap();
        assert_eq!(
            (ai.api_key.as_str(), ai.model.as_str(), ai.language.as_str()),
            ("sk-ant-test", "claude-opus-5-5", "Azerbaijani")
        );
        assert!(AppConfig::parse("[source]\nkind=\"http\"\nurl=\"${POSTER_TEST_MISSING}\"\n", Path::new(".")).is_err());
    }

    fn parse_err(extra: &str) -> String {
        let raw = format!("[source]\nkind = \"none\"\n{extra}");
        let Err(err) = AppConfig::parse(&raw, Path::new(".")) else { panic!("config should be rejected: {extra}") };
        format!("{err:#}")
    }

    #[test]
    fn validation_rejects_unusable_setups() {
        let err = parse_err("[output]\nlocal = false\n");
        assert!(err.contains("posters would go nowhere"), "{err}");
        for n in [0, 65] {
            assert!(parse_err(&format!("[pipeline]\nconcurrency = {n}\n")).contains("between 1 and 64"));
        }
        let err = parse_err("[photos]\nrequire_linkedin_photo = true\nlinkedin = false\n");
        assert!(err.contains("require_linkedin_photo needs"), "{err}");
        assert!(parse_err("[server]\napi_key = \"short\"\n").contains("at least 16 characters"));
    }

    #[test]
    fn output_can_go_only_to_a_bucket_or_webhook() {
        for extra in [
            "[output]\nlocal = false\n[output.bucket]\nurl = \"s3://bkt/posters\"\n",
            "[output]\nlocal = false\n[output.webhook]\nurl = \"https://hooks.example.com/p\"\n",
        ] {
            let raw = format!("[source]\nkind = \"none\"\n{extra}");
            let cfg = AppConfig::parse(&raw, Path::new(".")).unwrap();
            assert!(!cfg.output.local);
        }
    }

    #[test]
    fn ai_failure_settings_have_safe_defaults_and_can_be_tuned() {
        let cfg = AppConfig::parse("[source]\nkind=\"none\"\n[copy.ai]\napi_key=\"k\"\n", Path::new(".")).unwrap();
        let ai = cfg.copy.ai.unwrap();
        assert!(!ai.required, "AI failures fall back to the template by default");
        assert_eq!((ai.deadline_secs, ai.timeout_secs), (60, 90));
        assert_eq!((ai.auth_cooldown_secs, ai.outage_cooldown_secs), (300, 30));

        let raw = "[source]\nkind=\"none\"\n[copy.ai]\napi_key=\"k\"\nrequired=true\ndeadline_secs=20\noutage_cooldown_secs=5\n";
        let ai = AppConfig::parse(raw, Path::new(".")).unwrap().copy.ai.unwrap();
        assert!(ai.required);
        assert_eq!((ai.deadline_secs, ai.outage_cooldown_secs), (20, 5));
        assert!(parse_err("[copy.ai]\napi_key=\"k\"\ndeadline=20\n").contains("deadline"), "typos are caught");
    }

    #[test]
    fn env_expansion_edge_cases() {
        std::env::set_var("POSTER_TEST_A", "one");
        std::env::set_var("POSTER_TEST_EMPTY", "");
        assert_eq!(expand_str("${POSTER_TEST_A}-${POSTER_TEST_A}").unwrap(), "one-one");
        assert_eq!(expand_str("no vars, just $ and }").unwrap(), "no vars, just $ and }");
        assert_eq!(expand_str("${POSTER_TEST_EMPTY:-fallback}").unwrap(), "fallback", "empty counts as unset");
        assert_eq!(expand_str("${POSTER_TEST_UNSET_X:-}").unwrap(), "", "an empty default is allowed");
        assert!(expand_str("${POSTER_TEST_EMPTY}").unwrap_err().to_string().contains("not set"));
        assert!(expand_str("abc ${POSTER_TEST_A").unwrap_err().to_string().contains("unterminated"));
    }

    #[test]
    fn relative_paths_follow_the_config_file() {
        let raw = "[source]\nkind = \"json_dir\"\ndir = \"events\"\n[photos]\ncache_dir = \"/var/cache/p\"\n[output]\ndir = \"public\"\n";
        let cfg = AppConfig::parse(raw, Path::new("/etc/posters")).unwrap();
        let SourceConfig::JsonDir { dir, .. } = &cfg.source else { panic!() };
        assert_eq!(dir, &PathBuf::from("/etc/posters/events"));
        assert_eq!(cfg.photos.cache_dir, Some(PathBuf::from("/var/cache/p")), "absolute paths are kept");
        assert_eq!(cfg.output.dir, PathBuf::from("/etc/posters/public"));
        let mem = AppConfig::parse("[source]\nkind=\"sql\"\nurl=\"sqlite://:memory:\"\n", Path::new("/x")).unwrap();
        let SourceConfig::Sql(sql) = &mem.source else { panic!() };
        assert_eq!(sql.url, "sqlite://:memory:");
    }
}
