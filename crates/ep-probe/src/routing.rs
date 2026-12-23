//! Probe enumeration model, selector parsing and capability/selector based
//! backend routing.
//!
//! ## M1 dual-backend routing policy (2026-12-23)
//! - CMSIS-DAP (v1 HID or v2 Bulk) -> `probe-rs` (same serial prefers v2 Bulk).
//! - J-Link -> `jlink-gdb-server` by default (official SEGGER driver, no WinUSB).
//! - ST-Link / generic fallback -> `openocd`.
//!
//! Routing never switches USB drivers. Passing a J-Link selector to
//! `probe-rs` yields a structured `DRIVER_MISMATCH` error that recommends
//! `jlink-gdb-server`.

use ep_core::{codes, BackendKind, ErrorCategory, ErrorInfo};
use serde::{Deserialize, Serialize};

use crate::fake::DEFAULT_FAKE_SERIAL;

/// USB transport type reported for an enumerated probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeTransport {
    /// CMSIS-DAP v1 (HID, works on Windows without WinUSB).
    Hid,
    /// CMSIS-DAP v2 (Bulk/WinUSB) or other bulk USB probe.
    Bulk,
    Usb,
    Serial,
    Virtual,
    Unknown,
}

impl ProbeTransport {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Hid => "hid",
            Self::Bulk => "bulk",
            Self::Usb => "usb",
            Self::Serial => "serial",
            Self::Virtual => "virtual",
            Self::Unknown => "unknown",
        }
    }
}

/// Logical probe family used for default backend routing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeFamily {
    CmsisDap,
    JLink,
    StLink,
    Unknown,
}

/// Metadata for one enumerated probe (serializable for doctor output).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnumeratedProbe {
    pub vendor_id: u16,
    pub product_id: u16,
    /// USB interface number when reported by the OS (used to select HID vs Bulk).
    pub interface: Option<u8>,
    pub serial: Option<String>,
    pub vendor: String,
    pub product: String,
    pub transport: ProbeTransport,
    pub probe_type: String,
    pub family: ProbeFamily,
    /// `Some(1)` for CMSIS-DAP v1 HID, `Some(2)` for CMSIS-DAP v2 Bulk.
    pub cmsis_dap_version: Option<u8>,
    /// True when the probe is a J-Link that would require WinUSB for probe-rs
    /// (under the official SEGGER driver it is not usable through probe-rs).
    pub jlink_requires_winusb_for_probers: bool,
}

impl EnumeratedProbe {
    /// The backend that should be used by default for this probe.
    pub fn recommended_backend(&self) -> BackendKind {
        match self.family {
            ProbeFamily::CmsisDap => BackendKind::ProbeRs,
            ProbeFamily::JLink => BackendKind::JLinkGdbServer,
            ProbeFamily::StLink => BackendKind::OpenOcd,
            ProbeFamily::Unknown => match self.transport {
                ProbeTransport::Hid | ProbeTransport::Bulk => BackendKind::ProbeRs,
                _ => BackendKind::OpenOcd,
            },
        }
    }

    pub fn is_cmsisdap_v2(&self) -> bool {
        self.family == ProbeFamily::CmsisDap && self.cmsis_dap_version == Some(2)
    }

    pub fn is_cmsisdap_v1(&self) -> bool {
        self.family == ProbeFamily::CmsisDap
            && (self.cmsis_dap_version == Some(1) || self.transport == ProbeTransport::Hid)
    }
}

/// Parsed probe selector (`<serial>`, `cmsisdap:<serial>`, `jlink:<serial>`, ...).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParsedProbeSelector {
    pub raw: String,
    pub prefix: Option<String>,
    pub serial: Option<String>,
}

impl ParsedProbeSelector {
    pub fn parse(raw: &str) -> Self {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Self {
                raw: String::new(),
                prefix: None,
                serial: None,
            };
        }
        if let Some((prefix, rest)) = trimmed.split_once(':') {
            let normalized = match prefix.to_ascii_lowercase().as_str() {
                "cmsisdap" | "cmsis-dap" | "cmsis_dap" | "daplink" => Some("cmsisdap"),
                "jlink" | "segger" | "j-link" => Some("jlink"),
                "stlink" | "st-link" => Some("stlink"),
                "openocd" => Some("openocd"),
                "probe-rs" | "probers" | "probe_rs" => Some("probe-rs"),
                _ => None,
            };
            if let Some(normalized) = normalized {
                let serial = rest.trim();
                return Self {
                    raw: trimmed.to_owned(),
                    prefix: Some(normalized.to_owned()),
                    serial: if serial.is_empty() {
                        None
                    } else {
                        Some(serial.to_owned())
                    },
                };
            }
        }
        Self {
            raw: trimmed.to_owned(),
            prefix: None,
            serial: Some(trimmed.to_owned()),
        }
    }

    /// Returns true when the selector explicitly targets a J-Link probe.
    pub fn targets_jlink(&self) -> bool {
        self.prefix.as_deref() == Some("jlink")
    }
}

/// Strip a known selector prefix and return `(prefix, serial)` for adapters.
pub fn split_selector(raw: &str) -> (Option<String>, Option<String>) {
    let parsed = ParsedProbeSelector::parse(raw);
    (parsed.prefix, parsed.serial)
}

/// Structured error returned when a J-Link probe under the official driver
/// (or a J-Link selector) is routed to `probe-rs`.
pub fn probers_jlink_driver_error(selector: &str, serial: Option<&str>) -> ErrorInfo {
    let detail = match serial {
        Some(sn) => format!("selector `{selector}`（序列号 `{sn}`）指向 J-Link 探针"),
        None => format!("selector `{selector}` 指向 J-Link 探针"),
    };
    ErrorInfo::driver_mismatch(
        format!(
            "{detail}：probe-rs 无法在 SEGGER 官方驱动下直接打开 J-Link（需要 WinUSB，且与官方 SEGGER 工具互斥）"
        ),
        "请改用 `--backend jlink-gdb-server --probe <serial>`（保留官方驱动、免 WinUSB）；或显式改用 `--backend openocd`。EmbedPilot 绝不自动切换 WinUSB 驱动",
    )
}

/// Pick the best CMSIS-DAP probe for `probe-rs`. When the same serial is
/// available through both v1 HID and v2 Bulk, v2 Bulk is preferred.
pub fn select_cmsisdap_probe(
    probes: &[EnumeratedProbe],
    selector: &str,
) -> Result<Option<EnumeratedProbe>, ErrorInfo> {
    let parsed = ParsedProbeSelector::parse(selector);
    if parsed.prefix.as_deref() == Some("jlink") || parsed.targets_jlink() {
        return Err(probers_jlink_driver_error(
            selector,
            parsed.serial.as_deref(),
        ));
    }
    if let Some(serial) = parsed.serial.as_deref() {
        let normalized = serial.to_ascii_lowercase();
        let mut matches: Vec<EnumeratedProbe> = probes
            .iter()
            .filter(|probe| match &probe.serial {
                Some(sn) => sn.to_ascii_lowercase() == normalized,
                None => false,
            })
            .cloned()
            .collect();
        if matches
            .iter()
            .any(|probe| probe.family == ProbeFamily::JLink)
        {
            return Err(probers_jlink_driver_error(selector, Some(serial)));
        }
        matches.retain(|probe| probe.family == ProbeFamily::CmsisDap);
        sort_prefer_v2(&mut matches);
        if let Some(best) = matches.into_iter().next() {
            return Ok(Some(best));
        }
        return Ok(None);
    }

    let mut matches: Vec<EnumeratedProbe> = probes
        .iter()
        .filter(|probe| probe.family == ProbeFamily::CmsisDap)
        .cloned()
        .collect();
    sort_prefer_v2(&mut matches);
    Ok(matches.into_iter().next())
}

fn sort_prefer_v2(probes: &mut [EnumeratedProbe]) {
    probes.sort_by(|a, b| {
        let a_v2 = a.is_cmsisdap_v2();
        let b_v2 = b.is_cmsisdap_v2();
        b_v2.cmp(&a_v2)
            .then_with(|| a.serial.cmp(&b.serial))
            .then_with(|| a.vendor_id.cmp(&b.vendor_id))
            .then_with(|| a.product_id.cmp(&b.product_id))
    });
}

/// Resolve the effective backend from the CLI `--backend` flag, the probe
/// selector and the currently enumerated probes.
pub fn resolve_effective_backend(
    requested: BackendKind,
    selector: &str,
    probes: &[EnumeratedProbe],
) -> Result<BackendKind, ErrorInfo> {
    if requested != BackendKind::Auto {
        if requested == BackendKind::ProbeRs {
            let parsed = ParsedProbeSelector::parse(selector);
            if parsed.targets_jlink() {
                return Err(probers_jlink_driver_error(
                    selector,
                    parsed.serial.as_deref(),
                ));
            }
            if let Some(serial) = parsed.serial.as_deref() {
                let normalized = serial.to_ascii_lowercase();
                if probes.iter().any(|probe| {
                    probe.family == ProbeFamily::JLink
                        && probe
                            .serial
                            .as_deref()
                            .is_some_and(|sn| sn.to_ascii_lowercase() == normalized)
                }) {
                    return Err(probers_jlink_driver_error(selector, Some(serial)));
                }
            }
        }
        return Ok(requested);
    }

    let parsed = ParsedProbeSelector::parse(selector);
    match parsed.prefix.as_deref() {
        Some("cmsisdap") | Some("probe-rs") => return Ok(BackendKind::ProbeRs),
        Some("jlink") => return Ok(BackendKind::JLinkGdbServer),
        Some("openocd") | Some("stlink") => return Ok(BackendKind::OpenOcd),
        Some(other) => {
            return Err(ErrorInfo::invalid_argument(format!(
                "未知的探针 selector 前缀 `{other}:`（支持 cmsisdap: / jlink: / stlink: / openocd:）"
            )));
        }
        None => {}
    }

    if let Some(serial) = parsed.serial.as_deref() {
        let normalized = serial.to_ascii_lowercase();
        let mut matched: Vec<&EnumeratedProbe> = probes
            .iter()
            .filter(|probe| {
                probe
                    .serial
                    .as_deref()
                    .is_some_and(|sn| sn.to_ascii_lowercase() == normalized)
            })
            .collect();
        if !matched.is_empty() {
            // Prefer CMSIS-DAP v2 over v1 when the same serial is exposed twice.
            matched.sort_by(|a, b| {
                b.is_cmsisdap_v2().cmp(&a.is_cmsisdap_v2()).then_with(|| {
                    a.recommended_backend()
                        .as_str()
                        .cmp(b.recommended_backend().as_str())
                })
            });
            return Ok(matched[0].recommended_backend());
        }
    }

    // No selector serial match: pick the best available probe by capability.
    if !probes.is_empty() {
        if let Some(cmsis) = select_cmsisdap_probe(probes, "")? {
            return Ok(cmsis.recommended_backend());
        }
        if let Some(jlink) = probes.iter().find(|p| p.family == ProbeFamily::JLink) {
            return Ok(jlink.recommended_backend());
        }
        if let Some(stlink) = probes.iter().find(|p| p.family == ProbeFamily::StLink) {
            return Ok(stlink.recommended_backend());
        }
        return Ok(probes[0].recommended_backend());
    }

    Err(ErrorInfo::probe_not_found(
        "未通过自动路由发现有可用探针（0 个探针）",
        "检查探针连接与驱动后运行 `embedpilot doctor --json`；也可显式指定 `--backend probe-rs`（CMSIS-DAP）、`--backend jlink-gdb-server`（J-Link 免 WinUSB）、`--backend openocd`（兜底）或 `--backend fake`（无硬件模拟）",
    ))
}

/// Map a fake probe selector to its canonical serial (used by tests / `--backend fake`).
pub fn fake_probe_serial(selector: &str) -> String {
    let parsed = ParsedProbeSelector::parse(selector);
    match parsed.serial {
        Some(serial) if !serial.is_empty() => serial,
        _ => DEFAULT_FAKE_SERIAL.to_owned(),
    }
}

/// Error helper used when an enumerated CMSIS-DAP probe cannot be found.
pub fn probers_probe_not_found(selector: &str) -> ErrorInfo {
    let msg = if selector.trim().is_empty() {
        "probe-rs 未枚举到 CMSIS-DAP 探针（0 个）".to_owned()
    } else {
        format!("probe-rs 未找到匹配 selector `{selector}` 的 CMSIS-DAP 探针")
    };
    ErrorInfo::new(codes::PROBE_NOT_FOUND, ErrorCategory::Probe, msg)
        .retryable(true)
        .next_action("确认 CMSIS-DAP 已连接且系统可访问（v1 HID 在 Windows 免 WinUSB；如为 J-Link 官方驱动请改用 `--backend jlink-gdb-server`）；运行 `embedpilot doctor --json` 查看枚举结果")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cmsis_probe(serial: &str, transport: ProbeTransport, version: u8) -> EnumeratedProbe {
        EnumeratedProbe {
            vendor_id: 0x0d28,
            product_id: 0x0204,
            interface: Some(if version == 1 { 0 } else { 1 }),
            serial: Some(serial.to_owned()),
            vendor: "ARM".to_owned(),
            product: "DAPLink CMSIS-DAP".to_owned(),
            transport,
            probe_type: "CmsisDap".to_owned(),
            family: ProbeFamily::CmsisDap,
            cmsis_dap_version: Some(version),
            jlink_requires_winusb_for_probers: false,
        }
    }

    fn jlink_probe(serial: &str) -> EnumeratedProbe {
        EnumeratedProbe {
            vendor_id: 0x1366,
            product_id: 0x0101,
            interface: None,
            serial: Some(serial.to_owned()),
            vendor: "SEGGER".to_owned(),
            product: "J-Link".to_owned(),
            transport: ProbeTransport::Bulk,
            probe_type: "JLink".to_owned(),
            family: ProbeFamily::JLink,
            cmsis_dap_version: None,
            jlink_requires_winusb_for_probers: true,
        }
    }

    #[test]
    fn cmsis_dap_selector_routes_to_probers_and_jlink_routes_to_jlink_gdb_server() {
        let probes = vec![cmsis_probe("DAP-001", ProbeTransport::Hid, 1)];
        assert_eq!(
            resolve_effective_backend(BackendKind::Auto, "cmsisdap:DAP-001", &probes).unwrap(),
            BackendKind::ProbeRs
        );
        assert_eq!(
            resolve_effective_backend(BackendKind::Auto, "DAP-001", &probes).unwrap(),
            BackendKind::ProbeRs
        );
        assert_eq!(
            resolve_effective_backend(BackendKind::Auto, "jlink:JP-001", &probes).unwrap(),
            BackendKind::JLinkGdbServer
        );
        let jlink_probes = vec![jlink_probe("JP-001")];
        assert_eq!(
            resolve_effective_backend(BackendKind::Auto, "JP-001", &jlink_probes).unwrap(),
            BackendKind::JLinkGdbServer
        );
        assert_eq!(
            resolve_effective_backend(BackendKind::Auto, "stlink:ST-001", &probes).unwrap(),
            BackendKind::OpenOcd
        );
    }

    #[test]
    fn same_serial_prefers_cmsis_dap_v2_bulk_over_v1_hid() {
        let probes = vec![
            cmsis_probe("DUP-SN", ProbeTransport::Hid, 1),
            cmsis_probe("DUP-SN", ProbeTransport::Bulk, 2),
        ];
        let selected = select_cmsisdap_probe(&probes, "cmsisdap:DUP-SN")
            .unwrap()
            .unwrap();
        assert_eq!(selected.transport, ProbeTransport::Bulk);
        assert_eq!(selected.cmsis_dap_version, Some(2));
        assert_eq!(selected.recommended_backend(), BackendKind::ProbeRs);
    }

    #[test]
    fn jlink_on_probers_returns_driver_mismatch_suggesting_jlink_gdb_server() {
        let err = resolve_effective_backend(BackendKind::ProbeRs, "jlink:JP-42", &[]).unwrap_err();
        assert_eq!(err.code, codes::DRIVER_MISMATCH);
        assert_eq!(err.category, ErrorCategory::Probe);
        assert_eq!(err.exit_code().as_i32(), 2);
        assert!(err.next_action.contains("jlink-gdb-server"));
        assert!(err.message.contains("WinUSB"));

        let probes = vec![jlink_probe("JP-42")];
        let err = select_cmsisdap_probe(&probes, "JP-42").unwrap_err();
        assert_eq!(err.code, codes::DRIVER_MISMATCH);
        assert_eq!(
            resolve_effective_backend(BackendKind::ProbeRs, "JP-42", &probes)
                .unwrap_err()
                .code,
            codes::DRIVER_MISMATCH
        );
    }
}
