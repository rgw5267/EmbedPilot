mod support;

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use ep_core::{codes, ErrorCategory, TargetRunState};
use ep_probe::{
    BackendFactory, FirmwareFormat, FlashProgramRequest, GdbServerLauncher, JLinkConfig,
    JLinkGdbServerFactory, OpenOcdConfig, OpenOcdFactory, ProbeSelector,
};
use support::{temp_test_dir, MockFlashExecutor, MockFlashMode, MockLauncher, MockServerConfig};

const TARGET: &str = "GD32F303VE";
const RESET_PC: u32 = 0x0800_0400;

fn jlink_config(
    dir: &std::path::Path,
    launcher: Arc<MockLauncher>,
    executor: Arc<MockFlashExecutor>,
) -> JLinkConfig {
    JLinkConfig {
        log_dir: dir.join("logs"),
        ready_timeout: Duration::from_secs(3),
        rsp_timeout: Duration::from_secs(3),
        launcher: Some(launcher as Arc<dyn GdbServerLauncher>),
        flash_executor: Some(executor),
        ..JLinkConfig::default()
    }
}

fn flash_request(path: &std::path::Path) -> FlashProgramRequest {
    FlashProgramRequest {
        file_path: path.display().to_string(),
        format: FirmwareFormat::Bin,
        address: 0x0800_0000,
        length: 4,
        data: vec![0xDE, 0xAD, 0xBE, 0xEF],
    }
}

#[test]
fn jlink_backend_connect_control_memory_breakpoints_and_attach_only() {
    let dir = temp_test_dir("jlink-basic");
    let launcher = MockLauncher::new(MockServerConfig {
        reject_z1: true,
        ..MockServerConfig::default()
    });
    let executor = MockFlashExecutor::new(MockFlashMode::Success);
    let config = jlink_config(&dir, launcher.clone(), executor);
    let factory = JLinkGdbServerFactory::with_config(config.clone());
    let mut backend = factory
        .open(&ProbeSelector {
            serial: Some("jlink:000069745445".to_owned()),
            target_part: None,
        })
        .unwrap();
    assert_eq!(backend.backend_name(), "JLinkGdbServerBackend");
    assert_eq!(backend.probe_serial(), Some("000069745445"));
    assert!(backend.capabilities().flash_program);
    assert!(!backend.capabilities().trace.swo_itm);

    let connected = backend.connect().unwrap();
    assert_eq!(connected.target.part, TARGET);
    assert_eq!(connected.stop.stop_id.get(), 1);
    assert_eq!(connected.stop.pc, RESET_PC);
    assert_eq!(connected.stop.reason, ep_core::StopReason::Connect);

    let recs = launcher.records();
    assert_eq!(recs.len(), 1);
    let joined = recs[0].args.join(" ");
    assert!(joined.contains("-device GD32F303VE"), "{joined}");
    assert!(joined.contains("-if SWD"), "{joined}");
    assert!(joined.contains("-speed 4000"), "{joined}");
    assert!(
        joined.contains(&format!("-port {}", recs[0].port)),
        "{joined}"
    );
    assert!(joined.contains("-nogui"), "{joined}");
    assert!(joined.contains("-silent"), "{joined}");
    assert!(joined.contains("-localhostonly"), "{joined}");
    assert!(joined.contains("-USB 69745445"), "{joined}");
    assert!(!joined.contains("-SelectEmuBySN"), "{joined}");
    assert!(joined.contains("-timeout 3000"), "{joined}");
    assert!(!joined.contains("-noreset"), "{joined}");
    assert!(!joined.contains("0.0.0.0"), "{joined}");
    assert_eq!(recs[0].log_stem, "jlink-gdbserver");
    assert_eq!(recs[0].flavor, ep_probe::ServerFlavor::JLinkGdbServer);
    assert!(recs[0].port > 0);
    assert!(recs[0].ready_timeout <= Duration::from_secs(3));
    assert!(recs[0].rsp_timeout <= Duration::from_secs(3));

    // Step: PC +2, stop generation increments.
    let step = backend.step().unwrap();
    assert_eq!(step.stop_id.get(), 2);
    assert_eq!(step.pc, RESET_PC + 2);
    assert_eq!(step.reason, ep_core::StopReason::Step);

    // Memory write/read through RSP M/m packets.
    backend
        .write_memory(0x2000_0000, &[0xCA, 0xFE, 0xBA, 0xBE])
        .unwrap();
    assert_eq!(
        backend.read_memory(0x2000_0000, 4).unwrap(),
        vec![0xCA, 0xFE, 0xBA, 0xBE]
    );

    // Hardware breakpoint rejected by mock -> Z0 software fallback round-trip.
    let bp = backend.set_breakpoint(0x0800_0411).unwrap();
    assert_eq!(bp.address, 0x0800_0410);
    assert_eq!(backend.list_breakpoints().unwrap(), vec![0x0800_0410]);
    backend.clear_breakpoint(0x0800_0411).unwrap();
    assert!(backend.list_breakpoints().unwrap().is_empty());
    let err = backend.clear_breakpoint(0x0800_0410).unwrap_err();
    assert_eq!(err.code, "BREAKPOINT_NOT_FOUND");

    // Fault registers read from mock SCS memory (zeros by default).
    let fault = backend.read_fault_registers().unwrap();
    assert_eq!(fault.cfsr, 0);
    assert!(backend.read_exception_frame().unwrap().is_none());

    // Reset -> new stop generation at reset vector.
    let reset = backend.reset().unwrap();
    assert_eq!(reset.stop_id.get(), 3);
    assert_eq!(reset.pc, RESET_PC);
    assert_eq!(reset.reason, ep_core::StopReason::Reset);

    // Resume -> running (no stop bump), then interrupt/halt -> stop bump.
    backend.resume().unwrap();
    assert_eq!(backend.run_state(), TargetRunState::Running);
    let halted = backend.halt().unwrap();
    assert_eq!(halted.stop_id.get(), 4);
    assert_eq!(halted.reason, ep_core::StopReason::HaltRequested);
    assert_eq!(halted.pc, RESET_PC);
    assert_eq!(backend.run_state(), TargetRunState::Halted);

    // Disconnect stops the supervised GDB server.
    backend.disconnect().unwrap();
    let recs = launcher.records();
    assert_eq!(recs.len(), 1);
    assert!(recs[0].server_stopped.load(Ordering::SeqCst));
    assert!(!recs[0].server_alive.load(Ordering::SeqCst));
    let err = backend.halt().unwrap_err();
    assert_eq!(err.code, "NOT_CONNECTED");
    drop(backend);

    // Attach-only: -noreset is passed and the current PC is preserved (no reset).
    let attach_launcher = MockLauncher::new(MockServerConfig {
        initial_pc: 0x0800_1234,
        reset_pc: RESET_PC,
        ..MockServerConfig::default()
    });
    let attach_config = jlink_config(
        &dir,
        attach_launcher.clone(),
        MockFlashExecutor::new(MockFlashMode::Success),
    );
    let mut attach_backend = JLinkGdbServerFactory::with_config(attach_config)
        .open(&ProbeSelector::default())
        .unwrap();
    attach_backend.set_attach_only(true);
    let info = attach_backend.connect().unwrap();
    assert_eq!(info.stop.pc, 0x0800_1234);
    let recs = attach_launcher.records();
    assert_eq!(recs.len(), 1);
    assert!(recs[0].args.iter().any(|arg| arg == "-noreset"));
    attach_backend.disconnect().unwrap();
    assert!(recs[0].server_stopped.load(Ordering::SeqCst));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn jlink_flash_coordinates_server_pause_official_script_and_restart() {
    let dir = temp_test_dir("jlink-flash");
    let firmware_path = dir.join("app.bin");
    fs::write(&firmware_path, [0xDE, 0xAD, 0xBE, 0xEF]).unwrap();

    let launcher = MockLauncher::new(MockServerConfig::default());
    let executor = MockFlashExecutor::new(MockFlashMode::Success);
    let config = jlink_config(&dir, launcher.clone(), executor.clone());
    let mut backend = JLinkGdbServerFactory::with_config(config)
        .open(&ProbeSelector {
            serial: Some("jlink:000069745445".to_owned()),
            target_part: None,
        })
        .unwrap();
    let connected = backend.connect().unwrap();
    assert_eq!(connected.stop.stop_id.get(), 1);
    assert_eq!(launcher.launch_count(), 1);
    let launch = &launcher.records()[0];
    assert!(launch.args.join(" ").contains("-USB 69745445"));
    assert!(!launch.args.iter().any(|arg| arg == "-SelectEmuBySN"));

    let request = flash_request(&firmware_path);
    let result = backend.flash_program(&request).unwrap();
    assert_eq!(result.bytes_written, 4);
    assert!(result.verified);
    assert_eq!(result.target_address, 0x0800_0000);
    assert!(
        result.warnings.iter().any(|w| w.contains("J-Link")),
        "warnings={:?}",
        result.warnings
    );

    // Flash script ran through the official JLink.exe executor.
    let calls = executor.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].label, "flash");
    assert_eq!(calls[0].jlink_exe, PathBuf::from("JLink.exe"));
    let script = &calls[0].script;
    let escaped_path = request.file_path.replace('\\', "/");
    assert!(script.contains("device GD32F303VE"), "{script}");
    assert!(script.contains("si SWD"), "{script}");
    assert!(script.contains("speed 4000"), "{script}");
    // Commander scripts (JLink.exe) keep `SelectEmuBySN`; only the GDB server
    // launch uses `-USB <decimal>`.
    assert!(script.contains("SelectEmuBySN 000069745445"), "{script}");
    assert!(
        script.contains(&format!("loadfile \"{escaped_path}\" 0x08000000")),
        "{script}"
    );
    assert!(
        script.contains(&format!("verify \"{escaped_path}\" 0x08000000")),
        "{script}"
    );
    assert!(script.lines().any(|line| line == "r"), "{script}");
    assert!(script.lines().any(|line| line == "g"), "{script}");
    assert!(script.ends_with("exit\n"), "{script}");

    // Old server was stopped before JLink.exe; a fresh server was launched and
    // the session is reattached with a new stop generation.
    let recs = launcher.records();
    assert_eq!(recs.len(), 2);
    assert!(recs[0].server_stopped.load(Ordering::SeqCst));
    assert!(!recs[0].server_alive.load(Ordering::SeqCst));
    assert!(recs[1].server_alive.load(Ordering::SeqCst));
    assert_eq!(backend.current_stop_id().get(), 2);
    assert_eq!(backend.run_state(), TargetRunState::Halted);
    assert_eq!(backend.read_core_registers().unwrap().pc, RESET_PC);

    // Range erase script + coordinated restart.
    backend.flash_erase(0x0800_0400, 0x1000).unwrap();
    let calls = executor.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1].label, "erase");
    assert!(
        calls[1]
            .script
            .lines()
            .any(|line| line == "erase 0x08000400 0x080013FF"),
        "{}",
        calls[1].script
    );
    let recs = launcher.records();
    assert_eq!(recs.len(), 3);
    assert!(recs[1].server_stopped.load(Ordering::SeqCst));
    assert!(recs[2].server_alive.load(Ordering::SeqCst));
    assert_eq!(backend.current_stop_id().get(), 3);

    // Chip erase script.
    backend.chip_erase().unwrap();
    let calls = executor.calls();
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[2].label, "chip_erase");
    assert!(
        calls[2].script.lines().any(|line| line == "erase"),
        "{}",
        calls[2].script
    );
    let recs = launcher.records();
    assert_eq!(recs.len(), 4);
    assert!(recs[2].server_stopped.load(Ordering::SeqCst));
    assert!(recs[3].server_alive.load(Ordering::SeqCst));
    assert_eq!(backend.current_stop_id().get(), 4);

    backend.disconnect().unwrap();
    let recs = launcher.records();
    assert!(recs[3].server_stopped.load(Ordering::SeqCst));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn jlink_flash_failure_never_claims_success_and_restores_session() {
    for mode in [
        MockFlashMode::NonZeroExit,
        MockFlashMode::UnconfirmedOutput,
        MockFlashMode::ExecutorError,
    ] {
        let dir = temp_test_dir("jlink-flash-fail");
        let firmware_path = dir.join("app.bin");
        fs::write(&firmware_path, [1, 2, 3, 4]).unwrap();
        let launcher = MockLauncher::new(MockServerConfig::default());
        let executor = MockFlashExecutor::new(mode);
        let config = jlink_config(&dir, launcher.clone(), executor.clone());
        let mut backend = JLinkGdbServerFactory::with_config(config)
            .open(&ProbeSelector::default())
            .unwrap();
        assert_eq!(backend.connect().unwrap().stop.stop_id.get(), 1);

        let err = backend
            .flash_program(&flash_request(&firmware_path))
            .unwrap_err();
        assert_eq!(err.exit_code().as_i32(), 2);
        if mode == MockFlashMode::ExecutorError {
            assert_eq!(err.category, ErrorCategory::Probe);
            assert_eq!(err.code, codes::GDB_RSP_ERROR, "mode={mode:?} err={err}");
        } else {
            assert_eq!(err.category, ErrorCategory::Target);
            assert_eq!(
                err.code,
                codes::FLASH_VERIFY_FAILED,
                "mode={mode:?} err={err}"
            );
        }
        assert!(!err.message.is_empty());

        // Session was restored even on failure (server restarted + reattached).
        let recs = launcher.records();
        assert_eq!(recs.len(), 2, "mode={mode:?}");
        assert!(recs[0].server_stopped.load(Ordering::SeqCst));
        assert!(recs[1].server_alive.load(Ordering::SeqCst));
        assert_eq!(backend.current_stop_id().get(), 2, "mode={mode:?}");
        assert_eq!(backend.run_state(), TargetRunState::Halted);
        assert_eq!(backend.read_core_registers().unwrap().pc, RESET_PC);

        // Erase paths apply the same strict validation + restore.
        let err = backend.chip_erase().unwrap_err();
        if mode == MockFlashMode::ExecutorError {
            assert_eq!(err.code, codes::GDB_RSP_ERROR);
        } else {
            assert_eq!(err.code, codes::FLASH_VERIFY_FAILED);
        }
        let recs = launcher.records();
        assert_eq!(recs.len(), 3, "mode={mode:?}");
        assert!(recs[2].server_alive.load(Ordering::SeqCst));
        assert_eq!(backend.current_stop_id().get(), 3, "mode={mode:?}");

        backend.disconnect().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }
}

#[test]
fn jlink_backend_reports_abnormal_gdb_server_exit() {
    let dir = temp_test_dir("jlink-dead");
    let launcher = MockLauncher::new(MockServerConfig::default());
    let config = jlink_config(
        &dir,
        launcher.clone(),
        MockFlashExecutor::new(MockFlashMode::Success),
    );
    let mut backend = JLinkGdbServerFactory::with_config(config)
        .open(&ProbeSelector::default())
        .unwrap();
    backend.connect().unwrap();
    let recs = launcher.records();
    // Simulate the supervised GDB Server dying unexpectedly.
    recs[0].server_alive.store(false, Ordering::SeqCst);
    let err = backend.halt().unwrap_err();
    assert_eq!(err.code, codes::GDB_SERVER_EXITED);
    assert_eq!(err.category, ErrorCategory::Probe);
    assert_eq!(err.exit_code().as_i32(), 2);
    assert!(err.retryable);
    drop(backend);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn jlink_backend_propagates_timeout_budget_and_probe_open_cleans_up() {
    let dir = temp_test_dir("jlink-budget");
    let launcher = MockLauncher::new(MockServerConfig::default());
    let executor = MockFlashExecutor::new(MockFlashMode::Success);
    let config = jlink_config(&dir, launcher.clone(), executor);
    let factory = JLinkGdbServerFactory::with_config(config);
    let mut backend = factory
        .open(&ProbeSelector {
            serial: Some("jlink:000069745445".to_owned()),
            target_part: None,
        })
        .unwrap();

    let probe_budget = Duration::from_millis(1500);
    let summary = backend.probe_open(probe_budget).unwrap();
    assert!(summary.contains("硬超时=1500 ms"), "{summary}");
    let recs = launcher.records();
    assert_eq!(recs.len(), 1);
    assert_eq!(recs[0].flavor, ep_probe::ServerFlavor::JLinkGdbServer);
    assert_eq!(recs[0].ready_timeout, probe_budget);
    assert_eq!(recs[0].rsp_timeout, probe_budget);
    let joined = recs[0].args.join(" ");
    assert!(joined.contains("-USB 69745445"), "{joined}");
    assert!(joined.contains("-timeout 1500"), "{joined}");
    assert!(joined.contains("-noreset"), "{joined}");
    assert!(!joined.contains("-SelectEmuBySN"), "{joined}");
    // probe_open must unconditionally stop the child process before returning.
    assert!(recs[0].server_stopped.load(Ordering::SeqCst));
    assert!(!recs[0].server_alive.load(Ordering::SeqCst));

    let connect_budget = Duration::from_millis(2200);
    backend.set_timeout(connect_budget);
    backend.connect().unwrap();
    let recs = launcher.records();
    assert_eq!(recs.len(), 2);
    assert_eq!(recs[1].flavor, ep_probe::ServerFlavor::JLinkGdbServer);
    assert_eq!(recs[1].ready_timeout, connect_budget);
    assert!(recs[1].rsp_timeout <= connect_budget);
    let joined = recs[1].args.join(" ");
    assert!(joined.contains("-USB 69745445"), "{joined}");
    assert!(joined.contains("-timeout 2200"), "{joined}");
    assert!(!joined.contains("-SelectEmuBySN"), "{joined}");
    assert!(!joined.contains("-noreset"), "{joined}");
    backend.disconnect().unwrap();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn jlink_backend_without_selector_omits_usb_and_commander_script_select_emubysn() {
    let dir = temp_test_dir("jlink-no-serial");
    let firmware_path = dir.join("app.bin");
    fs::write(&firmware_path, [0xDE, 0xAD, 0xBE, 0xEF]).unwrap();
    let launcher = MockLauncher::new(MockServerConfig::default());
    let executor = MockFlashExecutor::new(MockFlashMode::Success);
    let config = jlink_config(&dir, launcher.clone(), executor.clone());
    let mut backend = JLinkGdbServerFactory::with_config(config)
        .open(&ProbeSelector::default())
        .unwrap();
    backend.connect().unwrap();
    let recs = launcher.records();
    let joined = recs[0].args.join(" ");
    assert!(!joined.contains("-USB"), "{joined}");
    assert!(!joined.contains("-SelectEmuBySN"), "{joined}");

    backend
        .flash_program(&flash_request(&firmware_path))
        .unwrap();
    let calls = executor.calls();
    assert_eq!(calls.len(), 1);
    assert!(
        !calls[0].script.contains("SelectEmuBySN"),
        "no fabricated serial should be injected into Commander scripts:\n{}",
        calls[0].script
    );
    // Post-flash server restart must also succeed without a fabricated -USB arg.
    let recs = launcher.records();
    assert_eq!(recs.len(), 2);
    let restarted = recs[1].args.join(" ");
    assert!(!restarted.contains("-USB"), "{restarted}");
    assert!(!restarted.contains("-SelectEmuBySN"), "{restarted}");
    backend.disconnect().unwrap();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn openocd_backend_writes_temp_cfg_binds_loopback_and_reuses_rsp_foundation() {
    let dir = temp_test_dir("openocd");
    let launcher = MockLauncher::new(MockServerConfig::default());
    let config = OpenOcdConfig {
        log_dir: dir.join("logs"),
        interface: "cmsis-dap".to_owned(),
        adapter_serial: Some("E66338921234".to_owned()),
        swd_khz: 4000,
        ready_timeout: Duration::from_secs(3),
        rsp_timeout: Duration::from_secs(3),
        launcher: Some(launcher.clone() as Arc<dyn GdbServerLauncher>),
        ..OpenOcdConfig::default()
    };
    let mut backend = OpenOcdFactory::with_config(config)
        .open(&ProbeSelector {
            serial: Some("cmsisdap:E66338921234".to_owned()),
            target_part: None,
        })
        .unwrap();
    assert_eq!(backend.backend_name(), "OpenOcdBackend");
    assert_eq!(backend.probe_serial(), Some("E66338921234"));
    assert!(!backend.capabilities().flash_program);

    let connected = backend.connect().unwrap();
    assert_eq!(connected.stop.stop_id.get(), 1);
    assert_eq!(connected.stop.pc, RESET_PC);

    let recs = launcher.records();
    assert_eq!(recs.len(), 1);
    assert_eq!(recs[0].program, PathBuf::from("openocd"));
    assert_eq!(recs[0].args.len(), 2);
    assert_eq!(recs[0].args[0], "-f");
    let cfg_path = PathBuf::from(&recs[0].args[1]);
    assert!(cfg_path.is_file(), "temp cfg should exist while connected");
    let cfg = fs::read_to_string(&cfg_path).unwrap();
    for line in [
        "adapter driver cmsis-dap",
        "transport select swd",
        "adapter speed 4000",
        "adapter serial \"E66338921234\"",
        "bindto 127.0.0.1",
        &format!("gdb_port {}", recs[0].port),
        "telnet_port disabled",
        "tcl_port disabled",
    ] {
        assert!(cfg.contains(line), "cfg missing `{line}`:\n{cfg}");
    }
    assert!(!cfg.contains("0.0.0.0"));
    assert!(cfg.contains("swd newdap"));
    assert!(cfg.contains("target create"));

    // Same GDB RSP session foundation drives execution/memory/breakpoints.
    let step = backend.step().unwrap();
    assert_eq!(step.stop_id.get(), 2);
    assert_eq!(step.pc, RESET_PC + 2);
    backend.write_memory(0x2000_0010, &[1, 2, 3, 4]).unwrap();
    assert_eq!(
        backend.read_memory(0x2000_0010, 4).unwrap(),
        vec![1, 2, 3, 4]
    );
    let bp = backend.set_breakpoint(0x0800_0410).unwrap();
    assert_eq!(bp.address, 0x0800_0410);
    assert_eq!(backend.list_breakpoints().unwrap(), vec![0x0800_0410]);
    let reset = backend.reset().unwrap();
    assert_eq!(reset.stop_id.get(), 3);
    assert_eq!(reset.pc, RESET_PC);

    // Flash requires an explicit flash bank; generic cfg must not fake success.
    let request = flash_request(&dir.join("app.bin"));
    let err = backend.flash_program(&request).unwrap_err();
    assert_eq!(err.code, codes::FLASH_TARGET_CFG_REQUIRED);
    assert_eq!(err.exit_code().as_i32(), 2);
    let err = backend.flash_erase(0x0800_0000, 0x1000).unwrap_err();
    assert_eq!(err.code, codes::FLASH_TARGET_CFG_REQUIRED);

    backend.disconnect().unwrap();
    assert!(!cfg_path.exists(), "temp cfg must be removed on disconnect");
    assert!(recs[0].server_stopped.load(Ordering::SeqCst));
    drop(backend);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn jlink_flavor_reset_uses_reset_plus_halt_and_verifies_pc() {
    // (c) J-Link connect & reset never send `reset halt` and return PC at reset vector.
    let dir = temp_test_dir("jlink-segger-reset");
    let launcher = MockLauncher::new(MockServerConfig {
        segger_monitor: true,
        initial_pc: 0x0800_2222,
        reset_pc: RESET_PC,
        ..MockServerConfig::default()
    });
    let executor = MockFlashExecutor::new(MockFlashMode::Success);
    let config = jlink_config(&dir, launcher.clone(), executor);
    let mut backend = JLinkGdbServerFactory::with_config(config)
        .open(&ProbeSelector::default())
        .unwrap();

    let connected = backend.connect().unwrap();
    assert_eq!(connected.stop.pc, RESET_PC);

    // Move PC away via step, then reset back to reset vector.
    let stepped = backend.step().unwrap();
    assert_ne!(stepped.pc, RESET_PC);
    let reset = backend.reset().unwrap();
    assert_eq!(reset.pc, RESET_PC);
    assert_eq!(reset.reason, ep_core::StopReason::Reset);
    assert_eq!(backend.run_state(), TargetRunState::Halted);

    backend.disconnect().unwrap();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn jlink_reset_rejects_monitor_error_text_and_stale_pc() {
    // (d1) `monitor reset` returns `"Could not reset target\r\n"` hex -> Err exit 2, no stop_id bump.
    let server = support::MockGdbServer::start(MockServerConfig {
        segger_monitor: true,
        initial_pc: 0x0800_2220,
        reset_pc: RESET_PC,
        fail_reset_text: Some("Could not reset target\r\n".to_owned()),
        ..MockServerConfig::default()
    })
    .unwrap();
    let client = server.connect_client(Duration::from_secs(2)).unwrap();
    let mut session = ep_probe::gdb_backend::GdbBackendSession::new(
        ep_core::TargetInfo::gd32f303ve(),
        Duration::from_secs(2),
        ep_probe::GdbServerFlavor::JLink,
    );
    // AttachOnly skips reset on connect so we exercise reset() failure directly.
    session
        .attach_client(client, ep_probe::gdb_backend::ConnectMode::AttachOnly)
        .unwrap();
    let before_stop_id = session.stop_id();
    let err = session.reset().unwrap_err();
    assert_eq!(err.code, codes::GDB_RSP_ERROR);
    assert_eq!(err.exit_code().as_i32(), 2);
    assert!(err.message.contains("Could not reset target"), "{err}");
    assert_eq!(session.stop_id(), before_stop_id);
    let cmds = server.log().monitor_commands;
    assert!(!cmds.iter().any(|c| c == "reset halt"), "cmds={cmds:?}");
    assert!(cmds.iter().any(|c| c == "reset"));

    // (d2) `monitor reset` claims success text but PC stays at stale non-vector address -> RESET_PC_INVALID.
    let stale_server = support::MockGdbServer::start(MockServerConfig {
        segger_monitor: true,
        initial_pc: 0x0800_2220,
        reset_pc: RESET_PC,
        reset_keeps_pc: true,
        ..MockServerConfig::default()
    })
    .unwrap();
    let client = stale_server.connect_client(Duration::from_secs(2)).unwrap();
    let mut stale_session = ep_probe::gdb_backend::GdbBackendSession::new(
        ep_core::TargetInfo::gd32f303ve(),
        Duration::from_secs(2),
        ep_probe::GdbServerFlavor::JLink,
    );
    stale_session
        .attach_client(client, ep_probe::gdb_backend::ConnectMode::AttachOnly)
        .unwrap();
    let before_stop_id = stale_session.stop_id();
    let err = stale_session.reset().unwrap_err();
    assert_eq!(err.code, codes::RESET_PC_INVALID);
    assert_eq!(err.category, ErrorCategory::Target);
    assert_eq!(err.exit_code().as_i32(), 2);
    assert_eq!(stale_session.stop_id(), before_stop_id);

    // (c-wire) Happy-path J-Link session sends `reset` + `halt` and never `reset halt`.
    let ok_server = support::MockGdbServer::start(MockServerConfig {
        segger_monitor: true,
        initial_pc: 0x0800_2220,
        reset_pc: RESET_PC,
        ..MockServerConfig::default()
    })
    .unwrap();
    let client = ok_server.connect_client(Duration::from_secs(2)).unwrap();
    let mut ok_session = ep_probe::gdb_backend::GdbBackendSession::new(
        ep_core::TargetInfo::gd32f303ve(),
        Duration::from_secs(2),
        ep_probe::GdbServerFlavor::JLink,
    );
    ok_session
        .attach_client(client, ep_probe::gdb_backend::ConnectMode::ResetAndHalt)
        .unwrap();
    let stop = ok_session.reset().unwrap();
    assert_eq!(stop.pc, RESET_PC);
    assert_eq!(ok_session.run_state(), TargetRunState::Halted);
    let log = ok_server.log();
    assert!(!log.monitor_commands.iter().any(|c| c == "reset halt"));
    assert_eq!(
        log.monitor_commands,
        vec![
            "reset".to_owned(),
            "halt".to_owned(),
            "reset".to_owned(),
            "halt".to_owned()
        ]
    );
    assert!(log.requests.iter().any(|r| r == "?"));
}

#[test]
fn openocd_flavor_multi_chunk_console_and_reset_halt() {
    // (e) OpenOCD multi-packet `O<hex>` stream + trailing `OK`, and `reset halt`.
    let server = support::MockGdbServer::start(MockServerConfig {
        multi_chunk_monitor: true,
        reset_pc: RESET_PC,
        ..MockServerConfig::default()
    })
    .unwrap();
    let client = server.connect_client(Duration::from_secs(2)).unwrap();
    let mut session = ep_probe::gdb_backend::GdbBackendSession::new(
        ep_core::TargetInfo::gd32f303ve(),
        Duration::from_secs(2),
        ep_probe::GdbServerFlavor::OpenOcd,
    );
    session
        .attach_client(client, ep_probe::gdb_backend::ConnectMode::ResetAndHalt)
        .unwrap();
    let stop = session.reset().unwrap();
    assert_eq!(stop.pc, RESET_PC);
    let log = server.log();
    assert!(log.monitor_commands.iter().all(|c| c == "reset halt"));
    assert!(log
        .replies
        .iter()
        .any(|r| r.last().map(String::as_str) == Some("OK") && r.len() >= 3));
}

#[test]
fn jlink_gdb_session_reads_real_msp_psp_and_psp_exception_frame() {
    use ep_probe::gdb_backend::{ConnectMode, GdbBackendSession, GdbServerFlavor};

    let psp = 0x2000_1AD8u32;
    let msp = 0x2000_FFE0u32;
    let fault_pc = 0x0800_04E8u32;

    let mut psp_frame = Vec::new();
    let psp_words = [
        0x1234u32, // r0 = 1234
        0,         // r1 = 0 (divisor)
        0x2222_2222,
        0x3333_3333,
        0xCCCC_CCCC,
        0x0800_00B7, // stacked lr
        fault_pc,    // stacked pc
        0x6100_0003, // xpsr (IPSR=3 HardFault)
    ];
    for w in psp_words {
        psp_frame.extend_from_slice(&w.to_le_bytes());
    }
    // MSP has completely different decoy bytes that must NOT be picked for the frame.
    let msp_decoy = [0xDEu8, 0xAD, 0xBE, 0xEF].repeat(8);

    let mut special = std::collections::HashMap::new();
    special.insert(25, 0x6100_0003u32); // xpsr
    special.insert(26, msp); // MSP
    special.insert(27, psp); // PSP
    special.insert(28, 1u32); // PRIMASK
    special.insert(29, 0x20u32); // BASEPRI
    special.insert(30, 0u32); // FAULTMASK
    special.insert(31, 2u32); // CONTROL (SPSEL=1)

    let mut memory_cfg = MockServerConfig {
        initial_pc: 0x0800_019B, // inside HardFault handler
        special_regs: special,
        ..MockServerConfig::default()
    };
    for (i, b) in psp_frame.iter().enumerate() {
        memory_cfg.memory.insert(psp + i as u32, *b);
    }
    for (i, b) in msp_decoy.iter().enumerate() {
        memory_cfg.memory.insert(msp + i as u32, *b);
    }

    let server = support::MockGdbServer::start(memory_cfg).unwrap();
    let client = server.connect_client(Duration::from_secs(2)).unwrap();
    let mut session = GdbBackendSession::new(
        ep_core::TargetInfo::gd32f303ve(),
        Duration::from_secs(2),
        GdbServerFlavor::JLink,
    );
    session
        .attach_client(client, ConnectMode::AttachOnly)
        .unwrap();

    // Set EXC_RETURN_THREAD_PSP (0xFFFFFFFD) in LR (reg 14) via GDB `P` write over the same session client.
    session
        .client_mut()
        .unwrap()
        .write_register(14, &0xFFFF_FFFDu32.to_le_bytes())
        .unwrap();
    let regs = session.read_core_registers().unwrap();
    assert_eq!(regs.psp, psp, "psp must come from `p1b` (27), not 0");
    assert_eq!(regs.msp, msp, "msp must come from `p1a` (26)");
    assert_eq!(regs.xpsr, 0x6100_0003, "xpsr from `p19` (25)");
    assert_eq!(regs.primask, 1);
    assert_eq!(regs.basepri, 0x20);
    assert_eq!(regs.faultmask, 0);
    assert_eq!(regs.control, 2);
    assert_eq!(regs.lr, 0xFFFF_FFFD);

    let frame = session
        .read_exception_frame()
        .unwrap()
        .expect("PSP exception frame");
    assert_eq!(
        frame.pc, fault_pc,
        "stacked PC must come from PSP frame, not MSP decoy"
    );
    assert_eq!(frame.r0, 0x1234);
    assert_eq!(frame.r1, 0);
    assert_eq!(frame.xpsr, 0x6100_0003);

    // Confirm wire requests actually used hex p19..p1f packet strings.
    let log = server.log();
    for expected_pkt in ["p19", "p1a", "p1b", "p1c", "p1d", "p1e", "p1f"] {
        assert!(
            log.requests.iter().any(|r| r == expected_pkt),
            "mock log missing GDB packet `{expected_pkt}`: {:?}",
            log.requests
        );
    }
}

#[test]
fn jlink_psp_default_zero_and_openocd_does_not_query_jlink_special_regs() {
    use ep_probe::gdb_backend::{ConnectMode, GdbBackendSession, GdbServerFlavor};

    let server = support::MockGdbServer::start(MockServerConfig::default()).unwrap();
    let client = server.connect_client(Duration::from_secs(2)).unwrap();
    let mut session = GdbBackendSession::new(
        ep_core::TargetInfo::gd32f303ve(),
        Duration::from_secs(2),
        GdbServerFlavor::JLink,
    );
    session
        .attach_client(client, ConnectMode::AttachOnly)
        .unwrap();
    let regs = session.read_core_registers().unwrap();
    assert_eq!(regs.psp, 0);
    assert_eq!(regs.msp, 0x2001_0000);

    // OpenOCD flavor must NOT send `p19`..`p1f` requests (keeps existing OpenOCD behavior unchanged).
    let server2 = support::MockGdbServer::start(MockServerConfig::default()).unwrap();
    let client2 = server2.connect_client(Duration::from_secs(2)).unwrap();
    let mut session2 = GdbBackendSession::new(
        ep_core::TargetInfo::gd32f303ve(),
        Duration::from_secs(2),
        GdbServerFlavor::OpenOcd,
    );
    session2
        .attach_client(client2, ConnectMode::AttachOnly)
        .unwrap();
    let before = server2.log().requests.len();
    let _ = session2.read_core_registers().unwrap();
    let reqs_after: Vec<String> = server2.log().requests[before..].to_vec();
    assert_eq!(
        reqs_after,
        vec!["g".to_owned()],
        "OpenOCD read_core_registers must only use `g`"
    );
}
