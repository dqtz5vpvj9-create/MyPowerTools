//! Structured JSONL log routing, rotation, tailing, and retention pruning.
//!
//! Mirrors `MyPowerTools.Runtime.LogRouter` with PascalCase wire compatibility
//! (`Time`, `PackageId`, `ModuleId`, `InvocationId`, `EventSeq`, `RequestId`,
//! `Level`, `Message`) and adds explicit [`LogRetentionPolicy`] pruning.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::atomic::{append_raw_line, read_tail_lines};
use crate::error::{Result, StorageError};
use crate::paths::sanitize_log_name;
use crate::redactor::redact_log_message;
use crate::timestamp::now_utc_rfc3339;

/// Default maximum message length (in UTF-16 code units) matching `LogRouter.DefaultMaxMessageChars`.
pub const DEFAULT_MAX_MESSAGE_CHARS: usize = 4096;
/// Default max file size before rotation (10 MiB) matching `LogRouter.DefaultMaxFileBytes`.
pub const DEFAULT_MAX_FILE_BYTES: u64 = 10 * 1024 * 1024;

/// Structured log entry matching `MyPowerTools.Runtime.LogRecord` (PascalCase on disk).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogRecord {
    #[serde(rename = "Time", alias = "time")]
    pub time: String,
    #[serde(rename = "PackageId", alias = "packageId")]
    pub package_id: String,
    #[serde(rename = "ModuleId", alias = "moduleId")]
    pub module_id: String,
    #[serde(rename = "InvocationId", alias = "invocationId", default)]
    pub invocation_id: String,
    #[serde(rename = "EventSeq", alias = "eventSeq", default)]
    pub event_seq: u64,
    #[serde(rename = "RequestId", alias = "requestId", default)]
    pub request_id: String,
    #[serde(rename = "Level", alias = "level")]
    pub level: String,
    #[serde(rename = "Message", alias = "message")]
    pub message: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

/// Optional metadata fields when appending a log record.
#[derive(Debug, Clone, Default)]
pub struct LogContext<'a> {
    pub invocation_id: Option<&'a str>,
    pub event_seq: Option<u64>,
    pub request_id: Option<&'a str>,
}

/// Retention rules for JSONL log files in the log directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogRetentionPolicy {
    /// Rotate active `.jsonl` file once its size reaches or exceeds this limit.
    pub max_file_bytes: u64,
    /// Number of rotated backup files (`.1`..=`.N`) kept per module. Defaults to 1
    /// for `.NET` `LogRouter` parity.
    pub max_rotated_files: usize,
    /// Optional maximum age for rotated (and stale) log files.
    pub max_age: Option<Duration>,
    /// Optional total byte cap across all managed log files in `logs/`.
    pub max_total_bytes: Option<u64>,
}

impl Default for LogRetentionPolicy {
    fn default() -> Self {
        Self {
            max_file_bytes: DEFAULT_MAX_FILE_BYTES,
            max_rotated_files: 1,
            max_age: None,
            max_total_bytes: None,
        }
    }
}

/// Summary returned by [`LogRouter::prune_logs`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogRetentionReport {
    pub removed_files: Vec<PathBuf>,
    pub freed_bytes: u64,
    pub remaining_bytes: u64,
    pub kept_files: usize,
}

/// Thread-safe JSONL log router matching `MyPowerTools.Runtime.LogRouter`.
pub struct LogRouter {
    log_dir: PathBuf,
    max_message_chars: usize,
    max_file_bytes: u64,
    max_rotated_files: usize,
    file_locks: Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>,
}

impl LogRouter {
    pub fn new(log_dir: PathBuf) -> Self {
        Self::with_limits(log_dir, DEFAULT_MAX_MESSAGE_CHARS, DEFAULT_MAX_FILE_BYTES, 1)
            .expect("default log limits are valid")
    }

    pub fn with_limits(
        log_dir: PathBuf,
        max_message_chars: usize,
        max_file_bytes: u64,
        max_rotated_files: usize,
    ) -> Result<Self> {
        if max_message_chars == 0 || max_file_bytes == 0 {
            return Err(StorageError::OutOfRange {
                message: "log max_message_chars and max_file_bytes must be positive.".to_string(),
            });
        }
        Ok(Self {
            log_dir,
            max_message_chars,
            max_file_bytes,
            max_rotated_files: max_rotated_files.max(1),
            file_locks: Mutex::new(HashMap::new()),
        })
    }

    pub fn log_dir(&self) -> &Path {
        &self.log_dir
    }

    pub fn log_path(&self, module_id: &str) -> PathBuf {
        self.log_dir
            .join(format!("{}.jsonl", sanitize_log_name(module_id)))
    }

    /// Redact, truncate, rotate if needed, and append a structured log record.
    pub fn append(
        &self,
        package_id: &str,
        module_id: &str,
        level: &str,
        message: &str,
        context: LogContext<'_>,
    ) -> Result<LogRecord> {
        self.append_at(package_id, module_id, level, message, context, &now_utc_rfc3339())
    }

    /// Append a log record using an explicit RFC 3339 timestamp.
    pub fn append_at(
        &self,
        package_id: &str,
        module_id: &str,
        level: &str,
        message: &str,
        context: LogContext<'_>,
        time: &str,
    ) -> Result<LogRecord> {
        let redacted = redact_log_message(message);
        let safe_message = truncate_message_utf16(&redacted, self.max_message_chars);
        let record = LogRecord {
            time: time.to_owned(),
            package_id: package_id.to_owned(),
            module_id: module_id.to_owned(),
            invocation_id: context.invocation_id.unwrap_or("").to_owned(),
            event_seq: context.event_seq.unwrap_or(0),
            request_id: context.request_id.unwrap_or("").to_owned(),
            level: level.to_owned(),
            message: safe_message,
            extra: BTreeMap::new(),
        };

        let path = self.log_path(module_id);
        let mut line = serde_json::to_vec(&record).map_err(|source| StorageError::json(&path, source))?;
        line.push(b'\n');

        let gate = self.lock_for(&path);
        let _guard = gate.lock().unwrap();
        self.rotate_if_needed(&path);
        append_raw_line(&path, &line)?;
        Ok(record)
    }

    /// Read up to the last `limit` valid JSONL log records for `module_id` strictly.
    pub fn tail(&self, module_id: &str, limit: usize) -> Result<Vec<LogRecord>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let path = self.log_path(module_id);
        let lines = read_tail_lines(&path, limit)?;
        let mut records = Vec::new();
        for line in lines {
            if line.trim().is_empty() {
                continue;
            }
            let record: LogRecord = serde_json::from_str(&line).map_err(|source| {
                StorageError::invalid_data(&path, format!("invalid log JSONL record: {source}"))
            })?;
            records.push(record);
        }
        Ok(records)
    }

    /// Read up to the last `limit` valid JSONL log records, skipping malformed lines
    /// and returning the skipped line count.
    pub fn tail_lossy(&self, module_id: &str, limit: usize) -> Result<(Vec<LogRecord>, usize)> {
        if limit == 0 {
            return Ok((Vec::new(), 0));
        }
        let path = self.log_path(module_id);
        let lines = read_tail_lines(&path, limit)?;
        let mut records = Vec::new();
        let mut skipped = 0usize;
        for line in lines {
            if line.trim().is_empty() {
                continue;
            }
            match serde_json::from_str::<LogRecord>(&line) {
                Ok(record) => records.push(record),
                Err(_) => skipped += 1,
            }
        }
        Ok((records, skipped))
    }

    /// Apply log retention rules across managed JSONL files (`*.jsonl` and `*.jsonl.<N>`)
    /// inside `log_dir`.
    ///
    /// Order of pruning:
    /// 1. Rotate any active `.jsonl` file whose size >= `policy.max_file_bytes` (when > 0).
    /// 2. Remove rotated backups with index > `policy.max_rotated_files`.
    /// 3. Remove files older than `policy.max_age` (relative to `now`).
    /// 4. If `policy.max_total_bytes` is set and total size exceeds it, remove oldest
    ///    rotated files first, then oldest active `.jsonl` files until within budget.
    pub fn prune_logs(
        &self,
        policy: &LogRetentionPolicy,
        now: SystemTime,
    ) -> Result<LogRetentionReport> {
        if !self.log_dir.exists() {
            return Ok(LogRetentionReport {
                removed_files: Vec::new(),
                freed_bytes: 0,
                remaining_bytes: 0,
                kept_files: 0,
            });
        }

        if policy.max_file_bytes > 0 {
            let active_files = collect_managed_log_files(&self.log_dir)?;
            for entry in active_files {
                if entry.rotation_index.is_none() && entry.size >= policy.max_file_bytes {
                    let gate = self.lock_for(&entry.path);
                    let _guard = gate.lock().unwrap();
                    rotate_path(&entry.path, policy.max_file_bytes, policy.max_rotated_files);
                }
            }
        }

        let mut files = collect_managed_log_files(&self.log_dir)?;
        let mut removed_files = Vec::new();
        let mut freed_bytes = 0u64;

        // Pass 1: drop excess rotated generations.
        let mut remaining = Vec::with_capacity(files.len());
        for entry in files.drain(..) {
            if let Some(idx) = entry.rotation_index {
                if idx > policy.max_rotated_files && remove_log_file(&entry.path) {
                    removed_files.push(entry.path);
                    freed_bytes += entry.size;
                    continue;
                }
            }
            remaining.push(entry);
        }
        files = remaining;

        // Pass 2: drop files older than max_age.
        if let Some(max_age) = policy.max_age {
            let mut next = Vec::with_capacity(files.len());
            for entry in files.drain(..) {
                let age = now.duration_since(entry.modified).unwrap_or(Duration::ZERO);
                if age > max_age && remove_log_file(&entry.path) {
                    removed_files.push(entry.path);
                    freed_bytes += entry.size;
                    continue;
                }
                next.push(entry);
            }
            files = next;
        }

        // Pass 3: enforce max_total_bytes (prefer removing rotated files before active ones).
        let mut total_bytes: u64 = files.iter().map(|e| e.size).sum();
        if let Some(max_total) = policy.max_total_bytes {
            if total_bytes > max_total {
                files.sort_by(|a, b| {
                    let a_is_rotated = a.rotation_index.is_some();
                    let b_is_rotated = b.rotation_index.is_some();
                    b_is_rotated
                        .cmp(&a_is_rotated)
                        .then_with(|| a.modified.cmp(&b.modified))
                        .then_with(|| b.rotation_index.cmp(&a.rotation_index))
                        .then_with(|| a.path.cmp(&b.path))
                });

                let mut kept = Vec::new();
                for entry in files.drain(..) {
                    if total_bytes > max_total && remove_log_file(&entry.path) {
                        total_bytes = total_bytes.saturating_sub(entry.size);
                        freed_bytes += entry.size;
                        removed_files.push(entry.path);
                    } else {
                        kept.push(entry);
                    }
                }
                files = kept;
            }
        }

        Ok(LogRetentionReport {
            removed_files,
            freed_bytes,
            remaining_bytes: total_bytes,
            kept_files: files.len(),
        })
    }

    fn lock_for(&self, path: &Path) -> Arc<Mutex<()>> {
        let mut map = self.file_locks.lock().unwrap();
        map.entry(path.to_path_buf())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    fn rotate_if_needed(&self, path: &Path) {
        rotate_path(path, self.max_file_bytes, self.max_rotated_files);
    }
}

fn rotate_path(path: &Path, max_file_bytes: u64, max_rotated_files: usize) {
    let Ok(meta) = fs::metadata(path) else {
        return;
    };
    if meta.len() < max_file_bytes {
        return;
    }

    if max_rotated_files == 0 {
        let _ = fs::remove_file(path);
        return;
    }

    // Shift older rotations `.N-1` -> `.N` best-effort so `.1` holds the newest rotated log.
    for idx in (2..=max_rotated_files).rev() {
        let src = rotated_log_path(path, idx - 1);
        let dst = rotated_log_path(path, idx);
        if src.exists() {
            let _ = fs::rename(&src, &dst);
        }
    }

    let first_rotated = rotated_log_path(path, 1);
    let _ = fs::rename(path, first_rotated);
}

fn rotated_log_path(base: &Path, index: usize) -> PathBuf {
    let mut name = base.as_os_str().to_os_string();
    name.push(format!(".{index}"));
    PathBuf::from(name)
}

fn remove_log_file(path: &Path) -> bool {
    fs::remove_file(path).is_ok()
}

struct ManagedLogFile {
    path: PathBuf,
    size: u64,
    modified: SystemTime,
    rotation_index: Option<usize>,
}

fn collect_managed_log_files(dir: &Path) -> Result<Vec<ManagedLogFile>> {
    let mut out = Vec::new();
    let entries = fs::read_dir(dir).map_err(|source| StorageError::io(dir, source))?;
    for entry in entries {
        let entry = entry.map_err(|source| StorageError::io(dir, source))?;
        let path = entry.path();
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(rotation_index) = parse_log_rotation_index(&name) else {
            continue;
        };
        let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        out.push(ManagedLogFile {
            path,
            size: meta.len(),
            modified,
            rotation_index,
        });
    }
    Ok(out)
}

fn parse_log_rotation_index(file_name: &str) -> Option<Option<usize>> {
    if file_name.ends_with(".jsonl") {
        return Some(None);
    }
    if let Some((stem, suffix)) = file_name.rsplit_once('.') {
        if stem.ends_with(".jsonl")
            && !suffix.is_empty()
            && suffix.chars().all(|c| c.is_ascii_digit())
        {
            if let Ok(index) = suffix.parse::<usize>() {
                return Some(Some(index));
            }
        }
    }
    None
}

/// Truncate matching `LogRouter.TruncateMessage` using UTF-16 code unit count,
/// without splitting a Unicode scalar value.
fn truncate_message_utf16(value: &str, max_chars: usize) -> String {
    let total_units = value.encode_utf16().count();
    if total_units <= max_chars {
        return value.to_owned();
    }
    let mut used = 0usize;
    let mut end = 0usize;
    for ch in value.chars() {
        let w = ch.len_utf16();
        if used + w > max_chars {
            break;
        }
        used += w;
        end += ch.len_utf8();
    }
    let omitted = total_units - used;
    format!("{}... [truncated {omitted} chars]", &value[..end])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::timestamp::unique_hex_id;

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "mpt-storage-logs-{label}-{}",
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
    fn appends_redacts_truncates_rotates_and_tails() {
        let dir = TestDir::new("rotate");
        let router = LogRouter::with_limits(dir.0.clone(), 30, 180, 2).unwrap();

        let rec = router
            .append(
                "pkg.demo",
                "demo/tool",
                "info",
                "password=supersecret and some trailing payload text",
                LogContext {
                    invocation_id: Some("inv-1"),
                    event_seq: Some(42),
                    request_id: Some("req-7"),
                },
            )
            .unwrap();
        assert!(rec.message.starts_with("password=****"));
        assert!(rec.message.contains("[truncated"));

        // Verify PascalCase keys on disk for .NET parity.
        let path = router.log_path("demo/tool");
        assert!(path.ends_with("demo_tool.jsonl"));
        let raw: Value = serde_json::from_str(fs::read_to_string(&path).unwrap().trim()).unwrap();
        assert_eq!(raw["PackageId"], "pkg.demo");
        assert_eq!(raw["EventSeq"], 42);

        // Trigger rotation.
        router
            .append("pkg.demo", "demo/tool", "info", "second line", LogContext::default())
            .unwrap();
        assert!(rotated_log_path(&path, 1).exists());

        let tail = router.tail("demo/tool", 5).unwrap();
        assert_eq!(tail.len(), 1);
        assert_eq!(tail[0].message, "second line");
    }

    #[test]
    fn prune_logs_enforces_rotations_age_and_total_bytes() {
        let dir = TestDir::new("prune");
        let router = LogRouter::new(dir.0.clone());
        let unrelated = dir.0.join("keep.txt");
        fs::write(&unrelated, b"do not touch").unwrap();

        let base = dir.0.join("app.jsonl");
        fs::write(&base, "a".repeat(100)).unwrap();
        fs::write(dir.0.join("app.jsonl.1"), "b".repeat(100)).unwrap();
        fs::write(dir.0.join("app.jsonl.2"), "c".repeat(100)).unwrap();
        fs::write(dir.0.join("app.jsonl.3"), "d".repeat(100)).unwrap();

        let report = router
            .prune_logs(
                &LogRetentionPolicy {
                    max_file_bytes: 0,
                    max_rotated_files: 2,
                    max_age: None,
                    max_total_bytes: Some(210),
                },
                SystemTime::now(),
            )
            .unwrap();
        assert_eq!(report.removed_files.len(), 2);
        assert!(unrelated.exists());
        assert!(base.exists());
        assert!(report.remaining_bytes <= 210);
    }
}
