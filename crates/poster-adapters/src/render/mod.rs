//! SVG poster renderer: a Jinja (minijinja) SVG template is filled with the
//! [`TemplateContext`](crate::context::TemplateContext) and rasterised to PNG with resvg.
//!
//! Brands customise posters through [`RenderConfig`]: theme colours, fonts, logo, labels,
//! a built-in layout, or a completely custom SVG template.

use std::io::Cursor;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use base64::Engine;
use image::imageops::FilterType;
use minijinja::{AutoEscape, Environment};
use poster_core::{PosterJob, PosterRenderer, RenderedPoster};
use resvg::{tiny_skia, usvg};
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::context::{register_helpers, Formatting, TemplateContext};
use crate::BoxError;

const SQUARE: &str = include_str!("templates/square.svg.j2");
const LANDSCAPE: &str = include_str!("templates/landscape.svg.j2");

#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Layout {
    /// 1200×1200 – LinkedIn feed image.
    #[default]
    Square,
    /// 1200×627 – LinkedIn link/landscape image.
    Landscape,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Theme {
    pub background: String,
    pub background_alt: String,
    pub primary: String,
    pub accent: String,
    pub text: String,
    pub muted: String,
    pub footer: String,
    /// CSS-like family list; the first installed family is used.
    pub font_family: String,
}

impl Default for Theme {
    fn default() -> Self {
        Self {
            background: "#0B1020".into(),
            background_alt: "#1C2457".into(),
            primary: "#6D5BFF".into(),
            accent: "#2DD4BF".into(),
            text: "#FFFFFF".into(),
            muted: "#B9C2E0".into(),
            footer: "#070B18".into(),
            font_family: "Inter, 'Liberation Sans', 'DejaVu Sans', Arial, sans-serif".into(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Labels {
    pub speaker: String,
    pub talk: String,
    /// Optional call to action shown in the footer when no logo is configured.
    pub cta: Option<String>,
}

impl Default for Labels {
    fn default() -> Self {
        Self { speaker: "SPEAKER".into(), talk: "TALK".into(), cta: Some("Join us →".into()) }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RenderConfig {
    pub layout: Layout,
    /// Custom Jinja SVG template; overrides `layout`.
    pub template: Option<PathBuf>,
    /// Output scale factor (2.0 → 2400×2400 PNG for the square layout).
    pub scale: f32,
    /// Logo (PNG, JPEG or SVG) shown in the footer.
    pub logo: Option<PathBuf>,
    /// Directories with extra .ttf/.otf fonts (brand fonts).
    pub font_dirs: Vec<PathBuf>,
    pub load_system_fonts: bool,
    pub theme: Theme,
    pub labels: Labels,
}

impl Default for RenderConfig {
    fn default() -> Self {
        Self {
            layout: Layout::Square,
            template: None,
            scale: 1.0,
            logo: None,
            font_dirs: vec![],
            load_system_fonts: true,
            theme: Theme::default(),
            labels: Labels::default(),
        }
    }
}

#[derive(Serialize)]
struct RenderContext<'a> {
    #[serde(flatten)]
    base: TemplateContext,
    theme: &'a Theme,
    labels: &'a Labels,
    photo: Option<String>,
    logo: Option<&'a str>,
}

struct Inner {
    env: Environment<'static>,
    fontdb: Arc<usvg::fontdb::Database>,
    theme: Theme,
    labels: Labels,
    logo: Option<String>,
    scale: f32,
    formatting: Formatting,
}

pub struct SvgPosterRenderer {
    inner: Arc<Inner>,
}

impl SvgPosterRenderer {
    pub fn new(cfg: RenderConfig, formatting: Formatting) -> Result<Self, BoxError> {
        if !(0.25..=4.0).contains(&cfg.scale) {
            return Err("poster.scale must be between 0.25 and 4.0".into());
        }
        let source = match &cfg.template {
            Some(path) => {
                std::fs::read_to_string(path).map_err(|e| format!("poster template {}: {e}", path.display()))?
            }
            None => match cfg.layout {
                Layout::Square => SQUARE.to_owned(),
                Layout::Landscape => LANDSCAPE.to_owned(),
            },
        };
        let mut env = Environment::new();
        env.set_auto_escape_callback(|_| AutoEscape::Html);
        env.set_undefined_behavior(minijinja::UndefinedBehavior::Strict);
        register_helpers(&mut env);
        env.add_template_owned("poster", source)?;

        let mut db = usvg::fontdb::Database::new();
        if cfg.load_system_fonts {
            db.load_system_fonts();
        }
        for dir in &cfg.font_dirs {
            if !dir.is_dir() {
                return Err(format!("font dir {} does not exist", dir.display()).into());
            }
            db.load_fonts_dir(dir);
        }
        if db.is_empty() {
            return Err("no fonts available: install fonts or set poster.font_dirs".into());
        }
        set_generic_fallbacks(&mut db, &cfg.theme.font_family);

        let logo = cfg.logo.as_ref().map(|p| load_logo(p)).transpose()?;
        let renderer = Self {
            inner: Arc::new(Inner {
                env,
                fontdb: Arc::new(db),
                theme: cfg.theme,
                labels: cfg.labels,
                logo,
                scale: cfg.scale,
                formatting,
            }),
        };
        renderer.self_test()?;
        Ok(renderer)
    }

    /// Render a synthetic poster at startup so template errors fail fast, not per request.
    fn self_test(&self) -> Result<(), BoxError> {
        let job = crate::context::sample_job();
        render_sync(&self.inner, &job).map(|_| ()).map_err(|e| format!("poster template self-test failed: {e}").into())
    }
}

#[async_trait]
impl PosterRenderer for SvgPosterRenderer {
    async fn render(&self, job: &PosterJob) -> Result<RenderedPoster, BoxError> {
        let inner = Arc::clone(&self.inner);
        let job = job.clone();
        // Rasterisation is CPU bound; keep it off the async workers.
        tokio::task::spawn_blocking(move || render_sync(&inner, &job)).await?
    }
}

fn render_sync(inner: &Inner, job: &PosterJob) -> Result<RenderedPoster, BoxError> {
    let photo = job.photo.as_ref().and_then(|p| match square_png(&p.bytes, 640) {
        Ok(png) => Some(data_uri("image/png", &png)),
        Err(e) => {
            warn!(speaker = %job.talk.speaker.name, error = %e, "unusable photo; using initials");
            None
        }
    });
    let ctx = RenderContext {
        base: TemplateContext::build(job, &inner.formatting),
        theme: &inner.theme,
        labels: &inner.labels,
        photo,
        logo: inner.logo.as_deref(),
    };
    let svg = inner.env.get_template("poster")?.render(&ctx)?;

    let opts = usvg::Options { fontdb: Arc::clone(&inner.fontdb), ..Default::default() };
    let tree = usvg::Tree::from_str(&svg, &opts).map_err(|e| format!("template produced invalid SVG: {e}"))?;
    let size = tree.size().to_int_size().scale_by(inner.scale).ok_or("invalid output size")?;
    let mut pixmap = tiny_skia::Pixmap::new(size.width(), size.height()).ok_or("cannot allocate pixmap")?;
    let transform = tiny_skia::Transform::from_scale(
        size.width() as f32 / tree.size().width(),
        size.height() as f32 / tree.size().height(),
    );
    resvg::render(&tree, transform, &mut pixmap.as_mut());
    let png = pixmap.encode_png()?;
    Ok(RenderedPoster { png, svg, width: size.width(), height: size.height() })
}

/// Center-crop to a square, resize, and re-encode as PNG (also strips metadata/EXIF).
pub fn square_png(bytes: &[u8], size: u32) -> Result<Vec<u8>, BoxError> {
    let mut reader = image::ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(8000);
    limits.max_image_height = Some(8000);
    limits.max_alloc = Some(256 * 1024 * 1024);
    reader.limits(limits);
    let img = reader.decode()?;
    let side = img.width().min(img.height());
    // Bias the crop upwards: faces are usually in the upper part of portraits.
    let x = (img.width() - side) / 2;
    let y = ((img.height() - side) as f32 * 0.3) as u32;
    let square = img.crop_imm(x, y, side, side).resize_exact(size, size, FilterType::Lanczos3);
    let mut out = Cursor::new(Vec::new());
    square.to_rgb8().write_to(&mut out, image::ImageFormat::Png)?;
    Ok(out.into_inner())
}

fn data_uri(mime: &str, bytes: &[u8]) -> String {
    format!("data:{mime};base64,{}", base64::engine::general_purpose::STANDARD.encode(bytes))
}

fn load_logo(path: &std::path::Path) -> Result<String, BoxError> {
    let bytes = std::fs::read(path).map_err(|e| format!("logo {}: {e}", path.display()))?;
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or_default().to_ascii_lowercase();
    let mime = match ext.as_str() {
        "svg" => "image/svg+xml",
        _ => crate::photo::sniff_image(&bytes)?,
    };
    Ok(data_uri(mime, &bytes))
}

/// Make the generic `sans-serif` family resolve to the first installed family of the theme
/// list, so text never silently disappears.
fn set_generic_fallbacks(db: &mut usvg::fontdb::Database, family_list: &str) {
    let installed: Vec<String> = db.faces().flat_map(|f| f.families.iter().map(|(n, _)| n.clone())).collect();
    let pick = family_list
        .split(',')
        .map(|f| f.trim().trim_matches(['\'', '"']).to_owned())
        .find(|f| installed.iter().any(|i| i.eq_ignore_ascii_case(f)))
        .or_else(|| {
            ["Liberation Sans", "DejaVu Sans", "Noto Sans", "Arial", "Helvetica"]
                .iter()
                .map(|s| s.to_string())
                .find(|f| installed.contains(f))
        })
        .or_else(|| installed.first().cloned());
    if let Some(family) = pick {
        db.set_sans_serif_family(family);
    }
}

#[cfg(test)]
mod tests {
    use poster_core::{Event, Photo, Speaker, Talk};

    use super::*;

    fn job(photo: Option<Photo>) -> PosterJob {
        PosterJob {
            event: Arc::new(Event {
                id: "e".into(),
                title: "Rust & Friends <Winter Edition>".into(),
                community: "Rust Baku".into(),
                starts_at: chrono::DateTime::parse_from_rfc3339("2026-12-10T19:00:00+04:00").ok(),
                venue: Some("Tech Hub".into()),
                url: None,
                talks: vec![],
            }),
            talk: Talk {
                id: "t".into(),
                title: "Zero-cost abstractions in a very long talk title that needs wrapping".into(),
                description: "A deep dive. ".repeat(30),
                starts_at: None,
                speaker: Speaker {
                    name: "Ada \"Countess\" Lovelace".into(),
                    job_title: "Principal Engineer".into(),
                    company: Some("Analytical Engines".into()),
                    linkedin_url: None,
                    photo_url: None,
                    photo_data: None,
                },
            },
            photo,
        }
    }

    fn photo() -> Photo {
        let img = image::RgbImage::from_fn(300, 400, |x, y| image::Rgb([(x % 255) as u8, (y % 255) as u8, 128]));
        let mut buf = Cursor::new(Vec::new());
        img.write_to(&mut buf, image::ImageFormat::Jpeg).unwrap();
        Photo { bytes: buf.into_inner(), content_type: "image/jpeg".into(), source: "test".into() }
    }

    #[tokio::test]
    async fn renders_square_with_photo_and_escapes_text() {
        let r = SvgPosterRenderer::new(RenderConfig::default(), Formatting::default()).unwrap();
        let out = r.render(&job(Some(photo()))).await.unwrap();
        assert_eq!((out.width, out.height), (1200, 1200));
        assert!(out.svg.contains("&lt;Winter Edition&gt;"));
        assert!(out.svg.contains("data:image/png;base64,"));
        let decoded = image::load_from_memory(&out.png).unwrap();
        assert_eq!(decoded.width(), 1200);
    }

    #[tokio::test]
    async fn renders_landscape_with_initials_and_scale() {
        let cfg = RenderConfig { layout: Layout::Landscape, scale: 0.5, ..Default::default() };
        let r = SvgPosterRenderer::new(cfg, Formatting::default()).unwrap();
        let out = r.render(&job(None)).await.unwrap();
        assert_eq!((out.width, out.height), (600, 314));
        assert!(out.svg.contains(">AL<"));
    }

    #[test]
    fn broken_custom_template_fails_at_startup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.svg.j2");
        std::fs::write(&path, "<svg>{{ speaker.nope.deeper }}</svg>").unwrap();
        let cfg = RenderConfig { template: Some(path), ..Default::default() };
        assert!(SvgPosterRenderer::new(cfg, Formatting::default()).is_err());
    }

    #[test]
    fn square_png_crops() {
        let png = square_png(&photo().bytes, 64).unwrap();
        let img = image::load_from_memory(&png).unwrap();
        assert_eq!((img.width(), img.height()), (64, 64));
    }
}
