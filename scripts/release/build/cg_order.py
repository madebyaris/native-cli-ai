#!/usr/bin/env python3
"""Generate an lld --symbol-ordering-file from callgrind profiles (P2.1).

Parses every callgrind.out.* file in a directory, aggregates per-function
costs, maps recorded function names to mangled symbols in the profile
binary's symbol table (`nm`), and writes a deduplicated ordering file
(hottest functions first, startup symbols pinned to the front).

Symbol-match gate
-----------------
``recorded nca symbols`` are the distinct recorded function names that
belong to the profiled executable: demangled Rust paths (containing
``::``), mangled Rust names, or names present in the executable's own
symbol table (statically linked C/Rust code). Symbols from shared
libraries (libc, ld.so) recorded by valgrind are not nca symbols and are
excluded from both sides of the ratio. Unresolved address-only frames
(``0x...``) are likewise excluded and reported separately.

A recorded symbol counts as *matched* when it maps to a defined symbol
in the profile binary, either directly (mangled/plain name) or through
the demangled-name map built from `nm` / `nm -C`. If fewer than
``--min-match`` (default 75%) of recorded nca symbols match, this script
exits non-zero instead of emitting an ordering for a different binary.

Callgrind does not record bare symbol names only. Recursive calls are
recorded as separate functions with a depth suffix (``foo'2``, ``foo'3``,
...; on aarch64 valgrind the call-stack tracking behind this produces
on the order of a thousand such phantom variants, while x86_64 produces
a handful -- the matched base symbols are identical, only the variant
count differs), PLT/veneer-mediated calls may carry ``@plt`` / ``$veneer``
suffixes, LLVM clones carry ``.part.N``-style suffixes, and demanglers
disagree on legacy ``::h<hash>`` suffixes and v0 crate disambiguators
(``alloc[cdc26ce5ca339f6b]::io``). ``normalize_name`` strips exactly
those decorations, and the match gate counts *distinct normalized*
recorded names, so variants of one symbol count once. Normalization
never removes path components, so a profile recorded from a genuinely
different binary still fails the gate; on failure the top unmatched
recorded names (by cost) are printed to stderr for diagnosis.

The emitted ordering file contains mangled symbol names, one per line,
as expected by `lld --symbol-ordering-file`. Never commit a generated
ordering file: symbol names contain rustc hashes and must be regenerated
for every release build.

Ordering tiers
--------------
Fresh-session RSS is dominated by the pages faulted in while starting
the process and creating the first session, so ordering is by phase
first, cost second:

1. Startup symbols (`_start`, `main`, the Rust entry point).
2. Symbols recorded in the initialize-only profile.
3. Symbols first recorded in the session/new profile.
4. Remaining recorded symbols, hottest (aggregate cost) first.
5. Every remaining text symbol from the profile binary, in address
   order, so the whole text section layout is deterministic.
"""

from __future__ import annotations

import argparse
import re
import subprocess
import sys
from pathlib import Path

MIN_MATCH_DEFAULT = 0.75

# Demangled names pinned to the front of the ordering file, in execution
# order, when present in the matched set.
STARTUP_NAMES = ("_start", "main", "nca::main")

COST_LINE = re.compile(r"^(?:\*|[+-]?\d+)\s+(\d+)\s*$")
FN_LINE = re.compile(r"^fn=\((\d+)\)(?:\s+(.*\S))?\s*$")
CFN_LINE = re.compile(r"^cfn=\((\d+)\)(?:\s+(.*\S))?\s*$")
ADDRESS_NAME = re.compile(r"^0x[0-9a-fA-F]+$")
CLONE_SUFFIX = re.compile(r"\.(?:llvm|part|isra|constprop|clone|cold)(?:\.\d+)*$")
RECURSION_SUFFIX = re.compile(r"'\d+$")
PLT_SUFFIX = re.compile(r"@plt$")
VENEER_SUFFIX = re.compile(r"\$veneer$")
LEGACY_HASH_SUFFIX = re.compile(r"::h[0-9a-fA-F]{16,}$")
CRATE_DISAMBIGUATOR = re.compile(r"(\w)\[[0-9a-fA-F]{8,32}\](?=::)")


def normalize_name(name: str) -> str:
    """Collapse callgrind/nm spelling variants of one symbol to a single key.

    Strips, in any order or combination: callgrind recursion-depth
    suffixes (``'2``), LLVM/GCC clone suffixes (``.part.0``, ``.llvm.123``),
    ``@plt`` / ``$veneer`` call-target suffixes, the legacy demangled
    ``::h<hash>`` suffix, and v0 crate disambiguators (``alloc[cdc2...]::``).
    No path components are removed, so distinct functions stay distinct.
    """
    normalized = CRATE_DISAMBIGUATOR.sub(r"\1", name)
    while True:
        stripped = RECURSION_SUFFIX.sub("", normalized)
        stripped = CLONE_SUFFIX.sub("", stripped)
        stripped = PLT_SUFFIX.sub("", stripped)
        stripped = VENEER_SUFFIX.sub("", stripped)
        stripped = LEGACY_HASH_SUFFIX.sub("", stripped)
        if stripped == normalized:
            return normalized
        normalized = CRATE_DISAMBIGUATOR.sub(r"\1", stripped)


def parse_callgrind_file(path: Path, costs: dict[str, int], order_seen: dict[str, int]) -> None:
    """Aggregate self + incoming-call costs per demangled function name."""
    lines = path.read_text(encoding="utf-8", errors="replace").splitlines()

    # Pass 1: collect every fn/cfn id -> name definition, so cost lines are
    # attributed correctly even when a definition appears later in the file.
    id_to_name: dict[int, str] = {}
    for raw in lines:
        line = raw.strip()
        match = FN_LINE.match(line) or CFN_LINE.match(line)
        if match and match.group(2):
            id_to_name[int(match.group(1))] = match.group(2).strip()

    current_fn: int | None = None
    pending_cfn: int | None = None
    expect_callee_cost = False

    def name_for(fid: int, inline_name: str | None) -> str:
        if inline_name:
            id_to_name[fid] = inline_name.strip()
        return id_to_name.get(fid, "")

    def record(name: str, cost: int) -> None:
        if not name:
            return
        if name not in order_seen:
            order_seen[name] = len(order_seen)
        costs[name] = costs.get(name, 0) + cost

    for raw in lines:
        line = raw.strip()
        if not line or line.startswith("#"):
            continue
        match = FN_LINE.match(line)
        if match:
            current_fn = int(match.group(1))
            pending_cfn = None
            expect_callee_cost = False
            name_for(current_fn, match.group(2))
            continue
        match = CFN_LINE.match(line)
        if match:
            pending_cfn = int(match.group(1))
            name_for(pending_cfn, match.group(2))
            continue
        if line.startswith("calls="):
            expect_callee_cost = True
            continue
        if line.startswith(("fl=", "ob=", "cob=", "cfi=")):
            expect_callee_cost = False
            continue
        match = COST_LINE.match(line)
        if match and current_fn is not None:
            cost = int(match.group(1))
            if expect_callee_cost:
                if pending_cfn is not None:
                    record(name_for(pending_cfn, None), cost)
                expect_callee_cost = False
            else:
                record(name_for(current_fn, None), cost)


def nm_symbols(binary: Path, demangle: bool) -> dict[str, list[str]]:
    """Return {address+type: [names]} from nm --defined-only."""
    args = ["nm", "-C"] if demangle else ["nm"]
    args += ["--defined-only", str(binary)]
    output = subprocess.run(args, capture_output=True, text=True, check=True).stdout
    symbols: dict[str, list[str]] = {}
    for line in output.splitlines():
        parts = line.split(None, 2)
        if len(parts) < 3:
            continue
        address, sym_type, name = parts[0], parts[1], parts[2].strip()
        symbols.setdefault(f"{address} {sym_type}", []).append(name)
    return symbols


def build_name_maps(binary: Path) -> tuple[dict[str, list[str]], set[str]]:
    """Build demangled->mangled and direct name maps from the binary."""
    mangled = nm_symbols(binary, demangle=False)
    demangled = nm_symbols(binary, demangle=True)
    direct: set[str] = set()
    demap: dict[str, list[str]] = {}
    for key, mangled_names in mangled.items():
        direct.update(mangled_names)
        demangled_names = sorted(demangled.get(key, []))
        mangled_sorted = sorted(mangled_names)
        if len(demangled_names) == len(mangled_sorted):
            pairs = zip(demangled_names, mangled_sorted)
        else:
            # Alias group at one address whose mangled/demangled counts
            # differ (e.g. a veneer/PLT stub sharing the target's address,
            # or nm suppressing mapping symbols in one mode). Zipping by
            # sorted order would silently drop demangled names past the
            # shorter list, so map the whole group to each other instead.
            pairs = [
                (demangled_name, mangled_name)
                for demangled_name in demangled_names
                for mangled_name in mangled_sorted
            ]
        for demangled_name, mangled_name in pairs:
            demap.setdefault(demangled_name, []).append(mangled_name)
            normalized = normalize_name(demangled_name)
            if normalized != demangled_name:
                demap.setdefault(normalized, []).append(mangled_name)
    return demap, direct


def text_symbols_by_address(binary: Path) -> list[str]:
    """All defined text symbols (types T/t/W/w), sorted by address."""
    output = subprocess.run(
        ["nm", "--defined-only", str(binary)],
        capture_output=True,
        text=True,
        check=True,
    ).stdout
    symbols: list[tuple[int, str]] = []
    for line in output.splitlines():
        parts = line.split(None, 2)
        if len(parts) < 3 or parts[1] not in ("T", "t", "W", "w"):
            continue
        try:
            address = int(parts[0], 16)
        except ValueError:
            continue
        symbols.append((address, parts[2].strip()))
    symbols.sort()
    return [name for _, name in symbols]


def candidates(name: str) -> list[str]:
    """Name variants to try when mapping a recorded name to a symbol."""
    variants = [name]
    normalized = normalize_name(name)
    if normalized != name:
        variants.append(normalized)
    return variants


def map_recorded(name: str, demap: dict[str, list[str]], direct: set[str]) -> list[str]:
    """Map one recorded name to mangled symbol names (empty if unmatched)."""
    for variant in candidates(name):
        if variant in direct:
            return [variant]
        if variant in demap:
            return list(demap[variant])
    return []


def is_nca_symbol(name: str, direct: set[str]) -> bool:
    if name in direct:
        return True
    if "::" in name:
        return True
    return name.startswith(("_ZN", "_R", "__ZN", "__R"))


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", required=True, help="unstripped profile binary")
    parser.add_argument("--out", required=True, help="ordering file to write")
    parser.add_argument("--callgrind-dir", default="", help="directory holding callgrind.out.* files")
    parser.add_argument("--init-profile", default="", help="initialize-only callgrind profile (tier 2)")
    parser.add_argument("--new-profile", default="", help="session/new callgrind profile (tier 3)")
    parser.add_argument("callgrind_files", nargs="*", help="callgrind files (alternative to --callgrind-dir)")
    parser.add_argument(
        "--min-match",
        type=float,
        default=MIN_MATCH_DEFAULT,
        help=f"minimum matched fraction of recorded nca symbols (default {MIN_MATCH_DEFAULT})",
    )
    args = parser.parse_args()

    binary = Path(args.binary)
    files: list[Path] = [Path(p) for p in args.callgrind_files]
    if args.callgrind_dir:
        files += sorted(Path(args.callgrind_dir).glob("callgrind.out*"))
    files = [f for f in files if f.is_file()]
    if not files:
        print("cg_order: no callgrind files found", file=sys.stderr)
        return 1

    costs: dict[str, int] = {}
    order_seen: dict[str, int] = {}
    for path in files:
        parse_callgrind_file(path, costs, order_seen)

    demap, direct = build_name_maps(binary)

    recorded_nca: list[str] = []
    unresolved = 0
    for name in costs:
        if not name or ADDRESS_NAME.match(name) or name == "(below main)":
            unresolved += 1
            continue
        if is_nca_symbol(name, direct):
            recorded_nca.append(name)

    # Count distinct normalized symbols: callgrind variants of one symbol
    # (recursion-depth, clone, PLT/veneer suffixes) are one recorded symbol,
    # not several. Every raw variant still gets its mangled mapping so the
    # phase tiers below see the same names the profiles recorded.
    groups: dict[str, list[str]] = {}
    for name in recorded_nca:
        groups.setdefault(normalize_name(name), []).append(name)

    mangled_by_name: dict[str, list[str]] = {}
    unmatched: list[str] = []
    matched = 0
    for names in groups.values():
        mapped: list[str] = []
        for name in names:
            mapped = map_recorded(name, demap, direct)
            if mapped:
                break
        if mapped:
            matched += 1
            for name in names:
                mangled_by_name[name] = mapped
        else:
            unmatched.extend(names)

    total = len(groups)
    pct = (matched / total) if total else 0.0
    print(
        f"cg_order: files={len(files)} recorded_nca={total} "
        f"recorded_raw={len(recorded_nca)} matched={matched} "
        f"pct={pct * 100:.2f}% unresolved_frames={unresolved} "
        f"min_match={args.min_match * 100:.0f}%"
    )
    if total == 0:
        print("cg_order: ERROR no recorded nca symbols in callgrind output", file=sys.stderr)
        return 1
    if pct < args.min_match:
        print(
            f"cg_order: ERROR symbol match {pct * 100:.2f}% is below the "
            f"{args.min_match * 100:.0f}% gate; refusing to emit an ordering file "
            "for a binary whose symbols diverge from the profile",
            file=sys.stderr,
        )
        samples = sorted(unmatched, key=lambda name: (-costs.get(name, 0), name))[:50]
        print(
            f"cg_order: {len(unmatched)} unmatched recorded name(s) "
            f"({total - matched} distinct normalized); "
            f"top {len(samples)} by cost:",
            file=sys.stderr,
        )
        for sample in samples:
            print(f"cg_order: unmatched cost={costs.get(sample, 0)} {sample}", file=sys.stderr)
        return 1

    def phase_names(profile_arg: str) -> set[str]:
        if not profile_arg:
            return set()
        phase_costs: dict[str, int] = {}
        parse_callgrind_file(Path(profile_arg), phase_costs, {})
        return set(phase_costs)

    tier_init = phase_names(args.init_profile) & set(mangled_by_name)
    tier_new = (phase_names(args.new_profile) & set(mangled_by_name)) - tier_init
    tier_rest = set(mangled_by_name) - tier_init - tier_new

    def by_cost(names: set[str]) -> list[str]:
        return sorted(
            names,
            key=lambda name: (-costs.get(name, 0), order_seen.get(name, 0)),
        )

    emitted: list[str] = []
    seen_symbols: set[str] = set()

    def emit(names: list[str]) -> None:
        for mangled_name in names:
            if mangled_name not in seen_symbols:
                seen_symbols.add(mangled_name)
                emitted.append(mangled_name)

    for startup in STARTUP_NAMES:
        if startup in mangled_by_name:
            emit(mangled_by_name[startup])
    for tier in (tier_init, tier_new, tier_rest):
        for name in by_cost(tier):
            if name not in STARTUP_NAMES:
                emit(mangled_by_name[name])
    print(
        f"cg_order: tiers init={len(tier_init)} new_only={len(tier_new)} rest={len(tier_rest)}"
    )

    # Tier 5: every remaining text symbol, in profile-binary address order.
    for mangled_name in text_symbols_by_address(binary):
        emit([mangled_name])

    out_path = Path(args.out)
    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_text("".join(f"{name}\n" for name in emitted), encoding="utf-8")
    print(f"cg_order: wrote {len(emitted)} symbols to {out_path}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
