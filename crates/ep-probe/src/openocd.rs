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
    /// Whether a flash bank is configured (explicit override / legacy flag).
    pub flash_bank_configured: bool,
    /// OpenOCD target cfg script name (e.g. `"stm32f4x.cfg"`) or full path.
    /// Environment override: `EMBEDPILOT_OPENOCD_TARGET_CFG`.
    pub target_cfg: Option<String>,
    /// OpenOCD scripts root directory (containing `interface/` and `target/`).
    /// Environment override: `EMBEDPILOT_OPENOCD_SCRIPTS`.
    pub script_dir: Option<PathBuf>,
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
            .field("target_cfg", &self.target_cfg)
            .field("script_dir", &self.script_dir)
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
            target_cfg: None,
            script_dir: None,
        }
    }
}

/// 解析 `EMBEDPILOT_OPENOCD_SCRIPTS` 或显式 `script_dir`（显式 > 环境变量 > 可执行文件相邻路径 > PATH 推导）。
pub fn resolve_openocd_scripts_dir(
    explicit: Option<&Path>,
    openocd_exe: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(dir) = explicit.filter(|p| !p.as_os_str().is_empty()) {
        return Some(dir.to_path_buf());
    }
    if let Some(env_dir) = std::env::var_os("EMBEDPILOT_OPENOCD_SCRIPTS").filter(|v| !v.is_empty())
    {
        return Some(PathBuf::from(env_dir));
    }
    let mut candidates = Vec::new();
    if let Some(exe) = openocd_exe {
        if let Some(bin_dir) = exe.parent() {
            candidates.push(bin_dir.join("../share/openocd/scripts"));
            candidates.push(
                bin_dir
                    .join("../share/openocd/scripts/target")
                    .with_file_name("../share/openocd/scripts"),
            );
            candidates.push(bin_dir.join("scripts"));
            candidates.push(bin_dir.join("../scripts"));
        }
    }
    let lookup = find_openocd();
    if let Some(found) = lookup
        .path
        .as_deref()
        .map(PathBuf::from)
        .and_then(|p| p.parent().map(Path::to_path_buf))
    {
        candidates.push(found.join("../share/openocd/scripts"));
        candidates.push(found.join("scripts"));
    }
    for cand in candidates {
        if cand.join("target").is_dir()
            || cand.is_dir() && cand.file_name().is_some_and(|n| n == "scripts")
        {
            let canon = fs::canonicalize(&cand).unwrap_or(cand);
            return Some(canon);
        }
    }
    None
}

fn normalize_cfg_basename(raw: &str) -> String {
    let trimmed = raw.trim().replace('\\', "/");
    let base = trimmed.rsplit('/').next().unwrap_or(&trimmed).trim();
    if base.to_ascii_lowercase().ends_with(".cfg") {
        base.to_owned()
    } else {
        format!("{base}.cfg")
    }
}

fn target_cfg_file_in_scripts(scripts_dir: &Path, cfg_name: &str) -> Option<PathBuf> {
    let base = normalize_cfg_basename(cfg_name);
    let target_sub = scripts_dir.join("target").join(&base);
    if target_sub.is_file() {
        return Some(target_sub);
    }
    let direct = scripts_dir.join(&base);
    if direct.is_file() {
        return Some(direct);
    }
    let full = Path::new(cfg_name);
    if full.is_file() {
        return Some(full.to_path_buf());
    }
    None
}

/// 解析最终使用的 OpenOCD target cfg（返回 `(cfg_name, source_warning)`）。
///
/// 优先级：显式 `config.target_cfg` > `EMBEDPILOT_OPENOCD_TARGET_CFG` > 确认无误的映射表
/// 或 `target/<part 小写>.cfg`（必须在脚本目录 `target/` 下真实存在才自动选）。
pub fn resolve_openocd_target_cfg(
    config: &OpenOcdConfig,
) -> Result<(String, Option<String>), ErrorInfo> {
    if let Some(explicit) = config
        .target_cfg
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Ok((explicit.to_owned(), None));
    }
    if let Some(env_cfg) = std::env::var("EMBEDPILOT_OPENOCD_TARGET_CFG")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
    {
        let msg =
            format!("OpenOCD target cfg 来自环境变量 EMBEDPILOT_OPENOCD_TARGET_CFG={env_cfg}");
        return Ok((env_cfg, Some(msg)));
    }

    let part = config.target.part.trim().to_ascii_uppercase();
    let scripts =
        resolve_openocd_scripts_dir(config.script_dir.as_deref(), config.openocd_path.as_deref());

    // 仅对经过确认无误的映射表自动选：STM32F4xx -> stm32f4x.cfg, STM32F1xx -> stm32f1x.cfg。
    // 注意：GD32F30x 虽然历史上与 STM32F10x 有兼容渊源，但 Flash 控制器页大小/解锁时序并非完全等价，
    // 且 GD32F30x != GD32F3x0；默认绝不把 GD32F30x 自动映射到 stm32f1x.cfg，要求用户显式指定并确认风险。
    let mapped = if part.starts_with("STM32F4") {
        Some("stm32f4x.cfg")
    } else if part.starts_with("STM32F1") {
        Some("stm32f1x.cfg")
    } else {
        None
    };
    if let Some(mapped_name) = mapped {
        let exists = scripts
            .as_ref()
            .map(|d| target_cfg_file_in_scripts(d, mapped_name).is_some())
            .unwrap_or(true); // 测试注入 launcher 时允许未落盘脚本目录
        if exists {
            return Ok((
                mapped_name.to_owned(),
                Some(format!(
                    "OpenOCD 按已确认映射表自动选择 target cfg `{mapped_name}`（非交叉型号盲猜）"
                )),
            ));
        }
    }

    // `<target_part 小写>.cfg` 仅在脚本目录 `target/` 下确实存在时自动使用。
    if let Some(dir) = &scripts {
        let candidate = format!("{}.cfg", part.to_ascii_lowercase());
        if target_cfg_file_in_scripts(dir, &candidate).is_some() {
            return Ok((
                candidate.clone(),
                Some(format!(
                    "OpenOCD 在脚本目录中找到同名 target cfg `{candidate}` 并自动选用"
                )),
            ));
        }
    }

    Err(ErrorInfo::new(
        codes::FLASH_TARGET_CFG_REQUIRED,
        ErrorCategory::Probe,
        format!(
            "OpenOCD 烧录需要明确的目标配置脚本（target cfg），未能为 `{}` 安全自动匹配（绝不猜测 GD32F3x0 / STM32F1x 等近似但不等价的 cfg）",
            config.target.part
        ),
    )
    .next_action("显式指定 `--openocd-target-cfg <name.cfg>` 或设置环境变量 `EMBEDPILOT_OPENOCD_TARGET_CFG`；注意 STM32F10x 与 GD32F30x Flash 控制器存在差异风险（GD32F30x 不等于 GD32F3x0），请确认目标板兼容性后自行承担风险指定"))
}

fn openocd_flash_program_capable(config: &OpenOcdConfig) -> bool {
    config.flash_bank_configured || resolve_openocd_target_cfg(config).is_ok()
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
        flash_program: openocd_flash_program_capable(config),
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
    warnings: Vec<String>,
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
            warnings: Vec::new(),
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
        let mut args = Vec::new();
        let scripts_dir = resolve_openocd_scripts_dir(
            self.config.script_dir.as_deref(),
            self.config.openocd_path.as_deref(),
        );
        if let Some(scripts) = &scripts_dir {
            args.push("-s".to_owned());
            args.push(scripts.display().to_string());
        }
        if let Ok((target_cfg_name, source_warn)) = resolve_openocd_target_cfg(&self.config) {
            args.push("-f".to_owned());
            if Path::new(&target_cfg_name).is_absolute() {
                args.push(target_cfg_name);
            } else {
                args.push(format!("target/{target_cfg_name}"));
            }
            if let Some(w) = source_warn {
                if !self.warnings.contains(&w) {
                    self.warnings.push(w);
                }
            }
        }
        args.push("-f".to_owned());
        args.push(cfg_path.display().to_string());
        spec.args = args;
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

    fn flash_target_cfg_error(&self) -> ErrorInfo {
        let scripts = resolve_openocd_scripts_dir(
            self.config.script_dir.as_deref(),
            self.config.openocd_path.as_deref(),
        );
        let mut e = match resolve_openocd_target_cfg(&self.config) {
            Err(err) => err,
            Ok(_) => ErrorInfo::new(
                codes::FLASH_TARGET_CFG_REQUIRED,
                ErrorCategory::Probe,
                "OpenOCD Flash bank 未就绪",
            ),
        };
        if let Some(dir) = scripts {
            e = e.with_detail("openocd_scripts_dir", dir.display().to_string());
        }
        e
    }

    fn check_flash_monitor_output(output: &str, label: &str) -> Result<(), ErrorInfo> {
        let lower = output.to_ascii_lowercase();
        let bad_markers = [
            "error",
            "failed",
            "failure",
            "could not",
            "cannot ",
            "invalid command",
            "unknown command",
            "verify failed",
            "** programming failed",
            "not halted",
        ];
        if bad_markers.iter().any(|m| lower.contains(m)) {
            return Err(ErrorInfo::flash_verify_failed(format!(
                "OpenOCD `{label}` 输出包含失败信息：{}",
                output.trim()
            )));
        }
        Ok(())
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

    fn set_openocd_target_cfg(&mut self, target_cfg: &str) {
        self.config.target_cfg = Some(target_cfg.to_owned());
        self.config.flash_bank_configured = true;
    }

    fn set_timeout(&mut self, timeout: Duration) {
        self.config.rsp_timeout = timeout;
        self.config.ready_timeout = timeout;
        self.session.session.set_timeout(timeout);
    }

    fn unsupported_flash_error(&self, _operation: &str) -> ErrorInfo {
        self.flash_target_cfg_error()
    }

    fn flash_program(
        &mut self,
        request: &FlashProgramRequest,
    ) -> Result<FlashProgramResult, ErrorInfo> {
        self.ensure_alive()?;
        if !openocd_flash_program_capable(&self.config) {
            return Err(self.flash_target_cfg_error());
        }
        if request.format == FirmwareFormat::Bin
            && !self
                .config
                .target
                .contains_flash(request.address, request.data.len())
        {
            return Err(ErrorInfo::flash_range_invalid(
                request.address,
                request.data.len() as u64,
                format!(
                    "bin 写入区间 0x{:08X}..0x{:X} 超出目标 Flash 0x{:08X}..0x{:08X}",
                    request.address,
                    u64::from(request.address) + request.data.len() as u64,
                    self.config.target.flash_base,
                    self.config.target.flash_end()
                ),
            ));
        }

        // 采用 `monitor program <file> [addr] verify`（OpenOCD GDB Server 原生 qRcmd 命令），
        // 无需杀掉并重启 GDB Server、无端口重绑定与孤儿进程风险。
        // 语法来自 OpenOCD `src/flash/startup.tcl` `proc program {filename args}`：
        //   program <filename> [address] [preverify] [verify] [reset] [exit]
        // 注意：绝不能带 `exit`（否则 OpenOCD 会在 monitor 内 shutdown 退出），此处显式传 verify 做二次校验。
        let abs_path = fs::canonicalize(&request.file_path)
            .unwrap_or_else(|_| PathBuf::from(&request.file_path));
        if !abs_path.is_file() {
            return Err(ErrorInfo::invalid_argument(format!(
                "固件文件不存在：{}",
                request.file_path
            )));
        }
        let path_str = abs_path
            .to_string_lossy()
            .replace('\\', "/")
            .replace('"', "");
        let cmd = match request.format {
            FirmwareFormat::Bin => {
                format!("program \"{path_str}\" 0x{:08X} verify", request.address)
            }
            FirmwareFormat::Elf | FirmwareFormat::Hex => format!("program \"{path_str}\" verify"),
        };

        let output = match self.monitor_checked(&cmd, "program") {
            Ok(out) => out,
            Err(err) => {
                // 失败时保持会话一致：尝试停机目标并保留底层 RSP 连接（不伪造成功）
                let _ = self.session.session.halt();
                return Err(ErrorInfo::flash_verify_failed(format!(
                    "OpenOCD monitor program 执行失败：{}（原始信息：{}）",
                    err.message, err.next_action
                )));
            }
        };
        Self::check_flash_monitor_output(&output, "program").inspect_err(|_| {
            let _ = self.session.session.halt();
        })?;

        // OpenOCD `program verify` 成功时输出 `** Verified OK **`（或 preverify 命中 `**Verified OK - No flashing**`）。
        let lower = output.to_ascii_lowercase();
        let verified_ok = lower.contains("verified ok") || lower.contains("verifiedok");
        if !verified_ok {
            let _ = self.session.session.halt();
            return Err(ErrorInfo::flash_verify_failed(format!(
                "OpenOCD monitor program 未输出 Verified OK 确认标记，拒绝假装烧录成功。实际输出：{}",
                output.trim()
            )));
        }

        let stop = self.session.session.halt().map_err(|halt_err| {
            ErrorInfo::flash_verify_failed(format!(
                "OpenOCD 烧录后恢复停机状态失败：{}（烧录输出：{}）",
                halt_err.message,
                output.trim()
            ))
        })?;
        let _ = stop;
        let mut warnings = self.warnings.clone();
        warnings.push(
            "OpenOCD 已通过 GDB RSP `monitor program ... verify` 烧录并收到 Verified OK".to_owned(),
        );
        Ok(FlashProgramResult {
            bytes_written: request.data.len(),
            verified: true,
            target_address: request.address,
            warnings,
        })
    }

    fn flash_erase(&mut self, address: u32, length: u32) -> Result<(), ErrorInfo> {
        self.ensure_alive()?;
        if !openocd_flash_program_capable(&self.config) {
            return Err(self.flash_target_cfg_error());
        }
        if length == 0 {
            return Err(ErrorInfo::invalid_argument("erase 长度必须大于 0"));
        }
        if !self.config.target.contains_flash(address, length as usize) {
            return Err(ErrorInfo::flash_range_invalid(
                address,
                u64::from(length),
                format!(
                    "擦除区间 0x{address:08X} 长度 0x{length:X} 超出目标 Flash 0x{:08X}..0x{:08X}",
                    self.config.target.flash_base,
                    self.config.target.flash_end()
                ),
            ));
        }
        // OpenOCD `flash erase_address address length` 按地址自动匹配 flash bank，无需猜 bank 编号。
        let cmd = format!("flash erase_address 0x{address:08X} 0x{length:X}");
        let output = self.monitor_checked(&cmd, "flash erase_address")?;
        Self::check_flash_monitor_output(&output, "flash erase_address")?;
        let _ = self.session.session.reset()?;
        Ok(())
    }

    fn chip_erase(&mut self) -> Result<(), ErrorInfo> {
        self.ensure_alive()?;
        if !openocd_flash_program_capable(&self.config) {
            return Err(self.flash_target_cfg_error());
        }
        // 核对 OpenOCD 源码 src/flash/nor/tcl.c：上游并无 `flash erase_chip` 子命令，
        // 标准芯片擦除为 `flash erase_sector <bank> 0 last`（bank 0）。
        match self.monitor_checked("flash erase_sector 0 0 last", "flash erase_sector") {
            Ok(out) => {
                Self::check_flash_monitor_output(&out, "flash erase_sector")?;
            }
            Err(err) => {
                // 若 bank 编号非 0 或驱动不支持按扇区号擦，退回整片 Flash 地址范围擦除。
                let fallback = format!(
                    "flash erase_address 0x{:08X} 0x{:X}",
                    self.config.target.flash_base, self.config.target.flash_size
                );
                let out = self
                    .monitor_checked(&fallback, "flash erase_address")
                    .map_err(|e2| {
                        let _ = self.session.session.halt();
                        ErrorInfo::flash_verify_failed(format!(
                            "OpenOCD 全片擦除失败（erase_sector: {}；erase_address 兜底: {}）",
                            err.message, e2.message
                        ))
                    })?;
                Self::check_flash_monitor_output(&out, "flash erase_address")?;
            }
        }
        self.session.session.reset()?;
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
