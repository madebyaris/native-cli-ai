# nca performance harness

Reproducible wall-time, memory, and binary-size measurements for `nca`. The harness does not need live model credentials.

## Build

```bash
cargo build --release --bin nca
```

## Run

```bash
python3 scripts/bench/bench.py all \
  --nca ./target/release/nca \
  --output /tmp/nca-bench.json
```

Compare two `nca` binaries, and optionally `fx`:

```bash
python3 scripts/bench/bench.py all \
  --nca ./target/release/nca \
  --baseline /tmp/nca-baseline \
  --fx /tmp/fx-bin/fx \
  --output /tmp/nca-bench.json \
  --markdown /tmp/nca-bench.md
```

Individual groups: `startup`, `sessions`, `resume`, `binary`, `memory`, `mcp`, `acp`.

## Methodology

- Warm-cache process start: fresh process, executable and fixtures already in the page cache.
- `/bin/true` is reported as the process-execution floor and is not subtracted from headline numbers.
- Session fixtures use the real `SessionState` JSON schema.
- Isolated `HOME` / `NCA_HOME` keep the host product directory untouched.
- RSS is read from `/proc/<pid>/status` (`VmRSS`) on Linux.

See `docs/plans/fx-perf-optimizations.md` for the optimization plan these measurements track.
