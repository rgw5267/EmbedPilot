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
}

/// Optional SWO/ITM source sub-interface (M3).
pub trait SwoSource {
    fn read_swo(&mut self) -> Result<Vec<u8>, ErrorInfo>;
}

/// Optional host-side RTT source sub-interface (M3).
pub trait RttSource {
    fn read_rtt(&mut self, channel: usize) -> Result<Vec<u8>, ErrorInfo>;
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
