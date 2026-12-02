use std::path::Path;

use nca_common::config::{AlibabaConfig, NcaConfig};
use nca_common::message::Message;
use nca_common::tool::ToolDefinition;
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderValue};

use super::openai_compat::{
    map_provider_error, map_send_error, openai_request_body_with_options,
    spawn_openai_stream_with_meta,
};
use super::param_fallback::{drop_param, select_param_to_drop};
use super::{ChatOptions, Provider, ProviderError, StreamChunk};

pub struct AlibabaProvider {
    client: reqwest::Client,
    config: AlibabaConfig,
    max_tokens: u32,
}

impl AlibabaProvider {
    pub fn from_config(config: &NcaConfig) -> Result<Self, ProviderError> {
        let alibaba = config.provider.alibaba.clone();
        let api_key = alibaba.resolve_api_key().ok_or_else(|| {
            ProviderError::Configuration(format!(
                "missing Alibaba API key; set {} or provide `provider.alibaba.api_key` in config",
                alibaba.api_key_env
            ))
        })?;

        let mut headers = HeaderMap::new();
        headers.insert(
            AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {api_key}")).map_err(|err| {
                ProviderError::Configuration(format!(
                    "failed to build Alibaba authorization header: {err}"
                ))
            })?,
        );

        let client = super::client_builder()
            .default_headers(headers)
            .build()
            .map_err(|err| {
                ProviderError::Configuration(format!("failed to build HTTP client: {err}"))
            })?;

        Ok(Self {
            client,
            config: alibaba,
            max_tokens: config.model.max_tokens,
        })
    }

    fn endpoint(&self) -> String {
        let base = self.config.base_url.trim_end_matches('/');
        if base.ends_with("/v1") {
            format!("{base}/chat/completions")
        } else {
            format!("{base}/v1/chat/completions")
        }
    }
}

#[async_trait::async_trait]
impl Provider for AlibabaProvider {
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
                return Ok(spawn_openai_stream_with_meta(response, "alibaba", dropped));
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

    #[test]
    fn endpoint_resolves_v1_path_correctly() {
        let config = AlibabaConfig {
            base_url: "https://dashscope.aliyuncs.com/compatible-mode/v1".into(),
            ..Default::default()
        };
        let provider = AlibabaProvider {
            client: reqwest::Client::new(),
            config,
            max_tokens: 4096,
        };
        assert_eq!(
            provider.endpoint(),
            "https://dashscope.aliyuncs.com/compatible-mode/v1/chat/completions"
        );

        let config2 = AlibabaConfig {
            base_url: "https://dashscope.aliyuncs.com/compatible-mode".into(),
            ..Default::default()
        };
        let provider2 = AlibabaProvider {
            client: reqwest::Client::new(),
            config: config2,
            max_tokens: 4096,
        };
        assert_eq!(
            provider2.endpoint(),
            "https://dashscope.aliyuncs.com/compatible-mode/v1/chat/completions"
        );
    }
}
