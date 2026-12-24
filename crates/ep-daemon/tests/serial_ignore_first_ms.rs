//! `serial capture` / `serial write` `--ignore-first-ms` 离线测试（MockSerialTransport + 可注入虚拟时钟）。

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ep_core::BackendKind;
use ep_daemon::{
    wait_task_status, CallOptions, Daemon, MockSerialTransport, SerialCaptureParams,
    SerialWriteParams,
};

fn temp_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "ep-serial-ignore-{tag}-{}-{}",
        std::process::id(),
        ep_core::time::now_unix_ms()
    ));
    fs::create_dir_all(&d).unwrap();
    d
}

#[test]
fn serial_capture_ignores_prefix_glitch_and_still_matches_until_regex() {
    let dir = temp_dir("capture");
    let mock = MockSerialTransport::new();
    // t=0ms 到达 4 字节毛刺（含会误触发的伪 PONG 片段），t=50ms 到达真实回包。
    mock.push_rx_at("COM6", 0, b"\xff\x00PO");
    mock.push_rx_at("COM6", 50, b"PONG_UART\r\n");
    let clock = mock.virtual_clock_handle();

    let mut daemon = Daemon::with_artifact_dir(dir.clone())
        .with_serial_transport(Arc::new(mock.clone()))
        .with_serial_clock_hook(move |_start: Instant| {
            Duration::from_millis(clock.load(Ordering::SeqCst))
        });

    let task = daemon
        .serial_capture_start(
            BackendKind::Fake,
            SerialCaptureParams {
                port: "COM6".to_owned(),
                baud: Some(115200),
                duration: Some(5),
                until: Some("PONG_UART".to_owned()),
                max_bytes: None,
                ignore_first_ms: Some(20),
            },
            &CallOptions::default(),
        )
        .unwrap();

    let final_task = wait_task_status(
        &daemon.shared_tasks(),
        &task.task_id,
        Duration::from_secs(5),
    )
    .unwrap();
    assert_eq!(final_task.state, "completed", "task={final_task:?}");
    let report: ep_daemon::SerialCaptureReport =
        serde_json::from_value(final_task.result.unwrap()).unwrap();
    assert_eq!(report.ignore_first_ms, 20);
    assert_eq!(report.ignored_prefix_bytes, 4, "report={report:?}");
    assert_eq!(report.bytes_read, b"PONG_UART\r\n".len());
    assert_eq!(report.head_preview, "PONG_UART\r\n");
    assert!(report.matched);
    assert_eq!(report.stop_reason, "regex_match");
    assert!(report
        .warnings
        .iter()
        .any(|w| w.contains("4") && w.contains("20")));
    assert_eq!(fs::read(&report.file).unwrap(), b"PONG_UART\r\n");
    assert_eq!(mock.active_handle_count("COM6"), 0);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn serial_write_capture_window_ignores_initial_glitch_bytes() {
    let dir = temp_dir("write");
    let mock = MockSerialTransport::new();
    mock.push_rx_at("COM9", 0, b"\xaa\xbb");
    mock.push_rx_at("COM9", 30, b"OK\r\n");
    // 最后一个到达后推进到窗口结束，保证循环正常退出
    mock.push_rx_at("COM9", 500, b"");
    let clock = mock.virtual_clock_handle();

    let mut daemon = Daemon::with_artifact_dir(dir.clone())
        .with_serial_transport(Arc::new(mock))
        .with_serial_clock_hook(move |_start: Instant| {
            Duration::from_millis(clock.load(Ordering::SeqCst))
        });

    let opts = CallOptions {
        confirm: true,
        ..CallOptions::default()
    };
    let report = daemon
        .serial_write(
            BackendKind::Fake,
            SerialWriteParams {
                port: "COM9".to_owned(),
                baud: Some(115200),
                data: "PING".to_owned(),
                hex: false,
                capture_ms: Some(200),
                ignore_first_ms: Some(10),
            },
            &opts,
        )
        .unwrap();

    assert_eq!(report.ignore_first_ms, 10);
    assert_eq!(report.ignored_prefix_bytes, 2);
    assert_eq!(report.reply_bytes, Some(4));
    assert_eq!(report.reply_preview.as_deref(), Some("OK\r\n"));
    assert!(report.warnings.iter().any(|w| w.contains("2")));

    let _ = fs::remove_dir_all(&dir);
}
