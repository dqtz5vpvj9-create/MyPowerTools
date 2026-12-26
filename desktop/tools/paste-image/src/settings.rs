//! Settings model, validation rules, schema document, and atomic persistence for `paste-image`.

use crate::shortcut::KeyboardShortcutGesture;
use anyhow::{Context, Result, anyhow};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::LazyLock;
use uuid::Uuid;

pub const DEFAULT_REMOTE_HOST: &str = "chris";
pub const DEFAULT_REMOTE_DIRECTORY: &str = "/tmp";
pub const DEFAULT_UPLOAD_TIMEOUT_SECONDS: i64 = 30;
pub const DEFAULT_UPLOAD_SHORTCUT: &str = "Ctrl+Alt+V";
pub const DEFAULT_AFTER_UPLOAD_SHORTCUT: &str = "Ctrl+Shift+V";
pub const DEFAULT_ENABLED: bool = true;

/// OpenSSH treats a destination beginning with '-' as an option even when passed as a
/// separate argument.
static HOST_FULL_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:[A-Za-z0-9._-]+@)?[A-Za-z0-9._-]+$").expect("valid host full pattern")
});

static REMOTE_DIR_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^/[A-Za-z0-9._/-]*$").expect("valid remote directory pattern"));

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PasteImageSettings {
    pub remote_host: String,
    pub remote_directory: String,
    pub upload_timeout_seconds: i64,
    #[serde(default = "default_upload_shortcut")]
    pub upload_shortcut: String,
    #[serde(default = "default_after_upload_shortcut")]
    pub after_upload_shortcut: String,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
}

fn default_upload_shortcut() -> String {
    DEFAULT_UPLOAD_SHORTCUT.to_string()
}

fn default_after_upload_shortcut() -> String {
    DEFAULT_AFTER_UPLOAD_SHORTCUT.to_string()
}

fn default_enabled() -> bool {
    DEFAULT_ENABLED
}

impl Default for PasteImageSettings {
    fn default() -> Self {
        Self {
            remote_host: DEFAULT_REMOTE_HOST.to_string(),
            remote_directory: DEFAULT_REMOTE_DIRECTORY.to_string(),
            upload_timeout_seconds: DEFAULT_UPLOAD_TIMEOUT_SECONDS,
            upload_shortcut: default_upload_shortcut(),
            after_upload_shortcut: default_after_upload_shortcut(),
            enabled: DEFAULT_ENABLED,
        }
    }
}

pub fn default_settings_json() -> Value {
    json!({
        "remoteHost": DEFAULT_REMOTE_HOST,
        "remoteDirectory": DEFAULT_REMOTE_DIRECTORY,
        "uploadTimeoutSeconds": DEFAULT_UPLOAD_TIMEOUT_SECONDS,
        "uploadShortcut": DEFAULT_UPLOAD_SHORTCUT,
        "afterUploadShortcut": DEFAULT_AFTER_UPLOAD_SHORTCUT,
        "enabled": DEFAULT_ENABLED,
    })
}

pub fn settings_schema_json() -> Value {
    json!({
        "type": "object",
        "required": ["remoteHost", "remoteDirectory", "uploadTimeoutSeconds"],
        "properties": {
            "remoteHost": {
                "type": "string",
                "title": "Remote SSH host",
                "description": "An OpenSSH config alias, host name, or user@host destination.",
                "default": DEFAULT_REMOTE_HOST
            },
            "remoteDirectory": {
                "type": "string",
                "title": "Remote image directory",
                "description": "An absolute POSIX path. The directory is created through SSH when needed.",
                "default": DEFAULT_REMOTE_DIRECTORY
            },
            "uploadTimeoutSeconds": {
                "type": "integer",
                "title": "Upload timeout",
                "minimum": 5,
                "maximum": 300,
                "default": DEFAULT_UPLOAD_TIMEOUT_SECONDS
            },
            "uploadShortcut": {
                "type": "string",
                "title": "Upload shortcut",
                "description": "Global hotkey gesture used by the host to trigger paste-image.upload.",
                "default": DEFAULT_UPLOAD_SHORTCUT
            },
            "afterUploadShortcut": {
                "type": "string",
                "title": "Upload-complete shortcut",
                "description": "A keyboard shortcut sent to the foreground app after the remote path is copied. Leave empty to disable.",
                "default": DEFAULT_AFTER_UPLOAD_SHORTCUT
            },
            "enabled": {
                "type": "boolean",
                "title": "Enabled",
                "description": "Whether Paste Image upload actions are enabled.",
                "default": DEFAULT_ENABLED
            }
        }
    })
}

pub fn is_valid_host(value: &str) -> bool {
    let trimmed = value.trim();
    !trimmed.is_empty() && !trimmed.starts_with('-') && HOST_FULL_PATTERN.is_match(trimmed)
}

pub fn is_valid_remote_directory(value: &str) -> bool {
    let trimmed = value.trim();
    REMOTE_DIR_PATTERN.is_match(trimmed) && !trimmed.split('/').any(|seg| seg == "..")
}

pub fn normalize_remote_directory(value: &str) -> String {
    let trimmed = value.trim();
    if trimmed == "/" {
        "/".to_string()
    } else {
        trimmed.trim_end_matches('/').to_string()
    }
}

pub fn merge_json(base: &Value, patch: &Value) -> Value {
    let mut out = base.as_object().cloned().unwrap_or_default();
    if let Some(patch_obj) = patch.as_object() {
        for (k, v) in patch_obj {
            out.insert(k.clone(), v.clone());
        }
    }
    Value::Object(out)
}

pub fn validate_settings_json(values: &Value) -> Vec<String> {
    let mut messages = Vec::new();
    let obj = values.as_object();

    let host = obj
        .and_then(|m| m.get("remoteHost"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if !is_valid_host(host) {
        messages.push(
            "remoteHost must be an SSH alias, host name, or user@host value containing letters, digits, dots, underscores, and hyphens."
                .to_string(),
        );
    }

    let directory = obj
        .and_then(|m| m.get("remoteDirectory"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if !is_valid_remote_directory(directory) {
        messages.push(
            "remoteDirectory must be an absolute POSIX path without parent traversal, spaces, or shell metacharacters."
                .to_string(),
        );
    }

    let timeout = obj
        .and_then(|m| m.get("uploadTimeoutSeconds"))
        .and_then(read_i64);
    if !matches!(timeout, Some(5..=300)) {
        messages.push("uploadTimeoutSeconds must be between 5 and 300.".to_string());
    }

    if let Some(after) = obj
        .and_then(|m| m.get("afterUploadShortcut"))
        .and_then(Value::as_str)
    {
        let trimmed = after.trim();
        if !trimmed.is_empty()
            && let Err(err) = KeyboardShortcutGesture::parse(trimmed, false)
        {
            messages.push(format!("afterUploadShortcut is invalid: {err}"));
        }
    }

    if let Some(upload_hotkey) = obj
        .and_then(|m| m.get("uploadShortcut"))
        .and_then(Value::as_str)
    {
        let trimmed = upload_hotkey.trim();
        if !trimmed.is_empty()
            && let Err(err) = KeyboardShortcutGesture::parse(trimmed, true)
        {
            messages.push(format!("uploadShortcut is invalid: {err}"));
        }
    }

    if let Some(enabled_val) = obj.and_then(|m| m.get("enabled"))
        && !enabled_val.is_boolean()
    {
        messages.push("enabled must be a boolean.".to_string());
    }

    messages
}

fn read_i64(value: &Value) -> Option<i64> {
    value.as_i64().filter(|&v| v > 0)
}

pub fn read_settings_fields(values: &Value) -> PasteImageSettings {
    let host = values
        .get("remoteHost")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or(DEFAULT_REMOTE_HOST)
        .to_string();
    let dir = values
        .get("remoteDirectory")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_REMOTE_DIRECTORY)
        .to_string();
    let timeout = values
        .get("uploadTimeoutSeconds")
        .and_then(read_i64)
        .filter(|v| (5..=300).contains(v))
        .unwrap_or(DEFAULT_UPLOAD_TIMEOUT_SECONDS);
    let upload_shortcut = values
        .get("uploadShortcut")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            KeyboardShortcutGesture::parse(s, true)
                .map(|g| g.normalized)
                .unwrap_or_else(|_| s.to_string())
        })
        .unwrap_or_else(|| DEFAULT_UPLOAD_SHORTCUT.to_string());
    let after_upload_shortcut = match values.get("afterUploadShortcut") {
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                String::new()
            } else {
                KeyboardShortcutGesture::parse(trimmed, false)
                    .map(|g| g.normalized)
                    .unwrap_or_else(|_| trimmed.to_string())
            }
        }
        Some(Value::Null) => String::new(),
        _ => DEFAULT_AFTER_UPLOAD_SHORTCUT.to_string(),
    };
    let enabled = values
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(DEFAULT_ENABLED);

    PasteImageSettings {
        remote_host: host,
        remote_directory: dir,
        upload_timeout_seconds: timeout,
        upload_shortcut,
        after_upload_shortcut,
        enabled,
    }
}

pub fn read_settings_from_disk(root: &Path) -> (u64, Value) {
    let path = root.join("settings.json");
    let Ok(text) = std::fs::read_to_string(&path) else {
        return (1, default_settings_json());
    };
    let Ok(parsed) = serde_json::from_str::<Value>(&text) else {
        return (1, default_settings_json());
    };
    if let Some(values) = parsed.get("values").filter(|v| v.is_object()) {
        let rev = parsed.get("revision").and_then(Value::as_u64).unwrap_or(1);
        (rev, merge_json(&default_settings_json(), values))
    } else if parsed.is_object() {
        (1, merge_json(&default_settings_json(), &parsed))
    } else {
        (1, default_settings_json())
    }
}

pub async fn write_settings_to_disk(root: &Path, revision: u64, values: &Value) -> Result<()> {
    let doc = json!({
        "revision": revision,
        "values": values,
    });
    let content = serde_json::to_string_pretty(&doc)?;
    write_file_atomically(&root.join("settings.json"), content.as_bytes()).await
}

/// Writes through a temporary file in the same directory and renames over the target so an
/// interrupted write leaves the previous file intact.
pub async fn write_file_atomically(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("Paste Image data path '{}' has no parent directory.", path.display()))?;
    tokio::fs::create_dir_all(parent)
        .await
        .with_context(|| format!("create directory '{}'", parent.display()))?;
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("data.json");
    let tmp = parent.join(format!(".{file_name}.{}.tmp", Uuid::new_v4().simple()));

    let write_res = async {
        tokio::fs::write(&tmp, bytes).await?;
        tokio::fs::rename(&tmp, path).await?;
        Ok::<(), std::io::Error>(())
    }
    .await;

    if write_res.is_err() {
        let _ = tokio::fs::remove_file(&tmp).await;
    }
    write_res.with_context(|| format!("atomically write '{}'", path.display()))
}
