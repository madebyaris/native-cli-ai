# Configuration

nca uses a layered TOML configuration system with environment variable overrides.

## Config File Locations

| File | Scope | Description |
|------|-------|-------------|
| `~/.local/share/ncacli/config.toml` (or `$NCA_HOME` / `$XDG_DATA_HOME/ncacli`) | Global | User-wide defaults; falls back to reading `~/.nca/config.toml` if missing |
| `<workspace>/.nca/config.local.toml` | Workspace | Project-specific overrides |

Settings merge in order: **defaults → global → workspace → environment variables**. Later sources override earlier ones.

## Full Configuration Reference

### `[provider]` — LLM Provider Settings

```toml
[provider]
default = "minimax"   # "minimax" | "openrouter" | "anthropic" | "openai" | "alibaba" | "commandcode" | "custom"
# Shorthand aliases are also supported:
# name = "commandcode"
# model = "google/gemini-3.8-flash"

[provider.commandcode]
api_key_env = "COMMAND_CODE_API_KEY"          # Env-only; never written to config
base_url = "https://api.commandcode.ai/provider/v1"
model = "google/gemini-3.8-flash"
# temperature = 0.7
# top_p = 0.9
# reasoning_effort = "low"

[provider.minimax]
api_key_env = "MINIMAX_API_KEY"     # Environment variable to read
api_key = ""                         # Or set directly (not recommended)
base_url = "https://api.minimax.io/anthropic"
model = "MiniMax-M3.1-Flash"
temperature = 0.7

[provider.openai]
api_key_env = "OPENAI_API_KEY"
base_url = "https://api.openai.com"
model = "gpt-6-luna"
temperature = 0.7

[provider.anthropic]
api_key_env = "ANTHROPIC_API_KEY"
base_url = "https://api.anthropic.com"
model = "claude-sonnet-5-5"
temperature = 1.0

[provider.openrouter]
api_key_env = "OPENROUTER_API_KEY"
base_url = "https://openrouter.ai/api"
model = "openai/gpt-6-luna"
temperature = 0.7
site_url = ""       # Optional referrer URL
app_name = ""       # Optional app name header
```

### `[model]` — Model Settings

```toml
[model]
default_model = "MiniMax-M3.1-Flash"
max_tokens = 8192
enable_thinking = false
thinking_budget = 5120

[model.aliases]
# Built-in aliases (pre-configured):
# default    → MiniMax-M3.1-Flash
# minimax    → MiniMax-M3.1-Flash
# m3.1-flash → MiniMax-M3.1-Flash
# m2.5        → MiniMax-M2.5
# coding     → MiniMax-M3.1-Flash
# reasoning  → MiniMax-M3.1-Flash
# openai     → gpt-6-luna
# gpt4o      → gpt-4o
# claude     → claude-sonnet-5-5
# openrouter → openai/gpt-6-luna

# Add your own:
fast = "gpt-6-luna"
smart = "claude-sonnet-5-5"
```

### `[permissions]` — Permission System

```toml
[permissions]
mode = "default"   # "default" | "plan" | "accept-edits" | "dont-ask" | "bypass-permissions"

# Pattern-based allow/deny lists (supports wildcards)
allow = []         # e.g., ["execute_bash:cargo *", "write_file:src/*"]
deny = []          # e.g., ["execute_bash:rm *", "delete_path:*"]
ask = []           # Force ask for specific patterns
```

See [Permissions](./permissions.md) for full details on each mode.

### `[session]` — Session Management

```toml
[session]
# Default ".nca/sessions" / ".nca/.last_session" sentinels resolve under
# ~/.local/share/ncacli/workspaces/<workspace-id>/. Other relative paths stay workspace-local.
history_dir = ".nca/sessions"
max_turns_per_run = 128             # Max agent turns per session run
max_tool_calls_per_turn = 200       # Max tool calls in a single turn
checkpoint_interval = 5             # Save checkpoint every N turns
last_session_file = ".nca/.last_session"
auto_compact_on_finish = false      # Auto-summarize when session ends
```

### `[recording]` — Screen Recordings

```toml
[recording]
# Empty (default) saves recordings in this project's nca data folder:
# ~/.local/share/ncacli/workspaces/<workspace-id>/recordings/
# A relative path is taken from the project root, so ".nca/recordings" keeps them inside the
# project. An absolute path is used as-is.
dir = ""
```

### `[harness]` — System Prompt and Instructions

```toml
[harness]
built_in_enabled = true                           # Include nca's built-in system prompt
project_instructions_path = ".ncarc"              # Project instructions file
local_instructions_path = ".nca/instructions.md"  # Local (personal) instructions
skill_directories = [".nca/skills", ".claude/skills"]  # Skill discovery paths
```

The harness rebuilds a **dynamic** system prompt each turn from a `HarnessSnapshot`
(workspace cwd, git branch, model, permission mode, capped todos, capped memory notes)
plus static layers (identity, AGENTS.md / project / local instructions, skills, tool playbook).

### `[mcp]` — Model Context Protocol

```toml
[mcp]
expose_in_safe_mode = false   # Allow MCP tools in safe/read-only mode

[[mcp.servers]]
name = "my-server"
command = "npx"
args = ["-y", "@my/mcp-server"]
env = { API_KEY = "..." }
cwd = "/optional/working/directory"
enabled = true
```

### `[memory]` — Persistent Memory

```toml
[memory]
# Default ".nca/memory.json" resolves under ~/.local/share/ncacli/workspaces/<id>/memory.json
file_path = ".nca/memory.json"
max_notes = 128
auto_compact_on_finish = false

[memory.context]
context_window_target = 0              # 0 = auto-detect from provider
auto_detect_context_window = true
query_provider_models_api = true       # Fetch model limits from provider API
max_retained_messages = 50
auto_summarize_threshold = 75          # Percentage of context window used before summarizing
enable_auto_summarize = true
smart_compaction_mode = "on"           # off | dry_run | on (provider-request view only)
```

`smart_compaction_mode` defaults to `on`; the canonical history is never modified:

| Mode | Behavior |
|------|----------|
| `off` | Send the full canonical history, except when it exceeds the model window (a hard budget still evicts). |
| `dry_run` | Compute savings diagnostics and emit `ContextCompaction` with phase `dry_run`, but still send the full history. |
| `on` | Send a compact cloned provider view fitted to `context_window - max_tokens`; session JSON / `AgentLoop.messages` stay complete. |

### `[hooks]` — Lifecycle Hooks

```toml
# Shell commands that run at various lifecycle points
[hooks]
session_start = []
session_end = []
pre_tool_use = []
post_tool_use = []
post_tool_failure = []
approval_requested = []
subagent_start = []
subagent_stop = []
```

Each hook is an object with:

```toml
[[hooks.session_start]]
command = "echo 'session started'"
matcher = ""        # Optional regex to match on
blocking = false    # If true, waits for completion
```

### `[web]` — Web Request Settings

```toml
[web]
timeout_secs = 15
max_fetch_chars = 25000
default_search_limit = 5
user_agent = "nca/0.5 (+https://github.com/user/native-cli-ai)"
# Search backends, tried in order until one returns results for the query.
# Keenable is the keyless primary; keyed APIs and HTML scrapers are fallbacks.
search_backends = ["keenable", "exa", "tavily", "serper", "brave-api", "brave", "duckduckgo", "bing", "mojeek"]
# User agent for search requests only. Search engines block clients that announce
# themselves as bots, so this defaults to a browser agent, not `user_agent`.
# search_user_agent = "Mozilla/5.0 (...) Chrome/131.0.0.0 Safari/537.36"

[web.search_keys]
# Optional. Keyed APIs without keys are skipped, not reported as failures.
# keenable  = "..."   # optional; or KEENABLE_API_KEY
# exa       = "..."   # or EXA_API_KEY
tavily    = "tvly-..."
serper    = "..."
brave-api = "..."
```

### Search backends

| Backend | Needs a key | Env fallback | Notes |
|---|---|---|---|
| `keenable` | no (optional) | `KEENABLE_API_KEY` | Primary keyless search API; a key selects its authenticated endpoint |
| `parallel` | no | — | Opt-in search through Parallel's public MCP server |
| `specstream` | yes | `SPECSTREAM_API_KEY` | Opt-in search through SpecStream's MCP server |
| `exa` | yes | `EXA_API_KEY` | Neural search with extracted highlights |
| `tavily` | yes | `TAVILY_API_KEY` | `search_depth = "basic"` |
| `serper` | yes | `SERPER_API_KEY` | Google results via Serper |
| `brave-api` | yes | `BRAVE_API_KEY` | Official Brave Search API |
| `brave` | no | — | Scrapes search.brave.com; rate limited under load |
| `duckduckgo` | no | — | Unreachable on some networks |
| `bing` | no | — | Sometimes answers with results for a different query; those are rejected |
| `mojeek` | no | — | Often serves a bot challenge |

Keenable is tried first using its public endpoint. If it fails or returns no relevant
results, nca tries keyed APIs when their keys are configured, then the keyless HTML
scrapers. Scraper results are accepted only when the query is visible in them, so a decoy
response is rejected instead of being handed to the model as fact. When every backend
fails, `web_search` returns an error naming each one rather than an empty result.

To try Parallel first with Keenable as a fallback, set:

```toml
[web]
search_backends = ["parallel", "keenable"]
```

When nca reaches `parallel` in the list, it sends the search query to
`https://mcp.parallel.ai/mcp` as both the objective and the search query. These
requests are anonymous and use the versioned `nca` User-Agent so Parallel can
measure aggregate usage. The browser User-Agent setting applies to the other
search backends.

To try SpecStream first with Keenable as a fallback, set a key and the order:

```toml
[web]
search_backends = ["specstream", "keenable"]

[web.search_keys]
specstream = "..." # or set SPECSTREAM_API_KEY
```

When nca reaches `specstream` in the list, it calls the `search_web` tool on
`https://api.specstream.ai/mcp?tools=search` with the query, the result limit and
`speed = "fast"`, and sends the key as a bearer token. Without a key the backend is
skipped.

### Using the editor's search in ACP mode

ACP clients send their own MCP servers in `session/new`. nca now connects those servers
for the session, so a search MCP server that the editor already runs becomes a normal
tool. Servers declared in the workspace config win if a name collides. Only `stdio` and
streamable `http` servers are connected; `sse` and the unstable `acp` transport are
skipped with a warning, since nca has no client for them.

### `[ui]` — Interface Settings

```toml
[ui]
editor = ""              # External editor command (e.g., "vim", "code --wait")
theme = ""               # UI theme (optional)
hide_tips = false         # Hide usage tips
scroll_speed = 3          # Scroll speed in TUI
mouse_capture = true      # false lets the terminal select and copy text (wheel scrolling is off; use PageUp/PageDown)
onboarding_completed = false
```

### `[pricing]` — Cost Estimates

Costs in the TUI sidebar, the status bar, and `CostUpdated` events use per-model prices in USD per million tokens. Each model id can have an entry:

```toml
[pricing."my-model"]                # replace with the model id and your provider's rates
input_per_mtok = 1.00               # uncached prompt tokens
output_per_mtok = 4.00              # generated tokens
cached_input_per_mtok = 0.25        # optional: prompt tokens served from cache (default: input price)
cache_write_per_mtok = 1.25         # optional: prompt tokens written to cache (default: input price)
```

Built-in prices cover Anthropic models, OpenAI Standard-tier models with flat prices, and `MiniMax-M3.1-Flash`. An entry here overrides the built-in price. A model with no price shows `cost n/a` and its tokens still count. Models whose price depends on prompt length (such as `gpt-6-luna`, `claude-haiku-5-5`, and `MiniMax-M3`) need an entry for the rate your prompts fall under.

The cache hit percent (`cached N%`) shows how much of the prompt the provider served from its cache. It needs a provider that reports cache usage.

---

## Environment Variables

Environment variables override config file values.

### Provider Selection and Keys

| Variable | Description |
|----------|-------------|
| `NCA_DEFAULT_PROVIDER` | Override default provider (`minimax`, `openrouter`, `anthropic`, `openai`) |
| `NCA_MODEL` | Override the active model |
| `MINIMAX_API_KEY` | MiniMax API key |
| `MINIMAX_BASE_URL` | MiniMax API base URL |
| `MINIMAX_MODEL` | MiniMax model name |
| `OPENAI_API_KEY` | OpenAI API key |
| `OPENAI_BASE_URL` | OpenAI-compatible base URL |
| `OPENAI_MODEL` | OpenAI model name |
| `ANTHROPIC_API_KEY` | Anthropic API key |
| `ANTHROPIC_BASE_URL` | Anthropic API base URL |
| `ANTHROPIC_MODEL` | Anthropic model name |
| `OPENROUTER_API_KEY` | OpenRouter API key |
| `OPENROUTER_BASE_URL` | OpenRouter base URL |
| `OPENROUTER_MODEL` | OpenRouter model name |
| `OPENROUTER_SITE_URL` | OpenRouter site URL header |
| `OPENROUTER_APP_NAME` | OpenRouter app name header |

### Runtime Behavior

| Variable | Description |
|----------|-------------|
| `NCA_EDITOR` | Override external editor command |
| `NCA_EDITOR_MODE` | Set to `vi` or `vim` for vi keybindings in REPL |
| `NCA_MEMORY_PATH` | Override memory file path |
| `NCA_WEB_TIMEOUT_SECS` | Override web request timeout |
| `NCA_WEB_MAX_FETCH_CHARS` | Override max characters for web fetches |
| `NCA_DEBUG_REQUEST` | Enable debug logging for MiniMax requests |
| `NCA_SKIP_CONTEXT_API` | Set to `1` to skip provider model API queries |
| `NCA_CONTEXT_API_CACHE_TTL_SECS` | Cache TTL for model context API |
| `XDG_RUNTIME_DIR` | IPC socket directory (fallback: `/tmp/nca/`) |

### Orchestration (CI/Automation)

| Variable | Description |
|----------|-------------|
| `NCA_ORCH_NAME` | Orchestrator name |
| `NCA_ORCH_RUN_ID` | Orchestration run identifier |
| `NCA_ORCH_TASK_ID` | Task identifier |
| `NCA_ORCH_TASK_REF` | Task reference |
| `NCA_ORCH_PARENT_RUN_ID` | Parent run ID |
| `NCA_ORCH_CALLBACK_URL` | Callback URL for orchestrator |
| `NCA_ORCH_META_*` | Arbitrary metadata (prefix stripped, key lowercased) |

---

## Example Configurations

### Minimal Setup

```toml
# ~/.local/share/ncacli/config.toml
[provider]
default = "minimax"

[provider.minimax]
api_key = "your-key-here"
```

### Multi-Provider Setup

```toml
# ~/.local/share/ncacli/config.toml
[provider]
default = "minimax"

[provider.minimax]
api_key_env = "MINIMAX_API_KEY"

[provider.anthropic]
api_key_env = "ANTHROPIC_API_KEY"

[provider.openai]
api_key_env = "OPENAI_API_KEY"

[model.aliases]
fast = "gpt-6-luna"
smart = "claude-sonnet-5-5"
default = "MiniMax-M3.1-Flash"
```

### CI/Automation Setup

```toml
# .nca/config.local.toml (in the project)
[permissions]
mode = "bypass-permissions"

[session]
max_turns_per_run = 50
auto_compact_on_finish = true
```

### Workspace with Custom Instructions and MCP

```toml
# .nca/config.local.toml
[harness]
project_instructions_path = ".ncarc"
local_instructions_path = ".nca/instructions.md"

[[mcp.servers]]
name = "database"
command = "npx"
args = ["-y", "@modelcontextprotocol/server-postgres"]
env = { DATABASE_URL = "postgresql://localhost/mydb" }
enabled = true
```
