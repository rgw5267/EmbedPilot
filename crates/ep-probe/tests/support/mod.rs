//! Shared test-only mock GDB RSP server, launcher and J-Link flash executor.
//!
//! These mocks speak real GDB RSP framing over loopback TCP (`$...#xx`, ACK/NACK,
//! retransmission, checksums, memory/register packets, breakpoints, async stop
//! replies) so the production client and backends are exercised end to end
//! without any hardware or external tool.
#![allow(dead_code)]

use std::collections::HashMap;
use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use ep_core::{codes, ErrorCategory, ErrorInfo};
use ep_probe::{
    GdbRspClient, GdbServerLauncher, JLinkExecOutcome, JLinkFlashExecutor, LaunchedGdbServer,
    ManagedServer, ServerFlavor, ServerSpec,
};

#[derive(Debug, Clone)]
pub struct MockServerConfig {
    /// Value advertised in `qSupported` as `PacketSize=<hex>`.
    pub packet_size: usize,
    /// Whether `vCont?` advertises `vCont;c;C;s;S`.
    pub vcont: bool,
    /// If true `c`/`vCont;c` immediately produces a `T05` stop reply; if false
    /// it behaves like an async continue that only stops on interrupt.
    pub stop_on_continue: bool,
    /// Reject `Z1`/`z1` hardware breakpoints with `E01` (forces `Z0` fallback).
    pub reject_z1: bool,
    /// NACK the next N request frames before accepting one (`-`).
    pub nack_requests: usize,
    /// Corrupt the checksum of the next N reply frames once each.
    pub corrupt_replies: usize,
    /// Read frames but never ACK/reply (forces client timeout).
    pub silent: bool,
    /// Close the TCP connection when the Nth request frame arrives.
    pub close_requests: Option<usize>,
    pub initial_pc: u32,
    pub reset_pc: u32,
    pub step_bytes: u32,
    /// Return `E01` for `m`/`M` memory packets.
    pub memory_error: bool,
    /// Preloaded memory bytes.
    pub memory: HashMap<u32, u8>,
    /// Emulate SEGGER J-Link GDB Server monitor semantics:
    /// - `vCont?` -> empty packet
    /// - `monitor reset halt` -> bare hex text `"Expected an decimal digit (0-9)\r\n"` (no trailing `OK`)
    /// - `monitor reset` -> bare hex text `"Resetting target\r\n"` (no trailing `OK`)
    /// - `monitor halt` -> literal `OK`
    /// - `?` -> `S05`
    pub segger_monitor: bool,
    /// If set, `monitor reset` returns this text (bare hex under `segger_monitor`) and does not reset PC.
    pub fail_reset_text: Option<String>,
    /// If true, `monitor reset` reports success text but leaves PC unchanged.
    pub reset_keeps_pc: bool,
    /// Emit multiple `O<hex>` console packets before final `OK` (OpenOCD style).
    pub multi_chunk_monitor: bool,
    /// Per-test `qRcmd` monitor reply overrides: `(prefix, reply_packets)`. First matching prefix wins.
    pub monitor_reply_overrides: Vec<(String, Vec<String>)>,
    /// Optional initial values for GDB raw registers 25..31 (xpsr/MSP/PSP/PRIMASK/BASEPRI/FAULTMASK/CONTROL).
    pub special_regs: HashMap<u32, u32>,
}

impl Default for MockServerConfig {
    fn default() -> Self {
        Self {
            packet_size: 0x400,
            vcont: true,
            stop_on_continue: false,
            reject_z1: false,
            nack_requests: 0,
            corrupt_replies: 0,
            silent: false,
            close_requests: None,
            initial_pc: 0x0800_0400,
            reset_pc: 0x0800_0400,
            step_bytes: 2,
            memory_error: false,
            memory: HashMap::new(),
            segger_monitor: false,
            fail_reset_text: None,
            reset_keeps_pc: false,
            multi_chunk_monitor: false,
            monitor_reply_overrides: Vec::new(),
            special_regs: HashMap::new(),
        }
    }
}

impl MockServerConfig {
    pub fn with_memory(mut self, address: u32, bytes: &[u8]) -> Self {
        for (index, byte) in bytes.iter().enumerate() {
            self.memory.insert(address + index as u32, *byte);
        }
        self
    }
}

#[derive(Debug, Clone, Default)]
pub struct MockLog {
    /// Raw wire frames received from the client (`$...#xx`).
    pub raw_frames: Vec<String>,
    /// Processed (unescaped) request payloads; retransmitted NACKed frames do
    /// not appear here.
    pub requests: Vec<String>,
    pub nacks_sent: usize,
    pub nacks_received: usize,
    pub corrupt_sent: usize,
    pub interrupts: usize,
    pub connections: usize,
    pub continued: usize,
    pub stepped: usize,
    /// Payloads sent back for each processed request (for test debugging).
    pub replies: Vec<Vec<String>>,
    pub written_replies: Vec<String>,
    /// Decoded `qRcmd` monitor command strings in order.
    pub monitor_commands: Vec<String>,
}

struct CoreState {
    regs: Vec<u32>,
    memory: HashMap<u32, u8>,
    running: bool,
}

struct ServerShared {
    config: Mutex<MockServerConfig>,
    log: Mutex<MockLog>,
    core: Mutex<CoreState>,
}

pub struct MockGdbServer {
    addr: SocketAddr,
    shared: Arc<ServerShared>,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl MockGdbServer {
    pub fn start(config: MockServerConfig) -> Result<Self, ErrorInfo> {
        Self::start_on(0, config)
    }

    pub fn start_on(port: u16, config: MockServerConfig) -> Result<Self, ErrorInfo> {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port)).map_err(|err| {
            ErrorInfo::new(
                codes::GDB_RSP_ERROR,
                ErrorCategory::Probe,
                format!("mock server bind 127.0.0.1:{port} failed: {err}"),
            )
        })?;
        let addr = listener
            .local_addr()
            .map_err(|err| ErrorInfo::gdb_rsp(format!("mock server local_addr failed: {err}")))?;
        listener.set_nonblocking(true).map_err(|err| {
            ErrorInfo::gdb_rsp(format!("mock server set_nonblocking failed: {err}"))
        })?;

        let mut regs = vec![0u32; 32];
        regs[13] = 0x2001_0000; // sp
        regs[14] = 0xFFFF_FFFF; // lr
        regs[15] = config.initial_pc;
        regs[16] = 0x0100_0000; // xpsr (g packet word 16)
        regs[25] = 0x0100_0000; // xpsr (`p19`)
        regs[26] = 0x2001_0000; // MSP (`p1a`) default mirrors initial SP
        for (idx, val) in &config.special_regs {
            if let Some(slot) = regs.get_mut(*idx as usize) {
                *slot = *val;
            }
        }
        let mut memory = config.memory.clone();
        if config.segger_monitor {
            let word = (config.reset_pc | 1).to_le_bytes();
            for (idx, byte) in word.iter().enumerate() {
                memory.entry(0x0800_0004 + idx as u32).or_insert(*byte);
            }
        }
        let shared = Arc::new(ServerShared {
            log: Mutex::new(MockLog::default()),
            core: Mutex::new(CoreState {
                regs,
                memory,
                running: false,
            }),
            config: Mutex::new(config),
        });
        let stop = Arc::new(AtomicBool::new(false));
        let thread_shared = Arc::clone(&shared);
        let thread_stop = Arc::clone(&stop);
        let join = std::thread::spawn(move || {
            while !thread_stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        thread_shared.log.lock().unwrap().connections += 1;
                        let _ = stream.set_nodelay(true);
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(20)));
                        handle_connection(stream, &thread_shared, &thread_stop);
                    }
                    Err(err) if err.kind() == ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Ok(Self {
            addr,
            shared,
            stop,
            join: Some(join),
        })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn connect_client(&self, timeout: Duration) -> Result<GdbRspClient, ErrorInfo> {
        GdbRspClient::connect(self.addr, Duration::from_secs(2), timeout)
    }

    pub fn log(&self) -> MockLog {
        self.shared.log.lock().unwrap().clone()
    }

    pub fn update_config<F: FnOnce(&mut MockServerConfig)>(&self, update: F) {
        update(&mut self.shared.config.lock().unwrap());
    }

    pub fn write_memory_state(&self, address: u32, data: &[u8]) {
        let mut core = self.shared.core.lock().unwrap();
        for (index, byte) in data.iter().enumerate() {
            core.memory.insert(address + index as u32, *byte);
        }
    }
}

impl Drop for MockGdbServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

fn esc_body_checksum(body: &[u8]) -> (Vec<u8>, u8) {
    let mut escaped = Vec::with_capacity(body.len() + 8);
    for &byte in body {
        if matches!(byte, b'$' | b'#' | b'}' | b'*') {
            escaped.push(b'}');
            escaped.push(byte ^ 0x20);
        } else {
            escaped.push(byte);
        }
    }
    let mut sum = 0u8;
    for &byte in &escaped {
        sum = sum.wrapping_add(byte);
    }
    (escaped, sum)
}

fn encode_payload(payload: &[u8]) -> Vec<u8> {
    let (body, sum) = esc_body_checksum(payload);
    let mut frame = Vec::with_capacity(body.len() + 4);
    frame.push(b'$');
    frame.extend_from_slice(&body);
    frame.push(b'#');
    frame.extend_from_slice(format!("{sum:02x}").as_bytes());
    frame
}

fn encode_corrupt(payload: &[u8]) -> Vec<u8> {
    let mut frame = encode_payload(payload);
    // Flip the last checksum nibble so the client detects the mismatch.
    let last = frame.len() - 1;
    frame[last] = if frame[last] == b'0' { b'1' } else { b'0' };
    frame
}

fn unescape(body: &[u8]) -> Vec<u8> {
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

fn encode_hex(bytes: &[u8]) -> String {
    let hex = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(hex[(byte >> 4) as usize] as char);
        out.push(hex[(byte & 0x0f) as usize] as char);
    }
    out
}

fn decode_hex(text: &str) -> Option<Vec<u8>> {
    if text.len() % 2 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(text.len() / 2);
    let bytes = text.as_bytes();
    for pair in bytes.chunks_exact(2) {
        let hi = (pair[0] as char).to_digit(16)?;
        let lo = (pair[1] as char).to_digit(16)?;
        out.push(((hi << 4) | lo) as u8);
    }
    Some(out)
}

fn hex_u32(text: &str) -> Option<u32> {
    u32::from_str_radix(text.trim(), 16).ok()
}

enum ParseState {
    Idle,
    Body(Vec<u8>, u8),
    Sum1(Vec<u8>, u8, u8),
    Sum2(Vec<u8>, u8, u8),
}

fn handle_connection(mut stream: TcpStream, shared: &Arc<ServerShared>, stop: &Arc<AtomicBool>) {
    let mut state = ParseState::Idle;
    let mut buf = [0u8; 1024];
    let mut last_replies: Vec<Vec<u8>> = Vec::new();

    'outer: while !stop.load(Ordering::SeqCst) {
        let n = match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                continue;
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
        };

        for &byte in &buf[..n] {
            match std::mem::replace(&mut state, ParseState::Idle) {
                ParseState::Idle => match byte {
                    b'$' => state = ParseState::Body(Vec::new(), 0),
                    b'+' => { /* client ACK for our reply */ }
                    b'-' => {
                        // Client NACKed our last reply: resend it.
                        shared.log.lock().unwrap().nacks_received += 1;
                        for frame in &last_replies {
                            if stream.write_all(frame).is_err() {
                                break 'outer;
                            }
                        }
                    }
                    0x03 => {
                        shared.log.lock().unwrap().interrupts += 1;
                        shared.core.lock().unwrap().running = false;
                        let reply = encode_payload(b"T02");
                        if stream.write_all(&reply).is_err() {
                            break 'outer;
                        }
                        last_replies = vec![reply];
                    }
                    _ => {}
                },
                ParseState::Body(mut body, sum) => match byte {
                    b'#' => state = ParseState::Sum1(body, sum, 0),
                    b'$' => state = ParseState::Body(Vec::new(), 0),
                    other => {
                        body.push(other);
                        state = ParseState::Body(body, sum.wrapping_add(other));
                    }
                },
                ParseState::Sum1(body, sum, _) => state = ParseState::Sum2(body, sum, byte),
                ParseState::Sum2(body, sum, hi) => {
                    let expected = ((hi as char).to_digit(16).unwrap_or(0) << 4)
                        | (byte as char).to_digit(16).unwrap_or(0);
                    if expected as u8 != sum {
                        if stream.write_all(b"-").is_err() {
                            break 'outer;
                        }
                        continue;
                    }
                    let payload_bytes = unescape(&body);
                    let payload = String::from_utf8_lossy(&payload_bytes).into_owned();
                    let raw = format!("${}#{:02x}", String::from_utf8_lossy(&body), sum);
                    {
                        let mut log = shared.log.lock().unwrap();
                        log.raw_frames.push(raw);
                    }

                    let config = shared.config.lock().unwrap().clone();
                    if config.silent {
                        continue;
                    }
                    if config.nack_requests > 0 {
                        shared.config.lock().unwrap().nack_requests -= 1;
                        shared.log.lock().unwrap().nacks_sent += 1;
                        if stream.write_all(b"-").is_err() {
                            break 'outer;
                        }
                        continue;
                    }
                    if let Some(close_after) = config.close_requests {
                        let seen = shared.log.lock().unwrap().requests.len() + 1;
                        if seen >= close_after {
                            // Drop the connection without ACK/reply.
                            break 'outer;
                        }
                    }
                    shared.log.lock().unwrap().requests.push(payload.clone());
                    let replies = build_replies(&payload, shared, &config);
                    shared.log.lock().unwrap().replies.push(replies.clone());
                    if stream.write_all(b"+").is_err() {
                        break 'outer;
                    }
                    let mut wire_frames = Vec::new();
                    let mut corrupt_remaining = config.corrupt_replies;
                    let mut sent_corrupt = false;
                    for reply in &replies {
                        let correct = encode_payload(reply.as_bytes());
                        wire_frames.push(correct.clone());
                        let mut wire = correct;
                        if !sent_corrupt && corrupt_remaining > 0 {
                            corrupt_remaining -= 1;
                            sent_corrupt = true;
                            wire = encode_corrupt(reply.as_bytes());
                            shared.log.lock().unwrap().corrupt_sent += 1;
                        } else if sent_corrupt {
                            // Only corrupt once per configured count; after NACK we
                            // already stored the full correct frame list.
                        }
                        if stream.write_all(&wire).is_err() {
                            break 'outer;
                        }
                        shared
                            .log
                            .lock()
                            .unwrap()
                            .written_replies
                            .push(reply.clone());
                    }
                    if sent_corrupt {
                        shared.config.lock().unwrap().corrupt_replies -= 1;
                    }
                    if !wire_frames.is_empty() {
                        last_replies = wire_frames;
                    }
                }
            }
        }
    }
}

fn stop_reply_05(pc: u32) -> String {
    // T05 with embedded PC (register 0x0f, little-endian hex bytes).
    format!("T05thread:1;0f:{};", encode_hex(&pc.to_le_bytes()))
}

fn build_replies(
    payload: &str,
    shared: &Arc<ServerShared>,
    config: &MockServerConfig,
) -> Vec<String> {
    if payload == "qSupported" || payload.starts_with("qSupported:") {
        return vec![format!(
            "PacketSize={:x};swbreak+;hwbreak+;vContSupported+",
            config.packet_size
        )];
    }
    if payload == "vCont?" {
        return vec![if config.vcont && !config.segger_monitor {
            "vCont;c;C;s;S".to_owned()
        } else {
            String::new()
        }];
    }
    if payload == "?" {
        if config.segger_monitor {
            return vec!["S05".to_owned()];
        }
        let pc = shared.core.lock().unwrap().regs[15];
        return vec![stop_reply_05(pc)];
    }
    if payload == "g" {
        let core = shared.core.lock().unwrap();
        // J-Link `g` only returns the 17 general-purpose words (r0..r12, sp, lr, pc, xpsr = 68 bytes),
        // omitting MSP/PSP/special registers which must be read via `p` packets.
        let count = core.regs.len().min(17);
        let mut raw = Vec::with_capacity(count * 4);
        for word in &core.regs[..count] {
            raw.extend_from_slice(&word.to_le_bytes());
        }
        return vec![encode_hex(&raw)];
    }
    if let Some(rest) = payload.strip_prefix('G') {
        if let Some(bytes) = decode_hex(rest) {
            let mut core = shared.core.lock().unwrap();
            for (index, word) in core.regs.iter_mut().enumerate() {
                let start = index * 4;
                if start + 4 <= bytes.len() {
                    *word = u32::from_le_bytes([
                        bytes[start],
                        bytes[start + 1],
                        bytes[start + 2],
                        bytes[start + 3],
                    ]);
                }
            }
            return vec!["OK".to_owned()];
        }
        return vec!["E01".to_owned()];
    }
    if let Some(rest) = payload.strip_prefix('p') {
        if let Some(reg) = hex_u32(rest) {
            let core = shared.core.lock().unwrap();
            if let Some(word) = core.regs.get(reg as usize) {
                return vec![encode_hex(&word.to_le_bytes())];
            }
        }
        return vec!["E01".to_owned()];
    }
    if let Some(rest) = payload.strip_prefix('P') {
        if let Some((reg_text, value_text)) = rest.split_once('=') {
            if let (Some(reg), Some(bytes)) = (hex_u32(reg_text), decode_hex(value_text)) {
                if bytes.len() >= 4 {
                    let mut core = shared.core.lock().unwrap();
                    if let Some(slot) = core.regs.get_mut(reg as usize) {
                        *slot = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
                        return vec!["OK".to_owned()];
                    }
                }
            }
        }
        return vec!["E01".to_owned()];
    }
    if let Some(rest) = payload.strip_prefix('m') {
        if config.memory_error {
            return vec!["E01".to_owned()];
        }
        if let Some((addr_text, len_text)) = rest.split_once(',') {
            if let (Some(addr), Some(len)) = (hex_u32(addr_text), hex_u32(len_text)) {
                let core = shared.core.lock().unwrap();
                let mut bytes = Vec::with_capacity(len as usize);
                for offset in 0..len {
                    let byte = core
                        .memory
                        .get(&addr.wrapping_add(offset))
                        .copied()
                        .unwrap_or(0);
                    bytes.push(byte);
                }
                return vec![encode_hex(&bytes)];
            }
        }
        return vec!["E01".to_owned()];
    }
    if let Some(rest) = payload.strip_prefix('M') {
        if config.memory_error {
            return vec!["E01".to_owned()];
        }
        if let Some((head, data_text)) = rest.split_once(':') {
            if let Some((addr_text, len_text)) = head.split_once(',') {
                if let (Some(addr), Some(len), Some(data)) =
                    (hex_u32(addr_text), hex_u32(len_text), decode_hex(data_text))
                {
                    if data.len() == len as usize {
                        let mut core = shared.core.lock().unwrap();
                        for (offset, byte) in data.iter().enumerate() {
                            core.memory.insert(addr.wrapping_add(offset as u32), *byte);
                        }
                        return vec!["OK".to_owned()];
                    }
                }
            }
        }
        return vec!["E01".to_owned()];
    }
    if let Some(rest) = payload.strip_prefix("qRcmd,") {
        if let Some(command_bytes) = decode_hex(rest) {
            let command = String::from_utf8_lossy(&command_bytes).into_owned();
            shared
                .log
                .lock()
                .unwrap()
                .monitor_commands
                .push(command.clone());
            for (prefix, replies) in &config.monitor_reply_overrides {
                if command.starts_with(prefix.as_str()) {
                    return replies.clone();
                }
            }
            if config.segger_monitor {
                return match command.trim() {
                    "reset halt" => {
                        vec![encode_hex(b"Expected an decimal digit (0-9)\r\n")]
                    }
                    "reset" => {
                        if let Some(text) = &config.fail_reset_text {
                            return vec![encode_hex(text.as_bytes())];
                        }
                        let mut core = shared.core.lock().unwrap();
                        if !config.reset_keeps_pc {
                            core.regs[15] = config.reset_pc;
                        }
                        core.running = false;
                        vec![encode_hex(b"Resetting target\r\n")]
                    }
                    "halt" => {
                        shared.core.lock().unwrap().running = false;
                        vec!["OK".to_owned()]
                    }
                    "IsHalted" => vec![encode_hex(b"Halted\r\n")],
                    other => vec![encode_hex(
                        format!("Unknown command {other}\r\n").as_bytes(),
                    )],
                };
            }
            if matches!(command.trim(), "reset halt" | "reset") {
                let mut core = shared.core.lock().unwrap();
                core.regs[15] = config.reset_pc;
                core.running = false;
            }
            let text = format!("Executed: {command}\n");
            if config.multi_chunk_monitor {
                return vec![
                    format!("O{}", encode_hex(b"Resetting target...\n")),
                    format!("O{}", encode_hex(b"Target halted.\n")),
                    "OK".to_owned(),
                ];
            }
            return vec![format!("O{}", encode_hex(text.as_bytes())), "OK".to_owned()];
        }
        return vec!["E01".to_owned()];
    }
    if let Some(rest) = payload.strip_prefix("Z1,") {
        if config.reject_z1 {
            return vec!["E01".to_owned()];
        }
        let _ = rest;
        return vec!["OK".to_owned()];
    }
    if let Some(_rest) = payload.strip_prefix("Z0,") {
        return vec!["OK".to_owned()];
    }
    if payload.starts_with("z1,") {
        if config.reject_z1 {
            return vec!["E01".to_owned()];
        }
        return vec!["OK".to_owned()];
    }
    if payload.starts_with("z0,") {
        return vec!["OK".to_owned()];
    }
    if payload == "vCont;c" || payload == "c" {
        shared.log.lock().unwrap().continued += 1;
        let mut core = shared.core.lock().unwrap();
        core.running = true;
        if config.stop_on_continue {
            let pc = core.regs[15];
            return vec![stop_reply_05(pc)];
        }
        return Vec::new();
    }
    if payload == "vCont;s" || payload == "s" {
        shared.log.lock().unwrap().stepped += 1;
        let mut core = shared.core.lock().unwrap();
        core.regs[15] = core.regs[15].wrapping_add(config.step_bytes);
        core.running = false;
        let pc = core.regs[15];
        return vec![stop_reply_05(pc)];
    }
    if payload.starts_with("qSupported") {
        return vec![format!("PacketSize={:x}", config.packet_size)];
    }
    // Default: empty packet (valid RSP reply).
    vec![String::new()]
}

/// Recorded launch parameters for each mocked GDB server launch.
#[derive(Debug, Clone)]
pub struct LaunchRecord {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub port: u16,
    pub log_dir: PathBuf,
    pub log_stem: String,
    pub ready_timeout: Duration,
    pub rsp_timeout: Duration,
    pub flavor: ServerFlavor,
    pub server_alive: Arc<AtomicBool>,
    pub server_stopped: Arc<AtomicBool>,
}

pub struct MockManagedServer {
    pid: u32,
    port: u16,
    log_path: PathBuf,
    alive: Arc<AtomicBool>,
    stopped: Arc<AtomicBool>,
}

impl ManagedServer for MockManagedServer {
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
        if self.alive.load(Ordering::SeqCst) {
            Ok(())
        } else {
            Err(ErrorInfo::gdb_server_exited(
                "mock GDB server exited unexpectedly",
            ))
        }
    }

    fn stop(&mut self) {
        self.alive.store(false, Ordering::SeqCst);
        self.stopped.store(true, Ordering::SeqCst);
    }
}

pub struct MockLauncher {
    config: Mutex<MockServerConfig>,
    records: Mutex<Vec<LaunchRecord>>,
    servers: Mutex<Vec<MockGdbServer>>,
}

impl MockLauncher {
    pub fn new(config: MockServerConfig) -> Arc<Self> {
        Arc::new(Self {
            config: Mutex::new(config),
            records: Mutex::new(Vec::new()),
            servers: Mutex::new(Vec::new()),
        })
    }

    pub fn records(&self) -> Vec<LaunchRecord> {
        self.records.lock().unwrap().clone()
    }

    pub fn launch_count(&self) -> usize {
        self.records.lock().unwrap().len()
    }

    pub fn monitor_commands(&self) -> Vec<String> {
        self.servers
            .lock()
            .unwrap()
            .iter()
            .flat_map(|s| s.log().monitor_commands.into_iter())
            .collect()
    }

    pub fn update_config<F: FnOnce(&mut MockServerConfig)>(&self, update: F) {
        update(&mut self.config.lock().unwrap());
    }
}

impl GdbServerLauncher for MockLauncher {
    fn launch(
        &self,
        spec: &ServerSpec,
        rsp_timeout: Duration,
    ) -> Result<LaunchedGdbServer, ErrorInfo> {
        let config = self.config.lock().unwrap().clone();
        // Mock 启动器直接返回已连接的 client，监听端口由 OS 原子分配（bind 0），
        // 避免先释放 spec.port 再绑定时被并发 TIME_WAIT/出站连接抢占（Windows os error 10048）。
        let server = MockGdbServer::start(config)?;
        let addr = server.addr();
        let client = GdbRspClient::connect(addr, Duration::from_secs(2), rsp_timeout)?;
        let alive = Arc::new(AtomicBool::new(true));
        let stopped = Arc::new(AtomicBool::new(false));
        let log_path = spec.log_dir.join(format!("{}.mock.log", spec.log_stem));
        let _ = fs::create_dir_all(&spec.log_dir);
        let _ = fs::write(&log_path, b"[mock gdbserver]\n");
        let record = LaunchRecord {
            program: spec.program.clone(),
            args: spec.args.clone(),
            port: spec.port,
            log_dir: spec.log_dir.clone(),
            log_stem: spec.log_stem.clone(),
            ready_timeout: spec.ready_timeout,
            rsp_timeout,
            flavor: spec.flavor,
            server_alive: Arc::clone(&alive),
            server_stopped: Arc::clone(&stopped),
        };
        self.records.lock().unwrap().push(record);
        self.servers.lock().unwrap().push(server);
        Ok(LaunchedGdbServer {
            server: Box::new(MockManagedServer {
                pid: 4000 + self.records.lock().unwrap().len() as u32,
                port: addr.port(),
                log_path,
                alive,
                stopped,
            }),
            client,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MockFlashMode {
    Success,
    NonZeroExit,
    UnconfirmedOutput,
    ExecutorError,
}

#[derive(Debug, Clone)]
pub struct FlashCall {
    pub jlink_exe: PathBuf,
    pub script: String,
    pub log_dir: PathBuf,
    pub label: String,
    pub timeout: Duration,
}

pub struct MockFlashExecutor {
    mode: Mutex<MockFlashMode>,
    calls: Mutex<Vec<FlashCall>>,
}

impl MockFlashExecutor {
    pub fn new(mode: MockFlashMode) -> Arc<Self> {
        Arc::new(Self {
            mode: Mutex::new(mode),
            calls: Mutex::new(Vec::new()),
        })
    }

    pub fn set_mode(&self, mode: MockFlashMode) {
        *self.mode.lock().unwrap() = mode;
    }

    pub fn calls(&self) -> Vec<FlashCall> {
        self.calls.lock().unwrap().clone()
    }
}

impl JLinkFlashExecutor for MockFlashExecutor {
    fn execute(
        &self,
        jlink_exe: &Path,
        script_contents: &str,
        log_dir: &Path,
        label: &str,
        timeout: Duration,
    ) -> Result<JLinkExecOutcome, ErrorInfo> {
        self.calls.lock().unwrap().push(FlashCall {
            jlink_exe: jlink_exe.to_path_buf(),
            script: script_contents.to_owned(),
            log_dir: log_dir.to_path_buf(),
            label: label.to_owned(),
            timeout,
        });
        let _ = fs::create_dir_all(log_dir);
        let log_path = log_dir.join(format!("{label}-mock.log"));
        let script_path = log_dir.join(format!("{label}-mock.jlink"));
        let _ = fs::write(&script_path, script_contents);
        let mode = *self.mode.lock().unwrap();
        if mode == MockFlashMode::ExecutorError {
            return Err(ErrorInfo::gdb_rsp("mock JLink.exe launch failure"));
        }
        let (exit_code, output) = match mode {
            MockFlashMode::Success => (
                Some(0),
                "O.K.\nVerify successful.\nScript processing completed.\n".to_owned(),
            ),
            MockFlashMode::NonZeroExit => {
                (Some(1), "O.K.\nError: Failed to verify flash\n".to_owned())
            }
            MockFlashMode::UnconfirmedOutput => {
                (Some(0), "Finished without confirmation marker\n".to_owned())
            }
            MockFlashMode::ExecutorError => unreachable!(),
        };
        let _ = fs::write(&log_path, &output);
        Ok(JLinkExecOutcome {
            exit_code,
            output,
            log_path,
            script_path,
        })
    }
}

/// Build a temp directory for mock artifacts.
pub fn temp_test_dir(tag: &str) -> PathBuf {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "embedpilot-probe-test-{tag}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::create_dir_all(&dir);
    dir
}
