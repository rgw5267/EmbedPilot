//! EmbedPilot core contracts.
//!
//! This crate holds pure types and contracts shared by every other crate. It has
//! no hardware, CLI (`clap`), async runtime or probe-library dependencies so that
//! the daemon domain logic and external JSON contract remain isolated from backend
//! implementation details (ports-and-adapters / ACL boundary).

pub mod capability;
pub mod debug;
pub mod error;
pub mod evidence;
pub mod ids;
pub mod safety;
pub mod time;

pub use capability::{
    BackendInfo, BackendKind, ProbeCapabilities, TargetInfo, TraceCapability, UsbSpeed,
};
pub use debug::{
    CoreRegisters, ExceptionFrame, FaultRegisters, StopInfo, StopReason, TargetRunState,
};
pub use error::{codes, ErrorCategory, ErrorInfo, ExitCode, M0_NEXT_ACTION};
pub use evidence::{
    ArtifactRef, Confidence, Evidence, EvidenceBuilder, EvidenceData, EvidenceError,
    MAX_INLINE_DATA_BYTES,
};
pub use ids::{ArtifactId, EvidenceId, SessionId, StopId};
pub use safety::SafetyLevel;
