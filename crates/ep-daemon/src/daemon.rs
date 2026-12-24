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
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ep_core::{
    codes, BackendInfo, BackendKind, ErrorCategory, ErrorInfo, Evidence, EvidenceData, SessionId,
    StopId, StopInfo, StopReason, TargetInfo, TargetRunState,
};
use ep_probe::routing::split_selector;
use ep_probe::{
    resolve_effective_backend, BackendRegistry, FirmwareFormat, FlashProgramRequest, ProbeBackend,
    ProbeEnumerator, ProbeSelector, RealProbeEnumerator,
};
use ep_safety::{Action, SafetyClassifier, SafetyDecision, SafetyPolicy};
use serde_json::json;

use crate::artifact::ArtifactStore;
use crate::environment::{collect_environment, safety_policy_summary};
use crate::lease::{LeaseTable, ProbeLease};
use crate::reports::{
    BreakpointListReport, CheckStatus, ClearBreakpointReport, ConnectReport, DiagnoseReport,
    DisconnectReport, DoctorCheck, DoctorReport, EnvironmentReport, EraseReport, FlashReport,
    PlanReport, ReadMemoryReport, SafetyPolicySummary, SetBreakpointReport, StateReport,
    TargetControlReport, WriteMemoryReport,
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
    /// Explicit M1 confirmation for L2 runtime writes (`--confirm`).
    pub confirm: bool,
    /// Explicit M1 high-risk confirmation for L3 flash erase/program (`--confirm-flash`).
    pub confirm_flash: bool,
    /// `doctor --probe-open`: run a bounded one-shot GDB Server startup probe.
    pub probe_open: bool,
}

impl Default for CallOptions {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(30),
            session: None,
            probe: None,
            target: None,
            attach_only: false,
            confirm: false,
            confirm_flash: false,
            probe_open: false,
        }
    }
}

impl CallOptions {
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
    pub fn probe_open(mut self, probe_open: bool) -> Self {
        self.probe_open = probe_open;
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
    attach_only: bool,
    extra_warnings: Vec<String>,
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

/// Core service for EmbedPilot (owned by the resident daemon process).
pub struct Daemon {
    registry: BackendRegistry,
    sessions: HashMap<SessionId, SessionRecord>,
    leases: LeaseTable,
    artifacts: ArtifactStore,
    classifier: SafetyClassifier,
    enumerator: Arc<dyn ProbeEnumerator>,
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
            enumerator: Arc::new(RealProbeEnumerator),
        }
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
        for (_, mut record) in self.sessions.drain() {
            let _ = record.backend.disconnect();
        }
        self.leases.clear();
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
                session_id,
                stop_id: meta.stop_id,
                backend: record.backend_info.clone(),
                capabilities: record.backend.capabilities(),
                target: record.target.clone(),
                probe_serial: record.probe_serial.clone(),
                lease,
                attach_only: record.attach_only,
                evidence,
            };
            check_elapsed(start, opts, "connect")?;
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
            backend_kind: effective_backend,
            probe_key,
            probe_serial: probe_serial.clone(),
            backend: backend_impl,
            target: target.clone(),
            backend_info: backend_info.clone(),
            lease_id: lease.lease_id.clone(),
            last_stop_reason: Some(stop.reason),
            attach_only: opts.attach_only,
            extra_warnings,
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
            attach_only: opts.attach_only,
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
    /// L2 (RAM) requires `--confirm` in M1; L3 (Flash) requires `--confirm-flash`
    /// (default denied). L4 escapes are always denied.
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
        self.enforce_write_policy(backend, opts, &action)?;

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
        if data.is_empty() {
            return Err(ErrorInfo::invalid_argument(format!(
                "固件文件 `{file}` 为空，拒绝烧录"
            )));
        }
        let format = FirmwareFormat::detect(&file, &data);
        let request = FlashProgramRequest {
            file_path: file.clone(),
            format,
            address,
            length: u32::try_from(data.len()).unwrap_or(u32::MAX),
            data,
        };
        let result = {
            let record = self.session_mut(&session_id)?;
            if !record.backend.capabilities().flash_program {
                return Err(ErrorInfo::unsupported_capability("flash_program"));
            }
            record.backend.flash_program(&request)?
        };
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
        {
            let record = self.session_mut(&session_id)?;
            if !record.target.contains_flash(address, length as usize) {
                return Err(ErrorInfo::memory_out_of_range(
                    address,
                    length as usize,
                    "超出目标 Flash 映射范围",
                ));
            }
            if !record.backend.capabilities().flash_program {
                return Err(ErrorInfo::unsupported_capability("flash_erase"));
            }
            record.backend.flash_erase(address, length)?;
        }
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
        timeout_guard(opts, "erase")?;
        let start = Instant::now();
        let session_id = self.resolve_session(backend, opts)?;
        self.ensure_lease(&session_id)?;
        let stop_before = self.session(&session_id)?.stop_id();
        {
            let record = self.session_mut(&session_id)?;
            if !record.backend.capabilities().flash_program {
                return Err(ErrorInfo::unsupported_capability("chip_erase"));
            }
            record.backend.chip_erase()?;
        }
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
        let action = Action::ClearBreakpoint { address };
        self.enforce_write_policy(backend, opts, &action)?;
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
            note: "dry-run：未访问或修改目标；M1 策略：L2 需显式 --confirm，L3 默认拒绝（仅高风险 --confirm-flash 放行测试/HIL 路径），L4 始终拒绝；M4 升级为限位文件与参数绑定确认令牌".to_owned(),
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
            backend,
            target,
            backend_info,
            lease_id: lease.lease_id,
            last_stop_reason: Some(connect_info.stop.reason),
            attach_only: opts.attach_only,
            extra_warnings: Vec::new(),
        };
        self.sessions.insert(session_id.clone(), record);
        Ok(session_id)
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

    fn ensure_lease(&mut self, session_id: &SessionId) -> Result<(), ErrorInfo> {
        let probe_key = self.session(session_id)?.probe_key.clone();
        self.leases.renew(&probe_key, session_id).map(|_| ())
    }

    fn evidence_meta(&self, session_id: &SessionId) -> Result<EvidenceMeta, ErrorInfo> {
        let record = self.session(session_id)?;
        let mut warnings = record.backend.backend_warnings();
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
            backend_name: record.backend.backend_name().to_owned(),
            warnings,
        })
    }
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
