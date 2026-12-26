//! Append-only bounded audit log (`audit.jsonl`) and reversible rollback registry (`rollbacks.json`).

#![cfg(feature = "backend")]

use std::path::Path;

use anyhow::{Context, Result};

use crate::crypto_util::random_id_hex32;
use crate::models::{AuditEntry, CleanupPlan, RollbackKind, RollbackRecord, ServiceRollbackItem, TOOL_ID, sanitize_path};
use crate::report::write_atomically;
use crate::time_util::now_rfc3339;

const AUDIT_FILE: &str = "audit.jsonl";
const ROLLBACK_FILE: &str = "rollbacks.json";
const MAX_AUDIT_ENTRIES: usize = 512;
const MAX_ROLLBACK_RECORDS: usize = 64;

pub fn append_audit(
    state_dir: &Path,
    action_id: &str,
    permission_level: &str,
    target: &str,
    reason: &str,
    succeeded: bool,
    result: &str,
    detail: &str,
) -> Result<AuditEntry> {
    std::fs::create_dir_all(state_dir).context("create state dir for audit")?;
    let entry = AuditEntry {
        audit_id: random_id_hex32().unwrap_or_else(|_| "00000000000000000000000000000000".to_string()),
        timestamp_utc: now_rfc3339(),
        module_id: TOOL_ID.to_string(),
        action_id: action_id.to_string(),
        permission_level: permission_level.to_string(),
        target: sanitize_path(target),
        reason: reason.to_string(),
        succeeded,
        result: result.to_string(),
        detail: sanitize_path(detail),
    };

    let mut entries = read_audit_entries(state_dir, MAX_AUDIT_ENTRIES.saturating_sub(1));
    entries.push(entry.clone());
    let mut buf = String::new();
    for item in &entries {
        if let Ok(line) = serde_json::to_string(item) {
            buf.push_str(&line);
            buf.push('\n');
        }
    }
    write_atomically(&state_dir.join(AUDIT_FILE), buf.as_bytes())?;
    Ok(entry)
}

pub fn read_audit_entries(state_dir: &Path, limit: usize) -> Vec<AuditEntry> {
    let path = state_dir.join(AUDIT_FILE);
    let Ok(content) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut entries: Vec<AuditEntry> = content
        .lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|line| serde_json::from_str::<AuditEntry>(line).ok())
        .collect();
    if entries.len() > limit {
        let drop_count = entries.len() - limit;
        entries.drain(0..drop_count);
    }
    entries
}

pub fn record_pending_plan_rollback(
    state_dir: &Path,
    description: impl Into<String>,
    plan: CleanupPlan,
) -> Result<RollbackRecord> {
    let record = RollbackRecord {
        rollback_id: random_id_hex32()?,
        created_at_utc: now_rfc3339(),
        kind: RollbackKind::PendingPlan,
        description: description.into(),
        reversible: true,
        applied: false,
        applied_at_utc: None,
        saved_plan: Some(plan),
        services: Vec::new(),
    };
    push_rollback_record(state_dir, record.clone())?;
    Ok(record)
}

pub fn record_service_state_rollback(
    state_dir: &Path,
    description: impl Into<String>,
    services: Vec<ServiceRollbackItem>,
) -> Result<RollbackRecord> {
    let record = RollbackRecord {
        rollback_id: random_id_hex32()?,
        created_at_utc: now_rfc3339(),
        kind: RollbackKind::ServiceState,
        description: description.into(),
        reversible: !services.is_empty(),
        applied: false,
        applied_at_utc: None,
        saved_plan: None,
        services,
    };
    push_rollback_record(state_dir, record.clone())?;
    Ok(record)
}

pub fn read_rollback_records(state_dir: &Path) -> Vec<RollbackRecord> {
    let path = state_dir.join(ROLLBACK_FILE);
    let Ok(bytes) = std::fs::read(path) else {
        return Vec::new();
    };
    serde_json::from_slice::<Vec<RollbackRecord>>(&bytes).unwrap_or_default()
}

/// Returns a redacted copy suitable for UI/IPC listing (omits raw confirmationToken from saved plans).
pub fn read_rollback_records_sanitized(state_dir: &Path) -> Vec<RollbackRecord> {
    read_rollback_records(state_dir)
        .into_iter()
        .map(|mut rec| {
            if let Some(plan) = rec.saved_plan.as_mut() {
                plan.confirmation_token = "****".to_string();
            }
            rec
        })
        .collect()
}

pub fn save_rollback_records(state_dir: &Path, records: &[RollbackRecord]) -> Result<()> {
    std::fs::create_dir_all(state_dir).context("create state dir for rollbacks")?;
    let bytes = serde_json::to_vec_pretty(records).context("serialize rollback records")?;
    write_atomically(&state_dir.join(ROLLBACK_FILE), &bytes)
}

fn push_rollback_record(state_dir: &Path, record: RollbackRecord) -> Result<()> {
    let mut records = read_rollback_records(state_dir);
    records.push(record);
    if records.len() > MAX_ROLLBACK_RECORDS {
        let drop_count = records.len() - MAX_ROLLBACK_RECORDS;
        records.drain(0..drop_count);
    }
    save_rollback_records(state_dir, &records)
}
