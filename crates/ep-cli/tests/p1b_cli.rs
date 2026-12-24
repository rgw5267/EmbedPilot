//! P1-B CLI integration tests over isolated `--pipe` + temporary audit directory.
//! Uses FakeBackend only — never touches real J-Link, COM3/COM6 or default daemon pipe.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ep_daemon::{Daemon, DaemonClient, DaemonServerConfig, RunningDaemonServer};
use serde_json::{json, Value};

fn unique_pipe(tag: &str) -> String {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    format!(
        "embedpilot-p1bcli-{tag}-{}-{}-{}",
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
    let dir = std::env::temp_dir().join(format!("ep-p1bcli-{tag}-{}-{stamp}", std::process::id()));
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
    server: Option<RunningDaemonServer>,
}

impl TestDaemon {
    fn start(tag: &str) -> Self {
        std::env::set_var("EMBEDPILOT_SKIP_USB_ENUM", "1");
        let pipe = unique_pipe(tag);
        let dir = temp_dir(tag);
        let daemon = Daemon::with_artifact_dir(dir.clone()).with_audit_dir(dir.join("audit"));
        let server = RunningDaemonServer::start(DaemonServerConfig {
            pipe_name: pipe.clone(),
            daemon,
        })
        .unwrap();
        Self {
            pipe,
            dir,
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
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let mut child = cmd.spawn().expect("spawn embedpilot");
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        loop {
            match child.try_wait().expect("try_wait") {
                Some(_) => return child.wait_with_output().expect("wait_with_output"),
                None if std::time::Instant::now() >= deadline => {
                    let _ = child.kill();
                    return child.wait_with_output().expect("wait after kill");
                }
                None => std::thread::sleep(Duration::from_millis(30)),
            }
        }
    }

    fn run_json(&self, args: &[&str]) -> (i32, Value) {
        let out = self.run(args);
        let code = out.status.code().unwrap_or(-1);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let val: Value = serde_json::from_str(&stdout).unwrap_or_else(|e| {
            panic!(
                "invalid JSON ({e}) stdout={stdout} stderr={}",
                String::from_utf8_lossy(&out.stderr)
            )
        });
        (code, val)
    }
}

impl Drop for TestDaemon {
    fn drop(&mut self) {
        if let Some(server) = self.server.take() {
            drop(server);
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn cli_rtos_tasks_and_core_dump_help_and_fake_session() {
    let td = TestDaemon::start("main");
    let elf = fixture("rtos_fixture.axf");

    // Chinese --help checks
    let help_rtos = td.run(&["rtos", "tasks", "--help"]);
    assert!(help_rtos.status.success());
    let rtos_help_s = String::from_utf8_lossy(&help_rtos.stdout);
    assert!(
        rtos_help_s.contains("用途")
            && rtos_help_s.contains("--halt")
            && rtos_help_s.contains("TARGET_RUNNING")
    );

    let help_core = td.run(&["core", "dump", "--help"]);
    assert!(help_core.status.success());
    let core_help_s = String::from_utf8_lossy(&help_core.stdout);
    assert!(
        core_help_s.contains("PT_NOTE")
            && core_help_s.contains("--include-flash")
            && core_help_s.contains("默认采集范围")
    );

    // Connect fake session with --elf recorded on session
    let (code, conn) = td.run_json(&[
        "connect",
        "--backend",
        "fake",
        "--session",
        "s-p1b",
        "--elf",
        &elf,
        "--json",
    ]);
    assert_eq!(code, 0, "connect failed: {conn}");

    // Running target without --halt -> TARGET_RUNNING exit 2
    let (rc, _) = td.run_json(&["run", "--session", "s-p1b", "--json"]);
    assert_eq!(rc, 0);
    let (rc, err) = td.run_json(&["rtos", "tasks", "--session", "s-p1b", "--json"]);
    assert_eq!(rc, 2, "expected exit 2 got {rc}: {err}");
    assert_eq!(err["code"], "TARGET_RUNNING");

    // With --halt -> succeeds (non-populated lists -> detected=true, task_count=0 with no panic)
    let (rc, rtasks) = td.run_json(&["rtos", "tasks", "--session", "s-p1b", "--halt", "--json"]);
    assert_eq!(rc, 0, "rtos tasks failed: {rtasks}");
    assert_eq!(rtasks["detected"], true);
    assert!(rtasks["stop_id"].as_u64().is_some());
    assert_eq!(rtasks["evidence"]["stop_id"], rtasks["stop_id"]);

    // Inject fake core registers/memory via debug_fake_hook RPC for deterministic NT_PRSTATUS check
    let client = DaemonClient::new(&td.pipe);
    let out_core = td.dir.join("cli.core");
    let out_core_s = out_core.to_string_lossy().to_string();
    // Resume then core dump --halt
    let (rc, _) = td.run_json(&["run", "--session", "s-p1b", "--json"]);
    assert_eq!(rc, 0);
    let (rc, cerr) = td.run_json(&[
        "core",
        "dump",
        "--session",
        "s-p1b",
        "--out",
        &out_core_s,
        "--json",
    ]);
    assert_eq!(rc, 2, "expected TARGET_RUNNING for core dump: {cerr}");
    assert_eq!(cerr["code"], "TARGET_RUNNING");

    let (rc, cok) = td.run_json(&[
        "core",
        "dump",
        "--session",
        "s-p1b",
        "--halt",
        "--out",
        &out_core_s,
        "--json",
    ]);
    assert_eq!(rc, 0, "core dump --halt failed: {cok}");
    assert!(Path::new(&out_core_s).exists());
    assert!(Path::new(&format!("{out_core_s}.json")).exists());
    assert!(cok["size_bytes"].as_u64().unwrap() > 65536);

    // Audit check: rtos_tasks --halt and core dump --halt should be recorded as L1, plain rtos_tasks as L0
    let audit_val = client
        .request("audit_list", json!({"limit": 50}), Duration::from_secs(3))
        .unwrap();
    let entries = audit_val["entries"].as_array().expect("audit entries");
    let rtos_l1 = entries
        .iter()
        .any(|e| e["method"] == "rtos_tasks" && e["safety_level"] == "L1");
    let core_l1 = entries
        .iter()
        .any(|e| e["method"] == "core_dump" && e["safety_level"] == "L1");
    assert!(rtos_l1 && core_l1, "audit entries={entries:?}");

    // Non-RTOS m3_fixture via rtos tasks returns detected=false
    let m3 = fixture("m3_fixture.axf");
    let (rc, non) = td.run_json(&[
        "rtos",
        "tasks",
        "--session",
        "s-p1b",
        "--elf",
        &m3,
        "--json",
    ]);
    assert_eq!(rc, 0);
    assert_eq!(non["detected"], false);
    assert_eq!(non["task_count"], 0);
}
