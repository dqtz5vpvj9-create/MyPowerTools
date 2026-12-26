use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use crate::encoding::{format_rfc3339_ms, new_uuid_n, now_unix_ms};

pub const MAX_PENDING: usize = 8;

/// Public projection of a first-contact approval request. Never carries `offered_token`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReceiveRequest {
    pub request_id: String,
    pub device_id: String,
    pub name: String,
    pub item_names: Vec<String>,
    pub address: String,
    pub created_at: String,
    pub expires_at: String,
    #[serde(skip)]
    pub offered_token: Option<String>,
    #[serde(skip)]
    pub expires_at_ms: i64,
}

struct Waiting {
    request: ReceiveRequest,
    key: String,
    answer: Option<oneshot::Sender<bool>>,
    rx_waiters: Vec<oneshot::Sender<bool>>,
}

struct Approval {
    device_id: String,
    expires_at_ms: i64,
    accepted: bool,
}

struct AuthInner {
    pending: Vec<Waiting>,
    decisions: HashMap<String, Approval>,
}

/// First-contact approval queue matching legacy `ReceiveAuthorization`.
/// Decisions are bound strictly to `endpoint|deviceId|sorted_item_ids`.
#[derive(Clone)]
pub struct ReceiveAuthorization {
    inner: Arc<Mutex<AuthInner>>,
    request_lifetime: Duration,
    grant_lifetime: Duration,
    denial_lifetime: Duration,
    clock: Arc<dyn Fn() -> i64 + Send + Sync>,
}

impl Default for ReceiveAuthorization {
    fn default() -> Self {
        Self::new(
            Duration::from_secs(120),
            Duration::from_secs(600),
            Duration::from_secs(300),
            Arc::new(now_unix_ms),
        )
    }
}

impl ReceiveAuthorization {
    pub fn new(
        request_lifetime: Duration,
        grant_lifetime: Duration,
        denial_lifetime: Duration,
        clock: Arc<dyn Fn() -> i64 + Send + Sync>,
    ) -> Self {
        Self {
            inner: Arc::new(Mutex::new(AuthInner {
                pending: Vec::new(),
                decisions: HashMap::new(),
            })),
            request_lifetime,
            grant_lifetime,
            denial_lifetime,
            clock,
        }
    }

    pub fn pending(&self) -> Vec<ReceiveRequest> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.prune_locked(&mut guard);
        guard.pending.iter().map(|w| w.request.clone()).collect()
    }

    pub fn request(
        &self,
        device_id: &str,
        endpoint: &str,
        name: &str,
        item_names: Vec<String>,
        address: &str,
        offered_token: Option<String>,
        item_ids: &[String],
    ) -> ReceiveRequest {
        let key = make_key(device_id, endpoint, item_ids);
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.prune_locked(&mut guard);

        if let Some(existing) = guard.pending.iter().find(|w| w.key == key) {
            return existing.request.clone();
        }

        let now = (self.clock)();
        let expires_at_ms = now.saturating_add(self.request_lifetime.as_millis() as i64);
        let request_id = new_uuid_n().unwrap_or_else(|_| format!("{now:032x}"));
        let request = ReceiveRequest {
            request_id,
            device_id: device_id.to_string(),
            name: name.to_string(),
            item_names,
            address: address.to_string(),
            created_at: format_rfc3339_ms(now),
            expires_at: format_rfc3339_ms(expires_at_ms),
            offered_token,
            expires_at_ms,
        };
        guard.pending.push(Waiting {
            request: request.clone(),
            key,
            answer: None,
            rx_waiters: Vec::new(),
        });
        while guard.pending.len() > MAX_PENDING {
            let mut evicted = guard.pending.remove(0);
            if let Some(tx) = evicted.answer.take() {
                let _ = tx.send(false);
            }
            for tx in evicted.rx_waiters.drain(..) {
                let _ = tx.send(false);
            }
        }
        request
    }

    /// Waits on the held TCP connection until the user responds, request expires, or `cancel` fires.
    pub async fn wait(&self, request_id: &str, cancel: &CancellationToken) -> bool {
        let rx = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            self.prune_locked(&mut guard);
            let Some(waiting) = guard
                .pending
                .iter_mut()
                .find(|w| w.request.request_id == request_id)
            else {
                return false;
            };
            let (tx, rx) = oneshot::channel();
            waiting.rx_waiters.push(tx);
            rx
        };

        tokio::select! {
            _ = cancel.cancelled() => false,
            _ = tokio::time::sleep(self.request_lifetime) => {
                let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                self.prune_locked(&mut guard);
                false
            }
            res = rx => res.unwrap_or(false),
        }
    }

    pub fn respond(&self, request_id: &str, accept: bool) -> Option<ReceiveRequest> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.prune_locked(&mut guard);
        let idx = guard
            .pending
            .iter()
            .position(|w| w.request.request_id == request_id)?;
        let mut waiting = guard.pending.remove(idx);
        let now = (self.clock)();
        let ttl = if accept {
            self.grant_lifetime
        } else {
            self.denial_lifetime
        };
        guard.decisions.insert(
            waiting.key,
            Approval {
                device_id: waiting.request.device_id.clone(),
                expires_at_ms: now.saturating_add(ttl.as_millis() as i64),
                accepted: accept,
            },
        );
        if let Some(tx) = waiting.answer.take() {
            let _ = tx.send(accept);
        }
        for tx in waiting.rx_waiters.drain(..) {
            let _ = tx.send(accept);
        }
        Some(waiting.request)
    }

    pub fn is_approved(&self, device_id: &str, endpoint: &str, item_id: &str) -> bool {
        let key = make_key(device_id, endpoint, &[item_id.to_string()]);
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.prune_locked(&mut guard);
        guard.decisions.get(&key).is_some_and(|d| d.accepted)
    }

    pub fn decision(&self, device_id: &str, endpoint: &str, item_id: &str) -> Option<bool> {
        let key = make_key(device_id, endpoint, &[item_id.to_string()]);
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.prune_locked(&mut guard);
        guard.decisions.get(&key).map(|d| d.accepted)
    }

    pub fn forget_item_approval(&self, item_id: &str) {
        let suffix = format!("|{item_id}");
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.decisions.retain(|k, _| !k.ends_with(&suffix));
    }

    pub fn forget_device(&self, device_id: &str) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut i = 0;
        while i < guard.pending.len() {
            if guard.pending[i].request.device_id == device_id {
                let mut evicted = guard.pending.remove(i);
                if let Some(tx) = evicted.answer.take() {
                    let _ = tx.send(false);
                }
                for tx in evicted.rx_waiters.drain(..) {
                    let _ = tx.send(false);
                }
            } else {
                i += 1;
            }
        }
        guard.decisions.retain(|_, v| v.device_id != device_id);
    }

    fn prune_locked(&self, guard: &mut AuthInner) {
        let now = (self.clock)();
        let mut i = 0;
        while i < guard.pending.len() {
            if guard.pending[i].request.expires_at_ms <= now {
                let mut expired = guard.pending.remove(i);
                if let Some(tx) = expired.answer.take() {
                    let _ = tx.send(false);
                }
                for tx in expired.rx_waiters.drain(..) {
                    let _ = tx.send(false);
                }
            } else {
                i += 1;
            }
        }
        guard.decisions.retain(|_, d| d.expires_at_ms > now);
    }
}

fn make_key(device_id: &str, endpoint: &str, item_ids: &[String]) -> String {
    let mut sorted = item_ids.to_vec();
    sorted.sort();
    format!("{endpoint}|{device_id}|{}", sorted.join(","))
}
