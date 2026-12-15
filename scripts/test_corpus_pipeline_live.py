#!/usr/bin/env python3
"""Unit tests for PGM-906 hybrid index-mode wiring and PGM-907 256gb budget gates."""

from __future__ import annotations

import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import corpus_pipeline as cp


class TestIndexModeResolution(unittest.TestCase):
    def test_auto_mode_per_part(self) -> None:
        expected = {
            1: "full",
            2: "full",
            3: "full",
            4: "full",
            5: "full",
            6: "metadata",
            7: "keywords",
            8: "full",
            9: "full",
        }
        for part_num, want in expected.items():
            with self.subTest(part_num=part_num):
                self.assertEqual(cp.resolve_part_index_mode(part_num, "auto"), want)

    def test_explicit_overrides(self) -> None:
        for mode in ("full", "keywords", "metadata"):
            for part_num in range(1, 9):
                with self.subTest(mode=mode, part_num=part_num):
                    self.assertEqual(cp.resolve_part_index_mode(part_num, mode), mode)


class TestCliDefaults(unittest.TestCase):
    def _parse_resolved(self, argv: list[str]):
        parser = cp.build_arg_parser()
        args = parser.parse_args(argv)
        return cp.resolve_preset_defaults(args)

    def test_256gb_preset_defaults(self) -> None:
        args = self._parse_resolved(["--preset", "256gb"])
        self.assertEqual(args.index_mode, "auto")
        self.assertEqual(args.budget_gib, cp.DEFAULT_256GB_BUDGET_GIB)
        self.assertEqual(args.budget_gib, 229.0)

    def test_256gb_explicit_index_mode_override(self) -> None:
        args = self._parse_resolved(["--preset", "256gb", "--index-mode", "full"])
        self.assertEqual(args.index_mode, "full")
        self.assertEqual(args.budget_gib, 229.0)

    def test_no_preset_defaults(self) -> None:
        args = self._parse_resolved([])
        self.assertEqual(args.index_mode, "full")
        self.assertIsNone(args.budget_gib)


class TestBudgetPreflight(unittest.TestCase):
    def test_passes_under_budget_and_disk_cap(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            ok, report = cp.check_budget_preflight(
                Path(tmp),
                parts=list(range(1, 9)),
                budget_gib=cp.DEFAULT_256GB_BUDGET_GIB,
                index_mode="auto",
                disk_total_bytes=int(238 * (1024 ** 3)),
            )
            self.assertTrue(ok, report)
            self.assertIn("Part 6 (index=metadata)", report)
            self.assertIn("Part 7 (index=keywords)", report)
            self.assertIn("PASS", report)

    def test_fails_when_budget_gib_too_small(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            ok, report = cp.check_budget_preflight(
                Path(tmp),
                parts=[1, 6, 7],
                budget_gib=20.0,
                index_mode="auto",
                disk_total_bytes=int(238 * (1024 ** 3)),
            )
            self.assertFalse(ok, report)
            self.assertIn("Part 1", report)
            self.assertIn("Part 6", report)
            self.assertIn("Part 7", report)
            self.assertIn("FAIL", report)

    def test_fails_when_disk_minus_reserve_too_small(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            # 30 GiB disk - 4 GiB reserve = 26 GiB effective cap, smaller than Part 7 (28 GiB) + Part 6 (15 GiB)
            ok, report = cp.check_budget_preflight(
                Path(tmp),
                parts=[6, 7],
                budget_gib=229.0,
                index_mode="auto",
                disk_total_bytes=int(30 * (1024 ** 3)),
            )
            self.assertFalse(ok, report)
            self.assertIn("FAIL", report)


class TestBudgetFinal(unittest.TestCase):
    def _write_sized_file(self, path: Path, size_bytes: int) -> None:
        path.parent.mkdir(parents=True, exist_ok=True)
        with open(path, "wb") as fh:
            fh.seek(size_bytes - 1)
            fh.write(b"\0")

    def test_passes_under_budget(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            dest = Path(tmp)
            self._write_sized_file(dest / "packs" / "med.perg", 2 * 1024 * 1024)
            self._write_sized_file(dest / "models" / "qwen.gguf", 1 * 1024 * 1024)
            ok, report = cp.check_budget_final(
                dest,
                budget_gib=1.0,
                disk_total_bytes=int(10 * (1024 ** 3)),
            )
            self.assertTrue(ok, report)
            self.assertIn("packs/", report)
            self.assertIn("models/", report)
            self.assertIn("PASS", report)

    def test_fails_when_exceeding_budget_gib(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            dest = Path(tmp)
            self._write_sized_file(dest / "packs" / "big.perg", 64 * 1024 * 1024)
            self._write_sized_file(dest / "models" / "m.gguf", 64 * 1024 * 1024)
            # 128 MiB = 0.125 GiB > 0.10 GiB budget
            ok, report = cp.check_budget_final(
                dest,
                budget_gib=0.10,
                disk_total_bytes=int(10 * (1024 ** 3)),
            )
            self.assertFalse(ok, report)
            self.assertIn("FAIL", report)

    def test_fails_when_exceeding_disk_minus_reserve(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            dest = Path(tmp)
            # 1 GiB file on a 4.5 GiB disk (4.5 - 4.0 reserve = 0.5 GiB effective cap)
            self._write_sized_file(dest / "packs" / "wiki.perg", int(1 * (1024 ** 3)))
            ok, report = cp.check_budget_final(
                dest,
                budget_gib=229.0,
                disk_total_bytes=int(4.5 * (1024 ** 3)),
            )
            self.assertFalse(ok, report)
            self.assertIn("FAIL", report)


if __name__ == "__main__":
    unittest.main()
