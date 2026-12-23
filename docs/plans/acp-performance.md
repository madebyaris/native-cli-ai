# ACP performance: CPU, memory, startup, and tokens

Status: implemented and verified (macOS, Linux, Windows, and real models via `kenari.id`).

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

1. **HTTP clients and connection reuse.** `mcpr` is an unused dependency of `nca-core`. It turns on reqwest's default TLS backend, so Linux builds use OpenSSL, and every client loads the system CA bundle again. A session builds one client for the provider, one per web tool, and one or more for model limits. Simultaneous OpenAI-compatible `/v1/models` lookups each sent their own request, and OpenAI-compatible SSE streams were dropped on `[DONE]` without draining trailing bytes, preventing connection reuse.
2. **One file write per token.** The ACP event pump clones, serializes, and writes every text delta to the event log on its own. Each write is a trip through the blocking thread pool.
3. **Thread hand-offs.** Each delta crosses four tasks on a multi-thread runtime, which wakes a worker for each hop.
4. **Mapped binary size dominates RSS.** Linux `smaps` profiling showed the binary itself accounted for ~80% of idle RSS (11.0 MB of 13.7 MB, while heap was only 320 KB).
5. **Failed commands lose their output.** `format_tool_result` sends only `error` when `success` is false. The shell and validation tools put the compiler or test output in `output`, so the model sees the text `tool failed` and has to run the command again another way.
6. **Bulky search and shell results.** `search_code` returns pretty-printed JSON with about ten fields per match, and long command output stays in the conversation on every subsequent request.
7. **Extra verification requests after edits.** The harness asks the model to verify its edits unless `run_validation` succeeded. Passing checks run through `execute_bash` did not count.
8. **Repeated work per turn.** Each turn runs `git` in a subprocess and parses the whole saved session to read one list.
9. **Reasoning exhaustion on output token limit.** When a reasoning model spent the entire output budget before emitting text or a tool call, the turn failed without asking for a smaller step (or, with a single retry, failed if two consecutive attempts hit the limit or a second step hit it later in the turn).

## Changes

1. Drop `mcpr`. Share one lazily built HTTP client across providers, web tools, and model lookups, using built-in root certificates first with a one-time fallback to OS certificates on an unknown issuer.
2. Share one `/v1/models` request between simultaneous lookups for the same cache key (per-key single-flight locking so slow endpoints do not block unrelated providers), and drain finished OpenAI-compatible SSE streams (bounded by a 1 s timeout) so connections are reused.
3. Merge queued text deltas before they become events. Write streamed text to the event log when it is flushed to the client, not per token.
4. Run `nca acp` on a current-thread runtime. Other commands, including the TUI, keep the multi-thread runtime. Keep the TUI out of ACP with an integration test (`crates/acp/tests/no_terminal_ui.rs`).
5. Build release binaries with `opt-level = "s"` and `lto = "fat"` (`strip = true`, `panic = "abort"`), cutting binary size and resident memory with negligible CPU cost.
6. Send the output of a failed command to the model with its exit status.
7. Return `search_code` results as compact text grouped by file.
8. Keep both ends of long command output, 8,000 characters in all, and save the captured output (first and last megabyte per stream) to a temporary file the model can search, pruning files older than 24 hours.
9. Count passing checks through `execute_bash` as edit verification: known test/build/lint commands when their exit status decides the command line, or other non-inspection programs.
10. Read the branch from `.git/HEAD`, and read only metadata when merging child sessions on save.
11. Kill the whole process tree on cancellation, timeout, or shutdown: process group on Unix, and a Windows Job Object with suspended start on Windows (verified on Windows Server with both `Git\bin\sh.exe` and `Git\usr\bin\sh.exe`; zero surviving descendants).
12. When hidden reasoning exhausts the output token limit before any visible output or tool call, retry up to twice per step (with a firmer second nudge) and reset the retry counter once the model makes progress, still failing loudly if all retries hit the limit.

## Results: synthetic benchmark (local fake model server)

### macOS (Apple Silicon, median of 5 runs, release builds)

| Measure | `nca 0.70.0` | `nca` (`opt=s, fat LTO`) | `fx 0.0.21` |
|---|---|---|---|
| Startup, cold / warm | 14.4 / 10.2 ms | 7.8 / 5.5 ms | 6.2 / 4.6 ms |
| RSS, one chat / five chats | 16.9 / 17.6 MB | 14.3 / 14.8 MB | 4.9 / 5.2 MB |
| Footprint, one chat | 4.7 MB | 3.9 MB | 2.0 MB |
| RSS, after 20 turns | 19.1 MB | 16.0 MB | 8.5 MB |
| Threads | 12 | 4 | 4 |
| CPU, 20 turns | 0.143 s | 0.035 s | 0.059 s |
| CPU, 20,000 chunks burst | 0.879 s | 0.079 s | 0.129 s |
| CPU, 20,000 chunks paced | 1.670 s | 0.546 s | 0.473 s |
| Binary size | — | 9.7 MB (down from 14.0 MB) | — |

### Linux (4 vCPU Ubuntu 24.04 x86_64, median of 5 runs, release builds)

| Measure | `nca 0.70.0` | Branch (`opt=3, thin LTO`) | Branch (`opt=s, fat LTO`) | `fx 0.0.21` |
|---|---|---|---|---|
| Startup, warm | 143.8 ms | 4.3 ms | 3.5 ms | 1.7 ms |
| RSS, one chat | 23.6 MB | 13.4 MB | 10.8 MB | 7.6 MB |
| PSS, one chat | 20.0 MB | 11.4 MB | 8.8 MB | 7.6 MB |
| RSS, after 20 turns | 25.1 MB | 14.9 MB | 11.9 MB | 13.8 MB |
| CPU, 20 turns | 0.380 s | 0.059 s | — | 0.080 s |
| CPU, 20,000 chunks burst | 0.772 s | 0.073 s | 0.087 s | 0.142 s |
| CPU, 20,000 chunks paced | 1.168 s | 0.372 s | 0.380 s | 0.299 s |
| Binary size | — | 17.7 MB | 11.9 MB | — |

Size of one tool result as the model receives it, in characters:

| Tool call | Before | After |
|---|---|---|
| `search_code` with 347 matches, 100 shown | 29,219 | 6,067 |
| `search_code` with context lines | 29,999 | 9,532 |
| Failed build with 18,000 lines | 11 (`tool failed`) | ~8,000 (head + tail), with path to full log |

## Results: real models via `kenari.id`

Measured over ACP through a local metering proxy (`temperature = 0.7`, `max_tokens = 16,384`) on 8 coding tasks with hidden verification checks (`bugfix`, `rename`, `edit`, `logs`, `rules`, `merge`, `build`, `spec`).

### `deepseek-v4-1-flash-1214` (3 repeats per task, 72 runs)

| Task | Pass (`old / new / fx`) | Median input tokens (`old / new / fx`) | Median requests (`old / new / fx`) | Median wall s (`old / new / fx`) | Median cost Rp (`old / new / fx`) |
|---|---|---|---|---|---|
| `bugfix` | 3/3 / 3/3 / 3/3 | 176k / **91k** / 114k | 20 / **9** / 16 | 272 / **103** / 117 | 165 / **128** / 150 |
| `rename` | 3/3 / 3/3 / 3/3 | 259k / **114k** / 136k | 18 / **12** / 19 | 101 / **62** / 109 | 215 / **134** / 184 |
| `edit` | 3/3 / 3/3 / 3/3 | **92k** / 120k / 96k | **6** / 7 / 11 | **42** / 54 / 53 | **85** / 128 / 132 |
| `logs` | 3/3 / 3/3 / 3/3 | **142k** / 147k / 144k | **10** / 14 / 20 | 84 / **75** / 128 | 126 / **120** / 167 |
| `rules` | 3/3 / 3/3 / 3/3 | 36k / **28k** / 40k | 6 / **5** / 7 | 30 / **19** / 39 | **51** / 55 / 52 |
| `merge` | 3/3 / 3/3 / 3/3 | 87k / **32k** / 57k | 14 / **6** / 12 | 67 / **28** / 52 | 58 / **38** / 57 |
| `build` | 3/3 / 3/3 / 3/3 | **53k** / 57k / 85k | 8 / **7** / 11 | **26** / 29 / 63 | 54 / **45** / 56 |
| `spec` | 3/3 / 2/3* / 2/3 | 563k / **43k** / 140k | 24 / **5** / 14 | 585 / **271** / 600 | 428 / **212** / 598 |
| **Sum of medians** | **24 / 23* / 23** | **1,409k / 633k (-55%) / 812k** | **106 / 65 (-39%) / 110** | **1,207 / 642 (-47%) / 1,161** | **1,182 / 860 (-27%) / 1,396** |

\* The single `new` failure on `spec` hit `finish_reason = "length"` twice in a row before emitting a tool call while `nca` only allowed one retry per turn. Raising the limit to two retries per step (reset on progress) brought a 3-repeat `spec` retest on `new` to **3/3 PASS** (median `59k` input tokens, `6` requests, `96 s`, `Rp 134`). Across all runs, `new` had **zero** `client closed` stream resets (compared to every `old` run closing early before EOF).

### `minimax-m3-1-flash` (1-repeat spot check before Rp 6,000 cap)

Every task that finished before the cap passed:

| Task | Input tokens (`old / new / fx`) | Requests (`old / new / fx`) | Wall s (`old / new / fx`) | Cost Rp (`old / new / fx`) |
|---|---|---|---|---|
| `rename` | 301k / **218k** / 313k | 19 / **18** / 27 | 108 / **97** / 148 | 376 / **373** / 608 |
| `edit` | 281k / **159k** / 297k | 20 / **10** / 21 | 296 / **64** / 91 | 474 / **190** / 450 |
| `rules` | cap / **92k** / 133k | cap / **11** / 17 | cap / **47** / 98 | cap / **178** / 301 |

## Not in this change

Steering during a turn, sending reasoning text to the client, session resume and close, images for unknown model names, and advertising HTTP MCP support. The benchmark page lists these as gaps, but they are features, not performance work.
