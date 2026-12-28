# nca

<p align="center">
  <img src="docs/images/nca-readme-run.svg" alt="nca running a task in the terminal" width="720" />
</p>

<p align="center">
  <strong>Rust-native coding agent. Single binary. Terminal-first.</strong><br />
  <sub>v0.72.0 — instant ACP session creation, faster session listing and long replies, and a leaner Linux binary</sub>
</p>

<p align="center">
  <a href="#install">Install</a> ·
  <a href="#quick-start">Quick start</a> ·
  <a href="#whats-new-in-0720">What's new</a> ·
  <a href="#commands">Commands</a> ·
  <a href="#providers">Providers</a> ·
  <a href="#performance">Performance</a> ·
  <a href="#documentation">Docs</a>
</p>

---

`nca` is a coding agent that ships as one Rust binary. Run it in a full-screen TUI, a line REPL, a one-shot task, or a background session you can attach to later. It also serves desktop clients over the [Agent Client Protocol](https://agentclientprotocol.com) and emits JSON or NDJSON for scripts.

## Highlights

- **Three ways to run:** interactive TUI, line REPL, and one-shot or background sessions
- **Sessions you can pick up later:** saved as JSON plus event logs, with resume, parent/child lineage, and git-worktree isolation for child agents
- **Context that fits the model window:** older turns are compacted while tool calls stay whole
- **Many providers:** MiniMax (default), Command Code, OpenAI, Anthropic, OpenRouter, TrustedRouter, Alibaba DashScope, and custom endpoints
- **Built-in tools and MCP:** files, search, shell, web, questions, and MCP servers over stdio or HTTP
- **Skills:** discovered from `AGENTS.md`, project folders, and user folders
- **Desktop clients:** T3 Code, Zed, Termul, and any ACP v1 client — runs on a single-threaded runtime, with the `nca-acp` crate kept free of TUI dependencies
- **Fast and lean:** `3.5 ms` warm ACP startup on Linux, `11.9 MB` RSS after 20 turns, and compact tool outputs that keep token usage low

## What's new in 0.72.0

**Faster startup and session listing**

- **No network wait on `session/new`:** ACP session creation and load answer from the disk-cached model catalog and context window at once (or built-in ids where the provider needs no network), instead of fetching the live catalog first. The live lookup runs in the background and is applied when the next turn starts, so clients still converge on the real catalog; providers that report no window are negative-cached so later starts do not repeat a fruitless lookup. A prompt that is large next to the fallback window waits briefly (2s) for the lookup so it is not fitted against a wrong window.
- **Append-only session index with a recent page:** session saves append one log record plus an O(1) recent-page update instead of rewriting the whole index, and deletes append a tombstone. Short unfiltered listings — CLI sessions within 256 rows, `-r`/`latest`, and ACP `session/list` within its 100-row cap — verify and serve the recent page (newest 256 rows) directly; anything filtered or stale falls back to a full check, and a damaged index is rebuilt from the session files, which remain the sole source of truth.
- **Faster listing and read-only commands:** inspection commands skip mutating startup work, overlapping session saves are serialized so they cannot finish out of order, and `read_file` bounds long unterminated lines by character count instead of rescanning them.

**Long-reply hot path**

- **Less per-chunk work while streaming:** ACP prompt turns run in their own tokio task, OpenAI- and Anthropic-compatible streaming chunks parse into borrowed `&str` structs on the common text/reasoning path instead of a `serde_json::Value` tree (errors, usage, tool calls, and escaped strings still fall back to the existing path unchanged), ACP event-log appends go through `std::fs::File` instead of a blocking-pool hop per screen update, and ACP stdio uses non-blocking pipes when stdin/stdout are actually FIFOs.
- **16ms paced reads:** provider streams coalesce a trickle to roughly one read per 16ms screen update, while slow arrivals flush immediately and already-buffered bursts drain at once instead of being stretched by a pace step per socket read.

**Everyday speed and reliability**

- **Cached MCP schemas and a more responsive TUI:** MCP tool schemas are cached with hashed, length-framed fingerprints, and the TUI wakes promptly on state changes (pausing input while an external editor owns the terminal).
- **ACP sessions finish cleanly on EOF:** when `nca acp` ends on a clean stdin EOF, any turn still running is aborted and every live session is finished through the normal save/index path — `completed` for a successful or never-prompted session, `error` for a failed last turn, and `cancelled` for a cancelled or EOF-aborted turn — instead of staying `running` in the saved JSON. Terminal statuses loaded from disk are preserved.
- **Leaner Linux release builds:** Linux release binaries are linked with link-time function ordering — a callgrind profile of `initialize`, then `session/new`, then the remaining recorded symbols, behind a ≥75% matched-symbols gate (98.61% measured) — with no Rust or Cargo changes and macOS/Windows builds unchanged. On a Linux VM (medians of 7 alternating runs), fresh ACP session RSS dropped from 10.19 MB to 6.48 MB and PSS from 8.36 MB to 4.65 MB.

<details>
<summary>Earlier releases</summary>

### 0.71.0

**ACP speed, memory, and architecture**

- **40x faster warm ACP startup on Linux:** `3.5 ms` (`5.5 ms` macOS), down from `143.8 ms`, by dropping unused `mcpr`, sharing one lazily built HTTP client with bundled root certificates, and reading `.git/HEAD` directly.
- **Half the memory:** `10.8 MB` 1-chat RSS (`8.8 MB` PSS) and `11.9 MB` after 20 turns on Linux (down from `23.6 / 25.1 MB`), using size-optimized release builds (`opt-level = "s"`, fat LTO).
- **Single-threaded ACP without TUI code paths:** `nca acp` runs on a current-thread runtime with merged deltas and batched event-log writes (cutting 20k-chunk burst CPU by ~9x), enters before any terminal code is reached, and keeps the `nca-acp` crate (and crates below it) test-enforced free of `nca-tui` and terminal dependencies.

**Token efficiency**

- **Compact tool output:** `search_code` returns concise text grouped by file instead of verbose JSON, and shell outputs are trimmed to 8,000 characters (head + tail) with captured output saved to a temporary file pruned after 24 hours.
- **Fewer wasted turns:** failed shell and validation commands now return their actual output and exit status, and passing checks run through `execute_bash` count as edit verification. On real-model ACP tasks (`deepseek-v4-1-flash-1214`, 8 tasks × 3 repeats × 3 clients = 72 runs), median input tokens dropped **55%** vs `0.70.0` and **22%** vs `fx 0.0.21`.

**Reliability**

- **Connection reuse and bounded catalog cache:** OpenAI-compatible SSE streams drain cleanly after `[DONE]` to keep pooled connections reusable, and `/v1/models` lookups use per-key single-flight locking with expired-entry eviction.
- **Reasoning output-limit recovery:** when a reasoning model exhausts `max_tokens` before producing visible output or a tool call, `nca` retries up to twice per step (resetting on progress) with progressively firmer guidance, still failing loudly if all retries hit the limit.
- **Clean process-tree teardown on Windows:** cancelled or timed-out commands use a Windows Job Object (matching Unix process groups) so child processes never leak.

### 0.70.0

**TUI**

- **Prompt history.** `Up` and `Down` recall previous prompts.
- **Ctrl+C** stops the running turn or clears the input. Press it twice within two seconds to exit.
- **`/mouse`** hands the mouse back to the terminal, so you can drag to select and copy.
- **`/new` starts a real new session** with its own event log, socket, and todos. The old one stays resumable.
- **Custom providers** that already have a base URL and key no longer see the onboarding screen.
- Fixed a crash when closing the command palette.

**Sub-agents**

- Children in a git worktree now write inside it, read the project's memory, and commit their work on their own branch.
- You see their progress live, and the parent session lists them.

**Output, memory, and tokens**

- **Styled replies** in the terminal: headings, tables, and highlighted code. Piped output stays plain, and the default log level is now `warn`.
- **Memory keeps a short note** of each session instead of the transcript. Delete notes with `/memory forget <id>`.
- **Token counts:** gateways that repeat usage are counted once, and the TUI shows the current context size next to the session totals.
- The agent is now told to answer from instructions and memory when they already cover the question, before exploring.
- Sub-agent worktrees, the branch picker, skill installs, and autoresearch ignore an inherited `GIT_DIR`, so they no longer write to the wrong repository when `nca` runs from a git hook. Shell commands the agent runs still inherit it.

### 0.69.0

- **Recommended answers.** When the agent asks a question, the option it recommends is marked **(recommend)** and pre-selected. Press Enter or run `/auto-answer` in the TUI to take it. This works in the TUI, the CLI, and ACP clients.
- **Question form fixed in desktop clients.** ACP clients now get the options as a choice list, plus an optional field for a custom answer. Before this, they got a single free-text box and never showed the options ([#90](https://github.com/madebyaris/native-cli-ai/issues/90)). Clients without form support see the question and its options in the transcript.

### 0.68.1

- **200k fallback context window** for unlisted models (was 32k), so early turns no longer compact aggressively.
- **Higher default output budget** of 32,768 tokens (was 8,192), so reasoning models don't run out before they reply.
- **Clearer ACP output-limit messages** before `StopReason::MaxTokens`.

### 0.68.0

- **Opt-in Parallel MCP web search.** Add `"parallel"` to `web.search_backends`, for example `search_backends = ["parallel", "keenable"]`. No API key needed. See [Configuration](docs/documentation/configuration.md).
- **Fixed TUI external editor** (`/editor`, `Ctrl+X e`). The editor gets the real terminal, and the TUI redraws afterward.

### 0.67.0

- **Command Code provider** (`commandcode`). Set `COMMAND_CODE_API_KEY`. Claude models route to the messages API automatically. See [Providers](docs/documentation/providers.md).
- **Raw completion mode** (`nca run --raw`). Direct model calls with no agent prompt, no workspace context, and no tools. Supports multi-model sweeps, `--max-cost`, and JSONL logs.
- **Secret leak scanner** (`nca check-leaks <path>`) finds leaked keys without printing them.

### 0.66.0

- **Regex search in pickers** for models, sessions, branches, the command palette, and `/connect`.
- **Alibaba DashScope (Qwen)** provider. Set `DASHSCOPE_API_KEY` or `ALIBABA_API_KEY`.
- **Dynamic installer** and `nca --version`.
- **Word-wise editing:** `Ctrl+Left`/`Ctrl+Right` move by word, and `Ctrl+Backspace`/`Ctrl+Delete` delete by word.

### 0.6.0

- **Cost matches your provider.** Each model uses its own list price. A model with no known price shows `cost n/a`. You can add a `[pricing]` entry. See [Configuration](docs/documentation/configuration.md).
- **Cache hit share** shown in the TUI sidebar and status bar (`cached N%`).
- **Compaction keeps the conversation.** The summary now sees the real messages.
- **Search fallback chain.** `web_search` tries Keenable first, then keyed APIs, then keyless engines.
- **ACP editors can supply MCP servers** through `session/new`.
- **New default models:** MiniMax-M3.1-Flash, `gpt-6-luna` (OpenAI and OpenRouter), and `claude-sonnet-5-5` (Anthropic). If you want the previous models, set `[model]` and `[provider]` in config.

### 0.5.5

- **ACP desktop clients** (`nca acp`), with streamed replies, tool cards, approvals, plans, modes, a model picker, and session load and delete.
- **Context always fits** the model window. Old groups are evicted oldest first, and tool groups stay whole.
- **Prompts only for dangerous actions** in default and accept-edits modes.
- **`show_image`** shows a picture in the chat.

### 0.5.0

- **Read before edit.** `edit_file`, `apply_patch`, and overwriting `write_file` need a prior `read_file` of the same file.
- **Paged reads.** `read_file` takes `start_line` and `end_line`.
- **Resilient provider calls** with backoff that honors `Retry-After`.
- **Desktop tools on macOS (preview):** `app_input` and `screen_record`. See [Desktop tools](#desktop-tools-macos).
- **Remote MCP servers** over streamable HTTP.

</details>

## Install

One line (macOS and Linux). This installs the latest release to `/usr/local/bin`:

```bash
curl -fsSL https://nca-cli.com/install | bash
```

- `NCA_INSTALL_DIR` changes the install path.
- `NCA_VERSION` pins a version.
- **Windows:** download the `.zip` from [Releases](https://github.com/madebyaris/native-cli-ai/releases) and put `nca.exe` on your `PATH`.

Pre-built archives for macOS (Apple Silicon and Intel), Linux (x86_64 and ARM64), and Windows (x86_64) are on the [Releases](https://github.com/madebyaris/native-cli-ai/releases) page.

### Build from source

Requires Rust edition 2024 (use a recent toolchain).

```bash
git clone https://github.com/madebyaris/native-cli-ai.git
cd native-cli-ai
cargo build --release
cp target/release/nca /usr/local/bin/
```

## Quick start

```bash
export MINIMAX_API_KEY="your-api-key"    # or run /connect in the TUI

nca                                                        # full-screen TUI
nca --no-tui                                               # line REPL
nca run --prompt "Explain this repository"                 # one task, then exit
nca spawn --prompt "Inspect the repo and draft a plan"     # background session
nca sessions                                               # list sessions
nca attach <session_id>                                    # attach to a running session
```

The full-screen UI opens when stdin and stdout are terminals and `--stream human` is active. Otherwise `nca` uses the line REPL or one-shot mode.

Check your setup with `nca doctor`, and inspect model selection with `nca models`.

## Commands

| Command | What it does |
|---|---|
| `nca` | Open the interactive UI. Resumes the last session unless you pass `--no-resume`. |
| `nca run --prompt ...` | Run one task in the foreground. Add `--raw` for direct completions with no agent overhead. |
| `nca spawn --prompt ...` | Start a detached session and return immediately. |
| `nca resume <id>` | Resume a saved session. |
| `nca attach <id>` | Attach to a running session over IPC. |
| `nca logs <id>` | Read or follow the event log. |
| `nca status <id>` | Show session status and metadata. |
| `nca cancel <id>` | Mark a detached session as cancelled. |
| `nca sessions` | List sessions. Filter with `--status`, `--since-hours`, or `--search`. |
| `nca models` | Show configured models. Use `--provider <name> [--grep <text>]` to inspect a live catalog. |
| `nca doctor` | Check provider readiness, skills, and config paths. |
| `nca config` | Print the effective config and resolved paths. |
| `nca memory list\|add` | Inspect or add workspace memory notes. |
| `nca skills` | List discovered skills and where each came from. |
| `nca mcp` | List configured MCP servers. |
| `nca check-leaks <path>` | Scan files for leaked API keys or secrets without printing them. |
| `nca acp` | Serve the Agent Client Protocol on stdin and stdout for desktop clients. |
| `nca index build\|show` | Build or inspect the cached CLI index. |
| `nca autoresearch once <program.md>` | Run a metric-driven research program and print parsed results. |
| `nca completion <shell>` | Generate shell completions. |

Lifecycle commands such as `spawn`, `sessions`, `status`, `models`, and `doctor` accept `--json`.

## Interactive mode

The full-screen TUI has a transcript with markdown and syntax highlighting, a composer, overlays (palette, pickers, connect wizard), approvals, structured questions, a session sidebar, and a branch chip. The line REPL is for scripts, non-TTY sessions, and `--no-tui`.

All slash commands, the command palette, autocomplete, and `/help` come from one registry. In the palette, Enter runs the command.

### Common slash commands

| Command | What it does |
|---|---|
| `/help` | Show help. |
| `/agent` | Pick an agent profile: `build`, `plan`, `review`, `fix`, or `test`. |
| `/plan` `/review` `/fix` `/test` | Run a preset turn for that profile. |
| `/skills` | Browse skills. `/{skill}` runs one. |
| `/model` | Open the model picker. |
| `/connect` | Choose a provider, enter an API key, or add a custom endpoint. |
| `/status` | Session status and health (also `/cost`, `/doctor`). |
| `/permissions` | Pick a permission mode. |
| `/compact` | Compact the session context. |
| `/copy` | Copy the last assistant reply. |
| `/todos` | Show the session todo list. |
| `/sessions` `/new` `/export` `/attach` `/logs` | Session lifecycle and inspection. |
| `/image` | Stage a clipboard or file image for the next message. |
| `/editor` | Open the external editor. |
| `/mcp` `/diff` `/thinking` `/stop` `/clear` `/exit` | Tools and turn controls. |
| `/auto-answer` | Accept the suggested answer for a pending question. |

### Keyboard shortcuts (TUI)

| Key | Action |
|---|---|
| `Ctrl+P` | Open the command palette. |
| `Ctrl+V` | Paste an image from the clipboard. |
| `Ctrl+Shift+C` | Copy the last assistant reply. |
| `Ctrl+X` then `m` `e` `l` `n` `c` `s` `a` `h` `q` | Leader shortcuts: model, editor, sessions, new, compact, status, agent, help, exit. |
| `Ctrl+Y` / `Ctrl+N` / `Ctrl+U` | Approve, deny, or always allow a pending tool. |
| `Tab` | Complete an `@` path or `/` command. Otherwise cycle the agent profile. |
| `F2` / `Shift+F2` | Cycle recent models. |
| `Ctrl+L` | Clear the transcript. |
| `Esc` | Cancel the current turn while busy. |
| `Ctrl+C` | Cancel the turn or clear the input. Press twice within two seconds to exit. |
| `Up` / `Down` | Recall previous prompts. |
| `PageUp` / `PageDown` | Scroll the transcript. |
| `! <cmd>` | Run a shell command. |
| `@ <path>` | Mention a file with fuzzy completion. |

Click the branch chip in the status line to switch or create branches.

### Images

In the TUI, attach images to the **next** message with `Ctrl+V`, `/image paste`, or `/image path/to/file.png`. `/image clear` removes staged images. MiniMax image analysis runs in Rust. If the selected model can't take images, `nca` returns an error instead of dropping them silently.

## Providers

MiniMax is the default. nca also supports Command Code, OpenAI, Anthropic, OpenRouter, TrustedRouter, Alibaba DashScope, and custom endpoints. Set the key for the provider you use:

| Provider | Environment variable |
|---|---|
| MiniMax (default) | `MINIMAX_API_KEY` |
| Command Code | `COMMAND_CODE_API_KEY` (env only; never written to config or logs) |
| OpenAI | `OPENAI_API_KEY` |
| Anthropic | `ANTHROPIC_API_KEY` |
| OpenRouter | `OPENROUTER_API_KEY` |
| [TrustedRouter](https://trustedrouter.com?utm_source=native-cli-ai) | `TRUSTEDROUTER_API_KEY` |
| Alibaba DashScope | `DASHSCOPE_API_KEY` or `ALIBABA_API_KEY` |
| Custom OpenAI- or Anthropic-compatible endpoint | `CUSTOM_PROVIDER_API_KEY` |

You can also add a provider from the TUI with `/connect`. Config loads in this order: built-in defaults, `~/.local/share/ncacli/config.toml`, `<workspace>/.nca/config.local.toml`, then environment variables. See [Providers](docs/documentation/providers.md) for details.

### Command Code and raw mode

Command Code routes non-Claude models to its chat completions API and Claude models to its messages API. Plan-blocked models are cached and flagged in `nca models`.

```bash
export COMMAND_CODE_API_KEY="your-command-code-key"

# Find models by name
nca models --provider commandcode --grep gemini

# One raw completion: no agent prompt, no workspace context, no tools
nca run --raw --provider commandcode -m google/gemini-3.8-flash \
  --system brief.md "Write 5 concise landing-page headlines."

# A/B sweep across models, with per-model output, a JSONL cost log, and a budget cap
nca run --raw --provider commandcode \
  --system brief.md --max-tokens 16000 --reasoning-effort low --temperature 0.5 \
  -m google/gemini-3.8-flash -m Qwen/Qwen4-Max \
  --out results/ --log results/calls.jsonl --max-cost 0.50 \
  "Draft launch copy for the CLI release."

# Scan the output before you share or commit it
nca check-leaks results/
```

## Desktop clients (ACP)

`nca acp` turns the same binary into an [Agent Client Protocol](https://agentclientprotocol.com) server. Desktop clients run it as a local subprocess:

```
Command: nca
Args:    acp
```

Clients get streamed replies, tool cards with file locations, approvals, plans, a model picker, permission modes, session list, load, and delete with history replay, slash commands, compaction updates, and a context-usage meter. Questions appear as a choice list with the recommended option pre-selected. `nca acp` runs on a dedicated current-thread runtime with batched event-log writes before any terminal code is reached, and an integration test keeps the `nca-acp` crate (and the crates below it) free of `nca-tui` and terminal dependencies. See [Desktop clients](docs/documentation/acp.md).

## Tools

The built-in tools cover file editing, search, diffs, patches, shell, web access, `ask_question`, and `spawn_subagent`. MCP tools load dynamically from your config. See [Tools](docs/documentation/tools.md) for parameters.

- **Search:** `search_code` returns matches grouped by file, and `query_symbols` does literal Rust symbol lookup.
- **Edits:** `edit_file` and `apply_patch` fail loudly on ambiguous matches. `replace_match` edits one search result by path, line, and column.
- **Read before edit:** existing files must be read in the session before they're changed.

### Desktop tools (macOS)

- **`app_input`** lists an app's controls, presses a control, types text into a background app, or opens an `http(s)` link in an app without taking focus. It needs Accessibility permission.
- **`screen_record`** records one window for up to 600 seconds, stops a recording, or saves a screenshot. It needs Screen Recording permission.

Both ask for approval by default and are denied in Plan and DontAsk modes. Calculator and Dia are the apps tested so far.

## Sessions, skills, and context

- **Sessions** are saved as JSON snapshots with JSONL event logs. The runtime supervisor owns lifecycle, IPC, approvals, questions, and persistence. Child sessions record their lineage and can run in their own git worktrees.
- **Skills** come from `AGENTS.md` (each `## Heading` becomes a skill), `.nca/skills/`, `~/.local/share/ncacli/skills/`, and `~/.claude/skills/`. Run `nca skills --json` to see the sources.
- **Context** is fitted to the model window on every request. Long sessions shrink instead of overflowing, and tool groups stay whole. Configure it under `[memory.context]`. The default `smart_compaction_mode = "on"` leaves saved history intact. Use `dry_run` to see the savings in `/status`.

## Output and automation

- `--stream off` prints only the final output.
- `--stream human` shows the normal terminal view.
- `--stream ndjson` emits newline-delimited event envelopes.
- `--json` is available on lifecycle commands.
- `NCA_ORCH_*` environment variables attach orchestration metadata. See [Orchestration contract](docs/orchestration.md).

## Where things live

nca stores session, memory, and cache data under the product home: `$NCA_HOME`, `$XDG_DATA_HOME/ncacli`, or `~/.local/share/ncacli/`.

| Path | What it holds |
|---|---|
| `~/.local/share/ncacli/config.toml` | Global config. |
| `<workspace>/.nca/config.local.toml` | Workspace overrides. |
| `~/.local/share/ncacli/workspaces/<id>/sessions/` | Session state (`.json`) and event logs (`.events.jsonl`). |
| `<workspace>/AGENTS.md` | Repo instructions. Each `## Heading` is also a skill. |
| `<repo>/.nca/worktrees/<session-id>` | Worktree for an isolated child session. |

The full list is in [Configuration](docs/documentation/configuration.md).

## Performance

`nca` is built to stay fast, low-memory, and token-efficient across both CLI and ACP workloads. The verified `v0.72.0` benchmarks come first, followed by the earlier `v0.71.0` comparisons; test hardware and conditions are stated for each benchmark.

### 10,000-session listing and resume

*macOS M5 Pro virtual, 6 cores, 10 GiB RAM, release build.*

| Measure | Before | `v0.72.0` |
|---|---|---|
| `nca sessions --json` (10k sessions) | 283 ms | **7.1 ms** unchanged / **8.1 ms** after save |
| `nca sessions --json --limit 1` (newest / `-r` path) | 282 ms | **4.4 ms** |
| ACP `session/list` (in-process, 10k sessions) | — | **4.0 ms** |
| Fresh CLI max RSS (10k sessions) | 33.5 MB | **11.4 MB** (-66%) |

### Instant `session/new` (zero network wait)

*macOS M5 Pro virtual.*

| Measure | Provider condition | Before | `v0.72.0` |
|---|---|---|---|
| `session/new` phase | Slow provider (`300 ms`) | 310 ms | **1.1–1.3 ms** |
| `session/new` phase | Hung provider (`12 s`) | 12,023 ms | **1.1–1.3 ms** |

### Streaming hot path

*macOS M5 Pro virtual.*

| Measure | Before | `v0.72.0` |
|---|---|---|
| 20,000 chunks @ 0.2 ms CPU | 0.45 s | **0.13 s** (-71%) |
| Slow-model chunk-to-editor median latency | 18.31 ms | **0.15 ms** |

### Low Linux memory footprint

*Linux x86_64 release build with link-time ordering.*

| Measure | Before | `v0.72.0` |
|---|---|---|
| Fresh-session RSS | 10.19 MB | **6.48 MB** (-36%) |
| Fresh-session PSS | — | **4.65 MB** (-44%) |

### ACP resource benchmarks (local fake model server, median of 5 release runs)

| Measure | `nca 0.70.0` | `nca 0.71.0` | `fx 0.0.21` |
|---|---|---|---|
| Linux warm startup (`initialize` + `session/new`) | 143.8 ms | **3.5 ms** | 1.7 ms |
| Linux RSS, 1 chat / after 20 turns | 23.6 / 25.1 MB | **10.8 / 11.9 MB** (`8.8 MB` PSS) | 7.6 / 13.8 MB |
| Linux CPU, 20 turns / 20k burst chunks | 0.380 / 0.772 s | **— / 0.087 s** | 0.080 / 0.142 s |
| macOS warm startup / 1-chat footprint | 10.2 ms / 4.7 MB | **5.5 ms / 3.9 MB** | 4.6 ms / 2.0 MB |
| macOS CPU, 20 turns / 20k burst chunks | 0.143 / 0.879 s | **0.035 / 0.079 s** | 0.059 / 0.129 s |

### Real-model ACP efficiency (`deepseek-v4-1-flash-1214`, 8 tasks × 3 repeats × 3 clients = 72 runs)

| Sum of task medians | `nca 0.70.0` | `nca 0.71.0` | `fx 0.0.21` |
|---|---|---|---|
| Input tokens | 1,409k | **633k** (-55% vs 0.70.0, -22% vs fx) | 812k |
| LLM requests | 106 | **65** (-39% vs 0.70.0, -41% vs fx) | 110 |
| Wall time | 1,207 s | **642 s** (-47% vs 0.70.0, -45% vs fx) | 1,161 s |
| API cost (list price) | Rp 1,182 | **Rp 860** (-27% vs 0.70.0, -38% vs fx) | Rp 1,396 |

On a short one-shot prompt on macOS (Darwin 27), `nca` also used ~6 MB of RAM compared with 59 MB for Grok CLI and 162 MB for Claude Code. Full methodology and per-task tables: [ACP performance](docs/plans/acp-performance.md) and [CLI speed and footprint](docs/plans/cli-speed-and-footprint.md).

## Crate layout

| Crate | Responsibility |
|---|---|
| `crates/common` | Shared config, events, sessions, messages, tool schemas, and orchestration metadata. |
| `crates/core` | Agent loop, provider abstraction, harness, skills, approvals, and tool registry. |
| `crates/runtime` | Session supervision, IPC, persistence, worktrees, memory, context management, and subagents. |
| `crates/tui` | Full-screen TUI, line REPL, slash commands, overlays, and transcript rendering. |
| `crates/acp` | Agent Client Protocol server for desktop clients. |
| `crates/cli` | The `nca` binary, clap commands, and stream rendering. |
| `crates/autoresearch` | Metric-driven research helpers and experiment runner. |

The shipped app is a single binary, `nca`.

## Documentation

Full user documentation lives in [`docs/documentation/`](docs/documentation/index.md):

| Page | What it covers |
|---|---|
| [Getting started](docs/documentation/getting-started.md) | Installation, first run, and initial config |
| [Commands](docs/documentation/commands.md) | Full CLI and flag reference |
| [Interactive mode](docs/documentation/interactive-mode.md) | TUI, REPL, slash commands, and shortcuts |
| [Configuration](docs/documentation/configuration.md) | Config files, TOML format, and environment variables |
| [Providers](docs/documentation/providers.md) | Setup for each LLM provider |
| [Tools](docs/documentation/tools.md) | Every agent tool |
| [Sessions](docs/documentation/sessions.md) | Lifecycle, persistence, resume |
| [Permissions](docs/documentation/permissions.md) | Approvals, permission modes, and safe mode |
| [Skills](docs/documentation/skills.md) | Discovery, installation, and authoring |
| [Advanced](docs/documentation/advanced.md) | Sub-agents, MCP servers, hooks, and IPC |
| [Desktop clients (ACP)](docs/documentation/acp.md) | Running nca from T3 Code, Zed, and other clients |

Design docs: [Architecture](docs/architecture.md) · [Product requirements](docs/prd.md) · [Tech stack](docs/tech-stack.md) · [Context management](docs/context-management.md) · [Orchestration](docs/orchestration.md) · [ACP performance](docs/plans/acp-performance.md)

## Funding

`nca` is an independent project built by [Aris Setia](https://github.com/madebyaris). It is not backed by a company and isn't tied to a single provider. MiniMax has supported the work through content collaboration and developer events in Indonesia.

If nca is useful to you and you want to help keep it going:

| Channel | Link |
|---|---|
| GitHub Sponsors | [github.com/madebyaris](https://github.com/madebyaris) |
| PayPal | [paypal.me/airs](https://paypal.me/airs) (arissetia.m@gmail.com) |

## License

MIT
