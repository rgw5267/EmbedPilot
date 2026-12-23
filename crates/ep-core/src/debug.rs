//! Debug target state and Cortex-M register contracts.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::ids::StopId;

/// Whether the CPU core is currently running or stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetRunState {
    Running,
    Halted,
}

impl fmt::Display for TargetRunState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Running => f.write_str("running"),
            Self::Halted => f.write_str("halted"),
        }
    }
}

/// Why the target entered its current stopped state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    Connect,
    HaltRequested,
    Step,
    Reset,
    Breakpoint,
    HardFault,
}

impl fmt::Display for StopReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Connect => f.write_str("connect"),
            Self::HaltRequested => f.write_str("halt_requested"),
            Self::Step => f.write_str("step"),
            Self::Reset => f.write_str("reset"),
            Self::Breakpoint => f.write_str("breakpoint"),
            Self::HardFault => f.write_str("hard_fault"),
        }
    }
}

/// Result of an operation that leaves the target stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopInfo {
    pub stop_id: StopId,
    pub reason: StopReason,
    pub pc: u32,
}

/// Cortex-M core register set (R0-R12, SP, LR, PC, xPSR, MSP/PSP, special regs).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct CoreRegisters {
    pub r0: u32,
    pub r1: u32,
    pub r2: u32,
    pub r3: u32,
    pub r4: u32,
    pub r5: u32,
    pub r6: u32,
    pub r7: u32,
    pub r8: u32,
    pub r9: u32,
    pub r10: u32,
    pub r11: u32,
    pub r12: u32,
    /// R13 (aliases MSP or PSP depending on CONTROL.SPSEL).
    pub sp: u32,
    /// R14
    pub lr: u32,
    /// R15 (thumb bit cleared)
    pub pc: u32,
    pub xpsr: u32,
    pub msp: u32,
    pub psp: u32,
    pub primask: u32,
    pub basepri: u32,
    pub faultmask: u32,
    pub control: u32,
}

/// Cortex-M fault status registers (CFSR/MMFSR/BFSR/UFSR combined).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct FaultRegisters {
    pub cfsr: u32,
    pub hfsr: u32,
    pub dfsr: u32,
    pub mmfar: u32,
    pub bfar: u32,
    pub afsr: u32,
}

impl FaultRegisters {
    pub const fn has_fault(&self) -> bool {
        self.cfsr != 0 || self.hfsr != 0 || self.dfsr != 0 || self.afsr != 0
    }
}

/// Cortex-M exception stack frame (R0-R3, R12, LR, PC, xPSR) popped on exception entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ExceptionFrame {
    pub r0: u32,
    pub r1: u32,
    pub r2: u32,
    pub r3: u32,
    pub r12: u32,
    pub lr: u32,
    pub pc: u32,
    pub xpsr: u32,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_info_round_trips_through_json() {
        let info = StopInfo {
            stop_id: StopId::new(3),
            reason: StopReason::HardFault,
            pc: 0x0800_0400,
        };
        let value = serde_json::to_value(info).unwrap();
        assert_eq!(value["stop_id"], 3);
        assert_eq!(value["reason"], "hard_fault");
        let decoded: StopInfo = serde_json::from_value(value).unwrap();
        assert_eq!(decoded, info);
    }

    #[test]
    fn fault_registers_has_fault() {
        assert!(!FaultRegisters::default().has_fault());
        let fault = FaultRegisters {
            cfsr: 0x0000_8200,
            hfsr: 0x4000_0000,
            ..FaultRegisters::default()
        };
        assert!(fault.has_fault());
    }
}
