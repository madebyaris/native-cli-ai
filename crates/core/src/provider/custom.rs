use std::path::Path;

use nca_common::config::{CustomProviderConfig, NcaConfig, ProviderCompatibility};
use nca_common::message::Message;
use nca_common::tool::ToolDefinition;
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderValue};

use super::anthropic_compat::{
    anthropic_request_body_with_options, map_provider_error as map_anthropic_error,
    spawn_anthropic_stream_with_meta,
};
use super::openai_compat::{
    map_provider_error as map_openai_error, map_send_error, openai_request_body_with_options,
    spawn_openai_stream_with_meta,
};
use super::param_fallback::{drop_param, select_param_to_drop};
use super::{ChatOptions, Provider, ProviderClient, ProviderError, SendRequest, StreamChunk};

pub struct CustomProvider {
    client: ProviderClient,
    config: CustomProviderConfig,
    max_tokens: u32,
}

impl CustomProvider {
    pub fn from_config(config: &NcaConfig) -> Result<Self, ProviderError> {
        let custom = config.provider.custom.clone();
        let api_key = custom.resolve_api_key().ok_or_else(|| {
            ProviderError::Configuration(format!(
                "missing Custom provider API key; set {} or provide `provider.custom.api_key` in config",
                custom.api_key_env
            ))
        })?;
        if custom.base_url.trim().is_empty() {
            return Err(ProviderError::Configuration(
                "missing Custom provider base URL; set `provider.custom.base_url`".into(),
            ));
        }

        let mut headers = HeaderMap::new();
        match custom.compatibility {
            ProviderCompatibility::OpenAi => {
                headers.insert(
                    AUTHORIZATION,
                    HeaderValue::from_str(&format!("Bearer {api_key}")).map_err(|err| {
                        ProviderError::Configuration(format!(
                            "failed to build Custom provider authorization header: {err}"
                        ))
                    })?,
                );
            }
            ProviderCompatibility::Anthropic => {
                headers.insert(
                    AUTHORIZATION,
                    HeaderValue::from_str(&format!("Bearer {api_key}")).map_err(|err| {
                        ProviderError::Configuration(format!(
                            "failed to build Custom provider authorization header: {err}"
                        ))
                    })?,
                );
                headers.insert(
                    "x-api-key",
                    HeaderValue::from_str(&api_key).map_err(|err| {
                        ProviderError::Configuration(format!(
                            "failed to build Custom provider x-api-key header: {err}"
                        ))
                    })?,
                );
                headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
            }
        }

        let client = ProviderClient::new(headers);

        Ok(Self {
            client,
            config: custom,
            max_tokens: config.model.max_tokens,
        })
    }

    fn endpoint(&self) -> String {
        match self.config.compatibility {
            ProviderCompatibility::OpenAi => format!(
                "{}/v1/chat/completions",
                self.config.base_url.trim_end_matches('/')
            ),
            ProviderCompatibility::Anthropic => {
                format!("{}/v1/messages", self.config.base_url.trim_end_matches('/'))
            }
        }
    }
}

#[async_trait::async_trait]
impl Provider for CustomProvider {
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

        match self.config.compatibility {
            ProviderCompatibility::OpenAi => {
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
                    let req =
                        self.client
                            .post_json(&self.endpoint(), &body, &effective.extra_headers)?;
                    let response = req.send_trusted().await.map_err(map_send_error)?;

                    let status = response.status();
                    if status.is_success() {
                        return Ok(spawn_openai_stream_with_meta(response, "custom", dropped));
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
                    return Err(map_openai_error(status, &headers, body_text));
                }
            }
            ProviderCompatibility::Anthropic => {
                let mut body = anthropic_request_body_with_options(
                    messages,
                    tools,
                    &model,
                    self.max_tokens,
                    &effective,
                    workspace_root,
                )?;

                let mut dropped = Vec::new();
                loop {
                    let req =
                        self.client
                            .post_json(&self.endpoint(), &body, &effective.extra_headers)?;
                    let response = req.send_trusted().await.map_err(map_send_error)?;

                    let status = response.status();
                    if status.is_success() {
                        return Ok(spawn_anthropic_stream_with_meta(
                            response, "custom", dropped,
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
                    return Err(map_anthropic_error(status, &headers, body_text));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::test_support::{collect_chunks, spawn_sse_server};
    use serde_json::json;

    #[tokio::test]
    async fn custom_openai_compatible_provider_streams() {
        let body = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"Hello \"},\"index\":0,\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":2}}\n\n",
            "data: [DONE]\n\n"
        )
        .to_string();
        let base_url = spawn_sse_server(body, 200, |request| {
            assert_eq!(request.url(), "/v1/chat/completions");
        });

        let mut config = NcaConfig::default();
        config.provider.custom.api_key = Some("custom-test-key".into());
        config.provider.custom.base_url = base_url;
        config.provider.custom.compatibility = ProviderCompatibility::OpenAi;
        config.provider.custom.model = "custom-openai-model".into();

        let provider = CustomProvider::from_config(&config).expect("provider");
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
        assert!(matches!(&chunks[0], StreamChunk::TextDelta(text) if text == "Hello "));
        assert!(matches!(
            &chunks[1],
            StreamChunk::Usage {
                input_tokens: 5,
                cached_input_tokens: 0,
                cache_write_input_tokens: 0,
                output_tokens: 2
            }
        ));
    }

    #[tokio::test]
    async fn custom_anthropic_compatible_provider_streams_tools() {
        let body = concat!(
            "event: content_block_start\n",
            "data: {\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"lookup\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\\\"src\\\"}\"}}\n\n",
            "event: content_block_stop\n",
            "data: {}\n\n",
            "event: message_delta\n",
            "data: {\"usage\":{\"output_tokens\":5}}\n\n"
        )
        .to_string();
        let base_url = spawn_sse_server(body, 200, |request| {
            assert_eq!(request.url(), "/v1/messages");
        });

        let mut config = NcaConfig::default();
        config.provider.custom.api_key = Some("custom-test-key".into());
        config.provider.custom.base_url = base_url;
        config.provider.custom.compatibility = ProviderCompatibility::Anthropic;
        config.provider.custom.model = "custom-anthropic-model".into();

        let provider = CustomProvider::from_config(&config).expect("provider");
        let stream = provider
            .chat(
                &[Message::user("hello")],
                &[ToolDefinition {
                    name: "lookup".into(),
                    description: "Lookup a path".into(),
                    parameters: json!({
                        "type": "object",
                        "properties": {"path": {"type": "string"}}
                    }),
                }],
                "",
                std::path::Path::new("."),
            )
            .await
            .expect("chat stream");

        let chunks = collect_chunks(stream).await;
        assert!(matches!(
            &chunks[0],
            StreamChunk::ToolUse(call) if call.name == "lookup" && call.input == json!({"path":"src"})
        ));
    }

    #[tokio::test]
    async fn openai_mid_stream_error_object_fails_the_stream() {
        let body = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"},\"index\":0,\"finish_reason\":null}]}\n\n",
            "data: {\"error\":{\"message\":\"upstream overloaded\",\"type\":\"server_error\"}}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"never shown\"},\"index\":0,\"finish_reason\":null}]}\n\n",
            "data: [DONE]\n\n"
        )
        .to_string();
        let base_url = spawn_sse_server(body, 200, |_| {});

        let mut config = NcaConfig::default();
        config.provider.custom.api_key = Some("custom-test-key".into());
        config.provider.custom.base_url = base_url;
        config.provider.custom.compatibility = ProviderCompatibility::OpenAi;

        let provider = CustomProvider::from_config(&config).expect("provider");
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
        assert!(chunks.iter().any(
            |chunk| matches!(chunk, StreamChunk::Failed(message) if message.contains("upstream overloaded"))
        ));
        assert!(
            !chunks.iter().any(
                |chunk| matches!(chunk, StreamChunk::TextDelta(text) if text == "never shown")
            )
        );
    }

    #[tokio::test]
    async fn custom_openai_provider_keeps_image_url_blocks() {
        let body = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"saw it\"},\"index\":0,\"finish_reason\":null}]}\n\n",
            "data: [DONE]\n\n"
        )
        .to_string();
        let (base_url, captured) = crate::provider::test_support::spawn_sequence_server(vec![
            crate::provider::test_support::MockHttpResponse::sse(200, body),
        ]);

        let dir = tempfile::tempdir().expect("workspace");
        std::fs::write(dir.path().join("shot.png"), b"png-bytes").expect("image");

        let mut config = NcaConfig::default();
        config.provider.custom.api_key = Some("custom-test-key".into());
        config.provider.custom.base_url = base_url;
        config.provider.custom.compatibility = ProviderCompatibility::OpenAi;
        config.provider.custom.model = "acp-test-model".into();

        let provider = CustomProvider::from_config(&config).expect("provider");
        let message = Message::user_with_parts(vec![
            nca_common::message::ContentPart::Text {
                text: "look".into(),
            },
            nca_common::message::ContentPart::Image {
                media_type: "image/png".into(),
                path: "shot.png".into(),
            },
        ]);
        let stream = provider
            .chat(&[message], &[], "", dir.path())
            .await
            .expect("chat stream");
        let _ = collect_chunks(stream).await;

        let requests = captured.lock().expect("captured");
        let payload = requests[0].json_body();
        let content = &payload["messages"][0]["content"];
        assert_eq!(content[1]["type"], "image_url");
        let url = content[1]["image_url"]["url"].as_str().expect("image url");
        assert!(url.starts_with("data:image/png;base64,"), "{url}");
    }

    #[tokio::test]
    async fn custom_anthropic_provider_keeps_image_blocks() {
        let body = concat!(
            "event: content_block_delta\n",
            "data: {\"delta\":{\"type\":\"text_delta\",\"text\":\"saw it\"}}\n\n"
        )
        .to_string();
        let (base_url, captured) = crate::provider::test_support::spawn_sequence_server(vec![
            crate::provider::test_support::MockHttpResponse::sse(200, body),
        ]);

        let dir = tempfile::tempdir().expect("workspace");
        std::fs::write(dir.path().join("shot.png"), b"png-bytes").expect("image");

        let mut config = NcaConfig::default();
        config.provider.custom.api_key = Some("custom-test-key".into());
        config.provider.custom.base_url = base_url;
        config.provider.custom.compatibility = ProviderCompatibility::Anthropic;
        config.provider.custom.model = "acp-test-model".into();

        let provider = CustomProvider::from_config(&config).expect("provider");
        let message = Message::user_with_parts(vec![
            nca_common::message::ContentPart::Text {
                text: "look".into(),
            },
            nca_common::message::ContentPart::Image {
                media_type: "image/png".into(),
                path: "shot.png".into(),
            },
        ]);
        let stream = provider
            .chat(&[message], &[], "", dir.path())
            .await
            .expect("chat stream");
        let _ = collect_chunks(stream).await;

        let requests = captured.lock().expect("captured");
        let payload = requests[0].json_body();
        let content = &payload["messages"][0]["content"];
        assert_eq!(content[1]["type"], "image");
        assert_eq!(content[1]["source"]["type"], "base64");
        assert_eq!(content[1]["source"]["media_type"], "image/png");
    }

    #[tokio::test]
    async fn anthropic_error_event_fails_the_stream() {
        let body = concat!(
            "event: error\n",
            "data: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}\n\n"
        )
        .to_string();
        let base_url = spawn_sse_server(body, 200, |_| {});

        let mut config = NcaConfig::default();
        config.provider.custom.api_key = Some("custom-test-key".into());
        config.provider.custom.base_url = base_url;
        config.provider.custom.compatibility = ProviderCompatibility::Anthropic;

        let provider = CustomProvider::from_config(&config).expect("provider");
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
        assert!(chunks.iter().any(
            |chunk| matches!(chunk, StreamChunk::Failed(message) if message.contains("Overloaded"))
        ));
    }
}
