//! Single-owner probe lease bookkeeping.
//!
//! M0 models the lease data structures and arbitration rules in memory. M1 will
//! persist leases in the long-running daemon and drive renew/release from the IPC
//! layer; the conflict semantics (`PROBE_BUSY`, renew on same session) stay the
//! same.

use std::collections::HashMap;

use ep_core::{time::now_unix_ms, ErrorInfo, SessionId};
use serde::{Deserialize, Serialize};

/// Default lease TTL in seconds.
pub const DEFAULT_LEASE_TTL_SECS: u64 = 300;

/// Ownership record for one physical probe.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeLease {
    pub lease_id: String,
    pub probe_key: String,
    pub session_id: SessionId,
    pub acquired_at_ms: u64,
    pub expires_at_ms: u64,
    pub ttl_secs: u64,
}

/// In-memory lease table enforcing a single owner per probe key.
#[derive(Debug, Clone)]
pub struct LeaseTable {
    ttl_secs: u64,
    leases: HashMap<String, ProbeLease>,
    counter: u64,
}

impl Default for LeaseTable {
    fn default() -> Self {
        Self::new(DEFAULT_LEASE_TTL_SECS)
    }
}

impl LeaseTable {
    pub fn new(ttl_secs: u64) -> Self {
        Self {
            ttl_secs: ttl_secs.max(1),
            leases: HashMap::new(),
            counter: 0,
        }
    }

    pub fn ttl_secs(&self) -> u64 {
        self.ttl_secs
    }

    /// Acquire or renew the lease for `probe_key`.
    ///
    /// - Same session: renews expiry and returns the existing lease.
    /// - Other session: returns `PROBE_BUSY` without stealing the probe.
    pub fn acquire(
        &mut self,
        probe_key: &str,
        session_id: &SessionId,
    ) -> Result<ProbeLease, ErrorInfo> {
        let now = now_unix_ms();
        self.expire(now);
        let ttl_ms = self.ttl_secs.saturating_mul(1_000);

        if let Some(existing) = self.leases.get_mut(probe_key) {
            if existing.session_id == *session_id {
                existing.expires_at_ms = now.saturating_add(ttl_ms);
                return Ok(existing.clone());
            }
            return Err(ErrorInfo::probe_busy(probe_key));
        }

        self.counter = self.counter.saturating_add(1);
        let lease = ProbeLease {
            lease_id: format!("lease-{now}-{}", self.counter),
            probe_key: probe_key.to_owned(),
            session_id: session_id.clone(),
            acquired_at_ms: now,
            expires_at_ms: now.saturating_add(ttl_ms),
            ttl_secs: self.ttl_secs,
        };
        self.leases.insert(probe_key.to_owned(), lease.clone());
        Ok(lease)
    }

    /// Release the probe only if `session_id` is the current owner.
    pub fn release(&mut self, probe_key: &str, session_id: &SessionId) {
        if let Some(existing) = self.leases.get(probe_key) {
            if existing.session_id == *session_id {
                self.leases.remove(probe_key);
            }
        }
    }

    /// Release every lease owned by `session_id`.
    pub fn release_session(&mut self, session_id: &SessionId) {
        self.leases
            .retain(|_, lease| lease.session_id != *session_id);
    }

    /// Renew an existing lease owned by `session_id` (operation-driven renewal).
    pub fn renew(
        &mut self,
        probe_key: &str,
        session_id: &SessionId,
    ) -> Result<ProbeLease, ErrorInfo> {
        let now = now_unix_ms();
        self.expire(now);
        let ttl_ms = self.ttl_secs.saturating_mul(1_000);
        match self.leases.get_mut(probe_key) {
            Some(existing) if existing.session_id == *session_id => {
                existing.expires_at_ms = now.saturating_add(ttl_ms);
                Ok(existing.clone())
            }
            Some(_) => Err(ErrorInfo::probe_busy(probe_key)),
            None => Err(ep_core::ErrorInfo::new(
                ep_core::codes::LEASE_REQUIRED,
                ep_core::ErrorCategory::Probe,
                format!("会话 {session_id} 未持有探针 `{probe_key}` 的租约或已过期"),
            )
            .retryable(true)
            .next_action("重新执行 `embedpilot connect` 获取或续期探针租约")),
        }
    }

    /// Snapshot of all currently unexpired leases.
    pub fn list_active(&self) -> Vec<ProbeLease> {
        let now = now_unix_ms();
        let mut leases: Vec<ProbeLease> = self
            .leases
            .values()
            .filter(|lease| lease.expires_at_ms > now)
            .cloned()
            .collect();
        leases.sort_by(|a, b| a.probe_key.cmp(&b.probe_key));
        leases
    }

    /// Release every lease (used during daemon shutdown).
    pub fn clear(&mut self) {
        self.leases.clear();
    }

    /// Return the active holder of `probe_key`, ignoring expired leases.
    pub fn holder(&self, probe_key: &str) -> Option<&ProbeLease> {
        let now = now_unix_ms();
        self.leases
            .get(probe_key)
            .filter(|lease| lease.expires_at_ms > now)
    }

    pub fn is_held_by(&self, probe_key: &str, session_id: &SessionId) -> bool {
        self.holder(probe_key)
            .is_some_and(|lease| lease.session_id == *session_id)
    }

    fn expire(&mut self, now_ms: u64) {
        self.leases.retain(|_, lease| lease.expires_at_ms > now_ms);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ep_core::ErrorCategory;

    #[test]
    fn single_owner_lease_enforces_busy_for_other_session() {
        let mut table = LeaseTable::default();
        let s1 = SessionId::new("sess-1");
        let s2 = SessionId::new("sess-2");

        let lease = table.acquire("fake:SN1", &s1).unwrap();
        assert_eq!(lease.session_id, s1);
        assert_eq!(lease.probe_key, "fake:SN1");
        assert_eq!(lease.ttl_secs, DEFAULT_LEASE_TTL_SECS);
        assert!(table.is_held_by("fake:SN1", &s1));

        let err = table.acquire("fake:SN1", &s2).unwrap_err();
        assert_eq!(err.code, "PROBE_BUSY");
        assert_eq!(err.category, ErrorCategory::Probe);
        assert!(err.retryable);
        assert_eq!(table.holder("fake:SN1").unwrap().session_id, s1);

        // Same session renews the same lease id.
        let renewed = table.acquire("fake:SN1", &s1).unwrap();
        assert_eq!(renewed.lease_id, lease.lease_id);

        // Releasing by non-owner does nothing; owner release frees the probe.
        table.release("fake:SN1", &s2);
        assert!(table.is_held_by("fake:SN1", &s1));
        table.release("fake:SN1", &s1);
        assert!(table.holder("fake:SN1").is_none());
        assert!(table.acquire("fake:SN1", &s2).is_ok());
    }

    #[test]
    fn different_probes_have_independent_leases() {
        let mut table = LeaseTable::default();
        let s1 = SessionId::new("sess-1");
        let s2 = SessionId::new("sess-2");
        table.acquire("fake:SN1", &s1).unwrap();
        table.acquire("fake:SN2", &s2).unwrap();
        assert!(table.is_held_by("fake:SN1", &s1));
        assert!(table.is_held_by("fake:SN2", &s2));

        table.release_session(&s1);
        assert!(table.holder("fake:SN1").is_none());
        assert!(table.holder("fake:SN2").is_some());
    }
}
