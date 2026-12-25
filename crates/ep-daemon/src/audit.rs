//! Lightweight JSONL operation audit log for the resident daemon (M4).
//!
//! - Records every RPC request outcome (including safety-gate rejections).
//! - Appends one UTF-8 JSON line per record, serialized by a Mutex, with simple
//!   single-rotation to `audit.jsonl.1` when `audit.jsonl` exceeds 10 MiB.
//! - Audit open/write failures never fail debug commands: a warning is emitted
//!   once to stderr and surfaced in `audit list` `warnings`.
//! - Directory resolution order: explicit `--audit-dir` > `EMBEDPILOT_AUDIT_DIR`
//!   > `%LOCALAPPDATA%\EmbedPilot\audit` (or OS local data dir `EmbedPilot/audit`).

use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use ep_core::{ExitCode, SafetyLevel};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub const AUDIT_ENV_DIR: &str = "EMBEDPILOT_AUDIT_DIR";
pub const AUDIT_FILE_NAME: &str = "audit.jsonl";
pub const AUDIT_MAX_BYTES: u64 = 10 * 1024 * 1024;
pub const DEFAULT_AUDIT_LIMIT: usize = 50;
pub const MAX_AUDIT_LIMIT: usize = 1000;

/// Resolve the effective audit directory from explicit override, env or OS data dir.
pub fn resolve_audit_dir(explicit: Option<&Path>) -> PathBuf {
    if let Some(p) = explicit {
        return p.to_path_buf();
    }
    if let Ok(val) = std::env::var(AUDIT_ENV_DIR) {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    #[cfg(windows)]
    {
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            if !local.trim().is_empty() {
                return PathBuf::from(local).join("EmbedPilot").join("audit");
            }
        }
        std::env::temp_dir().join("EmbedPilot").join("audit")
    }
    #[cfg(target_os = "macos")]
    {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home)
                .join("Library")
                .join("Application Support")
                .join("EmbedPilot")
                .join("audit");
        }
        std::env::temp_dir().join("EmbedPilot").join("audit")
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
            if !xdg.trim().is_empty() {
                return PathBuf::from(xdg).join("EmbedPilot").join("audit");
            }
        }
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home)
                .join(".local")
                .join("share")
                .join("EmbedPilot")
                .join("audit");
        }
        std::env::temp_dir().join("EmbedPilot").join("audit")
    }
}

/// One audit log entry appended to `audit.jsonl`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AuditEntry {
    /// ISO-8601 / RFC3339 UTC timestamp (e.g. `2026-12-24T15:00:00.123Z`).
    pub ts: String,
    /// Unix epoch milliseconds (matches `ts`).
    pub ts_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_id: Option<u64>,
    pub session_id: String,
    pub method: String,
    pub safety_level: SafetyLevel,
    pub confirmed: bool,
    pub confirm_flash: bool,
    #[serde(default)]
    pub confirm_chip_erase: bool,
    pub args_summary: Value,
    pub outcome: String,
    pub exit_code: i32,
    pub duration_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub probe_serial: Option<String>,
    pub backend: String,
}

/// Result of `audit list` RPC / CLI.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AuditListReport {
    pub audit_dir: String,
    pub file: String,
    pub count: usize,
    pub entries: Vec<AuditEntry>,
    pub warnings: Vec<String>,
}

struct AuditInner {
    file: fs::File,
    size_bytes: u64,
}

/// Thread-safe JSONL appender owned by `Daemon` (or `ServerState`).
pub struct AuditLogger {
    dir: PathBuf,
    inner: Mutex<AuditState>,
    event_bus: std::sync::RwLock<Option<crate::event_bus::EventBus>>,
}

struct AuditState {
    file: Option<AuditInner>,
    warned: bool,
    warnings: Vec<String>,
}

impl AuditLogger {
    pub fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            inner: Mutex::new(AuditState {
                file: None,
                warned: false,
                warnings: Vec::new(),
            }),
            event_bus: std::sync::RwLock::new(None),
        }
    }

    pub fn set_event_bus(&self, bus: crate::event_bus::EventBus) {
        if let Ok(mut guard) = self.event_bus.write() {
            *guard = Some(bus);
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn file_path(&self) -> PathBuf {
        self.dir.join(AUDIT_FILE_NAME)
    }

    pub fn record(&self, entry: &AuditEntry) {
        let line = match serde_json::to_string(entry) {
            Ok(mut s) => {
                s.push('\n');
                s.into_bytes()
            }
            Err(err) => {
                self.note_warning_once(format!("审计 JSON 序列化失败：{err}"));
                return;
            }
        };
        let write_ok = {
            let mut state = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.file.is_none() {
                if let Err(err) = Self::open_file(&self.dir, &mut state) {
                    Self::warn_once_locked(
                        &mut state,
                        format!("无法打开审计文件 {}：{err}", self.file_path().display()),
                    );
                    false
                } else {
                    self.write_line_locked(&mut state, &line)
                }
            } else {
                self.write_line_locked(&mut state, &line)
            }
        };
        if write_ok {
            if let Ok(guard) = self.event_bus.read() {
                if let Some(bus) = guard.as_ref() {
                    if let Ok(mut val) = serde_json::to_value(entry) {
                        if let Some(obj) = val.as_object_mut() {
                            obj.insert("type".to_owned(), json!("audit"));
                            if let Some(entry_obj) = serde_json::to_value(entry)
                                .ok()
                                .and_then(|v| v.as_object().cloned())
                            {
                                obj.insert("entry".to_owned(), Value::Object(entry_obj));
                            }
                        }
                        bus.publish(val);
                    }
                }
            }
        }
    }

    fn write_line_locked(&self, state: &mut AuditState, line: &[u8]) -> bool {
        if let Some(cur) = state.file.as_mut() {
            if cur.size_bytes.saturating_add(line.len() as u64) > AUDIT_MAX_BYTES {
                Self::rotate_locked(&self.dir, state);
            }
            if let Some(cur) = state.file.as_mut() {
                if cur
                    .file
                    .write_all(line)
                    .and_then(|_| cur.file.flush())
                    .is_err()
                {
                    let err_text =
                        "写入审计日志失败（可能磁盘已满）；后续调试命令不受影响".to_owned();
                    Self::warn_once_locked(state, err_text);
                    state.file = None;
                    return false;
                }
                cur.size_bytes = cur.size_bytes.saturating_add(line.len() as u64);
            }
        }
        true
    }

    fn open_file(dir: &Path, state: &mut AuditState) -> std::io::Result<()> {
        fs::create_dir_all(dir)?;
        let path = dir.join(AUDIT_FILE_NAME);
        let meta = fs::metadata(&path).ok();
        let size = meta.map(|m| m.len()).unwrap_or(0);
        if size > AUDIT_MAX_BYTES {
            Self::rotate_locked(dir, state);
            if let Some(cur) = state.file.take() {
                drop(cur.file);
            }
        }
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        state.file = Some(AuditInner {
            file,
            size_bytes: size.min(AUDIT_MAX_BYTES),
        });
        Ok(())
    }

    fn rotate_locked(dir: &Path, state: &mut AuditState) {
        state.file = None;
        let path = dir.join(AUDIT_FILE_NAME);
        let rotated = dir.join(format!("{AUDIT_FILE_NAME}.1"));
        let _ = fs::remove_file(&rotated);
        let _ = fs::rename(&path, &rotated);
        if let Ok(file) = OpenOptions::new().create(true).append(true).open(&path) {
            state.file = Some(AuditInner {
                file,
                size_bytes: 0,
            });
        }
    }

    fn note_warning_once(&self, message: String) {
        let mut state = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Self::warn_once_locked(&mut state, message);
    }

    fn warn_once_locked(state: &mut AuditState, message: String) {
        if !state.warned {
            state.warned = true;
            eprintln!("embedpilot daemon warning: {message}");
            state.warnings.push(message);
        }
    }

    pub fn warnings(&self) -> Vec<String> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .warnings
            .clone()
    }
}

/// Read the last `limit` matching audit entries from `audit.jsonl` (newest last,
/// i.e. chronological order within the returned page). Missing/empty file
/// returns `count=0, entries=[]` without error.
pub fn read_audit_list(
    dir: &Path,
    session_filter: Option<&str>,
    limit: usize,
    level_filter: Option<SafetyLevel>,
) -> Result<AuditListReport, ep_core::ErrorInfo> {
    let limit = if limit == 0 {
        DEFAULT_AUDIT_LIMIT
    } else {
        limit.min(MAX_AUDIT_LIMIT)
    };
    let file_path = dir.join(AUDIT_FILE_NAME);
    let mut warnings = Vec::new();

    let bytes = match fs::read(&file_path) {
        Ok(b) => b,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(AuditListReport {
                audit_dir: dir.display().to_string(),
                file: file_path.display().to_string(),
                count: 0,
                entries: Vec::new(),
                warnings,
            });
        }
        Err(err) => {
            warnings.push(format!("读取审计文件失败：{err}"));
            return Ok(AuditListReport {
                audit_dir: dir.display().to_string(),
                file: file_path.display().to_string(),
                count: 0,
                entries: Vec::new(),
                warnings,
            });
        }
    };

    // Collect matching lines with a bounded ring buffer of `limit` entries.
    let mut ring: VecDeque<AuditEntry> = VecDeque::new();
    for line in bytes.split(|b| *b == b'\n').rev() {
        if ring.len() >= limit {
            break;
        }
        if line.iter().all(|b| b.is_ascii_whitespace()) {
            continue;
        }
        let Ok(entry) = serde_json::from_slice::<AuditEntry>(line) else {
            continue;
        };
        if let Some(sid) = session_filter {
            if !sid.is_empty() && entry.session_id != sid {
                continue;
            }
        }
        if let Some(lvl) = level_filter {
            if entry.safety_level != lvl {
                continue;
            }
        }
        ring.push_front(entry);
    }

    let entries: Vec<AuditEntry> = ring.into_iter().collect();
    Ok(AuditListReport {
        audit_dir: dir.display().to_string(),
        file: file_path.display().to_string(),
        count: entries.len(),
        entries,
        warnings,
    })
}

/// Parse optional `--safety-level` (`L0`..`L4`, case-insensitive).
pub fn parse_safety_level(raw: &str) -> Result<SafetyLevel, ep_core::ErrorInfo> {
    match raw.trim().to_ascii_uppercase().as_str() {
        "L0" => Ok(SafetyLevel::L0),
        "L1" => Ok(SafetyLevel::L1),
        "L2" => Ok(SafetyLevel::L2),
        "L3" => Ok(SafetyLevel::L3),
        "L4" => Ok(SafetyLevel::L4),
        other => Err(ep_core::ErrorInfo::invalid_argument(format!(
            "无效 --safety-level `{other}`（仅支持 L0 | L1 | L2 | L3 | L4）"
        ))),
    }
}

/// Build compact `args_summary` (never includes full payload hex; only lengths
/// and at most 16-byte hex prefix).
pub fn summarize_args(method: &str, params: &Value) -> Value {
    let mut summary = serde_json::Map::new();
    if let Some(obj) = params.as_object() {
        for (key, val) in obj {
            if key == "opts" {
                if let Some(opts) = val.as_object() {
                    for (ok, ov) in opts {
                        if matches!(
                            ok.as_str(),
                            "session" | "probe" | "target" | "attach_only" | "elf" | "svd"
                        ) {
                            if !ov.is_null() {
                                summary.insert(ok.clone(), ov.clone());
                            }
                        } else if ok == "dry_run" && ov == &Value::Bool(true) {
                            summary.insert(ok.clone(), ov.clone());
                        }
                    }
                }
                continue;
            }
            match key.as_str() {
                "data" if method == "write_mem" => {
                    if let Some(arr) = val.as_array() {
                        summary.insert("data_len".to_owned(), json!(arr.len()));
                        let prefix_hex: String = arr
                            .iter()
                            .take(16)
                            .filter_map(Value::as_u64)
                            .map(|b| format!("{:02x}", b & 0xFF))
                            .collect();
                        summary.insert("data_prefix_hex".to_owned(), json!(prefix_hex));
                    }
                }
                "serial" => {
                    if let Some(so) = val.as_object() {
                        for k in ["port", "baud", "duration", "hex", "capture_ms"] {
                            if let Some(v) = so.get(k) {
                                if !v.is_null() {
                                    summary.insert(k.to_owned(), v.clone());
                                }
                            }
                        }
                        if let Some(s) = so.get("data").and_then(Value::as_str) {
                            summary.insert("data_bytes_or_chars".to_owned(), json!(s.len()));
                        }
                    }
                }
                "rtt" => {
                    if let Some(ro) = val.as_object() {
                        for k in ["channel", "max_bytes", "duration", "format", "cb_address"] {
                            if let Some(v) = ro.get(k) {
                                if !v.is_null() {
                                    summary.insert(k.to_owned(), v.clone());
                                }
                            }
                        }
                        if let Some(pat) = ro.get("regex").and_then(Value::as_str) {
                            summary.insert("has_regex".to_owned(), json!(!pat.is_empty()));
                        }
                    }
                }
                "rtt_write" => {
                    if let Some(ro) = val.as_object() {
                        for k in ["channel", "read_ms", "read_channel", "cb_address"] {
                            if let Some(v) = ro.get(k) {
                                if !v.is_null() {
                                    summary.insert(k.to_owned(), v.clone());
                                }
                            }
                        }
                        if let Some(s) = ro.get("data").and_then(Value::as_str) {
                            summary.insert("data_len".to_owned(), json!(s.len()));
                        } else if let Some(h) = ro.get("hex").and_then(Value::as_str) {
                            summary.insert("data_len".to_owned(), json!(h.trim().len() / 2));
                        }
                    }
                }
                "sample" => {
                    if let Some(smo) = val.as_object() {
                        if let Some(arr) = smo.get("symbols").and_then(Value::as_array) {
                            summary.insert("symbols".to_owned(), json!(arr));
                            summary.insert("symbol_count".to_owned(), json!(arr.len()));
                        }
                        for k in ["duration", "period_ms"] {
                            if let Some(v) = smo.get(k) {
                                if !v.is_null() {
                                    summary.insert(k.to_owned(), v.clone());
                                }
                            }
                        }
                    }
                }
                "file" | "peripheral" | "register" | "name" | "command" | "action" | "task_id"
                | "timeout_ms" => {
                    summary.insert(key.clone(), val.clone());
                }
                _ if val.is_number() || val.is_boolean() => {
                    summary.insert(key.clone(), val.clone());
                }
                _ => {}
            }
        }
        if method == "flash" {
            if let Some(file) = params.get("file").and_then(Value::as_str) {
                if let Some(name) = Path::new(file).file_name().and_then(|s| s.to_str()) {
                    summary.insert("file_name".to_owned(), json!(name));
                }
            }
        }
    }
    Value::Object(summary)
}

/// Classify an RPC method (+ params) into a `SafetyLevel` for audit records.
pub fn classify_rpc_safety(method: &str, params: &Value) -> SafetyLevel {
    // `rtos_tasks` / `core_dump` are L0 reads by default, but requesting `--halt`
    // performs an L1 target halt state transition that must show up in audit.
    if matches!(method, "rtos_tasks" | "core_dump") {
        let wants_halt = params
            .get("halt")
            .and_then(Value::as_bool)
            .or_else(|| {
                params
                    .get("core")
                    .and_then(|c| c.get("halt"))
                    .and_then(Value::as_bool)
            })
            .unwrap_or(false);
        return if wants_halt {
            SafetyLevel::L1
        } else {
            SafetyLevel::L0
        };
    }
    match method {
        "halt" | "run" | "step" | "reset" | "connect" | "disconnect" | "break_set"
        | "break_clear" | "shutdown" | "daemon_stop" | "daemon_start" | "rtt_stop"
        | "serial_stop" | "sample_stop" => SafetyLevel::L1,
        "write_mem" | "serial_write" | "rtt_write" => SafetyLevel::L2,
        "flash" | "erase" => SafetyLevel::L3,
        _ => SafetyLevel::L0,
    }
}

pub fn exit_code_for_outcome(outcome: &std::result::Result<Value, ep_core::ErrorInfo>) -> i32 {
    match outcome {
        Ok(_) => ExitCode::Success.as_i32(),
        Err(err) => err.exit_code().as_i32(),
    }
}
