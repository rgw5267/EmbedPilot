//! M3 daemon integration tests (all offline: FakeBackend + MockSerialTransport).
//!
//! Covers RTT end-to-end read/consume/overflow/regex/stream/stop/disconnect,
//! UART Mock capture/write/single-owner lease case-insensitivity, sample CSV +
//! stats + `ERR` injection + cancel, and SWO capability gating.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ep_core::{codes, BackendKind, SessionId};
use ep_daemon::{
    CallOptions, Daemon, DaemonClient, DaemonServerConfig, MockSerialTransport, RttParams,
    RunningDaemonServer, SampleParams, SerialCaptureParams, SerialPortInfoRecord,
    SerialWriteParams,
};
use ep_probe::fake::FakeBackend;

fn fixture(name: &str) -> String {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("ep-target/tests/fixtures")
        .join(name)
        .display()
        .to_string()
}

fn temp_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "ep-m3-int-{tag}-{}-{}",
        std::process::id(),
        ep_core::time::now_unix_ms()
    ));
    fs::create_dir_all(&d).unwrap();
    d
}

fn session_opts(sid: &str, elf: Option<String>) -> CallOptions {
    CallOptions::default()
        .session(Some(SessionId::new(sid)))
        .elf(elf)
}

fn hook_push_rtt(daemon: &mut Daemon, sid: &str, channel: usize, text: &str) -> serde_json::Value {
    daemon
        .debug_fake_hook(ep_daemon::FakeHookParams {
            action: "push_rtt".to_owned(),
            session: Some(SessionId::new(sid)),
            channel: Some(channel),
            data_text: Some(text.to_owned()),
            ..Default::default()
        })
        .unwrap()
}

#[test]
fn rtt_read_end_to_end_consume_regex_overflow_and_cb_cache() {
    let dir = temp_dir("rtt-read");
    let mut daemon = Daemon::with_artifact_dir(dir.clone());
    let sid = "s-rtt-read";
    let opts = session_opts(sid, None);
    daemon.connect(BackendKind::Fake, &opts).unwrap();

    // Missing regex syntax -> exit 1 Usage error.
    let bad_re = daemon.rtt_read(
        BackendKind::Fake,
        RttParams {
            regex: Some("(unclosed".to_owned()),
            ..Default::default()
        },
        &opts,
    );
    assert_eq!(bad_re.unwrap_err().code, codes::INVALID_ARGUMENT);

    // Target writes two lines; `rtt read` scans RAM and consumes.
    hook_push_rtt(&mut daemon, sid, 0, "TICK seq=1 wave=-10\nBOOT ready\n");
    let r1 = daemon
        .rtt_read(
            BackendKind::Fake,
            RttParams {
                regex: Some("^TICK".to_owned()),
                ..Default::default()
            },
            &opts,
        )
        .unwrap();
    assert_eq!(r1.cb_address, FakeBackend::FAKE_RTT_CB_ADDR);
    assert_eq!(r1.rtt_mode, "NO_BLOCK_SKIP");
    assert_eq!(r1.bytes_read, 31);
    assert_eq!(r1.matched_count, Some(1));
    assert!(r1.text_preview.contains("TICK seq=1"));
    assert!(!r1.text_preview.contains("BOOT ready"));
    assert_eq!(fs::read(&r1.file).unwrap().len(), 31);
    assert!(r1.warnings.iter().any(|w| w.contains("NO_BLOCK_SKIP")));
    assert!(r1.evidence.validate().is_ok());

    // Second read without new target writes -> 0 bytes (RdOff was advanced!).
    let r2 = daemon
        .rtt_read(BackendKind::Fake, RttParams::default(), &opts)
        .unwrap();
    assert_eq!(r2.bytes_read, 0);

    // Write new bytes -> only new bytes returned (no duplicates).
    hook_push_rtt(&mut daemon, sid, 0, "NEW=42\n");
    let r3 = daemon
        .rtt_read(BackendKind::Fake, RttParams::default(), &opts)
        .unwrap();
    assert_eq!(r3.bytes_read, 7);
    assert_eq!(r3.text_preview, "NEW=42\n");

    // Hex format preview.
    let r4 = daemon
        .rtt_read(
            BackendKind::Fake,
            RttParams {
                format: Some("hex".to_owned()),
                ..Default::default()
            },
            &opts,
        )
        .unwrap();
    assert_eq!(r4.text_preview, ""); // buffer empty again

    // Overflow / full buffer anomaly: write until size-1 (1023 bytes) fills ring.
    hook_push_rtt(&mut daemon, sid, 0, &"A".repeat(1023));
    let r_full = daemon
        .rtt_read(
            BackendKind::Fake,
            RttParams {
                max_bytes: Some(4096),
                ..Default::default()
            },
            &opts,
        )
        .unwrap();
    assert_eq!(r_full.bytes_read, 1023);
    assert!(
        r_full.overflow_suspected,
        "near-full ring should flag overflow_suspected"
    );
    assert!(r_full
        .warnings
        .iter()
        .any(|w| w.contains("上限边缘") || w.contains("积压")));

    // Target-side drop simulation when target writes beyond capacity (NO_BLOCK_SKIP).
    let drop_info = hook_push_rtt(&mut daemon, sid, 0, &"B".repeat(1500));
    assert!(drop_info["simulated_target_dropped"].as_u64().unwrap() > 0);

    // Missing CB when CB signature corrupted -> RTT_CONTROL_BLOCK_NOT_FOUND exit 2.
    let mut daemon2 = Daemon::with_artifact_dir(dir);
    let opts2 = session_opts("s-rtt-none", None);
    daemon2.connect(BackendKind::Fake, &opts2).unwrap();
    // Explicit bogus cb address outside CB contents -> controlled error.
    let err = daemon2
        .rtt_read(
            BackendKind::Fake,
            RttParams {
                cb_address: Some(0x2000_1234),
                ..Default::default()
            },
            &opts2,
        )
        .unwrap_err();
    assert_eq!(err.code, codes::RTT_CONTROL_BLOCK_NOT_FOUND);
    assert_eq!(err.exit_code().as_i32(), 2);
    assert!(err.next_action.contains("--cb-address"));
}

#[test]
fn rtt_stream_runs_in_background_and_daemon_stays_responsive_and_cancels() {
    let dir = temp_dir("rtt-stream");
    let mut daemon = Daemon::with_artifact_dir(dir.clone());
    let sid = "s-rtt-stream";
    let opts = session_opts(sid, None);
    daemon.connect(BackendKind::Fake, &opts).unwrap();

    let st = daemon
        .rtt_stream_start(
            BackendKind::Fake,
            RttParams {
                duration: Some(30),
                interval_ms: Some(10),
                max_bytes: Some(1024 * 1024),
                regex: Some("DATA".to_owned()),
                ..Default::default()
            },
            &opts,
        )
        .unwrap();
    assert_eq!(st.state, "running");

    hook_push_rtt(&mut daemon, sid, 0, "DATA chunk 1\nnoise\nDATA chunk 2\n");

    let pipe = format!(
        "embedpilot-m3-test-{}-{}",
        std::process::id(),
        ep_core::time::now_unix_ms()
    );
    let server = RunningDaemonServer::start(DaemonServerConfig {
        pipe_name: pipe.clone(),
        daemon: Daemon::with_artifact_dir(dir.join("ipc")).with_audit_dir(dir.join("audit")),
    })
    .unwrap();
    let client = DaemonClient::new(&pipe);
    client
        .request(
            "connect",
            serde_json::json!({
                "backend": BackendKind::Fake,
                "opts": { "session": sid }
            }),
            Duration::from_secs(3),
        )
        .unwrap();

    let started = client
        .request(
            "rtt_stream_start",
            serde_json::json!({
                "backend": BackendKind::Fake,
                "rtt": { "channel": 0, "duration": 30, "interval_ms": 10 },
                "opts": { "session": sid }
            }),
            Duration::from_secs(3),
        )
        .unwrap();
    assert_eq!(started["state"], "running");

    let status = client.status().unwrap();
    assert!(status.running);

    let stopped = client
        .request(
            "rtt_stop",
            serde_json::json!({ "backend": BackendKind::Fake, "opts": { "session": sid } }),
            Duration::from_secs(5),
        )
        .unwrap();
    assert!(stopped["stopped_count"].as_u64().unwrap() >= 1);
    let stopped2 = client
        .request(
            "rtt_stop",
            serde_json::json!({ "backend": BackendKind::Fake, "opts": { "session": sid } }),
            Duration::from_secs(5),
        )
        .unwrap();
    assert_eq!(stopped2["kind"], "rtt");

    let st2 = client
        .request(
            "rtt_stream_start",
            serde_json::json!({
                "backend": BackendKind::Fake,
                "rtt": { "channel": 0, "duration": 30 },
                "opts": { "session": sid }
            }),
            Duration::from_secs(3),
        )
        .unwrap();
    assert_eq!(st2["state"], "running");
    client
        .request(
            "disconnect",
            serde_json::json!({ "backend": BackendKind::Fake, "opts": { "session": sid } }),
            Duration::from_secs(5),
        )
        .unwrap();
    drop(server);

    let stop_rep_local = daemon.rtt_stop(BackendKind::Fake, &opts).unwrap();
    let summary = stop_rep_local
        .last_result
        .clone()
        .expect("stream summary present");
    assert!(summary["file"].as_str().unwrap().ends_with(".bin"));
    assert!(Path::new(summary["file"].as_str().unwrap()).exists());
    assert_eq!(summary["matched_count"].as_u64(), Some(2));
}

#[test]
fn serial_mock_capture_until_timeout_single_owner_and_write_confirm() {
    let dir = temp_dir("serial");
    let mock = MockSerialTransport::new();
    mock.set_ports(vec![SerialPortInfoRecord {
        name: "COM99".to_owned(),
        usb_vid: Some(0x1A86),
        usb_pid: Some(0x7523),
        product: Some("USB-SERIAL CH340".to_owned()),
        manufacturer: None,
        description: Some("CH340 mock".to_owned()),
    }]);
    mock.push_rx("COM99", b"hello line1\nREADY token=42\nextra ignored\n");
    mock.on_write_reply("COM99", b"PING", b"PONG_UART\n");

    let mut daemon =
        Daemon::with_artifact_dir(dir.clone()).with_serial_transport(Arc::new(mock.clone()));

    // serial list works without session.
    let list = daemon.serial_list().unwrap();
    assert_eq!(list.count, 1);
    assert_eq!(list.ports[0].name, "COM99");

    // Empty port list mock returns count 0 without panic.
    mock.set_ports(vec![]);
    assert_eq!(daemon.serial_list().unwrap().count, 0);

    // serial write without confirm -> exit 4 CONFIRMATION_REQUIRED.
    let opts_no_confirm = CallOptions::default().session(Some(SessionId::new("s1")));
    let w_err = daemon
        .serial_write(
            BackendKind::Fake,
            SerialWriteParams {
                port: "COM99".to_owned(),
                data: "PING\n".to_owned(),
                ..Default::default()
            },
            &opts_no_confirm,
        )
        .unwrap_err();
    assert_eq!(w_err.code, codes::CONFIRMATION_REQUIRED);
    assert_eq!(w_err.exit_code().as_i32(), 4);

    // dry_run: returns plan without opening port or writing.
    let dry_opts = CallOptions::default().with_dry_run(true);
    let w_dry = daemon
        .serial_write(
            BackendKind::Fake,
            SerialWriteParams {
                port: "COM99".to_owned(),
                data: "PING\n".to_owned(),
                ..Default::default()
            },
            &dry_opts,
        )
        .unwrap();
    assert!(w_dry.dry_run);
    assert_eq!(mock.total_open_calls(), 0);

    // confirmed serial write with --capture-ms receives scripted reply.
    let mut confirm_opts = CallOptions::default().session(Some(SessionId::new("s1")));
    confirm_opts.confirm = true;
    let w_ok = daemon
        .serial_write(
            BackendKind::Fake,
            SerialWriteParams {
                port: "COM99".to_owned(),
                data: "PING\n".to_owned(),
                capture_ms: Some(30),
                ..Default::default()
            },
            &confirm_opts,
        )
        .unwrap();
    assert_eq!(w_ok.bytes_written, 5);
    assert!(
        w_ok.reply_preview
            .as_deref()
            .unwrap_or("")
            .ends_with("PONG_UART\n"),
        "got {:?}",
        w_ok.reply_preview
    );
    assert!(mock.written_bytes("COM99").starts_with(b"PING\n"));

    // serial capture --until regex match early stop.
    mock.push_rx("COM99", b"TICK seq=1 wave=0\nTICK seq=2 wave=10\n");
    let c_opts = CallOptions::default().session(Some(SessionId::new("s-cap")));
    let st = daemon
        .serial_capture_start(
            BackendKind::Fake,
            SerialCaptureParams {
                port: "COM99".to_owned(),
                baud: Some(115200),
                duration: Some(5),
                until: Some("wave=10".to_owned()),
                max_bytes: None,
                ignore_first_ms: None,
            },
            &c_opts,
        )
        .unwrap();
    let final_st =
        ep_daemon::wait_task_status(&daemon.shared_tasks(), &st.task_id, Duration::from_secs(3))
            .unwrap();
    assert_eq!(final_st.state, "completed");
    let res = final_st.result.unwrap();
    assert_eq!(res["matched"], true);
    assert_eq!(res["stop_reason"], "regex_match");
    assert!(res["bytes_read"].as_u64().unwrap() >= 30);
    let raw_file = fs::read_to_string(res["file"].as_str().unwrap()).unwrap();
    assert!(raw_file.contains("TICK seq=2 wave=10"));

    // Single-owner lease: while a long capture on "COM99" is active,
    // another session using " com99 " (case/whitespace variant) gets SERIAL_PORT_BUSY exit 2.
    let st_long = daemon
        .serial_capture_start(
            BackendKind::Fake,
            SerialCaptureParams {
                port: "COM99".to_owned(),
                duration: Some(20),
                until: None,
                ..Default::default()
            },
            &CallOptions::default().session(Some(SessionId::new("owner-a"))),
        )
        .unwrap();
    // Give thread a moment to start reading (port lease acquired synchronously in start).
    let busy_err = daemon
        .serial_capture_start(
            BackendKind::Fake,
            SerialCaptureParams {
                port: " com99 ".to_owned(),
                duration: Some(1),
                ..Default::default()
            },
            &CallOptions::default().session(Some(SessionId::new("owner-b"))),
        )
        .unwrap_err();
    assert_eq!(busy_err.code, codes::SERIAL_PORT_BUSY);
    assert_eq!(busy_err.category, ep_core::ErrorCategory::Probe);
    assert_eq!(busy_err.exit_code().as_i32(), 2);
    assert!(busy_err.retryable);

    // Timeout without matching regex -> stop_reason="duration".
    let t0 = Instant::now();
    let st_timeout = daemon
        .serial_capture_start(
            BackendKind::Fake,
            SerialCaptureParams {
                port: "COM99".to_owned(),
                duration: Some(20), // stopped early by serial_stop below
                until: Some("NEVER_MATCH_THIS_12345".to_owned()),
                ..Default::default()
            },
            &CallOptions::default().session(Some(SessionId::new("owner-a"))),
        )
        .unwrap_err();
    // Previous capture on COM99 is still running under owner-a -> busy!
    assert_eq!(st_timeout.code, codes::SERIAL_PORT_BUSY);
    assert!(t0.elapsed() < Duration::from_secs(1));

    // Disconnect owner-a cancels its capture and releases COM99 lease.
    daemon
        .disconnect(
            BackendKind::Fake,
            &CallOptions::default().session(Some(SessionId::new("owner-a"))),
        )
        .unwrap();
    assert_eq!(mock.active_handle_count("COM99"), 0);

    // Now short capture with 1s duration and unmatchable regex -> stop_reason="duration".
    let st_dur = daemon
        .serial_capture_start(
            BackendKind::Fake,
            SerialCaptureParams {
                port: "COM99".to_owned(),
                duration: Some(1),
                until: Some("NEVER_MATCH_THIS_12345".to_owned()),
                ..Default::default()
            },
            &CallOptions::default().session(Some(SessionId::new("owner-c"))),
        )
        .unwrap();
    let fin_dur = ep_daemon::wait_task_status(
        &daemon.shared_tasks(),
        &st_dur.task_id,
        Duration::from_secs(3),
    )
    .unwrap();
    let res_dur = fin_dur.result.unwrap();
    assert_eq!(res_dur["stop_reason"], "duration");
    assert_eq!(res_dur["matched"], false);
    assert_eq!(mock.active_handle_count("COM99"), 0);
    drop(st_long);
}

#[test]
fn sample_known_sequence_csv_stats_err_and_disconnect_cancel() {
    let dir = temp_dir("sample");
    let elf_path = fixture("m3_fixture.axf");
    let elf = ep_target::load_elf_file(Path::new(&elf_path)).unwrap();
    let wave_addr = elf.find_symbol("g_wave").unwrap().address;
    let tick_addr = elf.find_symbol("g_tick_count").unwrap().address;
    let timeout_addr = elf.find_symbol("g_boot_config").unwrap().address;

    // Deterministic sequence driven by sample_tick_hook before each row's read_memory.
    let known = [-10i32, 0, 30, 50, -5, 100];
    let wave_addr_hook = wave_addr;
    let tick_addr_hook = tick_addr;
    let hook_seq = Arc::new(Mutex::new(known));
    let hook_for_daemon = hook_seq.clone();

    let mut daemon =
        Daemon::with_artifact_dir(dir.clone()).with_sample_tick_hook(move |tick_idx, backend| {
            let idx = (tick_idx as usize) % hook_for_daemon.lock().unwrap().len();
            let v = hook_for_daemon.lock().unwrap()[idx];
            let mut b = backend.lock().unwrap_or_else(|p| p.into_inner());
            b.write_memory(wave_addr_hook, &v.to_le_bytes()).unwrap();
            b.write_memory(tick_addr_hook, &((tick_idx + 100) as u32).to_le_bytes())
                .unwrap();
        });

    let sid = "s-sample";
    let opts = session_opts(sid, Some(elf_path.clone()));
    daemon.connect(BackendKind::Fake, &opts).unwrap();
    // Also test struct field `g_boot_config.timeout_ms` (static value initialized in SRAM? fake SRAM is zero,
    // so write 1000 via debug_fake_hook).
    daemon
        .debug_fake_hook(ep_daemon::FakeHookParams {
            action: "set_memory_value".to_owned(),
            session: Some(SessionId::new(sid)),
            address: Some(timeout_addr),
            data_hex: Some("e8030000".to_owned()),
            ..Default::default()
        })
        .unwrap();

    // Unknown symbol -> SYMBOL_NOT_FOUND exit 2.
    let miss = daemon.sample_start(
        BackendKind::Fake,
        SampleParams {
            symbols: vec!["no_such_symbol_abc".to_owned()],
            ..Default::default()
        },
        &opts,
    );
    assert_eq!(miss.unwrap_err().code, codes::SYMBOL_NOT_FOUND);

    // Missing ELF (neither param nor session elf_path) -> exit 1 usage error.
    let mut daemon_no_elf = Daemon::with_artifact_dir(dir.clone());
    let opts_ne = session_opts("s-no-elf", None);
    daemon_no_elf.connect(BackendKind::Fake, &opts_ne).unwrap();
    let e_no_elf = daemon_no_elf.sample_start(
        BackendKind::Fake,
        SampleParams {
            symbols: vec!["g_wave".to_owned()],
            ..Default::default()
        },
        &opts_ne,
    );
    assert_eq!(e_no_elf.unwrap_err().exit_code().as_i32(), 1);

    // Run controlled sample with --max-samples = 5 and period 5ms.
    let st = daemon
        .sample_start(
            BackendKind::Fake,
            SampleParams {
                symbols: vec![
                    "g_wave".to_owned(),
                    "g_tick_count".to_owned(),
                    "g_boot_config.timeout_ms".to_owned(),
                ],
                duration: Some(10),
                period_ms: Some(5),
                max_samples: Some(5),
                ..Default::default()
            },
            &opts,
        )
        .unwrap();
    let fin =
        ep_daemon::wait_task_status(&daemon.shared_tasks(), &st.task_id, Duration::from_secs(5))
            .unwrap();
    assert_eq!(fin.state, "completed", "status={fin:?}");
    let res = fin.result.unwrap();
    assert_eq!(res["limit_reached"], true);
    assert_eq!(res["samples"], 5);
    assert_eq!(res["requested_period_ms"], 5);
    assert!(res["stats"]["g_wave"]["count"] == serde_json::json!(5));
    assert_eq!(res["stats"]["g_wave"]["first"], serde_json::json!(-10.0));
    assert_eq!(res["stats"]["g_wave"]["min"], serde_json::json!(-10.0));
    assert_eq!(res["stats"]["g_wave"]["max"], serde_json::json!(50.0));
    assert_eq!(res["stats"]["g_wave"]["last"], serde_json::json!(-5.0));
    assert!((res["stats"]["g_wave"]["mean"].as_f64().unwrap() - 13.0).abs() < 1e-9);
    assert_eq!(
        res["stats"]["g_boot_config.timeout_ms"]["mean"],
        serde_json::json!(1000.0)
    );
    assert_eq!(res["stats"].as_object().unwrap().len(), 3);
    assert!(res["evidence"]["data"]["mode"] == serde_json::json!("live_memory_read"));
    assert!(res["warnings"][0]
        .as_str()
        .unwrap()
        .contains("非同一 stop_id"));

    let csv_text = fs::read_to_string(res["file"].as_str().unwrap()).unwrap();
    let lines: Vec<&str> = csv_text.lines().collect();
    assert_eq!(lines.len(), 6); // header + 5 rows
    assert_eq!(
        lines[0],
        "seq,t_ms,g_wave,g_tick_count,g_boot_config.timeout_ms"
    );
    assert_eq!(lines[1].split(',').nth(2), Some("-10"));

    // Simulate read_memory failure on a sample: CSV cell must be `ERR` and read_error_count incremented, never 0!
    daemon
        .debug_fake_hook(ep_daemon::FakeHookParams {
            action: "arm_read_failure".to_owned(),
            session: Some(SessionId::new(sid)),
            address: Some(wave_addr),
            reads: Some(1),
            ..Default::default()
        })
        .unwrap();
    let st_err = daemon
        .sample_start(
            BackendKind::Fake,
            SampleParams {
                symbols: vec!["g_wave".to_owned()],
                duration: Some(10),
                period_ms: Some(5),
                max_samples: Some(3),
                ..Default::default()
            },
            &opts,
        )
        .unwrap();
    let fin_err = ep_daemon::wait_task_status(
        &daemon.shared_tasks(),
        &st_err.task_id,
        Duration::from_secs(5),
    )
    .unwrap();
    let res_err = fin_err.result.unwrap();
    assert_eq!(res_err["read_error_count"], 1, "res_err={res_err}");
    let csv_err = fs::read_to_string(res_err["file"].as_str().unwrap()).unwrap();
    assert!(
        csv_err.lines().any(|l| l.ends_with(",ERR")),
        "csv={csv_err}"
    );

    // Long-running sample cancelled via `disconnect` -> file closed and lease released.
    let st_long = daemon
        .sample_start(
            BackendKind::Fake,
            SampleParams {
                symbols: vec!["g_wave".to_owned()],
                duration: Some(60),
                period_ms: Some(50),
                ..Default::default()
            },
            &opts,
        )
        .unwrap();
    assert_eq!(st_long.state, "running");
    // Also `sample_stop` works directly:
    let stop_rep = daemon
        .sample_stop(BackendKind::Fake, &session_opts(sid, None))
        .unwrap();
    assert!(stop_rep.stopped_count >= 1);
    let last = stop_rep.last_result.unwrap();
    assert_eq!(last["cancelled"], true);
    assert!(Path::new(last["file"].as_str().unwrap()).exists());

    // Start again and disconnect mid-sample -> cancels cleanly.
    let _ = daemon
        .sample_start(
            BackendKind::Fake,
            SampleParams {
                symbols: vec!["g_wave".to_owned()],
                duration: Some(60),
                period_ms: Some(50),
                ..Default::default()
            },
            &opts,
        )
        .unwrap();
    daemon
        .disconnect(BackendKind::Fake, &session_opts(sid, None))
        .unwrap();
    assert!(!daemon.active_sessions().contains(&SessionId::new(sid)));
}

#[test]
fn swo_gating_via_daemon_returns_unsupported_capability_exit_2() {
    let mut daemon = Daemon::new();
    let opts = session_opts("s-swo", None);
    daemon.connect(BackendKind::Fake, &opts).unwrap();
    let err = daemon.read_swo(BackendKind::Fake, &opts).unwrap_err();
    assert_eq!(err.code, codes::UNSUPPORTED_CAPABILITY);
    assert_eq!(err.exit_code().as_i32(), 2);
    assert!(err.message.contains("RTT") && err.message.contains("UART"));
}
