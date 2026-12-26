#!/usr/bin/env python3
"""Unit tests for cg_order.py (P2.1 link-time ordering).

Run with:  python3 -m unittest discover -s scripts/release/build -p 'test_*.py'
       or:  python3 -m unittest discover -s scripts/release/build -v

The central regression: valgrind/callgrind records recursive calls as
separate functions with a depth suffix (``foo'2``, ``foo'3``, ...). On
x86_64 the training profile contains a handful of such variants (31 of
2254 recorded names, all ``'2``), but on aarch64 it produced ~1000 extra
variant names against the same ~2222 matched base symbols, dropping the
symbol match to 68.75% and failing the 75% gate (v0.72.0 release). These
tests pin the normalization that collapses those variants, the other
call-target suffix families (clone / PLT / veneer / demangler hash
spellings), and the guarantee that a genuinely divergent profile still
fails the gate.
"""

from __future__ import annotations

import contextlib
import io
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))

import cg_order


def _callgrind_file(dir_path: Path, name: str, entries: list[tuple[str, int]]) -> Path:
    """Write a minimal callgrind file: one fn per entry with a self cost."""
    path = dir_path / name
    lines = []
    for idx, (fn_name, cost) in enumerate(entries, start=1):
        lines.append(f"fn=({idx}) {fn_name}")
        lines.append(f"1 {cost}")
    path.write_text("\n".join(lines) + "\n", encoding="utf-8")
    return path


def _run_main(
    test_case: unittest.TestCase,
    recorded: list[tuple[str, int]],
    demap: dict[str, list[str]],
    direct: set[str],
) -> tuple[int, str, str, Path]:
    """Run cg_order.main() against a synthetic profile; return (exit, out, err, order_path)."""
    tmp = tempfile.TemporaryDirectory()
    test_case.addCleanup(tmp.cleanup)
    root = Path(tmp.name)
    cg_file = _callgrind_file(root, "callgrind.out.test", recorded)
    binary = root / "nca"
    binary.write_bytes(b"fake")
    order_path = root / "order.txt"
    argv = [
        "cg_order.py",
        "--binary",
        str(binary),
        "--out",
        str(order_path),
        str(cg_file),
    ]
    stdout = io.StringIO()
    stderr = io.StringIO()
    with (
        mock.patch.object(sys, "argv", argv),
        mock.patch.object(cg_order, "build_name_maps", return_value=(demap, direct)),
        mock.patch.object(cg_order, "text_symbols_by_address", return_value=[]),
        contextlib.redirect_stdout(stdout),
        contextlib.redirect_stderr(stderr),
    ):
        exit_code = cg_order.main()
    return exit_code, stdout.getvalue(), stderr.getvalue(), order_path


def _demap_and_direct(bases: list[str]) -> tuple[dict[str, list[str]], set[str]]:
    demap = {base: [f"_R{base}"] for base in bases}
    direct = {f"_R{base}" for base in bases}
    return demap, direct


class NormalizeNameTests(unittest.TestCase):
    def test_plain_names_unchanged(self) -> None:
        for name in (
            "nca::main",
            "_start",
            "main",
            "<alloc::vec::Vec<u8>>::push",
            "core::fmt::write",
            "_RNvNtCs1234_3nca4main",
        ):
            self.assertEqual(cg_order.normalize_name(name), name)

    def test_recursion_suffix_stripped(self) -> None:
        # The exact family behind the aarch64 failure: callgrind records
        # recursive calls as separate functions named "<base>'<depth>".
        self.assertEqual(cg_order.normalize_name("core::fmt::write'2"), "core::fmt::write")
        self.assertEqual(cg_order.normalize_name("core::fmt::write'3"), "core::fmt::write")
        self.assertEqual(cg_order.normalize_name("core::fmt::write'12"), "core::fmt::write")
        self.assertEqual(
            cg_order.normalize_name(
                "core::ptr::drop_glue::<serde_json::value::Value>'2"
            ),
            "core::ptr::drop_glue::<serde_json::value::Value>",
        )

    def test_clone_suffixes_stripped(self) -> None:
        for suffix in (".part.0", ".llvm.123456789", ".isra.0", ".constprop.1", ".cold", ".clone.2"):
            self.assertEqual(
                cg_order.normalize_name(f"nca::session::open{suffix}"),
                "nca::session::open",
                suffix,
            )

    def test_plt_and_veneer_suffixes_stripped(self) -> None:
        self.assertEqual(cg_order.normalize_name("nca::session::open@plt"), "nca::session::open")
        self.assertEqual(
            cg_order.normalize_name("nca::session::open$veneer"), "nca::session::open"
        )
        self.assertEqual(cg_order.normalize_name("_Ropen@plt"), "_Ropen")

    def test_combined_suffixes_stripped_in_any_order(self) -> None:
        self.assertEqual(
            cg_order.normalize_name("nca::session::open.part.0'2"),
            "nca::session::open",
        )
        self.assertEqual(
            cg_order.normalize_name("nca::session::open'2.part.0"),
            "nca::session::open",
        )

    def test_legacy_hash_and_crate_disambiguator_stripped(self) -> None:
        self.assertEqual(
            cg_order.normalize_name("nca::session::open::habcdef0123456789"),
            "nca::session::open",
        )
        self.assertEqual(
            cg_order.normalize_name("alloc[cdc26ce5ca339f6b]::io::stdio::_print"),
            "alloc::io::stdio::_print",
        )

    def test_lifetimes_and_closures_untouched(self) -> None:
        # Apostrophes that are part of demangled Rust syntax (lifetimes,
        # closures) must not be eaten: only a trailing '<digits> goes.
        self.assertEqual(
            cg_order.normalize_name("core::fmt::Formatter<'_>"),
            "core::fmt::Formatter<'_>",
        )
        self.assertEqual(
            cg_order.normalize_name("nca::main::{closure#3}"),
            "nca::main::{closure#3}",
        )

    def test_idempotent(self) -> None:
        name = "alloc[cdc26ce5ca339f6b]::vec::Vec<u8>::push.part.0'2"
        once = cg_order.normalize_name(name)
        self.assertEqual(cg_order.normalize_name(once), once)


class CandidatesAndMapTests(unittest.TestCase):
    def test_candidates_includes_normalized_variant(self) -> None:
        self.assertEqual(
            cg_order.candidates("core::fmt::write'2"),
            ["core::fmt::write'2", "core::fmt::write"],
        )
        self.assertEqual(cg_order.candidates("core::fmt::write"), ["core::fmt::write"])

    def test_map_recorded_recursion_variant(self) -> None:
        demap = {"core::fmt::write": ["_Rwrite"]}
        self.assertEqual(
            cg_order.map_recorded("core::fmt::write'2", demap, set()), ["_Rwrite"]
        )

    def test_map_recorded_mangled_plt_variant(self) -> None:
        self.assertEqual(
            cg_order.map_recorded("_Ropen@plt", {}, {"_Ropen"}), ["_Ropen"]
        )

    def test_map_recorded_veneer_and_clone_variants(self) -> None:
        demap = {"nca::session::open": ["_Ropen"]}
        self.assertEqual(
            cg_order.map_recorded("nca::session::open$veneer", demap, set()), ["_Ropen"]
        )
        self.assertEqual(
            cg_order.map_recorded("nca::session::open.part.0'2", demap, set()), ["_Ropen"]
        )

    def test_map_recorded_divergent_name_does_not_match(self) -> None:
        demap = {"nca::session::open": ["_Ropen"]}
        self.assertEqual(cg_order.map_recorded("other::crate::thing", demap, set()), [])
        self.assertEqual(cg_order.map_recorded("other::crate::thing'2", demap, set()), [])


class IsNcaSymbolTests(unittest.TestCase):
    def test_shared_library_names_excluded(self) -> None:
        self.assertFalse(cg_order.is_nca_symbol("malloc", set()))
        self.assertFalse(cg_order.is_nca_symbol("__libc_start_main", set()))
        self.assertFalse(cg_order.is_nca_symbol("$x", set()))

    def test_rust_names_included(self) -> None:
        self.assertTrue(cg_order.is_nca_symbol("nca::main", set()))
        self.assertTrue(cg_order.is_nca_symbol("_RNvC3nca", set()))
        self.assertTrue(cg_order.is_nca_symbol("_ZN3nca4main", set()))
        self.assertTrue(cg_order.is_nca_symbol("core::fmt::write'2", set()))


class BuildNameMapsTests(unittest.TestCase):
    def _build(self, mangled: dict, demangled: dict) -> tuple[dict, set]:
        def fake_nm_symbols(binary: Path, demangle: bool) -> dict:
            return demangled if demangle else mangled

        with mock.patch.object(cg_order, "nm_symbols", side_effect=fake_nm_symbols):
            return cg_order.build_name_maps(Path("fake-binary"))

    def test_alias_group_count_mismatch_drops_nothing(self) -> None:
        # Two mangled names at one address (e.g. target + veneer stub)
        # but one demangled line: sorted-zip pairing would keep only the
        # first demangled name; the group fallback must map all of them.
        mangled = {"1000 t": ["_Rtarget", "_Rtarget$veneer"]}
        demangled = {"1000 t": ["nca::target"]}
        demap, _direct = self._build(mangled, demangled)
        self.assertEqual(sorted(demap["nca::target"]), ["_Rtarget", "_Rtarget$veneer"])

        # And the reverse skew: two demangled, one mangled.
        mangled = {"1000 t": ["_Rtarget"]}
        demangled = {"1000 t": ["nca::target", "nca::target_alias"]}
        demap, _direct = self._build(mangled, demangled)
        self.assertEqual(demap["nca::target"], ["_Rtarget"])
        self.assertEqual(demap["nca::target_alias"], ["_Rtarget"])

    def test_normalized_demangled_key_added(self) -> None:
        mangled = {"1000 t": ["_Rprint"]}
        demangled = {"1000 t": ["alloc[cdc26ce5ca339f6b]::io::stdio::_print"]}
        demap, _direct = self._build(mangled, demangled)
        self.assertEqual(demap["alloc::io::stdio::_print"], ["_Rprint"])
        self.assertEqual(demap["alloc[cdc26ce5ca339f6b]::io::stdio::_print"], ["_Rprint"])


class MainGateTests(unittest.TestCase):
    def test_x86_64_exact_names_pass(self) -> None:
        bases = [f"nca::mod{i%5}::fn{i}" for i in range(10)]
        demap, direct = _demap_and_direct(bases)
        recorded = [(base, 100) for base in bases]
        exit_code, stdout, _stderr, order_path = _run_main(self, recorded, demap, direct)
        self.assertEqual(exit_code, 0)
        self.assertIn("pct=100.00%", stdout)
        self.assertEqual(len(order_path.read_text().splitlines()), 10)

    def test_aarch64_recursion_variant_explosion_passes(self) -> None:
        # Regression for the v0.72.0 aarch64 failure: ~1000 phantom
        # recursion variants against ~2222 real symbols. Here 10 real
        # symbols plus 30 variants of them (75% of raw recorded names
        # are variants) must still pass, because distinct normalized
        # symbols are 10/10 matched. Pre-fix this scored 10/40 = 25%.
        bases = [f"nca::mod{i%5}::fn{i}" for i in range(10)]
        demap, direct = _demap_and_direct(bases)
        recorded = [(base, 100) for base in bases]
        for base in bases:
            for depth in (2, 3, 4):
                recorded.append((f"{base}'{depth}", 10))
        exit_code, stdout, _stderr, order_path = _run_main(self, recorded, demap, direct)
        self.assertEqual(exit_code, 0)
        self.assertIn("recorded_nca=10", stdout)
        self.assertIn("recorded_raw=40", stdout)
        self.assertIn("pct=100.00%", stdout)
        self.assertEqual(len(order_path.read_text().splitlines()), 10)

    def test_plt_veneer_clone_variants_pass(self) -> None:
        bases = [f"nca::session::{name}" for name in ("open", "close", "read", "write")]
        demap, direct = _demap_and_direct(bases)
        recorded = [(base, 100) for base in bases]
        recorded += [
            ("nca::session::open@plt", 10),
            ("nca::session::close$veneer", 10),
            ("nca::session::read.part.0", 10),
            ("_Rnca::session::write@plt", 10),
        ]
        exit_code, stdout, _stderr, _order = _run_main(self, recorded, demap, direct)
        self.assertEqual(exit_code, 0, stdout)

    def test_divergent_profile_still_fails_gate(self) -> None:
        # A profile recorded from a different binary: most distinct
        # normalized names have no counterpart in the symbol table.
        # The 75% gate must still refuse to emit an ordering file.
        bases = ["nca::real::fn0", "nca::real::fn1"]
        demap, direct = _demap_and_direct(bases)
        recorded = [(base, 100) for base in bases]
        recorded += [(f"other::crate::fn{i}", 1000 - i) for i in range(8)]
        exit_code, _stdout, stderr, order_path = _run_main(self, recorded, demap, direct)
        self.assertEqual(exit_code, 1)
        self.assertFalse(order_path.exists())
        self.assertIn("below the 75% gate", stderr)
        # Diagnostics: unmatched samples are named so CI failures are
        # self-diagnosing without re-running locally.
        self.assertIn("unmatched", stderr)
        self.assertIn("other::crate::fn0", stderr)

    def test_gate_boundary_exactly_75_percent_passes(self) -> None:
        bases = [f"nca::fn{i}" for i in range(3)]
        demap, direct = _demap_and_direct(bases)
        recorded = [(base, 100) for base in bases] + [("other::fn", 100)]
        exit_code, stdout, _stderr, _order = _run_main(self, recorded, demap, direct)
        self.assertEqual(exit_code, 0)
        self.assertIn("pct=75.00%", stdout)

    def test_no_nca_symbols_fails(self) -> None:
        demap, direct = _demap_and_direct(["nca::fn0"])
        recorded = [("malloc", 100), ("0x0000000000001060", 50)]
        exit_code, _stdout, stderr, order_path = _run_main(self, recorded, demap, direct)
        self.assertEqual(exit_code, 1)
        self.assertIn("no recorded nca symbols", stderr)
        self.assertFalse(order_path.exists())


if __name__ == "__main__":
    unittest.main()
