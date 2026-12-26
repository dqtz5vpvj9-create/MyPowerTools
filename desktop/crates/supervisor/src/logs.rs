use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::time::now_rfc3339;
use crate::types::{DEFAULT_TAIL_LINES, LogEntry, LogLevel, LogStream, LogsPage};

struct LogStoreInner {
    capacity: usize,
    max_line_bytes: usize,
    next_seq: u64,
    entries: VecDeque<LogEntry>,
    last_error: Option<LogEntry>,
    closed: bool,
}

/// Per-unit bounded ring buffer of log lines with monotonic sequence cursors and async replay.
#[derive(Clone)]
pub struct LogStore {
    inner: Arc<Mutex<LogStoreInner>>,
    notify: Arc<Notify>,
}

impl LogStore {
    pub fn new(capacity: usize, max_line_bytes: usize) -> Self {
        Self {
            inner: Arc::new(Mutex::new(LogStoreInner {
                capacity,
                max_line_bytes: max_line_bytes.max(1),
                next_seq: 0,
                entries: VecDeque::with_capacity(capacity.min(64)),
                last_error: None,
                closed: false,
            })),
            notify: Arc::new(Notify::new()),
        }
    }

    /// Appends a log entry, truncating oversized lines and evicting oldest entries past capacity.
    pub fn append(
        &self,
        level: LogLevel,
        category: impl Into<String>,
        message: &str,
        stream: LogStream,
    ) -> LogEntry {
        self.append_inner(level, category, message, stream, false)
    }

    fn append_inner(
        &self,
        level: LogLevel,
        category: impl Into<String>,
        message: &str,
        stream: LogStream,
        already_truncated: bool,
    ) -> LogEntry {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let (bounded, was_truncated) = truncate_utf8(message, guard.max_line_bytes);
        guard.next_seq += 1;
        let entry = LogEntry {
            seq: guard.next_seq,
            time: now_rfc3339(),
            level,
            category: category.into(),
            message: bounded,
            stream,
            truncated: already_truncated || was_truncated,
        };
        if matches!(level, LogLevel::Error) || matches!(stream, LogStream::Stderr) {
            guard.last_error = Some(entry.clone());
        }
        if guard.capacity > 0 {
            if guard.entries.len() == guard.capacity {
                guard.entries.pop_front();
            }
            guard.entries.push_back(entry.clone());
        }
        drop(guard);
        self.notify.notify_waiters();
        entry
    }

    /// Returns the most recent `count` entries (`count == 0` uses [`DEFAULT_TAIL_LINES`]).
    pub fn tail(&self, count: usize) -> Vec<LogEntry> {
        let requested = if count == 0 {
            DEFAULT_TAIL_LINES
        } else {
            count
        };
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let skip = guard.entries.len().saturating_sub(requested);
        guard.entries.iter().skip(skip).cloned().collect()
    }

    /// Returns entries strictly newer than `last_seq`, plus the count evicted since `last_seq`.
    pub fn since(&self, last_seq: u64) -> LogsPage {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let current_seq = guard.next_seq;
        let (entries, dropped) = match guard.entries.front() {
            Some(oldest) => {
                let expected_first = last_seq.saturating_add(1);
                let dropped = oldest.seq.saturating_sub(expected_first);
                let entries = guard
                    .entries
                    .iter()
                    .filter(|entry| entry.seq > last_seq)
                    .cloned()
                    .collect();
                (entries, dropped)
            }
            None => {
                let dropped = current_seq.saturating_sub(last_seq);
                (Vec::new(), dropped)
            }
        };
        LogsPage {
            entries,
            current_seq,
            dropped,
        }
    }

    /// Returns the current monotonic log sequence number.
    pub fn current_seq(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .next_seq
    }

    /// Returns the most recent error or stderr entry, if any.
    pub fn last_error(&self) -> Option<LogEntry> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .last_error
            .clone()
    }

    /// Marks the store closed so active [`LogSubscription`] streams terminate after draining.
    pub fn close(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.closed = true;
        drop(guard);
        self.notify.notify_waiters();
    }

    /// Creates a bounded cursor-driven subscription that replays the last `tail_lines` entries
    /// (0 means live-only when `from_end` is true, or [`DEFAULT_TAIL_LINES`] via `tail_lines`).
    pub fn subscribe(&self, tail_lines: usize, cancel: CancellationToken) -> LogSubscription {
        let start_seq = {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if tail_lines == 0 {
                guard.next_seq
            } else {
                let skip = guard.entries.len().saturating_sub(tail_lines);
                match guard.entries.get(skip) {
                    Some(entry) => entry.seq.saturating_sub(1),
                    None => guard.next_seq,
                }
            }
        };
        LogSubscription {
            store: self.clone(),
            cursor: start_seq,
            cancel,
            pending: VecDeque::new(),
        }
    }

    fn is_closed(&self) -> bool {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).closed
    }
}

/// Yielded by [`LogSubscription::next`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LogItem {
    Entry(LogEntry),
    /// Entries were evicted from the bounded ring before the subscriber caught up.
    Lagged {
        dropped: u64,
    },
}

/// Cursor-driven async log stream with zero extra background tasks and bounded memory.
pub struct LogSubscription {
    store: LogStore,
    cursor: u64,
    cancel: CancellationToken,
    pending: VecDeque<LogItem>,
}

impl LogSubscription {
    /// Awaits the next log entry or lag notification. Returns `None` on cancellation or shutdown.
    pub async fn next(&mut self) -> Option<LogItem> {
        loop {
            if let Some(item) = self.pending.pop_front() {
                return Some(item);
            }
            if self.cancel.is_cancelled() {
                return None;
            }

            let notified = self.store.notify.notified();
            tokio::pin!(notified);
            // Register waiter before re-checking ring state so no write can slip past.
            notified.as_mut().enable();

            let page = self.store.since(self.cursor);
            if page.dropped > 0 {
                self.cursor = page
                    .entries
                    .first()
                    .map(|e| e.seq.saturating_sub(1))
                    .unwrap_or(page.current_seq);
                for entry in page.entries {
                    self.cursor = entry.seq;
                    self.pending.push_back(LogItem::Entry(entry));
                }
                return Some(LogItem::Lagged {
                    dropped: page.dropped,
                });
            }
            if !page.entries.is_empty() {
                for entry in page.entries {
                    self.cursor = entry.seq;
                    self.pending.push_back(LogItem::Entry(entry));
                }
                return self.pending.pop_front();
            }
            if self.store.is_closed() {
                return None;
            }

            tokio::select! {
                _ = self.cancel.cancelled() => return None,
                _ = notified => {}
            }
        }
    }
}

/// Truncates `s` to at most `max_bytes` on a valid UTF-8 character boundary.
pub fn truncate_utf8(s: &str, max_bytes: usize) -> (String, bool) {
    if s.len() <= max_bytes {
        return (s.to_owned(), false);
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    (s[..end].to_owned(), true)
}

/// Reads lines from an async reader into `store` without unbounded line allocation.
///
/// Lines longer than `max_line_bytes` are truncated cleanly while remaining bytes up to `\n`
/// are discarded so the next line starts aligned.
pub async fn capture_stream<R>(
    mut reader: R,
    stream: LogStream,
    unit_id: String,
    store: LogStore,
    max_line_bytes: usize,
    cancel: CancellationToken,
) where
    R: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::AsyncReadExt;

    let level = match stream {
        LogStream::Stderr => LogLevel::Warn,
        _ => LogLevel::Info,
    };
    let cap = max_line_bytes.max(1);
    let mut read_buf = [0u8; 4096];
    let mut line_buf: Vec<u8> = Vec::with_capacity(cap.min(512));
    let mut line_truncated = false;

    loop {
        let n = tokio::select! {
            _ = cancel.cancelled() => break,
            res = reader.read(&mut read_buf) => match res {
                Ok(0) => break,
                Ok(n) => n,
                Err(_) => break,
            }
        };

        for &byte in &read_buf[..n] {
            if byte == b'\n' {
                if line_buf.last() == Some(&b'\r') {
                    line_buf.pop();
                }
                let text = String::from_utf8_lossy(&line_buf);
                store.append_inner(level, unit_id.as_str(), &text, stream, line_truncated);
                line_buf.clear();
                line_truncated = false;
            } else if line_buf.len() < cap {
                line_buf.push(byte);
            } else {
                line_truncated = true;
            }
        }
    }

    if !line_buf.is_empty() {
        if line_buf.last() == Some(&b'\r') {
            line_buf.pop();
        }
        let text = String::from_utf8_lossy(&line_buf);
        store.append_inner(level, unit_id.as_str(), &text, stream, line_truncated);
    }
}
