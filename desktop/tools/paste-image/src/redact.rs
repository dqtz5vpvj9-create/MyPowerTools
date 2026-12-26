//! Secret and pairing-link redaction matching `MyPowerTools.Abstractions.MptLogRedactor`.

use regex::Regex;
use std::sync::LazyLock;

const CREDENTIAL_WORDS: &str = "(?:confirmation[-_]?token|refresh[-_]?token|peer[-_]?token|token|secret|password|passwd|cookie|authorization|api[-_]?key|access[-_]?key|secret[-_]?key)";

static JSON_SECRET_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r#"(?i)("[A-Za-z0-9_-]*{CREDENTIAL_WORDS}"\s*:\s*")((?:\\.|[^"\\])*)(")"#
    ))
    .expect("valid JSON secret regex")
});

static SENSITIVE_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r#"(?i)([A-Za-z0-9_-]*{CREDENTIAL_WORDS}\b"?)(\s*[=:]\s*)(?:bearer\s+)?([^\s;,&"'\}}\]]+)"#
    ))
    .expect("valid sensitive regex")
});

static PAIRING_LINK_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"mpt://(?:pair|cloud)/[A-Za-z0-9_-]+").expect("valid pairing link regex")
});

/// Redacts credential values and pairing links from diagnostic/error messages.
pub fn redact(value: &str) -> String {
    let json_redacted = JSON_SECRET_PATTERN.replace_all(value, "${1}****${3}");
    let kv_redacted = SENSITIVE_PATTERN.replace_all(&json_redacted, "${1}${2}****");
    PAIRING_LINK_PATTERN
        .replace_all(&kv_redacted, "mpt://connection/****")
        .into_owned()
}
