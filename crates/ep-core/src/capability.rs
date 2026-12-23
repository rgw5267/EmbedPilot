//! Capability and backend/target descriptors.
//!
//! Capabilities are discovered at runtime from the backend; business logic must
//! branch on these values (and structured degradation reasons), never on probe
//! brand or model names.

use std::fmt;

use serde::{Deserialize, Serialize};

/// Trace-related capability declaration. SWO requires both probe and target
/// support; RTT defaults to the host-side implementation; ETM must be reported
/// as unsupported instead of being faked with SWO.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct TraceCapability {
    pub swo_itm: bool,
    pub rtt_hostside: bool,
    pub etm_stream: bool,
    pub etb_mtb: bool,
    pub max_swo_hz: u32,
}

/// USB link speed, used to estimate flash throughput.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsbSpeed {
    Low,
    Full,
    High,
    Super,
}

impl UsbSpeed {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Full => "full",
            Self::High => "high",
            Self::Super => "super",
        }
    }
}

/// General probe capability bitmap plus optional measured link properties.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ProbeCapabilities {
    pub trace: TraceCapability,
    pub swd: bool,
    pub jtag: bool,
    pub halt_resume: bool,
    pub memory_access: bool,
    pub core_registers: bool,
    pub hardware_breakpoints: u32,
    pub flash_program: bool,
    /// Effective SWD frequency read back after negotiation (not just requested).
    pub swd_frequency_hz: Option<u32>,
    /// Measured target reference voltage in millivolts (VTref).
    pub vtref_mv: Option<u32>,
    pub usb_speed: Option<UsbSpeed>,
}

/// Backend identifiers used by the CLI, registry and error model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum BackendKind {
    #[serde(rename = "auto")]
    Auto,
    #[serde(rename = "fake")]
    Fake,
    #[serde(rename = "probe-rs")]
    ProbeRs,
    #[serde(rename = "jlink-gdb-server")]
    JLinkGdbServer,
    #[serde(rename = "openocd")]
    OpenOcd,
}

impl BackendKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Fake => "fake",
            Self::ProbeRs => "probe-rs",
            Self::JLinkGdbServer => "jlink-gdb-server",
            Self::OpenOcd => "openocd",
        }
    }

    pub const fn is_fake(self) -> bool {
        matches!(self, Self::Fake)
    }
}

impl fmt::Display for BackendKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Identity of a backend implementation reported by doctor/connect.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackendInfo {
    pub kind: BackendKind,
    pub name: String,
    pub implementation: String,
    pub version: String,
    pub serial: Option<String>,
    pub transport: String,
    pub description: String,
}

/// Memory map and identity of the target MCU.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetInfo {
    pub part: String,
    pub cpu: String,
    pub architecture: String,
    pub flash_base: u32,
    pub flash_size: u32,
    pub ram_base: u32,
    pub ram_size: u32,
}

impl TargetInfo {
    /// First P0 target: GD32F303VE (Cortex-M4 @120MHz, 512KB Flash / 64KB SRAM).
    pub fn gd32f303ve() -> Self {
        Self {
            part: "GD32F303VE".to_owned(),
            cpu: "Cortex-M4".to_owned(),
            architecture: "armv7e-m".to_owned(),
            flash_base: 0x0800_0000,
            flash_size: 512 * 1024,
            ram_base: 0x2000_0000,
            ram_size: 64 * 1024,
        }
    }

    pub fn flash_end(&self) -> u64 {
        u64::from(self.flash_base) + u64::from(self.flash_size)
    }

    pub fn ram_end(&self) -> u64 {
        u64::from(self.ram_base) + u64::from(self.ram_size)
    }

    /// True when `[address, address + length)` lies entirely inside Flash.
    pub fn contains_flash(&self, address: u32, length: usize) -> bool {
        let start = u64::from(address);
        let end = start.saturating_add(length as u64);
        start >= u64::from(self.flash_base) && end <= self.flash_end()
    }

    /// True when `[address, address + length)` lies entirely inside SRAM.
    pub fn contains_ram(&self, address: u32, length: usize) -> bool {
        let start = u64::from(address);
        let end = start.saturating_add(length as u64);
        start >= u64::from(self.ram_base) && end <= self.ram_end()
    }

    /// True when `[address, address + max(length, 1))` intersects the Flash region.
    pub fn overlaps_flash(&self, address: u32, length: usize) -> bool {
        let start = u64::from(address);
        let end = start.saturating_add(length.max(1) as u64);
        start < self.flash_end() && end > u64::from(self.flash_base)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gd32f303ve_target_map_matches_spec() {
        let target = TargetInfo::gd32f303ve();
        assert_eq!(target.part, "GD32F303VE");
        assert_eq!(target.flash_base, 0x0800_0000);
        assert_eq!(target.flash_size, 512 * 1024);
        assert_eq!(target.ram_base, 0x2000_0000);
        assert_eq!(target.ram_size, 64 * 1024);
        assert!(target.contains_flash(0x0800_0000, 512 * 1024));
        assert!(!target.contains_flash(0x0800_0000, 512 * 1024 + 1));
        assert!(target.contains_ram(0x2000_0000, 64 * 1024));
        assert!(!target.contains_ram(0x2001_0000, 4));
        assert!(target.overlaps_flash(0x07FF_FFFC, 8));
        assert!(!target.overlaps_flash(0x2000_0000, 4));
    }

    #[test]
    fn capabilities_serialize_with_expected_fields() {
        let caps = ProbeCapabilities {
            trace: TraceCapability {
                swo_itm: false,
                rtt_hostside: true,
                etm_stream: false,
                etb_mtb: false,
                max_swo_hz: 0,
            },
            swd: true,
            jtag: false,
            halt_resume: true,
            memory_access: true,
            core_registers: true,
            hardware_breakpoints: 6,
            flash_program: false,
            swd_frequency_hz: Some(4_000_000),
            vtref_mv: Some(3300),
            usb_speed: Some(UsbSpeed::High),
        };
        let value = serde_json::to_value(&caps).unwrap();
        for key in [
            "trace",
            "swd",
            "jtag",
            "halt_resume",
            "memory_access",
            "core_registers",
            "hardware_breakpoints",
            "flash_program",
            "swd_frequency_hz",
            "vtref_mv",
            "usb_speed",
        ] {
            assert!(value.get(key).is_some(), "missing capability field {key}");
        }
        for key in [
            "swo_itm",
            "rtt_hostside",
            "etm_stream",
            "etb_mtb",
            "max_swo_hz",
        ] {
            assert!(
                value["trace"].get(key).is_some(),
                "missing trace capability field {key}"
            );
        }
    }

    #[test]
    fn backend_kind_uses_stable_kebab_names() {
        assert_eq!(
            serde_json::to_value(BackendKind::ProbeRs).unwrap(),
            "probe-rs"
        );
        assert_eq!(
            serde_json::to_value(BackendKind::OpenOcd).unwrap(),
            "openocd"
        );
        assert_eq!(
            serde_json::to_value(BackendKind::JLinkGdbServer).unwrap(),
            "jlink-gdb-server"
        );
        assert_eq!(serde_json::to_value(BackendKind::Fake).unwrap(), "fake");
        assert_eq!(BackendKind::Auto.as_str(), "auto");
        assert_eq!(BackendKind::JLinkGdbServer.as_str(), "jlink-gdb-server");
    }
}
