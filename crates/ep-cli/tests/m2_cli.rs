//! M2 CLI integration tests: offline svd/symbol/periph, isolated --pipe fake
//! diagnose/state/periph workflows, mixed-stop-state and structured exit codes.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Once;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ep_daemon::{Daemon, DaemonClient, DaemonServerConfig, RunningDaemonServer};
use ep_target::load_elf_file;
use serde_json::{json, Value};

fn init_test_env() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        std::env::set_var("EMBEDPILOT_SKIP_USB_ENUM", "1");
    });
}

fn unique_pipe(tag: &str) -> String {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    format!(
        "embedpilot-m2cli-{}-{}-{}-{}",
        tag,
        std::process::id(),
        ep_core::time::now_unix_ms(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    )
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("ep-target/tests/fixtures")
        .join(name)
}

fn temp_dir(tag: &str) -> PathBuf {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "embedpilot-m2cli-{tag}-{}-{stamp}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn run_raw(args: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_embedpilot"));
    command.args(args);
    command.env_remove("EMBEDPILOT_SESSION");
    command.env_remove("EMBEDPILOT_DAEMON_PIPE");
    command.env_remove("EMBEDPILOT_NO_AUTO_DAEMON");
    command.env_remove("EMBEDPILOT_SVD");
    command.env_remove("EMBEDPILOT_CMSIS_PACK_DIR");
    command.env_remove("EMBEDPILOT_JLINK_GDB_SERVER");
    command.env_remove("EMBEDPILOT_JLINK_EXE");
    command.env_remove("EMBEDPILOT_OPENOCD");
    command.env("EMBEDPILOT_SKIP_USB_ENUM", "1");
    for (key, value) in envs {
        command.env(key, value);
    }
    command.output().expect("spawn embedpilot")
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn assert_status(output: &Output, expected: i32) {
    assert_eq!(
        output.status.code(),
        Some(expected),
        "unexpected exit; stdout=<<<{}>>> stderr=<<<{}>>>",
        text(&output.stdout),
        text(&output.stderr)
    );
}

fn assert_exit(output: &Output, expected: i32) -> Value {
    assert_status(output, expected);
    json(output)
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
        .expect("start test daemon");
        Self {
            pipe,
            server: Some(server),
        }
    }

    fn run(&self, args: &[&str]) -> Output {
        self.run_env(args, &[])
    }

    fn run_env(&self, args: &[&str], envs: &[(&str, &str)]) -> Output {
        let mut full: Vec<&str> = vec!["--pipe", &self.pipe];
        full.extend_from_slice(args);
        run_raw(&full, envs)
    }

    fn hook(&self, params: Value) -> Value {
        let client = DaemonClient::new(&self.pipe);
        client
            .request("debug_fake_hook", params, Duration::from_secs(5))
            .expect("debug_fake_hook RPC")
    }
}

impl Drop for TestDaemon {
    fn drop(&mut self) {
        self.server.take();
    }
}

fn assert_error(value: &Value, code: &str, category: &str, retryable: bool) {
    assert_eq!(value["code"], code, "value={value}");
    assert_eq!(value["category"], category, "value={value}");
    assert_eq!(value["retryable"], retryable, "value={value}");
    assert_eq!(value["requires_confirmation"], false, "value={value}");
    assert!(value["message"].as_str().is_some_and(|m| !m.is_empty()));
    assert!(value["next_action"].as_str().is_some_and(|m| !m.is_empty()));
}

#[test]
fn offline_svd_list_get_and_pack_resolution() {
    let svd = fixture("GD32F30x_HD.svd");
    let svd_str = svd.display().to_string();

    let list = run_raw(
        &[
            "svd",
            "list",
            "--file",
            &svd_str,
            "--json",
            "--no-auto-daemon",
        ],
        &[],
    );
    let value = assert_exit(&list, 0);
    assert!(value["svd_file"]
        .as_str()
        .unwrap()
        .ends_with("GD32F30x_HD.svd"));
    assert_eq!(value["device_name"], "GD32F30x_HD");
    assert_eq!(value["filter"], Value::Null);
    assert_eq!(value["peripheral_count"], 54);
    let peripherals = value["peripherals"].as_array().unwrap();
    assert_eq!(peripherals.len(), 54);
    let gpiod = peripherals
        .iter()
        .find(|p| p["name"] == "GPIOD")
        .expect("GPIOD in list");
    assert_eq!(gpiod["base_address"], 0x4001_1400_u64);
    assert_eq!(gpiod["register_count"], 8);

    let filtered = run_raw(
        &[
            "svd",
            "list",
            "--file",
            &svd_str,
            "--filter",
            "GPIO",
            "--json",
            "--no-auto-daemon",
        ],
        &[],
    );
    let value = assert_exit(&filtered, 0);
    assert_eq!(value["filter"], "GPIO");
    assert_eq!(value["peripheral_count"], 7);

    let get = run_raw(
        &[
            "svd",
            "get",
            "--file",
            &svd_str,
            "--peripheral",
            "GPIOD",
            "--register",
            "CTL0",
            "--json",
            "--no-auto-daemon",
        ],
        &[],
    );
    let value = assert_exit(&get, 0);
    assert_eq!(value["peripheral"]["name"], "GPIOD");
    assert_eq!(value["peripheral"]["base_address"], 0x4001_1400_u64);
    assert_eq!(
        value["peripheral"]["registers"].as_array().unwrap().len(),
        8
    );
    let reg = &value["register"];
    assert_eq!(reg["name"], "CTL0");
    assert_eq!(reg["address_offset"], 0);
    assert_eq!(reg["size_bits"], 32);
    let fields = reg["fields"].as_array().unwrap();
    assert_eq!(fields.len(), 16);
    let field = |name: &str| fields.iter().find(|f| f["name"] == name).unwrap();
    assert_eq!(field("MD0")["bit_offset"], 0);
    assert_eq!(field("MD0")["bit_width"], 2);
    assert_eq!(field("CTL7")["bit_offset"], 30);
    assert_eq!(field("CTL7")["bit_width"], 2);

    // Without --register: full peripheral schema, optional register omitted.
    let get_all = run_raw(
        &[
            "svd",
            "get",
            "--file",
            &svd_str,
            "--peripheral",
            "GPIOD",
            "--json",
            "--no-auto-daemon",
        ],
        &[],
    );
    let value = assert_exit(&get_all, 0);
    assert!(value.get("register").is_none());
    assert_eq!(
        value["peripheral"]["registers"].as_array().unwrap().len(),
        8
    );

    // Human-readable output.
    let human = run_raw(
        &["svd", "list", "--file", &svd_str, "--filter", "GPIOD"],
        &[],
    );
    assert_status(&human, 0);
    let out = text(&human.stdout);
    assert!(out.contains("GPIOD"), "stdout={out}");
    assert!(out.contains("0x40011400"), "stdout={out}");

    // Missing SVD everywhere -> SVD_NOT_FOUND exit 2.
    let missing = run_raw(&["svd", "list", "--json", "--no-auto-daemon"], &[]);
    let value = assert_exit(&missing, 2);
    assert_error(&value, "SVD_NOT_FOUND", "target", false);

    // Corrupt SVD -> SVD_PARSE_ERROR exit 2.
    let corrupt_dir = temp_dir("corrupt-svd");
    let corrupt = corrupt_dir.join("corrupt.svd");
    fs::write(&corrupt, b"<device><name>broken").unwrap();
    let corrupt_out = run_raw(
        &[
            "svd",
            "list",
            "--file",
            &corrupt.display().to_string(),
            "--json",
            "--no-auto-daemon",
        ],
        &[],
    );
    let value = assert_exit(&corrupt_out, 2);
    assert_error(&value, "SVD_PARSE_ERROR", "target", false);

    // Unknown peripheral / register -> exit 2.
    let bad_periph = run_raw(
        &[
            "svd",
            "get",
            "--file",
            &svd_str,
            "--peripheral",
            "NOPE",
            "--json",
            "--no-auto-daemon",
        ],
        &[],
    );
    let value = assert_exit(&bad_periph, 2);
    assert_error(&value, "PERIPHERAL_NOT_FOUND", "target", false);
    let bad_reg = run_raw(
        &[
            "svd",
            "get",
            "--file",
            &svd_str,
            "--peripheral",
            "GPIOD",
            "--register",
            "NOPE",
            "--json",
            "--no-auto-daemon",
        ],
        &[],
    );
    let value = assert_exit(&bad_reg, 2);
    assert_error(&value, "REGISTER_NOT_FOUND", "target", false);

    // EMBEDPILOT_SVD env resolves without --svd.
    let env_svd = run_raw(
        &[
            "svd",
            "get",
            "--peripheral",
            "GPIOD",
            "--register",
            "OCTL",
            "--json",
            "--no-auto-daemon",
        ],
        &[("EMBEDPILOT_SVD", &svd_str)],
    );
    let value = assert_exit(&env_svd, 0);
    assert_eq!(value["register"]["name"], "OCTL");
    assert_eq!(value["register"]["address_offset"], 0x0C);

    // PDSC exact-part resolution through EMBEDPILOT_CMSIS_PACK_DIR.
    let pack_dir = temp_dir("pack");
    fs::create_dir_all(pack_dir.join("SVD")).unwrap();
    fs::copy(
        fixture("GigaDevice.GD32F30x_DFP.pdsc"),
        pack_dir.join("GigaDevice.GD32F30x_DFP.pdsc"),
    )
    .unwrap();
    fs::copy(&svd, pack_dir.join("SVD/GD32F30x_HD.svd")).unwrap();
    let pack_str = pack_dir.display().to_string();
    let via_pack = run_raw(
        &[
            "svd",
            "list",
            "--target",
            "GD32F303VE",
            "--filter",
            "GPIOD",
            "--json",
            "--no-auto-daemon",
        ],
        &[("EMBEDPILOT_CMSIS_PACK_DIR", &pack_str)],
    );
    let value = assert_exit(&via_pack, 0);
    assert_eq!(value["peripheral_count"], 1);
    assert!(value["svd_file"]
        .as_str()
        .unwrap()
        .ends_with("GD32F30x_HD.svd"));
    // Unknown density must not silently fall back to GD32F30x_HD.svd.
    let unknown_part = run_raw(
        &[
            "svd",
            "list",
            "--target",
            "GD32F303ZZ",
            "--json",
            "--no-auto-daemon",
        ],
        &[("EMBEDPILOT_CMSIS_PACK_DIR", &pack_str)],
    );
    let value = assert_exit(&unknown_part, 2);
    assert_error(&value, "SVD_NOT_FOUND", "target", false);

    let _ = fs::remove_dir_all(&corrupt_dir);
    let _ = fs::remove_dir_all(&pack_dir);
}

#[test]
fn offline_symbol_queries_and_errors() {
    let axf = fixture("m2_dwarf_fixture.axf");
    let axf_str = axf.display().to_string();

    let by_name = run_raw(
        &[
            "symbol",
            "--elf",
            &axf_str,
            "--name",
            "trigger_hardfault",
            "--json",
            "--no-auto-daemon",
        ],
        &[],
    );
    let value = assert_exit(&by_name, 0);
    assert!(value["elf_path"]
        .as_str()
        .unwrap()
        .ends_with("m2_dwarf_fixture.axf"));
    assert_eq!(value["query"], "name:trigger_hardfault");
    assert_eq!(value["name"], "trigger_hardfault");
    assert_eq!(value["function"], "trigger_hardfault");
    assert_eq!(value["line_info_available"], true);
    assert_eq!(value["symbol"]["name"], "trigger_hardfault");
    assert_eq!(value["symbol"]["kind"], "function");
    assert_eq!(value["address"], value["symbol"]["address"]);
    assert_eq!(value["symbol_offset"], 0);
    assert_eq!(value["location"]["line"], 39);
    assert!(value["location"]["file"]
        .as_str()
        .unwrap()
        .ends_with("main.c"));
    assert_eq!(value["inline_frames"], json!([]));
    assert_eq!(value["warnings"], json!([]));
    assert!(value.get("session_id").is_none());
    assert!(value.get("stop_id").is_none());
    assert!(value.get("elf_check").is_none());

    let sym_addr = value["symbol"]["address"].as_u64().unwrap() as u32;
    let query_addr = format!("0x{:08X}", sym_addr + 6);
    let by_addr = run_raw(
        &[
            "symbol",
            "--elf",
            &axf_str,
            "--address",
            &query_addr,
            "--json",
            "--no-auto-daemon",
        ],
        &[],
    );
    let value = assert_exit(&by_addr, 0);
    assert_eq!(value["query"], format!("address:{query_addr}"));
    assert!(value.get("name").is_none());
    assert_eq!(value["address"], sym_addr + 6);
    assert_eq!(value["function"], "trigger_hardfault");
    assert_eq!(value["symbol_offset"], 6);
    let line = value["location"]["line"].as_u64().unwrap();
    assert!((40..=54).contains(&line), "line={line}");

    // Real AC5 AXF without DWARF line info falls back to symtab + warning.
    let ac5 = fixture("gd32f303ve_led120_ac5_nodwarf.axf");
    let ac5_out = run_raw(
        &[
            "symbol",
            "--elf",
            &ac5.display().to_string(),
            "--name",
            "main",
            "--json",
            "--no-auto-daemon",
        ],
        &[],
    );
    let value = assert_exit(&ac5_out, 0);
    assert_eq!(value["function"], "main");
    assert_eq!(value["line_info_available"], false);
    assert!(value.get("location").is_none());
    let warnings = value["warnings"].as_array().unwrap();
    assert!(
        warnings.iter().any(|w| w
            .as_str()
            .is_some_and(|s| s.contains("DWARF_LINE_INFO_MISSING"))),
        "warnings={warnings:?}"
    );

    // Human output.
    let human = run_raw(
        &[
            "symbol",
            "--elf",
            &axf_str,
            "--name",
            "main",
            "--no-auto-daemon",
        ],
        &[],
    );
    assert_status(&human, 0);
    let out = text(&human.stdout);
    assert!(out.contains("main"), "stdout={out}");
    assert!(out.contains("main.c"), "stdout={out}");

    // Usage errors: neither / both --name and --address -> exit 1 INVALID_ARGUMENT.
    let neither = run_raw(
        &["symbol", "--elf", &axf_str, "--json", "--no-auto-daemon"],
        &[],
    );
    let value = assert_exit(&neither, 1);
    assert_error(&value, "INVALID_ARGUMENT", "usage", false);
    let both = run_raw(
        &[
            "symbol",
            "--elf",
            &axf_str,
            "--name",
            "main",
            "--address",
            "0x08000000",
            "--json",
            "--no-auto-daemon",
        ],
        &[],
    );
    let value = assert_exit(&both, 1);
    assert_error(&value, "INVALID_ARGUMENT", "usage", false);
    let no_elf = run_raw(
        &["symbol", "--name", "main", "--json", "--no-auto-daemon"],
        &[],
    );
    let value = assert_exit(&no_elf, 1);
    assert_error(&value, "INVALID_ARGUMENT", "usage", false);

    // Unknown symbol -> SYMBOL_NOT_FOUND exit 2.
    let missing = run_raw(
        &[
            "symbol",
            "--elf",
            &axf_str,
            "--name",
            "no_such_symbol",
            "--json",
            "--no-auto-daemon",
        ],
        &[],
    );
    let value = assert_exit(&missing, 2);
    assert_error(&value, "SYMBOL_NOT_FOUND", "target", false);

    // Invalid firmware paths / extensions -> INVALID_FIRMWARE exit 2.
    let bad_path = run_raw(
        &[
            "symbol",
            "--elf",
            "Z:/no/such/firmware.axf",
            "--name",
            "main",
            "--json",
            "--no-auto-daemon",
        ],
        &[],
    );
    let value = assert_exit(&bad_path, 2);
    assert_error(&value, "INVALID_FIRMWARE", "target", false);

    let bad_dir = temp_dir("bad-fw");
    let txt = bad_dir.join("firmware.txt");
    fs::write(&txt, b"not an elf").unwrap();
    let bad_ext = run_raw(
        &[
            "symbol",
            "--elf",
            &txt.display().to_string(),
            "--name",
            "main",
            "--json",
            "--no-auto-daemon",
        ],
        &[],
    );
    let value = assert_exit(&bad_ext, 2);
    assert_error(&value, "INVALID_FIRMWARE", "target", false);
    let _ = fs::remove_dir_all(&bad_dir);
}

#[test]
fn offline_periph_raw_value_and_errors() {
    let svd = fixture("GD32F30x_HD.svd");
    let svd_str = svd.display().to_string();
    let out = run_raw(
        &[
            "periph",
            "--svd",
            &svd_str,
            "--peripheral",
            "GPIOD",
            "--register",
            "CTL0",
            "--raw-value",
            "0x44444444",
            "--json",
            "--no-auto-daemon",
        ],
        &[],
    );
    let value = assert_exit(&out, 0);
    assert!(value.get("session_id").is_none());
    assert!(value.get("stop_id").is_none());
    assert!(value.get("evidence").is_none());
    assert!(value["svd_file"]
        .as_str()
        .unwrap()
        .ends_with("GD32F30x_HD.svd"));
    assert_eq!(value["peripheral"], "GPIOD");
    assert_eq!(value["base_address"], 0x4001_1400_u64);
    assert_eq!(value["warnings"], json!([]));
    let registers = value["registers"].as_array().unwrap();
    assert_eq!(registers.len(), 1);
    let reg = &registers[0];
    assert_eq!(reg["name"], "CTL0");
    assert_eq!(reg["address"], 0x4001_1400_u64);
    assert_eq!(reg["address_offset"], 0);
    assert_eq!(reg["raw_value"], 0x4444_4444_u64);
    assert_eq!(reg["raw_hex"], "0x44444444");
    assert!(reg["read_error"].is_null());
    let fields = reg["decoded"]["fields"].as_array().unwrap();
    assert_eq!(fields.len(), 16);
    let field = |name: &str| fields.iter().find(|f| f["name"] == name).unwrap();
    assert_eq!(field("MD0")["value"], 0);
    assert_eq!(field("CTL0")["value"], 1);
    assert_eq!(field("CTL7")["value"], 1);
    assert_eq!(field("CTL7")["bit_offset"], 30);
    assert_eq!(field("CTL7")["bit_width"], 2);

    // Human output.
    let human = run_raw(
        &[
            "periph",
            "--svd",
            &svd_str,
            "--peripheral",
            "GPIOD",
            "--register",
            "CTL0",
            "--raw-value",
            "0x44444444",
            "--no-auto-daemon",
        ],
        &[],
    );
    assert_status(&human, 0);
    let text_out = text(&human.stdout);
    assert!(text_out.contains("GPIOD"), "stdout={text_out}");
    assert!(text_out.contains("CTL0"), "stdout={text_out}");

    // Missing --register with --raw-value -> exit 1 INVALID_ARGUMENT.
    let no_reg = run_raw(
        &[
            "periph",
            "--svd",
            &svd_str,
            "--peripheral",
            "GPIOD",
            "--raw-value",
            "0x44444444",
            "--json",
            "--no-auto-daemon",
        ],
        &[],
    );
    let value = assert_exit(&no_reg, 1);
    assert_error(&value, "INVALID_ARGUMENT", "usage", false);

    // Missing SVD -> SVD_NOT_FOUND exit 2.
    let no_svd = run_raw(
        &[
            "periph",
            "--peripheral",
            "GPIOD",
            "--register",
            "CTL0",
            "--raw-value",
            "0x44444444",
            "--json",
            "--no-auto-daemon",
        ],
        &[],
    );
    let value = assert_exit(&no_svd, 2);
    assert_error(&value, "SVD_NOT_FOUND", "target", false);

    // Unknown peripheral/register -> exit 2.
    let bad_periph = run_raw(
        &[
            "periph",
            "--svd",
            &svd_str,
            "--peripheral",
            "NOPE",
            "--register",
            "CTL0",
            "--raw-value",
            "0",
            "--json",
            "--no-auto-daemon",
        ],
        &[],
    );
    let value = assert_exit(&bad_periph, 2);
    assert_error(&value, "PERIPHERAL_NOT_FOUND", "target", false);
    let bad_reg = run_raw(
        &[
            "periph",
            "--svd",
            &svd_str,
            "--peripheral",
            "GPIOD",
            "--register",
            "NOPE",
            "--raw-value",
            "0",
            "--json",
            "--no-auto-daemon",
        ],
        &[],
    );
    let value = assert_exit(&bad_reg, 2);
    assert_error(&value, "REGISTER_NOT_FOUND", "target", false);
}

#[test]
fn isolated_pipe_fake_fault_diagnose_state_and_periph_end_to_end() {
    let td = TestDaemon::start();
    let axf = fixture("m2_dwarf_fixture.axf");
    let svd = fixture("GD32F30x_HD.svd");
    let axf_str = axf.display().to_string();
    let svd_str = svd.display().to_string();

    let connect = td.run(&[
        "connect",
        "--backend",
        "fake",
        "--session",
        "s1",
        "--elf",
        &axf_str,
        "--svd",
        &svd_str,
        "--json",
    ]);
    let value = assert_exit(&connect, 0);
    assert_eq!(value["session_id"], "s1");
    assert_eq!(value["stop_id"], 1);

    let elf = load_elf_file(&axf).unwrap();
    let trigger = elf.find_symbol("trigger_hardfault").unwrap().address & !1;
    let main = elf.find_symbol("main").unwrap().address & !1;
    let stacked_pc = trigger + 0x38;
    let stacked_lr = main + 0x10;

    // Inject precise bus fault with BFAR -> GPIOD.OCTL via in-process daemon hook.
    let hook = td.hook(json!({
        "action": "inject_fault",
        "session": "s1",
        "mode": "preciserr_bfar",
        "stacked_pc": stacked_pc | 1,
        "stacked_lr": stacked_lr | 1,
        "bfar": 0x4001_140C_u32,
        "ccr": 0,
        "cpacr": 0x00F0_0000_u32,
        "shcsr": 0x0007_0000_u32,
        "exception_number": 3,
    }));
    assert_eq!(hook["reason"], "hard_fault");
    assert_eq!(hook["stop_id"], 2);
    assert_eq!(hook["pc"], 0x0800_0500_u64);

    let diag = td.run(&["diagnose", "--session", "s1", "--json"]);
    let value = assert_exit(&diag, 0);
    assert_eq!(value["session_id"], "s1");
    assert_eq!(value["stop_id"], 2);
    assert_eq!(value["evidence"]["stop_id"], 2);
    assert_eq!(value["state"], "halted");
    assert_eq!(value["run_state"], "halted");
    assert_eq!(value["fault_detected"], true);
    assert_eq!(value["active_fault"], true);
    assert_eq!(value["fault_registers"]["cfsr"], 0x0000_8200_u64);
    assert_eq!(value["fault_registers"]["hfsr"], 0x4000_0000_u64);
    assert_eq!(value["fault_registers"]["bfar"], 0x4001_140C_u64);
    assert_eq!(value["exception_frame"]["pc"], (stacked_pc | 1) as u64);
    assert_eq!(value["exception_frame"]["lr"], (stacked_lr | 1) as u64);
    assert_eq!(value["pc"], 0x0800_0500_u64);
    assert!(value["note"].as_str().unwrap().contains("HardFault"));

    let diagnosis = &value["diagnosis"];
    assert_eq!(diagnosis["active_fault"], true);
    assert_eq!(diagnosis["exception"]["number"], 3);
    assert_eq!(diagnosis["exception"]["name"], "HardFault");
    assert!(diagnosis["fault_registers"]["decoded_bits"]
        .as_array()
        .unwrap()
        .iter()
        .any(|b| b["name"] == "PRECISERR" && b["register"] == "CFSR/BFSR"));
    assert_eq!(
        diagnosis["fault_location"]["bfar_svd"]["peripheral"],
        "GPIOD"
    );
    assert_eq!(diagnosis["fault_location"]["bfar_svd"]["register"], "OCTL");
    assert_eq!(
        diagnosis["fault_location"]["pc_resolution"]["function"],
        "trigger_hardfault"
    );
    let line = diagnosis["fault_location"]["pc_resolution"]["location"]["line"]
        .as_u64()
        .unwrap();
    assert!((44..=49).contains(&line), "line={line}");
    assert_eq!(
        diagnosis["stack_trace"]["frames"][0]["function"],
        "trigger_hardfault"
    );
    assert!(!diagnosis["stack_trace"]["frames"]
        .as_array()
        .unwrap()
        .is_empty());
    let hypotheses = diagnosis["hypotheses"].as_array().unwrap();
    assert!(!hypotheses.is_empty() && hypotheses.len() <= 3);
    assert_eq!(hypotheses[0]["rank"], 1);
    assert_eq!(hypotheses[0]["code"], "PRECISERR_BFARVALID");
    assert_eq!(hypotheses[0]["confidence"], "high");
    assert!(!hypotheses[0]["supporting_evidence"]
        .as_array()
        .unwrap()
        .is_empty());
    assert!(hypotheses[0]["next_action"]["command"]
        .as_str()
        .unwrap()
        .contains("read-mem"));
    assert!(hypotheses[0]["next_action"]["reason"]
        .as_str()
        .unwrap()
        .contains("GPIOD"));
    assert!(!value["warnings"].as_array().unwrap().is_empty()); // ELF mismatch on unprogrammed fake flash
    assert_eq!(value["elf_check"]["elf_matches_target"], false);

    // `state` under the same stop_id.
    let state = td.run(&["state", "--session", "s1", "--json"]);
    let value = assert_exit(&state, 0);
    assert_eq!(value["stop_id"], 2);
    assert_eq!(value["state"], "halted");
    assert_eq!(value["run_state"], "halted");
    assert_eq!(value["registers"]["pc"], 0x0800_0500_u64);
    assert_eq!(value["registers"]["lr"], 0xFFFF_FFF9_u64);
    assert_eq!(value["fault_registers"]["cfsr"], 0x0000_8200_u64);
    assert_eq!(value["exception_frame"]["pc"], (stacked_pc | 1) as u64);
    assert_eq!(value["fault_summary"]["stop_id"], 2);
    assert_eq!(value["fault_summary"]["active_fault"], true);
    assert_eq!(value["fault_summary"]["exception_name"], "HardFault");
    assert_eq!(
        value["fault_summary"]["top_hypothesis_code"],
        "PRECISERR_BFARVALID"
    );
    assert_eq!(value["fault_summary"]["hypotheses_count"], 1);
    assert!(!value["stack_trace"]["frames"]
        .as_array()
        .unwrap()
        .is_empty());
    assert_eq!(
        value["stack_trace"]["frames"][0]["function"],
        "trigger_hardfault"
    );
    assert!(value["pc_resolution"].is_object());
    assert!(!value["locals"].as_array().unwrap().is_empty());
    assert_eq!(value["evidence"]["stop_id"], 2);

    // Online symbol with --session checks Flash (unprogrammed -> mismatch).
    let sym = td.run(&[
        "symbol",
        "--session",
        "s1",
        "--elf",
        &axf_str,
        "--name",
        "main",
        "--json",
    ]);
    let value = assert_exit(&sym, 0);
    assert_eq!(value["session_id"], "s1");
    assert_eq!(value["stop_id"], 2);
    assert_eq!(value["function"], "main");
    assert_eq!(value["location"]["line"], 57);
    assert_eq!(value["line_info_available"], true);
    assert_eq!(value["address"], value["symbol"]["address"]);
    assert_eq!(value["elf_check"]["elf_matches_target"], false);

    // Peripheral decode online: write GPIOD.CTL0 then read+decode.
    let write = td.run(&[
        "write-mem",
        "--session",
        "s1",
        "--address",
        "0x40011400",
        "--data",
        "44444444",
        "--confirm",
        "--json",
    ]);
    let value = assert_exit(&write, 0);
    assert_eq!(value["verified"], true);
    assert_eq!(value["stop_id"], 2);

    let periph = td.run(&[
        "periph",
        "--session",
        "s1",
        "--peripheral",
        "GPIOD",
        "--register",
        "CTL0",
        "--json",
    ]);
    let value = assert_exit(&periph, 0);
    assert_eq!(value["session_id"], "s1");
    assert_eq!(value["stop_id"], 2);
    assert_eq!(value["evidence"]["stop_id"], 2);
    assert_eq!(value["peripheral"], "GPIOD");
    assert_eq!(value["base_address"], 0x4001_1400_u64);
    let reg = &value["registers"][0];
    assert_eq!(reg["name"], "CTL0");
    assert_eq!(reg["address"], 0x4001_1400_u64);
    assert_eq!(reg["raw_value"], 0x4444_4444_u64);
    assert_eq!(reg["raw_hex"], "0x44444444");
    let fields = reg["decoded"]["fields"].as_array().unwrap();
    let field = |name: &str| fields.iter().find(|f| f["name"] == name).unwrap();
    assert_eq!(field("MD0")["value"], 0);
    assert_eq!(field("CTL0")["value"], 1);
    assert_eq!(field("CTL7")["value"], 1);

    // Cached SVD on the session works without passing --svd again.
    let all = td.run(&[
        "periph",
        "--session",
        "s1",
        "--peripheral",
        "GPIOD",
        "--json",
    ]);
    let value = assert_exit(&all, 0);
    assert_eq!(value["stop_id"], 2);
    assert_eq!(value["registers"].as_array().unwrap().len(), 8);

    // Div-by-zero scenario -> DIVBYZERO hypothesis.
    let div_stop = trigger + 0x1C;
    let hook = td.hook(json!({
        "action": "inject_fault",
        "session": "s1",
        "mode": "divzero",
        "stacked_pc": div_stop | 1,
        "stacked_lr": (main + 0x10) | 1,
        "ccr": 0x10,
    }));
    assert_eq!(hook["stop_id"], 3);
    let diag = td.run(&["diagnose", "--session", "s1", "--json"]);
    let value = assert_exit(&diag, 0);
    assert_eq!(value["stop_id"], 3);
    assert_eq!(value["evidence"]["stop_id"], 3);
    let hypotheses = value["diagnosis"]["hypotheses"].as_array().unwrap();
    assert_eq!(hypotheses[0]["code"], "DIVBYZERO");
    assert_eq!(hypotheses[0]["confidence"], "high");
    assert_eq!(
        value["diagnosis"]["fault_location"]["pc_resolution"]["function"],
        "trigger_hardfault"
    );
    let line = value["diagnosis"]["fault_location"]["pc_resolution"]["location"]["line"]
        .as_u64()
        .unwrap();
    assert!((40..=54).contains(&line), "line={line}");

    // Reset clears the fault; diagnose reports no active fault and no hypotheses.
    let reset = td.run(&["reset", "--session", "s1", "--json"]);
    assert_exit(&reset, 0);
    let diag = td.run(&["diagnose", "--session", "s1", "--json"]);
    let value = assert_exit(&diag, 0);
    assert_eq!(value["fault_detected"], false);
    assert_eq!(value["active_fault"], false);
    assert_eq!(value["diagnosis"]["active_fault"], false);
    assert!(value["diagnosis"]["hypotheses"]
        .as_array()
        .unwrap()
        .is_empty());
    assert!(value["note"].as_str().unwrap().contains("未检测到活动故障"));
    let stop_after_reset = value["stop_id"].as_u64().unwrap();

    // Mixed stop state mid-snapshot -> MIXED_STOP_STATE exit 2, retryable.
    td.hook(json!({
        "action": "bump_stop_id_after_reads",
        "session": "s1",
        "reads": 1,
    }));
    let mixed = td.run(&["state", "--session", "s1", "--json"]);
    let value = assert_exit(&mixed, 2);
    assert_error(&value, "MIXED_STOP_STATE", "target", true);
    assert!(value["message"]
        .as_str()
        .unwrap()
        .contains(&format!("stop_id_before={stop_after_reset}")));
    assert!(value["message"]
        .as_str()
        .unwrap()
        .contains(&format!("stop_id_after={}", stop_after_reset + 1)));
    assert!(value["next_action"].as_str().unwrap().contains("halt"));

    // Subsequent state works after hook consumed.
    let state = td.run(&["state", "--session", "s1", "--json"]);
    let value = assert_exit(&state, 0);
    let stop_now = value["stop_id"].as_u64().unwrap();
    assert_eq!(stop_now, stop_after_reset + 1);

    td.hook(json!({
        "action": "bump_stop_id_after_reads",
        "session": "s1",
        "reads": 1,
    }));
    let mixed_diag = td.run(&["diagnose", "--session", "s1", "--json"]);
    let value = assert_exit(&mixed_diag, 2);
    assert_error(&value, "MIXED_STOP_STATE", "target", true);

    td.hook(json!({
        "action": "bump_stop_id_after_reads",
        "session": "s1",
        "reads": 1,
    }));
    let mixed_periph = td.run(&[
        "periph",
        "--session",
        "s1",
        "--peripheral",
        "GPIOD",
        "--register",
        "CTL0",
        "--json",
    ]);
    let value = assert_exit(&mixed_periph, 2);
    assert_error(&value, "MIXED_STOP_STATE", "target", true);

    // Run-state change mid snapshot -> MIXED_STOP_STATE with state-change note.
    td.hook(json!({
        "action": "resume_after_reads",
        "session": "s1",
        "reads": 1,
    }));
    let mixed_run = td.run(&["state", "--session", "s1", "--json"]);
    let value = assert_exit(&mixed_run, 2);
    assert_error(&value, "MIXED_STOP_STATE", "target", true);
    assert!(value["message"]
        .as_str()
        .unwrap()
        .contains("目标运行状态也发生变化"));

    let halt = td.run(&["halt", "--session", "s1", "--json"]);
    assert_exit(&halt, 0);

    // Running state returns structured running with null registers + warning.
    let run = td.run(&["run", "--session", "s1", "--json"]);
    assert_exit(&run, 0);
    let running = td.run(&["state", "--session", "s1", "--json"]);
    let value = assert_exit(&running, 0);
    assert_eq!(value["state"], "running");
    assert_eq!(value["run_state"], "running");
    assert!(value["registers"].is_null());
    assert!(value["fault_registers"].is_null());
    assert!(value["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|w| w.as_str().unwrap().contains("目标运行中")));
    let diag_running = td.run(&["diagnose", "--session", "s1", "--json"]);
    let value = assert_exit(&diag_running, 2);
    assert_error(&value, "TARGET_RUNNING", "target", true);

    let halt = td.run(&["halt", "--session", "s1", "--json"]);
    assert_exit(&halt, 0);

    // Online error exit codes.
    let bad_elf = td.run(&[
        "state",
        "--session",
        "s1",
        "--elf",
        "Z:/no/such/firmware.axf",
        "--json",
    ]);
    let value = assert_exit(&bad_elf, 2);
    assert_error(&value, "INVALID_FIRMWARE", "target", false);

    // Second session with a different fake probe serial; no --session -> SESSION_REQUIRED.
    let connect2 = td.run(&[
        "connect",
        "--backend",
        "fake",
        "--probe",
        "FAKE-SN-B",
        "--session",
        "s2",
        "--json",
    ]);
    assert_exit(&connect2, 0);
    let ambiguous = td.run(&["diagnose", "--backend", "fake", "--json"]);
    let value = assert_exit(&ambiguous, 1);
    assert_error(&value, "SESSION_REQUIRED", "usage", false);
}

#[test]
fn online_command_without_daemon_and_no_auto_reports_structured_error() {
    let pipe = unique_pipe("nod");
    let out = run_raw(
        &[
            "--pipe",
            &pipe,
            "--no-auto-daemon",
            "state",
            "--backend",
            "fake",
            "--json",
        ],
        &[],
    );
    let value = assert_exit(&out, 2);
    assert_error(&value, "DAEMON_UNAVAILABLE", "probe", true);
}
