//! Offline CLI tests for `embedpilot web` (M5).
//! Uses isolated random `--pipe` + temporary `--audit-dir` + `127.0.0.1:0` and
//! always stops the test daemon at the end. Never touches default daemon pipe.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use ep_daemon::{Daemon, DaemonClient, DaemonServerConfig, RunningDaemonServer};
use serde_json::Value;

static SEQ: AtomicU64 = AtomicU64::new(1);

fn unique_pipe(tag: &str) -> String {
    format!(
        "ep-m5-cli-web-{tag}-{}-{}-{}",
        std::process::id(),
        ep_core::time::now_unix_ms(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    )
}

fn temp_dir(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!(
        "ep-m5-cli-{tag}-{}-{}",
        std::process::id(),
        ep_core::time::now_unix_ms()
    ));
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn run_cli(pipe: &str, audit_dir: &PathBuf, extra_env: &[(&str, &str)], args: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_embedpilot"));
    cmd.args(["--pipe", pipe, "--audit-dir", audit_dir.to_str().unwrap()])
        .args(args)
        .env_remove("EMBEDPILOT_SESSION")
        .env_remove("EMBEDPILOT_NO_AUTO_DAEMON")
        .env("EMBEDPILOT_AUDIT_DIR", audit_dir)
        .env("EMBEDPILOT_SKIP_USB_ENUM", "1")
        .env("EMBEDPILOT_WEB_PORT", "0");
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    cmd.output().expect("spawn embedpilot")
}

fn http_get(port: u16, path: &str, auth: Option<&str>) -> (u16, String) {
    let mut s = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).expect("tcp connect");
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut req = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n");
    if let Some(a) = auth {
        req.push_str(&format!("Authorization: Bearer {a}\r\n"));
    }
    req.push_str("\r\n");
    s.write_all(req.as_bytes()).unwrap();
    s.flush().unwrap();
    let mut buf = Vec::new();
    s.read_to_end(&mut buf).unwrap();
    let text = String::from_utf8_lossy(&buf).into_owned();
    let status: u16 = text
        .split_whitespace()
        .nth(1)
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    (status, text)
}

#[test]
fn cli_web_help_documents_token_loopback_and_stop() {
    let pipe = unique_pipe("help");
    let dir = temp_dir("help");
    let out = run_cli(&pipe, &dir, &[], &["web", "--help"]);
    assert_eq!(out.status.code(), Some(0));
    let text = String::from_utf8_lossy(&out.stdout);
    for needle in [
        "用途：",
        "示例：",
        "安全",
        "退出码",
        "#token=",
        "127.0.0.1",
        "daemon stop",
        "--open",
        "--json",
    ] {
        assert!(
            text.contains(needle),
            "web --help missing `{needle}`:\n{text}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_web_autostarts_isolated_daemon_serves_pages_and_stops_cleanly() {
    let pipe = unique_pipe("autostart");
    let dir = temp_dir("autostart");

    // `embedpilot web --json` should auto-start detached daemon on this isolated pipe.
    let out = run_cli(&pipe, &dir, &[], &["web", "--json"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "web --json failed; stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let v: Value = serde_json::from_slice(&out.stdout).expect("valid JSON output");
    assert_eq!(v["running"], true);
    assert_eq!(v["listen"], "127.0.0.1");
    let port = v["port"].as_u64().unwrap() as u16;
    assert!(port > 0);
    let token = v["token"].as_str().unwrap();
    assert_eq!(token.len(), 64);
    assert_eq!(
        v["url"].as_str().unwrap(),
        format!("http://127.0.0.1:{port}/#token={token}")
    );

    // Also test human-readable output prints URL line.
    let out_human = run_cli(&pipe, &dir, &[], &["web"]);
    assert_eq!(out_human.status.code(), Some(0));
    let human_text = String::from_utf8_lossy(&out_human.stdout);
    assert!(human_text
        .trim()
        .contains(&format!("http://127.0.0.1:{port}/#token=")));

    // Access home page and authenticated /api/overview.
    let (st_root, body_root) = http_get(port, "/", None);
    assert_eq!(st_root, 200);
    assert!(body_root.contains("EmbedPilot"));
    let (st_unauth, _) = http_get(port, "/api/overview", None);
    assert_eq!(st_unauth, 401);
    let (st_auth, body_auth) = http_get(port, "/api/overview", Some(token));
    assert_eq!(st_auth, 200);
    assert!(body_auth.contains("\"running\""));

    // Audit log was written into our isolated audit dir, not user's real dir.
    assert!(
        dir.join("audit.jsonl").exists(),
        "isolated audit.jsonl missing"
    );

    // Stop via `embedpilot --pipe ... daemon stop` and confirm web port closes.
    let stop = run_cli(&pipe, &dir, &[], &["daemon", "stop", "--json"]);
    assert_eq!(stop.status.code(), Some(0));
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if TcpStream::connect((Ipv4Addr::LOCALHOST, port)).is_err() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        TcpStream::connect((Ipv4Addr::LOCALHOST, port)).is_err(),
        "web port still listening after daemon stop"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_web_start_rpc_brings_up_web_even_when_daemon_started_with_no_web() {
    let pipe = unique_pipe("noweb");
    let dir = temp_dir("noweb");
    let daemon = Daemon::new()
        .with_audit_dir(dir.join("audit"))
        .with_web_enabled(false);
    let server = RunningDaemonServer::start(DaemonServerConfig {
        pipe_name: pipe.clone(),
        daemon,
    })
    .unwrap();
    let client = DaemonClient::new(&pipe);
    std::thread::sleep(Duration::from_millis(80));

    // Plain web_info without start should report running=false.
    let info0 = client
        .request(
            "web_info",
            serde_json::json!({ "start": false }),
            Duration::from_secs(3),
        )
        .unwrap();
    assert_eq!(info0["running"], false);

    // `embedpilot web --json` passes start=true -> brings up Web dynamically.
    let out = run_cli(&pipe, &dir, &[], &["web", "--json"]);
    assert_eq!(out.status.code(), Some(0));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["running"], true);
    assert_eq!(v["listen"], "127.0.0.1");

    let _ = client.shutdown();
    drop(server);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_subprocess_connect_pushes_session_and_audit_events_over_ws() {
    use tungstenite::client::IntoClientRequest;
    use tungstenite::Message;

    let pipe = unique_pipe("cli-ws");
    let dir = temp_dir("cli-ws");

    let start = run_cli(&pipe, &dir, &[], &["daemon", "start", "--json"]);
    assert_eq!(
        start.status.code(),
        Some(0),
        "daemon start failed: {}",
        String::from_utf8_lossy(&start.stderr)
    );

    let web_out = run_cli(&pipe, &dir, &[], &["web", "--json"]);
    assert_eq!(web_out.status.code(), Some(0));
    let wv: Value = serde_json::from_slice(&web_out.stdout).unwrap();
    let port = wv["port"].as_u64().unwrap() as u16;
    let token = wv["token"].as_str().unwrap();

    let tcp = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
    tcp.set_read_timeout(Some(Duration::from_millis(150))).ok();
    let req = format!("ws://127.0.0.1:{port}/ws?token={token}")
        .into_client_request()
        .unwrap();
    let (mut ws, _) = tungstenite::client(req, tcp).expect("WS connect");

    let conn_out = run_cli(
        &pipe,
        &dir,
        &[],
        &[
            "connect",
            "--backend",
            "fake",
            "--session",
            "cli-s",
            "--json",
        ],
    );
    assert_eq!(
        conn_out.status.code(),
        Some(0),
        "CLI connect subprocess failed: {}",
        String::from_utf8_lossy(&conn_out.stderr)
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_session = false;
    let mut saw_audit = false;
    while Instant::now() < deadline && !(saw_session && saw_audit) {
        match ws.read() {
            Ok(Message::Text(t)) => {
                if let Ok(v) = serde_json::from_str::<Value>(&t) {
                    if v["type"] == "session" {
                        saw_session = true;
                    }
                    if v["type"] == "audit" {
                        saw_audit = true;
                    }
                }
            }
            Ok(Message::Ping(p)) => {
                let _ = ws.send(Message::Pong(p));
            }
            Ok(_) => {}
            Err(tungstenite::Error::Io(e))
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => break,
        }
    }
    assert!(
        saw_session,
        "WS did not receive `session` event from real CLI connect"
    );
    assert!(
        saw_audit,
        "WS did not receive `audit` event from real CLI connect"
    );

    let _ = ws.close(None);
    let stop = run_cli(&pipe, &dir, &[], &["daemon", "stop"]);
    assert_eq!(stop.status.code(), Some(0));
    let _ = std::fs::remove_dir_all(&dir);
}
