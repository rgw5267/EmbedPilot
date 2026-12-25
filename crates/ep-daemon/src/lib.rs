//! EmbedPilot resident daemon layer (M1).

pub mod artifact;
pub mod audit;
pub mod core_elf;
pub mod daemon;
pub mod environment;
pub mod event_bus;
pub mod ipc;
pub mod lease;
pub mod m3_ops;
pub mod range;
pub mod recovery;
pub mod reports;
pub mod rtos_ops;
pub mod rtt;
pub mod serial;
pub mod web;

pub use artifact::ArtifactStore;
pub use audit::{AuditEntry, AuditListReport, AuditLogger, AUDIT_ENV_DIR};
pub use daemon::{CallOptions, Daemon, FakeHookParams, SharedBackend, INLINE_READ_MAX_BYTES};
pub use ep_safety::{
    Action, SafetyAssessment, SafetyClassifier, SafetyDecision, SafetyLevel, SafetyPolicy,
};
pub use event_bus::{EventBus, Subscription, EVENT_CHANNEL_CAPACITY};
pub use ipc::{
    endpoint_display, normalize_pipe_name, resolve_pipe_name, DaemonClient, DaemonServerConfig,
    RpcOptions, RunningDaemonServer, PROTOCOL_VERSION,
};
pub use lease::{LeaseTable, ProbeLease, DEFAULT_LEASE_TTL_SECS};
pub use m3_ops::{
    parse_hex_data, wait_task_status, BgTaskHandle, RttParams, RttWriteParams, SampleParams,
    SerialCaptureParams, SerialLeaseInfo, SerialWriteParams,
};
pub use range::{MAX_WRITE_MEM_BYTES, PERIPH_WRITE_BASE, PERIPH_WRITE_SIZE};
pub use recovery::{is_transport_failure, RecoverySessionState, RecoveryTracker};
pub use reports::{
    BreakPrecheck, BreakpointListReport, CheckStatus, ClearBreakpointReport, ConnectReport,
    CoreDumpReport, CoreSegmentInfo, DaemonStartReport, DaemonStatusReport, DaemonStopReport,
    DiagnoseReport, DisconnectReport, DoctorCheck, DoctorReport, DriverGuidance, EnvironmentReport,
    EraseReport, FaultSummary, FlashReport, PeriphReadReport, PeriphRegisterValue, PlanReport,
    ProbeEnumerationSummary, ProbeInfo, ReadMemoryReport, RtosTasksReport, RttReadReport,
    RttStreamSummary, RttWriteReport, SafetyPolicySummary, SampleColumnStats, SampleSummaryReport,
    SampleSymbolInfo, SerialCaptureReport, SerialListReport, SerialWriteReport,
    SetBreakpointReport, StateReport, SvdGetReport, SvdListReport, SymbolReport,
    TargetControlReport, TaskStatusReport, TaskStopReport, ToolInfo, WriteMemoryReport,
};
pub use rtos_ops::CoreDumpArgs;
pub use rtt::{RttCursorState, RttMode, RttReadOutcome, UpDescriptor};
pub use serial::{
    MockSerialTransport, NativeSerialTransport, SerialPortHandle, SerialPortInfoRecord,
    SerialTransport,
};
pub use web::{generate_token, start_web_server, WebServerHandle, ACTION_WHITELIST};
