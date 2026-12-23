//! Serializable report/result contracts returned by the daemon facade and IPC.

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

/// Tool discovery result exposed by doctor (`JLinkGDBServerCL.exe`, `JLink.exe`, `openocd`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolInfo {
    pub name: String,
    pub found: bool,
    pub path: Option<String>,
    pub source: Option<String>,
    pub install_hint: String,
    pub candidates_checked: Vec<String>,
}

/// Enumerated probe descriptor exposed by doctor (no hardware dependency in CLI).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeInfo {
    pub vendor_id: u16,
    pub product_id: u16,
    pub interface: Option<u8>,
    pub serial: Option<String>,
    pub vendor: String,
    pub product: String,
    pub transport: String,
    pub probe_type: String,
    pub family: String,
    pub cmsis_dap_version: Option<u8>,
    pub recommended_backend: String,
    pub jlink_requires_winusb_for_probers: bool,
}

/// Summary of probe-rs compile state and probe enumeration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeEnumerationSummary {
    pub compiled: bool,
    pub probe_rs_version: String,
    pub count: usize,
    pub probes: Vec<ProbeInfo>,
    pub warning: Option<String>,
    pub error: Option<String>,
}

/// Driver-mode policy guidance (read-only; never switches drivers).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriverGuidance {
    pub jlink_official_driver_policy: String,
    pub winusb_auto_switch: bool,
    pub detected_jlink_tool: bool,
    pub detected_jlink_probes: usize,
    pub detected_cmsisdap_probes: usize,
    pub explanation: String,
}

/// Default safety policy summary reported by doctor/daemon status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SafetyPolicySummary {
    pub l0: String,
    pub l1: String,
    pub l2: String,
    pub l3: String,
    pub l4: String,
    pub m1_flags: String,
}

/// Host environment diagnostics included in every `doctor` report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvironmentReport {
    pub fake_available: bool,
    pub probe_rs: ProbeEnumerationSummary,
    pub jlink_gdb_server: ToolInfo,
    pub jlink_exe: ToolInfo,
    pub openocd: ToolInfo,
    pub driver_guidance: DriverGuidance,
    pub safety_policy_defaults: SafetyPolicySummary,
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
    pub environment: EnvironmentReport,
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
    pub attach_only: bool,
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

/// Result of `embedpilot diagnose`.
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

/// Result of `embedpilot flash` after confirmation and backend execution.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FlashReport {
    pub session_id: SessionId,
    pub stop_id: StopId,
    pub file: String,
    pub address: u32,
    pub bytes_written: usize,
    pub verified: bool,
    pub warnings: Vec<String>,
    pub evidence: Evidence,
}

/// Result of `embedpilot erase` (range or chip erase).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EraseReport {
    pub session_id: SessionId,
    pub stop_id: StopId,
    pub chip_erase: bool,
    pub address: Option<u32>,
    pub length: Option<u32>,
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

/// Result of `embedpilot daemon status` / daemon `status` RPC.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DaemonStatusReport {
    pub running: bool,
    pub pid: Option<u32>,
    pub endpoint: String,
    pub protocol_version: u32,
    pub uptime_ms: u64,
    pub version: String,
    pub active_sessions: Vec<SessionId>,
    pub active_leases: Vec<ProbeLease>,
    pub safety_policy_defaults: SafetyPolicySummary,
}

/// Result of `embedpilot daemon start`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonStartReport {
    pub endpoint: String,
    pub pid: Option<u32>,
    pub started: bool,
    pub already_running: bool,
}

/// Result of `embedpilot daemon stop`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonStopReport {
    pub endpoint: String,
    pub stopped: bool,
    pub was_running: bool,
}
