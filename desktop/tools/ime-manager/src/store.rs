use crate::models::{
    BackupRecord, InputMethodPlan, InputMethodSnapshot, InputRemapTaskState,
    RemapActionAuditEntry, RemapHostMetadata, format_rfc3339_utc, format_unix_secs_compact,
};
use crate::remap;
use crate::tip::ParsedTipString;
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

pub const TOOL_ID: &str = "ime-manager";
pub const WIN_SPACE_SHIFT_CONFIG_FILE: &str = "win-space-shift.json";
pub const WIN_SPACE_SHIFT_TASK_FILE: &str = "win-space-shift-task.json";
pub const REMAP_HOST_META_FILE: &str = "win-space-shift-host.json";
pub const MANAGED_TIPS_FILE: &str = "managed-input-methods.json";
pub const BACKUPS_DIR: &str = "backups";
pub const STAGING_DIR: &str = "staging";
pub const LATEST_BACKUP_FILE: &str = "latest.json";
pub const ACTION_AUDIT_FILE: &str = "action-audit.jsonl";

pub const MAX_STATE_FILE_BYTES: u64 = 64 * 1024;
pub const MAX_BACKUP_FILE_BYTES: u64 = 1024 * 1024;
pub const MAX_AUDIT_FILE_BYTES: u64 = 2 * 1024 * 1024;

static BACKUP_SEQ: AtomicU64 = AtomicU64::new(1);

pub fn tool_state_dir(root: &Path) -> PathBuf {
    root.join("state").join("tools").join(TOOL_ID)
}

pub fn win_space_shift_config_path(root: &Path) -> PathBuf {
    tool_state_dir(root).join(WIN_SPACE_SHIFT_CONFIG_FILE)
}

pub fn win_space_shift_task_path(root: &Path) -> PathBuf {
    tool_state_dir(root).join(WIN_SPACE_SHIFT_TASK_FILE)
}

pub fn remap_host_meta_path(root: &Path) -> PathBuf {
    tool_state_dir(root).join(REMAP_HOST_META_FILE)
}

pub fn managed_tips_path(root: &Path) -> PathBuf {
    tool_state_dir(root).join(MANAGED_TIPS_FILE)
}

pub fn backups_dir(root: &Path) -> PathBuf {
    tool_state_dir(root).join(BACKUPS_DIR)
}

pub fn staging_dir(root: &Path) -> PathBuf {
    tool_state_dir(root).join(STAGING_DIR)
}

pub fn latest_backup_path(root: &Path) -> PathBuf {
    backups_dir(root).join(LATEST_BACKUP_FILE)
}

pub fn action_audit_path(root: &Path) -> PathBuf {
    tool_state_dir(root).join(ACTION_AUDIT_FILE)
}

/// Returns a per-data-root mutex so concurrent operations against distinct roots do not contend.
pub fn root_lock(root: &Path) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();
    let canonical = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let map = LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .entry(canonical)
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

/// Returns `Some(false)` if missing, `Some(val)` if readable, or `None` if reparse/oversized/corrupt.
pub fn read_win_space_maps_to_shift(root: &Path) -> Option<bool> {
    let path = win_space_shift_config_path(root);
    if remap::contains_reparse_point_within(root, &path) {
        return None;
    }
    let meta = match fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return Some(false),
        Err(_) => return None,
    };
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_STATE_FILE_BYTES {
        return None;
    }
    let bytes = read_bounded_file(&path, MAX_STATE_FILE_BYTES)?;
    let text = std::str::from_utf8(&bytes).ok()?;
    let trimmed = text.strip_prefix('\u{feff}').unwrap_or(text);
    let doc: serde_json::Value = serde_json::from_str(trimmed).ok()?;
    doc.as_object()
        .and_then(|obj| obj.get("enabled"))
        .and_then(serde_json::Value::as_bool)
}

pub fn write_win_space_maps_to_shift(root: &Path, enabled: bool) -> anyhow::Result<()> {
    let path = win_space_shift_config_path(root);
    ensure_no_reparse_under(root, &path)?;
    let payload = serde_json::json!({
        "schemaVersion": 1,
        "enabled": enabled
    });
    let text = serde_json::to_string(&payload)?;
    write_atomic(&path, text.as_bytes())
}

pub fn read_managed_tips(root: &Path) -> Vec<String> {
    let path = managed_tips_path(root);
    let Some(bytes) = read_bounded_under(root, &path, MAX_STATE_FILE_BYTES) else {
        return Vec::new();
    };
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return Vec::new();
    };
    let trimmed = text.strip_prefix('\u{feff}').unwrap_or(text);
    let Ok(doc) = serde_json::from_str::<serde_json::Value>(trimmed) else {
        return Vec::new();
    };
    let Some(items) = doc.get("tipStrings").and_then(serde_json::Value::as_array) else {
        return Vec::new();
    };
    let mut result = Vec::new();
    for item in items {
        if let Some(raw) = item.as_str()
            && let Some(parsed) = ParsedTipString::try_parse(raw)
            && !result
                .iter()
                .any(|existing: &String| existing.eq_ignore_ascii_case(&parsed.canonical))
        {
            result.push(parsed.canonical);
        }
    }
    result
}

pub fn write_managed_tips(root: &Path, tips: &[String]) -> anyhow::Result<()> {
    let path = managed_tips_path(root);
    ensure_no_reparse_under(root, &path)?;
    let payload = serde_json::json!({
        "schemaVersion": 1,
        "tipStrings": tips
    });
    let text = serde_json::to_string(&payload)?;
    write_atomic(&path, text.as_bytes())
}

pub fn read_task_state(root: &Path) -> Option<InputRemapTaskState> {
    let path = win_space_shift_task_path(root);
    let bytes = read_bounded_under(root, &path, MAX_STATE_FILE_BYTES)?;
    let text = std::str::from_utf8(&bytes).ok()?;
    let trimmed = text.strip_prefix('\u{feff}').unwrap_or(text);
    let state: InputRemapTaskState = serde_json::from_str(trimmed).ok()?;
    if state.source_length < 0 || state.task_name.trim().is_empty() {
        return None;
    }
    Some(state)
}

pub fn write_task_state(root: &Path, state: &InputRemapTaskState) -> anyhow::Result<()> {
    let path = win_space_shift_task_path(root);
    ensure_no_reparse_under(root, &path)?;
    let text = serde_json::to_string_pretty(state)?;
    write_atomic(&path, text.as_bytes())
}

pub fn remove_task_state(root: &Path) {
    let path = win_space_shift_task_path(root);
    if !remap::contains_reparse_point_within(root, &path) {
        let _ = fs::remove_file(path);
    }
}

pub fn read_remap_host_meta(root: &Path) -> Option<RemapHostMetadata> {
    let path = remap_host_meta_path(root);
    let bytes = read_bounded_under(root, &path, MAX_STATE_FILE_BYTES)?;
    let text = std::str::from_utf8(&bytes).ok()?;
    let trimmed = text.strip_prefix('\u{feff}').unwrap_or(text);
    let meta: RemapHostMetadata = serde_json::from_str(trimmed).ok()?;
    if meta.schema_version != 1
        || !remap::is_hex(&meta.source_sha256, 64)
        || !remap::is_hex(&meta.broker_sha256, 64)
    {
        return None;
    }
    Some(meta)
}

pub fn write_remap_host_meta(root: &Path, meta: &RemapHostMetadata) -> anyhow::Result<()> {
    let path = remap_host_meta_path(root);
    ensure_no_reparse_under(root, &path)?;
    let text = serde_json::to_string_pretty(meta)?;
    write_atomic(&path, text.as_bytes())
}

pub fn remove_remap_host_meta(root: &Path) {
    let path = remap_host_meta_path(root);
    if !remap::contains_reparse_point_within(root, &path) {
        let _ = fs::remove_file(path);
    }
}

pub fn write_backup(
    root: &Path,
    snapshot: &InputMethodSnapshot,
    plan: &InputMethodPlan,
    win_space_maps_to_shift: bool,
) -> anyhow::Result<BackupRecord> {
    let now = SystemTime::now();
    let dur = now.duration_since(UNIX_EPOCH).unwrap_or_default();
    let seq = BACKUP_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = format!(
        "backup-{}-{seq:04}.json",
        format_unix_secs_compact(dur.as_secs() as i64, dur.subsec_millis())
    );
    let relative_path = format!("state/tools/{TOOL_ID}/{BACKUPS_DIR}/{file_name}");
    let record = BackupRecord {
        schema_version: 1,
        created_at: format_rfc3339_utc(now),
        relative_path,
        snapshot: snapshot.clone(),
        plan: plan.clone(),
        win_space_maps_to_shift,
    };
    let text = serde_json::to_string_pretty(&record)?;
    let dir = backups_dir(root);
    let target = dir.join(&file_name);
    let latest = dir.join(LATEST_BACKUP_FILE);
    ensure_no_reparse_under(root, &target)?;
    ensure_no_reparse_under(root, &latest)?;
    write_atomic(&target, text.as_bytes())?;
    write_atomic(&latest, text.as_bytes())?;
    Ok(record)
}

pub fn read_latest_backup(root: &Path) -> Option<BackupRecord> {
    let path = latest_backup_path(root);
    read_backup_file_under(root, &path).ok()
}

pub fn read_backup_by_relative_path(
    root: &Path,
    relative_path: &str,
) -> anyhow::Result<BackupRecord> {
    let expected_prefix = format!("state/tools/{TOOL_ID}/{BACKUPS_DIR}/");
    let trimmed = relative_path.trim();
    if trimmed.contains('\0') || trimmed.contains('\\') || trimmed.contains(':') {
        anyhow::bail!("备份路径包含非法字符。");
    }
    let Some(file_name) = trimmed.strip_prefix(&expected_prefix) else {
        anyhow::bail!("备份路径必须位于 {expected_prefix} 下。");
    };
    if file_name.is_empty()
        || file_name.contains('/')
        || file_name == "."
        || file_name == ".."
        || !file_name.to_ascii_lowercase().ends_with(".json")
    {
        anyhow::bail!("备份文件名无效。");
    }
    let path = backups_dir(root).join(file_name);
    read_backup_file_under(root, &path)
}

pub fn list_backups(root: &Path, limit: usize) -> Vec<BackupRecord> {
    if limit == 0 {
        return Vec::new();
    }
    let dir = backups_dir(root);
    if remap::contains_reparse_point_within(root, &dir) {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.eq_ignore_ascii_case(LATEST_BACKUP_FILE)
                || !name.to_ascii_lowercase().ends_with(".json")
            {
                return None;
            }
            Some(name)
        })
        .collect();
    names.sort_by(|a, b| b.cmp(a));
    let mut out = Vec::new();
    for name in names {
        if out.len() >= limit {
            break;
        }
        let path = dir.join(&name);
        if let Ok(record) = read_backup_file_under(root, &path) {
            out.push(record);
        }
    }
    out
}

fn read_backup_file_under(root: &Path, path: &Path) -> anyhow::Result<BackupRecord> {
    if remap::contains_reparse_point_within(root, path) {
        anyhow::bail!("备份路径包含符号链接或重解析点。");
    }
    let bytes = read_bounded_file(path, MAX_BACKUP_FILE_BYTES)
        .ok_or_else(|| anyhow::anyhow!("备份文件不存在、不可读或超过大小限制。"))?;
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| anyhow::anyhow!("备份文件不是有效的 UTF-8 JSON。"))?;
    let trimmed = text.strip_prefix('\u{feff}').unwrap_or(text);
    let record: BackupRecord =
        serde_json::from_str(trimmed).map_err(|e| anyhow::anyhow!("备份文件格式无效：{e}"))?;
    if record.schema_version != 1 {
        anyhow::bail!("不支持的备份版本：{}", record.schema_version);
    }
    Ok(record)
}

pub fn redact_sensitive(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    let markers = ["authorization:", "password=", "secret=", "token=", "bearer "];
    while !rest.is_empty() {
        let lower = rest.to_ascii_lowercase();
        let next = markers
            .iter()
            .filter_map(|m| lower.find(m).map(|pos| (pos, *m)))
            .min_by_key(|(pos, _)| *pos);
        let Some((pos, marker)) = next else {
            out.push_str(rest);
            break;
        };
        let end_marker = pos + marker.len();
        out.push_str(&rest[..end_marker]);
        let after = &rest[end_marker..];
        if marker == "authorization:" {
            let trimmed = after.trim_start();
            let lead_ws = after.len() - trimmed.len();
            out.push_str(&after[..lead_ws]);
            let after_ws = &after[lead_ws..];
            if after_ws
                .get(..7)
                .is_some_and(|p| p.eq_ignore_ascii_case("bearer "))
            {
                out.push_str(&after_ws[..7]);
                let skip = after_ws[7..]
                    .find(|c: char| c.is_whitespace() || c == ';' || c == ',')
                    .unwrap_or(after_ws[7..].len());
                out.push_str("[REDACTED]");
                rest = &after_ws[7 + skip..];
            } else {
                let skip = after_ws
                    .find(|c: char| c.is_whitespace() || c == ';' || c == ',')
                    .unwrap_or(after_ws.len());
                out.push_str("[REDACTED]");
                rest = &after_ws[skip..];
            }
        } else {
            let skip = after
                .find(|c: char| c.is_whitespace() || c == ';' || c == ',' || c == '&')
                .unwrap_or(after.len());
            out.push_str("[REDACTED]");
            rest = &after[skip..];
        }
    }
    out
}

pub fn append_action_audit(root: &Path, entry: &RemapActionAuditEntry) {
    let path = action_audit_path(root);
    if remap::contains_reparse_point_within(root, &path) {
        return;
    }
    if let Some(parent) = path.parent()
        && fs::create_dir_all(parent).is_err()
    {
        return;
    }
    if remap::contains_reparse_point_within(root, &path) {
        return;
    }
    if let Ok(meta) = fs::symlink_metadata(&path)
        && meta.len() > MAX_AUDIT_FILE_BYTES
    {
        return;
    }
    let sanitized = RemapActionAuditEntry {
        timestamp: entry.timestamp.clone(),
        action: entry.action.clone(),
        source_file_name: entry.source_file_name.clone(),
        broker_file_name: entry.broker_file_name.clone(),
        result: entry.result.clone(),
        detail: redact_sensitive(&entry.detail),
    };
    let Ok(line) = serde_json::to_string(&sanitized) else {
        return;
    };
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(file, "{line}");
    }
}

pub fn read_action_audit(root: &Path) -> Vec<RemapActionAuditEntry> {
    let path = action_audit_path(root);
    let Some(bytes) = read_bounded_under(root, &path, MAX_AUDIT_FILE_BYTES) else {
        return Vec::new();
    };
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return Vec::new();
    };
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| serde_json::from_str::<RemapActionAuditEntry>(line).ok())
        .collect()
}

pub fn ensure_no_reparse_under(root: &Path, path: &Path) -> anyhow::Result<()> {
    if remap::contains_reparse_point_within(root, path) {
        anyhow::bail!("目标路径包含符号链接或重解析点：{}", path.display());
    }
    Ok(())
}

fn read_bounded_under(root: &Path, path: &Path, max_bytes: u64) -> Option<Vec<u8>> {
    if remap::contains_reparse_point_within(root, path) {
        return None;
    }
    read_bounded_file(path, max_bytes)
}

fn read_bounded_file(path: &Path, max_bytes: u64) -> Option<Vec<u8>> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > max_bytes {
        return None;
    }
    let mut file = File::open(path).ok()?;
    let mut buf = Vec::with_capacity(meta.len() as usize);
    (&mut file)
        .take(max_bytes + 1)
        .read_to_end(&mut buf)
        .ok()?;
    if buf.is_empty() || buf.len() as u64 > max_bytes {
        return None;
    }
    Some(buf)
}

pub fn write_atomic(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("目标路径缺少父目录：{}", path.display()))?;
    if remap::is_reparse_point(path) {
        anyhow::bail!("目标文件不能是符号链接或重解析点：{}", path.display());
    }
    fs::create_dir_all(parent)?;
    if remap::is_reparse_point(parent) || remap::is_reparse_point(path) {
        anyhow::bail!("目标目录或文件不能是符号链接或重解析点：{}", path.display());
    }
    let seq = BACKUP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!(
        "{}.{seq}.tmp",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("state")
    );
    let tmp_path = parent.join(tmp_name);
    let write_res = (|| -> std::io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        file.write_all(bytes)?;
        file.flush()?;
        file.sync_data()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err.into());
    }
    if let Err(err) = remap::move_file_replace(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err.into());
    }
    Ok(())
}
