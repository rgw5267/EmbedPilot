//! Host serial transport abstraction (`SerialTransport`) and `serialport` backend.
//!
//! All serial port opens MUST go through the daemon (`SerialTransport`), never
//! directly from `ep-cli`. Unit and CI tests use [`MockSerialTransport`] so they
//! never touch COM3/COM6 or any real serial device.

use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ep_core::{codes, ErrorCategory, ErrorInfo};
use serde::{Deserialize, Serialize};

/// Descriptor of an enumerated host serial port.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SerialPortInfoRecord {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usb_vid: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usb_pid: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub product: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manufacturer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// Open serial port handle supporting short-timeout / non-blocking-style reads.
pub trait SerialPortHandle: Send {
    /// Read available bytes; returns `Ok(0)` on timeout / no data ready.
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, ErrorInfo>;
    fn write_all(&mut self, data: &[u8]) -> Result<(), ErrorInfo>;
    fn flush(&mut self) -> Result<(), ErrorInfo>;
}

/// Factory/listing abstraction over host serial adapters.
pub trait SerialTransport: Send + Sync {
    fn open(&self, port: &str, baud: u32) -> Result<Box<dyn SerialPortHandle>, ErrorInfo>;
    fn list_ports(&self) -> Result<Vec<SerialPortInfoRecord>, ErrorInfo>;
    /// Whether this transport is a host-side mock/simulated serial transport
    /// (true for `MockSerialTransport`, false for native OS `serialport`).
    fn is_mock(&self) -> bool {
        false
    }
}

/// Normalize a serial port name for single-owner lease comparison:
/// trim whitespace and case-fold ASCII (`" com6 "` and `"COM6"` -> `"COM6"`).
pub fn normalize_port_name(port: &str) -> String {
    port.trim().to_ascii_uppercase()
}

/// Production transport backed by `serialport` crate (Win32 serial APIs).
#[derive(Debug, Default, Clone, Copy)]
pub struct NativeSerialTransport;

impl NativeSerialTransport {
    pub fn new() -> Self {
        Self
    }
}

struct NativePortHandle {
    port: Box<dyn serialport::SerialPort>,
}

impl SerialPortHandle for NativePortHandle {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, ErrorInfo> {
        match self.port.read(buf) {
            Ok(n) => Ok(n),
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                ) =>
            {
                Ok(0)
            }
            Err(err) => Err(ErrorInfo::serial_port_error(format!("串口读取失败：{err}"))),
        }
    }

    fn write_all(&mut self, mut data: &[u8]) -> Result<(), ErrorInfo> {
        while !data.is_empty() {
            match self.port.write(data) {
                Ok(0) => {
                    return Err(ErrorInfo::serial_port_error(
                        "串口写入返回 0 字节，链路可能已断开",
                    ));
                }
                Ok(n) => data = &data[n..],
                Err(err) if err.kind() == std::io::ErrorKind::TimedOut => {
                    // Keep retrying briefly on write timeout.
                    continue;
                }
                Err(err) => {
                    return Err(ErrorInfo::serial_port_error(format!("串口写入失败：{err}")));
                }
            }
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), ErrorInfo> {
        self.port
            .flush()
            .map_err(|err| ErrorInfo::serial_port_error(format!("串口 flush 失败：{err}")))
    }
}

impl SerialTransport for NativeSerialTransport {
    fn open(&self, port: &str, baud: u32) -> Result<Box<dyn SerialPortHandle>, ErrorInfo> {
        let trimmed = port.trim();
        if trimmed.is_empty() {
            return Err(ErrorInfo::invalid_argument("串口名 --port 不能为空"));
        }
        if baud == 0 || baud > 4_000_000 {
            return Err(ErrorInfo::invalid_argument(format!(
                "不支持的波特率 {baud}（允许 1..=4000000）"
            )));
        }
        serialport::new(trimmed, baud)
            .data_bits(serialport::DataBits::Eight)
            .stop_bits(serialport::StopBits::One)
            .parity(serialport::Parity::None)
            .flow_control(serialport::FlowControl::None)
            .timeout(Duration::from_millis(80))
            .open()
            .map(|p| Box::new(NativePortHandle { port: p }) as Box<dyn SerialPortHandle>)
            .map_err(|err| {
                let busy = err.kind() == serialport::ErrorKind::Io(std::io::ErrorKind::PermissionDenied)
                    || err.to_string().to_ascii_lowercase().contains("access is denied")
                    || err.to_string().contains("拒绝访问");
                if busy {
                    ErrorInfo::serial_port_busy(trimmed, "宿主其他进程（非 EmbedPilot daemon）")
                } else {
                    ErrorInfo::new(
                        codes::SERIAL_PORT_ERROR,
                        ErrorCategory::Probe,
                        format!("无法打开串口 `{trimmed}` @ {baud}：{err}"),
                    )
                    .retryable(true)
                    .next_action(
                        "执行 `embedpilot serial list --json` 确认串口名与 USB 连接；区分 CH340（如 COM6）与 J-Link VCOM（如 COM3）",
                    )
                }
            })
    }

    fn list_ports(&self) -> Result<Vec<SerialPortInfoRecord>, ErrorInfo> {
        let ports = serialport::available_ports()
            .map_err(|err| ErrorInfo::serial_port_error(format!("枚举宿主串口失败：{err}")))?;
        let mut out: Vec<SerialPortInfoRecord> = ports
            .into_iter()
            .map(|info| {
                let (usb_vid, usb_pid, product, manufacturer, description) = match info.port_type {
                    serialport::SerialPortType::UsbPort(usb) => (
                        Some(usb.vid),
                        Some(usb.pid),
                        usb.product.clone(),
                        usb.manufacturer.clone(),
                        usb.product
                            .clone()
                            .or_else(|| Some("USB 串口设备".to_owned())),
                    ),
                    serialport::SerialPortType::BluetoothPort => {
                        (None, None, None, None, Some("Bluetooth 串口".to_owned()))
                    }
                    serialport::SerialPortType::PciPort => {
                        (None, None, None, None, Some("PCI 板载串口".to_owned()))
                    }
                    serialport::SerialPortType::Unknown => (None, None, None, None, None),
                };
                SerialPortInfoRecord {
                    name: info.port_name,
                    usb_vid,
                    usb_pid,
                    product,
                    manufacturer,
                    description,
                }
            })
            .collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }
}

type WriteReplyRules = HashMap<String, Vec<(Vec<u8>, Vec<u8>)>>;

#[derive(Default)]
struct MockSerialState {
    ports: Vec<SerialPortInfoRecord>,
    open_counts: HashMap<String, usize>,
    total_open_calls: usize,
    written: HashMap<String, Vec<u8>>,
    pending_rx: HashMap<String, VecDeque<u8>>,
    scheduled_rx: HashMap<String, VecDeque<(u64, Vec<u8>)>>,
    virtual_clock_ms: Option<Arc<std::sync::atomic::AtomicU64>>,
    periodic_chunk: HashMap<String, Vec<u8>>,
    write_replies: WriteReplyRules,
}

/// In-process mock serial transport for offline tests.
///
/// Cloneable: clones share the same underlying state so tests can inject
/// scripts / inspect written bytes after handing a clone to `Daemon`.
#[derive(Default, Clone)]
pub struct MockSerialTransport {
    inner: Arc<Mutex<MockSerialState>>,
}

impl std::fmt::Debug for MockSerialTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MockSerialTransport")
            .finish_non_exhaustive()
    }
}

impl MockSerialTransport {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_ports(ports: Vec<SerialPortInfoRecord>) -> Self {
        let mock = Self::new();
        mock.inner.lock().unwrap_or_else(|p| p.into_inner()).ports = ports;
        mock
    }

    pub fn set_ports(&self, ports: Vec<SerialPortInfoRecord>) {
        self.inner.lock().unwrap_or_else(|p| p.into_inner()).ports = ports;
    }

    /// Preload bytes that `read()` will return (in FIFO order).
    pub fn push_rx(&self, port: &str, bytes: &[u8]) {
        let key = normalize_port_name(port);
        let mut state = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let q = state.pending_rx.entry(key).or_default();
        q.extend(bytes.iter().copied());
    }

    /// 预加载指定虚拟时间 `at_ms` 到达的字节分片（配合 `with_serial_clock_hook` 精确模拟 t=0ms / t=50ms 到达）。
    pub fn push_rx_at(&self, port: &str, at_ms: u64, bytes: &[u8]) {
        let key = normalize_port_name(port);
        let mut state = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let clock = state
            .virtual_clock_ms
            .get_or_insert_with(|| Arc::new(std::sync::atomic::AtomicU64::new(0)))
            .clone();
        let _ = clock;
        state
            .scheduled_rx
            .entry(key)
            .or_default()
            .push_back((at_ms, bytes.to_vec()));
    }

    /// 返回当前 mock 使用的虚拟时钟（毫秒），可传给 `Daemon::with_serial_clock_hook`。
    pub fn virtual_clock_handle(&self) -> Arc<std::sync::atomic::AtomicU64> {
        let mut state = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        state
            .virtual_clock_ms
            .get_or_insert_with(|| Arc::new(std::sync::atomic::AtomicU64::new(0)))
            .clone()
    }

    /// Configure a scripted reply appended to `pending_rx` whenever `trigger`
    /// bytes are written to `port` (e.g. `PING\n` -> `PONG_UART\n`).
    pub fn on_write_reply(&self, port: &str, trigger: &[u8], reply: &[u8]) {
        let key = normalize_port_name(port);
        let mut state = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        state
            .write_replies
            .entry(key)
            .or_default()
            .push((trigger.to_vec(), reply.to_vec()));
    }

    /// Configure bytes appended on every `read()` call when pending_rx is empty,
    /// simulating continuous periodic UART output without real timing sleeps.
    pub fn set_periodic_rx(&self, port: &str, chunk: &[u8]) {
        let key = normalize_port_name(port);
        let mut state = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        state.periodic_chunk.insert(key, chunk.to_vec());
    }

    pub fn written_bytes(&self, port: &str) -> Vec<u8> {
        let key = normalize_port_name(port);
        self.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .written
            .get(&key)
            .cloned()
            .unwrap_or_default()
    }

    pub fn active_handle_count(&self, port: &str) -> usize {
        let key = normalize_port_name(port);
        self.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .open_counts
            .get(&key)
            .copied()
            .unwrap_or(0)
    }

    pub fn total_open_calls(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .total_open_calls
    }
}

struct MockSerialHandle {
    key: String,
    inner: Arc<Mutex<MockSerialState>>,
    closed: bool,
}

impl MockSerialHandle {
    fn close_inner(&mut self) {
        let mut state = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(count) = state.open_counts.get_mut(&self.key) {
            *count = count.saturating_sub(1);
        }
        self.closed = true;
    }
}

impl Drop for MockSerialHandle {
    fn drop(&mut self) {
        if !self.closed {
            self.close_inner();
        }
    }
}

impl SerialPortHandle for MockSerialHandle {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, ErrorInfo> {
        let mut state = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let mut out = Vec::new();
        // 若配置了分时段到达脚本：每次 read 只返回同一时间戳的一批字节，并把虚拟时钟推进到下一批时间戳。
        let scheduled_batch = {
            if let Some(q) = state.scheduled_rx.get_mut(&self.key) {
                if !q.is_empty() {
                    let batch_time = q[0].0;
                    let mut batch = Vec::new();
                    while q.front().is_some_and(|(t, _)| *t == batch_time) {
                        if let Some((_, bytes)) = q.pop_front() {
                            batch.extend(bytes);
                        }
                    }
                    let next_time = q.front().map(|(t, _)| *t).unwrap_or(u64::MAX);
                    let _ = next_time;
                    if let Some(clock) = &state.virtual_clock_ms {
                        clock.store(batch_time, std::sync::atomic::Ordering::SeqCst);
                    }
                    Some(batch)
                } else {
                    if let Some(clock) = &state.virtual_clock_ms {
                        clock.fetch_add(200, std::sync::atomic::Ordering::SeqCst);
                    }
                    None
                }
            } else {
                None
            }
        };
        if let Some(batch) = scheduled_batch {
            let n = batch.len().min(buf.len()).min(256);
            buf[..n].copy_from_slice(&batch[..n]);
            return Ok(n);
        }
        if let Some(q) = state.pending_rx.get_mut(&self.key) {
            while out.len() < buf.len() && out.len() < 256 {
                match q.pop_front() {
                    Some(b) => out.push(b),
                    None => break,
                }
            }
        }
        if out.is_empty() {
            if let Some(chunk) = state.periodic_chunk.get(&self.key).cloned() {
                let n = chunk.len().min(buf.len());
                out.extend_from_slice(&chunk[..n]);
            }
        }
        buf[..out.len()].copy_from_slice(&out);
        Ok(out.len())
    }

    fn write_all(&mut self, data: &[u8]) -> Result<(), ErrorInfo> {
        let mut state = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        state
            .written
            .entry(self.key.clone())
            .or_default()
            .extend_from_slice(data);
        if let Some(rules) = state.write_replies.get(&self.key).cloned() {
            let q = state.pending_rx.entry(self.key.clone()).or_default();
            for (trigger, reply) in rules {
                if data.windows(trigger.len()).any(|w| w == trigger.as_slice())
                    || trigger.is_empty()
                {
                    q.extend(reply.iter().copied());
                }
            }
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), ErrorInfo> {
        Ok(())
    }
}

impl SerialTransport for MockSerialTransport {
    fn open(&self, port: &str, _baud: u32) -> Result<Box<dyn SerialPortHandle>, ErrorInfo> {
        let key = normalize_port_name(port);
        if key.is_empty() {
            return Err(ErrorInfo::invalid_argument("串口名 --port 不能为空"));
        }
        let mut state = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let count = state.open_counts.entry(key.clone()).or_insert(0);
        *count += 1;
        state.total_open_calls += 1;
        Ok(Box::new(MockSerialHandle {
            key,
            inner: Arc::clone(&self.inner),
            closed: false,
        }))
    }

    fn list_ports(&self) -> Result<Vec<SerialPortInfoRecord>, ErrorInfo> {
        let state = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        Ok(state.ports.clone())
    }

    fn is_mock(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn port_normalization_unifies_case_and_whitespace() {
        assert_eq!(normalize_port_name(" com6 "), "COM6");
        assert_eq!(normalize_port_name("COM6"), normalize_port_name("com6"));
    }

    #[test]
    fn mock_handle_drop_releases_count_and_records_writes() {
        let mock = MockSerialTransport::new();
        mock.on_write_reply("COM9", b"PING\n", b"PONG_UART\n");
        {
            let mut h = mock.open(" com9 ", 115200).unwrap();
            assert_eq!(mock.active_handle_count("COM9"), 1);
            h.write_all(b"PING\n").unwrap();
            let mut buf = [0u8; 32];
            let n = h.read(&mut buf).unwrap();
            assert_eq!(&buf[..n], b"PONG_UART\n");
        }
        assert_eq!(mock.active_handle_count("COM9"), 0);
        assert_eq!(mock.written_bytes("COM9"), b"PING\n");
    }
}
