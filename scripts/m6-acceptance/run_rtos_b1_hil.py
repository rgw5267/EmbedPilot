#!/usr/bin/env python3
"""Slice B1 CMSIS-DAP + N32G451VE HIL validation script (isolated pipe, offline-safe).

Strictly uses:
  --backend probe-rs --probe cmsisdap:0001A0000002 --target N32G451VE
  UART: COM7 only
  Isolated --pipe embedpilot-b1-<suffix> and --audit-dir %TEMP%\b1-audit-<suffix>
Never touches J-Link, COM6, COM3, or GD32; never kills any process by name.
Cleanup uses only `disconnect`, `daemon stop` on our isolated pipe, and restores
owner's original N32 LED firmware before stopping the daemon.
"""
import json
import os
import subprocess
import sys
import tempfile
import time
import uuid
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
CLI = Path(os.environ.get("EMBEDPILOT_EXE", str(ROOT / "target" / "debug" / "embedpilot.exe")))
SUFFIX = uuid.uuid4().hex[:8]
PIPE = f"embedpilot-b1-{SUFFIX}"
AUDIT_DIR = Path(tempfile.gettempdir()) / f"b1-audit-{SUFFIX}"
WORK_DIR = Path(tempfile.gettempdir()) / f"b1-hil-{SUFFIX}"
WORK_DIR.mkdir(parents=True, exist_ok=True)
AUDIT_DIR.mkdir(parents=True, exist_ok=True)

ENV = os.environ.copy()
ENV["EMBEDPILOT_DAEMON_PIPE"] = PIPE
ENV["EMBEDPILOT_AUDIT_DIR"] = str(AUDIT_DIR)
ENV["EMBEDPILOT_NO_WEB"] = "1"

LOG_FILE = WORK_DIR / "evidence.jsonl"
SESSION = f"b1-hil-{SUFFIX}"


def run_cli(args, timeout=120, allow_nonzero=True):
    cmd = [
        str(CLI),
        "--pipe", PIPE,
        "--audit-dir", str(AUDIT_DIR),
        "--no-web",
        "--json",
        *args,
    ]
    t0 = time.time()
    p = subprocess.run(cmd, env=ENV, capture_output=True, text=True, timeout=timeout)
    dt = round(time.time() - t0, 3)
    try:
        data = json.loads(p.stdout.strip()) if p.stdout.strip() else None
    except json.JSONDecodeError:
        data = {"_raw_stdout": p.stdout, "_raw_stderr": p.stderr}
    rec = {"args": args, "rc": p.returncode, "elapsed_s": dt, "data": data}
    with LOG_FILE.open("a", encoding="utf-8") as f:
        f.write(json.dumps(rec, ensure_ascii=False) + "\n")
    if not allow_nonzero and p.returncode != 0:
        raise RuntimeError(f"CLI failed rc={p.returncode}: {args}\nstdout={p.stdout}\nstderr={p.stderr}")
    return p.returncode, data


def start_daemon():
    # Explicit daemon start --no-web on our private pipe
    rc, res = run_cli([
        "daemon", "start",
    ], timeout=60, allow_nonzero=True)
    if rc != 0:
        # daemon run in background via subprocess.Popen on private pipe
        cmd = [str(CLI), "--pipe", PIPE, "--audit-dir", str(AUDIT_DIR), "--no-web", "daemon", "run"]
        proc = subprocess.Popen(cmd, env=ENV, stdout=(WORK_DIR / "daemon.out").open("w"), stderr=(WORK_DIR / "daemon.err").open("w"))
        for _ in range(50):
            rc2, st = run_cli(["daemon", "status"], timeout=10)
            if rc2 == 0 and isinstance(st, dict) and st.get("running"):
                return st
            time.sleep(0.3)
        raise RuntimeError(f"daemon failed to become ready: {st}")
    return res


def symbol_addr(axf: Path, name: str) -> int:
    rc, res = run_cli(["symbol", "--elf", str(axf), "--name", name], allow_nonzero=False)
    sym = (res or {}).get("symbol") or {}
    addr = sym.get("address") or res.get("address")
    if not isinstance(addr, int):
        raise RuntimeError(f"no address for {name}: {res}")
    return addr


def read_u32(session: str, addr: int) -> int:
    rc, res = run_cli(["read-mem", "--session", session, "--address", f"0x{addr:08X}", "--length", "4"], allow_nonzero=False)
    hex_data = (res or {}).get("data_hex") or (res or {}).get("bytes_hex") or (res or {}).get("hex")
    if not hex_data:
        ev = (res or {}).get("evidence", {}).get("data", {})
        hex_data = ev.get("data_hex")
    if hex_data:
        return int.from_bytes(bytes.fromhex(hex_data[:8]), "little")
    vals = (res or {}).get("words") or (res or {}).get("values")
    if vals:
        return vals[0]
    raise RuntimeError(f"cannot parse read-mem u32 response: {res}")


def task_by_name(rep, name):
    for t in (rep or {}).get("tasks", []):
        if t.get("name") == name:
            return t
    return None


def validate_kind(kind_label: str, hb_prefix: str, rtos_sel: str):
    fixture_dir = ROOT / "examples" / "rtos" / f"{kind_label}-fixture" / "build"
    axf = fixture_dir / f"{kind_label}_fixture.axf"
    bin_file = fixture_dir / f"{kind_label}_fixture.bin"
    assert axf.exists() and bin_file.exists(), f"missing fixture files in {fixture_dir}"
    main_c = (fixture_dir.parent / "main.c").read_text(encoding="utf-8")
    div_line_no = next(i + 1 for i, l in enumerate(main_c.splitlines()) if "dividend / divisor" in l and "=" in l)

    g_sensor_addr = symbol_addr(axf, "g_sensor_count")
    g_rtt_addr = symbol_addr(axf, "g_rtt_cb")
    summary = {"kind": kind_label, "expected_div_line": div_line_no, "steps": {}}

    print(f"=== [{kind_label}] connect / flash / run ===", flush=True)
    connect_args = [
        "connect", "--backend", "probe-rs", "--probe", "cmsisdap:0001A0000002",
        "--target", "N32G451VE", "--elf", str(axf), "--session", SESSION,
    ]
    # Disconnect leftover session name if any (fresh session names per script run anyway)
    rc, conn = run_cli(connect_args, allow_nonzero=False)
    summary["steps"]["connect"] = {"rc": rc, "session_id": (conn or {}).get("session_id"), "stop_id": (conn or {}).get("stop_id")}

    rc, fl = run_cli([
        "flash", "--file", str(bin_file), "--confirm-flash", "--session", SESSION,
        "--backend", "probe-rs",
    ], timeout=180, allow_nonzero=False)
    assert (fl or {}).get("verified") is True, f"flash not verified: {fl}"
    summary["steps"]["flash"] = {"verified": fl.get("verified"), "bytes_written": fl.get("bytes_written")}

    run_cli(["run", "--session", SESSION, "--backend", "probe-rs"], allow_nonzero=False)
    time.sleep(1.2)

    # UART COM7 heartbeat capture (run serial capture or serial write with capture_ms)
    rc, uart_cap = run_cli([
        "serial", "write", "--port", "COM7", "--baud", "115200", "--data", "PING\n",
        "--confirm", "--capture-ms", "1500", "--session", SESSION, "--backend", "probe-rs",
    ], timeout=30, allow_nonzero=False)
    summary["steps"]["uart_ping"] = uart_cap
    uart_text = json.dumps(uart_cap, ensure_ascii=False)
    assert f"{hb_prefix}_HB" in uart_text or f"{hb_prefix}_PONG_UART" in uart_text, f"UART did not show {hb_prefix}_HB/PONG: {uart_text}"

    rc, rtt_res = run_cli([
        "rtt", "read", "--session", SESSION, "--channel", "0", "--cb-address", f"0x{g_rtt_addr:08X}",
        "--max-bytes", "2048", "--backend", "probe-rs",
    ], timeout=30, allow_nonzero=False)
    summary["steps"]["rtt_read"] = rtt_res
    assert hb_prefix in json.dumps(rtt_res, ensure_ascii=False), f"RTT read missing {hb_prefix}: {rtt_res}"

    s1 = read_u32(SESSION, g_sensor_addr)
    time.sleep(0.4)
    s2 = read_u32(SESSION, g_sensor_addr)
    assert s2 > s1, f"g_sensor_count did not increase: {s1} -> {s2}"
    summary["steps"]["sensor_count"] = {"first": s1, "second": s2}

    # 2. Running rtos tasks without --halt -> TARGET_RUNNING (exit 2)
    rc_run, rep_run = run_cli([
        "rtos", "tasks", "--session", SESSION, "--elf", str(axf), "--rtos", "auto", "--backend", "probe-rs",
    ], timeout=30)
    assert rc_run == 2, f"expected exit 2 TARGET_RUNNING while running, got {rc_run}: {rep_run}"
    err_code = ((rep_run or {}).get("error") or {}).get("code") or (rep_run or {}).get("code")
    assert err_code == "TARGET_RUNNING", f"expected TARGET_RUNNING code: {rep_run}"
    summary["steps"]["running_no_halt"] = {"rc": rc_run, "code": err_code}

    # --halt returns detected=true, rtos_kind, 3 task names; then resume via run
    rc, rep = run_cli([
        "rtos", "tasks", "--session", SESSION, "--elf", str(axf), "--rtos", "auto", "--halt", "--backend", "probe-rs",
    ], timeout=60, allow_nonzero=False)
    assert rep.get("detected") is True
    expected_rtos_kind = "rtx5" if rtos_sel == "rtx5" else "threadx"
    assert rep.get("rtos_kind") == expected_rtos_kind, f"rtos_kind mismatch: {rep.get('rtos_kind')}"
    for tn in ("SensorTask", "WorkerTask", "FaultTask"):
        assert task_by_name(rep, tn) is not None, f"missing {tn} in {rep}"

    # Also verify --rtos explicit selection works
    rc_f, rep_f = run_cli([
        "rtos", "tasks", "--session", SESSION, "--elf", str(axf), "--rtos", rtos_sel, "--backend", "probe-rs",
    ], timeout=60, allow_nonzero=False)
    assert rep_f.get("detected") is True and rep_f.get("rtos_kind") == expected_rtos_kind
    run_cli(["run", "--session", SESSION, "--backend", "probe-rs"], allow_nonzero=False)

    # 3. LOWSTACK via COM7 while target running
    time.sleep(0.4)
    w_before = task_by_name(rep, "WorkerTask")
    free_before = w_before.get("stack_free_bytes")
    rc, ls_resp = run_cli([
        "serial", "write", "--port", "COM7", "--baud", "115200", "--data", "LOWSTACK\n",
        "--confirm", "--capture-ms", "500", "--session", SESSION, "--backend", "probe-rs",
    ], timeout=30, allow_nonzero=False)
    assert f"{hb_prefix}_LOWSTACK_DONE" in json.dumps(ls_resp, ensure_ascii=False), f"missing LOWSTACK_DONE: {ls_resp}"

    rc, rep_ls = run_cli([
        "rtos", "tasks", "--session", SESSION, "--elf", str(axf), "--rtos", rtos_sel, "--halt", "--backend", "probe-rs",
    ], timeout=60, allow_nonzero=False)
    w_after = task_by_name(rep_ls, "WorkerTask")
    free_after = w_after.get("stack_free_bytes")
    if rtos_sel == "rtx5":
        assert isinstance(free_before, int) and isinstance(free_after, int), (free_before, free_after)
        assert free_after < free_before, f"RTX5 WorkerTask stack_free_bytes did not drop: {free_before} -> {free_after}"
    else:
        assert free_after is None, f"ThreadX stack_free_bytes must stay null: {free_after}"
        assert w_after.get("stack_free_note") is not None
        assert rep_ls.get("warnings"), "ThreadX report should include honest warnings"
        assert w_after.get("stack_base") is not None and w_after.get("stack_pointer") is not None
        assert w_after["stack_base"] < w_after["stack_pointer"] < w_after["stack_top"]
    summary["steps"]["lowstack"] = {
        "uart_reply_found": True,
        "worker_free_before": free_before,
        "worker_free_after": free_after,
        "worker_sp_after": w_after.get("stack_pointer"),
        "worker_stack_base": w_after.get("stack_base"),
        "worker_stack_top": w_after.get("stack_top"),
        "stack_free_note": w_after.get("stack_free_note"),
    }
    run_cli(["run", "--session", SESSION, "--backend", "probe-rs"], allow_nonzero=False)

    # 4. CRASH via COM7 -> halt -> diagnose
    time.sleep(0.4)
    rc, crash_resp = run_cli([
        "serial", "write", "--port", "COM7", "--baud", "115200", "--data", "CRASH\n",
        "--confirm", "--capture-ms", "300", "--session", SESSION, "--backend", "probe-rs",
    ], timeout=30, allow_nonzero=False)
    time.sleep(0.8)
    rc_h, _ = run_cli(["halt", "--session", SESSION, "--backend", "probe-rs"], timeout=30, allow_nonzero=True)
    rc_d, diag = run_cli([
        "diagnose", "--session", SESSION, "--elf", str(axf), "--backend", "probe-rs",
    ], timeout=60, allow_nonzero=False)
    d = (diag or {}).get("diagnosis") or {}
    rt = d.get("rtos") or {}
    ft = rt.get("fault_task") or {}
    hyp0 = (d.get("hypotheses") or [{}])[0]
    pc_res = ((d.get("fault_location") or {}).get("pc_resolution") or {})
    loc = pc_res.get("location") or {}
    summary["steps"]["diagnose"] = {
        "active_fault": diag.get("active_fault"),
        "stop_id": diag.get("stop_id"),
        "hyp0_code": hyp0.get("code"),
        "rtos_kind": rt.get("rtos_kind"),
        "fault_task_name": ft.get("name"),
        "match_method": rt.get("match_method"),
        "confidence": rt.get("confidence"),
        "stacked_pc_file": loc.get("file"),
        "stacked_pc_line": loc.get("line"),
        "expected_div_line": div_line_no,
        "warnings": d.get("warnings"),
    }
    assert diag.get("active_fault") is True, f"not active_fault: {diag}"
    assert hyp0.get("code") == "DIVBYZERO", f"hyp0 != DIVBYZERO: {d.get('hypotheses')}"
    assert ft.get("name") == "FaultTask", f"fault_task != FaultTask: {rt}"
    assert rt.get("match_method") == "psp_in_task_stack", f"match_method != psp_in_task_stack: {rt}"
    assert loc.get("line") == div_line_no, f"stacked_pc line {loc} != expected {div_line_no}"

    # 5. core dump at fault stop
    core_path = WORK_DIR / f"{kind_label}.core"
    rc, core_rep = run_cli([
        "core", "dump", "--session", SESSION, "--elf", str(axf),
        "--out", str(core_path), "--backend", "probe-rs",
    ], timeout=120, allow_nonzero=False)
    manifest_path = Path(core_rep["manifest_file"])
    manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
    magic = core_path.read_bytes()[:4]
    assert magic == b"\x7fELF", f"core not ELF: {magic}"
    assert manifest.get("rtos_kind") == expected_rtos_kind
    assert manifest.get("rtos", {}).get("tasks"), "manifest missing rtos tasks"
    summary["steps"]["core_dump"] = {
        "file": str(core_path),
        "size_bytes": core_path.stat().st_size,
        "elf_magic": magic.decode("latin1"),
        "manifest_rtos_kind": manifest.get("rtos_kind"),
        "manifest_task_count": len(manifest["rtos"]["tasks"]),
        "manifest_stop_id": manifest.get("stop_id"),
    }

    # Reset + run recovery
    run_cli(["reset", "--session", SESSION, "--backend", "probe-rs"], timeout=30, allow_nonzero=True)
    run_cli(["run", "--session", SESSION, "--backend", "probe-rs"], timeout=30, allow_nonzero=False)
    time.sleep(0.8)
    s_r = read_u32(SESSION, g_sensor_addr)
    summary["steps"]["post_crash_recovery_sensor"] = s_r

    # 6. Two consecutive rounds flash -> run -> rtos tasks --halt -> run (session stability)
    rounds = []
    for r in range(2):
        # Halt before re-flashing an already-connected session so CMSIS-DAP HID
        # SWJ sequence doesn't race active target traffic.
        run_cli(["halt", "--session", SESSION, "--backend", "probe-rs"], timeout=30, allow_nonzero=True)
        time.sleep(0.3)
        rc, f_r = run_cli([
            "flash", "--file", str(bin_file), "--confirm-flash", "--session", SESSION, "--backend", "probe-rs",
        ], timeout=180, allow_nonzero=False)
        assert f_r.get("verified") is True
        time.sleep(0.2)
        run_cli(["run", "--session", SESSION, "--backend", "probe-rs"], allow_nonzero=False)
        time.sleep(0.6)
        rc, t_r = run_cli([
            "rtos", "tasks", "--session", SESSION, "--elf", str(axf), "--rtos", rtos_sel, "--halt", "--backend", "probe-rs",
        ], timeout=60, allow_nonzero=False)
        assert t_r.get("detected") is True
        run_cli(["run", "--session", SESSION, "--backend", "probe-rs"], allow_nonzero=False)
        rounds.append({"round": r + 1, "stop_id_after_halt": t_r.get("stop_id"), "task_count": t_r.get("task_count"), "session_kept": True})
    summary["steps"]["stability_rounds"] = rounds

    run_cli(["disconnect", "--session", SESSION, "--backend", "probe-rs"], timeout=30, allow_nonzero=False)
    print(f"=== [{kind_label}] DONE ===", flush=True)
    return summary


def restore_owner_led():
    led_pipe = f"{PIPE}-led"
    led_env = dict(ENV, EMBEDPILOT_DAEMON_PIPE=led_pipe)

    def led_cli(args, timeout=120, allow_nonzero=True):
        cmd = [str(CLI), "--pipe", led_pipe, "--audit-dir", str(AUDIT_DIR), "--no-web", "--json", *args]
        p = subprocess.run(cmd, env=led_env, capture_output=True, text=True, timeout=timeout)
        try:
            data = json.loads(p.stdout.strip()) if p.stdout.strip() else None
        except json.JSONDecodeError:
            data = {"_raw_stdout": p.stdout, "_raw_stderr": p.stderr}
        with LOG_FILE.open("a", encoding="utf-8") as f:
            f.write(json.dumps({"pipe": led_pipe, "args": args, "rc": p.returncode, "data": data}, ensure_ascii=False) + "\n")
        if not allow_nonzero and p.returncode != 0:
            raise RuntimeError(f"LED CLI failed rc={p.returncode}: {args}\nstdout={p.stdout}")
        return p.returncode, data

    led_dir_env = os.environ.get("N32_LED_DEMO_DIR", "").strip()
    if not led_dir_env:
        raise RuntimeError(
            "N32_LED_DEMO_DIR is not set: set it to the directory containing "
            "n32g45x_led_demo.bin and n32g45x_led_demo.axf to restore owner firmware"
        )
    led_dir = Path(led_dir_env)
    led_bin = led_dir / "n32g45x_led_demo.bin"
    led_axf = led_dir / "n32g45x_led_demo.axf"
    if not led_bin.is_file() or not led_axf.is_file():
        raise RuntimeError(f"Owner N32 LED firmware files missing in {led_dir}")
    print("=== Restoring owner N32 LED firmware ===", flush=True)
    led_session = f"{SESSION}-led"
    led_cli(["daemon", "start"], timeout=60, allow_nonzero=True)
    time.sleep(0.5)
    try:
        rc, conn = led_cli([
            "connect", "--backend", "probe-rs", "--probe", "cmsisdap:0001A0000002",
            "--target", "N32G451VE", "--elf", str(led_axf), "--session", led_session,
        ], timeout=60, allow_nonzero=False)
        rc, fl = led_cli([
            "flash", "--file", str(led_bin), "--confirm-flash", "--session", led_session,
            "--backend", "probe-rs",
        ], timeout=180, allow_nonzero=False)
        assert fl.get("verified") is True, f"LED flash not verified: {fl}"
        led_cli(["run", "--session", led_session, "--backend", "probe-rs"], allow_nonzero=False)
        time.sleep(0.5)

        rc, srep = led_cli(["symbol", "--elf", str(led_axf), "--name", "g_systick_ms"], allow_nonzero=False)
        g_systick_addr = (srep.get("symbol") or {}).get("address") or srep.get("address")

        def read_systick():
            rc, m = led_cli(["read-mem", "--session", led_session, "--address", f"0x{g_systick_addr:08X}", "--length", "4"], allow_nonzero=False)
            return int.from_bytes(bytes.fromhex(m["data_hex"][:8]), "little")

        t1 = read_systick()
        time.sleep(0.6)
        t2 = read_systick()
        assert t2 > t1, f"g_systick_ms not increasing: {t1} -> {t2}"
        led_evidence = {"verified": fl.get("verified"), "g_systick_ms_addr": hex(g_systick_addr), "systick_first": t1, "systick_second": t2}
        return led_evidence
    finally:
        led_cli(["disconnect", "--session", led_session, "--backend", "probe-rs"], timeout=30, allow_nonzero=True)
        led_cli(["daemon", "stop"], timeout=30, allow_nonzero=True)


def main():
    os.environ["EMBEDPILOT_NO_WEB"] = "1"
    start_daemon()
    results = {}
    try:
        results["rtx5"] = validate_kind("rtx5", "RTX5", "rtx5")
        results["threadx"] = validate_kind("threadx", "TX", "threadx")
    except Exception as exc:
        results["error"] = repr(exc)
        raise
    finally:
        # Always release main debug session lease before attempting LED restore,
        # and always disconnect LED session + stop our private daemon on exit.
        run_cli(["disconnect", "--session", SESSION, "--backend", "probe-rs"], timeout=30, allow_nonzero=True)
        led_session = f"{SESSION}-led"
        try:
            results["led_restore"] = restore_owner_led()
        except Exception as exc:
            results["led_restore_error"] = repr(exc)
        finally:
            run_cli(["disconnect", "--session", led_session, "--backend", "probe-rs"], timeout=30, allow_nonzero=True)
            rc, st = run_cli(["daemon", "stop"], timeout=30, allow_nonzero=True)
            results["daemon_stop_rc"] = rc
            time.sleep(1.0)
        out_json = WORK_DIR / "summary.json"
        out_json.write_text(json.dumps(results, ensure_ascii=False, indent=2), encoding="utf-8")
    print("SUMMARY_PATH:", out_json)
    print(json.dumps(results, ensure_ascii=False, indent=2))


if __name__ == "__main__":
    main()
