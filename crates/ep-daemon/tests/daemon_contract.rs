use std::time::Duration;

use ep_core::{BackendKind, ErrorCategory, ExitCode, SessionId, StopReason, TargetRunState};
use ep_daemon::{
    Action, ArtifactStore, CallOptions, Daemon, SafetyDecision, SafetyLevel, SafetyPolicy,
};
use ep_probe::{BackendRegistry, FakeBackendFactory, FakeConfig};

fn opts_with_session(id: &str) -> CallOptions {
    CallOptions::default().session(Some(SessionId::new(id)))
}

#[test]
fn doctor_fake_succeeds_with_capabilities_target_and_evidence() {
    let mut daemon = Daemon::new();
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
}

#[test]
fn doctor_rejects_unimplemented_backends_with_structured_error() {
    let mut daemon = Daemon::new();
    for kind in [
        BackendKind::Auto,
        BackendKind::ProbeRs,
        BackendKind::OpenOcd,
    ] {
        let err = daemon
            .doctor(kind, &CallOptions::default())
            .expect_err("backend should be unimplemented");
        assert_eq!(err.code, "BACKEND_UNIMPLEMENTED");
        assert_eq!(err.category, ErrorCategory::Probe);
        assert_eq!(err.exit_code(), ExitCode::ProbeOrTarget);
        assert_eq!(err.exit_code().as_i32(), 2);
        assert!(!err.retryable);
        assert!(!err.requires_confirmation);
        assert!(err.next_action.contains("--backend fake"));
    }
}

#[test]
fn connect_creates_session_and_single_owner_lease() {
    let mut daemon = Daemon::new();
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
    let mut daemon = Daemon::new();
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
    let mut daemon = Daemon::new();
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
    let mut slow = Daemon::with_registry(registry);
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
    let daemon = Daemon::new();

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
    let mut daemon = Daemon::new();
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
    assert_eq!(err.code, "SAFETY_DENIED");
    assert_eq!(err.exit_code().as_i32(), 4);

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
    let mut daemon = Daemon::with_policy(SafetyPolicy::allow_runtime_writes());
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

    // Flash addresses remain L3 even with runtime-write policy.
    let err = daemon
        .write_memory(BackendKind::Fake, 0x0800_0800, &[0xAA], &opts)
        .unwrap_err();
    assert_eq!(err.code, "SAFETY_DENIED");
    assert_eq!(err.exit_code().as_i32(), 4);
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
    );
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
    let mut daemon = Daemon::new();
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
    let mut daemon = Daemon::new();
    let opts = opts_with_session("sess-diag");
    daemon.connect(BackendKind::Fake, &opts).unwrap();

    let report = daemon.diagnose(BackendKind::Fake, &opts).unwrap();
    assert!(!report.fault_detected);
    assert_eq!(report.fault_registers.cfsr, 0);
    assert!(report.exception_frame.is_none());
    assert_eq!(report.pc, Some(0x0800_0400));
    assert_eq!(report.stop_id.get(), 1);
    assert!(report.note.contains("M2"));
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
    let mut daemon = Daemon::new();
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
    // With --backend fake, an M0 CLI invocation without a prior connect still works.
    let mut daemon = Daemon::new();
    let opts = CallOptions::default().session(Some(SessionId::new("sess-ephemeral")));
    let state = daemon.state(BackendKind::Fake, &opts).unwrap();
    assert_eq!(state.session_id, SessionId::new("sess-ephemeral"));
    assert_eq!(state.stop_id.get(), 1);
    assert_eq!(
        daemon.active_sessions(),
        vec![SessionId::new("sess-ephemeral")]
    );

    let mut daemon = Daemon::new();
    let step = daemon
        .step(BackendKind::Fake, 1, &CallOptions::default())
        .unwrap();
    assert_eq!(step.stop_id.get(), 2);
    assert_eq!(step.pc, Some(0x0800_0402));

    // Without fake, read-only commands fail with BACKEND_UNIMPLEMENTED (exit 2).
    let mut daemon = Daemon::new();
    for kind in [
        BackendKind::Auto,
        BackendKind::ProbeRs,
        BackendKind::OpenOcd,
    ] {
        let err = daemon
            .state(kind, &CallOptions::default())
            .expect_err("real backends are not implemented in M0");
        assert_eq!(err.code, "BACKEND_UNIMPLEMENTED");
        assert_eq!(err.exit_code().as_i32(), 2);
    }
}

#[test]
fn unimplemented_feature_errors_keep_stable_contract() {
    let daemon = Daemon::new();
    let err = daemon.feature_unimplemented("rtt read", "M3");
    assert_eq!(err.code, "BACKEND_UNIMPLEMENTED");
    assert_eq!(err.category, ErrorCategory::Probe);
    assert_eq!(err.exit_code().as_i32(), 2);
    assert!(err.next_action.contains("M3"));
    assert!(!err.message.is_empty());
}
