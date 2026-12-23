//! In-memory Cortex-M simulator used for M0 unit tests and CLI demos.
//!
//! The fake models a GD32F303VE by default: 512 KiB Flash at `0x0800_0000` and
//! 64 KiB SRAM at `0x2000_0000`, including a reset vector table, core registers,
//! halt/running state, breakpoints, HardFault injection and a dropped-data flag.
//! It never touches real USB or hardware.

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
    fault: FaultRegisters,
    exception_frame: Option<ExceptionFrame>,
    flash: Vec<u8>,
    ram: Vec<u8>,
    breakpoints: Vec<u32>,
    dropped_data: bool,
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
        let mut backend = Self {
            config,
            connected: false,
            run_state: TargetRunState::Halted,
            stop_id: StopId::ZERO,
            last_stop_reason: None,
            registers: CoreRegisters::default(),
            fault: FaultRegisters::default(),
            exception_frame: None,
            flash,
            ram,
            breakpoints: Vec::new(),
            dropped_data: false,
        };
        backend.init_vector_table();
        backend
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

    /// Test helper: snapshot of current fault status registers.
    pub fn fault_registers(&self) -> FaultRegisters {
        self.fault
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
        self.ensure_connected()?;
        self.apply_latency();

        let old_pc = self.registers.pc;
        let old_lr = self.registers.lr;
        let old_xpsr = self.registers.xpsr;

        let ram_base = u64::from(self.config.target.ram_base);
        let ram_end = ram_base + u64::from(self.config.target.ram_size);
        let top_of_ram = self
            .config
            .target
            .ram_base
            .wrapping_add(self.config.target.ram_size);
        let mut sp = self.current_sp();
        let sp64 = u64::from(sp);
        // Ensure the 32-byte frame fits inside SRAM; fall back to top of SRAM.
        if sp64 < ram_base + 32 || sp64 > ram_end {
            sp = top_of_ram;
        }
        let frame_addr = sp.saturating_sub(32) & !0x7;
        if u64::from(frame_addr) >= ram_base + 32 && u64::from(frame_addr) < ram_end {
            let offset = (frame_addr - self.config.target.ram_base) as usize;
            let frame = ExceptionFrame {
                r0: self.registers.r0,
                r1: self.registers.r1,
                r2: self.registers.r2,
                r3: self.registers.r3,
                r12: self.registers.r12,
                lr: old_lr,
                pc: old_pc,
                xpsr: old_xpsr,
            };
            let words = [
                frame.r0, frame.r1, frame.r2, frame.r3, frame.r12, frame.lr, frame.pc, frame.xpsr,
            ];
            for (idx, word) in words.iter().enumerate() {
                let start = offset + idx * 4;
                if let Some(slice) = self.ram.get_mut(start..start + 4) {
                    slice.copy_from_slice(&word.to_le_bytes());
                }
            }
            self.exception_frame = Some(frame);
            if self.registers.control & 0x2 != 0 {
                self.registers.psp = frame_addr;
            } else {
                self.registers.msp = frame_addr;
            }
            self.registers.sp = frame_addr;
        }

        let hardfault_handler = self
            .read_flash_offset_u32(12)
            .unwrap_or(self.config.hardfault_handler | 1)
            & !1;
        self.fault = FaultRegisters {
            cfsr: injection.cfsr,
            hfsr: injection.hfsr,
            dfsr: injection.dfsr,
            mmfar: injection.mmfar,
            bfar: injection.bfar,
            afsr: injection.afsr,
        };
        self.registers.lr = EXC_RETURN_THREAD_MSP;
        self.registers.pc = hardfault_handler;
        self.registers.xpsr = old_xpsr | 0x0100_0000;
        self.run_state = TargetRunState::Halted;
        self.stop_id = self.stop_id.next();
        self.last_stop_reason = Some(StopReason::HardFault);
        Ok(StopInfo {
            stop_id: self.stop_id,
            reason: StopReason::HardFault,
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
            "flash=0x{:08X}..0x{:08X}, sram=0x{:08X}..0x{:08X}",
            self.config.target.flash_base,
            self.config.target.flash_end(),
            self.config.target.ram_base,
            self.config.target.ram_end()
        );
        let end = start
            .checked_add(length_u64)
            .ok_or_else(|| ErrorInfo::memory_out_of_range(address, length, &detail))?;

        let flash_start = u64::from(self.config.target.flash_base);
        let flash_end = flash_start + u64::from(self.config.target.flash_size);
        let ram_start = u64::from(self.config.target.ram_base);
        let ram_end = ram_start + u64::from(self.config.target.ram_size);

        if length == 0 {
            if start >= flash_start && start < flash_end {
                return Ok((MemoryRegion::Flash, (start - flash_start) as usize));
            }
            if start >= ram_start && start < ram_end {
                return Ok((MemoryRegion::Ram, (start - ram_start) as usize));
            }
            return Err(ErrorInfo::memory_out_of_range(address, length, &detail));
        }

        if start >= flash_start && end <= flash_end {
            return Ok((MemoryRegion::Flash, (start - flash_start) as usize));
        }
        if start >= ram_start && end <= ram_end {
            return Ok((MemoryRegion::Ram, (start - ram_start) as usize));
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
        self.fault = FaultRegisters::default();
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
        let (region, offset) = self.resolve_range(address, length)?;
        if length == 0 {
            return Ok(Vec::new());
        }
        let bytes = match region {
            MemoryRegion::Flash => &self.flash[offset..offset + length],
            MemoryRegion::Ram => &self.ram[offset..offset + length],
        };
        Ok(bytes.to_vec())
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
        Ok(self.registers.clone())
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
        Ok(self.fault)
    }

    fn read_exception_frame(&mut self) -> Result<Option<ExceptionFrame>, ErrorInfo> {
        self.ensure_connected()?;
        Ok(self.exception_frame)
    }

    fn backend_warnings(&self) -> Vec<String> {
        if self.dropped_data {
            vec!["dropped_data 模拟标记已置位：至少一处数据源可能丢失数据".to_owned()]
        } else {
            Vec::new()
        }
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

impl SwoSource for FakeBackend {
    fn read_swo(&mut self) -> Result<Vec<u8>, ErrorInfo> {
        Err(ErrorInfo::unsupported_capability("swo_itm"))
    }
}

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
