//! Bounded per-session probe/transport failure recovery state machine (M4).
//!
//! Strictly enforced in the daemon:
//! - non-transport errors (usage, safety, out-of-range, symbol not found, etc.)
//!   never touch recovery counters and never trigger backend I/O;
//! - first transport failure in an episode: at most 1 lightweight status read
//!   probe + at most 1 controlled `disconnect` -> `connect` reconnect, then for
//!   idempotent operations at most 1 retry; flash/erase/write are never replayed
//!   automatically after a transport timeout;
//! - if reconnect fails, the single retry fails, or a transport failure recurs
//!   immediately after a recovery, `needs_manual_recovery = true` and all
//!   subsequent target commands fail fast with `RECOVERY_EXHAUSTED` and zero
//!   backend I/O until explicit `disconnect` or a fresh healthy `connect`.

use std::collections::HashMap;
use std::time::Duration;

use ep_core::{codes, ErrorCategory, ErrorInfo, SessionId, StopId, TargetRunState};
use ep_probe::ProbeBackend;

use crate::daemon::{lock_backend, SharedBackend};

const RECOVERY_PROBE_TIMEOUT: Duration = Duration::from_millis(2000);
const RECOVERY_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct RecoverySessionState {
    pub consecutive_transport_failures: u32,
    pub auto_recovery_attempts: u32,
    pub in_recovery: bool,
    pub needs_manual_recovery: bool,
    pub last_error_code: Option<String>,
    pub last_failure_at_ms: Option<u64>,
    pub just_recovered: bool,
}

#[derive(Debug, Default)]
pub struct RecoveryTracker {
    states: HashMap<SessionId, RecoverySessionState>,
}

impl RecoveryTracker {
    pub fn state(&self, session_id: &SessionId) -> Option<&RecoverySessionState> {
        self.states.get(session_id)
    }

    pub fn clear(&mut self, session_id: &SessionId) {
        self.states.remove(session_id);
    }

    pub fn ensure_healthy_or_fail(&self, session_id: &SessionId) -> Result<(), ErrorInfo> {
        if self
            .states
            .get(session_id)
            .is_some_and(|s| s.needs_manual_recovery)
        {
            Err(ErrorInfo::recovery_exhausted())
        } else {
            Ok(())
        }
    }

    fn mark_manual_recovery(&mut self, session_id: &SessionId, code: &str) {
        let st = self.states.entry(session_id.clone()).or_default();
        st.needs_manual_recovery = true;
        st.in_recovery = false;
        st.last_error_code = Some(code.to_owned());
        st.last_failure_at_ms = Some(ep_core::time::now_unix_ms());
        st.consecutive_transport_failures = st.consecutive_transport_failures.saturating_add(1);
    }

    pub fn record_transport_success(&mut self, session_id: &SessionId) {
        if let Some(st) = self.states.get_mut(session_id) {
            st.consecutive_transport_failures = 0;
            st.auto_recovery_attempts = 0;
            st.just_recovered = false;
            st.in_recovery = false;
            st.last_error_code = None;
        }
    }

    /// Mark a session as needing manual recovery after an unrecoverable
    /// transport failure observed inside a multi-read composite operation.
    pub fn record_transport_failure_for_multi(&mut self, session_id: &SessionId, code: &str) {
        self.mark_manual_recovery(session_id, code);
    }

    /// Run a session target operation with bounded recovery.
    ///
    /// `allow_retry` is true only for idempotent non-persistent ops (reads,
    /// halt/state queries). It is false for flash/erase (and non-replayable ops),
    /// where a transport failure freezes recovery immediately without replay.
    #[allow(clippy::too_many_arguments)]
    pub fn run_with_recovery<R, F>(
        &mut self,
        session_id: &SessionId,
        backend: &SharedBackend,
        ram_base: u32,
        attach_only: bool,
        op_label: &str,
        allow_retry: bool,
        mut op: F,
    ) -> Result<R, ErrorInfo>
    where
        F: FnMut(&mut dyn ProbeBackend) -> Result<R, ErrorInfo>,
    {
        self.ensure_healthy_or_fail(session_id)?;

        let first_err = match op(&mut **lock_backend(backend)) {
            Ok(value) => {
                self.record_transport_success(session_id);
                return Ok(value);
            }
            Err(err) if is_transport_failure(&err) => err,
            Err(err) => return Err(err),
        };

        let already_just_recovered = self
            .states
            .get(session_id)
            .is_some_and(|s| s.just_recovered);

        {
            let st = self.states.entry(session_id.clone()).or_default();
            st.consecutive_transport_failures = st.consecutive_transport_failures.saturating_add(1);
            st.last_error_code = Some(first_err.code.clone());
            st.last_failure_at_ms = Some(ep_core::time::now_unix_ms());
        }

        if already_just_recovered {
            self.mark_manual_recovery(session_id, &first_err.code);
            return Err(ErrorInfo::recovery_exhausted().next_action(format!(
                "自动恢复成功后操作 `{op_label}` 再次发生传输故障，已冻结会话（needs_manual_recovery=true）。自动恢复已达上限，请检查目标供电与 SWD 接线，必要时物理拔插 J-Link USB 后执行 disconnect 再重新 connect"
            )));
        }

        if !allow_retry {
            // Non-idempotent / persistent write (flash, erase, write-mem, step):
            // do the single lightweight probe + single reconnect to restore
            // transport, but NEVER replay the write/flash itself.
            {
                let st = self.states.entry(session_id.clone()).or_default();
                st.in_recovery = true;
                st.auto_recovery_attempts = st.auto_recovery_attempts.saturating_add(1);
            }
            {
                let mut guard = lock_backend(backend);
                guard.set_timeout(RECOVERY_PROBE_TIMEOUT);
                let _ = guard.read_memory(ram_base, 4);
            }
            let reconnect_res = {
                let mut guard = lock_backend(backend);
                let _ = guard.disconnect();
                guard.set_attach_only(attach_only);
                guard.set_timeout(RECOVERY_CONNECT_TIMEOUT);
                guard.connect()
            };
            let reconnect_failed = reconnect_res.is_err();
            let st_entry = self.states.entry(session_id.clone()).or_default();
            st_entry.in_recovery = false;
            if reconnect_failed {
                st_entry.needs_manual_recovery = true;
                st_entry.last_error_code = Some(first_err.code.clone());
                st_entry.last_failure_at_ms = Some(ep_core::time::now_unix_ms());
                st_entry.consecutive_transport_failures =
                    st_entry.consecutive_transport_failures.saturating_add(1);
                return Err(ErrorInfo::recovery_exhausted());
            }
            st_entry.consecutive_transport_failures = 0;
            st_entry.just_recovered = true;
            return Err(ErrorInfo {
                next_action: format!(
                    "操作 `{op_label}` 发生传输超时/断连；daemon 已尝试至多 1 次受控重连恢复链路，但绝不自动重烧/重放该写操作。请人工核查目标状态后再决定是否重试。原始错误：{}",
                    first_err.message
                ),
                ..first_err
            });
        }

        // Non-recursive bounded episode: <=1 lightweight status probe + <=1 reconnect.
        {
            let st = self.states.entry(session_id.clone()).or_default();
            st.in_recovery = true;
            st.auto_recovery_attempts = st.auto_recovery_attempts.saturating_add(1);
        }

        {
            let mut guard = lock_backend(backend);
            guard.set_timeout(RECOVERY_PROBE_TIMEOUT);
            let _ = guard.read_memory(ram_base, 4);
        }

        let reconnect_res = {
            let mut guard = lock_backend(backend);
            let _ = guard.disconnect();
            guard.set_attach_only(attach_only);
            guard.set_timeout(RECOVERY_CONNECT_TIMEOUT);
            guard.connect()
        };

        if let Err(conn_err) = reconnect_res {
            self.mark_manual_recovery(session_id, &conn_err.code);
            return Err(ErrorInfo::recovery_exhausted());
        }

        let retry_res = op(&mut **lock_backend(backend));
        match retry_res {
            Ok(value) => {
                let st = self.states.entry(session_id.clone()).or_default();
                st.in_recovery = false;
                st.consecutive_transport_failures = 0;
                st.just_recovered = true;
                st.last_error_code = None;
                Ok(value)
            }
            Err(retry_err) => {
                self.mark_manual_recovery(session_id, &retry_err.code);
                Err(ErrorInfo::recovery_exhausted())
            }
        }
    }

    /// Guard for multi-step daemon flows that use `SharedBackend` closures
    /// directly (e.g. `state`/`diagnose`/`rtt`): verifies health up front and
    /// records a transport failure into the tracker if the flow returned one.
    pub fn check_result(&mut self, session_id: &SessionId, res: Result<(), &ErrorInfo>) {
        match res {
            Ok(()) => self.record_transport_success(session_id),
            Err(err) if is_transport_failure(err) => {
                self.mark_manual_recovery(session_id, &err.code);
            }
            Err(_) => {}
        }
    }

    pub fn observe_stop(
        &mut self,
        session_id: &SessionId,
        _stop_id: StopId,
        _run_state: TargetRunState,
    ) {
        self.record_transport_success(session_id);
    }
}

/// True only for transport timeout / GDB-server disconnect class errors.
pub fn is_transport_failure(err: &ErrorInfo) -> bool {
    match err.code.as_str() {
        codes::TIMEOUT | codes::PROBE_CONNECT_TIMEOUT | codes::GDB_SERVER_EXITED => true,
        codes::NOT_CONNECTED => err.category == ErrorCategory::Probe,
        codes::PROBE_ERROR => err.category == ErrorCategory::Probe,
        codes::GDB_RSP_ERROR => {
            if err.category == ErrorCategory::Target || err.category == ErrorCategory::Usage {
                return false;
            }
            let m = err.message.as_str();
            m.contains("连接")
                || m.contains("断开")
                || m.contains("关闭")
                || m.contains("TCP")
                || m.contains("EOF")
                || m.contains("closed")
                || m.contains("reset")
                || m.contains("写入 GDB")
                || m.contains("读取 GDB")
                || m.contains("回复")
                || m.contains("发送失败")
                || m.contains("NACK")
                || m.contains("校验和")
        }
        _ => false,
    }
}
