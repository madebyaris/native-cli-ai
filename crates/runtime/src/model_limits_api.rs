//! Optional provider HTTP lookups for context window sizes.
//!
//! - [TrustedRouter](https://api.trustedrouter.com/v1/models): public `GET .../models`, same shape
//! - [OpenRouter](https://openrouter.ai/docs/api-reference/models/get-models): public `GET .../models`
//!   with `context_length` per model.
//! - Anthropic: `GET /v1/models` (requires API key); entries may include `max_input_tokens`.
//! - OpenAI: `GET /v1/models` (requires key); `context_window` is present on some responses.
//! - **MiniMax**: the Anthropic-compatible host (`api.minimax.io/anthropic`) does not expose
//!   `/v1/models` (404); context limits stay on the built-in [`crate::model_limits`] table.
//!
//! Successful lookups are cached on disk under the product home for a day, so a run does not
//! wait on the provider's model catalog. Catalog responses are also cached in memory per process
//! (`NCA_CONTEXT_API_CACHE_TTL_SECS`, default `3600`). Use `NCA_SKIP_CONTEXT_API=1` to disable
//! lookups entirely.

use crate::model_limits::ModelLimits;
use nca_common::config::{NcaConfig, ProviderCompatibility, ProviderKind};
use nca_core::provider::SendRequest;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

const HTTP_TIMEOUT_SECS: u64 = 12;

fn catalog_cache_ttl() -> Duration {
    std::env::var("NCA_CONTEXT_API_CACHE_TTL_SECS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|&n| n > 0)
        .map(Duration::from_secs)
        .unwrap_or_else(|| Duration::from_secs(3600))
}

fn api_key_tag(secret: &str) -> u64 {
    let mut h = DefaultHasher::new();
    secret.hash(&mut h);
    h.finish()
}

fn cache_stale(fetched_at: Instant, ttl: Duration) -> bool {
    fetched_at.elapsed() >= ttl
}

// --- OpenRouter ---

struct OpenRouterCatalogEntry {
    url: String,
    fetched_at: Instant,
    models: Arc<Vec<OpenRouterModel>>,
}

fn openrouter_catalog_cache() -> &'static Mutex<Option<OpenRouterCatalogEntry>> {
    static CELL: OnceLock<Mutex<Option<OpenRouterCatalogEntry>>> = OnceLock::new();
    CELL.get_or_init(|| Mutex::new(None))
}

// --- Anthropic ---

struct AnthropicCatalogEntry {
    cache_key: String,
    fetched_at: Instant,
    models: Arc<Vec<AnthropicModel>>,
}

fn anthropic_catalog_cache() -> &'static Mutex<Option<AnthropicCatalogEntry>> {
    static CELL: OnceLock<Mutex<Option<AnthropicCatalogEntry>>> = OnceLock::new();
    CELL.get_or_init(|| Mutex::new(None))
}

// --- OpenAI ---

const MAX_OPENAI_CATALOG_CACHE_ENTRIES: usize = 32;

struct OpenAiCatalogEntry {
    fetched_at: Instant,
    value: Arc<serde_json::Value>,
}

fn openai_catalog_cache() -> &'static Mutex<BTreeMap<String, OpenAiCatalogEntry>> {
    static CELL: OnceLock<Mutex<BTreeMap<String, OpenAiCatalogEntry>>> = OnceLock::new();
    CELL.get_or_init(|| Mutex::new(BTreeMap::new()))
}

pub async fn resolve_model_limits(config: &NcaConfig, model: &str) -> ModelLimits {
    resolve_model_limits_in(config, model, disk_cache_path().as_deref()).await
}

/// The limits to use right away at session creation: a fresh disk-cached
/// window when one is saved, otherwise the built-in table. Never touches the
/// network, so `session/new` cannot wait on the provider. The second value
/// is `false` when no background lookup is needed either (lookups disabled,
/// a fresh cache entry, or a remembered "provider has no window" answer).
pub fn initial_model_limits(config: &NcaConfig, model: &str) -> (ModelLimits, bool) {
    initial_model_limits_in(config, model, disk_cache_path().as_deref())
}

fn initial_model_limits_in(
    config: &NcaConfig,
    model: &str,
    cache_file: Option<&Path>,
) -> (ModelLimits, bool) {
    let static_limits = ModelLimits::for_model(model);
    if !api_lookup_enabled(config) {
        return (static_limits, false);
    }
    let key = limits_cache_key(config, model);
    if let Some(cached) = cache_file.and_then(|path| read_disk_cache(path, &key)) {
        return (cached, false);
    }
    if negative_cached(&key) || cache_file.is_some_and(|path| read_disk_negative(path, &key)) {
        return (static_limits, false);
    }
    (static_limits, true)
}

/// Model ids known without touching the network (MiniMax ships a built-in
/// list). Empty for providers whose catalog only comes from their API.
pub fn builtin_provider_model_ids(config: &NcaConfig) -> Vec<String> {
    match config.provider.default {
        ProviderKind::MiniMax => vec![
            "MiniMax-M3.1-Flash".into(),
            "MiniMax-M2.5".into(),
            "MiniMax-M2.7".into(),
        ],
        _ => Vec::new(),
    }
}

/// `resolve_model_limits` with the cache file given explicitly, so tests need no environment.
async fn resolve_model_limits_in(
    config: &NcaConfig,
    model: &str,
    cache_file: Option<&Path>,
) -> ModelLimits {
    let static_limits = ModelLimits::for_model(model);
    if !api_lookup_enabled(config) {
        return static_limits;
    }
    let key = limits_cache_key(config, model);
    if let Some(cached) = cache_file.and_then(|path| read_disk_cache(path, &key)) {
        tracing::debug!(model = %model, "context window from the disk cache");
        return cached;
    }
    // The provider already reported no usable window (or failed): do not ask
    // again until the negative entry expires.
    if negative_cached(&key) || cache_file.is_some_and(|path| read_disk_negative(path, &key)) {
        return static_limits;
    }
    match query_provider_limits(config, model).await {
        Some(cw) if cw > 0 => {
            tracing::info!(
                model = %model,
                context_window = cw,
                "context window from provider models API"
            );
            let limits = ModelLimits {
                context_window: cw,
                max_output_tokens: static_limits.max_output_tokens,
            };
            clear_negative(&key);
            if let Some(path) = cache_file {
                write_disk_cache(path, &key, &limits);
            }
            limits
        }
        _ => {
            remember_negative(&key);
            if let Some(path) = cache_file {
                write_disk_negative(path, &key);
            }
            static_limits
        }
    }
}

/// Whether this run may ask the provider for a context window at all.
fn api_lookup_enabled(config: &NcaConfig) -> bool {
    std::env::var("NCA_SKIP_CONTEXT_API").ok().as_deref() != Some("1")
        && config.memory.context.auto_detect_context_window
        && config.memory.context.query_provider_models_api
}

/// Asks the active provider for the model's context window. `None` when the provider has no
/// lookup, the key is missing, or the request fails.
async fn query_provider_limits(config: &NcaConfig, model: &str) -> Option<usize> {
    let client = match http_client() {
        Ok(c) => c,
        Err(e) => {
            tracing::debug!(error = %e, "context API: failed to build HTTP client");
            return None;
        }
    };
    match config.provider.default {
        ProviderKind::OpenRouter => {
            let base = config.provider.openrouter.base_url.trim_end_matches('/');
            let url = format!("{base}/v1/models");
            let key = config.provider.openrouter.resolve_api_key();
            fetch_openrouter_context(&client, &url, model, key.as_deref()).await
        }
        ProviderKind::TrustedRouter => {
            let url = trustedrouter_models_url(config);
            fetch_openrouter_context(&client, &url, model, None).await
        }
        ProviderKind::Anthropic => {
            let Some(key) = config.provider.anthropic.resolve_api_key() else {
                tracing::debug!("context API: anthropic selected but no API key");
                return None;
            };
            let base = config.provider.anthropic.base_url.trim_end_matches('/');
            fetch_anthropic_context(&client, base, &key, model).await
        }
        ProviderKind::OpenAi => {
            let Some(key) = config.provider.openai.resolve_api_key() else {
                tracing::debug!("context API: openai selected but no API key");
                return None;
            };
            let base = config.provider.openai.base_url.trim_end_matches('/');
            fetch_openai_context(&client, base, &key, model).await
        }
        ProviderKind::Alibaba => {
            let Some(key) = config.provider.alibaba.resolve_api_key() else {
                tracing::debug!("context API: alibaba selected but no API key");
                return None;
            };
            let base = config.provider.alibaba.base_url.trim_end_matches('/');
            let normalized_base = base.strip_suffix("/v1").unwrap_or(base);
            fetch_openai_context(&client, normalized_base, &key, model).await
        }
        ProviderKind::CommandCode => {
            let key = config.provider.commandcode.resolve_api_key();
            let url = nca_core::provider::commandcode::models_endpoint(
                &config.provider.commandcode.base_url,
            );
            fetch_openrouter_context(&client, &url, model, key.as_deref()).await
        }
        ProviderKind::Custom => {
            let Some(key) = config.provider.custom.resolve_api_key() else {
                tracing::debug!("context API: custom selected but no API key");
                return None;
            };
            let base = config.provider.custom.base_url.trim_end_matches('/');
            match config.provider.custom.compatibility {
                ProviderCompatibility::OpenAi => {
                    fetch_openai_context(&client, base, &key, model).await
                }
                ProviderCompatibility::Anthropic => {
                    fetch_anthropic_context(&client, base, &key, model).await
                }
            }
        }
        ProviderKind::MiniMax => None,
    }
}

/// Cache key for one provider's context window: the provider, its endpoint, and the model.
/// The API key is not part of it.
fn limits_cache_key(config: &NcaConfig, model: &str) -> String {
    let endpoint = match config.provider.default {
        ProviderKind::OpenRouter => config.provider.openrouter.base_url.clone(),
        ProviderKind::TrustedRouter => config.provider.trustedrouter.base_url.clone(),
        ProviderKind::Anthropic => config.provider.anthropic.base_url.clone(),
        ProviderKind::OpenAi => config.provider.openai.base_url.clone(),
        ProviderKind::Alibaba => config.provider.alibaba.base_url.clone(),
        ProviderKind::CommandCode => config.provider.commandcode.base_url.clone(),
        ProviderKind::Custom => format!(
            "{}|{:?}",
            config.provider.custom.base_url, config.provider.custom.compatibility
        ),
        ProviderKind::MiniMax => String::new(),
    };
    format!(
        "{:?}|{}|{}",
        config.provider.default,
        endpoint.trim_end_matches('/'),
        model
    )
}

/// How long a resolved context window stays on disk before the provider is asked again.
const DISK_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

/// How long a "provider has no window" answer suppresses new lookups. Matches
/// the in-memory catalog TTL: long enough that a provider which never
/// reports a window is not re-asked at every session start, short enough
/// that a transient outage is retried soon after.
fn negative_ttl() -> Duration {
    catalog_cache_ttl()
}

fn negative_cache() -> &'static Mutex<BTreeMap<String, Instant>> {
    static CELL: OnceLock<Mutex<BTreeMap<String, Instant>>> = OnceLock::new();
    CELL.get_or_init(|| Mutex::new(BTreeMap::new()))
}

fn negative_cached(key: &str) -> bool {
    let ttl = negative_ttl();
    let Ok(mut guard) = negative_cache().lock() else {
        return false;
    };
    guard.retain(|_, fetched_at| fetched_at.elapsed() < ttl);
    guard.contains_key(key)
}

fn remember_negative(key: &str) {
    if let Ok(mut guard) = negative_cache().lock() {
        guard.insert(key.to_string(), Instant::now());
    }
}

fn clear_negative(key: &str) {
    if let Ok(mut guard) = negative_cache().lock() {
        guard.remove(key);
    }
}

/// One cached lookup, stored so the next run can skip the network call.
#[derive(Debug, Serialize, Deserialize)]
struct DiskEntry {
    context_window: usize,
    max_output_tokens: usize,
    fetched_at: u64,
    /// The provider reported no usable window (or the lookup failed/returned
    /// empty), so later runs skip the same fruitless lookup until expiry.
    #[serde(default)]
    negative: bool,
}

/// The disk cache file: `<product home>/cache/model-limits.json`.
fn disk_cache_path() -> Option<PathBuf> {
    nca_common::config::nca_product_home().map(|home| home.join("cache").join("model-limits.json"))
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// The cached limits for `key`, if the entry is younger than `DISK_CACHE_TTL`.
fn read_disk_cache(path: &Path, key: &str) -> Option<ModelLimits> {
    let text = std::fs::read_to_string(path).ok()?;
    let map: BTreeMap<String, DiskEntry> = serde_json::from_str(&text).ok()?;
    let entry = map.get(key)?;
    let age = unix_now().saturating_sub(entry.fetched_at);
    (age < DISK_CACHE_TTL.as_secs() && !entry.negative && entry.context_window > 0).then_some(
        ModelLimits {
            context_window: entry.context_window,
            max_output_tokens: entry.max_output_tokens,
        },
    )
}

/// Whether `key` has a fresh "no window from this provider" entry.
fn read_disk_negative(path: &Path, key: &str) -> bool {
    let Some(text) = std::fs::read_to_string(path).ok() else {
        return false;
    };
    let Some(map) = serde_json::from_str::<BTreeMap<String, DiskEntry>>(&text).ok() else {
        return false;
    };
    let Some(entry) = map.get(key) else {
        return false;
    };
    entry.negative && unix_now().saturating_sub(entry.fetched_at) < negative_ttl().as_secs()
}

fn read_disk_map(path: &Path) -> BTreeMap<String, DiskEntry> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

fn retain_fresh_limits(map: &mut BTreeMap<String, DiskEntry>, now: u64) {
    let negative_secs = negative_ttl().as_secs();
    map.retain(|_, entry| {
        let ttl = if entry.negative {
            negative_secs
        } else {
            DISK_CACHE_TTL.as_secs()
        };
        now.saturating_sub(entry.fetched_at) < ttl
    });
}

fn write_disk_map(path: &Path, map: &BTreeMap<String, DiskEntry>) {
    let Some(dir) = path.parent() else { return };
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    // Write a temporary file and rename it, so a reader never sees a half-written cache.
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    if let Ok(text) = serde_json::to_string(map)
        && std::fs::write(&tmp, text).is_ok()
    {
        let _ = std::fs::rename(&tmp, path);
    }
}

/// Stores `limits` under `key` and drops expired entries. Failures are ignored, because the
/// cache only saves time.
fn write_disk_cache(path: &Path, key: &str, limits: &ModelLimits) {
    let now = unix_now();
    let mut map = read_disk_map(path);
    retain_fresh_limits(&mut map, now);
    map.insert(
        key.to_string(),
        DiskEntry {
            context_window: limits.context_window,
            max_output_tokens: limits.max_output_tokens,
            fetched_at: now,
            negative: false,
        },
    );
    write_disk_map(path, &map);
}

/// Records that the provider reported no usable window for `key`.
fn write_disk_negative(path: &Path, key: &str) {
    let now = unix_now();
    let mut map = read_disk_map(path);
    retain_fresh_limits(&mut map, now);
    map.insert(
        key.to_string(),
        DiskEntry {
            context_window: 0,
            max_output_tokens: 0,
            fetched_at: now,
            negative: true,
        },
    );
    write_disk_map(path, &map);
}

/// The shared HTTP client with the time limit and User-Agent used for model lookups.
struct LookupClient(reqwest::Client);

impl LookupClient {
    fn get(&self, url: &str) -> reqwest::RequestBuilder {
        self.0
            .get(url)
            .timeout(std::time::Duration::from_secs(HTTP_TIMEOUT_SECS))
            .header(
                reqwest::header::USER_AGENT,
                concat!(
                    "nca/",
                    env!("CARGO_PKG_VERSION"),
                    " (context-window lookup)"
                ),
            )
    }
}

fn http_client() -> Result<LookupClient, nca_core::provider::ProviderError> {
    nca_core::provider::shared_client().map(LookupClient)
}

#[derive(Debug, Deserialize)]
struct OpenRouterModelsResponse {
    data: Vec<OpenRouterModel>,
}

#[derive(Debug, Deserialize)]
struct OpenRouterModel {
    id: String,
    context_length: Option<u64>,
}

async fn fetch_openrouter_context(
    client: &LookupClient,
    url: &str,
    model: &str,
    api_key: Option<&str>,
) -> Option<usize> {
    let ttl = catalog_cache_ttl();
    {
        let guard = openrouter_catalog_cache().lock().ok()?;
        if let Some(entry) = guard.as_ref()
            && entry.url == url
            && !cache_stale(entry.fetched_at, ttl)
        {
            tracing::debug!(url = %url, "openrouter models catalog cache hit");
            return pick_openrouter(entry.models.as_ref(), model)
                .and_then(|m| m.context_length)
                .map(|n| n as usize);
        }
    }

    let mut req = client.get(url);
    if let Some(k) = api_key.filter(|s| !s.is_empty()) {
        req = req.bearer_auth(k);
    }
    let resp = req.send_trusted().await.ok()?;
    if !resp.status().is_success() {
        tracing::debug!(status = %resp.status(), url = %url, "openrouter models request failed");
        return None;
    }
    let body: OpenRouterModelsResponse = resp.json().await.ok()?;
    let models = Arc::new(body.data);
    {
        if let Ok(mut guard) = openrouter_catalog_cache().lock() {
            *guard = Some(OpenRouterCatalogEntry {
                url: url.to_string(),
                fetched_at: Instant::now(),
                models: Arc::clone(&models),
            });
        }
    }
    pick_openrouter(models.as_ref(), model)
        .and_then(|m| m.context_length)
        .map(|n| n as usize)
}

fn pick_openrouter<'a>(models: &'a [OpenRouterModel], wanted: &str) -> Option<&'a OpenRouterModel> {
    let w = wanted.to_lowercase();
    models
        .iter()
        .find(|m| m.id.to_lowercase() == w)
        .or_else(|| {
            models.iter().find(|m| {
                let id = m.id.to_lowercase();
                id.ends_with(&format!("/{w}"))
            })
        })
}

#[derive(Debug, Deserialize)]
struct AnthropicModelsPage {
    data: Vec<AnthropicModel>,
    #[serde(default)]
    has_more: bool,
}

#[derive(Debug, Deserialize)]
struct AnthropicModel {
    id: String,
    max_input_tokens: Option<u64>,
    /// Present on some API versions; reserved for future output-cap hints.
    #[serde(default)]
    #[allow(dead_code)]
    max_tokens: Option<u64>,
}

async fn fetch_anthropic_context(
    client: &LookupClient,
    base: &str,
    api_key: &str,
    model: &str,
) -> Option<usize> {
    let ttl = catalog_cache_ttl();
    let cache_key = format!("anthropic|{}|{:x}", base, api_key_tag(api_key));
    {
        let guard = anthropic_catalog_cache().lock().ok()?;
        if let Some(entry) = guard.as_ref()
            && entry.cache_key == cache_key
            && !cache_stale(entry.fetched_at, ttl)
        {
            tracing::debug!("anthropic models catalog cache hit");
            return pick_anthropic(entry.models.as_ref(), model)
                .and_then(|m| m.max_input_tokens)
                .map(|n| n as usize);
        }
    }

    let mut all: Vec<AnthropicModel> = Vec::new();
    let mut after_id: Option<String> = None;

    loop {
        let mut url = format!("{base}/v1/models?limit=100");
        if let Some(ref id) = after_id {
            url.push_str("&after_id=");
            url.push_str(id);
        }

        let resp = client
            .get(&url)
            .header("x-api-key", api_key)
            .header("anthropic-version", "2023-06-01")
            .send_trusted()
            .await
            .ok()?;

        if !resp.status().is_success() {
            tracing::debug!(status = %resp.status(), url = %url, "anthropic models request failed");
            return None;
        }

        let page: AnthropicModelsPage = resp.json().await.ok()?;
        if page.data.is_empty() {
            break;
        }

        let cursor = page.data.last().map(|m| m.id.clone());
        all.extend(page.data);

        if !page.has_more {
            break;
        }
        after_id = cursor;
    }

    let models = Arc::new(all);
    {
        if let Ok(mut guard) = anthropic_catalog_cache().lock() {
            *guard = Some(AnthropicCatalogEntry {
                cache_key,
                fetched_at: Instant::now(),
                models: Arc::clone(&models),
            });
        }
    }
    pick_anthropic(models.as_ref(), model)
        .and_then(|m| m.max_input_tokens)
        .map(|n| n as usize)
}

fn pick_anthropic<'a>(models: &'a [AnthropicModel], wanted: &str) -> Option<&'a AnthropicModel> {
    let w = wanted.to_lowercase();
    if let Some(m) = models.iter().find(|m| m.id.to_lowercase() == w) {
        return Some(m);
    }
    models.iter().find(|m| {
        let id = m.id.to_lowercase();
        id.starts_with(&w) && (id.len() == w.len() || id.as_bytes().get(w.len()) == Some(&b'-'))
    })
}

/// Reads the window from `/v1/models`. OpenAI uses `context_window`; OpenRouter and
/// OpenAI-compatible gateways such as kenari.id use `context_length`.
fn openai_context_from_catalog(value: &serde_json::Value, model: &str) -> Option<usize> {
    let data = value.get("data")?.as_array()?;
    let wanted = model.to_lowercase();
    data.iter()
        .filter(|m| {
            m.get("id")
                .and_then(|id| id.as_str())
                .is_some_and(|id| id.to_lowercase() == wanted)
        })
        .find_map(|m| {
            m.get("context_window")
                .or_else(|| m.get("context_length"))
                .and_then(|x| x.as_u64())
                .filter(|&cw| cw > 0)
                .map(|cw| cw as usize)
        })
}

type CatalogFetchLock = Arc<tokio::sync::Mutex<Option<Instant>>>;
type WeakCatalogFetchLock = Weak<tokio::sync::Mutex<Option<Instant>>>;

/// One lock per catalog cache key, so simultaneous lookups for the same endpoint share one
/// request without blocking unrelated providers. Weak entries are pruned once no lookup is using
/// them so idle keys do not accumulate over the lifetime of a long-running process.
fn openai_catalog_lock(cache_key: &str) -> CatalogFetchLock {
    static CELL: OnceLock<Mutex<BTreeMap<String, WeakCatalogFetchLock>>> = OnceLock::new();
    let locks = CELL.get_or_init(|| Mutex::new(BTreeMap::new()));
    let Ok(mut guard) = locks.lock() else {
        return Arc::new(tokio::sync::Mutex::new(None));
    };
    guard.retain(|_, lock| lock.strong_count() > 0);
    if let Some(existing) = guard.get(cache_key).and_then(Weak::upgrade) {
        return existing;
    }
    let lock = Arc::new(tokio::sync::Mutex::new(None));
    guard.insert(cache_key.to_string(), Arc::downgrade(&lock));
    lock
}

async fn openai_catalog(
    client: &LookupClient,
    base: &str,
    api_key: &str,
) -> Option<Arc<serde_json::Value>> {
    let asked = Instant::now();
    let cache_key = format!("openai|{}|{:x}", base, api_key_tag(api_key));
    let lock = openai_catalog_lock(&cache_key);
    let mut last_failure = lock.lock().await;
    let ttl = catalog_cache_ttl();
    {
        let mut guard = openai_catalog_cache().lock().ok()?;
        guard.retain(|_, entry| !cache_stale(entry.fetched_at, ttl));
        if let Some(entry) = guard.get(&cache_key) {
            tracing::debug!("openai models catalog cache hit");
            return Some(Arc::clone(&entry.value));
        }
    }
    if last_failure.is_some_and(|ended| ended >= asked) {
        return None;
    }
    let Some(value) = request_openai_catalog(client, base, api_key).await else {
        *last_failure = Some(Instant::now());
        return None;
    };
    let value = Arc::new(value);
    if let Ok(mut guard) = openai_catalog_cache().lock() {
        guard.retain(|_, entry| !cache_stale(entry.fetched_at, ttl));
        if !guard.contains_key(&cache_key)
            && guard.len() >= MAX_OPENAI_CATALOG_CACHE_ENTRIES
            && let Some(oldest_key) = guard
                .iter()
                .min_by_key(|(_, entry)| entry.fetched_at)
                .map(|(k, _)| k.clone())
        {
            guard.remove(&oldest_key);
        }
        guard.insert(
            cache_key,
            OpenAiCatalogEntry {
                fetched_at: Instant::now(),
                value: Arc::clone(&value),
            },
        );
    }
    Some(value)
}

async fn request_openai_catalog(
    client: &LookupClient,
    base: &str,
    api_key: &str,
) -> Option<serde_json::Value> {
    let url = format!("{base}/v1/models");
    let resp = client
        .get(&url)
        .bearer_auth(api_key)
        .send_trusted()
        .await
        .ok()?;
    if !resp.status().is_success() {
        tracing::debug!(status = %resp.status(), url = %url, "openai models request failed");
        return None;
    }
    resp.json().await.ok()
}

async fn fetch_openai_context(
    client: &LookupClient,
    base: &str,
    api_key: &str,
    model: &str,
) -> Option<usize> {
    let catalog = openai_catalog(client, base, api_key).await?;
    openai_context_from_catalog(&catalog, model)
}

/// One provider's model ids, stored so a new process can list them at once.
#[derive(Debug, Serialize, Deserialize)]
struct CatalogDiskEntry {
    ids: Vec<String>,
    fetched_at: u64,
}

/// The model-list cache file: `<product home>/cache/model-catalog.json`.
fn catalog_disk_path() -> Option<PathBuf> {
    nca_common::config::nca_product_home().map(|home| home.join("cache").join("model-catalog.json"))
}

fn catalog_disk_key(config: &NcaConfig) -> String {
    limits_cache_key(config, "")
}

fn read_catalog_disk(path: &Path, key: &str) -> Vec<String> {
    let Some(map) = std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<BTreeMap<String, CatalogDiskEntry>>(&text).ok())
    else {
        return Vec::new();
    };
    match map.get(key) {
        Some(entry) if unix_now().saturating_sub(entry.fetched_at) < DISK_CACHE_TTL.as_secs() => {
            entry.ids.clone()
        }
        _ => Vec::new(),
    }
}

fn write_catalog_disk(path: &Path, key: &str, ids: &[String]) {
    let now = unix_now();
    let mut map: BTreeMap<String, CatalogDiskEntry> = std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    map.retain(|_, entry| now.saturating_sub(entry.fetched_at) < DISK_CACHE_TTL.as_secs());
    map.insert(
        key.to_string(),
        CatalogDiskEntry {
            ids: ids.to_vec(),
            fetched_at: now,
        },
    );
    let Some(dir) = path.parent() else { return };
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    if let Ok(text) = serde_json::to_string(&map)
        && std::fs::write(&tmp, text).is_ok()
    {
        let _ = std::fs::rename(&tmp, path);
    }
}

/// The active provider's model ids saved by an earlier fetch (up to a day
/// old), without touching the network. Empty when nothing is saved.
pub fn cached_provider_model_ids(config: &NcaConfig) -> Vec<String> {
    catalog_disk_path()
        .map(|path| read_catalog_disk(&path, &catalog_disk_key(config)))
        .unwrap_or_default()
}

/// Fetch available model IDs from the active provider's API.
/// Returns a sorted list of model ID strings. Uses the same in-memory cache as
/// context-window lookups, and saves the list on disk for the next process.
pub async fn fetch_provider_model_ids(config: &NcaConfig) -> Vec<String> {
    let ids = fetch_provider_model_ids_live(config).await;
    if !ids.is_empty()
        && config.provider.default != ProviderKind::MiniMax
        && let Some(path) = catalog_disk_path()
    {
        write_catalog_disk(&path, &catalog_disk_key(config), &ids);
    }
    ids
}

async fn fetch_provider_model_ids_live(config: &NcaConfig) -> Vec<String> {
    if !config.memory.context.query_provider_models_api {
        return Vec::new();
    }
    if std::env::var("NCA_SKIP_CONTEXT_API").ok().as_deref() == Some("1") {
        return Vec::new();
    }
    let client = match http_client() {
        Ok(c) => c,
        Err(_) => return Vec::new(),
    };
    match config.provider.default {
        ProviderKind::OpenRouter => {
            let base = config.provider.openrouter.base_url.trim_end_matches('/');
            let key = config.provider.openrouter.resolve_api_key();
            fetch_openrouter_model_ids(&client, format!("{base}/v1/models"), key).await
        }
        ProviderKind::TrustedRouter => {
            fetch_openrouter_model_ids(&client, trustedrouter_models_url(config), None).await
        }
        ProviderKind::Anthropic => fetch_anthropic_model_ids(&client, config).await,
        ProviderKind::OpenAi => fetch_openai_model_ids(&client, config).await,
        ProviderKind::Custom => fetch_custom_model_ids(&client, config).await,
        ProviderKind::MiniMax => builtin_provider_model_ids(config),
        ProviderKind::Alibaba => fetch_alibaba_model_ids(&client, config).await,
        ProviderKind::CommandCode => fetch_commandcode_model_ids(&client, config).await,
    }
}

/// A discovered model entry enriched with optional context length, endpoint, and plan-blocked status.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveredModel {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_window: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    pub plan_blocked: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocked_reason: Option<String>,
}

/// Fetch live models for `provider`, annotated with any cached `403 MODEL_NOT_IN_PLAN` blocks.
pub async fn fetch_provider_models_detailed(
    config: &NcaConfig,
    provider: ProviderKind,
    plan_cache: Option<&nca_core::provider::plan_cache::PlanBlockedCache>,
) -> Vec<DiscoveredModel> {
    let mut cfg = config.clone();
    cfg.provider.default = provider;
    let base_url = cfg.provider.base_url_for(provider).to_string();
    let mut ids = fetch_provider_model_ids(&cfg).await;
    if ids.is_empty() {
        ids = cached_provider_model_ids(&cfg);
    }
    if ids.is_empty() && provider == ProviderKind::CommandCode {
        ids = vec![
            "Qwen/Qwen4-Max".into(),
            "google/gemini-3.8-flash".into(),
            "google/gemini-4-carbon".into(),
            "google/gemini-4-neon".into(),
        ];
    }

    ids.into_iter()
        .map(|id| {
            let blocked =
                plan_cache.and_then(|cache| cache.get_blocked(provider.cli_name(), &base_url, &id));
            let endpoint = if provider == ProviderKind::CommandCode {
                Some(
                    if nca_core::provider::commandcode::is_anthropic_endpoint_model(&id) {
                        "/messages".into()
                    } else {
                        "/chat/completions".into()
                    },
                )
            } else {
                None
            };
            let context_window = Some(crate::model_limits::detect_context_window(&id));
            DiscoveredModel {
                id,
                context_window,
                endpoint,
                plan_blocked: blocked.is_some(),
                blocked_reason: blocked.map(|b| b.reason),
            }
        })
        .collect()
}

async fn fetch_commandcode_model_ids(client: &LookupClient, config: &NcaConfig) -> Vec<String> {
    let url =
        nca_core::provider::commandcode::models_endpoint(&config.provider.commandcode.base_url);
    let mut req = client.get(&url);
    if let Some(key) = config.provider.commandcode.resolve_api_key()
        && !key.is_empty()
    {
        req = req.bearer_auth(key);
    }
    let resp = match req.send_trusted().await {
        Ok(r) if r.status().is_success() => r,
        _ => return Vec::new(),
    };
    let catalog: serde_json::Value = match resp.json().await {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    let mut ids: Vec<String> = catalog
        .get("data")
        .and_then(|d| d.as_array())
        .into_iter()
        .flatten()
        .filter_map(|item| item.get("id").and_then(|v| v.as_str()).map(String::from))
        .collect();
    ids.sort();
    ids.dedup();
    ids
}

async fn fetch_custom_model_ids(client: &LookupClient, config: &NcaConfig) -> Vec<String> {
    let key = match config.provider.custom.resolve_api_key() {
        Some(k) => k,
        None => return Vec::new(),
    };
    if config.provider.custom.base_url.trim().is_empty() {
        return Vec::new();
    }

    let mut shadow = config.clone();
    match config.provider.custom.compatibility {
        ProviderCompatibility::OpenAi => {
            shadow.provider.openai.api_key = Some(key);
            shadow.provider.openai.base_url = config.provider.custom.base_url.clone();
            fetch_openai_model_ids(client, &shadow).await
        }
        ProviderCompatibility::Anthropic => {
            shadow.provider.anthropic.api_key = Some(key);
            shadow.provider.anthropic.base_url = config.provider.custom.base_url.clone();
            fetch_anthropic_model_ids(client, &shadow).await
        }
    }
}

async fn fetch_alibaba_model_ids(client: &LookupClient, config: &NcaConfig) -> Vec<String> {
    let fallback = vec![
        "qwen2.5-coder-32b-instruct".into(),
        "qwen2.5-coder-14b-instruct".into(),
        "qwen2.5-coder-7b-instruct".into(),
        "qwen-plus".into(),
        "qwen-max".into(),
        "qwen-turbo".into(),
    ];
    let key = match config.provider.alibaba.resolve_api_key() {
        Some(k) => k,
        None => return fallback,
    };
    let mut shadow = config.clone();
    shadow.provider.openai.api_key = Some(key);
    let base = config.provider.alibaba.base_url.trim_end_matches('/');
    shadow.provider.openai.base_url = base.strip_suffix("/v1").unwrap_or(base).to_string();
    let models = fetch_openai_model_ids(client, &shadow).await;
    if models.is_empty() { fallback } else { models }
}

/// TrustedRouter's list has OpenRouter's shape and is public, so it is read without the key.
/// `view=compact` keeps the ids and context lengths at about a third of the size.
fn trustedrouter_models_url(config: &NcaConfig) -> String {
    let base = config.provider.trustedrouter.base_url.trim_end_matches('/');
    format!("{base}/v1/models?view=compact&output_modalities=text")
}

async fn fetch_openrouter_model_ids(
    client: &LookupClient,
    url: String,
    key: Option<String>,
) -> Vec<String> {
    let ttl = catalog_cache_ttl();

    // Check cache first
    {
        let guard = openrouter_catalog_cache().lock().ok();
        if let Some(Some(entry)) = guard.as_ref().map(|g| g.as_ref())
            && entry.url == url
            && !cache_stale(entry.fetched_at, ttl)
        {
            let mut ids: Vec<String> = entry.models.iter().map(|m| m.id.clone()).collect();
            ids.sort();
            return ids;
        }
    }

    let mut req = client.get(&url);
    if let Some(k) = key.as_deref().filter(|s| !s.is_empty()) {
        req = req.bearer_auth(k);
    }
    let resp = match req.send_trusted().await {
        Ok(r) if r.status().is_success() => r,
        _ => return Vec::new(),
    };
    let body: OpenRouterModelsResponse = match resp.json().await {
        Ok(b) => b,
        Err(_) => return Vec::new(),
    };
    let models = Arc::new(body.data);
    let mut ids: Vec<String> = models.iter().map(|m| m.id.clone()).collect();
    ids.sort();
    {
        if let Ok(mut guard) = openrouter_catalog_cache().lock() {
            *guard = Some(OpenRouterCatalogEntry {
                url,
                fetched_at: Instant::now(),
                models,
            });
        }
    }
    ids
}

async fn fetch_anthropic_model_ids(client: &LookupClient, config: &NcaConfig) -> Vec<String> {
    let key = match config.provider.anthropic.resolve_api_key() {
        Some(k) => k,
        None => return Vec::new(),
    };
    let base = config.provider.anthropic.base_url.trim_end_matches('/');
    let ttl = catalog_cache_ttl();
    let cache_key = format!("anthropic|{}|{:x}", base, api_key_tag(&key));

    {
        let guard = anthropic_catalog_cache().lock().ok();
        if let Some(Some(entry)) = guard.as_ref().map(|g| g.as_ref())
            && entry.cache_key == cache_key
            && !cache_stale(entry.fetched_at, ttl)
        {
            let mut ids: Vec<String> = entry.models.iter().map(|m| m.id.clone()).collect();
            ids.sort();
            return ids;
        }
    }

    let mut all: Vec<AnthropicModel> = Vec::new();
    let mut after_id: Option<String> = None;
    let mut completed = true;
    loop {
        let mut url = format!("{base}/v1/models?limit=100");
        if let Some(ref id) = after_id {
            url.push_str("&after_id=");
            url.push_str(id);
        }
        let resp = match client
            .get(&url)
            .header("x-api-key", &key)
            .header("anthropic-version", "2023-06-01")
            .send_trusted()
            .await
        {
            Ok(r) if r.status().is_success() => r,
            _ => {
                completed = false;
                break;
            }
        };
        let page: AnthropicModelsPage = match resp.json().await {
            Ok(p) => p,
            Err(_) => {
                completed = false;
                break;
            }
        };
        if page.data.is_empty() {
            break;
        }
        let cursor = page.data.last().map(|m| m.id.clone());
        all.extend(page.data);
        if !page.has_more {
            break;
        }
        after_id = cursor;
    }

    if !completed && all.is_empty() {
        return Vec::new();
    }

    let models = Arc::new(all);
    let mut ids: Vec<String> = models.iter().map(|m| m.id.clone()).collect();
    ids.sort();
    if completed && let Ok(mut guard) = anthropic_catalog_cache().lock() {
        *guard = Some(AnthropicCatalogEntry {
            cache_key,
            fetched_at: Instant::now(),
            models,
        });
    }
    ids
}

/// Sorted ids of the catalog's models that can run an agent turn.
///
/// Gateways such as kenari.id describe each model: `endpoints` lists what it
/// serves (`chat`, `images`, `music`, ...) and `tool_call` says whether it can
/// call tools. Models that declare no chat endpoint, or no tool support, are
/// skipped. Plain OpenAI catalogs carry neither field, so nothing is dropped.
fn chat_model_ids(catalog: &serde_json::Value) -> Vec<String> {
    let Some(models) = catalog.get("data").and_then(|d| d.as_array()) else {
        return Vec::new();
    };
    let mut ids: Vec<String> = models
        .iter()
        .filter(|m| {
            let serves_chat = m
                .get("endpoints")
                .and_then(|e| e.as_array())
                .is_none_or(|endpoints| endpoints.iter().any(|e| e.as_str() == Some("chat")));
            let no_tools = m.get("tool_call").and_then(|t| t.as_bool()) == Some(false);
            serves_chat && !no_tools
        })
        .filter_map(|m| m.get("id").and_then(|v| v.as_str()).map(String::from))
        .collect();
    ids.sort();
    ids
}

async fn fetch_openai_model_ids(client: &LookupClient, config: &NcaConfig) -> Vec<String> {
    let Some(key) = config.provider.openai.resolve_api_key() else {
        return Vec::new();
    };
    let base = config.provider.openai.base_url.trim_end_matches('/');
    openai_catalog(client, base, &key)
        .await
        .map(|catalog| chat_model_ids(&catalog))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn openrouter_pick_exact() {
        let models = vec![
            OpenRouterModel {
                id: "openai/gpt-4o".into(),
                context_length: Some(128_000),
            },
            OpenRouterModel {
                id: "other/x".into(),
                context_length: Some(8_000),
            },
        ];
        let m = pick_openrouter(&models, "openai/gpt-4o").unwrap();
        assert_eq!(m.context_length, Some(128_000));
    }

    #[test]
    fn anthropic_pick_prefix() {
        let models = vec![AnthropicModel {
            id: "claude-3-5-sonnet-20241022".into(),
            max_input_tokens: Some(200_000),
            max_tokens: Some(8192),
        }];
        let m = pick_anthropic(&models, "claude-3-5-sonnet").unwrap();
        assert_eq!(m.max_input_tokens, Some(200_000));
    }

    #[test]
    fn openai_parse_context_window_from_cached_json() {
        let v: serde_json::Value = serde_json::json!({
            "data": [
                { "id": "gpt-4o", "context_window": 128000 }
            ]
        });
        assert_eq!(openai_context_from_catalog(&v, "gpt-4o"), Some(128_000));
        assert_eq!(openai_context_from_catalog(&v, "gpt-4o-mini"), None);
    }

    #[test]
    fn openai_compatible_catalog_reads_context_length_and_skips_malformed_entries() {
        let v: serde_json::Value = serde_json::json!({
            "data": [
                { "name": "no id here", "context_length": 1 },
                { "id": "muse-spark-1-3-contributor:free", "context_length": 1048576 },
                { "id": "zero-window", "context_length": 0 }
            ]
        });
        assert_eq!(
            openai_context_from_catalog(&v, "muse-spark-1-3-contributor:free"),
            Some(1_048_576)
        );
        assert_eq!(openai_context_from_catalog(&v, "zero-window"), None);
    }
}

#[cfg(test)]
mod disk_cache_tests {
    use super::*;

    #[test]
    fn disk_cache_keeps_fresh_entries_and_drops_expired_ones() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("cache").join("model-limits.json");
        let key = "custom|https://kenari.id|m";
        let limits = ModelLimits {
            context_window: 1_000_000,
            max_output_tokens: 8192,
        };
        write_disk_cache(&path, key, &limits);
        let back = read_disk_cache(&path, key).expect("fresh entry");
        assert_eq!(back.context_window, 1_000_000);
        assert_eq!(back.max_output_tokens, 8192);
        assert!(read_disk_cache(&path, "other").is_none());

        // An entry older than the TTL is ignored.
        let mut map: BTreeMap<String, DiskEntry> =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("read")).expect("parse");
        map.get_mut(key).expect("entry").fetched_at = 0;
        std::fs::write(&path, serde_json::to_string(&map).expect("json")).expect("write");
        assert!(read_disk_cache(&path, key).is_none());
    }

    #[tokio::test]
    async fn a_cached_context_window_is_used_without_asking_the_provider() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("model-limits.json");
        let mut config = NcaConfig::default();
        config.provider.default = ProviderKind::Custom;
        config.provider.custom.base_url = "http://127.0.0.1:9".into();
        config.provider.custom.api_key = Some("test-key".into());
        let key = limits_cache_key(&config, "test-model");
        write_disk_cache(
            &path,
            &key,
            &ModelLimits {
                context_window: 777_000,
                max_output_tokens: 4096,
            },
        );
        // Nothing listens on port 9, so a network call would fall back to the static table.
        let limits = resolve_model_limits_in(&config, "test-model", Some(&path)).await;
        assert_eq!(limits.context_window, 777_000);
    }

    /// Serves every request with `status` and `body` after `delay`, and counts the requests.
    async fn model_list_server(
        status: &'static str,
        body: &'static str,
        delay: Duration,
    ) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let base = format!("http://{}", listener.local_addr().expect("address"));
        let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&requests);
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buffer = [0u8; 4096];
                    let _ = socket.read(&mut buffer).await;
                    tokio::time::sleep(delay).await;
                    let _ = socket
                        .write_all(
                            format!(
                                "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                                body.len()
                            )
                            .as_bytes(),
                        )
                        .await;
                });
            }
        });
        (base, requests)
    }

    #[tokio::test]
    async fn simultaneous_lookups_share_one_model_list_request() {
        let client = http_client().expect("client");
        for (status, body, found) in [
            (
                "200 OK",
                r#"{"data":[{"id":"m","context_length":1000}]}"#,
                true,
            ),
            ("500 Internal Server Error", "", false),
        ] {
            let (base, requests) = model_list_server(status, body, Duration::from_millis(50)).await;
            let (first, second) = tokio::join!(
                openai_catalog(&client, &base, "k"),
                openai_catalog(&client, &base, "k")
            );
            assert_eq!((first.is_some(), second.is_some()), (found, found));
            assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 1);
        }
    }

    #[tokio::test]
    async fn lookups_for_different_endpoints_do_not_block_each_other() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let client = http_client().expect("client");
        let body = r#"{"data":[{"id":"m","context_length":1000}]}"#;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let slow_base = format!("http://{}", listener.local_addr().expect("address"));
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut buffer = [0u8; 4096];
                let _ = socket.read(&mut buffer).await;
                let _ = entered_tx.send(());
                let _ = release_rx.await;
                let _ = socket
                    .write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                            body.len()
                        )
                        .as_bytes(),
                    )
                    .await;
            }
        });

        let (fast_base, _) = model_list_server("200 OK", body, Duration::ZERO).await;

        let slow = tokio::spawn({
            let client = http_client().expect("client");
            async move { openai_catalog(&client, &slow_base, "k").await }
        });
        entered_rx.await.expect("slow request started");
        let fast = tokio::time::timeout(
            Duration::from_secs(5),
            openai_catalog(&client, &fast_base, "k"),
        )
        .await
        .expect("fast endpoint blocked on unrelated slow lookup");
        assert!(fast.is_some());
        let _ = release_tx.send(());
        assert!(slow.await.expect("join").is_some());
    }

    #[tokio::test]
    async fn trustedrouter_models_are_read_without_the_key() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let base = format!("http://{}", listener.local_addr().expect("address"));
        let request = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut buffer = vec![0u8; 4096];
            let read = socket.read(&mut buffer).await.expect("read");
            let body = r#"{"data":[{"id":"z/two"},{"id":"a/one","context_length":64000}]}"#;
            let _ = socket
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await;
            String::from_utf8_lossy(&buffer[..read]).to_lowercase()
        });
        let mut config = NcaConfig::default();
        config.provider.default = ProviderKind::TrustedRouter;
        config.provider.trustedrouter.base_url = base;
        config.provider.trustedrouter.api_key = Some("secret-key".into());

        assert_eq!(
            fetch_provider_model_ids_live(&config).await,
            ["a/one", "z/two"]
        );
        // The server is gone after one answer, so the window comes from the same list.
        assert_eq!(query_provider_limits(&config, "a/one").await, Some(64_000));
        let request = request.await.expect("request");
        assert!(request.starts_with("get /v1/models?view=compact&output_modalities=text "));
        assert!(!request.contains("secret-key"));
    }

    #[test]
    fn catalog_lists_only_models_that_can_chat_with_tools() {
        let catalog = serde_json::json!({"data": [
            {"id": "deepseek-v4-1-flash", "endpoints": ["chat"], "tool_call": true},
            {"id": "lyria-3-5", "endpoints": ["music"]},
            {"id": "nano-banana-2", "endpoints": ["images"], "tool_call": false},
            {"id": "chat-without-tools", "endpoints": ["chat"], "tool_call": false},
            {"id": "gpt-4o"}
        ]});
        assert_eq!(chat_model_ids(&catalog), ["deepseek-v4-1-flash", "gpt-4o"]);
    }

    #[test]
    fn model_catalog_round_trips_through_the_disk_cache() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("cache").join("model-catalog.json");
        let ids = vec!["deepseek-v4-1-flash".to_string(), "minimax-m3".to_string()];
        assert!(read_catalog_disk(&path, "k").is_empty());
        write_catalog_disk(&path, "k", &ids);
        assert_eq!(read_catalog_disk(&path, "k"), ids);
        assert!(read_catalog_disk(&path, "other").is_empty());
    }

    #[test]
    fn disk_negative_entries_never_read_as_limits_and_expire() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("cache").join("model-limits.json");
        assert!(!read_disk_negative(&path, "k"));
        write_disk_negative(&path, "k");
        assert!(read_disk_negative(&path, "k"));
        assert!(read_disk_cache(&path, "k").is_none());

        // A positive write replaces the negative entry.
        write_disk_cache(
            &path,
            "k",
            &ModelLimits {
                context_window: 123_000,
                max_output_tokens: 1024,
            },
        );
        assert!(!read_disk_negative(&path, "k"));
        assert_eq!(
            read_disk_cache(&path, "k")
                .expect("fresh entry")
                .context_window,
            123_000
        );

        // An expired negative entry no longer suppresses lookups.
        write_disk_negative(&path, "stale");
        let mut map: BTreeMap<String, DiskEntry> =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("read")).expect("parse");
        map.get_mut("stale").expect("entry").fetched_at = 0;
        std::fs::write(&path, serde_json::to_string(&map).expect("json")).expect("write");
        assert!(!read_disk_negative(&path, "stale"));
    }

    fn custom_openai_config(base: String) -> NcaConfig {
        let mut config = NcaConfig::default();
        config.provider.default = ProviderKind::Custom;
        config.provider.custom.base_url = base;
        config.provider.custom.api_key = Some("test-key".into());
        config.provider.custom.compatibility = ProviderCompatibility::OpenAi;
        config
    }

    #[tokio::test]
    async fn initial_limits_never_wait_for_a_slow_provider() {
        // The provider takes 5s to answer; session creation must not wait.
        let (base, _requests) = model_list_server(
            "200 OK",
            r#"{"data":[{"id":"test-model","context_length":999000}]}"#,
            Duration::from_secs(5),
        )
        .await;
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("model-limits.json");
        let config = custom_openai_config(base);

        let started = Instant::now();
        let (limits, needs_lookup) = initial_model_limits_in(&config, "test-model", Some(&path));
        assert!(
            started.elapsed() < Duration::from_millis(100),
            "initial limits waited {:?}",
            started.elapsed()
        );
        assert!(needs_lookup, "a background lookup is still owed");
        // Built-in fallback for an unknown model.
        assert_eq!(limits.context_window, 200_000);
    }

    #[tokio::test]
    async fn resolve_returns_the_live_window_then_serves_it_from_disk() {
        let (base, requests) = model_list_server(
            "200 OK",
            r#"{"data":[{"id":"test-model","context_length":999000}]}"#,
            Duration::from_millis(50),
        )
        .await;
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("model-limits.json");
        let config = custom_openai_config(base);

        let limits = resolve_model_limits_in(&config, "test-model", Some(&path)).await;
        assert_eq!(limits.context_window, 999_000);

        let (initial, needs_lookup) = initial_model_limits_in(&config, "test-model", Some(&path));
        assert!(!needs_lookup);
        assert_eq!(initial.context_window, 999_000);
        assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_provider_with_no_window_is_only_asked_once() {
        let (base, requests) =
            model_list_server("500 Internal Server Error", "", Duration::ZERO).await;
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("model-limits.json");
        let config = custom_openai_config(base);

        let first = resolve_model_limits_in(&config, "test-model", Some(&path)).await;
        let second = resolve_model_limits_in(&config, "test-model", Some(&path)).await;
        assert_eq!(
            first.context_window,
            ModelLimits::for_model("test-model").context_window
        );
        assert_eq!(second.context_window, first.context_window);
        assert_eq!(
            requests.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the second resolve must use the negative cache, not the network"
        );

        let (_, needs_lookup) = initial_model_limits_in(&config, "test-model", Some(&path));
        assert!(!needs_lookup, "a remembered miss owes no background lookup");
    }
}
