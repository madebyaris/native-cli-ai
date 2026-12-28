# Providers

nca supports eight LLM provider backends. You can switch between them at any time via config, environment variables, or the interactive `/connect` and `/provider` commands.

## Supported Providers

| Provider | Default Model | API Style | Description |
|----------|---------------|-----------|-------------|
| **MiniMax** | `MiniMax-M3.1-Flash` | Anthropic-compatible | Primary provider. Uses the MiniMax Anthropic-compatible endpoint. |
| **Anthropic** | `claude-sonnet-5-5` | Native Anthropic | Direct Anthropic API for Claude models. |
| **OpenAI** | `gpt-6-luna` | OpenAI Chat | Standard OpenAI chat completions API. |
| **OpenRouter** | `openai/gpt-6-luna` | OpenAI-compatible | Aggregator providing access to 100+ models from multiple providers. |
| **TrustedRouter** | `openai/gpt-6-luna` | OpenAI-compatible | Many vendors' models through attested, encrypted gateways. |
| **Alibaba** | `qwen2.5-coder-32b-instruct` | OpenAI-compatible | Alibaba Cloud DashScope API for Qwen series models. |
| **CommandCode** | `google/gemini-3.8-flash` | OpenAI + Anthropic (`/messages`) | Built-in `commandcode.ai` router with env-only `COMMAND_CODE_API_KEY`, automatic Claude `/messages` routing, reasoning defaults, and plan-blocked caching. |
| **Custom** | `custom-model` | OpenAI-compatible or Anthropic-compatible | Bring your own endpoint and choose the wire protocol. |
## MiniMax (Default)

MiniMax is nca's primary provider, using an Anthropic-compatible API endpoint.

### Setup

```bash
export MINIMAX_API_KEY="your-minimax-api-key"
```

Or in config:

```toml
# ~/.local/share/ncacli/config.toml
[provider]
default = "minimax"

[provider.minimax]
api_key = "your-key"
base_url = "https://api.minimax.io/anthropic"
model = "MiniMax-M3.1-Flash"
temperature = 0.7
```

### Features

- Anthropic-compatible protocol (`/v1/messages` endpoint)
- Extended thinking support
- Native vision/image processing
- Streaming responses

## Anthropic

Direct access to Claude models via the native Anthropic API.

### Setup

```bash
export ANTHROPIC_API_KEY="your-anthropic-key"
```

```toml
[provider]
default = "anthropic"

[provider.anthropic]
api_key_env = "ANTHROPIC_API_KEY"
base_url = "https://api.anthropic.com"
model = "claude-sonnet-5-5"
temperature = 1.0
```

## OpenAI

Standard OpenAI chat completions API.

### Setup

```bash
export OPENAI_API_KEY="your-openai-key"
```

```toml
[provider]
default = "openai"

[provider.openai]
api_key_env = "OPENAI_API_KEY"
base_url = "https://api.openai.com"
model = "gpt-6-luna"
temperature = 0.7
```

### OpenAI-Compatible Endpoints

You can point the OpenAI provider at any OpenAI-compatible API by changing `base_url`:

```toml
[provider.openai]
base_url = "https://my-local-llm:8080"
model = "local-model"
```

## OpenRouter

Access to hundreds of models from multiple providers through a single API key.

### Setup

```bash
export OPENROUTER_API_KEY="your-openrouter-key"
```

```toml
[provider]
default = "openrouter"

[provider.openrouter]
api_key_env = "OPENROUTER_API_KEY"
base_url = "https://openrouter.ai/api"
model = "openai/gpt-6-luna"
temperature = 0.7
site_url = "https://my-app.com"    # Optional
app_name = "my-app"                # Optional
```

### Model Format

OpenRouter uses `provider/model` naming:

```
openai/gpt-4o
anthropic/claude-3-7-sonnet
google/gemini-2.0-flash
meta-llama/llama-3.1-70b-instruct
```

## TrustedRouter

[TrustedRouter](https://trustedrouter.com?utm_source=native-cli-ai) serves models from many vendors through attested, encrypted gateways, with one API key.

### Setup

```bash
export TRUSTEDROUTER_API_KEY="your-trustedrouter-key"
```

```toml
[provider]
default = "trustedrouter"

[provider.trustedrouter]
api_key_env = "TRUSTEDROUTER_API_KEY"
base_url = "https://api.trustedrouter.com"
model = "openai/gpt-6-luna"
temperature = 0.7
```

Model names are `vendor/model`, for example `anthropic/claude-sonnet-5.5` or `google/gemini-3.8-flash`. `nca models` and the model picker read the [live list](https://api.trustedrouter.com/v1/models), which is public, so nca sends no key for it. Requests carry an `X-Title: Native CLI AI` header, which tells TrustedRouter the app they came from.

## Alibaba Cloud (DashScope)

Direct access to Alibaba Cloud DashScope Qwen models via OpenAI-compatible mode.

### Setup

```bash
export DASHSCOPE_API_KEY="your-dashscope-api-key"
# Or: export ALIBABA_API_KEY="your-dashscope-api-key"
```

```toml
[provider]
default = "alibaba"

[provider.alibaba]
api_key_env = "DASHSCOPE_API_KEY"
base_url = "https://dashscope.aliyuncs.com/compatible-mode/v1"
model = "qwen2.5-coder-32b-instruct"
temperature = 0.7
```

Common models:
- `qwen2.5-coder-32b-instruct` (default)
- `qwen2.5-coder-14b-instruct`
- `qwen2.5-coder-7b-instruct`
- `qwen-plus`
- `qwen-max`
- `qwen-turbo`

## Command Code (`commandcode`)

Built-in provider for [commandcode.ai](https://commandcode.ai).

### Setup

Command Code keys are **environment-only** and are never written to config files, logs, or output:

```bash
export COMMAND_CODE_API_KEY="your-command-code-key"
```

Minimal workspace or global config:

```toml
[provider]
name = "commandcode"
model = "google/gemini-3.8-flash"
```

Or with explicit provider table options:

```toml
[provider]
default = "commandcode"

[provider.commandcode]
api_key_env = "COMMAND_CODE_API_KEY"
base_url = "https://api.commandcode.ai/provider/v1"
model = "google/gemini-3.8-flash"
# Optional defaults:
# temperature = 0.7
# top_p = 0.9
# reasoning_effort = "low"
```

### Routing & Defaults

- **Endpoint routing**: OpenAI, Google Gemini, Qwen, DeepSeek, and other models route to `POST /provider/v1/chat/completions`. Claude models (`claude-*`, `anthropic/claude-*`) route automatically to `POST /provider/v1/messages` with `x-api-key` and `anthropic-version` headers.
- **Reasoning defaults**: `Qwen/Qwen4-Max` (and similar reasoning-heavy models) default to `max_tokens >= 12000` and `reasoning_effort = "low"` unless overridden, preventing hidden reasoning from consuming the entire token budget.
- **Parameter fallback**: If an upstream model rejects optional parameters with HTTP 400, `nca` automatically drops unsupported parameters in order (`reasoning_effort` → `top_p` → `temperature`) and retries.
- **Plan-blocked models**: HTTP `403 MODEL_NOT_IN_PLAN` (for example `google/gemini-4-neon` or `google/gemini-4-carbon` on non-Pro plans) returns a clear, non-retryable error and caches the blocked model for 24 hours so `nca models --provider commandcode` marks it `[PLAN-BLOCKED]`.
- **Cloudflare compatibility**: Every request sends an `nca/<version>` `User-Agent` header to avoid Cloudflare error 1010.

### Model Discovery

```bash
nca models --provider commandcode
nca models --provider commandcode --grep gemini
nca models --provider commandcode --json
```

## Custom Provider

Use the custom provider when you want `nca` to talk to a non-built-in endpoint such as a self-hosted gateway or a third-party OpenAI-compatible / Anthropic-compatible service.

### Setup

```toml
[provider]
default = "custom"

[provider.custom]
compatibility = "openai"   # or "anthropic"
base_url = "https://sumopod.example"
api_key_env = "CUSTOM_PROVIDER_API_KEY"
model = "my-model"
temperature = 0.7
```

Environment variables:

```bash
export CUSTOM_PROVIDER_API_KEY="your-key"
export CUSTOM_PROVIDER_BASE_URL="https://sumopod.example"
export CUSTOM_PROVIDER_MODEL="my-model"
export CUSTOM_PROVIDER_COMPATIBILITY="openai"
```

### Interactive Setup

**TUI wizard** — run `/provider`, scroll to **"Add custom provider…"**, and follow the guided steps.

**Slash command:**

```
/custom openai https://sumopod.example your-key my-model
/custom anthropic https://my-gateway.example your-key my-model
```

Notes:

- `compatibility = "openai"` uses `/v1/chat/completions` and `GET /v1/models`
- `compatibility = "anthropic"` uses `/v1/messages` with `x-api-key` header
- After setup, use `/model <name>` to switch the configured custom model
- Press `c` in the provider picker for a quick-reference help card

## Switching Providers

### Via CLI Flag

```bash
nca --model "claude-sonnet-5-5"
```

### Via Environment Variable

```bash
NCA_DEFAULT_PROVIDER=anthropic nca
NCA_MODEL=gpt-4o nca
```

### Via Interactive Commands

```
/connect           # Opens provider picker UI
/provider openai   # Switch default provider
/provider custom   # Use the configured custom endpoint
/provider          # TUI picker — select "Add custom provider…" to configure
/custom openai https://sumopod.example your-key my-model
/model gpt-4o      # Switch model
/models            # Browse available models
```

### Via Config

```toml
[provider]
default = "anthropic"
```

## Model Aliases

nca ships with built-in model aliases for quick switching:

| Alias | Resolves To |
|-------|-------------|
| `default` | `MiniMax-M3.1-Flash` |
| `minimax` | `MiniMax-M3.1-Flash` |
| `m3.1-flash` | `MiniMax-M3.1-Flash` |
| `m2.5` | `MiniMax-M2.5` |
| `coding` | `MiniMax-M3.1-Flash` |
| `reasoning` | `MiniMax-M3.1-Flash` |
| `openai` | `gpt-6-luna` |
| `gpt4o` | `gpt-4o` |
| `claude` | `claude-sonnet-5-5` |
| `openrouter` | `openai/gpt-6-luna` |
| `trustedrouter` | `openai/gpt-6-luna` |

Add custom aliases in config:

```toml
[model.aliases]
fast = "gpt-6-luna"
smart = "claude-sonnet-5-5"
local = "ollama/llama3"
```

Use aliases anywhere a model name is expected:

```bash
nca --model fast
```

```
/model smart
```

## API Key Resolution

For each provider, the API key is resolved in this order:

1. **`api_key`** field in config (not recommended for security)
2. **`api_key_env`** — read from the named environment variable (default and recommended)

The default environment variable names are:

| Provider | Variable |
|----------|----------|
| MiniMax | `MINIMAX_API_KEY` |
| Anthropic | `ANTHROPIC_API_KEY` |
| OpenAI | `OPENAI_API_KEY` |
| OpenRouter | `OPENROUTER_API_KEY` |
| TrustedRouter | `TRUSTEDROUTER_API_KEY` |
| Alibaba | `DASHSCOPE_API_KEY` (or `ALIBABA_API_KEY`) |
| CommandCode | `COMMAND_CODE_API_KEY` (env-only; never written to config) |
| Custom | `CUSTOM_PROVIDER_API_KEY` |
You can change the environment variable name via `api_key_env` in config.

## Extended Thinking

Some models support extended thinking (chain-of-thought reasoning). Enable it with:

```bash
nca -t                        # Enable with default budget (5120 tokens)
nca -t --thinking-budget 10000  # Custom budget
```

Or in config:

```toml
[model]
enable_thinking = true
thinking_budget = 10000
```

Toggle visibility in an interactive session:

```
/thinking
```

## Context Window Management

nca auto-detects context window sizes by querying the provider's model API. This enables automatic context compaction when the conversation gets too long. A successful lookup is cached for 24 hours in `<product home>/cache/model-limits.json`, so a new run does not wait on the provider's model list. Set `query_provider_models_api = false` to skip lookups.

```toml
[memory.context]
auto_detect_context_window = true
query_provider_models_api = true
max_retained_messages = 50
auto_summarize_threshold = 75     # Trigger at 75% of context window
enable_auto_summarize = true
```

Disable provider API queries if needed:

```bash
export NCA_SKIP_CONTEXT_API=1
```
