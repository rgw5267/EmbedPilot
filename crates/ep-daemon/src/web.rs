//! M5 embedded Web GUI server: loopback HTTP/1.1 + RFC6455 WebSocket + REST bridge.
//!
//! - Uses `std::net::TcpListener` bound strictly to `127.0.0.1:<port>` (default
//!   port 0 = OS-assigned ephemeral port), `httparse` for HTTP request parsing,
//!   `sha1`+`base64` for RFC6455 handshake, and `tungstenite` (`from_raw_socket`)
//!   for WebSocket framing. Pure `std::thread` synchronous architecture.
//! - Static assets (`index.html`, `app.js`, `style.css`) are embedded at compile
//!   time via `include_str!` (tracked by `build.rs`) — zero filesystem/CWD/CDN dependency.
//! - All `/api/*` and `/ws` endpoints require the per-start random 32-byte hex token.
//! - `Host` and `Origin` headers are validated to prevent DNS rebinding and CSRF.

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::TryRecvError;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use base64::Engine as _;
use ep_core::{codes, time::now_unix_ms, BackendKind, ErrorCategory, ErrorInfo, SessionId};
use serde_json::{json, Value};
use sha1::{Digest, Sha1};
use tungstenite::protocol::{Message, Role, WebSocket, WebSocketConfig};

use crate::audit::AuditLogger;
use crate::daemon::{CallOptions, Daemon, DiagnosisCacheEntry, SessionOpLockInner};
use crate::event_bus::{EventBus, Subscription};
use crate::ipc::PROTOCOL_VERSION;
use crate::m3_ops::{RttParams, SampleParams};

pub const INDEX_HTML: &str = include_str!("../../../web/index.html");
pub const APP_JS: &str = include_str!("../../../web/app.js");
pub const STYLE_CSS: &str = include_str!("../../../web/style.css");

pub const ENV_NO_WEB: &str = "EMBEDPILOT_NO_WEB";
pub const ENV_WEB_PORT: &str = "EMBEDPILOT_WEB_PORT";

const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_BODY_BYTES: usize = 1024 * 1024;
const SESSION_OP_TIMEOUT: Duration = Duration::from_secs(2);

pub const ACTION_WHITELIST: &[&str] = &[
    "doctor",
    "state",
    "diagnose",
    "read_mem",
    "run",
    "halt",
    "reset",
    "break_set",
    "break_clear",
    "rtt_read",
    "sample_start",
    "sample_stop",
    "rtt_stream_start",
    "rtt_stop",
];

/// Shared context used by Web worker threads to serve REST and WS requests.
#[derive(Clone)]
pub struct WebContext {
    pub daemon: Arc<Mutex<Daemon>>,
    pub started_at_ms: u64,
    pub pid: u32,
    pub endpoint: String,
    pub port: u16,
    pub token: String,
    pub shutdown: Arc<AtomicBool>,
    pub event_bus: EventBus,
    pub op_locks: Arc<Mutex<HashMap<SessionId, Arc<SessionOpLockInner>>>>,
    pub diagnoses_cache: Arc<Mutex<VecDeque<DiagnosisCacheEntry>>>,
    pub samples_cache: Arc<Mutex<VecDeque<Value>>>,
    pub sample_files: Arc<Mutex<HashMap<String, PathBuf>>>,
    pub audit_logger: Arc<AuditLogger>,
    pub connections: Arc<Mutex<Vec<TcpStream>>>,
}

/// Handle to a running embedded Web server.
pub struct WebServerHandle {
    local_addr: SocketAddr,
    info: Value,
    shutdown: Arc<AtomicBool>,
    connections: Arc<Mutex<Vec<TcpStream>>>,
    accept_join: Option<JoinHandle<()>>,
    workers: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

impl WebServerHandle {
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn port(&self) -> u16 {
        self.local_addr.port()
    }

    pub fn token(&self) -> &str {
        self.info.get("token").and_then(Value::as_str).unwrap_or("")
    }

    pub fn info(&self) -> Value {
        self.info.clone()
    }

    pub fn shutdown(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Ok(conn) = self.connections.lock() {
            for s in conn.iter() {
                let _ = s.shutdown(Shutdown::Both);
            }
        }
        // Wake accept loop with a dummy connection if needed, then join.
        let _ = TcpStream::connect(self.local_addr);
        if let Some(join) = self.accept_join.take() {
            let _ = join.join();
        }
        let joins: Vec<JoinHandle<()>> = self
            .workers
            .lock()
            .map(|mut g| std::mem::take(&mut *g))
            .unwrap_or_default();
        for j in joins {
            let _ = j.join();
        }
    }
}

impl Drop for WebServerHandle {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

/// Generate a 32-byte cryptographically random hex token from OS CSPRNG.
pub fn generate_token() -> Result<String, ErrorInfo> {
    let mut bytes = [0u8; 32];
    getrandom::getrandom(&mut bytes).map_err(|err| {
        ErrorInfo::new(
            codes::INTERNAL_ERROR,
            ErrorCategory::Probe,
            format!("无法从系统随机源生成 Web 令牌：{err}"),
        )
    })?;
    Ok(hex_encode(&bytes))
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0f) as usize] as char);
    }
    s
}

fn env_flag(name: &str) -> bool {
    std::env::var(name)
        .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
        .unwrap_or(false)
}

pub(crate) fn env_flag_enabled_name(name: &str) -> bool {
    env_flag(name)
}

fn configured_web_port(explicit: Option<u16>) -> u16 {
    if let Some(p) = explicit.filter(|p| *p != 0) {
        return p;
    }
    if let Ok(raw) = std::env::var(ENV_WEB_PORT) {
        if let Ok(p) = raw.trim().parse::<u16>() {
            return p;
        }
    }
    0
}

/// Start or return running status without changing CLI.
pub fn ensure_web_server(
    daemon: &Arc<Mutex<Daemon>>,
    slot: &Arc<Mutex<Option<WebServerHandle>>>,
    explicit_port: Option<u16>,
) -> Result<Value, ErrorInfo> {
    {
        if let Ok(guard) = slot.lock() {
            if let Some(handle) = guard.as_ref() {
                return Ok(handle.info());
            }
        }
    }
    let handle = start_web_server(Arc::clone(daemon), explicit_port)?;
    let info = handle.info();
    let mut guard = slot
        .lock()
        .map_err(|_| ErrorInfo::internal("Web 句柄锁中毒"))?;
    if let Some(existing) = guard.as_ref() {
        return Ok(existing.info());
    }
    *guard = Some(handle);
    Ok(info)
}

/// Start the embedded Web server on `127.0.0.1:<port>` sharing `daemon`.
/// Pass `port = None` to use `EMBEDPILOT_WEB_PORT` or `0` (OS-assigned port).
pub fn start_web_server(
    daemon: Arc<Mutex<Daemon>>,
    explicit_port: Option<u16>,
) -> Result<WebServerHandle, ErrorInfo> {
    let (event_bus, op_locks, diagnoses_cache, samples_cache, sample_files, audit_logger) = {
        let d = daemon.lock().unwrap_or_else(|p| p.into_inner());
        (
            d.event_bus(),
            d.session_op_locks_handle(),
            d.diagnoses_cache_handle(),
            d.samples_cache_handle(),
            d.sample_files_handle(),
            d.audit_logger(),
        )
    };

    let port = configured_web_port(explicit_port);
    let listener =
        TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, port))).map_err(|err| {
            ErrorInfo::new(
                codes::DAEMON_UNAVAILABLE,
                ErrorCategory::Probe,
                format!("Web 服务绑定 127.0.0.1:{port} 失败：{err}"),
            )
        })?;
    let local_addr = listener.local_addr().map_err(|err| {
        ErrorInfo::new(
            codes::INTERNAL_ERROR,
            ErrorCategory::Probe,
            format!("读取 Web 监听地址失败：{err}"),
        )
    })?;
    if local_addr.ip() != IpAddr::V4(Ipv4Addr::LOCALHOST) {
        return Err(ErrorInfo::internal("Web 服务监听地址不是 127.0.0.1"));
    }
    listener.set_nonblocking(true).ok();

    let token = generate_token()?;
    let actual_port = local_addr.port();
    let info = json!({
        "running": true,
        "listen": "127.0.0.1",
        "port": actual_port,
        "url": format!("http://127.0.0.1:{actual_port}/#token={token}"),
        "token": token,
    });

    let shutdown = Arc::new(AtomicBool::new(false));
    let connections: Arc<Mutex<Vec<TcpStream>>> = Arc::new(Mutex::new(Vec::new()));
    let workers: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));

    let ctx = WebContext {
        daemon,
        started_at_ms: now_unix_ms(),
        pid: std::process::id(),
        endpoint: String::new(),
        port: actual_port,
        token,
        shutdown: Arc::clone(&shutdown),
        event_bus,
        op_locks,
        diagnoses_cache,
        samples_cache,
        sample_files,
        audit_logger,
        connections: Arc::clone(&connections),
    };

    let loop_ctx = ctx.clone();
    let accept_workers = Arc::clone(&workers);
    let accept_join = thread::Builder::new()
        .name("ep-web-accept".to_owned())
        .spawn(move || {
            while !loop_ctx.shutdown.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        if loop_ctx.shutdown.load(Ordering::SeqCst) {
                            let _ = stream.shutdown(Shutdown::Both);
                            break;
                        }
                        let worker_ctx = loop_ctx.clone();
                        let handle = thread::Builder::new().name("ep-web-conn".to_owned()).spawn(
                            move || {
                                handle_connection(stream, &worker_ctx);
                            },
                        );
                        if let Ok(h) = handle {
                            if let Ok(mut list) = accept_workers.lock() {
                                if list.len() > 512 {
                                    list.retain(|j| !j.is_finished());
                                }
                                list.push(h);
                            }
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(15));
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => {
                        thread::sleep(Duration::from_millis(30));
                    }
                }
            }
        })
        .map_err(|err| ErrorInfo::internal(format!("启动 Web accept 线程失败：{err}")))?;

    Ok(WebServerHandle {
        local_addr,
        info,
        shutdown,
        connections,
        accept_join: Some(accept_join),
        workers,
    })
}

fn track_stream(list: &Arc<Mutex<Vec<TcpStream>>>, stream: &TcpStream) {
    if let Ok(clone) = stream.try_clone() {
        if let Ok(mut g) = list.lock() {
            if g.len() > 512 {
                g.retain(|s| s.peer_addr().is_ok());
            }
            g.push(clone);
        }
    }
}

// ---------------------------------------------------------------------------
// HTTP request parsing & routing
// ---------------------------------------------------------------------------

struct HttpRequest {
    method: String,
    path: String,
    query: HashMap<String, String>,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl HttpRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

fn url_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (hi, lo) {
                out.push(((h << 4) | l) as u8);
                i += 3;
                continue;
            }
        }
        if bytes[i] == b'+' {
            out.push(b' ');
        } else {
            out.push(bytes[i]);
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn split_target(target: &str) -> (String, HashMap<String, String>) {
    let mut parts = target.splitn(2, '?');
    let raw_path = parts.next().unwrap_or("/");
    let query_str = parts.next().unwrap_or("");
    let mut map = HashMap::new();
    for pair in query_str.split('&') {
        if pair.is_empty() {
            continue;
        }
        let mut kv = pair.splitn(2, '=');
        let k = url_decode(kv.next().unwrap_or(""));
        let v = url_decode(kv.next().unwrap_or(""));
        map.insert(k, v);
    }
    (raw_path.to_owned(), map)
}

fn read_http_request(stream: &mut TcpStream) -> Result<HttpRequest, String> {
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
    stream.set_write_timeout(Some(Duration::from_secs(15))).ok();
    stream.set_nodelay(true).ok();

    let mut buf = Vec::with_capacity(2048);
    let mut tmp = [0u8; 2048];
    let header_end = loop {
        if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
            break pos + 4;
        }
        if buf.len() > MAX_HEADER_BYTES {
            return Err("HTTP 请求头过大".to_owned());
        }
        let n = stream
            .read(&mut tmp)
            .map_err(|e| format!("读取请求头失败：{e}"))?;
        if n == 0 {
            return Err("连接在请求头完成前关闭".to_owned());
        }
        buf.extend_from_slice(&tmp[..n]);
    };

    let mut raw_headers = [httparse::EMPTY_HEADER; 64];
    let mut req = httparse::Request::new(&mut raw_headers);
    let status = req
        .parse(&buf[..header_end])
        .map_err(|e| format!("解析 HTTP 请求头失败：{e}"))?;
    if !status.is_complete() {
        return Err("HTTP 请求头不完整".to_owned());
    }
    let method = req.method.unwrap_or("").to_owned();
    let raw_target = req.path.unwrap_or("/").to_owned();
    let headers: Vec<(String, String)> = req
        .headers
        .iter()
        .map(|h| {
            (
                h.name.to_owned(),
                String::from_utf8_lossy(h.value).trim().to_owned(),
            )
        })
        .collect();
    let mut content_length = 0usize;
    for (k, v) in &headers {
        if k.eq_ignore_ascii_case("Content-Length") {
            content_length = v
                .parse::<usize>()
                .map_err(|_| "非法 Content-Length".to_owned())?;
        }
    }
    if content_length > MAX_BODY_BYTES {
        return Err("请求体过大".to_owned());
    }
    let mut body = buf[header_end..].to_vec();
    while body.len() < content_length {
        let n = stream
            .read(&mut tmp)
            .map_err(|e| format!("读取请求体失败：{e}"))?;
        if n == 0 {
            return Err("请求体在 Content-Length 完成前关闭".to_owned());
        }
        body.extend_from_slice(&tmp[..n]);
    }
    body.truncate(content_length);
    let (path, query) = split_target(&raw_target);
    Ok(HttpRequest {
        method,
        path,
        query,
        headers,
        body,
    })
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn handle_connection(stream: TcpStream, ctx: &WebContext) {
    if ctx.shutdown.load(Ordering::SeqCst) {
        return;
    }
    let mut reader_stream = match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    };
    let req = match read_http_request(&mut reader_stream) {
        Ok(r) => r,
        Err(msg) => {
            let mut s = stream;
            let _ = send_json(
                &mut s,
                400,
                &json!({"ok": false, "error": {"code": codes::INVALID_ARGUMENT, "message": msg}}),
                None,
            );
            return;
        }
    };

    // Path traversal rejection on any path containing `..` or encoded traversal.
    let lower_path = req.path.to_ascii_lowercase();
    if req.path.contains("..")
        || lower_path.contains("%2e")
        || lower_path.contains("\\")
        || req.path.contains('\0')
    {
        let mut s = stream;
        let _ = send_json(
            &mut s,
            404,
            &json!({"ok": false, "error": "Not Found"}),
            None,
        );
        return;
    }

    // WebSocket upgrade on /ws
    if req.path == "/ws" {
        if let Err(status) = check_host_and_origin(&req, ctx.port) {
            let mut s = stream;
            let _ = send_json(
                &mut s,
                status,
                &error_body(status, "Origin/Host 校验失败"),
                None,
            );
            return;
        }
        if !check_token(&req, &ctx.token) {
            let mut s = stream;
            let _ = send_json(
                &mut s,
                401,
                &json!({"ok": false, "error": {"code": "UNAUTHORIZED", "message": "无效或缺失 Web 访问令牌"}}),
                None,
            );
            return;
        }
        let key = match req.header("Sec-WebSocket-Key") {
            Some(k) if !k.trim().is_empty() => k.trim().to_owned(),
            _ => {
                let mut s = stream;
                let _ = send_json(
                    &mut s,
                    400,
                    &json!({"error": "缺少 Sec-WebSocket-Key"}),
                    None,
                );
                return;
            }
        };
        track_stream(&ctx.connections, &stream);
        let accept_key = derive_ws_accept(&key);
        let resp = format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept_key}\r\n\r\n"
        );
        let mut raw_stream = stream;
        if raw_stream.write_all(resp.as_bytes()).is_err() {
            return;
        }
        let _ = raw_stream.flush();
        run_websocket_session(raw_stream, ctx);
        return;
    }

    // Host / Origin check applies to all requests (static + API).
    if let Err(status) = check_host_and_origin(&req, ctx.port) {
        let mut s = stream;
        let _ = send_json(
            &mut s,
            status,
            &error_body(status, "Host 或 Origin 不合法（仅允许本机回环来源）"),
            None,
        );
        return;
    }

    // Public static assets (no token needed).
    match (req.method.as_str(), req.path.as_str()) {
        ("GET" | "HEAD", "/") | ("GET" | "HEAD", "/index.html") => {
            let body = if req.method == "HEAD" {
                b""
            } else {
                INDEX_HTML.as_bytes()
            };
            let mut s = stream;
            let _ = send_bytes(
                &mut s,
                200,
                "text/html; charset=utf-8",
                body,
                INDEX_HTML.len(),
                None,
                true,
            );
            return;
        }
        ("GET" | "HEAD", "/app.js") => {
            let body = if req.method == "HEAD" {
                b""
            } else {
                APP_JS.as_bytes()
            };
            let mut s = stream;
            let _ = send_bytes(
                &mut s,
                200,
                "text/javascript; charset=utf-8",
                body,
                APP_JS.len(),
                None,
                true,
            );
            return;
        }
        ("GET" | "HEAD", "/style.css") => {
            let body = if req.method == "HEAD" {
                b""
            } else {
                STYLE_CSS.as_bytes()
            };
            let mut s = stream;
            let _ = send_bytes(
                &mut s,
                200,
                "text/css; charset=utf-8",
                body,
                STYLE_CSS.len(),
                None,
                true,
            );
            return;
        }
        _ => {}
    }

    if !req.path.starts_with("/api/") && req.path != "/api" {
        let mut s = stream;
        let _ = send_json(
            &mut s,
            404,
            &json!({"ok": false, "error": "Not Found"}),
            None,
        );
        return;
    }

    // All /api/* require token.
    if !check_token(&req, &ctx.token) {
        let mut s = stream;
        let _ = send_json(
            &mut s,
            401,
            &json!({"ok": false, "error": {"code": "UNAUTHORIZED", "message": "无效或缺失 Web 访问令牌（需要 Authorization: Bearer <token>）"}}),
            None,
        );
        return;
    }

    let (status, value, extra_headers) = handle_api(ctx, &req);
    let mut s = stream;
    if let Some((content_type, bytes, cd)) = value_bytes_fallback(&status, &extra_headers, &value) {
        let _ = send_bytes(
            &mut s,
            status,
            &content_type,
            &bytes,
            bytes.len(),
            cd.as_deref(),
            false,
        );
    } else {
        let _ = send_json(&mut s, status, &value, extra_headers.as_deref());
    }
}

fn value_bytes_fallback(
    status: &u16,
    extra_headers: &Option<String>,
    value: &Value,
) -> Option<(String, Vec<u8>, Option<String>)> {
    if status != &200 {
        return None;
    }
    let obj = value.as_object()?;
    let kind = obj.get("__binary_kind")?.as_str()?;
    let content_type = obj.get("__content_type")?.as_str()?.to_owned();
    let b64 = obj.get("__base64")?.as_str()?;
    let bytes = base64::engine::general_purpose::STANDARD.decode(b64).ok()?;
    let cd = extra_headers.clone();
    let _ = kind;
    Some((content_type, bytes, cd))
}

fn error_body(status: u16, msg: &str) -> Value {
    json!({
        "ok": false,
        "error": {
            "code": match status {
                400 => codes::INVALID_ARGUMENT,
                401 => "UNAUTHORIZED",
                403 => "FORBIDDEN",
                404 => "NOT_FOUND",
                405 => "METHOD_NOT_ALLOWED",
                _ => codes::INTERNAL_ERROR,
            },
            "message": msg,
            "retryable": false
        }
    })
}

fn send_json(
    stream: &mut TcpStream,
    status: u16,
    body: &Value,
    extra_headers: Option<&str>,
) -> std::io::Result<()> {
    let bytes =
        serde_json::to_vec_pretty(body).unwrap_or_else(|_| b"{\"error\":\"serialize\"}".to_vec());
    send_bytes(
        stream,
        status,
        "application/json; charset=utf-8",
        &bytes,
        bytes.len(),
        extra_headers,
        false,
    )
}

fn send_bytes(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &[u8],
    content_len: usize,
    extra_headers: Option<&str>,
    static_csp: bool,
) -> std::io::Result<()> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        _ => "Error",
    };
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {content_len}\r\nConnection: close\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\n"
    );
    if static_csp {
        head.push_str("Content-Security-Policy: default-src 'self'; connect-src 'self' ws://127.0.0.1:* ws://localhost:* http://127.0.0.1:* http://localhost:*; style-src 'self' 'unsafe-inline'; script-src 'self'; img-src 'self' data:; font-src 'self'\r\n");
    }
    if let Some(extra) = extra_headers {
        head.push_str(extra);
        if !extra.ends_with("\r\n") {
            head.push_str("\r\n");
        }
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    if !body.is_empty() {
        stream.write_all(body)?;
    }
    stream.flush()
}

fn derive_ws_accept(key: &str) -> String {
    const GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
    let mut hasher = Sha1::new();
    hasher.update(key.as_bytes());
    hasher.update(GUID.as_bytes());
    base64::engine::general_purpose::STANDARD.encode(hasher.finalize())
}

// ---------------------------------------------------------------------------
// Host / Origin / Token checks
// ---------------------------------------------------------------------------

fn authority_host_port(raw: &str) -> Option<(String, Option<u16>)> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    // Reject userinfo or paths in authority
    if s.contains('@') || s.contains('/') || s.contains('\\') {
        return None;
    }
    if let Some(rest) = s.strip_prefix('[') {
        let end = rest.find(']')?;
        let host = rest[..end].to_owned();
        let after = &rest[end + 1..];
        if after.is_empty() {
            return Some((host, None));
        }
        let port_str = after.strip_prefix(':')?;
        let p = port_str.parse::<u16>().ok()?;
        return Some((host, Some(p)));
    }
    if let Some(idx) = s.rfind(':') {
        let host = s[..idx].to_owned();
        if host.contains(':') {
            return None;
        }
        let p = s[idx + 1..].parse::<u16>().ok()?;
        return Some((host.to_ascii_lowercase(), Some(p)));
    }
    Some((s.to_ascii_lowercase(), None))
}

fn check_host_and_origin(req: &HttpRequest, actual_port: u16) -> Result<(), u16> {
    let host = req.header("Host").ok_or(400u16)?;
    let (h_name, h_port) = authority_host_port(host).ok_or(403u16)?;
    if h_name != "127.0.0.1" && h_name != "localhost" {
        return Err(403);
    }
    if let Some(p) = h_port {
        if p != actual_port {
            return Err(403);
        }
    }

    if let Some(origin) = req.header("Origin") {
        let o = origin.trim();
        if !o.is_empty() {
            let rest = o
                .strip_prefix("http://")
                .or_else(|| o.strip_prefix("https://"))
                .ok_or(403u16)?;
            let authority = rest.split('/').next().unwrap_or("");
            if rest.split('/').nth(1).is_some_and(|tail| !tail.is_empty()) {
                return Err(403);
            }
            let (o_name, o_port) = authority_host_port(authority).ok_or(403u16)?;
            if o_name != "127.0.0.1" && o_name != "localhost" {
                return Err(403);
            }
            if o_port != Some(actual_port) {
                return Err(403);
            }
        }
    }
    Ok(())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn check_token(req: &HttpRequest, expected: &str) -> bool {
    if let Some(auth) = req.header("Authorization") {
        if let Some(rest) = auth
            .trim()
            .strip_prefix("Bearer ")
            .or_else(|| auth.trim().strip_prefix("bearer "))
        {
            if constant_time_eq(rest.trim().as_bytes(), expected.as_bytes()) {
                return true;
            }
        }
    }
    if let Some(qt) = req.query.get("token") {
        if constant_time_eq(qt.as_bytes(), expected.as_bytes()) {
            return true;
        }
    }
    false
}

// ---------------------------------------------------------------------------
// WebSocket session loop
// ---------------------------------------------------------------------------

fn is_retryable_io(err: &tungstenite::Error) -> bool {
    matches!(
        err,
        tungstenite::Error::Io(e)
            if e.kind() == std::io::ErrorKind::WouldBlock || e.kind() == std::io::ErrorKind::TimedOut
    )
}

fn run_websocket_session(stream: TcpStream, ctx: &WebContext) {
    stream
        .set_read_timeout(Some(Duration::from_millis(30)))
        .ok();
    stream
        .set_write_timeout(Some(Duration::from_millis(400)))
        .ok();
    stream.set_nodelay(true).ok();

    let sub: Subscription = ctx.event_bus.subscribe();
    let mut cfg = WebSocketConfig::default();
    cfg.write_buffer_size = 32 * 1024;
    cfg.max_write_buffer_size = 256 * 1024;
    cfg.max_message_size = Some(1 << 20);
    cfg.max_frame_size = Some(1 << 20);
    let cfg = cfg;
    let mut ws = WebSocket::from_raw_socket(stream, Role::Server, Some(cfg));
    let hello = json!({
        "type": "hello",
        "server": "embedpilot",
        "version": env!("CARGO_PKG_VERSION"),
        "ts_ms": now_unix_ms(),
    });
    if ws.send(Message::Text(hello.to_string().into())).is_err() {
        return;
    }

    loop {
        if ctx.shutdown.load(Ordering::SeqCst) {
            let _ = ws.close(None);
            let _ = ws.flush();
            break;
        }

        let mut queued: Vec<String> = Vec::new();
        let mut disconnected = false;
        for _ in 0..128 {
            match sub.receiver().try_recv() {
                Ok(text) => queued.push(text),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    disconnected = true;
                    break;
                }
            }
        }
        // Also do non-blocking recv_timeout(0) via try_iter not needed; loop above uses try_recv on mpsc Receiver.
        let mut broken = false;
        for text in queued {
            match ws.send(Message::Text(text.into())) {
                Ok(()) => {}
                Err(ref e) if is_retryable_io(e) => {
                    let _ = ws.flush();
                }
                Err(_) => {
                    broken = true;
                    break;
                }
            }
        }
        if broken || disconnected {
            let _ = ws.close(None);
            let _ = ws.flush();
            break;
        }

        match ws.flush() {
            Ok(()) => {}
            Err(ref e) if is_retryable_io(e) => {}
            Err(_) => break,
        }

        match ws.read() {
            Ok(Message::Close(_)) => break,
            Ok(Message::Text(t)) => {
                // Accept lightweight ping requests from clients.
                if t.trim() == "ping" || t.contains("\"ping\"") {
                    let _ = ws.send(Message::Text("{\"type\":\"pong\"}".into()));
                }
            }
            Ok(_) => {}
            Err(ref e) if is_retryable_io(e) => {
                thread::sleep(Duration::from_millis(5));
            }
            Err(tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed) => break,
            Err(_) => break,
        }
    }
}

// ---------------------------------------------------------------------------
// REST API handlers
// ---------------------------------------------------------------------------

type ApiReply = (u16, Value, Option<String>);

fn handle_api(ctx: &WebContext, req: &HttpRequest) -> ApiReply {
    let method = req.method.as_str();
    let path = req.path.as_str();

    if path == "/api/action" {
        if method != "POST" {
            return (
                405,
                json!({"ok": false, "error": error_info_json(&ErrorInfo::invalid_argument("/api/action 仅接受 POST 方法"))}),
                None,
            );
        }
        let ct_ok = req
            .header("Content-Type")
            .map(|ct| ct.to_ascii_lowercase().contains("application/json"))
            .unwrap_or(false);
        if !ct_ok {
            return (
                400,
                json!({"ok": false, "error": error_info_json(&ErrorInfo::invalid_argument("/api/action 需要 Content-Type: application/json（防跨站表单 CSRF）"))}),
                None,
            );
        }
        let parsed: Value = match serde_json::from_slice(&req.body) {
            Ok(v) => v,
            Err(e) => {
                let err = ErrorInfo::invalid_argument(format!("请求体不是合法 JSON：{e}"));
                return (
                    400,
                    json!({"ok": false, "error": error_info_json(&err)}),
                    None,
                );
            }
        };
        let action = parsed
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if !ACTION_WHITELIST.contains(&action.as_str()) {
            let err = ErrorInfo::invalid_argument(format!(
                "Web 动作 `{action}` 不在白名单内；仅允许：{}",
                ACTION_WHITELIST.join(", ")
            ));
            return (
                400,
                json!({"ok": false, "error": error_info_json(&err)}),
                None,
            );
        }
        let session_id = parsed
            .get("session_id")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned)
            .or_else(|| {
                parsed
                    .get("params")
                    .and_then(|p| p.get("session_id"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_owned)
            });
        let params = parsed.get("params").cloned().unwrap_or_else(|| json!({}));
        return execute_web_action(ctx, &action, session_id.as_deref(), &params);
    }

    if method == "GET" {
        if path == "/api/overview" {
            return ok_json(overview_json(ctx));
        }
        if path == "/api/sessions" {
            let d = ctx.daemon.lock().unwrap_or_else(|p| p.into_inner());
            return ok_json(json!({ "sessions": sessions_summary(&d) }));
        }
        if path == "/api/audit" {
            let limit = req
                .query
                .get("limit")
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(100)
                .min(1000);
            let session = req.query.get("session").map(|s| s.as_str());
            let level = match req.query.get("safety_level").map(|s| s.as_str()) {
                Some(raw) if !raw.trim().is_empty() => {
                    match crate::audit::parse_safety_level(raw) {
                        Ok(l) => Some(l),
                        Err(err) => return (400, json!({"ok": false, "error": err}), None),
                    }
                }
                _ => None,
            };
            let d = ctx.daemon.lock().unwrap_or_else(|p| p.into_inner());
            let report =
                crate::audit::read_audit_list(d.audit_logger().dir(), session, limit, level);
            drop(d);
            return match report {
                Ok(rep) => match serde_json::to_value(rep) {
                    Ok(v) => ok_json(v),
                    Err(e) => internal_err_json(&e.to_string()),
                },
                Err(err) => (400, json!({"ok": false, "error": err}), None),
            };
        }
        if path == "/api/diagnoses" {
            let cache = ctx
                .diagnoses_cache
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let list: Vec<Value> = cache
                .iter()
                .map(|e| {
                    let diag = e.report.get("diagnosis");
                    let active_fault = e
                        .report
                        .get("active_fault")
                        .or_else(|| diag.and_then(|d| d.get("active_fault")))
                        .cloned()
                        .unwrap_or(Value::Bool(false));
                    let stop_id = e.report.get("stop_id").cloned().unwrap_or(json!(0));
                    let evidence_id = e
                        .report
                        .get("evidence")
                        .and_then(|ev| ev.get("evidence_id"))
                        .cloned()
                        .unwrap_or_else(|| json!(e.id));
                    let pc_location = pc_location_str(&e.report);
                    let summary = diag
                        .and_then(|d| d.get("summary"))
                        .and_then(Value::as_str)
                        .or_else(|| e.report.get("note").and_then(Value::as_str))
                        .unwrap_or("");
                    let exception_name = diag
                        .and_then(|d| d.get("exception"))
                        .and_then(|ex| ex.get("name"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    json!({
                        "id": e.id,
                        "session_id": e.session_id,
                        "created_ms": e.created_ms,
                        "active_fault": active_fault,
                        "stop_id": stop_id,
                        "evidence_id": evidence_id,
                        "pc_location": pc_location,
                        "summary": summary,
                        "exception_name": exception_name,
                    })
                })
                .collect();
            return ok_json(json!({ "count": list.len(), "diagnoses": list }));
        }
        if let Some(rest) = path.strip_prefix("/api/diagnoses/") {
            if let Some(id) = rest.strip_suffix("/download") {
                return diagnosis_detail(ctx, id, true);
            }
            if !rest.is_empty() && !rest.contains('/') {
                return diagnosis_detail(ctx, rest, false);
            }
            return not_found_json();
        }
        if path == "/api/samples" {
            return samples_list_json(ctx);
        }
        if let Some(rest) = path.strip_prefix("/api/samples/") {
            if let Some(tid) = rest.strip_suffix("/data") {
                let max_points = req
                    .query
                    .get("max_points")
                    .and_then(|s| s.parse::<usize>().ok())
                    .unwrap_or(1500)
                    .clamp(2, 10_000);
                return sample_data_json(ctx, tid, max_points);
            }
            if let Some(tid) = rest.strip_suffix("/csv") {
                return sample_csv_download(ctx, tid);
            }
            return not_found_json();
        }
        // Explicitly never expose arbitrary-path file download APIs.
        return not_found_json();
    }

    not_found_json()
}

fn ok_json(v: Value) -> ApiReply {
    (200, v, None)
}

fn not_found_json() -> ApiReply {
    (404, error_body(404, "请求的接口或资源不存在"), None)
}

fn internal_err_json(msg: &str) -> ApiReply {
    (
        500,
        json!({"ok": false, "error": {"code": codes::INTERNAL_ERROR, "message": msg}}),
        None,
    )
}

fn error_info_json(err: &ErrorInfo) -> Value {
    serde_json::to_value(err).unwrap_or_else(|_| json!({"code": err.code, "message": err.message}))
}

fn pc_location_str(report: &Value) -> Option<String> {
    let loc = report
        .get("diagnosis")?
        .get("fault_location")?
        .get("pc_resolution")?
        .get("location")?;
    let basename = loc
        .get("basename")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            loc.get("file")
                .and_then(Value::as_str)
                .map(|f| f.rsplit(['/', '\\']).next().unwrap_or(f))
        })?;
    let line = loc.get("line").and_then(Value::as_u64).unwrap_or(0);
    Some(format!("{basename}:{line}"))
}

fn diagnosis_detail(ctx: &WebContext, id: &str, download: bool) -> ApiReply {
    let found = {
        let cache = ctx
            .diagnoses_cache
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        cache.iter().find(|e| e.id == id).map(|e| e.report.clone())
    };
    match found {
        Some(rep) => {
            if download {
                let pretty = serde_json::to_vec_pretty(&rep).unwrap_or_default();
                let cd =
                    format!("Content-Disposition: attachment; filename=\"evidence-{id}.json\"\r\n");
                let b64 = base64::engine::general_purpose::STANDARD.encode(&pretty);
                (
                    200,
                    json!({
                        "__binary_kind": "json_download",
                        "__content_type": "application/json; charset=utf-8",
                        "__base64": b64,
                    }),
                    Some(cd),
                )
            } else {
                ok_json(rep)
            }
        }
        None => (
            404,
            json!({"ok": false, "error": {"code": "NOT_FOUND", "message": format!("诊断报告 `{id}` 不存在")}}),
            None,
        ),
    }
}

fn sessions_summary(d: &Daemon) -> Vec<Value> {
    let mut ids = d.active_sessions();
    ids.sort();
    ids.into_iter()
        .filter_map(|sid| {
            let rec = d.sessions.get(&sid)?;
            let lease = d.leases.holder(&rec.probe_key).cloned();
            // Never block overview behind an in-flight long probe I/O on the backend mutex.
            let (run_state, stop_id, caps, connected) = match rec.backend.try_lock() {
                Ok(g) => (
                    serde_json::to_value(g.run_state()).unwrap_or(json!("unknown")),
                    Value::from(g.current_stop_id().get()),
                    serde_json::to_value(g.capabilities()).unwrap_or(Value::Null),
                    true,
                ),
                Err(_) => (json!("busy"), Value::Null, Value::Null, true),
            };
            let target = serde_json::to_value(&rec.target).unwrap_or(Value::Null);
            Some(json!({
                "session_id": rec.session_id,
                "backend": rec.backend_kind.as_str(),
                "probe_key": rec.probe_key,
                "probe_serial": rec.probe_serial,
                "target": target,
                "capabilities": caps,
                "stop_id": stop_id,
                "run_state": run_state,
                "connected": connected,
                "lease_id": rec.lease_id,
                "lease": lease,
                "elf_path": rec.elf_path.as_ref().map(|p| p.display().to_string()),
                "svd_path": rec.svd_path.as_ref().map(|p| p.display().to_string()),
                "elf_configured": rec.elf_path.is_some(),
                "svd_configured": rec.svd_path.is_some(),
            }))
        })
        .collect()
}

fn overview_json(ctx: &WebContext) -> Value {
    let d = ctx.daemon.lock().unwrap_or_else(|p| p.into_inner());
    let sessions = sessions_summary(&d);
    let leases = d.active_leases();
    let mut active_tasks: Vec<Value> = Vec::new();
    {
        let tasks = d.shared_tasks();
        if let Ok(map) = tasks.lock() {
            for h in map.values() {
                if let Ok(st) = h.status.lock() {
                    active_tasks.push(json!({
                        "task_id": st.task_id,
                        "kind": st.kind,
                        "session_id": st.session_id,
                        "state": st.state,
                        "elapsed_ms": st.elapsed_ms,
                        "samples": st.samples,
                        "bytes_collected": st.bytes_collected,
                        "limit_reached": st.limit_reached,
                    }));
                }
            }
        };
    }
    active_tasks.sort_by(|a, b| {
        a.get("task_id")
            .and_then(Value::as_str)
            .cmp(&b.get("task_id").and_then(Value::as_str))
    });
    let policy = d.safety_policy_summary();
    let active_leases = d.active_leases();
    drop(d);
    let recent_samples: Vec<Value> = ctx
        .samples_cache
        .lock()
        .map(|c| c.iter().cloned().collect())
        .unwrap_or_default();
    json!({
        "running": true,
        "pid": ctx.pid,
        "version": env!("CARGO_PKG_VERSION"),
        "protocol_version": PROTOCOL_VERSION,
        "uptime_ms": now_unix_ms().saturating_sub(ctx.started_at_ms),
        "web_port": ctx.port,
        "endpoint": ctx.endpoint,
        "sessions": sessions,
        "leases": leases,
        "active_leases": active_leases,
        "active_tasks": active_tasks,
        "tasks": active_tasks,
        "recent_samples": recent_samples,
        "audit_dir": ctx.audit_logger.dir().display().to_string(),
        "safety_policy_defaults": policy,
        "safety_notes": {
            "confirm_flag": "--confirm 用于 L2 运行时写入（写 RAM / 受控外设 / 串口激励）",
            "confirm_flash_flag": "--confirm-flash 用于 L3 Flash 烧录与范围擦除",
            "chip_erase_flag": "全片擦除额外必须 --confirm-chip-erase",
            "range_rule": "写内存与擦写必须落在目标 SRAM/受控外设窗口或 Flash 地址区间内，越界直接拒绝不钳位",
            "positioning": "P0 防呆策略是防手滑误操作与失控重试，不是防恶意绕过；Web GUI 动作白名单不开放写内存/烧录/擦除"
        }
    })
}

fn samples_list_json(ctx: &WebContext) -> ApiReply {
    let cache = ctx.samples_cache.lock().unwrap_or_else(|p| p.into_inner());
    let mut list: Vec<Value> = cache.iter().cloned().collect();
    let mut known_ids: std::collections::HashSet<String> = list
        .iter()
        .filter_map(|v| v.get("task_id").and_then(Value::as_str).map(str::to_owned))
        .collect();
    let files = ctx.sample_files.lock().unwrap_or_else(|p| p.into_inner());
    for (tid, path) in files.iter() {
        if !known_ids.contains(tid) {
            known_ids.insert(tid.clone());
            list.push(json!({
                "task_id": tid,
                "file": path.display().to_string(),
                "running": true,
                "state": "running_or_untracked",
            }));
        }
    }
    drop(files);
    drop(cache);

    // Enrich running state from shared_tasks.
    {
        let d = ctx.daemon.lock().unwrap_or_else(|p| p.into_inner());
        let tasks = d.shared_tasks();
        if let Ok(map) = tasks.lock() {
            for item in &mut list {
                if let Some(tid) = item.get("task_id").and_then(Value::as_str) {
                    if let Some(h) = map.get(tid) {
                        if let Ok(st) = h.status.lock() {
                            if let Some(obj) = item.as_object_mut() {
                                obj.insert("state".to_owned(), json!(st.state));
                                obj.insert("running".to_owned(), json!(st.state == "running"));
                                if obj.get("samples").is_none() {
                                    obj.insert("samples".to_owned(), json!(st.samples));
                                }
                                if obj.get("duration_ms").is_none() {
                                    obj.insert("duration_ms".to_owned(), json!(st.elapsed_ms));
                                }
                            }
                        }
                    }
                }
            }
        };
    }
    ok_json(json!({ "count": list.len(), "samples": list }))
}

fn locate_sample_csv(
    ctx: &WebContext,
    task_id: &str,
) -> Result<(PathBuf, Option<Value>), ErrorInfo> {
    if task_id.is_empty()
        || task_id.contains("..")
        || task_id.contains('/')
        || task_id.contains('\\')
    {
        return Err(ErrorInfo::invalid_argument("非法 task_id"));
    }
    let summary = {
        let cache = ctx.samples_cache.lock().unwrap_or_else(|p| p.into_inner());
        cache
            .iter()
            .find(|v| v.get("task_id").and_then(Value::as_str) == Some(task_id))
            .cloned()
    };
    let candidate: Option<PathBuf> = {
        let files = ctx.sample_files.lock().unwrap_or_else(|p| p.into_inner());
        files.get(task_id).cloned()
    }
    .or_else(|| {
        summary
            .as_ref()
            .and_then(|s| s.get("file").and_then(Value::as_str))
            .map(PathBuf::from)
    });

    let path = candidate.ok_or_else(|| {
        ErrorInfo::new(
            codes::INVALID_ARGUMENT,
            ErrorCategory::Usage,
            format!("未找到采样任务 `{task_id}` 对应的 CSV（任务不存在或不在最近缓存中）"),
        )
    })?;
    let canonical = fs::canonicalize(&path).map_err(|e| {
        ErrorInfo::new(
            codes::INVALID_ARGUMENT,
            ErrorCategory::Usage,
            format!("采样 CSV 文件尚不可读取（任务可能仍在初始化）：{e}"),
        )
    })?;
    if !canonical.is_file() {
        return Err(ErrorInfo::invalid_argument("采样目标不是普通文件"));
    }
    Ok((canonical, summary))
}

fn sample_csv_download(ctx: &WebContext, task_id: &str) -> ApiReply {
    let (path, _) = match locate_sample_csv(ctx, task_id) {
        Ok(v) => v,
        Err(err) => {
            return (
                404,
                json!({"ok": false, "error": error_info_json(&err)}),
                None,
            )
        }
    };
    let bytes = match fs::read(&path) {
        Ok(b) => b,
        Err(err) => {
            return internal_err_json(&format!("读取采样 CSV 失败：{err}"));
        }
    };
    let cd = format!("Content-Disposition: attachment; filename=\"{task_id}.csv\"\r\n");
    (
        200,
        json!({
            "__binary_kind": "csv_download",
            "__content_type": "text/csv; charset=utf-8",
            "__base64": base64::engine::general_purpose::STANDARD.encode(&bytes),
        }),
        Some(cd),
    )
}

fn sample_data_json(ctx: &WebContext, task_id: &str, max_points: usize) -> ApiReply {
    let (path, summary) = match locate_sample_csv(ctx, task_id) {
        Ok(v) => v,
        Err(err) => {
            return (
                404,
                json!({"ok": false, "error": error_info_json(&err)}),
                None,
            )
        }
    };
    let text = match fs::read_to_string(&path) {
        Ok(t) => t,
        Err(err) => return internal_err_json(&format!("读取采样 CSV 文本失败：{err}")),
    };
    let mut lines = text.lines();
    let header_line = lines.next().unwrap_or("seq,t_ms");
    let headers: Vec<&str> = header_line.split(',').map(str::trim).collect();
    let columns: Vec<String> = if headers.len() >= 2 && headers[0] == "seq" {
        headers[2..].iter().map(|s| (*s).to_owned()).collect()
    } else {
        headers.iter().map(|s| (*s).to_owned()).collect()
    };

    let mut all_rows: Vec<Value> = Vec::new();
    for line in lines {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let cells: Vec<&str> = trimmed.split(',').collect();
        if cells.len() < 2 {
            continue;
        }
        let seq: Value = cells[0]
            .trim()
            .parse::<u64>()
            .map(Value::from)
            .unwrap_or(Value::Null);
        let t_ms: Value = cells[1]
            .trim()
            .parse::<u64>()
            .map(Value::from)
            .unwrap_or(Value::Null);
        let mut row = Vec::with_capacity(cells.len());
        row.push(seq);
        row.push(t_ms);
        for cell in &cells[2..] {
            match cell.trim().parse::<f64>() {
                Ok(n) if n.is_finite() => row.push(json!(n)),
                _ => row.push(Value::Null),
            }
        }
        all_rows.push(Value::Array(row));
    }
    let original_rows = all_rows.len();
    let downsampled = original_rows > max_points;
    let rows = if downsampled {
        minmax_bucket_downsample(&all_rows, max_points)
    } else {
        all_rows
    };
    let returned_rows = rows.len();
    let stats = summary
        .as_ref()
        .and_then(|s| s.get("stats").cloned())
        .unwrap_or(Value::Null);
    ok_json(json!({
        "task_id": task_id,
        "columns": columns,
        "rows": rows,
        "stats": stats,
        "original_rows": original_rows,
        "returned_rows": returned_rows,
        "downsampled": downsampled,
        "summary": summary,
    }))
}

/// Bucket min/max decimation over multi-column rows: picks the row achieving the
/// minimum and maximum of the primary numeric column in each bucket (in temporal
/// order), keeping total representative rows <= `max_points`.
fn minmax_bucket_downsample(rows: &[Value], max_points: usize) -> Vec<Value> {
    if rows.len() <= max_points {
        return rows.to_vec();
    }
    let buckets = (max_points / 2).max(1);
    let n = rows.len();
    let mut out: Vec<Value> = Vec::with_capacity(buckets * 2 + 1);
    for b in 0..buckets {
        let start = b * n / buckets;
        let end = ((b + 1) * n / buckets).min(n).max(start + 1).min(n);
        let slice = &rows[start..end];
        let mut min_idx = 0usize;
        let mut max_idx = 0usize;
        let mut min_v = f64::INFINITY;
        let mut max_v = f64::NEG_INFINITY;
        for (i, row) in slice.iter().enumerate() {
            let val = row
                .as_array()
                .and_then(|a| a.get(2))
                .and_then(Value::as_f64);
            if let Some(v) = val {
                if v < min_v {
                    min_v = v;
                    min_idx = i;
                }
                if v > max_v {
                    max_v = v;
                    max_idx = i;
                }
            }
        }
        let (first, second) = if min_idx <= max_idx {
            (min_idx, max_idx)
        } else {
            (max_idx, min_idx)
        };
        if let Some(r) = slice.get(first) {
            out.push(r.clone());
        }
        if second != first {
            if let Some(r) = slice.get(second) {
                out.push(r.clone());
            }
        }
    }
    if let Some(last) = rows.last() {
        if out.last() != Some(last) && out.len() < max_points {
            out.push(last.clone());
        }
    }
    if out.len() > max_points {
        out.truncate(max_points);
    }
    out
}

// ---------------------------------------------------------------------------
// Action bridge (whitelist -> same Daemon instance)
// ---------------------------------------------------------------------------

fn parse_u32_param(val: Option<&Value>, name: &str) -> Result<u32, ErrorInfo> {
    let v = val.ok_or_else(|| ErrorInfo::invalid_argument(format!("缺少参数 `{name}`")))?;
    if let Some(n) = v.as_u64() {
        return u32::try_from(n)
            .map_err(|_| ErrorInfo::invalid_argument(format!("参数 `{name}` 超出 u32 范围")));
    }
    if let Some(s) = v.as_str() {
        let s = s.trim();
        let parsed = if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
            u32::from_str_radix(hex, 16)
        } else {
            s.parse::<u32>()
        };
        return parsed
            .map_err(|_| ErrorInfo::invalid_argument(format!("参数 `{name}` 不是合法整数：{s}")));
    }
    Err(ErrorInfo::invalid_argument(format!(
        "参数 `{name}` 类型错误"
    )))
}

fn parse_backend_kind(val: Option<&Value>) -> Result<BackendKind, ErrorInfo> {
    match val {
        None | Some(Value::Null) => Ok(BackendKind::Auto),
        Some(v) => {
            let s = v.as_str().unwrap_or("");
            serde_json::from_value::<BackendKind>(Value::String(s.to_owned())).map_err(|_| {
                ErrorInfo::invalid_argument(format!("不支持的 backend `{s}`（可选 auto | fake | probe-rs | jlink-gdb-server | openocd）"))
            })
        }
    }
}

fn execute_web_action(
    ctx: &WebContext,
    action: &str,
    session_id: Option<&str>,
    params: &Value,
) -> ApiReply {
    let started = Instant::now();

    // Doctor is session-independent (default auto never opens USB or starts GDB Server).
    if action == "doctor" {
        let backend = match parse_backend_kind(params.get("backend")) {
            Ok(b) => b,
            Err(err) => {
                return (
                    400,
                    json!({"ok": false, "error": error_info_json(&err)}),
                    None,
                )
            }
        };
        let mut opts = CallOptions::default().timeout(Duration::from_secs(15));
        if let Some(elf) = params.get("elf").and_then(Value::as_str) {
            opts = opts.elf(Some(elf.to_owned()));
        }
        if let Some(s) = session_id {
            opts = opts.session(Some(SessionId::new(s)));
        }
        let res: Result<Value, ErrorInfo> = {
            let mut d = ctx.daemon.lock().unwrap_or_else(|p| p.into_inner());
            d.doctor(backend, &opts)
                .and_then(|rep| serde_json::to_value(rep).map_err(to_err))
        };
        record_web_audit(ctx, action, session_id.unwrap_or(""), params, started, &res);
        return wrap_action_result(res, started);
    }

    // All other whitelisted actions target an existing daemon session and reuse its backend/lease.
    let resolved_sid: SessionId = {
        let d = ctx.daemon.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(raw_sid) = session_id {
            let sid = SessionId::new(raw_sid);
            if !d.sessions.contains_key(&sid) {
                drop(d);
                let err = ErrorInfo::session_not_found(&sid);
                let res: Result<Value, ErrorInfo> = Err(err);
                record_web_audit(ctx, action, raw_sid, params, started, &res);
                return wrap_action_result(res, started);
            }
            drop(d);
            sid
        } else {
            let active = d.active_sessions();
            drop(d);
            match active.as_slice() {
                [only] => only.clone(),
                [] => {
                    let err = ErrorInfo::new(
                        codes::SESSION_NOT_FOUND,
                        ErrorCategory::Usage,
                        "当前 daemon 无活跃会话，请先用 CLI `embedpilot connect` 建立会话（Web 不自动新建或抢占探针连接）",
                    );
                    let res: Result<Value, ErrorInfo> = Err(err);
                    record_web_audit(ctx, action, "", params, started, &res);
                    return wrap_action_result(res, started);
                }
                _ => {
                    let err = ErrorInfo::session_required();
                    let res: Result<Value, ErrorInfo> = Err(err);
                    record_web_audit(ctx, action, "", params, started, &res);
                    return wrap_action_result(res, started);
                }
            }
        }
    };

    // Acquire per-session cross-transport operation lock with bounded timeout.
    let _op_guard = match crate::daemon::acquire_session_op_lock(
        &ctx.op_locks,
        &resolved_sid,
        SESSION_OP_TIMEOUT,
    ) {
        Ok(g) => g,
        Err(err) => {
            let res: Result<Value, ErrorInfo> = Err(err);
            record_web_audit(ctx, action, resolved_sid.as_str(), params, started, &res);
            return wrap_action_result(res, started);
        }
    };

    // Re-check session still exists under daemon lock and get its backend kind.
    let bk = {
        let d = ctx.daemon.lock().unwrap_or_else(|p| p.into_inner());
        match d.sessions.get(&resolved_sid) {
            Some(rec) => rec.backend_kind,
            None => {
                let err = ErrorInfo::session_not_found(&resolved_sid);
                let res: Result<Value, ErrorInfo> = Err(err);
                drop(d);
                record_web_audit(ctx, action, resolved_sid.as_str(), params, started, &res);
                return wrap_action_result(res, started);
            }
        }
    };

    // RTT stream duplicate check (avoid two concurrent streams fighting over same channel cursor).
    if action == "rtt_stream_start" {
        let conflict_err: Option<ErrorInfo> = {
            let d = ctx.daemon.lock().unwrap_or_else(|p| p.into_inner());
            let tasks = d.shared_tasks();
            let mut found = None;
            if let Ok(map) = tasks.lock() {
                for h in map.values() {
                    if h.session_id == resolved_sid && h.kind == "rtt_stream" {
                        if let Ok(st) = h.status.lock() {
                            if st.state == "running" {
                                found = Some(ErrorInfo::new(
                                    codes::PROBE_BUSY,
                                    ErrorCategory::Probe,
                                    format!("会话 {} 已有正在运行的 RTT 监听任务 {}（网页日志台直接订阅其 WS log 事件即可，无需重复启动）", resolved_sid, st.task_id),
                                )
                                .retryable(true)
                                .next_action("在网页日志台直接查看已有 RTT 事件流，或先点击“停止监听”再重启"));
                                break;
                            }
                        }
                    }
                }
            }
            found
        };
        if let Some(err) = conflict_err {
            let res: Result<Value, ErrorInfo> = Err(err);
            record_web_audit(ctx, action, resolved_sid.as_str(), params, started, &res);
            return wrap_action_result(res, started);
        }
    }

    let opts = CallOptions::default()
        .session(Some(resolved_sid.clone()))
        .timeout(Duration::from_secs(30));

    let res: Result<Value, ErrorInfo> = (|| {
        let mut d = ctx.daemon.lock().unwrap_or_else(|p| p.into_inner());
        // Confirm session was not disconnected while waiting for locks.
        if !d.sessions.contains_key(&resolved_sid) {
            return Err(ErrorInfo::session_not_found(&resolved_sid));
        }
        match action {
            "state" => serde_json::to_value(d.state(bk, &opts)?).map_err(to_err),
            "diagnose" => serde_json::to_value(d.diagnose(bk, &opts)?).map_err(to_err),
            "read_mem" => {
                let addr = parse_u32_param(params.get("address"), "address")?;
                let len_val = params.get("length").and_then(Value::as_u64).unwrap_or(16);
                let len = usize::try_from(len_val)
                    .map_err(|_| ErrorInfo::invalid_argument("length 超出范围"))?;
                serde_json::to_value(d.read_memory(bk, addr, len, &opts)?).map_err(to_err)
            }
            "run" => serde_json::to_value(d.resume(bk, &opts)?).map_err(to_err),
            "halt" => serde_json::to_value(d.halt(bk, &opts)?).map_err(to_err),
            "reset" => serde_json::to_value(d.reset(bk, &opts)?).map_err(to_err),
            "break_set" => {
                let addr = parse_u32_param(params.get("address"), "address")?;
                serde_json::to_value(d.set_breakpoint(bk, addr, &opts)?).map_err(to_err)
            }
            "break_clear" => {
                let addr = parse_u32_param(params.get("address"), "address")?;
                serde_json::to_value(d.clear_breakpoint(bk, addr, &opts)?).map_err(to_err)
            }
            "rtt_read" => {
                let rp: RttParams = parse_m3_params(params)?;
                serde_json::to_value(d.rtt_read(bk, rp, &opts)?).map_err(to_err)
            }
            "sample_start" => {
                let mut normalized = params.clone();
                if let Some(obj) = normalized.as_object_mut() {
                    if let Some(Value::String(s)) = obj.get("symbols").cloned() {
                        let list: Vec<String> = s
                            .split(',')
                            .map(|x| x.trim().to_owned())
                            .filter(|x| !x.is_empty())
                            .collect();
                        obj.insert("symbols".to_owned(), json!(list));
                    }
                    if let Some(Value::String(d)) = obj.get("duration").cloned() {
                        if let Ok(n) = d.trim().parse::<u64>() {
                            obj.insert("duration".to_owned(), json!(n));
                        }
                    }
                    if let Some(Value::String(p)) = obj.get("period_ms").cloned() {
                        if let Ok(n) = p.trim().parse::<u64>() {
                            obj.insert("period_ms".to_owned(), json!(n));
                        }
                    }
                }
                let sp: SampleParams = serde_json::from_value(normalized).map_err(|e| {
                    ErrorInfo::invalid_argument(format!("sample_start 参数无效：{e}"))
                })?;
                serde_json::to_value(d.sample_start(bk, sp, &opts)?).map_err(to_err)
            }
            "sample_stop" => serde_json::to_value(d.sample_stop(bk, &opts)?).map_err(to_err),
            "rtt_stream_start" => {
                let mut rp: RttParams = parse_m3_params(params)?;
                if rp.duration.is_none() {
                    rp.duration = Some(60);
                }
                if rp.interval_ms.is_none() {
                    rp.interval_ms = Some(100);
                }
                serde_json::to_value(d.rtt_stream_start(bk, rp, &opts)?).map_err(to_err)
            }
            "rtt_stop" => serde_json::to_value(d.rtt_stop(bk, &opts)?).map_err(to_err),
            _ => Err(ErrorInfo::invalid_argument(format!(
                "动作 `{action}` 不在 Web 白名单内"
            ))),
        }
    })();

    // Drop session guard before recording audit to keep critical section tight.
    drop(_op_guard);
    record_web_audit(ctx, action, resolved_sid.as_str(), params, started, &res);
    wrap_action_result(res, started)
}

fn parse_m3_params<T: serde::de::DeserializeOwned>(params: &Value) -> Result<T, ErrorInfo> {
    // Support symbols passed as comma-separated string for sample_start by normalizing upstream if needed.
    serde_json::from_value(params.clone())
        .map_err(|e| ErrorInfo::invalid_argument(format!("动作参数无效：{e}")))
}

fn to_err(err: serde_json::Error) -> ErrorInfo {
    ErrorInfo::internal(format!("序列化动作结果失败：{err}"))
}

fn wrap_action_result(res: Result<Value, ErrorInfo>, _started: Instant) -> ApiReply {
    match res {
        Ok(v) => (200, json!({ "ok": true, "result": v }), None),
        Err(err) => (
            200,
            json!({ "ok": false, "error": error_info_json(&err) }),
            None,
        ),
    }
}

fn record_web_audit(
    ctx: &WebContext,
    action: &str,
    session_id: &str,
    params: &Value,
    started: Instant,
    result: &Result<Value, ErrorInfo>,
) {
    let wrapped = json!({
        "action": action,
        "params": params,
    });
    let safety_level = crate::audit::classify_rpc_safety(action, &wrapped);
    let outcome_str = match result {
        Ok(_) => "ok".to_owned(),
        Err(err) => err.code.clone(),
    };
    let exit_code = crate::audit::exit_code_for_outcome(result);
    let probe_serial = {
        let d = ctx.daemon.lock().unwrap_or_else(|p| p.into_inner());
        d.sessions
            .get(&SessionId::new(session_id))
            .and_then(|r| r.probe_serial.clone())
    };
    ctx.audit_logger.record(&crate::audit::AuditEntry {
        ts: ep_core::time::now_rfc3339(),
        ts_ms: now_unix_ms(),
        request_id: None,
        session_id: session_id.to_owned(),
        method: format!("web:{action}"),
        safety_level,
        confirmed: false,
        confirm_flash: false,
        confirm_chip_erase: false,
        args_summary: crate::audit::summarize_args(action, &wrapped),
        outcome: outcome_str,
        exit_code,
        duration_ms: started.elapsed().as_millis() as u64,
        probe_serial,
        backend: "web".to_owned(),
    });
}
