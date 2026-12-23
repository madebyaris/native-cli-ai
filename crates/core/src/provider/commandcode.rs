//! Built-in Command Code (commandcode.ai) provider.
//!
//! Routes OpenAI/open/Gemini/Qwen models to `/chat/completions` and Claude models
//! to Anthropic `/messages`, enforces env-only `COMMAND_CODE_API_KEY`, caches
//! `403 MODEL_NOT_IN_PLAN` responses, applies safe reasoning defaults for models
//! like `Qwen/Qwen4-Max`, performs 400 parameter fallback, and sends an `nca`
//! User-Agent header to avoid Cloudflare error 1010.

use std::path::Path;

use nca_common::config::{CommandCodeConfig, NcaConfig};
use nca_common::message::Message;
use nca_common::secrets::{redact_env_secrets, redact_secrets};
use nca_common::tool::ToolDefinition;
use reqwest::StatusCode;
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderName, HeaderValue};
use serde_json::Value;

use super::anthropic_compat::{
    anthropic_request_body_with_options, map_provider_error as map_anthropic_error,
    spawn_anthropic_stream_with_meta,
};
use super::openai_compat::{
    map_provider_error as map_openai_error, map_send_error, openai_request_body_with_options,
    spawn_openai_stream_with_meta,
};
use super::param_fallback::{drop_param, select_param_to_drop};
use super::plan_cache::{PlanBlockedCache, detect_model_not_in_plan};
use super::{ChatOptions, Provider, ProviderClient, ProviderError, SendRequest, StreamChunk};

/// Default `max_tokens` floor for reasoning-heavy models like `Qwen/Qwen4-Max`.
pub const REASONING_DEFAULT_MAX_TOKENS: u32 = 12_000;
/// Default `reasoning_effort` for reasoning-heavy models when none is specified.
pub const REASONING_DEFAULT_EFFORT: &str = "low";

/// Returns `true` when `model` should be routed to the Anthropic `/messages` endpoint.
pub fn is_anthropic_endpoint_model(model: &str) -> bool {
    let m = model.trim().to_ascii_lowercase();
    m.starts_with("claude") || m.starts_with("anthropic/claude") || m.contains("/claude")
}

/// Returns `true` for reasoning-heavy models (e.g. `Qwen/Qwen4-Max`) that can exhaust
/// small output budgets on chain-of-thought and return empty replies unless given
/// a higher `max_tokens` and `reasoning_effort: "low"`.
pub fn is_reasoning_heavy_model(model: &str) -> bool {
    let m = model.trim().to_ascii_lowercase();
    m.contains("qwen4-max")
        || m.contains("qwen/qwen4")
        || m.contains("qwen-4-max")
        || m.contains("qwq")
        || m.contains("deepseek-r1")
}

/// Resolve the `/chat/completions` URL for a Command Code base URL.
pub fn chat_completions_endpoint(base_url: &str) -> String {
    let base = base_url.trim_end_matches('/');
    if base.ends_with("/v1") {
        format!("{base}/chat/completions")
    } else {
        format!("{base}/v1/chat/completions")
    }
}

/// Resolve the Anthropic `/messages` URL for a Command Code base URL.
pub fn messages_endpoint(base_url: &str) -> String {
    let base = base_url.trim_end_matches('/');
    if base.ends_with("/v1") {
        format!("{base}/messages")
    } else {
        format!("{base}/v1/messages")
    }
}

/// Resolve the `/models` discovery URL for a Command Code base URL.
pub fn models_endpoint(base_url: &str) -> String {
    let base = base_url.trim_end_matches('/');
    if base.ends_with("/v1") {
        format!("{base}/models")
    } else {
        format!("{base}/v1/models")
    }
}

pub struct CommandCodeProvider {
    client: ProviderClient,
    config: CommandCodeConfig,
    /// Kept in memory only for request headers and error redaction; never serialized or logged.
    api_key: String,
    max_tokens: u32,
    plan_cache: Option<PlanBlockedCache>,
}

impl CommandCodeProvider {
    pub fn from_config(config: &NcaConfig) -> Result<Self, ProviderError> {
        let cc = config.provider.commandcode.clone();
        let api_key = cc.resolve_api_key().ok_or_else(|| {
            ProviderError::Configuration(format!(
                "missing Command Code API key; export {}=... (Command Code keys are environment-only and never stored in config)",
                cc.api_key_env
            ))
        })?;
        Self::with_api_key(
            cc,
            api_key,
            config.model.max_tokens,
            PlanBlockedCache::default_location(),
        )
    }

    /// Construct a provider directly with an explicit key and plan cache (used internally and in tests).
    pub fn with_api_key(
        config: CommandCodeConfig,
        api_key: String,
        max_tokens: u32,
        plan_cache: Option<PlanBlockedCache>,
    ) -> Result<Self, ProviderError> {
        if api_key.trim().is_empty() {
            return Err(ProviderError::Configuration(format!(
                "missing Command Code API key; export {}=...",
                config.api_key_env
            )));
        }

        let mut headers = HeaderMap::new();
        headers.insert(
            AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {api_key}")).map_err(|_| {
                ProviderError::Configuration(
                    "failed to build Command Code authorization header (invalid characters in key)"
                        .into(),
                )
            })?,
        );
        for (name, value) in &config.extra_headers {
            let header_name = HeaderName::from_bytes(name.as_bytes()).map_err(|err| {
                ProviderError::Configuration(format!(
                    "invalid Command Code header name '{name}': {err}"
                ))
            })?;
            let header_val = HeaderValue::from_str(value).map_err(|err| {
                ProviderError::Configuration(format!(
                    "invalid Command Code header value for '{name}': {err}"
                ))
            })?;
            headers.insert(header_name, header_val);
        }

        let client = ProviderClient::new(headers);

        Ok(Self {
            client,
            config,
            api_key,
            max_tokens,
            plan_cache,
        })
    }

    fn redact(&self, text: &str) -> String {
        let step1 = redact_secrets(text, std::slice::from_ref(&self.api_key));
        redact_env_secrets(&step1)
    }

    fn redact_error(&self, err: ProviderError) -> ProviderError {
        match err {
            ProviderError::Configuration(m) => ProviderError::Configuration(self.redact(&m)),
            ProviderError::RequestFailed(m) => ProviderError::RequestFailed(self.redact(&m)),
            ProviderError::AuthError(m) => ProviderError::AuthError(self.redact(&m)),
            ProviderError::PlanBlocked { model, message } => ProviderError::PlanBlocked {
                model,
                message: self.redact(&message),
            },
            ProviderError::RateLimited { retry_after_ms } => {
                ProviderError::RateLimited { retry_after_ms }
            }
            ProviderError::Transient(m) => ProviderError::Transient(self.redact(&m)),
            ProviderError::ModelNotFound(m) => ProviderError::ModelNotFound(self.redact(&m)),
            ProviderError::Other(m) => ProviderError::Other(self.redact(&m)),
        }
    }

    fn resolve_options(
        &self,
        model: &str,
        options: &ChatOptions,
        is_anthropic: bool,
    ) -> ChatOptions {
        let heavy_reasoning = is_reasoning_heavy_model(model);
        let max_tokens = options.max_tokens.unwrap_or_else(|| {
            if heavy_reasoning {
                self.max_tokens.max(REASONING_DEFAULT_MAX_TOKENS)
            } else {
                self.max_tokens
            }
        });
        let reasoning_effort = if is_anthropic {
            None
        } else {
            options
                .reasoning_effort
                .clone()
                .or_else(|| self.config.reasoning_effort.clone())
                .or_else(|| heavy_reasoning.then(|| REASONING_DEFAULT_EFFORT.to_string()))
        };

        ChatOptions {
            max_tokens: Some(max_tokens),
            temperature: options.temperature.or(self.config.temperature),
            top_p: options.top_p.or(self.config.top_p),
            reasoning_effort,
            extra_headers: options.extra_headers.clone(),
        }
    }

    async fn send_with_fallback(
        &self,
        url: &str,
        mut body: Value,
        model: &str,
        is_anthropic: bool,
        extra_headers: &std::collections::BTreeMap<String, String>,
    ) -> Result<(reqwest::Response, Vec<String>), ProviderError> {
        let mut dropped_params = Vec::new();

        loop {
            let mut req = self.client.post_json(url, &body, extra_headers)?;
            if is_anthropic {
                for (name, value) in [
                    ("x-api-key", self.api_key.as_str()),
                    ("anthropic-version", "2023-06-01"),
                ] {
                    let overridden = extra_headers
                        .keys()
                        .chain(self.config.extra_headers.keys())
                        .any(|extra| extra.eq_ignore_ascii_case(name));
                    if !overridden {
                        req = req.header(name, value);
                    }
                }
            }

            let response = req
                .send_trusted()
                .await
                .map_err(|err| self.redact_error(map_send_error(err)))?;
            let status = response.status();
            if status.is_success() {
                if let Some(cache) = &self.plan_cache {
                    cache.clear_model("commandcode", &self.config.base_url, model);
                }
                return Ok((response, dropped_params));
            }

            let headers = response.headers().clone();
            let raw_body = response.text().await.unwrap_or_default();
            let safe_body = self.redact(&raw_body);

            // Check 403 MODEL_NOT_IN_PLAN and cache the blocked model.
            if let Some(reason) = detect_model_not_in_plan(status, &safe_body) {
                if let Some(cache) = &self.plan_cache {
                    cache.record_blocked("commandcode", &self.config.base_url, model, &reason);
                }
                return Err(ProviderError::PlanBlocked {
                    model: model.to_string(),
                    message: reason,
                });
            }

            // Check 400 parameter rejection -> drop the unsupported parameter and retry.
            if status == StatusCode::BAD_REQUEST
                && let Some(param) = select_param_to_drop(&safe_body, &body)
                && drop_param(&mut body, param)
            {
                tracing::debug!(
                    model = %model,
                    dropped_param = param,
                    "Command Code returned 400 for parameter; dropping and retrying"
                );
                dropped_params.push(param.to_string());
                continue;
            }

            let mapped = if is_anthropic {
                map_anthropic_error(status, &headers, safe_body)
            } else {
                map_openai_error(status, &headers, safe_body)
            };
            return Err(self.redact_error(mapped));
        }
    }

    async fn chat_anthropic(
        &self,
        messages: &[Message],
        tools: &[ToolDefinition],
        model: &str,
        workspace_root: &Path,
        options: &ChatOptions,
    ) -> Result<tokio::sync::mpsc::Receiver<StreamChunk>, ProviderError> {
        let effective = self.resolve_options(model, options, true);
        let body = anthropic_request_body_with_options(
            messages,
            tools,
            model,
            self.max_tokens,
            &effective,
            workspace_root,
        )?;
        let url = messages_endpoint(&self.config.base_url);
        let (response, dropped) = self
            .send_with_fallback(&url, body, model, true, &effective.extra_headers)
            .await?;
        Ok(spawn_anthropic_stream_with_meta(
            response,
            "commandcode",
            dropped,
        ))
    }

    async fn chat_openai(
        &self,
        messages: &[Message],
        tools: &[ToolDefinition],
        model: &str,
        workspace_root: &Path,
        options: &ChatOptions,
    ) -> Result<tokio::sync::mpsc::Receiver<StreamChunk>, ProviderError> {
        let effective = self.resolve_options(model, options, false);
        let body = openai_request_body_with_options(
            messages,
            tools,
            model,
            self.max_tokens,
            &effective,
            workspace_root,
        )?;
        let url = chat_completions_endpoint(&self.config.base_url);
        match self
            .send_with_fallback(&url, body, model, false, &effective.extra_headers)
            .await
        {
            Ok((response, dropped)) => Ok(spawn_openai_stream_with_meta(
                response,
                "commandcode",
                dropped,
            )),
            Err(ProviderError::RequestFailed(ref msg)) if msg.contains("/messages") => {
                // Command Code explicitly redirected this model to `/messages`.
                tracing::debug!(
                    model = %model,
                    "Command Code indicated model requires /messages; rerouting"
                );
                self.chat_anthropic(messages, tools, model, workspace_root, options)
                    .await
            }
            Err(err) => Err(err),
        }
    }
}

#[async_trait::async_trait]
impl Provider for CommandCodeProvider {
    async fn chat(
        &self,
        messages: &[Message],
        tools: &[ToolDefinition],
        model: &str,
        workspace_root: &Path,
    ) -> Result<tokio::sync::mpsc::Receiver<StreamChunk>, ProviderError> {
        self.chat_with_options(
            messages,
            tools,
            model,
            workspace_root,
            &ChatOptions::default(),
        )
        .await
    }

    async fn chat_with_options(
        &self,
        messages: &[Message],
        tools: &[ToolDefinition],
        model: &str,
        workspace_root: &Path,
        options: &ChatOptions,
    ) -> Result<tokio::sync::mpsc::Receiver<StreamChunk>, ProviderError> {
        let model = if model.trim().is_empty() {
            self.config.model.as_str()
        } else {
            model.trim()
        };

        if is_anthropic_endpoint_model(model) {
            self.chat_anthropic(messages, tools, model, workspace_root, options)
                .await
        } else {
            self.chat_openai(messages, tools, model, workspace_root, options)
                .await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::test_support::{MockHttpResponse, collect_chunks, spawn_sequence_server};
    use tempfile::tempdir;

    fn test_provider(base_url: String, cache_dir: &Path) -> CommandCodeProvider {
        let config = CommandCodeConfig {
            base_url: format!("{base_url}/provider/v1"),
            ..Default::default()
        };
        CommandCodeProvider::with_api_key(
            config,
            "cmd_test_secret_token_999".into(),
            8192,
            Some(PlanBlockedCache::new(cache_dir.join("plan-blocked.json"))),
        )
        .expect("provider")
    }

    #[test]
    fn endpoint_helpers_normalize_with_and_without_v1() {
        assert_eq!(
            chat_completions_endpoint("https://api.commandcode.ai/provider/v1"),
            "https://api.commandcode.ai/provider/v1/chat/completions"
        );
        assert_eq!(
            messages_endpoint("https://api.commandcode.ai/provider/v1/"),
            "https://api.commandcode.ai/provider/v1/messages"
        );
        assert_eq!(
            models_endpoint("https://api.commandcode.ai/provider"),
            "https://api.commandcode.ai/provider/v1/models"
        );
    }

    #[test]
    fn model_routing_and_reasoning_detection() {
        assert!(is_anthropic_endpoint_model("claude-sonnet-4-6"));
        assert!(is_anthropic_endpoint_model("anthropic/claude-opus-5-5"));
        assert!(!is_anthropic_endpoint_model("google/gemini-3.8-flash"));
        assert!(!is_anthropic_endpoint_model("Qwen/Qwen4-Max"));

        assert!(is_reasoning_heavy_model("Qwen/Qwen4-Max"));
        assert!(is_reasoning_heavy_model("qwen/qwen4-max"));
        assert!(!is_reasoning_heavy_model("google/gemini-3.8-flash"));
    }

    #[tokio::test]
    async fn routes_claude_models_to_messages_endpoint_and_sends_nca_user_agent() {
        let tmp = tempdir().expect("tempdir");
        let sse = concat!(
            "event: message_start\n",
            "data: {\"message\":{\"usage\":{\"input_tokens\":10}}}\n\n",
            "event: content_block_delta\n",
            "data: {\"delta\":{\"type\":\"text_delta\",\"text\":\"Hello from Claude\"}}\n\n",
            "event: message_delta\n",
            "data: {\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":4}}\n\n"
        );
        let (base_url, captured) = spawn_sequence_server(vec![MockHttpResponse::sse(200, sse)]);
        let provider = test_provider(base_url, tmp.path());

        let stream = provider
            .chat(
                &[Message::user("hi")],
                &[],
                "claude-sonnet-4-6",
                Path::new("."),
            )
            .await
            .expect("claude chat");
        let chunks = collect_chunks(stream).await;
        assert!(
            chunks
                .iter()
                .any(|c| matches!(c, StreamChunk::TextDelta(t) if t == "Hello from Claude"))
        );

        let reqs = captured.lock().expect("lock");
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].url, "/provider/v1/messages");
        assert_eq!(
            reqs[0].header("x-api-key"),
            Some("cmd_test_secret_token_999")
        );
        assert_eq!(
            reqs[0].header("authorization"),
            Some("Bearer cmd_test_secret_token_999")
        );
        assert!(
            reqs[0]
                .header("user-agent")
                .is_some_and(|ua| ua.starts_with("nca/")),
            "expected nca/ User-Agent, got {:?}",
            reqs[0].header("user-agent")
        );
    }

    #[tokio::test]
    async fn applies_qwen4_max_reasoning_defaults_and_routes_to_chat_completions() {
        let tmp = tempdir().expect("tempdir");
        let sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"Qwen answer\"},\"index\":0,\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":5,\"completion_tokens_details\":{\"reasoning_tokens\":3}}}\n\n",
            "data: [DONE]\n\n"
        );
        let (base_url, captured) = spawn_sequence_server(vec![MockHttpResponse::sse(200, sse)]);
        let provider = test_provider(base_url, tmp.path());

        let stream = provider
            .chat(
                &[Message::user("hi")],
                &[],
                "Qwen/Qwen4-Max",
                Path::new("."),
            )
            .await
            .expect("qwen chat");
        let chunks = collect_chunks(stream).await;
        assert!(
            chunks
                .iter()
                .any(|c| matches!(c, StreamChunk::TextDelta(t) if t == "Qwen answer"))
        );
        assert!(chunks.iter().any(|c| matches!(
            c,
            StreamChunk::UsageMeta {
                reasoning_tokens: 3,
                ..
            }
        )));

        let reqs = captured.lock().expect("lock");
        assert_eq!(reqs[0].url, "/provider/v1/chat/completions");
        let body = reqs[0].json_body();
        assert_eq!(body["max_tokens"], REASONING_DEFAULT_MAX_TOKENS);
        assert_eq!(body["reasoning_effort"], "low");
    }

    #[tokio::test]
    async fn handles_403_model_not_in_plan_and_caches_blocked_model() {
        let tmp = tempdir().expect("tempdir");
        let err_body = r#"{"type":"error","error":{"type":"permission_error","message":"MODEL_NOT_IN_PLAN: google/gemini-4-neon requires Pro plan"}}"#;
        let (base_url, _) = spawn_sequence_server(vec![MockHttpResponse::json(403, err_body)]);
        let provider = test_provider(base_url.clone(), tmp.path());

        let err = provider
            .chat(
                &[Message::user("hi")],
                &[],
                "google/gemini-4-neon",
                Path::new("."),
            )
            .await
            .expect_err("should fail with PlanBlocked");

        assert!(
            matches!(err, ProviderError::PlanBlocked { ref model, .. } if model == "google/gemini-4-neon"),
            "unexpected error: {err:?}"
        );
        assert!(!err.is_retryable());
        assert!(
            err.to_string()
                .contains("not included in your current plan")
        );

        let cache = PlanBlockedCache::new(tmp.path().join("plan-blocked.json"));
        let entry = cache
            .get_blocked(
                "commandcode",
                &format!("{base_url}/provider/v1"),
                "google/gemini-4-neon",
            )
            .expect("model should be cached as blocked");
        assert!(entry.reason.contains("MODEL_NOT_IN_PLAN"));
    }

    #[tokio::test]
    async fn drops_rejected_parameters_on_400_and_retries() {
        let tmp = tempdir().expect("tempdir");
        let err_effort = r#"{"error":{"message":"Unsupported parameter: reasoning_effort","param":"reasoning_effort"}}"#;
        let err_top_p = r#"{"error":{"message":"Unsupported parameter: top_p","param":"top_p"}}"#;
        let ok_sse = "data: {\"choices\":[{\"delta\":{\"content\":\"Recovered\"},\"index\":0,\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
        let (base_url, captured) = spawn_sequence_server(vec![
            MockHttpResponse::json(400, err_effort),
            MockHttpResponse::json(400, err_top_p),
            MockHttpResponse::sse(200, ok_sse),
        ]);
        let provider = test_provider(base_url, tmp.path());

        let opts = ChatOptions {
            max_tokens: Some(4096),
            temperature: Some(0.5),
            top_p: Some(0.9),
            reasoning_effort: Some("low".into()),
            ..Default::default()
        };
        let stream = provider
            .chat_with_options(
                &[Message::user("hi")],
                &[],
                "google/gemini-3.8-flash",
                Path::new("."),
                &opts,
            )
            .await
            .expect("should recover after dropping params");
        let chunks = collect_chunks(stream).await;
        assert!(
            chunks
                .iter()
                .any(|c| matches!(c, StreamChunk::TextDelta(t) if t == "Recovered"))
        );
        assert!(chunks.iter().any(|c| matches!(
            c,
            StreamChunk::UsageMeta { dropped_params, .. }
                if dropped_params == &["reasoning_effort", "top_p"]
        )));

        let reqs = captured.lock().expect("lock");
        assert_eq!(reqs.len(), 3);
        let b0 = reqs[0].json_body();
        let b1 = reqs[1].json_body();
        let b2 = reqs[2].json_body();
        assert!(b0.get("reasoning_effort").is_some());
        assert!(b0.get("top_p").is_some());
        assert!(b1.get("reasoning_effort").is_none());
        assert!(b1.get("top_p").is_some());
        assert!(b2.get("reasoning_effort").is_none());
        assert!(b2.get("top_p").is_none());
        assert_eq!(b2["temperature"], 0.5);
    }

    #[tokio::test]
    async fn redacts_api_key_from_provider_error_bodies() {
        let tmp = tempdir().expect("tempdir");
        let leaky_body =
            r#"{"error":{"message":"invalid bearer token cmd_test_secret_token_999 rejected"}}"#;
        let (base_url, _) = spawn_sequence_server(vec![MockHttpResponse::json(401, leaky_body)]);
        let provider = test_provider(base_url, tmp.path());

        let err = provider
            .chat(
                &[Message::user("hi")],
                &[],
                "google/gemini-3.8-flash",
                Path::new("."),
            )
            .await
            .expect_err("401 should fail");

        let rendered = err.to_string();
        assert!(
            !rendered.contains("cmd_test_secret_token_999"),
            "key leaked in error: {rendered}"
        );
        assert!(
            rendered.contains("[REDACTED]"),
            "expected [REDACTED] in {rendered}"
        );
    }
}
