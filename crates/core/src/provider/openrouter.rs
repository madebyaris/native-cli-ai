use std::path::Path;

use nca_common::config::{NcaConfig, OpenRouterConfig};
use nca_common::message::Message;
use nca_common::tool::ToolDefinition;
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderName, HeaderValue};

use super::openai_compat::{
    map_provider_error, map_send_error, openai_request_body_with_options,
    spawn_openai_stream_with_meta,
};
use super::param_fallback::{drop_param, select_param_to_drop};
use super::{ChatOptions, Provider, ProviderError, StreamChunk};

pub struct OpenRouterProvider {
    client: reqwest::Client,
    config: OpenRouterConfig,
    max_tokens: u32,
}

impl OpenRouterProvider {
    pub fn from_config(config: &NcaConfig) -> Result<Self, ProviderError> {
        let openrouter = config.provider.openrouter.clone();
        let api_key = openrouter.resolve_api_key().ok_or_else(|| {
            ProviderError::Configuration(format!(
                "missing OpenRouter API key; set {} or provide `provider.openrouter.api_key` in config",
                openrouter.api_key_env
            ))
        })?;

        let mut headers = HeaderMap::new();
        headers.insert(
            AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {api_key}")).map_err(|err| {
                ProviderError::Configuration(format!(
                    "failed to build OpenRouter authorization header: {err}"
                ))
            })?,
        );
        if let Some(site_url) = &openrouter.site_url {
            headers.insert(
                HeaderName::from_static("http-referer"),
                HeaderValue::from_str(site_url).map_err(|err| {
                    ProviderError::Configuration(format!(
                        "failed to build OpenRouter HTTP-Referer header: {err}"
                    ))
                })?,
            );
        }
        if let Some(app_name) = &openrouter.app_name {
            headers.insert(
                HeaderName::from_static("x-title"),
                HeaderValue::from_str(app_name).map_err(|err| {
                    ProviderError::Configuration(format!(
                        "failed to build OpenRouter X-Title header: {err}"
                    ))
                })?,
            );
        }

        let client = super::client_builder()
            .default_headers(headers)
            .build()
            .map_err(|err| {
                ProviderError::Configuration(format!("failed to build HTTP client: {err}"))
            })?;

        Ok(Self {
            client,
            config: openrouter,
            max_tokens: config.model.max_tokens,
        })
    }

    fn endpoint(&self) -> String {
        format!(
            "{}/v1/chat/completions",
            self.config.base_url.trim_end_matches('/')
        )
    }
}

#[async_trait::async_trait]
impl Provider for OpenRouterProvider {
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
        let model = if model.is_empty() {
            self.config.model.clone()
        } else {
            model.to_string()
        };

        let effective = ChatOptions {
            max_tokens: options.max_tokens,
            temperature: options.temperature.or(Some(self.config.temperature)),
            top_p: options.top_p,
            reasoning_effort: options.reasoning_effort.clone(),
            extra_headers: options.extra_headers.clone(),
        };

        let mut body = openai_request_body_with_options(
            messages,
            tools,
            &model,
            self.max_tokens,
            &effective,
            workspace_root,
        )?;

        let mut dropped = Vec::new();
        loop {
            let mut req = self.client.post(self.endpoint()).json(&body);
            for (k, v) in &effective.extra_headers {
                req = req.header(k.as_str(), v.as_str());
            }
            let response = req.send().await.map_err(map_send_error)?;

            let status = response.status();
            if status.is_success() {
                return Ok(spawn_openai_stream_with_meta(
                    response,
                    "openrouter",
                    dropped,
                ));
            }
            let headers = response.headers().clone();
            let body_text = response.text().await.unwrap_or_default();
            if status == reqwest::StatusCode::BAD_REQUEST
                && let Some(param) = select_param_to_drop(&body_text, &body)
                && drop_param(&mut body, param)
            {
                dropped.push(param.to_string());
                continue;
            }
            return Err(map_provider_error(status, &headers, body_text));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::test_support::{collect_chunks, spawn_sse_server};
    use nca_common::message::Message;

    #[tokio::test]
    async fn openrouter_provider_sends_optional_headers_and_streams_usage() {
        let body = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"Router hello\"},\"index\":0,\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":9,\"completion_tokens\":4}}\n\n",
            "data: [DONE]\n\n"
        )
        .to_string();
        let base_url = spawn_sse_server(body, 200, |request| {
            assert_eq!(request.url(), "/v1/chat/completions");
            assert!(
                request
                    .headers()
                    .iter()
                    .any(|header| header.field.equiv("authorization")
                        && header.value.as_str() == "Bearer openrouter-test-key")
            );
            assert!(
                request
                    .headers()
                    .iter()
                    .any(|header| header.field.equiv("http-referer")
                        && header.value.as_str() == "https://nca.test")
            );
            assert!(
                request
                    .headers()
                    .iter()
                    .any(|header| header.field.equiv("x-title")
                        && header.value.as_str() == "Native CLI AI")
            );
        });

        let mut config = NcaConfig::default();
        config.provider.openrouter.api_key = Some("openrouter-test-key".into());
        config.provider.openrouter.base_url = base_url;
        config.provider.openrouter.site_url = Some("https://nca.test".into());
        config.provider.openrouter.app_name = Some("Native CLI AI".into());

        let provider = OpenRouterProvider::from_config(&config).expect("provider");
        let stream = provider
            .chat(
                &[Message::user("hello")],
                &[],
                "",
                std::path::Path::new("."),
            )
            .await
            .expect("chat stream");

        let chunks = collect_chunks(stream).await;
        assert!(matches!(&chunks[0], StreamChunk::TextDelta(text) if text == "Router hello"));
        assert!(matches!(
            &chunks[1],
            StreamChunk::Usage {
                input_tokens: 9,
                cached_input_tokens: 0,
                cache_write_input_tokens: 0,
                output_tokens: 4
            }
        ));
        assert!(matches!(chunks.last(), Some(StreamChunk::Done)));
    }
}
