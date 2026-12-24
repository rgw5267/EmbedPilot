//! Shared GDB RSP session state machine used by GDB Server backends
//! (`JLinkGdbServerBackend` and `OpenOcdBackend`).
//!
//! Keeping the state machine here avoids duplicating register decoding, stop
//! generation tracking, breakpoint fallback and SCS/Cortex-M fault readers in
//! each backend adapter.

use std::time::Duration;

use ep_core::{
    codes, CoreRegisters, ErrorCategory, ErrorInfo, ExceptionFrame, FaultRegisters, StopId,
    StopInfo, StopReason, TargetInfo, TargetRunState,
};

use crate::backend::{BreakpointInfo, ConnectInfo};
use crate::gdbrsp::{GdbBreakKind, GdbRspClient, GdbStopReply};
use crate::gdbserver::ManagedServer;

/// GDB Server implementation flavor, determining monitor/reset dialect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GdbServerFlavor {
    JLink,
    OpenOcd,
    Generic,
}

/// Shared GDB RSP session plus optional supervised GDB server process.
///
/// Both [`crate::jlink::JLinkGdbServerBackend`] and
/// [`crate::openocd::OpenOcdBackend`] wrap this state to guarantee consistent
/// stop-generation handling and process cleanup.
pub struct GdbServerSession {
    pub session: GdbBackendSession,
    pub server: Option<Box<dyn ManagedServer>>,
}

impl std::fmt::Debug for GdbServerSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GdbServerSession")
            .field("session", &self.session)
            .field("server_pid", &self.server.as_ref().map(|s| s.pid()))
            .finish()
    }
}

impl GdbServerSession {
    pub fn new(target: TargetInfo, timeout: Duration, flavor: GdbServerFlavor) -> Self {
        Self {
            session: GdbBackendSession::new(target, timeout, flavor),
            server: None,
        }
    }

    pub fn check_server_alive(&mut self) -> Result<(), ErrorInfo> {
        if let Some(server) = self.server.as_mut() {
            server.check_alive()?;
        }
        Ok(())
    }

    pub fn stop_server(&mut self) {
        if let Some(mut server) = self.server.take() {
            server.stop();
        }
    }

    pub fn disconnect_all(&mut self) {
        self.session.detach_client();
        self.stop_server();
    }
}

const SCS_CFSR: u32 = 0xE000_ED28;
const SCS_HFSR: u32 = 0xE000_ED2C;
const SCS_DFSR: u32 = 0xE000_ED30;
const SCS_MMFAR: u32 = 0xE000_ED34;
const SCS_BFAR: u32 = 0xE000_ED38;
const SCS_AFSR: u32 = 0xE000_ED3C;
const SCS_VTOR: u32 = 0xE000_ED08;

/// How a GDB server should be brought into a halted state on connect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectMode {
    /// Normal connect: reset and halt (`attach_only = false`).
    ResetAndHalt,
    /// Attach-only: do not reset the target; halt at the current PC if running.
    AttachOnly,
}

/// Shared GDB RSP session wrapper.
#[derive(Debug)]
pub struct GdbBackendSession {
    client: Option<GdbRspClient>,
    target: TargetInfo,
    flavor: GdbServerFlavor,
    stop_id: StopId,
    run_state: TargetRunState,
    last_stop_reason: Option<StopReason>,
    last_pc: u32,
    breakpoints: Vec<(u32, GdbBreakKind)>,
    timeout: Duration,
    warnings: Vec<String>,
}

impl GdbBackendSession {
    pub fn new(target: TargetInfo, timeout: Duration, flavor: GdbServerFlavor) -> Self {
        Self {
            client: None,
            target,
            flavor,
            stop_id: StopId::ZERO,
            run_state: TargetRunState::Halted,
            last_stop_reason: None,
            last_pc: 0,
            breakpoints: Vec::new(),
            timeout,
            warnings: Vec::new(),
        }
    }

    pub fn target(&self) -> &TargetInfo {
        &self.target
    }

    pub fn is_connected(&self) -> bool {
        self.client.is_some()
    }

    pub fn stop_id(&self) -> StopId {
        self.stop_id
    }

    pub fn run_state(&self) -> TargetRunState {
        self.run_state
    }

    pub fn last_stop_reason(&self) -> Option<StopReason> {
        self.last_stop_reason
    }

    pub fn last_pc(&self) -> u32 {
        self.last_pc
    }

    pub fn set_timeout(&mut self, timeout: Duration) {
        self.timeout = timeout;
        if let Some(client) = self.client.as_mut() {
            client.set_timeout(timeout);
        }
    }

    pub fn client_mut(&mut self) -> Result<&mut GdbRspClient, ErrorInfo> {
        self.client.as_mut().ok_or_else(ErrorInfo::not_connected)
    }

    /// Attach an already-connected RSP client and run the handshake.
    pub fn attach_client(
        &mut self,
        mut client: GdbRspClient,
        mode: ConnectMode,
    ) -> Result<ConnectInfo, ErrorInfo> {
        client.set_timeout(self.timeout);
        let _supported = client.query_supported()?;
        let _ = client.query_vcont();

        match mode {
            ConnectMode::ResetAndHalt => {
                Self::run_reset_and_verify(
                    &self.target,
                    self.flavor,
                    &mut client,
                    &mut self.warnings,
                )?;
            }
            ConnectMode::AttachOnly => match client.query_stop_reply() {
                Ok(stop) if matches!(stop.kind, 'T' | 'S') => {}
                _ => {
                    client.interrupt_and_wait()?;
                }
            },
        }

        self.client = Some(client);
        self.breakpoints.clear();
        let regs = self.read_core_registers()?;
        self.stop_id = self.stop_id.next();
        self.run_state = TargetRunState::Halted;
        self.last_stop_reason = Some(StopReason::Connect);
        self.last_pc = regs.pc;
        Ok(ConnectInfo {
            target: self.target.clone(),
            stop: StopInfo {
                stop_id: self.stop_id,
                reason: StopReason::Connect,
                pc: regs.pc,
            },
        })
    }

    pub fn detach_client(&mut self) {
        self.client = None;
        self.breakpoints.clear();
        self.run_state = TargetRunState::Halted;
    }

    pub fn halt(&mut self) -> Result<StopInfo, ErrorInfo> {
        if !self.is_connected() {
            return Err(ErrorInfo::not_connected());
        }
        if self.run_state == TargetRunState::Halted {
            return Ok(StopInfo {
                stop_id: self.stop_id,
                reason: self.last_stop_reason.unwrap_or(StopReason::HaltRequested),
                pc: self.last_pc,
            });
        }
        let stop = {
            let client = self.client_mut()?;
            client.interrupt_and_wait()?
        };
        self.stop_id = self.stop_id.next();
        self.run_state = TargetRunState::Halted;
        self.last_stop_reason = Some(StopReason::HaltRequested);
        self.refresh_pc_from_stop(&stop)?;
        Ok(StopInfo {
            stop_id: self.stop_id,
            reason: StopReason::HaltRequested,
            pc: self.last_pc,
        })
    }

    pub fn resume(&mut self) -> Result<(), ErrorInfo> {
        if !self.is_connected() {
            return Err(ErrorInfo::not_connected());
        }
        if self.run_state == TargetRunState::Running {
            return Ok(());
        }
        let client = self.client_mut()?;
        client.continue_async()?;
        self.run_state = TargetRunState::Running;
        self.last_stop_reason = None;
        Ok(())
    }

    pub fn step(&mut self) -> Result<StopInfo, ErrorInfo> {
        if !self.is_connected() {
            return Err(ErrorInfo::not_connected());
        }
        if self.run_state != TargetRunState::Halted {
            return Err(ErrorInfo::target_running());
        }
        let stop = {
            let client = self.client_mut()?;
            client.step_and_wait()?
        };
        let regs = self.read_core_registers()?;
        self.stop_id = self.stop_id.next();
        self.run_state = TargetRunState::Halted;
        self.last_pc = regs.pc;
        let hit_bp = stop.stopped_by_breakpoint
            || self
                .breakpoints
                .iter()
                .any(|(addr, _)| *addr == (regs.pc & !1));
        let reason = if hit_bp {
            StopReason::Breakpoint
        } else {
            StopReason::Step
        };
        self.last_stop_reason = Some(reason);
        Ok(StopInfo {
            stop_id: self.stop_id,
            reason,
            pc: regs.pc,
        })
    }

    pub fn reset(&mut self) -> Result<StopInfo, ErrorInfo> {
        if !self.is_connected() {
            return Err(ErrorInfo::not_connected());
        }
        self.warnings.clear();
        self.run_state = TargetRunState::Halted;
        {
            let flavor = self.flavor;
            let target = self.target.clone();
            let warnings = &mut self.warnings;
            let client = self.client.as_mut().ok_or_else(ErrorInfo::not_connected)?;
            Self::run_reset_and_verify(&target, flavor, client, warnings)?;
        }
        let regs = self.read_core_registers()?;
        self.stop_id = self.stop_id.next();
        self.run_state = TargetRunState::Halted;
        self.last_stop_reason = Some(StopReason::Reset);
        self.last_pc = regs.pc;
        Ok(StopInfo {
            stop_id: self.stop_id,
            reason: StopReason::Reset,
            pc: regs.pc,
        })
    }

    /// Warnings recorded during the most recent reset (e.g. bootloader PC offset).
    pub fn reset_warnings(&self) -> &[String] {
        &self.warnings
    }

    fn run_reset_and_verify(
        target: &TargetInfo,
        flavor: GdbServerFlavor,
        client: &mut GdbRspClient,
        warnings: &mut Vec<String>,
    ) -> Result<(), ErrorInfo> {
        warnings.clear();
        let pre_pc = read_core_regs_optional(client).map(|regs| regs.pc & !1);

        match flavor {
            GdbServerFlavor::JLink => {
                // SEGGER J-Link GDB Server rejects `reset halt` (`Expected an
                // decimal digit (0-9)`) and returns bare hex-encoded text for
                // `reset` without a trailing `OK`.
                client.monitor_checked("reset", true)?;
                client.monitor_checked("halt", true)?;
            }
            GdbServerFlavor::OpenOcd | GdbServerFlavor::Generic => {
                let handled = match client.monitor("reset halt") {
                    Ok(result) => {
                        !(result.has_error_text()
                            || (result.output.trim().is_empty() && result.raw_reply.is_empty()))
                    }
                    Err(err) if err.code == codes::TIMEOUT => return Err(err),
                    Err(_) => false,
                };
                if !handled {
                    client.monitor_checked("reset", true)?;
                    client.monitor_checked("halt", true)?;
                }
            }
        }

        // Confirm the core is actually halted.
        let stop = client.query_stop_reply()?;
        if !matches!(stop.kind, 'T' | 'S') {
            return Err(reset_failed_error(format!(
                "复位后目标未处于 halted 状态（`?` 返回 `{}`）",
                stop.raw
            )));
        }

        let regs = read_core_regs_optional(client)
            .ok_or_else(|| reset_failed_error("复位后无法读取核心寄存器确认 PC"))?;
        let pc = regs.pc & !1;

        // Read reset vector from VTOR+4 (fallback to target flash_base+4 / 0x08000004).
        let vtor = read_mem_u32_optional(client, SCS_VTOR).filter(|value| *value != 0);
        let vector_addr = vtor
            .map(|base| base.wrapping_add(4))
            .unwrap_or_else(|| target.flash_base.wrapping_add(4));
        let reset_vector = read_mem_u32_optional(client, vector_addr)
            .filter(|word| *word != 0)
            .map(|word| word & !1);

        if let Some(expected) = reset_vector {
            if pc == expected {
                return Ok(());
            }
            // Never report a stale pre-reset PC as a successful reset.
            if pre_pc == Some(pc) || !target.contains_flash(pc, 2) {
                return Err(ErrorInfo::new(
                    codes::RESET_PC_INVALID,
                    ErrorCategory::Target,
                    format!(
                        "复位后 PC=0x{pc:08X} 与复位向量 0x{expected:08X} 不一致，且目标未跳转到复位向量（复位前 PC={}）",
                        pre_pc
                            .map(|value| format!("0x{value:08X}"))
                            .unwrap_or_else(|| "未知".to_owned())
                    ),
                )
                .retryable(true)
                .next_action(
                    "检查目标供电、BOOT 引脚与复位线路；查看 GDB Server 日志确认 `monitor reset` 是否真正生效",
                ));
            }
            warnings.push(format!(
                "复位后 PC=0x{pc:08X} 与复位向量 0x{expected:08X} 不完全一致（可能处于 Bootloader 或 GDB Server 停机位置偏差）"
            ));
            return Ok(());
        }

        if !target.contains_flash(pc, 2) {
            return Err(ErrorInfo::new(
                codes::RESET_PC_INVALID,
                ErrorCategory::Target,
                format!("复位后 PC=0x{pc:08X} 不在目标 Flash 合法区间内，且复位向量不可读"),
            )
            .retryable(true)
            .next_action("检查目标固件向量表与 BOOT 配置后重试 `reset`"));
        }
        Ok(())
    }

    pub fn read_memory(&mut self, address: u32, length: usize) -> Result<Vec<u8>, ErrorInfo> {
        let client = self.client_mut()?;
        client.read_memory(address, length)
    }

    pub fn write_memory(&mut self, address: u32, data: &[u8]) -> Result<(), ErrorInfo> {
        let client = self.client_mut()?;
        client.write_memory(address, data)
    }

    pub fn read_core_registers(&mut self) -> Result<CoreRegisters, ErrorInfo> {
        if self.run_state != TargetRunState::Halted {
            return Err(ErrorInfo::target_running());
        }
        let flavor = self.flavor;
        let (regs, special_warnings) = {
            let client = self.client_mut()?;
            let raw = client.read_registers_raw()?;
            let mut regs = decode_cortex_m_registers(&raw);
            let mut warnings = Vec::new();
            if flavor == GdbServerFlavor::JLink {
                // J-Link `g` returns only 17 words (r0..r12, sp, lr, pc, xpsr) without MSP/PSP.
                // GDB ARM raw register numbers verified against J-Link GDB Server:
                // 25=xpsr, 26=MSP, 27=PSP, 28=PRIMASK, 29=BASEPRI, 30=FAULTMASK, 31=CONTROL.
                for reg_num in 25u8..=31u8 {
                    let (field_name, slot) = match reg_num {
                        25 => ("xpsr", &mut regs.xpsr),
                        26 => ("msp", &mut regs.msp),
                        27 => ("psp", &mut regs.psp),
                        28 => ("primask", &mut regs.primask),
                        29 => ("basepri", &mut regs.basepri),
                        30 => ("faultmask", &mut regs.faultmask),
                        _ => ("control", &mut regs.control),
                    };
                    match client.read_register(reg_num) {
                        Ok(bytes) if bytes.len() == 4 => {
                            *slot = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
                        }
                        Ok(bytes) => warnings.push(format!(
                            "J-Link `p{reg_num:02x}`（{field_name}）返回 {} 字节（期望 4），保留 g 包/默认值",
                            bytes.len()
                        )),
                        Err(err) => warnings.push(format!(
                            "J-Link `p{reg_num:02x}`（{field_name}）读取失败（{}），保留 g 包/默认值",
                            err.code
                        )),
                    }
                }
            }
            (regs, warnings)
        };
        for w in special_warnings {
            if !self.warnings.contains(&w) {
                self.warnings.push(w);
            }
        }
        self.last_pc = regs.pc;
        Ok(regs)
    }

    pub fn read_fault_registers(&mut self) -> Result<FaultRegisters, ErrorInfo> {
        if self.run_state != TargetRunState::Halted {
            return Err(ErrorInfo::target_running());
        }
        let client = self.client_mut()?;
        let read_u32 = |client: &mut GdbRspClient, addr: u32| -> Result<u32, ErrorInfo> {
            let bytes = client.read_memory(addr, 4)?;
            if bytes.len() != 4 {
                return Err(ErrorInfo::gdb_rsp(format!(
                    "SCS 寄存器 0x{addr:08X} 读取长度异常：{}",
                    bytes.len()
                )));
            }
            Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
        };
        Ok(FaultRegisters {
            cfsr: read_u32(client, SCS_CFSR)?,
            hfsr: read_u32(client, SCS_HFSR)?,
            dfsr: read_u32(client, SCS_DFSR)?,
            mmfar: read_u32(client, SCS_MMFAR)?,
            bfar: read_u32(client, SCS_BFAR)?,
            afsr: read_u32(client, SCS_AFSR)?,
        })
    }

    pub fn read_exception_frame(&mut self) -> Result<Option<ExceptionFrame>, ErrorInfo> {
        if self.run_state != TargetRunState::Halted {
            return Ok(None);
        }
        let regs = self.read_core_registers()?;
        if !is_exc_return(regs.lr) {
            return Ok(None);
        }
        // In handler mode `sp` is MSP, but when EXC_RETURN bit2=1 the hardware
        // exception frame was stacked on PSP (Thread mode used PSP). Match fault.rs selection.
        let use_psp = (regs.lr >> 2) & 1 != 0;
        let is_plausible_sram = |addr: u32| (0x2000_0000..0x2008_0000).contains(&addr);
        let frame_sp = if use_psp && regs.psp != 0 && is_plausible_sram(regs.psp) {
            regs.psp
        } else if regs.msp != 0 && is_plausible_sram(regs.msp) {
            regs.msp
        } else {
            regs.sp
        };
        let bytes = self.read_memory(frame_sp, 32)?;
        if bytes.len() < 32 {
            return Ok(None);
        }
        let word = |offset: usize| -> u32 {
            u32::from_le_bytes([
                bytes[offset],
                bytes[offset + 1],
                bytes[offset + 2],
                bytes[offset + 3],
            ])
        };
        Ok(Some(ExceptionFrame {
            r0: word(0),
            r1: word(4),
            r2: word(8),
            r3: word(12),
            r12: word(16),
            lr: word(20),
            pc: word(24),
            xpsr: word(28),
        }))
    }

    pub fn set_breakpoint(&mut self, address: u32) -> Result<BreakpointInfo, ErrorInfo> {
        let normalized = address & !1;
        if let Some(index) = self
            .breakpoints
            .iter()
            .position(|(addr, _)| *addr == normalized)
        {
            return Ok(BreakpointInfo {
                address: normalized,
                index,
            });
        }
        let kind = {
            let client = self.client_mut()?;
            client.insert_breakpoint_with_fallback(normalized, GdbBreakKind::Hardware)?
        };
        let index = self.breakpoints.len();
        self.breakpoints.push((normalized, kind));
        Ok(BreakpointInfo {
            address: normalized,
            index,
        })
    }

    pub fn clear_breakpoint(&mut self, address: u32) -> Result<(), ErrorInfo> {
        let normalized = address & !1;
        let Some(index) = self
            .breakpoints
            .iter()
            .position(|(addr, _)| *addr == normalized)
        else {
            return Err(ErrorInfo::breakpoint_not_found(address));
        };
        let (_, kind) = self.breakpoints[index];
        {
            let client = self.client_mut()?;
            client.remove_breakpoint(kind, normalized)?;
        }
        self.breakpoints.remove(index);
        Ok(())
    }

    pub fn list_breakpoints(&self) -> Result<Vec<u32>, ErrorInfo> {
        if !self.is_connected() {
            return Err(ErrorInfo::not_connected());
        }
        Ok(self.breakpoints.iter().map(|(addr, _)| *addr).collect())
    }

    fn refresh_pc_from_stop(&mut self, stop: &GdbStopReply) -> Result<(), ErrorInfo> {
        if let Some(pc) = stop.registers.get(&0x0f) {
            self.last_pc = *pc;
            return Ok(());
        }
        let regs = self.read_core_registers()?;
        self.last_pc = regs.pc;
        Ok(())
    }
}

/// Decode a Cortex-M `g` register packet (little-endian 32-bit words).
pub fn decode_cortex_m_registers(raw: &[u8]) -> CoreRegisters {
    let mut words = Vec::with_capacity(raw.len() / 4);
    for chunk in raw.chunks_exact(4) {
        words.push(u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
    }
    let word = |idx: usize| words.get(idx).copied().unwrap_or(0);
    let sp = word(13);
    let xpsr = if words.len() > 25 {
        word(25)
    } else if words.len() > 16 {
        word(16)
    } else {
        0x0100_0000
    };
    CoreRegisters {
        r0: word(0),
        r1: word(1),
        r2: word(2),
        r3: word(3),
        r4: word(4),
        r5: word(5),
        r6: word(6),
        r7: word(7),
        r8: word(8),
        r9: word(9),
        r10: word(10),
        r11: word(11),
        r12: word(12),
        sp,
        lr: word(14),
        pc: word(15) & !1,
        xpsr,
        msp: sp,
        psp: 0,
        primask: 0,
        basepri: 0,
        faultmask: 0,
        control: 0,
    }
}

fn read_core_regs_optional(client: &mut GdbRspClient) -> Option<CoreRegisters> {
    // Used only for reset pre/post PC verification; `g` packet already provides PC.
    client
        .read_registers_raw()
        .ok()
        .map(|raw| decode_cortex_m_registers(&raw))
}

fn read_mem_u32_optional(client: &mut GdbRspClient, address: u32) -> Option<u32> {
    let bytes = client.read_memory(address, 4).ok()?;
    if bytes.len() != 4 {
        return None;
    }
    Some(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

fn reset_failed_error(message: impl Into<String>) -> ErrorInfo {
    ErrorInfo::new(codes::GDB_RSP_ERROR, ErrorCategory::Target, message.into())
        .retryable(true)
        .next_action("执行 `halt` 后重试 `reset`；若持续失败请检查目标供电与调试探针连接")
}

fn is_exc_return(lr: u32) -> bool {
    // Cortex-M EXC_RETURN values have bits [31:5] all ones and low 5 bits in
    // {0x01, 0x09, 0x0D, 0x11, 0x19, 0x1D} (e.g. 0xFFFFFFF1/F9/FD; M4 with
    // non-secure/FPU/stack variants 0xFFFFFFE1/E9/ED). Reset LR (0xFFFFFFFF)
    // and ordinary return addresses must not be mistaken for an exception frame.
    (lr & 0xFFFF_FFE0) == 0xFFFF_FFE0
        && matches!(lr & 0x1F, 0x01 | 0x09 | 0x0D | 0x11 | 0x19 | 0x1D)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_cortex_m_g_packet() {
        let mut words = vec![0u32; 26];
        for (i, word) in words.iter_mut().take(13).enumerate() {
            *word = 0x1000_0000 + i as u32;
        }
        words[13] = 0x2001_0000;
        words[14] = 0x0800_0123;
        words[15] = 0x0800_0401;
        words[25] = 0x6100_0000;
        let mut raw = Vec::new();
        for w in &words {
            raw.extend_from_slice(&w.to_le_bytes());
        }
        let regs = decode_cortex_m_registers(&raw);
        assert_eq!(regs.r0, 0x1000_0000);
        assert_eq!(regs.r12, 0x1000_000C);
        assert_eq!(regs.sp, 0x2001_0000);
        assert_eq!(regs.msp, 0x2001_0000);
        assert_eq!(regs.lr, 0x0800_0123);
        assert_eq!(regs.pc, 0x0800_0400);
        assert_eq!(regs.xpsr, 0x6100_0000);
    }

    #[test]
    fn exc_return_detection_rejects_reset_lr_and_normal_addresses() {
        for lr in [
            0xFFFF_FFE1,
            0xFFFF_FFE9,
            0xFFFF_FFED,
            0xFFFF_FFF1,
            0xFFFF_FFF9,
            0xFFFF_FFFD,
        ] {
            assert!(is_exc_return(lr), "0x{lr:08X} should be EXC_RETURN");
        }
        for lr in [
            0xFFFF_FFFFu32, // reset value
            0x0800_0123,
            0xFFFF_FFF0,
            0xFFFF_FFF2,
            0x0000_0000,
        ] {
            assert!(!is_exc_return(lr), "0x{lr:08X} should not be EXC_RETURN");
        }
    }
}
