//! FakeBackend unified SCS/peripheral memory map, fault scenario injection and
//! mid-read state-change hooks.

use ep_core::{StopReason, TargetRunState};
use ep_probe::fake::{
    FaultScenario, HardFaultMode, EXC_RETURN_THREAD_MSP, EXC_RETURN_THREAD_MSP_FP,
    EXC_RETURN_THREAD_PSP_FP, FAKE_SCS_BASE, FAKE_SCS_SIZE,
};
use ep_probe::{FakeBackend, ProbeBackend};

fn connected() -> FakeBackend {
    let mut backend = FakeBackend::new();
    backend.connect().expect("connect");
    backend
}

#[test]
fn scs_and_peripheral_memory_share_the_unified_map() {
    let mut backend = connected();
    // SCS read/write via memory APIs.
    let cfsr = 0x0000_8200u32;
    backend
        .write_memory(0xE000_ED28, &cfsr.to_le_bytes())
        .unwrap();
    backend
        .write_memory(0xE000_ED38, &0x4001_140Cu32.to_le_bytes())
        .unwrap();
    let raw = backend.read_memory(0xE000_ED28, 4).unwrap();
    assert_eq!(u32::from_le_bytes(raw.try_into().unwrap()), cfsr);
    assert_eq!(backend.fault_registers().cfsr, cfsr);
    assert_eq!(backend.fault_registers().bfar, 0x4001_140C);

    // Full SCS window is addressable and byte writes round-trip.
    backend
        .write_memory(FAKE_SCS_BASE + FAKE_SCS_SIZE as u32 - 4, &[1, 2, 3, 4])
        .unwrap();
    assert_eq!(
        backend
            .read_memory(FAKE_SCS_BASE + FAKE_SCS_SIZE as u32 - 4, 4)
            .unwrap(),
        vec![1, 2, 3, 4]
    );
    // Just outside the SCS window is rejected.
    assert!(backend.read_memory(0xE000_EE00, 4).is_err());

    // Peripheral window (GPIOD.CTL0) is readable/writable for `periph` tests.
    backend
        .write_memory(0x4001_1400, &0x4444_4444u32.to_le_bytes())
        .unwrap();
    assert_eq!(
        backend.read_memory(0x4001_1400, 4).unwrap(),
        vec![0x44, 0x44, 0x44, 0x44]
    );
    backend
        .write_memory(0x400F_FFFC, &[0xAA, 0xBB, 0xCC, 0xDD])
        .unwrap();
    assert_eq!(
        backend.read_memory(0x400F_FFFC, 4).unwrap(),
        vec![0xAA, 0xBB, 0xCC, 0xDD]
    );
    assert!(backend.read_memory(0x4010_0000, 4).is_err());

    // Breakpoint mapping remains restricted to Flash/SRAM.
    let err = backend.set_breakpoint(0xE000_ED28).unwrap_err();
    assert_eq!(err.code, "MEMORY_OUT_OF_RANGE");
}

#[test]
fn inject_fault_scenario_sets_scs_frame_registers_and_bumps_stop_id() {
    let mut backend = connected();
    assert_eq!(backend.current_stop_id().get(), 1);

    let scenario = FaultScenario::from_mode(HardFaultMode::PreciserrBfar)
        .stacked_pc(0x0800_02D0)
        .stacked_lr(0x0800_022D)
        .bfar(0x4001_140C)
        .ccr(0x0000_0010)
        .cpacr(0x00F0_0000)
        .shcsr(0x0007_0000);
    let stop = backend.inject_fault_scenario(&scenario).unwrap();
    assert_eq!(stop.stop_id.get(), 2);
    assert_eq!(stop.reason, StopReason::HardFault);
    assert_eq!(backend.run_state(), TargetRunState::Halted);
    assert_eq!(backend.current_stop_id().get(), 2);

    let regs = backend.read_core_registers().unwrap();
    assert_eq!(regs.lr, EXC_RETURN_THREAD_MSP);
    assert_eq!(regs.pc, 0x0800_0500);
    let frame_base = regs.msp;
    assert_eq!(regs.sp, frame_base);
    assert!(frame_base >= 0x2000_0000 && frame_base + 32 <= 0x2001_0000);

    // The 8-word basic frame lives in RAM at MSP and matches the register snapshot.
    let raw = backend.read_memory(frame_base, 32).unwrap();
    let word = |idx: usize| u32::from_le_bytes(raw[idx * 4..idx * 4 + 4].try_into().unwrap());
    assert_eq!(word(5), 0x0800_022D); // stacked LR
    assert_eq!(word(6), 0x0800_02D0); // stacked PC
    assert_eq!(word(7) & 0x0100_0000, 0x0100_0000); // Thumb bit set
    let frame = backend.exception_frame().expect("exception frame");
    assert_eq!(frame.pc, 0x0800_02D0);
    assert_eq!(frame.lr, 0x0800_022D);

    let fault = backend.fault_registers();
    assert_eq!(fault.cfsr, 0x0000_8200);
    assert_eq!(fault.hfsr, 0x4000_0000);
    assert_eq!(fault.bfar, 0x4001_140C);
    // Reading the SCS window returns the same values (single source of truth).
    let scs = backend.read_memory(0xE000_ED28, 24).unwrap();
    let scs_word = |idx: usize| u32::from_le_bytes(scs[idx * 4..idx * 4 + 4].try_into().unwrap());
    assert_eq!(scs_word(0), fault.cfsr);
    assert_eq!(scs_word(1), fault.hfsr);
    assert_eq!(scs_word(4), fault.bfar);
    // CCR/CPACR/SHCSR/ICSR were written to SCS.
    let ccr = backend.read_memory(0xE000_ED14, 4).unwrap();
    assert_eq!(u32::from_le_bytes(ccr.try_into().unwrap()), 0x10);
    let cpacr = backend.read_memory(0xE000_ED88, 4).unwrap();
    assert_eq!(u32::from_le_bytes(cpacr.try_into().unwrap()), 0x00F0_0000);
    let shcsr = backend.read_memory(0xE000_ED24, 4).unwrap();
    assert_eq!(u32::from_le_bytes(shcsr.try_into().unwrap()), 0x0007_0000);
    let icsr = backend.read_memory(0xE000_ED04, 4).unwrap();
    let icsr = u32::from_le_bytes(icsr.try_into().unwrap());
    assert_eq!(icsr & 0x1FF, 3);

    // reset() clears fault registers and the stored frame.
    let reset = backend.reset().unwrap();
    assert_eq!(reset.reason, StopReason::Reset);
    let fault = backend.fault_registers();
    assert_eq!(fault.cfsr, 0);
    assert_eq!(fault.hfsr, 0);
    assert_eq!(fault.bfar, 0);
    assert!(backend.exception_frame().is_none());
    let icsr = backend.read_memory(0xE000_ED04, 4).unwrap();
    assert_eq!(u32::from_le_bytes(icsr.try_into().unwrap()), 0);
}

#[test]
fn inject_fault_scenario_psp_and_extended_fp_frame_layout() {
    let mut backend = connected();
    // Pre-fill a PSP stack region in the upper half of SRAM.
    let psp_top = 0x2000_8000u32;
    backend.write_memory(psp_top - 128, &[0u8; 128]).unwrap();
    // Place PSP at the top of that region via register write is not exposed; the
    // scenario uses current PSP (0 after connect) and falls back to current SP.
    let scenario = FaultScenario::from_mode(HardFaultMode::DivideByZero)
        .stacked_pc(0x0800_02CC)
        .stacked_lr(0x0800_022D)
        .ccr(0x10)
        .extended_fp(true);
    let stop = backend.inject_fault_scenario(&scenario).unwrap();
    assert_eq!(stop.reason, StopReason::HardFault);
    let regs = backend.read_core_registers().unwrap();
    assert_eq!(regs.lr, EXC_RETURN_THREAD_MSP_FP);

    let frame_base = regs.msp;
    // Extended frame: 104 bytes, basic frame at offset 72.
    let raw = backend.read_memory(frame_base, 104).unwrap();
    let word = |offset: usize| u32::from_le_bytes(raw[offset..offset + 4].try_into().unwrap());
    assert_eq!(word(72 + 20), 0x0800_022D); // stacked LR
    assert_eq!(word(72 + 24), 0x0800_02CC); // stacked PC
    let frame = backend.exception_frame().unwrap();
    assert_eq!(frame.pc, 0x0800_02CC);
    assert_eq!(frame.lr, 0x0800_022D);
    assert_eq!(backend.fault_registers().cfsr, 0x0200_0000);

    // PSP + FP variant produces EXC_RETURN with both bits set.
    assert_eq!(EXC_RETURN_THREAD_PSP_FP, 0xFFFF_FFED);
    let scenario = FaultScenario::from_mode(HardFaultMode::UsageFaultInvState)
        .use_psp(true)
        .extended_fp(true)
        .stacked_pc(0x0800_02F8);
    let stop = backend.inject_fault_scenario(&scenario).unwrap();
    assert_eq!(stop.reason, StopReason::HardFault);
    let regs = backend.read_core_registers().unwrap();
    assert_eq!(regs.lr, EXC_RETURN_THREAD_PSP_FP);
    assert!(regs.psp >= 0x2000_0000 && regs.psp + 104 <= 0x2001_0000);
    let raw = backend.read_memory(regs.psp, 104).unwrap();
    let pc = u32::from_le_bytes(raw[72 + 24..72 + 28].try_into().unwrap());
    assert_eq!(pc, 0x0800_02F8);
    assert_eq!(backend.fault_registers().cfsr, 0x0002_0000);
}

#[test]
fn fault_scenario_modes_cover_expected_cfsr_bits_and_none_clears_state() {
    let cases = [
        (HardFaultMode::DivideByZero, 0x0200_0000u32, 0x4000_0000u32),
        (HardFaultMode::UsageFaultInvState, 0x0002_0000, 0x4000_0000),
        (
            HardFaultMode::UsageFaultUndefInstr,
            0x0001_0000,
            0x4000_0000,
        ),
        (HardFaultMode::UsageFaultInvPc, 0x0004_0000, 0x4000_0000),
        (HardFaultMode::UsageFaultNoCp, 0x0008_0000, 0x4000_0000),
        (HardFaultMode::Unaligned, 0x0100_0000, 0x4000_0000),
        (HardFaultMode::StackingError, 0x0000_1000, 0x4000_0000),
        (HardFaultMode::MemManageMmarValid, 0x0000_0082, 0x4000_0000),
        (HardFaultMode::ForcedOnly, 0, 0x4000_0000),
        (HardFaultMode::PreciserrBfar, 0x0000_8200, 0x4000_0000),
    ];
    let mut backend = connected();
    for (mode, expected_cfsr, expected_hfsr) in cases {
        let scenario = FaultScenario::from_mode(mode).bfar(0x4001_140C);
        let stop = backend.inject_fault_scenario(&scenario).unwrap();
        assert_eq!(stop.reason, StopReason::HardFault, "mode={mode:?}");
        let fault = backend.fault_registers();
        assert_eq!(fault.cfsr, expected_cfsr, "mode={mode:?}");
        assert_eq!(fault.hfsr, expected_hfsr, "mode={mode:?}");
    }

    // Mode::None clears ICSR/CFSR/HFSR and reports halt rather than a fault.
    let stop = backend
        .inject_fault_scenario(&FaultScenario::from_mode(HardFaultMode::None))
        .unwrap();
    assert_eq!(stop.reason, StopReason::HaltRequested);
    let fault = backend.fault_registers();
    assert_eq!(fault.cfsr, 0);
    assert_eq!(fault.hfsr, 0);
    assert_eq!(fault.bfar, 0);
    let icsr = backend.read_memory(0xE000_ED04, 4).unwrap();
    assert_eq!(u32::from_le_bytes(icsr.try_into().unwrap()), 0);
}

#[test]
fn read_hooks_simulate_stop_id_bump_and_target_resume_mid_snapshot() {
    let mut backend = connected();
    assert_eq!(backend.current_stop_id().get(), 1);

    backend.arm_stop_id_bump_after_reads(1);
    let _ = backend.read_memory(0x2000_0000, 4).unwrap();
    assert_eq!(backend.current_stop_id().get(), 2);

    backend.arm_resume_after_reads(1);
    let _ = backend.read_memory(0x2000_0000, 4).unwrap();
    assert_eq!(backend.run_state(), TargetRunState::Running);
    // Registers/snapshots are unavailable while running.
    let err = backend.read_core_registers().unwrap_err();
    assert_eq!(err.code, "TARGET_RUNNING");
}
