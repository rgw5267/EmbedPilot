//! Host environment inspection used by `doctor` and daemon status.

use std::sync::Arc;

use ep_core::BackendKind;
use ep_probe::{
    find_jlink_exe, find_jlink_gdb_server, find_openocd, ProbeEnumerator, ProbeFamily, ToolLookup,
    PROBE_RS_VERSION,
};
use ep_safety::{SafetyDecision, SafetyPolicy};

use crate::reports::{
    DriverGuidance, EnvironmentReport, ProbeEnumerationSummary, ProbeInfo, SafetyPolicySummary,
    ToolInfo,
};

/// Human/machine summary of the current safety policy defaults.
pub fn safety_policy_summary(policy: &SafetyPolicy) -> SafetyPolicySummary {
    let l0 = "allow（L0 只读直接放行）".to_owned();
    let l1 = if policy.allow_l1 {
        "allow（L1 执行状态改变需会话持有探针租约）".to_owned()
    } else {
        "deny（当前策略禁用 L1）".to_owned()
    };
    let l2 = match policy.l2 {
        SafetyDecision::Allow => "allow（当前策略直接放行 L2 运行时写入）".to_owned(),
        SafetyDecision::RequireConfirmation => {
            "requires_confirmation（防呆确认：显式 --confirm 放行 L2 运行时写入）".to_owned()
        }
        SafetyDecision::Deny => "deny（当前策略拒绝 L2 运行时写入）".to_owned(),
    };
    let l3 = match policy.l3 {
        SafetyDecision::Allow => "allow（当前策略放行 L3）".to_owned(),
        SafetyDecision::RequireConfirmation => {
            "requires_confirmation（防呆确认：显式 --confirm-flash 放行 L3，全片擦除另需 --confirm-chip-erase）"
                .to_owned()
        }
        SafetyDecision::Deny => {
            "deny（默认拒绝；显式 --confirm-flash 防呆放行 L3 烧录/范围擦除，全片擦除另需 --confirm-chip-erase）"
                .to_owned()
        }
    };
    let l4 = match policy.l4 {
        SafetyDecision::Allow => "allow（当前策略放行 L4）".to_owned(),
        _ => "deny（L4 宿主逃逸默认禁用，无 CLI 放行开关）".to_owned(),
    };
    SafetyPolicySummary {
        l0,
        l1,
        l2,
        l3,
        l4,
        m1_flags: "防呆显式确认（非授权令牌）：--confirm 用于 L2（写 RAM/外设窗口、串口注入）；--confirm-flash 用于 L3（Flash 烧录/范围擦除）；--confirm-chip-erase 为全片擦除额外独立确认；L4 逃逸无放行开关".to_owned(),
        confirm_flags: "--confirm (L2), --confirm-flash (L3), --confirm-chip-erase (chip erase extra), L4 disabled".to_owned(),
    }
}

pub fn tool_lookup_to_info(lookup: ToolLookup) -> ToolInfo {
    ToolInfo {
        name: lookup.name,
        found: lookup.found,
        path: lookup.path,
        source: lookup.source,
        install_hint: lookup.install_hint,
        candidates_checked: lookup.candidates_checked,
    }
}

fn family_str(family: ProbeFamily) -> &'static str {
    match family {
        ProbeFamily::CmsisDap => "cmsis_dap",
        ProbeFamily::JLink => "jlink",
        ProbeFamily::StLink => "stlink",
        ProbeFamily::Unknown => "unknown",
    }
}

/// Collect the complete read-only host environment report.
pub fn collect_environment(
    fake_available: bool,
    enumerator: &Arc<dyn ProbeEnumerator>,
    policy: &SafetyPolicy,
) -> EnvironmentReport {
    let jlink_gdb_lookup = find_jlink_gdb_server();
    let jlink_exe_lookup = find_jlink_exe();
    let openocd_lookup = find_openocd();

    let (probes, warning, error) = match enumerator.enumerate() {
        Ok(result) => (result.probes, result.warning, None),
        Err(err) => (Vec::new(), None, Some(err)),
    };
    let probe_infos: Vec<ProbeInfo> = probes
        .iter()
        .map(|probe| ProbeInfo {
            vendor_id: probe.vendor_id,
            product_id: probe.product_id,
            interface: probe.interface,
            serial: probe.serial.clone(),
            vendor: probe.vendor.clone(),
            product: probe.product.clone(),
            transport: probe.transport.as_str().to_owned(),
            probe_type: probe.probe_type.clone(),
            family: family_str(probe.family).to_owned(),
            cmsis_dap_version: probe.cmsis_dap_version,
            recommended_backend: probe.recommended_backend().as_str().to_owned(),
            jlink_requires_winusb_for_probers: probe.jlink_requires_winusb_for_probers,
        })
        .collect();

    let detected_jlink_probes = probes
        .iter()
        .filter(|probe| probe.family == ProbeFamily::JLink)
        .count();
    let detected_cmsisdap_probes = probes
        .iter()
        .filter(|probe| probe.family == ProbeFamily::CmsisDap)
        .count();
    let detected_jlink_tool = jlink_gdb_lookup.found || jlink_exe_lookup.found;

    let driver_guidance = DriverGuidance {
        jlink_official_driver_policy: "J-Link 默认走 jlink-gdb-server 后端（SEGGER 官方 JLinkGDBServerCL.exe，保留官方驱动、免 WinUSB）；CMSIS-DAP 走 probe-rs".to_owned(),
        winusb_auto_switch: false,
        detected_jlink_tool,
        detected_jlink_probes,
        detected_cmsisdap_probes,
        explanation: "EmbedPilot 绝不自动执行 Zadig/pnputil 或把 J-Link 切换到 WinUSB。若把官方驱动下的 J-Link 传给 probe-rs 后端，会返回结构化 DRIVER_MISMATCH（exit 2）并建议改用 `--backend jlink-gdb-server`；CMSIS-DAP v1 HID 在 Windows 原生免 WinUSB，v2 Bulk 可选".to_owned(),
    };

    EnvironmentReport {
        fake_available,
        probe_rs: ProbeEnumerationSummary {
            compiled: true,
            probe_rs_version: PROBE_RS_VERSION.to_owned(),
            count: probe_infos.len(),
            probes: probe_infos,
            warning,
            error,
        },
        jlink_gdb_server: tool_lookup_to_info(jlink_gdb_lookup),
        jlink_exe: tool_lookup_to_info(jlink_exe_lookup),
        openocd: tool_lookup_to_info(openocd_lookup),
        driver_guidance,
        safety_policy_defaults: safety_policy_summary(policy),
    }
}

/// Convenience: check whether fake backend kind is the target of doctor diagnostics.
pub fn backend_label(kind: BackendKind) -> &'static str {
    kind.as_str()
}
