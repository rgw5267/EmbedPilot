//! Cortex-M fault decoding boundary (implementation lands in M2).
//!
//! M0 provides only the structured report/hypothesis types and the decoder port.
//! The actual bit-field decoding and ranked-hypothesis generation for `diagnose`
//! are implemented in M2.

use ep_core::Confidence;
pub use ep_core::{ExceptionFrame, FaultRegisters};
use serde::{Deserialize, Serialize};

/// A single ranked root-cause hypothesis produced by the fault decoder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FaultHypothesis {
    pub rank: u8,
    pub summary: String,
    pub confidence: Confidence,
    pub rationale: String,
    pub next_command: String,
}

/// Structured Cortex-M fault report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FaultReport {
    pub registers: FaultRegisters,
    pub frame: Option<ExceptionFrame>,
    pub fault_pc: Option<u32>,
    pub hypotheses: Vec<FaultHypothesis>,
}

/// Port that turns fault registers + stacked frame into a bit-decoded report.
pub trait FaultDecoder: Send + Sync {
    fn decode(&self, registers: &FaultRegisters, frame: Option<&ExceptionFrame>) -> FaultReport;
}
