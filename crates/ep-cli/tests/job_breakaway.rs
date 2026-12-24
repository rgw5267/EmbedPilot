//! Windows Job Object regression tests: background daemons spawned by the CLI
//! (both auto-start and `daemon start`) must survive `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`
//! closing on the caller's job, while only FakeBackend and isolated `--pipe` endpoints are used.

#![cfg(windows)]

use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use win32job::{ExtendedLimitInfo, Job};
use win_custody::{null_device, Launch, WaitOutcome};

static SEQ: AtomicU64 = AtomicU64::new(1);

fn unique_pipe(tag: &str) -> String {
    format!(
        "ep-job-breakaway-{tag}-{}-{}-{}",
        std::process::id(),
        ep_core::time::now_unix_ms(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    )
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "ep-job-breakaway-{tag}-{}-{}-{}",
        std::process::id(),
        ep_core::time::now_unix_ms(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).expect("create temp audit dir");
    dir
}

fn run_cli(pipe: &str, audit_dir: &Path, args: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_embedpilot"));
    cmd.args(["--pipe", pipe, "--no-web"])
        .arg("--audit-dir")
        .arg(audit_dir)
        .args(args)
        .env_remove("EMBEDPILOT_SESSION")
        .env_remove("EMBEDPILOT_DAEMON_PIPE")
        .env_remove("EMBEDPILOT_NO_AUTO_DAEMON")
        .env("EMBEDPILOT_AUDIT_DIR", audit_dir)
        .env("EMBEDPILOT_SKIP_USB_ENUM", "1");
    cmd.output().expect("spawn embedpilot")
}

struct DaemonCleanup {
    pipe: String,
    audit_dir: PathBuf,
}

impl Drop for DaemonCleanup {
    fn drop(&mut self) {
        let _ = run_cli(&self.pipe, &self.audit_dir, &["daemon", "stop", "--json"]);
        let _ = std::fs::remove_dir_all(&self.audit_dir);
    }
}

/// Runs `embedpilot` inside a fresh `KILL_ON_JOB_CLOSE` job, waits for that CLI
/// process to exit, then drops (closes the last handle to) the job object.
fn run_in_kill_on_close_job(pipe: &str, audit_dir: &Path, args: &[&str]) {
    run_in_configured_job(pipe, audit_dir, args, true);
}

fn run_in_configured_job(pipe: &str, audit_dir: &Path, args: &[&str], allow_breakaway: bool) {
    let mut info = ExtendedLimitInfo::new();
    info.limit_kill_on_job_close();
    if allow_breakaway {
        info.limit_breakaway_ok();
    }
    let job = Job::create_with_limit_info(&info).expect("create job object");

    let stdout_path = audit_dir.join("job-child.stdout");
    let stderr_path = audit_dir.join("job-child.stderr");
    let out_file = std::fs::File::create(&stdout_path).expect("create stdout file");
    let err_file = std::fs::File::create(&stderr_path).expect("create stderr file");
    let null = null_device().expect("open NUL device");

    let mut launch = Launch::new(env!("CARGO_BIN_EXE_embedpilot"));
    launch
        .args(["--pipe", pipe, "--no-web"])
        .arg("--audit-dir")
        .arg(audit_dir)
        .args(args)
        .env_remove("EMBEDPILOT_SESSION")
        .env_remove("EMBEDPILOT_DAEMON_PIPE")
        .env_remove("EMBEDPILOT_NO_AUTO_DAEMON")
        .env("EMBEDPILOT_AUDIT_DIR", audit_dir)
        .env("EMBEDPILOT_SKIP_USB_ENUM", "1");
    launch.stdin(&null);
    launch.stdout(&out_file);
    launch.stderr(&err_file);
    launch.creation_flags(0x0800_0000); // CREATE_NO_WINDOW

    // Create suspended, put into the job, then resume so the CLI never executes
    // outside the job before assignment completes.
    let suspended = launch.spawn_suspended().expect("spawn suspended CLI");
    job.assign_process(suspended.process().as_raw_handle() as isize)
        .expect("assign CLI process to job");
    let child = suspended.resume().expect("resume CLI process");

    let outcome = child.wait(Some(Duration::from_secs(30))).expect("wait CLI");
    assert_eq!(
        outcome,
        WaitOutcome::Signaled,
        "job child timed out; stdout={} stderr={}",
        std::fs::read_to_string(&stdout_path).unwrap_or_default(),
        std::fs::read_to_string(&stderr_path).unwrap_or_default()
    );
    assert_eq!(
        child.exit_code().expect("exit code"),
        Some(0),
        "job child failed; stdout={} stderr={}",
        std::fs::read_to_string(&stdout_path).unwrap_or_default(),
        std::fs::read_to_string(&stderr_path).unwrap_or_default()
    );
    drop(child);

    // Explicitly close the job handle -> triggers JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE.
    drop(job);
}

#[test]
fn auto_spawned_daemon_survives_kill_on_job_close() {
    let pipe = unique_pipe("auto");
    let audit_dir = temp_dir("auto");
    let _cleanup = DaemonCleanup {
        pipe: pipe.clone(),
        audit_dir: audit_dir.clone(),
    };

    run_in_kill_on_close_job(
        &pipe,
        &audit_dir,
        &[
            "connect",
            "--backend",
            "fake",
            "--session",
            "job-sess",
            "--json",
        ],
    );

    std::thread::sleep(Duration::from_millis(200));

    // Runs outside the job: `daemon status` does NOT auto-start a daemon, so
    // `running: true` and `active_sessions` containing `job-sess` prove the
    // original daemon survived the job close.
    let status = run_cli(&pipe, &audit_dir, &["daemon", "status", "--json"]);
    assert_eq!(status.status.code(), Some(0));
    let value: serde_json::Value =
        serde_json::from_slice(&status.stdout).expect("valid status JSON");
    assert_eq!(
        value["running"], true,
        "auto-spawned daemon was killed on job close: {value}"
    );
    assert!(
        value["active_sessions"]
            .as_array()
            .is_some_and(|list| list.iter().any(|v| v == "job-sess")),
        "session job-sess missing after job close (daemon replaced?): {value}"
    );

    let read = run_cli(
        &pipe,
        &audit_dir,
        &[
            "read-mem",
            "--session",
            "job-sess",
            "--backend",
            "fake",
            "--address",
            "0x20000000",
            "--length",
            "4",
            "--json",
        ],
    );
    assert_eq!(
        read.status.code(),
        Some(0),
        "read-mem after job close failed; stdout={} stderr={}",
        String::from_utf8_lossy(&read.stdout),
        String::from_utf8_lossy(&read.stderr)
    );
}

#[test]
fn daemon_start_daemon_survives_kill_on_job_close() {
    let pipe = unique_pipe("start");
    let audit_dir = temp_dir("start");
    let _cleanup = DaemonCleanup {
        pipe: pipe.clone(),
        audit_dir: audit_dir.clone(),
    };

    run_in_kill_on_close_job(&pipe, &audit_dir, &["daemon", "start", "--json"]);

    std::thread::sleep(Duration::from_millis(200));

    let status = run_cli(&pipe, &audit_dir, &["daemon", "status", "--json"]);
    assert_eq!(
        status.status.code(),
        Some(0),
        "daemon status failed; stderr={}",
        String::from_utf8_lossy(&status.stderr)
    );
    let value: serde_json::Value =
        serde_json::from_slice(&status.stdout).expect("valid status JSON");
    assert_eq!(
        value["running"], true,
        "daemon started via `daemon start` was killed on job close: {value}"
    );
}

#[test]
fn breakaway_forbidden_falls_back_to_detached_daemon_start() {
    let pipe = unique_pipe("fallback");
    let audit_dir = temp_dir("fallback");
    let _cleanup = DaemonCleanup {
        pipe: pipe.clone(),
        audit_dir: audit_dir.clone(),
    };

    // Without JOB_OBJECT_LIMIT_BREAKAWAY_OK on the job, CREATE_BREAKAWAY_FROM_JOB
    // fails with ERROR_ACCESS_DENIED; the CLI must retry with plain detached flags
    // and still exit 0 with a running daemon (until the job handle closes).
    run_in_configured_job(&pipe, &audit_dir, &["daemon", "start", "--json"], false);
}
