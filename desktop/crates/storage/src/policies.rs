//! Persisted runtime process restart policies (`state/runtime.process-policies.json`).
//!
//! Mirrors `MyPowerTools.Runtime.RuntimeProcessPolicyStore` (PascalCase wire format).

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::atomic::{atomic_write_json, preserve_unreadable_copy};
use crate::error::{Result, StorageError};
use crate::timestamp::{
    cmp_ignore_case, eq_ignore_case, normalize_to_utc_rfc3339, now_utc_rfc3339,
    parse_rfc3339_to_unix_nanos,
};

/// Maximum number of retained policy history entries matching `RuntimeProcessPolicyStore`.
pub const MAX_POLICY_HISTORY_ENTRIES: usize = 100;

/// Active policy entry matching `MyPowerTools.Runtime.RuntimeProcessPolicyRecord`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeProcessPolicyRecord {
    #[serde(rename = "TransportKind", alias = "transportKind")]
    pub transport_kind: String,
    #[serde(rename = "PoolKey", alias = "poolKey")]
    pub pool_key: String,
    #[serde(rename = "RestartPolicy", alias = "restartPolicy")]
    pub restart_policy: String,
    #[serde(rename = "Reason", alias = "reason", default)]
    pub reason: String,
    #[serde(rename = "Source", alias = "source", default)]
    pub source: String,
    #[serde(rename = "ModuleIds", alias = "moduleIds", default)]
    pub module_ids: Vec<String>,
    #[serde(rename = "UpdatedAt", alias = "updatedAt", default)]
    pub updated_at: String,
    #[serde(
        rename = "ExpiresAt",
        alias = "expiresAt",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub expires_at: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

/// History entry matching `MyPowerTools.Runtime.RuntimeProcessPolicyHistoryEntry`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeProcessPolicyHistoryEntry {
    #[serde(rename = "Revision", alias = "revision")]
    pub revision: u64,
    #[serde(rename = "Time", alias = "time")]
    pub time: String,
    #[serde(rename = "TransportKind", alias = "transportKind")]
    pub transport_kind: String,
    #[serde(rename = "PoolKey", alias = "poolKey")]
    pub pool_key: String,
    #[serde(rename = "RestartPolicy", alias = "restartPolicy")]
    pub restart_policy: String,
    #[serde(rename = "Reason", alias = "reason", default)]
    pub reason: String,
    #[serde(rename = "Source", alias = "source", default)]
    pub source: String,
    #[serde(rename = "ModuleIds", alias = "moduleIds", default)]
    pub module_ids: Vec<String>,
    #[serde(
        rename = "ExpiresAt",
        alias = "expiresAt",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub expires_at: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

fn default_revision_one() -> u64 {
    1
}

/// Snapshot matching `MyPowerTools.Runtime.RuntimeProcessPolicySnapshot`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeProcessPolicySnapshot {
    #[serde(rename = "Revision", alias = "revision", default = "default_revision_one")]
    pub revision: u64,
    #[serde(rename = "Policies", alias = "policies", default)]
    pub policies: Vec<RuntimeProcessPolicyRecord>,
    #[serde(rename = "History", alias = "history", default)]
    pub history: Vec<RuntimeProcessPolicyHistoryEntry>,
    #[serde(rename = "UpdatedAt", alias = "updatedAt", default)]
    pub updated_at: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

/// Input result matching `MyPowerTools.Runtime.RuntimeProcessPolicyResult`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeProcessPolicyResult {
    pub success: bool,
    pub transport_kind: String,
    pub pool_key: String,
    pub state: String,
    pub restart_policy: String,
    pub message: String,
    pub module_ids: Vec<String>,
    pub expires_at: Option<String>,
}

struct ProcessPolicyInner {
    snapshot: Option<RuntimeProcessPolicySnapshot>,
    preserved_corrupt: HashSet<PathBuf>,
}

/// Thread-safe synchronous store for `state/runtime.process-policies.json`.
pub struct ProcessPolicyStore {
    path: PathBuf,
    inner: Mutex<ProcessPolicyInner>,
}

impl ProcessPolicyStore {
    pub fn new(state_dir: &Path) -> Self {
        Self {
            path: state_dir.join("runtime.process-policies.json"),
            inner: Mutex::new(ProcessPolicyInner {
                snapshot: None,
                preserved_corrupt: HashSet::new(),
            }),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn snapshot(&self) -> Result<RuntimeProcessPolicySnapshot> {
        let mut guard = self.inner.lock().unwrap();
        Ok(self.load_locked(&mut guard)?.clone())
    }

    pub fn current_policies(&self) -> Result<Vec<RuntimeProcessPolicyRecord>> {
        let mut guard = self.inner.lock().unwrap();
        Ok(self.load_locked(&mut guard)?.policies.clone())
    }

    pub fn history(&self, limit: usize) -> Result<Vec<RuntimeProcessPolicyHistoryEntry>> {
        let mut guard = self.inner.lock().unwrap();
        let snap = self.load_locked(&mut guard)?;
        Ok(snap.history.iter().take(limit.max(1)).cloned().collect())
    }

    pub fn record(
        &self,
        result: &RuntimeProcessPolicyResult,
        reason: &str,
        source: &str,
        expires_at: Option<&str>,
    ) -> Result<RuntimeProcessPolicySnapshot> {
        if !result.success {
            return self.snapshot();
        }
        self.record_at(result, reason, source, expires_at, &now_utc_rfc3339())
    }

    pub fn record_at(
        &self,
        result: &RuntimeProcessPolicyResult,
        reason: &str,
        source: &str,
        expires_at: Option<&str>,
        now_rfc3339: &str,
    ) -> Result<RuntimeProcessPolicySnapshot> {
        if !result.success {
            return self.snapshot();
        }

        let mut guard = self.inner.lock().unwrap();
        let current = self.load_locked(&mut guard)?.clone();
        let next_revision = current.revision + 1;
        let policy_reason = if reason.trim().is_empty() {
            result.message.clone()
        } else {
            reason.trim().to_owned()
        };
        let policy_source = if source.trim().is_empty() {
            "runtime".to_string()
        } else {
            source.trim().to_owned()
        };

        let mut module_ids = result.module_ids.clone();
        module_ids.sort_by(|a, b| cmp_ignore_case(a, b));

        let normalized_expires = expires_at.and_then(|s| normalize_to_utc_rfc3339(s).or_else(|| Some(s.to_owned())));
        let is_automatic = eq_ignore_case(&result.restart_policy, "automatic");

        let mut policies: Vec<RuntimeProcessPolicyRecord> = current
            .policies
            .into_iter()
            .filter(|policy| {
                !eq_ignore_case(&policy.transport_kind, &result.transport_kind)
                    || !eq_ignore_case(&policy.pool_key, &result.pool_key)
            })
            .collect();

        if !is_automatic {
            policies.push(RuntimeProcessPolicyRecord {
                transport_kind: result.transport_kind.clone(),
                pool_key: result.pool_key.clone(),
                restart_policy: result.restart_policy.clone(),
                reason: policy_reason.clone(),
                source: policy_source.clone(),
                module_ids: module_ids.clone(),
                updated_at: now_rfc3339.to_owned(),
                expires_at: normalized_expires.clone(),
                extra: BTreeMap::new(),
            });
        }
        policies.sort_by(|a, b| {
            cmp_ignore_case(&a.transport_kind, &b.transport_kind)
                .then_with(|| cmp_ignore_case(&a.pool_key, &b.pool_key))
        });

        let mut history = Vec::with_capacity((current.history.len() + 1).min(MAX_POLICY_HISTORY_ENTRIES));
        history.push(RuntimeProcessPolicyHistoryEntry {
            revision: next_revision,
            time: now_rfc3339.to_owned(),
            transport_kind: result.transport_kind.clone(),
            pool_key: result.pool_key.clone(),
            restart_policy: result.restart_policy.clone(),
            reason: policy_reason,
            source: policy_source,
            module_ids,
            expires_at: if is_automatic {
                None
            } else {
                normalized_expires
            },
            extra: BTreeMap::new(),
        });
        for item in current.history.into_iter().take(MAX_POLICY_HISTORY_ENTRIES - 1) {
            history.push(item);
        }

        let next = RuntimeProcessPolicySnapshot {
            revision: next_revision,
            policies,
            history,
            updated_at: now_rfc3339.to_owned(),
            extra: current.extra,
        };
        atomic_write_json(&self.path, &next)?;
        guard.snapshot = Some(next.clone());
        Ok(next)
    }

    pub fn expire(&self, now_rfc3339: &str, source: &str) -> Result<Vec<RuntimeProcessPolicyRecord>> {
        let now_ns = parse_rfc3339_to_unix_nanos(now_rfc3339).ok_or_else(|| {
            StorageError::invalid_input(format!("invalid RFC 3339 timestamp: '{now_rfc3339}'"))
        })?;
        let mut guard = self.inner.lock().unwrap();
        let current = self.load_locked(&mut guard)?.clone();

        let mut expired = Vec::new();
        let mut remaining = Vec::new();
        for policy in current.policies {
            let is_expired = policy
                .expires_at
                .as_deref()
                .and_then(parse_rfc3339_to_unix_nanos)
                .is_some_and(|exp_ns| exp_ns <= now_ns);
            if is_expired {
                expired.push(policy);
            } else {
                remaining.push(policy);
            }
        }
        if expired.is_empty() {
            return Ok(Vec::new());
        }

        let mut expired_sorted = expired.clone();
        expired_sorted.sort_by_key(|policy| {
            policy
                .expires_at
                .as_deref()
                .and_then(parse_rfc3339_to_unix_nanos)
                .unwrap_or(0)
        });

        let expiry_source = if source.trim().is_empty() {
            "runtime.expiry"
        } else {
            source.trim()
        };

        let mut history = current.history;
        let mut revision = current.revision;
        for policy in &expired_sorted {
            revision += 1;
            let mut module_ids = policy.module_ids.clone();
            module_ids.sort_by(|a, b| cmp_ignore_case(a, b));
            let exp_text = policy.expires_at.as_deref().unwrap_or("");
            history.insert(
                0,
                RuntimeProcessPolicyHistoryEntry {
                    revision,
                    time: now_rfc3339.to_owned(),
                    transport_kind: policy.transport_kind.clone(),
                    pool_key: policy.pool_key.clone(),
                    restart_policy: "automatic".to_string(),
                    reason: format!("Restart policy expired at {exp_text}."),
                    source: expiry_source.to_string(),
                    module_ids,
                    expires_at: None,
                    extra: BTreeMap::new(),
                },
            );
        }
        history.truncate(MAX_POLICY_HISTORY_ENTRIES);

        let next = RuntimeProcessPolicySnapshot {
            revision,
            policies: remaining,
            history,
            updated_at: now_rfc3339.to_owned(),
            extra: current.extra,
        };
        atomic_write_json(&self.path, &next)?;
        guard.snapshot = Some(next);
        Ok(expired)
    }

    pub(crate) fn clear_cache(&self) {
        let mut guard = self.inner.lock().unwrap();
        guard.snapshot = None;
        guard.preserved_corrupt.clear();
    }

    fn load_locked<'a>(
        &self,
        guard: &'a mut ProcessPolicyInner,
    ) -> Result<&'a RuntimeProcessPolicySnapshot> {
        if guard.snapshot.is_none() {
            let loaded = match fs::read(&self.path) {
                Ok(bytes) => self.parse_existing(guard, &bytes)?,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    RuntimeProcessPolicySnapshot {
                        revision: 1,
                        policies: Vec::new(),
                        history: Vec::new(),
                        updated_at: now_utc_rfc3339(),
                        extra: BTreeMap::new(),
                    }
                }
                Err(source) => return Err(StorageError::io(&self.path, source)),
            };
            guard.snapshot = Some(loaded);
        }
        Ok(guard.snapshot.as_ref().unwrap())
    }

    fn parse_existing(
        &self,
        guard: &mut ProcessPolicyInner,
        bytes: &[u8],
    ) -> Result<RuntimeProcessPolicySnapshot> {
        let slice = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
        let text = match std::str::from_utf8(slice) {
            Ok(t) => t,
            Err(err) => {
                let preserved_to = self.preserve_once(guard);
                return Err(StorageError::CorruptData {
                    path: self.path.clone(),
                    preserved_to,
                    message: format!("runtime.process-policies.json is not valid UTF-8: {err}"),
                });
            }
        };
        let value: Value = match serde_json::from_str(text) {
            Ok(v) => v,
            Err(err) => {
                let preserved_to = self.preserve_once(guard);
                return Err(StorageError::CorruptData {
                    path: self.path.clone(),
                    preserved_to,
                    message: err.to_string(),
                });
            }
        };
        if value.is_null() {
            return Ok(RuntimeProcessPolicySnapshot {
                revision: 1,
                policies: Vec::new(),
                history: Vec::new(),
                updated_at: now_utc_rfc3339(),
                extra: BTreeMap::new(),
            });
        }
        if !value.is_object() {
            let preserved_to = self.preserve_once(guard);
            return Err(StorageError::CorruptData {
                path: self.path.clone(),
                preserved_to,
                message: "runtime.process-policies.json must be a JSON object.".to_string(),
            });
        }
        serde_json::from_value(value).map_err(|err| {
            let preserved_to = self.preserve_once(guard);
            StorageError::CorruptData {
                path: self.path.clone(),
                preserved_to,
                message: err.to_string(),
            }
        })
    }

    fn preserve_once(&self, guard: &mut ProcessPolicyInner) -> Option<PathBuf> {
        if guard.preserved_corrupt.contains(&self.path) {
            return None;
        }
        let copy = preserve_unreadable_copy(&self.path).ok().flatten();
        guard.preserved_corrupt.insert(self.path.clone());
        copy
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::timestamp::unique_hex_id;

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "mpt-storage-policies-{label}-{}",
                unique_hex_id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn records_expires_with_offsets_and_caps_history() {
        let dir = TestDir::new("expire");
        let store = ProcessPolicyStore::new(&dir.0);

        let res = RuntimeProcessPolicyResult {
            success: true,
            transport_kind: "grpc-ipc".to_string(),
            pool_key: "pool-a".to_string(),
            state: "paused".to_string(),
            restart_policy: "paused".to_string(),
            message: "maintenance".to_string(),
            module_ids: vec!["Beta".to_string(), "alpha".to_string()],
            expires_at: None,
        };
        store
            .record_at(
                &res,
                "upgrade",
                "cli",
                Some("2026-06-01T10:00:00+02:00"), // 08:00:00Z
                "2026-06-01T07:00:00Z",
            )
            .unwrap();
        assert_eq!(store.current_policies().unwrap().len(), 1);
        assert_eq!(
            store.current_policies().unwrap()[0].expires_at.as_deref(),
            Some("2026-06-01T08:00:00.0000000+00:00")
        );

        let none = store.expire("2026-06-01T07:59:59Z", "runtime.expiry").unwrap();
        assert!(none.is_empty());

        let expired = store.expire("2026-06-01T08:00:00Z", "runtime.expiry").unwrap();
        assert_eq!(expired.len(), 1);
        assert!(store.current_policies().unwrap().is_empty());
        assert_eq!(store.history(10).unwrap()[0].restart_policy, "automatic");
    }
}
