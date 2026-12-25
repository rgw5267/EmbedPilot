#!/usr/bin/env python3
"""Offline unit tests for run_hil.py pure functions and JSON extractors."""

import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import run_hil  # noqa: E402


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


    def test_extract_symbol_address_accepts_top_level_and_fallback(self):
        # New consistent shape: top-level address filled for --name queries.
        j_new = {
            "query": "name:g_ms",
            "name": "g_ms",
            "address": 0x20000004,
            "symbol": {"address": 0x20000004, "kind": "data", "name": "g_ms", "size": 4},
        }
        self.assertEqual(run_hil.extract_symbol_address(j_new), 0x20000004)
        # Old shape: only symbol.address present.
        j_old = {"address": None, "symbol": {"address": 0x20000008}}
        self.assertEqual(run_hil.extract_symbol_address(j_old), 0x20000008)

    def test_n32_fixture_source_line_and_fix(self):
        repo_root = Path(__file__).resolve().parents[2]
        n32_main = (repo_root / "examples" / "n32-hil-fixture" / "src" / "main.c").read_text(encoding="utf-8")
        line_no = run_hil.find_expected_line(n32_main, r"dividend / divisor")
        self.assertIn("dividend / divisor", n32_main.splitlines()[line_no - 1])
        fixed = run_hil.apply_fix(
            n32_main,
            "volatile uint32_t divisor = 0U;",
            "volatile uint32_t divisor = 2U;",
        )
        self.assertIn("volatile uint32_t divisor = 2U;", fixed)
        self.assertEqual(
            run_hil.find_expected_line(fixed, r"dividend / divisor"),
            line_no,
        )
        # Periodic log regexes match N32 fixture patterns.
        import re
        self.assertIsNotNone(re.search("N32_RTT", "N32_RTT seq=1 ms=100\r\n"))
        self.assertIsNotNone(re.search("N32_HB ms=", "N32_HB ms=100\r\n"))

    def test_parse_args_defaults_and_n32_overrides(self):
        defaults = run_hil.parse_args(["--svd", "dummy.svd"])
        self.assertEqual(defaults.tick_symbol, "g_ms")
        self.assertEqual(defaults.wave_symbol, "g_wave")
        self.assertEqual(defaults.selftest_command, "SELFTEST")
        self.assertEqual(defaults.fix_old, run_hil.BUGGY_DIVISOR)
        self.assertEqual(defaults.fix_new, run_hil.FIXED_DIVISOR)
        self.assertEqual(defaults.artifact_name, "m6_fixture")
        self.assertFalse(defaults.skip_rtos_check)

        n32_args = run_hil.parse_args([
            "--svd", "dummy.svd",
            "--tick-symbol", "g_systick_ms",
            "--wave-symbol", "",
            "--selftest-command", "CRASH",
            "--fault-expect-line-regex", "dividend / divisor",
            "--fix-old", "volatile uint32_t divisor = 0U;",
            "--fix-new", "volatile uint32_t divisor = 2U;",
            "--pass-regex", "SELFTEST PASS value=305419896",
            "--skip-rtos-check",
            "--source-subdir", "src",
            "--artifact-name", "n32g45x_led_demo",
        ])
        self.assertEqual(n32_args.tick_symbol, "g_systick_ms")
        self.assertEqual(n32_args.wave_symbol, "")
        self.assertEqual(n32_args.selftest_command, "CRASH")
        self.assertTrue(n32_args.skip_rtos_check)
        self.assertEqual(n32_args.source_subdir, "src")


if __name__ == "__main__":
    unittest.main()
