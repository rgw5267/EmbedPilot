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
    allocate_loopback_port, GdbServerLauncher, ServerSpec, SupervisedGdbServerLauncher,
    DEFAULT_READY_TIMEOUT,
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

/// Build `JLinkGDBServerCL.exe` command-line arguments.
///
/// The server is always restricted to `127.0.0.1` via `-localhostonly` and a
/// dynamically allocated loopback port.
pub fn build_gdb_server_args(
    target_part: &str,
    swd_khz: u32,
    port: u16,
    serial: Option<&str>,
    attach_only: bool,
) -> Vec<String> {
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
    if let Some(sn) = serial.filter(|sn| !sn.trim().is_empty()) {
        args.push("-SelectEmuBySN".to_owned());
        args.push(sn.trim().to_owned());
    }
    if attach_only {
        // Never reset or erase flash when connecting in attach-only mode.
        args.push("-noreset".to_owned());
    }
    args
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

/// J-Link GDB Server session backend.
pub struct JLinkGdbServerBackend {
    config: JLinkConfig,
    session: GdbServerSession,
    probe_serial: Option<String>,
    connected: bool,
}

impl JLinkGdbServerBackend {
    pub fn new(config: JLinkConfig) -> Self {
        let probe_serial = None;
        let target = config.target.clone();
        let timeout = config.rsp_timeout;
        Self {
            config,
            session: GdbServerSession::new(target, timeout),
            probe_serial,
            connected: false,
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
        let program = self.resolve_gdb_server()?;
        let port = allocate_loopback_port()?;
        let args = build_gdb_server_args(
            &self.config.target.part,
            self.config.swd_khz,
            port,
            self.probe_serial.as_deref(),
            attach_only_flag,
        );
        let mut spec = ServerSpec::new(
            program,
            port,
            self.config.log_dir.clone(),
            "jlink-gdbserver",
        );
        spec.args = args;
        spec.ready_timeout = self.config.ready_timeout;
        let launcher: Arc<dyn GdbServerLauncher> = self
            .config
            .launcher
            .clone()
            .unwrap_or_else(|| Arc::new(SupervisedGdbServerLauncher));
        let launched = launcher.launch(&spec, self.config.rsp_timeout)?;
        self.session.server = Some(launched.server);
        match self.session.session.attach_client(launched.client, mode) {
            Ok(info) => {
                self.connected = true;
                let stop = info.stop;
                self.probe_serial
                    .get_or_insert_with(|| format!("JLINK-{}", self.config.target.part));
                let _ = stop;
                Ok(info)
            }
            Err(err) => {
                self.session.disconnect_all();
                self.connected = false;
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
        self.launch_server(mode, self.config.attach_only)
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

    fn set_timeout(&mut self, timeout: Duration) {
        self.config.rsp_timeout = timeout;
        self.session.session.set_timeout(timeout);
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
            self.probe_serial.as_deref(),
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
            self.probe_serial.as_deref(),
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
            self.probe_serial.as_deref(),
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
            backend.probe_serial = serial
                .map(|sn| sn.trim().to_owned())
                .filter(|sn| !sn.is_empty());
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

    #[test]
    fn gdb_server_args_enforce_loopback_serial_and_attach_only() {
        let args = build_gdb_server_args("GD32F303VE", 4000, 54321, Some("JL-123"), true);
        let joined = args.join(" ");
        assert!(joined.contains("-device GD32F303VE"));
        assert!(joined.contains("-if SWD"));
        assert!(joined.contains("-speed 4000"));
        assert!(joined.contains("-port 54321"));
        assert!(joined.contains("-localhostonly"));
        assert!(joined.contains("-SelectEmuBySN JL-123"));
        assert!(joined.contains("-noreset"));
        assert!(!joined.contains("0.0.0.0"));
    }

    #[test]
    fn normal_connect_does_not_pass_noreset() {
        let args = build_gdb_server_args("GD32F303VE", 4000, 3333, None, false);
        assert!(!args.iter().any(|arg| arg == "-noreset"));
    }

    #[test]
    fn flash_script_contains_loadfile_reset_go_exit() {
        let script = build_flash_script(
            "GD32F303VE",
            4000,
            Some("JL-123"),
            "build/app.bin",
            FirmwareFormat::Bin,
            0x0800_0000,
        );
        assert!(script.contains("device GD32F303VE"));
        assert!(script.contains("si SWD"));
        assert!(script.contains("speed 4000"));
        assert!(script.contains("SelectEmuBySN JL-123"));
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
}
