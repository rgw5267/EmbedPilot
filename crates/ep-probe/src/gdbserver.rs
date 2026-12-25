//! Supervised child-process management for loopback GDB servers
//! (`JLinkGDBServerCL.exe`, `openocd`).
//!
//! All servers are bound strictly to `127.0.0.1` on a dynamically allocated
//! loopback port, with bounded readiness polling, stdout/stderr redirected to a
//! log file, abnormal-exit detection and process-tree cleanup on stop/drop.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use ep_core::{codes, ErrorCategory, ErrorInfo};

/// Loopback bind address required for every supervised GDB server.
pub const LOOPBACK_BIND_HOST: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
/// Default timeout waiting for a freshly spawned server to accept TCP connections.
pub const DEFAULT_READY_TIMEOUT: Duration = Duration::from_secs(10);
/// Default polling interval while waiting for server readiness.
pub const DEFAULT_READY_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Kind of served tool for stage-aware startup log diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ServerFlavor {
    /// Generic GDB server (e.g. OpenOCD) or test script.
    #[default]
    Generic,
    /// SEGGER `JLinkGDBServerCL.exe` with J-Link USB probe / target stages.
    JLinkGdbServer,
}

static LOG_SEQ: AtomicU64 = AtomicU64::new(0);

/// Allocate an unused ephemeral TCP port on `127.0.0.1`.
pub fn allocate_loopback_port() -> Result<u16, ErrorInfo> {
    let listener = TcpListener::bind(SocketAddr::new(LOOPBACK_BIND_HOST, 0)).map_err(|err| {
        ErrorInfo::new(
            codes::GDB_RSP_ERROR,
            ErrorCategory::Probe,
            format!("无法在 127.0.0.1 分配动态端口：{err}"),
        )
        .next_action("检查本机回环网络与防火墙设置")
    })?;
    let port = listener
        .local_addr()
        .map_err(|err| {
            ErrorInfo::new(
                codes::GDB_RSP_ERROR,
                ErrorCategory::Probe,
                format!("无法读取已分配端口地址：{err}"),
            )
        })?
        .port();
    drop(listener);
    Ok(port)
}

/// Specification for a supervised GDB server child process.
#[derive(Debug, Clone)]
pub struct ServerSpec {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub work_dir: Option<PathBuf>,
    pub log_dir: PathBuf,
    pub log_stem: String,
    pub port: u16,
    pub ready_timeout: Duration,
    pub ready_poll_interval: Duration,
    pub flavor: ServerFlavor,
}

impl ServerSpec {
    pub fn new(program: PathBuf, port: u16, log_dir: PathBuf, log_stem: &str) -> Self {
        Self {
            program,
            args: Vec::new(),
            env: Vec::new(),
            work_dir: None,
            log_dir,
            log_stem: log_stem.to_owned(),
            port,
            ready_timeout: DEFAULT_READY_TIMEOUT,
            ready_poll_interval: DEFAULT_READY_POLL_INTERVAL,
            flavor: ServerFlavor::Generic,
        }
    }
}

/// Running supervised server process plus its log path.
#[derive(Debug)]
pub struct SupervisedServer {
    child: Option<Child>,
    pid: u32,
    port: u16,
    log_path: PathBuf,
    program: PathBuf,
    stopped: bool,
}

/// Common supervision interface for GDB server child processes and test mocks.
pub trait ManagedServer: Send {
    fn pid(&self) -> u32;
    fn port(&self) -> u16;
    fn log_path(&self) -> PathBuf;
    fn check_alive(&mut self) -> Result<(), ErrorInfo>;
    fn stop(&mut self);
}

/// Handle returned by a [`GdbServerLauncher`]: a supervised server plus an
/// already-connected loopback RSP client.
pub struct LaunchedGdbServer {
    pub server: Box<dyn ManagedServer>,
    pub client: crate::gdbrsp::GdbRspClient,
}

/// Strategy used to launch and connect a local GDB server (injectable in tests).
pub trait GdbServerLauncher: Send + Sync {
    fn launch(
        &self,
        spec: &ServerSpec,
        rsp_timeout: Duration,
    ) -> Result<LaunchedGdbServer, ErrorInfo>;
}

/// Default launcher: spawns the external process via [`SupervisedServer`] and
/// wraps the connected loopback TCP stream in a [`crate::gdbrsp::GdbRspClient`].
#[derive(Debug, Default)]
pub struct SupervisedGdbServerLauncher;

impl GdbServerLauncher for SupervisedGdbServerLauncher {
    fn launch(
        &self,
        spec: &ServerSpec,
        rsp_timeout: Duration,
    ) -> Result<LaunchedGdbServer, ErrorInfo> {
        let (server, stream) = SupervisedServer::spawn_and_wait_ready(spec)?;
        let client = crate::gdbrsp::GdbRspClient::from_stream(stream, rsp_timeout)?;
        Ok(LaunchedGdbServer {
            server: Box::new(server),
            client,
        })
    }
}

impl ManagedServer for SupervisedServer {
    fn pid(&self) -> u32 {
        self.pid
    }

    fn port(&self) -> u16 {
        self.port
    }

    fn log_path(&self) -> PathBuf {
        self.log_path.clone()
    }

    fn check_alive(&mut self) -> Result<(), ErrorInfo> {
        SupervisedServer::check_alive(self)
    }

    fn stop(&mut self) {
        SupervisedServer::stop(self);
    }
}

impl SupervisedServer {
    /// Spawn `spec.program` and wait (with bounded retries) until it accepts a
    /// loopback TCP connection on `127.0.0.1:<spec.port>`. Returns the
    /// supervisor and the connected stream to hand to [`crate::gdbrsp::GdbRspClient`].
    pub fn spawn_and_wait_ready(spec: &ServerSpec) -> Result<(Self, TcpStream), ErrorInfo> {
        fs::create_dir_all(&spec.log_dir).map_err(|err| {
            ErrorInfo::new(
                codes::GDB_SERVER_EXITED,
                ErrorCategory::Probe,
                format!(
                    "无法创建 GDB Server 日志目录 {}：{err}",
                    spec.log_dir.display()
                ),
            )
            .next_action("检查临时目录写权限")
        })?;

        let seq = LOG_SEQ.fetch_add(1, Ordering::Relaxed);
        let log_path = spec.log_dir.join(format!(
            "{}-{}-{}.log",
            sanitize_stem(&spec.log_stem),
            std::process::id(),
            seq
        ));
        let mut log_file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
            .map_err(|err| {
                ErrorInfo::new(
                    codes::GDB_SERVER_EXITED,
                    ErrorCategory::Probe,
                    format!("无法创建 GDB Server 日志文件 {}：{err}", log_path.display()),
                )
                .next_action("检查临时目录写权限")
            })?;
        let log_clone = log_file.try_clone().map_err(|err| {
            ErrorInfo::new(
                codes::GDB_SERVER_EXITED,
                ErrorCategory::Probe,
                format!("无法复制日志文件句柄：{err}"),
            )
        })?;

        let _ = writeln!(
            log_file,
            "[embedpilot] starting {} on 127.0.0.1:{} args={:?}",
            spec.program.display(),
            spec.port,
            spec.args
        );
        let _ = log_file.flush();

        let mut command = build_server_command(&spec.program, &spec.args);
        command
            .envs(spec.env.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::null())
            .stdout(Stdio::from(log_clone))
            .stderr(Stdio::from(log_file));
        if let Some(dir) = &spec.work_dir {
            command.current_dir(dir);
        }

        let child = command.spawn().map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                ErrorInfo::tool_not_found(
                    &spec.program.display().to_string(),
                    "确认可执行文件路径或安装对应工具（见 doctor 输出）",
                )
            } else {
                ErrorInfo::new(
                    codes::GDB_SERVER_EXITED,
                    ErrorCategory::Probe,
                    format!("无法启动 GDB Server {}：{err}", spec.program.display()),
                )
                .retryable(true)
                .next_action("检查可执行文件权限与日志输出")
            }
        })?;

        let pid = child.id();
        let mut server = Self {
            child: Some(child),
            pid,
            port: spec.port,
            log_path,
            program: spec.program.clone(),
            stopped: false,
        };

        let addr = SocketAddr::new(LOOPBACK_BIND_HOST, spec.port);
        let deadline = Instant::now() + spec.ready_timeout;
        let poll = spec.ready_poll_interval.max(Duration::from_millis(5));
        loop {
            if let Some(child) = server.child.as_mut() {
                match child.try_wait() {
                    Ok(Some(status)) => {
                        server.stopped = true;
                        if spec.flavor == ServerFlavor::JLinkGdbServer {
                            let raw_log = read_log_prefix(&server.log_path, 64 * 1024);
                            return Err(jlink_startup_exit_error(
                                &server.program,
                                &server.log_path,
                                status,
                                &raw_log,
                            ));
                        }
                        let tail = log_tail(&server.log_path, 2048);
                        return Err(ErrorInfo::gdb_server_exited(format!(
                            "GDB Server `{}` 启动后异常退出（status={status}，log={}）{}",
                            server.program.display(),
                            server.log_path.display(),
                            tail
                        )));
                    }
                    Ok(None) => {}
                    Err(err) => {
                        server.stop();
                        return Err(ErrorInfo::new(
                            codes::GDB_SERVER_EXITED,
                            ErrorCategory::Probe,
                            format!("检查 GDB Server 运行状态失败：{err}"),
                        )
                        .retryable(true)
                        .next_action("重试或重启 daemon"));
                    }
                }
            }

            if let Ok(stream) = TcpStream::connect_timeout(&addr, Duration::from_millis(100)) {
                if stream
                    .peer_addr()
                    .ok()
                    .is_some_and(|peer| peer.ip().is_loopback())
                {
                    return Ok((server, stream));
                }
            }

            let now = Instant::now();
            if now >= deadline {
                let log_path = server.log_path.clone();
                let err = if spec.flavor == ServerFlavor::JLinkGdbServer {
                    let raw_log = read_log_prefix(&log_path, 64 * 1024);
                    jlink_startup_timeout_error(
                        &spec.program,
                        &log_path,
                        spec.ready_timeout,
                        spec.port,
                        &raw_log,
                    )
                } else {
                    let tail = log_tail(&log_path, 2048);
                    ErrorInfo::timeout(format!(
                        "GDB Server `{}` 未在 {} ms 内监听 127.0.0.1:{}（log={}）{}",
                        spec.program.display(),
                        spec.ready_timeout.as_millis(),
                        spec.port,
                        log_path.display(),
                        tail
                    ))
                };
                server.stop();
                return Err(err);
            }
            let remaining = deadline.saturating_duration_since(now);
            std::thread::sleep(poll.min(remaining));
        }
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn log_path(&self) -> &Path {
        &self.log_path
    }

    pub fn program(&self) -> &Path {
        &self.program
    }

    pub fn is_stopped(&self) -> bool {
        self.stopped
    }

    /// Detect abnormal exit of the supervised server.
    pub fn check_alive(&mut self) -> Result<(), ErrorInfo> {
        if self.stopped {
            return Err(ErrorInfo::gdb_server_exited(format!(
                "GDB Server `{}` 已停止（log={}）",
                self.program.display(),
                self.log_path.display()
            )));
        }
        let Some(child) = self.child.as_mut() else {
            return Err(ErrorInfo::gdb_server_exited(format!(
                "GDB Server `{}` 句柄已关闭（log={}）",
                self.program.display(),
                self.log_path.display()
            )));
        };
        match child.try_wait() {
            Ok(Some(status)) => {
                self.stopped = true;
                self.child = None;
                let tail = log_tail(&self.log_path, 2048);
                Err(ErrorInfo::gdb_server_exited(format!(
                    "GDB Server `{}` 异常退出（status={status}，log={}）{}",
                    self.program.display(),
                    self.log_path.display(),
                    tail
                )))
            }
            Ok(None) => Ok(()),
            Err(err) => Err(ErrorInfo::gdb_server_exited(format!(
                "无法查询 GDB Server 进程状态：{err}"
            ))),
        }
    }

    /// Stop the server process tree and reap the child handle. Idempotent.
    pub fn stop(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        if let Some(mut child) = self.child.take() {
            kill_child_tree(&mut child);
            let _ = child.wait();
        }
    }
}

impl Drop for SupervisedServer {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(windows)]
fn build_server_command(program: &Path, args: &[String]) -> Command {
    use std::os::windows::process::CommandExt;
    // CREATE_NO_WINDOW: avoid flashing a console window for background servers.
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let is_script = program
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("bat") || ext.eq_ignore_ascii_case("cmd"));
    let mut command = if is_script {
        // Allow wrapper/batch scripts (also used by deterministic mock HIL tests)
        // to be launched without a real SEGGER/OpenOCD binary.
        let mut cmd = Command::new("cmd");
        cmd.arg("/C").arg(program);
        cmd.args(args);
        cmd
    } else {
        let mut cmd = Command::new(program);
        cmd.args(args);
        cmd
    };
    command.creation_flags(CREATE_NO_WINDOW);
    command
}

#[cfg(not(windows))]
fn build_server_command(program: &Path, args: &[String]) -> Command {
    let mut command = Command::new(program);
    command.args(args);
    command
}

/// Startup log stage inferred for `JLinkGDBServerCL.exe`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JLinkStartupStage {
    /// Log has not reached `J-Link is connected` (still opening/selecting the
    /// J-Link USB probe, or hung before `Connecting to J-Link...`).
    ProbeUsb,
    /// J-Link USB probe opened; log shows target board connection stage.
    TargetBoard,
}

/// Classify the current stage of a `JLinkGDBServerCL.exe` startup log.
///
/// Note: the startup banner contains `Target connection timeout: ...` before
/// the USB probe is opened; that phrase must not be treated as target stage.
pub fn classify_jlink_startup_stage(log_text: &str) -> JLinkStartupStage {
    let lower = log_text.to_ascii_lowercase();
    let probe_connected_markers = [
        "j-link is connected",
        "connected to j-link",
        "connecting to target",
        "connected to target",
        "checking target voltage",
    ];
    if probe_connected_markers
        .iter()
        .any(|marker| lower.contains(marker))
    {
        JLinkStartupStage::TargetBoard
    } else {
        JLinkStartupStage::ProbeUsb
    }
}

fn first_log_line_containing<'a>(log_text: &'a str, needles: &[&str]) -> Option<&'a str> {
    log_text.lines().map(str::trim).find(|line| {
        if line.is_empty() {
            return false;
        }
        let lower = line.to_ascii_lowercase();
        needles.iter().any(|needle| lower.contains(needle))
    })
}

fn jlink_startup_timeout_error(
    program: &Path,
    log_path: &Path,
    timeout: Duration,
    port: u16,
    raw_log: &str,
) -> ErrorInfo {
    let tail = log_tail(log_path, 2048);
    match classify_jlink_startup_stage(raw_log) {
        JLinkStartupStage::ProbeUsb => {
            let hint = first_log_line_containing(
                raw_log,
                &["connecting to j-link", "could not select j-link"],
            )
            .map(|line| format!("；最后阶段日志：{line}"))
            .unwrap_or_else(|| {
                "；日志尚未出现 `J-Link is connected`（停在 `Connecting to J-Link...` 之前/之中）"
                    .to_owned()
            });
            ErrorInfo::probe_connect_timeout(
                format!(
                    "[阶段 = 连接 J-Link USB 探针] GDB Server `{}` 未在 {} ms 内就绪（127.0.0.1:{port}，log={}{hint}）{}",
                    program.display(),
                    timeout.as_millis(),
                    log_path.display(),
                    tail
                ),
                "检查 J-Link 探针 USB 是否被其它工具（JLinkGDBServer/JLink/J-Flash/IDE）占用；尝试拔插 USB 或更换端口/线缆；确认使用 SEGGER 官方驱动且未切到 WinUSB；运行 `embedpilot doctor --backend jlink-gdb-server --probe-open --json` 或 `embedpilot doctor --json` 确认探针检测后再重试",
            )
        }
        JLinkStartupStage::TargetBoard => {
            let hint = first_log_line_containing(
                raw_log,
                &[
                    "connecting to target",
                    "checking target voltage",
                    "target voltage",
                    "target connection failed",
                    "connected to j-link",
                    "j-link is connected",
                ],
            )
            .map(|line| format!("；最后阶段日志：{line}"))
            .unwrap_or_default();
            ErrorInfo::target_connect_timeout(
                format!(
                    "[阶段 = 连接目标板（SWD/供电/接线）] GDB Server `{}` 已连上 J-Link 但在 {} ms 内未就绪（127.0.0.1:{port}，log={}{hint}）{}",
                    program.display(),
                    timeout.as_millis(),
                    log_path.display(),
                    tail
                ),
                "检查目标板供电电压（VTref，建议 >=1500mV）、SWDIO/SWCLK/GND 接线、复位/启动引脚与目标器件型号；确认目标未处于异常复位/断连状态；必要时增大 --timeout 后重试",
            )
        }
    }
}

fn jlink_startup_exit_error(
    program: &Path,
    log_path: &Path,
    status: std::process::ExitStatus,
    raw_log: &str,
) -> ErrorInfo {
    let lower = raw_log.to_ascii_lowercase();
    let tail = log_tail(log_path, 2048);
    if let Some(line) = first_log_line_containing(raw_log, &["could not select j-link"]) {
        return ErrorInfo::probe_not_found(
            format!(
                "[阶段 = 连接 J-Link USB 探针] GDB Server `{}` 启动后快速退出（status={status}）：{line}（log={}）{}",
                program.display(),
                log_path.display(),
                tail
            ),
            "检查 `--probe jlink:<十进制SN>` 是否与已连接 J-Link 探针一致（JLinkGDBServerCL.exe `-USB` 仅支持十进制数字 S/N）；确认探针已插好且未被其它工具占用；运行 `embedpilot doctor --backend jlink-gdb-server --probe-open --json` 复测",
        );
    }
    if lower.contains("connecting to j-link failed")
        || lower.contains("could not connect to j-link")
    {
        let reason = first_log_line_containing(
            raw_log,
            &["connecting to j-link failed", "could not connect to j-link"],
        )
        .unwrap_or("Connecting to J-Link failed");
        return ErrorInfo::new(
            codes::GDB_SERVER_EXITED,
            ErrorCategory::Probe,
            format!(
                "[阶段 = 连接 J-Link USB 探针] GDB Server `{}` 启动失败并退出（status={status}）：{reason}（log={}）{}",
                program.display(),
                log_path.display(),
                tail
            ),
        )
        .retryable(true)
        .next_action("检查 J-Link 探针 USB 连接与 SEGGER 官方驱动；尝试拔插 USB 或更换端口/线缆；确认未被其它工具占用；运行 `embedpilot doctor --backend jlink-gdb-server --probe-open --json` 复测");
    }
    if lower.contains("target connection failed")
        || lower.contains("connecting to target failed")
        || lower.contains("could not connect to target")
    {
        let reason = first_log_line_containing(
            raw_log,
            &[
                "target connection failed",
                "connecting to target failed",
                "could not connect to target",
            ],
        )
        .unwrap_or("Target connection failed");
        return ErrorInfo::target_connect_timeout(
            format!(
                "[阶段 = 连接目标板（SWD/供电/接线）] GDB Server `{}` 已连上 J-Link 但目标连接失败并退出（status={status}）：{reason}（log={}）{tail}",
                program.display(),
                log_path.display(),
            ),
            "检查目标板供电（VTref）、SWDIO/SWCLK/GND 接线、复位/启动引脚与目标器件型号；降低 SWD 速度（--speed）或增大 --timeout 后重试",
        );
    }
    ErrorInfo::gdb_server_exited(format!(
        "GDB Server `{}` 启动后异常退出（status={status}，log={}）{}",
        program.display(),
        log_path.display(),
        tail
    ))
}

fn kill_child_tree(child: &mut Child) {
    #[cfg(windows)]
    {
        use std::process::Command;
        // Kill any grandchild processes spawned by wrapper scripts/servers,
        // then ensure the direct child is terminated and reaped.
        let _ = Command::new("taskkill")
            .args(["/PID", &child.id().to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = child.kill();
    }
    #[cfg(not(windows))]
    {
        let _ = child.kill();
    }
}

fn sanitize_stem(stem: &str) -> String {
    let cleaned: String = stem
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "gdbserver".to_owned()
    } else {
        cleaned
    }
}

fn log_tail(path: &Path, max_bytes: u64) -> String {
    let text = read_log_slice(path, max_bytes, true);
    if text.is_empty() {
        String::new()
    } else {
        format!("\n--- log tail ---\n{text}")
    }
}

fn read_log_prefix(path: &Path, max_bytes: u64) -> String {
    read_log_slice(path, max_bytes, false)
}

fn read_log_slice(path: &Path, max_bytes: u64, from_end: bool) -> String {
    let Ok(mut file) = File::open(path) else {
        return String::new();
    };
    let len = file.metadata().map(|meta| meta.len()).unwrap_or(0);
    if from_end {
        let start = len.saturating_sub(max_bytes);
        if file.seek(SeekFrom::Start(start)).is_err() {
            return String::new();
        }
        let mut buf = Vec::new();
        if file.read_to_end(&mut buf).is_err() || buf.is_empty() {
            return String::new();
        }
        String::from_utf8_lossy(&buf).trim().to_owned()
    } else {
        let mut buf = Vec::new();
        if file.take(max_bytes).read_to_end(&mut buf).is_err() || buf.is_empty() {
            return String::new();
        }
        String::from_utf8_lossy(&buf).into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn temp_log_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "embedpilot-gdbserver-test-{tag}-{}-{}",
            std::process::id(),
            LOG_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::create_dir_all(&dir);
        dir
    }

    fn pid_alive(pid: u32) -> bool {
        #[cfg(windows)]
        {
            let output = Command::new("tasklist")
                .args(["/FI", &format!("PID eq {pid}"), "/NH"])
                .output();
            match output {
                Ok(out) => {
                    let text = String::from_utf8_lossy(&out.stdout);
                    text.contains(&pid.to_string())
                }
                Err(_) => false,
            }
        }
        #[cfg(not(windows))]
        {
            Path::new(&format!("/proc/{pid}")).exists()
                || Command::new("kill")
                    .args(["-0", &pid.to_string()])
                    .status()
                    .map(|status| status.success())
                    .unwrap_or(false)
        }
    }

    fn spawn_shell_script(script_path: &Path, extra_args: &[&str]) -> (PathBuf, Vec<String>) {
        #[cfg(windows)]
        {
            let mut args = vec!["/C".to_owned(), script_path.display().to_string()];
            args.extend(extra_args.iter().map(|s| (*s).to_owned()));
            (PathBuf::from("cmd"), args)
        }
        #[cfg(not(windows))]
        {
            let mut args = vec![script_path.display().to_string()];
            args.extend(extra_args.iter().map(|s| (*s).to_owned()));
            (PathBuf::from("sh"), args)
        }
    }

    /// A tiny TCP listener process on `127.0.0.1:<port>` that accepts one
    /// connection at a time and exits after `lifetime_ms` (or stays alive when
    /// `None`) so supervision/Drop cleanup can be tested deterministically.
    fn spawn_tcp_listener(port: u16, lifetime_ms: Option<u64>) -> Option<(PathBuf, Vec<String>)> {
        #[cfg(windows)]
        {
            let sleep = match lifetime_ms {
                Some(ms) => format!("Start-Sleep -Milliseconds {ms}; exit 3;"),
                None => "Start-Sleep -Seconds 30;".to_owned(),
            };
            let script = format!(
                "$l = [System.Net.Sockets.TcpListener]::new([System.Net.IPAddress]::Loopback, {port}); $l.Start(); while ($true) {{ $c = $l.AcceptTcpClient(); $c.Close(); {sleep} }}"
            );
            Some((
                PathBuf::from("powershell"),
                vec![
                    "-NoProfile".to_owned(),
                    "-NonInteractive".to_owned(),
                    "-Command".to_owned(),
                    script,
                ],
            ))
        }
        #[cfg(not(windows))]
        {
            let sleep = match lifetime_ms {
                Some(ms) => format!(
                    "time.sleep({}); import sys; sys.exit(3)",
                    ms as f64 / 1000.0
                ),
                None => "time.sleep(30)".to_owned(),
            };
            let script = format!(
                "import socket,time\ns=socket.socket()\ns.setsockopt(socket.SOL_SOCKET,socket.SO_REUSEADDR,1)\ns.bind(('127.0.0.1',{port}))\ns.listen(4)\nwhile True:\n c,_=s.accept()\n c.close()\n {sleep}\n"
            );
            if Command::new("python3").arg("--version").output().is_err() {
                return None;
            }
            Some((PathBuf::from("python3"), vec!["-c".to_owned(), script]))
        }
    }

    fn listener_spec(dir: &Path, port: u16, lifetime_ms: Option<u64>) -> Option<ServerSpec> {
        let (program, args) = spawn_tcp_listener(port, lifetime_ms)?;
        let mut spec = ServerSpec::new(program, port, dir.join("logs"), "listener");
        spec.args = args;
        spec.ready_timeout = Duration::from_secs(12);
        spec.ready_poll_interval = Duration::from_millis(50);
        Some(spec)
    }

    #[test]
    fn times_out_when_server_never_listens() {
        let dir = temp_log_dir("timeout");
        let port = allocate_loopback_port().unwrap();
        let script = dir.join(if cfg!(windows) {
            "sleep.bat"
        } else {
            "sleep.sh"
        });
        #[cfg(windows)]
        fs::write(&script, "@ping -n 30 127.0.0.1 >nul\r\n").unwrap();
        #[cfg(not(windows))]
        fs::write(&script, "#!/bin/sh\nsleep 30\n").unwrap();

        let (program, args) = spawn_shell_script(&script, &[]);
        let mut spec = ServerSpec::new(program, port, dir.join("logs"), "timeout");
        spec.args = args;
        spec.ready_timeout = Duration::from_millis(350);
        spec.ready_poll_interval = Duration::from_millis(25);

        let err = SupervisedServer::spawn_and_wait_ready(&spec).unwrap_err();
        assert_eq!(err.code, codes::TIMEOUT);
        assert_eq!(err.category, ErrorCategory::Timeout);
        assert_eq!(err.exit_code().as_i32(), 3);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn detects_abnormal_exit_during_startup() {
        let dir = temp_log_dir("exit");
        let port = allocate_loopback_port().unwrap();
        let script = dir.join(if cfg!(windows) { "fail.bat" } else { "fail.sh" });
        #[cfg(windows)]
        fs::write(&script, "@echo boom 1>&2\r\n@exit /b 7\r\n").unwrap();
        #[cfg(not(windows))]
        fs::write(&script, "#!/bin/sh\necho boom >&2\nexit 7\n").unwrap();

        let (program, args) = spawn_shell_script(&script, &[]);
        let mut spec = ServerSpec::new(program, port, dir.join("logs"), "exit");
        spec.args = args;
        spec.ready_timeout = Duration::from_secs(3);
        spec.ready_poll_interval = Duration::from_millis(25);

        let err = SupervisedServer::spawn_and_wait_ready(&spec).unwrap_err();
        assert_eq!(err.code, codes::GDB_SERVER_EXITED);
        assert!(err.retryable);
        assert!(err.message.contains("boom") || err.message.contains("status"));
        // Log redirection: server output and startup header land in the log file.
        let logs: Vec<PathBuf> = fs::read_dir(dir.join("logs"))
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .collect();
        assert!(
            !logs.is_empty(),
            "expected a redirected GDB server log file"
        );
        let log_text = fs::read_to_string(&logs[0]).unwrap();
        assert!(log_text.contains("[embedpilot] starting"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn drop_cleans_up_child_process() {
        let dir = temp_log_dir("cleanup");
        let port = allocate_loopback_port().unwrap();
        let Some(spec) = listener_spec(&dir, port, None) else {
            return; // no listener runtime on this host
        };
        let (mut server, stream) =
            SupervisedServer::spawn_and_wait_ready(&spec).expect("listener should become ready");
        let pid = server.pid();
        assert!(pid_alive(pid));
        assert!(server.log_path().is_file());
        assert!(server.check_alive().is_ok());
        drop(stream);

        // Dropping the supervisor terminates the child process (and tree).
        drop(server);
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && pid_alive(pid) {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(
            !pid_alive(pid),
            "child process {pid} should be gone after Drop"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn check_alive_reports_abnormal_exit_after_startup() {
        let dir = temp_log_dir("alive");
        let port = allocate_loopback_port().unwrap();
        let Some(spec) = listener_spec(&dir, port, Some(350)) else {
            return; // no listener runtime on this host
        };
        let (mut server, stream) =
            SupervisedServer::spawn_and_wait_ready(&spec).expect("listener should become ready");
        drop(stream);
        // Wait for the listener script to exit on its own.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Err(err) = server.check_alive() {
                assert_eq!(err.code, codes::GDB_SERVER_EXITED);
                assert!(err.retryable);
                assert_eq!(err.exit_code().as_i32(), 2);
                break;
            }
            assert!(
                Instant::now() < deadline,
                "supervisor never detected child exit"
            );
            std::thread::sleep(Duration::from_millis(80));
        }
        // Subsequent stops are idempotent and fast.
        server.stop();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn classifies_jlink_startup_log_stages() {
        assert_eq!(
            classify_jlink_startup_stage(""),
            JLinkStartupStage::ProbeUsb,
            "empty log means probe USB has not opened yet"
        );
        assert_eq!(
            classify_jlink_startup_stage(
                "Target connection timeout: 0 ms\nConnecting to J-Link...\n"
            ),
            JLinkStartupStage::ProbeUsb
        );
        assert_eq!(
            classify_jlink_startup_stage(
                "Connecting to J-Link...\nJ-Link is connected.\nConnecting to target...\n"
            ),
            JLinkStartupStage::TargetBoard
        );
        assert_eq!(
            classify_jlink_startup_stage("J-Link is connected.\nChecking target voltage...\n"),
            JLinkStartupStage::TargetBoard
        );
    }

    fn jlink_flavor_spec(dir: &Path, script_body_win: &str, script_body_unix: &str) -> ServerSpec {
        let port = allocate_loopback_port().unwrap();
        let script = dir.join(if cfg!(windows) {
            "fake-jlink.cmd"
        } else {
            "fake-jlink.sh"
        });
        let body = if cfg!(windows) {
            script_body_win
        } else {
            script_body_unix
        };
        fs::write(&script, body).unwrap();
        let (program, args) = spawn_shell_script(&script, &[]);
        let mut spec = ServerSpec::new(program, port, dir.join("logs"), "fake-jlink");
        spec.args = args;
        spec.flavor = ServerFlavor::JLinkGdbServer;
        // Generous 2s readiness budget avoids false timeouts under heavy parallel test load;
        // fast-fail scripts exit quickly and timeout scripts sleep ~29s (`ping -n 30`).
        spec.ready_timeout = Duration::from_millis(2000);
        spec.ready_poll_interval = Duration::from_millis(25);
        spec
    }

    #[test]
    fn jlink_flavor_timeout_before_probe_connected_reports_probe_usb_stage() {
        let dir = temp_log_dir("jlink-probe-timeout");
        let spec = jlink_flavor_spec(
            &dir,
            "@echo Connecting to J-Link... 1>&2\r\n@ping -n 30 127.0.0.1 >nul\r\n",
            "#!/bin/sh\necho 'Connecting to J-Link...' >&2\nsleep 30\n",
        );
        let err = SupervisedServer::spawn_and_wait_ready(&spec).unwrap_err();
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
        assert!(err.next_action.contains("doctor"), "{}", err.next_action);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn jlink_flavor_timeout_after_probe_connected_reports_target_board_stage() {
        let dir = temp_log_dir("jlink-target-timeout");
        let spec = jlink_flavor_spec(
            &dir,
            "@echo J-Link is connected. 1>&2\r\n@echo Connecting to target... 1>&2\r\n@ping -n 30 127.0.0.1 >nul\r\n",
            "#!/bin/sh\necho 'J-Link is connected.' >&2\necho 'Connecting to target...' >&2\nsleep 30\n",
        );
        let err = SupervisedServer::spawn_and_wait_ready(&spec).unwrap_err();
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

    #[test]
    fn jlink_flavor_fast_fails_on_could_not_select_jlink_with_reason() {
        let dir = temp_log_dir("jlink-select-fail");
        let spec = jlink_flavor_spec(
            &dir,
            "@echo Could not select J-Link with specified S/N (69745445). 1>&2\r\n@exit /b 1\r\n",
            "#!/bin/sh\necho 'Could not select J-Link with specified S/N (69745445).' >&2\nexit 1\n",
        );
        let start = Instant::now();
        let err = SupervisedServer::spawn_and_wait_ready(&spec).unwrap_err();
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "fast exit should not wait for ready timeout"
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
        let _ = fs::remove_dir_all(&dir);
    }
}
