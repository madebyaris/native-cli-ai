# Performance optimizations vs fx v0.0.21

Status: implemented on `cursor/fx-perf-optimizations-87a6`, based on `main` @ `d922dbe` (v0.71.0, includes PR #112). Same-machine Linux numbers are in the pull request.

This plan records what the Astra 6.3 audit claimed, what the current tree actually does, and the changes that will land in this PR. P2 search/index and login-shell caching stay out of this PR.

## Verified causes (pre-change behavior on `main` @ `d922dbe`)

| Claim | Verdict | Evidence |
|---|---|---|
| Session listing and `-r` deserialize every saved chat | Confirmed | `list_sessions()` calls `store.load_snapshot()` per id; `load_snapshot()` loads full `SessionState`. `latest_session_id()` calls `store.load()` per id. |
| Read-only CLI commands pay for a multi-thread runtime, tracing, signals, and workspace migration | Confirmed | `main()` always builds a multi-thread Tokio runtime except ACP. `NcaConfig::load_for_workspace()` always calls `migrate_workspace_data_if_needed()`, which creates the workspace cache and writes `workspace.json`. |
| `--help` / `--version` already exit from clap | Confirmed | `Cli::parse()` runs before runtime setup. Those paths should stay on clap. |
| MCP discovery blocks session startup | Confirmed | `Supervisor::create_inner()` waits on `spawn_blocking(load_mcp_tools)`, which connects, lists tools, and shuts down every enabled server in sequence. Tool calls already reconnect per invocation. |
| TUI waits on a fixed poll timeout | Confirmed | After checking `version_rx`, `run_blocking` calls `crossterm::event::poll` for 66 ms while busy and 250 ms while idle. A streamed token cannot wake that poll. |
| Resume rebuilds context and the system prompt twice | Confirmed | `create_inner()` builds the context manager and refreshes the prompt; `resume_with_ipc()` repeats both after restoring messages. |
| `read_file` loads the whole file | Confirmed | `tokio::fs::read_to_string` then `read_window`. The ledger already stores a content hash, not the file body. The hash still needs a full scan; the returned window does not need the whole `String`. |
| Ledger retains full file contents | Out of date | `FileLedger` stores `u64` hashes only. |
| Idle RSS is dominated by the binary | To remeasure | PR #112 already set `opt-level = "s"` and fat LTO. Further size work is feature/dependency audit, not a speculative allocator swap. |

`-r` still selects the session with the latest `updated_at`. Default interactive auto-resume still uses `LastSessionStore`. Those stay distinct.

CLI tests write sessions under `<workspace>/.nca/sessions` and rely on load-time migration into the product home. Read-only commands must still *read* that legacy directory when the product-home store is empty, without copying or creating cache directories.

## Changes in this PR

### 1. Session metadata index

Add `crates/runtime/src/session_index.rs`. Session JSON files remain authoritative.

- Persist `sessions.idx` (does not end in `.json`, so directory listing cannot treat it as a session).
- Store `SessionSnapshot` fields only: no messages.
- Update the index on `SessionStore::save` and `delete`.
- Rebuild from snapshot-only deserialization when the index is missing, corrupt, or the session-file count disagrees.
- Keep a `latest.idx` pointer for `-r`, validated against the session file; fall back to the index, then a scan.
- Write snapshots atomically. Coordinate writers with a lock file.
- `list_sessions` and `latest_session_id` use the index. `status` deserializes snapshot fields without building messages.

### 2. Lightweight read-only CLI dispatch

- `sessions`, `status`, `mcp`, `config`, `doctor`, and `models` (cached path) skip the multi-thread runtime, signal handler, and mutating migration.
- Add `NcaConfig::load_for_workspace_readonly()`: same merge order, no cache creation, no migration writes.
- Resolve sessions from the product home, then the legacy `.nca/sessions` directory if the product store is empty.
- Keep clap's `--help` / `--version` early exit.

### 3. Cached MCP tools with lazy connect

- Cache discovered tool schemas under the workspace cache, keyed by server identity, command/args/url, cwd, env *names*, header names, and a schema version. Do not store secret values.
- On startup, register cached tools without spawning servers.
- On cache miss, discover (parallel across servers) and write the cache.
- First tool call still connects, as today.
- Safe-mode and `expose_in_safe_mode` stay unchanged.

### 4. Event-driven TUI rendering

- Blocking terminal-input thread forwards events to a channel.
- State-version updates wake the render loop immediately.
- First assistant text draws without waiting for the 66 ms poll.
- Busy animation still ticks around 120 ms. Idle loop does not redraw identical frames.

### 5. Resume initialization

- On resume, skip the first context-manager build and system-prompt refresh in `create_inner`.
- Build both once after restored messages and the session model are in place.

### 6. File-read memory

- Stream the file, hash the full contents for the ledger, and keep only the requested window in memory.
- Preserve line-range semantics, UTF-8 errors, and the existing header text.

### 7. Binary size

- Replace Tokio `features = ["full"]` with the features the workspace actually uses, if the release build and tests stay green.
- Keep PR #112's `opt-level = "s"` / fat LTO unless a measured size win does not regress startup.

## Benchmarks

Commit `scripts/bench/` so later PRs can rerun:

- CLI `--help`, `--version`, `status --json`, `sessions --json`
- Session listing and latest-id selection at 100 / 1,000 / 10,000 sessions
- MCP warm-cache startup with mock servers
- Release binary size
- RSS for a one-session `status` process and after synthetic file reads where the harness can drive them

Compare against the pre-change `nca` binary and against `fx` v0.0.21 on the same machine when the fx CLI can run the equivalent command. Report published fx numbers only when a same-machine measurement is not comparable.

## Out of scope

- ACP session resume/close and steering
- Search backend replacement and workspace file-inventory cache
- Login-shell environment reuse
- Changing `-r` to mean last-session pointer
