//! EmbedPilot resident daemon layer (M1).
//!
//! - [`Daemon`]: long-lived session/lease/safety/evidence/factory state
//! - [`ipc`]: Windows named pipe / Unix domain socket JSON-RPC server & client
//! - [`artifact`]: large-result artifact store
//! - [`reports`]: stable JSON report contracts shared with the CLI

pub mod artifact;
pub mod daemon;
pub mod environment;
pub mod ipc;
pub mod lease;
pub mod reports;

pub use artifact::ArtifactStore;
pub use daemon::{CallOptions, Daemon, FakeHookParams, INLINE_READ_MAX_BYTES};
pub use ep_safety::{
    Action, SafetyAssessment, SafetyClassifier, SafetyDecision, SafetyLevel, SafetyPolicy,
};
pub use ipc::{
    endpoint_display, resolve_pipe_name, DaemonClient, DaemonServerConfig, RpcOptions,
    RunningDaemonServer, PROTOCOL_VERSION,
};
pub use lease::{LeaseTable, ProbeLease, DEFAULT_LEASE_TTL_SECS};
pub use reports::{
    BreakpointListReport, CheckStatus, ClearBreakpointReport, ConnectReport, DaemonStartReport,
    DaemonStatusReport, DaemonStopReport, DiagnoseReport, DisconnectReport, DoctorCheck,
    DoctorReport, DriverGuidance, EnvironmentReport, EraseReport, FaultSummary, FlashReport,
    PeriphReadReport, PeriphRegisterValue, PlanReport, ProbeEnumerationSummary, ProbeInfo,
    ReadMemoryReport, SafetyPolicySummary, SetBreakpointReport, StateReport, SvdGetReport,
    SvdListReport, SymbolReport, TargetControlReport, ToolInfo, WriteMemoryReport,
};
