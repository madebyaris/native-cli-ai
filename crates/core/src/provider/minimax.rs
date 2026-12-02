use std::path::Path;

use nca_common::config::{MiniMaxConfig, NcaConfig};
use nca_common::message::Message;
use nca_common::tool::ToolDefinition;
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderValue};

use super::anthropic_compat::{
    anthropic_request_body_with_options, map_provider_error, spawn_anthropic_stream_with_meta,
};
use super::minimax_vlm::{materialize_minimax_user_images, minimax_api_origin};
use super::openai_compat::map_send_error;
use super::param_fallback::{drop_param, select_param_to_drop};
use super::{ChatOptions, Provider, ProviderError, StreamChunk};

/// MiniMax provider using the Anthropic-compatible endpoint.
/// Endpoint: <base_url>/v1/messages
/// Auth: Authorization: Bearer <api_key>
///
/// The Anthropic format gives reliable streaming for reasoning models:
/// thinking blocks are separate from text/tool_use blocks, and tool use
/// is represented as typed content blocks rather than a parallel JSON field.
pub struct MiniMaxProvider {
    client: reqwest::Client,
    config: MiniMaxConfig,
    max_tokens: u32,
}

impl MiniMaxProvider {
    pub fn from_config(config: &NcaConfig) -> Result<Self, ProviderError> {
        let minimax = config.provider.minimax.clone();
        let api_key = minimax.resolve_api_key().ok_or_else(|| {
            ProviderError::Configuration(format!(
                "missing MiniMax API key; set {} or provide `provider.minimax.api_key` in config",
                minimax.api_key_env
            ))
        })?;

        let mut headers = HeaderMap::new();
        headers.insert(
            AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {api_key}")).map_err(|err| {
                ProviderError::Configuration(format!(
                    "failed to build MiniMax authorization header: {err}"
                ))
            })?,
        );
        // Anthropic-compatible endpoint also accepts x-api-key
        headers.insert(
            "x-api-key",
            HeaderValue::from_str(&api_key).map_err(|err| {
                ProviderError::Configuration(format!("failed to build x-api-key header: {err}"))
            })?,
        );
        headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));

        let client = super::client_builder()
            .default_headers(headers)
            .build()
            .map_err(|err| {
                ProviderError::Configuration(format!("failed to build HTTP client: {err}"))
            })?;

        Ok(Self {
            client,
            config: minimax,
            max_tokens: config.model.max_tokens,
        })
    }

    fn endpoint(&self) -> String {
        format!("{}/v1/messages", self.config.base_url.trim_end_matches('/'))
    }
}

#[async_trait::async_trait]
impl Provider for MiniMaxProvider {
    async fn prepare_messages_for_request(
        &self,
        messages: &mut Vec<Message>,
        workspace_root: &Path,
    ) -> Result<(), ProviderError> {
        use nca_common::message::Role;
        if !messages
            .iter()
            .any(|m| m.role == Role::User && m.content.has_image_parts())
        {
            return Ok(());
        }
        let api_key = self.config.resolve_api_key().ok_or_else(|| {
            ProviderError::Configuration(
                "missing MiniMax API key for vision (coding_plan/vlm)".into(),
            )
        })?;
        let origin = minimax_api_origin(&self.config.base_url);
        *messages = materialize_minimax_user_images(
            messages,
            workspace_root,
            &self.client,
            &origin,
            &api_key,
        )
        .await?;
        Ok(())
    }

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
            // Anthropic requires temperature=1 when extended thinking is active.
            // MiniMax-M2.5 is a reasoning model; using 1.0 avoids API errors.
            temperature: options.temperature.or(Some(1.0)),
            top_p: options.top_p,
            reasoning_effort: None,
            extra_headers: options.extra_headers.clone(),
        };

        let mut body = anthropic_request_body_with_options(
            messages,
            tools,
            &model,
            self.max_tokens,
            &effective,
            workspace_root,
        )?;

        if std::env::var("NCA_DEBUG_REQUEST").is_ok() {
            eprintln!(
                "[minimax:request] {}",
                serde_json::to_string_pretty(&body).unwrap_or_default()
            );
        }

        let mut dropped = Vec::new();
        loop {
            let mut req = self.client.post(self.endpoint()).json(&body);
            for (k, v) in &effective.extra_headers {
                req = req.header(k.as_str(), v.as_str());
            }
            let response = req.send().await.map_err(map_send_error)?;

            let status = response.status();
            if status.is_success() {
                return Ok(spawn_anthropic_stream_with_meta(
                    response, "minimax", dropped,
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
