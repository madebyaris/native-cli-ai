# ACP performance: CPU, memory, startup, and tokens

Status: in progress.

## Why

The [fx vs nca benchmark](https://troupe-harness-bench.pages.dev/) (23 December 2026, fx 0.0.21, nca 0.70.0, Linux container) reports nca behind fx on every resource it measured, and using more input tokens on most tasks:

| Measure | fx | nca |
|---|---|---|
| Startup, `initialize` + `session/new` | 12 ms | 197 ms |
| RSS, one new chat | 8.1 MB | 27.1 MB |
| CPU, 20,000-chunk stream | 0.37 s | 5.30 s |
| CPU, 20 turns / 40 requests | 0.49 s | 1.48 s |
| Input tokens, failing build | 56k | 124k |
| Input tokens, log investigation | 201k | 418k |

## Causes found in the code

1. **HTTP clients.** `mcpr` is an unused dependency of `nca-core`. It turns on reqwest's default TLS backend, so Linux builds use OpenSSL, and every client loads the system CA bundle again. A session builds one client for the provider, one per web tool, and one or more for model limits.
2. **One file write per token.** The ACP event pump clones, serializes, and writes every text delta to the event log on its own. Each write is a trip through the blocking thread pool.
3. **Thread hand-offs.** Each delta crosses four tasks on a multi-thread runtime, which wakes a worker for each hop.
4. **Failed commands lose their output.** `format_tool_result` sends only `error` when `success` is false. The shell and validation tools put the compiler or test output in `output`, so the model sees the text `tool failed` and has to run the command again another way.
5. **Bulky search results.** `search_code` returns pretty-printed JSON with about ten fields per match.
6. **An extra request after edits.** The harness asks the model to verify its edits unless `run_validation` succeeded. A passing `make test` through `execute_bash` does not count.
7. **Repeated work per turn.** Each turn runs `git` in a subprocess and parses the whole saved session to read one list.

## Changes

1. Drop `mcpr`. Share one lazily built HTTP client across providers, web tools, and model lookups.
2. Merge queued text deltas before they become events. Write streamed text to the event log when it is flushed to the client, not per token.
3. Run `nca acp` on a current-thread runtime. Other commands, including the TUI, keep the multi-thread runtime.
4. Send the output of a failed command to the model, with the exit status.
5. Return search results as compact text grouped by file.
6. Count a passing test, build, or lint command through `execute_bash` as verification.
7. Read the branch from `.git/HEAD`, and read only the metadata when merging child sessions on save.
8. Kill the whole process group when a command is cancelled or times out, so it stops using CPU and memory.
9. When reasoning uses up the output limit, ask once for a smaller step before failing.
10. Keep the TUI out of ACP: a test checks that `nca-acp` and what it depends on never depend on `nca-tui`.

## Not in this change

Steering during a turn, sending reasoning text to the client, session resume and close, images for unknown model names, and advertising HTTP MCP support. The benchmark page lists these as gaps, but they are features, not performance work.
