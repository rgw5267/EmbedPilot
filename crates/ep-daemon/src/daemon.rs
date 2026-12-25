//! Resident daemon core service.
//!
//! In M1 the daemon owns long-lived state across CLI invocations:
//! - sessions keyed by [`SessionId`] (including their connected backends and `stop_id`)
//! - single-owner per-probe leases with TTL renewal and explicit release
//! - the safety gate applied before every mutating or persistent operation
//! - evidence construction (inline <= 8 KiB vs artifact reference)
//! - host environment inspection for `doctor`
//!
//! The IPC server in [`crate::ipc`] drives this struct behind a mutex so
//! concurrent clients cannot race probe leases or sessions.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ep_core::{
    codes, BackendInfo, BackendKind, ErrorCategory, ErrorInfo, Evidence, EvidenceData,
    FaultRegisters, SessionId, StopId, StopReason, TargetInfo, TargetRunState,
};
use ep_probe::fake::{FaultScenario, HardFaultMode};
use ep_probe::routing::split_selector;
use ep_probe::{
    resolve_effective_backend, BackendRegistry, FakeBackend, FirmwareFormat, FlashProgramRequest,
    ProbeBackend, ProbeEnumerator, ProbeSelector, RealProbeEnumerator,
};
use ep_safety::{Action, SafetyClassifier, SafetyDecision, SafetyPolicy};
use ep_target::{
    decode_register, find_peripheral, find_register, load_elf_file, load_svd_file,
    resolve_svd_path, FaultDiagnosisInput, LoadedElf, SvdDevice, VariableReadContext,
    DEFAULT_VAR_DEPTH, MAX_VAR_DEPTH,
};
use serde_json::json;

use crate::artifact::ArtifactStore;
use crate::environment::{collect_environment, safety_policy_summary};
use crate::lease::{LeaseTable, ProbeLease};
use crate::reports::{
    BreakpointListReport, CheckStatus, ClearBreakpointReport, ConnectReport, DiagnoseReport,
    DisconnectReport, DoctorCheck, DoctorReport, EnvironmentReport, EraseReport, FaultSummary,
    FlashReport, PeriphReadReport, PeriphRegisterValue, PlanReport, ReadMemoryReport,
    SafetyPolicySummary, SetBreakpointReport, StateReport, SymbolReport, TargetControlReport,
    WriteMemoryReport,
};

/// Reads up to this many bytes are returned inline as hex in `--json`.
/// Larger reads are written to an artifact file and returned as a reference.
pub const INLINE_READ_MAX_BYTES: usize = 256;

const FAKE_WARNING: &str = "FakeBackend 模拟数据，非真实硬件读数";

/// Per-call options passed from the CLI / IPC layer to the daemon.
#[derive(Debug, Clone)]
pub struct CallOptions {
    /// Command timeout budget.
    pub timeout: Duration,
    /// Explicit session id (`--session` / `EMBEDPILOT_SESSION`).
    pub session: Option<SessionId>,
    /// Probe serial or selector (`--probe <serial|prefix:serial>`).
    pub probe: Option<String>,
    /// Optional target part override (`--target GD32F303VE`).
    pub target: Option<String>,
    /// Attach-only mode (`--attach-only`): no reset / no flash erase on connect.
    pub attach_only: bool,
    /// Explicit SWD clock speed (kHz) for initial connect negotiation (`--speed`).
    pub speed_khz: Option<u32>,
    /// Explicit OpenOCD target cfg (`--openocd-target-cfg`).
    pub openocd_target_cfg: Option<String>,
    /// Explicit M1 confirmation for L2 runtime writes (`--confirm`).
    pub confirm: bool,
    /// Explicit anti-mistake confirmation for L3 flash erase/program (`--confirm-flash`).
    pub confirm_flash: bool,
    /// Extra independent confirmation required for chip erase (`--confirm-chip-erase`).
    pub confirm_chip_erase: bool,
    /// `doctor --probe-open`: run a bounded one-shot GDB Server startup probe.
    pub probe_open: bool,
    /// Optional ELF/AXF/OUT firmware path for symbols/DWARF/flash comparison.
    pub elf: Option<String>,
    /// Optional CMSIS-SVD path.
    pub svd: Option<String>,
    /// Variable expansion depth (default 3, max 5).
    pub depth: Option<u8>,
    /// Explicit dry-run flag for commands executed via daemon (`serial write --dry-run`).
    pub dry_run: bool,
}

impl Default for CallOptions {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(30),
            session: None,
            probe: None,
            target: None,
            attach_only: false,
            speed_khz: None,
            openocd_target_cfg: None,
            confirm: false,
            confirm_flash: false,
            confirm_chip_erase: false,
            probe_open: false,
            elf: None,
            svd: None,
            depth: None,
            dry_run: false,
        }
    }
}

impl CallOptions {
    pub fn speed_khz(mut self, speed_khz: Option<u32>) -> Self {
        self.speed_khz = speed_khz;
        self
    }

    #[must_use]
    pub fn openocd_target_cfg(mut self, cfg: Option<String>) -> Self {
        self.openocd_target_cfg = cfg;
        self
    }

    pub fn with_timeout_secs(timeout_secs: u64) -> Self {
        Self {
            timeout: Duration::from_secs(timeout_secs),
            ..Self::default()
        }
    }

    #[must_use]
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    #[must_use]
    pub fn session(mut self, session: Option<SessionId>) -> Self {
        self.session = session;
        self
    }

    #[must_use]
    pub fn probe(mut self, probe: Option<String>) -> Self {
        self.probe = probe;
        self
    }

    #[must_use]
    pub fn target(mut self, target: Option<String>) -> Self {
        self.target = target;
        self
    }

    #[must_use]
    pub fn attach_only(mut self, attach_only: bool) -> Self {
        self.attach_only = attach_only;
        self
    }

    #[must_use]
    pub fn confirm(mut self, confirm: bool) -> Self {
        self.confirm = confirm;
        self
    }

    #[must_use]
    pub fn confirm_flash(mut self, confirm_flash: bool) -> Self {
        self.confirm_flash = confirm_flash;
        self
    }

    #[must_use]
    pub fn confirm_chip_erase(mut self, confirm_chip_erase: bool) -> Self {
        self.confirm_chip_erase = confirm_chip_erase;
        self
    }

    #[must_use]
    pub fn probe_open(mut self, probe_open: bool) -> Self {
        self.probe_open = probe_open;
        self
    }

    #[must_use]
    pub fn elf(mut self, elf: Option<String>) -> Self {
        self.elf = elf;
        self
    }

    #[must_use]
    pub fn svd(mut self, svd: Option<String>) -> Self {
        self.svd = svd;
        self
    }

    #[must_use]
    pub fn depth(mut self, depth: Option<u8>) -> Self {
        self.depth = depth;
        self
    }

    #[must_use]
    pub fn with_dry_run(mut self, dry_run: bool) -> Self {
        self.dry_run = dry_run;
        self
    }
}

pub type SharedBackend = std::sync::Arc<std::sync::Mutex<Box<dyn ProbeBackend>>>;
pub(crate) fn lock_backend(b: &SharedBackend) -> std::sync::MutexGuard<'_, Box<dyn ProbeBackend>> {
    b.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub(crate) fn acquire_session_op_lock(
    locks: &Arc<std::sync::Mutex<HashMap<SessionId, Arc<SessionOpLockInner>>>>,
    session_id: &SessionId,
    timeout: Duration,
) -> Result<SessionOpGuard, ErrorInfo> {
    let entry = {
        let mut map = locks.lock().unwrap_or_else(|p| p.into_inner());
        Arc::clone(map.entry(session_id.clone()).or_insert_with(|| {
            Arc::new(SessionOpLockInner {
                state: std::sync::Mutex::new(false),
                cvar: std::sync::Condvar::new(),
            })
        }))
    };
    let deadline = Instant::now() + timeout;
    let mut locked = entry
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    while *locked {
        let now = Instant::now();
        if now >= deadline {
            return Err(ErrorInfo::new(
                "SESSION_BUSY",
                ErrorCategory::Target,
                format!("会话 {session_id} 正忙（另一客户端正在执行操作），请稍后重试"),
            )
            .retryable(true)
            .next_action("稍后重试或先在网页查看实时事件；不要强杀或断开正在执行的连接"));
        }
        let rem = deadline.saturating_duration_since(now);
        let (guard, res) = entry
            .cvar
            .wait_timeout(locked, rem.min(Duration::from_millis(100)))
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        locked = guard;
        if res.timed_out() && *locked {
            return Err(ErrorInfo::new(
                "SESSION_BUSY",
                ErrorCategory::Target,
                format!("会话 {session_id} 正忙（等待互斥锁超时）"),
            )
            .retryable(true)
            .next_action("会话正忙，AI 可能正在执行命令；请稍后重试"));
        }
    }
    *locked = true;
    drop(locked);
    Ok(SessionOpGuard { inner: entry })
}

pub(crate) fn check_shared_snapshot(
    b: &SharedBackend,
    stop_before: StopId,
    run_before: TargetRunState,
    label: &str,
) -> Result<(), ErrorInfo> {
    let guard = lock_backend(b);
    let stop_after = guard.current_stop_id();
    let run_after = guard.run_state();
    if stop_after != stop_before || run_after != run_before {
        return Err(ErrorInfo::mixed_stop_state(
            stop_before,
            stop_after,
            run_after != run_before,
            &format!("{label} 抓取期间目标状态发生变化"),
        ));
    }
    Ok(())
}

pub(crate) struct SessionRecord {
    pub(crate) session_id: SessionId,
    pub(crate) backend_kind: BackendKind,
    pub(crate) probe_key: String,
    pub(crate) probe_serial: Option<String>,
    pub(crate) backend: SharedBackend,
    pub(crate) target: TargetInfo,
    pub(crate) backend_info: BackendInfo,
    pub(crate) lease_id: String,
    pub(crate) last_stop_reason: Option<StopReason>,
    pub(crate) attach_only: bool,
    pub(crate) extra_warnings: Vec<String>,
    pub(crate) elf_path: Option<PathBuf>,
    pub(crate) elf_cache: Option<Arc<LoadedElf>>,
    pub(crate) svd_path: Option<PathBuf>,
    pub(crate) svd_cache: Option<Arc<SvdDevice>>,
}

impl SessionRecord {
    pub(crate) fn stop_id(&self) -> StopId {
        lock_backend(&self.backend).current_stop_id()
    }

    pub(crate) fn run_state(&self) -> TargetRunState {
        lock_backend(&self.backend).run_state()
    }
}

/// Cached full diagnosis report stored in memory (bounded ring of 20).
#[derive(Debug, Clone)]
pub struct DiagnosisCacheEntry {
    pub id: String,
    pub session_id: SessionId,
    pub created_ms: u64,
    pub report: serde_json::Value,
}

/// Per-session cross-transport operation mutex state (shared by IPC and Web).
#[derive(Debug)]
pub struct SessionOpLockInner {
    state: std::sync::Mutex<bool>,
    cvar: std::sync::Condvar,
}

/// RAII guard that releases the per-session operation lock on drop.
#[derive(Debug)]
pub struct SessionOpGuard {
    inner: Arc<SessionOpLockInner>,
}

impl Drop for SessionOpGuard {
    fn drop(&mut self) {
        let mut locked = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *locked = false;
        self.inner.cvar.notify_all();
    }
}

pub(crate) struct EvidenceMeta {
    pub(crate) session_id: SessionId,
    pub(crate) stop_id: StopId,
    pub(crate) probe_serial: Option<String>,
    pub(crate) target_part: String,
    pub(crate) backend_kind: BackendKind,
    pub(crate) backend_name: String,
    pub(crate) warnings: Vec<String>,
}

/// Core service for EmbedPilot (owned by the resident daemon process).
pub struct Daemon {
    pub(crate) registry: BackendRegistry,
    pub(crate) sessions: HashMap<SessionId, SessionRecord>,
    pub(crate) leases: LeaseTable,
    pub(crate) artifacts: ArtifactStore,
    pub(crate) classifier: SafetyClassifier,
    pub(crate) enumerator: Arc<dyn ProbeEnumerator>,
    pub(crate) serial_transport: Arc<dyn crate::serial::SerialTransport>,
    pub(crate) serial_leases:
        std::sync::Arc<std::sync::Mutex<HashMap<String, crate::SerialLeaseInfo>>>,
    pub(crate) sample_tick_hook: Option<crate::m3_ops::SampleTickHook>,
    pub(crate) serial_clock_hook: Option<std::sync::Arc<dyn Fn(Instant) -> Duration + Send + Sync>>,
    pub(crate) tasks: crate::m3_ops::SharedTaskMap,
    pub(crate) rtt_cb_cache: crate::m3_ops::RttCbSessionCache,
    pub(crate) rtt_cursors: crate::m3_ops::RttCursorSessionMap,
    pub(crate) rtt_channel_locks: crate::m3_ops::RttChannelLockMap,
    pub(crate) rtt_down_locks: crate::m3_ops::RttChannelLockMap,
    pub(crate) recovery: crate::recovery::RecoveryTracker,
    pub(crate) audit: Arc<crate::audit::AuditLogger>,
    pub(crate) event_bus: crate::event_bus::EventBus,
    pub(crate) diagnoses_cache:
        Arc<std::sync::Mutex<std::collections::VecDeque<DiagnosisCacheEntry>>>,
    pub(crate) samples_cache: Arc<std::sync::Mutex<std::collections::VecDeque<serde_json::Value>>>,
    pub(crate) sample_files: Arc<std::sync::Mutex<HashMap<String, PathBuf>>>,
    pub(crate) session_op_locks: Arc<std::sync::Mutex<HashMap<SessionId, Arc<SessionOpLockInner>>>>,
    pub(crate) web_enabled: bool,
    pub(crate) web_port: u16,
}
impl Default for Daemon {
    fn default() -> Self {
        Self::new()
    }
}

impl Daemon {
    /// Default daemon: default registry (fake + probe-rs + jlink-gdb-server +
    /// openocd), default artifact directory, default safety policy, real probe
    /// enumerator.
    pub fn new() -> Self {
        Self::with_components(
            BackendRegistry::default(),
            ArtifactStore::new(ArtifactStore::default_dir()),
            SafetyPolicy::default(),
        )
    }

    pub fn with_artifact_dir(dir: PathBuf) -> Self {
        let audit_dir = crate::audit::resolve_audit_dir(Some(&dir.join("audit")));
        let mut d = Self::with_components(
            BackendRegistry::default(),
            ArtifactStore::new(dir),
            SafetyPolicy::default(),
        );
        d.audit = Arc::new(crate::audit::AuditLogger::new(audit_dir));
        d.audit.set_event_bus(d.event_bus.clone());
        d
    }

    pub fn with_policy(policy: SafetyPolicy) -> Self {
        Self::with_components(
            BackendRegistry::default(),
            ArtifactStore::new(ArtifactStore::default_dir()),
            policy,
        )
    }

    pub fn with_registry(registry: BackendRegistry) -> Self {
        Self::with_components(
            registry,
            ArtifactStore::new(ArtifactStore::default_dir()),
            SafetyPolicy::default(),
        )
    }

    pub fn with_components(
        registry: BackendRegistry,
        artifact_store: ArtifactStore,
        policy: SafetyPolicy,
    ) -> Self {
        let event_bus = crate::event_bus::EventBus::new();
        let audit = Arc::new(crate::audit::AuditLogger::new(
            crate::audit::resolve_audit_dir(default_audit_override().as_deref()),
        ));
        audit.set_event_bus(event_bus.clone());
        Self {
            registry,
            sessions: HashMap::new(),
            leases: LeaseTable::default(),
            artifacts: artifact_store,
            classifier: SafetyClassifier::new(policy),
            enumerator: Arc::new(RealProbeEnumerator),
            serial_transport: Arc::new(crate::serial::NativeSerialTransport::new()),
            serial_leases: std::sync::Arc::new(std::sync::Mutex::new(HashMap::new())),
            sample_tick_hook: None,
            serial_clock_hook: None,
            tasks: std::sync::Arc::new(std::sync::Mutex::new(HashMap::new())),
            rtt_cb_cache: HashMap::new(),
            rtt_cursors: HashMap::new(),
            rtt_channel_locks: HashMap::new(),
            rtt_down_locks: HashMap::new(),
            recovery: crate::recovery::RecoveryTracker::default(),
            audit,
            event_bus,
            diagnoses_cache: Arc::new(std::sync::Mutex::new(
                std::collections::VecDeque::with_capacity(20),
            )),
            samples_cache: Arc::new(std::sync::Mutex::new(
                std::collections::VecDeque::with_capacity(20),
            )),
            sample_files: Arc::new(std::sync::Mutex::new(HashMap::new())),
            session_op_locks: std::sync::Arc::new(std::sync::Mutex::new(HashMap::new())),
            web_enabled: !crate::web::env_flag_enabled_name("EMBEDPILOT_NO_WEB"),
            web_port: std::env::var("EMBEDPILOT_WEB_PORT")
                .ok()
                .and_then(|s| s.trim().parse::<u16>().ok())
                .unwrap_or(0),
        }
    }

    /// Enable or disable the embedded Web GUI server for this daemon instance.
    #[must_use]
    pub fn with_web_enabled(mut self, enabled: bool) -> Self {
        self.web_enabled = enabled;
        self
    }

    /// Set preferred Web TCP port (`0` = OS-assigned ephemeral port).
    #[must_use]
    pub fn with_web_port(mut self, port: u16) -> Self {
        self.web_port = port;
        self
    }

    /// Override the audit log directory (tests / `--audit-dir`).
    #[must_use]
    pub fn with_audit_dir(mut self, dir: PathBuf) -> Self {
        self.audit = Arc::new(crate::audit::AuditLogger::new(dir));
        self.audit.set_event_bus(self.event_bus.clone());
        self
    }

    /// Clone of the daemon event bus handle.
    pub fn event_bus(&self) -> crate::event_bus::EventBus {
        self.event_bus.clone()
    }

    /// Shared handle to per-session cross-transport operation locks.
    pub fn session_op_locks_handle(
        &self,
    ) -> Arc<std::sync::Mutex<HashMap<SessionId, Arc<SessionOpLockInner>>>> {
        Arc::clone(&self.session_op_locks)
    }

    /// Acquire the per-session cross-transport operation lock with a bounded timeout.
    pub fn try_acquire_session_op(
        &self,
        session_id: &SessionId,
        timeout: Duration,
    ) -> Result<SessionOpGuard, ErrorInfo> {
        acquire_session_op_lock(&self.session_op_locks, session_id, timeout)
    }

    /// Shared handle to recent diagnosis reports cache.
    pub fn diagnoses_cache_handle(
        &self,
    ) -> Arc<std::sync::Mutex<std::collections::VecDeque<DiagnosisCacheEntry>>> {
        Arc::clone(&self.diagnoses_cache)
    }

    /// Shared handle to recent sample summaries cache.
    pub fn samples_cache_handle(
        &self,
    ) -> Arc<std::sync::Mutex<std::collections::VecDeque<serde_json::Value>>> {
        Arc::clone(&self.samples_cache)
    }

    /// Shared handle mapping `task_id` -> server-side CSV path.
    pub fn sample_files_handle(&self) -> Arc<std::sync::Mutex<HashMap<String, PathBuf>>> {
        Arc::clone(&self.sample_files)
    }

    /// Shared audit logger handle.
    pub fn audit_logger(&self) -> Arc<crate::audit::AuditLogger> {
        Arc::clone(&self.audit)
    }

    /// Replace the probe enumerator (used by tests to avoid touching real USB).
    #[must_use]
    pub fn with_enumerator(mut self, enumerator: Arc<dyn ProbeEnumerator>) -> Self {
        self.enumerator = enumerator;
        self
    }

    pub fn classifier(&self) -> &SafetyClassifier {
        &self.classifier
    }

    pub fn safety_policy(&self) -> &SafetyPolicy {
        self.classifier.policy()
    }

    pub fn safety_policy_summary(&self) -> SafetyPolicySummary {
        safety_policy_summary(self.classifier.policy())
    }

    pub fn registry(&self) -> &BackendRegistry {
        &self.registry
    }

    pub fn active_sessions(&self) -> Vec<SessionId> {
        let mut ids: Vec<SessionId> = self.sessions.keys().cloned().collect();
        ids.sort();
        ids
    }

    pub fn active_leases(&self) -> Vec<ProbeLease> {
        self.leases.list_active()
    }

    /// Disconnect all sessions and drop leases (daemon shutdown cleanup).
    pub fn shutdown(&mut self) {
        self.cancel_all_tasks();
        for (_, record) in self.sessions.drain() {
            let _ = lock_backend(&record.backend).disconnect();
        }
        self.serial_leases
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
        self.leases.clear();
        self.event_bus.publish(
            serde_json::json!({"type": "session", "action": "daemon_shutdown", "connected": false}),
        );
        self.event_bus.close_all();
    }

    /// Emit a `session` summary event for a known session (if present).
    pub(crate) fn publish_session_event(&self, session_id: &SessionId, action: &str) {
        let Some(rec) = self.sessions.get(session_id) else {
            return;
        };
        let (stop_id, run_state, caps) = {
            let g = lock_backend(&rec.backend);
            (g.current_stop_id(), g.run_state(), g.capabilities())
        };
        let connected = true;
        let lease = self.leases.holder(&rec.probe_key).cloned();
        self.event_bus.publish(json!({
            "type": "session",
            "action": action,
            "session_id": rec.session_id,
            "probe_serial": rec.probe_serial,
            "backend": rec.backend_kind.as_str(),
            "run_state": run_state,
            "stop_id": stop_id,
            "connected": connected,
            "swo_itm": caps.trace.swo_itm,
            "lease": lease,
        }));
    }

    pub(crate) fn push_diagnosis_cache(&self, report: &DiagnoseReport) {
        let Ok(report_val) = serde_json::to_value(report) else {
            return;
        };
        let id = report.evidence.evidence_id.as_str().to_owned();
        let entry = DiagnosisCacheEntry {
            id: id.clone(),
            session_id: report.session_id.clone(),
            created_ms: ep_core::time::now_unix_ms(),
            report: report_val.clone(),
        };
        {
            let mut cache = self
                .diagnoses_cache
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            cache.retain(|e| e.id != id);
            cache.push_back(entry);
            while cache.len() > 20 {
                cache.pop_front();
            }
        }
        let diag = report.diagnosis.as_ref();
        let pc_location = diag
            .and_then(|d| d.fault_location.pc_resolution.as_ref())
            .and_then(|r| {
                r.location
                    .as_ref()
                    .map(|loc| format!("{}:{}", loc.basename, loc.line))
                    .or_else(|| r.function.clone())
            });
        let exception_name = diag.map(|d| d.exception.name.clone());
        let summary = diag
            .map(|d| d.summary.clone())
            .unwrap_or_else(|| report.note.clone());
        self.event_bus.publish(json!({
            "type": "diagnosis",
            "id": id,
            "evidence_id": report.evidence.evidence_id,
            "session_id": report.session_id,
            "stop_id": report.stop_id,
            "active_fault": report.active_fault,
            "fault_detected": report.fault_detected,
            "summary": summary,
            "exception_name": exception_name,
            "pc_location": pc_location,
        }));
    }

    /// Collect the host environment diagnostics snapshot.
    pub fn environment_report(&self) -> EnvironmentReport {
        collect_environment(
            self.registry.get(BackendKind::Fake).is_some(),
            &self.enumerator,
            self.classifier.policy(),
        )
    }

    /// ## `doctor`
    ///
    /// Read-only self check. `--backend fake` performs the M0 fake open/connect
    /// capability probe (all checks Pass) and also reports host environment
    /// diagnostics (`environment`). `auto`, `probe-rs` report tool/probe status
    /// without requiring hardware; missing J-Link/OpenOCD tool for explicit
    /// backend selection returns structured `TOOL_NOT_FOUND` (exit 2).
    pub fn doctor(
        &mut self,
        backend: BackendKind,
        opts: &CallOptions,
    ) -> Result<DoctorReport, ErrorInfo> {
        timeout_guard(opts, "doctor")?;
        let start = Instant::now();
        let environment = self.environment_report();

        if backend != BackendKind::Fake {
            return self.doctor_environment_backend(backend, opts, environment, start);
        }

        let descriptor = self
            .registry
            .describe(backend)
            .ok_or_else(|| ErrorInfo::backend_unimplemented(backend.as_str()))?;
        let selector = ProbeSelector {
            serial: opts.probe.clone(),
            target_part: opts.target.clone(),
        };
        let mut backend_impl = self.registry.open(backend, &selector)?;
        let capabilities = backend_impl.capabilities();
        let target = backend_impl
            .target_info()
            .unwrap_or_else(|| descriptor.target.clone());
        let probe_serial = backend_impl
            .probe_serial()
            .map(str::to_owned)
            .or_else(|| descriptor.serial.clone());
        let probe_key = probe_key_for(
            backend,
            normalized_identity(probe_serial.as_deref()).as_deref(),
        );

        let mut checks = Vec::new();
        checks.push(DoctorCheck {
            name: "backend_registered".to_owned(),
            status: CheckStatus::Pass,
            detail: format!(
                "backend `{}` 已注册：{} ({})",
                descriptor.backend_name, descriptor.implementation, descriptor.version
            ),
        });
        let swd_frequency = capabilities
            .swd_frequency_hz
            .map_or_else(|| "-".to_owned(), |value| format!("{value}Hz"));
        let vtref = capabilities
            .vtref_mv
            .map_or_else(|| "-".to_owned(), |value| format!("{value}mV"));
        let usb_speed = capabilities
            .usb_speed
            .map_or("-", ep_core::UsbSpeed::as_str);
        checks.push(DoctorCheck {
            name: "capabilities".to_owned(),
            status: CheckStatus::Pass,
            detail: format!(
                "swd={} jtag={} halt_resume={} memory_access={} core_registers={} hw_breakpoints={} flash_program={} | trace: swo_itm={} rtt_hostside={} etm_stream={} etb_mtb={} max_swo_hz={} | swd_frequency_hz={swd_frequency} vtref_mv={vtref} usb_speed={usb_speed}",
                capabilities.swd,
                capabilities.jtag,
                capabilities.halt_resume,
                capabilities.memory_access,
                capabilities.core_registers,
                capabilities.hardware_breakpoints,
                capabilities.flash_program,
                capabilities.trace.swo_itm,
                capabilities.trace.rtt_hostside,
                capabilities.trace.etm_stream,
                capabilities.trace.etb_mtb,
                capabilities.trace.max_swo_hz,
            ),
        });
        checks.push(DoctorCheck {
            name: "target_identity".to_owned(),
            status: CheckStatus::Pass,
            detail: format!(
                "{}（{} / {}）flash={}KiB@0x{:08X} sram={}KiB@0x{:08X}",
                target.part,
                target.cpu,
                target.architecture,
                target.flash_size / 1024,
                target.flash_base,
                target.ram_size / 1024,
                target.ram_base
            ),
        });

        let connect_info = match backend_impl.connect() {
            Ok(info) => info,
            Err(err) => {
                return Err(err);
            }
        };
        let stop = connect_info.stop;
        checks.push(DoctorCheck {
            name: "connect".to_owned(),
            status: CheckStatus::Pass,
            detail: format!(
                "连接成功：目标停止于 PC=0x{:08X}，stop_id={}（doctor 不占用租约）",
                stop.pc, stop.stop_id
            ),
        });

        if let Some(holder) = self.leases.holder(&probe_key) {
            checks.push(DoctorCheck {
                name: "probe_lease".to_owned(),
                status: CheckStatus::Warn,
                detail: format!(
                    "探针 `{probe_key}` 当前由会话 {} 持有租约（expires_at_ms={}）",
                    holder.session_id, holder.expires_at_ms
                ),
            });
        } else {
            checks.push(DoctorCheck {
                name: "probe_lease".to_owned(),
                status: CheckStatus::Pass,
                detail: format!("探针 `{probe_key}` 当前无租约冲突"),
            });
        }

        if opts.probe_open {
            checks.push(DoctorCheck {
                name: "probe_open".to_owned(),
                status: CheckStatus::Warn,
                detail: "--probe-open 当前仅支持 --backend jlink-gdb-server/auto；FakeBackend 不打开 USB、不启动真实 GDB Server".to_owned(),
            });
        }

        if let Err(err) = check_elapsed(start, opts, "doctor") {
            let _ = backend_impl.disconnect();
            return Err(err);
        }
        backend_impl.disconnect()?;

        let backend_name = backend_impl.backend_name().to_owned();
        let mut warnings = backend_impl.backend_warnings();
        warnings.insert(0, FAKE_WARNING.to_owned());
        let session_id = opts.session.clone().unwrap_or_else(SessionId::generate);
        let meta = EvidenceMeta {
            session_id: session_id.clone(),
            stop_id: stop.stop_id,
            probe_serial: probe_serial.clone(),
            target_part: target.part.clone(),
            backend_kind: backend,
            backend_name,
            warnings,
        };
        let checks_passed = checks
            .iter()
            .filter(|check| check.status == CheckStatus::Pass)
            .count();
        let evidence = build_evidence(
            &meta,
            EvidenceData::Inline(json!({
                "backend_kind": backend.as_str(),
                "target_part": target.part,
                "checks_total": checks.len(),
                "checks_passed": checks_passed,
            })),
            Vec::new(),
        )?;

        let backend_info = BackendInfo {
            kind: descriptor.kind,
            name: descriptor.backend_name,
            implementation: descriptor.implementation,
            version: descriptor.version,
            serial: probe_serial,
            transport: descriptor.transport,
            description: descriptor.description,
        };

        Ok(DoctorReport {
            session_id,
            stop_id: stop.stop_id,
            backend: backend_info,
            capabilities,
            target,
            checks,
            environment,
            evidence,
        })
    }

    fn doctor_environment_backend(
        &self,
        backend: BackendKind,
        opts: &CallOptions,
        environment: EnvironmentReport,
        start: Instant,
    ) -> Result<DoctorReport, ErrorInfo> {
        timeout_guard(opts, "doctor")?;
        let target = TargetInfo::gd32f303ve();
        let mut checks = Vec::new();
        checks.push(DoctorCheck {
            name: "fake_backend".to_owned(),
            status: if environment.fake_available {
                CheckStatus::Pass
            } else {
                CheckStatus::Warn
            },
            detail: if environment.fake_available {
                "FakeBackend 可用（--backend fake，无硬件模拟 GD32F303VE）".to_owned()
            } else {
                "FakeBackend 未注册".to_owned()
            },
        });

        checks.push(DoctorCheck {
            name: "probe_rs_backend".to_owned(),
            status: if environment.probe_rs.error.is_some() {
                CheckStatus::Warn
            } else {
                CheckStatus::Pass
            },
            detail: match (&environment.probe_rs.error, &environment.probe_rs.warning) {
                (Some(err), _) => format!(
                    "probe-rs {} 已编译，但探针枚举报错：{err}",
                    environment.probe_rs.probe_rs_version
                ),
                (None, Some(warning)) => format!(
                    "probe-rs {} 已编译，探针枚举 {} 个（{warning}）",
                    environment.probe_rs.probe_rs_version, environment.probe_rs.count
                ),
                (None, None) => format!(
                    "probe-rs {} 已编译（features: builtin-targets, cmsisdap_v1, builtin-formats），枚举到 {} 个探针",
                    environment.probe_rs.probe_rs_version, environment.probe_rs.count
                ),
            },
        });

        let tool_binary_check = |lookup: &crate::reports::ToolInfo, check_name: &str| DoctorCheck {
            name: check_name.to_owned(),
            status: if lookup.found {
                CheckStatus::Pass
            } else {
                CheckStatus::Warn
            },
            detail: if lookup.found {
                format!(
                    "{} 可执行文件已找到：{}（来源：{}）；仅表示工具二进制可用性，不表示探针硬件或目标已连通（默认 doctor 不打开 USB）",
                    lookup.name,
                    lookup.path.as_deref().unwrap_or("-"),
                    lookup.source.as_deref().unwrap_or("-")
                )
            } else {
                format!(
                    "{} 可执行文件未找到：{}（仅工具二进制可用性检查，不涉及探针硬件连接）",
                    lookup.name, lookup.install_hint
                )
            },
        };
        checks.push(tool_binary_check(
            &environment.jlink_gdb_server,
            "jlink_gdb_server_binary",
        ));
        checks.push(tool_binary_check(
            &environment.jlink_exe,
            "jlink_exe_binary",
        ));
        checks.push(tool_binary_check(&environment.openocd, "openocd_binary"));
        checks.push(DoctorCheck {
            name: "driver_policy".to_owned(),
            status: CheckStatus::Pass,
            detail: environment.driver_guidance.explanation.clone(),
        });
        checks.push(DoctorCheck {
            name: "safety_policy".to_owned(),
            status: CheckStatus::Pass,
            detail: format!(
                "defaults: L2={} | L3={} | L4={} | M1 flags: {}",
                environment.safety_policy_defaults.l2,
                environment.safety_policy_defaults.l3,
                environment.safety_policy_defaults.l4,
                environment.safety_policy_defaults.m1_flags
            ),
        });

        let run_probe_open = |checks: &mut Vec<DoctorCheck>| -> Result<(), ErrorInfo> {
            let selector = ProbeSelector {
                serial: opts.probe.clone(),
                target_part: opts.target.clone(),
            };
            let mut backend_impl = self.registry.open(BackendKind::JLinkGdbServer, &selector)?;
            let remaining = opts.timeout.saturating_sub(start.elapsed());
            if remaining.is_zero() {
                let _ = backend_impl.disconnect();
                return Err(ErrorInfo::timeout(
                    "doctor --probe-open 超时：在启动 GDB Server 探测前时间预算已耗尽",
                ));
            }
            let detail = backend_impl.probe_open(remaining)?;
            let _ = backend_impl.disconnect();
            check_elapsed(start, opts, "doctor")?;
            checks.push(DoctorCheck {
                name: "probe_open".to_owned(),
                status: CheckStatus::Pass,
                detail,
            });
            Ok(())
        };

        let (backend_info, capabilities) = match backend {
            BackendKind::Auto => {
                if opts.probe_open {
                    run_probe_open(&mut checks)?;
                }
                (
                    BackendInfo {
                        kind: BackendKind::Auto,
                        name: "auto".to_owned(),
                        implementation: "EmbedPilotAutoRouter".to_owned(),
                        version: env!("CARGO_PKG_VERSION").to_owned(),
                        serial: None,
                        transport: "selector-routing".to_owned(),
                        description: "按 selector/枚举结果路由：CMSIS-DAP -> probe-rs，J-Link -> jlink-gdb-server，ST-Link/兜底 -> openocd；绝不会自动切换 USB 驱动".to_owned(),
                    },
                    ep_core::ProbeCapabilities::default(),
                )
            }
            BackendKind::ProbeRs => {
                if opts.probe_open {
                    checks.push(DoctorCheck {
                        name: "probe_open".to_owned(),
                        status: CheckStatus::Warn,
                        detail: "--probe-open 当前仅支持 --backend jlink-gdb-server/auto；probe-rs 后端未执行 GDB Server 启动探测".to_owned(),
                    });
                }
                let descriptor = self
                    .registry
                    .describe(backend)
                    .ok_or_else(|| ErrorInfo::backend_unimplemented(backend.as_str()))?;
                (
                    BackendInfo {
                        kind: descriptor.kind,
                        name: descriptor.backend_name,
                        implementation: descriptor.implementation,
                        version: descriptor.version,
                        serial: None,
                        transport: descriptor.transport,
                        description: descriptor.description,
                    },
                    descriptor.capabilities,
                )
            }
            BackendKind::JLinkGdbServer => {
                if opts.probe_open {
                    run_probe_open(&mut checks)?;
                } else {
                    if !environment.jlink_gdb_server.found {
                        return Err(ErrorInfo::tool_not_found(
                            &environment.jlink_gdb_server.name,
                            environment.jlink_gdb_server.install_hint.clone(),
                        ));
                    }
                    checks.push(DoctorCheck {
                        name: "probe_open".to_owned(),
                        status: CheckStatus::Warn,
                        detail: "未执行探针/目标连通性探测（doctor 默认不打开 USB、不启动真实 GDB Server，仅检查工具二进制可用性）；如需启动探测请加 `--probe-open`（配合 --timeout）".to_owned(),
                    });
                }
                let descriptor = self
                    .registry
                    .describe(backend)
                    .ok_or_else(|| ErrorInfo::backend_unimplemented(backend.as_str()))?;
                (
                    BackendInfo {
                        kind: descriptor.kind,
                        name: descriptor.backend_name,
                        implementation: descriptor.implementation,
                        version: descriptor.version,
                        serial: opts.probe.clone(),
                        transport: descriptor.transport,
                        description: descriptor.description,
                    },
                    descriptor.capabilities,
                )
            }
            BackendKind::OpenOcd => {
                if !environment.openocd.found {
                    return Err(ErrorInfo::tool_not_found(
                        &environment.openocd.name,
                        environment.openocd.install_hint.clone(),
                    ));
                }
                checks.push(DoctorCheck {
                    name: "probe_open".to_owned(),
                    status: CheckStatus::Warn,
                    detail: if opts.probe_open {
                        "--probe-open 当前仅支持 --backend jlink-gdb-server/auto；未启动真实 OpenOCD 子进程，不占用租约".to_owned()
                    } else {
                        "openocd 可执行文件路径自检通过（doctor 不启动真实 OpenOCD 子进程，不占用租约；探针/目标连通性未检测）".to_owned()
                    },
                });
                let descriptor = self
                    .registry
                    .describe(backend)
                    .ok_or_else(|| ErrorInfo::backend_unimplemented(backend.as_str()))?;
                (
                    BackendInfo {
                        kind: descriptor.kind,
                        name: descriptor.backend_name,
                        implementation: descriptor.implementation,
                        version: descriptor.version,
                        serial: opts.probe.clone(),
                        transport: descriptor.transport,
                        description: descriptor.description,
                    },
                    descriptor.capabilities,
                )
            }
            BackendKind::Fake => unreachable!("fake handled above"),
        };

        let session_id = opts.session.clone().unwrap_or_else(SessionId::generate);
        let mut warnings = Vec::new();
        if let Some(warning) = &environment.probe_rs.warning {
            warnings.push(warning.clone());
        }
        if let Some(err) = &environment.probe_rs.error {
            warnings.push(format!("探针枚举错误：{err}"));
        }
        let meta = EvidenceMeta {
            session_id: session_id.clone(),
            stop_id: StopId::ZERO,
            probe_serial: None,
            target_part: target.part.clone(),
            backend_kind: backend,
            backend_name: backend_info.name.clone(),
            warnings,
        };
        let evidence = build_evidence(
            &meta,
            EvidenceData::Inline(json!({
                "backend_kind": backend.as_str(),
                "probes_enumerated": environment.probe_rs.count,
                "jlink_gdb_server_found": environment.jlink_gdb_server.found,
                "openocd_found": environment.openocd.found,
                "winusb_auto_switch": environment.driver_guidance.winusb_auto_switch,
                "probe_open_executed": opts.probe_open
                    && matches!(backend, BackendKind::Auto | BackendKind::JLinkGdbServer),
            })),
            Vec::new(),
        )?;

        Ok(DoctorReport {
            session_id,
            stop_id: StopId::ZERO,
            backend: backend_info,
            capabilities,
            target,
            checks,
            environment,
            evidence,
        })
    }

    /// ## `connect`
    ///
    /// Open a backend session, acquire the single-owner probe lease and halt the
    /// target at its reset vector (or preserve current PC in attach-only mode).
    pub fn connect(
        &mut self,
        backend: BackendKind,
        opts: &CallOptions,
    ) -> Result<ConnectReport, ErrorInfo> {
        timeout_guard(opts, "connect")?;
        let start = Instant::now();
        let session_id = opts.session.clone().unwrap_or_else(SessionId::generate);

        if let Some(probe_key) = self
            .sessions
            .get(&session_id)
            .map(|rec| rec.probe_key.clone())
        {
            // Explicit connect on an existing session recovers or clears flags.
            let needs_recovery = self
                .recovery
                .state(&session_id)
                .is_some_and(|st| st.needs_manual_recovery || st.just_recovered);
            if needs_recovery {
                let b = self.session(&session_id)?.backend.clone();
                let res = {
                    let mut g = lock_backend(&b);
                    let _ = g.disconnect();
                    g.set_attach_only(opts.attach_only);
                    g.connect()
                };
                if let Err(err) = res {
                    return Err(ErrorInfo::recovery_exhausted().next_action(format!(
                        "显式 connect 重连仍失败（{}）：自动恢复已达上限，请检查目标供电与 SWD 接线或拔插 USB 探针",
                        err.message
                    )));
                }
            }
            self.recovery.clear(&session_id);
            let lease = self.leases.acquire(&probe_key, &session_id)?;
            if let Some(record) = self.sessions.get_mut(&session_id) {
                record.lease_id = lease.lease_id.clone();
                if opts.attach_only {
                    record.attach_only = true;
                }
            }
            let meta = self.evidence_meta(&session_id)?;
            let record = self.session(&session_id)?;
            let evidence = build_evidence(
                &meta,
                EvidenceData::Inline(json!({
                    "target_part": record.target.part,
                    "lease_id": lease.lease_id,
                    "reconnected": true,
                })),
                Vec::new(),
            )?;
            let report = ConnectReport {
                session_id: session_id.clone(),
                stop_id: meta.stop_id,
                backend: record.backend_info.clone(),
                capabilities: lock_backend(&record.backend).capabilities(),
                target: record.target.clone(),
                probe_serial: record.probe_serial.clone(),
                lease,
                attach_only: record.attach_only,
                swd_speed_khz_requested: None,
                swd_speed_khz_actual: None,
                swd_speed_attempts: Vec::new(),
                evidence,
            };
            check_elapsed(start, opts, "connect")?;
            self.publish_session_event(&session_id, "connect");
            return Ok(report);
        }

        let selector_raw = opts.probe.as_deref().unwrap_or("");
        let (effective_backend, enum_warning) = if backend == BackendKind::Auto {
            let enumeration = self.enumerator.enumerate().map_err(|err| {
                ErrorInfo::probe_not_found(
                    format!("自动路由配置探针枚举失败：{err}"),
                    "检查 USB/驱动后运行 `embedpilot doctor --json`，或显式指定 `--backend`",
                )
            })?;
            let effective =
                resolve_effective_backend(BackendKind::Auto, selector_raw, &enumeration.probes)?;
            (effective, enumeration.warning)
        } else {
            let effective = resolve_effective_backend(backend, selector_raw, &[])?;
            (effective, None)
        };

        let descriptor = self
            .registry
            .describe(effective_backend)
            .ok_or_else(|| ErrorInfo::backend_unimplemented(effective_backend.as_str()))?;
        let selector = ProbeSelector {
            serial: opts.probe.clone(),
            target_part: opts.target.clone(),
        };
        let mut backend_impl = self.registry.open(effective_backend, &selector)?;
        let identity = backend_impl
            .probe_serial()
            .map(str::to_owned)
            .or_else(|| normalized_identity(opts.probe.as_deref()))
            .or_else(|| descriptor.serial.clone())
            .unwrap_or_else(|| "default".to_owned());
        let probe_key = probe_key_for(effective_backend, Some(&identity));
        let lease = match self.leases.acquire(&probe_key, &session_id) {
            Ok(lease) => lease,
            Err(err) => {
                let _ = backend_impl.disconnect();
                return Err(err);
            }
        };
        let remaining = opts.timeout.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            let _ = backend_impl.disconnect();
            self.leases.release(&probe_key, &session_id);
            return Err(ErrorInfo::timeout(
                "connect 超时：建立后端连接前时间预算已耗尽",
            ));
        }
        backend_impl.set_attach_only(opts.attach_only);
        if let Some(khz) = opts.speed_khz.filter(|k| *k > 0) {
            backend_impl.set_swd_khz(khz);
        }
        if let Some(cfg) = opts
            .openocd_target_cfg
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            backend_impl.set_openocd_target_cfg(cfg);
        }
        backend_impl.set_timeout(remaining);

        let connect_info = match backend_impl.connect() {
            Ok(info) => info,
            Err(err) => {
                self.leases.release(&probe_key, &session_id);
                return Err(err);
            }
        };
        if let Err(err) = check_elapsed(start, opts, "connect") {
            let _ = backend_impl.disconnect();
            self.leases.release(&probe_key, &session_id);
            return Err(err);
        }

        let stop = connect_info.stop;
        let target = connect_info.target;
        let capabilities = backend_impl.capabilities();
        let probe_serial = backend_impl
            .probe_serial()
            .map(str::to_owned)
            .or_else(|| opts.probe.clone())
            .or_else(|| descriptor.serial.clone());
        let backend_name = backend_impl.backend_name().to_owned();
        let mut extra_warnings = Vec::new();
        if let Some(warning) = enum_warning {
            extra_warnings.push(warning);
        }
        let swd_info = backend_impl.swd_negotiation_info();
        let (swd_req, swd_act, swd_attempts) = match &swd_info {
            Some((req, act, attempts)) => (Some(*req), Some(*act), attempts.clone()),
            None => (None, None, Vec::new()),
        };
        let mut meta_warnings = backend_impl.backend_warnings();
        if effective_backend == BackendKind::Fake {
            meta_warnings.insert(0, FAKE_WARNING.to_owned());
        }
        meta_warnings.extend(extra_warnings.iter().cloned());
        let meta = EvidenceMeta {
            session_id: session_id.clone(),
            stop_id: stop.stop_id,
            probe_serial: probe_serial.clone(),
            target_part: target.part.clone(),
            backend_kind: effective_backend,
            backend_name: backend_name.clone(),
            warnings: meta_warnings,
        };
        let evidence = match build_evidence(
            &meta,
            EvidenceData::Inline(json!({
                "target_part": target.part,
                "pc": stop.pc,
                "stop_reason": stop.reason,
                "lease_id": lease.lease_id,
                "attach_only": opts.attach_only,
                "swd_speed_khz_requested": swd_req,
                "swd_speed_khz_actual": swd_act,
                "swd_speed_attempts": swd_attempts,
            })),
            Vec::new(),
        ) {
            Ok(evidence) => evidence,
            Err(err) => {
                let _ = backend_impl.disconnect();
                self.leases.release(&probe_key, &session_id);
                return Err(err);
            }
        };

        let backend_info = BackendInfo {
            kind: descriptor.kind,
            name: descriptor.backend_name,
            implementation: descriptor.implementation,
            version: descriptor.version,
            serial: probe_serial.clone(),
            transport: descriptor.transport,
            description: descriptor.description,
        };
        let (elf_path, elf_cache, svd_path, svd_cache) = match self.load_optional_artifacts(opts) {
            Ok(artifacts) => artifacts,
            Err(err) => {
                let _ = backend_impl.disconnect();
                self.leases.release(&probe_key, &session_id);
                return Err(err);
            }
        };
        let backend_shared: SharedBackend = Arc::new(std::sync::Mutex::new(backend_impl));
        let record = SessionRecord {
            session_id: session_id.clone(),
            backend_kind: effective_backend,
            probe_key,
            probe_serial: probe_serial.clone(),
            backend: backend_shared,
            target: target.clone(),
            backend_info: backend_info.clone(),
            lease_id: lease.lease_id.clone(),
            last_stop_reason: Some(stop.reason),
            attach_only: opts.attach_only,
            extra_warnings,
            elf_path,
            elf_cache,
            svd_path,
            svd_cache,
        };
        self.sessions.insert(session_id.clone(), record);
        self.recovery.clear(&session_id);
        self.publish_session_event(&session_id, "connect");

        Ok(ConnectReport {
            session_id,
            stop_id: stop.stop_id,
            backend: backend_info,
            capabilities,
            target,
            probe_serial,
            lease,
            attach_only: opts.attach_only,
            swd_speed_khz_requested: swd_req,
            swd_speed_khz_actual: swd_act,
            swd_speed_attempts: swd_attempts,
            evidence,
        })
    }

    /// ## `disconnect`
    ///
    /// Disconnect the session backend and release its probe lease.
    pub fn disconnect(
        &mut self,
        backend: BackendKind,
        opts: &CallOptions,
    ) -> Result<DisconnectReport, ErrorInfo> {
        timeout_guard(opts, "disconnect")?;
        let start = Instant::now();
        let session_id = self.resolve_session(backend, opts)?;
        let meta = self.evidence_meta(&session_id)?;
        let probe_key = self.session(&session_id)?.probe_key.clone();
        self.cancel_session_tasks(&session_id);
        // Cleanup must always succeed even when transport/backend is broken or
        // session is frozen with RECOVERY_EXHAUSTED.
        {
            let record = self.session(&session_id)?;
            let _ = lock_backend(&record.backend).disconnect();
        }
        self.serial_leases
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|_, l| l.session_id != session_id);
        self.rtt_cb_cache.remove(&session_id);
        self.rtt_cursors.remove(&session_id);
        self.leases.release(&probe_key, &session_id);
        self.sessions.remove(&session_id);
        self.recovery.clear(&session_id);
        self.event_bus.publish(json!({
            "type": "session",
            "action": "disconnect",
            "session_id": session_id,
            "connected": false,
            "run_state": "disconnected",
            "lease": null,
        }));
        check_elapsed(start, opts, "disconnect")?;
        let evidence = build_evidence(
            &meta,
            EvidenceData::Inline(json!({ "disconnected": true })),
            Vec::new(),
        )?;
        Ok(DisconnectReport {
            session_id,
            stop_id: meta.stop_id,
            disconnected: true,
            evidence,
        })
    }

    /// ## `halt`
    pub fn halt(
        &mut self,
        backend: BackendKind,
        opts: &CallOptions,
    ) -> Result<TargetControlReport, ErrorInfo> {
        timeout_guard(opts, "halt")?;
        let start = Instant::now();
        let session_id = self.resolve_session(backend, opts)?;
        self.ensure_lease(&session_id)?;
        self.recovery.ensure_healthy_or_fail(&session_id)?;

        let stop = self.run_session_op(&session_id, "halt", false, |b| b.halt())?;
        if let Some(record) = self.sessions.get_mut(&session_id) {
            record.last_stop_reason = Some(stop.reason);
        }
        let meta = self.evidence_meta(&session_id)?;
        check_elapsed(start, opts, "halt")?;
        let evidence = build_evidence(
            &meta,
            EvidenceData::Inline(json!({
                "action": "halt",
                "stop_id": stop.stop_id,
                "pc": stop.pc,
                "stop_reason": stop.reason,
            })),
            Vec::new(),
        )?;
        Ok(TargetControlReport {
            session_id,
            action: "halt".to_owned(),
            stop_id: stop.stop_id,
            state: TargetRunState::Halted,
            stop_reason: Some(stop.reason),
            pc: Some(stop.pc),
            evidence,
        })
    }

    /// ## `run`
    pub fn resume(
        &mut self,
        backend: BackendKind,
        opts: &CallOptions,
    ) -> Result<TargetControlReport, ErrorInfo> {
        timeout_guard(opts, "run")?;
        let start = Instant::now();
        let session_id = self.resolve_session(backend, opts)?;
        self.ensure_lease(&session_id)?;
        self.recovery.ensure_healthy_or_fail(&session_id)?;
        let stop_before = self.session(&session_id)?.stop_id();
        self.run_session_op(&session_id, "run", false, |b| b.resume())?;
        if let Some(rec) = self.sessions.get_mut(&session_id) {
            rec.last_stop_reason = None;
        }
        let meta = self.evidence_meta(&session_id)?;
        check_elapsed(start, opts, "run")?;
        let evidence = build_evidence(
            &meta,
            EvidenceData::Inline(json!({
                "action": "run",
                "state": "running",
                "stop_id": stop_before,
            })),
            Vec::new(),
        )?;
        Ok(TargetControlReport {
            session_id,
            action: "run".to_owned(),
            stop_id: stop_before,
            state: TargetRunState::Running,
            stop_reason: None,
            pc: None,
            evidence,
        })
    }

    /// ## `step`
    ///
    /// Execute `count` single steps (stopping early when a breakpoint is hit).
    pub fn step(
        &mut self,
        backend: BackendKind,
        count: u32,
        opts: &CallOptions,
    ) -> Result<TargetControlReport, ErrorInfo> {
        if count == 0 {
            return Err(ErrorInfo::invalid_argument("step 步数必须 >= 1"));
        }
        timeout_guard(opts, "step")?;
        let start = Instant::now();
        let session_id = self.resolve_session(backend, opts)?;
        self.ensure_lease(&session_id)?;
        self.recovery.ensure_healthy_or_fail(&session_id)?;

        let first_step = self.run_session_op(&session_id, "step", false, |b| b.step())?;
        let mut last = Some(first_step);
        if first_step.reason != StopReason::Breakpoint {
            for _ in 1..count {
                let next = self.run_session_op(&session_id, "step", false, |b| b.step())?;
                let hit_breakpoint = next.reason == StopReason::Breakpoint;
                last = Some(next);
                if hit_breakpoint {
                    break;
                }
            }
        }
        let stop = last.ok_or_else(|| ErrorInfo::internal("step 未产生停止结果"))?;
        if let Some(record) = self.sessions.get_mut(&session_id) {
            record.last_stop_reason = Some(stop.reason);
        }
        let meta = self.evidence_meta(&session_id)?;
        check_elapsed(start, opts, "step")?;
        let evidence = build_evidence(
            &meta,
            EvidenceData::Inline(json!({
                "action": "step",
                "steps_requested": count,
                "stop_id": stop.stop_id,
                "pc": stop.pc,
                "stop_reason": stop.reason,
            })),
            Vec::new(),
        )?;
        Ok(TargetControlReport {
            session_id,
            action: "step".to_owned(),
            stop_id: stop.stop_id,
            state: TargetRunState::Halted,
            stop_reason: Some(stop.reason),
            pc: Some(stop.pc),
            evidence,
        })
    }

    /// ## `reset`
    pub fn reset(
        &mut self,
        backend: BackendKind,
        opts: &CallOptions,
    ) -> Result<TargetControlReport, ErrorInfo> {
        timeout_guard(opts, "reset")?;
        let start = Instant::now();
        let session_id = self.resolve_session(backend, opts)?;
        self.ensure_lease(&session_id)?;
        self.recovery.ensure_healthy_or_fail(&session_id)?;

        let stop = self.run_session_op(&session_id, "reset", false, |b| b.reset())?;
        if let Some(record) = self.sessions.get_mut(&session_id) {
            record.last_stop_reason = Some(stop.reason);
        }
        let meta = self.evidence_meta(&session_id)?;
        check_elapsed(start, opts, "reset")?;
        let evidence = build_evidence(
            &meta,
            EvidenceData::Inline(json!({
                "action": "reset",
                "stop_id": stop.stop_id,
                "pc": stop.pc,
                "stop_reason": stop.reason,
            })),
            Vec::new(),
        )?;
        Ok(TargetControlReport {
            session_id,
            action: "reset".to_owned(),
            stop_id: stop.stop_id,
            state: TargetRunState::Halted,
            stop_reason: Some(stop.reason),
            pc: Some(stop.pc),
            evidence,
        })
    }

    /// ## `state`
    ///
    /// Read a single-`stop_id` snapshot: core registers, fault registers,
    /// exception frame, CFI stack trace, stack-top locals (when `--elf` is
    /// loaded) and fault summary. If the target is running, returns
    /// `run_state="running"`, `registers=null` and a warning instead of an
    /// inconsistent snapshot. If `stop_id` or run state changes mid-read,
    /// returns `MIXED_STOP_STATE` (exit 2).
    pub fn state(
        &mut self,
        backend: BackendKind,
        opts: &CallOptions,
    ) -> Result<StateReport, ErrorInfo> {
        let sid = self.session_id_hint(opts);
        let res = self.state_inner(backend, opts);
        if let Some(id) = sid {
            self.observe_transport_result(&id, &res);
        }
        res
    }

    fn state_inner(
        &mut self,
        backend: BackendKind,
        opts: &CallOptions,
    ) -> Result<StateReport, ErrorInfo> {
        timeout_guard(opts, "state")?;
        let start = Instant::now();
        let session_id = self.resolve_session(backend, opts)?;
        self.ensure_lease(&session_id)?;
        let stop_before = self.session(&session_id)?.stop_id();
        let run_before = self.session(&session_id)?.run_state();

        if run_before == TargetRunState::Running {
            let breakpoints =
                match lock_backend(&self.session(&session_id)?.backend).list_breakpoints() {
                    Ok(list) => list,
                    Err(err) if err.code == codes::UNSUPPORTED_CAPABILITY => Vec::new(),
                    Err(err) => return Err(err),
                };
            check_snapshot_state(self.session(&session_id)?, stop_before, run_before, "state")?;
            let stop_after = self.session(&session_id)?.stop_id();
            let stop_reason = self.session(&session_id)?.last_stop_reason;
            let warning = "目标运行中，读取完整现场请先 halt".to_owned();
            let warnings = vec![warning];
            let meta = self.evidence_meta(&session_id)?;
            check_elapsed(start, opts, "state")?;
            let evidence = build_evidence(
                &meta,
                EvidenceData::Inline(json!({
                    "state": "running",
                    "run_state": "running",
                    "stop_id": stop_after,
                    "registers": null,
                    "warnings": warnings,
                })),
                warnings.clone(),
            )?;
            return Ok(StateReport {
                session_id,
                stop_id: stop_after,
                state: TargetRunState::Running,
                run_state: TargetRunState::Running,
                stop_reason,
                registers: None,
                fault_registers: None,
                exception_frame: None,
                breakpoints,
                warnings,
                elf_path: None,
                svd_path: None,
                pc_resolution: None,
                stack_trace: None,
                locals: Vec::new(),
                fault_summary: None,
                elf_check: None,
                evidence,
            });
        }

        let breakpoints = match lock_backend(&self.session(&session_id)?.backend).list_breakpoints()
        {
            Ok(list) => list,
            Err(err) if err.code == codes::UNSUPPORTED_CAPABILITY => Vec::new(),
            Err(err) => return Err(err),
        };

        let (regs, fault_regs_opt, frame) = {
            let backend = self.session(&session_id)?.backend.clone();
            let regs = lock_backend(&backend).read_core_registers()?;
            check_shared_snapshot(&backend, stop_before, run_before, "state")?;
            let fault = match lock_backend(&backend).read_fault_registers() {
                Ok(fault) => Some(fault),
                Err(err) if err.code == codes::UNSUPPORTED_CAPABILITY => None,
                Err(err) => return Err(err),
            };
            check_shared_snapshot(&backend, stop_before, run_before, "state")?;
            let frame = match lock_backend(&backend).read_exception_frame() {
                Ok(frame) => frame,
                Err(err) if err.code == codes::UNSUPPORTED_CAPABILITY => None,
                Err(err) => return Err(err),
            };
            check_shared_snapshot(&backend, stop_before, run_before, "state")?;
            (regs, fault, frame)
        };

        let target = self.session(&session_id)?.target.clone();
        let elf = self.ensure_elf(&session_id, opts)?;
        let svd_pair = self.ensure_svd(Some(&session_id), opts, false)?;
        let svd = svd_pair.as_ref().map(|(_, dev)| Arc::clone(dev));
        let svd_path = svd_pair
            .as_ref()
            .map(|(path, _)| path.display().to_string());
        let elf_path = elf
            .as_ref()
            .map(|e| e.image_info().path.display().to_string());

        let fault_regs = fault_regs_opt.unwrap_or_default();
        let mut extra_warnings = Vec::new();
        if fault_regs_opt.is_none() {
            extra_warnings.push("后端不支持故障寄存器读取，fault_registers 以 0 表示".to_owned());
        }

        let (diagnosis, locals, elf_check) = {
            let backend = self.session(&session_id)?.backend.clone();
            let mut read_mem = |addr: u32, len: usize| -> Result<Vec<u8>, ErrorInfo> {
                check_shared_snapshot(&backend, stop_before, run_before, "state")?;
                let data = lock_backend(&backend).read_memory(addr, len)?;
                check_shared_snapshot(&backend, stop_before, run_before, "state")?;
                Ok(data)
            };
            let diagnosis = ep_target::diagnose_fault(FaultDiagnosisInput {
                registers: &regs,
                fault: &fault_regs,
                read_memory: &mut read_mem,
                elf: elf.as_deref(),
                svd: svd.as_deref(),
                ram_base: target.ram_base,
                ram_size: target.ram_size,
            });
            let elf_check = if let Some(elf) = &elf {
                Some(elf.compare_flash(target.flash_base, target.flash_size, &mut read_mem)?)
            } else {
                None
            };
            let mut locals = Vec::new();
            if let Some(elf) = &elf {
                let top_pc = diagnosis
                    .stack_trace
                    .frames
                    .first()
                    .map(|f| f.pc)
                    .unwrap_or(regs.pc & !1);
                let names = elf.list_local_variables(top_pc);
                let depth = opts.depth.unwrap_or(DEFAULT_VAR_DEPTH).min(MAX_VAR_DEPTH);
                for name in names.into_iter().take(12) {
                    let mut ctx = VariableReadContext {
                        pc: top_pc,
                        sp: regs.sp,
                        frame_pointer: regs.r7,
                        registers: Some(&regs),
                        cfa: None,
                        depth,
                        read_memory: &mut read_mem,
                    };
                    if let Ok(value) = elf.read_variable(&name, &mut ctx) {
                        locals.push(value);
                    }
                }
            }
            (diagnosis, locals, elf_check)
        };

        check_snapshot_state(self.session(&session_id)?, stop_before, run_before, "state")?;
        let stop_after = self.session(&session_id)?.stop_id();
        let stop_reason = self.session(&session_id)?.last_stop_reason;

        extra_warnings.extend(diagnosis.warnings.iter().cloned());
        if let Some(check) = &elf_check {
            for warning in &check.warnings {
                if !extra_warnings.contains(warning) {
                    extra_warnings.push(warning.clone());
                }
            }
            if !check.elf_matches_target {
                let detail = check
                    .first_mismatch
                    .as_ref()
                    .map(|m| {
                        format!(
                            "first mismatch @0x{:08X} expected={} actual={}",
                            m.address, m.expected_hex, m.actual_hex
                        )
                    })
                    .unwrap_or_else(|| "no flash segment compared".to_owned());
                extra_warnings.push(format!(
                    "ELF_TARGET_MISMATCH: 目标 Flash 与 ELF 不一致（mismatches={}，{detail}）",
                    check.mismatches_count
                ));
            }
        }
        let mut warnings = Vec::new();
        for warning in &extra_warnings {
            if !warnings.contains(warning) {
                warnings.push(warning.clone());
            }
        }

        let fault_summary = Some(FaultSummary {
            stop_id: stop_before,
            active_fault: diagnosis.active_fault,
            exception_name: diagnosis.exception.name.clone(),
            exception_number: diagnosis.exception.number,
            top_hypothesis_code: diagnosis.hypotheses.first().map(|h| h.code.clone()),
            top_hypothesis_summary: diagnosis.hypotheses.first().map(|h| h.summary.clone()),
            hypotheses_count: diagnosis.hypotheses.len(),
        });
        let pc_resolution = diagnosis.fault_location.current_pc_resolution.clone();
        let stack_trace = Some(diagnosis.stack_trace.clone());

        let meta = self.evidence_meta(&session_id)?;
        check_elapsed(start, opts, "state")?;
        let data = json!({
            "state": TargetRunState::Halted,
            "run_state": TargetRunState::Halted,
            "stop_id": stop_after,
            "stop_reason": stop_reason,
            "pc": regs.pc,
            "fault_detected": diagnosis.active_fault,
            "fault_summary": fault_summary,
            "pc_resolution": pc_resolution,
            "stack_trace": stack_trace,
            "locals": locals,
            "elf_path": elf_path,
            "svd_path": svd_path,
            "elf_check": elf_check,
            "warnings": warnings,
        });
        let evidence =
            self.build_evidence_auto(&meta, data, extra_warnings, "state snapshot evidence")?;

        Ok(StateReport {
            session_id,
            stop_id: stop_after,
            state: TargetRunState::Halted,
            run_state: TargetRunState::Halted,
            stop_reason,
            registers: Some(regs),
            fault_registers: Some(fault_regs),
            exception_frame: frame,
            breakpoints,
            warnings,
            elf_path,
            svd_path,
            pc_resolution,
            stack_trace,
            locals,
            fault_summary,
            elf_check,
            evidence,
        })
    }

    /// ## `diagnose`
    ///
    /// Evidence-first Cortex-M fault diagnosis under a single `stop_id`:
    /// bit-decoded CFSR/HFSR/DFSR, hardware exception frame, stacked PC/LR
    /// source mapping, CFI stack trace, BFAR/MMFAR SVD lookup and at most
    /// three ranked hypotheses with concrete next-step CLI commands.
    pub fn diagnose(
        &mut self,
        backend: BackendKind,
        opts: &CallOptions,
    ) -> Result<DiagnoseReport, ErrorInfo> {
        let sid = self.session_id_hint(opts);
        let res = self.diagnose_inner(backend, opts);
        if let Some(id) = sid {
            self.observe_transport_result(&id, &res);
        }
        if let Ok(report) = &res {
            self.push_diagnosis_cache(report);
            self.publish_session_event(&report.session_id, "diagnose");
        }
        res
    }

    fn diagnose_inner(
        &mut self,
        backend: BackendKind,
        opts: &CallOptions,
    ) -> Result<DiagnoseReport, ErrorInfo> {
        timeout_guard(opts, "diagnose")?;
        let start = Instant::now();
        let session_id = self.resolve_session(backend, opts)?;
        self.ensure_lease(&session_id)?;
        let stop_before = self.session(&session_id)?.stop_id();
        let run_before = self.session(&session_id)?.run_state();
        if run_before != TargetRunState::Halted {
            return Err(ErrorInfo::new(
                codes::TARGET_RUNNING,
                ErrorCategory::Target,
                "目标正在运行，无法抓取故障现场",
            )
            .retryable(true)
            .next_action("先执行 `embedpilot halt` 再执行 `embedpilot diagnose`"));
        }

        let mut extra_warnings = Vec::new();
        let (registers, fault_registers, exception_frame) = {
            let backend = self.session(&session_id)?.backend.clone();
            let regs = lock_backend(&backend).read_core_registers()?;
            check_shared_snapshot(&backend, stop_before, run_before, "diagnose")?;
            let fault = match lock_backend(&backend).read_fault_registers() {
                Ok(fault) => fault,
                Err(err) if err.code == codes::UNSUPPORTED_CAPABILITY => {
                    extra_warnings
                        .push("后端不支持故障寄存器读取，fault_registers 以 0 表示".to_owned());
                    FaultRegisters::default()
                }
                Err(err) => return Err(err),
            };
            check_shared_snapshot(&backend, stop_before, run_before, "diagnose")?;
            let frame = match lock_backend(&backend).read_exception_frame() {
                Ok(frame) => frame,
                Err(err) if err.code == codes::UNSUPPORTED_CAPABILITY => None,
                Err(err) => return Err(err),
            };
            check_shared_snapshot(&backend, stop_before, run_before, "diagnose")?;
            (regs, fault, frame)
        };

        let target = self.session(&session_id)?.target.clone();
        let elf = self.ensure_elf(&session_id, opts)?;
        let svd_pair = self.ensure_svd(Some(&session_id), opts, false)?;
        let svd = svd_pair.as_ref().map(|(_, dev)| Arc::clone(dev));
        let svd_path = svd_pair
            .as_ref()
            .map(|(path, _)| path.display().to_string());
        let elf_path = elf
            .as_ref()
            .map(|e| e.image_info().path.display().to_string());

        let (diagnosis, elf_check) = {
            let backend = self.session(&session_id)?.backend.clone();
            let mut read_mem = |addr: u32, len: usize| -> Result<Vec<u8>, ErrorInfo> {
                check_shared_snapshot(&backend, stop_before, run_before, "diagnose")?;
                let data = lock_backend(&backend).read_memory(addr, len)?;
                check_shared_snapshot(&backend, stop_before, run_before, "diagnose")?;
                Ok(data)
            };
            let diagnosis = ep_target::diagnose_fault(FaultDiagnosisInput {
                registers: &registers,
                fault: &fault_registers,
                read_memory: &mut read_mem,
                elf: elf.as_deref(),
                svd: svd.as_deref(),
                ram_base: target.ram_base,
                ram_size: target.ram_size,
            });
            let mut diagnosis = diagnosis;
            if diagnosis.active_fault {
                crate::rtos_ops::enrich_diagnosis_with_rtos(
                    &mut diagnosis,
                    elf.as_deref(),
                    target.ram_base,
                    target.ram_size,
                    &mut |addr: u32, len: u32| read_mem(addr, len as usize),
                );
            }
            let elf_check = if let Some(elf) = &elf {
                Some(elf.compare_flash(target.flash_base, target.flash_size, &mut read_mem)?)
            } else {
                None
            };
            (diagnosis, elf_check)
        };

        check_snapshot_state(
            self.session(&session_id)?,
            stop_before,
            run_before,
            "diagnose",
        )?;
        let stop_after = self.session(&session_id)?.stop_id();
        let stop_reason = self.session(&session_id)?.last_stop_reason;

        extra_warnings.extend(diagnosis.warnings.iter().cloned());
        if let Some(check) = &elf_check {
            for warning in &check.warnings {
                if !extra_warnings.contains(warning) {
                    extra_warnings.push(warning.clone());
                }
            }
            if !check.elf_matches_target {
                extra_warnings.push(format!(
                    "ELF_TARGET_MISMATCH: 目标 Flash 与 ELF 不一致（mismatches={}）",
                    check.mismatches_count
                ));
            }
        }
        let mut warnings = Vec::new();
        for warning in &extra_warnings {
            if !warnings.contains(warning) {
                warnings.push(warning.clone());
            }
        }

        let fault_detected = diagnosis.active_fault;
        let note = diagnosis.summary.clone();
        let meta = self.evidence_meta(&session_id)?;
        check_elapsed(start, opts, "diagnose")?;
        let data = json!({
            "fault_detected": fault_detected,
            "active_fault": diagnosis.active_fault,
            "stop_id": stop_after,
            "pc": registers.pc,
            "cfsr": format!("0x{:08X}", fault_registers.cfsr),
            "hfsr": format!("0x{:08X}", fault_registers.hfsr),
            "bfar": format!("0x{:08X}", fault_registers.bfar),
            "exception_frame_present": diagnosis.exception_frame.is_some(),
            "diagnosis": diagnosis,
            "elf_check": elf_check,
            "warnings": warnings,
        });
        let evidence =
            self.build_evidence_auto(&meta, data, extra_warnings, "diagnose evidence")?;

        let report_frame =
            exception_frame.or_else(|| diagnosis.exception_frame.as_ref().map(|f| f.frame));
        Ok(DiagnoseReport {
            session_id,
            stop_id: stop_after,
            state: TargetRunState::Halted,
            run_state: TargetRunState::Halted,
            stop_reason,
            fault_detected,
            active_fault: diagnosis.active_fault,
            fault_registers,
            exception_frame: report_frame,
            pc: Some(registers.pc),
            note,
            diagnosis: Some(diagnosis),
            elf_path,
            svd_path,
            elf_check,
            warnings,
            evidence,
        })
    }

    /// ## `symbol` (with session; offline path is handled directly by CLI)
    pub fn symbol(
        &mut self,
        backend: BackendKind,
        name: Option<String>,
        address: Option<u32>,
        opts: &CallOptions,
    ) -> Result<SymbolReport, ErrorInfo> {
        timeout_guard(opts, "symbol")?;
        match (&name, address) {
            (Some(_), Some(_)) | (None, None) => {
                return Err(ErrorInfo::invalid_argument_with_next(
                    "symbol 必须且只能指定 --name <SYMBOL> 或 --address <HEX> 之一",
                    "示例：embedpilot symbol --elf build/app.axf --name main --json",
                ));
            }
            _ => {}
        }
        let session_id = self.resolve_session(backend, opts)?;
        self.ensure_lease(&session_id)?;
        let Some(elf) = self.ensure_elf(&session_id, opts)? else {
            return Err(ErrorInfo::invalid_argument_with_next(
                "symbol 需要 --elf 指定 ELF/AXF 文件",
                "示例：embedpilot symbol --elf build/app.axf --name main --json",
            ));
        };
        let stop_before = self.session(&session_id)?.stop_id();
        let run_before = self.session(&session_id)?.run_state();
        let target = self.session(&session_id)?.target.clone();

        let (query, symbol, resolution) = if let Some(name) = &name {
            let Some(sym) = elf.find_symbol(name).cloned() else {
                return Err(ErrorInfo::symbol_not_found(name));
            };
            let resolution = elf.resolve_address(sym.address & !1);
            (format!("name:{name}"), Some(sym), resolution)
        } else {
            let addr = address.unwrap_or(0);
            let resolution = elf.resolve_address(addr);
            (
                format!("address:0x{addr:08X}"),
                resolution.symbol.clone(),
                resolution,
            )
        };

        let mut warnings = resolution.warnings.clone();
        let mut elf_check = None;
        if run_before == TargetRunState::Halted {
            let backend = self.session(&session_id)?.backend.clone();
            let mut read_mem = |addr: u32, len: usize| -> Result<Vec<u8>, ErrorInfo> {
                check_shared_snapshot(&backend, stop_before, run_before, "symbol")?;
                let data = lock_backend(&backend).read_memory(addr, len)?;
                check_shared_snapshot(&backend, stop_before, run_before, "symbol")?;
                Ok(data)
            };
            let report = elf.compare_flash(target.flash_base, target.flash_size, &mut read_mem)?;
            for w in &report.warnings {
                if !warnings.contains(w) {
                    warnings.push(w.clone());
                }
            }
            elf_check = Some(report);
            check_snapshot_state(
                self.session(&session_id)?,
                stop_before,
                run_before,
                "symbol",
            )?;
        } else {
            warnings.push("目标运行中，跳过 elf_matches_target 检查；请先 halt".to_owned());
        }
        let report_address = match &name {
            Some(_) => symbol.as_ref().map(|s| s.address),
            None => address,
        };
        let stop_after = self.session(&session_id)?.stop_id();
        let elf_path = elf.image_info().path.display().to_string();
        Ok(SymbolReport {
            elf_path,
            query,
            name,
            address: report_address,
            symbol_offset: Some(resolution.symbol_offset),
            symbol,
            function: resolution.function,
            location: resolution.location.clone(),
            line_info_available: resolution.line_info_available,
            inline_frames: resolution
                .location
                .map(|loc| loc.inline_frames)
                .unwrap_or_default(),
            warnings,
            session_id: Some(session_id),
            stop_id: Some(stop_after),
            elf_check,
        })
    }

    /// ## `periph` (online read + SVD field decoding)
    pub fn periph_read(
        &mut self,
        backend: BackendKind,
        peripheral_name: &str,
        register_name: Option<&str>,
        opts: &CallOptions,
    ) -> Result<PeriphReadReport, ErrorInfo> {
        timeout_guard(opts, "periph")?;
        let session_id = self.resolve_session(backend, opts)?;
        self.ensure_lease(&session_id)?;
        let stop_before = self.session(&session_id)?.stop_id();
        let run_before = self.session(&session_id)?.run_state();
        if run_before != TargetRunState::Halted {
            return Err(ErrorInfo::new(
                codes::TARGET_RUNNING,
                ErrorCategory::Target,
                "目标正在运行，无法稳定读取外设寄存器",
            )
            .retryable(true)
            .next_action("先执行 `embedpilot halt` 再执行 `embedpilot periph`"));
        }

        let Some((svd_path, svd)) = self.ensure_svd(Some(&session_id), opts, true)? else {
            return Err(ErrorInfo::svd_not_found(
                "未找到可用的 SVD 文件",
                "用 --svd <FILE> 指定 SVD 文件，或设置环境变量 EMBEDPILOT_SVD / EMBEDPILOT_CMSIS_PACK_DIR",
            ));
        };
        let Some(periph) = find_peripheral(&svd, peripheral_name) else {
            return Err(ErrorInfo::peripheral_not_found(peripheral_name));
        };
        let periph = periph.clone();
        let mut warnings = Vec::new();
        let selected_regs: Vec<_> = if let Some(reg_name) = register_name {
            let Some(reg) = find_register(&periph, reg_name) else {
                return Err(ErrorInfo::register_not_found(&periph.name, reg_name));
            };
            vec![reg.clone()]
        } else {
            if periph.registers.len() > 32 {
                warnings.push(format!(
                    "外设 `{}` 共有 {} 个寄存器，单次最多读取 32 个（已截断）",
                    periph.name,
                    periph.registers.len()
                ));
            }
            periph.registers.iter().take(32).cloned().collect()
        };

        let mut values = Vec::with_capacity(selected_regs.len());
        for reg in &selected_regs {
            let address = periph.base_address.wrapping_add(reg.address_offset);
            let byte_len = (usize::from(reg.size_bits.max(8)) / 8).clamp(1, 4);
            let read_result = {
                let backend = self.session(&session_id)?.backend.clone();
                check_shared_snapshot(&backend, stop_before, run_before, "periph")?;
                let res = lock_backend(&backend).read_memory(address, byte_len);
                check_shared_snapshot(&backend, stop_before, run_before, "periph")?;
                res
            };
            match read_result {
                Ok(bytes) => {
                    let mut buf = [0u8; 4];
                    for (i, b) in bytes.iter().take(4).enumerate() {
                        buf[i] = *b;
                    }
                    let raw = u32::from_le_bytes(buf);
                    let decoded = decode_register(reg, raw);
                    values.push(PeriphRegisterValue {
                        name: reg.name.clone(),
                        address,
                        address_offset: reg.address_offset,
                        raw_value: Some(raw),
                        raw_hex: Some(format!("0x{raw:08X}")),
                        decoded: Some(decoded),
                        read_error: None,
                    });
                }
                Err(err) => {
                    if selected_regs.len() == 1 {
                        return Err(err);
                    }
                    warnings.push(format!(
                        "读取寄存器 `{}.{}` @0x{address:08X} 失败：{}",
                        periph.name, reg.name, err.message
                    ));
                    values.push(PeriphRegisterValue {
                        name: reg.name.clone(),
                        address,
                        address_offset: reg.address_offset,
                        raw_value: None,
                        raw_hex: None,
                        decoded: None,
                        read_error: Some(err.message),
                    });
                }
            }
        }
        check_snapshot_state(
            self.session(&session_id)?,
            stop_before,
            run_before,
            "periph",
        )?;
        let stop_after = self.session(&session_id)?.stop_id();
        let meta = self.evidence_meta(&session_id)?;
        let data = json!({
            "stop_id": stop_after,
            "svd_file": svd_path.display().to_string(),
            "peripheral": periph.name,
            "base_address": periph.base_address,
            "registers": values,
            "warnings": warnings,
        });
        let evidence =
            self.build_evidence_auto(&meta, data, warnings.clone(), "periph read evidence")?;
        Ok(PeriphReadReport {
            session_id: Some(session_id),
            stop_id: Some(stop_after),
            svd_file: svd_path.display().to_string(),
            peripheral: periph.name,
            base_address: periph.base_address,
            registers: values,
            warnings,
            evidence: Some(evidence),
        })
    }

    /// Test/debug-only hook for FakeBackend fault injection and mixed-state
    /// simulation. Never touches real probes.
    pub fn debug_fake_hook(
        &mut self,
        params: FakeHookParams,
    ) -> Result<serde_json::Value, ErrorInfo> {
        let session_id = if let Some(id) = params.session.clone() {
            id
        } else {
            match self.sessions.len() {
                0 => return Err(ErrorInfo::not_connected()),
                1 => self
                    .sessions
                    .keys()
                    .next()
                    .expect("sessions.len() == 1")
                    .clone(),
                _ => return Err(ErrorInfo::session_required()),
            }
        };
        let (backend_kind, backend_arc) = {
            let record = self.session(&session_id)?;
            (record.backend_kind, record.backend.clone())
        };
        if backend_kind != BackendKind::Fake {
            return Err(ErrorInfo::unsupported_capability("debug_fake_hook"));
        }
        let mut guard = lock_backend(&backend_arc);
        let fake = guard
            .as_any_mut()
            .and_then(|any| any.downcast_mut::<FakeBackend>())
            .ok_or_else(|| ErrorInfo::unsupported_capability("debug_fake_hook"))?;
        match params.action.as_str() {
            "inject_fault" => {
                let mode = match params.mode.as_deref().unwrap_or("preciserr_bfar") {
                    "preciserr_bfar" | "busfault" => HardFaultMode::PreciserrBfar,
                    "divzero" | "div_by_zero" | "divide_by_zero" => HardFaultMode::DivideByZero,
                    "invstate" => HardFaultMode::UsageFaultInvState,
                    "undefinstr" | "undef" => HardFaultMode::UsageFaultUndefInstr,
                    "invpc" => HardFaultMode::UsageFaultInvPc,
                    "nocp" => HardFaultMode::UsageFaultNoCp,
                    "unaligned" => HardFaultMode::Unaligned,
                    "stacking_error" | "stkerr" => HardFaultMode::StackingError,
                    "memmanage" | "mmarvalid" => HardFaultMode::MemManageMmarValid,
                    "forced_only" => HardFaultMode::ForcedOnly,
                    "none" => HardFaultMode::None,
                    other => {
                        return Err(ErrorInfo::invalid_argument(format!(
                            "未知故障模式 `{other}`"
                        )));
                    }
                };
                let mut scenario = FaultScenario::from_mode(mode);
                scenario.stacked_pc = params.stacked_pc;
                scenario.stacked_lr = params.stacked_lr;
                scenario.bfar = params.bfar;
                scenario.mmfar = params.mmfar;
                scenario.ccr = params.ccr;
                scenario.cpacr = params.cpacr;
                scenario.shcsr = params.shcsr;
                if let Some(n) = params.exception_number {
                    scenario.exception_number = n;
                }
                if let Some(v) = params.use_psp {
                    scenario.use_psp = v;
                }
                if let Some(v) = params.extended_fp {
                    scenario.extended_fp = v;
                }
                let stop = fake.inject_fault_scenario(&scenario)?;
                if let Some(rec) = self.sessions.get_mut(&session_id) {
                    rec.last_stop_reason = Some(stop.reason);
                }
                Ok(json!({
                    "stop_id": stop.stop_id,
                    "reason": stop.reason,
                    "pc": stop.pc,
                }))
            }
            "bump_stop_id_after_reads" => {
                fake.arm_stop_id_bump_after_reads(params.reads.unwrap_or(1));
                Ok(
                    json!({ "armed": "bump_stop_id_after_reads", "reads": params.reads.unwrap_or(1) }),
                )
            }
            "resume_after_reads" => {
                fake.arm_resume_after_reads(params.reads.unwrap_or(1));
                Ok(json!({ "armed": "resume_after_reads", "reads": params.reads.unwrap_or(1) }))
            }
            "push_rtt" => {
                let bytes = if let Some(h) = &params.data_hex {
                    decode_hex_helper(h)?
                } else {
                    params.data_text.clone().unwrap_or_default().into_bytes()
                };
                let ch = params.channel.unwrap_or(0);
                let written = fake.push_rtt_data(ch, &bytes);
                Ok(json!({
                    "written": written,
                    "requested": bytes.len(),
                    "simulated_target_dropped": fake.simulated_target_dropped(),
                }))
            }
            "set_memory_value" => {
                let addr = params
                    .address
                    .ok_or_else(|| ErrorInfo::invalid_argument("set_memory_value 需要 address"))?;
                let bytes = if let Some(h) = &params.data_hex {
                    decode_hex_helper(h)?
                } else {
                    params.data_text.clone().unwrap_or_default().into_bytes()
                };
                fake.set_memory_value(addr, &bytes);
                Ok(json!({ "address": addr, "bytes_written": bytes.len() }))
            }
            "set_psp" => {
                let psp = params
                    .address
                    .ok_or_else(|| ErrorInfo::invalid_argument("set_psp 需要 address（PSP 值）"))?;
                fake.set_psp(psp);
                Ok(json!({ "psp": psp }))
            }
            "set_flash_value" => {
                let addr = params
                    .address
                    .ok_or_else(|| ErrorInfo::invalid_argument("set_flash_value 需要 address"))?;
                let bytes = if let Some(h) = &params.data_hex {
                    decode_hex_helper(h)?
                } else {
                    params.data_text.clone().unwrap_or_default().into_bytes()
                };
                fake.set_flash_value(addr, &bytes);
                Ok(json!({ "address": addr, "bytes_written": bytes.len() }))
            }
            "arm_read_failure" => {
                let addr = params.address.unwrap_or(0x2000_0000);
                fake.arm_read_failure(addr, params.reads.unwrap_or(1));
                Ok(json!({ "address": addr, "reads": params.reads.unwrap_or(1) }))
            }
            other => Err(ErrorInfo::invalid_argument(format!(
                "未知 fake hook 动作 `{other}`"
            ))),
        }
    }

    /// ## `read-mem`
    pub fn read_memory(
        &mut self,
        backend: BackendKind,
        address: u32,
        length: usize,
        opts: &CallOptions,
    ) -> Result<ReadMemoryReport, ErrorInfo> {
        timeout_guard(opts, "read-mem")?;
        let start = Instant::now();
        let session_id = self.resolve_session(backend, opts)?;
        self.ensure_lease(&session_id)?;
        let target_info = self.session(&session_id)?.target.clone();
        crate::range::validate_read_memory(&target_info, address, length)?;
        let stop_before = self.session(&session_id)?.stop_id();

        let bytes = self.run_session_op(&session_id, "read-mem", true, |b| {
            b.read_memory(address, length)
        })?;
        let stop_after = self.session(&session_id)?.stop_id();
        let just_recovered = self
            .recovery
            .state(&session_id)
            .is_some_and(|st| st.just_recovered);
        if stop_after != stop_before && !just_recovered {
            return Err(ErrorInfo::stale_stop_id(stop_before, stop_after));
        }
        let meta = self.evidence_meta(&session_id)?;
        check_elapsed(start, opts, "read-mem")?;

        let (data_hex, artifact, evidence_data) = if bytes.len() > INLINE_READ_MAX_BYTES {
            let summary = format!("{} bytes read from 0x{:08X}", bytes.len(), address);
            let artifact = self.artifacts.store_bytes(summary, Some("bin"), &bytes)?;
            (
                None,
                Some(artifact.clone()),
                EvidenceData::Artifact(artifact),
            )
        } else {
            let hex = hex_encode(&bytes);
            let data = EvidenceData::Inline(json!({
                "address": address,
                "length": bytes.len(),
                "data_hex": hex,
            }));
            (Some(hex), None, data)
        };
        let evidence = build_evidence(&meta, evidence_data, Vec::new())?;

        Ok(ReadMemoryReport {
            session_id,
            stop_id: stop_after,
            address,
            length,
            data_hex,
            artifact,
            evidence,
        })
    }

    /// ## `write-mem`
    ///
    /// L2 RAM / controlled peripheral window requires `--confirm`; hard range
    /// validation (RAM + controlled peripheral window 0x40000000..0x40100000,
    /// <=64KiB, non-zero, no overflow, no Flash/SCS) runs before any backend write.
    pub fn write_memory(
        &mut self,
        backend: BackendKind,
        address: u32,
        data: &[u8],
        opts: &CallOptions,
    ) -> Result<WriteMemoryReport, ErrorInfo> {
        // Hard range gate FIRST so any write outside SRAM/controlled-periph window
        // is uniformly rejected as MEMORY_OUT_OF_RANGE (exit 2) before safety confirm prompts.
        let target_for_range = self
            .opts_session_target(opts)
            .unwrap_or_else(TargetInfo::gd32f303ve);
        crate::range::validate_write_memory(&target_for_range, address, data.len())?;
        let action = Action::WriteMemory {
            address,
            length: u32::try_from(data.len()).unwrap_or(u32::MAX),
        };
        self.enforce_write_policy(backend, opts, &action)?;

        timeout_guard(opts, "write-mem")?;
        let start = Instant::now();
        let session_id = self.resolve_session(backend, opts)?;
        self.ensure_lease(&session_id)?;
        let target_info = self.session(&session_id)?.target.clone();
        crate::range::validate_write_memory(&target_info, address, data.len())?;
        let stop_before = self.session(&session_id)?.stop_id();

        let verified = self.run_session_op(&session_id, "write-mem", false, |b| {
            b.write_memory(address, data)?;
            let readback = b.read_memory(address, data.len())?;
            Ok(readback == data)
        })?;
        let stop_after = self.session(&session_id)?.stop_id();
        let just_recovered = self
            .recovery
            .state(&session_id)
            .is_some_and(|st| st.just_recovered);
        if stop_after != stop_before && !just_recovered {
            return Err(ErrorInfo::stale_stop_id(stop_before, stop_after));
        }
        let meta = self.evidence_meta(&session_id)?;
        check_elapsed(start, opts, "write-mem")?;
        let evidence = build_evidence(
            &meta,
            EvidenceData::Inline(json!({
                "address": address,
                "length": data.len(),
                "bytes_written": data.len(),
                "verified": verified,
            })),
            Vec::new(),
        )?;
        Ok(WriteMemoryReport {
            session_id,
            stop_id: stop_after,
            address,
            length: data.len(),
            bytes_written: data.len(),
            verified,
            evidence,
        })
    }

    /// ## `flash`
    ///
    /// L3 persistent destructive operation. Default policy denies it (exit 4);
    /// in M1 an explicit `--confirm-flash` high-risk flag allows the execution
    /// path (M4 replaces it with limit-file + parameter-bound token).
    #[allow(clippy::too_many_arguments)]
    pub fn flash_program(
        &mut self,
        backend: BackendKind,
        file: String,
        address: u32,
        length: u32,
        opts: &CallOptions,
    ) -> Result<FlashReport, ErrorInfo> {
        let action = Action::FlashProgram {
            file: file.clone(),
            address,
            length,
        };
        self.enforce_write_policy(backend, opts, &action)?;
        timeout_guard(opts, "flash")?;
        let start = Instant::now();
        let session_id = self.resolve_session(backend, opts)?;
        self.ensure_lease(&session_id)?;
        let stop_before = self.session(&session_id)?.stop_id();

        let data = fs::read(&file).map_err(|err| {
            ErrorInfo::invalid_argument(format!("无法读取固件文件 `{file}`：{err}"))
        })?;
        let format = FirmwareFormat::detect(&file, &data);
        let target_info = self.session(&session_id)?.target.clone();
        crate::range::validate_flash_image(&target_info, &file, &data, address, format)?;
        let request = FlashProgramRequest {
            file_path: file.clone(),
            format,
            address,
            length: u32::try_from(data.len()).unwrap_or(u32::MAX),
            data,
        };
        let result = self.run_session_op(&session_id, "flash", false, |b| {
            if !b.capabilities().flash_program {
                return Err(b.unsupported_flash_error("flash_program"));
            }
            b.flash_program(&request)
        })?;
        let stop_after = self.session(&session_id)?.stop_id();
        if let Some(record) = self.sessions.get_mut(&session_id) {
            if stop_after != stop_before {
                record.last_stop_reason = Some(StopReason::Reset);
            }
        }
        let meta = self.evidence_meta(&session_id)?;
        check_elapsed(start, opts, "flash")?;
        let evidence = build_evidence(
            &meta,
            EvidenceData::Inline(json!({
                "action": "flash",
                "file": file,
                "address": address,
                "bytes_written": result.bytes_written,
                "verified": result.verified,
                "stop_id": stop_after,
            })),
            result.warnings.clone(),
        )?;
        Ok(FlashReport {
            session_id,
            stop_id: stop_after,
            file,
            address,
            bytes_written: result.bytes_written,
            verified: result.verified,
            warnings: result.warnings,
            evidence,
        })
    }

    /// ## `erase` (range)
    pub fn flash_erase(
        &mut self,
        backend: BackendKind,
        address: u32,
        length: u32,
        opts: &CallOptions,
    ) -> Result<EraseReport, ErrorInfo> {
        let action = Action::FlashErase { address, length };
        self.enforce_write_policy(backend, opts, &action)?;
        timeout_guard(opts, "erase")?;
        let start = Instant::now();
        if length == 0 {
            return Err(ErrorInfo::invalid_argument("erase 长度必须大于 0"));
        }
        let session_id = self.resolve_session(backend, opts)?;
        self.ensure_lease(&session_id)?;
        let stop_before = self.session(&session_id)?.stop_id();
        let target_info = self.session(&session_id)?.target.clone();
        crate::range::validate_flash_erase_range(&target_info, address, length)?;
        self.run_session_op(&session_id, "erase", false, |b| {
            if !b.capabilities().flash_program {
                return Err(b.unsupported_flash_error("flash_erase"));
            }
            b.flash_erase(address, length)
        })?;
        let stop_after = self.session(&session_id)?.stop_id();
        if let Some(record) = self.sessions.get_mut(&session_id) {
            if stop_after != stop_before {
                record.last_stop_reason = Some(StopReason::Reset);
            }
        }
        let meta = self.evidence_meta(&session_id)?;
        check_elapsed(start, opts, "erase")?;
        let evidence = build_evidence(
            &meta,
            EvidenceData::Inline(json!({
                "action": "erase",
                "address": address,
                "length": length,
                "stop_id": stop_after,
            })),
            Vec::new(),
        )?;
        Ok(EraseReport {
            session_id,
            stop_id: stop_after,
            chip_erase: false,
            address: Some(address),
            length: Some(length),
            verified: true,
            evidence,
        })
    }

    /// ## `erase --all` (chip erase)
    pub fn chip_erase(
        &mut self,
        backend: BackendKind,
        opts: &CallOptions,
    ) -> Result<EraseReport, ErrorInfo> {
        let action = Action::ChipErase;
        self.enforce_write_policy(backend, opts, &action)?;
        if !opts.confirm_chip_erase {
            return Err(ErrorInfo::confirmation_required("chip-erase", ep_safety::SafetyLevel::L3)
                .next_action(
                    "全片擦除会抹掉整片 Flash（含用户数据/参数区/Bootloader 配置）；确认确有必要时请同时加 --confirm-flash --confirm-chip-erase",
                ));
        }
        timeout_guard(opts, "erase")?;
        let start = Instant::now();
        let session_id = self.resolve_session(backend, opts)?;
        self.ensure_lease(&session_id)?;
        let stop_before = self.session(&session_id)?.stop_id();
        self.run_session_op(&session_id, "chip_erase", false, |b| {
            if !b.capabilities().flash_program {
                return Err(b.unsupported_flash_error("chip_erase"));
            }
            b.chip_erase()
        })?;
        let stop_after = self.session(&session_id)?.stop_id();
        if let Some(record) = self.sessions.get_mut(&session_id) {
            if stop_after != stop_before {
                record.last_stop_reason = Some(StopReason::Reset);
            }
        }
        let meta = self.evidence_meta(&session_id)?;
        check_elapsed(start, opts, "erase")?;
        let evidence = build_evidence(
            &meta,
            EvidenceData::Inline(json!({
                "action": "chip_erase",
                "stop_id": stop_after,
            })),
            Vec::new(),
        )?;
        Ok(EraseReport {
            session_id,
            stop_id: stop_after,
            chip_erase: true,
            address: None,
            length: None,
            verified: true,
            evidence,
        })
    }

    /// ## `break set`
    pub fn set_breakpoint(
        &mut self,
        backend: BackendKind,
        address: u32,
        opts: &CallOptions,
    ) -> Result<SetBreakpointReport, ErrorInfo> {
        let action = Action::SetBreakpoint { address };
        self.enforce_write_policy(backend, opts, &action)?;
        timeout_guard(opts, "break set")?;
        let start = Instant::now();
        let session_id = self.resolve_session(backend, opts)?;
        self.ensure_lease(&session_id)?;
        let stop_before = self.session(&session_id)?.stop_id();

        let normalized = address & !1;
        let existing_bps =
            match lock_backend(&self.session(&session_id)?.backend).list_breakpoints() {
                Ok(list) => list,
                Err(err) if err.code == codes::UNSUPPORTED_CAPABILITY => Vec::new(),
                Err(err) => return Err(err),
            };
        let caps = lock_backend(&self.session(&session_id)?.backend).capabilities();
        let hw_limit = usize::try_from(caps.hardware_breakpoints).unwrap_or(0);
        let already_set = existing_bps.contains(&normalized);

        // Precheck: ELF freshness (same stop_id) + code section membership.
        let target_info = self.session(&session_id)?.target.clone();
        let run_before = self.session(&session_id)?.run_state();
        let elf = self.ensure_elf(&session_id, opts)?;
        let mut precheck = crate::reports::BreakPrecheck::default();
        if !target_info.contains_flash(normalized, 2) {
            precheck.warnings.push("BREAKPOINT_OUTSIDE_FLASH: 断点地址不在目标 Flash 区间内（若为 SRAM 软件断点请确认后端支持）".to_owned());
        }
        if let Some(elf) = &elf {
            let in_code = elf.contains_code_address(normalized);
            precheck.in_code_section = Some(in_code);
            if !in_code {
                precheck.hints.push(format!(
                    "断点地址 0x{normalized:08X} 不在 ELF 已知可执行代码段/函数符号区间内（可能被 --gc-sections 回收、内联或地址非代码）"
                ));
            }
            if !elf.has_debug_line() {
                precheck.hints.push(
                    "DWARF_LINE_INFO_MISSING: ELF 缺少 .debug_line，行号/局部变量可能不全；调试建议 -O0 -g（硬件断点本身不受 -O2 限制）".to_owned(),
                );
            }
            if run_before == TargetRunState::Halted {
                let b_arc = self.session(&session_id)?.backend.clone();
                let mut read_mem = |addr: u32, len: usize| -> Result<Vec<u8>, ErrorInfo> {
                    check_shared_snapshot(&b_arc, stop_before, run_before, "break precheck")?;
                    let data = lock_backend(&b_arc).read_memory(addr, len)?;
                    check_shared_snapshot(&b_arc, stop_before, run_before, "break precheck")?;
                    Ok(data)
                };
                if let Ok(check) = elf.compare_flash(
                    target_info.flash_base,
                    target_info.flash_size,
                    &mut read_mem,
                ) {
                    precheck.elf_matches_target = Some(check.elf_matches_target);
                    if !check.elf_matches_target {
                        precheck.warnings.push("ELF_FLASH_MISMATCH".to_owned());
                        precheck.hints.push(
                            "代码已修改或未烧录到当前目标，断点地址可能与运行固件不匹配，请先执行 embedpilot flash 烧录后再设断点".to_owned(),
                        );
                    }
                }
            }
        }

        // Limit check when software breakpoints are not declared/supported.
        if !already_set && hw_limit > 0 && existing_bps.len() >= hw_limit {
            return Err(ErrorInfo::breakpoint_limit(hw_limit).next_action(format!(
                "已达硬件断点上限（{hw_limit} 个），后端未声明软件断点支持。先用 `embedpilot break clear --address <ADDR>` 清除旧断点。precheck hints: {}",
                if precheck.hints.is_empty() { "无".to_owned() } else { precheck.hints.join("；") }
            )));
        }

        let breakpoint = {
            let record = self.session_mut(&session_id)?;
            lock_backend(&record.backend).set_breakpoint(address)?
        };
        let breakpoints = match lock_backend(&self.session(&session_id)?.backend).list_breakpoints()
        {
            Ok(list) => list,
            Err(err) if err.code == codes::UNSUPPORTED_CAPABILITY => vec![breakpoint.address],
            Err(err) => return Err(err),
        };
        let stop_after = self.session(&session_id)?.stop_id();
        if stop_after != stop_before {
            return Err(ErrorInfo::stale_stop_id(stop_before, stop_after));
        }
        let meta = self.evidence_meta(&session_id)?;
        check_elapsed(start, opts, "break set")?;
        let evidence = build_evidence(
            &meta,
            EvidenceData::Inline(json!({
                "action": "set_breakpoint",
                "address": breakpoint.address,
                "index": breakpoint.index,
                "breakpoints": breakpoints,
                "precheck": precheck,
            })),
            precheck.warnings.clone(),
        )?;
        Ok(SetBreakpointReport {
            session_id,
            stop_id: stop_after,
            breakpoint,
            breakpoints,
            precheck,
            evidence,
        })
    }

    /// ## `break clear`
    pub fn clear_breakpoint(
        &mut self,
        backend: BackendKind,
        address: u32,
        opts: &CallOptions,
    ) -> Result<ClearBreakpointReport, ErrorInfo> {
        let action = Action::ClearBreakpoint { address };
        self.enforce_write_policy(backend, opts, &action)?;
        timeout_guard(opts, "break clear")?;
        let start = Instant::now();
        let session_id = self.resolve_session(backend, opts)?;
        self.ensure_lease(&session_id)?;
        let stop_before = self.session(&session_id)?.stop_id();

        {
            let record = self.session_mut(&session_id)?;
            lock_backend(&record.backend).clear_breakpoint(address)?;
        }
        let breakpoints = match lock_backend(&self.session(&session_id)?.backend).list_breakpoints()
        {
            Ok(list) => list,
            Err(err) if err.code == codes::UNSUPPORTED_CAPABILITY => Vec::new(),
            Err(err) => return Err(err),
        };
        let stop_after = self.session(&session_id)?.stop_id();
        if stop_after != stop_before {
            return Err(ErrorInfo::stale_stop_id(stop_before, stop_after));
        }
        let meta = self.evidence_meta(&session_id)?;
        check_elapsed(start, opts, "break clear")?;
        let evidence = build_evidence(
            &meta,
            EvidenceData::Inline(json!({
                "action": "clear_breakpoint",
                "address": address & !1,
                "breakpoints": breakpoints,
            })),
            Vec::new(),
        )?;
        Ok(ClearBreakpointReport {
            session_id,
            stop_id: stop_after,
            address: address & !1,
            breakpoints,
            evidence,
        })
    }

    /// ## `break list`
    pub fn list_breakpoints(
        &mut self,
        backend: BackendKind,
        opts: &CallOptions,
    ) -> Result<BreakpointListReport, ErrorInfo> {
        timeout_guard(opts, "break list")?;
        let start = Instant::now();
        let session_id = self.resolve_session(backend, opts)?;
        self.ensure_lease(&session_id)?;
        let stop_before = self.session(&session_id)?.stop_id();
        let breakpoints = lock_backend(&self.session(&session_id)?.backend).list_breakpoints()?;
        let stop_after = self.session(&session_id)?.stop_id();
        if stop_after != stop_before {
            return Err(ErrorInfo::stale_stop_id(stop_before, stop_after));
        }
        let meta = self.evidence_meta(&session_id)?;
        check_elapsed(start, opts, "break list")?;
        let evidence = build_evidence(
            &meta,
            EvidenceData::Inline(json!({ "breakpoints": breakpoints })),
            Vec::new(),
        )?;
        Ok(BreakpointListReport {
            session_id,
            stop_id: stop_after,
            breakpoints,
            evidence,
        })
    }

    /// ## `--dry-run` plan
    pub fn plan(
        &self,
        backend: BackendKind,
        command: &str,
        action: Action,
        session: Option<&SessionId>,
    ) -> PlanReport {
        let target = self.target_for_plan(backend, session);
        let safety = self.classifier.classify(&action, target.as_ref());
        PlanReport {
            dry_run: true,
            command: command.to_owned(),
            action,
            safety,
            target,
            session_id: session.cloned(),
            note: "dry-run：未访问或修改目标；P0 防呆策略：L2 需显式 --confirm，L3 烧录/范围擦除需 --confirm-flash，全片擦除另需 --confirm-chip-erase，L4 始终禁用（无令牌交换）".to_owned(),
        }
    }

    /// Structured error for P0 commands whose capability lands in a later milestone.
    pub fn feature_unimplemented(&self, feature: &str, milestone: &str) -> ErrorInfo {
        ErrorInfo::feature_unimplemented(feature, milestone)
    }

    fn enforce_write_policy(
        &self,
        backend: BackendKind,
        opts: &CallOptions,
        action: &Action,
    ) -> Result<(), ErrorInfo> {
        let target = self.target_for_plan(backend, opts.session.as_ref());
        let assessment = self.classifier.classify(action, target.as_ref());
        match assessment.level {
            ep_safety::SafetyLevel::L0 | ep_safety::SafetyLevel::L1 => {
                if assessment.decision == SafetyDecision::Allow {
                    Ok(())
                } else {
                    Err(ErrorInfo::safety_denied(action.name(), assessment.level))
                }
            }
            ep_safety::SafetyLevel::L2 => match assessment.decision {
                SafetyDecision::Allow => Ok(()),
                SafetyDecision::RequireConfirmation => {
                    if opts.confirm {
                        Ok(())
                    } else {
                        Err(ErrorInfo::confirmation_required(
                            action.name(),
                            assessment.level,
                        ))
                    }
                }
                SafetyDecision::Deny => {
                    Err(ErrorInfo::safety_denied(action.name(), assessment.level))
                }
            },
            ep_safety::SafetyLevel::L3 => match assessment.decision {
                SafetyDecision::Allow => Ok(()),
                SafetyDecision::Deny | SafetyDecision::RequireConfirmation => {
                    if opts.confirm_flash {
                        Ok(())
                    } else if assessment.decision == SafetyDecision::RequireConfirmation {
                        Err(ErrorInfo::confirmation_required(
                            action.name(),
                            assessment.level,
                        ))
                    } else {
                        Err(ErrorInfo::safety_denied(action.name(), assessment.level))
                    }
                }
            },
            // L4 host escape hatches stay disabled in M1.
            ep_safety::SafetyLevel::L4 => {
                Err(ErrorInfo::safety_denied(action.name(), assessment.level))
            }
        }
    }

    pub(crate) fn opts_session_target(&self, opts: &CallOptions) -> Option<TargetInfo> {
        if let Some(sid) = &opts.session {
            if let Some(rec) = self.sessions.get(sid) {
                return Some(rec.target.clone());
            }
        }
        self.session_id_hint(opts)
            .and_then(|id| self.sessions.get(&id).map(|r| r.target.clone()))
    }

    fn target_for_plan(
        &self,
        backend: BackendKind,
        session: Option<&SessionId>,
    ) -> Option<TargetInfo> {
        if let Some(id) = session {
            if let Some(record) = self.sessions.get(id) {
                return Some(record.target.clone());
            }
        }
        self.registry.describe(backend).map(|desc| desc.target)
    }

    pub(crate) fn resolve_session(
        &mut self,
        backend: BackendKind,
        opts: &CallOptions,
    ) -> Result<SessionId, ErrorInfo> {
        if let Some(requested) = &opts.session {
            if self.sessions.contains_key(requested) {
                return Ok(requested.clone());
            }
            if backend == BackendKind::Fake && self.registry.get(BackendKind::Fake).is_some() {
                return self.materialize_fake_session(Some(requested.clone()), opts);
            }
            return Err(ErrorInfo::session_not_found(requested));
        }

        match self.sessions.len() {
            0 => {
                if backend == BackendKind::Fake && self.registry.get(BackendKind::Fake).is_some() {
                    self.materialize_fake_session(None, opts)
                } else {
                    Err(ErrorInfo::not_connected())
                }
            }
            1 => Ok(self
                .sessions
                .keys()
                .next()
                .expect("sessions.len() == 1")
                .clone()),
            _ => Err(ErrorInfo::session_required()),
        }
    }

    /// Single-shot helper: materialize a fake session when a CLI invocation
    /// targets `--backend fake` without a prior `connect`.
    fn materialize_fake_session(
        &mut self,
        requested: Option<SessionId>,
        opts: &CallOptions,
    ) -> Result<SessionId, ErrorInfo> {
        let descriptor = self
            .registry
            .describe(BackendKind::Fake)
            .ok_or_else(|| ErrorInfo::backend_unimplemented("fake"))?;
        let selector = ProbeSelector {
            serial: opts.probe.clone(),
            target_part: opts.target.clone(),
        };
        let mut backend = self.registry.open(BackendKind::Fake, &selector)?;
        let probe_serial = backend
            .probe_serial()
            .map(str::to_owned)
            .or_else(|| opts.probe.clone())
            .or_else(|| descriptor.serial.clone());
        let probe_key = probe_key_for(BackendKind::Fake, probe_serial.as_deref());
        let session_id = requested.unwrap_or_else(SessionId::generate);
        let lease = self.leases.acquire(&probe_key, &session_id)?;
        let connect_info = match backend.connect() {
            Ok(info) => info,
            Err(err) => {
                self.leases.release(&probe_key, &session_id);
                return Err(err);
            }
        };
        let target = connect_info.target;
        let backend_info = BackendInfo {
            kind: descriptor.kind,
            name: descriptor.backend_name,
            implementation: descriptor.implementation,
            version: descriptor.version,
            serial: probe_serial.clone(),
            transport: descriptor.transport,
            description: descriptor.description,
        };
        let record = SessionRecord {
            session_id: session_id.clone(),
            backend_kind: BackendKind::Fake,
            probe_key,
            probe_serial,
            backend: Arc::new(std::sync::Mutex::new(backend)),
            target,
            backend_info,
            lease_id: lease.lease_id,
            last_stop_reason: Some(connect_info.stop.reason),
            attach_only: opts.attach_only,
            extra_warnings: Vec::new(),
            elf_path: None,
            elf_cache: None,
            svd_path: None,
            svd_cache: None,
        };
        self.sessions.insert(session_id.clone(), record);
        self.publish_session_event(&session_id, "connect");
        Ok(session_id)
    }

    pub(crate) fn session_id_hint(&self, opts: &CallOptions) -> Option<SessionId> {
        if let Some(id) = &opts.session {
            return Some(id.clone());
        }
        if self.sessions.len() == 1 {
            return self.sessions.keys().next().cloned();
        }
        None
    }

    pub(crate) fn session(&self, id: &SessionId) -> Result<&SessionRecord, ErrorInfo> {
        self.sessions
            .get(id)
            .ok_or_else(|| ErrorInfo::session_not_found(id))
    }

    pub(crate) fn session_mut(&mut self, id: &SessionId) -> Result<&mut SessionRecord, ErrorInfo> {
        self.sessions
            .get_mut(id)
            .ok_or_else(|| ErrorInfo::session_not_found(id))
    }

    pub(crate) fn ensure_lease(&mut self, session_id: &SessionId) -> Result<(), ErrorInfo> {
        self.recovery.ensure_healthy_or_fail(session_id)?;
        let probe_key = self.session(session_id)?.probe_key.clone();
        self.leases.renew(&probe_key, session_id).map(|_| ())
    }

    /// Run a single backend call under bounded session recovery.
    pub(crate) fn run_session_op<R, F>(
        &mut self,
        session_id: &SessionId,
        label: &str,
        allow_retry: bool,
        op: F,
    ) -> Result<R, ErrorInfo>
    where
        F: FnMut(&mut dyn ep_probe::ProbeBackend) -> Result<R, ErrorInfo>,
    {
        let backend = self.session(session_id)?.backend.clone();
        let ram_base = self.session(session_id)?.target.ram_base;
        let attach_only = self.session(session_id)?.attach_only;
        let res = self.recovery.run_with_recovery(
            session_id,
            &backend,
            ram_base,
            attach_only,
            label,
            allow_retry,
            op,
        );
        if res.is_ok()
            && matches!(
                label,
                "halt" | "run" | "step" | "reset" | "connect" | "disconnect"
            )
        {
            self.publish_session_event(session_id, label);
        }
        res
    }

    /// Observe transport failures from multi-read composite operations
    /// (`state`, `diagnose`, `symbol`, `periph_read`) so consecutive composite
    /// failures also freeze the session without loops.
    pub(crate) fn observe_transport_result<T>(
        &mut self,
        session_id: &SessionId,
        result: &Result<T, ErrorInfo>,
    ) {
        match result {
            Ok(_) => self.recovery.record_transport_success(session_id),
            Err(err) if crate::recovery::is_transport_failure(err) => {
                self.recovery
                    .record_transport_failure_for_multi(session_id, &err.code);
            }
            Err(_) => {}
        }
    }

    #[allow(clippy::type_complexity)]
    fn load_optional_artifacts(
        &self,
        opts: &CallOptions,
    ) -> Result<
        (
            Option<PathBuf>,
            Option<Arc<LoadedElf>>,
            Option<PathBuf>,
            Option<Arc<SvdDevice>>,
        ),
        ErrorInfo,
    > {
        let elf_path = opts.elf.as_deref().map(str::trim).filter(|s| !s.is_empty());
        let (elf_path, elf_cache) = if let Some(raw) = elf_path {
            let loaded = load_elf_file(Path::new(raw))?;
            let path = loaded.image_info().path.clone();
            (Some(path), Some(Arc::new(loaded)))
        } else {
            (None, None)
        };
        let svd_raw = opts.svd.as_deref().map(str::trim).filter(|s| !s.is_empty());
        let (svd_path, svd_cache) = if let Some(raw) = svd_raw {
            let path = PathBuf::from(raw);
            let dev = load_svd_file(&path)?;
            let canonical = fs::canonicalize(&path).unwrap_or(path);
            (Some(canonical), Some(Arc::new(dev)))
        } else {
            (None, None)
        };
        Ok((elf_path, elf_cache, svd_path, svd_cache))
    }

    pub(crate) fn ensure_elf(
        &mut self,
        session_id: &SessionId,
        opts: &CallOptions,
    ) -> Result<Option<Arc<LoadedElf>>, ErrorInfo> {
        let requested = opts
            .elf
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let record = self.session_mut(session_id)?;
        if let Some(raw) = requested {
            let path = PathBuf::from(&raw);
            let canonical = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
            let needs_reload =
                record.elf_path.as_ref() != Some(&canonical) || record.elf_cache.is_none();
            if needs_reload {
                let loaded = load_elf_file(&path)?;
                record.elf_path = Some(loaded.image_info().path.clone());
                record.elf_cache = Some(Arc::new(loaded));
            }
            return Ok(record.elf_cache.clone());
        }
        Ok(record.elf_cache.clone())
    }

    fn ensure_svd(
        &mut self,
        session_id: Option<&SessionId>,
        opts: &CallOptions,
        required: bool,
    ) -> Result<Option<(PathBuf, Arc<SvdDevice>)>, ErrorInfo> {
        let requested = opts
            .svd
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if let Some(raw) = requested {
            let path = PathBuf::from(&raw);
            if let Some(sid) = session_id {
                let record = self.session_mut(sid)?;
                let canonical = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
                if record.svd_path.as_ref() != Some(&canonical) || record.svd_cache.is_none() {
                    let dev = load_svd_file(&path)?;
                    record.svd_path = Some(canonical);
                    record.svd_cache = Some(Arc::new(dev));
                }
                let cache = record.svd_cache.clone();
                let stored_path = record.svd_path.clone().unwrap_or(path);
                return Ok(cache.map(|dev| (stored_path, dev)));
            }
            let dev = Arc::new(load_svd_file(&path)?);
            return Ok(Some((path, dev)));
        }
        if let Some(sid) = session_id {
            let record = self.session(sid)?;
            if let (Some(path), Some(cache)) = (&record.svd_path, &record.svd_cache) {
                return Ok(Some((path.clone(), Arc::clone(cache))));
            }
        }
        let env_configured = std::env::var("EMBEDPILOT_SVD")
            .ok()
            .is_some_and(|v| !v.trim().is_empty())
            || std::env::var("EMBEDPILOT_CMSIS_PACK_DIR")
                .ok()
                .is_some_and(|v| !v.trim().is_empty());
        if !env_configured && !required {
            return Ok(None);
        }
        let target_part = opts.target.as_deref().unwrap_or("GD32F303VE");
        let resolved = match resolve_svd_path(None, Some(target_part)) {
            Ok(path) => path,
            Err(err) if !required => {
                let _ = err;
                return Ok(None);
            }
            Err(err) => return Err(err),
        };
        let dev = Arc::new(load_svd_file(&resolved)?);
        if let Some(sid) = session_id {
            if let Some(record) = self.sessions.get_mut(sid) {
                record.svd_path = Some(resolved.clone());
                record.svd_cache = Some(Arc::clone(&dev));
            }
        }
        Ok(Some((resolved, dev)))
    }

    pub(crate) fn build_evidence_auto(
        &mut self,
        meta: &EvidenceMeta,
        value: serde_json::Value,
        extra_warnings: Vec<String>,
        summary: &str,
    ) -> Result<Evidence, ErrorInfo> {
        let bytes = serde_json::to_vec(&value)
            .map_err(|err| ErrorInfo::internal(format!("evidence 序列化失败：{err}")))?;
        if bytes.len() > ep_core::MAX_INLINE_DATA_BYTES {
            let artifact = self
                .artifacts
                .store_bytes(summary.to_owned(), Some("json"), &bytes)?;
            build_evidence(meta, EvidenceData::Artifact(artifact), extra_warnings)
        } else {
            build_evidence(meta, EvidenceData::Inline(value), extra_warnings)
        }
    }

    pub(crate) fn evidence_meta(&self, session_id: &SessionId) -> Result<EvidenceMeta, ErrorInfo> {
        let record = self.session(session_id)?;
        let mut warnings = lock_backend(&record.backend).backend_warnings();
        if record.backend_kind == BackendKind::Fake {
            warnings.insert(0, FAKE_WARNING.to_owned());
        }
        for warning in &record.extra_warnings {
            if !warnings.contains(warning) {
                warnings.push(warning.clone());
            }
        }
        Ok(EvidenceMeta {
            session_id: record.session_id.clone(),
            stop_id: record.stop_id(),
            probe_serial: record.probe_serial.clone(),
            target_part: record.target.part.clone(),
            backend_kind: record.backend_kind,
            backend_name: lock_backend(&record.backend).backend_name().to_owned(),
            warnings,
        })
    }
}

fn default_audit_override() -> Option<PathBuf> {
    if std::env::var_os(crate::audit::AUDIT_ENV_DIR).is_some() {
        return None;
    }
    if cfg!(test) {
        Some(
            std::env::temp_dir().join(format!("embedpilot-unit-test-audit-{}", std::process::id())),
        )
    } else {
        None
    }
}

fn check_snapshot_state(
    record: &SessionRecord,
    stop_before: StopId,
    run_before: TargetRunState,
    label: &str,
) -> Result<(), ErrorInfo> {
    let stop_after = record.stop_id();
    let run_after = record.run_state();
    if stop_after != stop_before || run_after != run_before {
        return Err(ErrorInfo::mixed_stop_state(
            stop_before,
            stop_after,
            run_after != run_before,
            &format!("{label} 抓取期间目标状态发生变化"),
        ));
    }
    Ok(())
}

/// Parameters for the test-only `debug_fake_hook` RPC.
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct FakeHookParams {
    pub action: String,
    #[serde(default)]
    pub session: Option<SessionId>,
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub stacked_pc: Option<u32>,
    #[serde(default)]
    pub stacked_lr: Option<u32>,
    #[serde(default)]
    pub bfar: Option<u32>,
    #[serde(default)]
    pub mmfar: Option<u32>,
    #[serde(default)]
    pub ccr: Option<u32>,
    #[serde(default)]
    pub cpacr: Option<u32>,
    #[serde(default)]
    pub shcsr: Option<u32>,
    #[serde(default)]
    pub exception_number: Option<u16>,
    #[serde(default)]
    pub use_psp: Option<bool>,
    #[serde(default)]
    pub extended_fp: Option<bool>,
    #[serde(default)]
    pub reads: Option<usize>,
    #[serde(default)]
    pub channel: Option<usize>,
    #[serde(default)]
    pub data_text: Option<String>,
    #[serde(default)]
    pub data_hex: Option<String>,
    #[serde(default)]
    pub address: Option<u32>,
}

fn probe_key_for(kind: BackendKind, serial: Option<&str>) -> String {
    format!("{}:{}", kind.as_str(), serial.unwrap_or("default"))
}

fn normalized_identity(raw: Option<&str>) -> Option<String> {
    raw.and_then(|value| {
        let (_, serial) = split_selector(value);
        serial
            .map(|sn| sn.trim().to_owned())
            .filter(|sn| !sn.is_empty())
    })
}

pub(crate) fn timeout_guard(opts: &CallOptions, label: &str) -> Result<(), ErrorInfo> {
    if opts.timeout.is_zero() {
        return Err(ErrorInfo::timeout(format!(
            "{label} 超时：--timeout 0（零时间预算，模拟超时）"
        )));
    }
    Ok(())
}

fn check_elapsed(start: Instant, opts: &CallOptions, label: &str) -> Result<(), ErrorInfo> {
    let elapsed = start.elapsed();
    if elapsed > opts.timeout {
        return Err(ErrorInfo::timeout(format!(
            "{label} 超过超时预算 {} ms（实际耗时 {} ms）",
            opts.timeout.as_millis(),
            elapsed.as_millis()
        )));
    }
    Ok(())
}

pub(crate) fn build_evidence(
    meta: &EvidenceMeta,
    data: EvidenceData,
    extra_warnings: Vec<String>,
) -> Result<Evidence, ErrorInfo> {
    let confidence = if meta.backend_kind == BackendKind::Fake {
        ep_core::Confidence::Medium
    } else {
        ep_core::Confidence::High
    };
    let mut builder = Evidence::builder(
        meta.session_id.clone(),
        meta.stop_id,
        format!("{} ({})", meta.backend_kind.as_str(), meta.backend_name),
    )
    .confidence(confidence)
    .target_part(meta.target_part.clone())
    .warnings(meta.warnings.clone());
    if let Some(serial) = &meta.probe_serial {
        builder = builder.probe_serial(serial.clone());
    }
    for warning in extra_warnings {
        builder = builder.warning(warning);
    }
    builder = match data {
        EvidenceData::Inline(value) => builder.inline_data(value),
        EvidenceData::Artifact(artifact) => builder.artifact_data(artifact),
    };
    builder
        .build()
        .map_err(|err| ErrorInfo::internal(format!("evidence build failed: {err}")))
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

fn decode_hex_helper(raw: &str) -> Result<Vec<u8>, ErrorInfo> {
    let clean: String = raw
        .trim()
        .trim_start_matches("0x")
        .trim_start_matches("0X")
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '_')
        .collect();
    if clean.len() % 2 != 0 {
        return Err(ErrorInfo::invalid_argument("hex 字符串长度须为偶数"));
    }
    let mut out = Vec::with_capacity(clean.len() / 2);
    for pair in clean.as_bytes().chunks(2) {
        let s =
            std::str::from_utf8(pair).map_err(|e| ErrorInfo::invalid_argument(e.to_string()))?;
        out.push(
            u8::from_str_radix(s, 16).map_err(|e| ErrorInfo::invalid_argument(e.to_string()))?,
        );
    }
    Ok(out)
}
