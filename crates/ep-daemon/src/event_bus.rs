//! In-process non-blocking event broadcast bus for the M5 Web GUI.
//!
//! Each subscriber owns a bounded `std::sync::mpsc::sync_channel` (capacity 256).
//! `publish` serializes an event JSON string once and `try_send`s it to every
//! subscriber while holding only a short-lived mutex over the sender map. If a
//! subscriber's queue is full (slow browser) or disconnected, that subscription
//! is immediately dropped/removed so probe control and audit writes never block.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TryRecvError, TrySendError};
use std::sync::{Arc, Mutex};

use ep_core::time::now_unix_ms;
use serde_json::Value;

pub const EVENT_CHANNEL_CAPACITY: usize = 256;

struct BusInner {
    subscribers: Mutex<HashMap<u64, SyncSender<String>>>,
    next_id: AtomicU64,
}

/// Cloneable handle to the daemon event bus.
#[derive(Clone)]
pub struct EventBus {
    inner: Arc<BusInner>,
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new()
    }
}

impl EventBus {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(BusInner {
                subscribers: Mutex::new(HashMap::new()),
                next_id: AtomicU64::new(1),
            }),
        }
    }

    /// Register a new bounded subscription.
    pub fn subscribe(&self) -> Subscription {
        let (tx, rx) = sync_channel(EVENT_CHANNEL_CAPACITY);
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        self.inner
            .subscribers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(id, tx);
        Subscription {
            id,
            rx,
            inner: Arc::clone(&self.inner),
        }
    }

    /// Number of currently connected subscriptions.
    pub fn subscriber_count(&self) -> usize {
        self.inner
            .subscribers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .len()
    }

    /// Serialize once and non-blockingly fan out to all subscribers. Slow or
    /// disconnected subscribers are pruned immediately.
    pub fn publish(&self, value: Value) {
        let text = match value {
            Value::Object(mut map) => {
                if !map.contains_key("ts_ms") {
                    map.insert("ts_ms".to_owned(), serde_json::json!(now_unix_ms()));
                }
                match serde_json::to_string(&Value::Object(map)) {
                    Ok(s) => s,
                    Err(_) => return,
                }
            }
            other => match serde_json::to_string(&other) {
                Ok(s) => s,
                Err(_) => return,
            },
        };
        self.publish_raw(&text);
    }

    /// Non-blockingly broadcast a pre-serialized JSON string.
    pub fn publish_raw(&self, text: &str) {
        let mut subs = self
            .inner
            .subscribers
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        subs.retain(|_, tx| match tx.try_send(text.to_owned()) {
            Ok(()) => true,
            Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => false,
        });
    }

    /// Disconnect all subscribers (used during daemon/Web shutdown).
    pub fn close_all(&self) {
        self.inner
            .subscribers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
    }
}

/// Active subscription handle; dropping it removes it from the bus.
pub struct Subscription {
    id: u64,
    rx: Receiver<String>,
    inner: Arc<BusInner>,
}

impl Subscription {
    pub fn try_recv(&self) -> Result<String, TryRecvError> {
        self.rx.try_recv()
    }

    pub fn recv_timeout(
        &self,
        timeout: std::time::Duration,
    ) -> Result<String, std::sync::mpsc::RecvTimeoutError> {
        self.rx.recv_timeout(timeout)
    }

    pub fn receiver(&self) -> &Receiver<String> {
        &self.rx
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.inner
            .subscribers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::{Duration, Instant};

    #[test]
    fn slow_subscriber_does_not_block_publisher_and_is_dropped() {
        let bus = EventBus::new();
        let slow = bus.subscribe();
        let _fast = bus.subscribe();
        assert_eq!(bus.subscriber_count(), 2);

        let start = Instant::now();
        for i in 0..(EVENT_CHANNEL_CAPACITY + 500) {
            bus.publish(json!({"type": "audit", "seq": i}));
        }
        assert!(
            start.elapsed() < Duration::from_millis(100),
            "publishing to a full slow client blocked too long: {:?}",
            start.elapsed()
        );
        // Both subscriptions were pruned from the map once their bounded queues filled.
        assert_eq!(bus.subscriber_count(), 0);
        drop(slow);

        // Fresh fast subscriber still receives events immediately.
        let fresh = bus.subscribe();
        bus.publish(json!({"type": "session", "session_id": "s1"}));
        let msg = fresh
            .recv_timeout(Duration::from_secs(1))
            .expect("fresh subscriber receives event");
        let v: Value = serde_json::from_str(&msg).unwrap();
        assert_eq!(v["type"], "session");
        assert_eq!(v["session_id"], "s1");
        assert!(v["ts_ms"].as_u64().is_some());
    }
}
