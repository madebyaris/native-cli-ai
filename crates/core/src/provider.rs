pub mod alibaba;
pub mod anthropic;
pub mod anthropic_compat;
pub mod commandcode;
pub mod custom;
pub mod factory;
pub mod minimax;
pub mod minimax_vlm;
pub mod openai;
pub mod openai_compat;
pub mod openrouter;
pub mod param_fallback;
pub mod plan_cache;
mod sse;
#[cfg(test)]
pub mod test_support;
pub mod trustedrouter;
pub mod validate;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::OnceLock;
use std::time::Duration;

use async_trait::async_trait;
use nca_common::message::Message;
use nca_common::tool::{ToolCall, ToolDefinition};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};

/// Default HTTP User-Agent sent by all nca provider requests.
/// Gateways behind Cloudflare can block default client User-Agents with error 1010.
pub const NCA_USER_AGENT: &str = concat!(
    "nca/",
    env!("CARGO_PKG_VERSION"),
    " (+https://github.com/madebyaris/native-cli-ai)"
);

/// Per-call request overrides (used by raw mode, retries, and provider-specific defaults).
#[derive(Debug, Clone, Default)]
pub struct ChatOptions {
    pub max_tokens: Option<u32>,
    pub temperature: Option<f32>,
    pub top_p: Option<f32>,
    pub reasoning_effort: Option<String>,
    pub extra_headers: BTreeMap<String, String>,
}

/// A streamed chunk from the provider.
#[derive(Debug, Clone)]
pub enum StreamChunk {
    TextDelta(String),
    /// Model reasoning text. Kept out of the transcript; replayed to providers that require it.
    ReasoningDelta(String),
    ToolUse(ToolCall),
    /// A tool call whose arguments were not valid JSON. Reported back to the model as a tool error.
    InvalidToolUse {
        call_id: String,
        name: String,
        raw_arguments: String,
        error: String,
    },
    /// Token counts for the call. `input_tokens` is the whole prompt, so the cached and
    /// cache-written parts are subsets of it.
    Usage {
        input_tokens: u64,
        /// Prompt tokens served from the provider's cache.
        cached_input_tokens: u64,
        /// Prompt tokens written to the provider's cache (Anthropic bills these separately).
        cache_write_input_tokens: u64,
        output_tokens: u64,
    },
    /// Supplementary usage and request metadata (reasoning tokens, API-reported cost, dropped params).
    UsageMeta {
        reasoning_tokens: u64,
        api_cost_usd: Option<f64>,
        dropped_params: Vec<String>,
    },
    /// Why the model stopped, normalized to `stop`, `length`, or `tool_calls` where possible.
    Finish {
        reason: String,
    },
    /// The stream failed. Partial output must not be treated as a completed answer.
    Failed(String),
    Done,
}

/// Abstraction over LLM providers (Anthropic, OpenAI, Gemini, etc.).
#[async_trait]
pub trait Provider: Send + Sync {
    /// Rewrite conversation history before an HTTP request (e.g. MiniMax `coding_plan/vlm` for images).
    /// Default: no-op.
    async fn prepare_messages_for_request(
        &self,
        _messages: &mut Vec<Message>,
        _workspace_root: &Path,
    ) -> Result<(), ProviderError> {
        Ok(())
    }

    /// Send a conversation and receive a streaming response.
    ///
    /// `workspace_root` is used to resolve on-disk image paths embedded in user messages.
    async fn chat(
        &self,
        messages: &[Message],
        tools: &[ToolDefinition],
        model: &str,
        workspace_root: &Path,
    ) -> Result<tokio::sync::mpsc::Receiver<StreamChunk>, ProviderError>;

    /// Send a conversation with explicit per-call options (`max_tokens`, `temperature`, `top_p`,
    /// `reasoning_effort`, extra headers). Defaults to [`Self::chat`].
    async fn chat_with_options(
        &self,
        messages: &[Message],
        tools: &[ToolDefinition],
        model: &str,
        workspace_root: &Path,
        _options: &ChatOptions,
    ) -> Result<tokio::sync::mpsc::Receiver<StreamChunk>, ProviderError> {
        self.chat(messages, tools, model, workspace_root).await
    }
}

/// Backstops for stalled endpoints. Cancelling a turn works without them; these stop a dead
/// connection from holding the request open forever. The read limit is between bytes, not total,
/// so long streams are fine.
pub const PROVIDER_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
pub const PROVIDER_READ_TIMEOUT: Duration = Duration::from_secs(300);

/// Maximum backoff wait between provider retries.
pub const MAX_RETRY_DELAY: Duration = Duration::from_secs(30);

/// HTTP client builder shared by all providers, with connect/read limits and nca User-Agent.
pub fn client_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .connect_timeout(PROVIDER_CONNECT_TIMEOUT)
        .read_timeout(PROVIDER_READ_TIMEOUT)
        .user_agent(NCA_USER_AGENT)
        .tls_built_in_native_certs(false)
}

static SHARED_CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
static SYSTEM_ROOTS_CLIENT: OnceLock<reqwest::Client> = OnceLock::new();

/// The HTTP client every provider, web tool, and model lookup shares. It is built on first use,
/// and sharing it also shares the connection pool.
///
/// Send its requests with [`SendRequest::send_trusted`], which adds the operating system's certificates when a
/// server needs them.
pub fn shared_client() -> Result<reqwest::Client, ProviderError> {
    if let Some(client) = SYSTEM_ROOTS_CLIENT.get() {
        return Ok(client.clone());
    }
    get_or_build(&SHARED_CLIENT, client_builder())
        .map_err(|err| ProviderError::Configuration(format!("failed to build HTTP client: {err}")))
}

fn get_or_build(
    slot: &OnceLock<reqwest::Client>,
    builder: reqwest::ClientBuilder,
) -> reqwest::Result<reqwest::Client> {
    if let Some(client) = slot.get() {
        return Ok(client.clone());
    }
    let client = builder.build()?;
    Ok(slot.get_or_init(|| client).clone())
}

/// How requests made from [`shared_client`] are sent.
#[async_trait]
pub trait SendRequest {
    /// Send the request, trusting the operating system's certificates if the server needs them.
    ///
    /// The built-in root certificates cover public servers. A company proxy or private server
    /// signs with a CA that only the operating system knows, so an unknown issuer retries once
    /// with those certificates, and later requests start with them. Loading them for everyone
    /// would cost about 85 ms of CPU and 4 MB on macOS.
    async fn send_trusted(self) -> reqwest::Result<reqwest::Response>;
}

#[async_trait]
impl SendRequest for reqwest::RequestBuilder {
    async fn send_trusted(self) -> reqwest::Result<reqwest::Response> {
        let (client, request) = self.build_split();
        let request = request?;
        let retry = request.try_clone();
        match (client.execute(request).await, retry) {
            (Err(err), Some(retry)) if is_unknown_issuer(&err) => {
                let builder = client_builder().tls_built_in_native_certs(true);
                get_or_build(&SYSTEM_ROOTS_CLIENT, builder)?
                    .execute(retry)
                    .await
            }
            (result, _) => result,
        }
    }
}

fn is_unknown_issuer(err: &reqwest::Error) -> bool {
    let mut source = std::error::Error::source(err);
    while let Some(cause) = source {
        if cause.to_string().contains("UnknownIssuer") {
            return true;
        }
        source = cause.source();
    }
    false
}

/// The shared HTTP client plus the headers one provider sends on every request.
#[derive(Clone)]
pub struct ProviderClient {
    headers: HeaderMap,
}

impl ProviderClient {
    /// Send `headers` with every request made through this client.
    pub fn new(headers: HeaderMap) -> Self {
        Self { headers }
    }

    /// Start a JSON `POST`. An entry in `extra_headers` replaces the provider header of that name.
    pub fn post_json(
        &self,
        url: &str,
        body: &serde_json::Value,
        extra_headers: &BTreeMap<String, String>,
    ) -> Result<reqwest::RequestBuilder, ProviderError> {
        let mut headers = self.headers.clone();
        for (name, value) in extra_headers {
            let header_name = HeaderName::from_bytes(name.as_bytes()).map_err(|err| {
                ProviderError::Configuration(format!("invalid header name '{name}': {err}"))
            })?;
            let header_value = HeaderValue::from_str(value).map_err(|err| {
                ProviderError::Configuration(format!("invalid header value for '{name}': {err}"))
            })?;
            headers.insert(header_name, header_value);
        }
        Ok(shared_client()?.post(url).headers(headers).json(body))
    }
}

/// Compute backoff delay for a retryable provider error, honoring `Retry-After` on 429s.
pub fn retry_delay(base: Duration, err: &ProviderError, attempt: u32) -> Duration {
    match err {
        ProviderError::RateLimited { retry_after_ms } => {
            Duration::from_millis(*retry_after_ms).min(MAX_RETRY_DELAY)
        }
        _ => {
            let backoff = base.saturating_mul(2_u32.pow(attempt.saturating_sub(1).min(5)));
            let jitter_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| u64::from(elapsed.subsec_millis()))
                .unwrap_or(0);
            let jitter = Duration::from_millis(jitter_ms).min(base / 4);
            (backoff + jitter).min(MAX_RETRY_DELAY)
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    #[error("provider configuration error: {0}")]
    Configuration(String),
    #[error("API request failed: {0}")]
    RequestFailed(String),
    #[error("Authentication error: {0}")]
    AuthError(String),
    #[error(
        "Model '{model}' is not included in your current plan (403 MODEL_NOT_IN_PLAN): {message}. Run `nca models --provider commandcode` to see available models or upgrade your plan."
    )]
    PlanBlocked { model: String, message: String },
    #[error("Rate limited, retry after {retry_after_ms}ms")]
    RateLimited { retry_after_ms: u64 },
    /// Temporary failure worth retrying: 408, 5xx, connection errors, or timeouts.
    #[error("temporary provider failure: {0}")]
    Transient(String),
    #[error("Model not found: {0}")]
    ModelNotFound(String),
    #[error("{0}")]
    Other(String),
}

impl ProviderError {
    /// Whether repeating the same request may succeed.
    pub fn is_retryable(&self) -> bool {
        matches!(self, Self::RateLimited { .. } | Self::Transient(_))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extra_header_replaces_the_provider_header_of_the_same_name() {
        let mut headers = HeaderMap::new();
        headers.insert("x-title", HeaderValue::from_static("nca"));
        headers.insert("x-kept", HeaderValue::from_static("yes"));
        let extra = BTreeMap::from([("X-Title".to_string(), "custom".to_string())]);

        let request = ProviderClient::new(headers)
            .post_json("http://127.0.0.1/", &serde_json::json!({}), &extra)
            .and_then(|request| {
                request
                    .build()
                    .map_err(|err| ProviderError::Other(err.to_string()))
            })
            .expect("request");

        let titles: Vec<_> = request.headers().get_all("x-title").iter().collect();
        assert_eq!(titles, ["custom"]);
        assert_eq!(request.headers()["x-kept"], "yes");
    }

    #[test]
    fn invalid_extra_header_is_a_configuration_error() {
        let extra = BTreeMap::from([("bad name".to_string(), "v".to_string())]);
        let result = ProviderClient::new(HeaderMap::new()).post_json(
            "http://127.0.0.1/",
            &serde_json::json!({}),
            &extra,
        );
        assert!(matches!(result, Err(ProviderError::Configuration(_))));
    }
}
