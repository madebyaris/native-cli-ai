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

## aarch64 symbol-match failure (v0.72.0) and fix

The v0.72.0 release build failed on `aarch64-unknown-linux-gnu` with
`recorded_nca=3232 matched=2222 pct=68.75%`, while `x86_64` on the same
commit passed at 98.63% with the same ~2222 matched symbols. Diagnosis:
callgrind records recursive calls as separate phantom functions named
`<symbol>'<depth>` (`foo'2`, `foo'3`, ...). On x86_64 the training run
produces only a handful of such variants (locally: 31 of 2254 recorded
names, every one a `'2` variant and every unmatched name). On aarch64,
valgrind's call-stack tracking produces on the order of a thousand extra
variants against the same matched base symbols, inflating `recorded_nca`
and dropping the ratio below the 75% gate even though the profile and
the binary agree.

Fix in `cg_order.py` (`normalize_name`): strip callgrind/demangler
decoration suffixes -- recursion `'<depth>`, clone (`.part.N`, ...),
`@plt`, `$veneer`, legacy `::h<hash>`, and v0 crate disambiguators --
count distinct normalized recorded names in the gate, and map the whole
address-alias group when `nm`/`nm -C` counts differ at one address. No
path components are removed, so a genuinely divergent profile still
fails the gate; on failure, `cg_order.py` now prints the top unmatched
recorded names by cost. The 75% gate value is unchanged. Regression
tests live in `scripts/release/build/test_cg_order.py` and run in the
`ci-check` job. The summary line also reports `recorded_raw` (names
before normalization) so phantom-variant inflation is visible in logs.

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
