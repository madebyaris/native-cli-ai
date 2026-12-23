//! Heuristic vision / multimodal support by provider and model id.

use crate::config::ProviderKind;

/// Whether the active provider+model is treated as supporting **native** image inputs
/// in chat (not MCP OCR fallback).
pub fn model_accepts_native_images(kind: ProviderKind, model: &str) -> bool {
    let m = model.trim().to_ascii_lowercase();
    match kind {
        ProviderKind::MiniMax => {
            // MiniMax M-series on the Anthropic-compatible endpoint supports image blocks.
            !m.is_empty()
        }
        ProviderKind::Anthropic => {
            m.contains("claude-3")
                || m.contains("claude-4")
                || m.contains("claude-opus-4")
                || m.contains("claude-sonnet-4")
        }
        ProviderKind::OpenAi => {
            m.contains("gpt-4o")
                || m.contains("gpt-4-turbo")
                || m.contains("gpt-5")
                || m.contains("o1")
                || m.contains("o3")
                || m.contains("vision")
        }
        ProviderKind::OpenRouter => {
            m.contains("gpt-4o")
                || m.contains("gpt-4-turbo")
                || m.contains("gpt-5")
                || m.contains("claude-3")
                || m.contains("claude-4")
                || m.contains("gemini")
                || m.contains("vision")
                || m.contains("qwen-vl")
        }
        // Custom endpoints speak OpenAI- or Anthropic-compatible wire formats
        // that already carry image blocks. The model id is user-defined, so a
        // built-in name heuristic would drop images the provider can accept.
        ProviderKind::Custom => !m.is_empty(),
        ProviderKind::Alibaba => m.contains("vl") || m.contains("vision"),
        ProviderKind::CommandCode => {
            m.contains("claude-3")
                || m.contains("claude-4")
                || m.contains("claude-5")
                || m.contains("claude-opus")
                || m.contains("claude-sonnet")
                || m.contains("claude-haiku")
                || m.contains("claude-fable")
                || m.contains("gpt-4o")
                || m.contains("gpt-4-turbo")
                || m.contains("gpt-5")
                || m.contains("gpt-6")
                || m.contains("gemini")
                || m.contains("qwen4")
                || m.contains("qwen3.8")
                || m.contains("vl")
                || m.contains("vision")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minimax_default_is_vision() {
        assert!(model_accepts_native_images(
            ProviderKind::MiniMax,
            "MiniMax-M3.1-Flash"
        ));
    }

    #[test]
    fn gpt35_is_not_vision_openai() {
        assert!(!model_accepts_native_images(
            ProviderKind::OpenAi,
            "gpt-3.5-turbo"
        ));
    }

    #[test]
    fn custom_provider_accepts_images_for_any_model_id() {
        assert!(model_accepts_native_images(
            ProviderKind::Custom,
            "acp-test-model"
        ));
        assert!(model_accepts_native_images(
            ProviderKind::Custom,
            "my-local-gateway"
        ));
        assert!(!model_accepts_native_images(ProviderKind::Custom, ""));
    }
}
