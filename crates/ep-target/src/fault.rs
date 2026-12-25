//! Cortex-M fault decoding and evidence-first diagnosis.
//!
//! Given core registers, fault status registers (read from SCS memory), a
//! memory-read closure, optional ELF/DWARF and optional SVD model, this module
//! produces bit-level fault decoding, stacked exception frame extraction,
//! faulting PC/LR source mapping, stack trace and at most three ranked
//! hypotheses with concrete next-step CLI commands.

use ep_core::{Confidence, CoreRegisters, ErrorInfo, ExceptionFrame, FaultRegisters};
use serde::{Deserialize, Serialize};

use crate::elf::{AddressResolution, LoadedElf, SourceLocation, StackFrame, StackTrace};
use crate::svd::{lookup_address, AddressLookup, SvdDevice};

pub use ep_core::StopReason;

/// SCS register addresses (ARMv7-M System Control Space).
pub const SCS_CPUID: u32 = 0xE000_ED00;
pub const SCS_ICSR: u32 = 0xE000_ED04;
pub const SCS_VTOR: u32 = 0xE000_ED08;
pub const SCS_CCR: u32 = 0xE000_ED14;
pub const SCS_SHCSR: u32 = 0xE000_ED24;
pub const SCS_CFSR: u32 = 0xE000_ED28;
pub const SCS_HFSR: u32 = 0xE000_ED2C;
pub const SCS_DFSR: u32 = 0xE000_ED30;
pub const SCS_MMFAR: u32 = 0xE000_ED34;
pub const SCS_BFAR: u32 = 0xE000_ED38;
pub const SCS_AFSR: u32 = 0xE000_ED3C;
pub const SCS_CPACR: u32 = 0xE000_ED88;

const CFSR_FAULT_MASK: u32 = 0x030F_BFB3;
const HFSR_FAULT_MASK: u32 = 0xC000_0002;

/// One decoded fault status bit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FaultBit {
    pub register: String,
    pub bit: u8,
    pub name: String,
    pub description: String,
}

/// Snapshot of SCS registers read during diagnosis.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ScsSnapshot {
    pub cpuid: Option<u32>,
    pub icsr: Option<u32>,
    pub vtor: Option<u32>,
    pub shcsr: Option<u32>,
    pub ccr: Option<u32>,
    pub cpacr: Option<u32>,
    pub cfsr: u32,
    pub hfsr: u32,
    pub dfsr: u32,
    pub mmfar: u32,
    pub bfar: u32,
    pub afsr: u32,
}

/// Exception context derived from ICSR.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExceptionInfo {
    pub number: u16,
    pub name: String,
    pub active: bool,
    pub in_handler: bool,
    pub icsr_raw: Option<u32>,
    pub vect_pending: Option<u16>,
    pub isr_pending: bool,
    pub rettobase: bool,
    pub ipsr_at_fault: Option<u16>,
}

/// Decoded fault registers + valid-flag interpretations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecodedFaultRegisters {
    pub raw: FaultRegisters,
    pub decoded_bits: Vec<FaultBit>,
    pub valid_flags: Vec<String>,
    pub bfar_valid: bool,
    pub mmfar_valid: bool,
}

/// Stacked hardware exception frame information.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExceptionFrameInfo {
    pub base_address: u32,
    pub msp: u32,
    pub psp: u32,
    pub exc_return: Option<u32>,
    pub frame_type: String,
    pub frame_source: String,
    pub sp_in_ram: bool,
    pub sp_aligned: bool,
    pub basic_offset: u32,
    pub raw_words: Vec<u32>,
    pub frame: ExceptionFrame,
    pub warnings: Vec<String>,
}

/// Source/function mapping for the faulting PC and caller LR.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FaultLocation {
    pub stacked_pc: Option<u32>,
    pub pc_resolution: Option<AddressResolution>,
    pub caller_lr: Option<u32>,
    pub caller_resolution: Option<AddressResolution>,
    pub current_pc_resolution: Option<AddressResolution>,
    pub bfar_svd: Option<AddressLookup>,
    pub mmfar_svd: Option<AddressLookup>,
    pub warnings: Vec<String>,
}

/// Suggested next CLI command with rationale.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NextAction {
    pub command: String,
    pub reason: String,
}

/// A single ranked root-cause hypothesis produced by the fault decoder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FaultHypothesis {
    pub rank: u8,
    pub code: String,
    pub summary: String,
    pub supporting_evidence: Vec<String>,
    pub confidence: Confidence,
    pub next_action: NextAction,
}

/// Full evidence-first fault diagnosis result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FaultDiagnosis {
    pub active_fault: bool,
    pub summary: String,
    pub exception: ExceptionInfo,
    pub scs_registers: ScsSnapshot,
    pub fault_registers: DecodedFaultRegisters,
    pub exception_frame: Option<ExceptionFrameInfo>,
    pub fault_location: FaultLocation,
    pub stack_trace: StackTrace,
    pub hypotheses: Vec<FaultHypothesis>,
    pub warnings: Vec<String>,
    /// Optional RTOS fault-task attribution (populated by daemon when FreeRTOS is detected).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rtos: Option<crate::rtos::RtosFaultCorrelation>,
}

/// Input bundle for [`diagnose_fault`]. Everything is read under the caller's
/// single `stop_id` snapshot.
pub struct FaultDiagnosisInput<'a> {
    pub registers: &'a CoreRegisters,
    pub fault: &'a FaultRegisters,
    pub read_memory: &'a mut dyn FnMut(u32, usize) -> Result<Vec<u8>, ErrorInfo>,
    pub elf: Option<&'a LoadedElf>,
    pub svd: Option<&'a SvdDevice>,
    pub ram_base: u32,
    pub ram_size: u32,
}

/// Strict Cortex-M `EXC_RETURN` check. Rejects `0xFFFFFFFF` and ordinary
/// return addresses that the old `(lr & 0xFF000000) == 0xFF000000` test
/// misclassified.
pub fn is_exc_return(lr: u32) -> bool {
    (lr & 0xFFFF_FFE0) == 0xFFFF_FFE0
        && matches!(lr & 0x1F, 0x01 | 0x09 | 0x0D | 0x11 | 0x19 | 0x1D)
}

fn read_scs_u32(
    read_memory: &mut dyn FnMut(u32, usize) -> Result<Vec<u8>, ErrorInfo>,
    address: u32,
) -> Option<u32> {
    let bytes = read_memory(address, 4).ok()?;
    if bytes.len() < 4 {
        return None;
    }
    Some(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

fn exception_name(number: u16) -> String {
    match number {
        0 => "Thread".to_owned(),
        1 => "Reset".to_owned(),
        2 => "NMI".to_owned(),
        3 => "HardFault".to_owned(),
        4 => "MemManage".to_owned(),
        5 => "BusFault".to_owned(),
        6 => "UsageFault".to_owned(),
        11 => "SVCall".to_owned(),
        12 => "DebugMon".to_owned(),
        14 => "PendSV".to_owned(),
        15 => "SysTick".to_owned(),
        n if n >= 16 => format!("IRQ{}", n - 16),
        n => format!("Reserved({n})"),
    }
}

fn exception_is_fault(number: u16) -> bool {
    matches!(number, 3..=6)
}

fn decode_bits(cfsr: u32, hfsr: u32, dfsr: u32) -> Vec<FaultBit> {
    const BIT_DEFS: &[(&str, u8, &str, &str)] = &[
        ("CFSR/MMFSR", 0, "IACCVIOL", "指令访问违例（MPU/XN）"),
        ("CFSR/MMFSR", 1, "DACCVIOL", "数据访问违例（MPU）"),
        ("CFSR/MMFSR", 3, "MUNSTKERR", "MemManage 异常返回解栈错误"),
        ("CFSR/MMFSR", 4, "MSTKERR", "MemManage 异常入栈错误"),
        ("CFSR/MMFSR", 5, "MLSPERR", "MemManage 浮点惰性状态保存错误"),
        ("CFSR/MMFSR", 7, "MMARVALID", "MMFAR 中的故障地址有效"),
        ("CFSR/BFSR", 8, "IBUSERR", "指令预取总线错误"),
        ("CFSR/BFSR", 9, "PRECISERR", "精确数据总线错误"),
        ("CFSR/BFSR", 10, "IMPRECISERR", "非精确数据总线错误"),
        ("CFSR/BFSR", 11, "UNSTKERR", "异常返回解栈总线错误"),
        ("CFSR/BFSR", 12, "STKERR", "异常入栈总线错误"),
        ("CFSR/BFSR", 13, "LSPERR", "浮点惰性状态保存总线错误"),
        ("CFSR/BFSR", 15, "BFARVALID", "BFAR 中的故障地址有效"),
        ("CFSR/UFSR", 16, "UNDEFINSTR", "执行到未定义指令"),
        (
            "CFSR/UFSR",
            17,
            "INVSTATE",
            "无效处理器状态（EPSR.T=0 / Thumb 位错误）",
        ),
        (
            "CFSR/UFSR",
            18,
            "INVPC",
            "异常返回时 PC 无效（异常栈帧损坏）",
        ),
        ("CFSR/UFSR", 19, "NOCP", "未使能协处理器/FPU 访问"),
        ("CFSR/UFSR", 24, "UNALIGNED", "非对齐内存访问"),
        ("CFSR/UFSR", 25, "DIVBYZERO", "整数除零"),
        ("HFSR", 1, "VECTTBL", "向量表读取总线错误"),
        ("HFSR", 30, "FORCED", "可配置故障被升级为 HardFault"),
        ("HFSR", 31, "DEBUGEVT", "调试事件触发 HardFault"),
        ("DFSR", 0, "HALTED", "调试器暂停事件"),
        ("DFSR", 1, "BKPT", "断点调试事件"),
        ("DFSR", 2, "DWTTRAP", "DWT 观察点调试事件"),
        ("DFSR", 3, "VCATCH", "向量捕获调试事件"),
        ("DFSR", 4, "EXTERNAL", "外部调试请求"),
    ];
    let mut out = Vec::new();
    for &(reg, bit, name, desc) in BIT_DEFS {
        let word = match reg {
            "HFSR" => hfsr,
            "DFSR" => dfsr,
            _ => cfsr,
        };
        if (word >> bit) & 1 != 0 {
            out.push(FaultBit {
                register: reg.to_owned(),
                bit,
                name: name.to_owned(),
                description: desc.to_owned(),
            });
        }
    }
    out
}

fn probe_frame_has_thumb_xpsr(
    read_memory: &mut dyn FnMut(u32, usize) -> Result<Vec<u8>, ErrorInfo>,
    candidate_sp: u32,
) -> bool {
    if let Ok(buf) = read_memory(candidate_sp.saturating_add(28), 4) {
        if buf.len() >= 4 {
            let xpsr = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
            return (xpsr & 0x0100_0000) != 0;
        }
    }
    false
}

/// Stricter frame check for stack probing: Thumb xPSR plus a stacked PC in Flash
/// (`0x0800_0000..0x1000_0000` ignoring Thumb LSB), so `0xA5A5A5A5` fill (which has
/// both xPSR bit24=1 and PC bit0=1) and RAM pointers are never mistaken for a frame.
fn probe_basic_frame_with_flash_pc(
    read_memory: &mut dyn FnMut(u32, usize) -> Result<Vec<u8>, ErrorInfo>,
    candidate_sp: u32,
) -> bool {
    if !probe_frame_has_thumb_xpsr(read_memory, candidate_sp) {
        return false;
    }
    if let Ok(pc_buf) = read_memory(candidate_sp.saturating_add(24), 4) {
        if pc_buf.len() >= 4 {
            let pc = u32::from_le_bytes([pc_buf[0], pc_buf[1], pc_buf[2], pc_buf[3]]);
            return (0x0800_0000..0x1000_0000).contains(&(pc & !1));
        }
    }
    false
}

fn read_exception_frame(
    registers: &CoreRegisters,
    read_memory: &mut dyn FnMut(u32, usize) -> Result<Vec<u8>, ErrorInfo>,
    ram_base: u32,
    ram_size: u32,
    exception_number: u16,
    warnings: &mut Vec<String>,
) -> Option<ExceptionFrameInfo> {
    let ram_end = u64::from(ram_base) + u64::from(ram_size);
    let in_handler = exception_number != 0;
    let lr = registers.lr;
    let strict_exc = is_exc_return(lr);
    let (base, source, frame_type, basic_offset, total_size) = if strict_exc {
        let use_psp = (lr >> 2) & 1 != 0;
        let base = if use_psp {
            registers.psp
        } else if in_handler {
            // In handler mode the active SP is MSP and points at the frame base.
            registers.msp
        } else {
            registers.msp
        };
        let extended = (lr >> 4) & 1 == 0;
        if extended {
            // Standard Cortex-M FP extended frame: S0..S15+FPSCR+reserved (72B) then basic frame.
            // However, on some Cortex-M4F cores / lazy-FP or non-standard frame layouts (observed
            // on N32G451VE HardFault with EXC_RETURN=0xFFFFFFE9), SP+0..28 is the valid integer
            // frame (xPSR.T=1) while SP+72 points into caller locals (not a valid exception xPSR).
            // Only prefer SP+72 when SP+72 looks like an exception frame OR SP+0 does not.
            let off72_valid = probe_frame_has_thumb_xpsr(read_memory, base.saturating_add(72));
            let off0_valid = probe_frame_has_thumb_xpsr(read_memory, base);
            if !off72_valid && off0_valid {
                warnings.push(
                    "extended_fp_layout_adjusted: EXC_RETURN bit4==0，但 SP+72 非 Thumb 异常帧而 SP+0 处 xPSR.T=1，已按 SP+0 基本帧回退解析"
                        .to_owned(),
                );
                (
                    base,
                    if use_psp {
                        "psp_exc_return"
                    } else {
                        "msp_exc_return"
                    },
                    "extended_fp",
                    0u32,
                    104usize,
                )
            } else {
                warnings.push(
                    "possible_extended_fp_frame: EXC_RETURN bit4==0，检测到 FPU 扩展帧（26 字 / 104 字节，基本帧位于 SP+72）"
                        .to_owned(),
                );
                (
                    base,
                    if use_psp {
                        "psp_exc_return"
                    } else {
                        "msp_exc_return"
                    },
                    "extended_fp",
                    72u32,
                    104usize,
                )
            }
        } else {
            (
                base,
                if use_psp {
                    "psp_exc_return"
                } else {
                    "msp_exc_return"
                },
                "basic",
                0u32,
                32usize,
            )
        }
    } else if in_handler && exception_is_fault(exception_number) {
        // Handlers that call C functions (e.g. RT-Thread HardFault_Handler -> rt_hw_hard_fault_exception)
        // run on MSP and overwrite LR with a normal return address, while the hardware exception
        // frame remains on PSP (above handler-saved context). Probe PSP upward first.
        let mut psp_found: Option<u32> = None;
        if registers.psp >= ram_base
            && (u64::from(registers.psp) < ram_end)
            && registers.psp % 4 == 0
        {
            let mut d = 0u32;
            while d <= 256 {
                let cand = registers.psp.saturating_add(d);
                if probe_basic_frame_with_flash_pc(read_memory, cand) {
                    psp_found = Some(cand);
                    break;
                }
                d += 4;
            }
        }
        if let Some(fb) = psp_found {
            warnings.push(format!(
                "EXC_RETURN_OVERWRITTEN: LR=0x{lr:08X} 已被 handler 子调用覆盖，已在 PSP+0x{:X} (0x{fb:08X}) 定位硬件异常帧",
                fb - registers.psp
            ));
            (fb, "psp_handler_scan", "basic", 0u32, 32usize)
        } else {
            let base = registers.msp.max(registers.sp);
            warnings.push(format!(
                "EXC_RETURN_MISSING: LR=0x{lr:08X} 不是严格 EXC_RETURN，按当前 handler SP 启发式定位异常栈帧"
            ));
            (base, "handler_sp_heuristic", "basic", 0u32, 32usize)
        }
    } else {
        return None;
    };

    // Fault handlers (e.g. RT-Thread HardFault_Handler, some RTOS wrappers) may push extra
    // callee/EXC_RETURN context onto PSP below the hardware exception frame. When the expected
    // slot lacks a Thumb xPSR, probe a bounded window upward to find the real hardware frame.
    let (base, basic_offset, total_size, frame_type, source) = if strict_exc {
        let expected_sp = base.saturating_add(basic_offset);
        if probe_basic_frame_with_flash_pc(read_memory, expected_sp) {
            (base, basic_offset, total_size, frame_type, source)
        } else {
            let mut found = None;
            let mut delta = basic_offset.saturating_add(8);
            while delta <= basic_offset.saturating_add(256) {
                let cand = base.saturating_add(delta);
                if probe_basic_frame_with_flash_pc(read_memory, cand) {
                    found = Some((delta, base.saturating_add(delta)));
                    break;
                }
                delta += 4;
            }
            if let Some((delta, cand_base)) = found {
                warnings.push(format!(
                    "handler_stack_frame_offset_adjusted: 期望异常帧 @0x{expected_sp:08X} 无有效 Thumb xPSR，已在 PSP/MSP+{delta} (0x{cand_base:08X}) 定位真实硬件异常帧（handler 在栈上保存了额外上下文）"
                ));
                (cand_base, 0u32, 32usize, "basic", source)
            } else {
                (base, basic_offset, total_size, frame_type, source)
            }
        }
    } else {
        (base, basic_offset, total_size, frame_type, source)
    };

    let sp_in_ram = u64::from(base) >= u64::from(ram_base) && u64::from(base) < ram_end;
    let sp_aligned = base % 4 == 0;
    if !sp_in_ram {
        warnings.push(format!(
            "STACK_POINTER_OUT_OF_RAM: 异常帧基址 0x{base:08X} 不在目标 RAM 区间 0x{ram_base:08X}..0x{ram_end:08X}"
        ));
    }
    if !sp_aligned {
        warnings.push(format!(
            "STACK_POINTER_MISALIGNED: 异常帧基址 0x{base:08X} 未按 4 字节对齐"
        ));
    }

    let bytes = match read_memory(base, total_size) {
        Ok(bytes) if bytes.len() >= total_size => bytes,
        Ok(bytes) => {
            warnings.push(format!(
                "EXCEPTION_FRAME_READ_FAILED: 栈帧读取长度不足（期望 {total_size}，实际 {}）@0x{base:08X}",
                bytes.len()
            ));
            return None;
        }
        Err(err) => {
            warnings.push(format!(
                "EXCEPTION_FRAME_READ_FAILED: 无法读取异常栈帧 @0x{base:08X}：{}",
                err.message
            ));
            return None;
        }
    };

    let off = basic_offset as usize;
    let word = |idx: usize| -> u32 {
        let start = off + idx * 4;
        u32::from_le_bytes([
            bytes[start],
            bytes[start + 1],
            bytes[start + 2],
            bytes[start + 3],
        ])
    };
    let raw_words = vec![
        word(0),
        word(1),
        word(2),
        word(3),
        word(4),
        word(5),
        word(6),
        word(7),
    ];
    let frame = ExceptionFrame {
        r0: raw_words[0],
        r1: raw_words[1],
        r2: raw_words[2],
        r3: raw_words[3],
        r12: raw_words[4],
        lr: raw_words[5],
        pc: raw_words[6],
        xpsr: raw_words[7],
    };

    Some(ExceptionFrameInfo {
        base_address: base,
        msp: registers.msp,
        psp: registers.psp,
        exc_return: strict_exc.then_some(lr),
        frame_type: frame_type.to_owned(),
        frame_source: source.to_owned(),
        sp_in_ram,
        sp_aligned,
        basic_offset,
        raw_words,
        frame,
        warnings: warnings.clone(),
    })
}

fn resolve_svd_hit(svd: Option<&SvdDevice>, address: u32) -> Option<AddressLookup> {
    svd.and_then(|model| lookup_address(model, address))
}

fn describe_svd_hit(hit: &AddressLookup) -> String {
    match &hit.register {
        Some(reg) => format!(
            "{}.{} @ 0x{:08X}",
            hit.peripheral,
            reg,
            hit.base_address
                .wrapping_add(hit.register_offset.unwrap_or(0))
        ),
        None => format!(
            "{} + 0x{:X} (base 0x{:08X})",
            hit.peripheral, hit.peripheral_offset, hit.base_address
        ),
    }
}

/// Run full Cortex-M fault diagnosis. Always returns a structured report;
/// never panics on unreadable memory or missing ELF/SVD.
pub fn diagnose_fault(input: FaultDiagnosisInput<'_>) -> FaultDiagnosis {
    let FaultDiagnosisInput {
        registers,
        fault,
        read_memory,
        elf,
        svd,
        ram_base,
        ram_size,
    } = input;

    let mut warnings = Vec::new();

    let cpuid = read_scs_u32(read_memory, SCS_CPUID);
    let icsr = read_scs_u32(read_memory, SCS_ICSR);
    let vtor = read_scs_u32(read_memory, SCS_VTOR);
    let ccr = read_scs_u32(read_memory, SCS_CCR);
    let shcsr = read_scs_u32(read_memory, SCS_SHCSR);
    let cpacr = read_scs_u32(read_memory, SCS_CPACR);

    let cfsr = read_scs_u32(read_memory, SCS_CFSR).unwrap_or(fault.cfsr);
    let hfsr = read_scs_u32(read_memory, SCS_HFSR).unwrap_or(fault.hfsr);
    let dfsr = read_scs_u32(read_memory, SCS_DFSR).unwrap_or(fault.dfsr);
    let mmfar = read_scs_u32(read_memory, SCS_MMFAR).unwrap_or(fault.mmfar);
    let bfar = read_scs_u32(read_memory, SCS_BFAR).unwrap_or(fault.bfar);
    let afsr = read_scs_u32(read_memory, SCS_AFSR).unwrap_or(fault.afsr);

    if icsr.is_none() {
        warnings
            .push("SCS_ICSR_UNAVAILABLE: 无法读取 ICSR (0xE000ED04)，异常号按 0 处理".to_owned());
    }
    if ccr.is_none() {
        warnings.push("SCS_CCR_UNAVAILABLE: 无法读取 CCR (0xE000ED14)".to_owned());
    }
    if cpacr.is_none() {
        warnings.push("SCS_CPACR_UNAVAILABLE: 无法读取 CPACR (0xE000ED88)".to_owned());
    }

    let scs = ScsSnapshot {
        cpuid,
        icsr,
        vtor,
        shcsr,
        ccr,
        cpacr,
        cfsr,
        hfsr,
        dfsr,
        mmfar,
        bfar,
        afsr,
    };

    let exception_number = icsr.map_or(0, |v| (v & 0x1FF) as u16);
    let in_handler = exception_number != 0;
    let active_exception_fault = exception_is_fault(exception_number);
    let cfsr_has_fault = cfsr & CFSR_FAULT_MASK != 0;
    let hfsr_has_fault = hfsr & HFSR_FAULT_MASK != 0;
    let active_fault = active_exception_fault || cfsr_has_fault || hfsr_has_fault || afsr != 0;

    let exception = ExceptionInfo {
        number: exception_number,
        name: exception_name(exception_number),
        active: active_exception_fault,
        in_handler,
        icsr_raw: icsr,
        vect_pending: icsr.map(|v| ((v >> 12) & 0x1FF) as u16),
        isr_pending: icsr.is_some_and(|v| (v >> 22) & 1 != 0),
        rettobase: icsr.is_some_and(|v| (v >> 11) & 1 != 0),
        ipsr_at_fault: None,
    };

    let decoded_bits = decode_bits(cfsr, hfsr, dfsr);
    let bfar_valid = (cfsr >> 15) & 1 != 0;
    let mmfar_valid = (cfsr >> 7) & 1 != 0;
    let mut valid_flags = Vec::new();
    if bfar_valid {
        valid_flags.push(format!("BFARVALID=1: BFAR=0x{bfar:08X} 是有效故障地址"));
    } else {
        valid_flags.push(format!(
            "BFARVALID=0: BFAR=0x{bfar:08X} 仅为原始寄存器值，不能当作有效故障地址"
        ));
    }
    if mmfar_valid {
        valid_flags.push(format!("MMARVALID=1: MMFAR=0x{mmfar:08X} 是有效故障地址"));
    } else {
        valid_flags.push(format!(
            "MMARVALID=0: MMFAR=0x{mmfar:08X} 仅为原始寄存器值，不能当作有效故障地址"
        ));
    }
    let raw_fault = FaultRegisters {
        cfsr,
        hfsr,
        dfsr,
        mmfar,
        bfar,
        afsr,
    };
    let decoded_fault = DecodedFaultRegisters {
        raw: raw_fault,
        decoded_bits,
        valid_flags,
        bfar_valid,
        mmfar_valid,
    };

    let mut frame_warnings = Vec::new();
    let exception_frame = read_exception_frame(
        registers,
        read_memory,
        ram_base,
        ram_size,
        exception_number,
        &mut frame_warnings,
    );
    warnings.extend(frame_warnings);

    let current_pc_resolution = elf.map(|e| e.resolve_address(registers.pc & !1));
    if let Some(res) = &current_pc_resolution {
        for w in &res.warnings {
            if !warnings.contains(w) {
                warnings.push(w.clone());
            }
        }
    }

    let bfar_svd = if bfar_valid {
        resolve_svd_hit(svd, bfar)
    } else {
        None
    };
    let mmfar_svd = if mmfar_valid {
        resolve_svd_hit(svd, mmfar)
    } else {
        None
    };

    let mut fault_location = FaultLocation {
        stacked_pc: None,
        pc_resolution: None,
        caller_lr: None,
        caller_resolution: None,
        current_pc_resolution: current_pc_resolution.clone(),
        bfar_svd: bfar_svd.clone(),
        mmfar_svd: mmfar_svd.clone(),
        warnings: Vec::new(),
    };

    let mut exception = exception;
    if let Some(frame_info) = &exception_frame {
        let stacked_pc = frame_info.frame.pc;
        let stacked_lr = frame_info.frame.lr;
        exception.ipsr_at_fault = Some((frame_info.frame.xpsr & 0x1FF) as u16);
        fault_location.stacked_pc = Some(stacked_pc);
        fault_location.caller_lr = Some(stacked_lr);
        if let Some(elf) = elf {
            let pc_res = elf.resolve_address(stacked_pc & !1);
            for w in &pc_res.warnings {
                if !warnings.contains(w) {
                    warnings.push(w.clone());
                }
            }
            let lr_res = elf.resolve_address(stacked_lr & !1);
            for w in &lr_res.warnings {
                if !warnings.contains(w) {
                    warnings.push(w.clone());
                }
            }
            fault_location.pc_resolution = Some(pc_res);
            fault_location.caller_resolution = Some(lr_res);
        } else {
            warnings.push("ELF 未加载，stacked PC/LR 无法映射到函数与源码行".to_owned());
        }
    } else if active_fault {
        warnings.push(
            "EXCEPTION_FRAME_UNAVAILABLE: 无法定位硬件异常栈帧，故障定位回退到当前 PC".to_owned(),
        );
    }

    // Stack trace: unwind from the faulting context when a stacked frame is
    // available, otherwise unwind current registers.
    let stack_trace = if let Some(elf) = elf {
        if let Some(frame_info) = &exception_frame {
            let mut start = [None; 16];
            start[0] = Some(frame_info.frame.r0);
            start[1] = Some(frame_info.frame.r1);
            start[2] = Some(frame_info.frame.r2);
            start[3] = Some(frame_info.frame.r3);
            start[4] = Some(registers.r4);
            start[5] = Some(registers.r5);
            start[6] = Some(registers.r6);
            start[7] = Some(registers.r7);
            start[8] = Some(registers.r8);
            start[9] = Some(registers.r9);
            start[10] = Some(registers.r10);
            start[11] = Some(registers.r11);
            start[12] = Some(frame_info.frame.r12);
            let frame_size = if frame_info.frame_type == "extended_fp" {
                104u32
            } else {
                32u32
            };
            start[13] = Some(frame_info.base_address.wrapping_add(frame_size));
            start[14] = Some(frame_info.frame.lr);
            start[15] = Some(frame_info.frame.pc & !1);
            elf.unwind_from_registers(&start, read_memory)
        } else {
            elf.unwind_core(registers, read_memory)
        }
    } else {
        StackTrace {
            frames: vec![StackFrame {
                index: 0,
                pc: registers.pc & !1,
                function: None,
                location: None,
                sp: Some(registers.sp),
                lr: Some(registers.lr),
                method: "none".to_owned(),
                confidence: "low".to_owned(),
                warnings: vec!["ELF 未加载，无法符号化/CFI 回溯".to_owned()],
            }],
            truncated: false,
            method: "none".to_owned(),
            confidence: "low".to_owned(),
            warnings: vec!["ELF 未加载，无法符号化/CFI 回溯".to_owned()],
        }
    };
    for w in &stack_trace.warnings {
        if !warnings.contains(w) {
            warnings.push(w.clone());
        }
    }

    let hypotheses = if active_fault {
        build_hypotheses(
            &decoded_fault,
            &scs,
            &exception_frame,
            &fault_location,
            &bfar_svd,
            &mmfar_svd,
            registers,
        )
    } else {
        Vec::new()
    };

    let summary = if active_fault {
        if let Some(top) = hypotheses.first() {
            format!(
                "检测到活动故障（{} / exception #{}）：{}（置信度 {:?}）",
                exception.name, exception.number, top.summary, top.confidence
            )
        } else {
            format!(
                "检测到活动故障（{} / exception #{}），但缺少可识别的状态位",
                exception.name, exception.number
            )
        }
    } else {
        let pc_desc = current_pc_resolution.as_ref().and_then(|res| {
            res.location.as_ref().map(|loc| {
                format!(
                    "{}:{} ({})",
                    loc.file,
                    loc.line,
                    res.function.as_deref().unwrap_or("?")
                )
            })
        });
        match pc_desc {
            Some(desc) => format!(
                "当前未检测到活动故障；目标 PC=0x{:08X} @ {desc}",
                registers.pc & !1
            ),
            None => format!("当前未检测到活动故障；目标 PC=0x{:08X}", registers.pc & !1),
        }
    };

    FaultDiagnosis {
        active_fault,
        summary,
        exception,
        scs_registers: scs,
        fault_registers: decoded_fault,
        exception_frame,
        fault_location,
        stack_trace,
        hypotheses,
        warnings,
        rtos: None,
    }
}

#[allow(clippy::too_many_arguments)]
fn build_hypotheses(
    decoded: &DecodedFaultRegisters,
    scs: &ScsSnapshot,
    frame: &Option<ExceptionFrameInfo>,
    location: &FaultLocation,
    bfar_svd: &Option<AddressLookup>,
    mmfar_svd: &Option<AddressLookup>,
    registers: &CoreRegisters,
) -> Vec<FaultHypothesis> {
    let cfsr = decoded.raw.cfsr;
    let hfsr = decoded.raw.hfsr;
    let bit_set = |bit: u8| (cfsr >> bit) & 1 != 0;
    let hfsr_bit = |bit: u8| (hfsr >> bit) & 1 != 0;
    let bfar = decoded.raw.bfar;
    let mmfar = decoded.raw.mmfar;
    let stacked_pc = location
        .stacked_pc
        .map(|pc| pc & !1)
        .unwrap_or(registers.pc & !1);
    let stacked_pc_thumb = location.stacked_pc.unwrap_or(stacked_pc) & 1 != 0;
    let frame_base = frame.as_ref().map_or(registers.sp, |f| f.base_address);

    let mut candidates: Vec<(u8, u8, FaultHypothesis)> = Vec::new();
    macro_rules! push {
        ($priority:expr, $confidence:expr, $code:expr, $summary:expr, $evidence:expr, $command:expr, $reason:expr $(,)?) => {{
            let conf_rank = match $confidence {
                Confidence::High => 0u8,
                Confidence::Medium => 1u8,
                Confidence::Low => 2u8,
            };
            candidates.push((
                $priority,
                conf_rank,
                FaultHypothesis {
                    rank: 0,
                    code: $code.to_owned(),
                    summary: $summary,
                    supporting_evidence: $evidence,
                    confidence: $confidence,
                    next_action: NextAction {
                        command: $command,
                        reason: $reason,
                    },
                },
            ));
        }};
    }

    if bit_set(9) && bit_set(15) {
        let svd_note = bfar_svd
            .as_ref()
            .map(|hit| format!("，SVD 反解为 {}", describe_svd_hit(hit)))
            .unwrap_or_default();
        let mut evidence = vec![
            format!("CFSR.BFSR.PRECISERR=1, BFARVALID=1"),
            format!("BFAR=0x{bfar:08X}{svd_note}"),
        ];
        if let Some(hit) = bfar_svd {
            evidence.push(format!("BFAR 地址映射: {}", describe_svd_hit(hit)));
        }
        let cmd = match bfar_svd {
            Some(hit) => format!(
                "embedpilot svd get --peripheral {} --register {} --json",
                hit.peripheral,
                hit.register.as_deref().unwrap_or("")
            ),
            None => format!("embedpilot read-mem --address 0x{bfar:08X} --length 16 --json"),
        };
        push!(
            10,
            Confidence::High,
            "PRECISERR_BFARVALID",
            format!("精确数据总线错误：访问非法或不可响应地址 BFAR=0x{bfar:08X}{svd_note}"),
            evidence,
            format!("embedpilot read-mem --address 0x{bfar:08X} --length 16 --json"),
            format!("查看 BFAR=0x{bfar:08X} 的地址映射与指针来源；{cmd}"),
        );
    }

    if bit_set(8) {
        push!(
            15,
            Confidence::High,
            "IBUSERR",
            format!("指令预取总线错误（stacked PC=0x{stacked_pc:08X}）"),
            vec![
                "CFSR.BFSR.IBUSERR=1".to_owned(),
                format!("stacked PC=0x{stacked_pc:08X}"),
            ],
            format!("embedpilot read-mem --address 0x{stacked_pc:08X} --length 32 --json"),
            "检查向量表与异常返回地址是否指向合法 Flash 代码区间".to_owned(),
        );
    }

    if bit_set(17) {
        push!(
            20,
            Confidence::High,
            "INVSTATE",
            format!(
                "无效处理器状态（INVSTATE）：Thumb 状态位错误，stacked PC=0x{stacked_pc:08X}（bit0={}）",
                u8::from(stacked_pc_thumb)
            ),
            vec![
                "CFSR.UFSR.INVSTATE=1".to_owned(),
                format!("stacked PC=0x{stacked_pc:08X}, bit0={}", u8::from(stacked_pc_thumb)),
                format!(
                    "stacked LR=0x{:08X}",
                    location.caller_lr.unwrap_or(0)
                ),
            ],
            format!("embedpilot symbol --address 0x{stacked_pc:08X} --json"),
            "检查 stacked PC/LR 最低位是否为 1（Thumb 位），并检查函数指针类型是否缺少 Thumb 位".to_owned(),
        );
    }

    if bit_set(16) {
        push!(
            25,
            Confidence::High,
            "UNDEFINSTR",
            format!("执行到未定义指令（UNDEFINSTR），stacked PC=0x{stacked_pc:08X}"),
            vec![
                "CFSR.UFSR.UNDEFINSTR=1".to_owned(),
                format!("stacked PC=0x{stacked_pc:08X}"),
            ],
            format!("embedpilot read-mem --address 0x{stacked_pc:08X} --length 16 --json"),
            "读取 stacked PC 附近指令字节，检查是否代码损坏或跳入数据区".to_owned(),
        );
    }

    if bit_set(18) {
        push!(
            26,
            Confidence::High,
            "INVPC",
            format!("异常返回时 PC 无效（INVPC）：异常返回帧可能损坏，frame=0x{frame_base:08X}"),
            vec![
                "CFSR.UFSR.INVPC=1".to_owned(),
                format!("exception frame base=0x{frame_base:08X}"),
            ],
            format!("embedpilot read-mem --address 0x{frame_base:08X} --length 64 --json"),
            "读取异常栈帧内容，检查 stacked PC/LR/xPSR 是否被栈溢出破坏".to_owned(),
        );
    }

    if bit_set(25) {
        let div0_trp = scs.ccr.map(|c| (c >> 4) & 1 != 0);
        let conf = if div0_trp == Some(true) {
            Confidence::High
        } else {
            Confidence::Medium
        };
        let ccr_note = match div0_trp {
            Some(true) => "SCB->CCR.DIV_0_TRP=1（除零陷阱已使能）".to_owned(),
            Some(false) => "SCB->CCR.DIV_0_TRP=0（注意：C 默认除零可能不触发 trap，除非显式使能 DIV_0_TRP；需核对是否由其他路径置位）".to_owned(),
            None => "SCB->CCR.DIV_0_TRP 不可读（需核对是否使能除零陷阱）".to_owned(),
        };
        push!(
            30,
            conf,
            "DIVBYZERO",
            format!("整数除零（DIVBYZERO），stacked PC=0x{stacked_pc:08X}；{ccr_note}"),
            vec![
                "CFSR.UFSR.DIVBYZERO=1".to_owned(),
                ccr_note.clone(),
                format!("stacked PC=0x{stacked_pc:08X}"),
            ],
            format!("embedpilot state --depth 3 --json"),
            "查看 stacked PC 对应源码行与局部变量/除数操作数，确认分母是否在运行时变为 0"
                .to_owned(),
        );
    }

    if bit_set(19) {
        let cp_note = match scs.cpacr {
            Some(cpacr) => format!(
                "CPACR=0x{cpacr:08X}（CP10={}, CP11={}）",
                (cpacr >> 20) & 0x3,
                (cpacr >> 22) & 0x3
            ),
            None => "CPACR 不可读".to_owned(),
        };
        push!(
            35,
            Confidence::High,
            "NOCP",
            format!("协处理器/FPU 未使能（NOCP）；{cp_note}"),
            vec!["CFSR.UFSR.NOCP=1".to_owned(), cp_note],
            "embedpilot read-mem --address 0xE000ED88 --length 4 --json".to_owned(),
            "检查 CPACR CP10/CP11 是否已使能，以及编译选项 -mfloat-abi / __FPU_PRESENT 配置"
                .to_owned(),
        );
    }

    if bit_set(4) || bit_set(12) {
        let mut ev = vec!["CFSR.MSTKERR/STKERR=1".to_owned()];
        if bit_set(4) {
            ev.push("CFSR.MMFSR.MSTKERR=1".to_owned());
        }
        if bit_set(12) {
            ev.push("CFSR.BFSR.STKERR=1".to_owned());
        }
        push!(
            40,
            Confidence::High,
            "STACKING_ERROR",
            format!(
                "异常入栈错误（栈溢出或栈指针损坏），当前 SP=0x{:08X}",
                registers.sp
            ),
            ev,
            format!(
                "embedpilot read-mem --address 0x{:08X} --length 64 --json",
                registers.sp
            ),
            "检查栈空间是否溢出、SP/MSP/PSP 是否被破坏或指向非法 RAM".to_owned(),
        );
    }

    if bit_set(3) || bit_set(11) || bit_set(5) || bit_set(13) {
        let mut ev = vec!["CFSR.MUNSTKERR/UNSTKERR/LSPERR/MLSPERR=1".to_owned()];
        if bit_set(5) {
            ev.push("CFSR.MMFSR.MLSPERR=1".to_owned());
        }
        if bit_set(13) {
            ev.push("CFSR.BFSR.LSPERR=1".to_owned());
        }
        push!(
            42,
            Confidence::High,
            "UNSTACKING_ERROR",
            format!(
                "异常返回解栈错误（栈帧损坏或栈指针非法），当前 SP=0x{:08X}",
                registers.sp
            ),
            ev,
            format!(
                "embedpilot read-mem --address 0x{:08X} --length 64 --json",
                registers.sp
            ),
            "检查异常返回时栈帧内容、SP 是否越界或被覆盖".to_owned(),
        );
    }

    if bit_set(7) || bit_set(1) || bit_set(0) {
        let mm_note = mmfar_svd
            .as_ref()
            .map(|hit| format!("，SVD 反解为 {}", describe_svd_hit(hit)))
            .unwrap_or_default();
        let mut ev = vec!["CFSR.MMFSR 内存管理违例".to_owned()];
        if bit_set(0) {
            ev.push("IACCVIOL=1".to_owned());
        }
        if bit_set(1) {
            ev.push("DACCVIOL=1".to_owned());
        }
        if bit_set(7) {
            ev.push(format!("MMARVALID=1, MMFAR=0x{mmfar:08X}{mm_note}"));
        }
        push!(
            44,
            Confidence::High,
            "MEM_MANAGE_VIOLATION",
            format!("内存管理异常（MPU/XN 违例）MMFAR=0x{mmfar:08X}{mm_note}"),
            ev,
            format!("embedpilot read-mem --address 0x{mmfar:08X} --length 16 --json"),
            "检查 MMFAR 地址与 MPU 区域配置".to_owned(),
        );
    }

    if bit_set(24) {
        push!(
            46,
            Confidence::Medium,
            "UNALIGNED_ACCESS",
            format!("非对齐内存访问（UNALIGNED），stacked PC=0x{stacked_pc:08X}"),
            vec!["CFSR.UFSR.UNALIGNED=1".to_owned()],
            format!("embedpilot read-mem --address 0x{stacked_pc:08X} --length 16 --json"),
            "检查非对齐指针强转或结构体打包访问".to_owned(),
        );
    }

    if bit_set(10) {
        push!(
            48,
            Confidence::Medium,
            "IMPRECISERR",
            "非精确数据总线错误（IMPRECISERR）：BFAR 无效，无法直接定位故障地址".to_owned(),
            vec!["CFSR.BFSR.IMPRECISERR=1, BFARVALID=0".to_owned()],
            "embedpilot read-mem --address 0xE000ED28 --length 24 --json".to_owned(),
            "检查近期总线写入与调用栈；可开启 DISDEFWBUF 以获得精确错误".to_owned(),
        );
    }

    if hfsr_bit(1) {
        push!(
            50,
            Confidence::High,
            "VECTTBL",
            "向量表读取总线错误（VECTTBL）".to_owned(),
            vec!["HFSR.VECTTBL=1".to_owned()],
            format!(
                "embedpilot read-mem --address 0x{:08X} --length 64 --json",
                scs.vtor.unwrap_or(0x0800_0000)
            ),
            "检查 VTOR 与向量表地址映射是否合法".to_owned(),
        );
    }

    let cfsr_specific = cfsr & !((1u32 << 7) | (1u32 << 15));
    if hfsr_bit(30) && cfsr_specific == 0 && !hfsr_bit(1) {
        push!(
            60,
            Confidence::Medium,
            "FORCED_HARDFAULT",
            "仅 HFSR.FORCED 置位且无具体 CFSR 状态位：HardFault 由其他可配置异常升级而来"
                .to_owned(),
            vec![
                "HFSR.FORCED=1".to_owned(),
                format!("CFSR=0x{cfsr:08X}（无具体状态位）"),
                format!(
                    "SHCSR=0x{:08X}（MEMFAULTENA={}, BUSFAULTENA={}, USGFAULTENA={}）",
                    scs.shcsr.unwrap_or(0),
                    u8::from(scs.shcsr.is_some_and(|v| (v >> 16) & 1 != 0)),
                    u8::from(scs.shcsr.is_some_and(|v| (v >> 17) & 1 != 0)),
                    u8::from(scs.shcsr.is_some_and(|v| (v >> 18) & 1 != 0)),
                ),
            ],
            "embedpilot read-mem --address 0xE000ED24 --length 32 --json".to_owned(),
            "检查 SHCSR 使能位与其它状态寄存器/栈帧，确认被升级的原始异常来源".to_owned(),
        );
    }

    if candidates.is_empty() {
        push!(
            90,
            Confidence::Low,
            "UNCLASSIFIED_FAULT",
            format!(
                "检测到活动故障（{}），但未匹配已知 CFSR/HFSR 状态位",
                exception_name(0)
            ),
            vec![format!("CFSR=0x{cfsr:08X}"), format!("HFSR=0x{hfsr:08X}"),],
            "embedpilot state --json".to_owned(),
            "检查完整寄存器、栈帧与调用栈进一步定位".to_owned(),
        );
    }

    candidates.sort_by_key(|(priority, conf_rank, _)| (*priority, *conf_rank));
    candidates.truncate(3);
    candidates
        .into_iter()
        .enumerate()
        .map(|(idx, (_, _, mut hyp))| {
            hyp.rank = (idx + 1) as u8;
            hyp
        })
        .collect()
}

// -------------------------------------------------------------------------
// Legacy M0 trait / report types (kept for contract compatibility)
// -------------------------------------------------------------------------

/// Structured Cortex-M fault report (legacy simple form).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FaultReport {
    pub registers: FaultRegisters,
    pub frame: Option<ExceptionFrame>,
    pub fault_pc: Option<u32>,
    pub hypotheses: Vec<FaultHypothesis>,
}

/// Port that turns fault registers + stacked frame into a bit-decoded report.
pub trait FaultDecoder: Send + Sync {
    fn decode(&self, registers: &FaultRegisters, frame: Option<&ExceptionFrame>) -> FaultReport;
}

/// Default stateless decoder implementing [`FaultDecoder`].
#[derive(Debug, Default, Clone, Copy)]
pub struct DefaultFaultDecoder;

impl FaultDecoder for DefaultFaultDecoder {
    fn decode(&self, registers: &FaultRegisters, frame: Option<&ExceptionFrame>) -> FaultReport {
        let bits = decode_bits(registers.cfsr, registers.hfsr, registers.dfsr);
        let mut hypotheses = Vec::new();
        let mut rank = 1u8;
        for bit in bits.iter().take(3) {
            hypotheses.push(FaultHypothesis {
                rank,
                code: bit.name.clone(),
                summary: bit.description.clone(),
                supporting_evidence: vec![format!("{}.{}", bit.register, bit.name)],
                confidence: Confidence::Medium,
                next_action: NextAction {
                    command: "embedpilot diagnose --json".to_owned(),
                    reason: "执行完整故障诊断获取栈帧与源码行".to_owned(),
                },
            });
            rank += 1;
        }
        FaultReport {
            registers: *registers,
            frame: frame.copied(),
            fault_pc: frame.map(|f| f.pc & !1),
            hypotheses,
        }
    }
}

/// Convenience helper for source location summary used in tests/CLI.
pub fn describe_location(location: Option<&SourceLocation>, function: Option<&str>) -> String {
    match (location, function) {
        (Some(loc), Some(func)) => format!("{}:{} ({})", loc.file, loc.line, func),
        (Some(loc), None) => format!("{}:{}", loc.file, loc.line),
        (None, Some(func)) => format!("<no line info> ({func})"),
        (None, None) => "<unknown>".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strict_exc_return_accepts_valid_and_rejects_reset_lr() {
        assert!(is_exc_return(0xFFFF_FFF9));
        assert!(is_exc_return(0xFFFF_FFFD));
        assert!(is_exc_return(0xFFFF_FFE1));
        assert!(!is_exc_return(0xFFFF_FFFF));
        assert!(!is_exc_return(0x0800_0401));
        assert!(!is_exc_return(0xFFFF_FFF0));
    }

    #[test]
    fn decode_bits_reports_expected_names() {
        let bits = decode_bits(0x0200_0000, 0x4000_0000, 0);
        let names: Vec<&str> = bits.iter().map(|b| b.name.as_str()).collect();
        assert!(names.contains(&"DIVBYZERO"));
        assert!(names.contains(&"FORCED"));
    }
}
