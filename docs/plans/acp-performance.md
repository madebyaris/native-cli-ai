# ACP performance: CPU, memory, startup, and tokens

Status: implemented.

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
6. Count a passing test, build, or lint command through `execute_bash` as verification, when its exit status decides the result of the command line.
7. Read the branch from `.git/HEAD`, and read only the metadata when merging child sessions on save.
8. Kill the whole process group when a command is cancelled or times out, so it stops using CPU and memory.
9. When reasoning uses up the output limit, ask once for a smaller step before failing.
10. Keep the TUI out of ACP: a test checks that `nca-acp` and what it depends on never depend on `nca-tui`.

11. Keep both ends of long command output, 16,000 characters in all, and save the captured output to a file the model can search.

## Results on macOS

Median of 3 runs against a local fake model server, release builds.

| Measure | nca before | nca after | fx |
|---|---|---|---|
| Startup, cold / warm | 17.8 / 9.4 ms | 9.0 / 5.7 ms | 5.2 / 4.7 ms |
| RSS, one chat | 16.9 MB | 15.5 MB | 4.9 MB |
| Footprint, one chat | 4.8 MB | 4.0 MB | 2.0 MB |
| RSS, after 20 turns | 19.1 MB | 17.5 MB | 8.4 MB |
| Threads | 12 | 4 | 4 |
| CPU, 20 turns | 0.143 s | 0.036 s | 0.058 s |
| CPU, 20,000 chunks at full speed | 0.871 s | 0.077 s | 0.136 s |
| CPU, 20,000 chunks at a steady pace | 1.561 s | 0.565 s | 0.475 s |

Size of one tool result as the model receives it, in characters:

| Tool call | Before | After |
|---|---|---|
| `search_code` with 347 matches, 100 shown | 29,219 | 6,067 |
| `search_code` with context lines | 29,999 | 9,532 |
| Failed build with 18,000 lines | 11 (`tool failed`) | 16,028, with a path to the full log |

The page's per-task token counts need its tasks and models, so they have not been measured again.

## Not in this change

Steering during a turn, sending reasoning text to the client, session resume and close, images for unknown model names, and advertising HTTP MCP support. The benchmark page lists these as gaps, but they are features, not performance work.
