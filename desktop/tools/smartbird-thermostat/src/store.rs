//! Atomic file persistence for facade settings, runtime settings, notification config,
//! isolated root-scoped secrets, rotating module logs, and service log tail reading.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

use chrono::Utc;
use serde_json::{Value, json};

use crate::common::MODULE_ID;
use crate::model::{
    AMAP_SECRET_NAME, FacadeSettings, Layout, RuntimeSettings, SMTP_SECRET_NAME,
    check_raw_runtime_settings_json, validate_runtime_settings,
};
use crate::redaction::{redact_path, redact_sensitive};

const MAX_LOG_BYTES: u64 = 4 * 1024 * 1024;
const MAX_TAIL_READ_BYTES: u64 = 256 * 1024;

#[derive(Debug, Clone, Copy, Default)]
pub struct SecretPresence {
    pub has_amap_key: bool,
    pub has_smtp_password: bool,
}

#[derive(Debug, Clone)]
pub struct RuntimeSettingsState {
    pub settings: RuntimeSettings,
    pub secrets: SecretPresence,
    pub settings_path: String,
    pub notification_config_path: String,
}

pub fn ensure_facade_defaults(layout: &Layout) -> std::io::Result<()> {
    layout.ensure_module_dirs()?;
    if !layout.facade_settings_path.exists() {
        save_facade_settings(layout, &FacadeSettings::default())?;
    }
    Ok(())
}

pub fn load_facade_settings(layout: &Layout) -> FacadeSettings {
    let Ok(text) = fs::read_to_string(&layout.facade_settings_path) else {
        return FacadeSettings::default();
    };
    serde_json::from_str::<FacadeSettings>(&text)
        .unwrap_or_default()
        .normalize()
}

pub fn save_facade_settings(layout: &Layout, settings: &FacadeSettings) -> std::io::Result<()> {
    let json = serde_json::to_vec_pretty(settings)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    write_atomic(&layout.facade_settings_path, &json, false)
}

pub fn load_runtime_settings_state(layout: &Layout) -> anyhow::Result<RuntimeSettingsState> {
    let settings = if layout.runtime_settings_path.is_file() {
        let text = fs::read_to_string(&layout.runtime_settings_path)?;
        let raw: Value = serde_json::from_str(&text)
            .map_err(|e| anyhow::anyhow!("无法解析 SmartBird 配置文件: {e}"))?;
        check_raw_runtime_settings_json(&raw).map_err(|m| anyhow::anyhow!("{m}"))?;
        serde_json::from_value::<RuntimeSettings>(raw)
            .map_err(|e| anyhow::anyhow!("SmartBird 配置字段无效: {e}"))?
    } else {
        RuntimeSettings::default()
    };

    let secrets = SecretPresence {
        has_amap_key: read_secret(layout, AMAP_SECRET_NAME).is_some(),
        has_smtp_password: read_secret(layout, SMTP_SECRET_NAME).is_some(),
    };

    Ok(RuntimeSettingsState {
        settings,
        secrets,
        settings_path: layout.runtime_settings_path.to_string_lossy().into_owned(),
        notification_config_path: layout
            .notification_config_path
            .to_string_lossy()
            .into_owned(),
    })
}

/// Validates and atomically persists `SmartBird/settings.json` and
/// `SmartBird/notification_config.json` (with `"password": ""`).
///
/// Optional secret updates: `Some("")` deletes, `Some(non_empty)` stores in the
/// root-scoped secret store (`0o600` on Unix), `None` leaves existing value intact.
pub fn save_runtime_settings(
    layout: &Layout,
    settings: &RuntimeSettings,
    amap_key: Option<&str>,
    smtp_password: Option<&str>,
) -> anyhow::Result<RuntimeSettingsState> {
    validate_runtime_settings(settings).map_err(|m| anyhow::anyhow!("{m}"))?;
    fs::create_dir_all(&layout.runtime_dir)?;

    let settings_bytes = serde_json::to_vec_pretty(settings)?;
    write_atomic(&layout.runtime_settings_path, &settings_bytes, false)?;

    let notification_bytes = serde_json::to_vec_pretty(&settings.to_notification_config_json())?;
    write_atomic(
        &layout.notification_config_path,
        &notification_bytes,
        false,
    )?;

    if amap_key.is_some() || smtp_password.is_some() {
        layout.ensure_module_dirs()?;
        save_or_delete_secret(layout, AMAP_SECRET_NAME, amap_key)?;
        save_or_delete_secret(layout, SMTP_SECRET_NAME, smtp_password)?;
    }

    load_runtime_settings_state(layout)
}

/// Returns the Windows Credential Manager target name matching
/// `SmartBirdThermostatSettingsService.cs` (`MyPowerTools/smartbird-thermostat/{name}`).
pub fn credential_target_name(name: &str) -> String {
    format!("MyPowerTools/{MODULE_ID}/{name}")
}

pub fn read_secret(layout: &Layout, name: &str) -> Option<String> {
    #[cfg(all(windows, not(test)))]
    {
        let target = credential_target_name(name);
        if let Ok(Some(value)) = win_cred::read_secret(&target)
            && !value.is_empty()
        {
            return Some(value);
        }
    }
    load_secret_map(layout)
        .remove(name)
        .filter(|v| !v.is_empty())
}

fn save_or_delete_secret(
    layout: &Layout,
    name: &str,
    value: Option<&str>,
) -> anyhow::Result<()> {
    let Some(val) = value else {
        return Ok(());
    };

    #[cfg(all(windows, not(test)))]
    {
        let target = credential_target_name(name);
        let win_result = if val.is_empty() {
            win_cred::delete_secret(&target)
        } else {
            win_cred::save_secret(&target, val)
        };
        if win_result.is_ok() {
            // Clear any stale fallback copy when Credential Manager succeeded.
            let mut map = load_secret_map(layout);
            if map.remove(name).is_some() {
                let _ = save_secret_map(layout, &map);
            }
            return Ok(());
        }
    }

    let mut map = load_secret_map(layout);
    apply_secret_patch(&mut map, name, Some(val));
    save_secret_map(layout, &map)?;
    Ok(())
}

pub fn append_module_log(layout: &Layout, log_lock: &std::sync::Mutex<()>, message: &str) {
    let _guard = log_lock.lock().unwrap_or_else(|e| e.into_inner());
    let _ = layout.ensure_module_dirs();
    let log_path = layout.log_dir.join("smartbird-thermostat.log");
    if let Ok(meta) = fs::metadata(&log_path)
        && meta.len() >= MAX_LOG_BYTES
    {
        let backup = layout.log_dir.join("smartbird-thermostat.log.1");
        let _ = fs::rename(&log_path, &backup);
    }
    let line = format!("{} {}\n", Utc::now().to_rfc3339(), redact_sensitive(message));
    if let Ok(mut file) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
    {
        let _ = file.write_all(line.as_bytes());
    }
}

pub fn build_logs_summary(layout: &Layout, facade: &FacadeSettings) -> Value {
    let mut files = Vec::new();
    if let Ok(entries) = fs::read_dir(&layout.log_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file()
                && path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("log"))
                && let Ok(meta) = entry.metadata()
            {
                let updated_at = meta
                    .modified()
                    .ok()
                    .map(|t| chrono::DateTime::<Utc>::from(t).to_rfc3339());
                files.push(json!({
                    "name": entry.file_name().to_string_lossy(),
                    "length": meta.len(),
                    "updatedAt": updated_at
                }));
            }
        }
    }
    files.sort_by(|a, b| {
        a.get("name")
            .and_then(Value::as_str)
            .cmp(&b.get("name").and_then(Value::as_str))
    });

    let service_log_path = layout.resolve_service_log_path(&facade.service_log_path);
    let service_meta = fs::metadata(&service_log_path).ok().filter(|m| m.is_file());
    let exists = service_meta.is_some();
    let length = service_meta.as_ref().map_or(0, |m| m.len());
    let updated_at = service_meta
        .as_ref()
        .and_then(|m| m.modified().ok())
        .map(|t| chrono::DateTime::<Utc>::from(t).to_rfc3339());
    let tail = if exists {
        read_log_tail(&service_log_path, 40)
    } else {
        String::new()
    };

    let has_logs = exists || !files.is_empty();
    let module_log_path = layout.log_dir.join("smartbird-thermostat.log");
    let module_tail = if module_log_path.is_file() {
        read_log_tail(&module_log_path, 40)
    } else {
        String::new()
    };

    json!({
        "moduleId": crate::common::MODULE_ID,
        "logDirectory": redact_path(&layout.log_dir.to_string_lossy()),
        "fileCount": files.len(),
        "files": files,
        "moduleLogTail": module_tail,
        "sourceServiceLog": {
            "path": redact_path(&service_log_path.to_string_lossy()),
            "exists": exists,
            "length": length,
            "updatedAt": updated_at,
            "tail": tail
        },
        "state": if has_logs { "ready" } else { "degraded" },
        "nextAction": if has_logs {
            ""
        } else {
            "启动 SmartBirdThermostat 计划任务以生成原始服务日志。"
        }
    })
}

pub fn read_log_tail(path: &Path, line_count: usize) -> String {
    let Ok(mut file) = File::open(path) else {
        return "Unable to read service log.".to_string();
    };
    let len = match file.metadata() {
        Ok(m) => m.len(),
        Err(e) => return format!("Unable to read service log: {}", redact_sensitive(&e.to_string())),
    };
    let start = len.saturating_sub(MAX_TAIL_READ_BYTES);
    if file.seek(SeekFrom::Start(start)).is_err() {
        return "Unable to seek service log.".to_string();
    }
    let mut buf = Vec::new();
    if let Err(e) = file.read_to_end(&mut buf) {
        return format!("Unable to read service log: {}", redact_sensitive(&e.to_string()));
    }
    let text = String::from_utf8_lossy(&buf);
    let mut lines: Vec<&str> = text.lines().collect();
    if start > 0 && !lines.is_empty() {
        lines.remove(0);
    }
    let keep = line_count.max(1);
    let begin = lines.len().saturating_sub(keep);
    redact_sensitive(&lines[begin..].join("\n"))
}

fn load_secret_map(layout: &Layout) -> BTreeMap<String, String> {
    let Ok(text) = fs::read_to_string(&layout.secrets_path) else {
        return BTreeMap::new();
    };
    serde_json::from_str::<BTreeMap<String, String>>(&text).unwrap_or_default()
}

fn save_secret_map(layout: &Layout, map: &BTreeMap<String, String>) -> std::io::Result<()> {
    let bytes = serde_json::to_vec(map)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    write_atomic(&layout.secrets_path, &bytes, true)
}

fn apply_secret_patch(map: &mut BTreeMap<String, String>, name: &str, value: Option<&str>) {
    match value {
        Some("") => {
            map.remove(name);
        }
        Some(v) => {
            map.insert(name.to_string(), v.to_string());
        }
        None => {}
    }
}

fn write_atomic(path: &Path, bytes: &[u8], restricted: bool) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!(
        "{}.tmp",
        path.extension()
            .and_then(|e| e.to_str())
            .unwrap_or("json")
    ));
    let mut file = File::create(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);

    #[cfg(unix)]
    if restricted {
        use std::os::unix::fs::PermissionsExt;
        let perms = fs::Permissions::from_mode(0o600);
        let _ = fs::set_permissions(&tmp, perms);
    }
    #[cfg(not(unix))]
    let _ = restricted;

    fs::rename(&tmp, path)
}

#[cfg(windows)]
#[cfg_attr(test, allow(dead_code))]
mod win_cred {
    use std::ffi::c_void;
    use std::ptr;

    use anyhow::{Result, bail};

    const CRED_TYPE_GENERIC: u32 = 1;
    const CRED_PERSIST_LOCAL_MACHINE: u32 = 2;
    const ERROR_NOT_FOUND: i32 = 1168;

    #[repr(C)]
    struct FileTime {
        low_date_time: u32,
        high_date_time: u32,
    }

    #[repr(C)]
    struct CredentialW {
        flags: u32,
        cred_type: u32,
        target_name: *mut u16,
        comment: *mut u16,
        last_written: FileTime,
        credential_blob_size: u32,
        credential_blob: *mut u8,
        persist: u32,
        attribute_count: u32,
        attributes: *mut c_void,
        target_alias: *mut u16,
        user_name: *mut u16,
    }

    #[link(name = "advapi32")]
    unsafe extern "C" {
        fn CredWriteW(credential: *const CredentialW, flags: u32) -> i32;
        fn CredReadW(
            target_name: *const u16,
            cred_type: u32,
            flags: u32,
            credential: *mut *mut CredentialW,
        ) -> i32;
        fn CredDeleteW(target_name: *const u16, cred_type: u32, flags: u32) -> i32;
        fn CredFree(buffer: *mut c_void);
    }

    #[link(name = "kernel32")]
    unsafe extern "C" {
        fn GetLastError() -> u32;
    }

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn read_secret(target: &str) -> Result<Option<String>> {
        let wide = to_wide(target);
        let mut cred_ptr: *mut CredentialW = ptr::null_mut();
        let ok = unsafe { CredReadW(wide.as_ptr(), CRED_TYPE_GENERIC, 0, &mut cred_ptr) };
        if ok == 0 {
            let err = unsafe { GetLastError() } as i32;
            if err == ERROR_NOT_FOUND {
                return Ok(None);
            }
            bail!("CredReadW failed with Win32 error {err}");
        }
        let bytes = unsafe {
            let cred = &*cred_ptr;
            let data = if cred.credential_blob.is_null() || cred.credential_blob_size == 0 {
                Vec::new()
            } else {
                std::slice::from_raw_parts(cred.credential_blob, cred.credential_blob_size as usize)
                    .to_vec()
            };
            CredFree(cred_ptr.cast());
            data
        };
        let text = String::from_utf8(bytes)?;
        Ok(Some(text))
    }

    pub fn save_secret(target: &str, value: &str) -> Result<()> {
        let mut wide_target = to_wide(target);
        let mut wide_user = to_wide("MyPowerTools");
        let mut blob = value.as_bytes().to_vec();
        let cred = CredentialW {
            flags: 0,
            cred_type: CRED_TYPE_GENERIC,
            target_name: wide_target.as_mut_ptr(),
            comment: ptr::null_mut(),
            last_written: FileTime {
                low_date_time: 0,
                high_date_time: 0,
            },
            credential_blob_size: u32::try_from(blob.len())?,
            credential_blob: if blob.is_empty() {
                ptr::null_mut()
            } else {
                blob.as_mut_ptr()
            },
            persist: CRED_PERSIST_LOCAL_MACHINE,
            attribute_count: 0,
            attributes: ptr::null_mut(),
            target_alias: ptr::null_mut(),
            user_name: wide_user.as_mut_ptr(),
        };
        let ok = unsafe { CredWriteW(&cred, 0) };
        if ok == 0 {
            let err = unsafe { GetLastError() };
            bail!("CredWriteW failed with Win32 error {err}");
        }
        Ok(())
    }

    pub fn delete_secret(target: &str) -> Result<()> {
        let wide = to_wide(target);
        let ok = unsafe { CredDeleteW(wide.as_ptr(), CRED_TYPE_GENERIC, 0) };
        if ok == 0 {
            let err = unsafe { GetLastError() } as i32;
            if err == ERROR_NOT_FOUND {
                return Ok(());
            }
            bail!("CredDeleteW failed with Win32 error {err}");
        }
        Ok(())
    }
}
