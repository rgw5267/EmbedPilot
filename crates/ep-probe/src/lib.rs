//! EmbedPilot probe layer: session-level `ProbeBackend` trait, `BackendFactory`
//! registry, shared GDB RSP client / GDB server supervisor and the M1 real
//! backends:
//!
//! - [`fake::FakeBackend`]: in-memory GD32F303VE simulator for no-hardware CI
//! - [`jlink::JLinkGdbServerBackend`]: official `JLinkGDBServerCL.exe` over
//!   GDB RSP (official SEGGER driver, no WinUSB)
//! - [`probers::ProbeRsBackend`]: CMSIS-DAP via `probe-rs 0.32.0`
//! - [`openocd::OpenOcdBackend`]: generic OpenOCD fallback reusing the shared
//!   GDB RSP/supervisor foundation

pub mod backend;
pub mod fake;
pub mod gdb_backend;
pub mod gdbrsp;
pub mod gdbserver;
pub mod jlink;
pub mod openocd;
pub mod probers;
pub mod registry;
pub mod routing;
pub mod tools;

pub use backend::{
    BackendFactory, BreakpointInfo, ConnectInfo, FirmwareFormat, FlashProgramRequest,
    FlashProgramResult, ProbeBackend, ProbeDescriptor, ProbeSelector, RttSource, SwoSource,
    TraceSource,
};
pub use fake::{
    fake_capabilities, FakeBackend, FakeBackendFactory, FakeConfig, HardFaultInjection,
};
pub use gdb_backend::GdbServerFlavor;
pub use gdbrsp::{
    monitor_output_has_error, GdbBreakKind, GdbMonitorResult, GdbRspClient, GdbStopReply,
    GdbSupported,
};
pub use gdbserver::{
    allocate_loopback_port, classify_jlink_startup_stage, GdbServerLauncher, JLinkStartupStage,
    LaunchedGdbServer, ManagedServer, ServerFlavor, ServerSpec, SupervisedGdbServerLauncher,
    SupervisedServer, LOOPBACK_BIND_HOST,
};
pub use jlink::{
    jlink_gdb_capabilities, JLinkConfig, JLinkExecOutcome, JLinkFlashExecutor,
    JLinkGdbServerBackend, JLinkGdbServerFactory, ProcessJLinkFlashExecutor,
};
pub use openocd::{openocd_capabilities, OpenOcdBackend, OpenOcdConfig, OpenOcdFactory};
pub use probers::{
    default_probers_capabilities, probers_capabilities_for_target, EnumerationResult,
    ProbeEnumerator, ProbeRsBackend, ProbeRsBackendFactory, ProbeRsConfig, RealProbeEnumerator,
    PROBE_RS_VERSION,
};
pub use registry::BackendRegistry;
pub use routing::{
    probers_jlink_driver_error, resolve_effective_backend, select_cmsisdap_probe, EnumeratedProbe,
    ParsedProbeSelector, ProbeFamily, ProbeTransport,
};
pub use tools::{find_jlink_exe, find_jlink_gdb_server, find_openocd, ToolLookup};
