//! Append-only JSONL audit log with secret redaction and protected-root reparse validation.

use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::protected::{contains_reparse_point_within, is_inside, is_reparse_point};
use crate::time_util::{Timestamp, random_hex_token};

/// Exact PascalCase wire parity with `MyPowerTools.Broker.BrokerAuditEntry`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct BrokerAuditEntry {
    pub audit_id: String,
    pub time: String,
    pub module_id: String,
    pub action_id: String,
    pub permission_level: String,
    pub scope: String,
    pub reason: String,
    pub requires_broker: bool,
    pub result: String,
    pub rollback: String,
}

impl BrokerAuditEntry {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        module_id: impl Into<String>,
        action_id: impl Into<String>,
        permission_level: impl Into<String>,
        scope: impl Into<String>,
        reason: impl Into<String>,
        requires_broker: bool,
        result: impl Into<String>,
        rollback: impl Into<String>,
    ) -> Self {
        let audit_id = random_hex_token(16).unwrap_or_else(|_| {
            let now = Timestamp::now_utc();
            format!("{:016x}{:016x}", now.unix_secs() as u64, now.nanos() as u64)
        });
        Self::with_id(
            audit_id,
            module_id,
            action_id,
            permission_level,
            scope,
            reason,
            requires_broker,
            result,
            rollback,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn with_id(
        audit_id: impl Into<String>,
        module_id: impl Into<String>,
        action_id: impl Into<String>,
        permission_level: impl Into<String>,
        scope: impl Into<String>,
        reason: impl Into<String>,
        requires_broker: bool,
        result: impl Into<String>,
        rollback: impl Into<String>,
    ) -> Self {
        Self {
            audit_id: audit_id.into(),
            time: Timestamp::now_utc().to_rfc3339(),
            module_id: module_id.into(),
            action_id: action_id.into(),
            permission_level: permission_level.into(),
            scope: scope.into(),
            reason: reason.into(),
            requires_broker,
            result: result.into(),
            rollback: rollback.into(),
        }
    }
}

/// Errors thrown when constructing a protected [`AuditLog`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuditError {
    OutsideProtectedRoot,
    ReparsePointDetected,
    Io(String),
}

impl std::fmt::Display for AuditError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::OutsideProtectedRoot => f.write_str(
                "The protected audit path must remain under the Broker installation root.",
            ),
            Self::ReparsePointDetected => {
                f.write_str("The protected Broker audit path contains a reparse point.")
            }
            Self::Io(msg) => write!(f, "audit log I/O error: {msg}"),
        }
    }
}

impl std::error::Error for AuditError {}

/// Thread-safe JSONL audit log matching `MyPowerTools.Broker.AuditLog`.
pub struct AuditLog {
    path: PathBuf,
    protected_root: Option<PathBuf>,
    last_write_error: Mutex<String>,
    write_lock: Mutex<()>,
}

impl AuditLog {
    /// Opens or creates an audit log at `path`, optionally enforcing containment and
    /// reparse-free invariants under `protected_root`.
    pub fn new(path: impl AsRef<Path>, protected_root: Option<&Path>) -> Result<Self, AuditError> {
        let abs_path = absolutize(path.as_ref());
        let abs_root = protected_root
            .filter(|p| !p.as_os_str().is_empty())
            .map(absolutize);

        if let Some(root) = &abs_root {
            if !is_inside(root, &abs_path) {
                return Err(AuditError::OutsideProtectedRoot);
            }
            if contains_reparse_point_within(root, root) {
                return Err(AuditError::ReparsePointDetected);
            }
        }

        if let Some(parent) = abs_path.parent() {
            fs::create_dir_all(parent).map_err(|e| AuditError::Io(e.to_string()))?;
        }

        let log = Self {
            path: abs_path,
            protected_root: abs_root,
            last_write_error: Mutex::new(String::new()),
            write_lock: Mutex::new(()),
        };
        if log.protected_root.is_some() && !log.protected_path_is_safe() {
            return Err(AuditError::ReparsePointDetected);
        }
        Ok(log)
    }

    /// Returns the resolved audit file path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns the error type recorded by the most recent failed append, or `""`.
    pub fn last_write_error(&self) -> String {
        self.last_write_error
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// Appends an entry, swallowing write errors so audit failures never relabel
    /// completed operations. Errors remain inspectable via [`Self::last_write_error`].
    pub fn append(&self, entry: &BrokerAuditEntry) {
        let _ = self.try_append(entry);
    }

    /// Appends a redacted JSONL entry and flushes it to disk (`sync_data`).
    pub fn try_append(&self, entry: &BrokerAuditEntry) -> bool {
        let _guard = self.write_lock.lock().unwrap_or_else(|p| p.into_inner());
        if self.protected_root.is_some() && !self.protected_path_is_safe() {
            self.set_last_error("Protected audit path failed reparse validation.");
            return false;
        }
        if self.path.exists() && is_reparse_point(&self.path) {
            self.set_last_error("Audit path is a reparse point.");
            return false;
        }

        let sanitized = BrokerAuditEntry {
            audit_id: entry.audit_id.clone(),
            time: entry.time.clone(),
            module_id: entry.module_id.clone(),
            action_id: entry.action_id.clone(),
            permission_level: entry.permission_level.clone(),
            scope: redact_sensitive(&entry.scope),
            reason: redact_sensitive(&entry.reason),
            requires_broker: entry.requires_broker,
            result: redact_sensitive(&entry.result),
            rollback: redact_sensitive(&entry.rollback),
        };

        let mut line = match serde_json::to_string(&sanitized) {
            Ok(json) => json,
            Err(err) => {
                self.set_last_error(&format!("SerializeError: {err}"));
                return false;
            }
        };
        line.push('\n');

        let mut file = match OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
        {
            Ok(f) => f,
            Err(err) => {
                self.set_last_error(&format!("{:?}", err.kind()));
                return false;
            }
        };

        if let Err(err) = file
            .write_all(line.as_bytes())
            .and_then(|()| file.flush())
            .and_then(|()| file.sync_data())
        {
            self.set_last_error(&format!("{:?}", err.kind()));
            return false;
        }

        self.set_last_error("");
        true
    }

    /// Reads all valid entries from the audit file, returning an empty vector if the
    /// file is absent, fails protected path validation, or contains corrupt lines.
    pub fn read_all(&self) -> Vec<BrokerAuditEntry> {
        if !self.path.exists() || is_reparse_point(&self.path) {
            return Vec::new();
        }
        if self.protected_root.is_some() && !self.protected_path_is_safe() {
            return Vec::new();
        }
        let file = match File::open(&self.path) {
            Ok(f) => f,
            Err(_) => return Vec::new(),
        };
        let reader = BufReader::new(file);
        let mut entries = Vec::new();
        for line_res in reader.lines() {
            let line = match line_res {
                Ok(l) => l,
                Err(_) => return Vec::new(),
            };
            if line.trim().is_empty() {
                continue;
            }
            match serde_json::from_str::<BrokerAuditEntry>(&line) {
                Ok(entry) => entries.push(entry),
                Err(_) => return Vec::new(),
            }
        }
        entries
    }

    fn protected_path_is_safe(&self) -> bool {
        let Some(root) = &self.protected_root else {
            return true;
        };
        if !is_inside(root, &self.path) {
            return false;
        }
        if contains_reparse_point_within(root, &self.path) {
            return false;
        }
        if self.path.exists() && is_reparse_point(&self.path) {
            return false;
        }
        true
    }

    fn set_last_error(&self, value: &str) {
        let mut slot = self
            .last_write_error
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        slot.clear();
        slot.push_str(value);
    }
}

fn absolutize(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(path)
    } else {
        path.to_path_buf()
    }
}

/// Redacts sensitive key/value pairs (both `=` and `:`, including `Bearer` headers),
/// JSON string secret fields, and `mpt://pair|cloud/...` links case-insensitively in linear time.
pub fn redact_sensitive(input: &str) -> String {
    let json_redacted = redact_json_secrets(input);
    let kv_redacted = redact_kv_secrets(&json_redacted);
    redact_pairing_links(&kv_redacted)
}

const SENSITIVE_KEYS: &[&str] = &[
    "confirmation-token",
    "confirmation_token",
    "confirmationtoken",
    "refresh-token",
    "refresh_token",
    "refreshtoken",
    "peer-token",
    "peer_token",
    "peertoken",
    "secret-key",
    "secret_key",
    "secretkey",
    "access-key",
    "access_key",
    "accesskey",
    "api-key",
    "api_key",
    "apikey",
    "authorization",
    "password",
    "passwd",
    "secret",
    "cookie",
    "token",
];

fn is_audit_key_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')
}

fn ends_with_sensitive_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    SENSITIVE_KEYS.iter().any(|k| lower.ends_with(k))
}

fn redact_json_secrets(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            let key_start = i + 1;
            let mut j = key_start;
            while j < bytes.len() && is_audit_key_char(bytes[j]) {
                j += 1;
            }
            if j > key_start && j < bytes.len() && bytes[j] == b'"' {
                let key = &input[key_start..j];
                if ends_with_sensitive_key(key) {
                    let mut k = j + 1;
                    while k < bytes.len() && bytes[k].is_ascii_whitespace() {
                        k += 1;
                    }
                    if k < bytes.len() && bytes[k] == b':' {
                        k += 1;
                        while k < bytes.len() && bytes[k].is_ascii_whitespace() {
                            k += 1;
                        }
                        if k < bytes.len() && bytes[k] == b'"' {
                            out.push_str(&input[i..=k]);
                            out.push_str("****\"");
                            let mut v = k + 1;
                            while v < bytes.len() {
                                if bytes[v] == b'\\' && v + 1 < bytes.len() {
                                    v += 2;
                                    continue;
                                }
                                if bytes[v] == b'"' {
                                    v += 1;
                                    break;
                                }
                                v += 1;
                            }
                            i = v;
                            continue;
                        }
                    }
                }
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn redact_kv_secrets(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if is_audit_key_char(bytes[i]) {
            let start = i;
            while i < bytes.len() && is_audit_key_char(bytes[i]) {
                i += 1;
            }
            let key = &input[start..i];
            if ends_with_sensitive_key(key) {
                let mut k = i;
                while k < bytes.len() && matches!(bytes[k], b' ' | b'\t') {
                    k += 1;
                }
                if k < bytes.len() && matches!(bytes[k], b'=' | b':') {
                    let sep = bytes[k];
                    k += 1;
                    while k < bytes.len() && matches!(bytes[k], b' ' | b'\t') {
                        k += 1;
                    }
                    // Preserve `Bearer ` scheme prefix only for colon headers or explicit `Bearer <token>`.
                    if bytes[k..].len() >= 7
                        && input[k..k + 7].eq_ignore_ascii_case("bearer ")
                    {
                        k += 7;
                        while k < bytes.len() && matches!(bytes[k], b' ' | b'\t') {
                            k += 1;
                        }
                    }
                    let val_start = k;
                    while k < bytes.len() {
                        let ch = input[k..].chars().next().unwrap();
                        if ch.is_whitespace()
                            || matches!(ch, ';' | ',' | '&' | '"' | '\'' | '}' | ']')
                        {
                            break;
                        }
                        k += ch.len_utf8();
                    }
                    if k > val_start && (sep == b'=' || val_start > i) {
                        out.push_str(&input[start..val_start]);
                        out.push_str("****");
                        i = k;
                        continue;
                    }
                }
            }
            out.push_str(key);
            continue;
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn redact_pairing_links(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while !rest.is_empty() {
        let next_pair = rest.find("mpt://pair/");
        let next_cloud = rest.find("mpt://cloud/");
        let found = match (next_pair, next_cloud) {
            (Some(a), Some(b)) => Some(if a <= b { (a, 11) } else { (b, 12) }),
            (Some(a), None) => Some((a, 11)),
            (None, Some(b)) => Some((b, 12)),
            (None, None) => None,
        };
        let Some((pos, prefix_len)) = found else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..pos]);
        let after_prefix = &rest[pos + prefix_len..];
        let token_len = after_prefix
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
            .count();
        if token_len > 0 {
            out.push_str("mpt://connection/****");
            rest = &after_prefix[token_len..];
        } else {
            out.push_str(&rest[pos..pos + prefix_len]);
            rest = after_prefix;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time_util::Timestamp;

    fn temp_dir(label: &str) -> PathBuf {
        let ts = Timestamp::now_utc();
        let dir = std::env::temp_dir().join(format!(
            "mpt-broker-audit-{label}-{}-{}-{}",
            std::process::id(),
            ts.unix_secs(),
            ts.nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn redacts_sensitive_key_value_pairs_case_insensitively() {
        assert_eq!(
            redact_sensitive("token=abc123; password=hunter2, apiKey=k-9&refreshToken=rt ok"),
            "token=****; password=****, apiKey=****&refreshToken=**** ok"
        );
        assert_eq!(
            redact_sensitive("Authorization=BearerXYZ scope=read"),
            "Authorization=**** scope=read"
        );
        assert_eq!(
            redact_sensitive("Authorization: Bearer topsecret123; api_key=abc; passwd=pw"),
            "Authorization: Bearer ****; api_key=****; passwd=****"
        );
        assert_eq!(
            redact_sensitive(r#"{"confirmationToken":"ABCD1234","password":"pw"}"#),
            r#"{"confirmationToken":"****","password":"****"}"#
        );
        assert_eq!(
            redact_sensitive("link mpt://pair/secret_tok-1 end"),
            "link mpt://connection/**** end"
        );
        assert_eq!(redact_sensitive("normal reason"), "normal reason");
    }

    #[test]
    fn appends_redacted_pascal_case_jsonl_and_reads_back() {
        let root = temp_dir("roundtrip");
        let path = root.join("Audit").join("broker-audit.jsonl");
        let log = AuditLog::new(&path, Some(&root)).unwrap();
        let entry = BrokerAuditEntry::new(
            "adb-forwarder",
            "network.portproxy.apply",
            "elevated",
            "127.0.0.1:1->127.0.0.1:2",
            "token=secretvalue123",
            true,
            "requested",
            "secret=rollbacksecret",
        );
        assert!(log.try_append(&entry));
        assert!(log.last_write_error().is_empty());

        let raw = fs::read_to_string(&path).unwrap();
        assert!(raw.contains("\"AuditId\""));
        assert!(raw.contains("\"RequiresBroker\":true"));
        assert!(!raw.contains("secretvalue123"));
        assert!(!raw.contains("rollbacksecret"));
        assert!(raw.contains("token=****"));
        assert!(raw.contains("secret=****"));

        let loaded = log.read_all();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].audit_id, entry.audit_id);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rejects_audit_path_outside_protected_root() {
        let root = temp_dir("inside");
        let outside = temp_dir("outside");
        let err = AuditLog::new(outside.join("audit.jsonl"), Some(&root))
            .err()
            .expect("must reject outside protected root");
        assert_eq!(err, AuditError::OutsideProtectedRoot);
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&outside);
    }

    #[test]
    fn records_write_failure_without_panicking() {
        let root = temp_dir("readonly");
        let path = root.join("audit.jsonl");
        fs::write(&path, "existing").unwrap();
        let mut perms = fs::metadata(&path).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&path, perms).unwrap();

        let log = AuditLog::new(&path, None).unwrap();
        assert!(!log.try_append(&BrokerAuditEntry::new(
            "m", "a", "elevated", "s", "r", true, "ok", ""
        )));
        assert!(!log.last_write_error().is_empty());

        #[allow(clippy::permissions_set_readonly_false)]
        {
            let mut reset = fs::metadata(&path).unwrap().permissions();
            reset.set_readonly(false);
            fs::set_permissions(&path, reset).unwrap();
        }
        let _ = fs::remove_dir_all(&root);
    }
}
