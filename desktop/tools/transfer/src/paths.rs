//! Legacy and portable data directory resolution for `mpt-transfer`.
//!
//! Accepts `MPT_DATA_ROOT` (either via caller `root` argument or the environment variable when
//! `root` is empty), expands `~` / `%VAR%` / `${VAR}` / `$VAR` matching legacy
//! `PlatformPathService.cs`, and resolves `<runtime>/state/modules/file-transfer/data` matching
//! legacy `MptHostRuntime.cs` without creating or mutating any directories.

use std::path::{Path, PathBuf};

pub const MPT_DATA_ROOT_ENV: &str = "MPT_DATA_ROOT";
pub const LEGACY_MODULE_ID: &str = "file-transfer";

const DIRECT_DATA_MARKERS: &[&str] = &[
    "preferences.json",
    "history.json",
    "publish-pending.json",
    "relay-account.json",
    "cloud-accounts.json",
    "cloud-payloads.json",
    "own-devices.json",
    "assistant",
    "openlist",
];

/// Resolves the effective `file-transfer` data directory from a caller-provided `root`.
///
/// Resolution order:
/// 1. If `root` is empty, use [`resolve_data_root_from_env`].
/// 2. Expand leading `~` and `%VAR%` / `${VAR}` / `$VAR` environment tokens.
/// 3. If `<expanded>/state/modules/file-transfer/data` already exists, use it.
/// 4. If `<expanded>` directly contains any known `file-transfer` state marker, use `<expanded>`.
/// 5. If `<expanded>` looks like a host runtime root (`portable.flag`, or `state/` alongside
///    `settings/`, `packages/`, or `logs/`), return `<expanded>/state/modules/file-transfer/data`.
/// 6. Otherwise treat `<expanded>` as a standalone tool data root.
pub fn resolve_data_dir(root: &Path) -> PathBuf {
    if root.as_os_str().is_empty() {
        let env_root = resolve_data_root_from_env();
        return resolve_nonempty_data_dir(&env_root);
    }
    resolve_nonempty_data_dir(root)
}

fn resolve_nonempty_data_dir(root: &Path) -> PathBuf {
    let expanded = match root.to_str() {
        Some(raw) if needs_expansion(raw) => expand_env_path(raw),
        _ => root.to_path_buf(),
    };
    let legacy = resolve_legacy_module_dir(&expanded);
    if legacy.exists() {
        return legacy;
    }
    if DIRECT_DATA_MARKERS
        .iter()
        .any(|marker| expanded.join(marker).exists())
    {
        return expanded;
    }
    if looks_like_runtime_root(&expanded) {
        return legacy;
    }
    expanded
}

/// Returns `<runtime_root>/state/modules/file-transfer/data`, matching legacy `MptHostRuntime`.
pub fn resolve_legacy_module_dir(runtime_root: &Path) -> PathBuf {
    runtime_root
        .join("state")
        .join("modules")
        .join(LEGACY_MODULE_ID)
        .join("data")
}

/// Resolves the runtime root from `MPT_DATA_ROOT`, portable `portable.flag` beside the binary,
/// or the OS default `LocalApplicationData/MyPowerTools`.
pub fn resolve_data_root_from_env() -> PathBuf {
    if let Ok(raw) = std::env::var(MPT_DATA_ROOT_ENV) {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return expand_env_path(trimmed);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(exe_dir) = exe.parent() {
            if exe_dir.join("portable.flag").is_file() {
                return exe_dir.join("data");
            }
        }
    }
    resolve_default_runtime_root()
}

/// Returns the platform's default legacy MyPowerTools runtime root.
pub fn resolve_default_runtime_root() -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(local) = non_empty_env("LOCALAPPDATA") {
            return PathBuf::from(local).join("MyPowerTools");
        }
        if let Some(profile) = non_empty_env("USERPROFILE") {
            return PathBuf::from(profile)
                .join("AppData")
                .join("Local")
                .join("MyPowerTools");
        }
        return std::env::temp_dir().join("MyPowerTools");
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = non_empty_env("HOME") {
            return PathBuf::from(home)
                .join("Library")
                .join("Application Support")
                .join("MyPowerTools");
        }
        return std::env::temp_dir().join("MyPowerTools");
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(xdg) = non_empty_env("XDG_DATA_HOME") {
            return PathBuf::from(xdg).join("MyPowerTools");
        }
        if let Some(home) = non_empty_env("HOME") {
            return PathBuf::from(home)
                .join(".local")
                .join("share")
                .join("MyPowerTools");
        }
        return std::env::temp_dir().join("MyPowerTools");
    }
    #[cfg(not(any(windows, unix)))]
    {
        std::env::temp_dir().join("MyPowerTools")
    }
}

/// Canonicalizes a path for registry/vault namespacing without failing on non-existent targets.
/// Resolves the longest existing ancestor so symlinked roots (e.g. `/var` -> `/private/var` on
/// macOS) map to the same key before and after directory creation.
pub fn canonical_root_key(path: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon;
    }
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let mut suffix = Vec::new();
    let mut cursor = abs.as_path();
    while let Some(parent) = cursor.parent() {
        if let Some(name) = cursor.file_name() {
            suffix.push(name.to_os_string());
        }
        if let Ok(canon_parent) = std::fs::canonicalize(parent) {
            let mut out = canon_parent;
            for part in suffix.into_iter().rev() {
                out.push(part);
            }
            return out;
        }
        cursor = parent;
    }
    abs
}

/// Expands `~`, `~/`, `~\`, `%VAR%`, `${VAR}`, and `$VAR` using environment lookup.
pub fn expand_env_path(raw: &str) -> PathBuf {
    expand_env_path_with(raw, |name| std::env::var(name).ok())
}

/// Deterministic testable helper for [`expand_env_path`].
pub fn expand_env_path_with<F>(raw: &str, lookup: F) -> PathBuf
where
    F: Fn(&str) -> Option<String>,
{
    let trimmed = raw.trim();
    let after_tilde = expand_tilde(trimmed, &lookup);
    let after_win = expand_percent_vars(&after_tilde, &lookup);
    let after_unix = expand_dollar_vars(&after_win, &lookup);
    PathBuf::from(after_unix)
}

fn needs_expansion(raw: &str) -> bool {
    let t = raw.trim();
    t == "~"
        || t.starts_with("~/")
        || t.starts_with("~\\")
        || t.contains('%')
        || t.contains('$')
}

fn looks_like_runtime_root(path: &Path) -> bool {
    if path.join("portable.flag").is_file() {
        return true;
    }
    path.join("state").is_dir()
        && (path.join("settings").is_dir()
            || path.join("packages").is_dir()
            || path.join("logs").is_dir())
}

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

fn user_profile<F>(lookup: &F) -> Option<String>
where
    F: Fn(&str) -> Option<String>,
{
    lookup("USERPROFILE")
        .or_else(|| lookup("HOME"))
        .filter(|v| !v.trim().is_empty())
}

fn resolve_var<F>(name: &str, lookup: &F) -> Option<String>
where
    F: Fn(&str) -> Option<String>,
{
    if name.trim().is_empty() {
        return None;
    }
    if let Some(val) = lookup(name).filter(|v| !v.trim().is_empty()) {
        return Some(val);
    }
    match name.to_ascii_uppercase().as_str() {
        "LOCALAPPDATA" => lookup("LOCALAPPDATA").filter(|v| !v.trim().is_empty()),
        "APPDATA" => lookup("APPDATA").filter(|v| !v.trim().is_empty()),
        "USERPROFILE" => user_profile(lookup),
        "TMPDIR" => Some(
            std::env::temp_dir()
                .to_string_lossy()
                .trim_end_matches(['/', '\\'])
                .to_string(),
        ),
        _ => None,
    }
}

fn expand_tilde<F>(value: &str, lookup: &F) -> String
where
    F: Fn(&str) -> Option<String>,
{
    if value == "~" {
        return user_profile(lookup).unwrap_or_else(|| value.to_string());
    }
    if let Some(rest) = value.strip_prefix("~/").or_else(|| value.strip_prefix("~\\")) {
        if let Some(home) = user_profile(lookup) {
            return PathBuf::from(home).join(rest).to_string_lossy().to_string();
        }
    }
    value.to_string()
}

fn expand_percent_vars<F>(value: &str, lookup: &F) -> String
where
    F: Fn(&str) -> Option<String>,
{
    let mut out = String::with_capacity(value.len());
    let bytes = value.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if let Some(rel_end) = value[i + 1..].find('%') {
                let end = i + 1 + rel_end;
                let name = &value[i + 1..end];
                if !name.is_empty() {
                    if let Some(val) = resolve_var(name, lookup) {
                        out.push_str(&val);
                        i = end + 1;
                        continue;
                    }
                }
                out.push_str(&value[i..=end]);
                i = end + 1;
                continue;
            }
        }
        let ch = value[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn expand_dollar_vars<F>(value: &str, lookup: &F) -> String
where
    F: Fn(&str) -> Option<String>,
{
    let mut out = String::with_capacity(value.len());
    let bytes = value.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'$' {
            if i + 1 < bytes.len() && bytes[i + 1] == b'{' {
                if let Some(rel_end) = value[i + 2..].find('}') {
                    let end = i + 2 + rel_end;
                    let name = &value[i + 2..end];
                    if is_var_ident(name) {
                        if let Some(val) = resolve_var(name, lookup) {
                            out.push_str(&val);
                            i = end + 1;
                            continue;
                        }
                    }
                    out.push_str(&value[i..=end]);
                    i = end + 1;
                    continue;
                }
            } else if i + 1 < bytes.len() && is_var_start(bytes[i + 1]) {
                let start = i + 1;
                let mut end = start + 1;
                while end < bytes.len() && is_var_char(bytes[end]) {
                    end += 1;
                }
                let name = &value[start..end];
                if let Some(val) = resolve_var(name, lookup) {
                    out.push_str(&val);
                    i = end;
                    continue;
                }
                out.push_str(&value[i..end]);
                i = end;
                continue;
            }
        }
        let ch = value[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn is_var_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn is_var_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_var_ident(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && is_var_start(bytes[0])
        && bytes[1..].iter().all(|&b| is_var_char(b))
}
