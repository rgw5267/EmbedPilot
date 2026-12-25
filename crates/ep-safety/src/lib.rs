//! EmbedPilot safety layer (M0 scope).
//!
//! M0 provides the five-level classification type (re-exported from `ep-core`),
//! an action model and a basic action-to-level classifier with a default policy:
//!
//! | Level | Meaning | Default policy |
//! |---|---|---|
//! | L0 | Read-only | allow |
//! | L1 | Execution state change | allow (daemon checks probe lease) |
//! | L2 | Runtime state write | requires confirmation |
//! | L3 | Persistent destructive | deny |
//! | L4 | Host escape | deny |
//!
//! The P0 (M4 simplified) safety model is anti-mistake protection (range checks,
//! explicit `--confirm` / `--confirm-flash` / `--confirm-chip-erase` switches,
//! bounded recovery and JSONL audit), not token-based authorization against a
//! local shell-capable agent.

use std::fmt;

pub use ep_core::SafetyLevel;

use ep_core::TargetInfo;
use serde::{Deserialize, Serialize};

/// Operation requested by a client, used as input to the safety classifier.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Action {
    // L0 - read-only
    Doctor,
    ReadState,
    ReadMemory {
        address: u32,
        length: u32,
    },
    ReadRegisters,
    ReadSvd,
    Diagnose,
    // L1 - execution state change / session lifecycle
    Connect,
    Disconnect,
    Halt,
    Resume,
    Step,
    Reset,
    SetBreakpoint {
        address: u32,
    },
    ClearBreakpoint {
        address: u32,
    },
    // L2 / L3 - writes (classified by target memory map when available)
    WriteMemory {
        address: u32,
        length: u32,
    },
    /// Inject stimulus bytes into an external target UART (L2).
    SerialWrite {
        port: String,
        length: u32,
    },
    /// Write stimulus bytes into target SEGGER RTT Down ring buffer (L2).
    RttWrite {
        channel: u16,
        length: u32,
    },
    // L3 - persistent destructive
    FlashProgram {
        file: String,
        address: u32,
        length: u32,
    },
    FlashErase {
        address: u32,
        length: u32,
    },
    ChipErase,
    WriteOptionBytes,
    // L4 - host escape hatch
    RawProbePassthrough,
    RawGdbCommand,
    HostShell,
}

impl Action {
    /// Short human-readable name used in reports and error messages.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Doctor => "doctor",
            Self::ReadState => "read-state",
            Self::ReadMemory { .. } => "read-memory",
            Self::ReadRegisters => "read-registers",
            Self::ReadSvd => "read-svd",
            Self::Diagnose => "diagnose",
            Self::Connect => "connect",
            Self::Disconnect => "disconnect",
            Self::Halt => "halt",
            Self::Resume => "resume",
            Self::Step => "step",
            Self::Reset => "reset",
            Self::SetBreakpoint { .. } => "set-breakpoint",
            Self::ClearBreakpoint { .. } => "clear-breakpoint",
            Self::WriteMemory { .. } => "write-memory",
            Self::SerialWrite { .. } => "serial-write",
            Self::RttWrite { .. } => "rtt-write",

            Self::FlashProgram { .. } => "flash-program",
            Self::FlashErase { .. } => "flash-erase",
            Self::ChipErase => "chip-erase",
            Self::WriteOptionBytes => "write-option-bytes",
            Self::RawProbePassthrough => "raw-probe-passthrough",
            Self::RawGdbCommand => "raw-gdb-command",
            Self::HostShell => "host-shell",
        }
    }

    /// Base action-to-level mapping. `target` lets the classifier distinguish a
    /// RAM write (L2) from a write that touches Flash (L3).
    pub fn base_level(&self, target: Option<&TargetInfo>) -> SafetyLevel {
        match self {
            Self::Doctor
            | Self::ReadState
            | Self::ReadMemory { .. }
            | Self::ReadRegisters
            | Self::ReadSvd
            | Self::Diagnose => SafetyLevel::L0,

            Self::Connect
            | Self::Disconnect
            | Self::Halt
            | Self::Resume
            | Self::Step
            | Self::Reset
            | Self::SetBreakpoint { .. }
            | Self::ClearBreakpoint { .. } => SafetyLevel::L1,

            Self::WriteMemory { address, length } => match target {
                Some(info) if info.overlaps_flash(*address, *length as usize) => SafetyLevel::L3,
                _ => SafetyLevel::L2,
            },
            Self::SerialWrite { .. } => SafetyLevel::L2,
            Self::RttWrite { .. } => SafetyLevel::L2,

            Self::FlashProgram { .. }
            | Self::FlashErase { .. }
            | Self::ChipErase
            | Self::WriteOptionBytes => SafetyLevel::L3,

            Self::RawProbePassthrough | Self::RawGdbCommand | Self::HostShell => SafetyLevel::L4,
        }
    }
}

/// Policy outcome for a safety level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SafetyDecision {
    /// Allowed to proceed immediately.
    Allow,
    /// Must carry explicit confirmation (`--confirm` for L2).
    #[serde(rename = "requires_confirmation")]
    RequireConfirmation,
    /// Rejected by policy.
    Deny,
}

impl SafetyDecision {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::RequireConfirmation => "requires_confirmation",
            Self::Deny => "deny",
        }
    }
}

impl fmt::Display for SafetyDecision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Basic M0 policy table: how each safety level is treated.
///
/// M4 policy: L2 uses explicit `--confirm` anti-mistake confirmation, L3 uses
/// `--confirm-flash` (chip erase also requires `--confirm-chip-erase`), L4 is denied.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SafetyPolicy {
    /// Whether L1 (halt/resume/step/reset/breakpoints/connect/disconnect) is allowed.
    pub allow_l1: bool,
    /// Policy for L2 runtime writes.
    pub l2: SafetyDecision,
    /// Policy for L3 persistent destructive operations.
    pub l3: SafetyDecision,
    /// Policy for L4 host escape operations.
    pub l4: SafetyDecision,
}

impl Default for SafetyPolicy {
    fn default() -> Self {
        Self {
            allow_l1: true,
            l2: SafetyDecision::RequireConfirmation,
            l3: SafetyDecision::Deny,
            l4: SafetyDecision::Deny,
        }
    }
}

impl SafetyPolicy {
    /// Construct a policy that allows L0-L2 (useful for daemon unit tests).
    pub fn allow_runtime_writes() -> Self {
        Self {
            allow_l1: true,
            l2: SafetyDecision::Allow,
            l3: SafetyDecision::Deny,
            l4: SafetyDecision::Deny,
        }
    }

    pub fn decision_for(&self, level: SafetyLevel) -> SafetyDecision {
        match level {
            SafetyLevel::L0 => SafetyDecision::Allow,
            SafetyLevel::L1 => {
                if self.allow_l1 {
                    SafetyDecision::Allow
                } else {
                    SafetyDecision::Deny
                }
            }
            SafetyLevel::L2 => self.l2,
            SafetyLevel::L3 => self.l3,
            SafetyLevel::L4 => self.l4,
        }
    }
}

/// Result of classifying an action against the current policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SafetyAssessment {
    pub level: SafetyLevel,
    pub decision: SafetyDecision,
    pub requires_confirmation: bool,
    pub reason: String,
}

impl SafetyAssessment {
    pub fn is_allowed(&self) -> bool {
        self.decision == SafetyDecision::Allow
    }
}

/// Basic action-to-classification mapper (M0).
#[derive(Debug, Clone, Default)]
pub struct SafetyClassifier {
    policy: SafetyPolicy,
}

impl SafetyClassifier {
    pub fn new(policy: SafetyPolicy) -> Self {
        Self { policy }
    }

    pub fn policy(&self) -> &SafetyPolicy {
        &self.policy
    }

    pub fn classify(&self, action: &Action, target: Option<&TargetInfo>) -> SafetyAssessment {
        let level = action.base_level(target);
        let decision = self.policy.decision_for(level);
        let requires_confirmation = decision == SafetyDecision::RequireConfirmation;
        let reason = match decision {
            SafetyDecision::Allow => {
                format!("{level}（{}）在默认策略下放行", level.label())
            }
            SafetyDecision::RequireConfirmation => {
                format!(
                    "{level}（{}）需要显式防呆确认标志（--confirm）",
                    level.label()
                )
            }
            SafetyDecision::Deny => {
                format!("{level}（{}）被安全策略拒绝", level.label())
            }
        };
        SafetyAssessment {
            level,
            decision,
            requires_confirmation,
            reason,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target() -> TargetInfo {
        TargetInfo::gd32f303ve()
    }

    #[test]
    fn base_action_mapping_covers_all_five_levels() {
        let t = target();
        assert_eq!(Action::Doctor.base_level(Some(&t)), SafetyLevel::L0);
        assert_eq!(
            Action::ReadMemory {
                address: 0,
                length: 4
            }
            .base_level(Some(&t)),
            SafetyLevel::L0
        );
        assert_eq!(Action::Halt.base_level(Some(&t)), SafetyLevel::L1);
        assert_eq!(
            Action::SetBreakpoint {
                address: 0x0800_0400
            }
            .base_level(Some(&t)),
            SafetyLevel::L1
        );
        assert_eq!(
            Action::WriteMemory {
                address: 0x2000_0000,
                length: 4
            }
            .base_level(Some(&t)),
            SafetyLevel::L2
        );
        assert_eq!(
            Action::WriteMemory {
                address: 0x2000_FFFE,
                length: 4
            }
            .base_level(Some(&t)),
            SafetyLevel::L2,
            "a range that stays inside SRAM is L2"
        );
        assert_eq!(
            Action::WriteMemory {
                address: 0x0800_0000,
                length: 4
            }
            .base_level(Some(&t)),
            SafetyLevel::L3,
            "a write touching Flash is persistent/destructive"
        );
        assert_eq!(
            Action::FlashErase {
                address: 0x0800_0000,
                length: 0x1000
            }
            .base_level(Some(&t)),
            SafetyLevel::L3
        );
        assert_eq!(Action::ChipErase.base_level(Some(&t)), SafetyLevel::L3);
        assert_eq!(Action::RawGdbCommand.base_level(Some(&t)), SafetyLevel::L4);
        assert_eq!(Action::HostShell.base_level(Some(&t)), SafetyLevel::L4);
    }

    #[test]
    fn default_policy_matches_p0_table() {
        let classifier = SafetyClassifier::default();
        let t = target();

        let l0 = classifier.classify(&Action::ReadState, Some(&t));
        assert_eq!(l0.level, SafetyLevel::L0);
        assert_eq!(l0.decision, SafetyDecision::Allow);
        assert!(l0.is_allowed());
        assert!(!l0.requires_confirmation);

        let l1 = classifier.classify(&Action::Halt, Some(&t));
        assert_eq!(l1.level, SafetyLevel::L1);
        assert!(l1.is_allowed());

        let l2 = classifier.classify(
            &Action::WriteMemory {
                address: 0x2000_0000,
                length: 4,
            },
            Some(&t),
        );
        assert_eq!(l2.level, SafetyLevel::L2);
        assert_eq!(l2.decision, SafetyDecision::RequireConfirmation);
        assert!(l2.requires_confirmation);
        assert!(!l2.is_allowed());

        let l3 = classifier.classify(&Action::ChipErase, Some(&t));
        assert_eq!(l3.level, SafetyLevel::L3);
        assert_eq!(l3.decision, SafetyDecision::Deny);
        assert!(!l3.is_allowed());

        let l4 = classifier.classify(&Action::RawProbePassthrough, Some(&t));
        assert_eq!(l4.level, SafetyLevel::L4);
        assert_eq!(l4.decision, SafetyDecision::Deny);
    }

    #[test]
    fn write_memory_without_target_info_defaults_to_l2() {
        let classifier = SafetyClassifier::default();
        let assessment = classifier.classify(
            &Action::WriteMemory {
                address: 0x0800_0000,
                length: 4,
            },
            None,
        );
        assert_eq!(assessment.level, SafetyLevel::L2);
        assert_eq!(assessment.decision, SafetyDecision::RequireConfirmation);
    }

    #[test]
    fn policy_can_allow_runtime_writes_for_tests() {
        let classifier = SafetyClassifier::new(SafetyPolicy::allow_runtime_writes());
        let t = target();
        let ram = classifier.classify(
            &Action::WriteMemory {
                address: 0x2000_0000,
                length: 4,
            },
            Some(&t),
        );
        assert!(ram.is_allowed());
        let flash = classifier.classify(
            &Action::WriteMemory {
                address: 0x0800_0000,
                length: 4,
            },
            Some(&t),
        );
        assert_eq!(flash.decision, SafetyDecision::Deny);
    }

    #[test]
    fn action_and_assessment_json_shape() {
        let action = Action::WriteMemory {
            address: 0x2000_0000,
            length: 8,
        };
        let value = serde_json::to_value(&action).unwrap();
        assert_eq!(value["kind"], "write_memory");
        assert_eq!(value["address"], 0x2000_0000_u64);
        assert_eq!(value["length"], 8);

        let assessment = SafetyClassifier::default().classify(&action, Some(&target()));
        let value = serde_json::to_value(&assessment).unwrap();
        assert_eq!(value["level"], "L2");
        assert_eq!(value["decision"], "requires_confirmation");
        assert_eq!(value["requires_confirmation"], true);
        assert!(value["reason"].as_str().is_some_and(|s| !s.is_empty()));
    }
}
