#!/usr/bin/env python3
"""Offline unit tests for run_hil.py pure functions and JSON extractors."""

import unittest
from pathlib import Path

import run_hil


class RunHilOfflineTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.repo_root = Path(__file__).resolve().parents[2]
        cls.main_c_path = cls.repo_root / "examples" / "m6-selftest" / "main.c"
        cls.main_c_text = cls.main_c_path.read_text(encoding="utf-8")

    def test_find_expected_line_on_fixture_main_c(self):
        line_no = run_hil.find_expected_line(self.main_c_text)
        lines = self.main_c_text.splitlines()
        self.assertEqual(lines[line_no - 1].strip(), "return total / divisor;")
        occurrences = sum(1 for l in lines if l.strip() == run_hil.DIVISION_LINE)
        self.assertEqual(occurrences, 1)

    def test_apply_fix_replaces_once_and_preserves_line_number(self):
        before_line = run_hil.find_expected_line(self.main_c_text)
        fixed = run_hil.apply_fix(self.main_c_text)
        self.assertEqual(fixed.count(run_hil.BUGGY_DIVISOR), 0)
        self.assertEqual(fixed.count(run_hil.FIXED_DIVISOR), 1)
        after_line = run_hil.find_expected_line(fixed)
        self.assertEqual(before_line, after_line)
        with self.assertRaises(ValueError):
            run_hil.apply_fix(fixed)

    def test_extract_symbol_address_prefers_symbol_address(self):
        # Shape emitted by Rust SymbolReport when querying --name g_ms:
        # top-level "address" is None; actual address is symbol.address.
        j = {
            "query": "name:g_ms",
            "name": "g_ms",
            "address": None,
            "symbol": {"address": 0x20000004, "kind": "data", "name": "g_ms", "size": 4},
        }
        self.assertEqual(run_hil.extract_symbol_address(j), 0x20000004)

    def test_extract_elf_matches_target_and_active_fault_and_location(self):
        diag_json = {
            "active_fault": True,
            "stop_id": 7,
            "diagnosis": {
                "active_fault": True,
                "fault_location": {
                    "pc_resolution": {
                        "address": 0x080004E4,
                        "function": "average_per_unit",
                        "location": {
                            "basename": "main.c",
                            "file": "D:/tmp/src_buggy/main.c",
                            "line": 18,
                            "function": "average_per_unit",
                        },
                    }
                },
                "hypotheses": [{"code": "DIVISION_BY_ZERO", "rank": 1}],
            },
            "elf_check": {"elf_matches_target": True},
            "evidence": {"stop_id": 7},
        }
        self.assertTrue(run_hil.extract_active_fault(diag_json))
        self.assertTrue(run_hil.extract_elf_matches_target(diag_json))
        loc = run_hil.extract_fault_location(diag_json)
        self.assertEqual(loc["basename"], "main.c")
        self.assertEqual(loc["line"], 18)
        self.assertEqual(diag_json["diagnosis"]["hypotheses"][0]["code"], "DIVISION_BY_ZERO")

    def test_extract_read_hex(self):
        raw = (123456).to_bytes(4, "little").hex()
        self.assertEqual(int.from_bytes(run_hil.extract_read_hex({"data_hex": raw}), "little"), 123456)


if __name__ == "__main__":
    unittest.main()
