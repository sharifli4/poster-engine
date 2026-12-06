//! Per-call AI caption parameters.
//!
//! Every API call (and the CLI `--ai` flag) can override the `[copy.ai]` defaults from the
//! config file. Only `base_url`, `timeout_secs` and `max_tokens` stay server-owned, so a caller
//! can never redirect requests (or an API key) to another host.

use poster_adapters::copy::AiCopyConfig;
use poster_core::Problem;
use serde::{Deserialize, Serialize};

/// Partial AI parameters as sent by a caller. Omitted fields use the server defaults.
#[derive(Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AiRequest {
    /// Turn AI captions on/off for this call. Defaults to on when `[copy.ai]` is configured.
    pub enabled: Option<bool>,
    /// Anthropic API key for this call (bring your own key). Falls back to the server's key.
    /// Never stored or logged.
    pub api_key: Option<String>,
    pub model: Option<String>,
    /// low | medium | high | xhigh | max
    pub effort: Option<String>,
    pub tone: Option<String>,
    pub language: Option<String>,
    /// Extra house-style guidance; `""` clears the server default.
    pub instructions: Option<String>,
    pub server_side_fallback: Option<bool>,
    /// `true`: if AI fails, fail the talk (stage `copy`, with the AI error code) instead of
    /// using the template caption.
    pub required: Option<bool>,
}

impl std::fmt::Debug for AiRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AiRequest")
            .field("enabled", &self.enabled)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .field("model", &self.model)
            .field("effort", &self.effort)
            .field("tone", &self.tone)
            .field("language", &self.language)
            .field("instructions", &self.instructions)
            .field("server_side_fallback", &self.server_side_fallback)
            .field("required", &self.required)
            .finish()
    }
}

/// The effective defaults, as shown by `GET /v1/ai` (never includes the key).
#[derive(Debug, Serialize)]
pub struct AiDefaults {
    pub enabled: bool,
    pub server_key_configured: bool,
    pub model: String,
    pub effort: String,
    pub tone: String,
    pub language: String,
    pub instructions: Option<String>,
    pub server_side_fallback: bool,
    pub required: bool,
    /// Longest a caption may take before falling back (server-owned).
    pub deadline_secs: u64,
}

#[derive(Debug, thiserror::Error)]
#[error("invalid ai parameters: {}", poster_core::join_problems(.0))]
pub struct AiSettingsError(pub Vec<Problem>);

pub fn defaults(server: Option<&AiCopyConfig>) -> AiDefaults {
    let base = server.cloned().unwrap_or_default();
    AiDefaults {
        enabled: server.is_some(),
        server_key_configured: server.is_some_and(|s| !s.api_key.trim().is_empty()),
        model: base.model,
        effort: base.effort,
        tone: base.tone,
        language: base.language,
        instructions: base.instructions,
        server_side_fallback: base.server_side_fallback,
        required: base.required,
        deadline_secs: base.deadline_secs,
    }
}

impl AiRequest {
    /// Merges onto the server config. `Ok(None)` means AI captions are off for this call.
    pub fn resolve(&self, server: Option<&AiCopyConfig>) -> Result<Option<AiCopyConfig>, AiSettingsError> {
        let enabled = self.enabled.unwrap_or(server.is_some());
        let tuned = AiRequest { enabled: None, ..self.clone() };
        if !enabled && self.enabled.is_none() && !tuned.is_empty() {
            // Never silently ignore parameters the caller sent.
            return Err(AiSettingsError(vec![Problem::at(
                "ai.enabled",
                "AI captions are not enabled on this server: add \"enabled\": true (and \"api_key\" if the server has none)",
            )]));
        }
        let mut cfg = server.cloned().unwrap_or_default();
        let mut problems = Vec::new();
        let mut text = |field: &str, value: &Option<String>, max: usize, target: &mut String| {
            if let Some(v) = value {
                if v.trim().is_empty() || v.chars().count() > max {
                    problems.push(Problem::at(format!("ai.{field}"), format!("must be 1–{max} characters")));
                } else {
                    *target = v.trim().to_owned();
                }
            }
        };
        text("api_key", &self.api_key, 512, &mut cfg.api_key);
        text("model", &self.model, 100, &mut cfg.model);
        text("effort", &self.effort, 10, &mut cfg.effort);
        text("tone", &self.tone, 200, &mut cfg.tone);
        text("language", &self.language, 60, &mut cfg.language);
        if let Some(i) = &self.instructions {
            if i.chars().count() > 2000 {
                problems.push(Problem::at("ai.instructions", "must be at most 2000 characters"));
            }
            cfg.instructions = Some(i.trim().to_owned()).filter(|s| !s.is_empty());
        }
        if let Some(f) = self.server_side_fallback {
            cfg.server_side_fallback = f;
        }
        if let Some(r) = self.required {
            cfg.required = r;
        }

        if !cfg.model.starts_with("claude-")
            || !cfg.model.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.'))
        {
            problems.push(Problem::at(
                "ai.model",
                format!("'{}' is not a Claude model id (e.g. claude-opus-5-5)", cfg.model),
            ));
        }
        if !matches!(cfg.effort.as_str(), "low" | "medium" | "high" | "xhigh" | "max") {
            problems.push(Problem::at(
                "ai.effort",
                format!("'{}' must be one of low, medium, high, xhigh, max", cfg.effort),
            ));
        }
        if enabled && cfg.api_key.trim().is_empty() {
            problems.push(Problem::at(
                "ai.api_key",
                "no Anthropic API key: pass ai.api_key or configure [copy.ai] api_key on the server",
            ));
        }
        if !problems.is_empty() {
            Err(AiSettingsError(problems))
        } else if enabled {
            Ok(Some(cfg))
        } else {
            Ok(None)
        }
    }

    pub fn is_empty(&self) -> bool {
        self.enabled.is_none()
            && self.api_key.is_none()
            && self.model.is_none()
            && self.effort.is_none()
            && self.tone.is_none()
            && self.language.is_none()
            && self.instructions.is_none()
            && self.server_side_fallback.is_none()
            && self.required.is_none()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server() -> AiCopyConfig {
        AiCopyConfig { api_key: "sk-server".into(), language: "English".into(), ..Default::default() }
    }

    fn req(json: &str) -> AiRequest {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn merges_onto_server_defaults() {
        let cfg = req(r#"{"language":"Azerbaijani","effort":"low","tone":"playful"}"#)
            .resolve(Some(&server()))
            .unwrap()
            .unwrap();
        assert_eq!((cfg.language.as_str(), cfg.effort.as_str(), cfg.tone.as_str()), ("Azerbaijani", "low", "playful"));
        assert_eq!(cfg.api_key, "sk-server");
        assert_eq!(cfg.model, "claude-opus-5-5");
        assert!(req("{}").resolve(Some(&server())).unwrap().is_some(), "on by default when configured");
        assert!(req("{}").resolve(None).unwrap().is_none(), "off by default when not configured");
        assert!(req(r#"{"enabled":false}"#).resolve(Some(&server())).unwrap().is_none());
    }

    #[test]
    fn bring_your_own_key_without_server_config() {
        let cfg = req(r#"{"enabled":true,"api_key":"sk-caller","model":"claude-sonnet-5-5"}"#)
            .resolve(None)
            .unwrap()
            .unwrap();
        assert_eq!((cfg.api_key.as_str(), cfg.model.as_str()), ("sk-caller", "claude-sonnet-5-5"));
        assert_eq!(cfg.base_url, "https://api.anthropic.com", "base_url is never caller-controlled");
        assert!(!format!("{:?}", req(r#"{"api_key":"sk-caller"}"#)).contains("sk-caller"));
    }

    #[test]
    fn rejects_bad_values_and_unknown_fields() {
        let err = req(r#"{"enabled":true,"model":"gpt-4","effort":"huge","tone":""}"#).resolve(None).unwrap_err();
        assert_eq!(err.0.len(), 4, "{err}");
        assert!(serde_json::from_str::<AiRequest>(r#"{"base_url":"https://evil.example"}"#).is_err());
        assert!(serde_json::from_str::<AiRequest>(r#"{"temperature":1}"#).is_err());

        // Parameters are validated even when AI ends up off, and never silently ignored.
        assert!(req(r#"{"enabled":false,"effort":"huge"}"#).resolve(Some(&server())).is_err());
        let err = req(r#"{"language":"German"}"#).resolve(None).unwrap_err();
        assert!(err.0[0].message.contains("not enabled on this server"), "{err}");
        assert!(req(r#"{"enabled":false,"language":"German"}"#).resolve(None).unwrap().is_none());
    }
}
