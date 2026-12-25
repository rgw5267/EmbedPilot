//! Local IPC protocol, server and client for the resident EmbedPilot daemon.
//!
//! - Windows: named pipes (`\\.\pipe\embedpilot-<user>-<hash>`), using the
//!   cross-platform `interprocess` local socket abstraction.
//! - Unix: filesystem local domain sockets under the OS temporary directory.
//! - Framing: newline-delimited JSON carrying `protocol_version`, request `id`,
//!   `method`, `params` and either `result` or structured `ErrorInfo`.

use std::io::{BufRead, BufReader, ErrorKind, Write};
#[cfg(not(windows))]
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use ep_core::{codes, time::now_unix_ms, BackendKind, ErrorCategory, ErrorInfo, SessionId};
use ep_safety::Action;
use interprocess::local_socket::prelude::*;
use interprocess::local_socket::{
    ConnectOptions, ListenerNonblockingMode, ListenerOptions, Stream,
};
use interprocess::ConnectWaitMode;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::daemon::{CallOptions, Daemon};
use crate::reports::DaemonStatusReport;

/// IPC protocol version carried in every request and response.
pub const PROTOCOL_VERSION: u32 = 1;

static REQUEST_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcRequest {
    pub protocol_version: u32,
    pub id: u64,
    pub method: String,
    pub params: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcResponse {
    pub protocol_version: u32,
    pub id: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorInfo>,
}

/// Per-call options serialized over IPC by the CLI.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RpcOptions {
    /// Timeout in milliseconds; `None` means default 30s, `Some(0)` means zero budget.
    pub timeout_ms: Option<u64>,
    pub session: Option<SessionId>,
    pub probe: Option<String>,
    pub target: Option<String>,
    #[serde(default)]
    pub attach_only: bool,
    #[serde(default)]
    pub speed_khz: Option<u32>,
    #[serde(default)]
    pub openocd_target_cfg: Option<String>,
    #[serde(default)]
    pub confirm: bool,
    #[serde(default)]
    pub confirm_flash: bool,
    #[serde(default)]
    pub confirm_chip_erase: bool,
    /// `doctor --probe-open`: run a bounded one-shot GDB Server startup probe.
    #[serde(default)]
    pub probe_open: bool,
    /// Optional ELF/AXF/OUT firmware path for symbols/DWARF/flash comparison.
    #[serde(default)]
    pub elf: Option<String>,
    /// Optional CMSIS-SVD path.
    #[serde(default)]
    pub svd: Option<String>,
    /// Variable expansion depth (default 3, max 5).
    #[serde(default)]
    pub depth: Option<u8>,
    #[serde(default)]
    pub dry_run: bool,
}

impl RpcOptions {
    pub fn to_call_options(&self) -> CallOptions {
        let timeout = match self.timeout_ms {
            None => Duration::from_secs(30),
            Some(0) => Duration::ZERO,
            Some(ms) => Duration::from_millis(ms),
        };
        CallOptions::default()
            .timeout(timeout)
            .session(self.session.clone())
            .probe(self.probe.clone())
            .target(self.target.clone())
            .attach_only(self.attach_only)
            .speed_khz(self.speed_khz)
            .openocd_target_cfg(self.openocd_target_cfg.clone())
            .confirm(self.confirm)
            .confirm_flash(self.confirm_flash)
            .confirm_chip_erase(self.confirm_chip_erase)
            .probe_open(self.probe_open)
            .elf(self.elf.clone())
            .svd(self.svd.clone())
            .depth(self.depth)
            .with_dry_run(self.dry_run)
    }
}

#[derive(Debug, Clone, Deserialize)]
struct BackendOptsParams {
    backend: BackendKind,
    #[serde(default)]
    opts: RpcOptions,
}

#[derive(Debug, Clone, Deserialize)]
struct StepParams {
    backend: BackendKind,
    count: u32,
    #[serde(default)]
    opts: RpcOptions,
}

#[derive(Debug, Clone, Deserialize)]
struct RtosTasksRpcParams {
    backend: BackendKind,
    #[serde(default)]
    halt: bool,
    #[serde(default)]
    rtos: Option<String>,
    #[serde(default)]
    opts: RpcOptions,
}

#[derive(Debug, Clone, Deserialize)]
struct CoreDumpRpcParams {
    backend: BackendKind,
    #[serde(default)]
    address: Option<u32>,
    #[serde(default)]
    length: Option<u32>,
    #[serde(default)]
    all_sram: bool,
    #[serde(default)]
    include_flash: bool,
    #[serde(default)]
    halt: bool,
    #[serde(default)]
    out: Option<String>,
    #[serde(default)]
    opts: RpcOptions,
}

#[derive(Debug, Clone, Deserialize)]
struct ReadMemParams {
    backend: BackendKind,
    address: u32,
    length: u64,
    #[serde(default)]
    opts: RpcOptions,
}

#[derive(Debug, Clone, Deserialize)]
struct WriteMemParams {
    backend: BackendKind,
    address: u32,
    data: Vec<u8>,
    #[serde(default)]
    opts: RpcOptions,
}

#[derive(Debug, Clone, Deserialize)]
struct BreakParams {
    backend: BackendKind,
    address: u32,
    #[serde(default)]
    opts: RpcOptions,
}

#[derive(Debug, Clone, Deserialize)]
struct FlashParams {
    backend: BackendKind,
    file: String,
    address: u32,
    #[serde(default)]
    length: u32,
    #[serde(default)]
    opts: RpcOptions,
}

#[derive(Debug, Clone, Deserialize)]
struct EraseParams {
    backend: BackendKind,
    #[serde(default)]
    chip_erase: bool,
    address: Option<u32>,
    length: Option<u32>,
    #[serde(default)]
    opts: RpcOptions,
}

#[derive(Debug, Clone, Deserialize)]
struct PlanParams {
    backend: BackendKind,
    command: String,
    action: Action,
    session: Option<SessionId>,
}

#[derive(Debug, Clone, Deserialize)]
struct SymbolParams {
    backend: BackendKind,
    name: Option<String>,
    address: Option<u32>,
    #[serde(default)]
    opts: RpcOptions,
}

#[derive(Debug, Clone, Deserialize)]
struct PeriphReadParams {
    backend: BackendKind,
    peripheral: String,
    register: Option<String>,
    #[serde(default)]
    opts: RpcOptions,
}

/// Normalize a daemon pipe name by trimming whitespace and stripping all leading
/// Windows named-pipe prefixes (`\\.\pipe\` or `//./pipe/`, case-insensitive).
///
/// Unix domain socket absolute paths (starting with `/` but not `//./pipe/`) are
/// preserved unchanged.
pub fn normalize_pipe_name(input: &str) -> String {
    // Besides canonical `\\.\pipe\` and `//./pipe/`, concatenating a prefix onto
    // an already-prefixed name can leave boundary fragments such as `\.` + `pipe\`
    // (in `\\.\pipe\\.\pipe\foo`) or `\\.\pipe/` (in `//./pipe/\\.\pipe/foo`).
    const PREFIXES: [&str; 8] = [
        r"\\.\pipe\",
        r"\\.\pipe/",
        "//./pipe/",
        "//./pipe\\",
        r"\.\pipe\",
        r"\.\pipe/",
        "/./pipe/",
        "/./pipe\\",
    ];
    let mut rest = input.trim();
    while let Some(prefix) = PREFIXES
        .iter()
        .find(|prefix| {
            rest.get(..prefix.len())
                .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
        })
        .copied()
    {
        rest = &rest[prefix.len()..];
    }
    rest.to_owned()
}

/// Resolve the daemon pipe/socket name: explicit flag > `EMBEDPILOT_DAEMON_PIPE`
/// > default per-user `embedpilot-<user>-<hash>`.
pub fn resolve_pipe_name(explicit: Option<&str>) -> String {
    if let Some(name) = explicit.map(str::trim).filter(|name| !name.is_empty()) {
        return normalize_pipe_name(name);
    }
    if let Ok(name) = std::env::var("EMBEDPILOT_DAEMON_PIPE") {
        let trimmed = name.trim();
        if !trimmed.is_empty() {
            return normalize_pipe_name(trimmed);
        }
    }
    let user = std::env::var("USERNAME")
        .or_else(|_| std::env::var("USER"))
        .unwrap_or_else(|_| "user".to_owned());
    let host = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_default();
    let sanitized: String = user
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-'))
        .take(16)
        .collect::<String>()
        .to_ascii_lowercase();
    let user_part = if sanitized.is_empty() {
        "user".to_owned()
    } else {
        sanitized
    };
    let hash = fnv1a64(format!("{user}@{host}").as_bytes());
    format!("embedpilot-{user_part}-{hash:08x}")
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

/// Human-readable endpoint string used in status/error messages.
pub fn endpoint_display(pipe_name: &str) -> String {
    #[cfg(windows)]
    {
        format!(r"\\.\pipe\{}", normalize_pipe_name(pipe_name))
    }
    #[cfg(not(windows))]
    {
        socket_path(pipe_name).display().to_string()
    }
}

#[cfg(not(windows))]
fn socket_path(pipe_name: &str) -> PathBuf {
    let path = Path::new(pipe_name);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::temp_dir().join(format!("{pipe_name}.sock"))
    }
}

fn socket_name(pipe_name: &str) -> Result<interprocess::local_socket::Name<'static>, ErrorInfo> {
    #[cfg(windows)]
    {
        use interprocess::local_socket::{GenericNamespaced, ToNsName as _};
        normalize_pipe_name(pipe_name)
            .to_ns_name::<GenericNamespaced>()
            .map_err(|err| {
                ErrorInfo::new(
                    codes::DAEMON_UNAVAILABLE,
                    ErrorCategory::Probe,
                    format!("无效的命名管道名 `{pipe_name}`：{err}"),
                )
                .next_action("使用 `embedpilot-<用户名>-<哈希>` 作为 `--pipe` 参数")
            })
    }
    #[cfg(not(windows))]
    {
        use interprocess::local_socket::{GenericFilePath, ToFsName as _};
        socket_path(pipe_name)
            .to_fs_name::<GenericFilePath>()
            .map_err(|err| {
                ErrorInfo::new(
                    codes::DAEMON_UNAVAILABLE,
                    ErrorCategory::Probe,
                    format!("无效的本地 socket 路径 `{pipe_name}`：{err}"),
                )
                .next_action("检查临时目录或 --pipe 路径")
            })
    }
}

fn connect_stream(pipe_name: &str, connect_timeout: Duration) -> Result<Stream, ErrorInfo> {
    let name = socket_name(pipe_name)?;
    let timeout = connect_timeout.max(Duration::from_millis(50));
    ConnectOptions::new()
        .name(name)
        .wait_mode(ConnectWaitMode::Timeout(timeout))
        .nonblocking_stream(false)
        .connect_sync()
        .map_err(|err| {
            ErrorInfo::daemon_unavailable(
                format!(
                    "连接本地 daemon 失败（{}）：{err}",
                    endpoint_display(pipe_name)
                ),
                "运行 `embedpilot daemon start` 启动常驻 daemon，或省略 --no-auto-daemon 允许自动拉起",
            )
        })
}

/// Client for the resident daemon IPC endpoint.
#[derive(Debug, Clone)]
pub struct DaemonClient {
    pipe_name: String,
}

impl DaemonClient {
    pub fn new(pipe_name: impl Into<String>) -> Self {
        Self {
            pipe_name: pipe_name.into(),
        }
    }

    pub fn pipe_name(&self) -> &str {
        &self.pipe_name
    }

    pub fn endpoint(&self) -> String {
        endpoint_display(&self.pipe_name)
    }

    /// Send one JSON-RPC request and wait for its response (bounded by timeout).
    pub fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, ErrorInfo> {
        let connect_timeout = timeout
            .min(Duration::from_secs(2))
            .max(Duration::from_millis(100));
        let stream = connect_stream(&self.pipe_name, connect_timeout)?;
        let io_timeout = if timeout.is_zero() {
            Duration::from_secs(5)
        } else {
            timeout.saturating_add(Duration::from_secs(5))
        };
        let _ = stream.set_recv_timeout(Some(io_timeout));
        let _ = stream.set_send_timeout(Some(io_timeout));

        let id = REQUEST_ID.fetch_add(1, Ordering::Relaxed);
        let request = RpcRequest {
            protocol_version: PROTOCOL_VERSION,
            id,
            method: method.to_owned(),
            params,
        };
        let mut payload = serde_json::to_string(&request)
            .map_err(|err| ErrorInfo::internal(format!("序列化 daemon 请求失败：{err}")))?;
        payload.push('\n');

        let mut reader = BufReader::new(stream);
        reader
            .get_mut()
            .write_all(payload.as_bytes())
            .map_err(|err| {
                ErrorInfo::daemon_unavailable(
                    format!("写入 daemon 请求失败：{err}"),
                    "确认 daemon 正在运行并重试",
                )
            })?;
        reader.get_mut().flush().map_err(|err| {
            ErrorInfo::daemon_unavailable(
                format!("刷新 daemon 请求失败：{err}"),
                "确认 daemon 正在运行并重试",
            )
        })?;

        let mut response_line = String::new();
        match reader.read_line(&mut response_line) {
            Ok(0) => {
                return Err(ErrorInfo::daemon_unavailable(
                    "daemon 在处理请求期间关闭了连接",
                    "检查 daemon 日志后重新执行 `embedpilot daemon start`",
                ));
            }
            Ok(_) => {}
            Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                return Err(ErrorInfo::timeout(format!(
                    "等待 daemon 响应 `{method}` 超时（{} ms）",
                    io_timeout.as_millis()
                )));
            }
            Err(err) => {
                return Err(ErrorInfo::daemon_unavailable(
                    format!("读取 daemon 响应失败：{err}"),
                    "确认 daemon 正在运行并重试",
                ));
            }
        }

        let response: RpcResponse =
            serde_json::from_str(response_line.trim_end()).map_err(|err| {
                ErrorInfo::protocol_error(format!("无法解析 daemon 响应 JSON：{err}"))
            })?;
        if response.protocol_version != PROTOCOL_VERSION {
            return Err(ErrorInfo::protocol_error(format!(
                "daemon 协议版本不匹配：期望 {PROTOCOL_VERSION}，实际 {}",
                response.protocol_version
            )));
        }
        if response.id != id {
            return Err(ErrorInfo::protocol_error(format!(
                "daemon 响应 id 不匹配：期望 {id}，实际 {}",
                response.id
            )));
        }
        if let Some(error) = response.error {
            return Err(error);
        }
        response
            .result
            .ok_or_else(|| ErrorInfo::protocol_error("daemon 响应缺少 result 字段"))
    }

    pub fn is_running(&self) -> bool {
        self.request("ping", json!({}), Duration::from_secs(1))
            .is_ok()
    }

    pub fn status(&self) -> Result<DaemonStatusReport, ErrorInfo> {
        let value = self.request("status", json!({}), Duration::from_secs(3))?;
        serde_json::from_value(value)
            .map_err(|err| ErrorInfo::protocol_error(format!("无法解析 daemon status 响应：{err}")))
    }

    pub fn shutdown(&self) -> Result<Value, ErrorInfo> {
        self.request("shutdown", json!({}), Duration::from_secs(5))
    }
}

/// Configuration to launch an in-process daemon IPC server.
pub struct DaemonServerConfig {
    pub pipe_name: String,
    pub daemon: Daemon,
}

struct ServerState {
    daemon: Arc<Mutex<Daemon>>,
    started_at_ms: u64,
    pid: u32,
    endpoint: String,
    shutdown: Arc<AtomicBool>,
    web_slot: Arc<Mutex<Option<crate::web::WebServerHandle>>>,
}

/// Handle to a running daemon IPC server (used both by `daemon run` and tests).
pub struct RunningDaemonServer {
    pipe_name: String,
    endpoint: String,
    pid: u32,
    shutdown: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
    web_slot: Arc<Mutex<Option<crate::web::WebServerHandle>>>,
}

impl RunningDaemonServer {
    pub fn start(config: DaemonServerConfig) -> Result<Self, ErrorInfo> {
        let listener = create_listener(&config.pipe_name)?;
        listener
            .set_nonblocking(ListenerNonblockingMode::Accept)
            .map_err(|err| {
                ErrorInfo::new(
                    codes::DAEMON_UNAVAILABLE,
                    ErrorCategory::Probe,
                    format!("无法将 daemon 监听器设为非阻塞：{err}"),
                )
            })?;

        let pid = std::process::id();
        let endpoint = endpoint_display(&config.pipe_name);
        let shutdown = Arc::new(AtomicBool::new(false));
        let daemon_arc = Arc::new(Mutex::new(config.daemon));
        let (web_enabled, web_port) = {
            let d = daemon_arc.lock().unwrap_or_else(|p| p.into_inner());
            (d.web_enabled, d.web_port)
        };
        let web_slot: Arc<Mutex<Option<crate::web::WebServerHandle>>> = Arc::new(Mutex::new(None));
        if web_enabled {
            match crate::web::ensure_web_server(&daemon_arc, &web_slot, Some(web_port)) {
                Ok(_) => {}
                Err(err) => {
                    eprintln!(
                        "embedpilot daemon warning: 启动 Web GUI 服务失败（不影响 IPC）：{}",
                        err.message
                    );
                }
            }
        }
        let state = Arc::new(ServerState {
            daemon: daemon_arc,
            started_at_ms: now_unix_ms(),
            pid,
            endpoint: endpoint.clone(),
            shutdown: Arc::clone(&shutdown),
            web_slot: Arc::clone(&web_slot),
        });

        let loop_state = Arc::clone(&state);
        let join = std::thread::spawn(move || {
            while !loop_state.shutdown.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok(stream) => {
                        let _ = stream.set_recv_timeout(Some(Duration::from_secs(60)));
                        let _ = stream.set_send_timeout(Some(Duration::from_secs(60)));
                        let st = Arc::clone(&loop_state);
                        std::thread::spawn(move || handle_client(stream, &st));
                    }
                    Err(err) if err.kind() == ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(15));
                    }
                    Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                    Err(_) => {
                        std::thread::sleep(Duration::from_millis(50));
                    }
                }
            }
            if let Ok(mut daemon) = loop_state.daemon.lock() {
                daemon.shutdown();
            }
            // Close Web listener & all WS client sockets promptly on daemon shutdown.
            if let Ok(mut slot) = loop_state.web_slot.lock() {
                slot.take();
            }
        });

        Ok(Self {
            pipe_name: config.pipe_name,
            endpoint,
            pid,
            shutdown,
            join: Some(join),
            web_slot,
        })
    }

    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    pub fn pipe_name(&self) -> &str {
        &self.pipe_name
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Block until the server shuts down (foreground `daemon run`).
    pub fn wait(mut self) {
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }

    /// Request graceful shutdown and wait for the accept loop to exit.
    pub fn shutdown(mut self) {
        self.signal_and_join();
    }

    fn signal_and_join(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for RunningDaemonServer {
    fn drop(&mut self) {
        self.signal_and_join();
        // Ensure Web accept + worker threads and listening socket are closed before drop returns.
        if let Ok(mut guard) = self.state_web_slot().lock() {
            guard.take();
        }
    }
}

impl RunningDaemonServer {
    fn state_web_slot(&self) -> Arc<Mutex<Option<crate::web::WebServerHandle>>> {
        Arc::clone(&self.web_slot)
    }
}

fn create_listener(pipe_name: &str) -> Result<interprocess::local_socket::Listener, ErrorInfo> {
    let name = socket_name(pipe_name)?;
    match ListenerOptions::new().name(name).create_sync() {
        Ok(listener) => Ok(listener),
        Err(err) if err.kind() == ErrorKind::AddrInUse => {
            #[cfg(not(windows))]
            {
                // Distinguish a live daemon from a stale socket file.
                if connect_stream(pipe_name, Duration::from_millis(100)).is_ok() {
                    return Err(ErrorInfo::new(
                        codes::DAEMON_UNAVAILABLE,
                        ErrorCategory::Probe,
                        format!("daemon 已在 {} 上运行", endpoint_display(pipe_name)),
                    ));
                }
                let _ = std::fs::remove_file(socket_path(pipe_name));
                let name = socket_name(pipe_name)?;
                ListenerOptions::new()
                    .name(name)
                    .create_sync()
                    .map_err(|err| {
                        ErrorInfo::new(
                            codes::DAEMON_UNAVAILABLE,
                            ErrorCategory::Probe,
                            format!("无法监听 {}：{err}", endpoint_display(pipe_name)),
                        )
                    })
            }
            #[cfg(windows)]
            {
                Err(ErrorInfo::new(
                    codes::DAEMON_UNAVAILABLE,
                    ErrorCategory::Probe,
                    format!("daemon 已在 {} 上运行：{err}", endpoint_display(pipe_name)),
                )
                .next_action("直接使用现有 daemon，或执行 `embedpilot daemon stop` 后再启动"))
            }
        }
        Err(err) => Err(ErrorInfo::new(
            codes::DAEMON_UNAVAILABLE,
            ErrorCategory::Probe,
            format!(
                "无法监听 daemon 端点 {}：{err}",
                endpoint_display(pipe_name)
            ),
        )),
    }
}

fn handle_client(stream: Stream, state: &Arc<ServerState>) {
    let mut reader = BufReader::new(stream);
    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(err)
                if matches!(
                    err.kind(),
                    ErrorKind::WouldBlock
                        | ErrorKind::TimedOut
                        | ErrorKind::BrokenPipe
                        | ErrorKind::UnexpectedEof
                        | ErrorKind::ConnectionReset
                ) =>
            {
                break;
            }
            Err(_) => break,
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let (response, should_shutdown) = match serde_json::from_str::<RpcRequest>(trimmed) {
            Ok(request) => {
                let id = request.id;
                let is_shutdown = request.method == "shutdown";
                let response = if request.protocol_version != PROTOCOL_VERSION {
                    RpcResponse {
                        protocol_version: PROTOCOL_VERSION,
                        id,
                        result: None,
                        error: Some(ErrorInfo::protocol_error(format!(
                            "不支持的协议版本 {}（当前 {PROTOCOL_VERSION}）",
                            request.protocol_version
                        ))),
                    }
                } else {
                    match dispatch(state, &request.method, request.params, Some(request.id)) {
                        Ok(result) => RpcResponse {
                            protocol_version: PROTOCOL_VERSION,
                            id,
                            result: Some(result),
                            error: None,
                        },
                        Err(error) => RpcResponse {
                            protocol_version: PROTOCOL_VERSION,
                            id,
                            result: None,
                            error: Some(error),
                        },
                    }
                };
                (response, is_shutdown)
            }
            Err(err) => (
                RpcResponse {
                    protocol_version: PROTOCOL_VERSION,
                    id: 0,
                    result: None,
                    error: Some(ErrorInfo::invalid_argument(format!(
                        "无法解析 RPC 请求 JSON：{err}"
                    ))),
                },
                false,
            ),
        };

        let mut payload = match serde_json::to_string(&response) {
            Ok(text) => text,
            Err(_) => break,
        };
        payload.push('\n');
        if reader.get_mut().write_all(payload.as_bytes()).is_err() {
            break;
        }
        let _ = reader.get_mut().flush();
        if should_shutdown {
            state.shutdown.store(true, Ordering::SeqCst);
            break;
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
struct RttRpcParams {
    backend: BackendKind,
    rtt: crate::m3_ops::RttParams,
    #[serde(default)]
    opts: RpcOptions,
}

#[derive(Debug, Clone, Deserialize)]
struct RttWriteRpcParams {
    backend: BackendKind,
    rtt_write: crate::m3_ops::RttWriteParams,
    #[serde(default)]
    opts: RpcOptions,
}

#[derive(Debug, Clone, Deserialize)]
struct TaskIdParams {
    task_id: String,
}

#[derive(Debug, Clone, Deserialize)]
struct SerialCaptureRpcParams {
    backend: BackendKind,
    serial: crate::m3_ops::SerialCaptureParams,
    #[serde(default)]
    opts: RpcOptions,
}

#[derive(Debug, Clone, Deserialize)]
struct SerialWriteRpcParams {
    backend: BackendKind,
    serial: crate::m3_ops::SerialWriteParams,
    #[serde(default)]
    opts: RpcOptions,
}

#[derive(Debug, Clone, Deserialize)]
struct SampleRpcParams {
    backend: BackendKind,
    sample: crate::m3_ops::SampleParams,
    #[serde(default)]
    opts: RpcOptions,
}

fn parse_params<T: for<'de> Deserialize<'de>>(params: Value, method: &str) -> Result<T, ErrorInfo> {
    serde_json::from_value(params)
        .map_err(|err| ErrorInfo::invalid_argument(format!("RPC `{method}` 参数无效：{err}")))
}

fn to_value<T: Serialize>(value: T, method: &str) -> Result<Value, ErrorInfo> {
    serde_json::to_value(value)
        .map_err(|err| ErrorInfo::internal(format!("RPC `{method}` 结果序列化失败：{err}")))
}

fn dispatch(
    state: &Arc<ServerState>,
    method: &str,
    params: Value,
    request_id: Option<u64>,
) -> Result<Value, ErrorInfo> {
    let started = std::time::Instant::now();
    let result = dispatch_inner(state, method, params.clone());
    if !matches!(method, "ping" | "status" | "task_wait" | "shutdown") {
        let duration_ms = started.elapsed().as_millis() as u64;
        let (audit_logger, session_id, probe_serial, backend_label) = {
            let d = state.daemon.lock().unwrap_or_else(|e| e.into_inner());
            let explicit_sid = params
                .get("opts")
                .and_then(|o| o.get("session"))
                .and_then(Value::as_str)
                .or_else(|| params.get("session").and_then(Value::as_str));
            let resolved_sid = result
                .as_ref()
                .ok()
                .and_then(|v| v.get("session_id"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            let sid = resolved_sid
                .or_else(|| explicit_sid.map(str::to_owned))
                .unwrap_or_default();
            let rec = if sid.is_empty() {
                None
            } else {
                d.sessions.get(&ep_core::SessionId::new(sid.clone()))
            };
            let ps = rec.and_then(|r| r.probe_serial.clone());
            let bk = rec
                .map(|r| r.backend_kind.as_str().to_owned())
                .or_else(|| {
                    params
                        .get("backend")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .unwrap_or_else(|| "local".to_owned());
            (d.audit_logger(), sid.clone(), ps, bk)
        };
        if matches!(method, "halt" | "run" | "step" | "reset" | "state") && !session_id.is_empty() {
            if let Ok(d) = state.daemon.lock() {
                d.publish_session_event(&ep_core::SessionId::new(session_id.clone()), method);
            }
        }
        let safety_level = crate::audit::classify_rpc_safety(method, &params);
        let opts_val = params.get("opts").unwrap_or(&params);
        let confirmed = opts_val
            .get("confirm")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let confirm_flash = opts_val
            .get("confirm_flash")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let confirm_chip_erase = opts_val
            .get("confirm_chip_erase")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let outcome_str = match &result {
            Ok(_) => "ok".to_owned(),
            Err(err) => err.code.clone(),
        };
        let exit_code = crate::audit::exit_code_for_outcome(&result);
        audit_logger.record(&crate::audit::AuditEntry {
            ts: ep_core::time::now_rfc3339(),
            ts_ms: now_unix_ms(),
            request_id,
            session_id,
            method: method.to_owned(),
            safety_level,
            confirmed,
            confirm_flash,
            confirm_chip_erase,
            args_summary: crate::audit::summarize_args(method, &params),
            outcome: outcome_str,
            exit_code,
            duration_ms,
            probe_serial,
            backend: backend_label,
        });
    }
    result
}

fn dispatch_inner(
    state: &Arc<ServerState>,
    method: &str,
    params: Value,
) -> Result<Value, ErrorInfo> {
    if method == "ping" {
        return Ok(json!({
            "ok": true,
            "protocol_version": PROTOCOL_VERSION,
            "pid": state.pid,
            "endpoint": state.endpoint,
        }));
    }
    if method == "web_info" {
        #[derive(Deserialize)]
        struct WebInfoParams {
            #[serde(default)]
            start: bool,
        }
        let p: WebInfoParams =
            serde_json::from_value(params).unwrap_or(WebInfoParams { start: false });
        let already = state
            .web_slot
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|h| h.info()));
        if let Some(info) = already {
            let mut v = info;
            if let Some(obj) = v.as_object_mut() {
                obj.insert("endpoint".to_owned(), json!(state.endpoint));
            }
            return Ok(v);
        }
        if p.start {
            let mut info = crate::web::ensure_web_server(&state.daemon, &state.web_slot, None)?;
            if let Some(obj) = info.as_object_mut() {
                obj.insert("endpoint".to_owned(), json!(state.endpoint));
            }
            return Ok(info);
        }
        return Ok(json!({
            "running": false,
            "listen": "127.0.0.1",
            "port": null,
            "url": null,
            "token": null,
            "endpoint": state.endpoint,
        }));
    }
    if method == "shutdown" {
        return Ok(json!({
            "shutting_down": true,
            "endpoint": state.endpoint,
        }));
    }

    if method == "task_wait" {
        #[derive(Deserialize)]
        struct TaskWaitParams {
            task_id: String,
            #[serde(default)]
            timeout_ms: Option<u64>,
        }
        let p: TaskWaitParams = parse_params(params, method)?;
        let tasks = {
            let d = state.daemon.lock().unwrap_or_else(|e| e.into_inner());
            d.shared_tasks()
        };
        let timeout = Duration::from_millis(p.timeout_ms.unwrap_or(1000).min(60_000));
        return to_value(
            crate::m3_ops::wait_task_status(&tasks, &p.task_id, timeout)?,
            method,
        );
    }

    let mut daemon = state
        .daemon
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    match method {
        "status" => {
            let report = DaemonStatusReport {
                running: true,
                pid: Some(state.pid),
                endpoint: state.endpoint.clone(),
                protocol_version: PROTOCOL_VERSION,
                uptime_ms: now_unix_ms().saturating_sub(state.started_at_ms),
                version: env!("CARGO_PKG_VERSION").to_owned(),
                active_sessions: daemon.active_sessions(),
                active_leases: daemon.active_leases(),
                safety_policy_defaults: daemon.safety_policy_summary(),
            };
            to_value(report, method)
        }
        "doctor" => {
            let p: BackendOptsParams = parse_params(params, method)?;
            let opts = p.opts.to_call_options();
            to_value(daemon.doctor(p.backend, &opts)?, method)
        }
        "connect" => {
            let p: BackendOptsParams = parse_params(params, method)?;
            let opts = p.opts.to_call_options();
            to_value(daemon.connect(p.backend, &opts)?, method)
        }
        "disconnect" => {
            let p: BackendOptsParams = parse_params(params, method)?;
            let opts = p.opts.to_call_options();
            to_value(daemon.disconnect(p.backend, &opts)?, method)
        }
        "halt" => {
            let p: BackendOptsParams = parse_params(params, method)?;
            let opts = p.opts.to_call_options();
            to_value(daemon.halt(p.backend, &opts)?, method)
        }
        "run" => {
            let p: BackendOptsParams = parse_params(params, method)?;
            let opts = p.opts.to_call_options();
            to_value(daemon.resume(p.backend, &opts)?, method)
        }
        "step" => {
            let p: StepParams = parse_params(params, method)?;
            let opts = p.opts.to_call_options();
            to_value(daemon.step(p.backend, p.count, &opts)?, method)
        }
        "reset" => {
            let p: BackendOptsParams = parse_params(params, method)?;
            let opts = p.opts.to_call_options();
            to_value(daemon.reset(p.backend, &opts)?, method)
        }
        "state" => {
            let p: BackendOptsParams = parse_params(params, method)?;
            let opts = p.opts.to_call_options();
            to_value(daemon.state(p.backend, &opts)?, method)
        }
        "diagnose" => {
            let p: BackendOptsParams = parse_params(params, method)?;
            let opts = p.opts.to_call_options();
            to_value(daemon.diagnose(p.backend, &opts)?, method)
        }
        "rtos_tasks" => {
            let p: RtosTasksRpcParams = parse_params(params, method)?;
            let opts = p.opts.to_call_options();
            let filter: ep_target::RtosFilter = p
                .rtos
                .as_deref()
                .unwrap_or("auto")
                .parse()
                .map_err(ErrorInfo::invalid_argument)?;
            to_value(
                daemon.rtos_tasks_with_filter(p.backend, p.halt, filter, &opts)?,
                method,
            )
        }
        "core_dump" => {
            let p: CoreDumpRpcParams = parse_params(params, method)?;
            let opts = p.opts.to_call_options();
            let args = crate::rtos_ops::CoreDumpArgs {
                address: p.address,
                length: p.length,
                all_sram: p.all_sram,
                include_flash: p.include_flash,
                halt: p.halt,
                out: p.out,
            };
            to_value(daemon.core_dump(p.backend, &args, &opts)?, method)
        }
        "symbol" => {
            let p: SymbolParams = parse_params(params, method)?;
            let opts = p.opts.to_call_options();
            to_value(daemon.symbol(p.backend, p.name, p.address, &opts)?, method)
        }
        "periph_read" => {
            let p: PeriphReadParams = parse_params(params, method)?;
            let opts = p.opts.to_call_options();
            to_value(
                daemon.periph_read(p.backend, &p.peripheral, p.register.as_deref(), &opts)?,
                method,
            )
        }
        "debug_fake_hook" => {
            let p: crate::daemon::FakeHookParams = parse_params(params, method)?;
            daemon.debug_fake_hook(p)
        }
        "read_mem" => {
            let p: ReadMemParams = parse_params(params, method)?;
            let opts = p.opts.to_call_options();
            let length = usize::try_from(p.length)
                .map_err(|_| ErrorInfo::invalid_argument("read-mem length 超出平台 usize 范围"))?;
            to_value(
                daemon.read_memory(p.backend, p.address, length, &opts)?,
                method,
            )
        }
        "write_mem" => {
            let p: WriteMemParams = parse_params(params, method)?;
            let opts = p.opts.to_call_options();
            to_value(
                daemon.write_memory(p.backend, p.address, &p.data, &opts)?,
                method,
            )
        }
        "flash" => {
            let p: FlashParams = parse_params(params, method)?;
            let opts = p.opts.to_call_options();
            to_value(
                daemon.flash_program(p.backend, p.file, p.address, p.length, &opts)?,
                method,
            )
        }
        "erase" => {
            let p: EraseParams = parse_params(params, method)?;
            let opts = p.opts.to_call_options();
            if p.chip_erase {
                to_value(daemon.chip_erase(p.backend, &opts)?, method)
            } else {
                let address = p.address.ok_or_else(|| {
                    ErrorInfo::invalid_argument("erase 需要 --all 或同时提供 --address 与 --length")
                })?;
                let length = p.length.ok_or_else(|| {
                    ErrorInfo::invalid_argument("erase 需要 --all 或同时提供 --address 与 --length")
                })?;
                to_value(
                    daemon.flash_erase(p.backend, address, length, &opts)?,
                    method,
                )
            }
        }
        "break_set" => {
            let p: BreakParams = parse_params(params, method)?;
            let opts = p.opts.to_call_options();
            to_value(daemon.set_breakpoint(p.backend, p.address, &opts)?, method)
        }
        "break_clear" => {
            let p: BreakParams = parse_params(params, method)?;
            let opts = p.opts.to_call_options();
            to_value(
                daemon.clear_breakpoint(p.backend, p.address, &opts)?,
                method,
            )
        }
        "break_list" => {
            let p: BackendOptsParams = parse_params(params, method)?;
            let opts = p.opts.to_call_options();
            to_value(daemon.list_breakpoints(p.backend, &opts)?, method)
        }
        "rtt_read" => {
            let p: RttRpcParams = parse_params(params, method)?;
            let opts = p.opts.to_call_options();
            to_value(daemon.rtt_read(p.backend, p.rtt, &opts)?, method)
        }
        "rtt_write" => {
            let p: RttWriteRpcParams = parse_params(params, method)?;
            to_value(
                daemon.rtt_write(p.backend, p.rtt_write, &p.opts.to_call_options())?,
                method,
            )
        }
        "rtt_stream_start" => {
            let p: RttRpcParams = parse_params(params, method)?;
            let opts = p.opts.to_call_options();
            to_value(daemon.rtt_stream_start(p.backend, p.rtt, &opts)?, method)
        }
        "rtt_stop" => {
            let p: BackendOptsParams = parse_params(params, method)?;
            to_value(
                daemon.rtt_stop(p.backend, &p.opts.to_call_options())?,
                method,
            )
        }
        "task_status" => {
            let p: TaskIdParams = parse_params(params, method)?;
            to_value(daemon.task_status(&p.task_id)?, method)
        }
        "serial_list" => to_value(daemon.serial_list()?, method),
        "serial_capture_start" => {
            let p: SerialCaptureRpcParams = parse_params(params, method)?;
            let opts = p.opts.to_call_options();
            to_value(
                daemon.serial_capture_start(p.backend, p.serial, &opts)?,
                method,
            )
        }
        "serial_write" => {
            let p: SerialWriteRpcParams = parse_params(params, method)?;
            let opts = p.opts.to_call_options();
            to_value(daemon.serial_write(p.backend, p.serial, &opts)?, method)
        }
        "serial_stop" => {
            let p: BackendOptsParams = parse_params(params, method)?;
            to_value(
                daemon.serial_stop(p.backend, &p.opts.to_call_options())?,
                method,
            )
        }
        "sample_start" => {
            let p: SampleRpcParams = parse_params(params, method)?;
            let opts = p.opts.to_call_options();
            to_value(daemon.sample_start(p.backend, p.sample, &opts)?, method)
        }
        "sample_stop" => {
            let p: BackendOptsParams = parse_params(params, method)?;
            to_value(
                daemon.sample_stop(p.backend, &p.opts.to_call_options())?,
                method,
            )
        }
        "swo_read" => {
            let p: BackendOptsParams = parse_params(params, method)?;
            to_value(
                daemon.read_swo(p.backend, &p.opts.to_call_options())?,
                method,
            )
        }
        "plan" => {
            let p: PlanParams = parse_params(params, method)?;
            let plan = daemon.plan(p.backend, &p.command, p.action, p.session.as_ref());
            to_value(plan, method)
        }
        "audit_list" => {
            #[derive(Deserialize)]
            struct AuditListParams {
                #[serde(default)]
                session: Option<String>,
                #[serde(default)]
                limit: Option<usize>,
                #[serde(default)]
                safety_level: Option<String>,
            }
            let p: AuditListParams = parse_params(params, method)?;
            let level = match p.safety_level.as_deref() {
                Some(raw) if !raw.trim().is_empty() => Some(crate::audit::parse_safety_level(raw)?),
                _ => None,
            };
            let report = crate::audit::read_audit_list(
                daemon.audit_logger().dir(),
                p.session.as_deref(),
                p.limit.unwrap_or(crate::audit::DEFAULT_AUDIT_LIMIT),
                level,
            )?;
            to_value(report, method)
        }
        other => Err(ErrorInfo::invalid_argument(format!(
            "未知 daemon RPC 方法 `{other}`"
        ))),
    }
}

/// Convenience helper to convert an optional timeout into a millisecond budget.
pub fn timeout_secs_to_ms(secs: u64) -> u64 {
    secs.saturating_mul(1_000)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::time::Instant;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn unique_pipe(tag: &str) -> String {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        format!(
            "embedpilot-ipc-unit-{tag}-{}-{}-{}",
            std::process::id(),
            now_unix_ms(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        )
    }

    fn raw_round_trip(pipe: &str, request: &RpcRequest) -> RpcResponse {
        let stream = connect_stream(pipe, Duration::from_secs(1)).expect("raw connect");
        let _ = stream.set_recv_timeout(Some(Duration::from_secs(2)));
        let _ = stream.set_send_timeout(Some(Duration::from_secs(2)));
        let mut reader = BufReader::new(stream);
        let mut line = serde_json::to_string(request).unwrap();
        line.push('\n');
        reader.get_mut().write_all(line.as_bytes()).unwrap();
        reader.get_mut().flush().unwrap();
        let mut response_line = String::new();
        reader.read_line(&mut response_line).unwrap();
        serde_json::from_str(response_line.trim()).expect("valid RPC response JSON")
    }

    #[test]
    fn rpc_envelope_protocol_version_id_method_and_errors() {
        let pipe = unique_pipe("proto");
        let server = RunningDaemonServer::start(DaemonServerConfig {
            pipe_name: pipe.clone(),
            daemon: Daemon::new(),
        })
        .unwrap();
        let client = DaemonClient::new(&pipe);

        // Client request: protocol_version/id are attached and checked.
        let pong = client
            .request("ping", json!({}), Duration::from_secs(2))
            .unwrap();
        assert_eq!(pong["ok"], true);
        assert_eq!(pong["protocol_version"], PROTOCOL_VERSION);
        assert_eq!(pong["pid"], std::process::id());
        assert!(pong["endpoint"].as_str().unwrap().contains(&pipe));

        // Raw mismatched protocol version -> structured PROTOCOL_ERROR, id echoed.
        let mismatch = raw_round_trip(
            &pipe,
            &RpcRequest {
                protocol_version: PROTOCOL_VERSION + 1,
                id: 77,
                method: "ping".to_owned(),
                params: json!({}),
            },
        );
        assert_eq!(mismatch.protocol_version, PROTOCOL_VERSION);
        assert_eq!(mismatch.id, 77);
        assert!(mismatch.result.is_none());
        let err = mismatch.error.expect("protocol error");
        assert_eq!(err.code, codes::PROTOCOL_ERROR);
        assert_eq!(err.category, ErrorCategory::Probe);
        assert!(err.retryable);

        // Raw valid request preserves id and returns a result without error.
        let status_resp = raw_round_trip(
            &pipe,
            &RpcRequest {
                protocol_version: PROTOCOL_VERSION,
                id: 4242,
                method: "status".to_owned(),
                params: json!({}),
            },
        );
        assert_eq!(status_resp.id, 4242);
        assert!(status_resp.error.is_none());
        let result = status_resp.result.expect("status result");
        assert_eq!(result["running"], true);
        assert_eq!(result["protocol_version"], PROTOCOL_VERSION);

        // Unknown method -> INVALID_ARGUMENT usage error (exit 1).
        let err = client
            .request("not_a_method", json!({}), Duration::from_secs(2))
            .unwrap_err();
        assert_eq!(err.code, codes::INVALID_ARGUMENT);
        assert_eq!(err.category, ErrorCategory::Usage);
        assert_eq!(err.exit_code().as_i32(), 1);

        // Malformed params -> structured INVALID_ARGUMENT, daemon stays alive.
        let err = client
            .request(
                "step",
                json!({"backend": "fake", "count": "not-a-number"}),
                Duration::from_secs(2),
            )
            .unwrap_err();
        assert_eq!(err.code, codes::INVALID_ARGUMENT);
        assert_eq!(err.category, ErrorCategory::Usage);
        let status = client.status().unwrap();
        assert!(status.running);
        assert_eq!(status.protocol_version, PROTOCOL_VERSION);

        // shutdown RPC stops the accept loop cleanly.
        let shutdown = client.shutdown().unwrap();
        assert_eq!(shutdown["shutting_down"], true);
        drop(server);
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && client.is_running() {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!client.is_running());
    }

    #[test]
    fn rpc_options_map_timeout_session_probe_and_confirmation_flags() {
        let opts = RpcOptions {
            timeout_ms: Some(0),
            session: Some(SessionId::new("sess-rpc")),
            probe: Some("jlink:000069745445".to_owned()),
            target: Some("GD32F303VE".to_owned()),
            attach_only: true,
            speed_khz: None,
            openocd_target_cfg: None,
            confirm: true,
            confirm_flash: true,
            confirm_chip_erase: false,
            probe_open: true,
            elf: Some("build/app.axf".to_owned()),
            svd: Some("GD32F30x_HD.svd".to_owned()),
            depth: Some(4),
            dry_run: false,
        };
        let mapped = opts.to_call_options();
        assert_eq!(mapped.timeout, Duration::ZERO);
        assert_eq!(mapped.session, Some(SessionId::new("sess-rpc")));
        assert_eq!(mapped.probe.as_deref(), Some("jlink:000069745445"));
        assert_eq!(mapped.target.as_deref(), Some("GD32F303VE"));
        assert!(mapped.attach_only);
        assert!(mapped.confirm);
        assert!(mapped.confirm_flash);
        assert!(!mapped.confirm_chip_erase);
        assert!(mapped.probe_open);
        assert_eq!(mapped.elf.as_deref(), Some("build/app.axf"));
        assert_eq!(mapped.svd.as_deref(), Some("GD32F30x_HD.svd"));
        assert_eq!(mapped.depth, Some(4));
        assert!(!RpcOptions::default().to_call_options().probe_open);
        assert_eq!(
            RpcOptions::default().to_call_options().timeout,
            Duration::from_secs(30)
        );
        assert_eq!(
            RpcOptions {
                timeout_ms: Some(1500),
                ..RpcOptions::default()
            }
            .to_call_options()
            .timeout,
            Duration::from_millis(1500)
        );
    }

    #[test]
    fn resolve_pipe_name_prefers_explicit_then_default() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let prev_env = std::env::var("EMBEDPILOT_DAEMON_PIPE").ok();
        std::env::remove_var("EMBEDPILOT_DAEMON_PIPE");

        assert_eq!(resolve_pipe_name(Some("explicit-pipe")), "explicit-pipe");
        let default = resolve_pipe_name(None);
        assert!(default.starts_with("embedpilot-"));
        assert!(default.contains('-'));
        assert!(endpoint_display("explicit-pipe").contains("explicit-pipe"));

        if let Some(value) = prev_env {
            std::env::set_var("EMBEDPILOT_DAEMON_PIPE", value);
        }
    }

    #[test]
    fn normalize_pipe_name_strips_repeated_and_mixed_prefixes() {
        for (input, expected) in [
            (r"\\.\pipe\foo", "foo"),
            (r"\\.\pipe\\.\pipe\foo", "foo"),
            ("//./pipe/foo", "foo"),
            (r"\\.\PIPE\foo", "foo"),
            ("//./pipe/\\\\.\\pipe/foo", "foo"),
            (r"\\.\pipe//./pipe/foo", "foo"),
            (r"//./PIPE/\\.\PiPe/foo", "foo"),
            (
                r"  \\.\pipe\\.\PIPE\embedpilot-test-1  ",
                "embedpilot-test-1",
            ),
            ("embedpilot-test-1", "embedpilot-test-1"),
            ("/tmp/embedpilot-test.sock", "/tmp/embedpilot-test.sock"),
            ("//server/share/foo", "//server/share/foo"),
        ] {
            assert_eq!(normalize_pipe_name(input), expected, "input: {input:?}");
        }

        #[cfg(windows)]
        for input in [
            r"\\.\pipe\foo",
            r"\\.\pipe\\.\pipe\foo",
            "//./pipe/foo",
            r"\\.\PIPE\foo",
        ] {
            assert_eq!(endpoint_display(input), r"\\.\pipe\foo");
        }
        #[cfg(windows)]
        assert_eq!(
            endpoint_display(r"\\.\pipe\\.\pipe\embedpilot-test-1"),
            r"\\.\pipe\embedpilot-test-1"
        );
    }

    #[test]
    fn resolve_pipe_name_normalizes_explicit_and_env_consistently() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let prev_env = std::env::var("EMBEDPILOT_DAEMON_PIPE").ok();

        std::env::remove_var("EMBEDPILOT_DAEMON_PIPE");
        let from_explicit = resolve_pipe_name(Some(r"\\.\pipe\foo"));
        assert_eq!(from_explicit, "foo");

        std::env::set_var("EMBEDPILOT_DAEMON_PIPE", r"\\.\pipe\foo");
        let from_env = resolve_pipe_name(None);
        assert_eq!(from_env, from_explicit);
        assert_eq!(from_env, "foo");

        std::env::set_var("EMBEDPILOT_DAEMON_PIPE", "unused");
        assert_eq!(resolve_pipe_name(Some(r"//./pipe/foo")), "foo");

        match prev_env {
            Some(value) => std::env::set_var("EMBEDPILOT_DAEMON_PIPE", value),
            None => std::env::remove_var("EMBEDPILOT_DAEMON_PIPE"),
        }
    }
}
