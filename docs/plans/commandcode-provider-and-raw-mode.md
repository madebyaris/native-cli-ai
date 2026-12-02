# Command Code Provider & Raw Completion Mode Plan

Implements GitHub issues #84 (built-in Command Code provider) and #83 (raw completion mode for prompt and copy tests).

## Goals

1. **Built-in Command Code provider (#84):**
   - `ProviderKind::CommandCode` (`provider = "commandcode"`, env-only `COMMAND_CODE_API_KEY`, default base URL `https://api.commandcode.ai/provider/v1`, default model `google/gemini-3.8-flash`).
   - Support `[provider] name = "commandcode"` and `model = "..."` aliases alongside `[provider] default = "commandcode"`.
   - Automatic per-model endpoint routing: `/chat/completions` for OpenAI/open/Gemini/Qwen models, `/messages` (Anthropic wire format) for Claude models.
   - Safe reasoning defaults for models such as `Qwen/Qwen4-Max` (`max_tokens >= 12000`, `reasoning_effort = "low"`) and one-shot retry with doubled `max_tokens` on empty reply or `finish_reason=length`.
   - 400 parameter fallback: drop rejected parameters (`reasoning_effort`, then `top_p`, then `temperature`) and retry.
   - 403 `MODEL_NOT_IN_PLAN` detection, user-facing `ProviderError::PlanBlocked`, and persistent disk cache (`<product_home>/cache/plan-blocked-models.json`).
   - Default `nca/<version>` `User-Agent` header on provider HTTP requests to avoid Cloudflare error 1010.
   - Built-in pricing table for Command Code models (overridable via `[pricing]`).
   - Live model discovery via `nca models --provider <name> [--grep <text>]` with plan-blocked markers.
   - Backoff on 429 and 5xx honoring `Retry-After`.
   - Strict key redaction: `COMMAND_CODE_API_KEY` is never persisted in config, logs, errors, or output.

2. **Raw completion mode (#83):**
   - `nca run --raw` sends only user-supplied messages with no agent system prompt and no tools.
   - Per-call flags: `--provider`, `--system <file|text>`, `--max-tokens`, `--reasoning-effort`, `--temperature`, `--top-p`, `-p/--payload <payload.json>`.
   - Repeatable `-m/--model` with `--out <dir>` writing one output file per model.
   - Empty reply and `finish_reason=length` guard: retry once with doubled `max_tokens` and record retry metadata.
   - JSONL call log (`--log <file>`) with timestamp, provider, model, input/cached/output/reasoning tokens, `finish_reason`, latency, retries, dropped params, and cost (API-reported or estimated from pricing).
   - Spending cap (`--max-cost <usd>`) stopping before exceeding budget.
   - `nca check-leaks <dir>` scanner for active environment keys and known token prefixes.

## Crate Changes

- **`nca-common`**:
  - `src/secrets.rs`: env secret collection, redaction, and directory leak scanning.
  - `src/config.rs`: `ProviderKind::CommandCode`, env-only `CommandCodeConfig`, `PartialProviderConfig` aliases (`name`, `model`), redacted config display helper.
  - `src/model_caps.rs`: vision capability rules for `CommandCode`.
- **`nca-core`**:
  - `src/provider.rs`: `ChatOptions`, `Provider::chat_with_options`, `ProviderError::PlanBlocked`, `StreamChunk::UsageMeta`, default `nca/<version>` `User-Agent` in `client_builder()`, shared `retry_delay`.
  - `src/provider/plan_cache.rs`: 403 `MODEL_NOT_IN_PLAN` detector and disk cache.
  - `src/provider/param_fallback.rs`: 400 unsupported-parameter detection and fallback dropping (`reasoning_effort` -> `top_p` -> `temperature`).
  - `src/provider/openai_compat.rs` & `anthropic_compat.rs`: options-aware request builders, reasoning token and API cost extraction, non-SSE JSON fallback.
  - `src/provider/commandcode.rs`: `CommandCodeProvider` with endpoint routing, Qwen defaults, plan-blocked caching, parameter fallback, key redaction.
  - `src/provider/factory.rs` & `validate.rs`: register `CommandCode`.
  - `src/cost.rs`: Command Code built-in pricing table and `price_for_provider`.
  - `src/agent.rs`: wire provider-aware pricing and one-shot doubled-`max_tokens` retry on `finish_reason=length` with empty visible output.
  - `src/raw.rs`: payload loader, multi-model raw completion runner, empty/length retry, 429/5xx backoff, `--max-cost` cap, `--out` writer, and `--log` JSONL logger.
- **`nca-runtime`**:
  - `src/model_limits.rs` & `src/model_limits_api.rs`: Command Code context limits and detailed model catalog discovery (`fetch_provider_models_detailed`).
- **`nca-tui`**:
  - `src/tui/connect_modal.rs`: add Command Code to provider catalog.
- **`nca-cli`**:
  - `src/main.rs`: add `--provider`, `--raw`, `--system`, `-p/--payload`, repeatable `-m/--model`, `--max-tokens`, `--reasoning-effort`, `--temperature`, `--top-p`, `--out`, `--log`, `--max-cost` to `nca run`; add `--provider` and `--grep` to `nca models`; add `nca check-leaks <dir>`; redact secrets in errors and config output.

## Validation

- Mocked HTTP unit tests for empty-reply retry, `finish_reason=length` retry, 403 plan-blocked handling, 400 parameter fallback, `/messages` routing for Claude models, 429 `Retry-After` backoff, and key redaction.
- CLI integration tests for raw mode, multi-model `--out`, `--log` JSONL, `--max-cost`, `nca models --provider`, and `nca check-leaks`.
- `cargo build`, `cargo test`, `cargo clippy --workspace --all-targets`.
