//! M0 in-process daemon facade.
//!
//! All CLI commands and every backend call go through [`Daemon`]. In M0 the
//! facade lives in-process (no socket/HTTP daemon); M1 swaps its internals for
//! local IPC while keeping the same request/report contracts. The facade owns:
//! - sessions keyed by [`SessionId`]
//! - current `stop_id` (delegated to the session backend)
//! - single-owner probe leases ([`crate::lease::LeaseTable`])
//! - the safety gate applied before any mutating backend call
//! - evidence construction (inline vs artifact reference)

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use ep_core::{
    codes, BackendInfo, BackendKind, ErrorCategory, ErrorInfo, Evidence, EvidenceData, SessionId,
    StopId, StopInfo, StopReason, TargetInfo, TargetRunState,
};
use ep_probe::{BackendRegistry, ProbeBackend, ProbeSelector};
use ep_safety::{Action, SafetyClassifier, SafetyDecision, SafetyPolicy};
use serde_json::json;

use crate::artifact::ArtifactStore;
use crate::lease::LeaseTable;
use crate::reports::{
    BreakpointListReport, CheckStatus, ClearBreakpointReport, ConnectReport, DiagnoseReport,
    DisconnectReport, DoctorCheck, DoctorReport, PlanReport, ReadMemoryReport, SetBreakpointReport,
    StateReport, TargetControlReport, WriteMemoryReport,
};

/// Reads up to this many bytes are returned inline as hex in `--json`.
/// Larger reads are written to an artifact file and returned as a reference.
pub const INLINE_READ_MAX_BYTES: usize = 256;

const FAKE_WARNING: &str = "M0 FakeBackend 模拟数据，非真实硬件读数";

/// Per-call options passed from the CLI (or future RPC layer) to the daemon.
#[derive(Debug, Clone)]
pub struct CallOptions {
    /// Command timeout budget.
    pub timeout: Duration,
    /// Explicit session id (`--session` / `EMBEDPILOT_SESSION`).
    pub session: Option<SessionId>,
}

impl Default for CallOptions {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(30),
            session: None,
        }
    }
}

impl CallOptions {
    pub fn with_timeout_secs(timeout_secs: u64) -> Self {
        Self {
            timeout: Duration::from_secs(timeout_secs),
            session: None,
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
}

struct SessionRecord {
    session_id: SessionId,
    backend_kind: BackendKind,
    probe_key: String,
    probe_serial: Option<String>,
    backend: Box<dyn ProbeBackend>,
    target: TargetInfo,
    backend_info: BackendInfo,
    lease_id: String,
    last_stop_reason: Option<StopReason>,
}

impl SessionRecord {
    fn stop_id(&self) -> StopId {
        self.backend.current_stop_id()
    }

    fn run_state(&self) -> TargetRunState {
        self.backend.run_state()
    }
}

struct EvidenceMeta {
    session_id: SessionId,
    stop_id: StopId,
    probe_serial: Option<String>,
    target_part: String,
    backend_kind: BackendKind,
    backend_name: String,
    warnings: Vec<String>,
}

/// Core service facade for EmbedPilot.
pub struct Daemon {
    registry: BackendRegistry,
    sessions: HashMap<SessionId, SessionRecord>,
    leases: LeaseTable,
    artifacts: ArtifactStore,
    classifier: SafetyClassifier,
}

impl Default for Daemon {
    fn default() -> Self {
        Self::new()
    }
}

impl Daemon {
    /// Default M0 daemon: default registry (FakeBackend only), default artifact
    /// directory, default safety policy.
    pub fn new() -> Self {
        Self::with_components(
            BackendRegistry::default(),
            ArtifactStore::new(ArtifactStore::default_dir()),
            SafetyPolicy::default(),
        )
    }

    pub fn with_artifact_dir(dir: PathBuf) -> Self {
        Self::with_components(
            BackendRegistry::default(),
            ArtifactStore::new(dir),
            SafetyPolicy::default(),
        )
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
        Self {
            registry,
            sessions: HashMap::new(),
            leases: LeaseTable::default(),
            artifacts: artifact_store,
            classifier: SafetyClassifier::new(policy),
        }
    }

    pub fn classifier(&self) -> &SafetyClassifier {
        &self.classifier
    }

    pub fn active_sessions(&self) -> Vec<SessionId> {
        let mut ids: Vec<SessionId> = self.sessions.keys().cloned().collect();
        ids.sort();
        ids
    }

    /// ## `doctor`
    ///
    /// Read-only self check. For `--backend fake` this performs a real backend
    /// open/connect/capability query against the in-memory simulator and returns
    /// structured JSON with backend info, capabilities, target map and Evidence.
    pub fn doctor(
        &mut self,
        backend: BackendKind,
        opts: &CallOptions,
    ) -> Result<DoctorReport, ErrorInfo> {
        timeout_guard(opts, "doctor")?;
        let start = Instant::now();

        let descriptor = self
            .registry
            .describe(backend)
            .ok_or_else(|| ErrorInfo::backend_unimplemented(backend.as_str()))?;
        let mut backend_impl = self.registry.open(backend, &ProbeSelector::default())?;
        let capabilities = backend_impl.capabilities();
        let target = backend_impl
            .target_info()
            .unwrap_or_else(|| descriptor.target.clone());
        let probe_serial = backend_impl
            .probe_serial()
            .map(str::to_owned)
            .or_else(|| descriptor.serial.clone());
        let probe_key = probe_key_for(backend, probe_serial.as_deref());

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

        if let Err(err) = check_elapsed(start, opts, "doctor") {
            let _ = backend_impl.disconnect();
            return Err(err);
        }
        backend_impl.disconnect()?;

        let backend_name = backend_impl.backend_name().to_owned();
        let mut warnings = backend_impl.backend_warnings();
        if backend == BackendKind::Fake {
            warnings.insert(0, FAKE_WARNING.to_owned());
        }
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
            evidence,
        })
    }

    /// ## `connect`
    ///
    /// Open a backend session, acquire the single-owner probe lease and halt the
    /// target at its reset vector (`stop_id = 1` for a fresh fake session).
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
            let lease = self.leases.acquire(&probe_key, &session_id)?;
            if let Some(record) = self.sessions.get_mut(&session_id) {
                record.lease_id = lease.lease_id.clone();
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
                session_id,
                stop_id: meta.stop_id,
                backend: record.backend_info.clone(),
                capabilities: record.backend.capabilities(),
                target: record.target.clone(),
                probe_serial: record.probe_serial.clone(),
                lease,
                evidence,
            };
            check_elapsed(start, opts, "connect")?;
            return Ok(report);
        }

        let descriptor = self
            .registry
            .describe(backend)
            .ok_or_else(|| ErrorInfo::backend_unimplemented(backend.as_str()))?;
        let mut backend_impl = self.registry.open(backend, &ProbeSelector::default())?;
        let probe_key = probe_key_for(backend, descriptor.serial.as_deref());
        let lease = match self.leases.acquire(&probe_key, &session_id) {
            Ok(lease) => lease,
            Err(err) => {
                let _ = backend_impl.disconnect();
                return Err(err);
            }
        };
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
            .or_else(|| descriptor.serial.clone());
        let backend_name = backend_impl.backend_name().to_owned();
        let mut warnings = backend_impl.backend_warnings();
        if backend == BackendKind::Fake {
            warnings.insert(0, FAKE_WARNING.to_owned());
        }
        let meta = EvidenceMeta {
            session_id: session_id.clone(),
            stop_id: stop.stop_id,
            probe_serial: probe_serial.clone(),
            target_part: target.part.clone(),
            backend_kind: backend,
            backend_name: backend_name.clone(),
            warnings,
        };
        let evidence = match build_evidence(
            &meta,
            EvidenceData::Inline(json!({
                "target_part": target.part,
                "pc": stop.pc,
                "stop_reason": stop.reason,
                "lease_id": lease.lease_id,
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
        let record = SessionRecord {
            session_id: session_id.clone(),
            backend_kind: backend,
            probe_key,
            probe_serial: probe_serial.clone(),
            backend: backend_impl,
            target: target.clone(),
            backend_info: backend_info.clone(),
            lease_id: lease.lease_id.clone(),
            last_stop_reason: Some(stop.reason),
        };
        self.sessions.insert(session_id.clone(), record);

        Ok(ConnectReport {
            session_id,
            stop_id: stop.stop_id,
            backend: backend_info,
            capabilities,
            target,
            probe_serial,
            lease,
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
        {
            let record = self.session_mut(&session_id)?;
            record.backend.disconnect()?;
        }
        self.leases.release(&probe_key, &session_id);
        self.sessions.remove(&session_id);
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

        let stop = {
            let record = self.session_mut(&session_id)?;
            record.backend.halt()?
        };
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
        let stop_before = self.session(&session_id)?.stop_id();
        {
            let record = self.session_mut(&session_id)?;
            record.backend.resume()?;
            record.last_stop_reason = None;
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

        let stop = {
            let record = self.session_mut(&session_id)?;
            let mut last: Option<StopInfo> = None;
            for _ in 0..count {
                let current = record.backend.step()?;
                let hit_breakpoint = current.reason == StopReason::Breakpoint;
                last = Some(current);
                if hit_breakpoint {
                    break;
                }
            }
            last.ok_or_else(|| ErrorInfo::internal("step 未产生停止结果"))?
        };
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

        let stop = {
            let record = self.session_mut(&session_id)?;
            record.backend.reset()?
        };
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
    pub fn state(
        &mut self,
        backend: BackendKind,
        opts: &CallOptions,
    ) -> Result<StateReport, ErrorInfo> {
        timeout_guard(opts, "state")?;
        let start = Instant::now();
        let session_id = self.resolve_session(backend, opts)?;
        self.ensure_lease(&session_id)?;
        let stop_before = self.session(&session_id)?.stop_id();
        let run_state = self.session(&session_id)?.run_state();

        let breakpoints = match self.session(&session_id)?.backend.list_breakpoints() {
            Ok(list) => list,
            Err(err) if err.code == codes::UNSUPPORTED_CAPABILITY => Vec::new(),
            Err(err) => return Err(err),
        };

        let (registers, fault_registers, exception_frame) = if run_state == TargetRunState::Halted {
            let record = self.session_mut(&session_id)?;
            let regs = record.backend.read_core_registers()?;
            let fault = match record.backend.read_fault_registers() {
                Ok(fault) => Some(fault),
                Err(err) if err.code == codes::UNSUPPORTED_CAPABILITY => None,
                Err(err) => return Err(err),
            };
            let frame = match record.backend.read_exception_frame() {
                Ok(frame) => frame,
                Err(err) if err.code == codes::UNSUPPORTED_CAPABILITY => None,
                Err(err) => return Err(err),
            };
            (Some(regs), fault, frame)
        } else {
            (None, None, None)
        };

        let stop_after = self.session(&session_id)?.stop_id();
        if stop_after != stop_before {
            return Err(ErrorInfo::stale_stop_id(stop_before, stop_after));
        }
        let stop_reason = self.session(&session_id)?.last_stop_reason;
        let meta = self.evidence_meta(&session_id)?;
        check_elapsed(start, opts, "state")?;

        let pc = registers.as_ref().map(|regs| regs.pc);
        let fault_detected = fault_registers
            .as_ref()
            .is_some_and(ep_core::FaultRegisters::has_fault)
            || stop_reason == Some(StopReason::HardFault);
        let evidence = build_evidence(
            &meta,
            EvidenceData::Inline(json!({
                "state": run_state,
                "stop_reason": stop_reason,
                "pc": pc,
                "fault_detected": fault_detected,
                "breakpoints": breakpoints,
            })),
            Vec::new(),
        )?;

        Ok(StateReport {
            session_id,
            stop_id: stop_after,
            state: run_state,
            stop_reason,
            registers,
            fault_registers,
            exception_frame,
            breakpoints,
            evidence,
        })
    }

    /// ## `diagnose`
    ///
    /// M0 returns raw fault registers + stacked exception frame as evidence.
    /// Bit-field decoding, PC-to-source mapping and ranked hypotheses land in M2.
    pub fn diagnose(
        &mut self,
        backend: BackendKind,
        opts: &CallOptions,
    ) -> Result<DiagnoseReport, ErrorInfo> {
        timeout_guard(opts, "diagnose")?;
        let start = Instant::now();
        let session_id = self.resolve_session(backend, opts)?;
        self.ensure_lease(&session_id)?;
        let stop_before = self.session(&session_id)?.stop_id();
        let run_state = self.session(&session_id)?.run_state();
        if run_state != TargetRunState::Halted {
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
            let record = self.session_mut(&session_id)?;
            let regs = record.backend.read_core_registers()?;
            let fault = match record.backend.read_fault_registers() {
                Ok(fault) => fault,
                Err(err) if err.code == codes::UNSUPPORTED_CAPABILITY => {
                    extra_warnings
                        .push("后端不支持故障寄存器读取，fault_registers 以 0 表示".to_owned());
                    ep_core::FaultRegisters::default()
                }
                Err(err) => return Err(err),
            };
            let frame = match record.backend.read_exception_frame() {
                Ok(frame) => frame,
                Err(err) if err.code == codes::UNSUPPORTED_CAPABILITY => None,
                Err(err) => return Err(err),
            };
            (regs, fault, frame)
        };

        let stop_after = self.session(&session_id)?.stop_id();
        if stop_after != stop_before {
            return Err(ErrorInfo::stale_stop_id(stop_before, stop_after));
        }
        let stop_reason = self.session(&session_id)?.last_stop_reason;
        let meta = self.evidence_meta(&session_id)?;
        check_elapsed(start, opts, "diagnose")?;

        let fault_detected = fault_registers.has_fault()
            || stop_reason == Some(StopReason::HardFault)
            || exception_frame.is_some();
        let evidence = build_evidence(
            &meta,
            EvidenceData::Inline(json!({
                "fault_detected": fault_detected,
                "stop_id": stop_after,
                "pc": registers.pc,
                "cfsr": format!("0x{:08X}", fault_registers.cfsr),
                "hfsr": format!("0x{:08X}", fault_registers.hfsr),
                "bfar": format!("0x{:08X}", fault_registers.bfar),
                "exception_frame_present": exception_frame.is_some(),
            })),
            extra_warnings,
        )?;

        Ok(DiagnoseReport {
            session_id,
            stop_id: stop_after,
            state: run_state,
            stop_reason,
            fault_detected,
            fault_registers,
            exception_frame,
            pc: Some(registers.pc),
            note: "M0 仅返回原始故障寄存器与异常栈帧；逐位解码、PC→源码行与排序假设将在 M2 实现"
                .to_owned(),
            evidence,
        })
    }

    /// ## `read-mem`
    ///
    /// Small reads (<= [`INLINE_READ_MAX_BYTES`]) return hex inline; larger reads
    /// are stored as artifact files and returned as `{ summary, file, artifact_id }`.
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
        let stop_before = self.session(&session_id)?.stop_id();

        let bytes = {
            let record = self.session_mut(&session_id)?;
            record.backend.read_memory(address, length)?
        };
        let stop_after = self.session(&session_id)?.stop_id();
        if stop_after != stop_before {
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
    /// L2 (RAM) requires confirmation and L3 (Flash) is denied by default; the
    /// safety gate runs before any backend call. With an explicit allow policy
    /// (tests/M4 configuration) the write is performed and verified by readback.
    pub fn write_memory(
        &mut self,
        backend: BackendKind,
        address: u32,
        data: &[u8],
        opts: &CallOptions,
    ) -> Result<WriteMemoryReport, ErrorInfo> {
        let action = Action::WriteMemory {
            address,
            length: u32::try_from(data.len()).unwrap_or(u32::MAX),
        };
        self.enforce_write_policy(backend, opts.session.as_ref(), &action)?;

        timeout_guard(opts, "write-mem")?;
        let start = Instant::now();
        let session_id = self.resolve_session(backend, opts)?;
        self.ensure_lease(&session_id)?;
        let stop_before = self.session(&session_id)?.stop_id();

        let verified = {
            let record = self.session_mut(&session_id)?;
            record.backend.write_memory(address, data)?;
            let readback = record.backend.read_memory(address, data.len())?;
            readback == data
        };
        let stop_after = self.session(&session_id)?.stop_id();
        if stop_after != stop_before {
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
    /// `--dry-run` uses [`Daemon::plan`] instead. The flash algorithm is M1 work.
    pub fn flash_program(
        &mut self,
        backend: BackendKind,
        file: String,
        address: u32,
        length: u32,
        opts: &CallOptions,
    ) -> Result<(), ErrorInfo> {
        let action = Action::FlashProgram {
            file,
            address,
            length,
        };
        self.enforce_write_policy(backend, opts.session.as_ref(), &action)?;
        timeout_guard(opts, "flash")?;
        Err(ErrorInfo::feature_unimplemented("flash program", "M1"))
    }

    /// ## `erase`
    pub fn flash_erase(
        &mut self,
        backend: BackendKind,
        address: u32,
        length: u32,
        opts: &CallOptions,
    ) -> Result<(), ErrorInfo> {
        let action = Action::FlashErase { address, length };
        self.enforce_write_policy(backend, opts.session.as_ref(), &action)?;
        timeout_guard(opts, "erase")?;
        Err(ErrorInfo::feature_unimplemented("flash erase", "M1"))
    }

    pub fn chip_erase(
        &mut self,
        backend: BackendKind,
        opts: &CallOptions,
    ) -> Result<(), ErrorInfo> {
        let action = Action::ChipErase;
        self.enforce_write_policy(backend, opts.session.as_ref(), &action)?;
        timeout_guard(opts, "erase")?;
        Err(ErrorInfo::feature_unimplemented("chip erase", "M1"))
    }

    /// ## `break set`
    pub fn set_breakpoint(
        &mut self,
        backend: BackendKind,
        address: u32,
        opts: &CallOptions,
    ) -> Result<SetBreakpointReport, ErrorInfo> {
        self.enforce_write_policy(
            backend,
            opts.session.as_ref(),
            &Action::SetBreakpoint { address },
        )?;
        timeout_guard(opts, "break set")?;
        let start = Instant::now();
        let session_id = self.resolve_session(backend, opts)?;
        self.ensure_lease(&session_id)?;
        let stop_before = self.session(&session_id)?.stop_id();

        let breakpoint = {
            let record = self.session_mut(&session_id)?;
            record.backend.set_breakpoint(address)?
        };
        let breakpoints = match self.session(&session_id)?.backend.list_breakpoints() {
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
            })),
            Vec::new(),
        )?;
        Ok(SetBreakpointReport {
            session_id,
            stop_id: stop_after,
            breakpoint,
            breakpoints,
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
        self.enforce_write_policy(
            backend,
            opts.session.as_ref(),
            &Action::ClearBreakpoint { address },
        )?;
        timeout_guard(opts, "break clear")?;
        let start = Instant::now();
        let session_id = self.resolve_session(backend, opts)?;
        self.ensure_lease(&session_id)?;
        let stop_before = self.session(&session_id)?.stop_id();

        {
            let record = self.session_mut(&session_id)?;
            record.backend.clear_breakpoint(address)?;
        }
        let breakpoints = match self.session(&session_id)?.backend.list_breakpoints() {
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
        let breakpoints = self.session(&session_id)?.backend.list_breakpoints()?;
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
    ///
    /// Classify a mutating action through the same safety gate without opening a
    /// session, touching the backend or modifying fake state.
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
            note: "dry-run：未访问或修改目标；安全判定与真实执行使用同一 daemon 安全拦截器（L0/L1 允许，L2 需确认，L3/L4 默认拒绝）"
                .to_owned(),
        }
    }

    /// Structured error for P0 commands whose capability lands in a later milestone.
    pub fn feature_unimplemented(&self, feature: &str, milestone: &str) -> ErrorInfo {
        ErrorInfo::feature_unimplemented(feature, milestone)
    }

    fn enforce_write_policy(
        &self,
        backend: BackendKind,
        session: Option<&SessionId>,
        action: &Action,
    ) -> Result<(), ErrorInfo> {
        let target = self.target_for_plan(backend, session);
        let assessment = self.classifier.classify(action, target.as_ref());
        match assessment.decision {
            SafetyDecision::Allow => Ok(()),
            SafetyDecision::RequireConfirmation => Err(ErrorInfo::confirmation_required(
                action.name(),
                assessment.level,
            )),
            SafetyDecision::Deny => Err(ErrorInfo::safety_denied(action.name(), assessment.level)),
        }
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

    fn resolve_session(
        &mut self,
        backend: BackendKind,
        opts: &CallOptions,
    ) -> Result<SessionId, ErrorInfo> {
        if let Some(requested) = &opts.session {
            if self.sessions.contains_key(requested) {
                return Ok(requested.clone());
            }
            if backend == BackendKind::Fake && self.registry.get(BackendKind::Fake).is_some() {
                return self.materialize_fake_session(Some(requested.clone()));
            }
            return Err(self.backend_unavailable_error(backend));
        }

        match self.sessions.len() {
            0 => {
                if backend == BackendKind::Fake && self.registry.get(BackendKind::Fake).is_some() {
                    self.materialize_fake_session(None)
                } else {
                    Err(self.backend_unavailable_error(backend))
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

    /// M0 single-shot helper: materialize an ephemeral fake session when the CLI
    /// process has no in-memory session for `--session` yet. M1 replaces this
    /// with session lookup over the persistent daemon.
    fn materialize_fake_session(
        &mut self,
        requested: Option<SessionId>,
    ) -> Result<SessionId, ErrorInfo> {
        let descriptor = self
            .registry
            .describe(BackendKind::Fake)
            .ok_or_else(|| ErrorInfo::backend_unimplemented("fake"))?;
        let session_id = requested.unwrap_or_else(SessionId::generate);
        let probe_key = probe_key_for(BackendKind::Fake, descriptor.serial.as_deref());
        let mut backend = self
            .registry
            .open(BackendKind::Fake, &ProbeSelector::default())?;
        let lease = self.leases.acquire(&probe_key, &session_id)?;
        let connect_info = match backend.connect() {
            Ok(info) => info,
            Err(err) => {
                self.leases.release(&probe_key, &session_id);
                return Err(err);
            }
        };
        let probe_serial = backend
            .probe_serial()
            .map(str::to_owned)
            .or_else(|| descriptor.serial.clone());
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
            backend,
            target,
            backend_info,
            lease_id: lease.lease_id,
            last_stop_reason: Some(connect_info.stop.reason),
        };
        self.sessions.insert(session_id.clone(), record);
        Ok(session_id)
    }

    fn backend_unavailable_error(&self, backend: BackendKind) -> ErrorInfo {
        if backend == BackendKind::Auto || self.registry.get(backend).is_none() {
            ErrorInfo::backend_unimplemented(backend.as_str())
        } else {
            ErrorInfo::new(
                codes::SESSION_NOT_FOUND,
                ErrorCategory::Usage,
                format!("会话不存在，且后端 `{backend}` 未启用自动建链"),
            )
            .next_action("先执行 `embedpilot connect` 建立会话")
        }
    }

    fn session(&self, id: &SessionId) -> Result<&SessionRecord, ErrorInfo> {
        self.sessions
            .get(id)
            .ok_or_else(|| ErrorInfo::session_not_found(id))
    }

    fn session_mut(&mut self, id: &SessionId) -> Result<&mut SessionRecord, ErrorInfo> {
        self.sessions
            .get_mut(id)
            .ok_or_else(|| ErrorInfo::session_not_found(id))
    }

    fn ensure_lease(&self, session_id: &SessionId) -> Result<(), ErrorInfo> {
        let record = self.session(session_id)?;
        if self
            .leases
            .is_held_by(&record.probe_key, &record.session_id)
        {
            Ok(())
        } else {
            Err(ErrorInfo::new(
                codes::LEASE_REQUIRED,
                ErrorCategory::Probe,
                format!("会话 {session_id} 未持有探针租约或租约已过期"),
            )
            .retryable(true)
            .next_action("重新执行 `embedpilot connect` 获取或续期探针租约"))
        }
    }

    fn evidence_meta(&self, session_id: &SessionId) -> Result<EvidenceMeta, ErrorInfo> {
        let record = self.session(session_id)?;
        let mut warnings = record.backend.backend_warnings();
        if record.backend_kind == BackendKind::Fake {
            warnings.insert(0, FAKE_WARNING.to_owned());
        }
        Ok(EvidenceMeta {
            session_id: record.session_id.clone(),
            stop_id: record.stop_id(),
            probe_serial: record.probe_serial.clone(),
            target_part: record.target.part.clone(),
            backend_kind: record.backend_kind,
            backend_name: record.backend.backend_name().to_owned(),
            warnings,
        })
    }
}

fn probe_key_for(kind: BackendKind, serial: Option<&str>) -> String {
    format!("{}:{}", kind.as_str(), serial.unwrap_or("default"))
}

fn timeout_guard(opts: &CallOptions, label: &str) -> Result<(), ErrorInfo> {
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

fn build_evidence(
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
