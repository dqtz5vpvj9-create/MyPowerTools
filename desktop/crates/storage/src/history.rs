//! Bounded in-memory command and notification history buffers plus persistent
//! notification read state.
//!
//! Mirrors `BoundedHistoryBuffer<T>`, `HistoryRecordText`, `CommandHistory`, and
//! `NotificationCenter` in `src/MyPowerTools.Runtime/`, and adds
//! [`NotificationReadStateStore`] persisted at `state/notification-read-state.json`.

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::atomic::{atomic_write_json, preserve_unreadable_copy, read_json};
use crate::error::{Result, StorageError};
use crate::redactor::redact_log_message;
use crate::timestamp::{
    cmp_ignore_case, eq_ignore_case, now_utc_rfc3339, parse_rfc3339_to_unix_nanos, unique_hex_id,
};

/// Fixed per-record byte overhead matching `HistoryRecordText.RecordOverheadBytes`.
pub const RECORD_OVERHEAD_BYTES: u64 = 512;
const TRUNCATION_MARKER: &str = "… [truncated]";
const DEFAULT_MAX_READ_STATE_IDS: usize = 10_000;

/// Retention limits for a bounded history buffer. Bytes charge UTF-16 code units
/// plus [`RECORD_OVERHEAD_BYTES`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryBufferOptions {
    pub max_entries: usize,
    pub max_bytes: u64,
    pub max_record_bytes: usize,
}

impl HistoryBufferOptions {
    /// Defaults matching `HistoryBufferOptions.CommandDefaults` (4096, 4 MiB, 16 KiB).
    pub const fn command_defaults() -> Self {
        Self {
            max_entries: 4096,
            max_bytes: 4 * 1024 * 1024,
            max_record_bytes: 16 * 1024,
        }
    }

    /// Defaults matching `HistoryBufferOptions.NotificationDefaults` (2048, 2 MiB, 16 KiB).
    pub const fn notification_defaults() -> Self {
        Self {
            max_entries: 2048,
            max_bytes: 2 * 1024 * 1024,
            max_record_bytes: 16 * 1024,
        }
    }

    /// Validate option bounds matching `HistoryBufferOptions.Validate()`.
    pub fn validate(&self) -> Result<()> {
        if self.max_entries == 0
            || self.max_bytes < RECORD_OVERHEAD_BYTES
            || (self.max_record_bytes as u64) < RECORD_OVERHEAD_BYTES
            || (self.max_record_bytes as u64) > self.max_bytes
        {
            return Err(StorageError::OutOfRange {
                message: "History requires positive entries and 512 <= record bytes <= buffer bytes."
                    .to_string(),
            });
        }
        Ok(())
    }
}

/// Unfiltered lifetime counters matching `MyPowerTools.Runtime.HistoryBufferStats`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryBufferStats {
    pub count: usize,
    pub retained_bytes: u64,
    pub max_entries: usize,
    pub max_bytes: u64,
    pub max_record_bytes: usize,
    pub added_count: u64,
    pub evicted_count: u64,
    pub truncated_count: u64,
    pub truncated_bytes: u64,
    pub rejected_count: u64,
    pub unread_count: usize,
    pub evicted_unread_count: u64,
    pub last_evicted_at: Option<String>,
    pub last_evicted_unread_at: Option<String>,
    pub unretained_completion_count: u64,
}

/// Charge UTF-16 code units * 2 bytes, matching `HistoryRecordText.Bytes`.
pub fn utf16_bytes(value: &str) -> u64 {
    (value.encode_utf16().count() as u64) * 2
}

/// Truncate `value` to fit within `max_bytes` of UTF-16 text without splitting
/// surrogate pairs, combining sequences, variation selectors, skin-tone modifiers,
/// regional indicator pairs, or ZWJ emoji sequences.
///
/// Redaction MUST be performed before calling `fit_text`.
pub fn fit_text(value: &str, max_bytes: u64) -> String {
    if utf16_bytes(value) <= max_bytes {
        return value.to_owned();
    }
    let max_units = (max_bytes / 2) as usize;
    let marker_units = TRUNCATION_MARKER.encode_utf16().count();
    let marker = if max_units >= marker_units {
        TRUNCATION_MARKER
    } else {
        ""
    };
    let content_budget = max_units.saturating_sub(marker.encode_utf16().count());

    let mut used_units = 0usize;
    let mut end_byte = 0usize;
    while end_byte < value.len() {
        let cluster_len = next_text_element_len(&value[end_byte..]);
        let cluster = &value[end_byte..end_byte + cluster_len];
        let cluster_units = cluster.encode_utf16().count();
        if used_units + cluster_units > content_budget {
            break;
        }
        used_units += cluster_units;
        end_byte += cluster_len;
    }

    let mut out = String::with_capacity(end_byte + marker.len());
    out.push_str(&value[..end_byte]);
    out.push_str(marker);
    out
}

fn next_text_element_len(s: &str) -> usize {
    let mut chars = s.char_indices();
    let Some((_, first)) = chars.next() else {
        return 0;
    };
    let mut end = first.len_utf8();

    if first == '\r' && s[end..].starts_with('\n') {
        return end + 1;
    }

    let mut prev_was_zwj = first == '\u{200D}';
    let mut ri_count = usize::from(is_regional_indicator(first));

    while end < s.len() {
        let Some(next) = s[end..].chars().next() else {
            break;
        };
        if prev_was_zwj {
            end += next.len_utf8();
            prev_was_zwj = false;
            continue;
        }
        if next == '\u{200D}' {
            end += next.len_utf8();
            prev_was_zwj = true;
            continue;
        }
        if is_grapheme_extend(next) {
            end += next.len_utf8();
            continue;
        }
        if ri_count == 1 && is_regional_indicator(next) {
            end += next.len_utf8();
            ri_count += 1;
            continue;
        }
        break;
    }

    end
}

fn is_regional_indicator(ch: char) -> bool {
    ('\u{1F1E6}'..='\u{1F1FF}').contains(&ch)
}

fn is_grapheme_extend(ch: char) -> bool {
    matches!(
        ch,
        '\u{0300}'..='\u{036F}'
            | '\u{1AB0}'..='\u{1AFF}'
            | '\u{1DC0}'..='\u{1DFF}'
            | '\u{200C}'
            | '\u{20D0}'..='\u{20FF}'
            | '\u{FE00}'..='\u{FE0F}'
            | '\u{FE20}'..='\u{FE2F}'
            | '\u{1F3FB}'..='\u{1F3FF}'
            | '\u{E0100}'..='\u{E01EF}'
    )
}

struct BufferEntry<T> {
    id: String,
    value: T,
    bytes: u64,
    time: String,
    unread: bool,
}

/// Generic bounded FIFO history buffer matching `MyPowerTools.Runtime.BoundedHistoryBuffer<T>`.
pub struct BoundedHistoryBuffer<T> {
    options: HistoryBufferOptions,
    prefer_read_eviction: bool,
    entries: VecDeque<BufferEntry<T>>,
    bytes: u64,
    added: u64,
    evicted: u64,
    truncated: u64,
    truncated_bytes: u64,
    rejected: u64,
    unread: usize,
    evicted_unread: u64,
    last_evicted_at: Option<String>,
    last_evicted_unread_at: Option<String>,
    unretained_completions: u64,
}

impl<T> BoundedHistoryBuffer<T> {
    /// Create a validated bounded history buffer.
    pub fn new(options: HistoryBufferOptions, prefer_read_eviction: bool) -> Result<Self> {
        options.validate()?;
        Ok(Self {
            options,
            prefer_read_eviction,
            entries: VecDeque::new(),
            bytes: 0,
            added: 0,
            evicted: 0,
            truncated: 0,
            truncated_bytes: 0,
            rejected: 0,
            unread: 0,
            evicted_unread: 0,
            last_evicted_at: None,
            last_evicted_unread_at: None,
            unretained_completions: 0,
        })
    }

    pub fn count(&self) -> usize {
        self.entries.len()
    }

    pub fn options(&self) -> HistoryBufferOptions {
        self.options
    }

    pub fn values(&self) -> impl Iterator<Item = &T> {
        self.entries.iter().map(|entry| &entry.value)
    }

    pub fn get(&self, id: &str) -> Option<&T> {
        self.entries
            .iter()
            .find(|entry| entry.id == id)
            .map(|entry| &entry.value)
    }

    pub fn find<P>(&self, mut predicate: P) -> Option<(&str, &T)>
    where
        P: FnMut(&T) -> bool,
    {
        self.entries
            .iter()
            .find(|entry| predicate(&entry.value))
            .map(|entry| (entry.id.as_str(), &entry.value))
    }

    pub fn reject(&mut self) {
        self.rejected += 1;
    }

    pub fn record_unretained_completion(&mut self) {
        self.unretained_completions += 1;
    }

    pub fn add(
        &mut self,
        id: String,
        value: T,
        bytes: u64,
        original_bytes: u64,
        time: String,
        unread: bool,
    ) {
        if let Some(pos) = self.entries.iter().position(|entry| entry.id == id) {
            self.remove_at(pos, false);
        }
        self.entries.push_back(BufferEntry {
            id,
            value,
            bytes,
            time,
            unread,
        });
        self.bytes += bytes;
        if unread {
            self.unread += 1;
        }
        self.added += 1;
        self.record_truncation(bytes, original_bytes);
        self.prune();
    }

    pub fn update(
        &mut self,
        id: &str,
        value: T,
        bytes: u64,
        original_bytes: u64,
        unread: bool,
        count_truncation: bool,
    ) -> bool {
        let Some(entry) = self.entries.iter_mut().find(|entry| entry.id == id) else {
            return false;
        };
        self.bytes = self.bytes - entry.bytes + bytes;
        match (entry.unread, unread) {
            (false, true) => self.unread += 1,
            (true, false) => self.unread -= 1,
            _ => {}
        }
        entry.value = value;
        entry.bytes = bytes;
        entry.unread = unread;
        if count_truncation {
            self.record_truncation(bytes, original_bytes);
        }
        self.prune();
        true
    }

    pub fn stats(&self) -> HistoryBufferStats {
        HistoryBufferStats {
            count: self.entries.len(),
            retained_bytes: self.bytes,
            max_entries: self.options.max_entries,
            max_bytes: self.options.max_bytes,
            max_record_bytes: self.options.max_record_bytes,
            added_count: self.added,
            evicted_count: self.evicted,
            truncated_count: self.truncated,
            truncated_bytes: self.truncated_bytes,
            rejected_count: self.rejected,
            unread_count: self.unread,
            evicted_unread_count: self.evicted_unread,
            last_evicted_at: self.last_evicted_at.clone(),
            last_evicted_unread_at: self.last_evicted_unread_at.clone(),
            unretained_completion_count: self.unretained_completions,
        }
    }

    fn record_truncation(&mut self, bytes: u64, original_bytes: u64) {
        if original_bytes <= bytes {
            return;
        }
        self.truncated += 1;
        self.truncated_bytes += original_bytes - bytes;
    }

    fn prune(&mut self) {
        while self.entries.len() > self.options.max_entries || self.bytes > self.options.max_bytes {
            let victim_idx = if self.prefer_read_eviction && self.unread != self.entries.len() {
                self.entries
                    .iter()
                    .position(|entry| !entry.unread)
                    .unwrap_or(0)
            } else {
                0
            };
            self.remove_at(victim_idx, true);
        }
    }

    fn remove_at(&mut self, idx: usize, eviction: bool) {
        let Some(entry) = self.entries.remove(idx) else {
            return;
        };
        self.bytes -= entry.bytes;
        if entry.unread {
            self.unread -= 1;
        }
        if !eviction {
            return;
        }
        self.evicted += 1;
        self.last_evicted_at = Some(entry.time.clone());
        if entry.unread {
            self.evicted_unread += 1;
            self.last_evicted_unread_at = Some(entry.time);
        }
    }
}

/// Command history entry matching `MyPowerTools.Runtime.CommandHistoryRecord`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandHistoryRecord {
    pub invocation_id: String,
    pub command_id: String,
    pub module_id: String,
    pub started_at: String,
    pub state: String,
    pub summary: String,
    pub is_truncated: bool,
    pub is_retained: bool,
    pub original_bytes: u64,
    pub retained_bytes: u64,
}

/// Filter parameters for [`CommandHistory::query`].
#[derive(Debug, Clone, Default)]
pub struct CommandHistoryQuery<'a> {
    pub module_id: Option<&'a str>,
    pub since: Option<&'a str>,
    pub until: Option<&'a str>,
    pub state: Option<&'a str>,
    pub limit: Option<usize>,
}

struct CommandHistoryState {
    buffer: BoundedHistoryBuffer<CommandHistoryRecord>,
    next_record_id: u64,
}

/// Thread-safe bounded command history matching `MyPowerTools.Runtime.CommandHistory`.
pub struct CommandHistory {
    options: HistoryBufferOptions,
    state: Mutex<CommandHistoryState>,
}

impl Default for CommandHistory {
    fn default() -> Self {
        Self::new()
    }
}

impl CommandHistory {
    pub fn new() -> Self {
        Self::with_options(HistoryBufferOptions::command_defaults())
            .expect("command defaults are valid")
    }

    pub fn with_options(options: HistoryBufferOptions) -> Result<Self> {
        let buffer = BoundedHistoryBuffer::new(options, false)?;
        Ok(Self {
            options,
            state: Mutex::new(CommandHistoryState {
                buffer,
                next_record_id: 0,
            }),
        })
    }

    pub fn count(&self) -> usize {
        self.state.lock().unwrap().buffer.count()
    }

    pub fn stats(&self) -> HistoryBufferStats {
        self.state.lock().unwrap().buffer.stats()
    }

    pub fn add(
        &self,
        invocation_id: &str,
        command_id: &str,
        module_id: &str,
        state: &str,
    ) -> CommandHistoryRecord {
        self.add_at(invocation_id, command_id, module_id, state, &now_utc_rfc3339())
    }

    /// Add a command history record with an explicit RFC 3339 timestamp.
    pub fn add_at(
        &self,
        invocation_id: &str,
        command_id: &str,
        module_id: &str,
        state: &str,
        started_at: &str,
    ) -> CommandHistoryRecord {
        let record = self.fit(CommandHistoryRecord {
            invocation_id: invocation_id.to_owned(),
            command_id: command_id.to_owned(),
            module_id: module_id.to_owned(),
            started_at: started_at.to_owned(),
            state: redact_log_message(state),
            summary: String::new(),
            is_truncated: false,
            is_retained: true,
            original_bytes: 0,
            retained_bytes: 0,
        });

        let mut guard = self.state.lock().unwrap();
        if !record.is_retained {
            guard.buffer.reject();
        } else {
            guard.next_record_id += 1;
            let id = guard.next_record_id.to_string();
            guard.buffer.add(
                id,
                record.clone(),
                record.retained_bytes,
                record.original_bytes,
                record.started_at.clone(),
                false,
            );
        }
        record
    }

    /// Complete the first retained record matching `invocation_id`.
    /// Records an unretained completion if the record was evicted or never retained.
    pub fn complete(
        &self,
        invocation_id: &str,
        state: &str,
        output: &str,
        error_message: Option<&str>,
    ) {
        let mut guard = self.state.lock().unwrap();
        let found = guard
            .buffer
            .find(|item| item.invocation_id == invocation_id)
            .map(|(id, current)| (id.to_owned(), current.clone()));
        let Some((record_id, mut current)) = found else {
            guard.buffer.record_unretained_completion();
            return;
        };

        let raw_summary = if output.trim().is_empty() {
            error_message.unwrap_or("")
        } else {
            output
        };
        current.state = redact_log_message(state);
        current.summary = redact_log_message(raw_summary);
        let fitted = self.fit(current);
        guard.buffer.update(
            &record_id,
            fitted.clone(),
            fitted.retained_bytes,
            fitted.original_bytes,
            false,
            true,
        );
    }

    pub fn list(&self, module_id: Option<&str>) -> Vec<CommandHistoryRecord> {
        self.query(CommandHistoryQuery {
            module_id,
            ..CommandHistoryQuery::default()
        })
    }

    pub fn query(&self, filter: CommandHistoryQuery<'_>) -> Vec<CommandHistoryRecord> {
        let since_ns = filter.since.and_then(parse_rfc3339_to_unix_nanos);
        let until_ns = filter.until.and_then(parse_rfc3339_to_unix_nanos);

        let guard = self.state.lock().unwrap();
        let mut items: Vec<CommandHistoryRecord> = guard
            .buffer
            .values()
            .filter(|record| {
                let module_ok = filter
                    .module_id
                    .is_none_or(|m| m.trim().is_empty() || record.module_id == m);
                let state_ok = filter
                    .state
                    .is_none_or(|s| s.trim().is_empty() || eq_ignore_case(&record.state, s));
                let time_ns = parse_rfc3339_to_unix_nanos(&record.started_at);
                let since_ok = match (since_ns, time_ns) {
                    (Some(s), Some(t)) => t >= s,
                    (Some(_), None) => false,
                    (None, _) => true,
                };
                let until_ok = match (until_ns, time_ns) {
                    (Some(u), Some(t)) => t < u,
                    (Some(_), None) => false,
                    (None, _) => true,
                };
                module_ok && state_ok && since_ok && until_ok
            })
            .cloned()
            .collect();

        items.sort_by(|a, b| {
            let at = parse_rfc3339_to_unix_nanos(&a.started_at);
            let bt = parse_rfc3339_to_unix_nanos(&b.started_at);
            bt.cmp(&at).then_with(|| b.started_at.cmp(&a.started_at))
        });

        if let Some(limit) = filter.limit {
            items.truncate(limit);
        }
        items
    }

    fn fit(&self, mut record: CommandHistoryRecord) -> CommandHistoryRecord {
        let max_record = self.options.max_record_bytes as u64;
        let identity_bytes = RECORD_OVERHEAD_BYTES
            + utf16_bytes(&record.invocation_id)
            + utf16_bytes(&record.command_id)
            + utf16_bytes(&record.module_id);
        let original_bytes =
            identity_bytes + utf16_bytes(&record.state) + utf16_bytes(&record.summary);
        if identity_bytes > max_record {
            record.state.clear();
            record.summary.clear();
            record.is_retained = false;
            record.is_truncated = original_bytes != identity_bytes;
            record.original_bytes = original_bytes;
            record.retained_bytes = 0;
            return record;
        }
        let state_budget = 128u64.min(max_record - identity_bytes);
        let state = fit_text(&record.state, state_budget);
        let summary_budget = max_record - identity_bytes - utf16_bytes(&state);
        let summary = fit_text(&record.summary, summary_budget);
        let retained_bytes = identity_bytes + utf16_bytes(&state) + utf16_bytes(&summary);
        record.state = state;
        record.summary = summary;
        record.is_retained = true;
        record.is_truncated = retained_bytes < original_bytes;
        record.original_bytes = original_bytes;
        record.retained_bytes = retained_bytes;
        record
    }
}

/// Notification record matching `MyPowerTools.Runtime.NotificationRecord`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NotificationRecord {
    pub id: String,
    pub time: String,
    pub module_id: String,
    pub level: String,
    pub title: String,
    pub body: String,
    pub is_read: bool,
    pub is_truncated: bool,
    pub is_retained: bool,
    pub original_bytes: u64,
    pub retained_bytes: u64,
}

/// Result of updating a notification's read state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NotificationReadStateUpdate {
    pub notification: NotificationRecord,
    pub changed: bool,
}

/// Filter parameters for [`NotificationCenter::query`].
#[derive(Debug, Clone, Default)]
pub struct NotificationQuery<'a> {
    pub module_id: Option<&'a str>,
    pub level: Option<&'a str>,
    pub since: Option<&'a str>,
    pub until: Option<&'a str>,
    pub is_read: Option<bool>,
    pub limit: Option<usize>,
}

/// Thread-safe bounded notification buffer preferring read-item eviction,
/// matching `MyPowerTools.Runtime.NotificationCenter`.
pub struct NotificationCenter {
    options: HistoryBufferOptions,
    buffer: Mutex<BoundedHistoryBuffer<NotificationRecord>>,
}

impl Default for NotificationCenter {
    fn default() -> Self {
        Self::new()
    }
}

impl NotificationCenter {
    pub fn new() -> Self {
        Self::with_options(HistoryBufferOptions::notification_defaults())
            .expect("notification defaults are valid")
    }

    pub fn with_options(options: HistoryBufferOptions) -> Result<Self> {
        let buffer = BoundedHistoryBuffer::new(options, true)?;
        Ok(Self {
            options,
            buffer: Mutex::new(buffer),
        })
    }

    pub fn count(&self) -> usize {
        self.buffer.lock().unwrap().count()
    }

    pub fn stats(&self) -> HistoryBufferStats {
        self.buffer.lock().unwrap().stats()
    }

    /// Clear currently retained messages without counting user actions as eviction.
    pub fn clear(&self) -> usize {
        let mut buffer = self.buffer.lock().unwrap();
        let count = buffer.count();
        while !buffer.entries.is_empty() {
            buffer.remove_at(0, false);
        }
        count
    }

    pub fn list(&self) -> Vec<NotificationRecord> {
        self.query(NotificationQuery::default())
    }

    pub fn query(&self, filter: NotificationQuery<'_>) -> Vec<NotificationRecord> {
        let since_ns = filter.since.and_then(parse_rfc3339_to_unix_nanos);
        let until_ns = filter.until.and_then(parse_rfc3339_to_unix_nanos);

        let guard = self.buffer.lock().unwrap();
        let mut items: Vec<NotificationRecord> = guard
            .values()
            .filter(|item| {
                let module_ok = filter
                    .module_id
                    .is_none_or(|m| m.trim().is_empty() || item.module_id == m);
                let level_ok = filter
                    .level
                    .is_none_or(|l| l.trim().is_empty() || eq_ignore_case(&item.level, l));
                let read_ok = filter.is_read.is_none_or(|r| item.is_read == r);
                let time_ns = parse_rfc3339_to_unix_nanos(&item.time);
                let since_ok = match (since_ns, time_ns) {
                    (Some(s), Some(t)) => t >= s,
                    (Some(_), None) => false,
                    (None, _) => true,
                };
                let until_ok = match (until_ns, time_ns) {
                    (Some(u), Some(t)) => t < u,
                    (Some(_), None) => false,
                    (None, _) => true,
                };
                module_ok && level_ok && read_ok && since_ok && until_ok
            })
            .cloned()
            .collect();

        items.sort_by(|a, b| {
            let at = parse_rfc3339_to_unix_nanos(&a.time);
            let bt = parse_rfc3339_to_unix_nanos(&b.time);
            bt.cmp(&at).then_with(|| b.time.cmp(&a.time))
        });

        if let Some(limit) = filter.limit {
            items.truncate(limit);
        }
        items
    }

    pub fn publish(
        &self,
        module_id: &str,
        level: &str,
        title: &str,
        body: &str,
    ) -> NotificationRecord {
        self.publish_with_id_and_time(
            &unique_hex_id(),
            &now_utc_rfc3339(),
            module_id,
            level,
            title,
            body,
            false,
        )
    }

    /// Publish a notification with explicit identity, timestamp, and initial read state.
    pub fn publish_with_id_and_time(
        &self,
        id: &str,
        time: &str,
        module_id: &str,
        level: &str,
        title: &str,
        body: &str,
        is_read: bool,
    ) -> NotificationRecord {
        let record = self.fit(NotificationRecord {
            id: id.to_owned(),
            time: time.to_owned(),
            module_id: module_id.to_owned(),
            level: level.to_owned(),
            title: redact_log_message(title),
            body: redact_log_message(body),
            is_read,
            is_truncated: false,
            is_retained: true,
            original_bytes: 0,
            retained_bytes: 0,
        });

        let mut guard = self.buffer.lock().unwrap();
        if !record.is_retained {
            guard.reject();
        } else {
            guard.add(
                record.id.clone(),
                record.clone(),
                record.retained_bytes,
                record.original_bytes,
                record.time.clone(),
                !record.is_read,
            );
        }
        record
    }

    pub fn mark_read(&self, id: &str) -> Option<NotificationReadStateUpdate> {
        self.set_read_state(id, true)
    }

    pub fn set_read_state(&self, id: &str, is_read: bool) -> Option<NotificationReadStateUpdate> {
        let mut guard = self.buffer.lock().unwrap();
        let current = guard.get(id)?.clone();
        if current.is_read == is_read {
            return Some(NotificationReadStateUpdate {
                notification: current,
                changed: false,
            });
        }
        let mut updated = current;
        updated.is_read = is_read;
        guard.update(
            id,
            updated.clone(),
            updated.retained_bytes,
            updated.original_bytes,
            !is_read,
            false,
        );
        Some(NotificationReadStateUpdate {
            notification: updated,
            changed: true,
        })
    }

    fn fit(&self, mut record: NotificationRecord) -> NotificationRecord {
        let max_record = self.options.max_record_bytes as u64;
        let identity_bytes =
            RECORD_OVERHEAD_BYTES + utf16_bytes(&record.id) + utf16_bytes(&record.module_id);
        let original_bytes = identity_bytes
            + utf16_bytes(&record.level)
            + utf16_bytes(&record.title)
            + utf16_bytes(&record.body);
        if identity_bytes > max_record {
            record.level.clear();
            record.title.clear();
            record.body.clear();
            record.is_retained = false;
            record.is_truncated = original_bytes != identity_bytes;
            record.original_bytes = original_bytes;
            record.retained_bytes = 0;
            return record;
        }
        let level_budget = 128u64.min(max_record - identity_bytes);
        let level = fit_text(&record.level, level_budget);
        let remaining = max_record - identity_bytes - utf16_bytes(&level);
        let title_budget = 2048u64.min(remaining);
        let title = fit_text(&record.title, title_budget);
        let body = fit_text(&record.body, remaining - utf16_bytes(&title));
        let retained_bytes =
            identity_bytes + utf16_bytes(&level) + utf16_bytes(&title) + utf16_bytes(&body);
        record.level = level;
        record.title = title;
        record.body = body;
        record.is_retained = true;
        record.is_truncated = retained_bytes < original_bytes;
        record.original_bytes = original_bytes;
        record.retained_bytes = retained_bytes;
        record
    }
}

fn default_revision_zero() -> u64 {
    0
}

/// Persisted notification read state (`state/notification-read-state.json`).
///
/// The legacy `.NET` `NotificationCenter` kept read state only in memory; this
/// store persists read/unread overrides and `readAllBefore` markers across
/// restarts while preserving unknown fields and corrupt files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NotificationReadStateSnapshot {
    #[serde(default = "default_revision_zero")]
    pub revision: u64,
    #[serde(default)]
    pub read_ids: Vec<String>,
    #[serde(default)]
    pub unread_ids: Vec<String>,
    #[serde(default)]
    pub read_all_before: Option<String>,
    #[serde(default)]
    pub updated_at: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl Default for NotificationReadStateSnapshot {
    fn default() -> Self {
        Self {
            revision: 0,
            read_ids: Vec::new(),
            unread_ids: Vec::new(),
            read_all_before: None,
            updated_at: now_utc_rfc3339(),
            extra: BTreeMap::new(),
        }
    }
}

struct NotificationReadStateInner {
    cache: Option<NotificationReadStateSnapshot>,
    preserve_unreadable: bool,
    preserved_files: Vec<PathBuf>,
    last_read_error: Option<String>,
}

/// Thread-safe persistent notification read-state store.
pub struct NotificationReadStateStore {
    path: PathBuf,
    max_entries: usize,
    inner: Mutex<NotificationReadStateInner>,
}

impl NotificationReadStateStore {
    pub fn new(state_dir: &Path) -> Self {
        Self::with_path(state_dir.join("notification-read-state.json"), DEFAULT_MAX_READ_STATE_IDS)
    }

    pub fn with_path(path: PathBuf, max_entries: usize) -> Self {
        Self {
            path,
            max_entries: max_entries.max(1),
            inner: Mutex::new(NotificationReadStateInner {
                cache: None,
                preserve_unreadable: false,
                preserved_files: Vec::new(),
                last_read_error: None,
            }),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn last_read_error(&self) -> Option<String> {
        self.inner.lock().unwrap().last_read_error.clone()
    }

    pub fn preserved_files(&self) -> Vec<PathBuf> {
        self.inner.lock().unwrap().preserved_files.clone()
    }

    pub fn snapshot(&self) -> NotificationReadStateSnapshot {
        let mut guard = self.inner.lock().unwrap();
        self.load_locked(&mut guard).clone()
    }

    /// Return an explicit persisted read/unread override for `notification_id`
    /// (`unread_ids`, `read_ids`, or `read_all_before`), or `None` when no rule applies.
    pub fn read_override(&self, notification_id: &str, timestamp: Option<&str>) -> Option<bool> {
        let mut guard = self.inner.lock().unwrap();
        let snap = self.load_locked(&mut guard);
        if snap
            .unread_ids
            .iter()
            .any(|id| eq_ignore_case(id, notification_id))
        {
            return Some(false);
        }
        if snap
            .read_ids
            .iter()
            .any(|id| eq_ignore_case(id, notification_id))
        {
            return Some(true);
        }
        if let (Some(watermark), Some(ts)) = (snap.read_all_before.as_deref(), timestamp) {
            if let (Some(wm_ns), Some(ts_ns)) = (
                parse_rfc3339_to_unix_nanos(watermark),
                parse_rfc3339_to_unix_nanos(ts),
            ) {
                if ts_ns <= wm_ns {
                    return Some(true);
                }
            }
        }
        None
    }

    /// Return whether `notification_id` (published at optional `timestamp`) is considered read.
    pub fn is_read(&self, notification_id: &str, timestamp: Option<&str>) -> bool {
        self.read_override(notification_id, timestamp)
            .unwrap_or(false)
    }

    /// Persist a read/unread decision for `notification_id`.
    pub fn set_read_state(
        &self,
        notification_id: &str,
        is_read: bool,
    ) -> Result<NotificationReadStateSnapshot> {
        let id = notification_id.trim();
        if id.is_empty() {
            return Err(StorageError::invalid_input(
                "notification_id cannot be empty.",
            ));
        }

        let mut guard = self.inner.lock().unwrap();
        let mut next = self.load_locked(&mut guard).clone();
        next.read_ids.retain(|item| !eq_ignore_case(item, id));
        next.unread_ids.retain(|item| !eq_ignore_case(item, id));

        if is_read {
            next.read_ids.push(id.to_owned());
            if next.read_ids.len() > self.max_entries {
                let overflow = next.read_ids.len() - self.max_entries;
                next.read_ids.drain(..overflow);
            }
        } else if next.read_all_before.is_some() {
            next.unread_ids.push(id.to_owned());
            if next.unread_ids.len() > self.max_entries {
                let overflow = next.unread_ids.len() - self.max_entries;
                next.unread_ids.drain(..overflow);
            }
        }

        next.revision += 1;
        next.updated_at = now_utc_rfc3339();
        self.save_locked(&mut guard, &next)?;
        guard.cache = Some(next.clone());
        Ok(next)
    }

    /// Mark all notifications at or before `timestamp` as read, clearing explicit unread markers.
    pub fn mark_all_read_before(
        &self,
        timestamp: &str,
    ) -> Result<NotificationReadStateSnapshot> {
        let normalized = parse_rfc3339_to_unix_nanos(timestamp)
            .map(crate::timestamp::format_unix_nanos_rfc3339)
            .ok_or_else(|| {
                StorageError::invalid_input(format!("invalid RFC 3339 timestamp: '{timestamp}'"))
            })?;

        let mut guard = self.inner.lock().unwrap();
        let mut next = self.load_locked(&mut guard).clone();
        next.read_all_before = Some(normalized);
        next.unread_ids.clear();
        next.revision += 1;
        next.updated_at = now_utc_rfc3339();
        self.save_locked(&mut guard, &next)?;
        guard.cache = Some(next.clone());
        Ok(next)
    }

    /// Apply persisted read state onto an in-memory [`NotificationCenter`].
    pub fn hydrate_center(&self, center: &NotificationCenter) {
        let items = center.list();
        for item in items {
            let read = self.is_read(&item.id, Some(&item.time));
            if read != item.is_read {
                let _ = center.set_read_state(&item.id, read);
            }
        }
    }

    pub(crate) fn clear_cache(&self) {
        let mut guard = self.inner.lock().unwrap();
        guard.cache = None;
        guard.preserve_unreadable = false;
        guard.last_read_error = None;
    }

    fn load_locked<'a>(
        &self,
        guard: &'a mut NotificationReadStateInner,
    ) -> &'a NotificationReadStateSnapshot {
        if guard.cache.is_none() {
            let loaded = match read_json::<NotificationReadStateSnapshot>(&self.path) {
                Ok(Some(mut snap)) => {
                    snap.read_ids = normalize_ids(snap.read_ids, self.max_entries);
                    snap.unread_ids = normalize_ids(snap.unread_ids, self.max_entries);
                    guard.last_read_error = None;
                    snap
                }
                Ok(None) => {
                    guard.last_read_error = None;
                    NotificationReadStateSnapshot::default()
                }
                Err(err) => {
                    guard.preserve_unreadable = true;
                    guard.last_read_error = Some(err.to_string());
                    NotificationReadStateSnapshot::default()
                }
            };
            guard.cache = Some(loaded);
        }
        guard.cache.as_ref().unwrap()
    }

    fn save_locked(
        &self,
        guard: &mut NotificationReadStateInner,
        snapshot: &NotificationReadStateSnapshot,
    ) -> Result<()> {
        if guard.preserve_unreadable {
            if let Some(copy) = preserve_unreadable_copy(&self.path)? {
                guard.preserved_files.push(copy);
            }
            guard.preserve_unreadable = false;
        }
        atomic_write_json(&self.path, snapshot)
    }
}

fn normalize_ids(ids: Vec<String>, max_entries: usize) -> Vec<String> {
    let mut out = Vec::new();
    for id in ids {
        let trimmed = id.trim();
        if trimmed.is_empty() {
            continue;
        }
        if out.iter().any(|existing: &String| cmp_ignore_case(existing, trimmed).is_eq()) {
            continue;
        }
        out.push(trimmed.to_owned());
    }
    if out.len() > max_entries {
        let overflow = out.len() - max_entries;
        out.drain(..overflow);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "mpt-storage-history-{label}-{}",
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
    fn fit_text_preserves_emoji_zwj_and_combining_marks() {
        // Family emoji / ZWJ sequence must never be split mid-sequence.
        let family = "👩\u{200D}👩\u{200D}👧 followed by a long sentence";
        // Truncation marker is 13 UTF-16 units = 26 bytes.
        // Budget = 26 + 2 = 28 bytes (only 1 UTF-16 unit for content) -> family does not fit, marker only.
        let fitted = fit_text(family, 28);
        assert_eq!(fitted, TRUNCATION_MARKER);

        // Combining mark stays attached to 'e'.
        let accented = "e\u{0301}abcdefghijklmno";
        let fit2 = fit_text(accented, 30); // 2 UTF-16 units content budget
        assert_eq!(fit2, format!("e\u{0301}{TRUNCATION_MARKER}"));

        // Tiny budget omits marker cleanly.
        assert_eq!(fit_text("abcdef", 6), "abc");
    }

    #[test]
    fn notification_center_prefers_evicting_read_items() {
        let center = NotificationCenter::with_options(HistoryBufferOptions {
            max_entries: 2,
            max_bytes: 4096,
            max_record_bytes: 1024,
        })
        .unwrap();

        let n1 = center.publish_with_id_and_time(
            "n1",
            "2026-01-01T00:00:01Z",
            "mod",
            "info",
            "unread",
            "body",
            false,
        );
        let n2 = center.publish_with_id_and_time(
            "n2",
            "2026-01-01T00:00:02Z",
            "mod",
            "info",
            "read",
            "body",
            false,
        );
        assert!(center.mark_read(&n2.id).unwrap().changed);
        assert!(!center.mark_read(&n2.id).unwrap().changed);

        let _n3 = center.publish_with_id_and_time(
            "n3",
            "2026-01-01T00:00:03Z",
            "mod",
            "warning",
            "token=secret",
            "newest",
            false,
        );
        let ids: Vec<_> = center.list().into_iter().map(|n| n.id).collect();
        assert_eq!(ids, vec!["n3", n1.id.as_str()]);
        assert_eq!(center.list()[0].title, "token=****");
        let stats = center.stats();
        assert_eq!(stats.evicted_count, 1);
        assert_eq!(stats.evicted_unread_count, 0);
        assert_eq!(stats.unread_count, 2);
    }

    #[test]
    fn command_history_tracks_unretained_completions_and_rejects_huge_identity() {
        let history = CommandHistory::with_options(HistoryBufferOptions {
            max_entries: 1,
            max_bytes: 1024,
            max_record_bytes: 640,
        })
        .unwrap();

        let big_id = "x".repeat(300);
        let rejected = history.add(&big_id, "cmd", "mod", "running");
        assert!(!rejected.is_retained);
        assert_eq!(history.stats().rejected_count, 1);

        let first = history.add_at("inv1", "cmd1", "mod", "running", "2026-01-01T00:00:01Z");
        let second = history.add_at("inv2", "cmd2", "mod", "running", "2026-01-01T00:00:02Z");
        assert!(first.is_retained && second.is_retained);
        history.complete("inv1", "succeeded", "ok", None);
        assert_eq!(history.stats().unretained_completion_count, 1);
        assert_eq!(history.stats().evicted_count, 1);
    }

    #[test]
    fn notification_center_clear_drops_entries_without_counting_eviction() {
        let center = NotificationCenter::with_options(HistoryBufferOptions {
            max_entries: 10,
            max_bytes: 8192,
            max_record_bytes: 1024,
        })
        .unwrap();

        assert_eq!(center.clear(), 0);

        let n1 = center.publish_with_id_and_time(
            "n1",
            "2026-01-01T00:00:01Z",
            "mod",
            "info",
            "first",
            "body",
            false,
        );
        let _n2 = center.publish_with_id_and_time(
            "n2",
            "2026-01-01T00:00:02Z",
            "mod",
            "warning",
            "second",
            "body",
            true,
        );
        assert_eq!(center.count(), 2);
        assert_eq!(center.stats().unread_count, 1);

        let cleared = center.clear();
        assert_eq!(cleared, 2);
        assert_eq!(center.count(), 0);
        assert!(center.list().is_empty());
        assert!(center.set_read_state(&n1.id, true).is_none());

        let after_clear = center.stats();
        assert_eq!(after_clear.count, 0);
        assert_eq!(after_clear.retained_bytes, 0);
        assert_eq!(after_clear.unread_count, 0);
        assert_eq!(after_clear.added_count, 2);
        assert_eq!(after_clear.evicted_count, 0);
        assert_eq!(after_clear.evicted_unread_count, 0);
        assert_eq!(after_clear.last_evicted_at, None);
        assert_eq!(after_clear.last_evicted_unread_at, None);

        assert_eq!(center.clear(), 0);

        let n3 = center.publish_with_id_and_time(
            "n3",
            "2026-01-01T00:00:03Z",
            "mod",
            "info",
            "after-clear",
            "body",
            false,
        );
        assert_eq!(center.count(), 1);
        assert_eq!(center.stats().added_count, 3);
        assert_eq!(center.stats().unread_count, 1);
        assert_eq!(center.list()[0].id, n3.id);
    }

    #[test]
    fn notification_read_state_persists_unknown_fields_and_preserves_corrupt() {
        let dir = TestDir::new("read-state");
        let path = dir.0.join("notification-read-state.json");
        fs::write(
            &path,
            r#"{"revision":2,"readIds":["a"],"extraField":{"k":1}}"#,
        )
        .unwrap();

        let store = NotificationReadStateStore::with_path(path.clone(), 10);
        assert!(store.is_read("A", None));
        store
            .mark_all_read_before("2026-05-01T00:00:00Z")
            .unwrap();
        store.set_read_state("old-unread", false).unwrap();

        let raw: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(raw["extraField"]["k"], 1);

        let reloaded = NotificationReadStateStore::with_path(path.clone(), 10);
        assert!(reloaded.is_read("any-old", Some("2026-04-01T00:00:00Z")));
        assert!(!reloaded.is_read("new-one", Some("2026-06-01T00:00:00Z")));
        assert!(!reloaded.is_read("old-unread", Some("2026-04-01T00:00:00Z")));

        // Corrupt preservation on next explicit write.
        fs::write(&path, b"{corrupt").unwrap();
        let corrupt_store = NotificationReadStateStore::with_path(path.clone(), 10);
        assert!(!corrupt_store.is_read("a", None));
        assert!(corrupt_store.last_read_error().is_some());
        corrupt_store.set_read_state("fresh", true).unwrap();
        assert_eq!(corrupt_store.preserved_files().len(), 1);
        assert_eq!(
            fs::read(&corrupt_store.preserved_files()[0]).unwrap(),
            b"{corrupt"
        );
    }
}
