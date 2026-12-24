use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use ep_core::{BackendKind, ErrorCategory, SessionId, StopReason, TargetRunState};
use ep_daemon::{
    Action, ArtifactStore, CallOptions, Daemon, SafetyDecision, SafetyLevel, SafetyPolicy,
};
use ep_probe::{
    BackendFactory, BackendRegistry, EnumeratedProbe, EnumerationResult, FakeBackendFactory,
    FakeConfig, JLinkConfig, JLinkGdbServerFactory, ProbeDescriptor, ProbeEnumerator, ProbeFamily,
    ProbeSelector, ProbeTransport,
};

fn opts_with_session(id: &str) -> CallOptions {
    CallOptions::default().session(Some(SessionId::new(id)))
}

#[derive(Debug)]
struct MockEnumerator {
    probes: Vec<EnumeratedProbe>,
    warning: Option<String>,
}

impl ProbeEnumerator for MockEnumerator {
    fn enumerate(&self) -> Result<EnumerationResult, String> {
        Ok(EnumerationResult {
            probes: self.probes.clone(),
            warning: self.warning.clone(),
        })
    }
}

fn empty_daemon() -> Daemon {
    Daemon::new().with_enumerator(Arc::new(MockEnumerator {
        probes: vec![],
        warning: Some("mock 枚举：0 个探针（测试）".to_owned()),
    }))
}

fn cmsisdap_probe(serial: &str, version: u8) -> EnumeratedProbe {
    EnumeratedProbe {
        vendor_id: 0x0d28,
        product_id: 0x0204,
        interface: Some(if version == 2 { 1 } else { 0 }),
        serial: Some(serial.to_owned()),
        vendor: "ARM".to_owned(),
        product: format!("CMSIS-DAP v{version}"),
        transport: if version == 2 {
            ProbeTransport::Bulk
        } else {
            ProbeTransport::Hid
        },
        probe_type: "CMSIS-DAP".to_owned(),
        family: ProbeFamily::CmsisDap,
        cmsis_dap_version: Some(version),
        jlink_requires_winusb_for_probers: false,
    }
}

fn jlink_probe(serial: &str) -> EnumeratedProbe {
    EnumeratedProbe {
        vendor_id: 0x1366,
        product_id: 0x0101,
        interface: Some(0),
        serial: Some(serial.to_owned()),
        vendor: "SEGGER".to_owned(),
        product: "J-Link".to_owned(),
        transport: ProbeTransport::Unknown,
        probe_type: "J-Link".to_owned(),
        family: ProbeFamily::JLink,
        cmsis_dap_version: None,
        jlink_requires_winusb_for_probers: true,
    }
}

fn stlink_probe(serial: &str) -> EnumeratedProbe {
    EnumeratedProbe {
        vendor_id: 0x0483,
        product_id: 0x374b,
        interface: Some(0),
        serial: Some(serial.to_owned()),
        vendor: "STMicroelectronics".to_owned(),
        product: "ST-LINK".to_owned(),
        transport: ProbeTransport::Unknown,
        probe_type: "ST-Link".to_owned(),
        family: ProbeFamily::StLink,
        cmsis_dap_version: None,
        jlink_requires_winusb_for_probers: false,
    }
}

/// Mock factory used to verify daemon-level Auto routing without hardware.
struct MockRoutingFactory {
    kind: BackendKind,
    backend_name: &'static str,
}

impl BackendFactory for MockRoutingFactory {
    fn backend_kind(&self) -> BackendKind {
        self.kind
    }

    fn describe_probe(&self) -> ProbeDescriptor {
        let fake = FakeBackendFactory::new().describe_probe();
        ProbeDescriptor {
            kind: self.kind,
            backend_name: self.backend_name.to_owned(),
            implementation: "MockRoutingBackend".to_owned(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            vendor: "test".to_owned(),
            product: "mock routing backend".to_owned(),
            serial: None,
            transport: "mock".to_owned(),
            description: "test-only routing factory".to_owned(),
            capabilities: fake.capabilities,
            target: fake.target,
        }
    }

    fn open(
        &self,
        selector: &ProbeSelector,
    ) -> Result<Box<dyn ep_probe::ProbeBackend>, ep_core::ErrorInfo> {
        FakeBackendFactory::new().open(selector)
    }
}

fn routing_daemon(probes: Vec<EnumeratedProbe>) -> Daemon {
    let mut registry = BackendRegistry::new();
    registry.register(Box::new(FakeBackendFactory::new()));
    for (kind, name) in [
        (BackendKind::ProbeRs, "probe-rs"),
        (BackendKind::JLinkGdbServer, "jlink-gdb-server"),
        (BackendKind::OpenOcd, "openocd"),
    ] {
        registry.register(Box::new(MockRoutingFactory {
            kind,
            backend_name: name,
        }));
    }
    Daemon::with_registry(registry).with_enumerator(Arc::new(MockEnumerator {
        probes,
        warning: None,
    }))
}

#[test]
fn doctor_fake_succeeds_with_capabilities_target_and_evidence() {
    let mut daemon = empty_daemon();
    let report = daemon
        .doctor(BackendKind::Fake, &CallOptions::default())
        .unwrap();

    assert_eq!(report.backend.kind, BackendKind::Fake);
    assert_eq!(report.backend.name, "fake");
    assert_eq!(report.backend.implementation, "FakeBackend");
    assert_eq!(
        report.backend.serial.as_deref(),
        Some("FAKE-GD32F303VE-0001")
    );
    assert_eq!(report.target.part, "GD32F303VE");
    assert_eq!(report.target.flash_base, 0x0800_0000);
    assert_eq!(report.target.flash_size, 512 * 1024);
    assert_eq!(report.target.ram_base, 0x2000_0000);
    assert_eq!(report.target.ram_size, 64 * 1024);
    assert!(report.capabilities.swd);
    assert!(report.capabilities.halt_resume);
    assert!(!report.capabilities.trace.swo_itm);
    assert!(!report.capabilities.trace.etm_stream);
    assert!(report.capabilities.trace.rtt_hostside);
    assert_eq!(report.capabilities.hardware_breakpoints, 6);
    assert_eq!(report.stop_id.get(), 1);

    assert!(report.checks.len() >= 5);
    assert!(report
        .checks
        .iter()
        .all(|check| check.status == ep_daemon::CheckStatus::Pass));
    assert!(report
        .checks
        .iter()
        .any(|check| check.name == "backend_registered"));
    assert!(report
        .checks
        .iter()
        .any(|check| check.name == "probe_lease"));

    // Evidence metadata must be present and consistent with the report.
    assert_eq!(report.evidence.session_id, report.session_id);
    assert_eq!(report.evidence.stop_id, report.stop_id);
    assert_eq!(
        report.evidence.probe_serial.as_deref(),
        Some("FAKE-GD32F303VE-0001")
    );
    assert_eq!(report.evidence.target_part.as_deref(), Some("GD32F303VE"));
    assert_eq!(report.evidence.source, "fake (FakeBackend)");
    assert_eq!(report.evidence.confidence, ep_core::Confidence::Medium);
    assert!(report
        .evidence
        .warnings
        .iter()
        .any(|warning| warning.contains("FakeBackend")));

    let value = serde_json::to_value(&report).unwrap();
    for key in [
        "session_id",
        "stop_id",
        "backend",
        "capabilities",
        "target",
        "checks",
        "evidence",
    ] {
        assert!(value.get(key).is_some(), "missing doctor field `{key}`");
    }
    assert!(value["evidence"].get("evidence_id").is_some());
    assert!(value["evidence"].get("timestamp").is_some());
    assert!(daemon.active_sessions().is_empty());

    // M1 environment diagnostics are attached to every doctor report.
    assert!(report.environment.fake_available);
    assert!(report.environment.probe_rs.compiled);
    assert_eq!(
        report.environment.probe_rs.probe_rs_version,
        ep_probe::PROBE_RS_VERSION
    );
    assert_eq!(report.environment.probe_rs.count, 0);
    assert!(report.environment.probe_rs.warning.is_some());
    assert!(!report.environment.driver_guidance.winusb_auto_switch);
    assert!(!report
        .environment
        .driver_guidance
        .jlink_official_driver_policy
        .is_empty());
    if !report.environment.jlink_gdb_server.found {
        assert!(report
            .environment
            .jlink_gdb_server
            .install_hint
            .contains("JLinkGDBServerCL"));
    }
    if !report.environment.openocd.found {
        assert!(report
            .environment
            .openocd
            .install_hint
            .contains("EMBEDPILOT_OPENOCD"));
    }
    assert!(report
        .environment
        .safety_policy_defaults
        .l2
        .contains("--confirm"));
    assert!(report
        .environment
        .safety_policy_defaults
        .l3
        .contains("--confirm-flash"));
    assert!(report
        .environment
        .safety_policy_defaults
        .l4
        .contains("禁用"));
    assert!(value.get("environment").is_some());
}

#[test]
fn doctor_auto_and_probe_rs_are_environment_only_without_hardware() {
    let mut daemon = empty_daemon();
    for kind in [BackendKind::Auto, BackendKind::ProbeRs] {
        let report = daemon
            .doctor(kind, &CallOptions::default())
            .unwrap_or_else(|err| panic!("{kind:?} doctor should be env-only: {err}"));
        assert_eq!(report.stop_id.get(), 0);
        assert!(report.environment.fake_available);
        assert!(report.environment.probe_rs.compiled);
        assert_eq!(report.environment.probe_rs.count, 0);
        for check_name in [
            "fake_backend",
            "probe_rs_backend",
            "jlink_gdb_server_binary",
            "jlink_exe_binary",
            "openocd_binary",
            "driver_policy",
            "safety_policy",
        ] {
            assert!(
                report.checks.iter().any(|check| check.name == check_name),
                "{kind:?} doctor missing check `{check_name}`"
            );
        }
        // doctor never opens a session or holds a lease.
        assert!(daemon.active_sessions().is_empty());
        assert!(daemon.active_leases().is_empty());
    }
}

#[test]
fn doctor_explicit_jlink_and_openocd_report_tool_not_found_or_succeed() {
    let mut daemon = empty_daemon();
    for (kind, env_key) in [
        (BackendKind::JLinkGdbServer, "EMBEDPILOT_JLINK_GDB_SERVER"),
        (BackendKind::OpenOcd, "EMBEDPILOT_OPENOCD"),
    ] {
        match daemon.doctor(kind, &CallOptions::default()) {
            Ok(report) => {
                assert_eq!(report.backend.kind, kind);
            }
            Err(err) => {
                assert_eq!(err.code, "TOOL_NOT_FOUND", "{kind:?}: {err}");
                assert_eq!(err.category, ErrorCategory::Probe);
                assert_eq!(err.exit_code().as_i32(), 2);
                assert!(!err.retryable);
                assert!(err.next_action.contains(env_key), "{err}");
            }
        }
    }
}

#[test]
fn doctor_jlink_probe_open_is_default_off_and_reports_structured_fast_failure() {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "embedpilot-doctor-probe-open-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::create_dir_all(&dir);
    let marker: PathBuf = dir.join("launched.marker");
    let script = dir.join(if cfg!(windows) {
        "FakeJLinkGDBServerCL.cmd"
    } else {
        "fake-jlink-gdbserver.sh"
    });
    #[cfg(windows)]
    {
        fs::write(
            &script,
            format!(
                "@echo launched > \"{}\"\r\n@echo Could not select J-Link with specified S/N (69745445). 1>&2\r\n@exit /b 1\r\n",
                marker.display()
            ),
        )
        .unwrap();
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::write(
            &script,
            format!(
                "#!/bin/sh\necho launched > '{}'\necho 'Could not select J-Link with specified S/N (69745445).' >&2\nexit 1\n",
                marker.display()
            ),
        )
        .unwrap();
        let mut perms = fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script, perms).unwrap();
    }
    let config = JLinkConfig {
        gdb_server_path: Some(script),
        log_dir: dir.join("logs"),
        ready_timeout: Duration::from_secs(2),
        rsp_timeout: Duration::from_secs(2),
        ..JLinkConfig::default()
    };
    let mut registry = BackendRegistry::new();
    registry.register(Box::new(FakeBackendFactory::new()));
    registry.register(Box::new(JLinkGdbServerFactory::with_config(config)));
    let mut daemon = Daemon::with_registry(registry).with_enumerator(Arc::new(MockEnumerator {
        probes: vec![],
        warning: Some("mock 枚举：0 个探针（测试）".to_owned()),
    }));

    // Default doctor (no --probe-open) must not launch the GDB server script.
    let report = daemon
        .doctor(BackendKind::Auto, &CallOptions::default())
        .expect("auto doctor should be environment-only");
    assert!(
        !marker.exists(),
        "default doctor must not start GDB server / open USB"
    );
    assert!(report
        .checks
        .iter()
        .any(|check| check.name == "jlink_gdb_server_binary"));

    for backend in [BackendKind::JLinkGdbServer, BackendKind::Auto] {
        let opts = CallOptions::default()
            .probe(Some("jlink:000069745445".to_owned()))
            .timeout(Duration::from_secs(2))
            .probe_open(true);
        let err = daemon
            .doctor(backend, &opts)
            .expect_err("fake J-Link fast-exit must return structured error");
        assert_eq!(err.code, "PROBE_NOT_FOUND", "backend={backend:?} err={err}");
        assert_eq!(err.category, ErrorCategory::Probe);
        assert_eq!(err.exit_code().as_i32(), 2);
        assert!(err.retryable);
        assert!(
            err.message
                .contains("Could not select J-Link with specified S/N (69745445)."),
            "{}",
            err.message
        );
        assert!(
            err.message.contains("阶段 = 连接 J-Link USB 探针"),
            "{}",
            err.message
        );
        assert!(err.next_action.contains("doctor"), "{}", err.next_action);
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn connect_creates_session_and_single_owner_lease() {
    let mut daemon = empty_daemon();
    let opts = opts_with_session("sess-a");
    let report = daemon.connect(BackendKind::Fake, &opts).unwrap();
    assert_eq!(report.session_id, SessionId::new("sess-a"));
    assert_eq!(report.stop_id.get(), 1);
    assert_eq!(report.target.part, "GD32F303VE");
    assert_eq!(report.probe_serial.as_deref(), Some("FAKE-GD32F303VE-0001"));
    assert_eq!(report.lease.session_id, SessionId::new("sess-a"));
    assert!(report.lease.probe_key.starts_with("fake:"));
    assert_eq!(daemon.active_sessions(), vec![SessionId::new("sess-a")]);

    // Reconnecting the same session renews the lease without a second generation.
    let again = daemon.connect(BackendKind::Fake, &opts).unwrap();
    assert_eq!(again.stop_id.get(), 1);
    assert_eq!(again.lease.lease_id, report.lease.lease_id);

    // A second session cannot steal the probe (single owner + lease).
    let err = daemon
        .connect(BackendKind::Fake, &opts_with_session("sess-b"))
        .expect_err("probe is busy");
    assert_eq!(err.code, "PROBE_BUSY");
    assert_eq!(err.category, ErrorCategory::Probe);
    assert!(err.retryable);
    assert_eq!(daemon.active_sessions(), vec![SessionId::new("sess-a")]);
}

#[test]
fn halt_resume_step_reset_and_state_flow() {
    let mut daemon = empty_daemon();
    let opts = opts_with_session("sess-ctl");
    daemon.connect(BackendKind::Fake, &opts).unwrap();

    // Connect leaves the target halted at the reset vector.
    let state = daemon.state(BackendKind::Fake, &opts).unwrap();
    assert_eq!(state.state, TargetRunState::Halted);
    assert_eq!(state.stop_id.get(), 1);
    assert_eq!(state.stop_reason, Some(StopReason::Connect));
    let regs = state.registers.unwrap();
    assert_eq!(regs.pc, 0x0800_0400);
    assert_eq!(regs.msp, 0x2001_0000);

    let halt = daemon.halt(BackendKind::Fake, &opts).unwrap();
    assert_eq!(halt.stop_id.get(), 1);
    assert_eq!(halt.pc, Some(0x0800_0400));

    let run = daemon.resume(BackendKind::Fake, &opts).unwrap();
    assert_eq!(run.state, TargetRunState::Running);
    assert_eq!(run.stop_id.get(), 1);
    let state = daemon.state(BackendKind::Fake, &opts).unwrap();
    assert_eq!(state.state, TargetRunState::Running);
    assert!(state.registers.is_none());
    assert!(state.fault_registers.is_none());

    let halt = daemon.halt(BackendKind::Fake, &opts).unwrap();
    assert_eq!(halt.stop_id.get(), 2);
    assert_eq!(halt.stop_reason, Some(StopReason::HaltRequested));

    let step = daemon.step(BackendKind::Fake, 2, &opts).unwrap();
    assert_eq!(step.stop_id.get(), 4);
    assert_eq!(step.pc, Some(0x0800_0404));
    assert_eq!(step.stop_reason, Some(StopReason::Step));

    let reset = daemon.reset(BackendKind::Fake, &opts).unwrap();
    assert_eq!(reset.stop_id.get(), 5);
    assert_eq!(reset.pc, Some(0x0800_0400));
    assert_eq!(reset.stop_reason, Some(StopReason::Reset));

    let state = daemon.state(BackendKind::Fake, &opts).unwrap();
    assert_eq!(state.stop_id.get(), 5);
    assert_eq!(state.registers.unwrap().pc, 0x0800_0400);

    // Step count 0 is a usage error.
    let err = daemon.step(BackendKind::Fake, 0, &opts).unwrap_err();
    assert_eq!(err.code, "INVALID_ARGUMENT");
    assert_eq!(err.exit_code().as_i32(), 1);
}

#[test]
fn timeout_zero_and_simulated_latency_return_timeout_exit_3() {
    let mut daemon = empty_daemon();
    let zero = CallOptions::with_timeout_secs(0).session(Some(SessionId::new("sess-zero")));
    let err = daemon.connect(BackendKind::Fake, &zero).unwrap_err();
    assert_eq!(err.code, "TIMEOUT");
    assert_eq!(err.category, ErrorCategory::Timeout);
    assert_eq!(err.exit_code().as_i32(), 3);
    assert!(err.retryable);
    assert!(daemon.active_sessions().is_empty());

    let err = daemon.doctor(BackendKind::Fake, &zero).unwrap_err();
    assert_eq!(err.code, "TIMEOUT");

    // Simulated backend latency exceeding the timeout budget.
    let registry = {
        let mut registry = BackendRegistry::new();
        let config = FakeConfig {
            simulated_latency: Duration::from_millis(35),
            ..FakeConfig::default()
        };
        registry.register(Box::new(FakeBackendFactory::with_config(config)));
        registry
    };
    let mut slow = Daemon::with_registry(registry).with_enumerator(Arc::new(MockEnumerator {
        probes: vec![],
        warning: None,
    }));
    let connect = CallOptions::default()
        .session(Some(SessionId::new("sess-slow")))
        .timeout(Duration::from_millis(250));
    slow.connect(BackendKind::Fake, &connect).unwrap();

    let fast_timeout = connect.timeout(Duration::from_millis(5));
    let err = slow.halt(BackendKind::Fake, &fast_timeout).unwrap_err();
    assert_eq!(err.code, "TIMEOUT");
    assert_eq!(err.exit_code().as_i32(), 3);
}

#[test]
fn dry_run_plan_classifies_without_touching_target() {
    let daemon = empty_daemon();

    let ram_plan = daemon.plan(
        BackendKind::Fake,
        "write-mem",
        Action::WriteMemory {
            address: 0x2000_0000,
            length: 4,
        },
        None,
    );
    assert!(ram_plan.dry_run);
    assert_eq!(ram_plan.command, "write-mem");
    assert_eq!(ram_plan.safety.level, SafetyLevel::L2);
    assert_eq!(
        ram_plan.safety.decision,
        SafetyDecision::RequireConfirmation
    );
    assert!(ram_plan.safety.requires_confirmation);
    assert_eq!(ram_plan.target.as_ref().unwrap().part, "GD32F303VE");

    let flash_plan = daemon.plan(
        BackendKind::Fake,
        "write-mem",
        Action::WriteMemory {
            address: 0x0800_0000,
            length: 4,
        },
        None,
    );
    assert_eq!(flash_plan.safety.level, SafetyLevel::L3);
    assert_eq!(flash_plan.safety.decision, SafetyDecision::Deny);

    let erase_plan = daemon.plan(BackendKind::Fake, "erase", Action::ChipErase, None);
    assert_eq!(erase_plan.safety.level, SafetyLevel::L3);
    assert_eq!(erase_plan.safety.decision, SafetyDecision::Deny);

    let halt_plan = daemon.plan(BackendKind::Fake, "halt", Action::Halt, None);
    assert_eq!(halt_plan.safety.level, SafetyLevel::L1);
    assert_eq!(halt_plan.safety.decision, SafetyDecision::Allow);

    let escape_plan = daemon.plan(BackendKind::Fake, "raw-gdb", Action::RawGdbCommand, None);
    assert_eq!(escape_plan.safety.level, SafetyLevel::L4);
    assert_eq!(escape_plan.safety.decision, SafetyDecision::Deny);

    // A dry-run plan never opens a session or mutates target state.
    assert!(daemon.active_sessions().is_empty());

    let json = serde_json::to_value(&ram_plan).unwrap();
    assert_eq!(json["dry_run"], true);
    assert_eq!(json["action"]["kind"], "write_memory");
    assert_eq!(json["safety"]["level"], "L2");
    assert_eq!(json["safety"]["decision"], "requires_confirmation");
}

#[test]
fn write_memory_is_gated_by_safety_and_flash_writes_are_l3() {
    let mut daemon = empty_daemon();
    let opts = opts_with_session("sess-w");

    let err = daemon
        .write_memory(BackendKind::Fake, 0x2000_0100, &[1, 2, 3, 4], &opts)
        .unwrap_err();
    assert_eq!(err.code, "CONFIRMATION_REQUIRED");
    assert_eq!(err.category, ErrorCategory::Safety);
    assert_eq!(err.exit_code().as_i32(), 4);
    assert!(err.requires_confirmation);

    let err = daemon
        .write_memory(BackendKind::Fake, 0x0800_0000, &[1], &opts)
        .unwrap_err();
    assert_eq!(err.code, "MEMORY_OUT_OF_RANGE");
    assert_eq!(err.exit_code().as_i32(), 2);
    let err_oob = daemon
        .write_memory(
            BackendKind::Fake,
            0x0800_0000,
            &[1],
            &opts.clone().confirm_flash(true),
        )
        .unwrap_err();
    assert_eq!(err_oob.code, "MEMORY_OUT_OF_RANGE");
    assert_eq!(err_oob.exit_code().as_i32(), 2);

    let err = daemon
        .flash_program(
            BackendKind::Fake,
            "app.bin".to_owned(),
            0x0800_0000,
            1024,
            &opts,
        )
        .unwrap_err();
    assert_eq!(err.code, "SAFETY_DENIED");
    assert_eq!(err.exit_code().as_i32(), 4);

    let err = daemon
        .flash_erase(BackendKind::Fake, 0x0800_0000, 4096, &opts)
        .unwrap_err();
    assert_eq!(err.code, "SAFETY_DENIED");

    let err = daemon.chip_erase(BackendKind::Fake, &opts).unwrap_err();
    assert_eq!(err.code, "SAFETY_DENIED");
    assert!(daemon.active_sessions().is_empty());
}

#[test]
fn write_memory_allowed_policy_writes_and_verifies_readback() {
    let mut daemon = Daemon::with_policy(SafetyPolicy::allow_runtime_writes()).with_enumerator(
        Arc::new(MockEnumerator {
            probes: vec![],
            warning: None,
        }),
    );
    let opts = opts_with_session("sess-rw");
    daemon.connect(BackendKind::Fake, &opts).unwrap();

    let report = daemon
        .write_memory(
            BackendKind::Fake,
            0x2000_0200,
            &[0xDE, 0xAD, 0xBE, 0xEF],
            &opts,
        )
        .unwrap();
    assert_eq!(report.bytes_written, 4);
    assert!(report.verified);
    assert_eq!(report.address, 0x2000_0200);

    let read = daemon
        .read_memory(BackendKind::Fake, 0x2000_0200, 4, &opts)
        .unwrap();
    assert_eq!(read.data_hex.as_deref(), Some("deadbeef"));
    assert!(read.artifact.is_none());

    // Flash addresses are rejected by write-mem hard range gate even with confirm_flash (use flash command).
    let err = daemon
        .write_memory(
            BackendKind::Fake,
            0x0800_0800,
            &[0xAA],
            &opts.clone().confirm_flash(true),
        )
        .unwrap_err();
    assert_eq!(err.code, "MEMORY_OUT_OF_RANGE");
    assert_eq!(err.exit_code().as_i32(), 2);
}

#[test]
fn read_memory_large_results_are_offloaded_to_artifacts() {
    let dir = std::env::temp_dir().join(format!(
        "embedpilot-daemon-test-artifacts-{}",
        std::process::id()
    ));
    let mut daemon = Daemon::with_components(
        BackendRegistry::default(),
        ArtifactStore::new(dir.clone()),
        SafetyPolicy::allow_runtime_writes(),
    )
    .with_enumerator(Arc::new(MockEnumerator {
        probes: vec![],
        warning: None,
    }));
    let opts = opts_with_session("sess-art");
    daemon.connect(BackendKind::Fake, &opts).unwrap();

    let payload: Vec<u8> = (0..512).map(|i| (i % 251) as u8).collect();
    daemon
        .write_memory(BackendKind::Fake, 0x2000_1000, &payload, &opts)
        .unwrap();

    let large = daemon
        .read_memory(BackendKind::Fake, 0x2000_1000, payload.len(), &opts)
        .unwrap();
    assert!(large.data_hex.is_none());
    let artifact = large
        .artifact
        .as_ref()
        .expect("large read must be an artifact");
    assert!(artifact.summary.contains("512 bytes"));
    assert!(artifact.artifact_id.as_str().starts_with("art-"));
    assert_eq!(std::fs::read(&artifact.file).unwrap(), payload);
    assert!(std::path::Path::new(&artifact.file).starts_with(&dir));

    // Evidence carries the artifact reference triple, not inline bytes.
    let evidence_json = serde_json::to_value(&large.evidence).unwrap();
    assert!(evidence_json["data"].get("summary").is_some());
    assert!(evidence_json["data"].get("file").is_some());
    assert!(evidence_json["data"].get("artifact_id").is_some());
    assert_eq!(evidence_json["data"].as_object().unwrap().len(), 3);

    // Small reads stay inline as hex.
    let small = daemon
        .read_memory(BackendKind::Fake, 0x2000_1000, 4, &opts)
        .unwrap();
    assert_eq!(small.data_hex.as_deref(), Some("00010203"));
    assert!(small.artifact.is_none());

    // Out-of-range reads are structured target errors (exit 2).
    let err = daemon
        .read_memory(BackendKind::Fake, 0x2001_0000, 4, &opts)
        .unwrap_err();
    assert_eq!(err.code, "MEMORY_OUT_OF_RANGE");
    assert_eq!(err.category, ErrorCategory::Target);
    assert_eq!(err.exit_code().as_i32(), 2);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn breakpoint_commands_route_through_facade() {
    let mut daemon = empty_daemon();
    let opts = opts_with_session("sess-bp");
    daemon.connect(BackendKind::Fake, &opts).unwrap();

    let set = daemon
        .set_breakpoint(BackendKind::Fake, 0x0800_0411, &opts)
        .unwrap();
    assert_eq!(set.breakpoint.address, 0x0800_0410);
    assert_eq!(set.breakpoint.index, 0);
    assert_eq!(set.breakpoints, vec![0x0800_0410]);

    let list = daemon.list_breakpoints(BackendKind::Fake, &opts).unwrap();
    assert_eq!(list.breakpoints, vec![0x0800_0410]);
    let state = daemon.state(BackendKind::Fake, &opts).unwrap();
    assert_eq!(state.breakpoints, vec![0x0800_0410]);

    let clear = daemon
        .clear_breakpoint(BackendKind::Fake, 0x0800_0410, &opts)
        .unwrap();
    assert!(clear.breakpoints.is_empty());
    let list = daemon.list_breakpoints(BackendKind::Fake, &opts).unwrap();
    assert!(list.breakpoints.is_empty());

    let err = daemon
        .clear_breakpoint(BackendKind::Fake, 0x0800_0410, &opts)
        .unwrap_err();
    assert_eq!(err.code, "BREAKPOINT_NOT_FOUND");
}

#[test]
fn diagnose_reports_raw_fault_state_and_requires_halted_target() {
    let mut daemon = empty_daemon();
    let opts = opts_with_session("sess-diag");
    daemon.connect(BackendKind::Fake, &opts).unwrap();

    let report = daemon.diagnose(BackendKind::Fake, &opts).unwrap();
    assert!(!report.fault_detected);
    assert!(!report.active_fault);
    assert_eq!(report.run_state, TargetRunState::Halted);
    assert_eq!(report.fault_registers.cfsr, 0);
    assert!(report.exception_frame.is_none());
    assert_eq!(report.pc, Some(0x0800_0400));
    assert_eq!(report.stop_id.get(), 1);
    assert!(report.note.contains("未检测到活动故障"));
    let diagnosis = report.diagnosis.as_ref().unwrap();
    assert!(!diagnosis.active_fault);
    assert!(diagnosis.hypotheses.is_empty());
    let evidence_json = serde_json::to_value(&report.evidence).unwrap();
    assert_eq!(evidence_json["data"]["fault_detected"], false);
    assert_eq!(evidence_json["data"]["exception_frame_present"], false);

    daemon.resume(BackendKind::Fake, &opts).unwrap();
    let err = daemon.diagnose(BackendKind::Fake, &opts).unwrap_err();
    assert_eq!(err.code, "TARGET_RUNNING");
    assert_eq!(err.category, ErrorCategory::Target);
}

#[test]
fn disconnect_releases_lease_and_session() {
    let mut daemon = empty_daemon();
    let opts = opts_with_session("sess-d");
    daemon.connect(BackendKind::Fake, &opts).unwrap();
    assert_eq!(daemon.active_sessions(), vec![SessionId::new("sess-d")]);

    let report = daemon.disconnect(BackendKind::Fake, &opts).unwrap();
    assert!(report.disconnected);
    assert_eq!(report.session_id, SessionId::new("sess-d"));
    assert!(daemon.active_sessions().is_empty());

    // Lease was released, so a new session can connect to the same fake probe.
    let next = daemon
        .connect(BackendKind::Fake, &opts_with_session("sess-d2"))
        .unwrap();
    assert_eq!(next.session_id, SessionId::new("sess-d2"));
}

#[test]
fn single_shot_fake_commands_materialize_ephemeral_session() {
    // With --backend fake, an invocation without a prior connect still works
    // and materializes a session in the daemon.
    let mut daemon = empty_daemon();
    let opts = CallOptions::default().session(Some(SessionId::new("sess-ephemeral")));
    let state = daemon.state(BackendKind::Fake, &opts).unwrap();
    assert_eq!(state.session_id, SessionId::new("sess-ephemeral"));
    assert_eq!(state.stop_id.get(), 1);
    assert_eq!(
        daemon.active_sessions(),
        vec![SessionId::new("sess-ephemeral")]
    );

    let mut daemon = empty_daemon();
    let step = daemon
        .step(BackendKind::Fake, 1, &CallOptions::default())
        .unwrap();
    assert_eq!(step.stop_id.get(), 2);
    assert_eq!(step.pc, Some(0x0800_0402));

    // Without a fake session, real backends report NOT_CONNECTED (exit 2).
    let mut daemon = empty_daemon();
    for kind in [
        BackendKind::Auto,
        BackendKind::ProbeRs,
        BackendKind::JLinkGdbServer,
        BackendKind::OpenOcd,
    ] {
        let err = daemon
            .state(kind, &CallOptions::default())
            .expect_err("real backends require a connected session");
        assert_eq!(err.code, "NOT_CONNECTED");
        assert_eq!(err.exit_code().as_i32(), 2);
    }
}

#[test]
fn unimplemented_feature_errors_keep_stable_contract() {
    let daemon = empty_daemon();
    let err = daemon.feature_unimplemented("rtt read", "M3");
    assert_eq!(err.code, "BACKEND_UNIMPLEMENTED");
    assert_eq!(err.category, ErrorCategory::Probe);
    assert_eq!(err.exit_code().as_i32(), 2);
    assert!(err.next_action.contains("M3"));
    assert!(!err.message.is_empty());
}

#[test]
fn m1_confirm_flags_gate_l2_and_l3_flash_paths() {
    let dir = std::env::temp_dir().join(format!(
        "embedpilot-daemon-flash-{}-{}",
        std::process::id(),
        ep_core::time::now_unix_ms()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let firmware_path = dir.join("app.bin");
    let firmware = vec![0xDE, 0xAD, 0xBE, 0xEF];
    std::fs::write(&firmware_path, &firmware).unwrap();
    let firmware_display = firmware_path.display().to_string();

    let mut daemon = empty_daemon();
    let base = opts_with_session("sess-confirm");
    let connected = daemon.connect(BackendKind::Fake, &base).unwrap();
    assert_eq!(connected.stop_id.get(), 1);

    // L2 RAM write: denied without --confirm, allowed with --confirm.
    let err = daemon
        .write_memory(BackendKind::Fake, 0x2000_0100, &[1, 2, 3, 4], &base)
        .unwrap_err();
    assert_eq!(err.code, "CONFIRMATION_REQUIRED");
    assert_eq!(err.exit_code().as_i32(), 4);

    let confirm_only = base.clone().confirm(true);
    let written = daemon
        .write_memory(BackendKind::Fake, 0x2000_0100, &[1, 2, 3, 4], &confirm_only)
        .unwrap();
    assert!(written.verified);
    assert_eq!(written.bytes_written, 4);
    let readback = daemon
        .read_memory(BackendKind::Fake, 0x2000_0100, 4, &base)
        .unwrap();
    assert_eq!(readback.data_hex.as_deref(), Some("01020304"));

    // write-mem to Flash is rejected by hard RAM/periph window gate even with --confirm-flash.
    let confirm_flash = base.clone().confirm_flash(true);
    let err = daemon
        .write_memory(BackendKind::Fake, 0x0800_0100, &[0xAA], &confirm_only)
        .unwrap_err();
    assert_eq!(err.code, "MEMORY_OUT_OF_RANGE");
    let err2 = daemon
        .write_memory(BackendKind::Fake, 0x0800_0100, &[0xAA], &confirm_flash)
        .unwrap_err();
    assert_eq!(err2.code, "MEMORY_OUT_OF_RANGE");
    assert_eq!(err2.exit_code().as_i32(), 2);

    // Missing firmware file is a usage error (exit 1) after safety gate passes.
    let missing_path = dir.join("missing.bin").display().to_string();
    let err = daemon
        .flash_program(
            BackendKind::Fake,
            missing_path,
            0x0800_2000,
            0,
            &confirm_flash,
        )
        .unwrap_err();
    assert_eq!(err.code, "INVALID_ARGUMENT");
    assert_eq!(err.exit_code().as_i32(), 1);

    // Still denied without --confirm-flash.
    let err = daemon
        .flash_program(
            BackendKind::Fake,
            firmware_display.clone(),
            0x0800_2000,
            firmware.len() as u32,
            &base,
        )
        .unwrap_err();
    assert_eq!(err.code, "SAFETY_DENIED");
    assert_eq!(err.exit_code().as_i32(), 4);

    let report = daemon
        .flash_program(
            BackendKind::Fake,
            firmware_display.clone(),
            0x0800_2000,
            firmware.len() as u32,
            &confirm_flash,
        )
        .unwrap();
    assert_eq!(report.bytes_written, firmware.len());
    assert!(report.verified);
    assert_eq!(report.address, 0x0800_2000);
    assert_eq!(report.stop_id.get(), connected.stop_id.get() + 1);
    assert_eq!(
        daemon
            .read_memory(BackendKind::Fake, 0x0800_2000, firmware.len(), &base)
            .unwrap()
            .data_hex
            .as_deref(),
        Some("deadbeef")
    );

    let erase = daemon
        .flash_erase(BackendKind::Fake, 0x0800_2000, 4, &confirm_flash)
        .unwrap();
    assert!(erase.verified);
    assert!(!erase.chip_erase);
    assert_eq!(
        daemon
            .read_memory(BackendKind::Fake, 0x0800_2000, 4, &base)
            .unwrap()
            .data_hex
            .as_deref(),
        Some("ffffffff")
    );
    let erase_denied = daemon
        .flash_erase(BackendKind::Fake, 0x0800_2000, 4, &base)
        .unwrap_err();
    assert_eq!(erase_denied.code, "SAFETY_DENIED");

    let chip_only_flash = daemon
        .chip_erase(BackendKind::Fake, &confirm_flash)
        .unwrap_err();
    assert_eq!(chip_only_flash.exit_code().as_i32(), 4);
    assert!(chip_only_flash.requires_confirmation);
    let confirm_both = confirm_flash.clone().confirm_chip_erase(true);
    let chip = daemon.chip_erase(BackendKind::Fake, &confirm_both).unwrap();
    assert!(chip.verified);
    assert!(chip.chip_erase);
    assert_eq!(
        daemon
            .read_memory(BackendKind::Fake, 0x0800_0100, 1, &base)
            .unwrap()
            .data_hex
            .as_deref(),
        Some("ff")
    );
    let chip_denied = daemon.chip_erase(BackendKind::Fake, &base).unwrap_err();
    assert_eq!(chip_denied.code, "SAFETY_DENIED");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn lease_is_renewed_per_operation_and_probes_are_isolated_by_serial() {
    let mut daemon = empty_daemon();
    let opts = opts_with_session("sess-lease");
    let connected = daemon.connect(BackendKind::Fake, &opts).unwrap();
    let first_expiry = connected.lease.expires_at_ms;
    assert_eq!(daemon.active_leases().len(), 1);

    std::thread::sleep(Duration::from_millis(5));
    daemon.state(BackendKind::Fake, &opts).unwrap();
    let leases = daemon.active_leases();
    assert_eq!(leases.len(), 1);
    assert_eq!(leases[0].lease_id, connected.lease.lease_id);
    assert!(leases[0].expires_at_ms >= first_expiry);

    // Same probe, different session -> PROBE_BUSY (exit 2, retryable).
    let busy = daemon
        .connect(BackendKind::Fake, &opts_with_session("sess-lease-2"))
        .unwrap_err();
    assert_eq!(busy.code, "PROBE_BUSY");
    assert_eq!(busy.category, ErrorCategory::Probe);
    assert!(busy.retryable);
    assert_eq!(busy.exit_code().as_i32(), 2);
    assert!(!busy.next_action.is_empty());

    // Different probe serial can run concurrently.
    let other_opts = CallOptions::default()
        .session(Some(SessionId::new("sess-lease-other")))
        .probe(Some("FAKE-SN-OTHER".to_owned()));
    let other = daemon.connect(BackendKind::Fake, &other_opts).unwrap();
    assert_eq!(other.probe_serial.as_deref(), Some("FAKE-SN-OTHER"));
    assert_eq!(daemon.active_leases().len(), 2);

    // Explicit disconnect releases the lease so another session can take over.
    daemon.disconnect(BackendKind::Fake, &opts).unwrap();
    assert!(daemon
        .active_sessions()
        .iter()
        .all(|id| id.as_str() != "sess-lease"));
    let takeover = daemon
        .connect(BackendKind::Fake, &opts_with_session("sess-lease-3"))
        .unwrap();
    assert_eq!(takeover.session_id, SessionId::new("sess-lease-3"));

    daemon.shutdown();
    assert!(daemon.active_sessions().is_empty());
    assert!(daemon.active_leases().is_empty());
}

#[test]
fn auto_routing_selects_backend_by_enumeration_and_selector() {
    // CMSIS-DAP v2 -> probe-rs.
    let mut cmsis_daemon = routing_daemon(vec![cmsisdap_probe("CMSIS-1", 2)]);
    let report = cmsis_daemon
        .connect(BackendKind::Auto, &opts_with_session("sess-auto-cmsis"))
        .unwrap();
    assert_eq!(report.backend.kind, BackendKind::ProbeRs);
    assert!(report.lease.probe_key.starts_with("probe-rs:"));

    // J-Link -> jlink-gdb-server.
    let mut jlink_daemon = routing_daemon(vec![jlink_probe("JL-1")]);
    let report = jlink_daemon
        .connect(BackendKind::Auto, &opts_with_session("sess-auto-jlink"))
        .unwrap();
    assert_eq!(report.backend.kind, BackendKind::JLinkGdbServer);
    assert!(report.lease.probe_key.starts_with("jlink-gdb-server:"));

    // ST-Link -> openocd fallback.
    let mut stlink_daemon = routing_daemon(vec![stlink_probe("ST-1")]);
    let report = stlink_daemon
        .connect(BackendKind::Auto, &opts_with_session("sess-auto-stlink"))
        .unwrap();
    assert_eq!(report.backend.kind, BackendKind::OpenOcd);
    assert!(report.lease.probe_key.starts_with("openocd:"));

    // Prefix selector routes even with empty enumeration.
    let mut prefix_daemon = routing_daemon(vec![]);
    let opts = CallOptions::default()
        .session(Some(SessionId::new("sess-auto-prefix")))
        .probe(Some("jlink:JL-9".to_owned()));
    let report = prefix_daemon.connect(BackendKind::Auto, &opts).unwrap();
    assert_eq!(report.backend.kind, BackendKind::JLinkGdbServer);

    // Zero enumerated probes -> PROBE_NOT_FOUND (exit 2, retryable).
    let mut empty_daemon = routing_daemon(vec![]);
    let err = empty_daemon
        .connect(BackendKind::Auto, &opts_with_session("sess-auto-empty"))
        .unwrap_err();
    assert_eq!(err.code, "PROBE_NOT_FOUND");
    assert_eq!(err.category, ErrorCategory::Probe);
    assert!(err.retryable);
    assert_eq!(err.exit_code().as_i32(), 2);
    assert!(err.next_action.contains("--backend"));
    assert!(empty_daemon.active_sessions().is_empty());
}

#[test]
fn probe_rs_rejects_jlink_with_driver_mismatch_guidance() {
    let mut daemon = routing_daemon(vec![jlink_probe("JL-1")]);
    let opts = CallOptions::default()
        .session(Some(SessionId::new("sess-mismatch")))
        .probe(Some("jlink:JL-1".to_owned()));
    let err = daemon.connect(BackendKind::ProbeRs, &opts).unwrap_err();
    assert_eq!(err.code, "DRIVER_MISMATCH");
    assert_eq!(err.category, ErrorCategory::Probe);
    assert_eq!(err.exit_code().as_i32(), 2);
    assert!(!err.retryable);
    assert!(err.next_action.contains("jlink-gdb-server"));
    assert!(!err.next_action.contains("WinUSB") || err.next_action.contains("绝不自动切换"));
    assert!(daemon.active_sessions().is_empty());
}
