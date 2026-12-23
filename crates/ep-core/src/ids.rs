//! Strongly typed identifiers used across EmbedPilot contracts.
//!
//! All identifiers serialize transparently as strings (or integers for [`StopId`])
//! so the JSON wire format stays stable and easy for agents to carry between calls.

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

static ID_COUNTER: AtomicU64 = AtomicU64::new(0);

fn generate_id(prefix: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let pid = u64::from(std::process::id());
    let count = ID_COUNTER.fetch_add(1, Ordering::Relaxed);
    // Mix timestamp, pid and counter so IDs are unique within a process as well as
    // across quick successive CLI invocations.
    let mixed = nanos ^ (pid << 32) ^ count.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    format!("{prefix}-{mixed:016x}")
}

/// Monotonic stop generation of a target session.
///
/// A new `StopId` is issued every time the target enters a stopped state (connect
/// halt, halt, step, reset, breakpoint, HardFault). Evidence captured under one
/// `stop_id` must never be mixed with evidence from another generation.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, Default,
)]
#[serde(transparent)]
pub struct StopId(pub u64);

impl StopId {
    /// The "no stop yet" generation.
    pub const ZERO: Self = Self(0);

    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    pub const fn get(self) -> u64 {
        self.0
    }

    pub const fn is_zero(self) -> bool {
        self.0 == 0
    }

    /// Return the next generation (saturating at `u64::MAX` is avoided in favour of
    /// wrapping, which in practice can never be reached).
    pub fn next(self) -> Self {
        Self(self.0.wrapping_add(1))
    }
}

impl fmt::Display for StopId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl From<u64> for StopId {
    fn from(value: u64) -> Self {
        Self(value)
    }
}

/// Explicit debug session identifier (`--session` / `EMBEDPILOT_SESSION`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SessionId(pub String);

impl SessionId {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Generate a fresh process-unique session identifier.
    pub fn generate() -> Self {
        Self(generate_id("sess"))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for SessionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<String> for SessionId {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for SessionId {
    fn from(value: &str) -> Self {
        Self(value.to_owned())
    }
}

/// Identifier carried by every [`crate::Evidence`] payload.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct EvidenceId(pub String);

impl EvidenceId {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn generate() -> Self {
        Self(generate_id("ev"))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for EvidenceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Identifier of a large artifact stored on disk outside the default JSON payload.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ArtifactId(pub String);

impl ArtifactId {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn generate() -> Self {
        Self(generate_id("art"))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ArtifactId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_ids_are_prefixed_and_unique() {
        let a = SessionId::generate();
        let b = SessionId::generate();
        assert!(a.as_str().starts_with("sess-"));
        assert_ne!(a, b);

        let e1 = EvidenceId::generate();
        let e2 = EvidenceId::generate();
        assert!(e1.as_str().starts_with("ev-"));
        assert_ne!(e1, e2);

        let art = ArtifactId::generate();
        assert!(art.as_str().starts_with("art-"));
    }

    #[test]
    fn identifiers_serialize_transparently() {
        let stop = serde_json::to_value(StopId::new(7)).unwrap();
        assert_eq!(stop, serde_json::json!(7));

        let session = serde_json::to_value(SessionId::new("sess-demo")).unwrap();
        assert_eq!(session, serde_json::json!("sess-demo"));

        let evidence = serde_json::to_value(EvidenceId::new("ev-demo")).unwrap();
        assert_eq!(evidence, serde_json::json!("ev-demo"));

        let decoded: StopId = serde_json::from_value(serde_json::json!(9)).unwrap();
        assert_eq!(decoded, StopId::new(9));
    }

    #[test]
    fn stop_id_is_monotonic() {
        let s = StopId::ZERO;
        assert!(s.is_zero());
        let s1 = s.next();
        let s2 = s1.next();
        assert_eq!(s1.get(), 1);
        assert_eq!(s2.get(), 2);
        assert!(s1 < s2);
    }
}
