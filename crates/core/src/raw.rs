//! Raw completion runner for prompt testing, copy sweeps, and structured evals.
//!
//! Sends only the caller's messages (and optional `--system`) with no agent system prompt,
//! no workspace context injection, and no tool definitions. Supports:
//! - OpenAI-style payload JSON files (`-p payload.json`)
//! - Parameter overrides (`--max-tokens`, `--reasoning-effort`, `--temperature`, `--top-p`)
//! - Repeatable `-m <model>` with `--out <dir>` writing one file per model
//! - Automatic one-shot retry with doubled `max_tokens` on empty reply or `finish_reason=length`
//! - Bounded 429 / 5xx transient backoff honoring `Retry-After`
//! - Append-only JSONL call logging (`--log`) with token counts, latency, retries, and USD cost
//! - Cumulative `--max-cost <usd>` spending cap

use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chrono::Utc;
use nca_common::config::ProviderKind;
use nca_common::message::{ContentPart, Message, MessageContent, Role};
use nca_common::pricing::ModelPricing;
use nca_common::secrets::redact_env_secrets;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::cost::{TokenUsage, estimate_call_cost_usd, price_for_provider};
use crate::provider::commandcode::is_reasoning_heavy_model;
use crate::provider::{ChatOptions, Provider, ProviderError, StreamChunk, retry_delay};

const DEFAULT_TRANSIENT_ATTEMPTS: u32 = 4;
const DEFAULT_RETRY_BASE_DELAY: Duration = Duration::from_secs(1);
const MAX_DOUBLED_TOKENS: u32 = 131_072;

#[derive(Debug, thiserror::Error)]
pub enum RawError {
    #[error("{0}")]
    InvalidInput(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("serialization error: {0}")]
    Json(#[from] serde_json::Error),
}

/// Parsed payload from `-p payload.json`.
#[derive(Debug, Clone, Default)]
pub struct RawPayload {
    pub system: Option<String>,
    pub messages: Vec<Message>,
    pub model: Option<String>,
    pub max_tokens: Option<u32>,
    pub temperature: Option<f32>,
    pub top_p: Option<f32>,
    pub reasoning_effort: Option<String>,
}

/// Configuration for a raw completion run across one or more models.
#[derive(Debug, Clone)]
pub struct RawRunConfig {
    pub provider_kind: ProviderKind,
    pub models: Vec<String>,
    pub messages: Vec<Message>,
    pub default_max_tokens: u32,
    pub options: ChatOptions,
    pub out_dir: Option<PathBuf>,
    pub log_path: Option<PathBuf>,
    pub max_cost_usd: Option<f64>,
    pub price_overrides: BTreeMap<String, ModelPricing>,
    pub workspace_root: PathBuf,
    pub retry_base_delay: Duration,
    pub max_transient_attempts: u32,
}

impl RawRunConfig {
    pub fn new(
        provider_kind: ProviderKind,
        models: Vec<String>,
        messages: Vec<Message>,
        default_max_tokens: u32,
    ) -> Self {
        Self {
            provider_kind,
            models,
            messages,
            default_max_tokens,
            options: ChatOptions::default(),
            out_dir: None,
            log_path: None,
            max_cost_usd: None,
            price_overrides: BTreeMap::new(),
            workspace_root: PathBuf::from("."),
            retry_base_delay: DEFAULT_RETRY_BASE_DELAY,
            max_transient_attempts: DEFAULT_TRANSIENT_ATTEMPTS,
        }
    }
}

/// Outcome of a single model invocation in raw mode.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RawCallRecord {
    pub timestamp: String,
    pub provider: String,
    pub model: String,
    pub status: String,
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub cache_write_input_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finish_reason: Option<String>,
    pub latency_ms: u64,
    pub retries: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dropped_params: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    pub cost_source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Complete output of a raw completion run across all requested models.
#[derive(Debug, Clone)]
pub struct RawModelResult {
    pub record: RawCallRecord,
    pub text: String,
}

#[derive(Debug, Clone)]
pub struct RawRunSummary {
    pub results: Vec<RawModelResult>,
    pub total_cost_usd: f64,
    pub budget_exceeded: bool,
}

impl RawRunSummary {
    pub fn has_failures(&self) -> bool {
        self.budget_exceeded || self.results.iter().any(|r| r.record.status != "ok")
    }
}

/// Resolve `--system <file|text>`: reads file contents if `value` points to an existing file,
/// otherwise returns `value` verbatim as inline system prompt text.
pub fn resolve_system_arg(value: &str) -> Result<String, RawError> {
    let candidate = Path::new(value);
    if candidate.is_file() {
        let text = std::fs::read_to_string(candidate).map_err(|err| {
            RawError::InvalidInput(format!(
                "failed to read --system file {}: {err}",
                candidate.display()
            ))
        })?;
        Ok(text)
    } else {
        Ok(value.to_string())
    }
}

/// Load and parse an OpenAI-style JSON payload file (`-p payload.json`).
///
/// Accepts either:
/// - An object with `"messages": [...]` and optional `"system"`, `"model"`,
///   `"max_tokens"`, `"temperature"`, `"top_p"`, `"reasoning_effort"`
/// - A bare JSON array of message objects `[{\"role\": \"user\", \"content\": \"...\"}]`
pub fn load_payload_file(path: &Path) -> Result<RawPayload, RawError> {
    let raw = std::fs::read_to_string(path).map_err(|err| {
        RawError::InvalidInput(format!(
            "failed to read payload file {}: {err}",
            path.display()
        ))
    })?;
    parse_payload_json(&raw)
}

pub fn parse_payload_json(json_text: &str) -> Result<RawPayload, RawError> {
    let value: Value = serde_json::from_str(json_text)
        .map_err(|err| RawError::InvalidInput(format!("invalid payload JSON: {err}")))?;

    if let Some(arr) = value.as_array() {
        let messages = parse_messages_array(arr)?;
        return Ok(RawPayload {
            messages,
            ..Default::default()
        });
    }

    let obj = value.as_object().ok_or_else(|| {
        RawError::InvalidInput(
            "payload JSON must be an object with `messages` or a JSON array of messages".into(),
        )
    })?;

    let system = obj.get("system").and_then(|v| v.as_str()).map(String::from);

    let messages_val = obj
        .get("messages")
        .and_then(|v| v.as_array())
        .ok_or_else(|| {
            RawError::InvalidInput("payload JSON object is missing a `messages` array".into())
        })?;
    let mut messages = parse_messages_array(messages_val)?;
    if let Some(ref sys) = system
        && !messages.iter().any(|m| m.role == Role::System)
    {
        messages.insert(0, Message::system(sys.clone()));
    }

    let model = obj.get("model").and_then(|v| v.as_str()).map(String::from);
    let max_tokens = obj
        .get("max_tokens")
        .and_then(|v| v.as_u64())
        .map(|n| n as u32);
    let temperature = obj
        .get("temperature")
        .and_then(|v| v.as_f64())
        .map(|n| n as f32);
    let top_p = obj.get("top_p").and_then(|v| v.as_f64()).map(|n| n as f32);
    let reasoning_effort = obj
        .get("reasoning_effort")
        .and_then(|v| v.as_str())
        .map(String::from);

    Ok(RawPayload {
        system,
        messages,
        model,
        max_tokens,
        temperature,
        top_p,
        reasoning_effort,
    })
}

fn parse_messages_array(arr: &[Value]) -> Result<Vec<Message>, RawError> {
    let mut out = Vec::with_capacity(arr.len());
    for (idx, item) in arr.iter().enumerate() {
        let obj = item
            .as_object()
            .ok_or_else(|| RawError::InvalidInput(format!("messages[{idx}] must be an object")))?;
        let role_str = obj.get("role").and_then(|v| v.as_str()).ok_or_else(|| {
            RawError::InvalidInput(format!("messages[{idx}] is missing string `role`"))
        })?;
        let role = match role_str.to_ascii_lowercase().as_str() {
            "system" | "developer" => Role::System,
            "user" => Role::User,
            "assistant" => Role::Assistant,
            "tool" => Role::Tool,
            other => {
                return Err(RawError::InvalidInput(format!(
                    "messages[{idx}] has unsupported role `{other}`"
                )));
            }
        };

        let content_val = obj.get("content").ok_or_else(|| {
            RawError::InvalidInput(format!("messages[{idx}] is missing `content`"))
        })?;
        let content = parse_message_content(content_val, idx)?;
        out.push(Message {
            role,
            content,
            tool_call_id: obj
                .get("tool_call_id")
                .and_then(|v| v.as_str())
                .map(String::from),
            tool_calls: None,
            reasoning_content: obj
                .get("reasoning_content")
                .and_then(|v| v.as_str())
                .map(String::from),
        });
    }
    Ok(out)
}

fn parse_message_content(val: &Value, idx: usize) -> Result<MessageContent, RawError> {
    if let Some(s) = val.as_str() {
        return Ok(MessageContent::Text(s.to_string()));
    }
    if let Some(parts) = val.as_array() {
        let mut parsed = Vec::with_capacity(parts.len());
        for part in parts {
            let ptype = part.get("type").and_then(|v| v.as_str()).unwrap_or("");
            match ptype {
                "text" => {
                    let text = part
                        .get("text")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    parsed.push(ContentPart::Text { text });
                }
                "image_url" => {
                    let url = part
                        .get("image_url")
                        .and_then(|u| u.get("url").or(Some(u)))
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .unwrap_or("");
                    let lower = url.to_ascii_lowercase();
                    if !(lower.starts_with("http://")
                        || lower.starts_with("https://")
                        || lower.starts_with("data:"))
                    {
                        return Err(RawError::InvalidInput(format!(
                            "messages[{idx}] image_url must be an http://, https://, or data: URL"
                        )));
                    }
                    parsed.push(ContentPart::ImageUrl {
                        url: url.to_string(),
                    });
                }
                _ => {
                    if let Some(text) = part.get("text").and_then(|v| v.as_str()) {
                        parsed.push(ContentPart::Text {
                            text: text.to_string(),
                        });
                    }
                }
            }
        }
        return Ok(MessageContent::Parts(parsed));
    }
    Err(RawError::InvalidInput(format!(
        "messages[{idx}].content must be a string or array of content parts"
    )))
}

/// Apply an explicit `--system` string to a message list (replacing an existing leading system
/// message if present, or inserting at index 0).
pub fn apply_system_message(messages: &mut Vec<Message>, system_text: String) {
    if let Some(first) = messages.first_mut()
        && first.role == Role::System
    {
        first.content = MessageContent::Text(system_text);
    } else {
        messages.insert(0, Message::system(system_text));
    }
}

/// Convert a model identifier like `google/gemini-3.8-flash` or `Qwen/Qwen4-Max` into a safe
/// single filename (`google__gemini-3.8-flash.md`).
pub fn sanitize_model_filename(model: &str) -> String {
    let mut out = String::with_capacity(model.len() + 3);
    for ch in model.trim().chars() {
        match ch {
            '/' | '\\' => out.push_str("__"),
            'a'..='z' | 'A'..='Z' | '0'..='9' | '.' | '-' | '_' => out.push(ch),
            _ => out.push('_'),
        }
    }
    let cleaned = out.trim_matches('.').to_string();
    let base = if cleaned.is_empty() {
        "model".to_string()
    } else {
        cleaned
    };
    format!("{base}.md")
}

fn estimate_prompt_tokens(messages: &[Message]) -> u64 {
    let chars: usize = messages
        .iter()
        .map(|m| m.content.to_summary_text().len())
        .sum();
    (chars / 4).max(1) as u64
}

fn effective_initial_max_tokens(
    provider_kind: ProviderKind,
    model: &str,
    options: &ChatOptions,
    default_max_tokens: u32,
) -> u32 {
    if let Some(explicit) = options.max_tokens {
        return explicit;
    }
    if provider_kind == ProviderKind::CommandCode && is_reasoning_heavy_model(model) {
        return default_max_tokens.max(crate::provider::commandcode::REASONING_DEFAULT_MAX_TOKENS);
    }
    default_max_tokens
}

fn is_length_finish(reason: Option<&str>) -> bool {
    matches!(reason, Some("length") | Some("max_tokens"))
}

struct AttemptOutput {
    text: String,
    input_tokens: u64,
    cached_input_tokens: u64,
    cache_write_input_tokens: u64,
    output_tokens: u64,
    reasoning_tokens: u64,
    api_cost_usd: Option<f64>,
    dropped_params: Vec<String>,
    finish_reason: Option<String>,
    failure: Option<String>,
    transient_retries: u32,
}

async fn execute_single_attempt(
    provider: &dyn Provider,
    messages: &[Message],
    model: &str,
    workspace_root: &Path,
    options: &ChatOptions,
    retry_base_delay: Duration,
    max_transient_attempts: u32,
) -> Result<AttemptOutput, ProviderError> {
    let mut attempt = 1_u32;
    let mut transient_retries = 0_u32;

    loop {
        let stream_res = provider
            .chat_with_options(messages, &[], model, workspace_root, options)
            .await;

        let err: ProviderError = match stream_res {
            Ok(mut stream) => {
                let mut acc = AttemptOutput {
                    text: String::new(),
                    input_tokens: 0,
                    cached_input_tokens: 0,
                    cache_write_input_tokens: 0,
                    output_tokens: 0,
                    reasoning_tokens: 0,
                    api_cost_usd: None,
                    dropped_params: Vec::new(),
                    finish_reason: None,
                    failure: None,
                    transient_retries,
                };
                while let Some(chunk) = stream.recv().await {
                    match chunk {
                        StreamChunk::TextDelta(delta) => acc.text.push_str(&delta),
                        StreamChunk::ReasoningDelta(_) => {}
                        StreamChunk::ToolUse(_) | StreamChunk::InvalidToolUse { .. } => {}
                        StreamChunk::Usage {
                            input_tokens,
                            cached_input_tokens,
                            cache_write_input_tokens,
                            output_tokens,
                        } => {
                            acc.input_tokens = input_tokens;
                            acc.cached_input_tokens = cached_input_tokens;
                            acc.cache_write_input_tokens = cache_write_input_tokens;
                            acc.output_tokens = output_tokens;
                        }
                        StreamChunk::UsageMeta {
                            reasoning_tokens,
                            api_cost_usd,
                            dropped_params,
                        } => {
                            if reasoning_tokens > 0 {
                                acc.reasoning_tokens = reasoning_tokens;
                            }
                            if api_cost_usd.is_some() {
                                acc.api_cost_usd = api_cost_usd;
                            }
                            if !dropped_params.is_empty() {
                                acc.dropped_params = dropped_params;
                            }
                        }
                        StreamChunk::Finish { reason } => acc.finish_reason = Some(reason),
                        StreamChunk::Failed(msg) => acc.failure = Some(msg),
                        StreamChunk::Done => break,
                    }
                }
                match acc.failure.clone() {
                    None => return Ok(acc),
                    Some(msg) if !acc.text.is_empty() => {
                        return Err(ProviderError::RequestFailed(format!(
                            "stream interrupted after partial output: {msg}"
                        )));
                    }
                    Some(msg) => ProviderError::Transient(format!("stream interrupted: {msg}")),
                }
            }
            Err(err) => err,
        };
        if !err.is_retryable() || attempt >= max_transient_attempts {
            return Err(err);
        }
        let delay = retry_delay(retry_base_delay, &err, attempt);
        transient_retries += 1;
        tokio::time::sleep(delay).await;
        attempt += 1;
    }
}

fn compute_attempt_cost(
    attempt: &AttemptOutput,
    provider_kind: ProviderKind,
    model: &str,
    overrides: &BTreeMap<String, ModelPricing>,
) -> (Option<f64>, &'static str) {
    if let Some(api_cost) = attempt.api_cost_usd {
        return (Some(api_cost), "api");
    }
    let price = price_for_provider(Some(provider_kind), model, overrides);
    if let Some(p) = price {
        let usage = TokenUsage {
            input: attempt.input_tokens,
            cached_input: attempt.cached_input_tokens,
            cache_write_input: attempt.cache_write_input_tokens,
            output: attempt.output_tokens,
        };
        (Some(estimate_call_cost_usd(usage, &p)), "estimated")
    } else {
        (None, "unknown")
    }
}

fn append_jsonl_record(path: &Path, record: &RawCallRecord) -> Result<(), RawError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    let line = serde_json::to_string(record)?;
    writeln!(file, "{line}")?;
    Ok(())
}

/// Run raw completions across all models in `cfg.models`.
pub async fn run_raw_completions(
    provider: &dyn Provider,
    cfg: &RawRunConfig,
) -> Result<RawRunSummary, RawError> {
    if cfg.models.is_empty() {
        return Err(RawError::InvalidInput(
            "no model specified for raw completion".into(),
        ));
    }
    if cfg.messages.is_empty() {
        return Err(RawError::InvalidInput(
            "no prompt or payload messages provided for raw completion".into(),
        ));
    }
    if let Some(dir) = &cfg.out_dir {
        std::fs::create_dir_all(dir)?;
    }

    let estimated_input = estimate_prompt_tokens(&cfg.messages);
    let mut total_cost_usd = 0.0_f64;
    let mut budget_exceeded = false;
    let mut results = Vec::with_capacity(cfg.models.len());

    for model in &cfg.models {
        let started = Instant::now();
        let timestamp = Utc::now().to_rfc3339();
        let initial_max = effective_initial_max_tokens(
            cfg.provider_kind,
            model,
            &cfg.options,
            cfg.default_max_tokens,
        );

        // Check cumulative --max-cost cap before sending this model's request
        // (estimated input cost + worst-case output cost using max_tokens).
        if let Some(limit) = cfg.max_cost_usd {
            let estimated_call_cost =
                price_for_provider(Some(cfg.provider_kind), model, &cfg.price_overrides)
                    .map(|p| {
                        estimate_call_cost_usd(
                            TokenUsage {
                                input: estimated_input,
                                cached_input: 0,
                                cache_write_input: 0,
                                output: u64::from(initial_max),
                            },
                            &p,
                        )
                    })
                    .unwrap_or(0.0);

            if total_cost_usd >= limit || (total_cost_usd + estimated_call_cost) > limit {
                budget_exceeded = true;
                let record = RawCallRecord {
                    timestamp,
                    provider: cfg.provider_kind.cli_name().to_string(),
                    model: model.clone(),
                    status: "budget_exceeded".into(),
                    input_tokens: 0,
                    cached_input_tokens: 0,
                    cache_write_input_tokens: 0,
                    output_tokens: 0,
                    reasoning_tokens: 0,
                    finish_reason: None,
                    latency_ms: 0,
                    retries: 0,
                    retry_reason: None,
                    dropped_params: Vec::new(),
                    cost_usd: Some(0.0),
                    cost_source: "estimated".into(),
                    output_file: None,
                    error: Some(format!(
                        "stopped before calling `{model}`: spent ${total_cost_usd:.4} plus estimated call cost ${estimated_call_cost:.4} (input~{estimated_input}, max_tokens={initial_max}) exceeds --max-cost ${limit:.4}"
                    )),
                };
                if let Some(log_path) = &cfg.log_path {
                    append_jsonl_record(log_path, &record)?;
                }
                results.push(RawModelResult {
                    record,
                    text: String::new(),
                });
                break;
            }
        }

        let mut call_opts = cfg.options.clone();
        call_opts.max_tokens = Some(initial_max);

        let first = execute_single_attempt(
            provider,
            &cfg.messages,
            model,
            &cfg.workspace_root,
            &call_opts,
            cfg.retry_base_delay,
            cfg.max_transient_attempts,
        )
        .await;

        let mut total_input = 0_u64;
        let mut total_cached = 0_u64;
        let mut total_cache_write = 0_u64;
        let mut total_output = 0_u64;
        let mut total_reasoning = 0_u64;
        let mut total_transient_retries = 0_u32;
        let mut dropped_params: Vec<String> = Vec::new();
        let mut call_cost_sum: Option<f64> = None;
        let mut cost_source = "unknown".to_string();

        let record_and_text = match first {
            Err(err) => {
                let status = if matches!(err, ProviderError::PlanBlocked { .. }) {
                    "plan_blocked"
                } else {
                    "error"
                };
                let safe_err = redact_env_secrets(&err.to_string());
                let record = RawCallRecord {
                    timestamp,
                    provider: cfg.provider_kind.cli_name().to_string(),
                    model: model.clone(),
                    status: status.into(),
                    input_tokens: 0,
                    cached_input_tokens: 0,
                    cache_write_input_tokens: 0,
                    output_tokens: 0,
                    reasoning_tokens: 0,
                    finish_reason: None,
                    latency_ms: started.elapsed().as_millis() as u64,
                    retries: 0,
                    retry_reason: None,
                    dropped_params: Vec::new(),
                    cost_usd: None,
                    cost_source: "unknown".into(),
                    output_file: None,
                    error: Some(safe_err),
                };
                RawModelResult {
                    record,
                    text: String::new(),
                }
            }
            Ok(first_out) => {
                total_input += first_out.input_tokens;
                total_cached += first_out.cached_input_tokens;
                total_cache_write += first_out.cache_write_input_tokens;
                total_output += first_out.output_tokens;
                total_reasoning += first_out.reasoning_tokens;
                total_transient_retries += first_out.transient_retries;
                for p in &first_out.dropped_params {
                    if !dropped_params.contains(p) {
                        dropped_params.push(p.clone());
                    }
                }
                let (c1, src1) = compute_attempt_cost(
                    &first_out,
                    cfg.provider_kind,
                    model,
                    &cfg.price_overrides,
                );
                if let Some(c) = c1 {
                    call_cost_sum = Some(call_cost_sum.unwrap_or(0.0) + c);
                    total_cost_usd += c;
                    cost_source = src1.to_string();
                }

                let empty_reply = first_out.text.trim().is_empty();
                let length_cutoff = is_length_finish(first_out.finish_reason.as_deref());
                let needs_retry = empty_reply || length_cutoff;

                let mut final_text = first_out.text;
                let mut final_finish = first_out.finish_reason;
                let mut retries = 0_u32;
                let mut retry_reason: Option<String> = None;
                let mut final_error: Option<String> = None;
                let mut final_status = "ok".to_string();

                if needs_retry {
                    let reason = if empty_reply && length_cutoff {
                        "empty_and_length"
                    } else if length_cutoff {
                        "finish_reason_length"
                    } else {
                        "empty_reply"
                    };

                    // Respect --max-cost before spending on a retry (include doubled max_tokens output estimate).
                    let doubled = initial_max.saturating_mul(2).min(MAX_DOUBLED_TOKENS);
                    let retry_estimated_cost =
                        price_for_provider(Some(cfg.provider_kind), model, &cfg.price_overrides)
                            .map(|p| {
                                estimate_call_cost_usd(
                                    TokenUsage {
                                        input: estimated_input,
                                        cached_input: 0,
                                        cache_write_input: 0,
                                        output: u64::from(doubled),
                                    },
                                    &p,
                                )
                            })
                            .unwrap_or(0.0);
                    let budget_blocks_retry = cfg.max_cost_usd.is_some_and(|limit| {
                        total_cost_usd >= limit || (total_cost_usd + retry_estimated_cost) > limit
                    });

                    if budget_blocks_retry {
                        budget_exceeded = true;
                        final_status = "budget_exceeded".into();
                        final_error = Some(format!(
                            "needed retry ({reason}) for `{model}` but spent ${total_cost_usd:.4} plus estimated retry cost ${retry_estimated_cost:.4} (max_tokens={doubled}) exceeds --max-cost"
                        ));
                    } else {
                        retries = 1;
                        retry_reason = Some(reason.to_string());
                        let mut retry_opts = call_opts.clone();
                        retry_opts.max_tokens = Some(doubled);

                        match execute_single_attempt(
                            provider,
                            &cfg.messages,
                            model,
                            &cfg.workspace_root,
                            &retry_opts,
                            cfg.retry_base_delay,
                            cfg.max_transient_attempts,
                        )
                        .await
                        {
                            Ok(second_out) => {
                                total_input += second_out.input_tokens;
                                total_cached += second_out.cached_input_tokens;
                                total_cache_write += second_out.cache_write_input_tokens;
                                total_output += second_out.output_tokens;
                                total_reasoning += second_out.reasoning_tokens;
                                total_transient_retries += second_out.transient_retries;
                                for p in &second_out.dropped_params {
                                    if !dropped_params.contains(p) {
                                        dropped_params.push(p.clone());
                                    }
                                }
                                let (c2, src2) = compute_attempt_cost(
                                    &second_out,
                                    cfg.provider_kind,
                                    model,
                                    &cfg.price_overrides,
                                );
                                if let Some(c) = c2 {
                                    call_cost_sum = Some(call_cost_sum.unwrap_or(0.0) + c);
                                    total_cost_usd += c;
                                    if cost_source == "unknown" {
                                        cost_source = src2.to_string();
                                    }
                                }
                                final_text = second_out.text;
                                final_finish = second_out.finish_reason;
                                if final_text.trim().is_empty()
                                    || is_length_finish(final_finish.as_deref())
                                {
                                    final_status = "truncated".into();
                                    final_error = Some(if final_text.trim().is_empty() {
                                        format!(
                                            "provider returned empty response for `{model}` after retry with max_tokens={doubled} (finish_reason={:?})",
                                            final_finish
                                        )
                                    } else {
                                        format!(
                                            "provider response for `{model}` remained truncated (finish_reason={:?}) after retry with max_tokens={doubled}",
                                            final_finish
                                        )
                                    });
                                }
                            }
                            Err(err) => {
                                final_status = if matches!(err, ProviderError::PlanBlocked { .. }) {
                                    "plan_blocked".into()
                                } else {
                                    "error".into()
                                };
                                final_error = Some(redact_env_secrets(&err.to_string()));
                            }
                        }
                    }
                }

                let mut output_file = None;
                if final_status == "ok"
                    && let Some(dir) = &cfg.out_dir
                {
                    let filename = sanitize_model_filename(model);
                    let path = dir.join(filename);
                    std::fs::write(&path, &final_text)?;
                    output_file = Some(path.display().to_string());
                }

                let _ = total_transient_retries;
                let record = RawCallRecord {
                    timestamp,
                    provider: cfg.provider_kind.cli_name().to_string(),
                    model: model.clone(),
                    status: final_status,
                    input_tokens: total_input,
                    cached_input_tokens: total_cached,
                    cache_write_input_tokens: total_cache_write,
                    output_tokens: total_output,
                    reasoning_tokens: total_reasoning,
                    finish_reason: final_finish,
                    latency_ms: started.elapsed().as_millis() as u64,
                    retries,
                    retry_reason,
                    dropped_params,
                    cost_usd: call_cost_sum,
                    cost_source,
                    output_file,
                    error: final_error,
                };
                RawModelResult {
                    record,
                    text: final_text,
                }
            }
        };

        if let Some(log_path) = &cfg.log_path {
            append_jsonl_record(log_path, &record_and_text.record)?;
        }
        results.push(record_and_text);
        if budget_exceeded {
            break;
        }
    }

    Ok(RawRunSummary {
        results,
        total_cost_usd,
        budget_exceeded,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::commandcode::CommandCodeProvider;
    use crate::provider::plan_cache::PlanBlockedCache;
    use crate::provider::test_support::{MockHttpResponse, spawn_sequence_server};
    use nca_common::config::CommandCodeConfig;
    use tempfile::tempdir;

    fn mock_cc_provider(base_url: String, tmp: &Path) -> CommandCodeProvider {
        let cc = CommandCodeConfig {
            base_url: format!("{base_url}/provider/v1"),
            ..Default::default()
        };
        CommandCodeProvider::with_api_key(
            cc,
            "cmd_raw_secret_key_777".into(),
            2048,
            Some(PlanBlockedCache::new(tmp.join("plan-cache.json"))),
        )
        .expect("provider")
    }

    #[test]
    fn parses_openai_payload_and_bare_array_and_applies_system() {
        let json = r#"{
            "system": "System from payload",
            "messages": [
                {"role": "user", "content": "Hello"},
                {"role": "assistant", "content": [{"type": "text", "text": "Hi"}]},
                {"role": "user", "content": "Write copy"}
            ],
            "max_tokens": 4096,
            "temperature": 0.4,
            "top_p": 0.9,
            "reasoning_effort": "low"
        }"#;
        let payload = parse_payload_json(json).expect("parse payload");
        assert_eq!(payload.messages.len(), 4);
        assert_eq!(payload.messages[0].role, Role::System);
        assert_eq!(payload.max_tokens, Some(4096));
        assert_eq!(payload.reasoning_effort.as_deref(), Some("low"));

        let mut msgs = payload.messages;
        apply_system_message(&mut msgs, "Overridden system".into());
        assert_eq!(msgs.len(), 4);
        assert_eq!(msgs[0].content.to_summary_text(), "Overridden system");

        let bare = r#"[{"role":"user","content":"Only user"}]"#;
        let p2 = parse_payload_json(bare).expect("parse bare array");
        assert_eq!(p2.messages.len(), 1);
    }

    #[test]
    fn sanitizes_model_filenames_safely() {
        assert_eq!(
            sanitize_model_filename("google/gemini-3.8-flash"),
            "google__gemini-3.8-flash.md"
        );
        assert_eq!(
            sanitize_model_filename("Qwen/Qwen4-Max"),
            "Qwen__Qwen4-Max.md"
        );
        assert_eq!(
            sanitize_model_filename("vendor/model:free"),
            "vendor__model_free.md"
        );
    }

    #[tokio::test]
    async fn raw_mode_sends_no_agent_system_prompt_or_tools_and_retries_empty_reply_once() {
        let tmp = tempdir().expect("tempdir");
        let empty_sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"thinking...\"},\"index\":0,\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":20,\"completion_tokens\":50}}\n\n",
            "data: [DONE]\n\n"
        );
        let ok_sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"Final headline\"},\"index\":0,\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":20,\"completion_tokens\":10}}\n\n",
            "data: [DONE]\n\n"
        );
        let (base_url, captured) = spawn_sequence_server(vec![
            MockHttpResponse::sse(200, empty_sse),
            MockHttpResponse::sse(200, ok_sse),
        ]);
        let provider = mock_cc_provider(base_url, tmp.path());

        let mut cfg = RawRunConfig::new(
            ProviderKind::CommandCode,
            vec!["google/gemini-3.8-flash".into()],
            vec![Message::user("Write one headline")],
            2048,
        );
        cfg.options.max_tokens = Some(1000);
        cfg.retry_base_delay = Duration::from_millis(1);

        let summary = run_raw_completions(&provider, &cfg).await.expect("raw run");
        assert!(!summary.has_failures());
        assert_eq!(summary.results[0].text, "Final headline");
        assert_eq!(summary.results[0].record.retries, 1);
        assert_eq!(
            summary.results[0].record.retry_reason.as_deref(),
            Some("empty_reply")
        );

        let reqs = captured.lock().expect("lock");
        assert_eq!(reqs.len(), 2);
        let b0 = reqs[0].json_body();
        let b1 = reqs[1].json_body();
        // Exactly 1 user message, no injected system prompt, no tools!
        assert_eq!(b0["messages"].as_array().unwrap().len(), 1);
        assert_eq!(b0["messages"][0]["role"], "user");
        assert!(b0.get("tools").is_none());
        assert_eq!(b0["max_tokens"], 1000);
        assert_eq!(b1["max_tokens"], 2000);
    }

    #[tokio::test]
    async fn raw_mode_retries_finish_reason_length_once_with_doubled_max_tokens() {
        let tmp = tempdir().expect("tempdir");
        let truncated_sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"Halfway cut\"},\"index\":0,\"finish_reason\":\"length\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":30,\"completion_tokens\":500}}\n\n",
            "data: [DONE]\n\n"
        );
        let complete_sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"Complete answer\"},\"index\":0,\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":30,\"completion_tokens\":620}}\n\n",
            "data: [DONE]\n\n"
        );
        let (base_url, captured) = spawn_sequence_server(vec![
            MockHttpResponse::sse(200, truncated_sse),
            MockHttpResponse::sse(200, complete_sse),
        ]);
        let provider = mock_cc_provider(base_url, tmp.path());

        let mut cfg = RawRunConfig::new(
            ProviderKind::CommandCode,
            vec!["google/gemini-3.8-flash".into()],
            vec![Message::user("Explain rust lifetimes")],
            1024,
        );
        cfg.options.max_tokens = Some(500);
        cfg.retry_base_delay = Duration::from_millis(1);

        let summary = run_raw_completions(&provider, &cfg).await.expect("raw run");
        assert!(!summary.has_failures());
        assert_eq!(summary.results[0].text, "Complete answer");
        assert_eq!(summary.results[0].record.retries, 1);
        assert_eq!(
            summary.results[0].record.retry_reason.as_deref(),
            Some("finish_reason_length")
        );
        assert_eq!(summary.results[0].record.input_tokens, 60);
        assert_eq!(summary.results[0].record.output_tokens, 1120);

        let reqs = captured.lock().expect("lock");
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0].json_body()["max_tokens"], 500);
        assert_eq!(reqs[1].json_body()["max_tokens"], 1000);
    }

    #[tokio::test]
    async fn raw_mode_fails_loudly_if_retry_is_still_empty() {
        let tmp = tempdir().expect("tempdir");
        let empty = "data: {\"choices\":[{\"delta\":{},\"index\":0,\"finish_reason\":\"length\"}]}\n\ndata: [DONE]\n\n";
        let (base_url, captured) = spawn_sequence_server(vec![
            MockHttpResponse::sse(200, empty),
            MockHttpResponse::sse(200, empty),
        ]);
        let provider = mock_cc_provider(base_url, tmp.path());

        let mut cfg = RawRunConfig::new(
            ProviderKind::CommandCode,
            vec!["google/gemini-3.8-flash".into()],
            vec![Message::user("hi")],
            1024,
        );
        cfg.retry_base_delay = Duration::from_millis(1);

        let summary = run_raw_completions(&provider, &cfg).await.expect("raw run");
        assert!(summary.has_failures());
        assert_eq!(summary.results[0].record.status, "truncated");
        assert!(
            summary.results[0]
                .record
                .error
                .as_deref()
                .unwrap_or("")
                .contains("empty response")
        );
        // Must retry at most once (2 total requests).
        assert_eq!(captured.lock().expect("lock").len(), 2);
    }

    #[tokio::test]
    async fn raw_mode_multi_model_writes_out_dir_and_jsonl_log_with_cost_and_honors_max_cost() {
        let tmp = tempdir().expect("tempdir");
        let out_dir = tmp.path().join("results");
        let log_file = tmp.path().join("calls.jsonl");

        let sse1 = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"Gemini copy\"},\"index\":0,\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":100000,\"completion_tokens\":20000,\"cost\":0.30}}\n\n",
            "data: [DONE]\n\n"
        );
        let sse2 = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"Qwen copy\"},\"index\":0,\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":1000,\"completion_tokens\":500}}\n\n",
            "data: [DONE]\n\n"
        );
        let (base_url, captured) = spawn_sequence_server(vec![
            MockHttpResponse::sse(200, sse1),
            MockHttpResponse::sse(200, sse2),
        ]);
        let provider = mock_cc_provider(base_url, tmp.path());

        let mut cfg = RawRunConfig::new(
            ProviderKind::CommandCode,
            vec![
                "google/gemini-3.8-flash".into(),
                "Qwen/Qwen4-Max".into(),
                "deepseek-v4.1-flash".into(),
            ],
            vec![Message::system("Be concise."), Message::user("Pitch")],
            4096,
        );
        cfg.out_dir = Some(out_dir.clone());
        cfg.log_path = Some(log_file.clone());
        cfg.max_cost_usd = Some(0.25); // Model 1 costs $0.30 -> stops before model 2!
        cfg.retry_base_delay = Duration::from_millis(1);

        let summary = run_raw_completions(&provider, &cfg).await.expect("raw run");
        assert!(summary.budget_exceeded);
        assert!(summary.has_failures());
        assert_eq!(captured.lock().expect("lock").len(), 1);
        assert_eq!(
            std::fs::read_to_string(out_dir.join("google__gemini-3.8-flash.md")).expect("file"),
            "Gemini copy"
        );
        assert!(!out_dir.join("Qwen__Qwen4-Max.md").exists());

        let log_lines: Vec<String> = std::fs::read_to_string(&log_file)
            .expect("log")
            .lines()
            .map(String::from)
            .collect();
        assert_eq!(log_lines.len(), 2);
        let first: RawCallRecord = serde_json::from_str(&log_lines[0]).expect("line 0");
        assert_eq!(first.status, "ok");
        assert_eq!(first.cost_usd, Some(0.30));
        assert_eq!(first.cost_source, "api");
        let second: RawCallRecord = serde_json::from_str(&log_lines[1]).expect("line 1");
        assert_eq!(second.status, "budget_exceeded");
    }

    #[tokio::test]
    async fn raw_mode_retries_429_with_retry_after_and_redacts_errors_in_log() {
        let tmp = tempdir().expect("tempdir");
        let log_file = tmp.path().join("calls.jsonl");
        let ok_sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"After backoff\"},\"index\":0,\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":50}}\n\n",
            "data: [DONE]\n\n"
        );
        let leaky_401 = r#"{"error":{"message":"bad key cmd_raw_secret_key_777"}}"#;
        let (base_url, captured) = spawn_sequence_server(vec![
            MockHttpResponse::json(429, "rate limited").with_header("Retry-After", "0"),
            MockHttpResponse::sse(200, ok_sse),
            MockHttpResponse::json(401, leaky_401),
        ]);
        let provider = mock_cc_provider(base_url, tmp.path());

        let mut cfg = RawRunConfig::new(
            ProviderKind::CommandCode,
            vec!["google/gemini-3.8-flash".into(), "Qwen/Qwen4-Max".into()],
            vec![Message::user("hi")],
            4096,
        );
        cfg.log_path = Some(log_file.clone());
        cfg.retry_base_delay = Duration::from_millis(1);

        let summary = run_raw_completions(&provider, &cfg).await.expect("raw run");
        assert_eq!(summary.results[0].record.status, "ok");
        assert_eq!(summary.results[0].text, "After backoff");
        assert_eq!(summary.results[1].record.status, "error");
        assert_eq!(captured.lock().expect("lock").len(), 3);

        let log_text = std::fs::read_to_string(&log_file).expect("read log");
        assert!(
            !log_text.contains("cmd_raw_secret_key_777"),
            "secret leaked into JSONL log: {log_text}"
        );
        assert!(log_text.contains("[REDACTED]"));
    }

    #[tokio::test]
    async fn raw_mode_marks_truncated_when_still_length_after_retry_and_logs_it() {
        let tmp = tempdir().expect("tempdir");
        let log_file = tmp.path().join("calls.jsonl");
        let cut1 = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"Part 1...\"},\"index\":0,\"finish_reason\":\"length\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":25,\"completion_tokens\":500}}\n\n",
            "data: [DONE]\n\n"
        );
        let cut2 = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"Part 1 + Part 2...\"},\"index\":0,\"finish_reason\":\"length\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":25,\"completion_tokens\":1000}}\n\n",
            "data: [DONE]\n\n"
        );
        let (base_url, captured) = spawn_sequence_server(vec![
            MockHttpResponse::sse(200, cut1),
            MockHttpResponse::sse(200, cut2),
        ]);
        let provider = mock_cc_provider(base_url, tmp.path());

        let mut cfg = RawRunConfig::new(
            ProviderKind::CommandCode,
            vec!["google/gemini-3.8-flash".into()],
            vec![Message::user("Write a huge essay")],
            500,
        );
        cfg.options.max_tokens = Some(500);
        cfg.log_path = Some(log_file.clone());
        cfg.retry_base_delay = Duration::from_millis(1);

        let summary = run_raw_completions(&provider, &cfg).await.expect("raw run");
        assert!(summary.has_failures());
        assert_eq!(summary.results[0].record.status, "truncated");
        assert_eq!(summary.results[0].record.retries, 1);
        assert_eq!(
            summary.results[0].record.finish_reason.as_deref(),
            Some("length")
        );
        assert!(
            summary.results[0]
                .record
                .error
                .as_deref()
                .unwrap_or("")
                .contains("remained truncated")
        );
        assert_eq!(captured.lock().expect("lock").len(), 2);

        let log_lines: Vec<String> = std::fs::read_to_string(&log_file)
            .expect("read log")
            .lines()
            .map(String::from)
            .collect();
        assert_eq!(log_lines.len(), 1);
        let rec: RawCallRecord = serde_json::from_str(&log_lines[0]).expect("parse log line");
        assert_eq!(rec.status, "truncated");
        assert_eq!(rec.finish_reason.as_deref(), Some("length"));
    }

    #[tokio::test]
    async fn raw_mode_max_cost_preflight_includes_output_token_estimate() {
        let tmp = tempdir().expect("tempdir");
        let log_file = tmp.path().join("calls.jsonl");
        let ok_sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"Should never run\"},\"index\":0,\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n"
        );
        let (base_url, captured) = spawn_sequence_server(vec![MockHttpResponse::sse(200, ok_sse)]);
        let provider = mock_cc_provider(base_url, tmp.path());

        // google/gemini-3.8-flash is $1.50/M input and $7.50/M output.
        // Tiny prompt input cost is ~$0.000002, but 10,000 max_tokens output is $0.075 > $0.05 cap.
        let mut cfg = RawRunConfig::new(
            ProviderKind::CommandCode,
            vec!["google/gemini-3.8-flash".into()],
            vec![Message::user("hi")],
            10_000,
        );
        cfg.options.max_tokens = Some(10_000);
        cfg.max_cost_usd = Some(0.05);
        cfg.log_path = Some(log_file.clone());
        cfg.retry_base_delay = Duration::from_millis(1);

        let summary = run_raw_completions(&provider, &cfg).await.expect("raw run");
        assert!(summary.budget_exceeded);
        assert!(summary.has_failures());
        assert_eq!(captured.lock().expect("lock").len(), 0);
        assert_eq!(summary.results[0].record.status, "budget_exceeded");
        assert!(
            summary.results[0]
                .record
                .error
                .as_deref()
                .unwrap_or("")
                .contains("max_tokens=10000")
        );

        let log_line = std::fs::read_to_string(&log_file).expect("read log");
        let rec: RawCallRecord = serde_json::from_str(log_line.trim()).expect("parse log");
        assert_eq!(rec.status, "budget_exceeded");
    }

    #[tokio::test]
    async fn raw_mode_image_url_passes_http_and_data_urls_through_without_reading_disk() {
        let tmp = tempdir().expect("tempdir");
        let payload_json = r#"{
            "messages": [
                {
                    "role": "user",
                    "content": [
                        {"type": "text", "text": "Compare these images"},
                        {"type": "image_url", "image_url": {"url": "https://example.com/chart.png"}},
                        {"type": "image_url", "image_url": {"url": "data:image/png;base64,iVBORw0KGgo="}}
                    ]
                }
            ]
        }"#;
        let payload = parse_payload_json(payload_json).expect("parse image_url payload");

        // Local paths must never be accepted as image_url.
        let bad_payload = r#"{"messages":[{"role":"user","content":[{"type":"image_url","image_url":{"url":"/etc/passwd"}}]}]}"#;
        assert!(parse_payload_json(bad_payload).is_err());

        let openai_sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"OpenAI saw URLs\"},\"index\":0,\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n"
        );
        let anthropic_sse = concat!(
            "event: message_start\n",
            "data: {\"message\":{\"usage\":{\"input_tokens\":10}}}\n\n",
            "event: content_block_delta\n",
            "data: {\"delta\":{\"type\":\"text_delta\",\"text\":\"Claude saw URLs\"}}\n\n",
            "event: message_delta\n",
            "data: {\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":4}}\n\n"
        );
        let (base_url, captured) = spawn_sequence_server(vec![
            MockHttpResponse::sse(200, openai_sse),
            MockHttpResponse::sse(200, anthropic_sse),
        ]);
        let provider = mock_cc_provider(base_url, tmp.path());

        let mut cfg = RawRunConfig::new(
            ProviderKind::CommandCode,
            vec!["google/gemini-3.8-flash".into(), "claude-sonnet-4-6".into()],
            payload.messages,
            1024,
        );
        // Point workspace_root to a non-existent directory so any local fs::read would fail.
        cfg.workspace_root = tmp.path().join("does-not-exist");
        cfg.retry_base_delay = Duration::from_millis(1);

        let summary = run_raw_completions(&provider, &cfg).await.expect("raw run");
        assert!(!summary.has_failures());
        assert_eq!(summary.results[0].text, "OpenAI saw URLs");
        assert_eq!(summary.results[1].text, "Claude saw URLs");

        let reqs = captured.lock().expect("lock");
        assert_eq!(reqs.len(), 2);

        let openai_content = &reqs[0].json_body()["messages"][0]["content"];
        assert_eq!(
            openai_content[1]["image_url"]["url"],
            "https://example.com/chart.png"
        );
        assert_eq!(
            openai_content[2]["image_url"]["url"],
            "data:image/png;base64,iVBORw0KGgo="
        );

        let anthropic_content = &reqs[1].json_body()["messages"][0]["content"];
        assert_eq!(anthropic_content[1]["source"]["type"], "url");
        assert_eq!(
            anthropic_content[1]["source"]["url"],
            "https://example.com/chart.png"
        );
        assert_eq!(anthropic_content[2]["source"]["type"], "base64");
        assert_eq!(anthropic_content[2]["source"]["media_type"], "image/png");
        assert_eq!(anthropic_content[2]["source"]["data"], "iVBORw0KGgo=");
    }
}
