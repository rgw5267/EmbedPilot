//! Offline CLI integration test for `rtos tasks --rtos` using isolated pipe + FakeBackend.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use ep_daemon::{Daemon, DaemonServerConfig, RunningDaemonServer};
use serde_json::Value;

fn unique_pipe(tag: &str) -> String {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    format!(
        "embedpilot-rtosb1cli-{tag}-{}-{}-{}",
        std::process::id(),
        ep_core::time::now_unix_ms(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    )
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

fn run_cli(pipe: &str, args: &[&str]) -> (i32, Value) {
    let mut full: Vec<&str> = vec!["--pipe", pipe];
    full.extend_from_slice(args);
    full.push("--json");
    let out = Command::new(env!("CARGO_BIN_EXE_embedpilot"))
        .args(&full)
        .env_remove("EMBEDPILOT_SESSION")
        .env_remove("EMBEDPILOT_DAEMON_PIPE")
        .output()
        .expect("run embedpilot");
    let rc = out.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let val: Value = serde_json::from_str(stdout.trim()).unwrap_or_else(|e| {
        panic!(
            "invalid JSON ({e}) rc={rc} stdout={stdout} stderr={}",
            String::from_utf8_lossy(&out.stderr)
        )
    });
    (rc, val)
}

#[test]
fn cli_rtos_flag_help_and_non_rtos_isolated_pipe() {
    std::env::set_var("EMBEDPILOT_SKIP_USB_ENUM", "1");
    let pipe = unique_pipe("main");
    let dir: PathBuf = std::env::temp_dir().join(format!("ep-rtosb1-cli-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let daemon = Daemon::with_artifact_dir(dir.clone()).with_audit_dir(dir.join("audit"));
    let server = RunningDaemonServer::start(DaemonServerConfig {
        pipe_name: pipe.clone(),
        daemon,
    })
    .unwrap();

    let help_out = Command::new(env!("CARGO_BIN_EXE_embedpilot"))
        .args(["rtos", "tasks", "--help"])
        .output()
        .unwrap();
    assert!(help_out.status.success());
    let help_txt = String::from_utf8_lossy(&help_out.stdout);
    assert!(
        help_txt.contains("--rtos"),
        "help missing --rtos: {help_txt}"
    );
    assert!(
        help_txt.contains("threadx") && help_txt.contains("stack_free_bytes"),
        "help missing threadx/stack_free_bytes details: {help_txt}"
    );
    assert!(
        help_txt.contains("rtthread") && help_txt.contains("zephyr"),
        "help missing rtthread/zephyr details: {help_txt}"
    );

    // Invalid --rtos value rejected by clap (exit 2 usage error from clap before RPC or mapped cleanly)
    let bad = Command::new(env!("CARGO_BIN_EXE_embedpilot"))
        .args([
            "--pipe", &pipe, "rtos", "tasks", "--rtos", "vxworks", "--json",
        ])
        .output()
        .unwrap();
    assert!(!bad.status.success());

    // Non-RTOS fixture with explicit --rtos values over isolated pipe
    let m3 = fixture("m3_fixture.axf");
    let (rc, _conn) = run_cli(
        &pipe,
        &[
            "connect",
            "--backend",
            "fake",
            "--elf",
            &m3,
            "--session",
            "s-cli-rtos",
        ],
    );
    assert_eq!(rc, 0);

    let (rc, res) = run_cli(
        &pipe,
        &["rtos", "tasks", "--session", "s-cli-rtos", "--rtos", "rtx5"],
    );
    assert_eq!(rc, 0);
    assert_eq!(res["detected"], false);
    assert_eq!(res["task_count"], 0);
    assert!(res.get("rtos_kind").is_none() || res["rtos_kind"].is_null());

    let (rc, res_rt) = run_cli(
        &pipe,
        &[
            "rtos",
            "tasks",
            "--session",
            "s-cli-rtos",
            "--rtos",
            "rtthread",
        ],
    );
    assert_eq!(rc, 0);
    assert_eq!(res_rt["detected"], false);
    assert_eq!(res_rt["task_count"], 0);

    let (rc, res_zp) = run_cli(
        &pipe,
        &[
            "rtos",
            "tasks",
            "--session",
            "s-cli-rtos",
            "--rtos",
            "zephyr",
        ],
    );
    assert_eq!(rc, 0);
    assert_eq!(res_zp["detected"], false);
    assert_eq!(res_zp["task_count"], 0);

    let (rc, res_auto) = run_cli(
        &pipe,
        &["rtos", "tasks", "--session", "s-cli-rtos", "--rtos", "auto"],
    );
    assert_eq!(rc, 0);
    assert_eq!(res_auto["detected"], false);

    let _ = run_cli(&pipe, &["disconnect", "--session", "s-cli-rtos"]);
    drop(server);
    let _ = std::fs::remove_dir_all(&dir);
}
