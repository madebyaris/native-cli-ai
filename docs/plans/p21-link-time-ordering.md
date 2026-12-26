# P2.1: link-time function ordering for Linux release builds

Status: implemented on branch `cursor/p21-link-ordering-3841` (draft PR, not merged).

## Goal

Place hot startup/session functions contiguously at link time on Linux release
builds, using `valgrind --tool=callgrind` profiles and `lld`
`--symbol-ordering-file`. Current Linux fresh-session RSS is ~10.8 MB
(`docs/plans/acp-performance.md`); the binary's mapped text dominates idle RSS.
Ordering hot functions onto the first pages should cut fresh-session RSS to
~6.6-6.9 MB. Merge gate: fresh RSS <= 7.5 MB and >= 75% of recorded symbols
matched between the profiled and ordered builds.

## Scope

- Zero Rust source changes. No `.rs`, `Cargo.toml`, or `Cargo.lock` edits. The
  release profile (`opt-level = "s"`, fat LTO, `codegen-units = 1`,
  `strip = true`, `panic = "abort"`) stays untouched.
- Linux release builds only. macOS and Windows steps in
  `.github/workflows/release.yml` stay untouched.
- Generated `order.txt` files are never committed (symbol names carry rustc
  hashes and must be regenerated on every release build).

## How it works

`scripts/release/build/ordered-build.sh <repo_dir> <out_dir>` runs three steps:

1. **Profile build.** `nca-cli` in release mode with the symbol table kept
   (`CARGO_PROFILE_RELEASE_STRIP=none`). Everything else matches the final
   build exactly, including `debuginfo=0`: measured locally, `debuginfo=1`
   changes rustc crate disambiguators and renames most symbols (only ~2k of
   ~17k symbols shared between debuginfo 0 and 1 builds), which would make
   the ordering file miss ~94% of its entries in Pass 2. The symbol table
   alone gives callgrind the function names it needs.
2. **Training run.** The profile binary runs `--help`, `sessions --json`, and
   a short offline ACP session (`initialize`, `session/new`, one short
   `session/prompt` against a local fake provider, `session/list`) under
   `valgrind --tool=callgrind`. The fake provider is a loopback stub in
   `training_acp.py`; no external network and no real API keys are involved.
3. **Order generation.** `cg_order.py` parses `callgrind.out.*` plus the
   profile binary's symbol table (`nm`), emits a deduplicated ordering file
   to `<out_dir>/order.txt`, and enforces the >= 75% matched-symbols gate,
   exiting non-zero below it. Ordering is by phase first, cost second:
   startup symbols, then symbols touched by `initialize` alone, then
   symbols first touched by `session/new`, then the remaining recorded
   symbols hottest-first, then every remaining text symbol. The phase
   tiers matter because fresh-session RSS is the pages faulted in during
   startup and first-session creation; cost-only ordering across the full
   training run measured no better than baseline (see PR notes).
4. **Ordered build.** The final release binary is built with
   `-C link-arg=-Wl,--symbol-ordering-file=<out_dir>/order.txt` (preserving
   any existing `RUSTFLAGS`) and `lld`
   (`-C link-arg=-fuse-ld=lld` where needed; see below), copied to
   `<out_dir>/nca`, and stripped there. Two measured details matter:
   the ordering file is passed under a per-invocation unique path
   (cargo does not track the file's contents and can otherwise restore
   the previous binary without relinking), and Pass 2 keeps
   `strip=none` and strips the copy with binutils `strip` afterwards
   (with rustc's `strip=true` the layout changes and the ordering does
   not take effect on rustc 1.101; post-link strip preserves the
   ordered `.text` byte for byte).

## Cross-compilation

`.github/workflows/release.yml` builds `aarch64-unknown-linux-gnu` on the
native `ubuntu-24.04-arm` runner, and `x86_64-unknown-linux-gnu` on
`ubuntu-latest`. Both Linux targets therefore run `ordered-build.sh`
natively: valgrind executes the host binary directly, with no qemu involved.
For `aarch64-unknown-linux-gnu` the script passes `-fuse-ld=lld`
explicitly; on `x86_64` with Rust >= 1.90, `lld` is the default linker, and
the script still passes `-fuse-ld=lld` explicitly when `ld.lld` is present
so `--symbol-ordering-file` support does not depend on the default.

If the script is ever run on a non-Linux host or a cross target it cannot
profile natively, it fails loudly instead of silently producing an unordered
binary.

## Workflow changes

In `.github/workflows/release.yml`, Linux build jobs only:

- Install `valgrind` and `lld` alongside `libssl-dev` and `pkg-config`.
- Replace the plain `cargo build` step with
  `bash scripts/release/build/ordered-build.sh . "$RUNNER_TEMP/ordered"`,
  then copy `"$RUNNER_TEMP/ordered/nca"` to
  `target/${{ matrix.target }}/release/nca` so the existing Package step is
  unchanged.

## Verification

- YAML syntax, `bash -n`, and `python3 -m py_compile` on the new scripts.
- Baseline unordered release binary vs ordered binary, alternating runs,
  medians of >= 7 samples: fresh ACP session RSS and PSS from
  `/proc/<pid>/smaps_rollup`, mapped executable text (`r-xp`) from
  `/proc/<pid>/smaps`, `--help` startup time, binary file size, and the exact
  symbol match percentage from `cg_order.py`.
- `git diff --stat` shows zero `.rs` / `Cargo.toml` / `Cargo.lock` changes;
  `cargo fmt --check --all`, clippy, and workspace tests still pass.
