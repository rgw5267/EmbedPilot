use std::time::Duration;

use ep_core::{BackendKind, ErrorCategory, ExitCode, StopReason, TargetRunState};
use ep_probe::fake::{FakeConfig, HardFaultInjection, DEFAULT_BREAKPOINT_LIMIT};
use ep_probe::{
    BackendFactory, BackendRegistry, FakeBackend, FakeBackendFactory, FirmwareFormat,
    FlashProgramRequest, ProbeBackend, ProbeSelector, SwoSource, TraceSource,
};

fn connected_fake() -> FakeBackend {
    let mut backend = FakeBackend::new();
    backend.connect().expect("connect");
    backend
}

#[test]
fn default_target_is_gd32f303ve_with_vector_table() {
    let mut backend = FakeBackend::new();
    let target = backend.target_info().unwrap();
    assert_eq!(target.part, "GD32F303VE");
    assert_eq!(target.flash_base, 0x0800_0000);
    assert_eq!(target.flash_size, 512 * 1024);
    assert_eq!(target.ram_base, 0x2000_0000);
    assert_eq!(target.ram_size, 64 * 1024);

    backend.connect().unwrap();
    let vectors = backend.read_memory(0x0800_0000, 16).unwrap();
    let initial_sp = u32::from_le_bytes(vectors[0..4].try_into().unwrap());
    let reset_vec = u32::from_le_bytes(vectors[4..8].try_into().unwrap());
    let hardfault_vec = u32::from_le_bytes(vectors[12..16].try_into().unwrap());
    assert_eq!(initial_sp, 0x2001_0000);
    assert_eq!(reset_vec, 0x0800_0401); // Reset_Handler | Thumb bit
    assert_eq!(hardfault_vec, 0x0800_0501);
}

#[test]
fn connect_halts_at_reset_vector_and_reports_capabilities() {
    let mut backend = FakeBackend::new();
    let caps = backend.capabilities();
    assert!(caps.swd);
    assert!(caps.halt_resume);
    assert!(caps.memory_access);
    assert!(caps.core_registers);
    assert_eq!(caps.hardware_breakpoints, 6);
    assert!(!caps.trace.swo_itm);
    assert!(!caps.trace.etm_stream);
    assert!(caps.trace.rtt_hostside);
    assert_eq!(caps.vtref_mv, Some(3300));
    assert_eq!(caps.swd_frequency_hz, Some(4_000_000));

    let info = backend.connect().unwrap();
    assert_eq!(info.target.part, "GD32F303VE");
    assert_eq!(info.stop.stop_id.get(), 1);
    assert_eq!(info.stop.reason, StopReason::Connect);
    assert_eq!(info.stop.pc, 0x0800_0400);
    assert_eq!(backend.run_state(), TargetRunState::Halted);
    assert_eq!(backend.current_stop_id().get(), 1);

    // Connect is idempotent and does not bump stop_id again.
    let info_again = backend.connect().unwrap();
    assert_eq!(info_again.stop.stop_id.get(), 1);

    let regs = backend.read_core_registers().unwrap();
    assert_eq!(regs.pc, 0x0800_0400);
    assert_eq!(regs.msp, 0x2001_0000);
    assert_eq!(regs.sp, 0x2001_0000);
    assert_eq!(regs.xpsr, 0x0100_0000);
}

#[test]
fn operations_require_connection() {
    let mut backend = FakeBackend::new();
    let err = backend.halt().unwrap_err();
    assert_eq!(err.code, "NOT_CONNECTED");
    assert_eq!(err.exit_code(), ExitCode::ProbeOrTarget);
    let err = backend.read_memory(0x2000_0000, 4).unwrap_err();
    assert_eq!(err.code, "NOT_CONNECTED");

    // Disconnect is idempotent.
    backend.disconnect().unwrap();
    backend.connect().unwrap();
    backend.disconnect().unwrap();
    backend.disconnect().unwrap();
    assert!(backend.read_memory(0x2000_0000, 4).is_err());
}

#[test]
fn memory_roundtrip_and_boundary_rejections() {
    let mut backend = connected_fake();

    // RAM write/read.
    backend
        .write_memory(0x2000_0100, &[0xDE, 0xAD, 0xBE, 0xEF])
        .unwrap();
    let data = backend.read_memory(0x2000_0100, 4).unwrap();
    assert_eq!(data, vec![0xDE, 0xAD, 0xBE, 0xEF]);

    // Flash write/read.
    backend.write_memory(0x0800_1000, &[1, 2, 3]).unwrap();
    assert_eq!(backend.read_memory(0x0800_1000, 3).unwrap(), vec![1, 2, 3]);

    // Exact last byte of each region is valid.
    backend.write_memory(0x2000_FFFF, &[0xAA]).unwrap();
    assert_eq!(backend.read_memory(0x2000_FFFF, 1).unwrap(), vec![0xAA]);
    backend.write_memory(0x0807_FFFF, &[0x55]).unwrap();
    assert_eq!(backend.read_memory(0x0807_FFFF, 1).unwrap(), vec![0x55]);

    // Empty read at mapped addresses is allowed; returns empty bytes.
    assert!(backend.read_memory(0x2000_0000, 0).unwrap().is_empty());

    // Just past SRAM is rejected for both read and write.
    let err = backend.read_memory(0x2001_0000, 4).unwrap_err();
    assert_eq!(err.code, "MEMORY_OUT_OF_RANGE");
    assert_eq!(err.category, ErrorCategory::Target);
    assert_eq!(err.exit_code(), ExitCode::ProbeOrTarget);
    assert!(!err.retryable);
    assert!(!err.next_action.is_empty());
    let err = backend.write_memory(0x2001_0000, &[0]).unwrap_err();
    assert_eq!(err.code, "MEMORY_OUT_OF_RANGE");

    // Crossing the end of SRAM is rejected.
    let err = backend.read_memory(0x2000_FFFC, 8).unwrap_err();
    assert_eq!(err.code, "MEMORY_OUT_OF_RANGE");

    // Flash region boundary.
    let err = backend.read_memory(0x0807_FFFC, 8).unwrap_err();
    assert_eq!(err.code, "MEMORY_OUT_OF_RANGE");
    let err = backend.read_memory(0x0807_FFFF, 2).unwrap_err();
    assert_eq!(err.code, "MEMORY_OUT_OF_RANGE");
    let err = backend.read_memory(0x07FF_FFFC, 8).unwrap_err();
    assert_eq!(err.code, "MEMORY_OUT_OF_RANGE");

    // Address outside any mapped region and arithmetic overflow.
    let err = backend.read_memory(0x3000_0000, 4).unwrap_err();
    assert_eq!(err.code, "MEMORY_OUT_OF_RANGE");
    let err = backend.read_memory(u32::MAX - 3, 16).unwrap_err();
    assert_eq!(err.code, "MEMORY_OUT_OF_RANGE");

    // Empty write at unmapped address is rejected.
    let err = backend.write_memory(0x3000_0000, &[]).unwrap_err();
    assert_eq!(err.code, "MEMORY_OUT_OF_RANGE");
}

#[test]
fn run_halt_and_step_update_state_and_stop_id() {
    let mut backend = connected_fake();
    assert_eq!(backend.current_stop_id(), 1.into());

    // Halt while already halted is idempotent (no new stop generation).
    let stop = backend.halt().unwrap();
    assert_eq!(stop.stop_id, 1.into());

    // Resume: target runs, stop_id unchanged, register reads are refused.
    backend.resume().unwrap();
    assert_eq!(backend.run_state(), TargetRunState::Running);
    assert_eq!(backend.current_stop_id(), 1.into());
    let err = backend.read_core_registers().unwrap_err();
    assert_eq!(err.code, "TARGET_RUNNING");
    let err = backend.step().unwrap_err();
    assert_eq!(err.code, "TARGET_RUNNING");

    // Resume is idempotent.
    backend.resume().unwrap();
    assert_eq!(backend.current_stop_id(), 1.into());

    // Halt enters a new stopped generation; PC is preserved.
    let stop = backend.halt().unwrap();
    assert_eq!(stop.stop_id, 2.into());
    assert_eq!(stop.reason, StopReason::HaltRequested);
    assert_eq!(stop.pc, 0x0800_0400);
    assert_eq!(backend.run_state(), TargetRunState::Halted);

    // Step advances PC by 2 (Thumb NOP at Reset_Handler) and bumps stop_id each time.
    let regs_before = backend.read_core_registers().unwrap();
    assert_eq!(regs_before.pc, 0x0800_0400);
    let stop1 = backend.step().unwrap();
    assert_eq!(stop1.stop_id, 3.into());
    assert_eq!(stop1.reason, StopReason::Step);
    assert_eq!(stop1.pc, 0x0800_0402);
    let stop2 = backend.step().unwrap();
    assert_eq!(stop2.stop_id, 4.into());
    assert_eq!(stop2.pc, 0x0800_0404);
    let regs_after = backend.read_core_registers().unwrap();
    assert_eq!(regs_after.pc, 0x0800_0404);

    // Halt again after resume bumps the generation once more.
    backend.resume().unwrap();
    let stop = backend.halt().unwrap();
    assert_eq!(stop.stop_id, 5.into());
    assert_eq!(stop.pc, 0x0800_0404);
}

#[test]
fn step_decodes_32bit_thumb_instruction() {
    let mut backend = connected_fake();
    // 0xF000 0xF800 is a 32-bit Thumb BL-like encoding (first halfword >> 11 == 0x1E).
    backend
        .write_memory(0x0800_1000, &[0x00, 0xF0, 0x00, 0xF8])
        .unwrap();
    // Point PC at 0x0800_1000 by setting the reset vector and resetting.
    backend
        .write_memory(0x0800_0004, &0x0800_1001u32.to_le_bytes())
        .unwrap();
    let stop = backend.reset().unwrap();
    assert_eq!(stop.pc, 0x0800_1000);
    let stepped = backend.step().unwrap();
    assert_eq!(stepped.pc, 0x0800_1004);
}

#[test]
fn reset_loads_vectors_from_flash_and_bumps_stop_id() {
    let mut backend = connected_fake();
    // Patch vector table: initial SP = 0x2000_8000, reset vector = 0x0800_1235 (Thumb bit).
    backend
        .write_memory(0x0800_0000, &0x2000_8000u32.to_le_bytes())
        .unwrap();
    backend
        .write_memory(0x0800_0004, &0x0800_1235u32.to_le_bytes())
        .unwrap();
    let stop = backend.reset().unwrap();
    assert_eq!(stop.reason, StopReason::Reset);
    assert_eq!(stop.stop_id, 2.into());
    assert_eq!(stop.pc, 0x0800_1234); // Thumb bit cleared

    let regs = backend.read_core_registers().unwrap();
    assert_eq!(regs.pc, 0x0800_1234);
    assert_eq!(regs.msp, 0x2000_8000);
    assert_eq!(regs.sp, 0x2000_8000);
    assert_eq!(regs.xpsr, 0x0100_0000);
    assert_eq!(backend.run_state(), TargetRunState::Halted);

    // Reset always increments stop_id, even from halted state.
    let stop2 = backend.reset().unwrap();
    assert_eq!(stop2.stop_id, 3.into());
}

#[test]
fn breakpoints_set_list_clear_and_limit() {
    let mut backend = connected_fake();

    let bp = backend.set_breakpoint(0x0800_0411).unwrap();
    assert_eq!(bp.address, 0x0800_0410); // Thumb bit cleared
    assert_eq!(bp.index, 0);
    // Duplicate set is idempotent.
    let dup = backend.set_breakpoint(0x0800_0410).unwrap();
    assert_eq!(dup.index, 0);
    assert_eq!(backend.list_breakpoints().unwrap(), vec![0x0800_0410]);

    for i in 0..(DEFAULT_BREAKPOINT_LIMIT - 1) {
        let addr = 0x0800_1000 + (i as u32) * 4;
        backend.set_breakpoint(addr).unwrap();
    }
    assert_eq!(
        backend.list_breakpoints().unwrap().len(),
        DEFAULT_BREAKPOINT_LIMIT
    );
    let err = backend.set_breakpoint(0x0800_2000).unwrap_err();
    assert_eq!(err.code, "BREAKPOINT_LIMIT");
    assert_eq!(err.category, ErrorCategory::Target);

    // Out-of-range breakpoint address is rejected.
    let err = backend.set_breakpoint(0x3000_0000).unwrap_err();
    assert_eq!(err.code, "MEMORY_OUT_OF_RANGE");

    backend.clear_breakpoint(0x0800_0410).unwrap();
    assert!(!backend.list_breakpoints().unwrap().contains(&0x0800_0410));
    let err = backend.clear_breakpoint(0x0800_0410).unwrap_err();
    assert_eq!(err.code, "BREAKPOINT_NOT_FOUND");
}

#[test]
fn stepping_onto_breakpoint_reports_breakpoint_reason() {
    let mut backend = connected_fake();
    backend.set_breakpoint(0x0800_0404).unwrap();
    let s1 = backend.step().unwrap();
    assert_eq!(s1.reason, StopReason::Step);
    assert_eq!(s1.pc, 0x0800_0402);
    let s2 = backend.step().unwrap();
    assert_eq!(s2.reason, StopReason::Breakpoint);
    assert_eq!(s2.pc, 0x0800_0404);
}

#[test]
fn inject_hardfault_sets_registers_frame_and_stop_reason() {
    let mut backend = connected_fake();
    let before = backend.read_core_registers().unwrap();
    let stop = backend.inject_hardfault().unwrap();
    assert_eq!(stop.reason, StopReason::HardFault);
    assert_eq!(stop.stop_id, 2.into());
    assert_eq!(stop.pc, 0x0800_0500);
    assert_eq!(backend.run_state(), TargetRunState::Halted);

    let fault = backend.read_fault_registers().unwrap();
    assert_eq!(fault.cfsr, 0x0000_8200);
    assert_eq!(fault.hfsr, 0x4000_0000);
    assert_eq!(fault.bfar, 0x2001_0000);
    assert!(fault.has_fault());
    assert_eq!(backend.fault_registers(), fault);

    let frame = backend.read_exception_frame().unwrap().unwrap();
    assert_eq!(frame.pc, before.pc);
    assert_eq!(frame.lr, before.lr);
    assert_eq!(frame.xpsr, before.xpsr);

    // The frame must be readable from SRAM at the new MSP, and LR must be EXC_RETURN.
    let after = backend.read_core_registers().unwrap();
    assert_eq!(after.msp, before.msp - 32);
    assert_eq!(after.sp, before.msp - 32);
    assert_eq!(after.lr, 0xFFFF_FFF9);
    assert_eq!(after.pc, 0x0800_0500);
    let stacked = backend.read_memory(after.msp, 4).unwrap();
    assert_eq!(stacked, before.r0.to_le_bytes().to_vec());
    let stacked_pc = backend.read_memory(after.msp + 24, 4).unwrap();
    assert_eq!(stacked_pc, before.pc.to_le_bytes().to_vec());

    // Reset clears fault state and exception frame.
    let stop_reset = backend.reset().unwrap();
    assert_eq!(stop_reset.stop_id, 3.into());
    assert!(!backend.read_fault_registers().unwrap().has_fault());
    assert!(backend.read_exception_frame().unwrap().is_none());
}

#[test]
fn inject_hardfault_with_custom_registers() {
    let mut backend = connected_fake();
    let injection = HardFaultInjection {
        cfsr: 0x0002_0000, // UNDEFINSTR
        hfsr: 0x4000_0000,
        dfsr: 0,
        mmfar: 0,
        bfar: 0,
        afsr: 0,
    };
    let stop = backend.inject_hardfault_with(injection.clone()).unwrap();
    assert_eq!(stop.reason, StopReason::HardFault);
    let regs = backend.fault_registers();
    assert_eq!(regs.cfsr, injection.cfsr);
    assert_eq!(regs.bfar, 0);
}

#[test]
fn dropped_data_marker_surfaces_as_backend_warning() {
    let mut backend = connected_fake();
    assert!(backend.backend_warnings().is_empty());
    assert!(!backend.dropped_data());
    backend.set_dropped_data(true);
    assert!(backend.dropped_data());
    let warnings = backend.backend_warnings();
    assert_eq!(warnings.len(), 1);
    assert!(warnings[0].contains("dropped_data"));
    backend.set_dropped_data(false);
    assert!(backend.backend_warnings().is_empty());
}

#[test]
fn unsupported_capabilities_return_structured_errors() {
    let mut backend = connected_fake();
    let err = backend.read_etm_trace().unwrap_err();
    assert_eq!(err.code, "UNSUPPORTED_CAPABILITY");
    assert_eq!(err.category, ErrorCategory::Probe);
    assert_eq!(err.exit_code().as_i32(), 2);
    assert!(err.next_action.contains("doctor"));
    assert!(backend.start_etm_trace().is_err());
    assert!(backend.stop_etm_trace().is_err());

    let err = backend.read_swo().unwrap_err();
    assert_eq!(err.code, "UNSUPPORTED_CAPABILITY");
    assert!(err.message.contains("swo_itm"));
}

#[test]
fn registry_registers_m1_backends_and_reports_unimplemented_auto() {
    let registry = BackendRegistry::default();
    assert_eq!(
        registry.registered_kinds(),
        vec![
            BackendKind::Fake,
            BackendKind::JLinkGdbServer,
            BackendKind::OpenOcd,
            BackendKind::ProbeRs,
        ]
    );

    let descriptor = registry.describe(BackendKind::Fake).unwrap();
    assert_eq!(descriptor.kind, BackendKind::Fake);
    assert_eq!(descriptor.implementation, "FakeBackend");
    assert_eq!(descriptor.target.part, "GD32F303VE");
    assert_eq!(descriptor.capabilities.hardware_breakpoints, 6);
    assert!(descriptor.capabilities.flash_program);

    let probe_rs = registry.describe(BackendKind::ProbeRs).unwrap();
    assert_eq!(probe_rs.backend_name, "probe-rs");
    assert_eq!(probe_rs.implementation, "ProbeRsBackend");
    assert!(probe_rs.capabilities.swd);
    assert!(probe_rs.capabilities.halt_resume);

    let jlink = registry.describe(BackendKind::JLinkGdbServer).unwrap();
    assert_eq!(jlink.backend_name, "jlink-gdb-server");
    assert_eq!(jlink.implementation, "JLinkGdbServerBackend");
    assert!(jlink.capabilities.swd);
    assert!(jlink.capabilities.flash_program);

    let openocd = registry.describe(BackendKind::OpenOcd).unwrap();
    assert_eq!(openocd.backend_name, "openocd");
    assert_eq!(openocd.implementation, "OpenOcdBackend");
    assert!(openocd.capabilities.swd);
    // Flash programming requires an explicit flash bank config.
    assert!(!openocd.capabilities.flash_program);

    let mut backend = registry
        .open(BackendKind::Fake, &ProbeSelector::default())
        .unwrap();
    assert_eq!(backend.backend_name(), "FakeBackend");
    assert_eq!(backend.probe_serial(), Some("FAKE-GD32F303VE-0001"));
    backend.connect().unwrap();

    // Auto is resolved by the daemon router, not a concrete registered backend.
    let err = registry
        .open(BackendKind::Auto, &ProbeSelector::default())
        .err()
        .unwrap();
    assert_eq!(err.code, "BACKEND_UNIMPLEMENTED");
    assert_eq!(err.category, ErrorCategory::Probe);
    assert_eq!(err.exit_code().as_i32(), 2);
    assert!(err.next_action.contains("--backend fake"));

    // Opening probe-rs with a J-Link selector fails with DRIVER_MISMATCH guidance.
    let err = registry
        .open(
            BackendKind::ProbeRs,
            &ProbeSelector {
                serial: Some("jlink:JL-0001".to_owned()),
                target_part: None,
            },
        )
        .err()
        .expect("jlink selector under probe-rs must be rejected");
    assert_eq!(err.code, "DRIVER_MISMATCH");
    assert_eq!(err.exit_code().as_i32(), 2);
    assert!(err.next_action.contains("jlink-gdb-server"));

    let custom = BackendRegistry::default();
    let backend = custom
        .open(
            BackendKind::Fake,
            &ProbeSelector {
                serial: Some("FAKE-SN-42".to_owned()),
                target_part: Some("GD32F303VE".to_owned()),
            },
        )
        .unwrap();
    assert_eq!(backend.probe_serial(), Some("FAKE-SN-42"));

    let err = custom
        .open(
            BackendKind::Fake,
            &ProbeSelector {
                serial: None,
                target_part: Some("STM32F407".to_owned()),
            },
        )
        .err()
        .unwrap();
    assert_eq!(err.code, "INVALID_ARGUMENT");
}

#[test]
fn fake_flash_program_erase_and_chip_erase_update_image_and_stop_id() {
    let mut backend = connected_fake();
    let before = backend.current_stop_id();
    let program = FlashProgramRequest {
        file_path: "app.bin".to_owned(),
        format: FirmwareFormat::Bin,
        address: 0x0800_2000,
        length: 4,
        data: vec![0xDE, 0xAD, 0xBE, 0xEF],
    };
    let result = backend.flash_program(&program).unwrap();
    assert_eq!(result.bytes_written, 4);
    assert!(result.verified);
    assert_eq!(result.target_address, 0x0800_2000);
    assert!(!result.warnings.is_empty());
    assert_eq!(backend.current_stop_id().get(), before.get() + 1);
    assert_eq!(
        backend.read_memory(0x0800_2000, 4).unwrap(),
        vec![0xDE, 0xAD, 0xBE, 0xEF]
    );

    backend.flash_erase(0x0800_2000, 4).unwrap();
    assert_eq!(
        backend.read_memory(0x0800_2000, 4).unwrap(),
        vec![0xFF, 0xFF, 0xFF, 0xFF]
    );

    backend.chip_erase().unwrap();
    assert_eq!(backend.read_memory(0x0800_0000, 4).unwrap(), vec![0xFF; 4]);

    // Out-of-range flash requests are structured target errors.
    let bad = FlashProgramRequest {
        file_path: "bad.bin".to_owned(),
        format: FirmwareFormat::Bin,
        address: 0x0807_FFFE,
        length: 4,
        data: vec![1, 2, 3, 4],
    };
    let err = backend.flash_program(&bad).unwrap_err();
    assert_eq!(err.code, "MEMORY_OUT_OF_RANGE");
    let err = backend.flash_erase(0x2000_0000, 16).unwrap_err();
    assert_eq!(err.code, "MEMORY_OUT_OF_RANGE");
}

#[test]
fn simulated_latency_is_applied() {
    let config = FakeConfig {
        simulated_latency: Duration::from_millis(5),
        ..FakeConfig::default()
    };
    let mut backend = FakeBackend::with_config(config);
    let start = std::time::Instant::now();
    backend.connect().unwrap();
    assert!(start.elapsed() >= Duration::from_millis(5));

    let factory = FakeBackendFactory::new();
    let descriptor = factory.describe_probe();
    assert_eq!(descriptor.serial.as_deref(), Some("FAKE-GD32F303VE-0001"));
}
