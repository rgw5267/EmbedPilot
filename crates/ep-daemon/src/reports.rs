//! Serializable report/result contracts returned by the daemon facade.

use ep_core::{
    ArtifactRef, BackendInfo, CoreRegisters, Evidence, ExceptionFrame, FaultRegisters,
    ProbeCapabilities, SessionId, StopId, StopReason, TargetInfo, TargetRunState,
};
use ep_probe::BreakpointInfo;
use ep_safety::{Action, SafetyAssessment};
use serde::{Deserialize, Serialize};

use crate::lease::ProbeLease;

/// Status of one doctor self-check item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    Pass,
    Warn,
    Fail,
}

/// One doctor check result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorCheck {
    pub name: String,
    pub status: CheckStatus,
    pub detail: String,
}

/// Result of `embedpilot doctor`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DoctorReport {
    pub session_id: SessionId,
    pub stop_id: StopId,
    pub backend: BackendInfo,
    pub capabilities: ProbeCapabilities,
    pub target: TargetInfo,
    pub checks: Vec<DoctorCheck>,
    pub evidence: Evidence,
}

/// Result of `embedpilot connect`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConnectReport {
    pub session_id: SessionId,
    pub stop_id: StopId,
    pub backend: BackendInfo,
    pub capabilities: ProbeCapabilities,
    pub target: TargetInfo,
    pub probe_serial: Option<String>,
    pub lease: ProbeLease,
    pub evidence: Evidence,
}

/// Result of `embedpilot disconnect`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DisconnectReport {
    pub session_id: SessionId,
    pub stop_id: StopId,
    pub disconnected: bool,
    pub evidence: Evidence,
}

/// Result of run-control commands (`halt`, `run`, `step`, `reset`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TargetControlReport {
    pub session_id: SessionId,
    pub action: String,
    pub stop_id: StopId,
    pub state: TargetRunState,
    pub stop_reason: Option<StopReason>,
    pub pc: Option<u32>,
    pub evidence: Evidence,
}

/// Result of `embedpilot state`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StateReport {
    pub session_id: SessionId,
    pub stop_id: StopId,
    pub state: TargetRunState,
    pub stop_reason: Option<StopReason>,
    pub registers: Option<CoreRegisters>,
    pub fault_registers: Option<FaultRegisters>,
    pub exception_frame: Option<ExceptionFrame>,
    pub breakpoints: Vec<u32>,
    pub evidence: Evidence,
}

/// Result of `embedpilot diagnose` (M0 returns raw fault evidence only).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiagnoseReport {
    pub session_id: SessionId,
    pub stop_id: StopId,
    pub state: TargetRunState,
    pub stop_reason: Option<StopReason>,
    pub fault_detected: bool,
    pub fault_registers: FaultRegisters,
    pub exception_frame: Option<ExceptionFrame>,
    pub pc: Option<u32>,
    pub note: String,
    pub evidence: Evidence,
}

/// Result of `embedpilot read-mem`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReadMemoryReport {
    pub session_id: SessionId,
    pub stop_id: StopId,
    pub address: u32,
    pub length: usize,
    /// Hex-encoded bytes for small reads (<= `INLINE_READ_MAX_BYTES`).
    pub data_hex: Option<String>,
    /// Artifact reference for large reads written to disk.
    pub artifact: Option<ArtifactRef>,
    pub evidence: Evidence,
}

/// Result of `embedpilot write-mem` when the safety policy allows execution.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WriteMemoryReport {
    pub session_id: SessionId,
    pub stop_id: StopId,
    pub address: u32,
    pub length: usize,
    pub bytes_written: usize,
    pub verified: bool,
    pub evidence: Evidence,
}

/// Result of `embedpilot break set`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SetBreakpointReport {
    pub session_id: SessionId,
    pub stop_id: StopId,
    pub breakpoint: BreakpointInfo,
    pub breakpoints: Vec<u32>,
    pub evidence: Evidence,
}

/// Result of `embedpilot break clear`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClearBreakpointReport {
    pub session_id: SessionId,
    pub stop_id: StopId,
    pub address: u32,
    pub breakpoints: Vec<u32>,
    pub evidence: Evidence,
}

/// Result of `embedpilot break list`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BreakpointListReport {
    pub session_id: SessionId,
    pub stop_id: StopId,
    pub breakpoints: Vec<u32>,
    pub evidence: Evidence,
}

/// Result of `--dry-run`: planned action + safety classification, no target access.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanReport {
    pub dry_run: bool,
    pub command: String,
    pub action: Action,
    pub safety: SafetyAssessment,
    pub target: Option<TargetInfo>,
    pub session_id: Option<SessionId>,
    pub note: String,
}
