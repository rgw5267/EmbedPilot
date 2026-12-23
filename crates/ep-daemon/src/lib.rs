//! EmbedPilot daemon facade (M0 in-process core service).
//!
//! CLI, Web GUI (M5) and MCP (P1) are thin shells over this facade. M0 keeps
//! state in memory; M1 replaces the internals with local IPC while keeping the
//! report/error contracts stable.

pub mod artifact;
pub mod daemon;
pub mod lease;
pub mod reports;

pub use artifact::ArtifactStore;
pub use daemon::{CallOptions, Daemon, INLINE_READ_MAX_BYTES};
pub use ep_safety::{
    Action, SafetyAssessment, SafetyClassifier, SafetyDecision, SafetyLevel, SafetyPolicy,
};
pub use lease::{LeaseTable, ProbeLease, DEFAULT_LEASE_TTL_SECS};
pub use reports::{
    BreakpointListReport, CheckStatus, ClearBreakpointReport, ConnectReport, DiagnoseReport,
    DisconnectReport, DoctorCheck, DoctorReport, PlanReport, ReadMemoryReport, SetBreakpointReport,
    StateReport, TargetControlReport, WriteMemoryReport,
};
