//! `mpt secrets import --stdin` input validation (matches `ServiceSecretCli.cs`).
//!
//! Validates credential entries without ever echoing values or parser errors that might contain
//! secret fragments. Never stores plaintext credentials to disk.

use crate::args::write_line_tolerant;
use serde::Deserialize;
use std::collections::HashSet;
use std::io::{Read, Write};

/// A single credential entry expected on stdin as part of a JSON array.
#[derive(Debug, Clone, Deserialize)]
pub struct SecretEntry {
    #[serde(rename = "moduleId", alias = "ModuleId")]
    pub module_id: String,
    #[serde(rename = "name", alias = "Name")]
    pub name: String,
    #[serde(rename = "value", alias = "Value")]
    pub value: String,
}

/// Validates a `SecretReference` part (`[A-Za-z0-9._-]+`, non-empty).
pub fn is_safe_secret_part(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

/// Validates the full JSON array of credential entries before any write is attempted.
pub fn parse_and_validate_entries(input: &str) -> Result<Vec<SecretEntry>, &'static str> {
    let entries: Vec<SecretEntry> =
        serde_json::from_str(input).map_err(|_| "invalid_entries")?;
    let mut refs = HashSet::with_capacity(entries.len());
    for entry in &entries {
        if !is_safe_secret_part(&entry.module_id) || !is_safe_secret_part(&entry.name) {
            return Err("invalid_reference");
        }
        let uri = format!("secret://{}/{}", entry.module_id, entry.name);
        if !refs.insert(uri) {
            return Err("duplicate_reference");
        }
    }
    Ok(entries)
}

/// Handles `mpt secrets import --stdin`.
pub fn run_secrets<W: Write + ?Sized, E: Write + ?Sized>(
    args: &[String],
    _stdout: &mut W,
    stderr: &mut E,
) -> i32 {
    if !cfg!(target_os = "linux")
        || args.len() != 2
        || args[0] != "import"
        || args[1] != "--stdin"
    {
        write_line_tolerant(
            stderr,
            "Linux: mpt secrets import --stdin (JSON array of moduleId, name, value; values are never printed)",
        );
        return 2;
    }

    let mut raw = String::new();
    if std::io::stdin().read_to_string(&mut raw).is_err() {
        write_line_tolerant(
            stderr,
            "Credential import failed. Check the input, vault permissions and conflicting entries. Existing desktop credentials were not removed.",
        );
        return 1;
    }

    if parse_and_validate_entries(&raw).is_err() {
        write_line_tolerant(
            stderr,
            "Credential import failed. Check the input, vault permissions and conflicting entries. Existing desktop credentials were not removed.",
        );
        return 1;
    }

    // Refuse plaintext persistence; AES-GCM vault writes are delegated to the host secret service.
    write_line_tolerant(
        stderr,
        "Credential import failed. Encrypted Linux service vault backend is not compiled into mpt-cli; existing desktop credentials were not removed.",
    );
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_entries_and_rejects_duplicates_or_unsafe_parts() {
        let ok = parse_and_validate_entries(
            r#"[{"moduleId":"demo.tool","name":"api_key","value":"secret-1"}]"#,
        )
        .unwrap();
        assert_eq!(ok.len(), 1);

        assert!(parse_and_validate_entries(
            r#"[{"moduleId":"demo","name":"k","value":"a"},{"moduleId":"demo","name":"k","value":"b"}]"#
        )
        .is_err());

        assert!(parse_and_validate_entries(
            r#"[{"moduleId":"../bad","name":"k","value":"a"}]"#
        )
        .is_err());

        assert!(parse_and_validate_entries("not-json-secret").is_err());
    }
}
