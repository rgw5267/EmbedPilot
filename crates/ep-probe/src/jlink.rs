//! `JLinkGdbServerBackend`: SEGGER J-Link via official `JLinkGDBServerCL.exe`
//! and GDB RSP over loopback TCP.
//!
//! ## Driver policy (M1 dual-backend decision)
//! This backend intentionally keeps the official SEGGER USB driver and never
//! switches to WinUSB, never runs Zadig or pnputil, and never touches driver
//! bindings. Flash programming / erase follow a coordinated hand-off:
//! pause and stop the GDB Server -> run official `JLink.exe` with a generated
//! Commander script (`loadfile`/`verify`/reset/go/exit or `erase`) -> validate
//! the output strictly (never claim success without confirmation) -> respawn
//! `JLinkGDBServerCL.exe` on a fresh loopback port and re-attach, which bumps
//! the session `stop_id`.

use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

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
    allocate_loopback_port, GdbServerLauncher, LaunchedGdbServer, ServerFlavor, ServerSpec,
    SupervisedGdbServerLauncher, DEFAULT_READY_TIMEOUT,
};
use crate::tools::{find_jlink_exe, find_jlink_gdb_server};

/// Default SWD clock requested from J-Link GDB Server (kHz).
pub const DEFAULT_JLINK_SWD_KHZ: u32 = 4000;

static JLINK_EXEC_SEQ: AtomicU64 = AtomicU64::new(0);

/// Configuration for [`JLinkGdbServerBackend`].
pub struct JLinkConfig {
    pub target: TargetInfo,
    pub swd_khz: u32,
    pub attach_only: bool,
    /// Explicit path or `None` to auto-discover (`EMBEDPILOT_JLINK_GDB_SERVER` -> PATH -> common dirs).
    pub gdb_server_path: Option<PathBuf>,
    /// Explicit `JLink.exe` path or `None` to auto-discover.
    pub jlink_exe_path: Option<PathBuf>,
    pub log_dir: PathBuf,
    pub ready_timeout: Duration,
    pub rsp_timeout: Duration,
    /// Only declare `swo_itm` capability when explicitly configured.
    pub declare_swo_itm: bool,
    pub launcher: Option<Arc<dyn GdbServerLauncher>>,
    pub flash_executor: Option<Arc<dyn JLinkFlashExecutor>>,
}

impl Clone for JLinkConfig {
    fn clone(&self) -> Self {
        Self {
            target: self.target.clone(),
            swd_khz: self.swd_khz,
            attach_only: self.attach_only,
            gdb_server_path: self.gdb_server_path.clone(),
            jlink_exe_path: self.jlink_exe_path.clone(),
            log_dir: self.log_dir.clone(),
            ready_timeout: self.ready_timeout,
            rsp_timeout: self.rsp_timeout,
            declare_swo_itm: self.declare_swo_itm,
            launcher: self.launcher.clone(),
            flash_executor: self.flash_executor.clone(),
        }
    }
}

impl std::fmt::Debug for JLinkConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JLinkConfig")
            .field("target", &self.target)
            .field("swd_khz", &self.swd_khz)
            .field("attach_only", &self.attach_only)
            .field("gdb_server_path", &self.gdb_server_path)
            .field("jlink_exe_path", &self.jlink_exe_path)
            .field("log_dir", &self.log_dir)
            .field("ready_timeout", &self.ready_timeout)
            .field("rsp_timeout", &self.rsp_timeout)
            .field("declare_swo_itm", &self.declare_swo_itm)
            .finish()
    }
}

impl Default for JLinkConfig {
    fn default() -> Self {
        Self {
            target: TargetInfo::gd32f303ve(),
            swd_khz: DEFAULT_JLINK_SWD_KHZ,
            attach_only: false,
            gdb_server_path: None,
            jlink_exe_path: None,
            log_dir: default_log_dir("jlink"),
            ready_timeout: DEFAULT_READY_TIMEOUT,
            rsp_timeout: crate::gdbrsp::DEFAULT_RSP_TIMEOUT,
            declare_swo_itm: false,
            launcher: None,
            flash_executor: None,
        }
    }
}

fn default_log_dir(tool: &str) -> PathBuf {
    std::env::temp_dir()
        .join("embedpilot")
        .join("logs")
        .join(tool)
}

/// Result of invoking an external J-Link Commander / script executor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JLinkExecOutcome {
    pub exit_code: Option<i32>,
    pub output: String,
    pub log_path: PathBuf,
    pub script_path: PathBuf,
}

/// Injectable executor for J-Link Commander batch scripts (mockable in unit tests).
pub trait JLinkFlashExecutor: Send + Sync {
    #[allow(clippy::too_many_arguments)]
    fn execute(
        &self,
        jlink_exe: &Path,
        script_contents: &str,
        log_dir: &Path,
        label: &str,
        timeout: Duration,
    ) -> Result<JLinkExecOutcome, ErrorInfo>;
}

/// Default executor that runs the official `JLink.exe -CommanderScript ...`.
#[derive(Debug, Default)]
pub struct ProcessJLinkFlashExecutor;

impl JLinkFlashExecutor for ProcessJLinkFlashExecutor {
    fn execute(
        &self,
        jlink_exe: &Path,
        script_contents: &str,
        log_dir: &Path,
        label: &str,
        timeout: Duration,
    ) -> Result<JLinkExecOutcome, ErrorInfo> {
        fs::create_dir_all(log_dir).map_err(|err| {
            ErrorInfo::new(
                codes::TOOL_NOT_FOUND,
                ErrorCategory::Probe,
                format!("无法创建 J-Link 日志目录 {}：{err}", log_dir.display()),
            )
            .next_action("检查临时目录写权限")
        })?;
        let seq = JLINK_EXEC_SEQ.fetch_add(1, Ordering::Relaxed);
        let script_path = log_dir.join(format!("jlink-{label}-{}-{seq}.jlink", std::process::id()));
        let log_path = log_dir.join(format!("jlink-{label}-{}-{seq}.log", std::process::id()));
        fs::write(&script_path, script_contents).map_err(|err| {
            ErrorInfo::new(
                codes::INTERNAL_ERROR,
                ErrorCategory::Probe,
                format!("无法写入 J-Link 脚本 {}：{err}", script_path.display()),
            )
        })?;
        let log_file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
            .map_err(|err| {
                ErrorInfo::new(
                    codes::INTERNAL_ERROR,
                    ErrorCategory::Probe,
                    format!("无法创建 J-Link 日志 {}：{err}", log_path.display()),
                )
            })?;
        let log_clone = log_file.try_clone().map_err(|err| {
            ErrorInfo::new(
                codes::INTERNAL_ERROR,
                ErrorCategory::Probe,
                format!("无法复制 J-Link 日志句柄：{err}"),
            )
        })?;

        let mut command = Command::new(jlink_exe);
        command
            .args([
                "-CommanderScript",
                &script_path.to_string_lossy(),
                "-ExitOnError",
                "1",
                "-AutoConnect",
                "1",
                "-NoGui",
                "1",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::from(log_clone))
            .stderr(Stdio::from(log_file));
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        let mut child = command.spawn().map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                ErrorInfo::tool_not_found(
                    &jlink_exe.display().to_string(),
                    "安装 SEGGER J-Link Software and Documentation Pack 或设置 EMBEDPILOT_JLINK_EXE",
                )
            } else {
                ErrorInfo::new(
                    codes::GDB_SERVER_EXITED,
                    ErrorCategory::Probe,
                    format!("无法启动 JLink.exe {}：{err}", jlink_exe.display()),
                )
            }
        })?;

        let deadline = Instant::now() + timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(ErrorInfo::timeout(format!(
                            "JLink.exe 执行 `{label}` 超时（{} ms，log={}）",
                            timeout.as_millis(),
                            log_path.display()
                        )));
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(err) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(ErrorInfo::new(
                        codes::GDB_SERVER_EXITED,
                        ErrorCategory::Probe,
                        format!("等待 JLink.exe 失败：{err}"),
                    ));
                }
            }
        };
        let output = fs::read_to_string(&log_path).unwrap_or_default();
        Ok(JLinkExecOutcome {
            exit_code: status.code(),
            output,
            log_path,
            script_path,
        })
    }
}

/// Capabilities reported by [`JLinkGdbServerBackend`]. Values that cannot be
/// measured over the GDB RSP link (VTref, USB link speed) stay `None` instead
/// of fabricating numbers; `swo_itm` stays `false` unless explicitly enabled.
pub fn jlink_gdb_capabilities(config: &JLinkConfig) -> ProbeCapabilities {
    ProbeCapabilities {
        trace: TraceCapability {
            swo_itm: config.declare_swo_itm,
            rtt_hostside: true,
            etm_stream: false,
            etb_mtb: false,
            max_swo_hz: if config.declare_swo_itm { 2_000_000 } else { 0 },
        },
        swd: true,
        jtag: false,
        halt_resume: true,
        memory_access: true,
        core_registers: true,
        hardware_breakpoints: 6,
        flash_program: true,
        swd_frequency_hz: if config.swd_khz > 0 {
            Some(config.swd_khz.saturating_mul(1000))
        } else {
            None
        },
        vtref_mv: None,
        usb_speed: None,
    }
}

/// Parse a J-Link USB serial string (`000069745445`) into the decimal integer
/// expected by `JLinkGDBServerCL.exe -USB <decimal-sn>`.
///
/// SEGGER V8.46 `JLinkGDBServerCL.exe` rejects `-SelectEmuBySN` and expects
/// `-USB <decimal integer>`. Leading zeros are stripped; non-numeric serial
/// strings return a clear usage error instead of passing an invalid argument.
pub fn parse_jlink_usb_serial(serial: &str) -> Result<u64, ErrorInfo> {
    let trimmed = serial.trim();
    if trimmed.is_empty() {
        return Err(ErrorInfo::invalid_argument_with_next(
            "J-Link GDB Server 序列号为空，无法转换为 `-USB` 参数",
            "使用 `--probe jlink:<十进制SN>`（如 `jlink:000069745445`），或省略 --probe 让 J-Link 自动选择默认探针",
        ));
    }
    if !trimmed.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(ErrorInfo::invalid_argument_with_next(
            format!("J-Link GDB Server `-USB` 仅接受十进制数字序列号，无法转换 `{trimmed}`"),
            "使用 `--probe jlink:<十进制SN>`（去掉前导零，如 `000069745445` → `-USB 69745445`）；JLinkGDBServerCL.exe 不支持 `-SelectEmuBySN`，非数字序列号请省略 --probe",
        ));
    }
    let stripped = trimmed.trim_start_matches('0');
    let digits = if stripped.is_empty() { "0" } else { stripped };
    digits.parse::<u64>().map_err(|_| {
        ErrorInfo::invalid_argument_with_next(
            format!("J-Link USB 序列号 `{trimmed}` 超出 u64 范围"),
            "检查 `--probe` 中 J-Link 序列号是否为合法十进制数字",
        )
    })
}

/// Build `JLinkGDBServerCL.exe` command-line arguments.
///
/// The server is always restricted to `127.0.0.1` via `-localhostonly` and a
/// dynamically allocated loopback port. When a serial is given it is passed as
/// `-USB <decimal-sn>` (verified against SEGGER V8.46 strings); the SEGGER
/// GDB server does not recognize `-SelectEmuBySN` (that command is kept only
/// for `JLink.exe` Commander scripts). `-timeout <ms>` sets the GDB server's
/// target connection timeout (default in SEGGER is 0 ms = infinite).
pub fn build_gdb_server_args(
    target_part: &str,
    swd_khz: u32,
    port: u16,
    serial: Option<&str>,
    attach_only: bool,
    connect_timeout: Option<Duration>,
) -> Result<Vec<String>, ErrorInfo> {
    let mut args = vec![
        "-device".to_owned(),
        target_part.to_owned(),
        "-if".to_owned(),
        "SWD".to_owned(),
        "-speed".to_owned(),
        swd_khz.to_string(),
        "-port".to_owned(),
        port.to_string(),
        "-nogui".to_owned(),
        "-silent".to_owned(),
        "-localhostonly".to_owned(),
    ];
    if let Some(timeout) = connect_timeout {
        let ms = timeout.as_millis().max(1);
        args.push("-timeout".to_owned());
        args.push(ms.to_string());
    }
    if let Some(sn) = serial.filter(|sn| !sn.trim().is_empty()) {
        let usb_sn = parse_jlink_usb_serial(sn)?;
        args.push("-USB".to_owned());
        args.push(usb_sn.to_string());
    }
    if attach_only {
        // Never reset or erase flash when connecting in attach-only mode.
        args.push("-noreset".to_owned());
    }
    Ok(args)
}

/// Build the J-Link Commander batch script for flashing.
pub fn build_flash_script(
    target_part: &str,
    swd_khz: u32,
    serial: Option<&str>,
    file: &str,
    format: FirmwareFormat,
    address: u32,
) -> String {
    let mut lines = vec![
        format!("device {target_part}"),
        "si SWD".to_owned(),
        format!("speed {swd_khz}"),
    ];
    if let Some(sn) = serial.filter(|sn| !sn.trim().is_empty()) {
        lines.push(format!("SelectEmuBySN {}", sn.trim()));
    }
    let escaped = file.replace('\\', "/");
    match format {
        FirmwareFormat::Elf => {
            lines.push(format!("loadfile \"{escaped}\""));
            lines.push(format!("verify \"{escaped}\""));
        }
        FirmwareFormat::Bin | FirmwareFormat::Hex => {
            lines.push(format!("loadfile \"{escaped}\" 0x{address:08X}"));
            lines.push(format!("verify \"{escaped}\" 0x{address:08X}"));
        }
    }
    lines.push("r".to_owned());
    lines.push("g".to_owned());
    lines.push("exit".to_owned());
    lines.join("\n") + "\n"
}

/// Build the J-Link Commander batch script for range erase or chip erase.
pub fn build_erase_script(
    target_part: &str,
    swd_khz: u32,
    serial: Option<&str>,
    address: Option<u32>,
    length: Option<u32>,
) -> String {
    let mut lines = vec![
        format!("device {target_part}"),
        "si SWD".to_owned(),
        format!("speed {swd_khz}"),
    ];
    if let Some(sn) = serial.filter(|sn| !sn.trim().is_empty()) {
        lines.push(format!("SelectEmuBySN {}", sn.trim()));
    }
    match (address, length) {
        (Some(addr), Some(len)) => {
            let end = u64::from(addr)
                .saturating_add(u64::from(len))
                .saturating_sub(1)
                .min(u64::from(u32::MAX)) as u32;
            lines.push(format!("erase 0x{addr:08X} 0x{end:08X}"));
        }
        _ => lines.push("erase".to_owned()),
    }
    lines.push("exit".to_owned());
    lines.join("\n") + "\n"
}

/// Strictly validate J-Link Commander output. Returns `Err` when the exit code
/// is non-zero, error lines are present, or success cannot be positively
/// confirmed from the output.
pub fn validate_jlink_outcome(outcome: &JLinkExecOutcome, label: &str) -> Result<(), ErrorInfo> {
    let output_lower = outcome.output.to_ascii_lowercase();
    let bad_line = outcome.output.lines().any(|line| {
        let line = line.trim().to_ascii_lowercase();
        line.starts_with("error")
            || line.contains("error:")
            || line.contains("failed")
            || line.contains("could not")
            || line.contains("cannot ")
            || line.contains("can not ")
    });
    let success_marker = output_lower.contains("o.k.")
        || output_lower.contains("script processing completed")
        || output_lower.contains("verify successful")
        || output_lower.contains("verifying flash memory - successfully verified");
    if outcome.exit_code == Some(0) && !bad_line && success_marker {
        return Ok(());
    }
    let snippet: String = outcome
        .output
        .lines()
        .rev()
        .take(8)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join(" | ");
    Err(ErrorInfo::flash_verify_failed(format!(
        "无法确认 JLink.exe `{label}` 成功（exit_code={:?}, log={}, output_tail={}）",
        outcome.exit_code,
        outcome.log_path.display(),
        snippet
    )))
}

/// 单次 SWD 降速尝试记录。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SwdSpeedAttempt {
    pub speed_khz: u32,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
}

/// 生成严格递减的 SWD 候选速度序列：`[requested_khz, 1000, 400]` 去重且只保留严格低于上一项的速度。
pub fn swd_speed_candidates(requested_khz: u32) -> Vec<u32> {
    if requested_khz == 0 {
        return Vec::new();
    }
    // 显式请求低于 1000 kHz（如 800）时不再往下试探其他档，只尝试请求速度本身。
    if requested_khz < 1000 {
        return vec![requested_khz];
    }
    let mut out: Vec<u32> = Vec::new();
    for candidate in [requested_khz, 1000, 400] {
        if candidate == 0 {
            continue;
        }
        let prev_ok = out.last().map(|prev| candidate < *prev).unwrap_or(true);
        if prev_ok {
            out.push(candidate);
        }
    }
    out
}

/// 判断连接错误是否属于目标侧（SWD/供电/时序相关）连接失败或超时；
/// USB 假死、探针未找到、驱动不匹配、参数与安全错误一律返回 false（不做盲目降速重试）。
pub fn is_swd_target_connect_failure(err: &ErrorInfo) -> bool {
    if matches!(
        err.code.as_str(),
        codes::PROBE_CONNECT_TIMEOUT
            | codes::PROBE_NOT_FOUND
            | codes::DRIVER_MISMATCH
            | codes::INVALID_ARGUMENT
            | codes::SAFETY_DENIED
            | codes::CONFIRMATION_REQUIRED
            | codes::TOOL_NOT_FOUND
            | codes::PROBE_BUSY
    ) {
        return false;
    }
    if err.code == codes::TARGET_CONNECT_TIMEOUT {
        return true;
    }
    if err.details.get("connect_stage").and_then(|v| v.as_str()) == Some("target") {
        return true;
    }
    let lower = err.message.to_ascii_lowercase();
    lower.contains("阶段 = 连接目标板")
        || lower.contains("target connection failed")
        || lower.contains("connecting to target failed")
        || lower.contains("could not connect to target")
        || (lower.contains("swd")
            && (lower.contains("no target")
                || lower.contains("cannot connect")
                || lower.contains("failed to connect")))
}

fn attach_swd_negotiation_details(
    err: ErrorInfo,
    requested: u32,
    attempts: &[SwdSpeedAttempt],
) -> ErrorInfo {
    err.with_detail("swd_speed_khz_requested", requested)
        .with_detail("swd_speed_khz_actual", serde_json::Value::Null)
        .with_detail("swd_speed_attempts", attempts)
}

/// J-Link GDB Server session backend.
pub struct JLinkGdbServerBackend {
    config: JLinkConfig,
    session: GdbServerSession,
    /// Serial explicitly selected by the caller (`--probe jlink:<SN>`), used
    /// for `JLinkGDBServerCL.exe -USB` and Commander `SelectEmuBySN`.
    selector_serial: Option<String>,
    probe_serial: Option<String>,
    connected: bool,
    extra_warnings: Vec<String>,
    swd_requested_khz: Option<u32>,
    swd_actual_khz: Option<u32>,
    swd_attempts: Vec<SwdSpeedAttempt>,
}

impl JLinkGdbServerBackend {
    pub fn new(config: JLinkConfig) -> Self {
        let target = config.target.clone();
        let timeout = config.rsp_timeout;
        Self {
            config,
            session: GdbServerSession::new(
                target,
                timeout,
                crate::gdb_backend::GdbServerFlavor::JLink,
            ),
            selector_serial: None,
            probe_serial: None,
            connected: false,
            extra_warnings: Vec::new(),
            swd_requested_khz: None,
            swd_actual_khz: None,
            swd_attempts: Vec::new(),
        }
    }

    fn resolve_gdb_server(&self) -> Result<PathBuf, ErrorInfo> {
        if let Some(path) = &self.config.gdb_server_path {
            if path.is_file() {
                return Ok(path.clone());
            }
            return Err(ErrorInfo::tool_not_found(
                &path.display().to_string(),
                "检查配置的 JLinkGDBServerCL.exe 路径，或取消自定义路径让其按 EMBEDPILOT_JLINK_GDB_SERVER -> PATH -> 常见安装目录自动查找",
            ));
        }
        if self.config.launcher.is_some() {
            return Ok(PathBuf::from("JLinkGDBServerCL.exe"));
        }
        let lookup = find_jlink_gdb_server();
        lookup.path.map(PathBuf::from).ok_or_else(|| {
            ErrorInfo::tool_not_found(
                &lookup.name,
                if lookup.install_hint.is_empty() {
                    "安装 SEGGER J-Link Software and Documentation Pack 或设置 EMBEDPILOT_JLINK_GDB_SERVER"
                } else {
                    &lookup.install_hint
                },
            )
        })
    }

    fn resolve_jlink_exe(&self) -> Result<PathBuf, ErrorInfo> {
        if let Some(path) = &self.config.jlink_exe_path {
            if path.is_file() {
                return Ok(path.clone());
            }
            return Err(ErrorInfo::tool_not_found(
                &path.display().to_string(),
                "检查配置的 JLink.exe 路径，或设置 EMBEDPILOT_JLINK_EXE",
            ));
        }
        if self.config.flash_executor.is_some() {
            return Ok(PathBuf::from("JLink.exe"));
        }
        let lookup = find_jlink_exe();
        lookup.path.map(PathBuf::from).ok_or_else(|| {
            ErrorInfo::tool_not_found(
                &lookup.name,
                if lookup.install_hint.is_empty() {
                    "安装 SEGGER J-Link Software and Documentation Pack 或设置 EMBEDPILOT_JLINK_EXE"
                } else {
                    &lookup.install_hint
                },
            )
        })
    }

    fn launch_server(
        &mut self,
        mode: ConnectMode,
        attach_only_flag: bool,
    ) -> Result<ConnectInfo, ErrorInfo> {
        let speed = self.config.swd_khz;
        self.launch_server_at_speed(mode, attach_only_flag, speed)
    }

    fn launch_server_at_speed(
        &mut self,
        mode: ConnectMode,
        attach_only_flag: bool,
        swd_khz: u32,
    ) -> Result<ConnectInfo, ErrorInfo> {
        let total_budget = self.config.rsp_timeout;
        if total_budget.is_zero() {
            return Err(ErrorInfo::timeout(
                "J-Link GDB Server 连接超时为 0 ms（剩余时间预算耗尽）",
            ));
        }
        let ready_budget = if self.config.ready_timeout.is_zero() {
            total_budget
        } else {
            self.config.ready_timeout.min(total_budget)
        };
        let launch_start = Instant::now();
        let program = self.resolve_gdb_server()?;
        let port = allocate_loopback_port()?;
        let args = build_gdb_server_args(
            &self.config.target.part,
            swd_khz,
            port,
            self.selector_serial.as_deref(),
            attach_only_flag,
            Some(ready_budget),
        )?;
        let mut spec = ServerSpec::new(
            program,
            port,
            self.config.log_dir.clone(),
            "jlink-gdbserver",
        );
        spec.flavor = ServerFlavor::JLinkGdbServer;
        spec.args = args;
        spec.ready_timeout = ready_budget;
        let launcher: Arc<dyn GdbServerLauncher> = self
            .config
            .launcher
            .clone()
            .unwrap_or_else(|| Arc::new(SupervisedGdbServerLauncher));
        let launched = launcher.launch(&spec, total_budget)?;
        let remaining_rsp = total_budget
            .saturating_sub(launch_start.elapsed())
            .max(Duration::from_millis(1));
        self.session.session.set_timeout(remaining_rsp);
        self.session.server = Some(launched.server);
        match self.session.session.attach_client(launched.client, mode) {
            Ok(info) => {
                // Restore the session default timeout after the bounded connect
                // handshake; subsequent commands use this session timeout.
                self.session.session.set_timeout(self.config.rsp_timeout);
                self.connected = true;
                self.probe_serial
                    .get_or_insert_with(|| format!("JLINK-{}", self.config.target.part));
                Ok(info)
            }
            Err(mut err) => {
                self.session.disconnect_all();
                self.connected = false;
                err.details.insert(
                    "connect_stage".to_owned(),
                    serde_json::Value::String("target".to_owned()),
                );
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

    fn execute_commander(
        &mut self,
        jlink_exe: &Path,
        script: &str,
        label: &str,
    ) -> Result<JLinkExecOutcome, ErrorInfo> {
        let executor: Arc<dyn JLinkFlashExecutor> = self
            .config
            .flash_executor
            .clone()
            .unwrap_or_else(|| Arc::new(ProcessJLinkFlashExecutor));
        let timeout = self.config.rsp_timeout.max(Duration::from_secs(20));
        executor.execute(jlink_exe, script, &self.config.log_dir, label, timeout)
    }

    fn pause_session_for_flash(&mut self) {
        self.session.session.detach_client();
        self.session.stop_server();
        self.connected = false;
    }

    fn restore_after_flash(&mut self) -> Result<(), ErrorInfo> {
        // After a flash/erase script the target was reset/booted; reattach the
        // GDB server in reset-and-halt mode so the session stays observable
        // and `stop_id` advances.
        self.launch_server(ConnectMode::ResetAndHalt, false)?;
        Ok(())
    }
}

impl Drop for JLinkGdbServerBackend {
    fn drop(&mut self) {
        self.session.disconnect_all();
    }
}

impl ProbeBackend for JLinkGdbServerBackend {
    fn backend_name(&self) -> &str {
        "JLinkGdbServerBackend"
    }

    fn probe_serial(&self) -> Option<&str> {
        self.probe_serial.as_deref()
    }

    fn capabilities(&self) -> ProbeCapabilities {
        jlink_gdb_capabilities(&self.config)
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
        let mode = if self.config.attach_only {
            ConnectMode::AttachOnly
        } else {
            ConnectMode::ResetAndHalt
        };
        let requested = self.config.swd_khz.max(1);
        let candidates = swd_speed_candidates(requested);
        let budget_total = self.config.rsp_timeout;
        if budget_total.is_zero() {
            let err = ErrorInfo::timeout("J-Link GDB Server 连接超时为 0 ms（剩余时间预算耗尽）");
            return Err(attach_swd_negotiation_details(err, requested, &[]));
        }
        let start = Instant::now();
        let base_ready = self.config.ready_timeout.max(Duration::from_millis(1));
        let mut attempts: Vec<SwdSpeedAttempt> = Vec::new();
        let mut last_err: Option<ErrorInfo> = None;

        self.extra_warnings.clear();
        self.swd_requested_khz = Some(requested);
        self.swd_actual_khz = None;
        self.swd_attempts.clear();

        for (idx, speed) in candidates.iter().enumerate() {
            // 首次尝试完全沿用原始超时配置（与未启用降速时一致）；
            // 只有发生目标侧失败进入重试后，才按剩余总预算均分给剩余候选档位。
            let (attempt_rsp, attempt_ready) = if idx == 0 {
                (budget_total, base_ready)
            } else {
                let Some(remaining) = budget_total.checked_sub(start.elapsed()) else {
                    break;
                };
                if remaining.is_zero() {
                    break;
                }
                let remaining_slots = (candidates.len() - idx).max(1) as u32;
                let rsp = (remaining / remaining_slots)
                    .min(remaining)
                    .max(Duration::from_millis(1));
                (rsp, base_ready.min(rsp))
            };
            let prev_rsp = self.config.rsp_timeout;
            let prev_ready = self.config.ready_timeout;
            self.config.rsp_timeout = attempt_rsp;
            self.config.ready_timeout = attempt_ready;

            let res = self.launch_server_at_speed(mode, self.config.attach_only, *speed);
            self.config.rsp_timeout = prev_rsp;
            self.config.ready_timeout = prev_ready;

            match res {
                Ok(info) => {
                    self.config.swd_khz = *speed;
                    self.swd_actual_khz = Some(*speed);
                    attempts.push(SwdSpeedAttempt {
                        speed_khz: *speed,
                        ok: true,
                        error_code: None,
                    });
                    self.swd_attempts = attempts.clone();
                    if *speed < requested {
                        self.extra_warnings.push(format!(
                            "SWD 初始连接已自动从 {requested} kHz 降速至 {speed} kHz（目标线长/信号质量自适应）"
                        ));
                    }
                    return Ok(info);
                }
                Err(err) => {
                    self.session.disconnect_all();
                    self.connected = false;
                    let should_retry = is_swd_target_connect_failure(&err);
                    let code = err.code.clone();
                    attempts.push(SwdSpeedAttempt {
                        speed_khz: *speed,
                        ok: false,
                        error_code: Some(code),
                    });
                    last_err = Some(err);
                    if !should_retry {
                        break;
                    }
                }
            }
        }

        let err =
            last_err.unwrap_or_else(|| ErrorInfo::timeout("J-Link GDB Server 降速连接总预算耗尽"));
        self.swd_attempts = attempts.clone();
        Err(attach_swd_negotiation_details(err, requested, &attempts))
    }

    fn disconnect(&mut self) -> Result<(), ErrorInfo> {
        self.pause_session_for_flash();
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

    fn set_swd_khz(&mut self, swd_khz: u32) {
        if swd_khz > 0 {
            self.config.swd_khz = swd_khz;
        }
    }

    fn backend_warnings(&self) -> Vec<String> {
        let mut out = self.extra_warnings.clone();
        for w in self.session.session.reset_warnings() {
            if !out.contains(w) {
                out.push(w.clone());
            }
        }
        out
    }

    fn swd_negotiation_info(&self) -> Option<(u32, u32, Vec<serde_json::Value>)> {
        self.swd_requested_khz.map(|req| {
            let actual = self.swd_actual_khz.unwrap_or(req);
            let attempts = serde_json::to_value(&self.swd_attempts)
                .ok()
                .and_then(|v| v.as_array().cloned())
                .unwrap_or_default();
            (req, actual, attempts)
        })
    }

    fn set_timeout(&mut self, timeout: Duration) {
        self.config.rsp_timeout = timeout;
        self.config.ready_timeout = timeout;
        self.session.session.set_timeout(timeout);
    }

    fn probe_open(&mut self, timeout: Duration) -> Result<String, ErrorInfo> {
        if timeout.is_zero() {
            return Err(ErrorInfo::timeout(
                "doctor --probe-open 超时：剩余时间预算为 0 ms",
            ));
        }
        let program = self.resolve_gdb_server()?;
        let program_display = program.display().to_string();
        let port = allocate_loopback_port()?;
        let args = build_gdb_server_args(
            &self.config.target.part,
            self.config.swd_khz,
            port,
            self.selector_serial.as_deref(),
            true,
            Some(timeout),
        )?;
        let mut spec = ServerSpec::new(
            program,
            port,
            self.config.log_dir.clone(),
            "jlink-gdbserver-probe",
        );
        spec.flavor = ServerFlavor::JLinkGdbServer;
        spec.args = args;
        spec.ready_timeout = timeout;
        let launcher: Arc<dyn GdbServerLauncher> = self
            .config
            .launcher
            .clone()
            .unwrap_or_else(|| Arc::new(SupervisedGdbServerLauncher));
        let LaunchedGdbServer { mut server, client } = launcher.launch(&spec, timeout)?;
        let log_path = server.log_path();
        let pid = server.pid();
        drop(client);
        // Unconditionally terminate the probe child tree so doctor never leaks
        // a JLinkGDBServerCL.exe process.
        server.stop();
        Ok(format!(
            "JLinkGDBServerCL.exe 独立子进程启动探测成功（program={program_display}, pid={pid}, port={port}, 硬超时={} ms, log={}）；子进程已强制清理，未创建会话/租约，未执行烧录或复位",
            timeout.as_millis(),
            log_path.display()
        ))
    }

    fn flash_program(
        &mut self,
        request: &FlashProgramRequest,
    ) -> Result<FlashProgramResult, ErrorInfo> {
        self.ensure_alive()?;
        if !Path::new(&request.file_path).is_file() && self.config.flash_executor.is_none() {
            return Err(ErrorInfo::invalid_argument(format!(
                "固件文件不存在：{}",
                request.file_path
            )));
        }
        let jlink_exe = self.resolve_jlink_exe()?;
        let script = build_flash_script(
            &self.config.target.part,
            self.config.swd_khz,
            self.selector_serial.as_deref(),
            &request.file_path,
            request.format,
            request.address,
        );
        self.pause_session_for_flash();
        let outcome = self.execute_commander(&jlink_exe, &script, "flash");
        let validation = match &outcome {
            Ok(out) => validate_jlink_outcome(out, "flash"),
            Err(err) => Err(err.clone()),
        };
        if let Err(err) = validation {
            let _ = self.restore_after_flash();
            return Err(err);
        }
        let outcome = outcome.expect("validated Ok outcome");
        if let Err(err) = self.restore_after_flash() {
            return Err(ErrorInfo::gdb_rsp(format!(
                "J-Link 烧录脚本已完成，但重新拉起 GDB Server 恢复会话失败：{}（烧录日志：{}）",
                err.message,
                outcome.log_path.display()
            )));
        }
        Ok(FlashProgramResult {
            bytes_written: request.data.len(),
            verified: true,
            target_address: request.address,
            warnings: vec![format!(
                "J-Link 烧录日志：{}（脚本：{}）",
                outcome.log_path.display(),
                outcome.script_path.display()
            )],
        })
    }

    fn flash_erase(&mut self, address: u32, length: u32) -> Result<(), ErrorInfo> {
        self.ensure_alive()?;
        if length == 0 {
            return Err(ErrorInfo::invalid_argument("erase 长度必须大于 0"));
        }
        if u64::from(address) + u64::from(length) > u64::from(u32::MAX) + 1 {
            return Err(ErrorInfo::invalid_argument("erase 地址范围溢出"));
        }
        let jlink_exe = self.resolve_jlink_exe()?;
        let script = build_erase_script(
            &self.config.target.part,
            self.config.swd_khz,
            self.selector_serial.as_deref(),
            Some(address),
            Some(length),
        );
        self.pause_session_for_flash();
        let outcome = self.execute_commander(&jlink_exe, &script, "erase");
        let validation = match &outcome {
            Ok(out) => validate_jlink_outcome(out, "erase"),
            Err(err) => Err(err.clone()),
        };
        if let Err(err) = validation {
            let _ = self.restore_after_flash();
            return Err(err);
        }
        if let Err(err) = self.restore_after_flash() {
            return Err(ErrorInfo::gdb_rsp(format!(
                "J-Link 擦除脚本已完成，但恢复 GDB Server 会话失败：{}",
                err.message
            )));
        }
        Ok(())
    }

    fn chip_erase(&mut self) -> Result<(), ErrorInfo> {
        self.ensure_alive()?;
        let jlink_exe = self.resolve_jlink_exe()?;
        let script = build_erase_script(
            &self.config.target.part,
            self.config.swd_khz,
            self.selector_serial.as_deref(),
            None,
            None,
        );
        self.pause_session_for_flash();
        let outcome = self.execute_commander(&jlink_exe, &script, "chip_erase");
        let validation = match &outcome {
            Ok(out) => validate_jlink_outcome(out, "chip_erase"),
            Err(err) => Err(err.clone()),
        };
        if let Err(err) = validation {
            let _ = self.restore_after_flash();
            return Err(err);
        }
        if let Err(err) = self.restore_after_flash() {
            return Err(ErrorInfo::gdb_rsp(format!(
                "J-Link 全片擦除脚本已完成，但恢复 GDB Server 会话失败：{}",
                err.message
            )));
        }
        Ok(())
    }
}

/// Factory registering [`JLinkGdbServerBackend`] under [`BackendKind::JLinkGdbServer`].
#[derive(Clone)]
pub struct JLinkGdbServerFactory {
    config: JLinkConfig,
}

impl Default for JLinkGdbServerFactory {
    fn default() -> Self {
        Self::new()
    }
}

impl JLinkGdbServerFactory {
    pub fn new() -> Self {
        Self {
            config: JLinkConfig::default(),
        }
    }

    pub fn with_config(config: JLinkConfig) -> Self {
        Self { config }
    }
}

impl BackendFactory for JLinkGdbServerFactory {
    fn backend_kind(&self) -> BackendKind {
        BackendKind::JLinkGdbServer
    }

    fn describe_probe(&self) -> ProbeDescriptor {
        ProbeDescriptor {
            kind: BackendKind::JLinkGdbServer,
            backend_name: "jlink-gdb-server".to_owned(),
            implementation: "JLinkGdbServerBackend".to_owned(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            vendor: "SEGGER".to_owned(),
            product: "J-Link GDB Server (official driver, no WinUSB)".to_owned(),
            serial: None,
            transport: "usb-swj-gdb-rsp".to_owned(),
            description: "托管 SEGGER 官方 JLinkGDBServerCL.exe，仅监听 127.0.0.1 + GDB RSP；保留官方驱动、免 WinUSB，不自动切换驱动".to_owned(),
            capabilities: jlink_gdb_capabilities(&self.config),
            target: self.config.target.clone(),
        }
    }

    fn open(&self, selector: &ProbeSelector) -> Result<Box<dyn ProbeBackend>, ErrorInfo> {
        let mut config = self.config.clone();
        if let Some(target_part) = &selector.target_part {
            if !target_part.trim().is_empty() && target_part != &config.target.part {
                config.target.part = target_part.clone();
            }
        }
        let mut backend = JLinkGdbServerBackend::new(config);
        if let Some(raw) = &selector.serial {
            let (_, serial) = crate::routing::split_selector(raw);
            let serial = serial
                .map(|sn| sn.trim().to_owned())
                .filter(|sn| !sn.is_empty());
            if let Some(sn) = &serial {
                // Fail fast on non-numeric J-Link serials instead of passing an
                // invalid `-USB` argument to JLinkGDBServerCL.exe later.
                parse_jlink_usb_serial(sn)?;
            }
            backend.selector_serial = serial.clone();
            backend.probe_serial = serial;
        }
        // Fail fast with a structured TOOL_NOT_FOUND when the tool is missing
        // (skipped when a mock launcher is injected in tests).
        let _ = backend.resolve_gdb_server()?;
        Ok(Box::new(backend))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_test_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "embedpilot-jlink-{tag}-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::create_dir_all(&dir);
        dir
    }

    fn write_fake_gdb_server(dir: &Path, win_body: &str, unix_body: &str) -> PathBuf {
        #[cfg(windows)]
        let _ = unix_body;
        #[cfg(not(windows))]
        let _ = win_body;
        #[cfg(windows)]
        {
            let path = dir.join("FakeJLinkGDBServerCL.cmd");
            fs::write(&path, win_body).unwrap();
            path
        }
        #[cfg(not(windows))]
        {
            use std::os::unix::fs::PermissionsExt;
            let path = dir.join("fake-jlink-gdbserver.sh");
            fs::write(&path, unix_body).unwrap();
            let mut perms = fs::metadata(&path).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&path, perms).unwrap();
            path
        }
    }

    fn backend_with_fake_server(
        dir: &Path,
        script: PathBuf,
        timeout: Duration,
    ) -> JLinkGdbServerBackend {
        let config = JLinkConfig {
            gdb_server_path: Some(script),
            log_dir: dir.join("logs"),
            ready_timeout: timeout,
            rsp_timeout: timeout,
            ..JLinkConfig::default()
        };
        let mut backend = JLinkGdbServerBackend::new(config);
        backend.selector_serial = Some("000069745445".to_owned());
        backend.probe_serial = Some("000069745445".to_owned());
        backend
    }

    #[test]
    fn gdb_server_args_enforce_loopback_usb_decimal_timeout_and_attach_only() {
        let args = build_gdb_server_args(
            "GD32F303VE",
            4000,
            54321,
            Some("000069745445"),
            true,
            Some(Duration::from_millis(2500)),
        )
        .unwrap();
        let joined = args.join(" ");
        assert!(joined.contains("-device GD32F303VE"));
        assert!(joined.contains("-if SWD"));
        assert!(joined.contains("-speed 4000"));
        assert!(joined.contains("-port 54321"));
        assert!(joined.contains("-localhostonly"));
        assert!(joined.contains("-timeout 2500"), "{joined}");
        assert!(joined.contains("-USB 69745445"), "{joined}");
        assert!(!joined.contains("-SelectEmuBySN"), "{joined}");
        assert!(joined.contains("-noreset"));
        assert!(!joined.contains("0.0.0.0"));
    }

    #[test]
    fn normal_connect_omits_noreset_usb_and_timeout_args() {
        let args = build_gdb_server_args("GD32F303VE", 4000, 3333, None, false, None).unwrap();
        assert!(!args.iter().any(|arg| arg == "-noreset"));
        assert!(!args.iter().any(|arg| arg == "-USB"));
        assert!(!args.iter().any(|arg| arg == "-SelectEmuBySN"));
        assert!(!args.iter().any(|arg| arg == "-timeout"));
    }

    #[test]
    fn parse_jlink_usb_serial_strips_leading_zeros_and_rejects_non_numeric() {
        assert_eq!(parse_jlink_usb_serial("000069745445").unwrap(), 69_745_445);
        assert_eq!(parse_jlink_usb_serial("69745445").unwrap(), 69_745_445);
        assert_eq!(
            parse_jlink_usb_serial(" 000069745445 ").unwrap(),
            69_745_445
        );

        let err = parse_jlink_usb_serial("JL-123").unwrap_err();
        assert_eq!(err.code, codes::INVALID_ARGUMENT);
        assert_eq!(err.exit_code().as_i32(), 1);
        assert!(err.message.contains("-USB"), "{}", err.message);
        assert!(err.message.contains("十进制"), "{}", err.message);

        let err = build_gdb_server_args("GD32F303VE", 4000, 3333, Some("JL-123"), false, None)
            .unwrap_err();
        assert_eq!(err.code, codes::INVALID_ARGUMENT);

        // Factory open fails fast with a usage error before launching a process.
        let factory = JLinkGdbServerFactory::new();
        let err = factory
            .open(&ProbeSelector {
                serial: Some("jlink:JL-123".to_owned()),
                target_part: None,
            })
            .err()
            .expect("non-numeric J-Link serial must be rejected");
        assert_eq!(err.code, codes::INVALID_ARGUMENT);
        assert_eq!(err.exit_code().as_i32(), 1);
    }

    #[test]
    fn flash_script_contains_loadfile_reset_go_exit() {
        // JLink.exe Commander scripts still use `SelectEmuBySN <SN>` unchanged.
        let script = build_flash_script(
            "GD32F303VE",
            4000,
            Some("000069745445"),
            "build/app.bin",
            FirmwareFormat::Bin,
            0x0800_0000,
        );
        assert!(script.contains("device GD32F303VE"));
        assert!(script.contains("si SWD"));
        assert!(script.contains("speed 4000"));
        assert!(script.contains("SelectEmuBySN 000069745445"));
        assert!(script.contains("loadfile \"build/app.bin\" 0x08000000"));
        assert!(script.contains("verify \"build/app.bin\" 0x08000000"));
        assert!(script.contains("\nr\n"));
        assert!(script.contains("\ng\n"));
        assert!(script.ends_with("exit\n"));
    }

    #[test]
    fn validate_outcome_rejects_unconfirmed_or_error_output() {
        let ok = JLinkExecOutcome {
            exit_code: Some(0),
            output: "O.K.\nScript processing completed.\n".to_owned(),
            log_path: PathBuf::from("ok.log"),
            script_path: PathBuf::from("ok.jlink"),
        };
        assert!(validate_jlink_outcome(&ok, "flash").is_ok());

        let nonzero = JLinkExecOutcome {
            exit_code: Some(1),
            output: "O.K.\n".to_owned(),
            ..ok.clone()
        };
        let err = validate_jlink_outcome(&nonzero, "flash").unwrap_err();
        assert_eq!(err.code, codes::FLASH_VERIFY_FAILED);
        assert_eq!(err.exit_code().as_i32(), 2);

        let failed_line = JLinkExecOutcome {
            exit_code: Some(0),
            output: "O.K.\nFailed to verify flash\n".to_owned(),
            ..ok.clone()
        };
        assert!(validate_jlink_outcome(&failed_line, "flash").is_err());

        let no_marker = JLinkExecOutcome {
            exit_code: Some(0),
            output: "something happened\n".to_owned(),
            ..ok
        };
        let err = validate_jlink_outcome(&no_marker, "flash").unwrap_err();
        assert_eq!(err.code, codes::FLASH_VERIFY_FAILED);
    }

    #[test]
    fn capabilities_do_not_overclaim_swo_vtref_or_usb() {
        let config = JLinkConfig::default();
        let caps = jlink_gdb_capabilities(&config);
        assert!(!caps.trace.swo_itm);
        assert_eq!(caps.trace.max_swo_hz, 0);
        assert_eq!(caps.vtref_mv, None);
        assert_eq!(caps.usb_speed, None);
        assert!(caps.flash_program);
        assert_eq!(caps.swd_frequency_hz, Some(4_000_000));

        let swo_config = JLinkConfig {
            declare_swo_itm: true,
            ..JLinkConfig::default()
        };
        let caps = jlink_gdb_capabilities(&swo_config);
        assert!(caps.trace.swo_itm);
        assert!(caps.trace.max_swo_hz > 0);
    }

    #[test]
    fn jlink_fast_fails_on_could_not_select_jlink_and_probe_open_takes_same_path() {
        let dir = temp_test_dir("fast-fail");
        let script = write_fake_gdb_server(
            &dir,
            "@echo Could not select J-Link with specified S/N (69745445). 1>&2\r\n@exit /b 1\r\n",
            "#!/bin/sh\necho 'Could not select J-Link with specified S/N (69745445).' >&2\nexit 1\n",
        );
        let mut backend = backend_with_fake_server(&dir, script, Duration::from_secs(2));

        let start = Instant::now();
        let err = backend.probe_open(Duration::from_secs(2)).unwrap_err();
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "probe_open must fast-fail instead of waiting for timeout"
        );
        assert_eq!(err.code, codes::PROBE_NOT_FOUND, "err={err}");
        assert_eq!(err.category, ErrorCategory::Probe);
        assert_eq!(err.exit_code().as_i32(), 2);
        assert!(err.retryable);
        assert!(
            err.message
                .contains("Could not select J-Link with specified S/N (69745445)."),
            "{}",
            err.message
        );
        assert!(
            err.message.contains("阶段 = 连接 J-Link USB 探针"),
            "{}",
            err.message
        );
        assert!(err.next_action.contains("doctor"), "{}", err.next_action);

        let start = Instant::now();
        let err = backend.connect().unwrap_err();
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "connect must fast-fail instead of reporting generic TIMEOUT"
        );
        assert_eq!(err.code, codes::PROBE_NOT_FOUND, "err={err}");
        assert_ne!(err.code, codes::TIMEOUT);
        assert!(
            err.message
                .contains("Could not select J-Link with specified S/N (69745445)."),
            "{}",
            err.message
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn jlink_timeout_classifies_probe_usb_stage() {
        let dir = temp_test_dir("probe-stage-timeout");
        let script = write_fake_gdb_server(
            &dir,
            "@echo Connecting to J-Link... 1>&2\r\n@ping -n 30 127.0.0.1 >nul\r\n",
            "#!/bin/sh\necho 'Connecting to J-Link...' >&2\nsleep 30\n",
        );
        let mut backend = backend_with_fake_server(&dir, script, Duration::from_millis(2000));
        let err = backend.connect().unwrap_err();
        assert_eq!(err.code, codes::PROBE_CONNECT_TIMEOUT, "err={err}");
        assert_eq!(err.category, ErrorCategory::Timeout);
        assert_eq!(err.exit_code().as_i32(), 3);
        assert!(err.retryable);
        assert!(
            err.message.contains("阶段 = 连接 J-Link USB 探针"),
            "{}",
            err.message
        );
        assert!(
            err.message.contains("Connecting to J-Link"),
            "{}",
            err.message
        );
        assert!(err.next_action.contains("USB"), "{}", err.next_action);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn jlink_timeout_classifies_target_board_stage() {
        let dir = temp_test_dir("target-stage-timeout");
        let script = write_fake_gdb_server(
            &dir,
            "@echo J-Link is connected. 1>&2\r\n@echo Connecting to target... 1>&2\r\n@ping -n 30 127.0.0.1 >nul\r\n",
            "#!/bin/sh\necho 'J-Link is connected.' >&2\necho 'Connecting to target...' >&2\nsleep 30\n",
        );
        let mut backend = backend_with_fake_server(&dir, script, Duration::from_millis(2000));
        let err = backend.connect().unwrap_err();
        assert_eq!(err.code, codes::TARGET_CONNECT_TIMEOUT, "err={err}");
        assert_eq!(err.category, ErrorCategory::Timeout);
        assert_eq!(err.exit_code().as_i32(), 3);
        assert!(err.retryable);
        assert!(
            err.message.contains("阶段 = 连接目标板（SWD/供电/接线）"),
            "{}",
            err.message
        );
        assert!(
            err.message.contains("J-Link is connected"),
            "{}",
            err.message
        );
        assert!(err.next_action.contains("SWD"), "{}", err.next_action);
        let _ = fs::remove_dir_all(&dir);
    }
}
