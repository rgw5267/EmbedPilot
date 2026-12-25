//! `ProbeRsBackend`: CMSIS-DAP (and other probe-rs supported) hardware backend.
//!
//! ## Crate version and feature selection
//! Built against `probe-rs 0.32.0` with `default-features = false` and only
//! `builtin-targets`, `cmsisdap_v1` (HID CMSIS-DAP v1, no WinUSB needed on
//! Windows) and `builtin-formats` (Bin/Elf/Hex image loaders). `coredump` and
//! other optional features are trimmed to keep compile time and binary size
//! bounded.
//!
//! ## GD32F303VE flash algorithm source
//! probe-rs 目标 YAML 解析优先级：
//! 1. 显式 `config.target_yaml_path` 或环境变量 `EMBEDPILOT_PROBE_RS_TARGET_YAML`；
//! 2. probe-rs 内置 registry 中已带非空 `flash_algorithms` 的目标；
//! 3. 本地导入缓存（`EMBEDPILOT_TARGET_CACHE_DIR` 或 `embedpilot pack import` 默认缓存目录），
//!    命中时在 `backend_warnings` / Evidence warnings 中注明自动加载的缓存 YAML 路径。
//!    若仍无 Flash 算法，`flash_program` 返回结构化错误并提示执行 `embedpilot pack import <GD32F30x DFP.pack>`。
//!
//! ## J-Link official driver guard
//! J-Link defaults to [`crate::jlink::JLinkGdbServerBackend`] which keeps the
//! official SEGGER driver. If a J-Link selector (or enumerated J-Link probe)
//! is routed into this backend, a structured `DRIVER_MISMATCH` error explains
//! that probe-rs would need WinUSB (mutually exclusive with SEGGER tools) and
//! recommends `--backend jlink-gdb-server`. EmbedPilot never switches drivers.

use std::fs;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use ep_core::{
    codes, BackendKind, CoreRegisters, ErrorCategory, ErrorInfo, ExceptionFrame, FaultRegisters,
    ProbeCapabilities, StopId, StopInfo, StopReason, TargetInfo, TargetRunState, TraceCapability,
};
use probe_rs::config::{CoreType, MemoryRegion, Registry, Target};
use probe_rs::flashing::{
    download_file_with_options, erase, erase_all, BinLoader, BinOptions, DownloadOptions,
    ElfLoader, ElfOptions, FlashProgress, HexLoader,
};
use probe_rs::probe::list::Lister;
use probe_rs::probe::{DebugProbeError, DebugProbeSelector, WireProtocol};
use probe_rs::{Core, CoreStatus, MemoryInterface, Permissions, Session};

use crate::backend::{
    BackendFactory, BreakpointInfo, ConnectInfo, FirmwareFormat, FlashProgramRequest,
    FlashProgramResult, ProbeBackend, ProbeDescriptor, ProbeSelector,
};
use crate::routing::{
    probers_jlink_driver_error, probers_probe_not_found, select_cmsisdap_probe, EnumeratedProbe,
    ParsedProbeSelector, ProbeFamily, ProbeTransport,
};
use crate::target_pack::{find_cached_target_yaml, resolve_target_cache_root};

/// Version of the `probe-rs` crate linked into this backend.
pub const PROBE_RS_VERSION: &str = "0.32.0";
/// Default SWD clock requested from probe-rs (kHz).
pub const DEFAULT_PROBERS_SWD_KHZ: u32 = 4000;
/// Default halt/reset timeout for probe-rs core operations.
pub const DEFAULT_PROBERS_HALT_TIMEOUT: Duration = Duration::from_secs(5);

const SCS_CFSR: u64 = 0xE000_ED28;
const SCS_HFSR: u64 = 0xE000_ED2C;
const SCS_DFSR: u64 = 0xE000_ED30;
const SCS_MMFAR: u64 = 0xE000_ED34;
const SCS_BFAR: u64 = 0xE000_ED38;
const SCS_AFSR: u64 = 0xE000_ED3C;
const SCS_DHCSR: u64 = 0xE000_EDF0;
const DHCSR_C_MASKINTS: u32 = 1 << 3;
const DHCSR_S_HALT: u32 = 1 << 17;
const DHCSR_S_LOCKUP: u32 = 1 << 19;

/// Result of one probe enumeration attempt.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct EnumerationResult {
    pub probes: Vec<EnumeratedProbe>,
    pub warning: Option<String>,
}

/// Injectable probe enumerator (real USB implementation in production, mock in tests).
pub trait ProbeEnumerator: Send + Sync {
    fn enumerate(&self) -> Result<EnumerationResult, String>;
}

/// Production enumerator backed by `probe-rs`'s `Lister`.
///
/// Honours `EMBEDPILOT_SKIP_USB_ENUM=1` for controlled isolation in tests and
/// wraps enumeration in `catch_unwind` so an empty/hostile USB environment
/// always yields an empty list instead of panicking.
#[derive(Debug, Default)]
pub struct RealProbeEnumerator;

impl ProbeEnumerator for RealProbeEnumerator {
    fn enumerate(&self) -> Result<EnumerationResult, String> {
        if env_flag_enabled("EMBEDPILOT_SKIP_USB_ENUM") {
            return Ok(EnumerationResult {
                probes: Vec::new(),
                warning: Some(
                    "USB 探针枚举已通过 EMBEDPILOT_SKIP_USB_ENUM 跳过（受控调用/测试隔离）"
                        .to_owned(),
                ),
            });
        }
        let result = catch_unwind(AssertUnwindSafe(|| {
            let lister = Lister::new();
            lister
                .list_all()
                .into_iter()
                .map(|info| {
                    let probe_type = info.probe_type();
                    let vendor_id = info.vendor_id;
                    let product_id = info.product_id;
                    let transport = if info.is_hid_interface {
                        ProbeTransport::Hid
                    } else {
                        ProbeTransport::Bulk
                    };
                    let lower_type = probe_type.to_ascii_lowercase();
                    let lower_id = info.identifier.to_ascii_lowercase();
                    let is_jlink = vendor_id == 0x1366
                        || lower_type.contains("jlink")
                        || lower_type.contains("j-link")
                        || lower_id.contains("j-link");
                    let is_stlink = !is_jlink
                        && (lower_type.contains("stlink")
                            || lower_type.contains("st-link")
                            || (vendor_id == 0x0483
                                && !lower_type.contains("cmsis")
                                && !lower_id.contains("cmsis")));
                    let is_cmsis = !is_jlink
                        && !is_stlink
                        && (info.is_hid_interface
                            || lower_type.contains("cmsis")
                            || lower_type.contains("cmsis-dap")
                            || lower_id.contains("cmsis")
                            || lower_id.contains("daplink"));
                    let (family, cmsis_dap_version, jlink_requires_winusb_for_probers) = if is_jlink
                    {
                        (ProbeFamily::JLink, None, true)
                    } else if is_stlink {
                        (ProbeFamily::StLink, None, false)
                    } else if is_cmsis {
                        let version = if info.is_hid_interface {
                            Some(1)
                        } else {
                            Some(2)
                        };
                        (ProbeFamily::CmsisDap, version, false)
                    } else {
                        (ProbeFamily::Unknown, None, false)
                    };
                    EnumeratedProbe {
                        vendor_id,
                        product_id,
                        interface: info.interface,
                        serial: info.serial_number.clone(),
                        vendor: probe_type.clone(),
                        product: info.identifier.clone(),
                        transport,
                        probe_type,
                        family,
                        cmsis_dap_version,
                        jlink_requires_winusb_for_probers,
                    }
                })
                .collect()
        }));
        match result {
            Ok(probes) => Ok(EnumerationResult {
                probes,
                warning: None,
            }),
            Err(_) => Ok(EnumerationResult {
                probes: Vec::new(),
                warning: Some("probe-rs USB 枚举内部异常，已降级为空列表".to_owned()),
            }),
        }
    }
}

fn env_flag_enabled(key: &str) -> bool {
    std::env::var(key)
        .map(|value| {
            let v = value.trim().to_ascii_lowercase();
            v == "1" || v == "true" || v == "yes"
        })
        .unwrap_or(false)
}

/// Configuration for [`ProbeRsBackend`].
#[derive(Clone)]
pub struct ProbeRsConfig {
    pub target: TargetInfo,
    pub swd_khz: u32,
    pub attach_only: bool,
    /// Raw selector (`<serial>`, `cmsisdap:<serial>`, `jlink:<serial>`...).
    pub selector: String,
    pub halt_timeout: Duration,
    /// Explicit probe-rs target YAML (overrides `EMBEDPILOT_PROBE_RS_TARGET_YAML`).
    pub target_yaml_path: Option<PathBuf>,
    /// Optional override for the imported target cache root (defaults to `EMBEDPILOT_TARGET_CACHE_DIR` / OS dir).
    pub target_cache_dir: Option<PathBuf>,
    pub enumerator: Option<Arc<dyn ProbeEnumerator>>,
}

impl std::fmt::Debug for ProbeRsConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProbeRsConfig")
            .field("target", &self.target)
            .field("swd_khz", &self.swd_khz)
            .field("attach_only", &self.attach_only)
            .field("selector", &self.selector)
            .field("halt_timeout", &self.halt_timeout)
            .field("target_yaml_path", &self.target_yaml_path)
            .field("target_cache_dir", &self.target_cache_dir)
            .finish()
    }
}

impl Default for ProbeRsConfig {
    fn default() -> Self {
        Self {
            target: TargetInfo::gd32f303ve(),
            swd_khz: DEFAULT_PROBERS_SWD_KHZ,
            attach_only: false,
            selector: String::new(),
            halt_timeout: DEFAULT_PROBERS_HALT_TIMEOUT,
            target_yaml_path: None,
            target_cache_dir: None,
            enumerator: None,
        }
    }
}

fn resolve_target_yaml_path(config: &ProbeRsConfig) -> Option<PathBuf> {
    config.target_yaml_path.clone().or_else(|| {
        std::env::var_os("EMBEDPILOT_PROBE_RS_TARGET_YAML")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    })
}

fn load_yaml_into_registry(
    registry: &mut Registry,
    path: &std::path::Path,
) -> Result<(), ErrorInfo> {
    let yaml = fs::read_to_string(path).map_err(|err| {
        ErrorInfo::invalid_argument(format!(
            "无法读取 probe-rs target YAML {}：{err}",
            path.display()
        ))
    })?;
    registry.add_target_family_from_yaml(&yaml).map_err(|err| {
        ErrorInfo::invalid_argument(format!(
            "解析 probe-rs target YAML 失败（{}）：{err}",
            path.display()
        ))
    })?;
    Ok(())
}

fn probers_missing_target_next_action() -> &'static str {
    "可执行 `embedpilot pack import <GD32F30x DFP.pack>` 自动导入 Flash 算法（或设置 EMBEDPILOT_PROBE_RS_TARGET_YAML 显式指定 YAML，或改用 `--backend jlink-gdb-server`）"
}

/// 在 registry 内为 `part` 查找唯一芯片名：先精确匹配，再尝试 `search_chips` 唯一前缀（>=6 字符）。
fn resolve_unique_registry_part(registry: &Registry, part: &str) -> Option<String> {
    let trimmed = part.trim();
    if trimmed.is_empty() {
        return None;
    }
    if registry.get_target_by_name(trimmed).is_ok() {
        return Some(trimmed.to_owned());
    }
    if trimmed.chars().count() < 6 || trimmed.contains('x') || trimmed.contains('X') {
        return None;
    }
    let mut names: Vec<String> = Vec::new();
    for hit in registry.search_chips(trimmed) {
        if !names.iter().any(|n| n.eq_ignore_ascii_case(&hit)) {
            names.push(hit);
        }
    }
    if names.len() == 1 {
        names.pop()
    } else {
        None
    }
}

/// 从 probe-rs `Target.memory_map` 解析真实 Flash/RAM 布局，避免沿用默认 GD32 64KB RAM。
pub fn target_info_from_probe_rs(target: &Target, fallback: &TargetInfo) -> TargetInfo {
    let mut info = fallback.clone();
    if !target.name.trim().is_empty() {
        info.part = target.name.clone();
    }
    if let Some(core) = target.cores.first() {
        match core.core_type {
            CoreType::Armv6m => {
                info.cpu = "Cortex-M0/M0+".to_owned();
                info.architecture = "armv6-m".to_owned();
            }
            CoreType::Armv7m => {
                info.cpu = "Cortex-M3".to_owned();
                info.architecture = "armv7-m".to_owned();
            }
            CoreType::Armv7em => {
                if !info.part.starts_with("GD32F30") {
                    info.cpu = "Cortex-M4".to_owned();
                }
                info.architecture = "armv7e-m".to_owned();
            }
            CoreType::Armv8m => {
                info.architecture = "armv8-m".to_owned();
            }
            _ => {}
        }
    }

    let mut ram_ranges: Vec<(u64, u64)> = target
        .memory_map
        .iter()
        .filter_map(MemoryRegion::as_ram_region)
        .filter(|r| {
            !r.is_alias && r.range.end > r.range.start && r.range.start <= u64::from(u32::MAX)
        })
        .map(|r| (r.range.start, r.range.end.min(u64::from(u32::MAX) + 1)))
        .collect();
    let sram_band: Vec<(u64, u64)> = ram_ranges
        .iter()
        .copied()
        .filter(|(s, _)| *s >= 0x2000_0000 && *s < 0x4000_0000)
        .collect();
    if !sram_band.is_empty() {
        ram_ranges = sram_band;
    }
    if !ram_ranges.is_empty() {
        let start = ram_ranges.iter().map(|(s, _)| *s).min().unwrap_or(0);
        let end = ram_ranges.iter().map(|(_, e)| *e).max().unwrap_or(start);
        if end > start && start + (end - start) <= u64::from(u32::MAX) + 1 {
            info.ram_base = start as u32;
            info.ram_size = (end - start) as u32;
        }
    }

    let nvm_all: Vec<(u64, u64, bool, bool)> = target
        .memory_map
        .iter()
        .filter_map(MemoryRegion::as_nvm_region)
        .filter(|n| {
            !n.is_alias && n.range.end > n.range.start && n.range.start <= u64::from(u32::MAX)
        })
        .map(|n| {
            let boot = n.is_boot_memory();
            let main_band = n.range.start >= 0x0800_0000 && n.range.start < 0x1000_0000;
            (
                n.range.start,
                n.range.end.min(u64::from(u32::MAX) + 1),
                boot,
                main_band,
            )
        })
        .collect();
    let boot_nvm: Vec<(u64, u64)> = nvm_all
        .iter()
        .filter(|(_, _, boot, _)| *boot)
        .map(|(s, e, _, _)| (*s, *e))
        .collect();
    let main_nvm: Vec<(u64, u64)> = nvm_all
        .iter()
        .filter(|(_, _, _, main_band)| *main_band)
        .map(|(s, e, _, _)| (*s, *e))
        .collect();
    let chosen_nvm: Vec<(u64, u64)> = if !boot_nvm.is_empty() {
        boot_nvm
    } else if !main_nvm.is_empty() {
        main_nvm
    } else {
        nvm_all.iter().map(|(s, e, _, _)| (*s, *e)).collect()
    };
    if !chosen_nvm.is_empty() {
        let start = chosen_nvm.iter().map(|(s, _)| *s).min().unwrap_or(0);
        let end = chosen_nvm.iter().map(|(_, e)| *e).max().unwrap_or(start);
        if end > start && start + (end - start) <= u64::from(u32::MAX) + 1 {
            info.flash_base = start as u32;
            info.flash_size = (end - start) as u32;
        }
    }

    info
}

/// 解析目标及附加告警（显式 YAML > 内置已有 Flash 算法的 target > 自动缓存查找）。
pub fn resolve_probe_rs_target(
    config: &ProbeRsConfig,
) -> Result<(Target, Option<String>), ErrorInfo> {
    let part = config.target.part.trim();
    if let Some(explicit) = resolve_target_yaml_path(config) {
        let mut registry = Registry::from_builtin_families();
        load_yaml_into_registry(&mut registry, &explicit)?;
        let lookup = resolve_unique_registry_part(&registry, part).ok_or_else(|| {
            ErrorInfo::new(
                codes::TARGET_NOT_SUPPORTED,
                ErrorCategory::Probe,
                format!(
                    "probe-rs 目标库（含显式 YAML `{}`）未找到目标 `{part}` 或存在多个前缀候选",
                    explicit.display()
                ),
            )
            .next_action(probers_missing_target_next_action())
        })?;
        return registry
            .get_target_by_name(&lookup)
            .map(|t| (t, None))
            .map_err(|err| {
                ErrorInfo::new(
                    codes::TARGET_NOT_SUPPORTED,
                    ErrorCategory::Probe,
                    format!(
                        "probe-rs 目标库（含显式 YAML `{}`）未找到目标 `{part}`（{err}）",
                        explicit.display()
                    ),
                )
                .next_action(probers_missing_target_next_action())
            });
    }

    let mut registry = Registry::from_builtin_families();
    // 内置 registry 对该 part 已有非空 flash_algorithms 时优先用内置。
    if let Some(builtin_name) = resolve_unique_registry_part(&registry, part) {
        if let Ok(builtin) = registry.get_target_by_name(&builtin_name) {
            if !builtin.flash_algorithms.is_empty() {
                return Ok((builtin, None));
            }
        }
    }

    // 自动查找本地缓存（`EMBEDPILOT_TARGET_CACHE_DIR` 或默认缓存目录；支持无歧义短型号前缀）。
    let cache_root = resolve_target_cache_root(config.target_cache_dir.as_deref());
    if let Some(hit) = find_cached_target_yaml(&cache_root, part) {
        load_yaml_into_registry(&mut registry, &hit.yaml_path)?;
        let lookup_name = if registry.get_target_by_name(part).is_ok() {
            part.to_owned()
        } else {
            hit.chip_name.clone()
        };
        if let Ok(target) = registry.get_target_by_name(&lookup_name) {
            let warning = format!(
                "probe-rs 已自动加载本地缓存 target YAML（family={}，part={}，请求型号={}）：{}",
                hit.family,
                lookup_name,
                part,
                hit.yaml_path.display()
            );
            return Ok((target, Some(warning)));
        }
    }

    match registry.get_target_by_name(part) {
        Ok(target) => Ok((target, None)),
        Err(err) => Err(ErrorInfo::new(
            codes::TARGET_NOT_SUPPORTED,
            ErrorCategory::Probe,
            format!("probe-rs 内置目标库与本地缓存均未找到目标 `{part}`（{err}）"),
        )
        .next_action(probers_missing_target_next_action())),
    }
}

pub fn resolve_target(config: &ProbeRsConfig) -> Result<Target, ErrorInfo> {
    resolve_probe_rs_target(config).map(|(target, _)| target)
}

/// Capabilities computed for a resolved target.
pub fn probers_capabilities_for_target(
    target: &Target,
    swd_khz: u32,
    swd_frequency_hz: Option<u32>,
    vtref_mv: Option<u32>,
    hardware_breakpoints: u32,
) -> ProbeCapabilities {
    ProbeCapabilities {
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
        hardware_breakpoints,
        flash_program: !target.flash_algorithms.is_empty(),
        swd_frequency_hz: swd_frequency_hz.or(if swd_khz > 0 {
            Some(swd_khz.saturating_mul(1000))
        } else {
            None
        }),
        vtref_mv,
        usb_speed: None,
    }
}

/// Default static capabilities before connecting.
pub fn default_probers_capabilities() -> ProbeCapabilities {
    ProbeCapabilities {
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
        swd_frequency_hz: Some(DEFAULT_PROBERS_SWD_KHZ * 1000),
        vtref_mv: None,
        usb_speed: None,
    }
}

/// `probe-rs` CMSIS-DAP hardware backend.
pub struct ProbeRsBackend {
    config: ProbeRsConfig,
    session: Option<Session>,
    probe_serial: Option<String>,
    capabilities: ProbeCapabilities,
    stop_id: StopId,
    run_state: TargetRunState,
    last_stop_reason: Option<StopReason>,
    last_pc: u32,
    breakpoints: Vec<u32>,
    warnings: Vec<String>,
}

impl ProbeRsBackend {
    pub fn new(config: ProbeRsConfig) -> Self {
        let capabilities = default_probers_capabilities();
        Self {
            config,
            session: None,
            probe_serial: None,
            capabilities,
            stop_id: StopId::ZERO,
            run_state: TargetRunState::Halted,
            last_stop_reason: None,
            last_pc: 0,
            breakpoints: Vec::new(),
            warnings: Vec::new(),
        }
    }

    /// Enumerate probes using the configured enumerator (real unless mocked).
    pub fn enumerate(&self) -> Result<EnumerationResult, ErrorInfo> {
        let enumerator: Arc<dyn ProbeEnumerator> = self
            .config
            .enumerator
            .clone()
            .unwrap_or_else(|| Arc::new(RealProbeEnumerator));
        enumerator.enumerate().map_err(|err| {
            ErrorInfo::probe_not_found(
                format!("probe-rs 探针枚举失败：{err}"),
                "检查 USB 子系统与探针驱动；运行 `embedpilot doctor --json` 查看环境",
            )
        })
    }

    /// 不打开 USB 设备地解析目标 target（供测试与诊断验证缓存命中）。
    pub fn resolve_target_offline(&self) -> Result<(Target, Vec<String>), ErrorInfo> {
        let (target, warning) = resolve_probe_rs_target(&self.config)?;
        Ok((target, warning.into_iter().collect()))
    }

    fn require_halted(&self) -> Result<(), ErrorInfo> {
        if self.run_state != TargetRunState::Halted {
            Err(ErrorInfo::target_running())
        } else {
            Ok(())
        }
    }
}

fn core_of(session: &mut Option<Session>) -> Result<Core<'_>, ErrorInfo> {
    let session = session.as_mut().ok_or_else(ErrorInfo::not_connected)?;
    session.core(0).map_err(map_probers_error)
}

/// True when DHCSR shows the core is not halted and not in lockup (`S_HALT=0` and `S_LOCKUP=0`).
pub fn dhcsr_shows_core_running(dhcsr: u32) -> bool {
    (dhcsr & (DHCSR_S_HALT | DHCSR_S_LOCKUP)) == 0
}

fn resume_not_running_error(dhcsr: u32) -> ErrorInfo {
    ErrorInfo::new(
        codes::RESUME_NOT_RUNNING,
        ErrorCategory::Target,
        format!(
            "probe-rs `run` 返回成功，但目标核实际未处于运行状态（DHCSR=0x{dhcsr:08X}，S_HALT/S_LOCKUP 检查未通过）"
        ),
    )
    .retryable(true)
    .with_detail("dhcsr", format!("0x{dhcsr:08X}"))
    .next_action(
        "执行 `reset` 后重试 `run`，或断开重连（`connect --attach-only`）恢复 SWD/DP 会话；若固件触发 HardFault 请用 `diagnose` 查看",
    )
}

fn read_basic_frame_at(session: &mut Option<Session>, addr: u32) -> Option<ExceptionFrame> {
    let mut buf = [0u8; 32];
    let s = session.as_mut()?;
    let mut core = s.core(0).ok()?;
    core.read(u64::from(addr), &mut buf).ok()?;
    let word =
        |o: usize| -> u32 { u32::from_le_bytes([buf[o], buf[o + 1], buf[o + 2], buf[o + 3]]) };
    Some(ExceptionFrame {
        r0: word(0),
        r1: word(4),
        r2: word(8),
        r3: word(12),
        r12: word(16),
        lr: word(20),
        pc: word(24),
        xpsr: word(28),
    })
}

fn write_dhcsr_run_once(session_slot: &mut Option<Session>) -> Result<(), ErrorInfo> {
    let session = session_slot.as_mut().ok_or_else(ErrorInfo::not_connected)?;
    let mut core = session.core(0).map_err(map_probers_error)?;
    let dbg_run = (0xA05F << 16) | 0x01u32;
    core.write(SCS_DHCSR, &dbg_run.to_le_bytes())
        .map_err(map_probers_error)?;
    core.flush().map_err(map_probers_error)
}

/// True when DHCSR indicates a running core with debug interrupt masking cleared
/// (`S_HALT=0`, `S_LOCKUP=0`, and `C_MASKINTS=0`).
fn dhcsr_run_verified(dhcsr: u32) -> bool {
    dhcsr_shows_core_running(dhcsr) && (dhcsr & DHCSR_C_MASKINTS) == 0
}

/// Gentle resume: write DHCSR `DBGKEY | C_DEBUGEN` directly (without an immediate DP line-reset),
/// then verify `S_HALT`/`S_LOCKUP` clear and `C_MASKINTS=0`. Only on failure fall back to DP
/// `reinitialize()` + bounded halt + direct DHCSR run and a bounded 5x30ms verify loop.
fn gentle_resume_and_verify(session_slot: &mut Option<Session>) -> Result<(u32, bool), ErrorInfo> {
    if write_dhcsr_run_once(session_slot).is_ok() {
        std::thread::sleep(Duration::from_millis(20));
        if let Ok((dhcsr, true)) = read_dhcsr_only(session_slot) {
            return Ok((dhcsr, true));
        }
    }

    // SWD link lost sync (Dap(NoAcknowledge) common after SYSRESETREQ on N32).
    // Re-synchronize DP without system reset (reinitialize does DP line-reset + AP power-up),
    // halt the core cleanly so AP state is consistent, then issue a direct DHCSR run.
    {
        let session = session_slot.as_mut().ok_or_else(ErrorInfo::not_connected)?;
        if let Ok(ai) = session.get_arm_interface() {
            let _ = ai.reinitialize();
        }
        let mut core = session.core(0).map_err(map_probers_error)?;
        let _ = core.halt(Duration::from_millis(500));
    }
    write_dhcsr_run_once(session_slot)?;

    let mut last_dhcsr = 0u32;
    for _ in 0..5 {
        std::thread::sleep(Duration::from_millis(30));
        if let Ok((dhcsr, true)) = read_dhcsr_only(session_slot) {
            return Ok((dhcsr, true));
        } else if let Ok((d, _)) = read_dhcsr_only(session_slot) {
            last_dhcsr = d;
        }
    }
    Ok((last_dhcsr, false))
}

fn read_dhcsr_only(session_slot: &mut Option<Session>) -> Result<(u32, bool), ErrorInfo> {
    let session = session_slot.as_mut().ok_or_else(ErrorInfo::not_connected)?;
    let mut core = session.core(0).map_err(map_probers_error)?;
    let mut dhcsr_buf = [0u8; 4];
    core.read(SCS_DHCSR, &mut dhcsr_buf)
        .map_err(map_probers_error)?;
    let dhcsr = u32::from_le_bytes(dhcsr_buf);
    Ok((dhcsr, dhcsr_run_verified(dhcsr)))
}

/// Runs the core, flushes batched memory writes, re-synchronizes the ARM DP (CMSIS-DAP v1
/// probes can otherwise leave DRW pipelined reads returning NoAcknowledge after vector-catch
/// step-out), and verifies via fresh DHCSR read + `core.status()` that S_HALT is clear.
fn resume_core_and_reinit_dp(
    session_slot: &mut Option<Session>,
    pre_halt_timeout: Option<Duration>,
) -> Result<(u32, bool), ErrorInfo> {
    let session = session_slot.as_mut().ok_or_else(ErrorInfo::not_connected)?;

    if let Some(timeout) = pre_halt_timeout {
        {
            let mut core = session.core(0).map_err(map_probers_error)?;
            let _ = core.halt(timeout);
        }
        if let Ok(ai) = session.get_arm_interface() {
            let _ = ai.reinitialize();
        }
    }

    {
        let mut core = session.core(0).map_err(map_probers_error)?;
        core.run().map_err(map_probers_error)?;
        core.flush().map_err(map_probers_error)?;
    }

    // Flush and re-synchronize DP/AP pipeline. Some CMSIS-DAP v1 HID probes lose AP DRW
    // pipelining right after Core::run() steps out of vector-catch halt with C_MASKINTS set;
    // `reinitialize()` performs debug_port_stop + debug_port_connect (line reset + ABORT + power-up)
    // while leaving the core running freely.
    if let Ok(ai) = session.get_arm_interface() {
        ai.flush().map_err(map_arm_error)?;
        ai.reinitialize().map_err(map_arm_error)?;
    }

    std::thread::sleep(Duration::from_millis(15));

    let mut core = session.core(0).map_err(map_probers_error)?;
    let mut dhcsr_buf = [0u8; 4];
    core.read(SCS_DHCSR, &mut dhcsr_buf)
        .map_err(map_probers_error)?;
    let dhcsr = u32::from_le_bytes(dhcsr_buf);
    let status_ok = match core.status() {
        Ok(st) => st.is_running() || matches!(st, CoreStatus::Sleeping),
        Err(_) => true,
    };
    Ok((dhcsr, dhcsr_shows_core_running(dhcsr) && status_ok))
}

fn map_arm_error(err: probe_rs::architecture::arm::ArmError) -> ErrorInfo {
    let text = format!("{err:?}");
    ErrorInfo::new(
        codes::PROBE_ERROR,
        ErrorCategory::Probe,
        format!("probe-rs ARM DAP 接口错误：{text}"),
    )
    .retryable(true)
    .next_action("检查探针连接与目标供电；必要时执行一次 disconnect 后重新 connect")
}

fn verify_reset_pc(
    target: &TargetInfo,
    halt_timeout: Duration,
    warnings: &mut Vec<String>,
    pc_from_reset: u64,
    core: &mut Core<'_>,
) -> Result<u32, ErrorInfo> {
    let mut pc = (pc_from_reset as u32) & !1;
    let mut vector_word = None;
    let mut buf = [0u8; 4];
    if core
        .read(u64::from(target.flash_base) + 4, &mut buf)
        .is_ok()
    {
        vector_word = Some(u32::from_le_bytes(buf) & !1);
    }
    let valid = target.contains_flash(pc, 2);
    if !valid {
        // Self-heal once: halt again and re-read PC before failing.
        if let Ok(info) = core.halt(halt_timeout) {
            pc = (info.pc as u32) & !1;
        }
        if !target.contains_flash(pc, 2) {
            return Err(ErrorInfo::new(
                codes::RESET_PC_INVALID,
                ErrorCategory::Target,
                format!(
                    "复位后 PC=0x{pc:08X} 不在目标 Flash 映射 0x{:08X}..0x{:08X} 内（复位向量={}）",
                    target.flash_base,
                    target.flash_end(),
                    vector_word
                        .map(|v| format!("0x{v:08X}"))
                        .unwrap_or_else(|| "不可读".to_owned())
                ),
            )
            .retryable(true)
            .next_action("检查目标供电、BOOT 引脚与固件向量表；必要时执行 `reset` 或重新烧录"));
        }
    }
    if let Some(expected) = vector_word {
        if expected != pc {
            warnings.push(format!(
                "复位后 PC=0x{pc:08X} 与 Flash 复位向量 0x{expected:08X} 不完全一致（可能处于 Bootloader 重映射）"
            ));
        }
    }
    Ok(pc)
}

fn core_read_u32_le(session: &mut Option<Session>, address: u32) -> Option<u32> {
    let mut b = [0u8; 4];
    let mut core = core_of(session).ok()?;
    core.read(u64::from(address), &mut b).ok()?;
    Some(u32::from_le_bytes(b))
}

impl Drop for ProbeRsBackend {
    fn drop(&mut self) {
        self.session = None;
    }
}

impl ProbeBackend for ProbeRsBackend {
    fn backend_name(&self) -> &str {
        "ProbeRsBackend"
    }

    fn probe_serial(&self) -> Option<&str> {
        self.probe_serial.as_deref()
    }

    fn capabilities(&self) -> ProbeCapabilities {
        self.capabilities.clone()
    }

    fn current_stop_id(&self) -> StopId {
        self.stop_id
    }

    fn run_state(&self) -> TargetRunState {
        self.run_state
    }

    fn target_info(&self) -> Option<TargetInfo> {
        Some(self.config.target.clone())
    }

    fn connect(&mut self) -> Result<ConnectInfo, ErrorInfo> {
        if self.session.is_some() {
            return Ok(ConnectInfo {
                target: self.config.target.clone(),
                stop: StopInfo {
                    stop_id: self.stop_id,
                    reason: self.last_stop_reason.unwrap_or(StopReason::Connect),
                    pc: self.last_pc,
                },
            });
        }

        let parsed = ParsedProbeSelector::parse(&self.config.selector);
        if parsed.targets_jlink() {
            return Err(probers_jlink_driver_error(
                &self.config.selector,
                parsed.serial.as_deref(),
            ));
        }

        let enumeration = self.enumerate()?;
        if let Some(warning) = enumeration.warning {
            self.warnings.push(warning);
        }
        let probes = enumeration.probes;

        let selected = match select_cmsisdap_probe(&probes, &self.config.selector)? {
            Some(probe) => probe,
            None => {
                if let Some(jlink) = probes
                    .iter()
                    .find(|probe| probe.family == ProbeFamily::JLink)
                {
                    return Err(probers_jlink_driver_error(
                        if self.config.selector.trim().is_empty() {
                            "jlink"
                        } else {
                            &self.config.selector
                        },
                        jlink.serial.as_deref(),
                    ));
                }
                // If the selector looks like a J-Link serial/scenario, provide a
                // clearer hint than a bare "no CMSIS-DAP".
                if parsed.targets_jlink() {
                    return Err(probers_jlink_driver_error(
                        &self.config.selector,
                        parsed.serial.as_deref(),
                    ));
                }
                return Err(probers_probe_not_found(&self.config.selector));
            }
        };

        self.probe_serial = selected.serial.clone();

        let (target, cache_warning) = resolve_probe_rs_target(&self.config)?;
        if let Some(w) = cache_warning {
            self.warnings.push(w);
        }
        let resolved_target_info = target_info_from_probe_rs(&target, &self.config.target);
        self.config.target = resolved_target_info.clone();
        let has_flash_algo = !target.flash_algorithms.is_empty();
        let ps_selector = DebugProbeSelector {
            vendor_id: selected.vendor_id,
            product_id: selected.product_id,
            interface: selected.interface,
            serial_number: selected.serial.clone(),
        };
        let lister = Lister::new();
        let mut probe = lister
            .open(ps_selector)
            .map_err(|err| map_probe_open_error(err, &selected, &self.config.selector))?;

        let _ = probe.select_protocol(WireProtocol::Swd);
        let actual_khz = match probe.set_speed(self.config.swd_khz) {
            Ok(actual) => Some(actual),
            Err(_) => Some(probe.speed_khz()),
        };
        let vtref_mv = probe
            .get_target_voltage()
            .ok()
            .flatten()
            .map(|volts| (volts * 1000.0).round().max(0.0) as u32);
        if let Some(mv) = vtref_mv {
            if mv < 1500 {
                return Err(ErrorInfo::new(
                    codes::TARGET_VOLTAGE_LOW,
                    ErrorCategory::Probe,
                    format!("目标 VTref 电压过低（{mv} mV，低于 1500 mV 阈值）"),
                )
                .next_action("检查目标板供电与 SWD 接线（VTref/VCC/SWDIO/SWCLK/GND）后重试"));
            }
        }

        let mut capabilities = probers_capabilities_for_target(
            &target,
            self.config.swd_khz,
            actual_khz.map(|khz| khz.saturating_mul(1000)),
            vtref_mv,
            6,
        );
        let halt_timeout = self.config.halt_timeout;
        let target_info = resolved_target_info.clone();
        let mut session = probe
            .attach(target, Permissions::default())
            .map_err(map_probers_error)?;
        let bp_units;
        let pc;
        {
            let mut core = session.core(0).map_err(map_probers_error)?;
            if self.config.attach_only {
                let info = core.halt(halt_timeout).map_err(map_probers_error)?;
                pc = (info.pc as u32) & !1;
            } else {
                let info = core
                    .reset_and_halt(halt_timeout)
                    .map_err(map_probers_error)?;
                pc = verify_reset_pc(
                    &target_info,
                    halt_timeout,
                    &mut self.warnings,
                    info.pc,
                    &mut core,
                )?;
            }
            bp_units = core.available_breakpoint_units().unwrap_or(6);
        }

        capabilities.hardware_breakpoints = bp_units;
        capabilities.flash_program = has_flash_algo;
        self.capabilities = capabilities;

        self.session = Some(session);
        self.stop_id = self.stop_id.next();
        self.run_state = TargetRunState::Halted;
        self.last_stop_reason = Some(StopReason::Connect);
        self.last_pc = pc;
        self.breakpoints.clear();

        Ok(ConnectInfo {
            target: self.config.target.clone(),
            stop: StopInfo {
                stop_id: self.stop_id,
                reason: StopReason::Connect,
                pc,
            },
        })
    }

    fn disconnect(&mut self) -> Result<(), ErrorInfo> {
        self.session = None;
        self.breakpoints.clear();
        self.run_state = TargetRunState::Halted;
        Ok(())
    }

    fn halt(&mut self) -> Result<StopInfo, ErrorInfo> {
        if self.session.is_none() {
            return Err(ErrorInfo::not_connected());
        }
        if self.run_state == TargetRunState::Halted {
            return Ok(StopInfo {
                stop_id: self.stop_id,
                reason: self.last_stop_reason.unwrap_or(StopReason::HaltRequested),
                pc: self.last_pc,
            });
        }
        let timeout = self.config.halt_timeout;
        let info = {
            let mut core = core_of(&mut self.session)?;
            core.halt(timeout).map_err(map_probers_error)?
        };
        self.stop_id = self.stop_id.next();
        self.run_state = TargetRunState::Halted;
        self.last_stop_reason = Some(StopReason::HaltRequested);
        self.last_pc = (info.pc as u32) & !1;
        Ok(StopInfo {
            stop_id: self.stop_id,
            reason: StopReason::HaltRequested,
            pc: self.last_pc,
        })
    }

    fn resume(&mut self) -> Result<(), ErrorInfo> {
        if self.session.is_none() {
            return Err(ErrorInfo::not_connected());
        }
        let timeout = self.config.halt_timeout;

        // Attempt 1: gentle direct DHCSR/DEMCR resume without DP reinitialize line-reset.
        match gentle_resume_and_verify(&mut self.session) {
            Ok((_, true)) => {
                self.run_state = TargetRunState::Running;
                self.last_stop_reason = None;
                return Ok(());
            }
            Ok((dhcsr, false)) => {
                self.warnings.push(format!(
                    "probe-rs 温和恢复后 DHCSR=0x{dhcsr:08X} 尚未进入运行态，执行受控恢复重试"
                ));
            }
            Err(err) => {
                self.warnings.push(format!(
                    "probe-rs 温和恢复异常（{}），执行受控恢复重试",
                    err.message
                ));
            }
        }

        // Attempt 2: pre-halt + probe-rs run (only reached when Attempt 1 confirmed core is not running).
        match resume_core_and_reinit_dp(&mut self.session, None) {
            Ok((_, true)) => {
                self.run_state = TargetRunState::Running;
                self.last_stop_reason = None;
                return Ok(());
            }
            Ok((dhcsr, false)) => {
                self.warnings.push(format!(
                    "probe-rs resume 首次尝试未进入运行态（DHCSR=0x{dhcsr:08X}），执行受控恢复重试"
                ));
            }
            Err(err) => {
                self.warnings.push(format!(
                    "probe-rs resume 首次尝试异常（{}），执行受控恢复重试",
                    err.message
                ));
            }
        }

        // Attempt 2: halt (best-effort) -> core.run() -> flush + reinitialize DP -> verify DHCSR.
        match resume_core_and_reinit_dp(&mut self.session, Some(timeout)) {
            Ok((_, true)) => {
                self.run_state = TargetRunState::Running;
                self.last_stop_reason = None;
                Ok(())
            }
            Ok((dhcsr, false)) => {
                self.run_state = TargetRunState::Halted;
                if let Ok(mut core) = core_of(&mut self.session) {
                    if let Ok(info) = core.halt(timeout) {
                        self.last_pc = (info.pc as u32) & !1;
                        self.stop_id = self.stop_id.next();
                    }
                }
                Err(resume_not_running_error(dhcsr))
            }
            Err(err) => {
                self.run_state = TargetRunState::Halted;
                Err(err)
            }
        }
    }

    fn step(&mut self) -> Result<StopInfo, ErrorInfo> {
        if self.session.is_none() {
            return Err(ErrorInfo::not_connected());
        }
        self.require_halted()?;
        {
            let mut core = core_of(&mut self.session)?;
            core.step().map_err(map_probers_error)?;
        }
        let regs = {
            let mut core = core_of(&mut self.session)?;
            read_probe_rs_core_registers(&mut core)?
        };
        self.stop_id = self.stop_id.next();
        self.run_state = TargetRunState::Halted;
        self.last_pc = regs.pc;
        let reason = if self.breakpoints.contains(&(regs.pc & !1)) {
            StopReason::Breakpoint
        } else {
            StopReason::Step
        };
        self.last_stop_reason = Some(reason);
        Ok(StopInfo {
            stop_id: self.stop_id,
            reason,
            pc: regs.pc,
        })
    }

    fn reset(&mut self) -> Result<StopInfo, ErrorInfo> {
        if self.session.is_none() {
            return Err(ErrorInfo::not_connected());
        }
        let halt_timeout = self.config.halt_timeout;
        let target_info = self.config.target.clone();
        let pc = {
            let mut core = core_of(&mut self.session)?;
            let info = core
                .reset_and_halt(halt_timeout)
                .map_err(map_probers_error)?;
            verify_reset_pc(
                &target_info,
                halt_timeout,
                &mut self.warnings,
                info.pc,
                &mut core,
            )?
        };
        self.stop_id = self.stop_id.next();
        self.run_state = TargetRunState::Halted;
        self.last_stop_reason = Some(StopReason::Reset);
        self.last_pc = pc;
        Ok(StopInfo {
            stop_id: self.stop_id,
            reason: StopReason::Reset,
            pc,
        })
    }

    fn read_memory(&mut self, address: u32, length: usize) -> Result<Vec<u8>, ErrorInfo> {
        let mut buf = vec![0u8; length];
        if length == 0 {
            return Ok(buf);
        }
        let mut core = core_of(&mut self.session)?;
        core.read(u64::from(address), &mut buf)
            .map_err(|err| map_probers_memory_error(err, address, length))?;
        Ok(buf)
    }

    fn write_memory(&mut self, address: u32, data: &[u8]) -> Result<(), ErrorInfo> {
        if data.is_empty() {
            return Ok(());
        }
        let mut core = core_of(&mut self.session)?;
        core.write(u64::from(address), data)
            .map_err(|err| map_probers_memory_error(err, address, data.len()))
    }

    fn read_core_registers(&mut self) -> Result<CoreRegisters, ErrorInfo> {
        self.require_halted()?;
        let regs = {
            let mut core = core_of(&mut self.session)?;
            read_probe_rs_core_registers(&mut core)?
        };
        self.last_pc = regs.pc;
        Ok(regs)
    }

    fn set_breakpoint(&mut self, address: u32) -> Result<BreakpointInfo, ErrorInfo> {
        if self.session.is_none() {
            return Err(ErrorInfo::not_connected());
        }
        let normalized = address & !1;
        if let Some(index) = self.breakpoints.iter().position(|&addr| addr == normalized) {
            return Ok(BreakpointInfo {
                address: normalized,
                index,
            });
        }
        {
            let mut core = core_of(&mut self.session)?;
            let units = core.available_breakpoint_units().unwrap_or(6) as usize;
            if units > 0 && self.breakpoints.len() >= units {
                return Err(ErrorInfo::breakpoint_limit(units));
            }
            match core.set_hw_breakpoint(u64::from(normalized)) {
                Ok(()) => {}
                Err(err) => {
                    let text = err.to_string().to_ascii_lowercase();
                    if text.contains("no available hardware breakpoints") {
                        return Err(ErrorInfo::breakpoint_limit(units.max(1)));
                    }
                    return Err(map_probers_error(err));
                }
            }
        }
        let index = self.breakpoints.len();
        self.breakpoints.push(normalized);
        Ok(BreakpointInfo {
            address: normalized,
            index,
        })
    }

    fn clear_breakpoint(&mut self, address: u32) -> Result<(), ErrorInfo> {
        if self.session.is_none() {
            return Err(ErrorInfo::not_connected());
        }
        let normalized = address & !1;
        let Some(index) = self.breakpoints.iter().position(|&addr| addr == normalized) else {
            return Err(ErrorInfo::breakpoint_not_found(address));
        };
        {
            let mut core = core_of(&mut self.session)?;
            core.clear_hw_breakpoint(u64::from(normalized))
                .map_err(|err| {
                    if err.to_string().to_ascii_lowercase().contains("not found") {
                        ErrorInfo::breakpoint_not_found(address)
                    } else {
                        map_probers_error(err)
                    }
                })?;
        }
        self.breakpoints.remove(index);
        Ok(())
    }

    fn list_breakpoints(&self) -> Result<Vec<u32>, ErrorInfo> {
        if self.session.is_none() {
            return Err(ErrorInfo::not_connected());
        }
        Ok(self.breakpoints.clone())
    }

    fn read_fault_registers(&mut self) -> Result<FaultRegisters, ErrorInfo> {
        self.require_halted()?;
        let mut core = core_of(&mut self.session)?;
        fn read_u32(core: &mut Core<'_>, addr: u64) -> Result<u32, ErrorInfo> {
            let mut buf = [0u8; 4];
            core.read(addr, &mut buf).map_err(map_probers_error)?;
            Ok(u32::from_le_bytes(buf))
        }
        Ok(FaultRegisters {
            cfsr: read_u32(&mut core, SCS_CFSR)?,
            hfsr: read_u32(&mut core, SCS_HFSR)?,
            dfsr: read_u32(&mut core, SCS_DFSR)?,
            mmfar: read_u32(&mut core, SCS_MMFAR)?,
            bfar: read_u32(&mut core, SCS_BFAR)?,
            afsr: read_u32(&mut core, SCS_AFSR)?,
        })
    }

    fn read_exception_frame(&mut self) -> Result<Option<ExceptionFrame>, ErrorInfo> {
        if self.run_state != TargetRunState::Halted || self.session.is_none() {
            return Ok(None);
        }
        let regs = {
            let mut core = core_of(&mut self.session)?;
            read_probe_rs_core_registers(&mut core)?
        };
        if (regs.lr & 0xFF00_0000) != 0xFF00_0000 {
            // Handler subcalls overwrite LR; if we are halted in a fault handler (IPSR != 0),
            // the original hardware frame is still on PSP (possibly above saved context).
            let icsr = core_read_u32_le(&mut self.session, 0xE000_ED04).unwrap_or(0);
            let in_fault_handler = (icsr & 0x1FF) >= 3;
            if !in_fault_handler || regs.psp < 0x2000_0000 {
                return Ok(None);
            }
            for d in (0u32..=256).step_by(4) {
                let cand = regs.psp.saturating_add(d);
                let xpsr =
                    core_read_u32_le(&mut self.session, cand.saturating_add(28)).unwrap_or(0);
                let pc = core_read_u32_le(&mut self.session, cand.saturating_add(24)).unwrap_or(0);
                if (xpsr & (1 << 24)) != 0 && (0x0800_0000..0x1000_0000).contains(&(pc & !1)) {
                    return Ok(read_basic_frame_at(&mut self.session, cand));
                }
            }
            return Ok(None);
        }
        // EXC_RETURN bit2 selects PSP (1) vs MSP (0) for the exception stack frame.
        let frame_sp = if (regs.lr & 0x4) != 0 {
            regs.psp
        } else {
            regs.msp
        };
        // EXC_RETURN bit4 == 0 indicates an FP extended frame (basic integer frame normally at +72).
        // Validate xPSR Thumb bit (bit24) at SP+72 vs SP+0 so non-standard/lazy layouts with the
        // basic frame at SP+0 do not misread caller locals as the exception PC.
        let use_offset72 = (regs.lr & 0x10) == 0 && {
            let sp72_thumb = core_read_u32_le(&mut self.session, frame_sp.saturating_add(100))
                .map(|w| (w & (1 << 24)) != 0)
                .unwrap_or(false);
            let sp0_thumb = core_read_u32_le(&mut self.session, frame_sp.saturating_add(28))
                .map(|w| (w & (1 << 24)) != 0)
                .unwrap_or(false);
            sp72_thumb || !sp0_thumb
        };
        let mut basic_addr = frame_sp.saturating_add(if use_offset72 { 72 } else { 0 });
        let xpsr_ok = core_read_u32_le(&mut self.session, basic_addr.saturating_add(28))
            .map(|w| (w & (1 << 24)) != 0)
            .unwrap_or(false);
        if !xpsr_ok {
            let mut delta = 4u32;
            while delta <= 256 {
                let cand = frame_sp.saturating_add(delta);
                if core_read_u32_le(&mut self.session, cand.saturating_add(28))
                    .map(|w| (w & (1 << 24)) != 0)
                    .unwrap_or(false)
                {
                    basic_addr = cand;
                    break;
                }
                delta += 4;
            }
        }
        let read_addr = basic_addr;
        let mut buf = [0u8; 32];
        {
            let mut core = core_of(&mut self.session)?;
            core.read(u64::from(read_addr), &mut buf)
                .map_err(|err| map_probers_memory_error(err, read_addr, 32))?;
        }
        let word = |offset: usize| -> u32 {
            u32::from_le_bytes([
                buf[offset],
                buf[offset + 1],
                buf[offset + 2],
                buf[offset + 3],
            ])
        };
        Ok(Some(ExceptionFrame {
            r0: word(0),
            r1: word(4),
            r2: word(8),
            r3: word(12),
            r12: word(16),
            lr: word(20),
            pc: word(24),
            xpsr: word(28),
        }))
    }

    fn set_attach_only(&mut self, attach_only: bool) {
        self.config.attach_only = attach_only;
    }

    fn set_timeout(&mut self, timeout: Duration) {
        self.config.halt_timeout = timeout
            .min(Duration::from_secs(30))
            .max(Duration::from_millis(500));
    }

    fn set_swd_khz(&mut self, swd_khz: u32) {
        if swd_khz > 0 {
            self.config.swd_khz = swd_khz;
        }
    }

    fn flash_program(
        &mut self,
        request: &FlashProgramRequest,
    ) -> Result<FlashProgramResult, ErrorInfo> {
        let session = self.session.as_mut().ok_or_else(ErrorInfo::not_connected)?;
        if session.target().flash_algorithms.is_empty() {
            return Err(ErrorInfo::new(
                codes::UNSUPPORTED_CAPABILITY,
                ErrorCategory::Probe,
                format!(
                    "probe-rs 目标 `{}` 未配置 Flash 算法（flash_algorithms 为空），无法烧录",
                    self.config.target.part
                ),
            )
            .next_action(
                "可执行 `embedpilot pack import <GD32F30x DFP.pack>` 自动导入 Flash 算法（或设置 EMBEDPILOT_PROBE_RS_TARGET_YAML 指定 YAML，或改用 `--backend jlink-gdb-server`）",
            ));
        }
        let mut options = DownloadOptions::default();
        options.verify = true;
        let halt_timeout = self.config.halt_timeout;
        let target_info = self.config.target.clone();
        let ft = request.format;
        let result = match ft {
            FirmwareFormat::Bin => {
                let loader = BinLoader(BinOptions {
                    base_address: Some(u64::from(request.address)),
                    ..BinOptions::default()
                });
                download_file_with_options(session, &request.file_path, loader, options)
            }
            FirmwareFormat::Elf => {
                let loader = ElfLoader(ElfOptions::default());
                download_file_with_options(session, &request.file_path, loader, options)
            }
            FirmwareFormat::Hex => {
                download_file_with_options(session, &request.file_path, HexLoader, options)
            }
        };
        if let Err(err) = result {
            return Err(map_file_download_error(err));
        }
        {
            let mut core = core_of(&mut self.session)?;
            let info = core
                .reset_and_halt(halt_timeout)
                .map_err(map_probers_error)?;
            let pc = verify_reset_pc(
                &target_info,
                halt_timeout,
                &mut self.warnings,
                info.pc,
                &mut core,
            )?;
            self.last_pc = pc;
        }
        self.stop_id = self.stop_id.next();
        self.run_state = TargetRunState::Halted;
        self.last_stop_reason = Some(StopReason::Reset);
        Ok(FlashProgramResult {
            bytes_written: request.data.len(),
            verified: true,
            target_address: request.address,
            warnings: Vec::new(),
        })
    }

    fn flash_erase(&mut self, address: u32, length: u32) -> Result<(), ErrorInfo> {
        let session = self.session.as_mut().ok_or_else(ErrorInfo::not_connected)?;
        if session.target().flash_algorithms.is_empty() {
            return Err(ErrorInfo::unsupported_capability("flash_erase"));
        }
        if length == 0 {
            return Err(ErrorInfo::invalid_argument("erase 长度必须大于 0"));
        }
        let start = u64::from(address);
        let end = start
            .checked_add(u64::from(length))
            .ok_or_else(|| ErrorInfo::invalid_argument("erase 地址范围溢出"))?;
        let mut progress = FlashProgress::empty();
        erase(session, &mut progress, start, end, false).map_err(map_flash_error)?;
        self.stop_id = self.stop_id.next();
        self.run_state = TargetRunState::Halted;
        self.last_stop_reason = Some(StopReason::Reset);
        Ok(())
    }

    fn chip_erase(&mut self) -> Result<(), ErrorInfo> {
        let session = self.session.as_mut().ok_or_else(ErrorInfo::not_connected)?;
        if session.target().flash_algorithms.is_empty() {
            return Err(ErrorInfo::unsupported_capability("chip_erase"));
        }
        let mut progress = FlashProgress::empty();
        erase_all(session, &mut progress, false).map_err(map_flash_error)?;
        self.stop_id = self.stop_id.next();
        self.run_state = TargetRunState::Halted;
        self.last_stop_reason = Some(StopReason::Reset);
        Ok(())
    }

    fn backend_warnings(&self) -> Vec<String> {
        self.warnings.clone()
    }
}

fn read_probe_rs_core_registers(core: &mut Core<'_>) -> Result<CoreRegisters, ErrorInfo> {
    let reg_file = core.registers();
    let descriptors: Vec<&'static probe_rs::CoreRegister> = reg_file.core_registers().collect();
    let mut out = CoreRegisters::default();
    let mut sp_set = false;
    let mut msp_set = false;
    let mut pc_set = false;
    let mut lr_set = false;
    let mut xpsr_set = false;

    for reg in descriptors {
        if reg.size_in_bytes() != 4 {
            continue;
        }
        let name = reg.name().to_ascii_lowercase();
        let is_required = matches!(
            name.as_str(),
            "r0" | "r1"
                | "r2"
                | "r3"
                | "r4"
                | "r5"
                | "r6"
                | "r7"
                | "r8"
                | "r9"
                | "r10"
                | "r11"
                | "r12"
                | "sp"
                | "r13"
                | "lr"
                | "r14"
                | "pc"
                | "r15"
        );
        let value = match core.read_core_reg::<u32>(reg.id()) {
            Ok(v) => v,
            Err(_err) if !is_required => continue,
            Err(err) => return Err(map_probers_error(err)),
        };
        match name.as_str() {
            "r0" => out.r0 = value,
            "r1" => out.r1 = value,
            "r2" => out.r2 = value,
            "r3" => out.r3 = value,
            "r4" => out.r4 = value,
            "r5" => out.r5 = value,
            "r6" => out.r6 = value,
            "r7" => out.r7 = value,
            "r8" => out.r8 = value,
            "r9" => out.r9 = value,
            "r10" => out.r10 = value,
            "r11" => out.r11 = value,
            "r12" => out.r12 = value,
            "sp" | "r13" => {
                // probe-rs DCRSR REGSEL=13 ("SP") returns the CURRENT active stack pointer
                // (MSP while in Handler mode or CONTROL.SPSEL=0, PSP when running on PSP).
                // Do not overwrite an already-read banked MSP with this alias.
                out.sp = value;
                sp_set = true;
            }
            "lr" | "r14" => {
                out.lr = value;
                lr_set = true;
            }
            "pc" | "r15" => {
                out.pc = value & !1;
                pc_set = true;
            }
            "msp" => {
                out.msp = value;
                msp_set = true;
            }
            "psp" => out.psp = value,
            "xpsr" | "psr" | "ipsr" | "epsr" => {
                out.xpsr = value;
                xpsr_set = true;
            }
            "primask" => out.primask = value,
            "basepri" => out.basepri = value,
            "faultmask" => out.faultmask = value,
            "control" => out.control = value,
            _ => {}
        }
    }

    if !sp_set && msp_set {
        out.sp = out.msp;
    }
    // On Cortex-M in Handler mode (or Thread mode with CONTROL.SPSEL=0), DCRSR REGSEL=13
    // (exposed by probe-rs as "SP") aliases MSP and is enumerated after "MSP" in probe-rs's
    // register table, which would clobber `out.msp` with the active SP if not restored.
    if msp_set && (out.xpsr & 0x1FF) != 0 {
        if let Some(msp_reg) = core
            .registers()
            .core_registers()
            .find(|r| r.name().eq_ignore_ascii_case("msp"))
        {
            if let Ok(msp_val) = core.read_core_reg::<u32>(msp_reg.id()) {
                out.msp = msp_val;
            }
        }
    }
    if !msp_set && sp_set {
        out.msp = out.sp;
    }
    if !pc_set {
        let reg = core.program_counter();
        out.pc = core
            .read_core_reg::<u32>(reg.id())
            .map(|v| v & !1)
            .map_err(map_probers_error)?;
    }
    if !lr_set {
        let reg = core.return_address();
        out.lr = core.read_core_reg::<u32>(reg.id()).unwrap_or(0);
    }
    if !xpsr_set {
        if let Some(reg) = core.registers().psr() {
            out.xpsr = core.read_core_reg::<u32>(reg.id()).unwrap_or(0);
        }
    }
    Ok(out)
}

fn map_probe_open_error(
    err: DebugProbeError,
    selected: &EnumeratedProbe,
    selector: &str,
) -> ErrorInfo {
    let text = err.to_string();
    let lower = text.to_ascii_lowercase();
    if selected.family == ProbeFamily::JLink
        || lower.contains("j-link")
        || lower.contains("jlink")
        || lower.contains("winusb")
        || lower.contains("zadig")
    {
        return probers_jlink_driver_error(selector, selected.serial.as_deref());
    }
    if lower.contains("not found")
        || lower.contains("notfound")
        || lower.contains("could not be created")
        || lower.contains("no matching")
    {
        return probers_probe_not_found(selector);
    }
    ErrorInfo::new(
        codes::PROBE_ERROR,
        ErrorCategory::Probe,
        format!("probe-rs 打开探针失败：{text}"),
    )
    .retryable(true)
    .next_action("检查 USB 连接与权限/驱动；运行 `embedpilot doctor --json` 查看探针枚举结果")
}

fn map_probers_error(err: probe_rs::Error) -> ErrorInfo {
    let detail = format!("{err:?}");
    let disp = err.to_string();
    let text = if disp == detail {
        detail.clone()
    } else {
        format!("{disp} ({detail})")
    };
    let lower = text.to_ascii_lowercase();
    if lower.contains("timeout") || lower.contains("timed out") {
        return ErrorInfo::timeout(format!("probe-rs 操作超时：{text}"));
    }
    if lower.contains("winusb") || lower.contains("zadig") || lower.contains("j-link") {
        return probers_jlink_driver_error("jlink", None);
    }
    ErrorInfo::new(
        codes::PROBE_ERROR,
        ErrorCategory::Probe,
        format!("probe-rs 错误：{text}"),
    )
    .retryable(true)
    .next_action("检查探针连接与目标供电；必要时执行一次 disconnect 后重新 connect")
}

fn map_probers_memory_error(err: probe_rs::Error, address: u32, length: usize) -> ErrorInfo {
    let text = err.to_string();
    let lower = text.to_ascii_lowercase();
    if lower.contains("timeout") || lower.contains("timed out") {
        return ErrorInfo::timeout(format!("probe-rs 内存访问超时：{text}"));
    }
    if lower.contains("memory")
        || lower.contains("fault")
        || lower.contains("access port")
        || lower.contains("no ap")
        || lower.contains("transfer")
    {
        return ErrorInfo::memory_out_of_range(address, length, &format!("probe-rs: {text}"));
    }
    map_probers_error(err)
}

fn map_flash_error(err: probe_rs::flashing::FlashError) -> ErrorInfo {
    let text = err.to_string();
    let lower = text.to_ascii_lowercase();
    if lower.contains("verify") {
        return ErrorInfo::flash_verify_failed(format!("probe-rs Flash 校验失败：{text}"));
    }
    if lower.contains("no flash algorithm") || lower.contains("no nvm") {
        return ErrorInfo::new(
            codes::UNSUPPORTED_CAPABILITY,
            ErrorCategory::Probe,
            format!("probe-rs 未找到匹配的 Flash 算法：{text}"),
        )
        .next_action(
            "可执行 `embedpilot pack import <GD32F30x DFP.pack>` 自动导入 Flash 算法（或设置 EMBEDPILOT_PROBE_RS_TARGET_YAML 指定 YAML，或改用 `--backend jlink-gdb-server`）",
        );
    }
    ErrorInfo::new(
        codes::PROBE_ERROR,
        ErrorCategory::Probe,
        format!("probe-rs Flash 操作失败：{text}"),
    )
    .next_action("检查目标供电与 Flash 算法配置（GD32F30x_DFP）")
}

fn map_file_download_error(err: probe_rs::flashing::FileDownloadError) -> ErrorInfo {
    let text = err.to_string();
    let lower = text.to_ascii_lowercase();
    if lower.contains("verify") {
        return ErrorInfo::flash_verify_failed(format!("probe-rs 烧录后校验失败：{text}"));
    }
    if let probe_rs::flashing::FileDownloadError::Flash(flash_err) = err {
        return map_flash_error(flash_err);
    }
    ErrorInfo::new(
        codes::PROBE_ERROR,
        ErrorCategory::Probe,
        format!("probe-rs 烧录失败：{text}"),
    )
    .next_action("确认固件文件、起始地址与目标器件 Flash 算法配置")
}

/// Factory registering [`ProbeRsBackend`] under [`BackendKind::ProbeRs`].
#[derive(Clone)]
pub struct ProbeRsBackendFactory {
    config: ProbeRsConfig,
}

impl Default for ProbeRsBackendFactory {
    fn default() -> Self {
        Self::new()
    }
}

impl ProbeRsBackendFactory {
    pub fn new() -> Self {
        Self {
            config: ProbeRsConfig::default(),
        }
    }

    pub fn with_config(config: ProbeRsConfig) -> Self {
        Self { config }
    }
}

impl BackendFactory for ProbeRsBackendFactory {
    fn backend_kind(&self) -> BackendKind {
        BackendKind::ProbeRs
    }

    fn describe_probe(&self) -> ProbeDescriptor {
        ProbeDescriptor {
            kind: BackendKind::ProbeRs,
            backend_name: "probe-rs".to_owned(),
            implementation: "ProbeRsBackend".to_owned(),
            version: format!("probe-rs {PROBE_RS_VERSION}"),
            vendor: "probe-rs".to_owned(),
            product: "CMSIS-DAP via probe-rs".to_owned(),
            serial: None,
            transport: "usb-hid-bulk".to_owned(),
            description: format!(
                "基于 probe-rs {PROBE_RS_VERSION}（裁剪 feature：builtin-targets, cmsisdap_v1, builtin-formats）：CMSIS-DAP v1 HID 在 Windows 免 WinUSB，同序列号优先 v2 Bulk；J-Link 官方驱动场景会返回 DRIVER_MISMATCH 并建议 jlink-gdb-server"
            ),
            capabilities: default_probers_capabilities(),
            target: self.config.target.clone(),
        }
    }

    fn open(&self, selector: &ProbeSelector) -> Result<Box<dyn ProbeBackend>, ErrorInfo> {
        let mut config = self.config.clone();
        if let Some(target_part) = &selector.target_part {
            if !target_part.trim().is_empty() {
                config.target.part = target_part.clone();
            }
        }
        if let Some(raw) = &selector.serial {
            if !raw.trim().is_empty() {
                let parsed = ParsedProbeSelector::parse(raw);
                if parsed.targets_jlink() {
                    return Err(probers_jlink_driver_error(raw, parsed.serial.as_deref()));
                }
                config.selector = raw.trim().to_owned();
            }
        }
        Ok(Box::new(ProbeRsBackend::new(config)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probers::ProbeEnumerator;

    #[derive(Debug)]
    struct MockEnumerator {
        probes: Vec<EnumeratedProbe>,
    }

    impl ProbeEnumerator for MockEnumerator {
        fn enumerate(&self) -> Result<EnumerationResult, String> {
            Ok(EnumerationResult {
                probes: self.probes.clone(),
                warning: None,
            })
        }
    }

    #[test]
    fn jlink_selector_returns_structured_driver_mismatch_not_panic() {
        let config = ProbeRsConfig {
            selector: "jlink:JP-12345".to_owned(),
            enumerator: Some(Arc::new(MockEnumerator { probes: vec![] })),
            ..ProbeRsConfig::default()
        };
        let mut backend = ProbeRsBackend::new(config);
        let err = backend.connect().unwrap_err();
        assert_eq!(err.code, codes::DRIVER_MISMATCH);
        assert_eq!(err.category, ErrorCategory::Probe);
        assert_eq!(err.exit_code().as_i32(), 2);
        assert!(err.next_action.contains("jlink-gdb-server"));
    }

    #[test]
    fn empty_enumeration_returns_probe_not_found_with_guidance() {
        let config = ProbeRsConfig {
            enumerator: Some(Arc::new(MockEnumerator { probes: vec![] })),
            ..ProbeRsConfig::default()
        };
        let mut backend = ProbeRsBackend::new(config);
        let err = backend.connect().unwrap_err();
        assert_eq!(err.code, codes::PROBE_NOT_FOUND);
        assert_eq!(err.category, ErrorCategory::Probe);
        assert!(err.retryable);
        assert!(err.next_action.contains("doctor"));
        assert!(err.next_action.contains("jlink-gdb-server"));
    }

    #[test]
    fn mock_enumerator_distinguishes_v1_hid_and_v2_bulk() {
        let config = ProbeRsConfig {
            enumerator: Some(Arc::new(MockEnumerator {
                probes: vec![
                    EnumeratedProbe {
                        vendor_id: 0x0d28,
                        product_id: 0x0204,
                        interface: Some(0),
                        serial: Some("SN1".to_owned()),
                        vendor: "CMSIS-DAP".to_owned(),
                        product: "CMSIS-DAP v1".to_owned(),
                        transport: ProbeTransport::Hid,
                        probe_type: "CMSIS-DAP".to_owned(),
                        family: ProbeFamily::CmsisDap,
                        cmsis_dap_version: Some(1),
                        jlink_requires_winusb_for_probers: false,
                    },
                    EnumeratedProbe {
                        vendor_id: 0x0d28,
                        product_id: 0x0204,
                        interface: Some(1),
                        serial: Some("SN1".to_owned()),
                        vendor: "CMSIS-DAP".to_owned(),
                        product: "CMSIS-DAP v2".to_owned(),
                        transport: ProbeTransport::Bulk,
                        probe_type: "CMSIS-DAP".to_owned(),
                        family: ProbeFamily::CmsisDap,
                        cmsis_dap_version: Some(2),
                        jlink_requires_winusb_for_probers: false,
                    },
                ],
            })),
            ..ProbeRsConfig::default()
        };
        let mut backend = ProbeRsBackend::new(config);
        // No hardware opened because mock selection will fail at USB open if
        // this ran to open; instead inspect enumeration directly.
        let listed = backend.enumerate().unwrap();
        assert_eq!(listed.probes.len(), 2);
        let chosen = select_cmsisdap_probe(&listed.probes, "SN1")
            .unwrap()
            .unwrap();
        assert_eq!(chosen.cmsis_dap_version, Some(2));
        assert_eq!(chosen.transport, ProbeTransport::Bulk);
        let _ = backend.disconnect();
    }

    #[test]
    fn set_swd_khz_updates_config_only_when_positive() {
        let mut backend = ProbeRsBackend::new(ProbeRsConfig::default());
        assert_eq!(backend.config.swd_khz, DEFAULT_PROBERS_SWD_KHZ);
        backend.set_swd_khz(1000);
        assert_eq!(backend.config.swd_khz, 1000);
        backend.set_swd_khz(0);
        assert_eq!(backend.config.swd_khz, 1000);
        let caps = probers_capabilities_for_target(
            &backend.resolve_target_offline().unwrap().0,
            backend.config.swd_khz,
            Some(1000 * 1000),
            None,
            6,
        );
        assert_eq!(caps.swd_frequency_hz, Some(1_000_000));
    }

    #[test]
    fn dhcsr_running_truth_and_resume_error_are_strict() {
        assert!(dhcsr_shows_core_running(0x0101_0001)); // S_HALT=0
        assert!(!dhcsr_shows_core_running(0x0003_0003)); // S_HALT=1
        assert!(!dhcsr_shows_core_running(0x0008_0001)); // S_LOCKUP=1
        let err = resume_not_running_error(0x0003_0003);
        assert_eq!(err.code, codes::RESUME_NOT_RUNNING);
        assert_eq!(err.category, ErrorCategory::Target);
        assert_eq!(err.exit_code().as_i32(), 2);
        assert!(err.retryable);
        assert!(!err.next_action.is_empty());
        assert_eq!(
            err.details.get("dhcsr").and_then(|v| v.as_str()),
            Some("0x00030003")
        );
    }

    #[test]
    fn dhcsr_run_verified_requires_running_and_unmasked_interrupts() {
        assert!(dhcsr_run_verified(0x0101_0001));
        assert!(dhcsr_run_verified(0x0000_0001));
        assert!(!dhcsr_run_verified(0x0101_0009));
        assert!(!dhcsr_run_verified(0x0003_0003));
        assert!(!dhcsr_run_verified(0x0008_0001));
        assert!(!dhcsr_run_verified(0x0103_000B));
    }

    #[test]
    fn gentle_resume_on_disconnected_session_fails_cleanly_without_hardware() {
        let mut session: Option<Session> = None;
        let expected = ErrorInfo::not_connected().code;
        assert_eq!(read_dhcsr_only(&mut session).unwrap_err().code, expected);
        assert_eq!(
            write_dhcsr_run_once(&mut session).unwrap_err().code,
            expected
        );
        assert_eq!(
            gentle_resume_and_verify(&mut session).unwrap_err().code,
            expected
        );
        assert!(session.is_none());
    }

    #[test]
    fn target_info_from_memory_map_derives_n32_sram_96kb_and_flash() {
        use probe_rs_target::{MemoryAccess, NvmRegion, RamRegion};

        let mut reg = Registry::new();
        let yaml = r#"
name: TestFam
variants:
- name: N32G451VEL7
  cores:
  - name: main
    type: armv7em
    core_access_options: !Arm { ap: !v1 0, targetsel: null, debug_base: null, cti_base: null, jtag_tap: null }
  memory_map:
  - !Ram
    name: IRAM1
    range: { start: 0x20000000, end: 0x20018000 }
    cores: [main]
    is_alias: false
    access: { read: true, write: true, execute: true, boot: false }
  - !Nvm
    name: IROM1
    range: { start: 0x08000000, end: 0x08080000 }
    cores: [main]
    is_alias: false
    access: { read: true, write: false, execute: true, boot: true }
  flash_algorithms: []
flash_algorithms: []
"#;
        reg.add_target_family_from_yaml(yaml).unwrap();
        let mut target = reg.get_target_by_name("N32G451VEL7").unwrap();
        assert_eq!(target.name, "N32G451VEL7");
        assert_eq!(target.memory_map.len(), 2);
        target.memory_map.push(MemoryRegion::Ram(RamRegion {
            name: Some("CCM".into()),
            range: 0x1000_0000..0x1001_0000,
            cores: vec!["main".into()],
            is_alias: false,
            access: Some(MemoryAccess::default()),
        }));
        target.memory_map.push(MemoryRegion::Nvm(NvmRegion {
            name: Some("OPT".into()),
            range: 0x1FFF_F800..0x1FFF_F900,
            cores: vec!["main".into()],
            is_alias: false,
            access: Some(MemoryAccess {
                boot: false,
                write: false,
                ..MemoryAccess::default()
            }),
        }));

        let fb = TargetInfo::gd32f303ve();
        let info = target_info_from_probe_rs(&target, &fb);
        assert_eq!(info.part, "N32G451VEL7");
        assert_eq!(info.ram_base, 0x2000_0000);
        assert_eq!(info.ram_size, 0x1_8000);
        assert_eq!(info.flash_base, 0x0800_0000);
        assert_eq!(info.flash_size, 0x8_0000);
        assert!(info.contains_ram(0x2001_0000, 16));
        assert!(info.contains_ram(0x2001_7FF0, 16));
        assert!(!info.contains_ram(0x2001_8000, 4));
    }
}
