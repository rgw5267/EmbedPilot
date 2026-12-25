#!/usr/bin/env python3
"""EmbedPilot M6 deterministic hardware-in-the-loop (HIL) acceptance script.

Pure Python standard library only. Runs the full four-stage closed loop against a
real GD32F303VE board using an isolated EmbedPilot daemon pipe:

  T1  Build (full + incremental) -> doctor -> connect -> flash -> symbol ELF match
  T2  Run + live read-mem g_ms increasing + rtt read HB ms= + sample CSV (0 read errors)
  T3  UART SELFTEST triggers HardFault -> halt -> diagnose exact source line -> reset/run
  T4  Patch divisor bug in a separate temp copy -> rebuild -> flash -> SELFTEST PASS
      value=100 -> halt/diagnose no active fault and ELF matches fixed image -> run

The script NEVER modifies or builds inside the repository's examples/m6-selftest
directory. All work happens in temporary copies under --work-dir (preserved on exit).
Every CLI invocation is logged to <work_dir>/evidence/steps/NN_<label>.json, and a
machine-readable summary JSON is printed at the end and saved to evidence/summary.json.
"""

import argparse
import csv
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
import uuid
from pathlib import Path

DIVISION_LINE = "return total / divisor;"
BUGGY_DIVISOR = "int divisor = parts - 2;"
FIXED_DIVISOR = "int divisor = parts - 1;"
FLASH_BASE = 0x08000000
FLASH_END = 0x08080000


# ---------------------------------------------------------------------------
# Pure helper functions (unit-tested offline)
# ---------------------------------------------------------------------------

def find_expected_line(text: str, line_regex: str = None) -> int:
    """Return the unique 1-based line number matching `line_regex` (or M6 DIVISION_LINE)."""
    if line_regex is None:
        matches = [
            idx + 1
            for idx, line in enumerate(text.splitlines())
            if line.strip() == DIVISION_LINE
        ]
        desc = f"standalone `{DIVISION_LINE}`"
    else:
        pattern = re.compile(line_regex)
        matches = [
            idx + 1
            for idx, line in enumerate(text.splitlines())
            if pattern.search(line)
        ]
        desc = f"regex `{line_regex}`"
    if len(matches) != 1:
        raise ValueError(
            f"Expected exactly one {desc} line, found {len(matches)} at {matches}"
        )
    return matches[0]


def apply_fix(text: str, fix_old: str = None, fix_new: str = None) -> str:
    """Replace the buggy divisor expression with `fix_new` exactly once."""
    old = BUGGY_DIVISOR if fix_old is None else fix_old
    new = FIXED_DIVISOR if fix_new is None else fix_new
    count = text.count(old)
    if count != 1:
        raise ValueError(
            f"Expected `{old}` to appear exactly once before patching, found {count}"
        )
    return text.replace(old, new)


def deep_find_key(obj, key):
    """Recursively find `key` in nested dicts/lists (top-most match first)."""
    if isinstance(obj, dict):
        if key in obj:
            return obj[key]
        for value in obj.values():
            found = deep_find_key(value, key)
            if found is not None:
                return found
    elif isinstance(obj, list):
        for item in obj:
            found = deep_find_key(item, key)
            if found is not None:
                return found
    return None


def extract_elf_matches_target(data: dict):
    if not isinstance(data, dict):
        return None
    elf_check = data.get("elf_check")
    if isinstance(elf_check, dict) and "elf_matches_target" in elf_check:
        return elf_check["elf_matches_target"]
    ev_data = (data.get("evidence") or {}).get("data")
    if isinstance(ev_data, dict) and isinstance(ev_data.get("elf_check"), dict):
        if "elf_matches_target" in ev_data["elf_check"]:
            return ev_data["elf_check"]["elf_matches_target"]
    return deep_find_key(data, "elf_matches_target")


def extract_symbol_address(data: dict) -> int:
    """Extract resolved symbol address from `symbol` command JSON.

    Note: Prefers `symbol.address` (compatible with both legacy SymbolReport where
    top-level `address` was None for --name and the fixed report where both match).
    """
    if not isinstance(data, dict):
        raise ValueError(f"Invalid symbol JSON: {data!r}")
    sym = data.get("symbol")
    if isinstance(sym, dict) and isinstance(sym.get("address"), int):
        return sym["address"]
    if isinstance(data.get("address"), int):
        return data["address"]
    ev_data = (data.get("evidence") or {}).get("data")
    if isinstance(ev_data, dict):
        return extract_symbol_address(ev_data)
    raise ValueError(f"Could not find symbol address in JSON: {json.dumps(data)[:500]}")


def extract_read_hex(data: dict) -> bytes:
    if not isinstance(data, dict):
        raise ValueError("read-mem returned non-dict JSON")
    hex_str = data.get("data_hex")
    if hex_str is None and isinstance((data.get("evidence") or {}).get("data"), dict):
        hex_str = data["evidence"]["data"].get("data_hex")
    if not isinstance(hex_str, str):
        raise ValueError(f"read-mem JSON missing data_hex: {json.dumps(data)[:400]}")
    cleaned = hex_str.strip()
    if cleaned.startswith("0x") or cleaned.startswith("0X"):
        cleaned = cleaned[2:]
    cleaned = re.sub(r"[\s,]+", "", cleaned)
    return bytes.fromhex(cleaned)


def extract_active_fault(data: dict):
    if not isinstance(data, dict):
        return None
    if isinstance(data.get("active_fault"), bool):
        return data["active_fault"]
    diag = data.get("diagnosis")
    if isinstance(diag, dict) and isinstance(diag.get("active_fault"), bool):
        return diag["active_fault"]
    return deep_find_key(data, "active_fault")


def extract_diagnosis_obj(data: dict) -> dict:
    diag = data.get("diagnosis") if isinstance(data, dict) else None
    if isinstance(diag, dict):
        return diag
    ev_data = (data.get("evidence") or {}).get("data") if isinstance(data, dict) else None
    if isinstance(ev_data, dict) and isinstance(ev_data.get("diagnosis"), dict):
        return ev_data["diagnosis"]
    return {}


def extract_fault_location(data: dict) -> dict:
    """Return {'basename', 'line', 'file', 'function', 'raw_pc_resolution'}."""
    diag = extract_diagnosis_obj(data)
    fl = diag.get("fault_location") if isinstance(diag.get("fault_location"), dict) else {}
    pc_res = fl.get("pc_resolution")
    if not isinstance(pc_res, dict):
        pc_res = fl.get("current_pc_resolution")
    if not isinstance(pc_res, dict):
        pc_res = {}
    loc = pc_res.get("location") if isinstance(pc_res.get("location"), dict) else pc_res
    file_path = loc.get("file") or ""
    basename = loc.get("basename") or (os.path.basename(file_path.replace("\\", "/")) if file_path else None)
    return {
        "basename": basename,
        "line": loc.get("line"),
        "file": file_path or None,
        "function": loc.get("function") or pc_res.get("function"),
        "raw_pc_resolution": pc_res,
    }


# ---------------------------------------------------------------------------
# HIL runner
# ---------------------------------------------------------------------------

class StepFailure(RuntimeError):
    pass


class HilRunner:
    def __init__(self, args, work_dir: Path, pipe: str):
        self.args = args
        self.work_dir = work_dir
        self.pipe = pipe
        self.audit_dir = work_dir / "audit"
        self.evidence_dir = work_dir / "evidence"
        self.steps_dir = self.evidence_dir / "steps"
        self.logs_dir = self.evidence_dir / "logs"
        for d in (self.audit_dir, self.evidence_dir, self.steps_dir, self.logs_dir):
            d.mkdir(parents=True, exist_ok=True)

        embedpilot = args.embedpilot
        resolved = None
        if os.path.isfile(embedpilot):
            resolved = os.path.abspath(embedpilot)
        else:
            resolved = shutil.which(embedpilot)
            if not resolved and not embedpilot.lower().endswith(".exe"):
                resolved = shutil.which(embedpilot + ".exe")
        self.embedpilot = resolved or embedpilot
        self.cmake = shutil.which("cmake") or "cmake"

        self.env = os.environ.copy()
        self.env["EMBEDPILOT_AUDIT_DIR"] = str(self.audit_dir)
        self.env["EMBEDPILOT_NO_WEB"] = "1"
        self.env["EMBEDPILOT_DAEMON_PIPE"] = self.pipe

        self.steps = []
        self.call_seq = 0
        self.connected_session = False

    def log(self, msg: str):
        print(msg, flush=True)

    def save_evidence(self, rel_path: str, obj):
        path = self.evidence_dir / rel_path
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(json.dumps(obj, indent=2, ensure_ascii=False), encoding="utf-8")
        return path

    def run_cli(self, cli_args, timeout=60, label=None):
        cmd = list(cli_args)
        full_cmd = (
            [self.embedpilot]
            + cmd
            + [
                "--pipe",
                self.pipe,
                "--json",
                "--audit-dir",
                str(self.audit_dir),
            ]
        )
        if label is None:
            label = re.sub(r"[^A-Za-z0-9_.-]+", "_", "_".join(cmd[:3]))[:60] or "cmd"

        self.call_seq += 1
        seq = self.call_seq
        start = time.monotonic()
        try:
            proc = subprocess.run(
                full_cmd,
                capture_output=True,
                text=True,
                encoding="utf-8",
                errors="replace",
                timeout=timeout,
                env=self.env,
            )
            rc = proc.returncode
            stdout = proc.stdout or ""
            stderr = proc.stderr or ""
        except subprocess.TimeoutExpired as exc:
            rc = -1
            stdout = (exc.stdout or b"").decode("utf-8", "replace") if isinstance(exc.stdout, bytes) else (exc.stdout or "")
            stderr = f"TIMEOUT after {timeout}s: " + (
                (exc.stderr or b"").decode("utf-8", "replace") if isinstance(exc.stderr, bytes) else (exc.stderr or "")
            )
        duration_ms = int(round((time.monotonic() - start) * 1000))

        parsed = None
        try:
            parsed = json.loads(stdout)
        except Exception:
            for line in reversed([l.strip() for l in stdout.splitlines() if l.strip()]):
                if line.startswith("{") and line.endswith("}"):
                    try:
                        parsed = json.loads(line)
                        break
                    except Exception:
                        pass
        if not isinstance(parsed, dict):
            parsed = {"_non_json_stdout": stdout[-4000:], "parsed": None}

        record = {
            "seq": seq,
            "label": label,
            "command": full_cmd,
            "rc": rc,
            "duration_ms": duration_ms,
            "json": parsed,
            "stderr_tail": stderr[-2000:],
        }
        safe_label = re.sub(r"[^A-Za-z0-9_.-]+", "_", label)[:80]
        step_file = self.steps_dir / f"{seq:02d}_{safe_label}.json"
        step_file.write_text(json.dumps(record, indent=2, ensure_ascii=False), encoding="utf-8")

        return rc, parsed

    def run_build_cmd(self, cwd: Path, cmd_args, log_name: str, timeout=300):
        full_cmd = [self.cmake] + cmd_args
        start = time.monotonic()
        proc = subprocess.run(
            full_cmd,
            cwd=str(cwd),
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=timeout,
        )
        duration_ms = int(round((time.monotonic() - start) * 1000))
        log_path = self.logs_dir / log_name
        log_path.write_text(
            f"$ {' '.join(full_cmd)}\nrc={proc.returncode} duration_ms={duration_ms}\n"
            f"--- stdout ---\n{proc.stdout}\n--- stderr ---\n{proc.stderr}\n",
            encoding="utf-8",
        )
        return proc.returncode, proc.stdout, proc.stderr

    def step(self, name: str, fn):
        start = time.monotonic()
        try:
            detail = fn()
            duration_ms = int(round((time.monotonic() - start) * 1000))
            if isinstance(detail, dict):
                entry = {"name": name, "passed": True, "detail": detail, "duration_ms": duration_ms}
            else:
                entry = {"name": name, "passed": True, "detail": str(detail), "duration_ms": duration_ms}
            self.steps.append(entry)
            self.log(f"[PASS] {name}: {json.dumps(detail, ensure_ascii=False)[:240] if isinstance(detail, (dict, list)) else detail}")
            return detail
        except Exception as exc:
            duration_ms = int(round((time.monotonic() - start) * 1000))
            entry = {"name": name, "passed": False, "detail": str(exc), "duration_ms": duration_ms}
            self.steps.append(entry)
            self.log(f"[FAIL] {name}: {exc}")
            raise

    # ------------------------------------------------------------------
    # Milestones T1..T4
    # ------------------------------------------------------------------

    def build_project(self, src_dir: Path, tag: str, configure=True, check_incremental=False):
        if configure:
            rc, out, err = self.run_build_cmd(src_dir, ["--preset", "default"], f"{tag}_configure.log")
            if rc != 0:
                raise StepFailure(f"cmake --preset default failed rc={rc}: {err[-600:] or out[-600:]}")
        rc, out_inc1, _ = self.run_build_cmd(src_dir, ["--build", "build"], f"{tag}_build.log")
        if rc != 0:
            raise StepFailure(f"cmake --build build failed rc={rc}: {out_inc1[-800:]}")
        axf = src_dir / "build" / f"{getattr(self.args, 'artifact_name', 'm6_fixture')}.axf"
        bin_path = src_dir / "build" / f"{getattr(self.args, 'artifact_name', 'm6_fixture')}.bin"
        if not axf.is_file() or not bin_path.is_file():
            raise StepFailure(f"Missing build artifacts: axf={axf.exists()} bin={bin_path.exists()}")
        inc2_summary = None
        if check_incremental:
            rc2, out_inc2, err_inc2 = self.run_build_cmd(
                src_dir, ["--build", "build"], f"{tag}_build_incremental.log"
            )
            if rc2 != 0:
                raise StepFailure(f"Incremental cmake --build build failed rc={rc2}")
            inc2_summary = (out_inc2.strip() + "\n" + err_inc2.strip()).strip()
        return axf, bin_path, inc2_summary

    def source_rel_path(self) -> Path:
        sub = getattr(self.args, "source_subdir", "") or ""
        fname = getattr(self.args, "source_file", "main.c") or "main.c"
        return (Path(sub) / fname) if sub else Path(fname)

    def source_path(self, src_root: Path) -> Path:
        return src_root / self.source_rel_path()

    def t1_flash_and_verify(self):
        project_dir = Path(self.args.project_dir).resolve()
        if not project_dir.is_dir():
            raise StepFailure(f"--project-dir does not exist: {project_dir}")
        src_buggy = self.work_dir / "src_buggy"
        if src_buggy.exists():
            shutil.rmtree(src_buggy)
        shutil.copytree(project_dir, src_buggy, ignore=shutil.ignore_patterns("build", ".git"))
        self.src_buggy = src_buggy
        self.expected_line = find_expected_line(
            self.source_path(src_buggy).read_text(encoding="utf-8"),
            getattr(self.args, "fault_expect_line_regex", None),
        )

        def _build():
            axf, bin_path, inc2 = self.build_project(
                src_buggy, "t1_buggy", configure=True, check_incremental=True
            )
            self.buggy_axf = axf
            self.buggy_bin = bin_path
            return {
                "src_buggy": str(src_buggy),
                "axf": str(axf),
                "bin": str(bin_path),
                "incremental_output": inc2,
                "expected_fault_line": self.expected_line,
            }

        self.step("T1_build_buggy_full_and_incremental", _build)

        def _doctor():
            rc, j = self.run_cli(["doctor", "--backend", self.args.backend], timeout=45, label="doctor")
            winusb_auto = deep_find_key(j, "winusb_auto_switch")
            env_driver = ((j.get("environment") or {}).get("driver_guidance") or {})
            if isinstance(env_driver.get("winusb_auto_switch"), bool):
                winusb_auto = env_driver["winusb_auto_switch"]
            if rc != 0:
                raise StepFailure(f"doctor failed rc={rc}: {json.dumps(j)[:500]}")
            if winusb_auto is not False:
                raise StepFailure(f"winusb_auto_switch expected False, got {winusb_auto!r}")
            return {"rc": rc, "winusb_auto_switch": winusb_auto}

        self.step("T1_doctor_no_winusb_auto_switch", _doctor)

        def _connect_flash_symbol():
            conn_args = [
                "connect",
                "--backend",
                self.args.backend,
                "--session",
                self.args.session,
                "--elf",
                str(self.buggy_axf),
                "--timeout",
                "60",
            ]
            if self.args.svd:
                conn_args += ["--svd", str(self.args.svd)]
            if self.args.probe:
                conn_args += ["--probe", self.args.probe]
            if getattr(self.args, "target", None):
                conn_args += ["--target", self.args.target]
            rc, j_conn = self.run_cli(conn_args, timeout=90, label="connect_buggy")
            if rc != 0:
                raise StepFailure(f"connect failed rc={rc}: {json.dumps(j_conn, ensure_ascii=False)[:600]}")
            self.connected_session = True

            rc, j_flash = self.run_cli(
                [
                    "flash",
                    "--session",
                    self.args.session,
                    "--file",
                    str(self.buggy_bin),
                    "--confirm-flash",
                    "--timeout",
                    "90",
                ],
                timeout=120,
                label="flash_buggy",
            )
            if rc != 0 or j_flash.get("verified") is not True:
                raise StepFailure(
                    f"flash buggy failed rc={rc} verified={j_flash.get('verified')!r}: {json.dumps(j_flash)[:600]}"
                )

            rc, j_sym = self.run_cli(
                [
                    "symbol",
                    "--session",
                    self.args.session,
                    "--elf",
                    str(self.buggy_axf),
                    "--name",
                    "main",
                ],
                timeout=60,
                label="symbol_main_after_flash",
            )
            elf_match = extract_elf_matches_target(j_sym)
            if rc != 0 or elf_match is not True:
                raise StepFailure(
                    f"symbol main elf_matches_target expected True rc={rc} got {elf_match!r}"
                )
            return {
                "connect_rc": 0,
                "flash_verified": True,
                "elf_matches_target": elf_match,
                "symbol_elf_check": j_sym.get("elf_check"),
            }

        self.step("T1_connect_flash_and_elf_match", _connect_flash_symbol)

    def t2_run_observe(self):
        def _run_and_gms():
            rc, j_run = self.run_cli(["run", "--session", self.args.session], timeout=30, label="run_t2")
            if rc != 0:
                raise StepFailure(f"run failed rc={rc}: {json.dumps(j_run)[:400]}")

            tick_sym = getattr(self.args, "tick_symbol", "g_ms") or "g_ms"
            # Target must be running while read-mem observes live counter.
            rc, j_sym = self.run_cli(
                ["symbol", "--elf", str(self.buggy_axf), "--name", tick_sym],
                timeout=30,
                label="symbol_tick_offline",
            )
            if rc != 0:
                raise StepFailure(f"offline symbol {tick_sym} failed rc={rc}: {json.dumps(j_sym)[:400]}")
            tick_addr = extract_symbol_address(j_sym)

            rc1, m1 = self.run_cli(
                [
                    "read-mem",
                    "--session",
                    self.args.session,
                    "--address",
                    hex(tick_addr),
                    "--length",
                    "4",
                ],
                timeout=30,
                label="read_mem_g_ms_1",
            )
            time.sleep(0.5)
            rc2, m2 = self.run_cli(
                [
                    "read-mem",
                    "--session",
                    self.args.session,
                    "--address",
                    hex(tick_addr),
                    "--length",
                    "4",
                ],
                timeout=30,
                label="read_mem_g_ms_2",
            )
            if rc1 != 0 or rc2 != 0:
                raise StepFailure(f"read-mem {tick_sym} failed rc1={rc1} rc2={rc2}")
            v1 = int.from_bytes(extract_read_hex(m1)[:4], "little")
            v2 = int.from_bytes(extract_read_hex(m2)[:4], "little")
            if v2 <= v1:
                raise StepFailure(f"{tick_sym} not increasing while running: first={v1}, second={v2}")
            return {"tick_symbol": tick_sym, "tick_address": hex(tick_addr), "tick_first": v1, "tick_second": v2, "target_running": True}

        self.step("T2_g_ms_live_counter_increasing", _run_and_gms)

        def _rtt():
            rtt_pat = getattr(self.args, "rtt_hb_regex", None) or "HB ms="
            attempts = []
            combined = ""
            for attempt in range(1, 4):
                rc, j = self.run_cli(
                    ["rtt", "read", "--session", self.args.session, "--channel", "0"],
                    timeout=30,
                    label=f"rtt_read_{attempt}",
                )
                text = j.get("text_preview") or ""
                if not text and isinstance((j.get("evidence") or {}).get("data"), dict):
                    text = j["evidence"]["data"].get("text_preview") or ""
                attempts.append({"attempt": attempt, "rc": rc, "text_preview": text})
                combined += text
                if rc == 0 and re.search(rtt_pat, combined):
                    return {"attempt": attempt, "preview": text[:300], "found_hb": True}
                if attempt < 3:
                    time.sleep(0.2)
            raise StepFailure(f"RTT output missing pattern {rtt_pat!r} after 3 attempts: {attempts}")

        self.step("T2_rtt_hb_log", _rtt)

        def _uart_capture_hb():
            uart_pat = getattr(self.args, "uart_hb_regex", None) or "HB ms="
            rc, j = self.run_cli(
                [
                    "serial",
                    "capture",
                    "--port",
                    self.args.uart,
                    "--baud",
                    "115200",
                    "--duration",
                    "1",
                ],
                timeout=30,
                label="serial_capture_hb_t2",
            )
            if rc != 0:
                raise StepFailure(f"serial capture failed rc={rc}: {json.dumps(j, ensure_ascii=False)[:500]}")
            preview = (j.get("head_preview") or "") + "\n" + (j.get("tail_preview") or "")
            fpath = j.get("file")
            if not re.search(uart_pat, preview) and fpath and os.path.isfile(fpath):
                preview = Path(fpath).read_bytes().decode("utf-8", "replace")
            if not re.search(uart_pat, preview):
                raise StepFailure(f"UART serial capture missing pattern {uart_pat!r}: {preview[:300]!r}")
            return {"bytes_read": j.get("bytes_read"), "hb_observed": True, "rt_uart_hb_consistent": True}

        self.step("T2_uart_capture_hb_consistent_with_rtt", _uart_capture_hb)

        def _sample():
            csv_path = self.evidence_dir / "sample_t2.csv"
            wave_sym = getattr(self.args, "wave_symbol", "g_wave")
            tick_sym = getattr(self.args, "tick_symbol", "g_ms") or "g_ms"
            if wave_sym is None and not hasattr(self.args, "wave_symbol"):
                symbols = "g_ms,g_wave"
            else:
                symbols = f"{tick_sym},{wave_sym}" if wave_sym else tick_sym
            rc, j = self.run_cli(
                [
                    "sample",
                    "--session",
                    self.args.session,
                    "--elf",
                    str(self.buggy_axf),
                    "--symbols",
                    symbols,
                    "--duration",
                    "2",
                    "--period-ms",
                    "50",
                    "--output",
                    str(csv_path),
                    "--timeout",
                    "60",
                ],
                timeout=90,
                label="sample_g_ms_g_wave",
            )
            if rc != 0:
                raise StepFailure(f"sample failed rc={rc}: {json.dumps(j, ensure_ascii=False)[:600]}")
            read_err = j.get("read_error_count")
            if read_err is None:
                read_err = deep_find_key(j, "read_error_count")
            actual_csv = Path(j.get("file") or csv_path)
            if not actual_csv.is_file():
                actual_csv = csv_path
            if not actual_csv.is_file():
                raise StepFailure(f"Sample CSV not found: {actual_csv}")
            with actual_csv.open("r", encoding="utf-8", newline="") as f:
                rows = list(csv.reader(f))
            if rows and rows[0] and ("ms" in rows[0][0].lower() or "sample" in rows[0][0].lower() or not _is_number(rows[0][0])):
                data_rows = rows[1:]
            else:
                data_rows = rows
            if len(data_rows) <= 10:
                raise StepFailure(f"Sample CSV rows <= 10: got {len(data_rows)} ({actual_csv})")
            if read_err != 0:
                raise StepFailure(f"sample read_error_count expected 0, got {read_err!r}")
            return {
                "csv_file": str(actual_csv),
                "csv_data_rows": len(data_rows),
                "samples_reported": j.get("samples"),
                "read_error_count": read_err,
            }

        self.step("T2_sample_csv_no_errors", _sample)

    def t3_hardfault_and_locate(self):
        def _trigger_fault():
            rc, _ = self.run_cli(["run", "--session", self.args.session], timeout=30, label="run_before_selftest")
            if rc != 0:
                raise StepFailure(f"run before SELFTEST failed rc={rc}")
            cmd_str = getattr(self.args, "selftest_command", "SELFTEST") or "SELFTEST"
            rc, j_sw = self.run_cli(
                [
                    "serial",
                    "write",
                    "--port",
                    self.args.uart,
                    "--baud",
                    "115200",
                    "--data",
                    f"{cmd_str}\n",
                    "--confirm",
                    "--capture-ms",
                    "400",
                ],
                timeout=30,
                label="serial_write_selftest_buggy",
            )
            if rc != 0:
                raise StepFailure(f"serial write {cmd_str} failed rc={rc}: {json.dumps(j_sw)[:500]}")
            reply = j_sw.get("reply_preview") or ""
            pass_re = getattr(self.args, "pass_regex", None) or "SELFTEST PASS value=100"
            if re.search(pass_re, reply):
                raise StepFailure(f"Buggy firmware unexpectedly matched pass regex {pass_re!r}: {reply!r}")
            time.sleep(0.3)
            rc, j_halt = self.run_cli(["halt", "--session", self.args.session], timeout=30, label="halt_faulted")
            if rc != 0:
                raise StepFailure(f"halt failed rc={rc}: {json.dumps(j_halt)[:400]}")
            self.halt_stop_id = j_halt.get("stop_id")
            return {"serial_reply_preview": reply, "halted": True, "halt_stop_id": self.halt_stop_id}

        self.step("T3_uart_selftest_triggers_halt", _trigger_fault)

        def _diagnose_fault():
            rc, j = self.run_cli(
                ["diagnose", "--session", self.args.session, "--elf", str(self.buggy_axf)]
                + (["--svd", str(self.args.svd)] if self.args.svd else [])
                + ["--timeout", "30"],
                timeout=60,
                label="diagnose_hardfault",
            )
            self.save_evidence("fault_before_fix.json", j)
            if rc != 0:
                raise StepFailure(f"diagnose failed rc={rc}: {json.dumps(j, ensure_ascii=False)[:600]}")
            active_fault = extract_active_fault(j)
            loc = extract_fault_location(j)
            diag = extract_diagnosis_obj(j)
            hyps = diag.get("hypotheses") or []
            stop_id = j.get("stop_id")
            ev_stop_id = (j.get("evidence") or {}).get("stop_id")

            if active_fault is not True:
                raise StepFailure(f"active_fault expected True, got {active_fault!r}")
            expected_base = getattr(self.args, "fault_source_basename", None) or self.source_rel_path().name
            if loc.get("basename") != expected_base or loc.get("line") != self.expected_line:
                raise StepFailure(
                    f"fault location mismatch: expected {expected_base}:{self.expected_line}, got {loc.get('basename')}:{loc.get('line')}"
                )
            if not isinstance(hyps, list) or len(hyps) == 0:
                raise StepFailure("diagnosis.hypotheses is empty")
            if stop_id is None or stop_id != ev_stop_id:
                raise StepFailure(f"stop_id mismatch: top={stop_id} evidence={ev_stop_id}")
            if getattr(self, "halt_stop_id", None) is not None and stop_id != self.halt_stop_id:
                raise StepFailure(f"halt stop_id ({self.halt_stop_id}) != diagnose stop_id ({stop_id})")

            self.fault_summary = {
                "active_fault": active_fault,
                "fault_location": {k: loc[k] for k in ("basename", "line", "file", "function")},
                "expected_line": self.expected_line,
                "top_hypothesis_code": hyps[0].get("code") if isinstance(hyps[0], dict) else None,
                "stop_id": stop_id,
            }
            return self.fault_summary

        self.step("T3_diagnose_exact_line_and_hypotheses", _diagnose_fault)

        if not getattr(self.args, "skip_rtos_check", False):
            def _rtos_not_detected():
                rc, j_rt = self.run_cli(
                    ["rtos", "tasks", "--session", self.args.session, "--elf", str(self.buggy_axf)],
                    timeout=30,
                    label="rtos_tasks_non_rtos_check",
                )
                if rc != 0 or j_rt.get("detected") is not False:
                    raise StepFailure(f"expected rtos tasks detected=false on non-RTOS firmware (rc={rc}): {json.dumps(j_rt)[:400]}")
                return {"detected": False, "rc": rc}

            self.step("T3_rtos_tasks_detected_false", _rtos_not_detected)

        def _reset_and_run():
            rc, j_rst = self.run_cli(["reset", "--session", self.args.session], timeout=30, label="reset_after_fault")
            if rc != 0:
                raise StepFailure(f"reset failed rc={rc}: {json.dumps(j_rst)[:400]}")
            pc = j_rst.get("pc")
            if pc is None:
                pc = deep_find_key(j_rst, "pc")
            if not isinstance(pc, int) or not (FLASH_BASE <= pc < FLASH_END):
                raise StepFailure(f"reset PC not in Flash range: {pc!r} (expected 0x08000000..0x08080000)")
            rc2, j_run = self.run_cli(["run", "--session", self.args.session], timeout=30, label="run_after_reset")
            if rc2 != 0:
                raise StepFailure(f"run after reset failed rc={rc2}: {json.dumps(j_run)[:400]}")
            return {"reset_pc": hex(pc), "run_after_reset_rc": rc2}

        self.step("T3_reset_pc_in_flash_and_runs", _reset_and_run)

    def t4_fix_and_reverify(self):
        src_buggy = self.src_buggy
        src_fixed = self.work_dir / "src_fixed"
        if src_fixed.exists():
            shutil.rmtree(src_fixed)
        shutil.copytree(src_buggy, src_fixed, ignore=shutil.ignore_patterns("build", ".git"))

        def _patch_and_build():
            main_path = self.source_path(src_fixed)
            original = main_path.read_text(encoding="utf-8")
            patched = apply_fix(
                original,
                getattr(self.args, "fix_old", None),
                getattr(self.args, "fix_new", None),
            )
            main_path.write_text(patched, encoding="utf-8", newline="\n")
            axf, bin_path, _ = self.build_project(
                src_fixed, "t4_fixed", configure=True, check_incremental=False
            )
            self.fixed_axf = axf
            self.fixed_bin = bin_path
            return {
                "src_fixed": str(src_fixed),
                "fixed_axf": str(axf),
                "fixed_bin": str(bin_path),
            }

        self.step("T4_patch_and_build_fixed", _patch_and_build)

        def _flash_and_selftest():
            rc, j_flash = self.run_cli(
                [
                    "flash",
                    "--session",
                    self.args.session,
                    "--file",
                    str(self.fixed_bin),
                    "--confirm-flash",
                    "--timeout",
                    "90",
                ],
                timeout=120,
                label="flash_fixed",
            )
            if rc != 0 or j_flash.get("verified") is not True:
                raise StepFailure(
                    f"flash fixed failed rc={rc} verified={j_flash.get('verified')!r}: {json.dumps(j_flash)[:600]}"
                )
            rc, j_run = self.run_cli(["run", "--session", self.args.session], timeout=30, label="run_fixed")
            if rc != 0:
                raise StepFailure(f"run fixed failed rc={rc}: {json.dumps(j_run)[:400]}")
            time.sleep(0.3)

            cmd_str = getattr(self.args, "selftest_command", "SELFTEST") or "SELFTEST"
            pass_re = getattr(self.args, "pass_regex", None) or "SELFTEST PASS value=100"
            cmd_str = getattr(self.args, "selftest_command", "SELFTEST") or "SELFTEST"
            pass_re = getattr(self.args, "pass_regex", None) or "SELFTEST PASS value=100"
            rc, j_sw = self.run_cli(
                [
                    "serial",
                    "write",
                    "--port",
                    self.args.uart,
                    "--baud",
                    "115200",
                    "--data",
                    f"{cmd_str}\n",
                    "--confirm",
                    "--capture-ms",
                    "600",
                ],
                timeout=30,
                label="serial_write_selftest_fixed",
            )
            reply = j_sw.get("reply_preview") or ""
            self.fixed_uart_reply = reply
            if rc != 0 or not re.search(pass_re, reply):
                raise StepFailure(
                    f"Expected regex {pass_re!r} in reply_preview (rc={rc}), got: {reply!r}"
                )
            time.sleep(0.2)
            rc_r, j_rtt = self.run_cli(
                ["rtt", "read", "--session", self.args.session, "--channel", "0"],
                timeout=30,
                label="rtt_read_after_selftest_fixed",
            )
            rtt_text = j_rtt.get("text_preview") or ""
            rtt_has_pass = (rc_r == 0) and bool(re.search(pass_re, rtt_text))
            if not rtt_has_pass:
                raise StepFailure(
                    f"RTT expected pattern {pass_re!r} after fixed {cmd_str} (rc={rc_r}), got: {rtt_text!r}"
                )
            return {"uart_reply": reply, "rtt_preview": rtt_text[-200:]}

        self.step("T4_serial_and_rtt_selftest_pass_100", _flash_and_selftest)
        reply_preview = reply

        def _diag_no_fault():
            rc, j_halt = self.run_cli(["halt", "--session", self.args.session], timeout=30, label="halt_fixed")
            if rc != 0:
                raise StepFailure(f"halt after fix failed rc={rc}")
            rc, j_diag = self.run_cli(
                ["diagnose", "--session", self.args.session, "--elf", str(self.fixed_axf)]
                + (["--svd", str(self.args.svd)] if self.args.svd else [])
                + ["--timeout", "30"],
                timeout=60,
                label="diagnose_after_fix",
            )
            self.save_evidence("fix_verified_raw_diagnose.json", j_diag)
            active_fault = extract_active_fault(j_diag)
            elf_match = extract_elf_matches_target(j_diag)
            if rc != 0 or active_fault is not False:
                raise StepFailure(f"Post-fix active_fault expected False (rc={rc}), got {active_fault!r}")
            if elf_match is not True:
                raise StepFailure(f"Post-fix elf_matches_target expected True, got {elf_match!r}")

            rc_run, _ = self.run_cli(["run", "--session", self.args.session], timeout=30, label="run_fixed_final")
            comparison = {
                "before_fix": getattr(self, "fault_summary", None),
                "after_fix": {
                    "serial_reply_match": bool(re.search(self.args.pass_regex or "SELFTEST PASS value=100", reply_preview)) if isinstance(reply_preview, str) else True,
                    "active_fault": active_fault,
                    "elf_matches_target": elf_match,
                    "fixed_axf": str(self.fixed_axf),
                    "fixed_bin": str(self.fixed_bin),
                    "left_running": rc_run == 0,
                },
            }
            self.save_evidence("fix_verified.json", comparison)
            return {
                "active_fault": active_fault,
                "elf_matches_target": elf_match,
                "left_running": rc_run == 0,
            }

        self.step("T4_diagnose_no_active_fault_and_elf_match", _diag_no_fault)

    # ------------------------------------------------------------------
    # Cleanup & entrypoint
    # ------------------------------------------------------------------

    def cleanup(self):
        cleanup_results = {}

        # 1) Best-effort disconnect main session first to release probe lease.
        try:
            rc_disc, j_disc = self.run_cli(
                ["disconnect", "--session", self.args.session], timeout=25, label="cleanup_disconnect_main"
            )
            self.connected_session = False
            cleanup_results["disconnect_main"] = {"rc": rc_disc, "disconnected": j_disc.get("disconnected")}
        except Exception as exc:
            cleanup_results["disconnect_main_error"] = str(exc)

        # 2) Restore board firmware BEFORE stopping daemon so daemon can flash.
        restore_bin = self.args.restore_bin
        if restore_bin:
            restore_sid = f"{self.args.session}-restore"
            restore_ok = False
            try:
                r_args = [
                    "connect",
                    "--backend",
                    self.args.backend,
                    "--session",
                    restore_sid,
                    "--timeout",
                    "60",
                ]
                if self.args.probe:
                    r_args += ["--probe", self.args.probe]
                if getattr(self.args, "target", None):
                    r_args += ["--target", self.args.target]
                rc_c, j_c = self.run_cli(r_args, timeout=60, label="restore_connect")
                if rc_c != 0:
                    # Retry once on a fresh restore session id after explicit disconnect.
                    self.run_cli(["disconnect", "--session", restore_sid], timeout=20, label="restore_retry_disconnect")
                    restore_sid = f"{self.args.session}-restore2"
                    r_args[r_args.index("--session") + 1] = restore_sid
                    rc_c, j_c = self.run_cli(r_args, timeout=60, label="restore_connect_retry")
                rc_f, j_f = (-1, {}) if rc_c != 0 else self.run_cli(
                    ["flash", "--session", restore_sid, "--file", str(restore_bin), "--confirm-flash", "--timeout", "90"],
                    timeout=120,
                    label="restore_flash",
                )
                rc_r = -1
                if rc_f == 0 and j_f.get("verified") is not False:
                    rc_r, _ = self.run_cli(["run", "--session", restore_sid], timeout=30, label="restore_run")
                self.run_cli(["disconnect", "--session", restore_sid], timeout=25, label="restore_disconnect")
                restore_ok = (rc_c == 0 and rc_f == 0 and rc_r == 0)
                cleanup_results["restore"] = {
                    "bin": str(restore_bin),
                    "connect_rc": rc_c,
                    "flash_rc": rc_f,
                    "flash_verified": j_f.get("verified"),
                    "run_rc": rc_r,
                    "ok": restore_ok,
                }
            except Exception as exc:
                cleanup_results["restore_error"] = str(exc)
                restore_ok = False

            restore_step_ok = bool(cleanup_results.get("restore", {}).get("ok"))
            self.steps.append(
                {
                    "name": "cleanup_restore_bin_flashed_and_run",
                    "passed": restore_step_ok,
                    "detail": cleanup_results.get("restore") or cleanup_results.get("restore_error"),
                }
            )
            if not restore_step_ok:
                self.log(f"[FAIL] restore-bin recovery failed: {json.dumps(cleanup_results.get('restore'), ensure_ascii=False)}")

        # 3) Stop isolated daemon (also terminates GDB Server child processes).
        try:
            rc_stop, j_stop = self.run_cli(["daemon", "stop"], timeout=30, label="cleanup_daemon_stop")
            cleanup_results["daemon_stop"] = {"rc": rc_stop, "result": j_stop}
        except Exception as exc:
            cleanup_results["daemon_stop_error"] = str(exc)

        self.save_evidence("cleanup.json", cleanup_results)
        return cleanup_results

    def run(self):
        try:
            self.t1_flash_and_verify()
            self.t2_run_observe()
            self.t3_hardfault_and_locate()
            self.t4_fix_and_reverify()
        except Exception as exc:
            self.log(f"[ABORT] Acceptance halted due to failure: {exc}")
        finally:
            self.cleanup()

        summary = {
            "passed": all(s["passed"] for s in self.steps),
            "steps": self.steps,
            "evidence_dir": str(self.evidence_dir),
        }
        self.save_evidence("summary.json", summary)
        self.log(f"[INFO] Work and evidence directory preserved at: {self.work_dir}")
        self.log(f"[INFO] Evidence directory: {self.evidence_dir}")
        # Final compact JSON line for machine readers.
        print(json.dumps(summary, ensure_ascii=False), flush=True)
        return 0 if summary["passed"] else 1


def _is_number(s: str) -> bool:
    try:
        float(s)
        return True
    except Exception:
        return False


def default_project_dir() -> str:
    repo_root = Path(__file__).resolve().parents[2]
    return str(repo_root / "examples" / "m6-selftest")


def parse_args(argv=None):
    parser = argparse.ArgumentParser(
        prog="run_hil.py",
        description="EmbedPilot M6 deterministic hardware-in-the-loop (HIL) acceptance script (Python stdlib only).",
        formatter_class=argparse.RawDescriptionHelpFormatter,
        epilog=(
            "Example:\n"
            "  python scripts/m6-acceptance/run_hil.py ^\n"
            "    --embedpilot D:/Documents/Workspaces/EmPilot/target/debug/embedpilot.exe ^\n"
            "    --probe jlink:000069745445 --uart COM6 --svd path/to/GD32F30x_HD.svd ^\n"
            "    --restore-bin path/to/led.bin\n\n"
            "Notes:\n"
            "  - Uses an isolated daemon pipe \\\\.\\pipe\\embedpilot-m6-<uuid> (never touches default daemon).\n"
            "  - Copies examples/m6-selftest into <work-dir>/src_buggy and src_fixed before building.\n"
            "  - Never auto-deletes <work-dir>; prints final summary JSON on the last stdout line.\n"
        ),
    )
    parser.add_argument(
        "--embedpilot",
        default="embedpilot",
        help="Path to embedpilot CLI executable (.exe supported), or name on PATH (default: embedpilot)",
    )
    parser.add_argument(
        "--project-dir",
        default=default_project_dir(),
        help="Path to m6-selftest CMake project directory (default: <repo>/examples/m6-selftest)",
    )
    parser.add_argument(
        "--backend",
        default="jlink-gdb-server",
        help="EmbedPilot backend (default: jlink-gdb-server)",
    )
    parser.add_argument(
        "--probe",
        default=None,
        help="Optional probe selector, e.g. jlink:000069745445 (omit for CLI auto-select)",
    )
    parser.add_argument(
        "--uart",
        default="COM6",
        help="UART serial port connected to PA9/PA10 CH340 (default: COM6, 115200 8N1)",
    )
    parser.add_argument(
        "--svd",
        default=os.environ.get("EMBEDPILOT_SVD"),
        help="CMSIS-SVD file path, e.g. assets/packs/GD32F30x_DFP-2.2.1/SVD/GD32F30x_HD.svd (or EMBEDPILOT_SVD env var)",
    )
    parser.add_argument(
        "--work-dir",
        default=None,
        help="Working directory for temp source copies, builds, audit logs and evidence JSON (default: tempfile.mkdtemp(prefix='m6-hil-')). Not deleted on exit.",
    )
    parser.add_argument(
        "--restore-bin",
        default=None,
        help="Optional firmware .bin to flash back and run in finally cleanup to restore original board state (exit code 0 required)",
    )
    parser.add_argument(
        "--session",
        default="m6-hil",
        help="EmbedPilot session ID to use for the acceptance run (default: m6-hil)",
    )
    parser.add_argument(
        "--target",
        default=None,
        help="Optional target part override passed to connect --target (e.g. N32G451VE for CMSIS-DAP + N32)",
    )
    parser.add_argument(
        "--tick-symbol",
        default="g_ms",
        help="1ms tick counter symbol to verify live increasing (default: g_ms; N32: g_systick_ms)",
    )
    parser.add_argument(
        "--wave-symbol",
        default="g_wave",
        help="Waveform symbol to sample alongside tick symbol (default: g_wave; pass '' to sample tick only)",
    )
    parser.add_argument(
        "--selftest-command",
        default="SELFTEST",
        help="UART command line that triggers the fault before fix (default: SELFTEST; N32: CRASH or SELFTEST)",
    )
    parser.add_argument(
        "--fault-expect-line-regex",
        default=None,
        help="Regex to find the unique fault C source line (default: exact 'return total / divisor;'; N32: 'dividend / divisor')",
    )
    parser.add_argument(
        "--fault-source-basename",
        default=None,
        help="Expected fault source basename (default: basename of --source-file)",
    )
    parser.add_argument(
        "--pass-regex",
        default=None,
        help="Regex expected in UART and RTT reply after fix (default: 'SELFTEST PASS value=100')",
    )
    parser.add_argument(
        "--fix-old",
        default=BUGGY_DIVISOR,
        help=f"Exact source substring replaced once in temp copy (default: {BUGGY_DIVISOR!r})",
    )
    parser.add_argument(
        "--fix-new",
        default=FIXED_DIVISOR,
        help=f"Replacement source substring for --fix-old (default: {FIXED_DIVISOR!r})",
    )
    parser.add_argument(
        "--source-subdir",
        default="",
        help="Subdirectory of --project-dir containing source file (default: ''; N32: src)",
    )
    parser.add_argument(
        "--source-file",
        default="main.c",
        help="Source filename to find fault line and patch (default: main.c)",
    )
    parser.add_argument(
        "--artifact-name",
        default="m6_fixture",
        help="CMake target basename producing build/<name>.axf and build/<name>.bin (default: m6_fixture)",
    )
    parser.add_argument(
        "--rtt-hb-regex",
        default="HB ms=",
        help="Regex expected in RTT periodic log during T2 (default: 'HB ms=')",
    )
    parser.add_argument(
        "--uart-hb-regex",
        default="HB ms=",
        help="Regex expected in UART periodic capture during T2 (default: 'HB ms=')",
    )
    parser.add_argument(
        "--skip-rtos-check",
        action="store_true",
        help="Skip the `rtos tasks` non-RTOS `detected=false` check while halted in T3",
    )
    return parser.parse_args(argv)


def main(argv=None) -> int:
    args = parse_args(argv)

    work_dir = Path(args.work_dir).resolve() if args.work_dir else Path(tempfile.mkdtemp(prefix="m6-hil-")).resolve()
    work_dir.mkdir(parents=True, exist_ok=True)
    pipe = r"\\.\pipe\embedpilot-m6-" + uuid.uuid4().hex

    print(f"[INFO] M6 HIL starting: work_dir={work_dir}", flush=True)
    print(f"[INFO] Isolated pipe: {pipe}", flush=True)
    runner = HilRunner(args, work_dir, pipe)
    return runner.run()


if __name__ == "__main__":
    sys.exit(main())
