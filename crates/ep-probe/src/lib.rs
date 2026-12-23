//! EmbedPilot probe layer: session-level `ProbeBackend` trait, `BackendFactory`
//! registration and the M0 `FakeBackend` simulator.
//!
//! M1 adds `ProbeRsBackend` and `OpenOcdBackend` behind the same traits without
//! touching daemon/CLI contracts. M0 deliberately has no `probe-rs` dependency.

pub mod backend;
pub mod fake;
pub mod registry;

pub use backend::{
    BackendFactory, BreakpointInfo, ConnectInfo, ProbeBackend, ProbeDescriptor, ProbeSelector,
    RttSource, SwoSource, TraceSource,
};
pub use fake::{
    fake_capabilities, FakeBackend, FakeBackendFactory, FakeConfig, HardFaultInjection,
};
pub use registry::BackendRegistry;
