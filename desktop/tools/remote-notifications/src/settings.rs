//! Settings persistence, validation, caching, and safe path expansion.
//!
//! Mirrors `RemoteNotificationSettingsStore.cs`: reads/writes camelCase JSON at
//! `<data_root>/settings.json`, caches by `(modified, len)`, writes atomically,
//! and never reads or exposes SSH private key contents.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use crate::model::RemoteNotificationSettings;

#[derive(Debug, Clone)]
struct CachedSettings {
    modified: Option<SystemTime>,
    len: u64,
    validation: Result<RemoteNotificationSettings, String>,
}

/// Thread-safe settings store scoped to a single data root.
pub struct SettingsStore {
    settings_path: PathBuf,
    cache: Mutex<Option<CachedSettings>>,
}

impl SettingsStore {
    pub fn for_root(root: &Path) -> Self {
        Self::from_path(root.join("settings.json"))
    }

    pub fn from_path(settings_path: PathBuf) -> Self {
        Self {
            settings_path,
            cache: Mutex::new(None),
        }
    }

    pub fn settings_path(&self) -> &Path {
        &self.settings_path
    }

    /// Loads validated settings, falling back to [`RemoteNotificationSettings::default`]
    /// if the file is absent or invalid (matching C# `Load()`).
    pub fn load(&self) -> RemoteNotificationSettings {
        self.load_validation()
            .unwrap_or_else(|_| RemoteNotificationSettings::default())
    }

    /// Loads and validates `settings.json`, returning `Ok(default)` when the file
    /// does not exist yet.
    pub fn load_validation(&self) -> Result<RemoteNotificationSettings, String> {
        let meta = match fs::metadata(&self.settings_path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(RemoteNotificationSettings::default());
            }
            Err(e) => {
                return Err(format!("Remote notification settings could not be read: {e}"));
            }
        };
        let modified = meta.modified().ok();
        let len = meta.len();

        if let Ok(guard) = self.cache.lock()
            && let Some(cached) = guard.as_ref()
            && cached.modified == modified
            && cached.len == len
        {
            return cached.validation.clone();
        }

        let raw = fs::read_to_string(&self.settings_path).map_err(|e| {
            format!("Remote notification settings could not be read: {e}")
        })?;
        if raw.trim().is_empty() {
            return Err("Remote notification settings are empty.".to_owned());
        }

        let result = serde_json::from_str::<RemoteNotificationSettings>(&raw)
            .map_err(|e| format!("Remote notification settings could not be read: {e}"))
            .and_then(|loaded| loaded.validate());

        if let Ok(mut guard) = self.cache.lock() {
            *guard = Some(CachedSettings {
                modified,
                len,
                validation: result.clone(),
            });
        }
        result
    }

    /// Validates and atomically persists `settings` as pretty camelCase JSON.
    pub fn save(
        &self,
        settings: &RemoteNotificationSettings,
    ) -> Result<RemoteNotificationSettings, String> {
        let validated = settings.validate()?;
        let _ = expand_path(&validated.private_key_path)?;

        let parent = self.settings_path.parent().ok_or_else(|| {
            "Remote notification settings directory could not be resolved.".to_owned()
        })?;
        fs::create_dir_all(parent).map_err(|e| {
            format!("Failed to create settings directory: {e}")
        })?;

        let serialized = serde_json::to_string_pretty(&validated)
            .map_err(|e| format!("Failed to serialize settings: {e}"))?;
        atomic_write_private(&self.settings_path, serialized.as_bytes())
            .map_err(|e| format!("Failed to save settings: {e}"))?;

        if let Ok(mut guard) = self.cache.lock() {
            *guard = None;
        }
        Ok(validated)
    }
}

/// Pure snapshot of legacy Windows registry values (`HKCU\Software\AndroidTools\Page1`).
/// Allows deterministic, opt-in migration and unit testing without touching the live registry.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LegacyRegistrySnapshot {
    pub messages_json: Option<String>,
    pub known_labels_csv: Option<String>,
    pub filter_label: Option<String>,
    pub windows_toast_reminder: Option<String>,
    pub seen_message_ids_json: Option<String>,
    pub recent_hashes_json: Option<String>,
}

impl LegacyRegistrySnapshot {
    pub fn is_empty(&self) -> bool {
        self.messages_json.as_deref().is_none_or(|s| s.trim().is_empty())
            && self.known_labels_csv.as_deref().is_none_or(|s| s.trim().is_empty())
            && self.filter_label.as_deref().is_none_or(|s| s.trim().is_empty())
            && self
                .windows_toast_reminder
                .as_deref()
                .is_none_or(|s| s.trim().is_empty())
            && self
                .seen_message_ids_json
                .as_deref()
                .is_none_or(|s| s.trim().is_empty())
            && self
                .recent_hashes_json
                .as_deref()
                .is_none_or(|s| s.trim().is_empty())
    }
}

/// Summary of an opt-in legacy settings or registry migration.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LegacyImportReport {
    pub imported_settings: bool,
    pub imported_messages: usize,
    pub imported_labels: usize,
    pub imported_seen_ids: usize,
    pub skipped_test_inject: usize,
    pub filter_label: Option<String>,
    pub keep_windows_banners: Option<bool>,
}

/// Parses and validates a legacy `settings.json` payload (supporting PascalCase,
/// `serverProtocol`/`serverHost`/`serverPort`/`defaultChannel`, and camelCase keys).
/// Rejects raw private key material if placed in `privateKeyPath`.
pub fn parse_legacy_settings_json(raw: &str) -> Result<RemoteNotificationSettings, String> {
    if raw.trim().is_empty() {
        return Err("Legacy settings payload is empty.".to_owned());
    }
    let parsed: RemoteNotificationSettings = serde_json::from_str(raw)
        .map_err(|e| format!("Legacy settings could not be parsed: {e}"))?;
    parsed.validate()
}

/// Opt-in import of a legacy `settings.json` file into `target`.
/// Does not overwrite existing settings unless `overwrite == true`, and never reads
/// private key file contents.
pub fn import_legacy_settings_file(
    source: &Path,
    target: &SettingsStore,
    overwrite: bool,
) -> Result<bool, String> {
    if !overwrite && target.settings_path().exists() {
        return Ok(false);
    }
    let raw = fs::read_to_string(source)
        .map_err(|e| format!("Failed to read legacy settings file '{}': {e}", source.display()))?;
    let validated = parse_legacy_settings_json(&raw)?;
    let _ = target.save(&validated)?;
    Ok(true)
}

/// Opt-in read-only reader for Windows legacy registry key `HKCU\Software\AndroidTools\Page1`.
/// Never called automatically during startup or unit tests.
#[cfg(target_os = "windows")]
pub fn read_windows_legacy_registry_opt_in() -> Result<Option<LegacyRegistrySnapshot>, String> {
    use std::ptr;

    const HKEY_CURRENT_USER: isize = 0x8000_0001u32 as i32 as isize;
    const KEY_READ: u32 = 0x20019;
    const ERROR_FILE_NOT_FOUND: i32 = 2;
    const ERROR_MORE_DATA: i32 = 234;
    const REG_SZ: u32 = 1;
    const REG_EXPAND_SZ: u32 = 2;
    const REG_BINARY: u32 = 3;

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegOpenKeyExW(
            hkey: isize,
            sub_key: *const u16,
            options: u32,
            sam_desired: u32,
            result: *mut isize,
        ) -> i32;
        fn RegQueryValueExW(
            hkey: isize,
            value_name: *const u16,
            reserved: *mut u32,
            value_type: *mut u32,
            data: *mut u8,
            cb_data: *mut u32,
        ) -> i32;
        fn RegCloseKey(hkey: isize) -> i32;
    }

    struct RegKeyGuard(isize);
    impl Drop for RegKeyGuard {
        fn drop(&mut self) {
            if self.0 != 0 {
                unsafe {
                    let _ = RegCloseKey(self.0);
                }
            }
        }
    }

    fn to_wide_null(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn query_text(hkey: isize, name: &str) -> Option<String> {
        let name_w = to_wide_null(name);
        let mut value_type: u32 = 0;
        let mut needed: u32 = 0;
        let probe_rc = unsafe {
            RegQueryValueExW(
                hkey,
                name_w.as_ptr(),
                ptr::null_mut(),
                &mut value_type,
                ptr::null_mut(),
                &mut needed,
            )
        };
        if probe_rc != 0 && probe_rc != ERROR_MORE_DATA {
            return None;
        }
        if needed == 0 || needed > 16 * 1024 * 1024 {
            return None;
        }
        let mut buf = vec![0u8; needed as usize];
        let rc = unsafe {
            RegQueryValueExW(
                hkey,
                name_w.as_ptr(),
                ptr::null_mut(),
                &mut value_type,
                buf.as_mut_ptr(),
                &mut needed,
            )
        };
        if rc != 0 {
            return None;
        }
        buf.truncate(needed as usize);
        match value_type {
            REG_SZ | REG_EXPAND_SZ => {
                let words: Vec<u16> = buf
                    .chunks_exact(2)
                    .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
                    .collect();
                let end = words.iter().position(|&w| w == 0).unwrap_or(words.len());
                Some(String::from_utf16_lossy(&words[..end]))
            }
            REG_BINARY => {
                let text = String::from_utf8_lossy(&buf);
                Some(text.trim_end_matches('\0').to_owned())
            }
            _ => None,
        }
    }

    let sub_w = to_wide_null(r"Software\AndroidTools\Page1");
    let mut hkey: isize = 0;
    let rc = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, sub_w.as_ptr(), 0, KEY_READ, &mut hkey) };
    if rc == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    if rc != 0 {
        return Err(format!("RegOpenKeyExW failed for legacy Page1 key: {rc}"));
    }
    let guard = RegKeyGuard(hkey);
    Ok(Some(LegacyRegistrySnapshot {
        messages_json: query_text(guard.0, "messages"),
        known_labels_csv: query_text(guard.0, "known_labels"),
        filter_label: query_text(guard.0, "filter_label"),
        windows_toast_reminder: query_text(guard.0, "windows_toast_reminder"),
        seen_message_ids_json: query_text(guard.0, "seen_message_ids"),
        recent_hashes_json: query_text(guard.0, "recent_hashes"),
    }))
}

#[cfg(not(target_os = "windows"))]
pub fn read_windows_legacy_registry_opt_in() -> Result<Option<LegacyRegistrySnapshot>, String> {
    Ok(None)
}

/// Checks whether the configured SSH private key path exists without reading
/// any key material.
pub fn private_key_status(settings: &RemoteNotificationSettings) -> (bool, String, String) {
    match expand_path(&settings.private_key_path) {
        Ok(expanded) => {
            let expanded_str = expanded.to_string_lossy().into_owned();
            if expanded.is_file() {
                (
                    true,
                    expanded_str,
                    format!("已找到签名私钥：{}", settings.private_key_path),
                )
            } else {
                (
                    false,
                    expanded_str,
                    format!("未在 {} 找到签名私钥文件。", settings.private_key_path),
                )
            }
        }
        Err(err) => (false, String::new(), format!("私钥路径无效：{err}")),
    }
}

/// Expands environment variables (`%VAR%`, `$VAR`, `${VAR}`) and leading `~`.
/// Does not read file contents or touch home directories unless the path points there.
pub fn expand_path(raw: &str) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("SSH private key path is required.".to_owned());
    }
    if trimmed.contains('\0') {
        return Err("Path contains NUL byte.".to_owned());
    }

    let env_expanded = expand_env_vars(trimmed);
    let home_expanded = if env_expanded == "~" {
        user_home_dir().ok_or_else(|| "User home directory could not be resolved.".to_owned())?
    } else if let Some(rest) = env_expanded
        .strip_prefix("~/")
        .or_else(|| env_expanded.strip_prefix("~\\"))
    {
        let home =
            user_home_dir().ok_or_else(|| "User home directory could not be resolved.".to_owned())?;
        home.join(rest)
    } else {
        PathBuf::from(&env_expanded)
    };

    if home_expanded.is_absolute() {
        Ok(home_expanded)
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(home_expanded))
            .map_err(|e| format!("Failed to resolve relative path: {e}"))
    }
}

fn user_home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("USERPROFILE")
            .or_else(|| std::env::var_os("HOME"))
            .map(PathBuf::from)
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from)
    }
}

fn expand_env_vars(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0;

    while i < chars.len() {
        // Windows style: %VAR%
        if chars[i] == '%'
            && let Some(end_rel) = chars[i + 1..].iter().position(|&c| c == '%')
            && end_rel > 0
        {
            let name: String = chars[i + 1..i + 1 + end_rel].iter().collect();
            if let Ok(val) = std::env::var(&name) {
                out.push_str(&val);
                i += end_rel + 2;
                continue;
            }
        }

        // POSIX style: ${VAR} or $VAR
        if chars[i] == '$' && i + 1 < chars.len() {
            if chars[i + 1] == '{'
                && let Some(end_rel) = chars[i + 2..].iter().position(|&c| c == '}')
                && end_rel > 0
            {
                let name: String = chars[i + 2..i + 2 + end_rel].iter().collect();
                if let Ok(val) = std::env::var(&name) {
                    out.push_str(&val);
                    i += end_rel + 3;
                    continue;
                }
            } else if chars[i + 1].is_ascii_alphabetic() || chars[i + 1] == '_' {
                let start = i + 1;
                let mut end = start;
                while end < chars.len()
                    && (chars[end].is_ascii_alphanumeric() || chars[end] == '_')
                {
                    end += 1;
                }
                let name: String = chars[start..end].iter().collect();
                if let Ok(val) = std::env::var(&name) {
                    out.push_str(&val);
                    i = end;
                    continue;
                }
            }
        }

        out.push(chars[i]);
        i += 1;
    }

    out
}

/// Writes bytes to a sibling temporary file, applies `0o600` on Unix, and
/// atomically renames it into place.
pub fn atomic_write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    let parent = path
        .parent()
        .ok_or_else(|| std::io::Error::other("target path has no parent directory"))?;
    fs::create_dir_all(parent)?;

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("state");
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let tmp_path = parent.join(format!(".{file_name}.{pid}.{seq}.tmp"));

    let write_res = (|| -> std::io::Result<()> {
        let mut file = fs::File::create(&tmp_path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        harden_private_permissions(&tmp_path);
        fs::rename(&tmp_path, path)?;
        harden_private_permissions(path);
        Ok(())
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_res
}

/// Restricts file permissions to owner read/write (`0o600`) on Unix.
pub fn harden_private_permissions(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = fs::metadata(path) {
            let mut perms = meta.permissions();
            perms.set_mode(0o600);
            let _ = fs::set_permissions(path, perms);
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let id = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "mpt_rn_settings_{}_{}_{}",
                tag,
                std::process::id(),
                id
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn settings_roundtrip_and_cache_invalidation() {
        let tmp = TempDir::new("roundtrip");
        let store = SettingsStore::for_root(tmp.path());
        assert_eq!(store.load(), RemoteNotificationSettings::default());

        let mut custom = RemoteNotificationSettings::default();
        custom.protocol = "HTTP".into();
        custom.host = "  127.0.0.1 ".into();
        custom.port = 18080;
        custom.channel = "team".into();
        custom.poll_interval_seconds = 10;
        custom.private_key_path = tmp.path().join("id_ed25519").to_string_lossy().into_owned();
        custom.keep_windows_banners = true;

        let saved = store.save(&custom).unwrap();
        assert_eq!(saved.protocol, "http");
        assert_eq!(saved.host, "127.0.0.1");
        assert_eq!(saved.endpoint(), "http://127.0.0.1:18080");

        let reloaded = store.load_validation().unwrap();
        assert_eq!(reloaded, saved);

        // Reject invalid update without overwriting existing file.
        let mut bad = saved.clone();
        bad.poll_interval_seconds = 1;
        assert!(store.save(&bad).is_err());
        assert_eq!(store.load(), saved);
    }

    #[test]
    fn accepts_legacy_schema_aliases() {
        let tmp = TempDir::new("aliases");
        let path = tmp.path().join("settings.json");
        fs::write(
            &path,
            r#"{
              "serverProtocol": "http",
              "serverHost": "localhost",
              "serverPort": 9000,
              "defaultChannel": "dev",
              "pollIntervalSeconds": 15,
              "privateKeyPath": "/tmp/fake_key",
              "keepWindowsBanners": true
            }"#,
        )
        .unwrap();
        let store = SettingsStore::from_path(path);
        let s = store.load_validation().unwrap();
        assert_eq!(s.protocol, "http");
        assert_eq!(s.host, "localhost");
        assert_eq!(s.port, 9000);
        assert_eq!(s.channel, "dev");
        assert_eq!(s.poll_interval_seconds, 15);
        assert!(s.keep_windows_banners);
    }

    #[test]
    fn private_key_status_never_reads_contents() {
        let tmp = TempDir::new("keystatus");
        let key_path = tmp.path().join("id_ed25519");
        let mut s = RemoteNotificationSettings::default();
        s.private_key_path = key_path.to_string_lossy().into_owned();

        let (exists, _, _) = private_key_status(&s);
        assert!(!exists);

        fs::write(&key_path, "placeholder").unwrap();
        let (exists, expanded, msg) = private_key_status(&s);
        assert!(exists);
        assert_eq!(PathBuf::from(expanded), key_path);
        assert!(!msg.contains("placeholder"));
    }

    #[test]
    fn import_legacy_settings_file_respects_overwrite_and_rejects_pem() {
        let tmp = TempDir::new("legacy_import");
        let legacy_path = tmp.path().join("legacy_settings.json");
        fs::write(
            &legacy_path,
            r#"{
              "serverProtocol": "http",
              "serverHost": "127.0.0.1",
              "serverPort": 8081,
              "defaultChannel": "migrated",
              "pollIntervalSeconds": 20,
              "privateKeyPath": "/tmp/fake_key",
              "keepWindowsBanners": true
            }"#,
        )
        .unwrap();

        let target = SettingsStore::for_root(&tmp.path().join("target"));
        assert!(import_legacy_settings_file(&legacy_path, &target, false).unwrap());
        assert_eq!(target.load().channel, "migrated");

        // Update source and verify overwrite=false keeps existing target.
        fs::write(
            &legacy_path,
            r#"{
              "protocol": "https",
              "host": "updated.example.test",
              "port": 9443,
              "channel": "new-channel",
              "pollIntervalSeconds": 30,
              "privateKeyPath": "/tmp/fake_key"
            }"#,
        )
        .unwrap();
        assert!(!import_legacy_settings_file(&legacy_path, &target, false).unwrap());
        assert_eq!(target.load().channel, "migrated");

        assert!(import_legacy_settings_file(&legacy_path, &target, true).unwrap());
        assert_eq!(target.load().channel, "new-channel");

        // Reject PEM material masquerading as privateKeyPath.
        assert!(
            parse_legacy_settings_json(
                r#"{"privateKeyPath":"-----BEGIN OPENSSH PRIVATE KEY-----"}"#
            )
            .is_err()
        );
    }
}
