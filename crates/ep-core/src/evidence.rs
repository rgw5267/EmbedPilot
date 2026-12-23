//! Evidence contract shared by CLI, daemon, Web GUI and (P1) MCP.
//!
//! Every piece of debugging evidence carries session/stop identity plus either
//! a small inline payload or an artifact reference `{ summary, file, artifact_id }`.
//! Large memory dumps, sample arrays and full traces must be written to disk and
//! referenced by [`ArtifactRef`]; the builder rejects oversized inline payloads.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::ids::{ArtifactId, EvidenceId, SessionId, StopId};
use crate::time::{now_rfc3339, now_unix_ms};

/// Maximum size in bytes of an inline `data` JSON value (8 KiB).
pub const MAX_INLINE_DATA_BYTES: usize = 8 * 1024;

/// Human/tool confidence attached to an evidence snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Confidence {
    /// Directly read from the backend with a consistent `stop_id`.
    #[default]
    High,
    /// Derived or simulated data (for example M0 FakeBackend snapshots).
    Medium,
    /// Inferred or partially missing data.
    Low,
}

/// Reference to a large result stored on disk outside the default JSON payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactRef {
    pub summary: String,
    pub file: String,
    pub artifact_id: ArtifactId,
}

/// Evidence payload: either a small inline JSON value or an artifact reference.
///
/// Serializes untagged so artifacts appear as `{ "summary", "file", "artifact_id" }`
/// and inline results appear directly as JSON.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum EvidenceData {
    Artifact(ArtifactRef),
    Inline(serde_json::Value),
}

/// Unified evidence package.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Evidence {
    pub evidence_id: EvidenceId,
    pub session_id: SessionId,
    pub probe_serial: Option<String>,
    pub target_part: Option<String>,
    pub stop_id: StopId,
    pub timestamp: String,
    pub source: String,
    pub confidence: Confidence,
    pub warnings: Vec<String>,
    pub data: EvidenceData,
}

/// Validation errors returned while building [`Evidence`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EvidenceError {
    MissingData,
    InlineDataTooLarge { size: usize, limit: usize },
    InvalidArtifactField(&'static str),
    Serialize(String),
}

impl fmt::Display for EvidenceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingData => f.write_str("evidence data is required"),
            Self::InlineDataTooLarge { size, limit } => write!(
                f,
                "inline evidence data is too large ({size} bytes > {limit} bytes); store it as an artifact and return a reference"
            ),
            Self::InvalidArtifactField(field) => {
                write!(f, "artifact reference field `{field}` must not be empty")
            }
            Self::Serialize(err) => write!(f, "failed to serialize evidence data: {err}"),
        }
    }
}

impl std::error::Error for EvidenceError {}

/// Builder for [`Evidence`] with inline-size and artifact validation.
#[derive(Debug, Clone)]
pub struct EvidenceBuilder {
    evidence_id: Option<EvidenceId>,
    session_id: SessionId,
    probe_serial: Option<String>,
    target_part: Option<String>,
    stop_id: StopId,
    timestamp: Option<String>,
    source: String,
    confidence: Confidence,
    warnings: Vec<String>,
    data: Option<EvidenceData>,
}

impl Evidence {
    /// Start building an evidence package for `(session_id, stop_id, source)`.
    pub fn builder(
        session_id: SessionId,
        stop_id: StopId,
        source: impl Into<String>,
    ) -> EvidenceBuilder {
        EvidenceBuilder::new(session_id, stop_id, source)
    }

    /// Validate the inline-data size limit of this evidence payload.
    pub fn validate(&self) -> Result<(), EvidenceError> {
        validate_data(&self.data)
    }
}

impl EvidenceBuilder {
    pub fn new(session_id: SessionId, stop_id: StopId, source: impl Into<String>) -> Self {
        Self {
            evidence_id: None,
            session_id,
            probe_serial: None,
            target_part: None,
            stop_id,
            timestamp: None,
            source: source.into(),
            confidence: Confidence::High,
            warnings: Vec::new(),
            data: None,
        }
    }

    #[must_use]
    pub fn evidence_id(mut self, id: EvidenceId) -> Self {
        self.evidence_id = Some(id);
        self
    }

    #[must_use]
    pub fn timestamp(mut self, timestamp: impl Into<String>) -> Self {
        self.timestamp = Some(timestamp.into());
        self
    }

    #[must_use]
    pub fn probe_serial(mut self, serial: impl Into<String>) -> Self {
        self.probe_serial = Some(serial.into());
        self
    }

    #[must_use]
    pub fn target_part(mut self, part: impl Into<String>) -> Self {
        self.target_part = Some(part.into());
        self
    }

    #[must_use]
    pub fn confidence(mut self, confidence: Confidence) -> Self {
        self.confidence = confidence;
        self
    }

    #[must_use]
    pub fn warning(mut self, warning: impl Into<String>) -> Self {
        self.warnings.push(warning.into());
        self
    }

    #[must_use]
    pub fn warnings<I, S>(mut self, warnings: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.warnings.extend(warnings.into_iter().map(Into::into));
        self
    }

    /// Attach a small inline JSON payload (validated against `MAX_INLINE_DATA_BYTES`).
    #[must_use]
    pub fn inline_data(mut self, value: serde_json::Value) -> Self {
        self.data = Some(EvidenceData::Inline(value));
        self
    }

    /// Attach a reference to a large artifact stored on disk.
    #[must_use]
    pub fn artifact_data(mut self, artifact: ArtifactRef) -> Self {
        self.data = Some(EvidenceData::Artifact(artifact));
        self
    }

    pub fn build(self) -> Result<Evidence, EvidenceError> {
        let data = self.data.ok_or(EvidenceError::MissingData)?;
        validate_data(&data)?;
        Ok(Evidence {
            evidence_id: self.evidence_id.unwrap_or_else(EvidenceId::generate),
            session_id: self.session_id,
            probe_serial: self.probe_serial,
            target_part: self.target_part,
            stop_id: self.stop_id,
            timestamp: self.timestamp.unwrap_or_else(now_rfc3339),
            source: self.source,
            confidence: self.confidence,
            warnings: self.warnings,
            data,
        })
    }
}

fn validate_data(data: &EvidenceData) -> Result<(), EvidenceError> {
    match data {
        EvidenceData::Inline(value) => {
            let size = serde_json::to_vec(value)
                .map_err(|err| EvidenceError::Serialize(err.to_string()))?
                .len();
            if size > MAX_INLINE_DATA_BYTES {
                return Err(EvidenceError::InlineDataTooLarge {
                    size,
                    limit: MAX_INLINE_DATA_BYTES,
                });
            }
            Ok(())
        }
        EvidenceData::Artifact(artifact) => {
            if artifact.summary.trim().is_empty() {
                return Err(EvidenceError::InvalidArtifactField("summary"));
            }
            if artifact.file.trim().is_empty() {
                return Err(EvidenceError::InvalidArtifactField("file"));
            }
            if artifact.artifact_id.as_str().trim().is_empty() {
                return Err(EvidenceError::InvalidArtifactField("artifact_id"));
            }
            Ok(())
        }
    }
}

/// Convenience helper for tests and daemons: current Unix time in milliseconds.
pub fn timestamp_ms() -> u64 {
    now_unix_ms()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_inline() -> serde_json::Value {
        serde_json::json!({ "pc": 0x0800_0400_u32, "state": "halted" })
    }

    #[test]
    fn inline_evidence_has_all_required_fields() {
        let evidence = Evidence::builder(
            SessionId::new("sess-test"),
            StopId::new(4),
            "fake (FakeBackend)",
        )
        .evidence_id(EvidenceId::new("ev-test"))
        .timestamp("2026-12-23T00:00:00.000Z")
        .probe_serial("FAKE-0001")
        .target_part("GD32F303VE")
        .confidence(Confidence::Medium)
        .warning("simulated target")
        .inline_data(sample_inline())
        .build()
        .unwrap();

        let value = serde_json::to_value(&evidence).unwrap();
        let object = value.as_object().unwrap();
        let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec![
                "confidence",
                "data",
                "evidence_id",
                "probe_serial",
                "session_id",
                "source",
                "stop_id",
                "target_part",
                "timestamp",
                "warnings"
            ]
        );
        assert_eq!(value["evidence_id"], "ev-test");
        assert_eq!(value["session_id"], "sess-test");
        assert_eq!(value["stop_id"], 4);
        assert_eq!(value["timestamp"], "2026-12-23T00:00:00.000Z");
        assert_eq!(value["confidence"], "medium");
        assert_eq!(value["data"]["pc"], 0x0800_0400);
        assert_eq!(value["warnings"][0], "simulated target");
    }

    #[test]
    fn artifact_evidence_serializes_as_reference_triplet() {
        let artifact = ArtifactRef {
            summary: "1024 bytes read from 0x20000000".to_owned(),
            file: "/tmp/artifacts/art-1.bin".to_owned(),
            artifact_id: ArtifactId::new("art-1"),
        };
        let evidence = Evidence::builder(
            SessionId::new("sess-test"),
            StopId::new(5),
            "fake (FakeBackend)",
        )
        .evidence_id(EvidenceId::new("ev-art"))
        .timestamp("2026-12-23T00:00:00.000Z")
        .artifact_data(artifact.clone())
        .build()
        .unwrap();

        let value = serde_json::to_value(&evidence).unwrap();
        assert_eq!(value["data"]["summary"], artifact.summary);
        assert_eq!(value["data"]["file"], artifact.file);
        assert_eq!(value["data"]["artifact_id"], "art-1");
        assert_eq!(value["data"].as_object().unwrap().len(), 3);

        let decoded: Evidence = serde_json::from_value(value).unwrap();
        assert_eq!(decoded, evidence);
    }

    #[test]
    fn inline_data_larger_than_limit_is_rejected() {
        let big = "x".repeat(MAX_INLINE_DATA_BYTES + 10);
        let err = Evidence::builder(SessionId::new("s"), StopId::new(1), "fake")
            .inline_data(serde_json::json!({ "dump": big }))
            .build()
            .unwrap_err();
        assert!(matches!(err, EvidenceError::InlineDataTooLarge { .. }));
    }

    #[test]
    fn empty_artifact_fields_are_rejected() {
        let artifact = ArtifactRef {
            summary: " ".to_owned(),
            file: "/tmp/x".to_owned(),
            artifact_id: ArtifactId::new("art-1"),
        };
        let err = Evidence::builder(SessionId::new("s"), StopId::new(1), "fake")
            .artifact_data(artifact)
            .build()
            .unwrap_err();
        assert_eq!(err, EvidenceError::InvalidArtifactField("summary"));
    }

    #[test]
    fn missing_data_is_rejected() {
        let err = Evidence::builder(SessionId::new("s"), StopId::new(1), "fake")
            .build()
            .unwrap_err();
        assert_eq!(err, EvidenceError::MissingData);
    }

    #[test]
    fn evidence_json_snapshot_shape() {
        // Field-level snapshot: guards against accidental renames/removals in the
        // JSON contract that Agents and the Web GUI depend on.
        let evidence = Evidence::builder(
            SessionId::new("sess-snap"),
            StopId::new(2),
            "fake (FakeBackend)",
        )
        .evidence_id(EvidenceId::new("ev-snap"))
        .timestamp("2026-12-23T12:00:00.000Z")
        .probe_serial("FAKE-GD32F303VE-0001")
        .target_part("GD32F303VE")
        .inline_data(serde_json::json!({ "ok": true }))
        .build()
        .unwrap();
        let actual = serde_json::to_string(&evidence).unwrap();
        let expected = concat!(
            r#"{"evidence_id":"ev-snap","session_id":"sess-snap","probe_serial":"FAKE-GD32F303VE-0001","#,
            r#""target_part":"GD32F303VE","stop_id":2,"timestamp":"2026-12-23T12:00:00.000Z","#,
            r#""source":"fake (FakeBackend)","confidence":"high","warnings":[],"data":{"ok":true}}"#
        );
        assert_eq!(actual, expected);
    }
}
