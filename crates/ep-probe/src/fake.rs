//! In-memory Cortex-M simulator used for M0 unit tests and CLI demos.
//!
//! The fake models a GD32F303VE by default: 512 KiB Flash at `0x0800_0000` and
//! 64 KiB SRAM at `0x2000_0000`, including a reset vector table, core registers,
//! halt/running state, breakpoints, HardFault injection and a dropped-data flag.
//! It never touches real USB or hardware.

use std::any::Any;
use std::time::Duration;

use ep_core::{
    codes, BackendKind, CoreRegisters, ErrorCategory, ErrorInfo, ExceptionFrame, FaultRegisters,
    ProbeCapabilities, StopId, StopInfo, StopReason, TargetInfo, TargetRunState, TraceCapability,
    UsbSpeed,
};

use crate::backend::{
    BackendFactory, BreakpointInfo, ConnectInfo, FirmwareFormat, FlashProgramRequest,
    FlashProgramResult, ProbeBackend, ProbeDescriptor, ProbeSelector, SwoSource, TraceSource,
};

/// Default probe serial used by the virtual fake probe.
pub const DEFAULT_FAKE_SERIAL: &str = "FAKE-GD32F303VE-0001";

/// Default hardware breakpoint comparator count (Cortex-M FPB).
pub const DEFAULT_BREAKPOINT_LIMIT: usize = 6;

/// Default HardFault vector handler address (Thumb bit cleared).
pub const DEFAULT_HARDFAULT_HANDLER: u32 = 0x0800_0500;

/// Default reset handler address (Thumb bit cleared).
pub const DEFAULT_RESET_HANDLER: u32 = 0x0800_0400;

/// EXC_RETURN value: return to Thread mode using MSP with a basic stack frame.
pub const EXC_RETURN_THREAD_MSP: u32 = 0xFFFF_FFF9;
/// EXC_RETURN value: return to Thread mode using PSP with a basic stack frame.
pub const EXC_RETURN_THREAD_PSP: u32 = 0xFFFF_FFFD;
/// EXC_RETURN value: return to Thread mode using MSP with an extended FPU frame.
pub const EXC_RETURN_THREAD_MSP_FP: u32 = 0xFFFF_FFE9;
/// EXC_RETURN value: return to Thread mode using PSP with an extended FPU frame.
pub const EXC_RETURN_THREAD_PSP_FP: u32 = 0xFFFF_FFED;

/// Simulated SCS address range mapped into `FakeBackend::read_memory/write_memory`.
pub const FAKE_SCS_BASE: u32 = 0xE000_ED00;
pub const FAKE_SCS_SIZE: usize = 0x100;
/// Simulated peripheral address range (GD32 APB/AHB window) for `periph` demos/tests.
pub const FAKE_PERIPH_BASE: u32 = 0x4000_0000;
pub const FAKE_PERIPH_SIZE: usize = 0x0010_0000;

/// Fault scenarios injectable into [`FakeBackend`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HardFaultMode {
    /// Precise bus error with valid BFAR.
    PreciserrBfar,
    /// UsageFault DIVBYZERO escalated to HardFault.
    DivideByZero,
    /// UsageFault INVSTATE (Thumb bit error).
    UsageFaultInvState,
    /// UsageFault UNDEFINSTR.
    UsageFaultUndefInstr,
    /// UsageFault INVPC.
    UsageFaultInvPc,
    /// UsageFault NOCP (FPU/coprocessor disabled).
    UsageFaultNoCp,
    /// UsageFault UNALIGNED.
    Unaligned,
    /// BusFault STKERR (exception stacking error).
    StackingError,
    /// MemManage DACCVIOL + MMARVALID.
    MemManageMmarValid,
    /// Only HFSR.FORCED set (no CFSR status bits).
    ForcedOnly,
    /// No fault registers / thread mode.
    None,
}

/// Rich fault injection scenario for [`FakeBackend::inject_fault_scenario`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FaultScenario {
    pub mode: HardFaultMode,
    pub stacked_pc: Option<u32>,
    pub stacked_lr: Option<u32>,
    pub bfar: Option<u32>,
    pub mmfar: Option<u32>,
    pub ccr: Option<u32>,
    pub cpacr: Option<u32>,
    pub shcsr: Option<u32>,
    pub exception_number: u16,
    pub use_psp: bool,
    pub extended_fp: bool,
}

impl Default for FaultScenario {
    fn default() -> Self {
        Self {
            mode: HardFaultMode::PreciserrBfar,
            stacked_pc: None,
            stacked_lr: None,
            bfar: None,
            mmfar: None,
            ccr: None,
            cpacr: None,
            shcsr: None,
            exception_number: 3,
            use_psp: false,
            extended_fp: false,
        }
    }
}

impl FaultScenario {
    pub fn from_mode(mode: HardFaultMode) -> Self {
        Self {
            mode,
            exception_number: if mode == HardFaultMode::None { 0 } else { 3 },
            ..Self::default()
        }
    }

    pub fn stacked_pc(mut self, pc: u32) -> Self {
        self.stacked_pc = Some(pc);
        self
    }

    pub fn stacked_lr(mut self, lr: u32) -> Self {
        self.stacked_lr = Some(lr);
        self
    }

    pub fn bfar(mut self, bfar: u32) -> Self {
        self.bfar = Some(bfar);
        self
    }

    pub fn mmfar(mut self, mmfar: u32) -> Self {
        self.mmfar = Some(mmfar);
        self
    }

    pub fn ccr(mut self, ccr: u32) -> Self {
        self.ccr = Some(ccr);
        self
    }

    pub fn cpacr(mut self, cpacr: u32) -> Self {
        self.cpacr = Some(cpacr);
        self
    }

    pub fn shcsr(mut self, shcsr: u32) -> Self {
        self.shcsr = Some(shcsr);
        self
    }

    pub fn use_psp(mut self, use_psp: bool) -> Self {
        self.use_psp = use_psp;
        self
    }

    pub fn extended_fp(mut self, extended_fp: bool) -> Self {
        self.extended_fp = extended_fp;
        self
    }
}

/// Configuration for [`FakeBackend`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FakeConfig {
    pub target: TargetInfo,
    pub probe_serial: String,
    pub reset_handler: u32,
    pub hardfault_handler: u32,
    pub breakpoint_limit: usize,
    pub simulated_latency: Duration,
}

impl Default for FakeConfig {
    fn default() -> Self {
        Self {
            target: TargetInfo::gd32f303ve(),
            probe_serial: DEFAULT_FAKE_SERIAL.to_owned(),
            reset_handler: DEFAULT_RESET_HANDLER,
            hardfault_handler: DEFAULT_HARDFAULT_HANDLER,
            breakpoint_limit: DEFAULT_BREAKPOINT_LIMIT,
            simulated_latency: Duration::ZERO,
        }
    }
}

/// Parameters injected by [`FakeBackend::inject_hardfault_with`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HardFaultInjection {
    /// Combined CFSR (MMFSR + BFSR + UFSR).
    pub cfsr: u32,
    pub hfsr: u32,
    pub dfsr: u32,
    pub mmfar: u32,
    pub bfar: u32,
    pub afsr: u32,
}

impl Default for HardFaultInjection {
    fn default() -> Self {
        // PRECISERR (bit 9, 0x200) | BFARVALID (bit 15, 0x8000) = 0x8200.
        // HFSR.FORCED (bit 30, 0x4000_0000).
        // BFAR points just past the 64 KiB SRAM (a classic illegal write target).
        Self {
            cfsr: 0x0000_8200,
            hfsr: 0x4000_0000,
            dfsr: 0,
            mmfar: 0,
            bfar: 0x2001_0000,
            afsr: 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MemoryRegion {
    Flash,
    Ram,
    Peripheral,
    Scs,
}

/// Cortex-M virtual probe backend.
#[derive(Debug, Clone)]
pub struct FakeBackend {
    config: FakeConfig,
    connected: bool,
    run_state: TargetRunState,
    stop_id: StopId,
    last_stop_reason: Option<StopReason>,
    registers: CoreRegisters,
    exception_frame: Option<ExceptionFrame>,
    flash: Vec<u8>,
    ram: Vec<u8>,
    peripheral: Vec<u8>,
    scs: Vec<u8>,
    breakpoints: Vec<u32>,
    dropped_data: bool,
    stop_id_bump_on_read: Option<usize>,
    resume_on_read: Option<usize>,
    read_hook_counter: usize,
    simulated_target_dropped: u64,
    fail_read_addr: Option<u32>,
    fail_read_remaining: usize,
}

impl Default for FakeBackend {
    fn default() -> Self {
        Self::new()
    }
}

/// Capabilities reported by the virtual fake probe.
pub fn fake_capabilities() -> ProbeCapabilities {
    ProbeCapabilities {
        trace: TraceCapability {
            swo_itm: false,
            rtt_hostside: true,
            etm_stream: false,
            etb_mtb: false,
            max_swo_hz: 0,
        },
        swd: true,
        jtag: false,
        halt_resume: true,
        memory_access: true,
        core_registers: true,
        hardware_breakpoints: DEFAULT_BREAKPOINT_LIMIT as u32,
        // M1 fake simulates Flash programming/erase on its in-memory Flash image.
        flash_program: true,
        swd_frequency_hz: Some(4_000_000),
        vtref_mv: Some(3300),
        usb_speed: Some(UsbSpeed::High),
    }
}

impl FakeBackend {
    pub fn new() -> Self {
        Self::with_config(FakeConfig::default())
    }

    pub fn with_config(config: FakeConfig) -> Self {
        let flash = vec![0u8; config.target.flash_size as usize];
        let ram = vec![0u8; config.target.ram_size as usize];
        let peripheral = vec![0u8; FAKE_PERIPH_SIZE];
        let scs = vec![0u8; FAKE_SCS_SIZE];
        let mut backend = Self {
            config,
            connected: false,
            run_state: TargetRunState::Halted,
            stop_id: StopId::ZERO,
            last_stop_reason: None,
            registers: CoreRegisters::default(),
            exception_frame: None,
            flash,
            ram,
            peripheral,
            scs,
            breakpoints: Vec::new(),
            dropped_data: false,
            stop_id_bump_on_read: None,
            resume_on_read: None,
            read_hook_counter: 0,
            simulated_target_dropped: 0,
            fail_read_addr: None,
            fail_read_remaining: 0,
        };
        backend.init_vector_table();
        backend.init_scs_defaults();
        backend.init_fake_rtt();
        backend
    }

    /// Default simulated RTT control block base inside Fake SRAM.
    pub const FAKE_RTT_CB_ADDR: u32 = 0x2000_E000;
    /// Default simulated RTT Up[0] ring buffer address and size.
    pub const FAKE_RTT_BUF_ADDR: u32 = 0x2000_E100;
    pub const FAKE_RTT_BUF_SIZE: u32 = 1024;
    /// Default simulated RTT Down[0] ring buffer address and size.
    pub const FAKE_RTT_DOWN_BUF_ADDR: u32 = 0x2000_E500;

    fn ram_u32(&self, addr: u32) -> u32 {
        let off = (addr.wrapping_sub(self.config.target.ram_base)) as usize;
        self.ram
            .get(off..off + 4)
            .map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
            .unwrap_or(0)
    }

    fn ram_write(&mut self, addr: u32, bytes: &[u8]) {
        if !self.config.target.contains_ram(addr, bytes.len()) {
            return;
        }
        let off = (addr.wrapping_sub(self.config.target.ram_base)) as usize;
        self.ram[off..off + bytes.len()].copy_from_slice(bytes);
    }

    fn ram_write_u32(&mut self, addr: u32, value: u32) {
        self.ram_write(addr, &value.to_le_bytes());
    }

    fn init_fake_rtt(&mut self) {
        let cb = Self::FAKE_RTT_CB_ADDR;
        self.ram_write(cb, &[0u8; 72]);
        let mut id = [0u8; 16];
        id[..10].copy_from_slice(b"SEGGER RTT");
        self.ram_write(cb, &id);
        self.ram_write_u32(cb + 16, 1); // MaxNumUpBuffers
        self.ram_write_u32(cb + 20, 1); // MaxNumDownBuffers

        // Up[0] at CB + 24 (24-byte descriptor).
        let up = cb + 24;
        self.ram_write_u32(up, 0); // sName
        self.ram_write_u32(up + 4, Self::FAKE_RTT_BUF_ADDR);
        self.ram_write_u32(up + 8, Self::FAKE_RTT_BUF_SIZE);
        self.ram_write_u32(up + 12, 0); // WrOff
        self.ram_write_u32(up + 16, 0); // RdOff
        self.ram_write_u32(up + 20, 0); // Flags = NO_BLOCK_SKIP

        // Down[0] at CB + 48.
        let down = cb + 48;
        self.ram_write_u32(down, 0);
        self.ram_write_u32(down + 4, Self::FAKE_RTT_DOWN_BUF_ADDR);
        self.ram_write_u32(down + 8, 1024);
        self.ram_write_u32(down + 12, 0);
        self.ram_write_u32(down + 16, 0);
        self.ram_write_u32(down + 20, 0);
    }

    /// Test helper: simulate the target firmware writing `bytes` into Up
    /// channel `channel`'s ring buffer according to its `Flags` mode.
    /// Returns number of bytes actually written into the buffer; bytes dropped
    /// by target-side mode 0 (`NO_BLOCK_SKIP`) are accumulated into
    /// `simulated_target_dropped()`.
    pub fn push_rtt_data(&mut self, channel: usize, bytes: &[u8]) -> usize {
        if channel > 31 || bytes.is_empty() {
            return 0;
        }
        let desc = Self::FAKE_RTT_CB_ADDR + 24 + (channel as u32) * 24;
        let buf_addr = self.ram_u32(desc + 4);
        let size = self.ram_u32(desc + 8);
        let flags = self.ram_u32(desc + 20);
        if size == 0 || buf_addr == 0 {
            return 0;
        }
        let mut wr = self.ram_u32(desc + 12) % size;
        let rd = self.ram_u32(desc + 16) % size;
        let free = if rd > wr {
            rd - wr - 1
        } else {
            size - wr + rd - 1
        };
        let mode = flags & 3;
        let to_write = match mode {
            0 => {
                if (bytes.len() as u32) > free {
                    self.simulated_target_dropped += bytes.len() as u64;
                    return 0;
                }
                bytes.len()
            }
            _ => {
                let n = bytes.len().min(free as usize);
                self.simulated_target_dropped += (bytes.len() - n) as u64;
                n
            }
        };
        for &b in &bytes[..to_write] {
            self.ram_write(buf_addr + wr, &[b]);
            wr = (wr + 1) % size;
        }
        self.ram_write_u32(desc + 12, wr);
        to_write
    }

    /// Convenience alias simulating target write to RTT Up channel 0.
    pub fn simulate_target_rtt_write(&mut self, bytes: &[u8]) -> usize {
        self.push_rtt_data(0, bytes)
    }

    pub fn simulated_target_dropped(&self) -> u64 {
        self.simulated_target_dropped
    }

    /// Test helper: write raw bytes directly into simulated target SRAM
    /// (simulates firmware updating a global variable without host L2 policy).
    pub fn set_memory_value(&mut self, address: u32, bytes: &[u8]) {
        self.ram_write(address, bytes);
    }

    /// Test helper: directly patch simulated Flash bytes without host policy
    /// (simulates external flash modification / out-of-band programmer).
    pub fn set_flash_value(&mut self, address: u32, bytes: &[u8]) {
        if !self.config.target.contains_flash(address, bytes.len()) {
            return;
        }
        let off = (address - self.config.target.flash_base) as usize;
        self.flash[off..off + bytes.len()].copy_from_slice(bytes);
    }

    /// Test helper: make the next `count` `read_memory` calls overlapping
    /// `address` fail (simulates transient probe read failure -> CSV `ERR`).
    pub fn arm_read_failure(&mut self, address: u32, count: usize) {
        self.fail_read_addr = Some(address);
        self.fail_read_remaining = count;
    }

    fn init_scs_defaults(&mut self) {
        // CPUID: Cortex-M4 r0p1 (0x410FC241).
        self.write_scs_u32(0x00, 0x410F_C241);
        // VTOR: flash base.
        self.write_scs_u32(0x08, self.config.target.flash_base);
        // CCR: STKALIGN enabled, DIV_0_TRP disabled by default.
        self.write_scs_u32(0x14, 0x0000_0200);
        // ICSR / SHCSR / CPACR default 0.
        self.write_scs_u32(0x04, 0);
        self.write_scs_u32(0x24, 0);
        self.write_scs_u32(0x88, 0);
    }

    fn write_scs_u32(&mut self, offset: usize, value: u32) {
        if let Some(slice) = self.scs.get_mut(offset..offset + 4) {
            slice.copy_from_slice(&value.to_le_bytes());
        }
    }

    fn read_scs_u32(&self, offset: usize) -> u32 {
        self.scs
            .get(offset..offset + 4)
            .map(|slice| u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
            .unwrap_or(0)
    }

    fn maybe_fire_read_hook(&mut self) {
        self.read_hook_counter = self.read_hook_counter.saturating_add(1);
        if let Some(threshold) = self.stop_id_bump_on_read {
            if self.read_hook_counter >= threshold {
                self.stop_id_bump_on_read = None;
                self.stop_id = self.stop_id.next();
            }
        }
        if let Some(threshold) = self.resume_on_read {
            if self.read_hook_counter >= threshold {
                self.resume_on_read = None;
                self.run_state = TargetRunState::Running;
            }
        }
    }

    /// Test hook: bump `stop_id` after `reads` backend read calls (simulates
    /// target changing generation mid-snapshot).
    pub fn arm_stop_id_bump_after_reads(&mut self, reads: usize) {
        self.stop_id_bump_on_read = Some(reads.max(1));
        self.read_hook_counter = 0;
    }

    /// Test hook: switch target to running after `reads` backend read calls.
    pub fn arm_resume_after_reads(&mut self, reads: usize) {
        self.resume_on_read = Some(reads.max(1));
        self.read_hook_counter = 0;
    }

    /// Initialize the Cortex-M vector table at the start of Flash:
    /// `[0] = initial MSP (top of SRAM)`, `[1] = Reset_Handler | Thumb bit`,
    /// `[2] = NMI_Handler | Thumb bit`, `[3] = HardFault_Handler | Thumb bit`.
    fn init_vector_table(&mut self) {
        let top_of_ram = self
            .config
            .target
            .ram_base
            .wrapping_add(self.config.target.ram_size);
        let reset = self.config.reset_handler | 1;
        let nmi = self.config.reset_handler.wrapping_add(0x80) | 1;
        let hardfault = self.config.hardfault_handler | 1;
        self.write_flash_offset_u32(0, top_of_ram);
        self.write_flash_offset_u32(4, reset);
        self.write_flash_offset_u32(8, nmi);
        self.write_flash_offset_u32(12, hardfault);
        // Place a Thumb NOP (0xBF00) at each handler entry so `step` decodes 16-bit instructions.
        let flash_base = u64::from(self.config.target.flash_base);
        if let Some(offset) = self.region_offset(
            MemoryRegion::Flash,
            u64::from(self.config.reset_handler).saturating_sub(flash_base) as usize,
        ) {
            self.write_flash_offset_u16(offset, 0xBF00);
        }
        if let Some(offset) = self.region_offset(
            MemoryRegion::Flash,
            u64::from(self.config.hardfault_handler).saturating_sub(flash_base) as usize,
        ) {
            self.write_flash_offset_u16(offset, 0xBF00);
        }
    }

    fn region_offset(&self, region: MemoryRegion, offset: usize) -> Option<usize> {
        let len = match region {
            MemoryRegion::Flash => self.flash.len(),
            MemoryRegion::Ram => self.ram.len(),
            MemoryRegion::Peripheral => self.peripheral.len(),
            MemoryRegion::Scs => self.scs.len(),
        };
        if offset < len {
            Some(offset)
        } else {
            None
        }
    }

    fn write_flash_offset_u32(&mut self, offset: usize, value: u32) {
        if let Some(slice) = self.flash.get_mut(offset..offset + 4) {
            slice.copy_from_slice(&value.to_le_bytes());
        }
    }

    fn write_flash_offset_u16(&mut self, offset: usize, value: u16) {
        if let Some(slice) = self.flash.get_mut(offset..offset + 2) {
            slice.copy_from_slice(&value.to_le_bytes());
        }
    }

    fn read_flash_offset_u32(&self, offset: usize) -> Option<u32> {
        self.flash
            .get(offset..offset + 4)
            .map(|slice| u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
    }

    fn read_flash_offset_u16(&self, offset: usize) -> Option<u16> {
        self.flash
            .get(offset..offset + 2)
            .map(|slice| u16::from_le_bytes([slice[0], slice[1]]))
    }

    pub fn config(&self) -> &FakeConfig {
        &self.config
    }

    pub fn is_connected(&self) -> bool {
        self.connected
    }

    pub fn set_simulated_latency(&mut self, latency: Duration) {
        self.config.simulated_latency = latency;
    }

    /// Test helper: set or clear the simulated "dropped data" marker.
    pub fn set_dropped_data(&mut self, dropped: bool) {
        self.dropped_data = dropped;
    }

    /// Test helper: read the simulated "dropped data" marker.
    pub fn dropped_data(&self) -> bool {
        self.dropped_data
    }

    /// Test helper: snapshot of current fault status registers (from SCS memory).
    pub fn fault_registers(&self) -> FaultRegisters {
        FaultRegisters {
            cfsr: self.read_scs_u32(0x28),
            hfsr: self.read_scs_u32(0x2C),
            dfsr: self.read_scs_u32(0x30),
            mmfar: self.read_scs_u32(0x34),
            bfar: self.read_scs_u32(0x38),
            afsr: self.read_scs_u32(0x3C),
        }
    }

    /// Test helper: snapshot of the stacked exception frame, if any.
    pub fn exception_frame(&self) -> Option<ExceptionFrame> {
        self.exception_frame
    }

    /// Test helper: inject a default Cortex-M HardFault (sets CFSR/HFSR/BFAR and
    /// pushes the standard 8-word exception frame; jumps PC to HardFault_Handler).
    pub fn inject_hardfault(&mut self) -> Result<StopInfo, ErrorInfo> {
        self.inject_hardfault_with(HardFaultInjection::default())
    }

    /// Test helper: inject a HardFault with explicit fault register values.
    pub fn inject_hardfault_with(
        &mut self,
        injection: HardFaultInjection,
    ) -> Result<StopInfo, ErrorInfo> {
        let pc = self.registers.pc;
        let lr = self.registers.lr;
        self.inject_fault_internal(injection, pc, lr, None, None, None, 3, false, false)
    }

    /// Test helper: inject a HardFault with explicit fault register values and
    /// a custom stacked PC/LR (for mapping fault PC to a real function).
    pub fn inject_hardfault_at(
        &mut self,
        injection: HardFaultInjection,
        stacked_pc: u32,
        stacked_lr: u32,
    ) -> Result<StopInfo, ErrorInfo> {
        self.inject_fault_internal(
            injection, stacked_pc, stacked_lr, None, None, None, 3, false, false,
        )
    }

    /// Test helper: inject a realistic fault scenario (mode + stacked PC/LR +
    /// optional CCR/CPACR/SHCSR/PSP/FPU frame settings).
    pub fn inject_fault_scenario(
        &mut self,
        scenario: &FaultScenario,
    ) -> Result<StopInfo, ErrorInfo> {
        let (cfsr, hfsr, bfar, mmfar) = match scenario.mode {
            HardFaultMode::PreciserrBfar => (
                0x0000_8200,
                0x4000_0000,
                scenario.bfar.unwrap_or(0x2001_0000),
                0,
            ),
            HardFaultMode::DivideByZero => (0x0200_0000, 0x4000_0000, 0, 0),
            HardFaultMode::UsageFaultInvState => (0x0002_0000, 0x4000_0000, 0, 0),
            HardFaultMode::UsageFaultUndefInstr => (0x0001_0000, 0x4000_0000, 0, 0),
            HardFaultMode::UsageFaultInvPc => (0x0004_0000, 0x4000_0000, 0, 0),
            HardFaultMode::UsageFaultNoCp => (0x0008_0000, 0x4000_0000, 0, 0),
            HardFaultMode::Unaligned => (0x0100_0000, 0x4000_0000, 0, 0),
            HardFaultMode::StackingError => (0x0000_1000, 0x4000_0000, 0, 0),
            HardFaultMode::MemManageMmarValid => (
                0x0000_0082,
                0x4000_0000,
                0,
                scenario.mmfar.unwrap_or(0x4001_1400),
            ),
            HardFaultMode::ForcedOnly => (0, 0x4000_0000, 0, 0),
            HardFaultMode::None => (0, 0, 0, 0),
        };
        let injection = HardFaultInjection {
            cfsr,
            hfsr,
            dfsr: 0,
            mmfar,
            bfar,
            afsr: 0,
        };
        let stacked_pc = scenario.stacked_pc.unwrap_or(self.registers.pc);
        let stacked_lr = scenario.stacked_lr.unwrap_or(self.registers.lr);
        self.inject_fault_internal(
            injection,
            stacked_pc,
            stacked_lr,
            scenario.ccr,
            scenario.cpacr,
            scenario.shcsr,
            scenario.exception_number,
            scenario.use_psp,
            scenario.extended_fp,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn inject_fault_internal(
        &mut self,
        injection: HardFaultInjection,
        stacked_pc: u32,
        stacked_lr: u32,
        ccr: Option<u32>,
        cpacr: Option<u32>,
        shcsr: Option<u32>,
        exception_number: u16,
        use_psp: bool,
        extended_fp: bool,
    ) -> Result<StopInfo, ErrorInfo> {
        self.ensure_connected()?;
        self.apply_latency();

        let old_xpsr = self.registers.xpsr;
        let ram_base = u64::from(self.config.target.ram_base);
        let ram_end = ram_base + u64::from(self.config.target.ram_size);
        let top_of_ram = self
            .config
            .target
            .ram_base
            .wrapping_add(self.config.target.ram_size);
        let frame_size: u32 = if extended_fp { 104 } else { 32 };
        let basic_offset: usize = if extended_fp { 72 } else { 0 };
        let active_sp = if use_psp {
            self.registers.psp
        } else {
            self.registers.msp
        };
        let mut sp = if active_sp == 0 {
            self.current_sp()
        } else {
            active_sp
        };
        let sp64 = u64::from(sp);
        if sp64 < ram_base + u64::from(frame_size) || sp64 > ram_end {
            sp = top_of_ram;
        }
        let frame_addr = sp.saturating_sub(frame_size) & !0x7;
        if u64::from(frame_addr) >= ram_base + u64::from(frame_size)
            && u64::from(frame_addr) < ram_end
        {
            let offset = (frame_addr - self.config.target.ram_base) as usize;
            let frame = ExceptionFrame {
                r0: self.registers.r0,
                r1: self.registers.r1,
                r2: self.registers.r2,
                r3: self.registers.r3,
                r12: self.registers.r12,
                lr: stacked_lr,
                pc: stacked_pc,
                xpsr: old_xpsr | 0x0100_0000,
            };
            if extended_fp {
                // Zero the FPU extended area (s0..s15, FPSCR, reserved).
                if let Some(slice) = self.ram.get_mut(offset..offset + 72) {
                    slice.fill(0);
                }
            }
            let words = [
                frame.r0, frame.r1, frame.r2, frame.r3, frame.r12, frame.lr, frame.pc, frame.xpsr,
            ];
            for (idx, word) in words.iter().enumerate() {
                let start = offset + basic_offset + idx * 4;
                if let Some(slice) = self.ram.get_mut(start..start + 4) {
                    slice.copy_from_slice(&word.to_le_bytes());
                }
            }
            self.exception_frame = Some(frame);
            if use_psp {
                self.registers.psp = frame_addr;
                self.registers.sp = self.registers.msp;
            } else {
                self.registers.msp = frame_addr;
                self.registers.sp = frame_addr;
            }
        }

        let handler = if exception_number == 0 {
            self.registers.pc
        } else {
            self.read_flash_offset_u32(12)
                .unwrap_or(self.config.hardfault_handler | 1)
                & !1
        };

        // Write fault status registers into the unified SCS memory map.
        self.write_scs_u32(0x28, injection.cfsr);
        self.write_scs_u32(0x2C, injection.hfsr);
        self.write_scs_u32(0x30, injection.dfsr);
        self.write_scs_u32(0x34, injection.mmfar);
        self.write_scs_u32(0x38, injection.bfar);
        self.write_scs_u32(0x3C, injection.afsr);
        if exception_number != 0 {
            let icsr =
                u32::from(exception_number) | (u32::from(exception_number) << 12) | (1 << 22);
            self.write_scs_u32(0x04, icsr);
        } else {
            self.write_scs_u32(0x04, 0);
        }
        if let Some(value) = ccr {
            self.write_scs_u32(0x14, value);
        }
        if let Some(value) = cpacr {
            self.write_scs_u32(0x88, value);
        }
        if let Some(value) = shcsr {
            self.write_scs_u32(0x24, value);
        }

        let exc_return = match (use_psp, extended_fp) {
            (false, false) => EXC_RETURN_THREAD_MSP,
            (true, false) => EXC_RETURN_THREAD_PSP,
            (false, true) => EXC_RETURN_THREAD_MSP_FP,
            (true, true) => EXC_RETURN_THREAD_PSP_FP,
        };
        self.registers.lr = exc_return;
        self.registers.pc = handler;
        self.registers.xpsr = old_xpsr | 0x0100_0000;
        self.run_state = TargetRunState::Halted;
        self.stop_id = self.stop_id.next();
        let reason = if exception_number == 0 {
            StopReason::HaltRequested
        } else {
            StopReason::HardFault
        };
        self.last_stop_reason = Some(reason);
        Ok(StopInfo {
            stop_id: self.stop_id,
            reason,
            pc: self.registers.pc,
        })
    }

    fn apply_latency(&self) {
        if !self.config.simulated_latency.is_zero() {
            std::thread::sleep(self.config.simulated_latency);
        }
    }

    fn ensure_connected(&self) -> Result<(), ErrorInfo> {
        if self.connected {
            Ok(())
        } else {
            Err(ErrorInfo::not_connected())
        }
    }

    fn current_sp(&self) -> u32 {
        if self.registers.control & 0x2 != 0 {
            self.registers.psp
        } else {
            self.registers.msp
        }
    }

    /// Test helper: set thread PSP and mark CONTROL.SPSEL=1 so subsequent
    /// fault injection builds an exception frame on that PSP stack.
    pub fn set_psp(&mut self, psp: u32) {
        self.registers.psp = psp;
        self.registers.control |= 0x2;
        self.sync_sp();
    }

    fn sync_sp(&mut self) {
        self.registers.sp = self.current_sp();
    }

    fn region_bounds(&self, region: MemoryRegion) -> (u64, u64) {
        match region {
            MemoryRegion::Flash => (
                u64::from(self.config.target.flash_base),
                u64::from(self.config.target.flash_base) + u64::from(self.config.target.flash_size),
            ),
            MemoryRegion::Ram => (
                u64::from(self.config.target.ram_base),
                u64::from(self.config.target.ram_base) + u64::from(self.config.target.ram_size),
            ),
            MemoryRegion::Peripheral => (
                u64::from(FAKE_PERIPH_BASE),
                u64::from(FAKE_PERIPH_BASE) + FAKE_PERIPH_SIZE as u64,
            ),
            MemoryRegion::Scs => (
                u64::from(FAKE_SCS_BASE),
                u64::from(FAKE_SCS_BASE) + FAKE_SCS_SIZE as u64,
            ),
        }
    }

    fn resolve_range(
        &self,
        address: u32,
        length: usize,
    ) -> Result<(MemoryRegion, usize), ErrorInfo> {
        let start = u64::from(address);
        let length_u64 = length as u64;
        let detail = format!(
            "flash=0x{:08X}..0x{:08X}, sram=0x{:08X}..0x{:08X}, scs=0x{:08X}..0x{:08X}",
            self.config.target.flash_base,
            self.config.target.flash_end(),
            self.config.target.ram_base,
            self.config.target.ram_end(),
            FAKE_SCS_BASE,
            FAKE_SCS_BASE + FAKE_SCS_SIZE as u32
        );
        let end = start
            .checked_add(length_u64)
            .ok_or_else(|| ErrorInfo::memory_out_of_range(address, length, &detail))?;

        let regions = [
            MemoryRegion::Flash,
            MemoryRegion::Ram,
            MemoryRegion::Peripheral,
            MemoryRegion::Scs,
        ];
        for region in regions {
            let (region_start, region_end) = self.region_bounds(region);
            if length == 0 {
                if start >= region_start && start < region_end {
                    return Ok((region, (start - region_start) as usize));
                }
            } else if start >= region_start && end <= region_end {
                return Ok((region, (start - region_start) as usize));
            }
        }
        Err(ErrorInfo::memory_out_of_range(address, length, &detail))
    }

    fn is_mapped_address(&self, address: u32) -> bool {
        let addr = u64::from(address);
        let (flash_start, flash_end) = self.region_bounds(MemoryRegion::Flash);
        let (ram_start, ram_end) = self.region_bounds(MemoryRegion::Ram);
        (addr >= flash_start && addr < flash_end) || (addr >= ram_start && addr < ram_end)
    }

    fn do_reset(&mut self, reason: StopReason) -> StopInfo {
        let default_sp = self
            .config
            .target
            .ram_base
            .wrapping_add(self.config.target.ram_size);
        let initial_sp = self.read_flash_offset_u32(0).unwrap_or(default_sp);
        let reset_vector = self
            .read_flash_offset_u32(4)
            .unwrap_or(self.config.reset_handler);
        let pc = reset_vector & !1;
        self.registers = CoreRegisters {
            pc,
            xpsr: 0x0100_0000,
            msp: initial_sp,
            sp: initial_sp,
            psp: 0,
            lr: 0xFFFF_FFFF,
            ..CoreRegisters::default()
        };
        self.write_scs_u32(0x28, 0);
        self.write_scs_u32(0x2C, 0);
        self.write_scs_u32(0x30, 0);
        self.write_scs_u32(0x34, 0);
        self.write_scs_u32(0x38, 0);
        self.write_scs_u32(0x3C, 0);
        self.write_scs_u32(0x04, 0);
        self.exception_frame = None;
        self.run_state = TargetRunState::Halted;
        self.stop_id = self.stop_id.next();
        self.last_stop_reason = Some(reason);
        StopInfo {
            stop_id: self.stop_id,
            reason,
            pc,
        }
    }

    fn halfword_at(&self, address: u32) -> Option<u16> {
        let addr = u64::from(address & !1);
        let (flash_start, flash_end) = self.region_bounds(MemoryRegion::Flash);
        if addr >= flash_start && addr + 2 <= flash_end {
            return self.read_flash_offset_u16((addr - flash_start) as usize);
        }
        let (ram_start, ram_end) = self.region_bounds(MemoryRegion::Ram);
        if addr >= ram_start && addr + 2 <= ram_end {
            let offset = (addr - ram_start) as usize;
            let slice = self.ram.get(offset..offset + 2)?;
            return Some(u16::from_le_bytes([slice[0], slice[1]]));
        }
        None
    }

    /// Thumb instruction size: 32-bit encodings start with `0b11101/11110/11111`.
    fn instruction_size(&self, pc: u32) -> u32 {
        match self.halfword_at(pc) {
            Some(hw) if (hw >> 11) >= 0x1D => 4,
            _ => 2,
        }
    }
}

impl ProbeBackend for FakeBackend {
    fn backend_name(&self) -> &str {
        "FakeBackend"
    }

    fn probe_serial(&self) -> Option<&str> {
        Some(&self.config.probe_serial)
    }

    fn capabilities(&self) -> ProbeCapabilities {
        fake_capabilities()
    }

    fn current_stop_id(&self) -> StopId {
        self.stop_id
    }

    fn run_state(&self) -> TargetRunState {
        self.run_state
    }

    fn target_info(&self) -> Option<TargetInfo> {
        Some(self.config.target.clone())
    }

    fn connect(&mut self) -> Result<ConnectInfo, ErrorInfo> {
        self.apply_latency();
        if self.connected {
            let stop = StopInfo {
                stop_id: self.stop_id,
                reason: self.last_stop_reason.unwrap_or(StopReason::Connect),
                pc: self.registers.pc,
            };
            return Ok(ConnectInfo {
                target: self.config.target.clone(),
                stop,
            });
        }
        self.connected = true;
        let stop = self.do_reset(StopReason::Connect);
        Ok(ConnectInfo {
            target: self.config.target.clone(),
            stop,
        })
    }

    fn disconnect(&mut self) -> Result<(), ErrorInfo> {
        self.apply_latency();
        self.connected = false;
        Ok(())
    }

    fn halt(&mut self) -> Result<StopInfo, ErrorInfo> {
        self.ensure_connected()?;
        self.apply_latency();
        if self.run_state == TargetRunState::Halted {
            return Ok(StopInfo {
                stop_id: self.stop_id,
                reason: self.last_stop_reason.unwrap_or(StopReason::HaltRequested),
                pc: self.registers.pc,
            });
        }
        self.run_state = TargetRunState::Halted;
        self.stop_id = self.stop_id.next();
        self.last_stop_reason = Some(StopReason::HaltRequested);
        self.sync_sp();
        Ok(StopInfo {
            stop_id: self.stop_id,
            reason: StopReason::HaltRequested,
            pc: self.registers.pc,
        })
    }

    fn resume(&mut self) -> Result<(), ErrorInfo> {
        self.ensure_connected()?;
        self.apply_latency();
        self.run_state = TargetRunState::Running;
        Ok(())
    }

    fn step(&mut self) -> Result<StopInfo, ErrorInfo> {
        self.ensure_connected()?;
        self.apply_latency();
        if self.run_state != TargetRunState::Halted {
            return Err(ErrorInfo::new(
                codes::TARGET_RUNNING,
                ErrorCategory::Target,
                "目标正在运行，无法单步执行",
            )
            .retryable(true)
            .next_action("先执行 `embedpilot halt` 让目标停止后再执行 step"));
        }
        let pc = self.registers.pc;
        let size = self.instruction_size(pc);
        let next_pc = pc.wrapping_add(size) & !1;
        self.registers.pc = next_pc;
        self.sync_sp();
        self.stop_id = self.stop_id.next();
        let reason = if self.breakpoints.contains(&next_pc) {
            StopReason::Breakpoint
        } else {
            StopReason::Step
        };
        self.last_stop_reason = Some(reason);
        self.run_state = TargetRunState::Halted;
        Ok(StopInfo {
            stop_id: self.stop_id,
            reason,
            pc: next_pc,
        })
    }

    fn reset(&mut self) -> Result<StopInfo, ErrorInfo> {
        self.ensure_connected()?;
        self.apply_latency();
        Ok(self.do_reset(StopReason::Reset))
    }

    fn read_memory(&mut self, address: u32, length: usize) -> Result<Vec<u8>, ErrorInfo> {
        self.ensure_connected()?;
        self.apply_latency();
        if let (Some(fail_addr), true) = (self.fail_read_addr, self.fail_read_remaining > 0) {
            if fail_addr >= address && fail_addr < address.saturating_add(length as u32) {
                self.fail_read_remaining -= 1;
                if self.fail_read_remaining == 0 {
                    self.fail_read_addr = None;
                }
                return Err(ErrorInfo::gdb_rsp(format!(
                    "injected FakeBackend read_memory failure at 0x{address:08X}"
                )));
            }
        }
        let (region, offset) = self.resolve_range(address, length)?;
        let bytes = if length == 0 {
            Vec::new()
        } else {
            match region {
                MemoryRegion::Flash => self.flash[offset..offset + length].to_vec(),
                MemoryRegion::Ram => self.ram[offset..offset + length].to_vec(),
                MemoryRegion::Peripheral => self.peripheral[offset..offset + length].to_vec(),
                MemoryRegion::Scs => self.scs[offset..offset + length].to_vec(),
            }
        };
        self.maybe_fire_read_hook();
        Ok(bytes)
    }

    fn write_memory(&mut self, address: u32, data: &[u8]) -> Result<(), ErrorInfo> {
        self.ensure_connected()?;
        self.apply_latency();
        if data.is_empty() {
            let _ = self.resolve_range(address, 0)?;
            return Ok(());
        }
        let (region, offset) = self.resolve_range(address, data.len())?;
        match region {
            MemoryRegion::Flash => self.flash[offset..offset + data.len()].copy_from_slice(data),
            MemoryRegion::Ram => self.ram[offset..offset + data.len()].copy_from_slice(data),
            MemoryRegion::Peripheral => {
                self.peripheral[offset..offset + data.len()].copy_from_slice(data)
            }
            MemoryRegion::Scs => self.scs[offset..offset + data.len()].copy_from_slice(data),
        }
        Ok(())
    }

    fn read_core_registers(&mut self) -> Result<CoreRegisters, ErrorInfo> {
        self.ensure_connected()?;
        self.apply_latency();
        if self.run_state != TargetRunState::Halted {
            return Err(ErrorInfo::target_running());
        }
        self.sync_sp();
        let regs = self.registers.clone();
        self.maybe_fire_read_hook();
        Ok(regs)
    }

    fn set_breakpoint(&mut self, address: u32) -> Result<BreakpointInfo, ErrorInfo> {
        self.ensure_connected()?;
        self.apply_latency();
        let normalized = address & !1;
        if !self.is_mapped_address(normalized) {
            return Err(ErrorInfo::memory_out_of_range(
                address,
                1,
                "断点地址不在 Flash/SRAM 映射范围内",
            ));
        }
        if let Some(index) = self.breakpoints.iter().position(|&bp| bp == normalized) {
            return Ok(BreakpointInfo {
                address: normalized,
                index,
            });
        }
        if self.breakpoints.len() >= self.config.breakpoint_limit {
            return Err(ErrorInfo::breakpoint_limit(self.config.breakpoint_limit));
        }
        let index = self.breakpoints.len();
        self.breakpoints.push(normalized);
        Ok(BreakpointInfo {
            address: normalized,
            index,
        })
    }

    fn clear_breakpoint(&mut self, address: u32) -> Result<(), ErrorInfo> {
        self.ensure_connected()?;
        self.apply_latency();
        let normalized = address & !1;
        if let Some(index) = self.breakpoints.iter().position(|&bp| bp == normalized) {
            self.breakpoints.remove(index);
            Ok(())
        } else {
            Err(ErrorInfo::breakpoint_not_found(address))
        }
    }

    fn list_breakpoints(&self) -> Result<Vec<u32>, ErrorInfo> {
        self.ensure_connected()?;
        Ok(self.breakpoints.clone())
    }

    fn read_fault_registers(&mut self) -> Result<FaultRegisters, ErrorInfo> {
        self.ensure_connected()?;
        self.apply_latency();
        let fault = self.fault_registers();
        self.maybe_fire_read_hook();
        Ok(fault)
    }

    fn read_exception_frame(&mut self) -> Result<Option<ExceptionFrame>, ErrorInfo> {
        self.ensure_connected()?;
        if self.run_state != TargetRunState::Halted {
            return Ok(None);
        }
        let lr = self.registers.lr;
        let strict_exc = (lr & 0xFFFF_FFE0) == 0xFFFF_FFE0
            && matches!(lr & 0x1F, 0x01 | 0x09 | 0x0D | 0x11 | 0x19 | 0x1D);
        if !strict_exc {
            return Ok(None);
        }
        let use_psp = (lr >> 2) & 1 != 0;
        let base = if use_psp {
            self.registers.psp
        } else {
            self.registers.msp
        };
        let extended = (lr >> 4) & 1 == 0;
        let (basic_offset, total) = if extended {
            (72usize, 104usize)
        } else {
            (0usize, 32usize)
        };
        let ram_start = u64::from(self.config.target.ram_base);
        if u64::from(base) < ram_start {
            return Ok(None);
        }
        let offset = (u64::from(base) - ram_start) as usize;
        if offset + total > self.ram.len() {
            return Ok(None);
        }
        let slice = &self.ram[offset + basic_offset..offset + basic_offset + 32];
        let word = |idx: usize| -> u32 {
            let start = idx * 4;
            u32::from_le_bytes([
                slice[start],
                slice[start + 1],
                slice[start + 2],
                slice[start + 3],
            ])
        };
        let frame = ExceptionFrame {
            r0: word(0),
            r1: word(1),
            r2: word(2),
            r3: word(3),
            r12: word(4),
            lr: word(5),
            pc: word(6),
            xpsr: word(7),
        };
        Ok(Some(frame))
    }

    fn as_any_mut(&mut self) -> Option<&mut dyn Any> {
        Some(self)
    }

    fn backend_warnings(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.dropped_data {
            out.push("dropped_data 模拟标记已置位：至少一处数据源可能丢失数据".to_owned());
        }
        if self.simulated_target_dropped > 0 {
            out.push(format!(
                "FakeBackend 模拟目标侧 RTT 缓冲不足已丢弃 {} 字节（simulated_target_dropped={}）",
                self.simulated_target_dropped, self.simulated_target_dropped
            ));
        }
        out
    }

    fn flash_program(
        &mut self,
        request: &FlashProgramRequest,
    ) -> Result<FlashProgramResult, ErrorInfo> {
        self.ensure_connected()?;
        self.apply_latency();
        if request.format != FirmwareFormat::Bin {
            return Err(ErrorInfo::unsupported_capability(&format!(
                "fake flash format {:?}",
                request.format
            )));
        }
        if request.data.is_empty() {
            return Err(ErrorInfo::invalid_argument("烧录数据不能为空"));
        }
        if !self
            .config
            .target
            .contains_flash(request.address, request.data.len())
        {
            return Err(ErrorInfo::memory_out_of_range(
                request.address,
                request.data.len(),
                "FakeBackend Flash 映射范围",
            ));
        }
        let offset = u64::from(request.address) - u64::from(self.config.target.flash_base);
        let offset = offset as usize;
        self.flash[offset..offset + request.data.len()].copy_from_slice(&request.data);
        let verified = self.flash[offset..offset + request.data.len()] == request.data[..];
        self.stop_id = self.stop_id.next();
        self.run_state = TargetRunState::Halted;
        self.last_stop_reason = Some(StopReason::Reset);
        Ok(FlashProgramResult {
            bytes_written: request.data.len(),
            verified,
            target_address: request.address,
            warnings: vec!["FakeBackend 模拟烧录，未访问真实硬件".to_owned()],
        })
    }

    fn flash_erase(&mut self, address: u32, length: u32) -> Result<(), ErrorInfo> {
        self.ensure_connected()?;
        self.apply_latency();
        let len = length as usize;
        if len == 0 {
            return Err(ErrorInfo::invalid_argument("擦除长度必须大于 0"));
        }
        if !self.config.target.contains_flash(address, len) {
            return Err(ErrorInfo::memory_out_of_range(
                address,
                len,
                "FakeBackend Flash 映射范围",
            ));
        }
        let offset = (u64::from(address) - u64::from(self.config.target.flash_base)) as usize;
        self.flash[offset..offset + len].fill(0xFF);
        self.stop_id = self.stop_id.next();
        self.run_state = TargetRunState::Halted;
        self.last_stop_reason = Some(StopReason::Reset);
        Ok(())
    }

    fn chip_erase(&mut self) -> Result<(), ErrorInfo> {
        self.ensure_connected()?;
        self.apply_latency();
        self.flash.fill(0xFF);
        self.stop_id = self.stop_id.next();
        self.run_state = TargetRunState::Halted;
        self.last_stop_reason = Some(StopReason::Reset);
        Ok(())
    }
}

impl TraceSource for FakeBackend {
    fn start_etm_trace(&mut self) -> Result<(), ErrorInfo> {
        Err(ErrorInfo::unsupported_capability("etm_stream"))
    }

    fn read_etm_trace(&mut self) -> Result<Vec<u8>, ErrorInfo> {
        Err(ErrorInfo::unsupported_capability("etm_stream"))
    }

    fn stop_etm_trace(&mut self) -> Result<(), ErrorInfo> {
        Err(ErrorInfo::unsupported_capability("etm_stream"))
    }
}

impl SwoSource for FakeBackend {}

/// Factory that registers [`FakeBackend`] under [`BackendKind::Fake`].
#[derive(Debug, Clone)]
pub struct FakeBackendFactory {
    config: FakeConfig,
}

impl Default for FakeBackendFactory {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeBackendFactory {
    pub fn new() -> Self {
        Self::with_config(FakeConfig::default())
    }

    pub fn with_config(config: FakeConfig) -> Self {
        Self { config }
    }
}

impl BackendFactory for FakeBackendFactory {
    fn backend_kind(&self) -> BackendKind {
        BackendKind::Fake
    }

    fn describe_probe(&self) -> ProbeDescriptor {
        ProbeDescriptor {
            kind: BackendKind::Fake,
            backend_name: "fake".to_owned(),
            implementation: "FakeBackend".to_owned(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            vendor: "EmbedPilot".to_owned(),
            product: "Fake Cortex-M Virtual Probe".to_owned(),
            serial: Some(self.config.probe_serial.clone()),
            transport: "virtual".to_owned(),
            description:
                "M0 虚拟探针：模拟 GD32F303VE (Cortex-M4, 512KB Flash / 64KB SRAM)，不访问真实硬件"
                    .to_owned(),
            capabilities: fake_capabilities(),
            target: self.config.target.clone(),
        }
    }

    fn open(&self, selector: &ProbeSelector) -> Result<Box<dyn ProbeBackend>, ErrorInfo> {
        let mut config = self.config.clone();
        if let Some(serial) = &selector.serial {
            if !serial.trim().is_empty() {
                config.probe_serial = serial.clone();
            }
        }
        if let Some(target_part) = &selector.target_part {
            if !target_part.trim().is_empty() && target_part != &config.target.part {
                return Err(ErrorInfo::new(
                    codes::INVALID_ARGUMENT,
                    ErrorCategory::Usage,
                    format!(
                        "FakeBackend 仅模拟 {}，不支持目标 `{target_part}`",
                        config.target.part
                    ),
                )
                .next_action("省略目标参数或使用默认 GD32F303VE"));
            }
        }
        Ok(Box::new(FakeBackend::with_config(config)))
    }
}
