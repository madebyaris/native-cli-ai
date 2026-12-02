//! Detection and disk caching for plan-blocked models (`403 MODEL_NOT_IN_PLAN`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// How long a plan-blocked model stays cached on disk before expiring.
const PLAN_CACHE_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// One cached plan-blocked model entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanBlockedEntry {
    pub provider: String,
    pub base_url: String,
    pub model: String,
    pub reason: String,
    pub blocked_at: u64,
}

/// Inspect an HTTP error response and return the extracted reason when it
/// indicates a `403 MODEL_NOT_IN_PLAN` permission failure.
pub fn detect_model_not_in_plan(status: StatusCode, body: &str) -> Option<String> {
    if status != StatusCode::FORBIDDEN {
        return None;
    }

    let parsed = serde_json::from_str::<Value>(body).ok();
    let extracted_msg = parsed
        .as_ref()
        .and_then(|v| v.get("error"))
        .and_then(|err| err.get("message"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let extracted_code = parsed
        .as_ref()
        .and_then(|v| v.get("error"))
        .and_then(|err| err.get("code"))
        .and_then(Value::as_str);

    let matches_marker = extracted_code
        .is_some_and(|code| code.eq_ignore_ascii_case("MODEL_NOT_IN_PLAN"))
        || extracted_msg.is_some_and(|msg| msg.to_ascii_uppercase().contains("MODEL_NOT_IN_PLAN"))
        || body.to_ascii_uppercase().contains("MODEL_NOT_IN_PLAN");

    if !matches_marker {
        return None;
    }

    Some(
        extracted_msg
            .map(String::from)
            .unwrap_or_else(|| body.trim().to_string()),
    )
}

/// Default on-disk cache path: `<product_home>/cache/plan-blocked-models.json`.
pub fn default_plan_cache_path() -> Option<PathBuf> {
    nca_common::config::nca_product_home()
        .map(|home| home.join("cache").join("plan-blocked-models.json"))
}

fn cache_key(provider: &str, base_url: &str, model: &str) -> String {
    format!(
        "{}|{}|{}",
        provider.to_ascii_lowercase(),
        base_url.trim_end_matches('/'),
        model.to_ascii_lowercase()
    )
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// Persistent cache of models that returned `403 MODEL_NOT_IN_PLAN`.
#[derive(Debug, Clone)]
pub struct PlanBlockedCache {
    path: PathBuf,
}

impl PlanBlockedCache {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn default_location() -> Option<Self> {
        default_plan_cache_path().map(Self::new)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn read_map(&self) -> BTreeMap<String, PlanBlockedEntry> {
        let now = unix_now();
        let mut map: BTreeMap<String, PlanBlockedEntry> = std::fs::read_to_string(&self.path)
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default();
        map.retain(|_, entry| now.saturating_sub(entry.blocked_at) < PLAN_CACHE_TTL.as_secs());
        map
    }

    fn write_map(&self, map: &BTreeMap<String, PlanBlockedEntry>) {
        let Some(dir) = self.path.parent() else {
            return;
        };
        if std::fs::create_dir_all(dir).is_err() {
            return;
        }
        let tmp = self
            .path
            .with_extension(format!("json.{}.tmp", std::process::id()));
        if let Ok(raw) = serde_json::to_string_pretty(map)
            && std::fs::write(&tmp, raw).is_ok()
        {
            let _ = std::fs::rename(&tmp, &self.path);
        }
    }

    /// Record a model as plan-blocked.
    pub fn record_blocked(&self, provider: &str, base_url: &str, model: &str, reason: &str) {
        let mut map = self.read_map();
        let key = cache_key(provider, base_url, model);
        map.insert(
            key,
            PlanBlockedEntry {
                provider: provider.to_ascii_lowercase(),
                base_url: base_url.trim_end_matches('/').to_string(),
                model: model.to_string(),
                reason: reason.to_string(),
                blocked_at: unix_now(),
            },
        );
        self.write_map(&map);
    }

    /// Remove a model from the blocked cache (for example, once a call succeeds after an upgrade).
    pub fn clear_model(&self, provider: &str, base_url: &str, model: &str) {
        if !self.path.exists() {
            return;
        }
        let mut map = self.read_map();
        let key = cache_key(provider, base_url, model);
        if map.remove(&key).is_some() {
            self.write_map(&map);
        }
    }

    /// Look up whether a specific model is cached as plan-blocked.
    pub fn get_blocked(
        &self,
        provider: &str,
        base_url: &str,
        model: &str,
    ) -> Option<PlanBlockedEntry> {
        let map = self.read_map();
        map.get(&cache_key(provider, base_url, model)).cloned()
    }

    /// Return all non-expired blocked models for a provider + base URL, keyed by lowercase model ID.
    pub fn blocked_for_provider(
        &self,
        provider: &str,
        base_url: &str,
    ) -> BTreeMap<String, PlanBlockedEntry> {
        let provider_lc = provider.to_ascii_lowercase();
        let base_norm = base_url.trim_end_matches('/');
        self.read_map()
            .into_values()
            .filter(|entry| entry.provider == provider_lc && entry.base_url == base_norm)
            .map(|entry| (entry.model.to_ascii_lowercase(), entry))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_model_not_in_plan_in_openai_and_anthropic_envelopes() {
        let anthropic_body = r#"{"type":"error","error":{"type":"permission_error","message":"MODEL_NOT_IN_PLAN: gemini-4-neon requires Pro plan"}}"#;
        let reason = detect_model_not_in_plan(StatusCode::FORBIDDEN, anthropic_body)
            .expect("should detect anthropic envelope");
        assert!(reason.contains("MODEL_NOT_IN_PLAN"));

        let openai_body = r#"{"error":{"code":"MODEL_NOT_IN_PLAN","message":"This model is not included in your current plan"}}"#;
        let reason = detect_model_not_in_plan(StatusCode::FORBIDDEN, openai_body)
            .expect("should detect openai envelope");
        assert!(reason.contains("not included"));

        // Non-403 or unrelated 403 should not match.
        assert!(detect_model_not_in_plan(StatusCode::UNAUTHORIZED, openai_body).is_none());
        assert!(
            detect_model_not_in_plan(
                StatusCode::FORBIDDEN,
                r#"{"error":{"message":"invalid key"}}"#
            )
            .is_none()
        );
    }

    #[test]
    fn cache_round_trips_records_and_clears_blocked_models() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache = PlanBlockedCache::new(dir.path().join("plan-blocked.json"));
        let base = "https://api.commandcode.ai/provider/v1";

        cache.record_blocked(
            "commandcode",
            base,
            "google/gemini-4-neon",
            "MODEL_NOT_IN_PLAN: requires Pro",
        );

        let entry = cache
            .get_blocked("commandcode", base, "google/gemini-4-neon")
            .expect("cached entry");
        assert!(entry.reason.contains("requires Pro"));

        let all = cache.blocked_for_provider("commandcode", base);
        assert!(all.contains_key("google/gemini-4-neon"));

        cache.clear_model("commandcode", base, "google/gemini-4-neon");
        assert!(
            cache
                .get_blocked("commandcode", base, "google/gemini-4-neon")
                .is_none()
        );
    }
}
