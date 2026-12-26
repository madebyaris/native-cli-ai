#!/usr/bin/env bash
# P2.1: ordered Linux release build via callgrind + lld --symbol-ordering-file.
#
# Usage: ordered-build.sh <repo_dir> <out_dir>
#
# Steps:
#   1. Profile build: nca-cli release with the symbol table kept
#      (CARGO_PROFILE_RELEASE_STRIP=none). Every other setting must match
#      the final build exactly -- in particular debuginfo stays 0:
#      debuginfo=1 changes rustc crate disambiguators, which renames most
#      symbols and would make the ordering file useless in Pass 2 (measured:
#      only ~2k of ~17k symbols shared). The symbol table alone gives
#      callgrind the names it needs. LTO/opt-level/codegen-units/linker
#      also come from the release build unchanged.
#   2. Training run under valgrind --tool=callgrind: --help, sessions --json,
#      and a short offline ACP session (training_acp.py; loopback fake
#      provider, no network, no API keys).
#   3. cg_order.py: parse callgrind.out.* + `nm`, write <out_dir>/order.txt
#      (hottest first), and enforce the >= 75% matched-symbols gate.
#      order.txt is a build artifact: never commit it (rustc hashes).
#   4. Ordered build: final release binary linked with
#      -Wl,--symbol-ordering-file=<out_dir>/order.txt and lld, copied to
#      <out_dir>/nca and stripped there. Pass 2 deliberately builds with
#      strip=none and strips the copy afterwards: with rustc's own
#      strip=true the linker layout changes and the ordering does not
#      take effect (measured on rustc 1.101: stripped builds keep the
#      unordered layout at ~10 MB fresh RSS, while the same link with
#      strip=none + post-link `strip` keeps the ordered layout byte for
#      byte at ~6.4 MB). The release profile itself is untouched.
#
# Native builds only: the target must equal the host triple (P21_TARGET,
# default: host). Both Linux targets in release.yml run on native runners
# (x86_64 on ubuntu-latest, aarch64 on ubuntu-24.04-arm), so this script
# runs valgrind directly on the host binary with no qemu involved. A
# mismatched target fails loudly instead of silently shipping an
# unordered binary.
set -euo pipefail

if [[ $# -ne 2 ]]; then
  echo "usage: $0 <repo_dir> <out_dir>" >&2
  exit 2
fi

REPO_DIR="$(cd "$1" && pwd)"
mkdir -p "$2"
OUT_DIR="$(cd "$2" && pwd)"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

if [[ "$(uname -s)" != "Linux" ]]; then
  echo "ordered-build: Linux only (got $(uname -s))" >&2
  exit 1
fi
for tool in cargo rustc valgrind nm readelf strip python3; do
  if ! command -v "$tool" >/dev/null 2>&1; then
    echo "ordered-build: missing required tool: $tool" >&2
    exit 1
  fi
done

HOST_TRIPLE="$(rustc -vV | sed -n 's/^host: //p')"
TARGET="${P21_TARGET:-$HOST_TRIPLE}"
if [[ "$TARGET" != "$HOST_TRIPLE" ]]; then
  echo "ordered-build: target $TARGET != host $HOST_TRIPLE;" >&2
  echo "ordered-build: callgrind cannot profile a cross binary natively; refusing." >&2
  exit 1
fi
ARCH="${TARGET%%-*}"

TARGET_DIR="${CARGO_TARGET_DIR:-$REPO_DIR/target}"
case "$TARGET_DIR" in
  /*) ;;
  *) TARGET_DIR="$REPO_DIR/$TARGET_DIR" ;;
esac
PROFILE_BIN="$TARGET_DIR/$TARGET/release/nca"

BUILD_ARGS=(build --release --target "$TARGET" -p nca-cli)

cd "$REPO_DIR"
mkdir -p "$OUT_DIR/callgrind" "$OUT_DIR/training"

# lld is required for --symbol-ordering-file in Pass 2. aarch64 sets it
# explicitly; x86_64 uses lld by default on Rust >= 1.90, but pass it
# explicitly too when ld.lld is available so support never depends on the
# default linker. Both passes use the same linker so their symbol tables
# match as closely as possible.
LINKER_ARGS=()
if [[ "$ARCH" == "aarch64" ]] || command -v ld.lld >/dev/null 2>&1; then
  LINKER_ARGS=(-C "link-arg=-fuse-ld=lld")
else
  echo "ordered-build: WARNING ld.lld not found; relying on the default linker" >&2
fi

echo "==> Pass 1: profile build (strip=none, debuginfo=0)"
CARGO_PROFILE_RELEASE_STRIP=none CARGO_PROFILE_RELEASE_DEBUG=0 \
RUSTFLAGS="${RUSTFLAGS:-} ${LINKER_ARGS[*]}" \
  cargo "${BUILD_ARGS[@]}"
if ! nm "$PROFILE_BIN" >/dev/null 2>&1; then
  echo "ordered-build: profile binary has no symbol table: $PROFILE_BIN" >&2
  exit 1
fi

echo "==> Training run under valgrind/callgrind"
TRAIN_HOME="$OUT_DIR/training/home"
TRAIN_WS="$OUT_DIR/training/ws"
mkdir -p "$TRAIN_HOME" "$TRAIN_WS" "$TRAIN_HOME/run"

run_valgrind() {
  local out_file="$1"; shift
  valgrind --tool=callgrind --trace-children=no \
    --callgrind-out-file="$out_file" "$@"
}

run_valgrind "$OUT_DIR/callgrind/callgrind.out.help" \
  "$PROFILE_BIN" --help >"$OUT_DIR/training/help.txt" 2>"$OUT_DIR/training/help.stderr"

# `sessions --json` in an isolated home/workspace: no real data, no network.
(
  cd "$TRAIN_WS"
  HOME="$TRAIN_HOME" \
  NCA_HOME="$TRAIN_HOME/.local/share/ncacli" \
  XDG_DATA_HOME="$TRAIN_HOME/.local/share" \
  XDG_RUNTIME_DIR="$TRAIN_HOME/run" \
  run_valgrind "$OUT_DIR/callgrind/callgrind.out.sessions" \
    "$PROFILE_BIN" sessions --json >"$OUT_DIR/training/sessions.json" \
    2>"$OUT_DIR/training/sessions.stderr"
)

python3 "$SCRIPT_DIR/training_acp.py" \
  --binary "$PROFILE_BIN" \
  --callgrind-out "$OUT_DIR/callgrind/callgrind.out.acp" \
  --workdir "$OUT_DIR/training/acp"

# Phase profiles for cg_order.py tiers: symbols touched by initialize
# alone, then symbols first touched by session/new. These are the pages
# a fresh session faults in, so they are ordered first.
python3 "$SCRIPT_DIR/training_acp.py" \
  --binary "$PROFILE_BIN" \
  --callgrind-out "$OUT_DIR/callgrind/callgrind.out.acp-init" \
  --workdir "$OUT_DIR/training/acp-init" \
  --stop-after initialize

python3 "$SCRIPT_DIR/training_acp.py" \
  --binary "$PROFILE_BIN" \
  --callgrind-out "$OUT_DIR/callgrind/callgrind.out.acp-new" \
  --workdir "$OUT_DIR/training/acp-new" \
  --stop-after session-new

shopt -s nullglob
CALLGRIND_FILES=("$OUT_DIR"/callgrind/callgrind.out*)
shopt -u nullglob
if [[ ${#CALLGRIND_FILES[@]} -eq 0 ]]; then
  echo "ordered-build: no callgrind output produced" >&2
  exit 1
fi
for f in "${CALLGRIND_FILES[@]}"; do
  if [[ ! -s "$f" ]]; then
    echo "ordered-build: empty callgrind output: $f" >&2
    exit 1
  fi
done

echo "==> Generating symbol ordering file"
python3 "$SCRIPT_DIR/cg_order.py" \
  --binary "$PROFILE_BIN" \
  --callgrind-dir "$OUT_DIR/callgrind" \
  --init-profile "$OUT_DIR/callgrind/callgrind.out.acp-init" \
  --new-profile "$OUT_DIR/callgrind/callgrind.out.acp-new" \
  --out "$OUT_DIR/order.txt" \
  --min-match 0.75 | tee "$OUT_DIR/cg-order.log"

echo "==> Pass 2: ordered release build"
# Cargo does not track the ordering file's contents: with an unchanged
# RUSTFLAGS string it can restore the previous binary without relinking
# (observed locally with both fingerprint- and content-keyed artifact
# caches). Pass the ordering file under a per-invocation unique path so
# the link always reruns. Preserve any existing RUSTFLAGS.
ORDER_LINK="$OUT_DIR/order.$$.txt"
cp "$OUT_DIR/order.txt" "$ORDER_LINK"
CARGO_PROFILE_RELEASE_STRIP=none CARGO_PROFILE_RELEASE_DEBUG=0 \
RUSTFLAGS="${RUSTFLAGS:-} ${LINKER_ARGS[*]} -C link-arg=-Wl,--symbol-ordering-file=$ORDER_LINK" \
  cargo "${BUILD_ARGS[@]}"

cp "$PROFILE_BIN" "$OUT_DIR/nca"
chmod +x "$OUT_DIR/nca"
# Strip the copy (see the header note on rustc strip=true). Post-link
# strip does not move code: the ordered .text layout is preserved.
strip --strip-all "$OUT_DIR/nca"
if readelf -SW "$OUT_DIR/nca" | grep -q '\.symtab'; then
  echo "ordered-build: final binary still has a symbol table after strip" >&2
  exit 1
fi
"$OUT_DIR/nca" --help >/dev/null

echo "ordered-build: done"
ls -lh "$OUT_DIR/nca" "$OUT_DIR/order.txt"
sha256sum "$OUT_DIR/nca" || true
