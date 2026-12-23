use std::process::{Command, Output};

use serde_json::Value;

fn run_raw(args: &[&str], envs: &[(&str, &str)], remove_session_env: bool) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_embedpilot"));
    command.args(args);
    if remove_session_env {
        command.env_remove("EMBEDPILOT_SESSION");
    }
    for (key, value) in envs {
        command.env(key, value);
    }
    command.output().expect("failed to spawn embedpilot")
}

fn run(args: &[&str]) -> Output {
    run_raw(args, &[], true)
}

fn run_with_env(args: &[&str], envs: &[(&str, &str)]) -> Output {
    run_raw(args, envs, true)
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

#[test]
fn doctor_fake_json_succeeds_with_structured_contract() {
    let output = run(&["doctor", "--backend", "fake", "--json"]);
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

    assert!(value["checks"]
        .as_array()
        .is_some_and(|items| items.len() >= 5));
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
    ];
    for command in commands {
        let mut args: Vec<&str> = command.to_vec();
        args.push("--help");
        let output = run(&args);
        assert_exit(&output, 0);
        let help = text(&output.stdout);
        assert!(
            help.contains("用途："),
            "help for {:?} missing 用途 section:\n{help}",
            command
        );
        assert!(
            help.contains("示例："),
            "help for {:?} missing 示例 section:\n{help}",
            command
        );
        assert!(
            help.contains("安全级别"),
            "help for {:?} missing 安全级别 section:\n{help}",
            command
        );
        assert!(
            help.contains("退出码"),
            "help for {:?} missing 退出码 section:\n{help}",
            command
        );
    }
}

#[test]
fn usage_errors_return_exit_1_with_json_error_object() {
    let cases: &[&[&str]] = &[
        &["read-mem", "--json"],
        &["nope", "--json"],
        &["doctor", "--backend", "fake", "--events", "jsonl", "--json"],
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
fn unimplemented_backend_returns_exit_2_and_backend_unimplemented() {
    let cases: &[&[&str]] = &[
        &["doctor", "--json"],
        &["doctor", "--backend", "probe-rs", "--json"],
        &["state", "--backend", "openocd", "--json"],
        &["connect", "--backend", "probe-rs", "--json"],
        &["rtt", "read", "--backend", "fake", "--json"],
        &["serial", "list", "--backend", "fake", "--json"],
        &[
            "sample",
            "--backend",
            "fake",
            "--symbols",
            "g_tick",
            "--json",
        ],
        &["svd", "list", "--json"],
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
                .is_some_and(|action| action.contains("fake") || action.contains("M")),
            "args={args:?} value={value}"
        );
    }
}

#[test]
fn simulated_timeout_returns_exit_3() {
    for args in [
        vec!["halt", "--backend", "fake", "--timeout", "0", "--json"],
        vec!["doctor", "--backend", "fake", "--timeout", "0", "--json"],
        vec!["state", "--backend", "fake", "--timeout", "0", "--json"],
    ] {
        let output = run(&args);
        assert_exit(&output, 3);
        let value = stdout_json(&output);
        assert_eq!(value["code"], "TIMEOUT");
        assert_eq!(value["category"], "timeout");
        assert_eq!(value["retryable"], true);
        assert_eq!(value["requires_confirmation"], false);
    }
}

#[test]
fn safety_denials_and_confirmation_requirements_return_exit_4() {
    let write = run(&[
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

    let flash_write = run(&[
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
        let output = run(&args);
        assert_exit(&output, 4);
        let value = stdout_json(&output);
        assert_eq!(value["code"], "SAFETY_DENIED", "args={args:?}");
        assert_eq!(value["category"], "safety");
        assert_eq!(value["requires_confirmation"], false);
    }
}

#[test]
fn dry_run_returns_plan_and_safety_classification() {
    let ram = run(&[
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

    let flash = run(&[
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

    let flash_cmd = run(&[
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

    let erase = run(&["erase", "--backend", "fake", "--all", "--dry-run", "--json"]);
    assert_exit(&erase, 0);
    let value = stdout_json(&erase);
    assert_eq!(value["action"]["kind"], "chip_erase");
    assert_eq!(value["safety"]["level"], "L3");

    let halt = run(&["halt", "--backend", "fake", "--dry-run", "--json"]);
    assert_exit(&halt, 0);
    let value = stdout_json(&halt);
    assert_eq!(value["action"]["kind"], "halt");
    assert_eq!(value["safety"]["level"], "L1");
    assert_eq!(value["safety"]["decision"], "allow");
}

#[test]
fn fake_backend_commands_succeed_end_to_end() {
    // connect
    let connect = run(&["connect", "--backend", "fake", "--session", "s1", "--json"]);
    assert_exit(&connect, 0);
    let value = stdout_json(&connect);
    assert_eq!(value["session_id"], "s1");
    assert_eq!(value["stop_id"], 1);
    assert_eq!(value["target"]["part"], "GD32F303VE");
    assert_eq!(value["lease"]["session_id"], "s1");
    assert_eq!(value["evidence"]["session_id"], "s1");

    // halt (already halted -> idempotent stop_id 1)
    let halt = run(&["halt", "--backend", "fake", "--session", "s1", "--json"]);
    assert_exit(&halt, 0);
    let value = stdout_json(&halt);
    assert_eq!(value["action"], "halt");
    assert_eq!(value["state"], "halted");
    assert_eq!(value["stop_id"], 1);
    assert_eq!(value["pc"], 0x0800_0400_u32);

    // step x2 -> stop_id 3, PC +4
    let step = run(&[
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

    // reset (fresh single-shot fake: connect stop_id 1 -> reset stop_id 2)
    let reset = run(&["reset", "--backend", "fake", "--session", "s1", "--json"]);
    assert_exit(&reset, 0);
    let value = stdout_json(&reset);
    assert_eq!(value["action"], "reset");
    assert_eq!(value["stop_id"], 2);
    assert_eq!(value["pc"], 0x0800_0400_u32);
    assert_eq!(value["stop_reason"], "reset");

    // state
    let state = run(&["state", "--backend", "fake", "--session", "s1", "--json"]);
    assert_exit(&state, 0);
    let value = stdout_json(&state);
    assert_eq!(value["state"], "halted");
    assert_eq!(value["stop_id"], 1);
    assert_eq!(value["registers"]["pc"], 0x0800_0400_u32);
    assert_eq!(value["registers"]["msp"], 0x2001_0000_u32);
    assert_eq!(value["fault_registers"]["cfsr"], 0);
    assert_eq!(value["breakpoints"].as_array().unwrap().len(), 0);

    // run
    let resume = run(&["run", "--backend", "fake", "--session", "s1", "--json"]);
    assert_exit(&resume, 0);
    let value = stdout_json(&resume);
    assert_eq!(value["action"], "run");
    assert_eq!(value["state"], "running");
    assert_eq!(value["pc"], Value::Null);

    // diagnose (fresh single-shot fake is halted at reset vector, no fault)
    let diagnose = run(&["diagnose", "--backend", "fake", "--session", "s1", "--json"]);
    assert_exit(&diagnose, 0);
    let value = stdout_json(&diagnose);
    assert_eq!(value["fault_detected"], false);
    assert_eq!(value["pc"], 0x0800_0400_u32);
    assert_eq!(value["fault_registers"]["cfsr"], 0);
    assert!(value["note"].as_str().unwrap().contains("M2"));

    // read-mem: vector table (initial SP, reset, NMI, HardFault vectors)
    let read = run(&[
        "read-mem",
        "--backend",
        "fake",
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
    let bad_read = run(&[
        "read-mem",
        "--backend",
        "fake",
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

    // break set
    let set = run(&[
        "break",
        "set",
        "--backend",
        "fake",
        "--address",
        "0x08000411",
        "--json",
    ]);
    assert_exit(&set, 0);
    let value = stdout_json(&set);
    assert_eq!(value["breakpoint"]["address"], 0x0800_0410_u32);
    assert_eq!(value["breakpoints"][0], 0x0800_0410_u32);

    // break list (fresh single-shot fake -> empty)
    let list = run(&["break", "list", "--backend", "fake", "--json"]);
    assert_exit(&list, 0);
    let value = stdout_json(&list);
    assert_eq!(value["breakpoints"].as_array().unwrap().len(), 0);

    // break clear on absent breakpoint -> exit 2
    let clear = run(&[
        "break",
        "clear",
        "--backend",
        "fake",
        "--address",
        "0x08000410",
        "--json",
    ]);
    assert_exit(&clear, 2);
    assert_eq!(stdout_json(&clear)["code"], "BREAKPOINT_NOT_FOUND");

    // disconnect
    let disconnect = run(&[
        "disconnect",
        "--backend",
        "fake",
        "--session",
        "s1",
        "--json",
    ]);
    assert_exit(&disconnect, 0);
    assert_eq!(stdout_json(&disconnect)["disconnected"], true);
}

#[test]
fn env_session_variable_is_honored() {
    let output = run_with_env(
        &["connect", "--backend", "fake", "--json"],
        &[("EMBEDPILOT_SESSION", "sess-env")],
    );
    assert_exit(&output, 0);
    let value = stdout_json(&output);
    assert_eq!(value["session_id"], "sess-env");
    assert_eq!(value["lease"]["session_id"], "sess-env");
}

#[test]
fn human_mode_uses_stdout_for_results_and_stderr_for_errors() {
    let ok = run(&["doctor", "--backend", "fake"]);
    assert_exit(&ok, 0);
    let out = text(&ok.stdout);
    assert!(out.contains("EmbedPilot doctor"));
    assert!(out.contains("GD32F303VE"));
    assert!(ok.stderr.is_empty());

    // Human error: stdout must stay empty, diagnostic goes to stderr.
    let err = run(&["doctor"]);
    assert_exit(&err, 2);
    assert!(err.stdout.is_empty());
    let err_text = text(&err.stderr);
    assert!(err_text.contains("BACKEND_UNIMPLEMENTED"));
    assert!(err_text.contains("next_action"));

    // JSON error: stdout is valid JSON (no human logs mixed in).
    let json_err = run(&["doctor", "--json"]);
    assert_exit(&json_err, 2);
    let value = stdout_json(&json_err);
    assert_eq!(value["code"], "BACKEND_UNIMPLEMENTED");
}

#[test]
fn events_ndjson_flag_is_reserved_and_validated() {
    let ok = run(&[
        "doctor",
        "--backend",
        "fake",
        "--events",
        "ndjson",
        "--json",
    ]);
    assert_exit(&ok, 0);
    let _ = stdout_json(&ok);

    let bad = run(&["doctor", "--backend", "fake", "--events", "jsonl", "--json"]);
    assert_exit(&bad, 1);
    assert_eq!(stdout_json(&bad)["code"], "INVALID_ARGUMENT");
}
