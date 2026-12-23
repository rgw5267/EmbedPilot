//! Five-level safety classification shared by core, safety engine, daemon and CLI.
//!
//! The full limit-file / confirmation-token / audit engine lands in M4. M0 only
//! defines the stable level type and the basic action-to-level contract.

use std::fmt;

use serde::{Deserialize, Serialize};

/// Safety rating of an operation against the target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum SafetyLevel {
    /// Read-only (memory/register/SVD/state/log/symbol queries).
    #[serde(rename = "L0")]
    L0,
    /// Changes execution state (halt/resume/step/reset/breakpoints).
    #[serde(rename = "L1")]
    L1,
    /// Writes runtime state (RAM/peripheral registers, variables).
    #[serde(rename = "L2")]
    L2,
    /// Persistent destructive operations (flash program/erase, option bytes).
    #[serde(rename = "L3")]
    L3,
    /// Host escape hatch (raw GDB/probe passthrough, shell).
    #[serde(rename = "L4")]
    L4,
}

impl SafetyLevel {
    pub const ALL: [Self; 5] = [Self::L0, Self::L1, Self::L2, Self::L3, Self::L4];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::L0 => "L0",
            Self::L1 => "L1",
            Self::L2 => "L2",
            Self::L3 => "L3",
            Self::L4 => "L4",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::L0 => "只读",
            Self::L1 => "执行状态改变",
            Self::L2 => "运行时状态写入",
            Self::L3 => "持久破坏性",
            Self::L4 => "宿主逃逸",
        }
    }

    pub const fn code(self) -> u8 {
        match self {
            Self::L0 => 0,
            Self::L1 => 1,
            Self::L2 => 2,
            Self::L3 => 3,
            Self::L4 => 4,
        }
    }
}

impl fmt::Display for SafetyLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safety_level_serializes_as_l_codes() {
        assert_eq!(serde_json::to_value(SafetyLevel::L0).unwrap(), "L0");
        assert_eq!(serde_json::to_value(SafetyLevel::L2).unwrap(), "L2");
        assert_eq!(serde_json::to_value(SafetyLevel::L4).unwrap(), "L4");
        assert_eq!(SafetyLevel::L0.code(), 0);
        assert_eq!(SafetyLevel::L4.code(), 4);
        assert!(SafetyLevel::L0 < SafetyLevel::L4);
        assert_eq!(SafetyLevel::L3.to_string(), "L3");
        assert_eq!(SafetyLevel::L3.label(), "持久破坏性");
    }
}
