//! Shared per-data-root runtime state (bounded telemetry history, cached snapshots,
//! and serialized write/log locks).

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use serde_json::Value;

use crate::model::TelemetryPoint;

pub const MAX_HISTORY_POINTS: usize = 360;

#[derive(Default)]
pub struct RootState {
    pub write_lock: tokio::sync::Mutex<()>,
    pub log_lock: Mutex<()>,
    inner: Mutex<InnerState>,
}

#[derive(Default)]
struct InnerState {
    history: VecDeque<TelemetryPoint>,
    last_status: Option<Value>,
    last_events: Option<Value>,
    last_diagnostics: Option<Value>,
    last_self_test: Option<Value>,
    last_test_result: Option<Value>,
}

#[derive(Debug, Clone, Default)]
pub struct CachedSnapshots {
    pub history: Vec<TelemetryPoint>,
    pub last_status: Option<Value>,
    pub last_events: Option<Value>,
    pub last_diagnostics: Option<Value>,
    pub last_self_test: Option<Value>,
    pub last_test_result: Option<Value>,
}

impl RootState {
    pub fn record_point(&self, point: TelemetryPoint) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(last) = inner.history.back()
            && last.timestamp == point.timestamp
            && last.surface_c == point.surface_c
            && last.dew_point_c == point.dew_point_c
            && last.cooling_enabled == point.cooling_enabled
        {
            return;
        }
        if inner.history.len() >= MAX_HISTORY_POINTS {
            inner.history.pop_front();
        }
        inner.history.push_back(point);
    }

    pub fn record_points(&self, points: Vec<TelemetryPoint>) {
        for point in points {
            self.record_point(point);
        }
    }

    pub fn clear_history(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.history.clear();
    }

    pub fn set_last_status(&self, value: Value) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.last_status = Some(value);
    }

    pub fn set_last_events(&self, value: Value) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.last_events = Some(value);
    }

    pub fn set_last_diagnostics(&self, value: Value) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.last_diagnostics = Some(value);
    }

    pub fn set_last_self_test(&self, value: Value) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.last_self_test = Some(value);
    }

    pub fn set_last_test_result(&self, value: Value) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.last_test_result = Some(value);
    }

    pub fn snapshot(&self) -> CachedSnapshots {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        CachedSnapshots {
            history: inner.history.iter().cloned().collect(),
            last_status: inner.last_status.clone(),
            last_events: inner.last_events.clone(),
            last_diagnostics: inner.last_diagnostics.clone(),
            last_self_test: inner.last_self_test.clone(),
            last_test_result: inner.last_test_result.clone(),
        }
    }

    pub fn history(&self) -> Vec<TelemetryPoint> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.history.iter().cloned().collect()
    }
}

pub fn shared_state(root: &Path) -> Arc<RootState> {
    static REGISTRY: OnceLock<Mutex<HashMap<PathBuf, Arc<RootState>>>> = OnceLock::new();
    let key = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let map = REGISTRY.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    Arc::clone(guard.entry(key).or_default())
}
