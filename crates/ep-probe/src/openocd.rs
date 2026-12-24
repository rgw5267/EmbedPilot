//! `OpenOcdBackend`: generic OpenOCD fallback using the shared GDB RSP client
//! and supervised loopback GDB server process.
//!
//! A temporary OpenOCD configuration is generated per session (interface
//! driver, SWD transport, adapter serial, SWD speed, dynamic loopback GDB port
//! and `bindto 127.0.0.1`). OpenOCD itself is resolved via
//! `EMBEDPILOT_OPENOCD` -> `PATH`.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use ep_core::{
    codes, BackendKind, CoreRegisters, ErrorCategory, ErrorInfo, ExceptionFrame, FaultRegisters,
    ProbeCapabilities, StopId, StopInfo, TargetInfo, TargetRunState, TraceCapability,
};

use crate::backend::{
    BackendFactory, BreakpointInfo, ConnectInfo, FirmwareFormat, FlashProgramRequest,
    FlashProgramResult, ProbeBackend, ProbeDescriptor, ProbeSelector,
};
use crate::gdb_backend::{ConnectMode, GdbServerSession};
use crate::gdbserver::{
    allocate_loopback_port, GdbServerLauncher, ServerSpec, SupervisedGdbServerLauncher,
    DEFAULT_READY_TIMEOUT,
};
use crate::routing::split_selector;
use crate::tools::find_openocd;

/// Default SWD clock requested from OpenOCD (kHz).
pub const DEFAULT_OPENOCD_SWD_KHZ: u32 = 4000;

static OPENOCD_CFG_SEQ: AtomicU64 = AtomicU64::new(0);

/// Configuration for [`OpenOcdBackend`].
#[derive(Clone)]
pub struct OpenOcdConfig {
    pub target: TargetInfo,
    pub swd_khz: u32,
    pub attach_only: bool,
    pub interface: String,
    pub adapter_serial: Option<String>,
    pub openocd_path: Option<PathBuf>,
    pub log_dir: PathBuf,
    pub ready_timeout: Duration,
    pub rsp_timeout: Duration,
    pub launcher: Option<Arc<dyn GdbServerLauncher>>,
    /// Whether a flash bank is configured (OpenOCD raw cortex_m config has no
    /// flash bank unless the user supplies one).
    pub flash_bank_configured: bool,
}

impl std::fmt::Debug for OpenOcdConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenOcdConfig")
            .field("target", &self.target)
            .field("swd_khz", &self.swd_khz)
            .field("attach_only", &self.attach_only)
            .field("interface", &self.interface)
            .field("adapter_serial", &self.adapter_serial)
            .field("openocd_path", &self.openocd_path)
            .field("log_dir", &self.log_dir)
            .field("ready_timeout", &self.ready_timeout)
            .field("rsp_timeout", &self.rsp_timeout)
            .field("flash_bank_configured", &self.flash_bank_configured)
            .finish()
    }
}

impl Default for OpenOcdConfig {
    fn default() -> Self {
        Self {
            target: TargetInfo::gd32f303ve(),
            swd_khz: DEFAULT_OPENOCD_SWD_KHZ,
            attach_only: false,
            interface: "cmsis-dap".to_owned(),
            adapter_serial: None,
            openocd_path: None,
            log_dir: std::env::temp_dir()
                .join("embedpilot")
                .join("logs")
                .join("openocd"),
            ready_timeout: DEFAULT_READY_TIMEOUT,
            rsp_timeout: crate::gdbrsp::DEFAULT_RSP_TIMEOUT,
            launcher: None,
            flash_bank_configured: false,
        }
    }
}

/// Capabilities declared by [`OpenOcdBackend`].
pub fn openocd_capabilities(config: &OpenOcdConfig) -> ProbeCapabilities {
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
        flash_program: config.flash_bank_configured,
        swd_frequency_hz: if config.swd_khz > 0 {
            Some(config.swd_khz.saturating_mul(1000))
        } else {
            None
        },
        vtref_mv: None,
        usb_speed: None,
    }
}

/// Generate a self-contained, loopback-only OpenOCD configuration file.
pub fn build_openocd_cfg(
    target_part: &str,
    interface: &str,
    adapter_serial: Option<&str>,
    swd_khz: u32,
    gdb_port: u16,
) -> String {
    let chip = target_part.to_ascii_lowercase();
    let mut lines = vec![
        "# EmbedPilot generated OpenOCD configuration".to_owned(),
        format!("adapter driver {interface}"),
        "transport select swd".to_owned(),
        format!("adapter speed {swd_khz}"),
    ];
    if let Some(serial) = adapter_serial.filter(|sn| !sn.trim().is_empty()) {
        let escaped = serial.trim().replace('"', "");
        lines.push(format!("adapter serial \"{escaped}\""));
    }
    lines.extend([
        format!("set _CHIPNAME {chip}"),
        // Cortex-M4 SW-DP ID (GD32F303VE / ARM SW-DP v2, simplified as Cortex-M).
        "set _CPUTAPID 0x2ba01477".to_owned(),
        "swd newdap $_CHIPNAME cpu -irlen 4 -ircapture 0x1 -irmask 0xf -expected-id $_CPUTAPID"
            .to_owned(),
        "dap create $_CHIPNAME.dap -chain-position $_CHIPNAME.cpu".to_owned(),
        "target create $_CHIPNAME.cpu cortex_m -dap $_CHIPNAME.dap".to_owned(),
        "bindto 127.0.0.1".to_owned(),
        format!("gdb_port {gdb_port}"),
        "telnet_port disabled".to_owned(),
        "tcl_port disabled".to_owned(),
    ]);
    lines.join("\n") + "\n"
}

/// OpenOCD GDB RSP fallback backend.
pub struct OpenOcdBackend {
    config: OpenOcdConfig,
    session: GdbServerSession,
    connected: bool,
    cfg_path: Option<PathBuf>,
}

impl OpenOcdBackend {
    pub fn new(config: OpenOcdConfig) -> Self {
        let target = config.target.clone();
        let timeout = config.rsp_timeout;
        Self {
            config,
            session: GdbServerSession::new(
                target,
                timeout,
                crate::gdb_backend::GdbServerFlavor::OpenOcd,
            ),
            connected: false,
            cfg_path: None,
        }
    }

    fn resolve_openocd(&self) -> Result<PathBuf, ErrorInfo> {
        if let Some(path) = &self.config.openocd_path {
            if path.is_file() {
                return Ok(path.clone());
            }
            return Err(ErrorInfo::tool_not_found(
                &path.display().to_string(),
                "检查配置的 openocd 路径，或取消自定义路径让其按 EMBEDPILOT_OPENOCD -> PATH 自动查找",
            ));
        }
        if self.config.launcher.is_some() {
            return Ok(PathBuf::from("openocd"));
        }
        let lookup = find_openocd();
        lookup.path.map(PathBuf::from).ok_or_else(|| {
            ErrorInfo::tool_not_found(
                &lookup.name,
                if lookup.install_hint.is_empty() {
                    "安装 OpenOCD 并把 openocd 加入 PATH，或设置环境变量 EMBEDPILOT_OPENOCD"
                } else {
                    &lookup.install_hint
                },
            )
        })
    }

    fn cleanup_cfg(&mut self) {
        if let Some(path) = self.cfg_path.take() {
            let _ = fs::remove_file(path);
        }
    }

    fn launch_server(&mut self, attach_only: bool) -> Result<ConnectInfo, ErrorInfo> {
        let total_budget = self.config.rsp_timeout;
        if total_budget.is_zero() {
            return Err(ErrorInfo::timeout(
                "OpenOCD 连接超时为 0 ms（剩余时间预算耗尽）",
            ));
        }
        let ready_budget = if self.config.ready_timeout.is_zero() {
            total_budget
        } else {
            self.config.ready_timeout.min(total_budget)
        };
        let program = self.resolve_openocd()?;
        let port = allocate_loopback_port()?;
        fs::create_dir_all(&self.config.log_dir).map_err(|err| {
            ErrorInfo::new(
                codes::INTERNAL_ERROR,
                ErrorCategory::Probe,
                format!(
                    "无法创建 OpenOCD 日志目录 {}：{err}",
                    self.config.log_dir.display()
                ),
            )
        })?;
        let seq = OPENOCD_CFG_SEQ.fetch_add(1, Ordering::Relaxed);
        let cfg_path = self
            .config
            .log_dir
            .join(format!("openocd-{}-{seq}.cfg", std::process::id()));
        let cfg = build_openocd_cfg(
            &self.config.target.part,
            &self.config.interface,
            self.config.adapter_serial.as_deref(),
            self.config.swd_khz,
            port,
        );
        fs::write(&cfg_path, &cfg).map_err(|err| {
            ErrorInfo::new(
                codes::INTERNAL_ERROR,
                ErrorCategory::Probe,
                format!("无法写入 OpenOCD 临时配置 {}：{err}", cfg_path.display()),
            )
        })?;
        let mut spec = ServerSpec::new(program, port, self.config.log_dir.clone(), "openocd");
        spec.args = vec!["-f".to_owned(), cfg_path.display().to_string()];
        spec.ready_timeout = ready_budget;
        let launcher: Arc<dyn GdbServerLauncher> = self
            .config
            .launcher
            .clone()
            .unwrap_or_else(|| Arc::new(SupervisedGdbServerLauncher));
        let launched = match launcher.launch(&spec, total_budget) {
            Ok(launched) => launched,
            Err(err) => {
                let _ = fs::remove_file(&cfg_path);
                return Err(err);
            }
        };
        self.cfg_path = Some(cfg_path);
        self.session.server = Some(launched.server);
        let mode = if attach_only {
            ConnectMode::AttachOnly
        } else {
            ConnectMode::ResetAndHalt
        };
        match self.session.session.attach_client(launched.client, mode) {
            Ok(info) => {
                self.connected = true;
                Ok(info)
            }
            Err(err) => {
                self.disconnect().ok();
                Err(err)
            }
        }
    }

    fn ensure_alive(&mut self) -> Result<(), ErrorInfo> {
        if !self.connected || !self.session.session.is_connected() {
            return Err(ErrorInfo::not_connected());
        }
        self.session.check_server_alive()
    }

    fn monitor_checked(&mut self, command: &str, label: &str) -> Result<String, ErrorInfo> {
        let result = {
            let client = self.session.session.client_mut()?;
            client.monitor(command)?
        };
        let combined = format!("{}\n{}", result.output, result.raw_reply);
        let lower = combined.to_ascii_lowercase();
        if result.has_error_text() || lower.contains("invalid command") {
            return Err(ErrorInfo::gdb_rsp(format!(
                "OpenOCD `{label}` 执行失败：{}",
                result.output.trim()
            )));
        }
        Ok(result.output)
    }
}

impl Drop for OpenOcdBackend {
    fn drop(&mut self) {
        self.session.disconnect_all();
        self.cleanup_cfg();
    }
}

impl ProbeBackend for OpenOcdBackend {
    fn backend_name(&self) -> &str {
        "OpenOcdBackend"
    }

    fn probe_serial(&self) -> Option<&str> {
        self.config.adapter_serial.as_deref()
    }

    fn capabilities(&self) -> ProbeCapabilities {
        openocd_capabilities(&self.config)
    }

    fn current_stop_id(&self) -> StopId {
        self.session.session.stop_id()
    }

    fn run_state(&self) -> TargetRunState {
        self.session.session.run_state()
    }

    fn target_info(&self) -> Option<TargetInfo> {
        Some(self.config.target.clone())
    }

    fn connect(&mut self) -> Result<ConnectInfo, ErrorInfo> {
        if self.connected && self.session.session.is_connected() {
            let stop = StopInfo {
                stop_id: self.session.session.stop_id(),
                reason: self
                    .session
                    .session
                    .last_stop_reason()
                    .unwrap_or(ep_core::StopReason::Connect),
                pc: self.session.session.last_pc(),
            };
            return Ok(ConnectInfo {
                target: self.config.target.clone(),
                stop,
            });
        }
        self.launch_server(self.config.attach_only)
    }

    fn disconnect(&mut self) -> Result<(), ErrorInfo> {
        self.session.disconnect_all();
        self.cleanup_cfg();
        self.connected = false;
        Ok(())
    }

    fn halt(&mut self) -> Result<StopInfo, ErrorInfo> {
        self.ensure_alive()?;
        self.session.session.halt()
    }

    fn resume(&mut self) -> Result<(), ErrorInfo> {
        self.ensure_alive()?;
        self.session.session.resume()
    }

    fn step(&mut self) -> Result<StopInfo, ErrorInfo> {
        self.ensure_alive()?;
        self.session.session.step()
    }

    fn reset(&mut self) -> Result<StopInfo, ErrorInfo> {
        self.ensure_alive()?;
        self.session.session.reset()
    }

    fn read_memory(&mut self, address: u32, length: usize) -> Result<Vec<u8>, ErrorInfo> {
        self.ensure_alive()?;
        self.session.session.read_memory(address, length)
    }

    fn write_memory(&mut self, address: u32, data: &[u8]) -> Result<(), ErrorInfo> {
        self.ensure_alive()?;
        self.session.session.write_memory(address, data)
    }

    fn read_core_registers(&mut self) -> Result<CoreRegisters, ErrorInfo> {
        self.ensure_alive()?;
        self.session.session.read_core_registers()
    }

    fn set_breakpoint(&mut self, address: u32) -> Result<BreakpointInfo, ErrorInfo> {
        self.ensure_alive()?;
        self.session.session.set_breakpoint(address)
    }

    fn clear_breakpoint(&mut self, address: u32) -> Result<(), ErrorInfo> {
        self.ensure_alive()?;
        self.session.session.clear_breakpoint(address)
    }

    fn list_breakpoints(&self) -> Result<Vec<u32>, ErrorInfo> {
        self.session.session.list_breakpoints()
    }

    fn read_fault_registers(&mut self) -> Result<FaultRegisters, ErrorInfo> {
        self.ensure_alive()?;
        self.session.session.read_fault_registers()
    }

    fn read_exception_frame(&mut self) -> Result<Option<ExceptionFrame>, ErrorInfo> {
        self.ensure_alive()?;
        self.session.session.read_exception_frame()
    }

    fn set_attach_only(&mut self, attach_only: bool) {
        self.config.attach_only = attach_only;
    }

    fn set_timeout(&mut self, timeout: Duration) {
        self.config.rsp_timeout = timeout;
        self.config.ready_timeout = timeout;
        self.session.session.set_timeout(timeout);
    }

    fn flash_program(
        &mut self,
        request: &FlashProgramRequest,
    ) -> Result<FlashProgramResult, ErrorInfo> {
        self.ensure_alive()?;
        if !self.config.flash_bank_configured {
            return Err(ErrorInfo::new(
                codes::UNSUPPORTED_CAPABILITY,
                ErrorCategory::Probe,
                "OpenOCD 当前生成的通用 cortex_m 目标配置未启用 Flash bank；请改用 J-Link GDB Server / probe-rs，或提供带 Flash 算法配置的 OpenOCD cfg",
            )
            .next_action("使用 `--backend jlink-gdb-server` 或 `--backend probe-rs` 执行 Flash 烧录"));
        }
        if request.format != FirmwareFormat::Bin {
            return Err(ErrorInfo::flash_verify_failed(
                "OpenOCD 兜底路径仅能对 .bin 原始镜像执行回读校验；非 .bin 格式无法确认烧录成功，已拒绝假装成功",
            ));
        }
        let path = Path::new(&request.file_path)
            .to_string_lossy()
            .replace('"', "");
        let cmd = format!(
            "flash write_image erase \"{path}\" 0x{:08X}",
            request.address
        );
        let _ = self.monitor_checked(&cmd, "flash write_image")?;
        // Genuine verification: read back the programmed range and compare.
        let readback = self
            .session
            .session
            .read_memory(request.address, request.data.len())?;
        if readback != request.data {
            return Err(ErrorInfo::flash_verify_failed(format!(
                "OpenOCD 回读校验失败：地址 0x{:08X} 写入 {} 字节与实际 Flash 内容不一致",
                request.address,
                request.data.len()
            )));
        }
        let _ = self.session.session.reset()?;
        Ok(FlashProgramResult {
            bytes_written: request.data.len(),
            verified: true,
            target_address: request.address,
            warnings: vec!["OpenOCD Flash 烧录已通过内存回读校验".to_owned()],
        })
    }

    fn flash_erase(&mut self, address: u32, length: u32) -> Result<(), ErrorInfo> {
        self.ensure_alive()?;
        if !self.config.flash_bank_configured {
            return Err(ErrorInfo::unsupported_capability("flash_erase"));
        }
        if length == 0 {
            return Err(ErrorInfo::invalid_argument("erase 长度必须大于 0"));
        }
        let cmd = format!("flash erase_address 0x{address:08X} 0x{length:X}");
        let _ = self.monitor_checked(&cmd, "flash erase_address")?;
        let sample_len = usize::try_from(length.min(256)).unwrap_or(256);
        let sample = self.session.session.read_memory(address, sample_len)?;
        if !sample.iter().all(|byte| *byte == 0xFF) {
            return Err(ErrorInfo::flash_verify_failed(format!(
                "OpenOCD 擦除后回读 0x{address:08X} 并非全 0xFF，无法确认擦除成功"
            )));
        }
        let _ = self.session.session.reset()?;
        Ok(())
    }

    fn chip_erase(&mut self) -> Result<(), ErrorInfo> {
        self.ensure_alive()?;
        if !self.config.flash_bank_configured {
            return Err(ErrorInfo::unsupported_capability("chip_erase"));
        }
        let _ = self.monitor_checked("flash erase_sector 0 last", "flash erase_sector")?;
        let sample = self
            .session
            .session
            .read_memory(self.config.target.flash_base, 64)?;
        if !sample.iter().all(|byte| *byte == 0xFF) {
            return Err(ErrorInfo::flash_verify_failed(
                "OpenOCD 全片擦除后回读 Flash 基址并非全 0xFF，无法确认擦除成功",
            ));
        }
        let _ = self.session.session.reset()?;
        Ok(())
    }
}

/// Factory registering [`OpenOcdBackend`] under [`BackendKind::OpenOcd`].
#[derive(Clone)]
pub struct OpenOcdFactory {
    config: OpenOcdConfig,
}

impl Default for OpenOcdFactory {
    fn default() -> Self {
        Self::new()
    }
}

impl OpenOcdFactory {
    pub fn new() -> Self {
        Self {
            config: OpenOcdConfig::default(),
        }
    }

    pub fn with_config(config: OpenOcdConfig) -> Self {
        Self { config }
    }
}

impl BackendFactory for OpenOcdFactory {
    fn backend_kind(&self) -> BackendKind {
        BackendKind::OpenOcd
    }

    fn describe_probe(&self) -> ProbeDescriptor {
        ProbeDescriptor {
            kind: BackendKind::OpenOcd,
            backend_name: "openocd".to_owned(),
            implementation: "OpenOcdBackend".to_owned(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            vendor: "OpenOCD".to_owned(),
            product: "OpenOCD GDB Server (generic fallback)".to_owned(),
            serial: None,
            transport: "usb-swj-gdb-rsp".to_owned(),
            description: "复用共享 GDB RSP 底座托管 OpenOCD 子进程（仅监听 127.0.0.1），生成临时 cfg，覆盖 ST-Link 与通用兜底场景".to_owned(),
            capabilities: openocd_capabilities(&self.config),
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
        if let Some(raw_selector) = &selector.serial {
            let (prefix, serial) = split_selector(raw_selector);
            if let Some(serial) = serial {
                config.adapter_serial = Some(serial);
            }
            match prefix.as_deref() {
                Some("jlink") => config.interface = "jlink".to_owned(),
                Some("stlink") => config.interface = "stlink".to_owned(),
                Some("cmsisdap") => config.interface = "cmsis-dap".to_owned(),
                _ => {}
            }
        }
        let backend = OpenOcdBackend::new(config);
        // Fail fast with structured TOOL_NOT_FOUND when OpenOCD is missing
        // (skipped when a mock launcher is injected in tests).
        let _ = backend.resolve_openocd()?;
        Ok(Box::new(backend))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cfg_binds_loopback_dynamic_port_and_adapter_serial() {
        let cfg = build_openocd_cfg("GD32F303VE", "cmsis-dap", Some("E66338921234"), 4000, 41234);
        assert!(cfg.contains("adapter driver cmsis-dap"));
        assert!(cfg.contains("transport select swd"));
        assert!(cfg.contains("adapter speed 4000"));
        assert!(cfg.contains("adapter serial \"E66338921234\""));
        assert!(cfg.contains("bindto 127.0.0.1"));
        assert!(cfg.contains("gdb_port 41234"));
        assert!(cfg.contains("telnet_port disabled"));
        assert!(cfg.contains("tcl_port disabled"));
        assert!(!cfg.contains("0.0.0.0"));
    }

    #[test]
    fn capabilities_are_honest_about_flash_bank() {
        let config = OpenOcdConfig::default();
        let caps = openocd_capabilities(&config);
        assert!(!caps.flash_program);
        assert!(!caps.trace.swo_itm);
        assert_eq!(caps.vtref_mv, None);
        assert!(caps.swd);
    }
}
