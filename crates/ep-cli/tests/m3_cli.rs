//! M3 CLI integration tests: run real `embedpilot` binaries against an isolated
//! `--pipe` in-process daemon configured with `FakeBackend` + `MockSerialTransport`.
//! Never touches COM3/COM6, real probes, JLinkGDBServerCL or default daemon pipe.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Once};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ep_daemon::{
    Daemon, DaemonClient, DaemonServerConfig, MockSerialTransport, RunningDaemonServer,
    SerialPortInfoRecord,
};
use serde_json::{json, Value};

fn init_env() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        std::env::set_var("EMBEDPILOT_SKIP_USB_ENUM", "1");
    });
}

fn unique_pipe(tag: &str) -> String {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    format!(
        "embedpilot-m3cli-{tag}-{}-{}-{}",
        std::process::id(),
        ep_core::time::now_unix_ms(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    )
}

fn temp_dir(tag: &str) -> PathBuf {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("ep-m3cli-{tag}-{}-{stamp}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn fixture(name: &str) -> String {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("ep-target/tests/fixtures")
        .join(name)
        .display()
        .to_string()
}

struct TestDaemon {
    pipe: String,
    dir: PathBuf,
    mock: MockSerialTransport,
    server: Option<RunningDaemonServer>,
}

impl TestDaemon {
    fn start(tag: &str) -> Self {
        init_env();
        let pipe = unique_pipe(tag);
        let dir = temp_dir(tag);
        let mock = MockSerialTransport::with_ports(vec![SerialPortInfoRecord {
            name: "COM99".to_owned(),
            usb_vid: Some(0x1A86),
            usb_pid: Some(0x7523),
            product: Some("Mock CH340".to_owned()),
            manufacturer: Some("Mock".to_owned()),
            description: Some("USB-SERIAL Mock CH340 (COM99)".to_owned()),
        }]);
        let daemon =
            Daemon::with_artifact_dir(dir.clone()).with_serial_transport(Arc::new(mock.clone()));
        let server = RunningDaemonServer::start(DaemonServerConfig {
            pipe_name: pipe.clone(),
            daemon,
        })
        .unwrap();
        Self {
            pipe,
            dir,
            mock,
            server: Some(server),
        }
    }

    fn run(&self, args: &[&str]) -> Output {
        let mut full: Vec<&str> = vec!["--pipe", self.pipe.as_str()];
        full.extend_from_slice(args);
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_embedpilot"));
        cmd.args(&full)
            .env_remove("EMBEDPILOT_SESSION")
            .env_remove("EMBEDPILOT_DAEMON_PIPE")
            .env_remove("EMBEDPILOT_NO_AUTO_DAEMON")
            .env("EMBEDPILOT_SKIP_USB_ENUM", "1");
        cmd.output().expect("spawn embedpilot")
    }

    fn json(&self, args: &[&str]) -> Value {
        let out = self.run(args);
        assert!(
            out.status.code() == Some(0),
            "expected exit 0 for {args:?}, got {:?}; stdout={} stderr={}",
            out.status.code(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap_or_else(|err| {
            panic!(
                "invalid JSON for {args:?}: {err}; raw={}",
                String::from_utf8_lossy(&out.stdout)
            )
        })
    }

    fn exit_json(&self, args: &[&str], code: i32) -> Value {
        let out = self.run(args);
        assert_eq!(
            out.status.code(),
            Some(code),
            "expected exit {code} for {args:?}; stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap_or_else(|err| {
            panic!(
                "invalid JSON for {args:?}: {err}; raw={}",
                String::from_utf8_lossy(&out.stdout)
            )
        })
    }

    fn client(&self) -> DaemonClient {
        DaemonClient::new(&self.pipe)
    }

    fn connect_fake(&self, sid: &str, elf: Option<&str>) {
        let mut opts = json!({ "session": sid });
        if let Some(p) = elf {
            opts["elf"] = json!(p);
        }
        self.client()
            .request(
                "connect",
                json!({ "backend": "fake", "opts": opts }),
                Duration::from_secs(5),
            )
            .unwrap();
    }

    fn hook(&self, sid: &str, extra: Value) -> Value {
        let mut body = json!({ "session": sid });
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        self.client()
            .request("debug_fake_hook", body, Duration::from_secs(5))
            .unwrap()
    }
}

impl Drop for TestDaemon {
    fn drop(&mut self) {
        if let Some(s) = self.server.take() {
            s.shutdown();
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn m3_cli_help_documents_safety_and_confirm() {
    let td = TestDaemon::start("help");
    for (sub, needles) in [
        (
            &["rtt", "read"][..],
            &["RdOff", "NO_BLOCK_SKIP", "--confirm", "退出码"][..],
        ),
        (
            &["rtt", "write"][..],
            &[
                "L2",
                "--confirm",
                "--hex",
                "--read-ms",
                "RdOff",
                "RTT_DOWN_FULL",
                "退出码",
            ][..],
        ),
        (
            &["rtt", "stream"][..],
            &["RdOff", "interval-ms", "--events", "退出码"][..],
        ),
        (
            &["serial", "capture"][..],
            &["COM6", "SERIAL_PORT_BUSY", "--until"][..],
        ),
        (
            &["serial", "write"][..],
            &["L2", "--confirm", "--hex", "--capture-ms"][..],
        ),
        (
            &["sample"][..],
            &["--period-ms", "CSV", "stop_id", "--events"][..],
        ),
        (&["sample", "stop"][..], &["CSV", "幂等"][..]),
    ] {
        let mut a = sub.to_vec();
        a.push("--help");
        let out = td.run(&a);
        assert_eq!(out.status.code(), Some(0));
        let text = String::from_utf8_lossy(&out.stdout);
        for n in needles {
            assert!(text.contains(n), "help {a:?} missing `{n}`:\n{text}");
        }
    }
}

#[test]
fn m3_cli_serial_list_capture_write_and_busy_exit_codes() {
    let td = TestDaemon::start("serial");
    let list = td.json(&["serial", "list", "--json"]);
    assert_eq!(list["count"], 1);
    assert_eq!(list["ports"][0]["name"], "COM99");

    // serial write without --confirm -> exit 4
    let err = td.exit_json(
        &[
            "serial", "write", "--port", "COM99", "--data", "PING\n", "--json",
        ],
        4,
    );
    assert_eq!(err["code"], "CONFIRMATION_REQUIRED");
    assert_eq!(err["requires_confirmation"], true);
    assert_eq!(td.mock.total_open_calls(), 0);

    // dry-run -> exit 0, dry_run=true, port never opened
    let dry = td.json(&[
        "serial",
        "write",
        "--port",
        "COM99",
        "--data",
        "PING\n",
        "--dry-run",
        "--json",
    ]);
    assert_eq!(dry["dry_run"], true);
    assert_eq!(dry["bytes_written"], 5);
    assert_eq!(td.mock.total_open_calls(), 0);

    // --hex --confirm --capture-ms -> script reply PONG_UART\n
    td.mock.on_write_reply("COM99", b"PING\n", b"PONG_UART\n");
    let w = td.json(&[
        "serial",
        "write",
        "--port",
        "COM99",
        "--hex",
        "--data",
        "50494e470a",
        "--confirm",
        "--capture-ms",
        "100",
        "--json",
    ]);
    assert_eq!(w["dry_run"], false);
    assert_eq!(w["bytes_written"], 5);
    assert_eq!(w["reply_preview"], "PONG_UART\n");

    // Invalid --until regex -> exit 1 INVALID_ARGUMENT
    let re_err = td.exit_json(
        &[
            "serial", "capture", "--port", "COM99", "--until", "([", "--json",
        ],
        1,
    );
    assert_eq!(re_err["code"], "INVALID_ARGUMENT");

    // capture --until early match via Mock periodic RX
    td.mock.set_periodic_rx("COM99", b"TICK seq=5 wave=20\n");
    let cap = td.json(&[
        "serial",
        "capture",
        "--port",
        "COM99",
        "--duration",
        "5",
        "--until",
        "wave=20",
        "--json",
    ]);
    assert_eq!(cap["matched"], true);
    assert_eq!(cap["stop_reason"], "regex_match");
    assert!(cap["file"].as_str().unwrap().ends_with(".bin"));
    assert!(Path::new(cap["file"].as_str().unwrap()).exists());
    td.mock.set_periodic_rx("COM99", b"");

    // Single-owner busy across two sessions on `COM99` vs `com99` -> exit 2 SERIAL_PORT_BUSY.
    // Start a background capture directly on RPC with session s-busy-1, then CLI with s-busy-2.
    let opts1 = json!({ "session": "s-busy-1" });
    let st = td
        .client()
        .request(
            "serial_capture_start",
            json!({
                "backend": "fake",
                "serial": { "port": "COM99", "duration": 15 },
                "opts": opts1,
            }),
            Duration::from_secs(5),
        )
        .unwrap();
    assert_eq!(st["state"], "running");

    let busy = td.exit_json(
        &[
            "serial",
            "capture",
            "--port",
            "com99",
            "--duration",
            "1",
            "--session",
            "s-busy-2",
            "--backend",
            "fake",
            "--json",
        ],
        2,
    );
    assert_eq!(busy["code"], "SERIAL_PORT_BUSY");
    assert_eq!(busy["category"], "probe");
    assert_eq!(busy["retryable"], true);

    // Clean up: serial stop for session s-busy-1 releases lease and handle.
    let stopped = td.json(&["serial", "stop", "--session", "s-busy-1", "--json"]);
    assert!(stopped["stopped_count"].as_u64().unwrap() >= 1);
    assert_eq!(td.mock.active_handle_count("COM99"), 0);
}

#[test]
fn m3_cli_rtt_read_stream_ndjson_and_stop() {
    let td = TestDaemon::start("rtt");
    let sid = "s-cli-rtt";
    td.connect_fake(sid, None);

    td.hook(
        sid,
        json!({
            "action": "push_rtt",
            "data_text": "TICK seq=10 wave=5\nINFO boot\nTICK seq=11 wave=15\n",
        }),
    );
    let r1 = td.json(&[
        "rtt",
        "read",
        "--session",
        sid,
        "--regex",
        "^TICK",
        "--json",
    ]);
    assert_eq!(r1["channel"], 0);
    assert_eq!(r1["rtt_mode"], "NO_BLOCK_SKIP");
    assert_eq!(r1["bytes_read"], 49);
    assert_eq!(r1["matched_count"], 2);
    assert_eq!(r1["overflow_suspected"], false);
    assert!(Path::new(r1["file"].as_str().unwrap()).exists());
    assert!(r1["evidence"]["evidence_id"].is_string());

    // Invalid regex -> exit 1
    let err = td.exit_json(
        &["rtt", "read", "--session", sid, "--regex", "([", "--json"],
        1,
    );
    assert_eq!(err["code"], "INVALID_ARGUMENT");

    // rtt stream --events ndjson outputs parseable lines ending in final summary object.
    td.hook(
        sid,
        json!({
            "action": "push_rtt",
            "data_text": "TICK seq=12 wave=20\n",
        }),
    );
    let out = td.run(&[
        "rtt",
        "stream",
        "--session",
        sid,
        "--duration",
        "1",
        "--interval-ms",
        "20",
        "--regex",
        "TICK",
        "--events",
        "ndjson",
    ]);
    assert_eq!(out.status.code(), Some(0));
    let raw = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = raw.lines().filter(|l| !l.trim().is_empty()).collect();
    assert!(!lines.is_empty());
    for line in &lines {
        let _: Value = serde_json::from_str(line).expect("each ndjson line is valid JSON");
    }
    let last: Value = serde_json::from_str(lines.last().unwrap()).unwrap();
    assert!(last.get("task_id").is_some());
    assert!(last.get("file").is_some());
    assert!(last["bytes_collected"].as_u64().unwrap() >= 20);

    // rtt stop idempotent -> exit 0
    let s = td.json(&["rtt", "stop", "--session", sid, "--json"]);
    assert_eq!(s["kind"], "rtt");

    // disconnect -> release session
    let d = td.json(&[
        "disconnect",
        "--session",
        sid,
        "--backend",
        "fake",
        "--json",
    ]);
    assert_eq!(d["disconnected"], true);
}

#[test]
fn m3_cli_sample_summary_ndjson_symbol_not_found_and_swo_gate() {
    let td = TestDaemon::start("sample");
    let sid = "s-cli-sample";
    let elf_path = fixture("m3_fixture.axf");
    td.connect_fake(sid, Some(&elf_path));

    // Find g_wave & g_tick_count addresses via symbol RPC/offline query.
    let elf = ep_target::load_elf_file(Path::new(&elf_path)).unwrap();
    let wave_addr = elf.find_symbol("g_wave").unwrap().address;
    let tick_addr = elf.find_symbol("g_tick_count").unwrap().address;

    // Seed SRAM values via FakeBackend hook (constant across sample window).
    td.hook(
        sid,
        json!({
            "action": "set_memory_value",
            "address": wave_addr,
            "data_hex": "2c010000", // 300
        }),
    );
    td.hook(
        sid,
        json!({
            "action": "set_memory_value",
            "address": tick_addr,
            "data_hex": "2c010000",
        }),
    );

    let sum = td.json(&[
        "sample",
        "--session",
        sid,
        "--symbols",
        "g_wave,g_tick_count",
        "--duration",
        "1",
        "--period-ms",
        "50",
        "--json",
    ]);
    assert!(sum["samples"].as_u64().unwrap() >= 5);
    assert_eq!(sum["stats"]["g_wave"]["min"], 300.0);
    assert_eq!(sum["stats"]["g_wave"]["max"], 300.0);
    assert_eq!(sum["stats"]["g_wave"]["mean"], 300.0);
    assert_eq!(sum["stats"]["g_wave"]["first"], 300.0);
    assert_eq!(sum["stats"]["g_wave"]["last"], 300.0);
    assert!(sum["stats"].get("g_tick_count").is_some());
    assert!(Path::new(sum["file"].as_str().unwrap()).exists());
    // Summary must NOT contain raw sample arrays:
    assert!(sum.get("samples_array").is_none());
    assert!(sum["samples"].is_number());
    assert!(
        sum["evidence"]["data"]["mode"] == "live_memory_read"
            || sum["evidence"]["data"]["artifact_id"].is_string()
    );

    // Missing symbol -> SYMBOL_NOT_FOUND exit 2
    let miss = td.exit_json(
        &[
            "sample",
            "--session",
            sid,
            "--symbols",
            "missing_xyz_99",
            "--duration",
            "1",
            "--json",
        ],
        2,
    );
    assert_eq!(miss["code"], "SYMBOL_NOT_FOUND");

    // Missing symbols arg -> usage exit 1
    let no_sym = td.exit_json(&["sample", "--session", sid, "--json"], 1);
    assert_eq!(no_sym["category"], "usage");

    // sample without elf when session has none -> exit 1
    let sid2 = "s-cli-sample-noelf";
    // Only one default fake probe serial: disconnect sid first so sid2 can take the probe lease.
    td.json(&[
        "disconnect",
        "--session",
        sid,
        "--backend",
        "fake",
        "--json",
    ]);
    td.connect_fake(sid2, None);
    let no_elf = td.exit_json(
        &["sample", "--session", sid2, "--symbols", "g_wave", "--json"],
        1,
    );
    assert_eq!(no_elf["category"], "usage");

    // sample --events ndjson -> every line valid JSON, last line is summary object.
    td.hook(
        sid2,
        json!({
            "action": "set_memory_value",
            "address": wave_addr,
            "data_hex": "0a000000",
        }),
    );
    let out = td.run(&[
        "sample",
        "--session",
        sid2,
        "--symbols",
        "g_wave",
        "--elf",
        &elf_path,
        "--duration",
        "1",
        "--period-ms",
        "30",
        "--events",
        "ndjson",
    ]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let raw = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = raw.lines().filter(|l| !l.trim().is_empty()).collect();
    assert!(!lines.is_empty());
    for l in &lines {
        let _: Value = serde_json::from_str(l).unwrap();
    }
    let last: Value = serde_json::from_str(lines.last().unwrap()).unwrap();
    assert!(last.get("samples").is_some());
    assert!(last.get("file").is_some());

    // `sample stop` idempotent exit 0
    let stp = td.json(&["sample", "stop", "--session", sid2, "--json"]);
    assert_eq!(stp["kind"], "sample");

    // SWO gate RPC: `swo_itm=false` -> UNSUPPORTED_CAPABILITY exit 2, next_action recommends RTT/UART.
    let swo_err = td
        .client()
        .request(
            "swo_read",
            json!({ "backend": "fake", "opts": { "session": sid2 } }),
            Duration::from_secs(3),
        )
        .unwrap_err();
    assert_eq!(swo_err.code, "UNSUPPORTED_CAPABILITY");
    assert_eq!(swo_err.exit_code().as_i32(), 2);
    assert!(swo_err.message.contains("RTT") && swo_err.message.contains("UART"));
}

#[test]
fn m3_cli_rtt_write_confirm_dry_run_and_hex_validation() {
    let td = TestDaemon::start("rtt-write-cli");
    let sid = "s-cli-rttw";
    td.connect_fake(sid, None);

    // Without --confirm -> exit 4 CONFIRMATION_REQUIRED.
    let err = td.exit_json(
        &[
            "rtt",
            "write",
            "--session",
            sid,
            "--data",
            "PING\\n",
            "--json",
        ],
        4,
    );
    assert_eq!(err["code"], "CONFIRMATION_REQUIRED");
    assert_eq!(err["requires_confirmation"], true);

    // Invalid --hex -> exit 1 INVALID_ARGUMENT.
    let err_hex = td.exit_json(
        &[
            "rtt",
            "write",
            "--session",
            sid,
            "--hex",
            "zz",
            "--confirm",
            "--json",
        ],
        1,
    );
    assert_eq!(err_hex["code"], "INVALID_ARGUMENT");

    // Dry-run without --confirm -> exit 0 dry_run=true bytes_written=0.
    let dry = td.json(&[
        "rtt",
        "write",
        "--session",
        sid,
        "--data",
        "PING\\n",
        "--dry-run",
        "--json",
    ]);
    assert_eq!(dry["dry_run"], true);
    assert_eq!(dry["bytes_written"], 0);
    assert_eq!(dry["planned_bytes"], 5);

    // Confirmed --data "PING\n" -> bytes_written=5, WrOff advances 0 -> 5.
    let w = td.json(&[
        "rtt",
        "write",
        "--session",
        sid,
        "--data",
        "PING\\n",
        "--confirm",
        "--json",
    ]);
    assert_eq!(w["bytes_written"], 5);
    assert_eq!(w["down_wr_off_before"], 0);
    assert_eq!(w["down_wr_off_after"], 5);
    assert!(w["cb_address"].is_u64());

    // Over 16 KiB -> exit 1 INVALID_ARGUMENT.
    let big = "A".repeat(16 * 1024 + 1);
    let err_big = td.exit_json(
        &[
            "rtt",
            "write",
            "--session",
            sid,
            "--data",
            &big,
            "--confirm",
            "--json",
        ],
        1,
    );
    assert_eq!(err_big["code"], "INVALID_ARGUMENT");
}
