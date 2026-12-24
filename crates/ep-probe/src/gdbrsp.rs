//! Shared GDB Remote Serial Protocol (RSP) client over loopback TCP.
//!
//! Used by [`crate::jlink::JLinkGdbServerBackend`] and
//! [`crate::openocd::OpenOcdBackend`] so that all GDB Server based backends
//! share framing, checksums, ACK/NACK retransmission, packet-size negotiation,
//! memory/register access, execution control, breakpoints and timeout/cancel
//! handling.

use std::collections::{BTreeMap, VecDeque};
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ep_core::{codes, ErrorCategory, ErrorInfo};

/// Default timeout for one RSP request/reply round-trip.
pub const DEFAULT_RSP_TIMEOUT: Duration = Duration::from_secs(10);
/// Default timeout for connecting to the loopback GDB server.
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
/// Default maximum number of retransmissions on NACK or checksum mismatch.
pub const DEFAULT_MAX_RETRIES: usize = 3;
/// Default packet payload size before `qSupported` negotiation.
pub const DEFAULT_PACKET_SIZE: usize = 1024;
/// Upper bound applied to `PacketSize=` reported by the server.
pub const MAX_PACKET_SIZE: usize = 0x4000;

/// Software (`Z0`) vs hardware (`Z1`) breakpoint selector in GDB RSP.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GdbBreakKind {
    Software,
    Hardware,
}

/// Result of `qSupported` negotiation.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GdbSupported {
    pub raw: String,
    pub packet_size: Option<usize>,
    pub features: Vec<String>,
}

impl GdbSupported {
    pub fn has_feature(&self, name: &str) -> bool {
        self.features.iter().any(|feature| feature == name)
    }
}

/// Parsed GDB RSP stop reply packet (`T..`, `S..`, `W..`, `X..`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GdbStopReply {
    pub raw: String,
    pub kind: char,
    pub signal: u8,
    /// Register values embedded in `T` packets keyed by GDB register number.
    pub registers: BTreeMap<u8, u32>,
    pub thread_id: Option<u64>,
    pub stopped_by_breakpoint: bool,
    pub reason: String,
}

impl GdbStopReply {
    /// Parse a stop reply payload (without `$` / `#cs`).
    pub fn parse(payload: &str) -> Option<Self> {
        let mut chars = payload.chars();
        let kind = chars.next()?;
        if !matches!(kind, 'T' | 'S' | 'W' | 'X') {
            return None;
        }
        let rest = chars.as_str();
        if rest.len() < 2 {
            return None;
        }
        let signal = u8::from_str_radix(&rest[..2], 16).ok()?;
        let mut registers = BTreeMap::new();
        let mut thread_id = None;
        let mut stopped_by_breakpoint = false;
        let mut reason = match signal {
            0x02 => "interrupt",
            0x05 => "trap",
            0x0b => "segv",
            _ => "stop",
        }
        .to_owned();

        if kind == 'T' && rest.len() > 2 {
            let tail = rest[2..].trim_start_matches(';');
            for part in tail.split(';').filter(|part| !part.is_empty()) {
                let Some((key, value)) = part.split_once(':') else {
                    continue;
                };
                match key {
                    "thread" => {
                        thread_id = parse_hex_u64(value);
                    }
                    "hwbreak" | "swbreak" => {
                        stopped_by_breakpoint = true;
                        reason = "breakpoint".to_owned();
                    }
                    "core" | "watch" | "rwatch" | "awatch" | "create" | "replay" | "library" => {}
                    _ => {
                        if key.len() == 2 {
                            if let Ok(reg_num) = u8::from_str_radix(key, 16) {
                                if let Some(word) = parse_hex_le_u32(value) {
                                    registers.insert(reg_num, word);
                                }
                            }
                        }
                    }
                }
            }
        }
        if stopped_by_breakpoint && signal == 0x05 {
            reason = "breakpoint".to_owned();
        }
        Some(Self {
            raw: payload.to_owned(),
            kind,
            signal,
            registers,
            thread_id,
            stopped_by_breakpoint,
            reason,
        })
    }
}

/// Result of a GDB `qRcmd` / `monitor` command.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GdbMonitorResult {
    pub output: String,
    pub raw_reply: String,
}

impl GdbMonitorResult {
    /// Whether decoded monitor output contains obvious failure text from
    /// SEGGER J-Link or OpenOCD (case-insensitive).
    pub fn has_error_text(&self) -> bool {
        monitor_output_has_error(&self.output)
    }
}

/// Recognize obvious monitor failure messages while ignoring normal replies
/// such as `"Resetting target"`, `"Halted"` or `"OK"`.
pub fn monitor_output_has_error(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    [
        "expected ",
        "error",
        "failed",
        "unknown command",
        "cannot ",
        "could not ",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// TCP GDB RSP client with framing, checksum, ACK/NACK retransmission and
/// bounded cancellation/timeout.
pub struct GdbRspClient {
    stream: TcpStream,
    rx_buf: VecDeque<u8>,
    pending_packets: VecDeque<String>,
    timeout: Duration,
    max_packet_size: usize,
    max_retries: usize,
    cancel: Arc<AtomicBool>,
    console_output: Vec<String>,
    vcont_actions: Vec<String>,
    vcont_queried: bool,
    last_frame: Option<Vec<u8>>,
}

impl std::fmt::Debug for GdbRspClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GdbRspClient")
            .field("timeout", &self.timeout)
            .field("max_packet_size", &self.max_packet_size)
            .field("max_retries", &self.max_retries)
            .field("cancelled", &self.cancel.load(Ordering::Relaxed))
            .finish()
    }
}

impl GdbRspClient {
    /// Connect to a loopback GDB server with a bounded TCP connect timeout.
    pub fn connect(
        addr: SocketAddr,
        connect_timeout: Duration,
        timeout: Duration,
    ) -> Result<Self, ErrorInfo> {
        if !addr.ip().is_loopback() {
            return Err(ErrorInfo::invalid_argument(format!(
                "GDB RSP 仅允许连接本机回环地址，拒绝 {addr}"
            )));
        }
        let stream = TcpStream::connect_timeout(&addr, connect_timeout).map_err(|err| {
            ErrorInfo::new(
                codes::GDB_RSP_ERROR,
                ErrorCategory::Probe,
                format!("无法连接本机 GDB Server {addr}: {err}"),
            )
            .retryable(true)
            .next_action("确认 GDB Server 已启动并监听 127.0.0.1 对应端口")
        })?;
        Self::from_stream(stream, timeout)
    }

    /// Wrap an already-connected loopback TCP stream.
    pub fn from_stream(stream: TcpStream, timeout: Duration) -> Result<Self, ErrorInfo> {
        if !stream
            .peer_addr()
            .map(|addr| addr.ip().is_loopback())
            .unwrap_or(false)
        {
            return Err(ErrorInfo::invalid_argument(
                "GDB RSP 仅允许连接本机回环地址",
            ));
        }
        Ok(Self {
            stream,
            rx_buf: VecDeque::new(),
            pending_packets: VecDeque::new(),
            timeout,
            max_packet_size: DEFAULT_PACKET_SIZE,
            max_retries: DEFAULT_MAX_RETRIES,
            cancel: Arc::new(AtomicBool::new(false)),
            console_output: Vec::new(),
            vcont_actions: Vec::new(),
            vcont_queried: false,
            last_frame: None,
        })
    }

    pub fn cancel_handle(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancel)
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    pub fn set_timeout(&mut self, timeout: Duration) {
        self.timeout = timeout;
    }

    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    pub fn max_packet_size(&self) -> usize {
        self.max_packet_size
    }

    pub fn console_output(&self) -> &[String] {
        &self.console_output
    }

    /// Compute the GDB RSP checksum: sum of bytes modulo 256.
    pub fn checksum(payload: &[u8]) -> u8 {
        payload
            .iter()
            .fold(0u8, |acc, byte| acc.wrapping_add(*byte))
    }

    /// Encode a binary payload into a framed `$payload#xx` packet, escaping
    /// special bytes and computing the checksum over the escaped body.
    pub fn encode_frame(payload: &[u8]) -> Vec<u8> {
        let mut body = Vec::with_capacity(payload.len() + 8);
        for &byte in payload {
            if matches!(byte, b'$' | b'#' | b'}' | b'*') {
                body.push(b'}');
                body.push(byte ^ 0x20);
            } else {
                body.push(byte);
            }
        }
        let checksum = Self::checksum(&body);
        let mut frame = Vec::with_capacity(body.len() + 4);
        frame.push(b'$');
        frame.extend_from_slice(&body);
        frame.push(b'#');
        let hex = format!("{checksum:02x}");
        frame.extend_from_slice(hex.as_bytes());
        frame
    }

    /// Unescape the body of a received frame (checksum already verified over
    /// the raw wire bytes).
    pub fn unescape_body(body: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(body.len());
        let mut iter = body.iter().copied();
        while let Some(byte) = iter.next() {
            if byte == b'}' {
                if let Some(next) = iter.next() {
                    out.push(next ^ 0x20);
                }
            } else {
                out.push(byte);
            }
        }
        out
    }

    /// Send an RSP command and wait for the reply payload.
    pub fn request(&mut self, command: &str) -> Result<String, ErrorInfo> {
        self.request_bytes(command.as_bytes())
    }

    /// Send a binary RSP command and wait for the reply payload.
    pub fn request_bytes(&mut self, command: &[u8]) -> Result<String, ErrorInfo> {
        let deadline = Instant::now() + self.timeout;
        let frame = Self::encode_frame(command);
        self.send_frame_with_retries(&frame, deadline)?;
        self.read_packet_with_retries(deadline)
    }

    /// Send a packet and wait only for its ACK (used for asynchronous `c`/`s`).
    pub fn send_only(&mut self, command: &[u8]) -> Result<(), ErrorInfo> {
        let deadline = Instant::now() + self.timeout;
        let frame = Self::encode_frame(command);
        self.send_frame_with_retries(&frame, deadline)
    }

    /// Write raw control byte (for example `0x03` Ctrl-C interrupt while running).
    pub fn send_interrupt(&mut self) -> Result<(), ErrorInfo> {
        let deadline = Instant::now() + self.timeout;
        self.write_all_deadline(&[0x03], deadline)
    }

    /// Query `qSupported` and negotiate the maximum packet size.
    pub fn query_supported(&mut self) -> Result<GdbSupported, ErrorInfo> {
        let reply = self.request(
            "qSupported:multiprocess+;swbreak+;hwbreak+;qRelocInsn+;vContSupported+;PacketSize=4000",
        )?;
        let mut supported = GdbSupported {
            raw: reply.clone(),
            packet_size: None,
            features: Vec::new(),
        };
        for part in reply.split(';').filter(|part| !part.is_empty()) {
            if let Some(size_hex) = part.strip_prefix("PacketSize=") {
                if let Ok(size) = usize::from_str_radix(size_hex.trim(), 16) {
                    let bounded = size.clamp(64, MAX_PACKET_SIZE);
                    supported.packet_size = Some(bounded);
                    self.max_packet_size = bounded;
                }
            } else {
                supported.features.push(part.to_owned());
            }
        }
        Ok(supported)
    }

    /// Query the target's current stop state with `?`.
    pub fn query_stop_reply(&mut self) -> Result<GdbStopReply, ErrorInfo> {
        let reply = self.request("?")?;
        if let Some(stop) = GdbStopReply::parse(&reply) {
            return Ok(stop);
        }
        if is_error_reply(&reply) {
            return Err(ErrorInfo::gdb_rsp(format!("GDB `?` 返回错误：{reply}")));
        }
        Err(ErrorInfo::gdb_rsp(format!(
            "无法解析 GDB `?` 停止回复：{reply}"
        )))
    }

    /// Query `vCont?` and record which execution control actions are supported.
    pub fn query_vcont(&mut self) -> Result<Vec<String>, ErrorInfo> {
        let reply = self.request("vCont?")?;
        if reply.is_empty() {
            self.vcont_actions.clear();
            self.vcont_queried = true;
            return Ok(Vec::new());
        }
        if let Some(rest) = reply.strip_prefix("vCont;") {
            self.vcont_actions = rest
                .split(';')
                .filter(|action| !action.is_empty())
                .map(str::to_owned)
                .collect();
        } else {
            self.vcont_actions.clear();
        }
        self.vcont_queried = true;
        Ok(self.vcont_actions.clone())
    }

    fn supports_vcont_action(&self, action: &str) -> bool {
        self.vcont_actions
            .iter()
            .any(|item| item == action || item.starts_with(&format!("{action}:")))
    }

    /// Read all general-purpose registers via `g`.
    pub fn read_registers_raw(&mut self) -> Result<Vec<u8>, ErrorInfo> {
        let reply = self.request("g")?;
        if is_error_reply(&reply) {
            return Err(ErrorInfo::gdb_rsp(format!("GDB `g` 返回错误：{reply}")));
        }
        decode_hex(&reply)
            .map_err(|err| ErrorInfo::gdb_rsp(format!("GDB `g` 返回非法十六进制：{err}")))
    }

    /// Write all registers via `G`.
    pub fn write_registers_raw(&mut self, registers: &[u8]) -> Result<(), ErrorInfo> {
        let reply = self.request(&format!("G{}", encode_hex(registers)))?;
        expect_ok(&reply, "G")
    }

    /// Read a single register via `p<n>`.
    pub fn read_register(&mut self, reg_num: u8) -> Result<Vec<u8>, ErrorInfo> {
        let reply = self.request(&format!("p{reg_num:02x}"))?;
        if is_error_reply(&reply) {
            return Err(ErrorInfo::gdb_rsp(format!(
                "GDB `p{reg_num:02x}` 返回错误：{reply}"
            )));
        }
        decode_hex(&reply).map_err(|err| {
            ErrorInfo::gdb_rsp(format!("GDB `p{reg_num:02x}` 返回非法十六进制：{err}"))
        })
    }

    /// Write a single register via `P<n>=<hex>`.
    pub fn write_register(&mut self, reg_num: u8, value_le: &[u8]) -> Result<(), ErrorInfo> {
        let reply = self.request(&format!("P{reg_num:02x}={}", encode_hex(value_le)))?;
        expect_ok(&reply, "P")
    }

    /// Read memory in negotiated chunks via `m<addr>,<len>`.
    pub fn read_memory(&mut self, address: u32, length: usize) -> Result<Vec<u8>, ErrorInfo> {
        if length == 0 {
            return Ok(Vec::new());
        }
        let chunk_bytes = ((self.max_packet_size.saturating_sub(16)) / 2).max(16);
        let mut out = Vec::with_capacity(length);
        let mut offset = 0usize;
        while offset < length {
            let take = (length - offset).min(chunk_bytes);
            let addr = address
                .checked_add(u32::try_from(offset).map_err(|_| {
                    ErrorInfo::invalid_argument("GDB 内存读取长度超出 32 位地址空间")
                })?)
                .ok_or_else(|| ErrorInfo::invalid_argument("GDB 内存读取地址溢出"))?;
            let reply = self.request(&format!("m{addr:x},{take:x}"))?;
            if is_error_reply(&reply) || reply.is_empty() {
                return Err(ErrorInfo::memory_out_of_range(
                    addr,
                    take,
                    &format!("GDB RSP 返回 `{reply}`"),
                ));
            }
            let bytes = decode_hex(&reply).map_err(|err| {
                ErrorInfo::gdb_rsp(format!(
                    "GDB `m{addr:x},{take:x}` 返回非法十六进制数据：{err}"
                ))
            })?;
            if bytes.len() != take {
                return Err(ErrorInfo::gdb_rsp(format!(
                    "GDB 内存读取长度不匹配：期望 {take} 字节，实际 {} 字节",
                    bytes.len()
                )));
            }
            out.extend_from_slice(&bytes);
            offset += take;
        }
        Ok(out)
    }

    /// Write memory in negotiated chunks via `M<addr>,<len>:<hex>`.
    pub fn write_memory(&mut self, address: u32, data: &[u8]) -> Result<(), ErrorInfo> {
        if data.is_empty() {
            return Ok(());
        }
        let chunk_bytes = ((self.max_packet_size.saturating_sub(32)) / 2).max(16);
        let mut offset = 0usize;
        while offset < data.len() {
            let take = (data.len() - offset).min(chunk_bytes);
            let addr = address
                .checked_add(u32::try_from(offset).map_err(|_| {
                    ErrorInfo::invalid_argument("GDB 内存写入长度超出 32 位地址空间")
                })?)
                .ok_or_else(|| ErrorInfo::invalid_argument("GDB 内存写入地址溢出"))?;
            let chunk = &data[offset..offset + take];
            let reply = self.request(&format!("M{addr:x},{take:x}:{}", encode_hex(chunk)))?;
            if is_error_reply(&reply) || reply.is_empty() {
                return Err(ErrorInfo::memory_out_of_range(
                    addr,
                    take,
                    &format!("GDB RSP 返回 `{reply}`"),
                ));
            }
            if reply != "OK" {
                return Err(ErrorInfo::gdb_rsp(format!("GDB 写入内存失败：`{reply}`")));
            }
            offset += take;
        }
        Ok(())
    }

    /// Continue execution without waiting for a stop reply (bounded by ACK timeout).
    pub fn continue_async(&mut self) -> Result<(), ErrorInfo> {
        if !self.vcont_queried {
            let _ = self.query_vcont();
        }
        if self.supports_vcont_action("c") {
            self.send_only(b"vCont;c")
        } else {
            self.send_only(b"c")
        }
    }

    /// Continue execution and wait for the next stop reply.
    pub fn continue_and_wait(&mut self) -> Result<GdbStopReply, ErrorInfo> {
        if !self.vcont_queried {
            let _ = self.query_vcont();
        }
        let cmd: &[u8] = if self.supports_vcont_action("c") {
            b"vCont;c"
        } else {
            b"c"
        };
        let deadline = Instant::now() + self.timeout;
        let frame = Self::encode_frame(cmd);
        self.send_frame_with_retries(&frame, deadline)?;
        self.wait_for_stop_reply(deadline)
    }

    /// Single-step one instruction and wait for the stop reply.
    pub fn step_and_wait(&mut self) -> Result<GdbStopReply, ErrorInfo> {
        if !self.vcont_queried {
            let _ = self.query_vcont();
        }
        let cmd: &[u8] = if self.supports_vcont_action("s") {
            b"vCont;s"
        } else {
            b"s"
        };
        let deadline = Instant::now() + self.timeout;
        let frame = Self::encode_frame(cmd);
        self.send_frame_with_retries(&frame, deadline)?;
        self.wait_for_stop_reply(deadline)
    }

    /// Interrupt a running target (`0x03`) and wait for the stop reply.
    pub fn interrupt_and_wait(&mut self) -> Result<GdbStopReply, ErrorInfo> {
        let deadline = Instant::now() + self.timeout;
        self.send_interrupt()?;
        match self.wait_for_stop_reply(deadline) {
            Ok(stop) => Ok(stop),
            Err(err) if err.code == codes::GDB_RSP_ERROR => {
                let query = self.request("?")?;
                GdbStopReply::parse(&query)
                    .ok_or_else(|| ErrorInfo::gdb_rsp(format!("中断后查询状态失败：{query}")))
            }
            Err(err) => Err(err),
        }
    }

    /// Wait for an asynchronous stop reply (`T`/`S`/`W`/`X`), ignoring/gathering
    /// console `O` packets and queuing unrelated replies.
    pub fn wait_for_stop_reply(&mut self, deadline: Instant) -> Result<GdbStopReply, ErrorInfo> {
        loop {
            let packet = self.read_packet_with_retries(deadline)?;
            if packet.is_empty() {
                continue;
            }
            if let Some(console_bytes) = decode_console_packet(&packet) {
                self.console_output
                    .push(String::from_utf8_lossy(&console_bytes).into_owned());
                continue;
            }
            if is_error_reply(&packet) {
                return Err(ErrorInfo::gdb_rsp(format!(
                    "GDB 执行控制返回错误：`{packet}`"
                )));
            }
            if let Some(stop) = GdbStopReply::parse(&packet) {
                return Ok(stop);
            }
            self.pending_packets.push_back(packet);
        }
    }

    /// Run a GDB `monitor` / `qRcmd` command and collect console output.
    ///
    /// Supports both OpenOCD style (`O<hex>` console chunks followed by a
    /// final `OK`/`E..` packet) and SEGGER J-Link GDB Server style (a single
    /// bare hex-encoded ASCII payload with no trailing `OK`, or literal `OK`).
    pub fn monitor(&mut self, command: &str) -> Result<GdbMonitorResult, ErrorInfo> {
        let deadline = Instant::now() + self.timeout;
        let payload = format!("qRcmd,{}", encode_hex(command.as_bytes()));
        let frame = Self::encode_frame(payload.as_bytes());
        self.send_frame_with_retries(&frame, deadline)?;
        let mut output = String::new();
        let raw_reply;
        loop {
            let packet = self.read_packet_with_retries(deadline)?;
            if packet == "OK" {
                raw_reply = packet;
                break;
            }
            if packet.starts_with('O') {
                if let Some(console_bytes) = decode_console_packet(&packet) {
                    output.push_str(&String::from_utf8_lossy(&console_bytes));
                    continue;
                }
            }
            if is_error_reply(&packet) {
                return Err(ErrorInfo::gdb_rsp(format!(
                    "monitor `{command}` 失败：`{packet}`"
                )));
            }
            if !packet.is_empty() && packet.len() % 2 == 0 {
                if let Ok(bytes) = decode_hex(&packet) {
                    output.push_str(&String::from_utf8_lossy(&bytes));
                    raw_reply = packet;
                    break;
                }
            }
            raw_reply = packet;
            break;
        }
        Ok(GdbMonitorResult { output, raw_reply })
    }

    /// Run `monitor` and optionally reject replies whose decoded text carries
    /// obvious failure semantics (`expected ...`, `error`, `failed`, etc.).
    pub fn monitor_checked(
        &mut self,
        command: &str,
        reject_error_text: bool,
    ) -> Result<GdbMonitorResult, ErrorInfo> {
        let result = self.monitor(command)?;
        if reject_error_text && result.has_error_text() {
            return Err(ErrorInfo::gdb_rsp(format!(
                "monitor `{command}` 返回错误文本：{}",
                result.output.trim()
            )));
        }
        Ok(result)
    }

    /// Insert a breakpoint (`Z0` software or `Z1` hardware).
    pub fn insert_breakpoint(&mut self, kind: GdbBreakKind, address: u32) -> Result<(), ErrorInfo> {
        let cmd = format!("Z{},{:x},2", breakpoint_letter(kind), address & !1);
        let reply = self.request(&cmd)?;
        expect_ok(&reply, &cmd)
    }

    /// Remove a breakpoint (`z0` software or `z1` hardware).
    pub fn remove_breakpoint(&mut self, kind: GdbBreakKind, address: u32) -> Result<(), ErrorInfo> {
        let cmd = format!("z{},{:x},2", breakpoint_letter(kind), address & !1);
        let reply = self.request(&cmd)?;
        expect_ok(&reply, &cmd)
    }

    /// Insert a breakpoint with fallback: try `preferred` first and fall back to
    /// the other breakpoint kind when the server reports it as unsupported
    /// (empty reply or `E..` error).
    pub fn insert_breakpoint_with_fallback(
        &mut self,
        address: u32,
        preferred: GdbBreakKind,
    ) -> Result<GdbBreakKind, ErrorInfo> {
        let fallback = match preferred {
            GdbBreakKind::Software => GdbBreakKind::Hardware,
            GdbBreakKind::Hardware => GdbBreakKind::Software,
        };
        match self.insert_breakpoint(preferred, address) {
            Ok(()) => Ok(preferred),
            Err(first_err) => self
                .insert_breakpoint(fallback, address)
                .map(|()| fallback)
                .map_err(|_| first_err),
        }
    }

    fn send_frame_with_retries(
        &mut self,
        frame: &[u8],
        deadline: Instant,
    ) -> Result<(), ErrorInfo> {
        self.last_frame = Some(frame.to_vec());
        for attempt in 0..=self.max_retries {
            self.write_all_deadline(frame, deadline)?;
            match self.wait_for_ack(deadline)? {
                AckResult::Ack => return Ok(()),
                AckResult::Nack => {
                    if attempt == self.max_retries {
                        return Err(ErrorInfo::gdb_rsp(format!(
                            "GDB Server 连续 NACK 请求包（已重试 {} 次）",
                            self.max_retries
                        )));
                    }
                }
            }
        }
        Err(ErrorInfo::gdb_rsp("GDB RSP 请求发送失败"))
    }

    fn wait_for_ack(&mut self, deadline: Instant) -> Result<AckResult, ErrorInfo> {
        loop {
            let byte = self.read_byte_deadline(deadline, "等待 GDB Server ACK")?;
            match byte {
                b'+' => return Ok(AckResult::Ack),
                b'-' => return Ok(AckResult::Nack),
                b'$' => {
                    // Server switched directly to sending a packet (no-ack style);
                    // push `$` back and treat as acknowledged.
                    self.rx_buf.push_front(b'$');
                    return Ok(AckResult::Ack);
                }
                b'\r' | b'\n' | b'\0' => continue,
                other => {
                    return Err(ErrorInfo::gdb_rsp(format!(
                        "等待 ACK 时收到意外字节 0x{other:02x}"
                    )));
                }
            }
        }
    }

    fn read_packet_with_retries(&mut self, deadline: Instant) -> Result<String, ErrorInfo> {
        if let Some(pending) = self.pending_packets.pop_front() {
            return Ok(pending);
        }
        for attempt in 0..=self.max_retries {
            match self.read_one_packet(deadline)? {
                ParseOutcome::Packet(packet) => return Ok(packet),
                ParseOutcome::ChecksumMismatch => {
                    // Tell the server to resend the corrupted frame.
                    self.write_all_deadline(b"-", deadline)?;
                    if attempt == self.max_retries {
                        return Err(ErrorInfo::gdb_rsp(format!(
                            "GDB Server 回复包校验和连续错误（已重试 {} 次）",
                            self.max_retries
                        )));
                    }
                }
                ParseOutcome::NackReceived => {
                    if attempt == self.max_retries {
                        return Err(ErrorInfo::gdb_rsp(format!(
                            "GDB Server 对回复返回连续 NACK（已重试 {} 次）",
                            self.max_retries
                        )));
                    }
                    if let Some(frame) = self.last_frame.clone() {
                        self.write_all_deadline(&frame, deadline)?;
                    }
                }
            }
        }
        Err(ErrorInfo::gdb_rsp("读取 GDB RSP 回复失败"))
    }

    fn read_one_packet(&mut self, deadline: Instant) -> Result<ParseOutcome, ErrorInfo> {
        // Scan until `$`.
        loop {
            let byte = self.read_byte_deadline(deadline, "等待 GDB RSP 回复")?;
            match byte {
                b'$' => break,
                b'+' => continue,
                b'-' => return Ok(ParseOutcome::NackReceived),
                b'\r' | b'\n' | b'\0' => continue,
                _ => continue,
            }
        }

        let mut body = Vec::new();
        let mut csum: u8 = 0;
        loop {
            let byte = self.read_byte_deadline(deadline, "读取 GDB RSP 帧体")?;
            if byte == b'#' {
                break;
            }
            if byte == b'$' {
                // Restart at the new frame start.
                body.clear();
                csum = 0;
                continue;
            }
            csum = csum.wrapping_add(byte);
            body.push(byte);
            if body.len() > MAX_PACKET_SIZE * 2 {
                return Err(ErrorInfo::gdb_rsp("GDB RSP 帧体长度超出上限"));
            }
        }
        let hi = self.read_byte_deadline(deadline, "读取 GDB RSP 校验和高位")?;
        let lo = self.read_byte_deadline(deadline, "读取 GDB RSP 校验和低位")?;
        let expected = parse_hex_byte(hi, lo);
        if expected != Some(csum) {
            return Ok(ParseOutcome::ChecksumMismatch);
        }
        // Valid frame: acknowledge it unless cancelled.
        self.write_all_deadline(b"+", deadline)?;
        let unescaped = Self::unescape_body(&body);
        Ok(ParseOutcome::Packet(
            String::from_utf8_lossy(&unescaped).into_owned(),
        ))
    }

    fn write_all_deadline(&mut self, bytes: &[u8], deadline: Instant) -> Result<(), ErrorInfo> {
        let mut written = 0usize;
        while written < bytes.len() {
            if self.cancel.load(Ordering::Relaxed) {
                return Err(cancelled_rsp_error());
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(rsp_timeout_error("写入 GDB RSP 请求超时"));
            }
            let remaining = deadline.saturating_duration_since(now);
            let slice = remaining
                .min(Duration::from_millis(100))
                .max(Duration::from_millis(1));
            let _ = self.stream.set_write_timeout(Some(slice));
            match self.stream.write(&bytes[written..]) {
                Ok(0) => {
                    return Err(ErrorInfo::gdb_rsp(
                        "向 GDB Server 写入 0 字节（连接可能已断开）",
                    ));
                }
                Ok(n) => written += n,
                Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    continue;
                }
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err) => {
                    return Err(ErrorInfo::gdb_rsp(format!("写入 GDB Server 失败：{err}")));
                }
            }
        }
        Ok(())
    }

    fn read_byte_deadline(&mut self, deadline: Instant, context: &str) -> Result<u8, ErrorInfo> {
        loop {
            if let Some(byte) = self.rx_buf.pop_front() {
                return Ok(byte);
            }
            if self.cancel.load(Ordering::Relaxed) {
                return Err(cancelled_rsp_error());
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(rsp_timeout_error(&format!("GDB RSP 超时：{context}")));
            }
            let remaining = deadline.saturating_duration_since(now);
            let slice = remaining
                .min(Duration::from_millis(50))
                .max(Duration::from_millis(1));
            let _ = self.stream.set_read_timeout(Some(slice));
            let mut tmp = [0u8; 512];
            match self.stream.read(&mut tmp) {
                Ok(0) => {
                    return Err(ErrorInfo::gdb_rsp("GDB Server 已关闭 TCP 连接"));
                }
                Ok(n) => {
                    self.rx_buf.extend(&tmp[..n]);
                }
                Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    continue;
                }
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err) => {
                    return Err(ErrorInfo::gdb_rsp(format!("读取 GDB Server 失败：{err}")));
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AckResult {
    Ack,
    Nack,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ParseOutcome {
    Packet(String),
    ChecksumMismatch,
    NackReceived,
}

fn breakpoint_letter(kind: GdbBreakKind) -> char {
    match kind {
        GdbBreakKind::Software => '0',
        GdbBreakKind::Hardware => '1',
    }
}

fn cancelled_rsp_error() -> ErrorInfo {
    ErrorInfo::new(
        codes::GDB_RSP_ERROR,
        ErrorCategory::Probe,
        "GDB RSP 操作已被取消",
    )
    .retryable(true)
    .next_action("重新连接并重试该操作")
}

fn rsp_timeout_error(message: &str) -> ErrorInfo {
    ErrorInfo::timeout(message)
}

fn parse_hex_byte(hi: u8, lo: u8) -> Option<u8> {
    let hi = (hi as char).to_digit(16)?;
    let lo = (lo as char).to_digit(16)?;
    Some(((hi << 4) | lo) as u8)
}

fn parse_hex_u64(value: &str) -> Option<u64> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    u64::from_str_radix(trimmed, 16).ok()
}

fn parse_hex_le_u32(value: &str) -> Option<u32> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    let bytes = decode_hex(trimmed).ok()?;
    if bytes.is_empty() {
        return None;
    }
    let mut arr = [0u8; 4];
    let take = bytes.len().min(4);
    arr[..take].copy_from_slice(&bytes[..take]);
    Some(u32::from_le_bytes(arr))
}

fn is_error_reply(reply: &str) -> bool {
    reply.len() >= 2
        && reply.starts_with('E')
        && reply[1..].chars().all(|ch| ch.is_ascii_hexdigit())
}

/// Decode a GDB console output packet (`O<hex>`). Note that the final `OK`
/// reply also starts with `O`, so only accept packets whose remainder is a
/// non-empty, even-length hexadecimal payload.
fn decode_console_packet(packet: &str) -> Option<Vec<u8>> {
    let hex = packet.strip_prefix('O')?;
    if hex.is_empty() {
        return None;
    }
    decode_hex(hex).ok()
}

fn expect_ok(reply: &str, cmd: &str) -> Result<(), ErrorInfo> {
    if reply == "OK" {
        return Ok(());
    }
    if is_error_reply(reply) || reply.is_empty() {
        return Err(ErrorInfo::gdb_rsp(format!(
            "GDB 命令 `{cmd}` 未成功：`{reply}`"
        )));
    }
    Err(ErrorInfo::gdb_rsp(format!(
        "GDB 命令 `{cmd}` 返回意外回复：`{reply}`"
    )))
}

/// Encode bytes as lowercase hexadecimal ASCII.
pub fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

/// Decode a lowercase/uppercase hexadecimal ASCII string.
pub fn decode_hex(input: &str) -> Result<Vec<u8>, String> {
    if input.len() % 2 != 0 {
        return Err(format!("奇数长度十六进制串（{} 字符）", input.len()));
    }
    let mut out = Vec::with_capacity(input.len() / 2);
    let bytes = input.as_bytes();
    for pair in bytes.chunks_exact(2) {
        let hi = (pair[0] as char)
            .to_digit(16)
            .ok_or_else(|| format!("非法十六进制字符 {}", pair[0] as char))?;
        let lo = (pair[1] as char)
            .to_digit(16)
            .ok_or_else(|| format!("非法十六进制字符 {}", pair[1] as char))?;
        out.push(((hi << 4) | lo) as u8);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_encoding_and_checksum() {
        let frame = GdbRspClient::encode_frame(b"qSupported");
        assert_eq!(GdbRspClient::checksum(b"qSupported"), 0x37);
        assert_eq!(frame, b"$qSupported#37");
    }

    #[test]
    fn escape_and_unescape_round_trip() {
        let raw = vec![b'$', b'#', b'}', b'*', 0x00, 0xff];
        let frame = GdbRspClient::encode_frame(&raw);
        // Body starts after `$`, ends before `#xx`; unescape directly.
        let hash_pos = frame.len() - 3;
        assert_eq!(frame[hash_pos], b'#');
        let body = &frame[1..hash_pos];
        assert_eq!(GdbRspClient::unescape_body(body), raw);
        let parsed_checksum = parse_hex_byte(frame[frame.len() - 2], frame[frame.len() - 1]);
        assert_eq!(parsed_checksum, Some(GdbRspClient::checksum(body)));
    }

    #[test]
    fn stop_reply_parsing() {
        let stop = GdbStopReply::parse("T05thread:1;0d:00000120;0f:00040008;hwbreak:;").unwrap();
        assert_eq!(stop.kind, 'T');
        assert_eq!(stop.signal, 0x05);
        assert_eq!(stop.thread_id, Some(1));
        assert_eq!(stop.registers.get(&0x0d), Some(&0x2001_0000));
        assert_eq!(stop.registers.get(&0x0f), Some(&0x0800_0400));
        assert!(stop.stopped_by_breakpoint);
        assert_eq!(stop.reason, "breakpoint");

        let step = GdbStopReply::parse("T050d:00000120;0f:02040008;").unwrap();
        assert_eq!(step.registers.get(&0x0f), Some(&0x0800_0402));
        assert!(!step.stopped_by_breakpoint);

        let interrupts = GdbStopReply::parse("T02").unwrap();
        assert_eq!(interrupts.signal, 0x02);
        assert_eq!(interrupts.reason, "interrupt");
    }

    #[test]
    fn hex_codec_round_trip() {
        let bytes = [0x00, 0x01, 0xde, 0xad, 0xbe, 0xef, 0xff];
        let text = encode_hex(&bytes);
        assert_eq!(text, "0001deadbeefff");
        assert_eq!(decode_hex(&text).unwrap(), bytes);
        assert!(decode_hex("abc").is_err());
        assert!(decode_hex("zz").is_err());
    }
}
