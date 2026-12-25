//! Serializable report/result contracts returned by the daemon facade and IPC.

use ep_core::{
    ArtifactRef, BackendInfo, CoreRegisters, Evidence, ExceptionFrame, FaultRegisters,
    ProbeCapabilities, SessionId, StopId, StopReason, TargetInfo, TargetRunState,
};
use ep_probe::BreakpointInfo;
use ep_safety::{Action, SafetyAssessment};
use ep_target::{
    AddressResolution, DecodedRegister, ElfMatchReport, FaultDiagnosis, InlineFrame,
    PeripheralSummary, SourceLocation, StackTrace, SvdPeripheral, SvdRegister, Symbol, VarValue,
};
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
    /// M4 confirmation flags summary (anti-mistake switches, not auth tokens).
    #[serde(default)]
    pub confirm_flags: String,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub swd_speed_khz_requested: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub swd_speed_khz_actual: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub swd_speed_attempts: Vec<serde_json::Value>,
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

/// Compact fault summary embedded in `state` snapshots.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FaultSummary {
    pub stop_id: StopId,
    pub active_fault: bool,
    pub exception_name: String,
    pub exception_number: u16,
    pub top_hypothesis_code: Option<String>,
    pub top_hypothesis_summary: Option<String>,
    pub hypotheses_count: usize,
}

/// Result of `embedpilot state`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StateReport {
    pub session_id: SessionId,
    pub stop_id: StopId,
    pub state: TargetRunState,
    pub run_state: TargetRunState,
    pub stop_reason: Option<StopReason>,
    pub registers: Option<CoreRegisters>,
    pub fault_registers: Option<FaultRegisters>,
    pub exception_frame: Option<ExceptionFrame>,
    pub breakpoints: Vec<u32>,
    #[serde(default)]
    pub warnings: Vec<String>,
    #[serde(default)]
    pub elf_path: Option<String>,
    #[serde(default)]
    pub svd_path: Option<String>,
    #[serde(default)]
    pub pc_resolution: Option<AddressResolution>,
    #[serde(default)]
    pub stack_trace: Option<StackTrace>,
    #[serde(default)]
    pub locals: Vec<VarValue>,
    #[serde(default)]
    pub fault_summary: Option<FaultSummary>,
    #[serde(default)]
    pub elf_check: Option<ElfMatchReport>,
    pub evidence: Evidence,
}

/// Result of `embedpilot diagnose`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiagnoseReport {
    pub session_id: SessionId,
    pub stop_id: StopId,
    pub state: TargetRunState,
    pub run_state: TargetRunState,
    pub stop_reason: Option<StopReason>,
    pub fault_detected: bool,
    #[serde(default)]
    pub active_fault: bool,
    pub fault_registers: FaultRegisters,
    pub exception_frame: Option<ExceptionFrame>,
    pub pc: Option<u32>,
    pub note: String,
    #[serde(default)]
    pub diagnosis: Option<FaultDiagnosis>,
    #[serde(default)]
    pub elf_path: Option<String>,
    #[serde(default)]
    pub svd_path: Option<String>,
    #[serde(default)]
    pub elf_check: Option<ElfMatchReport>,
    #[serde(default)]
    pub warnings: Vec<String>,
    pub evidence: Evidence,
}

/// Result of `embedpilot rtos tasks`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RtosTasksReport {
    pub session_id: SessionId,
    pub stop_id: StopId,
    pub kernel: String,
    pub kernel_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rtos_kind: Option<String>,
    pub detected: bool,
    pub tick_count: Option<u32>,
    pub task_count: usize,
    pub tasks: Vec<ep_target::RtosTask>,
    pub warnings: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elf_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elf_matches_target: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<Evidence>,
}

/// One dumped memory segment descriptor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoreSegmentInfo {
    pub address: u32,
    pub size: u64,
}

/// Result of `embedpilot core dump`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoreDumpReport {
    pub file: String,
    pub manifest_file: String,
    pub size_bytes: u64,
    pub stop_id: StopId,
    pub session_id: SessionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rtos_kind: Option<String>,
    pub segments_count: usize,
    pub segments: Vec<CoreSegmentInfo>,
    pub warnings: Vec<String>,
}

/// Result of offline `svd list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SvdListReport {
    pub svd_file: String,
    pub device_name: String,
    pub filter: Option<String>,
    pub peripheral_count: usize,
    pub peripherals: Vec<PeripheralSummary>,
}

/// Result of offline `svd get`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SvdGetReport {
    pub svd_file: String,
    pub device_name: String,
    pub peripheral: SvdPeripheral,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub register: Option<SvdRegister>,
}

/// Result of `symbol` lookup (offline or with session).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SymbolReport {
    pub elf_path: String,
    pub query: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub address: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<Symbol>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol_offset: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub function: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub location: Option<SourceLocation>,
    pub line_info_available: bool,
    #[serde(default)]
    pub inline_frames: Vec<InlineFrame>,
    #[serde(default)]
    pub warnings: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<SessionId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_id: Option<StopId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub elf_check: Option<ElfMatchReport>,
}

/// One decoded peripheral register value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeriphRegisterValue {
    pub name: String,
    pub address: u32,
    pub address_offset: u32,
    pub raw_value: Option<u32>,
    pub raw_hex: Option<String>,
    pub decoded: Option<DecodedRegister>,
    pub read_error: Option<String>,
}

/// Result of online `periph` read (or offline raw decode shape).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PeriphReadReport {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<SessionId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_id: Option<StopId>,
    pub svd_file: String,
    pub peripheral: String,
    pub base_address: u32,
    pub registers: Vec<PeriphRegisterValue>,
    pub warnings: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evidence: Option<Evidence>,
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

/// Pre-flight diagnostics attached to `break set` (M4).
/// Warnings/hints never block valid hardware breakpoints except explicit
/// hardware-breakpoint limit overflow when software breakpoints are unsupported.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BreakPrecheck {
    pub warnings: Vec<String>,
    pub hints: Vec<String>,
    pub elf_matches_target: Option<bool>,
    pub in_code_section: Option<bool>,
}

/// Result of `embedpilot break set`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SetBreakpointReport {
    pub session_id: SessionId,
    pub stop_id: StopId,
    pub breakpoint: BreakpointInfo,
    pub breakpoints: Vec<u32>,
    #[serde(default)]
    pub precheck: BreakPrecheck,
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

/// Result of `rtt read`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RttReadReport {
    pub session_id: SessionId,
    pub channel: u16,
    pub cb_address: u32,
    pub rtt_mode: String,
    pub bytes_read: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matched_count: Option<usize>,
    pub text_preview: String,
    pub overflow_suspected: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dropped_bytes_estimate: Option<u64>,
    pub file: String,
    pub warnings: Vec<String>,
    pub evidence: Evidence,
}

/// Result of `rtt write`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RttWriteReport {
    pub dry_run: bool,
    pub session_id: SessionId,
    pub channel: u16,
    pub cb_address: Option<u32>,
    pub bytes_written: usize,
    pub planned_bytes: usize,
    pub down_wr_off_before: Option<u32>,
    pub down_wr_off_after: Option<u32>,
    pub down_rd_off_before: Option<u32>,
    pub down_free_before: Option<u32>,
    pub down_free_after: Option<u32>,
    pub flags: Option<u32>,
    pub read_ms: u64,
    pub read_channel: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_preview: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_bytes: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_file: Option<String>,
    pub warnings: Vec<String>,
    pub evidence: Evidence,
}

/// Final summary of an RTT background stream task.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RttStreamSummary {
    pub task_id: String,
    pub session_id: SessionId,
    pub channel: u16,
    pub duration_ms: u64,
    pub bytes_collected: usize,
    pub chunks: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matched_count: Option<usize>,
    pub file: String,
    pub rtt_mode: String,
    pub overflow_suspected: bool,
    pub limit_reached: bool,
    pub cancelled: bool,
    pub warnings: Vec<String>,
    pub evidence: Evidence,
}

/// Generic background task status (`task_status` RPC).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskStatusReport {
    pub task_id: String,
    pub kind: String,
    pub session_id: SessionId,
    /// "running" | "completed" | "cancelled" | "failed"
    pub state: String,
    pub elapsed_ms: u64,
    pub samples: u64,
    pub bytes_collected: u64,
    pub limit_reached: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<ep_core::ErrorInfo>,
}

/// Result of `rtt stop` / `sample stop`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskStopReport {
    pub session_id: SessionId,
    pub kind: String,
    pub stopped_count: usize,
    pub stopped_task_ids: Vec<String>,
    pub results: Vec<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_result: Option<serde_json::Value>,
    pub evidence: Evidence,
}

/// Result of `serial list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SerialListReport {
    pub ports: Vec<crate::serial::SerialPortInfoRecord>,
    pub count: usize,
}

/// Final summary of `serial capture`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SerialCaptureReport {
    pub task_id: String,
    pub port: String,
    pub baud: u32,
    pub bytes_read: usize,
    pub ignore_first_ms: u64,
    pub ignored_prefix_bytes: usize,
    pub duration_ms: u64,
    pub matched: bool,
    pub stop_reason: String,
    pub cancelled: bool,
    pub head_preview: String,
    pub tail_preview: String,
    pub file: String,
    pub warnings: Vec<String>,
    pub evidence: Evidence,
}

/// Result of `serial write`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SerialWriteReport {
    pub dry_run: bool,
    pub bytes_written: usize,
    pub port: String,
    pub baud: u32,
    pub ignore_first_ms: u64,
    pub ignored_prefix_bytes: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capture_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_bytes: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_preview: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_file: Option<String>,
    pub warnings: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evidence: Option<Evidence>,
}

/// Per-symbol metadata inside `sample` summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SampleSymbolInfo {
    pub name: String,
    pub address: u32,
    pub byte_size: usize,
    pub type_kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub field_path: Option<String>,
}

/// Column statistics inside `sample` summary.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SampleColumnStats {
    pub count: usize,
    pub min: f64,
    pub max: f64,
    pub mean: f64,
    pub first: f64,
    pub last: f64,
}

/// Final summary of `sample`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SampleSummaryReport {
    pub task_id: String,
    pub session_id: SessionId,
    pub file: String,
    pub samples: usize,
    pub duration_ms: u64,
    pub requested_period_ms: u64,
    pub actual_mean_period_ms: f64,
    pub max_period_ms: f64,
    pub missed_period_estimate: u64,
    pub read_error_count: usize,
    pub limit_reached: bool,
    pub cancelled: bool,
    pub symbols: Vec<SampleSymbolInfo>,
    pub stats: std::collections::BTreeMap<String, SampleColumnStats>,
    pub run_state_at_end: TargetRunState,
    pub warnings: Vec<String>,
    pub evidence: Evidence,
}
