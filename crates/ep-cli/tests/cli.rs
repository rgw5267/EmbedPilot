use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Once;

use ep_daemon::{Daemon, DaemonServerConfig, RunningDaemonServer};
use serde_json::Value;

fn init_test_env() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        // No test may touch real USB devices when enumerating probes.
        std::env::set_var("EMBEDPILOT_SKIP_USB_ENUM", "1");
    });
}

fn unique_pipe(tag: &str) -> String {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    format!(
        "embedpilot-cli-{}-{}-{}-{}",
        tag,
        std::process::id(),
        ep_core::time::now_unix_ms(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    )
}

fn run_raw(args: &[&str], envs: &[(&str, &str)], remove_session_env: bool) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_embedpilot"));
    command.args(args);
    if remove_session_env {
        command.env_remove("EMBEDPILOT_SESSION");
    }
    command.env_remove("EMBEDPILOT_DAEMON_PIPE");
    command.env_remove("EMBEDPILOT_NO_AUTO_DAEMON");
    command.env_remove("EMBEDPILOT_JLINK_GDB_SERVER");
    command.env_remove("EMBEDPILOT_JLINK_EXE");
    command.env_remove("EMBEDPILOT_OPENOCD");
    for (key, value) in envs {
        command.env(key, value);
    }
    command.output().expect("failed to spawn embedpilot")
}

fn run(args: &[&str]) -> Output {
    run_raw(args, &[], true)
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn stdout_json(output: &Output) -> Value {
    let out = text(&output.stdout);
    let trimmed = out.trim();
    assert!(
        !trimmed.is_empty(),
        "stdout is empty; stderr={}",
        text(&output.stderr)
    );
    serde_json::from_str(trimmed)
        .unwrap_or_else(|err| panic!("stdout is not valid JSON: {err}\nstdout=<<<{out}>>>"))
}

fn assert_exit(output: &Output, expected: i32) {
    let actual = output.status.code();
    assert_eq!(
        actual,
        Some(expected),
        "unexpected exit code; stdout=<<<{}>>> stderr=<<<{}>>>",
        text(&output.stdout),
        text(&output.stderr)
    );
}

/// In-process IPC daemon for a test: CLI subprocesses connect to it through
/// `--pipe` so every command still runs as an independent OS process.
struct TestDaemon {
    pipe: String,
    server: Option<RunningDaemonServer>,
}

impl TestDaemon {
    fn start() -> Self {
        init_test_env();
        let pipe = unique_pipe("test");
        let daemon = Daemon::new();
        let server = RunningDaemonServer::start(DaemonServerConfig {
            pipe_name: pipe.clone(),
            daemon,
        })
        .expect("start test daemon");
        Self {
            pipe,
            server: Some(server),
        }
    }

    fn pipe(&self) -> &str {
        &self.pipe
    }

    fn run(&self, args: &[&str]) -> Output {
        self.run_env(args, &[])
    }

    fn run_env(&self, args: &[&str], envs: &[(&str, &str)]) -> Output {
        let mut full: Vec<&str> = Vec::with_capacity(args.len() + 2);
        full.push("--pipe");
        full.push(self.pipe.as_str());
        full.extend_from_slice(args);
        let mut all_envs: Vec<(&str, &str)> = vec![("EMBEDPILOT_SKIP_USB_ENUM", "1")];
        all_envs.extend_from_slice(envs);
        run_raw(&full, &all_envs, true)
    }
}

impl Drop for TestDaemon {
    fn drop(&mut self) {
        // Dropping RunningDaemonServer signals shutdown and joins the accept loop.
        self.server.take();
    }
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "embedpilot-cli-{tag}-{}-{}",
        std::process::id(),
        ep_core::time::now_unix_ms()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

#[test]
fn doctor_fake_json_succeeds_with_structured_contract() {
    let td = TestDaemon::start();
    let output = td.run(&["doctor", "--backend", "fake", "--json"]);
    assert_exit(&output, 0);
    assert!(
        output.stderr.is_empty(),
        "json success must not write to stderr: {}",
        text(&output.stderr)
    );
    let value = stdout_json(&output);

    assert_eq!(value["backend"]["kind"], "fake");
    assert_eq!(value["backend"]["name"], "fake");
    assert_eq!(value["backend"]["implementation"], "FakeBackend");
    assert_eq!(value["backend"]["serial"], "FAKE-GD32F303VE-0001");
    assert_eq!(value["target"]["part"], "GD32F303VE");
    assert_eq!(value["target"]["flash_base"], 0x0800_0000_u64);
    assert_eq!(value["target"]["flash_size"], 512 * 1024);
    assert_eq!(value["target"]["ram_base"], 0x2000_0000_u64);
    assert_eq!(value["target"]["ram_size"], 64 * 1024);

    // Trace capability + general capability bitmap.
    assert_eq!(value["capabilities"]["trace"]["swo_itm"], false);
    assert_eq!(value["capabilities"]["trace"]["rtt_hostside"], true);
    assert_eq!(value["capabilities"]["trace"]["etm_stream"], false);
    assert_eq!(value["capabilities"]["trace"]["etb_mtb"], false);
    assert_eq!(value["capabilities"]["trace"]["max_swo_hz"], 0);
    assert_eq!(value["capabilities"]["swd"], true);
    assert_eq!(value["capabilities"]["halt_resume"], true);
    assert_eq!(value["capabilities"]["flash_program"], true);
    assert_eq!(value["capabilities"]["hardware_breakpoints"], 6);
    assert_eq!(value["capabilities"]["swd_frequency_hz"], 4_000_000);
    assert_eq!(value["capabilities"]["vtref_mv"], 3300);

    // Evidence metadata.
    let evidence = &value["evidence"];
    assert_eq!(evidence["session_id"], value["session_id"]);
    assert_eq!(evidence["stop_id"], value["stop_id"]);
    assert_eq!(evidence["probe_serial"], "FAKE-GD32F303VE-0001");
    assert_eq!(evidence["target_part"], "GD32F303VE");
    assert_eq!(evidence["source"], "fake (FakeBackend)");
    assert_eq!(evidence["confidence"], "medium");
    assert!(evidence["evidence_id"]
        .as_str()
        .is_some_and(|id| id.starts_with("ev-")));
    assert!(evidence["timestamp"]
        .as_str()
        .is_some_and(|ts| ts.ends_with('Z')));
    assert!(evidence["warnings"]
        .as_array()
        .is_some_and(|items| !items.is_empty()));
    assert!(evidence["data"].is_object());

    let checks = value["checks"].as_array().expect("checks array");
    assert!(checks.len() >= 5);
    for name in [
        "backend_registered",
        "capabilities",
        "target_identity",
        "connect",
        "probe_lease",
    ] {
        assert!(
            checks.iter().any(|check| check["name"] == name),
            "doctor missing check `{name}`"
        );
    }

    // M1 environment diagnostics.
    let env = &value["environment"];
    assert_eq!(env["fake_available"], true);
    assert_eq!(env["probe_rs"]["compiled"], true);
    assert_eq!(env["probe_rs"]["probe_rs_version"], "0.32.0");
    assert_eq!(env["probe_rs"]["count"], 0);
    assert!(env["probe_rs"]["warning"]
        .as_str()
        .is_some_and(|warning| warning.contains("EMBEDPILOT_SKIP_USB_ENUM")));
    assert_eq!(env["driver_guidance"]["winusb_auto_switch"], false);
    assert!(env["driver_guidance"]["jlink_official_driver_policy"]
        .as_str()
        .is_some_and(|policy| !policy.is_empty()));
    assert!(env["jlink_gdb_server"].get("install_hint").is_some());
    assert!(env["jlink_exe"].get("install_hint").is_some());
    assert!(env["openocd"].get("install_hint").is_some());
    assert!(env["safety_policy_defaults"]["l2"]
        .as_str()
        .is_some_and(|l2| l2.contains("--confirm")));
    assert!(env["safety_policy_defaults"]["l3"]
        .as_str()
        .is_some_and(|l3| l3.contains("--confirm-flash")));
    assert!(env["safety_policy_defaults"]["l4"]
        .as_str()
        .is_some_and(|l4| l4.contains("禁用")));
}

#[test]
fn doctor_probe_open_default_off_and_fake_reports_warning() {
    let td = TestDaemon::start();
    let help = td.run(&["doctor", "--help"]);
    assert_exit(&help, 0);
    assert!(text(&help.stdout).contains("--probe-open"));

    let default_out = td.run(&["doctor", "--backend", "fake", "--json"]);
    assert_exit(&default_out, 0);
    let default_value = stdout_json(&default_out);
    assert!(!default_value["checks"]
        .as_array()
        .unwrap()
        .iter()
        .any(|check| check["name"] == "probe_open"));

    let probe_out = td.run(&["doctor", "--backend", "fake", "--probe-open", "--json"]);
    assert_exit(&probe_out, 0);
    let probe_value = stdout_json(&probe_out);
    let probe_check = probe_value["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|check| check["name"] == "probe_open")
        .expect("probe_open check");
    assert_eq!(probe_check["status"], "warn");
    assert!(probe_check["detail"]
        .as_str()
        .unwrap()
        .contains("jlink-gdb-server"));
}

#[test]
fn doctor_environment_only_backends_and_tool_errors() {
    let td = TestDaemon::start();
    for backend in ["auto", "probe-rs"] {
        let output = td.run(&["doctor", "--backend", backend, "--json"]);
        assert_exit(&output, 0);
        let value = stdout_json(&output);
        assert_eq!(value["backend"]["kind"], backend);
        assert_eq!(value["stop_id"], 0);
        assert_eq!(value["environment"]["probe_rs"]["compiled"], true);
        assert_eq!(value["environment"]["probe_rs"]["count"], 0);
        let checks = value["checks"].as_array().expect("checks array");
        for name in [
            "fake_backend",
            "probe_rs_backend",
            "jlink_gdb_server_binary",
            "jlink_exe_binary",
            "openocd_binary",
            "driver_policy",
            "safety_policy",
        ] {
            assert!(
                checks.iter().any(|check| check["name"] == name),
                "{backend} doctor missing check `{name}`"
            );
        }
    }

    for (backend, env_key) in [
        ("jlink-gdb-server", "EMBEDPILOT_JLINK_GDB_SERVER"),
        ("openocd", "EMBEDPILOT_OPENOCD"),
    ] {
        let output = td.run(&["doctor", "--backend", backend, "--json"]);
        if output.status.code() == Some(0) {
            let value = stdout_json(&output);
            assert_eq!(value["backend"]["kind"], backend);
        } else {
            assert_exit(&output, 2);
            let value = stdout_json(&output);
            assert_eq!(value["code"], "TOOL_NOT_FOUND", "backend={backend}");
            assert_eq!(value["category"], "probe");
            assert_eq!(value["retryable"], false);
            assert!(
                value["next_action"]
                    .as_str()
                    .is_some_and(|action| action.contains(env_key)),
                "value={value}"
            );
        }
    }
}

#[test]
fn help_is_self_explanatory_for_every_command() {
    let top = run(&["--help"]);
    assert_exit(&top, 0);
    let top_text = text(&top.stdout);
    for needle in [
        "退出码",
        "embedpilot doctor --backend fake --json",
        "--json",
        "--session",
        "EMBEDPILOT_SESSION",
        "--timeout",
        "--dry-run",
        "--events",
        "ndjson",
        "--backend",
        "--probe",
        "--target",
        "--attach-only",
        "--confirm",
        "--confirm-flash",
        "--pipe",
        "--no-auto-daemon",
        "jlink-gdb-server",
        "probe-rs",
        "daemon",
        "daemon start",
        "daemon status",
        "daemon stop",
        "daemon run",
        "doctor",
        "connect",
        "disconnect",
        "flash",
        "erase",
        "run",
        "halt",
        "step",
        "reset",
        "state",
        "diagnose",
        "read-mem",
        "write-mem",
        "svd",
        "periph",
        "rtt",
        "serial",
        "sample",
        "break",
        "skill",
    ] {
        assert!(top_text.contains(needle), "top --help missing `{needle}`");
    }

    let commands: &[&[&str]] = &[
        &["doctor"],
        &["connect"],
        &["disconnect"],
        &["flash"],
        &["erase"],
        &["run"],
        &["halt"],
        &["step"],
        &["reset"],
        &["state"],
        &["diagnose"],
        &["read-mem"],
        &["write-mem"],
        &["svd"],
        &["svd", "list"],
        &["svd", "get"],
        &["periph"],
        &["rtt"],
        &["rtt", "read"],
        &["rtt", "stream"],
        &["serial"],
        &["serial", "list"],
        &["serial", "capture"],
        &["sample"],
        &["break"],
        &["break", "set"],
        &["break", "clear"],
        &["break", "list"],
        &["skill"],
        &["skill", "install"],
        &["daemon"],
        &["daemon", "start"],
        &["daemon", "status"],
        &["daemon", "stop"],
        &["daemon", "run"],
    ];
    for command in commands {
        let mut args: Vec<&str> = command.to_vec();
        args.push("--help");
        let output = run(&args);
        assert_exit(&output, 0);
        let help = text(&output.stdout);
        assert!(
            help.contains("用途："),
            "help for {command:?} missing 用途 section:\n{help}"
        );
        assert!(
            help.contains("示例："),
            "help for {command:?} missing 示例 section:\n{help}"
        );
        assert!(
            help.contains("安全级别"),
            "help for {command:?} missing 安全级别 section:\n{help}"
        );
        assert!(
            help.contains("退出码"),
            "help for {command:?} missing 退出码 section:\n{help}"
        );
    }

    // M1 flags/details are documented in their relevant command help.
    let connect_help = text(&run(&["connect", "--help"]).stdout);
    for needle in ["--probe", "--target", "--attach-only", "--confirm"] {
        assert!(
            connect_help.contains(needle),
            "connect help missing `{needle}`"
        );
    }
    let write_help = text(&run(&["write-mem", "--help"]).stdout);
    assert!(write_help.contains("--confirm"));
    assert!(write_help.contains("--confirm-flash"));
    let flash_help = text(&run(&["flash", "--help"]).stdout);
    assert!(flash_help.contains("--confirm-flash"));
    assert!(flash_help.contains("JLink.exe"));
}

#[test]
fn usage_errors_return_exit_1_with_json_error_object() {
    let cases: &[&[&str]] = &[
        &["read-mem", "--json"],
        &["nope", "--json"],
        &["doctor", "--backend", "fake", "--events", "jsonl", "--json"],
        &["doctor", "--backend", "bogus", "--json"],
        &[
            "write-mem",
            "--address",
            "0x20000000",
            "--data",
            "abc",
            "--json",
        ],
        &[
            "write-mem",
            "--address",
            "0x20000000",
            "--data",
            "zz",
            "--json",
        ],
        &["erase", "--backend", "fake", "--json"],
        &[
            "erase",
            "--backend",
            "fake",
            "--all",
            "--address",
            "0x08000000",
            "--json",
        ],
        &["--session", "", "doctor", "--backend", "fake", "--json"],
        &["step", "--count", "0", "--json"],
    ];
    for args in cases {
        let output = run(args);
        assert_exit(&output, 1);
        let value = stdout_json(&output);
        assert_eq!(value["code"], "INVALID_ARGUMENT", "args={args:?}");
        assert_eq!(value["category"], "usage", "args={args:?}");
        assert_eq!(value["retryable"], false, "args={args:?}");
        assert_eq!(value["requires_confirmation"], false, "args={args:?}");
        assert!(
            value["message"].as_str().is_some_and(|m| !m.is_empty()),
            "args={args:?}"
        );
        assert!(
            value["next_action"].as_str().is_some_and(|m| !m.is_empty()),
            "args={args:?}"
        );
    }
}

#[test]
fn unimplemented_later_milestone_commands_return_exit_2() {
    let cases: &[&[&str]] = &[
        &["rtt", "read", "--backend", "fake", "--json"],
        &["rtt", "stream", "--backend", "fake", "--json"],
        &["serial", "list", "--backend", "fake", "--json"],
        &["serial", "capture", "--port", "COM3", "--json"],
        &[
            "sample",
            "--backend",
            "fake",
            "--symbols",
            "g_tick",
            "--json",
        ],
        &["svd", "list", "--json"],
        &["svd", "get", "--peripheral", "GPIOA", "--json"],
        &[
            "periph",
            "--backend",
            "fake",
            "--peripheral",
            "GPIOA",
            "--json",
        ],
        &["skill", "install", "--json"],
    ];
    for args in cases {
        let output = run(args);
        assert_exit(&output, 2);
        let value = stdout_json(&output);
        assert_eq!(value["code"], "BACKEND_UNIMPLEMENTED", "args={args:?}");
        assert_eq!(value["category"], "probe", "args={args:?}");
        assert_eq!(value["retryable"], false, "args={args:?}");
        assert_eq!(value["requires_confirmation"], false, "args={args:?}");
        assert!(
            value["next_action"]
                .as_str()
                .is_some_and(|action| action.contains("fake") && action.contains("M")),
            "args={args:?} value={value}"
        );
    }
}

#[test]
fn simulated_timeout_returns_exit_3() {
    let td = TestDaemon::start();
    for args in [
        vec!["halt", "--backend", "fake", "--timeout", "0", "--json"],
        vec!["doctor", "--backend", "fake", "--timeout", "0", "--json"],
        vec!["state", "--backend", "fake", "--timeout", "0", "--json"],
        vec![
            "connect",
            "--backend",
            "fake",
            "--session",
            "timeout-sess",
            "--timeout",
            "0",
            "--json",
        ],
    ] {
        let output = td.run(&args);
        assert_exit(&output, 3);
        let value = stdout_json(&output);
        assert_eq!(value["code"], "TIMEOUT");
        assert_eq!(value["category"], "timeout");
        assert_eq!(value["retryable"], true);
        assert_eq!(value["requires_confirmation"], false);
    }
    let status = stdout_json(&td.run(&["daemon", "status", "--json"]));
    assert_eq!(status["active_sessions"].as_array().unwrap().len(), 0);
}

#[test]
fn safety_denials_and_confirmation_requirements_return_exit_4() {
    let td = TestDaemon::start();
    let write = td.run(&[
        "write-mem",
        "--backend",
        "fake",
        "--address",
        "0x20000000",
        "--data",
        "deadbeef",
        "--json",
    ]);
    assert_exit(&write, 4);
    let value = stdout_json(&write);
    assert_eq!(value["code"], "CONFIRMATION_REQUIRED");
    assert_eq!(value["category"], "safety");
    assert_eq!(value["requires_confirmation"], true);
    assert_eq!(value["retryable"], false);
    assert!(value["next_action"]
        .as_str()
        .is_some_and(|action| action.contains("--confirm")));

    let flash_write = td.run(&[
        "write-mem",
        "--backend",
        "fake",
        "--address",
        "0x08000000",
        "--data",
        "deadbeef",
        "--json",
    ]);
    assert_exit(&flash_write, 4);
    let value = stdout_json(&flash_write);
    assert_eq!(value["code"], "SAFETY_DENIED");
    assert_eq!(value["category"], "safety");

    for args in [
        vec!["flash", "--backend", "fake", "--file", "app.bin", "--json"],
        vec!["erase", "--backend", "fake", "--all", "--json"],
        vec![
            "erase",
            "--backend",
            "fake",
            "--address",
            "0x08000000",
            "--length",
            "0x1000",
            "--json",
        ],
    ] {
        let output = td.run(&args);
        assert_exit(&output, 4);
        let value = stdout_json(&output);
        assert_eq!(value["code"], "SAFETY_DENIED", "args={args:?}");
        assert_eq!(value["category"], "safety");
        assert_eq!(value["requires_confirmation"], false);
    }
    let status = stdout_json(&td.run(&["daemon", "status", "--json"]));
    assert_eq!(status["active_sessions"].as_array().unwrap().len(), 0);
}

#[test]
fn m1_confirm_flags_allow_l2_and_l3_paths_on_fake() {
    let td = TestDaemon::start();
    let dir = temp_dir("flash");
    let firmware_path = dir.join("app.bin");
    std::fs::write(&firmware_path, [0xDE, 0xAD, 0xBE, 0xEF]).unwrap();
    let firmware = firmware_path.display().to_string();

    let connect = td.run(&[
        "connect",
        "--backend",
        "fake",
        "--session",
        "s-confirm",
        "--json",
    ]);
    assert_exit(&connect, 0);
    let connect_value = stdout_json(&connect);
    assert_eq!(connect_value["stop_id"], 1);
    assert_eq!(connect_value["lease"]["session_id"], "s-confirm");
    assert_eq!(connect_value["attach_only"], false);

    // L2 RAM write needs --confirm and is readback-verified.
    let ram_write = td.run(&[
        "write-mem",
        "--backend",
        "fake",
        "--session",
        "s-confirm",
        "--address",
        "0x20000010",
        "--data",
        "deadbeef",
        "--confirm",
        "--json",
    ]);
    assert_exit(&ram_write, 0);
    let value = stdout_json(&ram_write);
    assert_eq!(value["bytes_written"], 4);
    assert_eq!(value["verified"], true);
    let readback = td.run(&[
        "read-mem",
        "--backend",
        "fake",
        "--session",
        "s-confirm",
        "--address",
        "0x20000010",
        "--length",
        "4",
        "--json",
    ]);
    assert_exit(&readback, 0);
    assert_eq!(stdout_json(&readback)["data_hex"], "deadbeef");

    // L3 flash still refuses plain --confirm.
    let flash_confirm_only = td.run(&[
        "flash",
        "--backend",
        "fake",
        "--session",
        "s-confirm",
        "--file",
        &firmware,
        "--confirm",
        "--json",
    ]);
    assert_exit(&flash_confirm_only, 4);
    assert_eq!(stdout_json(&flash_confirm_only)["code"], "SAFETY_DENIED");

    // --confirm-flash allows flash / erase / chip erase on FakeBackend.
    let flash = td.run(&[
        "flash",
        "--backend",
        "fake",
        "--session",
        "s-confirm",
        "--file",
        &firmware,
        "--confirm-flash",
        "--json",
    ]);
    assert_exit(&flash, 0);
    let value = stdout_json(&flash);
    assert_eq!(value["bytes_written"], 4);
    assert_eq!(value["verified"], true);
    assert_eq!(value["address"], 0x0800_0000_u64);
    assert_eq!(value["stop_id"], 2);

    let read_flash = td.run(&[
        "read-mem",
        "--backend",
        "fake",
        "--session",
        "s-confirm",
        "--address",
        "0x08000000",
        "--length",
        "4",
        "--json",
    ]);
    assert_exit(&read_flash, 0);
    assert_eq!(stdout_json(&read_flash)["data_hex"], "deadbeef");

    let erase_range = td.run(&[
        "erase",
        "--backend",
        "fake",
        "--session",
        "s-confirm",
        "--address",
        "0x08000000",
        "--length",
        "4",
        "--confirm-flash",
        "--json",
    ]);
    assert_exit(&erase_range, 0);
    let value = stdout_json(&erase_range);
    assert_eq!(value["chip_erase"], false);
    assert_eq!(value["verified"], true);
    assert_eq!(value["stop_id"], 3);

    let read_erased = td.run(&[
        "read-mem",
        "--backend",
        "fake",
        "--session",
        "s-confirm",
        "--address",
        "0x08000000",
        "--length",
        "4",
        "--json",
    ]);
    assert_exit(&read_erased, 0);
    assert_eq!(stdout_json(&read_erased)["data_hex"], "ffffffff");

    let chip = td.run(&[
        "erase",
        "--backend",
        "fake",
        "--session",
        "s-confirm",
        "--all",
        "--confirm-flash",
        "--json",
    ]);
    assert_exit(&chip, 0);
    let value = stdout_json(&chip);
    assert_eq!(value["chip_erase"], true);
    assert_eq!(value["stop_id"], 4);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn dry_run_returns_plan_and_safety_classification() {
    let td = TestDaemon::start();
    let ram = td.run(&[
        "write-mem",
        "--backend",
        "fake",
        "--address",
        "0x20000000",
        "--data",
        "deadbeef",
        "--dry-run",
        "--json",
    ]);
    assert_exit(&ram, 0);
    let value = stdout_json(&ram);
    assert_eq!(value["dry_run"], true);
    assert_eq!(value["command"], "write-mem");
    assert_eq!(value["action"]["kind"], "write_memory");
    assert_eq!(value["action"]["address"], 0x2000_0000_u64);
    assert_eq!(value["action"]["length"], 4);
    assert_eq!(value["safety"]["level"], "L2");
    assert_eq!(value["safety"]["decision"], "requires_confirmation");
    assert_eq!(value["safety"]["requires_confirmation"], true);
    assert_eq!(value["target"]["part"], "GD32F303VE");

    let flash = td.run(&[
        "write-mem",
        "--backend",
        "fake",
        "--address",
        "0x08000000",
        "--data",
        "deadbeef",
        "--dry-run",
        "--json",
    ]);
    assert_exit(&flash, 0);
    let value = stdout_json(&flash);
    assert_eq!(value["safety"]["level"], "L3");
    assert_eq!(value["safety"]["decision"], "deny");

    let flash_cmd = td.run(&[
        "flash",
        "--backend",
        "fake",
        "--file",
        "app.bin",
        "--dry-run",
        "--json",
    ]);
    assert_exit(&flash_cmd, 0);
    let value = stdout_json(&flash_cmd);
    assert_eq!(value["action"]["kind"], "flash_program");
    assert_eq!(value["safety"]["level"], "L3");
    assert_eq!(value["safety"]["decision"], "deny");

    let erase = td.run(&["erase", "--backend", "fake", "--all", "--dry-run", "--json"]);
    assert_exit(&erase, 0);
    let value = stdout_json(&erase);
    assert_eq!(value["action"]["kind"], "chip_erase");
    assert_eq!(value["safety"]["level"], "L3");

    let halt = td.run(&["halt", "--backend", "fake", "--dry-run", "--json"]);
    assert_exit(&halt, 0);
    let value = stdout_json(&halt);
    assert_eq!(value["action"]["kind"], "halt");
    assert_eq!(value["safety"]["level"], "L1");
    assert_eq!(value["safety"]["decision"], "allow");

    // dry-run never materializes sessions or leases in the daemon.
    let status = stdout_json(&td.run(&["daemon", "status", "--json"]));
    assert_eq!(status["active_sessions"].as_array().unwrap().len(), 0);
    assert_eq!(status["active_leases"].as_array().unwrap().len(), 0);
}

#[test]
fn fake_backend_commands_succeed_end_to_end_across_processes() {
    let td = TestDaemon::start();

    // Each run() below is a fresh CLI OS process talking to the same daemon.
    let connect = td.run(&["connect", "--backend", "fake", "--session", "s1", "--json"]);
    assert_exit(&connect, 0);
    let value = stdout_json(&connect);
    assert_eq!(value["session_id"], "s1");
    assert_eq!(value["stop_id"], 1);
    assert_eq!(value["target"]["part"], "GD32F303VE");
    assert_eq!(value["lease"]["session_id"], "s1");
    assert_eq!(value["evidence"]["session_id"], "s1");

    // halt (already halted -> idempotent stop_id 1)
    let halt = td.run(&["halt", "--backend", "fake", "--session", "s1", "--json"]);
    assert_exit(&halt, 0);
    let value = stdout_json(&halt);
    assert_eq!(value["action"], "halt");
    assert_eq!(value["state"], "halted");
    assert_eq!(value["stop_id"], 1);
    assert_eq!(value["pc"], 0x0800_0400_u32);

    // step x2 -> stop_id 3, PC +4
    let step = td.run(&[
        "step",
        "--backend",
        "fake",
        "--session",
        "s1",
        "--count",
        "2",
        "--json",
    ]);
    assert_exit(&step, 0);
    let value = stdout_json(&step);
    assert_eq!(value["action"], "step");
    assert_eq!(value["stop_id"], 3);
    assert_eq!(value["pc"], 0x0800_0404_u32);
    assert_eq!(value["stop_reason"], "step");

    // reset -> stop_id 4, PC back to reset vector
    let reset = td.run(&["reset", "--backend", "fake", "--session", "s1", "--json"]);
    assert_exit(&reset, 0);
    let value = stdout_json(&reset);
    assert_eq!(value["action"], "reset");
    assert_eq!(value["stop_id"], 4);
    assert_eq!(value["pc"], 0x0800_0400_u32);
    assert_eq!(value["stop_reason"], "reset");

    // state persisted across processes
    let state = td.run(&["state", "--backend", "fake", "--session", "s1", "--json"]);
    assert_exit(&state, 0);
    let value = stdout_json(&state);
    assert_eq!(value["state"], "halted");
    assert_eq!(value["stop_id"], 4);
    assert_eq!(value["registers"]["pc"], 0x0800_0400_u32);
    assert_eq!(value["registers"]["msp"], 0x2001_0000_u32);
    assert_eq!(value["fault_registers"]["cfsr"], 0);
    assert_eq!(value["breakpoints"].as_array().unwrap().len(), 0);

    // run -> running, registers null; state stays running
    let resume = td.run(&["run", "--backend", "fake", "--session", "s1", "--json"]);
    assert_exit(&resume, 0);
    let value = stdout_json(&resume);
    assert_eq!(value["action"], "run");
    assert_eq!(value["state"], "running");
    assert_eq!(value["stop_id"], 4);
    assert_eq!(value["pc"], Value::Null);
    let running_state = td.run(&["state", "--backend", "fake", "--session", "s1", "--json"]);
    assert_exit(&running_state, 0);
    let value = stdout_json(&running_state);
    assert_eq!(value["state"], "running");
    assert!(value["registers"].is_null());
    assert!(value["fault_registers"].is_null());

    // halt -> stop_id 5, then diagnose
    let halt2 = td.run(&["halt", "--backend", "fake", "--session", "s1", "--json"]);
    assert_exit(&halt2, 0);
    let value = stdout_json(&halt2);
    assert_eq!(value["stop_id"], 5);
    assert_eq!(value["pc"], 0x0800_0400_u32);
    assert_eq!(value["stop_reason"], "halt_requested");

    let diagnose = td.run(&["diagnose", "--backend", "fake", "--session", "s1", "--json"]);
    assert_exit(&diagnose, 0);
    let value = stdout_json(&diagnose);
    assert_eq!(value["fault_detected"], false);
    assert_eq!(value["pc"], 0x0800_0400_u32);
    assert_eq!(value["fault_registers"]["cfsr"], 0);
    assert_eq!(value["stop_id"], 5);
    assert!(value["note"].as_str().unwrap().contains("M2"));

    // read-mem vector table
    let read = td.run(&[
        "read-mem",
        "--backend",
        "fake",
        "--session",
        "s1",
        "--address",
        "0x08000000",
        "--length",
        "16",
        "--json",
    ]);
    assert_exit(&read, 0);
    let value = stdout_json(&read);
    assert_eq!(value["data_hex"], "00000120010400088104000801050008");
    assert!(value["artifact"].is_null());
    assert_eq!(
        value["evidence"]["data"]["data_hex"],
        "00000120010400088104000801050008"
    );

    // read-mem out of range -> target error exit 2
    let bad_read = td.run(&[
        "read-mem",
        "--backend",
        "fake",
        "--session",
        "s1",
        "--address",
        "0x20010000",
        "--length",
        "4",
        "--json",
    ]);
    assert_exit(&bad_read, 2);
    let value = stdout_json(&bad_read);
    assert_eq!(value["code"], "MEMORY_OUT_OF_RANGE");
    assert_eq!(value["category"], "target");

    // confirmed RAM write persists in the daemon across processes
    let write = td.run(&[
        "write-mem",
        "--backend",
        "fake",
        "--session",
        "s1",
        "--address",
        "0x20000020",
        "--data",
        "cafebabe",
        "--confirm",
        "--json",
    ]);
    assert_exit(&write, 0);
    let read_written = td.run(&[
        "read-mem",
        "--backend",
        "fake",
        "--session",
        "s1",
        "--address",
        "0x20000020",
        "--length",
        "4",
        "--json",
    ]);
    assert_exit(&read_written, 0);
    assert_eq!(stdout_json(&read_written)["data_hex"], "cafebabe");

    // break set / list persistent / clear
    let set = td.run(&[
        "break",
        "set",
        "--backend",
        "fake",
        "--session",
        "s1",
        "--address",
        "0x08000411",
        "--json",
    ]);
    assert_exit(&set, 0);
    let value = stdout_json(&set);
    assert_eq!(value["breakpoint"]["address"], 0x0800_0410_u32);
    assert_eq!(value["breakpoints"][0], 0x0800_0410_u32);

    let list = td.run(&[
        "break",
        "list",
        "--backend",
        "fake",
        "--session",
        "s1",
        "--json",
    ]);
    assert_exit(&list, 0);
    let value = stdout_json(&list);
    assert_eq!(value["breakpoints"].as_array().unwrap().len(), 1);
    assert_eq!(value["breakpoints"][0], 0x0800_0410_u32);

    let clear = td.run(&[
        "break",
        "clear",
        "--backend",
        "fake",
        "--session",
        "s1",
        "--address",
        "0x08000410",
        "--json",
    ]);
    assert_exit(&clear, 0);
    assert!(stdout_json(&clear)["breakpoints"]
        .as_array()
        .unwrap()
        .is_empty());

    let clear_again = td.run(&[
        "break",
        "clear",
        "--backend",
        "fake",
        "--session",
        "s1",
        "--address",
        "0x08000410",
        "--json",
    ]);
    assert_exit(&clear_again, 2);
    assert_eq!(stdout_json(&clear_again)["code"], "BREAKPOINT_NOT_FOUND");

    let disconnect = td.run(&[
        "disconnect",
        "--backend",
        "fake",
        "--session",
        "s1",
        "--json",
    ]);
    assert_exit(&disconnect, 0);
    let value = stdout_json(&disconnect);
    assert_eq!(value["disconnected"], true);
    assert_eq!(value["session_id"], "s1");

    let status = stdout_json(&td.run(&["daemon", "status", "--json"]));
    assert_eq!(status["active_sessions"].as_array().unwrap().len(), 0);
    assert_eq!(status["active_leases"].as_array().unwrap().len(), 0);
}

#[test]
fn env_session_and_env_pipe_are_honored() {
    let td = TestDaemon::start();
    let output = td.run_env(
        &["connect", "--backend", "fake", "--json"],
        &[("EMBEDPILOT_SESSION", "sess-env")],
    );
    assert_exit(&output, 0);
    let value = stdout_json(&output);
    assert_eq!(value["session_id"], "sess-env");
    assert_eq!(value["lease"]["session_id"], "sess-env");

    let state = td.run_env(
        &["state", "--backend", "fake", "--json"],
        &[("EMBEDPILOT_SESSION", "sess-env")],
    );
    assert_exit(&state, 0);
    assert_eq!(stdout_json(&state)["session_id"], "sess-env");

    // EMBEDPILOT_DAEMON_PIPE selects the daemon endpoint without --pipe.
    let td2 = TestDaemon::start();
    let via_env_pipe = run_raw(
        &[
            "connect",
            "--backend",
            "fake",
            "--session",
            "sess-pipe-env",
            "--json",
        ],
        &[
            ("EMBEDPILOT_SKIP_USB_ENUM", "1"),
            ("EMBEDPILOT_DAEMON_PIPE", td2.pipe()),
        ],
        true,
    );
    assert_exit(&via_env_pipe, 0);
    assert_eq!(stdout_json(&via_env_pipe)["session_id"], "sess-pipe-env");
}

#[test]
fn human_mode_uses_stdout_for_results_and_stderr_for_errors() {
    let td = TestDaemon::start();
    let ok = td.run(&["doctor", "--backend", "fake"]);
    assert_exit(&ok, 0);
    let out = text(&ok.stdout);
    assert!(out.contains("EmbedPilot doctor"));
    assert!(out.contains("GD32F303VE"));
    assert!(out.contains("0.32.0"));
    assert!(ok.stderr.is_empty());

    // Human error: stdout must stay empty, diagnostic goes to stderr.
    let err = td.run(&["state", "--backend", "probe-rs"]);
    assert_exit(&err, 2);
    assert!(err.stdout.is_empty());
    let err_text = text(&err.stderr);
    assert!(err_text.contains("NOT_CONNECTED"));
    assert!(err_text.contains("next_action"));

    // JSON error: stdout is valid JSON (no human logs mixed in).
    let json_err = td.run(&["state", "--backend", "probe-rs", "--json"]);
    assert_exit(&json_err, 2);
    let value = stdout_json(&json_err);
    assert_eq!(value["code"], "NOT_CONNECTED");
    assert_eq!(value["category"], "probe");

    // Unimplemented placeholder human/JSON error formatting.
    let human_unimpl = run(&["rtt", "read", "--backend", "fake"]);
    assert_exit(&human_unimpl, 2);
    assert!(human_unimpl.stdout.is_empty());
    let stderr = text(&human_unimpl.stderr);
    assert!(stderr.contains("BACKEND_UNIMPLEMENTED"));
    assert!(stderr.contains("next_action"));
}

#[test]
fn events_ndjson_flag_is_reserved_and_validated() {
    let td = TestDaemon::start();
    let ok = td.run(&[
        "doctor",
        "--backend",
        "fake",
        "--events",
        "ndjson",
        "--json",
    ]);
    assert_exit(&ok, 0);
    let _ = stdout_json(&ok);

    let bad = td.run(&["doctor", "--backend", "fake", "--events", "jsonl", "--json"]);
    assert_exit(&bad, 1);
    assert_eq!(stdout_json(&bad)["code"], "INVALID_ARGUMENT");
}

#[test]
fn real_backend_no_hardware_errors_are_structured() {
    let td = TestDaemon::start();

    let probe_rs = td.run(&["connect", "--backend", "probe-rs", "--json"]);
    assert_exit(&probe_rs, 2);
    let value = stdout_json(&probe_rs);
    assert_eq!(value["code"], "PROBE_NOT_FOUND");
    assert_eq!(value["category"], "probe");
    assert_eq!(value["retryable"], true);
    let next = value["next_action"].as_str().unwrap();
    assert!(next.contains("jlink-gdb-server"));
    assert!(next.contains("doctor"));

    let mismatch = td.run(&[
        "connect",
        "--backend",
        "probe-rs",
        "--probe",
        "jlink:JP-1",
        "--json",
    ]);
    assert_exit(&mismatch, 2);
    let value = stdout_json(&mismatch);
    assert_eq!(value["code"], "DRIVER_MISMATCH");
    assert_eq!(value["category"], "probe");
    assert_eq!(value["retryable"], false);
    let next = value["next_action"].as_str().unwrap();
    assert!(next.contains("jlink-gdb-server"));
    assert!(next.contains("绝不自动切换"));

    let auto = td.run(&["connect", "--backend", "auto", "--json"]);
    assert_exit(&auto, 2);
    let value = stdout_json(&auto);
    assert_eq!(value["code"], "PROBE_NOT_FOUND");
    assert_eq!(value["category"], "probe");
    assert_eq!(value["retryable"], true);

    let no_session = td.run(&["state", "--backend", "probe-rs", "--json"]);
    assert_exit(&no_session, 2);
    assert_eq!(stdout_json(&no_session)["code"], "NOT_CONNECTED");

    for (backend, env_key) in [
        ("jlink-gdb-server", "EMBEDPILOT_JLINK_GDB_SERVER"),
        ("openocd", "EMBEDPILOT_OPENOCD"),
    ] {
        // doctor only checks tool discovery; it never launches a real GDB
        // server, so it is safe even when SEGGER/OpenOCD is installed.
        let doctor = td.run(&["doctor", "--backend", backend, "--json"]);
        if doctor.status.code() == Some(0) {
            let value = stdout_json(&doctor);
            assert_eq!(value["backend"]["kind"], backend);
            // Do not launch a real JLinkGDBServer/openocd in unit tests: a dev
            // host may have tools and probes attached. The missing-tool error
            // path is covered by the ep-probe/ep-daemon unit tests.
            continue;
        }
        assert_exit(&doctor, 2);
        let value = stdout_json(&doctor);
        assert_eq!(value["code"], "TOOL_NOT_FOUND", "backend={backend}");
        assert!(value["next_action"]
            .as_str()
            .is_some_and(|action| action.contains(env_key)));

        let connect = td.run(&["connect", "--backend", backend, "--json"]);
        assert_exit(&connect, 2);
        let value = stdout_json(&connect);
        assert_eq!(value["code"], "TOOL_NOT_FOUND", "backend={backend}");
        assert!(value["next_action"]
            .as_str()
            .is_some_and(|action| action.contains(env_key)));
    }

    // Failed connects never leak sessions or leases.
    let status = stdout_json(&td.run(&["daemon", "status", "--json"]));
    assert_eq!(status["active_sessions"].as_array().unwrap().len(), 0);
    assert_eq!(status["active_leases"].as_array().unwrap().len(), 0);
}

#[test]
fn daemon_status_stop_are_idempotent_and_no_auto_daemon_is_reported() {
    let pipe = unique_pipe("idle");
    let status = run_raw(
        &["--pipe", &pipe, "daemon", "status", "--json"],
        &[("EMBEDPILOT_SKIP_USB_ENUM", "1")],
        true,
    );
    assert_exit(&status, 0);
    let value = stdout_json(&status);
    assert_eq!(value["running"], false);
    assert!(value["pid"].is_null());
    assert!(value["endpoint"].as_str().unwrap().contains(&pipe));

    let stop = run_raw(
        &["--pipe", &pipe, "daemon", "stop", "--json"],
        &[("EMBEDPILOT_SKIP_USB_ENUM", "1")],
        true,
    );
    assert_exit(&stop, 0);
    let value = stdout_json(&stop);
    assert_eq!(value["stopped"], false);
    assert_eq!(value["was_running"], false);

    // --no-auto-daemon prevents spawning a daemon.
    let no_auto = run_raw(
        &[
            "--pipe",
            &pipe,
            "--no-auto-daemon",
            "doctor",
            "--backend",
            "fake",
            "--json",
        ],
        &[("EMBEDPILOT_SKIP_USB_ENUM", "1")],
        true,
    );
    assert_exit(&no_auto, 2);
    let value = stdout_json(&no_auto);
    assert_eq!(value["code"], "DAEMON_UNAVAILABLE");
    assert_eq!(value["category"], "probe");
    assert_eq!(value["retryable"], true);
    assert!(value["next_action"]
        .as_str()
        .is_some_and(|action| action.contains("daemon start")));

    // Env var also disables auto-start.
    let env_no_auto = run_raw(
        &["--pipe", &pipe, "doctor", "--backend", "fake", "--json"],
        &[
            ("EMBEDPILOT_SKIP_USB_ENUM", "1"),
            ("EMBEDPILOT_NO_AUTO_DAEMON", "1"),
        ],
        true,
    );
    assert_exit(&env_no_auto, 2);
    assert_eq!(stdout_json(&env_no_auto)["code"], "DAEMON_UNAVAILABLE");

    // Still no daemon was spawned at that endpoint.
    let still_idle = run_raw(
        &["--pipe", &pipe, "daemon", "status", "--json"],
        &[("EMBEDPILOT_SKIP_USB_ENUM", "1")],
        true,
    );
    assert_exit(&still_idle, 0);
    assert_eq!(stdout_json(&still_idle)["running"], false);

    // Against a live daemon, start is idempotent, status lists sessions/leases,
    // and stop shuts it down.
    let td = TestDaemon::start();
    let start = td.run(&["daemon", "start", "--json"]);
    assert_exit(&start, 0);
    let value = stdout_json(&start);
    assert_eq!(value["started"], false);
    assert_eq!(value["already_running"], true);
    assert_eq!(value["pid"], td.server.as_ref().unwrap().pid());

    assert_exit(
        &td.run(&[
            "connect",
            "--backend",
            "fake",
            "--session",
            "sess-status",
            "--json",
        ]),
        0,
    );
    let status = stdout_json(&td.run(&["daemon", "status", "--json"]));
    assert_eq!(status["running"], true);
    assert_eq!(status["protocol_version"], 1);
    assert!(status["pid"].as_u64().is_some());
    assert_eq!(status["active_sessions"][0], "sess-status");
    assert_eq!(status["active_leases"].as_array().unwrap().len(), 1);
    assert_eq!(status["active_leases"][0]["session_id"], "sess-status");

    let stop = td.run(&["daemon", "stop", "--json"]);
    assert_exit(&stop, 0);
    let value = stdout_json(&stop);
    assert_eq!(value["stopped"], true);
    assert_eq!(value["was_running"], true);
    let after = td.run(&["daemon", "status", "--json"]);
    assert_exit(&after, 0);
    assert_eq!(stdout_json(&after)["running"], false);
}

struct DetachedGuard {
    pipe: String,
}

impl Drop for DetachedGuard {
    fn drop(&mut self) {
        let _ = run_raw(
            &["--pipe", &self.pipe, "daemon", "stop", "--json"],
            &[("EMBEDPILOT_SKIP_USB_ENUM", "1")],
            true,
        );
    }
}

#[test]
fn cli_auto_starts_detached_daemon_and_daemon_stop_cleans_up() {
    init_test_env();
    let pipe = unique_pipe("auto");
    let _guard = DetachedGuard { pipe: pipe.clone() };
    let envs = [("EMBEDPILOT_SKIP_USB_ENUM", "1")];

    // Normal CLI invocation without a running daemon auto-starts one and
    // waits for it to become ready.
    let doctor = run_raw(
        &["--pipe", &pipe, "doctor", "--backend", "fake", "--json"],
        &envs,
        true,
    );
    assert_exit(&doctor, 0);
    let value = stdout_json(&doctor);
    assert_eq!(value["backend"]["kind"], "fake");

    let status = run_raw(
        &["--pipe", &pipe, "daemon", "status", "--json"],
        &envs,
        true,
    );
    assert_exit(&status, 0);
    let status_value = stdout_json(&status);
    assert_eq!(status_value["running"], true);
    let pid = status_value["pid"].as_u64().expect("detached daemon pid");
    assert!(pid > 0);
    assert!(status_value["endpoint"].as_str().unwrap().contains(&pipe));

    let connect = run_raw(
        &[
            "--pipe",
            &pipe,
            "connect",
            "--backend",
            "fake",
            "--session",
            "auto-sess",
            "--json",
        ],
        &envs,
        true,
    );
    assert_exit(&connect, 0);
    assert_eq!(stdout_json(&connect)["session_id"], "auto-sess");

    let status = run_raw(
        &["--pipe", &pipe, "daemon", "status", "--json"],
        &envs,
        true,
    );
    assert_exit(&status, 0);
    let status_value = stdout_json(&status);
    assert_eq!(status_value["active_sessions"][0], "auto-sess");
    assert_eq!(status_value["active_leases"].as_array().unwrap().len(), 1);

    let stop = run_raw(&["--pipe", &pipe, "daemon", "stop", "--json"], &envs, true);
    assert_exit(&stop, 0);
    let stop_value = stdout_json(&stop);
    assert_eq!(stop_value["stopped"], true);
    assert_eq!(stop_value["was_running"], true);

    let after = run_raw(
        &["--pipe", &pipe, "daemon", "status", "--json"],
        &envs,
        true,
    );
    assert_exit(&after, 0);
    assert_eq!(stdout_json(&after)["running"], false);
}
