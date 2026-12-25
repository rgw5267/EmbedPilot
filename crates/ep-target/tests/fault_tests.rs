//! Cortex-M HardFault diagnosis tests at the `ep-target` layer, using an
//! injected memory closure for SCS registers and the exception stack frame.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use ep_core::{Confidence, CoreRegisters, ErrorInfo, FaultRegisters};
use ep_target::{diagnose_fault, is_exc_return, load_elf_file, load_svd_file, FaultDiagnosisInput};

const SCS_BASE: u32 = 0xE000_ED00;
const SCS_SIZE: u32 = 0x100;
const RAM_BASE: u32 = 0x2000_0000;
const RAM_SIZE: u32 = 0x1_0000;
const REG_CPUID: u32 = 0xE000_ED00;
const REG_ICSR: u32 = 0xE000_ED04;
const REG_VTOR: u32 = 0xE000_ED08;
const REG_CCR: u32 = 0xE000_ED14;
const REG_SHCSR: u32 = 0xE000_ED24;
const REG_CFSR: u32 = 0xE000_ED28;
const REG_HFSR: u32 = 0xE000_ED2C;
const REG_BFAR: u32 = 0xE000_ED38;
const REG_CPACR: u32 = 0xE000_ED88;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

#[derive(Default)]
struct Memory {
    scs: HashMap<u32, u32>,
    ram: Vec<u8>,
}

impl Memory {
    fn new() -> Self {
        Self {
            scs: HashMap::new(),
            ram: vec![0u8; RAM_SIZE as usize],
        }
    }

    fn set_scs(&mut self, addr: u32, value: u32) {
        self.scs.insert(addr, value);
    }

    fn write_ram_u32(&mut self, addr: u32, value: u32) {
        let start = (addr - RAM_BASE) as usize;
        self.ram[start..start + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn write_frame(&mut self, base: u32, pc: u32, lr: u32) {
        // R0..R3, R12, LR, PC, xPSR
        self.write_ram_u32(base + 20, lr);
        self.write_ram_u32(base + 24, pc);
        self.write_ram_u32(base + 28, 0x0100_0000);
    }

    fn read(&self, addr: u32, len: usize) -> Result<Vec<u8>, ErrorInfo> {
        let end = addr
            .checked_add(len as u32)
            .ok_or_else(|| ErrorInfo::memory_out_of_range(addr, len, "overflow"))?;
        if addr >= SCS_BASE && end <= SCS_BASE + SCS_SIZE {
            let mut out = Vec::with_capacity(len);
            let mut cur = addr;
            while cur < end {
                let word_addr = cur & !3;
                let word = self.scs.get(&word_addr).copied().unwrap_or(0);
                let bytes = word.to_le_bytes();
                let offset = (cur & 3) as usize;
                let take = ((4 - offset).min((end - cur) as usize)).max(1);
                out.extend_from_slice(&bytes[offset..offset + take]);
                cur += take as u32;
            }
            return Ok(out);
        }
        if addr >= RAM_BASE && end <= RAM_BASE + RAM_SIZE {
            let start = (addr - RAM_BASE) as usize;
            let stop = start + len;
            return Ok(self.ram[start..stop].to_vec());
        }
        Err(ErrorInfo::memory_out_of_range(addr, len, "unmapped"))
    }
}

fn base_registers(pc: u32, sp: u32, lr: u32) -> CoreRegisters {
    CoreRegisters {
        r0: 0,
        r1: 0,
        r2: 0,
        r3: 0,
        r4: 0,
        r5: 0,
        r6: 0,
        r7: 0,
        r8: 0,
        r9: 0,
        r10: 0,
        r11: 0,
        r12: 0,
        sp,
        lr,
        pc,
        xpsr: 0x0100_0000,
        msp: sp,
        psp: 0,
        primask: 0,
        basepri: 0,
        faultmask: 0,
        control: 0,
    }
}

fn symbol_address(elf: &ep_target::LoadedElf, name: &str) -> u32 {
    elf.find_symbol(name)
        .unwrap_or_else(|| panic!("fixture ELF missing symbol `{name}`"))
        .address
        & !1
}

#[test]
fn no_active_fault_yields_empty_hypotheses_and_no_fabricated_fault() {
    let mut mem = Memory::new();
    mem.set_scs(REG_CPUID, 0x410F_C241);
    mem.set_scs(REG_ICSR, 0); // Thread mode
    mem.set_scs(REG_VTOR, 0x0800_0000);
    let regs = base_registers(0x0800_02B4, 0x2000_1000, 0x0800_022D);
    let fault = FaultRegisters::default();
    let mut read = |addr: u32, len: usize| mem.read(addr, len);
    let result = diagnose_fault(FaultDiagnosisInput {
        registers: &regs,
        fault: &fault,
        read_memory: &mut read,
        elf: None,
        svd: None,
        ram_base: RAM_BASE,
        ram_size: RAM_SIZE,
    });
    assert!(!result.active_fault);
    assert!(result.hypotheses.is_empty());
    assert!(result.exception_frame.is_none());
    assert!(result.summary.contains("未检测到活动故障"));
    assert_eq!(result.exception.number, 0);
    assert_eq!(result.exception.name, "Thread");
}

#[test]
fn divide_by_zero_maps_stacked_pc_to_source_line() {
    let elf = load_elf_file(&fixture("m2_dwarf_fixture.axf")).unwrap();
    let trigger = symbol_address(&elf, "trigger_hardfault");
    let stacked_pc = trigger + 0x1C; // inside trigger_hardfault() body

    for (ccr, expected_conf) in [(0x0000_0010u32, Confidence::High), (0, Confidence::Medium)] {
        let mut mem = Memory::new();
        let msp = 0x2000_1000u32;
        mem.set_scs(REG_CPUID, 0x410F_C241);
        mem.set_scs(REG_ICSR, 0x0000_0003); // HardFault active
        mem.set_scs(REG_VTOR, 0x0800_0000);
        mem.set_scs(REG_CCR, ccr);
        mem.set_scs(REG_CFSR, 1 << 25); // DIVBYZERO
        mem.set_scs(REG_HFSR, 1 << 30); // FORCED
        mem.write_frame(msp, stacked_pc | 1, 0x0800_022D);
        let lr = 0xFFFF_FFF9u32; // EXC_RETURN: handler mode, MSP, basic frame
        assert!(is_exc_return(lr));
        let regs = base_registers(0x0800_0185, msp, lr);
        let fault = FaultRegisters {
            cfsr: 1 << 25,
            hfsr: 1 << 30,
            ..FaultRegisters::default()
        };
        let mut read = |addr: u32, len: usize| mem.read(addr, len);
        let result = diagnose_fault(FaultDiagnosisInput {
            registers: &regs,
            fault: &fault,
            read_memory: &mut read,
            elf: Some(&elf),
            svd: None,
            ram_base: RAM_BASE,
            ram_size: RAM_SIZE,
        });

        assert!(result.active_fault);
        assert_eq!(result.exception.number, 3);
        assert_eq!(result.exception.name, "HardFault");
        assert_eq!(result.exception.ipsr_at_fault, Some(0));
        assert!(result
            .fault_registers
            .decoded_bits
            .iter()
            .any(|bit| bit.name == "DIVBYZERO"));
        assert!(!result.fault_registers.bfar_valid);
        assert!(!result.fault_registers.mmfar_valid);

        let frame = result.exception_frame.as_ref().expect("frame");
        assert_eq!(frame.frame_type, "basic");
        assert_eq!(frame.base_address, msp);
        assert_eq!(frame.exc_return, Some(lr));
        assert_eq!(frame.frame.pc, stacked_pc | 1);
        assert!(frame.sp_in_ram && frame.sp_aligned);

        let loc = result.fault_location.clone();
        assert_eq!(loc.stacked_pc, Some(stacked_pc | 1));
        let pc_res = loc.pc_resolution.as_ref().expect("pc resolution");
        assert_eq!(pc_res.function.as_deref(), Some("trigger_hardfault"));
        let source = pc_res.location.as_ref().expect("source location");
        assert!(source.file.ends_with("main.c"));
        assert!(
            (40..=54).contains(&source.line),
            "stacked PC mapped to unexpected line {}",
            source.line
        );

        assert!(!result.hypotheses.is_empty());
        assert!(result.hypotheses.len() <= 3);
        let top = &result.hypotheses[0];
        assert_eq!(top.rank, 1);
        assert_eq!(top.code, "DIVBYZERO");
        assert_eq!(top.confidence, expected_conf);
        assert!(!top.supporting_evidence.is_empty());
        assert!(top.next_action.command.contains("state"));
        assert!(!top.next_action.reason.is_empty());
    }
}

#[test]
fn precise_bus_fault_bfar_resolves_gpiod_octl_via_real_svd() {
    let elf = load_elf_file(&fixture("m2_dwarf_fixture.axf")).unwrap();
    let svd = load_svd_file(&fixture("GD32F30x_HD.svd")).unwrap();
    let trigger = symbol_address(&elf, "trigger_hardfault");
    let stacked_pc = trigger + 0x38; // `*bad_ptr = ...` store site

    let mut mem = Memory::new();
    let msp = 0x2000_1000u32;
    mem.set_scs(REG_CPUID, 0x410F_C241);
    mem.set_scs(REG_ICSR, 0x0000_0003);
    mem.set_scs(REG_VTOR, 0x0800_0000);
    mem.set_scs(REG_CFSR, (1 << 9) | (1 << 15)); // PRECISERR | BFARVALID
    mem.set_scs(REG_HFSR, 1 << 30);
    mem.set_scs(REG_BFAR, 0x4001_140C); // GPIOD.OCTL
    mem.set_scs(REG_SHCSR, 0x0007_0000);
    mem.write_frame(msp, stacked_pc | 1, 0x0800_022D);
    let lr = 0xFFFF_FFF9u32;
    let regs = base_registers(0x0800_0185, msp, lr);
    let fault = FaultRegisters {
        cfsr: (1 << 9) | (1 << 15),
        hfsr: 1 << 30,
        bfar: 0x4001_140C,
        ..FaultRegisters::default()
    };
    let mut read = |addr: u32, len: usize| mem.read(addr, len);
    let result = diagnose_fault(FaultDiagnosisInput {
        registers: &regs,
        fault: &fault,
        read_memory: &mut read,
        elf: Some(&elf),
        svd: Some(&svd),
        ram_base: RAM_BASE,
        ram_size: RAM_SIZE,
    });

    assert!(result.active_fault);
    assert!(result.fault_registers.bfar_valid);
    let hit = result
        .fault_location
        .bfar_svd
        .as_ref()
        .expect("BFAR should resolve via SVD");
    assert_eq!(hit.peripheral, "GPIOD");
    assert_eq!(hit.register.as_deref(), Some("OCTL"));
    assert_eq!(hit.register_address, Some(0x4001_140C));

    let top = &result.hypotheses[0];
    assert_eq!(top.code, "PRECISERR_BFARVALID");
    assert_eq!(top.confidence, Confidence::High);
    assert!(top.summary.contains("GPIOD.OCTL") || top.summary.contains("GPIOD"));
    assert!(top
        .supporting_evidence
        .iter()
        .any(|ev| ev.contains("BFAR=0x4001140C")));
    assert!(top.next_action.command.contains("read-mem"));
    assert!(top.next_action.command.contains("0x4001140C"));
    assert!(top.next_action.reason.contains("GPIOD"));

    let pc_res = result
        .fault_location
        .pc_resolution
        .as_ref()
        .expect("stacked PC resolution");
    assert_eq!(pc_res.function.as_deref(), Some("trigger_hardfault"));
    assert!(pc_res.location.is_some());
}

#[test]
fn extended_fp_frame_and_stack_pointer_checks() {
    let mut mem = Memory::new();
    let msp = 0x2000_1000u32;
    let stacked_pc = 0x0800_02D0u32;
    mem.set_scs(REG_ICSR, 3);
    mem.set_scs(REG_CFSR, 1 << 25);
    mem.set_scs(REG_HFSR, 1 << 30);
    // Extended FP frame: 104 bytes, basic frame at SP + 72.
    mem.write_frame(msp + 72, stacked_pc | 1, 0x0800_022D);
    let lr = 0xFFFF_FFE1u32; // EXC_RETURN: handler mode, MSP, extended frame
    assert!(is_exc_return(lr));
    let regs = base_registers(0x0800_0185, msp, lr);
    let fault = FaultRegisters {
        cfsr: 1 << 25,
        hfsr: 1 << 30,
        ..FaultRegisters::default()
    };
    let mut read = |addr: u32, len: usize| mem.read(addr, len);
    let result = diagnose_fault(FaultDiagnosisInput {
        registers: &regs,
        fault: &fault,
        read_memory: &mut read,
        elf: None,
        svd: None,
        ram_base: RAM_BASE,
        ram_size: RAM_SIZE,
    });
    let frame = result
        .exception_frame
        .as_ref()
        .unwrap_or_else(|| panic!("extended frame missing, warnings={:?}", result.warnings));
    assert_eq!(frame.frame_type, "extended_fp");
    assert_eq!(frame.basic_offset, 72);
    assert_eq!(frame.frame.pc, stacked_pc | 1);
    assert!(frame
        .warnings
        .iter()
        .any(|w| w.contains("possible_extended_fp_frame")));
    assert!(result
        .warnings
        .iter()
        .any(|w| w.contains("possible_extended_fp_frame")));

    // Variant: EXC_RETURN bit4==0 but basic integer frame is at SP+0 (observed on N32G451VE
    // HardFault where SP+72 points into non-exception stack locals).
    let mut mem_adj = Memory::new();
    mem_adj.set_scs(REG_ICSR, 3);
    mem_adj.set_scs(REG_CFSR, 1 << 25);
    mem_adj.set_scs(REG_HFSR, 1 << 30);
    mem_adj.write_ram_u32(msp, 0x1234_5678); // r0
    mem_adj.write_frame(msp, 0x0800_27C9, 0x0800_251D);
    let regs_adj = base_registers(0x0800_0185, msp, 0xFFFF_FFE9);
    let fault_adj = FaultRegisters {
        cfsr: 1 << 25,
        hfsr: 1 << 30,
        ..FaultRegisters::default()
    };
    let mut read_adj = |addr: u32, len: usize| mem_adj.read(addr, len);
    let res_adj = diagnose_fault(FaultDiagnosisInput {
        registers: &regs_adj,
        fault: &fault_adj,
        read_memory: &mut read_adj,
        elf: None,
        svd: None,
        ram_base: RAM_BASE,
        ram_size: RAM_SIZE,
    });
    let frame_adj = res_adj.exception_frame.as_ref().unwrap();
    assert_eq!(frame_adj.basic_offset, 0);
    assert_eq!(frame_adj.frame.pc, 0x0800_27C9);
    assert_eq!(frame_adj.frame.r0, 0x1234_5678);
    assert!(frame_adj.sp_in_ram);
    assert!(res_adj
        .warnings
        .iter()
        .any(|w| w.contains("extended_fp_layout_adjusted")));

    // SP outside RAM: warning + read failure, still no panic.
    let bad_sp = 0x1000_0000u32;
    let regs = base_registers(0x0800_0185, bad_sp, 0xFFFF_FFF9);
    let mut read = |addr: u32, len: usize| mem.read(addr, len);
    let result = diagnose_fault(FaultDiagnosisInput {
        registers: &regs,
        fault: &fault,
        read_memory: &mut read,
        elf: None,
        svd: None,
        ram_base: RAM_BASE,
        ram_size: RAM_SIZE,
    });
    assert!(result.exception_frame.is_none());
    assert!(result
        .warnings
        .iter()
        .any(|w| w.contains("STACK_POINTER_OUT_OF_RAM")));
    assert!(result
        .warnings
        .iter()
        .any(|w| w.contains("EXCEPTION_FRAME_READ_FAILED")));
    assert!(result.active_fault);

    // Non-strict LR value in a fault handler triggers the heuristic path.
    let mut mem = Memory::new();
    let msp = 0x2000_1000u32;
    mem.set_scs(REG_ICSR, 3);
    mem.set_scs(REG_CFSR, 1 << 25);
    mem.set_scs(REG_HFSR, 1 << 30);
    mem.write_frame(msp, stacked_pc | 1, 0x0800_022D);
    let regs = base_registers(0x0800_0185, msp, 0xFF00_0001);
    assert!(!is_exc_return(0xFF00_0001));
    let mut read = |addr: u32, len: usize| mem.read(addr, len);
    let result = diagnose_fault(FaultDiagnosisInput {
        registers: &regs,
        fault: &fault,
        read_memory: &mut read,
        elf: None,
        svd: None,
        ram_base: RAM_BASE,
        ram_size: RAM_SIZE,
    });
    let frame = result.exception_frame.as_ref().expect("heuristic frame");
    assert_eq!(frame.frame_source, "handler_sp_heuristic");
    assert!(frame.exc_return.is_none());
    assert!(result
        .warnings
        .iter()
        .any(|w| w.contains("EXC_RETURN_MISSING")));
}

#[test]
fn hypotheses_are_capped_at_three_and_ranked_by_priority() {
    let svd = load_svd_file(&fixture("GD32F30x_HD.svd")).unwrap();
    let mut mem = Memory::new();
    let msp = 0x2000_1000u32;
    let stacked_pc = 0x0800_02D0u32;
    mem.set_scs(REG_ICSR, 3);
    // BFSR: IBUSERR(8), PRECISERR(9), BFARVALID(15), STKERR(12), IMPRECISERR? no
    // UFSR: UNDEFINSTR(16), INVSTATE(17), INVPC(18), NOCP(19), UNALIGNED(24), DIVBYZERO(25)
    let cfsr = (1 << 8)
        | (1 << 9)
        | (1 << 12)
        | (1 << 15)
        | (1 << 16)
        | (1 << 17)
        | (1 << 19)
        | (1 << 24)
        | (1 << 25);
    mem.set_scs(REG_CFSR, cfsr);
    mem.set_scs(REG_HFSR, 1 << 30);
    mem.set_scs(REG_BFAR, 0x4001_140C);
    mem.set_scs(REG_CCR, 0x10);
    mem.set_scs(REG_CPACR, 0);
    mem.write_frame(msp, stacked_pc | 1, 0x0800_022D);
    let lr = 0xFFFF_FFF9u32;
    let regs = base_registers(0x0800_0185, msp, lr);
    let fault = FaultRegisters {
        cfsr,
        hfsr: 1 << 30,
        bfar: 0x4001_140C,
        ..FaultRegisters::default()
    };
    let mut read = |addr: u32, len: usize| mem.read(addr, len);
    let result = diagnose_fault(FaultDiagnosisInput {
        registers: &regs,
        fault: &fault,
        read_memory: &mut read,
        elf: None,
        svd: Some(&svd),
        ram_base: RAM_BASE,
        ram_size: RAM_SIZE,
    });
    assert_eq!(result.hypotheses.len(), 3);
    let codes: Vec<_> = result.hypotheses.iter().map(|h| h.code.as_str()).collect();
    assert_eq!(codes, vec!["PRECISERR_BFARVALID", "IBUSERR", "INVSTATE"]);
    for (idx, hyp) in result.hypotheses.iter().enumerate() {
        assert_eq!(hyp.rank, (idx + 1) as u8);
        assert!(!hyp.supporting_evidence.is_empty());
        assert!(!hyp.summary.is_empty());
        assert!(!hyp.next_action.command.is_empty());
        assert!(!hyp.next_action.reason.is_empty());
    }

    // Fully unreadable memory: diagnosis still returns structurally, no panic.
    let mut failing = |_addr: u32, len: usize| -> Result<Vec<u8>, ErrorInfo> {
        Err(ErrorInfo::memory_out_of_range(0, len, "simulated failure"))
    };
    let empty_fault = FaultRegisters::default();
    let result = diagnose_fault(FaultDiagnosisInput {
        registers: &regs,
        fault: &empty_fault,
        read_memory: &mut failing,
        elf: None,
        svd: None,
        ram_base: RAM_BASE,
        ram_size: RAM_SIZE,
    });
    assert!(result
        .warnings
        .iter()
        .any(|w| w.contains("SCS_ICSR_UNAVAILABLE")));
    assert!(!result.active_fault);
    assert!(result.hypotheses.is_empty());
}

#[test]
fn strict_exc_return_matches_cortex_m_values() {
    for valid in [
        0xFFFF_FFF1u32,
        0xFFFF_FFF9,
        0xFFFF_FFFD,
        0xFFFF_FFE1,
        0xFFFF_FFE9,
        0xFFFF_FFED,
    ] {
        assert!(
            is_exc_return(valid),
            "expected valid EXC_RETURN {valid:#010X}"
        );
    }
    for invalid in [
        0xFFFF_FFFFu32,
        0xFFFF_FFF0,
        0xFF00_0001,
        0x0800_022D,
        0,
        0xFFFF_FFE0,
    ] {
        assert!(
            !is_exc_return(invalid),
            "expected invalid EXC_RETURN {invalid:#010X}"
        );
    }
}

#[test]
fn overwritten_lr_in_fault_handler_scans_psp_and_falls_back_cleanly() {
    let fault = FaultRegisters {
        cfsr: 1 << 25,
        hfsr: 1 << 30,
        ..FaultRegisters::default()
    };
    let msp = 0x2000_8000u32;
    let psp = 0x2000_1000u32;

    // Case 1: handler called a C subfunction that overwrote LR (e.g. RT-Thread HardFault_Handler ->
    // rt_hw_hard_fault_exception). The real hardware exception frame stays on PSP above
    // handler-saved callee context, here at PSP+0x40, while MSP holds unrelated handler locals.
    let mut mem = Memory::new();
    mem.set_scs(REG_ICSR, 3);
    mem.set_scs(REG_CFSR, 1 << 25);
    mem.set_scs(REG_HFSR, 1 << 30);
    mem.write_frame(msp, 0x0800_0999, 0x0800_0888); // decoy on MSP
    mem.write_frame(psp + 0x40, 0x0800_29A0, 0x0800_31A1);
    let mut regs = base_registers(0x0800_314E, msp, 0x0800_3123);
    regs.psp = psp;
    assert!(!is_exc_return(regs.lr));
    let mut read = |addr: u32, len: usize| mem.read(addr, len);
    let result = diagnose_fault(FaultDiagnosisInput {
        registers: &regs,
        fault: &fault,
        read_memory: &mut read,
        elf: None,
        svd: None,
        ram_base: RAM_BASE,
        ram_size: RAM_SIZE,
    });
    let frame = result.exception_frame.as_ref().expect("PSP scanned frame");
    assert_eq!(frame.frame_source, "psp_handler_scan");
    assert_eq!(frame.base_address, psp + 0x40);
    assert_eq!(frame.frame.pc, 0x0800_29A0);
    assert!(frame.exc_return.is_none());
    assert!(result
        .warnings
        .iter()
        .any(|w| w.contains("EXC_RETURN_OVERWRITTEN")));

    // Case 2: PSP outside SRAM -> must fall back to handler_sp_heuristic (original behavior).
    let mut regs_bad_psp = regs.clone();
    regs_bad_psp.psp = 0x0800_0000;
    let mut read = |addr: u32, len: usize| mem.read(addr, len);
    let result = diagnose_fault(FaultDiagnosisInput {
        registers: &regs_bad_psp,
        fault: &fault,
        read_memory: &mut read,
        elf: None,
        svd: None,
        ram_base: RAM_BASE,
        ram_size: RAM_SIZE,
    });
    let frame = result.exception_frame.as_ref().expect("fallback heuristic");
    assert_eq!(frame.frame_source, "handler_sp_heuristic");
    assert_eq!(frame.base_address, msp);
    assert!(result
        .warnings
        .iter()
        .any(|w| w.contains("EXC_RETURN_MISSING")));

    // Case 3: PSP in SRAM but holds only non-Thumb xPSR / non-code PC values -> fallback.
    let mut mem_empty = Memory::new();
    mem_empty.set_scs(REG_ICSR, 3);
    mem_empty.set_scs(REG_CFSR, 1 << 25);
    mem_empty.set_scs(REG_HFSR, 1 << 30);
    mem_empty.write_frame(msp, 0x0800_022D, 0x0800_022D);
    mem_empty.write_ram_u32(psp + 24, 0x0800_29A1); // flash PC, but non-Thumb xPSR below
    mem_empty.write_ram_u32(psp + 28, 0x0000_0000);
    let mut regs_psp = regs;
    regs_psp.psp = psp;
    let mut read = |addr: u32, len: usize| mem_empty.read(addr, len);
    let result = diagnose_fault(FaultDiagnosisInput {
        registers: &regs_psp,
        fault: &fault,
        read_memory: &mut read,
        elf: None,
        svd: None,
        ram_base: RAM_BASE,
        ram_size: RAM_SIZE,
    });
    let frame = result.exception_frame.as_ref().expect("fallback heuristic");
    assert_eq!(frame.frame_source, "handler_sp_heuristic");
    assert!(result
        .warnings
        .iter()
        .any(|w| w.contains("EXC_RETURN_MISSING")));
}

#[test]
fn psp_scan_rejects_fake_a5_fill_and_non_thumb_xpsr_words() {
    let fault = FaultRegisters {
        cfsr: 1 << 25,
        hfsr: 1 << 30,
        ..FaultRegisters::default()
    };
    let msp = 0x2000_8000u32;
    let psp = 0x2000_1000u32;
    let mut mem = Memory::new();
    mem.set_scs(REG_ICSR, 3);
    mem.set_scs(REG_CFSR, 1 << 25);
    mem.set_scs(REG_HFSR, 1 << 30);
    mem.write_frame(msp, 0x0800_0441, 0x0800_0551);

    // 0xA5A5A5A5 has xPSR bit24=1 AND PC bit0=1, so Thumb-bit or odd-PC checks alone would
    // false-positive; requiring PC & !1 in 0x08000000..0x10000000 rejects it.
    for off in (0..256).step_by(4) {
        mem.write_ram_u32(psp + off, 0xA5A5_A5A5);
    }
    // Thumb xPSR paired with RAM/Periph PC values must also be rejected.
    for off in [0u32, 32, 64, 96] {
        mem.write_ram_u32(psp + off + 28, 0x0100_0000);
        mem.write_ram_u32(psp + off + 24, 0x2000_4000);
    }

    let mut regs = base_registers(0x0800_0185, msp, 0xFF00_0001);
    regs.psp = psp;
    let mut read = |addr: u32, len: usize| mem.read(addr, len);
    let result = diagnose_fault(FaultDiagnosisInput {
        registers: &regs,
        fault: &fault,
        read_memory: &mut read,
        elf: None,
        svd: None,
        ram_base: RAM_BASE,
        ram_size: RAM_SIZE,
    });
    let frame = result.exception_frame.as_ref().expect("fallback heuristic");
    assert_eq!(frame.frame_source, "handler_sp_heuristic");
    assert_eq!(frame.base_address, msp);
    assert_eq!(frame.frame.pc, 0x0800_0441);
}

#[test]
fn psp_scan_ignores_candidate_beyond_256_byte_window() {
    let fault = FaultRegisters {
        cfsr: 1 << 25,
        hfsr: 1 << 30,
        ..FaultRegisters::default()
    };
    let msp = 0x2000_8000u32;
    let psp = 0x2000_1000u32;
    let mut mem = Memory::new();
    mem.set_scs(REG_ICSR, 3);
    mem.set_scs(REG_CFSR, 1 << 25);
    mem.set_scs(REG_HFSR, 1 << 30);
    mem.write_frame(msp, 0x0800_0661, 0x0800_0771);
    // Valid hardware-looking frame only at PSP+260, strictly past the 0..=256 window.
    mem.write_frame(psp + 260, 0x0800_29A0, 0x0800_31A1);

    let mut regs = base_registers(0x0800_0185, msp, 0x0800_3123);
    regs.psp = psp;
    let mut read = |addr: u32, len: usize| mem.read(addr, len);
    let result = diagnose_fault(FaultDiagnosisInput {
        registers: &regs,
        fault: &fault,
        read_memory: &mut read,
        elf: None,
        svd: None,
        ram_base: RAM_BASE,
        ram_size: RAM_SIZE,
    });
    let frame = result.exception_frame.as_ref().expect("fallback heuristic");
    assert_eq!(frame.frame_source, "handler_sp_heuristic");
    assert_ne!(frame.base_address, psp + 260);
}

#[test]
fn strict_exc_return_recovers_offset_shifted_frame_and_ignores_a5_decoys() {
    let fault = FaultRegisters {
        cfsr: 1 << 25,
        hfsr: 1 << 30,
        ..FaultRegisters::default()
    };
    let psp = 0x2000_1000u32;

    // Handler pushed extra context below the hardware frame on PSP: expected PSP+0 lacks
    // Thumb xPSR, 0xA5 decoys sit inside the window, and real frame is at PSP+48.
    let mut mem = Memory::new();
    mem.set_scs(REG_ICSR, 3);
    mem.set_scs(REG_CFSR, 1 << 25);
    mem.set_scs(REG_HFSR, 1 << 30);
    for off in (0..40).step_by(4) {
        mem.write_ram_u32(psp + off, 0xA5A5_A5A5);
    }
    // Thumb xPSR at PSP+16 but PC=0xA5A5A5A5 (not in flash range) must not match.
    mem.write_ram_u32(psp + 16 + 24, 0xA5A5_A5A5);
    mem.write_ram_u32(psp + 16 + 28, 0x0100_0000);
    mem.write_frame(psp + 48, 0x0800_1235, 0x0800_4567);
    let mut regs = base_registers(0x0800_0185, 0x2000_9000, 0xFFFF_FFFD);
    regs.psp = psp;
    let mut read = |addr: u32, len: usize| mem.read(addr, len);
    let result = diagnose_fault(FaultDiagnosisInput {
        registers: &regs,
        fault: &fault,
        read_memory: &mut read,
        elf: None,
        svd: None,
        ram_base: RAM_BASE,
        ram_size: RAM_SIZE,
    });
    let frame = result.exception_frame.as_ref().expect("shifted frame");
    assert_eq!(frame.base_address, psp + 48);
    assert_eq!(frame.basic_offset, 0);
    assert_eq!(frame.frame.pc, 0x0800_1235);
    assert_eq!(frame.frame_source, "psp_exc_return");
    assert!(result
        .warnings
        .iter()
        .any(|w| w.contains("handler_stack_frame_offset_adjusted")));

    // When no candidate in the window is valid, keep original expected slot rather than guessing.
    let mut mem_none = Memory::new();
    mem_none.set_scs(REG_ICSR, 3);
    mem_none.set_scs(REG_CFSR, 1 << 25);
    mem_none.set_scs(REG_HFSR, 1 << 30);
    for off in (0..256).step_by(4) {
        mem_none.write_ram_u32(psp + off, 0xA5A5_A5A5);
    }
    let mut read = |addr: u32, len: usize| mem_none.read(addr, len);
    let result = diagnose_fault(FaultDiagnosisInput {
        registers: &regs,
        fault: &fault,
        read_memory: &mut read,
        elf: None,
        svd: None,
        ram_base: RAM_BASE,
        ram_size: RAM_SIZE,
    });
    let frame = result.exception_frame.as_ref().expect("original slot");
    assert_eq!(frame.base_address, psp);
    assert_eq!(frame.frame_source, "psp_exc_return");
    assert!(!result
        .warnings
        .iter()
        .any(|w| w.contains("handler_stack_frame_offset_adjusted")));
}
