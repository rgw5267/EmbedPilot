//! Offline `rtt write` daemon + IPC + audit integration tests (FakeBackend only; never touches hardware).

use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use ep_core::{codes, BackendKind, SessionId};
use ep_daemon::{
    CallOptions, Daemon, DaemonClient, DaemonServerConfig, RttWriteParams, RunningDaemonServer,
};

fn temp_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "ep-rtt-write-{tag}-{}-{}",
        std::process::id(),
        ep_core::time::now_unix_ms()
    ));
    fs::create_dir_all(&d).unwrap();
    d
}

fn read_u32_le(daemon: &mut Daemon, opts: &CallOptions, addr: u32) -> u32 {
    let report = daemon
        .read_memory(BackendKind::Fake, addr, 4, opts)
        .unwrap();
    let hex = report.data_hex.unwrap();
    let mut bytes = [0u8; 4];
    for (i, b) in bytes.iter_mut().enumerate() {
        *b = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap();
    }
    u32::from_le_bytes(bytes)
}

fn session_opts(sid: &str) -> CallOptions {
    CallOptions::default().session(Some(SessionId::new(sid)))
}

fn set_mem_u32(daemon: &mut Daemon, sid: &str, addr: u32, val: u32) {
    daemon
        .debug_fake_hook(ep_daemon::FakeHookParams {
            action: "set_memory_value".to_owned(),
            session: Some(SessionId::new(sid)),
            address: Some(addr),
            data_hex: Some(
                val.to_le_bytes()
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect(),
            ),
            ..Default::default()
        })
        .unwrap();
}

#[test]
fn rtt_write_confirm_gate_dry_run_wrap_full_and_audit() {
    let dir = temp_dir("main");
    let audit_dir = dir.join("audit");
    let mut daemon = Daemon::with_artifact_dir(dir.clone()).with_audit_dir(audit_dir.clone());
    let sid = "s-rtt-write";
    let opts = session_opts(sid);
    daemon.connect(BackendKind::Fake, &opts).unwrap();

    let cb = ep_probe::fake::FakeBackend::FAKE_RTT_CB_ADDR;
    let down_wr_addr = cb + 48 + 12;
    let down_rd_addr = cb + 48 + 16;
    let wr0 = read_u32_le(&mut daemon, &opts, down_wr_addr);
    let rd0 = read_u32_le(&mut daemon, &opts, down_rd_addr);
    let err = daemon
        .rtt_write(
            BackendKind::Fake,
            RttWriteParams {
                data: Some("PING\\n".to_owned()),
                ..Default::default()
            },
            &opts,
        )
        .unwrap_err();
    assert_eq!(err.code, codes::CONFIRMATION_REQUIRED);
    assert_eq!(err.exit_code().as_i32(), 4);
    assert!(err.requires_confirmation);
    assert_eq!(read_u32_le(&mut daemon, &opts, down_wr_addr), wr0);
    assert_eq!(read_u32_le(&mut daemon, &opts, down_rd_addr), rd0);
    let err_hex = daemon
        .rtt_write(
            BackendKind::Fake,
            RttWriteParams {
                hex: Some("abc".to_owned()),
                ..Default::default()
            },
            &opts,
        )
        .unwrap_err();
    assert_eq!(err_hex.code, codes::INVALID_ARGUMENT);
    assert_eq!(err_hex.exit_code().as_i32(), 1);

    let err_both = daemon
        .rtt_write(
            BackendKind::Fake,
            RttWriteParams {
                data: Some("x".to_owned()),
                hex: Some("78".to_owned()),
                ..Default::default()
            },
            &opts,
        )
        .unwrap_err();
    assert_eq!(err_both.code, codes::INVALID_ARGUMENT);
    let dry = daemon
        .rtt_write(
            BackendKind::Fake,
            RttWriteParams {
                data: Some("PING\\n".to_owned()),
                ..Default::default()
            },
            &CallOptions::default()
                .session(Some(SessionId::new(sid)))
                .with_dry_run(true),
        )
        .unwrap();
    assert!(dry.dry_run);
    assert_eq!(dry.bytes_written, 0);
    assert_eq!(dry.planned_bytes, 5);
    assert_eq!(dry.cb_address, Some(cb));
    assert_eq!(dry.down_free_before, Some(1023));
    assert_eq!(read_u32_le(&mut daemon, &opts, down_wr_addr), wr0);
    let mut confirm_opts = opts.clone();
    confirm_opts.confirm = true;
    let w1 = daemon
        .rtt_write(
            BackendKind::Fake,
            RttWriteParams {
                data: Some("PING\\n".to_owned()),
                ..Default::default()
            },
            &confirm_opts,
        )
        .unwrap();
    assert_eq!(w1.bytes_written, 5);
    assert_eq!(w1.down_wr_off_before, Some(0));
    assert_eq!(w1.down_wr_off_after, Some(5));
    assert_eq!(w1.down_free_after, Some(1018));
    assert_eq!(w1.flags, Some(0));
    assert!(w1.evidence.validate().is_ok());
    set_mem_u32(&mut daemon, sid, down_rd_addr, 5);
    set_mem_u32(&mut daemon, sid, down_wr_addr, 1020);
    let w_wrap = daemon
        .rtt_write(
            BackendKind::Fake,
            RttWriteParams {
                hex: Some("313233343536".to_owned()),
                ..Default::default()
            },
            &confirm_opts,
        )
        .unwrap();
    assert_eq!(w_wrap.bytes_written, 6);
    assert_eq!(w_wrap.down_wr_off_before, Some(1020));
    assert_eq!(w_wrap.down_wr_off_after, Some(2));

    let err_full = daemon
        .rtt_write(
            BackendKind::Fake,
            RttWriteParams {
                data: Some("abc".to_owned()),
                ..Default::default()
            },
            &confirm_opts,
        )
        .unwrap_err();
    assert_eq!(err_full.code, codes::RTT_DOWN_FULL);
    assert_eq!(err_full.category, ep_core::ErrorCategory::Target);
    assert_eq!(err_full.exit_code().as_i32(), 2);
    assert!(err_full.retryable);
    assert_eq!(read_u32_le(&mut daemon, &opts, down_wr_addr), 2);

    let err_ch = daemon
        .rtt_write(
            BackendKind::Fake,
            RttWriteParams {
                channel: Some(1),
                data: Some("x".to_owned()),
                ..Default::default()
            },
            &confirm_opts,
        )
        .unwrap_err();
    assert_eq!(err_ch.exit_code().as_i32(), 2);

    let err_cb = daemon
        .rtt_write(
            BackendKind::Fake,
            RttWriteParams {
                cb_address: Some(0x0800_0000),
                data: Some("x".to_owned()),
                ..Default::default()
            },
            &confirm_opts,
        )
        .unwrap_err();
    assert_eq!(err_cb.exit_code().as_i32(), 2);
    let pipe = format!("embedpilot-rttw-test-{}", std::process::id());
    let daemon_ipc =
        Daemon::with_artifact_dir(dir.join("ipc-art")).with_audit_dir(audit_dir.clone());
    let server = RunningDaemonServer::start(DaemonServerConfig {
        pipe_name: pipe.clone(),
        daemon: daemon_ipc,
    })
    .unwrap();
    let client = DaemonClient::new(&pipe);
    client
        .request(
            "connect",
            serde_json::json!({ "backend": "fake", "opts": { "session": "ipc-rttw" } }),
            Duration::from_secs(5),
        )
        .unwrap();
    let denied = client.request(
        "rtt_write",
        serde_json::json!({
            "backend": "fake",
            "rtt_write": { "channel": 0, "data": "PING" },
            "opts": { "session": "ipc-rttw", "confirm": false }
        }),
        Duration::from_secs(5),
    );
    assert!(denied.is_err());
    let ok_w = client
        .request(
            "rtt_write",
            serde_json::json!({
                "backend": "fake",
                "rtt_write": { "channel": 0, "data": "PING" },
                "opts": { "session": "ipc-rttw", "confirm": true }
            }),
            Duration::from_secs(5),
        )
        .unwrap();
    assert_eq!(ok_w["bytes_written"], 4);
    assert!(ok_w["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|w| w.as_str().unwrap_or("").contains("FakeBackend")));

    let content = fs::read_to_string(audit_dir.join("audit.jsonl")).unwrap();
    let mut saw_denied = false;
    let mut saw_ok = false;
    for line in content.lines() {
        let v: serde_json::Value = serde_json::from_str(line).unwrap();
        if v["method"] == "rtt_write" {
            assert_eq!(v["safety_level"], "L2");
            if v["outcome"] == "CONFIRMATION_REQUIRED" {
                assert_eq!(v["confirmed"], false);
                assert_eq!(v["exit_code"], 4);
                saw_denied = true;
            } else if v["outcome"] == "ok" {
                assert_eq!(v["confirmed"], true);
                assert_eq!(v["exit_code"], 0);
                assert_eq!(v["args_summary"]["data_len"], 4);
                saw_ok = true;
            }
        }
    }
    drop(server);
    assert!(
        saw_denied && saw_ok,
        "missing rtt_write audit entries: {content}"
    );
    let _ = fs::remove_dir_all(&dir);
}
