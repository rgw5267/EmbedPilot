//! M3 operations: host-side RTT, UART serial (single-owner leases + capture /
//! write) and live variable sampling (`sample`) in daemon background threads.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use ep_core::{
    codes, BackendKind, ErrorCategory, ErrorInfo, Evidence, EvidenceData, SessionId, StopId,
};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::artifact::ArtifactStore;
use crate::daemon::{build_evidence, lock_backend, timeout_guard, EvidenceMeta, SharedBackend};
use crate::reports::{
    RttReadReport, RttStreamSummary, RttWriteReport, SampleColumnStats, SampleSummaryReport,
    SampleSymbolInfo, SerialCaptureReport, SerialListReport, SerialWriteReport, TaskStatusReport,
    TaskStopReport,
};
use crate::rtt::{
    compile_regex, filter_lines_regex, hex_encode_lower, locate_down_channel, plan_ring_write,
    read_rtt_channel_once, utf8_preview, write_rtt_down_once, RttCursorState,
};
use crate::serial::{normalize_port_name, SerialPortHandle, SerialTransport};

const FAKE_WARNING: &str = "FakeBackend 模拟数据，非真实硬件读数";
const PREVIEW_MAX: usize = 8 * 1024;
const TAIL_WINDOW_MAX: usize = 64 * 1024;
/// Maximum bytes per single `rtt write` payload (16 KiB).
pub const MAX_RTT_WRITE_BYTES: usize = 16 * 1024;

/// Information about an active serial port lease held inside the daemon.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SerialLeaseInfo {
    pub port: String,
    pub session_id: SessionId,
    pub task_id: Option<String>,
    pub purpose: String,
    pub started_unix_ms: u64,
}

/// Handle to an in-process daemon background task.
pub type SharedTaskMap = Arc<Mutex<HashMap<String, BgTaskHandle>>>;
pub(crate) type SampleTickHook = Arc<dyn Fn(u64, &SharedBackend) + Send + Sync>;
pub(crate) type RttCursorSessionMap =
    HashMap<SessionId, Arc<Mutex<HashMap<usize, crate::rtt::RttCursorState>>>>;
pub(crate) type RttCbSessionCache = HashMap<SessionId, Arc<Mutex<Option<u32>>>>;
type CancelHandleTuple = (
    String,
    Arc<AtomicBool>,
    Arc<Mutex<TaskStatusReport>>,
    Arc<(Mutex<bool>, Condvar)>,
);
pub(crate) type RttChannelLockMap = HashMap<(SessionId, u16), Arc<Mutex<()>>>;

pub struct BgTaskHandle {
    pub kind: String,
    pub session_id: SessionId,
    pub started: Instant,
    pub cancel: Arc<AtomicBool>,
    pub status: Arc<Mutex<TaskStatusReport>>,
    pub done: Arc<(Mutex<bool>, Condvar)>,
}

fn notify_done(done: &Arc<(Mutex<bool>, Condvar)>) {
    let (lock, cvar) = &**done;
    if let Ok(mut finished) = lock.lock() {
        *finished = true;
    }
    cvar.notify_all();
}

/// Parameters for `rtt read` and `rtt stream`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct RttParams {
    #[serde(default)]
    pub channel: Option<u16>,
    #[serde(default)]
    pub max_bytes: Option<u64>,
    #[serde(default)]
    pub duration: Option<u64>,
    #[serde(default)]
    pub interval_ms: Option<u64>,
    #[serde(default)]
    pub regex: Option<String>,
    #[serde(default)]
    pub format: Option<String>,
    #[serde(default)]
    pub cb_address: Option<u32>,
}

/// Parameters for `rtt write`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct RttWriteParams {
    #[serde(default)]
    pub channel: Option<u16>,
    #[serde(default)]
    pub data: Option<String>,
    #[serde(default)]
    pub hex: Option<String>,
    #[serde(default)]
    pub read_ms: Option<u64>,
    #[serde(default)]
    pub read_channel: Option<u16>,
    #[serde(default)]
    pub cb_address: Option<u32>,
}

/// Decode `--data` (with common `\n`/`\r`/`\t`/`\\` escapes for shell convenience)
/// or `--hex` hex string; exactly one must be provided, non-empty, <= 16 KiB.
pub fn parse_rtt_write_payload(params: &RttWriteParams) -> Result<Vec<u8>, ErrorInfo> {
    let bytes = match (&params.data, &params.hex) {
        (Some(_), Some(_)) => {
            return Err(ErrorInfo::invalid_argument(
                "rtt write 的 --data 与 --hex 二选一，不能同时指定",
            ))
        }
        (None, None) => {
            return Err(ErrorInfo::invalid_argument(
                "rtt write 必须指定 --data <文本> 或 --hex <hex字符串> 之一",
            ))
        }
        (Some(text), None) => {
            if text.is_empty() {
                return Err(ErrorInfo::invalid_argument("rtt write --data 不能为空"));
            }
            unescape_text_bytes(text)
        }
        (None, Some(hex_str)) => {
            if hex_str.trim().is_empty() {
                return Err(ErrorInfo::invalid_argument(
                    "rtt write --hex 字符串不能为空",
                ));
            }
            let cleaned: String = hex_str
                .trim()
                .strip_prefix("0x")
                .or_else(|| hex_str.trim().strip_prefix("0X"))
                .unwrap_or(hex_str.trim())
                .chars()
                .filter(|ch| !ch.is_whitespace() && *ch != '_')
                .collect();
            if cleaned.is_empty()
                || cleaned.len() % 2 != 0
                || !cleaned.chars().all(|c| c.is_ascii_hexdigit())
            {
                return Err(ErrorInfo::invalid_argument(
                    "rtt write --hex 必须为偶数长度的十六进制字符（0-9a-fA-F，可含空格或 0x 前缀）",
                ));
            }
            let mut out = Vec::with_capacity(cleaned.len() / 2);
            for pair in cleaned.as_bytes().chunks(2) {
                let s = std::str::from_utf8(pair)
                    .map_err(|e| ErrorInfo::invalid_argument(e.to_string()))?;
                out.push(
                    u8::from_str_radix(s, 16)
                        .map_err(|e| ErrorInfo::invalid_argument(e.to_string()))?,
                );
            }
            out
        }
    };
    if bytes.is_empty() {
        return Err(ErrorInfo::invalid_argument("rtt write 解码后负载为空"));
    }
    if bytes.len() > MAX_RTT_WRITE_BYTES {
        return Err(ErrorInfo::invalid_argument(format!(
            "rtt write 单次负载上限 16 KiB（16384 字节），当前为 {} 字节",
            bytes.len()
        )));
    }
    Ok(bytes)
}

fn unescape_text_bytes(input: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.peek().copied() {
                Some('n') => {
                    chars.next();
                    out.push(b'\n');
                }
                Some('r') => {
                    chars.next();
                    out.push(b'\r');
                }
                Some('t') => {
                    chars.next();
                    out.push(b'\t');
                }
                Some('0') => {
                    chars.next();
                    out.push(0);
                }
                Some('\\') => {
                    chars.next();
                    out.push(b'\\');
                }
                _ => {
                    let mut buf = [0u8; 4];
                    out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
                }
            }
        } else {
            let mut buf = [0u8; 4];
            out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
        }
    }
    out
}

/// Parameters for `serial capture`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct SerialCaptureParams {
    pub port: String,
    #[serde(default)]
    pub baud: Option<u32>,
    #[serde(default)]
    pub duration: Option<u64>,
    #[serde(default)]
    pub until: Option<String>,
    #[serde(default)]
    pub max_bytes: Option<u64>,
    #[serde(default)]
    pub ignore_first_ms: Option<u64>,
}

/// Parameters for `serial write`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct SerialWriteParams {
    pub port: String,
    #[serde(default)]
    pub baud: Option<u32>,
    pub data: String,
    #[serde(default)]
    pub hex: bool,
    #[serde(default)]
    pub capture_ms: Option<u64>,
    #[serde(default)]
    pub ignore_first_ms: Option<u64>,
}

/// Parameters for `sample`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct SampleParams {
    pub symbols: Vec<String>,
    #[serde(default)]
    pub duration: Option<u64>,
    #[serde(default)]
    pub period_ms: Option<u64>,
    #[serde(default)]
    pub elf: Option<String>,
    #[serde(default)]
    pub output: Option<String>,
    #[serde(default)]
    pub max_samples: Option<u64>,
}

/// Parse hex byte string for `serial write --hex`.
pub fn parse_hex_data(input: &str) -> Result<Vec<u8>, ErrorInfo> {
    let cleaned: String = input
        .trim()
        .strip_prefix("0x")
        .or_else(|| input.trim().strip_prefix("0X"))
        .unwrap_or_else(|| input.trim())
        .chars()
        .filter(|ch| !ch.is_whitespace() && *ch != '_')
        .collect();
    if cleaned.is_empty() {
        return Err(ErrorInfo::invalid_argument(
            "serial write --hex 模式下 --data 不能为空（十六进制字节串）",
        ));
    }
    if cleaned.len() % 2 != 0 || !cleaned.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(ErrorInfo::invalid_argument(
            "--hex 模式下 --data 必须为偶数长度的十六进制字符（0-9a-fA-F，可含空格）",
        ));
    }
    let mut out = Vec::with_capacity(cleaned.len() / 2);
    for pair in cleaned.as_bytes().chunks(2) {
        let s =
            std::str::from_utf8(pair).map_err(|e| ErrorInfo::invalid_argument(e.to_string()))?;
        out.push(
            u8::from_str_radix(s, 16).map_err(|e| ErrorInfo::invalid_argument(e.to_string()))?,
        );
    }
    Ok(out)
}

struct PortLeaseGuard {
    leases: Arc<Mutex<HashMap<String, SerialLeaseInfo>>>,
    key: String,
    task_or_token: String,
}

impl Drop for PortLeaseGuard {
    fn drop(&mut self) {
        if let Ok(mut map) = self.leases.lock() {
            let owned = map
                .get(&self.key)
                .and_then(|info| info.task_id.as_deref())
                .is_some_and(|tid| tid == self.task_or_token);
            if owned {
                map.remove(&self.key);
            }
        }
    }
}

fn acquire_serial_lease(
    leases: &Arc<Mutex<HashMap<String, SerialLeaseInfo>>>,
    raw_port: &str,
    session_id: &SessionId,
    task_or_token: &str,
    purpose: &str,
) -> Result<(String, PortLeaseGuard), ErrorInfo> {
    let key = normalize_port_name(raw_port);
    if key.is_empty() {
        return Err(ErrorInfo::invalid_argument("串口名 --port 不能为空"));
    }
    let mut map = leases.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(existing) = map.get(&key) {
        let holder = format!(
            "session={} purpose={} task={}",
            existing.session_id,
            existing.purpose,
            existing.task_id.as_deref().unwrap_or("-")
        );
        return Err(ErrorInfo::serial_port_busy(raw_port.trim(), &holder));
    }
    map.insert(
        key.clone(),
        SerialLeaseInfo {
            port: raw_port.trim().to_owned(),
            session_id: session_id.clone(),
            task_id: Some(task_or_token.to_owned()),
            purpose: purpose.to_owned(),
            started_unix_ms: ep_core::time::now_unix_ms(),
        },
    );
    Ok((
        key.clone(),
        PortLeaseGuard {
            leases: Arc::clone(leases),
            key,
            task_or_token: task_or_token.to_owned(),
        },
    ))
}

#[allow(clippy::too_many_arguments)]
fn build_simple_evidence(
    backend: &SharedBackend,
    session_id: &SessionId,
    backend_kind: BackendKind,
    _backend_name: &str,
    probe_serial: Option<String>,
    target_part: &str,
    source: &str,
    warnings: &[String],
    inline: Value,
) -> Result<Evidence, ErrorInfo> {
    let stop_id: StopId = lock_backend(backend).current_stop_id();
    let mut builder = Evidence::builder(session_id.clone(), stop_id, source.to_owned())
        .target_part(target_part.to_owned())
        .warnings(warnings.iter().cloned());
    if backend_kind == BackendKind::Fake {
        builder = builder.confidence(ep_core::Confidence::Medium);
    }
    if let Some(sn) = probe_serial {
        builder = builder.probe_serial(sn);
    }
    builder
        .inline_data(inline)
        .build()
        .map_err(|err| ErrorInfo::internal(format!("构造 Evidence 失败：{err}")))
}

fn alloc_artifact_path(
    store: &ArtifactStore,
    prefix: &str,
    ext: &str,
) -> Result<PathBuf, ErrorInfo> {
    let dir = store.dir();
    fs::create_dir_all(dir)
        .map_err(|err| ErrorInfo::internal(format!("无法创建产物目录 {}: {err}", dir.display())))?;
    let id = ep_core::ArtifactId::generate();
    Ok(dir.join(format!("{prefix}-{id}.{ext}")))
}

fn preview_bytes_for_format(
    raw: &[u8],
    regex: Option<&regex::Regex>,
    format: &str,
) -> (String, Option<usize>) {
    match format {
        "hex" => {
            let slice = if raw.len() > PREVIEW_MAX / 2 {
                &raw[..PREVIEW_MAX / 2]
            } else {
                raw
            };
            (hex_encode_lower(slice), None)
        }
        _ => {
            if let Some(re) = regex {
                let (filtered, count) = filter_lines_regex(raw, re);
                (utf8_preview(&filtered, PREVIEW_MAX), Some(count))
            } else {
                (utf8_preview(raw, PREVIEW_MAX), None)
            }
        }
    }
}

fn csv_escape(s: &str) -> String {
    if s.contains(',') || s.contains('"') || s.contains('\n') {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_owned()
    }
}

impl crate::daemon::Daemon {
    /// Attach a custom serial transport (tests inject `MockSerialTransport`).
    #[must_use]
    pub fn with_serial_transport(mut self, transport: Arc<dyn SerialTransport>) -> Self {
        self.serial_transport = transport;
        self
    }

    /// 注入串口采集相对起始时间 `start` 的单调时钟读取函数（测试模拟 t=0ms / t=50ms 毛刺用）。
    #[must_use]
    pub fn with_serial_clock_hook<F>(mut self, hook: F) -> Self
    where
        F: Fn(Instant) -> Duration + Send + Sync + 'static,
    {
        self.serial_clock_hook = Some(Arc::new(hook));
        self
    }

    /// Attach a deterministic pre-read hook for `sample` tests (runs before
    /// each sample row's memory reads, so tests never race real-time sleeps).
    #[must_use]
    pub fn with_sample_tick_hook<F>(mut self, hook: F) -> Self
    where
        F: Fn(u64, &SharedBackend) + Send + Sync + 'static,
    {
        self.sample_tick_hook = Some(Arc::new(hook));
        self
    }

    pub fn shared_tasks(&self) -> SharedTaskMap {
        self.tasks.clone()
    }

    pub fn serial_list(&self) -> Result<SerialListReport, ErrorInfo> {
        let ports = self.serial_transport.list_ports()?;
        Ok(SerialListReport {
            count: ports.len(),
            ports,
        })
    }

    pub fn serial_list_active_leases(&self) -> Vec<SerialLeaseInfo> {
        let map = self.serial_leases.lock().unwrap_or_else(|p| p.into_inner());
        map.values().cloned().collect()
    }

    #[allow(clippy::type_complexity)]
    fn rtt_session_handles(
        &mut self,
        session_id: &SessionId,
    ) -> (
        Arc<Mutex<Option<u32>>>,
        Arc<Mutex<HashMap<usize, RttCursorState>>>,
    ) {
        let cb_cache = self
            .rtt_cb_cache
            .entry(session_id.clone())
            .or_insert_with(|| Arc::new(Mutex::new(None)))
            .clone();
        let cursors = self
            .rtt_cursors
            .entry(session_id.clone())
            .or_insert_with(|| Arc::new(Mutex::new(HashMap::new())))
            .clone();
        (cb_cache, cursors)
    }

    fn rtt_chan_lock(&mut self, session_id: &SessionId, channel: u16) -> Arc<Mutex<()>> {
        self.rtt_channel_locks
            .entry((session_id.clone(), channel))
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    fn rtt_down_lock(&mut self, session_id: &SessionId, channel: u16) -> Arc<Mutex<()>> {
        self.rtt_down_locks
            .entry((session_id.clone(), channel))
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    /// `rtt write`: host producer write into SEGGER RTT Down channel (`WrOff` advance).
    pub fn rtt_write(
        &mut self,
        backend_kind: BackendKind,
        params: RttWriteParams,
        opts: &crate::daemon::CallOptions,
    ) -> Result<RttWriteReport, ErrorInfo> {
        timeout_guard(opts, "rtt write")?;
        let payload = parse_rtt_write_payload(&params)?;
        let channel = params.channel.unwrap_or(0);
        let read_channel = params.read_channel.unwrap_or(0);
        let read_ms = params.read_ms.unwrap_or(0);
        if read_ms > 60_000 {
            return Err(ErrorInfo::invalid_argument(
                "rtt write --read-ms 上限为 60000 ms",
            ));
        }

        // Confirmation gate before touching target write path (dry-run bypasses).
        if !opts.dry_run {
            let target_for_plan = self.opts_session_target(opts);
            let action = ep_safety::Action::RttWrite {
                channel,
                length: u32::try_from(payload.len()).unwrap_or(u32::MAX),
            };
            let assessment = self.classifier.classify(&action, target_for_plan.as_ref());
            if assessment.decision != ep_safety::SafetyDecision::Allow && !opts.confirm {
                return Err(ErrorInfo::confirmation_required(
                    "rtt-write",
                    ep_safety::SafetyLevel::L2,
                ));
            }
        }

        // Dry-run without an existing session still returns a pure plan.
        if opts.dry_run && self.sessions.is_empty() && opts.session.is_none() {
            let warnings = vec![
                "dry-run：计划向 RTT Down 通道写入数据（L2 激励注入），未连接目标、未执行任何内存写入；正式执行需加 --confirm"
                    .to_owned(),
            ];
            let inline = json!({
                "dry_run": true,
                "channel": channel,
                "planned_bytes": payload.len(),
            });
            let evidence =
                Evidence::builder(SessionId::new("dry-run"), StopId::ZERO, "rtt write dry-run")
                    .warnings(warnings.iter().cloned())
                    .inline_data(inline)
                    .build()
                    .map_err(|err| ErrorInfo::internal(format!("Evidence 构造失败：{err}")))?;
            return Ok(RttWriteReport {
                dry_run: true,
                session_id: SessionId::new("dry-run"),
                channel,
                cb_address: params.cb_address,
                bytes_written: 0,
                planned_bytes: payload.len(),
                down_wr_off_before: None,
                down_wr_off_after: None,
                down_rd_off_before: None,
                down_free_before: None,
                down_free_after: None,
                flags: None,
                read_ms,
                read_channel,
                reply_text: None,
                reply_preview: None,
                reply_bytes: None,
                reply_file: None,
                warnings,
                evidence,
            });
        }

        let session_id = self.resolve_session(backend_kind, opts)?;
        self.ensure_lease(&session_id)?;
        let down_lock = self.rtt_down_lock(&session_id, channel);
        let _down_guard = down_lock
            .lock()
            .map_err(|_| ErrorInfo::internal("RTT Down 通道锁已中毒"))?;

        if opts.dry_run {
            let (cb, _desc_addr, desc) = {
                let cb_cache = {
                    let (cb_cache, _cursors) = self.rtt_session_handles(&session_id);
                    cb_cache
                };
                let mut cb_guard = cb_cache.lock().unwrap_or_else(|p| p.into_inner());
                let record = self.session(&session_id)?;
                let target = record.target.clone();
                let b = record.backend.clone();
                let mut cb_cache_local = *cb_guard;
                let res = locate_down_channel(
                    &target,
                    &mut cb_cache_local,
                    channel,
                    params.cb_address,
                    &mut |a, l| lock_backend(&b).read_memory(a, l),
                )?;
                *cb_guard = Some(res.0);
                res
            };
            let plan = plan_ring_write(_desc_addr, &desc, payload.len())?;
            let (stop_id, target_part, probe_serial, backend_name_str, session_backend_kind) = {
                let record = self.session(&session_id)?;
                let (sid_stop, bname) = {
                    let g = lock_backend(&record.backend);
                    (g.current_stop_id(), g.backend_name().to_owned())
                };
                (
                    sid_stop,
                    record.target.part.clone(),
                    record.probe_serial.clone(),
                    bname,
                    record.backend_kind,
                )
            };
            let mut warnings = vec![format!(
                "dry-run：计划向 CB=0x{cb:08X} Down[{channel}] 写入 {} 字节（L2 激励注入，正式执行需 --confirm），当前 Down 可用空间 {} 字节；未执行任何写内存",
                payload.len(), plan.free_before
            )];
            if session_backend_kind == BackendKind::Fake {
                warnings.insert(0, FAKE_WARNING.to_owned());
            }
            let meta = EvidenceMeta {
                session_id: session_id.clone(),
                stop_id,
                probe_serial,
                target_part,
                backend_kind: session_backend_kind,
                backend_name: backend_name_str,
                warnings: warnings.clone(),
            };
            let evidence = build_evidence(
                &meta,
                EvidenceData::Inline(json!({
                    "dry_run": true,
                    "channel": channel,
                    "cb_address": cb,
                    "planned_bytes": payload.len(),
                    "down_free_before": plan.free_before,
                })),
                Vec::new(),
            )?;
            return Ok(RttWriteReport {
                dry_run: true,
                session_id,
                channel,
                cb_address: Some(cb),
                bytes_written: 0,
                planned_bytes: payload.len(),
                down_wr_off_before: Some(desc.wr_off),
                down_wr_off_after: Some(desc.wr_off),
                down_rd_off_before: Some(desc.rd_off),
                down_free_before: Some(plan.free_before),
                down_free_after: Some(plan.free_after),
                flags: Some(desc.flags),
                read_ms,
                read_channel,
                reply_text: None,
                reply_preview: None,
                reply_bytes: None,
                reply_file: None,
                warnings,
                evidence,
            });
        }

        let (cb_cache, cursors) = self.rtt_session_handles(&session_id);
        let mut cb_guard = cb_cache.lock().unwrap_or_else(|p| p.into_inner());
        let outcome = {
            let record = self.session(&session_id)?;
            let target = record.target.clone();
            let b = record.backend.clone();
            write_rtt_down_once(
                &target,
                &mut cb_guard,
                channel,
                &payload,
                params.cb_address,
                |a, l| lock_backend(&b).read_memory(a, l),
                |a, d: &[u8]| lock_backend(&b).write_memory(a, d),
            )?
        };
        drop(cb_guard);

        let mut warnings = vec![
            "运行中向目标 RTT Down 缓冲写入并推进 WrOff 非同一 stop_id 原子快照；若目标并发消费，free 估算以写前读取的 RdOff 为准"
                .to_owned(),
        ];
        if outcome.rtt_mode == crate::rtt::RttMode::NoBlockSkip {
            warnings.push(
                "目标 Down Flags 为 NO_BLOCK_SKIP 模式：本次已满检查拒绝覆盖未读字节；目标读取及时则正常消费"
                    .to_owned(),
            );
        }

        let mut reply_text = None;
        let mut reply_preview = None;
        let mut reply_bytes = None;
        let mut reply_file = None;
        if read_ms > 0 {
            let up_lock = self.rtt_chan_lock(&session_id, read_channel);
            let _up_guard = up_lock
                .lock()
                .map_err(|_| ErrorInfo::internal("RTT Up 通道锁已中毒"))?;
            let mut cursors_guard = cursors.lock().unwrap_or_else(|p| p.into_inner());
            let mut reply_buf: Vec<u8> = Vec::new();
            let r_start = Instant::now();
            let r_dur = Duration::from_millis(read_ms);
            {
                let record = self.session(&session_id)?;
                let target = record.target.clone();
                let b = record.backend.clone();
                let mut up_cb_cache = Some(outcome.cb_address);
                while r_start.elapsed() < r_dur {
                    let read_out = read_rtt_channel_once(
                        &target,
                        &mut up_cb_cache,
                        &mut cursors_guard,
                        read_channel,
                        65_536,
                        Some(outcome.cb_address),
                        |a, l| lock_backend(&b).read_memory(a, l),
                        |a, d| lock_backend(&b).write_memory(a, d),
                    )?;
                    reply_buf.extend_from_slice(&read_out.bytes);
                    let elapsed = r_start.elapsed();
                    if elapsed < r_dur {
                        let rem = r_dur.saturating_sub(elapsed);
                        thread::sleep(rem.min(Duration::from_millis(15)));
                    }
                }
            }
            drop(cursors_guard);
            let p = alloc_artifact_path(&self.artifacts, "rtt-reply", "bin")?;
            fs::write(&p, &reply_buf).map_err(|err| {
                ErrorInfo::internal(format!("写入 RTT 回包文件 {} 失败：{err}", p.display()))
            })?;
            let preview = utf8_preview(&reply_buf, PREVIEW_MAX);
            reply_text = Some(preview.clone());
            reply_preview = Some(preview);
            reply_bytes = Some(reply_buf.len());
            reply_file = Some(p.to_string_lossy().into_owned());
            warnings.push(format!(
                "--read-ms={read_ms} 通过 rtt read 路径读取 Up[{read_channel}] 回复并已推进其 RdOff 消费游标（其他 RTT 读者不再看到已消费字节）"
            ));
        }

        let (stop_id, target_part, probe_serial, backend_name_str, session_backend_kind) = {
            let record = self.session(&session_id)?;
            let (sid_stop, bname) = {
                let g = lock_backend(&record.backend);
                (g.current_stop_id(), g.backend_name().to_owned())
            };
            (
                sid_stop,
                record.target.part.clone(),
                record.probe_serial.clone(),
                bname,
                record.backend_kind,
            )
        };
        let fake = session_backend_kind == BackendKind::Fake;
        if fake {
            warnings.insert(0, FAKE_WARNING.to_owned());
        }
        let meta = EvidenceMeta {
            session_id: session_id.clone(),
            stop_id,
            probe_serial,
            target_part,
            backend_kind: session_backend_kind,
            backend_name: backend_name_str,
            warnings: warnings.clone(),
        };
        let inline = json!({
            "channel": channel,
            "cb_address": outcome.cb_address,
            "bytes_written": outcome.bytes_written,
            "down_wr_off_before": outcome.down_wr_off_before,
            "down_wr_off_after": outcome.down_wr_off_after,
            "down_free_before": outcome.down_free_before,
            "down_free_after": outcome.down_free_after,
            "flags": outcome.flags,
            "reply_bytes": reply_bytes,
        });
        let evidence = build_evidence(&meta, EvidenceData::Inline(inline), Vec::new())?;

        Ok(RttWriteReport {
            dry_run: false,
            session_id,
            channel,
            cb_address: Some(outcome.cb_address),
            bytes_written: outcome.bytes_written,
            planned_bytes: payload.len(),
            down_wr_off_before: Some(outcome.down_wr_off_before),
            down_wr_off_after: Some(outcome.down_wr_off_after),
            down_rd_off_before: Some(outcome.down_rd_off_before),
            down_free_before: Some(outcome.down_free_before),
            down_free_after: Some(outcome.down_free_after),
            flags: Some(outcome.flags),
            read_ms,
            read_channel,
            reply_text,
            reply_preview,
            reply_bytes,
            reply_file,
            warnings,
            evidence,
        })
    }

    /// `rtt read`: one-shot host-side RTT read + `RdOff` writeback.
    pub fn rtt_read(
        &mut self,
        backend_kind: BackendKind,
        params: RttParams,
        opts: &crate::daemon::CallOptions,
    ) -> Result<RttReadReport, ErrorInfo> {
        timeout_guard(opts, "rtt read")?;
        let format = params.format.as_deref().unwrap_or("text");
        if format != "text" && format != "hex" {
            return Err(ErrorInfo::invalid_argument(format!(
                "非法 --format `{format}`（仅支持 text 或 hex）"
            )));
        }
        let re = match params.regex.as_deref() {
            Some(pat) => Some(compile_regex(pat)?),
            None => None,
        };
        let channel = params.channel.unwrap_or(0);
        let max_bytes = params.max_bytes.unwrap_or(4096).clamp(1, 16 * 1024 * 1024) as usize;

        let session_id = self.resolve_session(backend_kind, opts)?;
        self.ensure_lease(&session_id)?;
        let chan_lock = self.rtt_chan_lock(&session_id, channel);
        let _guard = chan_lock
            .lock()
            .map_err(|_| ErrorInfo::internal("RTT 通道锁已中毒"))?;

        let (cb_cache, cursors) = self.rtt_session_handles(&session_id);
        let mut cb_cache_guard = cb_cache.lock().unwrap_or_else(|p| p.into_inner());
        let mut cursors_guard = cursors.lock().unwrap_or_else(|p| p.into_inner());

        let (outcome, fake) = {
            let record = self.session(&session_id)?;
            let backend_arc = record.backend.clone();
            let target = record.target.clone();
            let fake = record.backend_kind == BackendKind::Fake;
            let outcome = read_rtt_channel_once(
                &target,
                &mut cb_cache_guard,
                &mut cursors_guard,
                channel,
                max_bytes,
                params.cb_address,
                |addr, len| lock_backend(&backend_arc).read_memory(addr, len),
                |addr, data| lock_backend(&backend_arc).write_memory(addr, data),
            )?;
            (outcome, fake)
        };
        let (backend_name_str, backend_arc2, target_part2, probe_serial2) = {
            let record = self.session(&session_id)?;
            (
                lock_backend(&record.backend).backend_name().to_owned(),
                record.backend.clone(),
                record.target.part.clone(),
                record.probe_serial.clone(),
            )
        };
        drop(cb_cache_guard);
        drop(cursors_guard);

        let file_path = alloc_artifact_path(&self.artifacts, "rtt-read", "bin")?;
        fs::write(&file_path, &outcome.bytes).map_err(|err| {
            ErrorInfo::internal(format!(
                "写入 RTT 落盘文件 {} 失败：{err}",
                file_path.display()
            ))
        })?;
        let file_str = file_path.to_string_lossy().into_owned();

        let mut warnings = outcome.warnings.clone();
        if fake {
            warnings.insert(0, FAKE_WARNING.to_owned());
        }
        let (text_preview, matched_count) =
            preview_bytes_for_format(&outcome.bytes, re.as_ref(), format);
        if format == "text" && re.is_none() {
            warnings.push(
                "text_preview 使用 lossy UTF-8 显示（非 UTF-8 字节替换为 U+FFFD）；完整原始字节已写入 file，可用 --format hex 查看十六进制".to_owned(),
            );
        }

        let meta = EvidenceMeta {
            session_id: session_id.clone(),
            stop_id: lock_backend(&backend_arc2).current_stop_id(),
            probe_serial: probe_serial2,
            target_part: target_part2,
            backend_kind,
            backend_name: backend_name_str,
            warnings: warnings.clone(),
        };
        let mut inline = json!({
            "channel": channel,
            "cb_address": outcome.cb_address,
            "bytes_read": outcome.bytes.len(),
            "rtt_mode": outcome.rtt_mode.as_str(),
            "file": file_str,
        });
        let evidence = build_evidence(
            &meta,
            EvidenceData::Inline(std::mem::take(&mut inline)),
            warnings.clone(),
        )?;

        Ok(RttReadReport {
            session_id,
            channel,
            cb_address: outcome.cb_address,
            rtt_mode: outcome.rtt_mode.as_str().to_owned(),
            bytes_read: outcome.bytes.len(),
            matched_count,
            text_preview,
            overflow_suspected: outcome.overflow_suspected,
            dropped_bytes_estimate: outcome.dropped_bytes_estimate,
            file: file_str,
            warnings,
            evidence,
        })
    }

    /// `rtt stream` start: spawn daemon background collection loop and return
    /// its task status (with `task_id`). Does NOT block other daemon RPCs.
    pub fn rtt_stream_start(
        &mut self,
        backend_kind: BackendKind,
        params: RttParams,
        opts: &crate::daemon::CallOptions,
    ) -> Result<TaskStatusReport, ErrorInfo> {
        timeout_guard(opts, "rtt stream")?;
        let re = match params.regex.as_deref() {
            Some(pat) => Some(compile_regex(pat)?),
            None => None,
        };
        let channel = params.channel.unwrap_or(0);
        let duration_secs = params.duration.unwrap_or(10);
        if duration_secs > 3600 {
            return Err(ErrorInfo::invalid_argument(
                "rtt stream --duration 上限为 3600 秒",
            ));
        }
        let interval_ms = params.interval_ms.unwrap_or(50).clamp(1, 60_000);
        let max_total_bytes = params.max_bytes.unwrap_or(4 * 1024 * 1024).max(1);

        let session_id = self.resolve_session(backend_kind, opts)?;
        self.ensure_lease(&session_id)?;
        // Verify CB exists / channel valid before returning task_id so callers
        // get immediate structured errors for missing RTT CB.
        {
            let chan_lock = self.rtt_chan_lock(&session_id, channel);
            let _g = chan_lock.lock().unwrap_or_else(|p| p.into_inner());
            let (cb_cache, cursors) = self.rtt_session_handles(&session_id);
            let mut cb_guard = cb_cache.lock().unwrap_or_else(|p| p.into_inner());
            let cur_guard = cursors.lock().unwrap_or_else(|p| p.into_inner());
            let record = self.session(&session_id)?;
            let target = record.target.clone();
            let b = record.backend.clone();
            let cb_addr = match *cb_guard {
                Some(c) if params.cb_address.is_none() => c,
                _ => {
                    // Resolve on first poll, or pre-scan once now:
                    0
                }
            };
            if cb_addr != 0 {
                if let Some(explicit) = params.cb_address {
                    if explicit != cb_addr {
                        *cb_guard = None;
                    }
                }
            }
            drop(cur_guard);
            let _ = &target;
            let _ = &b;
        }

        let task_id = ep_core::ArtifactId::generate()
            .as_str()
            .replace("art-", "task-rtt-");
        let file_path = alloc_artifact_path(&self.artifacts, "rtt-stream", "bin")?;
        let file_str = file_path.to_string_lossy().into_owned();

        let (cb_cache, cursors) = self.rtt_session_handles(&session_id);
        let chan_lock = self.rtt_chan_lock(&session_id, channel);
        let (backend_arc, target, target_part, probe_serial, backend_name, fake) = {
            let record = self.session(&session_id)?;
            (
                record.backend.clone(),
                record.target.clone(),
                record.target.part.clone(),
                record.probe_serial.clone(),
                {
                    let g = lock_backend(&record.backend);
                    g.backend_name().to_owned()
                },
                record.backend_kind == BackendKind::Fake,
            )
        };

        // Pre-validate CB existence once synchronously (fast scan of RAM) so
        // missing RTT control block fails immediately with exit 2.
        {
            let mut cb_g = cb_cache.lock().unwrap_or_else(|p| p.into_inner());
            let mut cur_g = cursors.lock().unwrap_or_else(|p| p.into_inner());
            let _chan = chan_lock.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(explicit) = params.cb_address {
                *cb_g = None;
                // Pass explicit on first loop iteration below; validate quickly:
                let o = read_rtt_channel_once(
                    &target,
                    &mut cb_g,
                    &mut cur_g,
                    channel,
                    0,
                    Some(explicit),
                    |a, l| lock_backend(&backend_arc).read_memory(a, l),
                    |_a, _d| Ok(()), // don't advance RdOff during pre-check (bytes empty anyway)
                )?;
                let _ = o;
            } else if cb_g.is_none() {
                // Validate via read with max_bytes=0 (no RdOff writeback when empty).
                read_rtt_channel_once(
                    &target,
                    &mut cb_g,
                    &mut cur_g,
                    channel,
                    0,
                    None,
                    |a, l| lock_backend(&backend_arc).read_memory(a, l),
                    |_a, _d| Ok(()),
                )?;
            }
        }

        let status = Arc::new(Mutex::new(TaskStatusReport {
            task_id: task_id.clone(),
            kind: "rtt_stream".to_owned(),
            session_id: session_id.clone(),
            state: "running".to_owned(),
            elapsed_ms: 0,
            samples: 0,
            bytes_collected: 0,
            limit_reached: false,
            result: None,
            error: None,
        }));
        let done = Arc::new((Mutex::new(false), Condvar::new()));
        let cancel = Arc::new(AtomicBool::new(false));

        self.register_task(
            task_id.clone(),
            BgTaskHandle {
                kind: "rtt_stream".to_owned(),
                session_id: session_id.clone(),
                started: Instant::now(),
                cancel: cancel.clone(),
                status: status.clone(),
                done: done.clone(),
            },
        );

        let task_id_th = task_id.clone();
        let session_id_th = session_id.clone();
        let cb_address_opt = params.cb_address;
        let rtt_event_bus = self.event_bus.clone();
        thread::Builder::new()
            .name(format!("ep-rtt-stream-{channel}"))
            .spawn(move || {
                let start = Instant::now();
                let file_res = File::create(&file_path);
                let mut writer = match file_res {
                    Ok(f) => BufWriter::new(f),
                    Err(err) => {
                        finish_task_failed(&status, &done, ErrorInfo::internal(format!("创建 RTT 流产物失败：{err}")));
                        return;
                    }
                };
                let mut bytes_collected: usize = 0;
                let mut chunks: usize = 0;
                let mut matched_total: usize = 0;
                let mut overflow_any = false;
                let mut rtt_mode_str = "NO_BLOCK_SKIP".to_owned();
                let mut all_warnings: Vec<String> = Vec::new();
                let mut limit_reached = false;
                let mut first_cb: Option<u32> = None;
                let deadline = Duration::from_secs(duration_secs);

                loop {
                    if cancel.load(Ordering::SeqCst) {
                        break;
                    }
                    if start.elapsed() >= deadline {
                        break;
                    }
                    let iter_start = Instant::now();
                    let read_res = {
                        let _chan_g = chan_lock.lock().unwrap_or_else(|p| p.into_inner());
                        let mut cb_g = cb_cache.lock().unwrap_or_else(|p| p.into_inner());
                        let mut cur_g = cursors.lock().unwrap_or_else(|p| p.into_inner());
                        read_rtt_channel_once(
                            &target,
                            &mut cb_g,
                            &mut cur_g,
                            channel,
                            1024 * 1024,
                            cb_address_opt.or(first_cb),
                            |a, l| lock_backend(&backend_arc).read_memory(a, l),
                            |a, d| lock_backend(&backend_arc).write_memory(a, d),
                        )
                    };
                    match read_res {
                        Ok(out) => {
                            first_cb = Some(out.cb_address);
                            rtt_mode_str = out.rtt_mode.as_str().to_owned();
                            if out.overflow_suspected {
                                overflow_any = true;
                            }
                            let out_warnings = out.warnings.clone();
                            for w in out.warnings {
                                // Keep mode warning once; append anomaly warnings uniquely.
                                let is_mode_w = w.contains("NO_BLOCK_SKIP 模式")
                                    || w.contains("NO_BLOCK_TRIM 模式");
                                if (!is_mode_w || !all_warnings.iter().any(|x| x.contains("模式")))
                                    && !all_warnings.contains(&w)
                                {
                                    all_warnings.push(w);
                                }
                            }
                            if !out.bytes.is_empty() {
                                let byte_len = out.bytes.len();
                                let text = String::from_utf8_lossy(&out.bytes).into_owned();
                                if writer.write_all(&out.bytes).is_err() {
                                    all_warnings.push("写入 RTT 流产物文件失败，提前停止".to_owned());
                                    break;
                                }
                                chunks += 1;
                                bytes_collected = bytes_collected.saturating_add(byte_len);
                                if let Some(re) = &re {
                                    let (_, cnt) = filter_lines_regex(&out.bytes, re);
                                    matched_total += cnt;
                                }
                                rtt_event_bus.publish(json!({
                                    "type": "log",
                                    "source": "rtt",
                                    "task_id": task_id_th,
                                    "session_id": session_id_th,
                                    "channel": channel,
                                    "text": text,
                                    "bytes": byte_len,
                                    "overflow_suspected": out.overflow_suspected,
                                    "warnings": out_warnings,
                                }));
                            }
                        }
                        Err(err) => {
                            all_warnings.push(format!("RTT 流轮询读取失败：{}", err.message));
                            finish_task_failed(&status, &done, err);
                            return;
                        }
                    }

                    if bytes_collected as u64 >= max_total_bytes {
                        limit_reached = true;
                        break;
                    }
                    {
                        let mut st = status.lock().unwrap_or_else(|p| p.into_inner());
                        st.elapsed_ms = start.elapsed().as_millis() as u64;
                        st.bytes_collected = bytes_collected as u64;
                        st.samples = chunks as u64;
                        st.limit_reached = limit_reached;
                    }
                    let sleep_for = Duration::from_millis(interval_ms).saturating_sub(iter_start.elapsed());
                    if !sleep_for.is_zero() {
                        thread::sleep(sleep_for.min(Duration::from_millis(20)));
                        if interval_ms > 20 && !cancel.load(Ordering::SeqCst) {
                            let rem = Duration::from_millis(interval_ms).saturating_sub(iter_start.elapsed());
                            if !rem.is_zero() {
                                thread::sleep(rem.min(Duration::from_millis(50)));
                            }
                        }
                    }
                    if duration_secs == 0 {
                        break;
                    }
                }
                let cancelled = cancel.load(Ordering::SeqCst);
                let _ = writer.flush();
                drop(writer);

                if fake {
                    all_warnings.insert(0, FAKE_WARNING.to_owned());
                }
                all_warnings.push(
                    "NO_BLOCK_SKIP 模式下目标在缓冲满时静默丢弃写入，主机统计的 bytes_collected 仅为实际读到的字节数，不等于固件尝试写入总量".to_owned(),
                );
                let evidence = build_simple_evidence(
                    &backend_arc,
                    &session_id_th,
                    backend_kind,
                    &backend_name,
                    probe_serial,
                    &target_part,
                    &format!("{} (rtt stream)", backend_kind.as_str()),
                    &all_warnings,
                    json!({
                        "task_id": task_id_th,
                        "file": file_str,
                        "channel": channel,
                        "bytes_collected": bytes_collected,
                        "chunks": chunks,
                    }),
                );
                let summary = match evidence {
                    Ok(ev) => RttStreamSummary {
                        task_id: task_id_th.clone(),
                        session_id: session_id_th,
                        channel,
                        duration_ms: start.elapsed().as_millis() as u64,
                        bytes_collected,
                        chunks,
                        matched_count: if re.is_some() { Some(matched_total) } else { None },
                        file: file_str,
                        rtt_mode: rtt_mode_str,
                        overflow_suspected: overflow_any,
                        limit_reached,
                        cancelled,
                        warnings: all_warnings,
                        evidence: ev,
                    },
                    Err(err) => {
                        finish_task_failed(&status, &done, err);
                        return;
                    }
                };
                let value = serde_json::to_value(&summary).ok();
                {
                    let mut st = status.lock().unwrap_or_else(|p| p.into_inner());
                    st.state = if cancelled { "cancelled" } else { "completed" }.to_owned();
                    st.elapsed_ms = summary.duration_ms;
                    st.bytes_collected = bytes_collected as u64;
                    st.samples = chunks as u64;
                    st.limit_reached = limit_reached;
                    st.result = value;
                }
                notify_done(&done);
            })
            .map_err(|err| ErrorInfo::internal(format!("启动 rtt stream 后台线程失败：{err}")))?;

        Ok(self
            .task_status(&task_id)
            .unwrap_or_else(|_| TaskStatusReport {
                task_id,
                kind: "rtt_stream".to_owned(),
                session_id,
                state: "running".to_owned(),
                elapsed_ms: 0,
                samples: 0,
                bytes_collected: 0,
                limit_reached: false,
                result: None,
                error: None,
            }))
    }

    fn register_task(&self, task_id: String, handle: BgTaskHandle) {
        self.tasks
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(task_id, handle);
    }

    pub fn task_status(&self, task_id: &str) -> Result<TaskStatusReport, ErrorInfo> {
        let tasks = self.tasks.lock().unwrap_or_else(|p| p.into_inner());
        let h = tasks
            .get(task_id)
            .ok_or_else(|| ErrorInfo::invalid_argument(format!("任务 `{task_id}` 不存在")))?;
        let cloned = h.status.lock().unwrap_or_else(|p| p.into_inner()).clone();
        Ok(cloned)
    }

    /// Cancel session tasks matching `kind_filter` and wait briefly for their
    /// final summaries to be written.
    pub(crate) fn stop_tasks_internal(
        &self,
        session_id: &SessionId,
        kind_filter: &str,
        wait_timeout: Duration,
    ) -> Vec<(String, Option<Value>)> {
        let handles: Vec<CancelHandleTuple> = {
            let tasks = self.tasks.lock().unwrap_or_else(|p| p.into_inner());
            tasks
                .iter()
                .filter(|(_, h)| {
                    if &h.session_id != session_id
                        || (kind_filter != "all" && h.kind != kind_filter)
                    {
                        return false;
                    }
                    let st = h.status.lock().unwrap_or_else(|p| p.into_inner());
                    st.state == "running"
                })
                .map(|(id, h)| {
                    (
                        id.clone(),
                        h.cancel.clone(),
                        h.status.clone(),
                        h.done.clone(),
                    )
                })
                .collect()
        };
        let mut out = Vec::new();
        for (id, cancel, status, done) in handles {
            cancel.store(true, Ordering::SeqCst);
            let (lock, cvar) = &*done;
            if let Ok(mut finished) = lock.lock() {
                let deadline = Instant::now() + wait_timeout;
                while !*finished {
                    let now = Instant::now();
                    if now >= deadline {
                        break;
                    }
                    let (guard, _) = cvar
                        .wait_timeout(finished, (deadline - now).min(Duration::from_millis(200)))
                        .unwrap_or_else(|p| p.into_inner());
                    finished = guard;
                }
            }
            let st = status.lock().unwrap_or_else(|p| p.into_inner());
            out.push((id, st.result.clone()));
        }
        out
    }

    pub fn rtt_stop(
        &mut self,
        backend_kind: BackendKind,
        opts: &crate::daemon::CallOptions,
    ) -> Result<TaskStopReport, ErrorInfo> {
        let session_id = match &opts.session {
            Some(sid) => sid.clone(),
            None => self.resolve_session(backend_kind, opts)?,
        };
        let stopped = self.stop_tasks_internal(&session_id, "rtt_stream", Duration::from_secs(3));
        let report = self.finish_stop_report(&session_id, "rtt", stopped)?;
        self.event_bus.publish(json!({
            "type": "log",
            "source": "rtt",
            "session_id": session_id,
            "task_id": report.stopped_task_ids.first().cloned().unwrap_or_default(),
            "text": format!("[embedpilot] RTT 监听停止请求完成：本次停止 {} 个任务（会话 {}）\n", report.stopped_count, report.session_id),
            "bytes": 0,
            "overflow_suspected": false,
            "warnings": [],
        }));
        Ok(report)
    }

    pub fn serial_stop(
        &mut self,
        backend_kind: BackendKind,
        opts: &crate::daemon::CallOptions,
    ) -> Result<TaskStopReport, ErrorInfo> {
        let session_id = match &opts.session {
            Some(sid) => sid.clone(),
            None => self.resolve_session(backend_kind, opts)?,
        };
        let stopped =
            self.stop_tasks_internal(&session_id, "serial_capture", Duration::from_secs(3));
        self.serial_leases
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|_, l| l.session_id != session_id);
        self.finish_stop_report(&session_id, "serial", stopped)
    }

    pub fn sample_stop(
        &mut self,
        backend_kind: BackendKind,
        opts: &crate::daemon::CallOptions,
    ) -> Result<TaskStopReport, ErrorInfo> {
        let session_id = match &opts.session {
            Some(sid) => sid.clone(),
            None => self.resolve_session(backend_kind, opts)?,
        };
        let stopped = self.stop_tasks_internal(&session_id, "sample", Duration::from_secs(3));
        self.finish_stop_report(&session_id, "sample", stopped)
    }

    fn finish_stop_report(
        &self,
        session_id: &SessionId,
        label: &str,
        stopped: Vec<(String, Option<Value>)>,
    ) -> Result<TaskStopReport, ErrorInfo> {
        let ids: Vec<String> = stopped.iter().map(|(id, _)| id.clone()).collect();
        let results: Vec<Value> = stopped.into_iter().filter_map(|(_, r)| r).collect();
        let last_result = results.last().cloned();
        let warnings = vec![format!(
            "已请求停止 {label} 后台采集任务（幂等，已停止 {} 个）",
            ids.len()
        )];
        let evidence = if let Some(r) = self.sessions.get(session_id) {
            let bname = { lock_backend(&r.backend).backend_name().to_owned() };
            build_simple_evidence(
                &r.backend,
                session_id,
                r.backend_kind,
                &bname,
                r.probe_serial.clone(),
                &r.target.part,
                "task-stop",
                &warnings,
                json!({ "stopped_count": ids.len(), "stopped_task_ids": ids }),
            )?
        } else {
            Evidence::builder(session_id.clone(), StopId::ZERO, "daemon (task-stop)")
                .warnings(warnings.clone())
                .inline_data(json!({ "stopped_count": ids.len(), "stopped_task_ids": ids }))
                .build()
                .map_err(|err| ErrorInfo::internal(format!("evidence 构造失败：{err}")))?
        };
        Ok(TaskStopReport {
            session_id: session_id.clone(),
            kind: label.to_owned(),
            stopped_count: ids.len(),
            stopped_task_ids: ids,
            results,
            last_result,
            evidence,
        })
    }

    pub(crate) fn cancel_session_tasks(&self, session_id: &SessionId) {
        let handles: Vec<_> = {
            let tasks = self.tasks.lock().unwrap_or_else(|p| p.into_inner());
            tasks
                .values()
                .filter(|h| {
                    if &h.session_id != session_id {
                        return false;
                    }
                    let st = h.status.lock().unwrap_or_else(|p| p.into_inner());
                    st.state == "running"
                })
                .map(|h| (h.cancel.clone(), h.done.clone()))
                .collect()
        };
        for (cancel, _done) in &handles {
            cancel.store(true, Ordering::SeqCst);
        }
        for (_, done) in handles {
            let (lock, cvar) = &*done;
            if let Ok(f) = lock.lock() {
                let mut guard = f;
                let deadline = Instant::now() + Duration::from_secs(2);
                while !*guard {
                    let now = Instant::now();
                    if now >= deadline {
                        break;
                    }
                    let (g, _) = cvar
                        .wait_timeout(guard, (deadline - now).min(Duration::from_millis(200)))
                        .unwrap_or_else(|p| p.into_inner());
                    guard = g;
                }
            }
        }
    }

    pub(crate) fn cancel_all_tasks(&self) {
        let session_ids: Vec<SessionId> = {
            let tasks = self.tasks.lock().unwrap_or_else(|p| p.into_inner());
            let mut ids: Vec<SessionId> = tasks.values().map(|h| h.session_id.clone()).collect();
            ids.sort();
            ids.dedup();
            ids
        };
        for sid in session_ids {
            self.cancel_session_tasks(&sid);
        }
    }

    /// `serial capture` start: runs inside daemon background thread holding
    /// single-owner port lease. Does NOT touch target run state.
    pub fn serial_capture_start(
        &mut self,
        backend_kind: BackendKind,
        params: SerialCaptureParams,
        opts: &crate::daemon::CallOptions,
    ) -> Result<TaskStatusReport, ErrorInfo> {
        timeout_guard(opts, "serial capture")?;
        let duration_secs = params.duration.unwrap_or(5);
        if duration_secs == 0 || duration_secs > 300 {
            return Err(ErrorInfo::invalid_argument(
                "serial capture --duration 须在 1..=300 秒之间",
            ));
        }
        let ignore_first_ms = params.ignore_first_ms.unwrap_or(0);
        if ignore_first_ms > 60_000 {
            return Err(ErrorInfo::invalid_argument(
                "--ignore-first-ms 上限为 60000 ms",
            ));
        }
        let baud = params.baud.unwrap_or(115200);
        if baud == 0 || baud > 4_000_000 {
            return Err(ErrorInfo::invalid_argument(format!("非法波特率 {baud}")));
        }
        let max_bytes = params.max_bytes.unwrap_or(8 * 1024 * 1024).max(1) as usize;
        let re = match params.until.as_deref() {
            Some(pat) => Some(compile_regex(pat)?),
            None => None,
        };

        // Serial capture is pure host UART listening: it never opens or locks
        // a probe backend, and never materializes a fake probe session. It
        // binds its single-owner port lease directly to `opts.session` (or the
        // sole active session, or a fresh standalone id).
        let session_id = match &opts.session {
            Some(sid) => sid.clone(),
            None => match self.sessions.len() {
                1 => self.sessions.keys().next().unwrap().clone(),
                _ => SessionId::generate(),
            },
        };

        let task_id = ep_core::ArtifactId::generate()
            .as_str()
            .replace("art-", "task-serial-");
        let (port_key, guard) = acquire_serial_lease(
            &self.serial_leases,
            &params.port,
            &session_id,
            &task_id,
            "serial capture",
        )?;
        let handle = match self.serial_transport.open(&params.port, baud) {
            Ok(h) => h,
            Err(err) => {
                drop(guard);
                return Err(err);
            }
        };
        let port_key_for_lease = port_key.clone();
        let file_path = alloc_artifact_path(&self.artifacts, "serial-capture", "bin")?;
        let file_str = file_path.to_string_lossy().into_owned();
        let session_info_opt: Option<(String, Option<String>, String, Option<SharedBackend>)> =
            self.sessions.get(&session_id).map(|record| {
                (
                    record.target.part.clone(),
                    record.probe_serial.clone(),
                    lock_backend(&record.backend).backend_name().to_owned(),
                    Some(record.backend.clone()),
                )
            });

        let status = Arc::new(Mutex::new(TaskStatusReport {
            task_id: task_id.clone(),
            kind: "serial_capture".to_owned(),
            session_id: session_id.clone(),
            state: "running".to_owned(),
            elapsed_ms: 0,
            samples: 0,
            bytes_collected: 0,
            limit_reached: false,
            result: None,
            error: None,
        }));
        let done = Arc::new((Mutex::new(false), Condvar::new()));
        let cancel = Arc::new(AtomicBool::new(false));

        self.register_task(
            task_id.clone(),
            BgTaskHandle {
                kind: "serial_capture".to_owned(),
                session_id: session_id.clone(),
                started: Instant::now(),
                cancel: cancel.clone(),
                status: status.clone(),
                done: done.clone(),
            },
        );

        let port_disp = params.port.trim().to_owned();
        let task_id_th = task_id.clone();
        let serial_event_bus = self.event_bus.clone();
        let clock_hook = self.serial_clock_hook.clone();
        thread::Builder::new()
            .name(format!("ep-serial-{port_key_for_lease}"))
            .spawn(move || {
                // Hold lease guard and handle inside thread for RAII cleanup.
                let _lease_guard = guard;
                let mut port_handle: Box<dyn SerialPortHandle> = handle;
                let start = Instant::now();
                let deadline = Duration::from_secs(duration_secs);
                let mut writer = match File::create(&file_path) {
                    Ok(f) => BufWriter::new(f),
                    Err(err) => {
                        finish_task_failed(
                            &status,
                            &done,
                            ErrorInfo::internal(format!("创建串口产物失败：{err}")),
                        );
                        return;
                    }
                };
                let mut total_read: usize = 0;
                let mut ignored_prefix_bytes: usize = 0;
                let ignore_window = Duration::from_millis(ignore_first_ms);
                let mut head_buf: Vec<u8> = Vec::new();
                let mut tail_win: VecDeque<u8> = VecDeque::new();
                let mut tail_last_8k: VecDeque<u8> = VecDeque::new();
                let mut matched = false;
                let mut stop_reason = "duration".to_owned();
                let mut warnings = Vec::new();

                let read_elapsed = || -> Duration {
                    match &clock_hook {
                        Some(h) => h(start),
                        None => start.elapsed(),
                    }
                };

                let mut buf = [0u8; 4096];
                while total_read < max_bytes {
                    if cancel.load(Ordering::SeqCst) {
                        stop_reason = "cancelled".to_owned();
                        break;
                    }
                    let now_elapsed = read_elapsed();
                    if now_elapsed >= deadline {
                        stop_reason = "duration".to_owned();
                        break;
                    }
                    match port_handle.read(&mut buf) {
                        Ok(n) if n > 0 => {
                            let now_elapsed = read_elapsed();
                            if now_elapsed < ignore_window {
                                ignored_prefix_bytes += n;
                                continue;
                            }
                            let slice = &buf[..n];
                            if writer.write_all(slice).is_err() {
                                warnings.push("串口数据写入文件失败".to_owned());
                                stop_reason = "io_error".to_owned();
                                break;
                            }
                            total_read += n;
                            let rem_head = PREVIEW_MAX.saturating_sub(head_buf.len());
                            if rem_head > 0 {
                                head_buf.extend_from_slice(&slice[..n.min(rem_head)]);
                            }
                            for &byte in slice {
                                tail_win.push_back(byte);
                                tail_last_8k.push_back(byte);
                            }
                            while tail_win.len() > TAIL_WINDOW_MAX {
                                tail_win.pop_front();
                            }
                            while tail_last_8k.len() > PREVIEW_MAX {
                                tail_last_8k.pop_front();
                            }
                            if let Some(rx) = &re {
                                let tail_bytes: Vec<u8> = tail_win.iter().copied().collect();
                                let tail_str = String::from_utf8_lossy(&tail_bytes);
                                if rx.is_match(&tail_str) {
                                    matched = true;
                                    stop_reason = "regex_match".to_owned();
                                    break;
                                }
                            }
                            if total_read >= max_bytes {
                                stop_reason = "max_bytes".to_owned();
                                break;
                            }
                        }
                        Ok(_) => {
                            if clock_hook.is_some() {
                                thread::yield_now();
                            } else {
                                thread::sleep(Duration::from_millis(5));
                            }
                        }
                        Err(err) => {
                            warnings.push(format!("串口读取错误：{}", err.message));
                            stop_reason = "io_error".to_owned();
                            break;
                        }
                    }
                    {
                        let mut st = status.lock().unwrap_or_else(|p| p.into_inner());
                        st.elapsed_ms = start.elapsed().as_millis() as u64;
                        st.bytes_collected = total_read as u64;
                    }
                }
                if stop_reason != "cancelled" && cancel.load(Ordering::SeqCst) {
                    stop_reason = "cancelled".to_owned();
                }
                let cancelled = stop_reason == "cancelled";
                let _ = writer.flush();
                drop(writer);
                drop(port_handle); // close serial handle before releasing lease

                let head_preview = utf8_preview(&head_buf, PREVIEW_MAX);
                let tail_vec: Vec<u8> = tail_last_8k.into_iter().collect();
                let tail_preview = utf8_preview(&tail_vec, PREVIEW_MAX);
                let dur_ms = read_elapsed().as_millis() as u64;
                if ignored_prefix_bytes > 0 {
                    warnings.push(format!(
                        "已忽略串口打开/采集起始 {ignore_first_ms} ms 内的 {ignored_prefix_bytes} 字节毛刺（未计入 bytes_read、未参与 until 匹配）"
                    ));
                }
                let sev_data = json!({
                    "port": port_disp,
                    "baud": baud,
                    "bytes_read": total_read,
                    "ignore_first_ms": ignore_first_ms,
                    "ignored_prefix_bytes": ignored_prefix_bytes,
                    "stop_reason": stop_reason,
                    "file": file_str,
                });
                let evidence = match &session_info_opt {
                    Some((tp, ps, bname, Some(ba))) => build_simple_evidence(
                        ba,
                        &session_id,
                        backend_kind,
                        bname,
                        ps.clone(),
                        tp,
                        "serial capture",
                        &warnings,
                        sev_data,
                    ),
                    _ => {
                        let mut b =
                            Evidence::builder(session_id.clone(), StopId::ZERO, "serial (capture)");
                        if backend_kind == BackendKind::Fake {
                            b = b.confidence(ep_core::Confidence::Medium);
                        }
                        b.warnings(warnings.clone())
                            .inline_data(sev_data)
                            .build()
                            .map_err(|err| ErrorInfo::internal(format!("Evidence 构造失败：{err}")))
                    }
                };
                match evidence {
                    Ok(ev) => {
                        let report = SerialCaptureReport {
                            task_id: task_id_th,
                            port: port_disp,
                            baud,
                            bytes_read: total_read,
                            ignore_first_ms,
                            ignored_prefix_bytes,
                            duration_ms: dur_ms,
                            matched,
                            stop_reason,
                            cancelled,
                            head_preview,
                            tail_preview,
                            file: file_str,
                            warnings,
                            evidence: ev,
                        };
                        let val = serde_json::to_value(&report).ok();
                        serial_event_bus.publish(json!({
                            "type": "log",
                            "source": "serial",
                            "task_id": report.task_id,
                            "session_id": session_id,
                            "port": report.port,
                            "bytes_read": report.bytes_read,
                            "matched": report.matched,
                            "head_preview": report.head_preview,
                            "tail_preview": report.tail_preview,
                            "file": report.file,
                            "stop_reason": report.stop_reason,
                            "warnings": report.warnings,
                        }));
                        let mut st = status.lock().unwrap_or_else(|p| p.into_inner());
                        st.state = if cancelled { "cancelled" } else { "completed" }.to_owned();
                        st.elapsed_ms = dur_ms;
                        st.bytes_collected = total_read as u64;
                        st.result = val;
                    }
                    Err(err) => {
                        finish_task_failed(&status, &done, err);
                        return;
                    }
                }
                notify_done(&done);
            })
            .map_err(|err| {
                ErrorInfo::internal(format!("启动 serial capture 后台线程失败：{err}"))
            })?;

        self.task_status(&task_id)
    }

    /// `serial write` (L2 stimulus injection; requires `--confirm`, supports `--dry-run`).
    pub fn serial_write(
        &mut self,
        backend_kind: BackendKind,
        params: SerialWriteParams,
        opts: &crate::daemon::CallOptions,
    ) -> Result<SerialWriteReport, ErrorInfo> {
        timeout_guard(opts, "serial write")?;
        let payload = if params.hex {
            parse_hex_data(&params.data)?
        } else {
            params.data.as_bytes().to_vec()
        };
        let baud = params.baud.unwrap_or(115200);
        if baud == 0 || baud > 4_000_000 {
            return Err(ErrorInfo::invalid_argument(format!("非法波特率 {baud}")));
        }
        if let Some(ms) = params.capture_ms {
            if ms > 60_000 {
                return Err(ErrorInfo::invalid_argument("--capture-ms 上限为 60000 ms"));
            }
        }
        let ignore_first_ms = params.ignore_first_ms.unwrap_or(0);
        if ignore_first_ms > 60_000 {
            return Err(ErrorInfo::invalid_argument(
                "--ignore-first-ms 上限为 60000 ms",
            ));
        }
        if params.port.trim().is_empty() {
            return Err(ErrorInfo::invalid_argument("--port 不能为空"));
        }

        if opts.dry_run {
            return Ok(SerialWriteReport {
                dry_run: true,
                bytes_written: payload.len(),
                port: params.port.trim().to_owned(),
                baud,
                ignore_first_ms,
                ignored_prefix_bytes: 0,
                capture_ms: params.capture_ms,
                reply_bytes: None,
                reply_preview: None,
                reply_file: None,
                warnings: vec![format!(
                    "dry-run：计划以 {} 8N1 向串口写入 {} 字节（L2 激励注入），未打开串口、未发送数据",
                    baud,
                    payload.len()
                )],
                evidence: None,
            });
        }

        // Enforce L2 confirmation policy through classifier + opts.confirm.
        let action = ep_safety::Action::SerialWrite {
            port: params.port.clone(),
            length: u32::try_from(payload.len()).unwrap_or(u32::MAX),
        };
        let target_info = self.sessions.values().next().map(|r| r.target.clone());
        let assessment = self.classifier.classify(&action, target_info.as_ref());
        if assessment.decision != ep_safety::SafetyDecision::Allow && !opts.confirm {
            return Err(ErrorInfo::confirmation_required(
                "serial-write",
                ep_safety::SafetyLevel::L2,
            ));
        }

        let session_id = match &opts.session {
            Some(sid) => sid.clone(),
            None => match self.sessions.len() {
                1 => self.sessions.keys().next().unwrap().clone(),
                _ => SessionId::generate(),
            },
        };
        let token = format!("swrite-{}", ep_core::ArtifactId::generate().as_str());
        let (_key, _lease_guard) = acquire_serial_lease(
            &self.serial_leases,
            &params.port,
            &session_id,
            &token,
            "serial write",
        )?;
        let mut port = self.serial_transport.open(&params.port, baud)?;
        port.write_all(&payload)?;
        port.flush()?;

        let mut warnings = Vec::new();
        let mut reply_bytes = None;
        let mut reply_preview = None;
        let mut reply_file = None;
        let mut ignored_prefix_bytes: usize = 0;
        let clock_hook = self.serial_clock_hook.clone();

        if let Some(ms) = params.capture_ms {
            let cap_start = Instant::now();
            let read_elapsed = || -> Duration {
                match &clock_hook {
                    Some(h) => h(cap_start),
                    None => cap_start.elapsed(),
                }
            };
            let ignore_window = Duration::from_millis(ignore_first_ms);
            let mut reply = Vec::new();
            let mut buf = [0u8; 2048];
            while read_elapsed() < Duration::from_millis(ms) {
                match port.read(&mut buf) {
                    Ok(n) if n > 0 => {
                        if read_elapsed() < ignore_window {
                            ignored_prefix_bytes += n;
                        } else {
                            reply.extend_from_slice(&buf[..n]);
                        }
                    }
                    Ok(_) => {
                        if clock_hook.is_some() {
                            thread::yield_now();
                        } else {
                            thread::sleep(Duration::from_millis(5));
                        }
                    }
                    Err(err) => {
                        warnings.push(format!("回包读取错误：{}", err.message));
                        break;
                    }
                }
            }
            let p = alloc_artifact_path(&self.artifacts, "serial-reply", "bin")?;
            fs::write(&p, &reply)
                .map_err(|err| ErrorInfo::internal(format!("写回包文件失败：{err}")))?;
            reply_bytes = Some(reply.len());
            reply_preview = Some(utf8_preview(&reply, PREVIEW_MAX));
            reply_file = Some(p.to_string_lossy().into_owned());
        }
        if ignored_prefix_bytes > 0 {
            warnings.push(format!(
                "已忽略回包采集窗口前 {ignore_first_ms} ms 内的 {ignored_prefix_bytes} 字节毛刺（未计入回包内容）"
            ));
        }

        let (b_arc, target_part, probe_serial, bname, session_backend_kind) =
            if let Some(rec) = self.sessions.get(&session_id) {
                (
                    Some(rec.backend.clone()),
                    rec.target.part.clone(),
                    rec.probe_serial.clone(),
                    lock_backend(&rec.backend).backend_name().to_owned(),
                    Some(rec.backend_kind),
                )
            } else {
                (None, String::new(), None, String::new(), None)
            };
        let transport_is_mock = self.serial_transport.is_mock();
        let serial_is_fake = serial_write_uses_fake_data(transport_is_mock, session_backend_kind);
        let serial_source = if transport_is_mock {
            "serial write (mock transport)"
        } else {
            "serial write (OS UART)"
        };
        let evidence = match b_arc {
            Some(b) => {
                let mut w_all = Vec::new();
                if serial_is_fake {
                    w_all.push(FAKE_WARNING.to_owned());
                }
                w_all.extend(warnings.clone());
                Some(build_simple_evidence(
                    &b,
                    &session_id,
                    session_backend_kind.unwrap_or(backend_kind),
                    &bname,
                    probe_serial,
                    &target_part,
                    serial_source,
                    &w_all,
                    json!({
                        "port": params.port.trim(),
                        "bytes_written": payload.len(),
                        "capture_ms": params.capture_ms,
                        "ignore_first_ms": ignore_first_ms,
                        "ignored_prefix_bytes": ignored_prefix_bytes,
                        "serial_transport": if transport_is_mock { "mock" } else { "native" },
                        "backend": session_backend_kind.unwrap_or(backend_kind).as_str(),
                    }),
                )?)
            }
            None => {
                let mut w_all = Vec::new();
                if serial_is_fake {
                    w_all.push(FAKE_WARNING.to_owned());
                }
                w_all.extend(warnings.clone());
                Some(
                    Evidence::builder(session_id.clone(), StopId::ZERO, serial_source)
                        .warnings(w_all)
                        .inline_data(json!({
                            "port": params.port.trim(),
                            "bytes_written": payload.len(),
                            "capture_ms": params.capture_ms,
                            "ignore_first_ms": ignore_first_ms,
                            "ignored_prefix_bytes": ignored_prefix_bytes,
                            "serial_transport": if transport_is_mock { "mock" } else { "native" },
                        }))
                        .build()
                        .map_err(|err| ErrorInfo::internal(format!("Evidence 构造失败：{err}")))?,
                )
            }
        };

        Ok(SerialWriteReport {
            dry_run: false,
            bytes_written: payload.len(),
            port: params.port.trim().to_owned(),
            baud,
            ignore_first_ms,
            ignored_prefix_bytes,
            capture_ms: params.capture_ms,
            reply_bytes,
            reply_preview,
            reply_file,
            warnings,
            evidence,
        })
    }

    /// `sample` start: validate ELF symbol/field addresses up front and spawn
    /// background periodic memory read loop -> CSV.
    pub fn sample_start(
        &mut self,
        backend_kind: BackendKind,
        params: SampleParams,
        opts: &crate::daemon::CallOptions,
    ) -> Result<TaskStatusReport, ErrorInfo> {
        timeout_guard(opts, "sample")?;
        if params.symbols.is_empty() || params.symbols.len() > 32 {
            return Err(ErrorInfo::invalid_argument(
                "sample --symbols 数量须在 1..=32 个之间（逗号分隔）",
            ));
        }
        let duration_secs = params.duration.unwrap_or(5);
        if !(1..=300).contains(&duration_secs) {
            return Err(ErrorInfo::invalid_argument(
                "--duration 须在 1..=300 秒之间",
            ));
        }
        let period_ms = params.period_ms.unwrap_or(100);
        if !(1..=60_000).contains(&period_ms) || period_ms > duration_secs.saturating_mul(1000) {
            return Err(ErrorInfo::invalid_argument(
                "--period-ms 须在 1..=60000 之间且不大于 duration*1000",
            ));
        }
        let max_samples = params.max_samples.unwrap_or(200_000).clamp(1, 5_000_000) as usize;

        let session_id = self.resolve_session(backend_kind, opts)?;
        self.ensure_lease(&session_id)?;
        let opts_elf = params.elf.clone().or_else(|| opts.elf.clone());
        let ensure_opts = crate::daemon::CallOptions {
            elf: opts_elf,
            ..opts.clone()
        };
        let elf = self.ensure_elf(&session_id, &ensure_opts)?.ok_or_else(|| {
            ErrorInfo::invalid_argument_with_next(
                "sample 需要 ELF/AXF 文件解析变量符号与类型，但参数和会话均未配置 ELF",
                "提供 --elf <固件.axf> 路径，或在 connect 时携带 --elf",
            )
        })?;
        let target_info = self.session(&session_id)?.target.clone();

        let mut specs = Vec::with_capacity(params.symbols.len());
        for raw in &params.symbols {
            let q = raw.trim();
            if q.is_empty() {
                return Err(ErrorInfo::invalid_argument("--symbols 包含空变量名"));
            }
            let spec = elf.resolve_sample_target(q).map_err(|mut err| {
                if err.code == codes::SYMBOL_NOT_FOUND {
                    err.message = format!("找不到采样变量/字段 `{q}`：{}", err.message);
                }
                err
            })?;
            if !target_info.contains_ram(spec.address, spec.byte_size) {
                return Err(ErrorInfo::new(
                    codes::MEMORY_OUT_OF_RANGE,
                    ErrorCategory::Target,
                    format!(
                        "采样变量 `{q}` 地址 0x{:08X}（{} 字节）不在 SRAM 范围内，默认拒绝以防 MMIO 外设副作用读",
                        spec.address, spec.byte_size
                    ),
                )
                .next_action("仅采样 SRAM 中的全局变量；MMIO 寄存器请用 `periph` 命令显式读取"));
            }
            if spec.byte_size > 8 || spec.type_kind == ep_target::SampleTypeKind::Other {
                return Err(ErrorInfo::invalid_argument_with_next(
                    format!(
                        "变量 `{q}`（类型大小 {} 字节，kind={:?}）不是可采样的标量类型（int/uint/float/bool）",
                        spec.byte_size, spec.type_kind
                    ),
                    "请使用标量字段路径，例如 g_boot_config.timeout_ms",
                ));
            }
            specs.push(spec);
        }

        let file_path = match &params.output {
            Some(p) if !p.trim().is_empty() => PathBuf::from(p.trim()),
            _ => alloc_artifact_path(&self.artifacts, "sample", "csv")?,
        };
        if let Some(parent) = file_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|err| {
                    ErrorInfo::invalid_argument(format!(
                        "无法创建 --output 目录 {}: {err}",
                        parent.display()
                    ))
                })?;
            }
        }
        // Pre-open file to validate writability before spawning thread.
        {
            File::create(&file_path).map_err(|err| {
                ErrorInfo::invalid_argument(format!(
                    "无法创建 CSV 文件 {}: {err}",
                    file_path.display()
                ))
            })?;
        }

        let task_id = ep_core::ArtifactId::generate()
            .as_str()
            .replace("art-", "task-sample-");
        self.sample_files
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(task_id.clone(), file_path.clone());
        let (backend_arc, target_part, probe_serial, backend_name, fake) = {
            let record = self.session(&session_id)?;
            (
                record.backend.clone(),
                record.target.part.clone(),
                record.probe_serial.clone(),
                lock_backend(&record.backend).backend_name().to_owned(),
                record.backend_kind == BackendKind::Fake,
            )
        };

        let status = Arc::new(Mutex::new(TaskStatusReport {
            task_id: task_id.clone(),
            kind: "sample".to_owned(),
            session_id: session_id.clone(),
            state: "running".to_owned(),
            elapsed_ms: 0,
            samples: 0,
            bytes_collected: 0,
            limit_reached: false,
            result: None,
            error: None,
        }));
        let done = Arc::new((Mutex::new(false), Condvar::new()));
        let cancel = Arc::new(AtomicBool::new(false));

        self.register_task(
            task_id.clone(),
            BgTaskHandle {
                kind: "sample".to_owned(),
                session_id: session_id.clone(),
                started: Instant::now(),
                cancel: cancel.clone(),
                status: status.clone(),
                done: done.clone(),
            },
        );

        let hook = self.sample_tick_hook.clone();
        let symbols_meta: Vec<SampleSymbolInfo> = specs
            .iter()
            .map(|s| SampleSymbolInfo {
                name: s.name.clone(),
                address: s.address,
                byte_size: s.byte_size,
                type_kind: s.type_kind.as_str().to_owned(),
                field_path: s.field_path.clone(),
            })
            .collect();
        let col_names: Vec<String> = specs.iter().map(|s| s.name.clone()).collect();
        let sample_event_bus = self.event_bus.clone();
        let samples_cache = std::sync::Arc::clone(&self.samples_cache);
        let sample_session_id = session_id.clone();

        let task_id_th = task_id.clone();
        thread::Builder::new()
            .name("ep-var-sample".to_owned())
            .spawn(move || {
                let start = Instant::now();
                let file = match File::create(&file_path) {
                    Ok(f) => f,
                    Err(err) => {
                        finish_task_failed(&status, &done, ErrorInfo::internal(format!("打开 CSV 文件失败：{err}")));
                        return;
                    }
                };
                let mut writer = BufWriter::new(file);
                let header_cols: Vec<String> = col_names.iter().map(|c| csv_escape(c)).collect();
                let header = format!("seq,t_ms,{}\n", header_cols.join(","));
                if writer.write_all(header.as_bytes()).is_err() {
                    finish_task_failed(&status, &done, ErrorInfo::internal("写入 CSV 表头失败"));
                    return;
                }

                let mut samples: usize = 0;
                let mut read_error_count: usize = 0;
                let mut limit_reached = false;
                let mut missed_period_estimate: u64 = 0;
                let mut prev_t_ms: Option<u64> = None;
                let mut first_t_ms: Option<u64> = None;
                let mut last_t_ms: u64 = 0;
                let mut sum_dt_ms: f64 = 0.0;
                let mut max_period_ms_f: f64 = 0.0;

                #[derive(Clone, Copy, Default)]
                struct Accum {
                    count: usize,
                    min: f64,
                    max: f64,
                    sum: f64,
                    first: f64,
                    last: f64,
                }
                let mut accums = vec![Accum::default(); specs.len()];

                let period = Duration::from_millis(period_ms);
                let duration_budget = Duration::from_secs(duration_secs);
                let mut next_deadline = Instant::now();
                let mut batch_rows: Vec<Value> = Vec::with_capacity(16);
                let mut last_batch_at = Instant::now();

                loop {
                    if cancel.load(Ordering::SeqCst) {
                        break;
                    }
                    if samples > 0 && start.elapsed() >= duration_budget {
                        break;
                    }
                    while Instant::now() < next_deadline {
                        if cancel.load(Ordering::SeqCst) {
                            break;
                        }
                        let rem = next_deadline.saturating_duration_since(Instant::now());
                        thread::sleep(rem.min(Duration::from_millis(10)));
                    }
                    if cancel.load(Ordering::SeqCst) {
                        break;
                    }
                    let t_ms = start.elapsed().as_millis() as u64;
                    if let Some(prev) = prev_t_ms {
                        let dt = t_ms.saturating_sub(prev);
                        let dt_f = dt as f64;
                        sum_dt_ms += dt_f;
                        if dt_f > max_period_ms_f {
                            max_period_ms_f = dt_f;
                        }
                        if dt_f > (period_ms as f64) * 1.5 {
                            let missed = ((dt as f64 / period_ms as f64).floor() as u64).saturating_sub(1);
                            missed_period_estimate += missed;
                        }
                    }
                    if first_t_ms.is_none() {
                        first_t_ms = Some(t_ms);
                    }
                    prev_t_ms = Some(t_ms);
                    last_t_ms = t_ms;

                    if let Some(h) = &hook {
                        h(samples as u64, &backend_arc);
                    }

                    let mut row_vals: Vec<String> = Vec::with_capacity(specs.len());
                    let mut fatal: Option<ErrorInfo> = None;
                    for (idx, spec) in specs.iter().enumerate() {
                        let res = lock_backend(&backend_arc).read_memory(spec.address, spec.byte_size);
                        match res {
                            Ok(bytes) => {
                                if let Some(text) = ep_target::decode_sample_scalar(spec.type_kind, &bytes) {
                                    if let Ok(v) = text.parse::<f64>() {
                                        let a = &mut accums[idx];
                                        if a.count == 0 {
                                            a.min = v;
                                            a.max = v;
                                            a.first = v;
                                        } else {
                                            if v < a.min {
                                                a.min = v;
                                            }
                                            if v > a.max {
                                                a.max = v;
                                            }
                                        }
                                        a.max = if v > a.max { v } else { a.max };
                                        a.sum += v;
                                        a.last = v;
                                        a.count += 1;
                                    }
                                    row_vals.push(text);
                                } else {
                                    row_vals.push("ERR".to_owned());
                                    read_error_count += 1;
                                }
                            }
                            Err(err) => {
                                if err.code == codes::TARGET_RUNNING
                                    || err.code == codes::UNSUPPORTED_CAPABILITY
                                {
                                    fatal = Some(ErrorInfo::new(
                                        codes::UNSUPPORTED_CAPABILITY,
                                        ErrorCategory::Probe,
                                        format!(
                                            "后端不支持在目标运行期间读取内存（绝不静默 halt 干扰目标）：{}。请先 halt 或改用支持运行时读内存的探针",
                                            err.message
                                        ),
                                    ));
                                    break;
                                }
                                row_vals.push("ERR".to_owned());
                                read_error_count += 1;
                            }
                        }
                    }
                    if let Some(err) = fatal {
                        let _ = writer.flush();
                        finish_task_failed(&status, &done, err);
                        return;
                    }

                    let mut row_nums: Vec<Value> = Vec::with_capacity(row_vals.len() + 2);
                    row_nums.push(json!(samples));
                    row_nums.push(json!(t_ms));
                    for v in &row_vals {
                        row_nums.push(match v.parse::<f64>() {
                            Ok(n) if n.is_finite() => json!(n),
                            _ => Value::Null,
                        });
                    }
                    batch_rows.push(Value::Array(row_nums));

                    let mut line = format!("{samples},{t_ms}");
                    for v in &row_vals {
                        line.push(',');
                        line.push_str(v);
                    }
                    line.push('\n');
                    if writer.write_all(line.as_bytes()).is_err() {
                        finish_task_failed(&status, &done, ErrorInfo::internal("写入 CSV 数据行失败"));
                        return;
                    }
                    samples += 1;
                    if samples % 10 == 0 || last_batch_at.elapsed() >= Duration::from_millis(200) {
                        let _ = writer.flush();
                        if !batch_rows.is_empty() {
                            sample_event_bus.publish(json!({
                                "type": "sample_progress",
                                "task_id": task_id_th,
                                "session_id": sample_session_id,
                                "samples": samples,
                                "batch": std::mem::take(&mut batch_rows),
                                "symbols": col_names,
                                "done": false,
                            }));
                        }
                        last_batch_at = Instant::now();
                    }
                    {
                        let mut st = status.lock().unwrap_or_else(|p| p.into_inner());
                        st.elapsed_ms = start.elapsed().as_millis() as u64;
                        st.samples = samples as u64;
                    }

                    if samples >= max_samples {
                        limit_reached = true;
                        break;
                    }
                    next_deadline += period;
                    if duration_secs > 0 && next_deadline.duration_since(start) > duration_budget {
                        // Allow loop top to break cleanly once budget elapsed.
                    }
                }

                let _ = writer.flush();
                if !batch_rows.is_empty() {
                    sample_event_bus.publish(json!({
                        "type": "sample_progress",
                        "task_id": task_id_th,
                        "session_id": sample_session_id,
                        "samples": samples,
                        "batch": batch_rows,
                        "symbols": col_names,
                        "done": false,
                    }));
                }
                drop(writer);
                let cancelled = cancel.load(Ordering::SeqCst);
                let dur_ms = start.elapsed().as_millis() as u64;
                let actual_mean_period_ms = if samples > 1 {
                    sum_dt_ms / (samples - 1) as f64
                } else {
                    0.0
                };
                let mut stats = BTreeMap::new();
                for (idx, name) in col_names.iter().enumerate() {
                    let a = accums[idx];
                    if a.count > 0 {
                        stats.insert(
                            name.clone(),
                            SampleColumnStats {
                                count: a.count,
                                min: a.min,
                                max: a.max,
                                mean: a.sum / a.count as f64,
                                first: a.first,
                                last: a.last,
                            },
                        );
                    } else {
                        stats.insert(
                            name.clone(),
                            SampleColumnStats {
                                count: 0,
                                min: 0.0,
                                max: 0.0,
                                mean: 0.0,
                                first: 0.0,
                                last: 0.0,
                            },
                        );
                    }
                }

                let mut warnings = vec![
                    "采样在目标运行期间连续进行，样本来自不同时刻（非同一 stop_id 快照）；CSV 每行含实际时间戳 t_ms".to_owned(),
                ];
                if fake {
                    warnings.push(FAKE_WARNING.to_owned());
                }
                if read_error_count > 0 {
                    warnings.push(format!(
                        "采样期间有 {read_error_count} 个字段读取失败，CSV 中记为 ERR（未用 0 冒充），统计仅基于成功读取的样本"
                    ));
                }
                if missed_period_estimate > 0 || max_period_ms_f > (period_ms as f64) * 1.5 {
                    warnings.push(format!(
                        "采样存在周期抖动/丢点：max_period_ms={max_period_ms_f:.1}，估计错过周期约 {missed_period_estimate} 次（受探针/GDB RSP 往返延迟影响）"
                    ));
                }
                if limit_reached {
                    warnings.push(format!("达到 --max-samples 上限 {max_samples}，采样提前结束（limit_reached=true）"));
                }

                let run_state_at_end = lock_backend(&backend_arc).run_state();
                let file_str = file_path.to_string_lossy().into_owned();
                let evidence = build_simple_evidence(
                    &backend_arc,
                    &session_id,
                    backend_kind,
                    &backend_name,
                    probe_serial,
                    &target_part,
                    &format!("{} (sample live_memory_read)", backend_kind.as_str()),
                    &warnings,
                    json!({
                        "mode": "live_memory_read",
                        "file": file_str,
                        "samples": samples,
                        "stop_id_at_end": lock_backend(&backend_arc).current_stop_id(),
                        "run_state_at_end": run_state_at_end,
                    }),
                );
                match evidence {
                    Ok(ev) => {
                        let summary = SampleSummaryReport {
                            task_id: task_id_th,
                            session_id,
                            file: file_str,
                            samples,
                            duration_ms: dur_ms.max(last_t_ms),
                            requested_period_ms: period_ms,
                            actual_mean_period_ms,
                            max_period_ms: max_period_ms_f,
                            missed_period_estimate,
                            read_error_count,
                            limit_reached,
                            cancelled,
                            symbols: symbols_meta,
                            stats,
                            run_state_at_end,
                            warnings,
                            evidence: ev,
                        };
                        let val = serde_json::to_value(&summary).ok();
                        if let Some(mut v) = val.clone() {
                            if let Some(obj) = v.as_object_mut() {
                                obj.insert("type".to_owned(), json!("sample_done"));
                                obj.insert("done".to_owned(), json!(true));
                                obj.insert("summary".to_owned(), serde_json::to_value(&summary).unwrap_or(Value::Null));
                            }
                            sample_event_bus.publish(v);
                        }
                        if let Some(summary_val) = val.clone() {
                            let mut cache = samples_cache.lock().unwrap_or_else(|p| p.into_inner());
                            cache.retain(|existing| {
                                existing.get("task_id").and_then(Value::as_str)
                                    != Some(summary.task_id.as_str())
                            });
                            cache.push_back(summary_val);
                            while cache.len() > 20 {
                                cache.pop_front();
                            }
                        }
                        let mut st = status.lock().unwrap_or_else(|p| p.into_inner());
                        st.state = if cancelled { "cancelled" } else { "completed" }.to_owned();
                        st.elapsed_ms = summary.duration_ms;
                        st.samples = samples as u64;
                        st.limit_reached = limit_reached;
                        st.result = val;
                        let _ = first_t_ms;
                    }
                    Err(err) => {
                        finish_task_failed(&status, &done, err);
                        return;
                    }
                }
                notify_done(&done);
            })
            .map_err(|err| ErrorInfo::internal(format!("启动 sample 后台线程失败：{err}")))?;

        self.task_status(&task_id)
    }
}

fn finish_task_failed(
    status: &Arc<Mutex<TaskStatusReport>>,
    done: &Arc<(Mutex<bool>, Condvar)>,
    err: ErrorInfo,
) {
    {
        let mut st = status.lock().unwrap_or_else(|p| p.into_inner());
        st.state = "failed".to_owned();
        st.error = Some(err);
    }
    notify_done(done);
}

/// Wait for a background task to finish (or `timeout`) WITHOUT holding the
/// `Daemon` mutex. Returns latest status snapshot.
pub fn wait_task_status(
    tasks: &SharedTaskMap,
    task_id: &str,
    timeout: Duration,
) -> Result<TaskStatusReport, ErrorInfo> {
    let (done_pair, status_arc) = {
        let map = tasks.lock().unwrap_or_else(|p| p.into_inner());
        let h = map
            .get(task_id)
            .ok_or_else(|| ErrorInfo::invalid_argument(format!("任务 `{task_id}` 不存在")))?;
        (h.done.clone(), h.status.clone())
    };
    let (lock, cvar) = &*done_pair;
    let mut finished = lock.lock().unwrap_or_else(|p| p.into_inner());
    if !*finished {
        let (guard, _) = cvar
            .wait_timeout(finished, timeout)
            .unwrap_or_else(|p| p.into_inner());
        finished = guard;
        drop(finished);
    }
    let cloned = status_arc.lock().unwrap_or_else(|p| p.into_inner()).clone();
    Ok(cloned)
}

impl crate::daemon::Daemon {
    /// SWO capability gate: rejects with structured UNSUPPORTED_CAPABILITY (exit 2)
    /// whenever backend capability `swo_itm` is false; never returns empty success.
    pub fn read_swo(
        &mut self,
        backend_kind: BackendKind,
        opts: &crate::daemon::CallOptions,
    ) -> Result<Value, ErrorInfo> {
        timeout_guard(opts, "read_swo")?;
        let session_id = self.resolve_session(backend_kind, opts)?;
        let record = self.session(&session_id)?;
        let caps = lock_backend(&record.backend).capabilities();
        if !caps.trace.swo_itm {
            return Err(ErrorInfo::swo_unsupported());
        }
        // Even if a custom backend declared swo_itm=true, the GDB Server path has
        // no SWO data transport wired in P0; never pretend success.
        Err(ErrorInfo::swo_unsupported())
    }
}

/// Decide whether a `serial write` result is backed by simulated hardware data:
/// true only when the serial transport itself is a host mock OR the bound debug
/// session uses FakeBackend (which simulates the target). Real J-Link/probe-rs
/// sessions writing through OS `serialport` are never marked as FakeBackend data.
pub(crate) fn serial_write_uses_fake_data(
    transport_is_mock: bool,
    session_backend_kind: Option<BackendKind>,
) -> bool {
    transport_is_mock || session_backend_kind == Some(BackendKind::Fake)
}

#[cfg(test)]
mod serial_write_fake_warning_tests {
    use super::{serial_write_uses_fake_data, FAKE_WARNING};
    use crate::serial::{MockSerialTransport, NativeSerialTransport, SerialTransport};
    use ep_core::BackendKind;

    #[test]
    fn fake_warning_added_only_for_mock_transport_or_fake_session() {
        let native: &dyn SerialTransport = &NativeSerialTransport::new();
        let mock: &dyn SerialTransport = &MockSerialTransport::new();
        assert!(!native.is_mock());
        assert!(mock.is_mock());

        assert!(!serial_write_uses_fake_data(
            native.is_mock(),
            Some(BackendKind::JLinkGdbServer)
        ));
        assert!(!serial_write_uses_fake_data(
            native.is_mock(),
            Some(BackendKind::ProbeRs)
        ));
        assert!(!serial_write_uses_fake_data(native.is_mock(), None));
        assert!(serial_write_uses_fake_data(
            native.is_mock(),
            Some(BackendKind::Fake)
        ));
        assert!(serial_write_uses_fake_data(
            mock.is_mock(),
            Some(BackendKind::JLinkGdbServer)
        ));
        assert!(FAKE_WARNING.contains("FakeBackend"));
    }
}
