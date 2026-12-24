//! Session-level probe abstraction and optional capability sub-interfaces.
//!
//! `ProbeBackend` intentionally stays narrow: it contains only the operations
//! every debugger supports (connect/disconnect, run control, memory, core
//! registers, breakpoints, capabilities). Optional features such as SWO, RTT and
//! ETM live in separate sub-traits (`SwoSource`, `RttSource`, `TraceSource`) so a
//! backend can declare unsupported capabilities structurally instead of returning
//! an empty success.

use ep_core::{
    BackendKind, CoreRegisters, ErrorInfo, ExceptionFrame, FaultRegisters, ProbeCapabilities,
    StopId, StopInfo, TargetInfo, TargetRunState,
};
use serde::{Deserialize, Serialize};

/// Selection criteria passed to a [`BackendFactory`].
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ProbeSelector {
    /// Optional probe serial number; when omitted the factory picks its default.
    pub serial: Option<String>,
    /// Optional target part override (defaults to the backend's configured target).
    pub target_part: Option<String>,
}

/// Information returned after a successful connect.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectInfo {
    pub target: TargetInfo,
    pub stop: StopInfo,
}

/// Information returned after setting a hardware breakpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BreakpointInfo {
    pub address: u32,
    pub index: usize,
}

/// Firmware container format for flash programming.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FirmwareFormat {
    Bin,
    Elf,
    Hex,
}

impl FirmwareFormat {
    /// Detect format from file extension and/or leading magic bytes.
    pub fn detect(file_path: &str, data: &[u8]) -> Self {
        let lower = file_path.to_ascii_lowercase();
        if lower.ends_with(".elf") || data.starts_with(&[0x7f, b'E', b'L', b'F']) {
            Self::Elf
        } else if lower.ends_with(".hex") || lower.ends_with(".ihex") {
            Self::Hex
        } else {
            Self::Bin
        }
    }
}

/// Request passed to [`ProbeBackend::flash_program`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlashProgramRequest {
    pub file_path: String,
    pub format: FirmwareFormat,
    pub address: u32,
    pub length: u32,
    pub data: Vec<u8>,
}

/// Result of a flash programming attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlashProgramResult {
    pub bytes_written: usize,
    pub verified: bool,
    pub target_address: u32,
    pub warnings: Vec<String>,
}

/// Descriptor of an available probe/backend produced before opening a session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeDescriptor {
    pub kind: BackendKind,
    pub backend_name: String,
    pub implementation: String,
    pub version: String,
    pub vendor: String,
    pub product: String,
    pub serial: Option<String>,
    pub transport: String,
    pub description: String,
    pub capabilities: ProbeCapabilities,
    pub target: TargetInfo,
}

/// Session-level probe backend contract.
///
/// M0 uses synchronous `Result` signatures; the daemon facade isolates callers
/// from this trait so M1 can introduce async/RPC uniformly if needed.
/// All methods are object-safe.
pub trait ProbeBackend: Send {
    /// Short backend name, e.g. `"FakeBackend"` / `"ProbeRsBackend"`.
    fn backend_name(&self) -> &str;

    /// Optional downcast hook used by daemon test/debug hooks (FakeBackend only).
    fn as_any_mut(&mut self) -> Option<&mut dyn std::any::Any> {
        None
    }

    /// Probe serial, if known.
    fn probe_serial(&self) -> Option<&str> {
        None
    }

    /// Runtime-discovered capabilities. Never branch on probe brand elsewhere.
    fn capabilities(&self) -> ProbeCapabilities;

    /// Current stop generation (`stop_id`).
    fn current_stop_id(&self) -> StopId;

    /// Whether the target core is currently running or halted.
    fn run_state(&self) -> TargetRunState;

    /// Target description, if known before/after connection.
    fn target_info(&self) -> Option<TargetInfo> {
        None
    }

    /// Open the debug session and leave the target halted at its reset vector.
    fn connect(&mut self) -> Result<ConnectInfo, ErrorInfo>;

    /// Close the debug session. Calling it twice must succeed (idempotent).
    fn disconnect(&mut self) -> Result<(), ErrorInfo>;

    /// Halt the target. Idempotent when already halted (does not bump `stop_id`).
    fn halt(&mut self) -> Result<StopInfo, ErrorInfo>;

    /// Resume the target.
    fn resume(&mut self) -> Result<(), ErrorInfo>;

    /// Execute one instruction while halted; enters a new stopped generation.
    fn step(&mut self) -> Result<StopInfo, ErrorInfo>;

    /// Reset the target and halt at the reset vector; bumps `stop_id`.
    fn reset(&mut self) -> Result<StopInfo, ErrorInfo>;

    /// Read memory bytes. Must reject ranges outside mapped memory.
    fn read_memory(&mut self, address: u32, length: usize) -> Result<Vec<u8>, ErrorInfo>;

    /// Write memory bytes. Must reject ranges outside mapped memory.
    fn write_memory(&mut self, address: u32, data: &[u8]) -> Result<(), ErrorInfo>;

    /// Read core registers (only meaningful while halted).
    fn read_core_registers(&mut self) -> Result<CoreRegisters, ErrorInfo>;

    /// Set a hardware breakpoint.
    fn set_breakpoint(&mut self, address: u32) -> Result<BreakpointInfo, ErrorInfo>;

    /// Clear an existing hardware breakpoint.
    fn clear_breakpoint(&mut self, address: u32) -> Result<(), ErrorInfo>;

    /// List active breakpoints (optional capability).
    fn list_breakpoints(&self) -> Result<Vec<u32>, ErrorInfo> {
        Err(ErrorInfo::unsupported_capability("breakpoint_list"))
    }

    /// Read Cortex-M fault status registers (optional for non-Cortex-M targets).
    fn read_fault_registers(&mut self) -> Result<FaultRegisters, ErrorInfo> {
        Err(ErrorInfo::unsupported_capability("fault_registers"))
    }

    /// Read the stacked Cortex-M exception frame, if one exists.
    fn read_exception_frame(&mut self) -> Result<Option<ExceptionFrame>, ErrorInfo> {
        Ok(None)
    }

    /// Backend-level warnings to attach to evidence (e.g. simulated dropped data).
    fn backend_warnings(&self) -> Vec<String> {
        Vec::new()
    }

    /// Configure attach-only semantics before [`ProbeBackend::connect`].
    ///
    /// Attach-only backends must not erase flash or reset the target on connect.
    fn set_attach_only(&mut self, _attach_only: bool) {}

    /// Apply the caller's timeout budget to backend transport operations.
    fn set_timeout(&mut self, _timeout: std::time::Duration) {}

    /// Apply explicit SWD clock speed in kHz before initial connect (0 = keep default).
    fn set_swd_khz(&mut self, _swd_khz: u32) {}

    /// Apply explicit OpenOCD target cfg before initial connect.
    fn set_openocd_target_cfg(&mut self, _target_cfg: &str) {}

    /// One-shot probe/tool startup check used by `doctor --probe-open`.
    ///
    /// Implementations must stay within `timeout`, must not create a session or
    /// lease, and must force-clean any child process before returning.
    fn probe_open(&mut self, _timeout: std::time::Duration) -> Result<String, ErrorInfo> {
        Err(ErrorInfo::unsupported_capability("probe_open"))
    }

    /// SWD connect negotiation diagnostics: `(requested_khz, actual_khz, attempts_json)`.
    fn swd_negotiation_info(&self) -> Option<(u32, u32, Vec<serde_json::Value>)> {
        None
    }

    /// Structured error returned by daemon when `capabilities().flash_program` is false.
    fn unsupported_flash_error(&self, operation: &str) -> ErrorInfo {
        ErrorInfo::unsupported_capability(operation)
    }

    /// Program a firmware image into target flash (L3; policy enforced by daemon).
    fn flash_program(
        &mut self,
        _request: &FlashProgramRequest,
    ) -> Result<FlashProgramResult, ErrorInfo> {
        Err(ErrorInfo::unsupported_capability("flash_program"))
    }

    /// Erase a target flash range (L3; policy enforced by daemon).
    fn flash_erase(&mut self, _address: u32, _length: u32) -> Result<(), ErrorInfo> {
        Err(ErrorInfo::unsupported_capability("flash_erase"))
    }

    /// Erase the whole target flash (L3; policy enforced by daemon).
    fn chip_erase(&mut self) -> Result<(), ErrorInfo> {
        Err(ErrorInfo::unsupported_capability("chip_erase"))
    }
}

/// Optional SWO/ITM source sub-interface (M3).
///
/// Default implementation fails closed with `UNSUPPORTED_CAPABILITY` so a
/// backend with `trace.swo_itm == false` can never accidentally return empty
/// success or masquerade another channel as SWO.
pub trait SwoSource {
    fn read_swo(&mut self) -> Result<Vec<u8>, ErrorInfo> {
        Err(ErrorInfo::swo_unsupported())
    }
}

/// Optional host-side RTT source sub-interface (M3).
///
/// Host-side RTT normally uses RAM scanning + `ProbeBackend::read_memory` /
/// `write_memory` (see `ep-daemon` RTT engine), which works uniformly across
/// GDB RSP backends. Native firmware RTT adapters may override `read_rtt`.
pub trait RttSource {
    fn read_rtt(&mut self, _channel: usize) -> Result<Vec<u8>, ErrorInfo> {
        Err(
            ErrorInfo::unsupported_capability("native_rtt_source").next_action(
                "使用主机侧 RTT（`embedpilot rtt read --session <ID>`，直接扫描目标 RAM 控制块）",
            ),
        )
    }
    fn rtt_dropped_bytes(&self) -> u64 {
        0
    }
}

/// Optional ETM trace source sub-interface.
///
/// Backends without ETM must return a structured `UNSUPPORTED_CAPABILITY` error
/// and never pretend SWO is ETM.
pub trait TraceSource {
    fn start_etm_trace(&mut self) -> Result<(), ErrorInfo>;
    fn read_etm_trace(&mut self) -> Result<Vec<u8>, ErrorInfo>;
    fn stop_etm_trace(&mut self) -> Result<(), ErrorInfo>;
}

/// Factory plug-in entry point for registering a probe backend.
pub trait BackendFactory: Send + Sync {
    fn backend_kind(&self) -> BackendKind;
    fn describe_probe(&self) -> ProbeDescriptor;
    fn open(&self, selector: &ProbeSelector) -> Result<Box<dyn ProbeBackend>, ErrorInfo>;
}
