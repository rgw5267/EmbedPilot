use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Once;

use ep_daemon::{Daemon, DaemonServerConfig, RunningDaemonServer};
use serde_json::Value;

fn init_test_env() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        std::env::set_var("EMBEDPILOT_SKIP_USB_ENUM", "1");
    });
}

fn unique_pipe(tag: &str) -> String {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    format!(
        "embedpilot-ipc-{}-{}-{}-{}",
        tag,
        std::process::id(),
        ep_core::time::now_unix_ms(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    )
}

fn run_cli(pipe: &str, args: &[&str]) -> Output {
    let mut full = vec!["--pipe", pipe];
    full.extend_from_slice(args);
    let mut command = Command::new(env!("CARGO_BIN_EXE_embedpilot"));
    command.args(&full);
    command.env_remove("EMBEDPILOT_SESSION");
    command.env_remove("EMBEDPILOT_DAEMON_PIPE");
    command.env_remove("EMBEDPILOT_NO_AUTO_DAEMON");
    command.env("EMBEDPILOT_SKIP_USB_ENUM", "1");
    command.output().expect("spawn embedpilot")
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn json(output: &Output) -> Value {
    let raw = text(&output.stdout);
    serde_json::from_str(raw.trim()).unwrap_or_else(|err| {
        panic!(
            "invalid JSON ({err}); stdout=<<<{raw}>>> stderr=<<<{}>>>",
            text(&output.stderr)
        )
    })
}

fn assert_exit(output: &Output, expected: i32) -> Value {
    assert_eq!(
        output.status.code(),
        Some(expected),
        "exit mismatch; stdout=<<<{}>>> stderr=<<<{}>>>",
        text(&output.stdout),
        text(&output.stderr)
    );
    json(output)
}

struct TestDaemon {
    pipe: String,
    server: Option<RunningDaemonServer>,
}

impl TestDaemon {
    fn start() -> Self {
        init_test_env();
        let pipe = unique_pipe("test");
        let server = RunningDaemonServer::start(DaemonServerConfig {
            pipe_name: pipe.clone(),
            daemon: Daemon::new()
                .with_audit_dir(std::env::temp_dir().join(format!("ep-test-audit-{}", pipe))),
        })
        .expect("start daemon");
        Self {
            pipe,
            server: Some(server),
        }
    }

    fn pipe(&self) -> &str {
        &self.pipe
    }
}

impl Drop for TestDaemon {
    fn drop(&mut self) {
        self.server.take();
    }
}

#[test]
fn cross_process_sessions_stop_id_memory_and_lease_contention() {
    let td = TestDaemon::start();
    let pipe = td.pipe();

    // Process 1: connect; the session/stop_id/lease live in the daemon.
    let connect = assert_exit(
        &run_cli(
            pipe,
            &[
                "connect",
                "--backend",
                "fake",
                "--session",
                "sess-a",
                "--json",
            ],
        ),
        0,
    );
    assert_eq!(connect["session_id"], "sess-a");
    assert_eq!(connect["stop_id"], 1);
    assert_eq!(connect["lease"]["session_id"], "sess-a");
    assert!(connect["lease"]["probe_key"]
        .as_str()
        .is_some_and(|key| key.starts_with("fake:")));

    // Process 2: step x2 observes the persisted stop generation and advances it.
    let step = assert_exit(
        &run_cli(
            pipe,
            &["step", "--session", "sess-a", "--count", "2", "--json"],
        ),
        0,
    );
    assert_eq!(step["stop_id"], 3);
    assert_eq!(step["pc"], 0x0800_0404_u64);

    // Process 3: reset, then confirmed RAM write (safety gate in daemon).
    let reset = assert_exit(
        &run_cli(pipe, &["reset", "--session", "sess-a", "--json"]),
        0,
    );
    assert_eq!(reset["stop_id"], 4);
    assert_eq!(reset["pc"], 0x0800_0400_u64);
    let write = assert_exit(
        &run_cli(
            pipe,
            &[
                "write-mem",
                "--session",
                "sess-a",
                "--address",
                "0x20000000",
                "--data",
                "deadbeef",
                "--confirm",
                "--json",
            ],
        ),
        0,
    );
    assert_eq!(write["verified"], true);
    assert_eq!(write["bytes_written"], 4);

    // Process 4: independent process reads memory and full state from daemon.
    let read = assert_exit(
        &run_cli(
            pipe,
            &[
                "read-mem",
                "--session",
                "sess-a",
                "--address",
                "0x20000000",
                "--length",
                "4",
                "--json",
            ],
        ),
        0,
    );
    assert_eq!(read["data_hex"], "deadbeef");
    let state = assert_exit(
        &run_cli(pipe, &["state", "--session", "sess-a", "--json"]),
        0,
    );
    assert_eq!(state["stop_id"], 4);
    assert_eq!(state["state"], "halted");
    assert_eq!(state["registers"]["pc"], 0x0800_0400_u64);

    // Unconfirmed write in another process is still rejected by daemon gate.
    let denied = assert_exit(
        &run_cli(
            pipe,
            &[
                "write-mem",
                "--session",
                "sess-a",
                "--address",
                "0x20000004",
                "--data",
                "01020304",
                "--json",
            ],
        ),
        4,
    );
    assert_eq!(denied["code"], "CONFIRMATION_REQUIRED");
    assert_eq!(denied["requires_confirmation"], true);

    // Another CLI process trying the same probe gets PROBE_BUSY (exit 2).
    let busy = assert_exit(
        &run_cli(
            pipe,
            &[
                "connect",
                "--backend",
                "fake",
                "--session",
                "sess-b",
                "--json",
            ],
        ),
        2,
    );
    assert_eq!(busy["code"], "PROBE_BUSY");
    assert_eq!(busy["category"], "probe");
    assert_eq!(busy["retryable"], true);
    assert!(!busy["next_action"].as_str().unwrap().is_empty());

    // A different probe serial can run in parallel from a separate CLI process.
    let other = assert_exit(
        &run_cli(
            pipe,
            &[
                "connect",
                "--backend",
                "fake",
                "--probe",
                "FAKE-SN-B",
                "--session",
                "sess-b",
                "--json",
            ],
        ),
        0,
    );
    assert_eq!(other["session_id"], "sess-b");
    assert_eq!(other["probe_serial"], "FAKE-SN-B");
    assert!(other["lease"]["probe_key"]
        .as_str()
        .is_some_and(|key| key.contains("FAKE-SN-B")));

    // Status RPC enumerates both sessions and leases across processes.
    let status = assert_exit(&run_cli(pipe, &["daemon", "status", "--json"]), 0);
    assert_eq!(status["running"], true);
    assert_eq!(
        status["active_sessions"],
        serde_json::json!(["sess-a", "sess-b"])
    );
    assert_eq!(status["active_leases"].as_array().unwrap().len(), 2);

    // Disconnect releases sess-a's lease; a new session can take over the probe.
    let disc = assert_exit(
        &run_cli(
            pipe,
            &[
                "disconnect",
                "--backend",
                "fake",
                "--session",
                "sess-a",
                "--json",
            ],
        ),
        0,
    );
    assert_eq!(disc["disconnected"], true);
    let missing = assert_exit(
        &run_cli(pipe, &["state", "--session", "sess-a", "--json"]),
        1,
    );
    assert_eq!(missing["code"], "SESSION_NOT_FOUND");

    let takeover = assert_exit(
        &run_cli(
            pipe,
            &[
                "connect",
                "--backend",
                "fake",
                "--session",
                "sess-c",
                "--json",
            ],
        ),
        0,
    );
    assert_eq!(takeover["session_id"], "sess-c");
    let status = assert_exit(&run_cli(pipe, &["daemon", "status", "--json"]), 0);
    assert_eq!(
        status["active_sessions"],
        serde_json::json!(["sess-b", "sess-c"])
    );
    assert_eq!(status["active_leases"].as_array().unwrap().len(), 2);

    // Cleanup through CLI disconnect in separate processes.
    assert_exit(
        &run_cli(
            pipe,
            &[
                "disconnect",
                "--backend",
                "fake",
                "--session",
                "sess-b",
                "--json",
            ],
        ),
        0,
    );
    assert_exit(
        &run_cli(
            pipe,
            &[
                "disconnect",
                "--backend",
                "fake",
                "--session",
                "sess-c",
                "--json",
            ],
        ),
        0,
    );
    let status = assert_exit(&run_cli(pipe, &["daemon", "status", "--json"]), 0);
    assert_eq!(status["active_sessions"].as_array().unwrap().len(), 0);
    assert_eq!(status["active_leases"].as_array().unwrap().len(), 0);
}

#[test]
fn separate_daemon_endpoints_are_isolated() {
    let td1 = TestDaemon::start();
    let td2 = TestDaemon::start();
    assert_ne!(td1.pipe(), td2.pipe());

    assert_exit(
        &run_cli(
            td1.pipe(),
            &[
                "connect",
                "--backend",
                "fake",
                "--session",
                "sess-a",
                "--json",
            ],
        ),
        0,
    );
    // Same session/probe id on a different daemon endpoint is independent.
    let second = assert_exit(
        &run_cli(
            td2.pipe(),
            &[
                "connect",
                "--backend",
                "fake",
                "--session",
                "sess-a",
                "--json",
            ],
        ),
        0,
    );
    assert_eq!(second["stop_id"], 1);

    let status1 = assert_exit(&run_cli(td1.pipe(), &["daemon", "status", "--json"]), 0);
    let status2 = assert_exit(&run_cli(td2.pipe(), &["daemon", "status", "--json"]), 0);
    assert_ne!(status1["endpoint"], status2["endpoint"]);
    assert_eq!(status1["active_sessions"], serde_json::json!(["sess-a"]));
    assert_eq!(status2["active_sessions"], serde_json::json!(["sess-a"]));
}
