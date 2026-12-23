//! Shared GDB RSP session state machine used by GDB Server backends
//! (`JLinkGdbServerBackend` and `OpenOcdBackend`).
//!
//! Keeping the state machine here avoids duplicating register decoding, stop
//! generation tracking, breakpoint fallback and SCS/Cortex-M fault readers in
//! each backend adapter.

use std::time::Duration;

use ep_core::{
    codes, CoreRegisters, ErrorInfo, ExceptionFrame, FaultRegisters, StopId, StopInfo, StopReason,
    TargetInfo, TargetRunState,
};

use crate::backend::{BreakpointInfo, ConnectInfo};
use crate::gdbrsp::{GdbBreakKind, GdbRspClient, GdbStopReply};
use crate::gdbserver::ManagedServer;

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
    pub fn new(target: TargetInfo, timeout: Duration) -> Self {
        Self {
            session: GdbBackendSession::new(target, timeout),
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
    stop_id: StopId,
    run_state: TargetRunState,
    last_stop_reason: Option<StopReason>,
    last_pc: u32,
    breakpoints: Vec<(u32, GdbBreakKind)>,
    timeout: Duration,
}

impl GdbBackendSession {
    pub fn new(target: TargetInfo, timeout: Duration) -> Self {
        Self {
            client: None,
            target,
            stop_id: StopId::ZERO,
            run_state: TargetRunState::Halted,
            last_stop_reason: None,
            last_pc: 0,
            breakpoints: Vec::new(),
            timeout,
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
                // Both JLinkGDBServerCL and OpenOCD understand `monitor reset halt`.
                if let Err(monitor_err) = client.monitor("reset halt") {
                    if monitor_err.code == codes::TIMEOUT {
                        return Err(monitor_err);
                    }
                    // Some servers reset on connect; fall back to interrupting
                    // and querying the stop state.
                    client.interrupt_and_wait()?;
                }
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
        let client = self.client_mut()?;
        client.monitor("reset halt")?;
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
        let raw = {
            let client = self.client_mut()?;
            client.read_registers_raw()?
        };
        let regs = decode_cortex_m_registers(&raw);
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
        let bytes = self.read_memory(regs.sp, 32)?;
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
