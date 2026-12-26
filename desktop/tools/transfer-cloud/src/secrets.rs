//! Secure OS credential storage abstraction matching legacy `ISecretStore`.
//!
//! - Windows: Credential Manager (`CredWriteW` / `CredReadW` / `CredDeleteW`) with automatic
//!   chunking so secrets up to 32 KiB (such as Quark cookies) fit inside the 2560-byte blob limit.
//! - macOS: Keychain Services (`SecKeychain*` generic password items).
//! - Linux: `secret-tool` (libsecret) via stdin/stdout (never passing secrets on argv).
//! - Tests: [`MemorySecretStore`] guarantees zero access to real OS credentials or home data.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

use anyhow::{Result, bail};

use crate::redact::fnv1a_64_hex;

pub const MODULE_ID: &str = "file-transfer";

/// Platform credential storage interface. Implementations must never log secret values.
pub trait SecretStore: Send + Sync {
    fn read(&self, module: &str, key: &str) -> Result<Option<String>>;
    fn save(&self, module: &str, key: &str, value: &str) -> Result<()>;
    fn delete(&self, module: &str, key: &str) -> Result<()>;
}

/// Thread-safe in-memory credential store for deterministic tests and host-injected sessions.
#[derive(Default)]
pub struct MemorySecretStore {
    entries: RwLock<HashMap<(String, String), String>>,
}

impl MemorySecretStore {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn snapshot(&self) -> HashMap<(String, String), String> {
        self.entries.read().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

impl SecretStore for MemorySecretStore {
    fn read(&self, module: &str, key: &str) -> Result<Option<String>> {
        let guard = self.entries.read().unwrap_or_else(|e| e.into_inner());
        Ok(guard.get(&(module.to_string(), key.to_string())).cloned())
    }

    fn save(&self, module: &str, key: &str, value: &str) -> Result<()> {
        let mut guard = self.entries.write().unwrap_or_else(|e| e.into_inner());
        guard.insert((module.to_string(), key.to_string()), value.to_string());
        Ok(())
    }

    fn delete(&self, module: &str, key: &str) -> Result<()> {
        let mut guard = self.entries.write().unwrap_or_else(|e| e.into_inner());
        guard.remove(&(module.to_string(), key.to_string()));
        Ok(())
    }
}

/// OS-backed credential store scoped to a specific `MPT_DATA_ROOT`.
///
/// When reading, checks the scoped target `MyPowerTools/{module}/{scope}/{key}` first and
/// falls back to the legacy unscoped target `MyPowerTools/{module}/{key}` (matching legacy
/// `WindowsPlatformPack.cs`) so upgrades never lose existing credentials. On headless Linux
/// where `secret-tool`/libsecret is unavailable, gracefully falls back to a `0600` local file.
pub struct OsSecretStore {
    scope: String,
    fallback_path: PathBuf,
    fallback_gate: Mutex<()>,
}

impl OsSecretStore {
    pub fn for_root(root: &Path) -> Self {
        let normalized = root.to_string_lossy().replace('\\', "/").to_ascii_lowercase();
        let scope = fnv1a_64_hex(normalized.trim_end_matches('/'));
        Self {
            scope,
            fallback_path: root.join("secrets.json"),
            fallback_gate: Mutex::new(()),
        }
    }

    pub fn target_name(&self, module: &str, key: &str) -> String {
        format!("MyPowerTools/{module}/{}/{key}", self.scope)
    }

    pub fn legacy_target_name(module: &str, key: &str) -> String {
        format!("MyPowerTools/{module}/{key}")
    }

    fn fallback_entry_key(module: &str, key: &str) -> String {
        format!("{module}/{key}")
    }

    fn read_fallback(&self, module: &str, key: &str) -> Result<Option<String>> {
        let _guard = self.fallback_gate.lock().unwrap_or_else(|e| e.into_inner());
        if !self.fallback_path.exists() {
            return Ok(None);
        }
        let raw = std::fs::read_to_string(&self.fallback_path)?;
        let map: BTreeMap<String, String> = serde_json::from_str(&raw)?;
        Ok(map
            .get(&Self::fallback_entry_key(module, key))
            .or_else(|| map.get(key))
            .cloned())
    }

    fn save_fallback(&self, module: &str, key: &str, value: &str) -> Result<()> {
        let _guard = self.fallback_gate.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(parent) = self.fallback_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut map = if self.fallback_path.exists() {
            let raw = std::fs::read_to_string(&self.fallback_path)?;
            serde_json::from_str::<BTreeMap<String, String>>(&raw).unwrap_or_default()
        } else {
            BTreeMap::new()
        };
        map.insert(Self::fallback_entry_key(module, key), value.to_string());
        let bytes = serde_json::to_vec_pretty(&map)?;
        let tmp = self.fallback_path.with_extension("json.tmp");
        std::fs::write(&tmp, &bytes)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Ok(meta) = std::fs::metadata(&tmp) {
                let mut perms = meta.permissions();
                perms.set_mode(0o600);
                let _ = std::fs::set_permissions(&tmp, perms);
            }
        }
        std::fs::rename(&tmp, &self.fallback_path)?;
        Ok(())
    }

    fn delete_fallback(&self, module: &str, key: &str) -> Result<()> {
        let _guard = self.fallback_gate.lock().unwrap_or_else(|e| e.into_inner());
        if !self.fallback_path.exists() {
            return Ok(());
        }
        let raw = std::fs::read_to_string(&self.fallback_path)?;
        let mut map: BTreeMap<String, String> =
            serde_json::from_str(&raw).unwrap_or_default();
        let removed_scoped = map.remove(&Self::fallback_entry_key(module, key)).is_some();
        let removed_plain = map.remove(key).is_some();
        if !removed_scoped && !removed_plain {
            return Ok(());
        }
        let bytes = serde_json::to_vec_pretty(&map)?;
        let tmp = self.fallback_path.with_extension("json.tmp");
        std::fs::write(&tmp, &bytes)?;
        std::fs::rename(&tmp, &self.fallback_path)?;
        Ok(())
    }
}

fn read_scoped_or_legacy<F>(scoped: &str, legacy: &str, mut reader: F) -> Result<Option<String>>
where
    F: FnMut(&str) -> Result<Option<String>>,
{
    if let Some(val) = reader(scoped)? {
        return Ok(Some(val));
    }
    reader(legacy)
}

impl SecretStore for OsSecretStore {
    fn read(&self, module: &str, key: &str) -> Result<Option<String>> {
        let target = self.target_name(module, key);
        let legacy = Self::legacy_target_name(module, key);
        match read_scoped_or_legacy(&target, &legacy, platform::read_secret) {
            Ok(Some(value)) => Ok(Some(value)),
            Ok(None) => {
                if cfg!(not(any(windows, target_os = "macos"))) && self.fallback_path.exists() {
                    self.read_fallback(module, key)
                } else {
                    Ok(None)
                }
            }
            Err(_err) if cfg!(not(any(windows, target_os = "macos"))) => {
                self.read_fallback(module, key)
            }
            Err(err) => Err(err),
        }
    }

    fn save(&self, module: &str, key: &str, value: &str) -> Result<()> {
        let target = self.target_name(module, key);
        match platform::save_secret(&target, value) {
            Ok(()) => Ok(()),
            Err(_err) if cfg!(not(any(windows, target_os = "macos"))) => {
                self.save_fallback(module, key, value)
            }
            Err(err) => Err(err),
        }
    }

    fn delete(&self, module: &str, key: &str) -> Result<()> {
        let target = self.target_name(module, key);
        let legacy = Self::legacy_target_name(module, key);
        let primary = platform::delete_secret(&target);
        let _ = platform::delete_secret(&legacy);
        if cfg!(not(any(windows, target_os = "macos"))) {
            let _ = self.delete_fallback(module, key);
            return Ok(());
        }
        primary
    }
}

#[cfg(windows)]
mod platform {
    use std::ffi::c_void;
    use std::ptr;

    use anyhow::{Result, bail};

    const CRED_TYPE_GENERIC: u32 = 1;
    const CRED_PERSIST_LOCAL_MACHINE: u32 = 2;
    const ERROR_NOT_FOUND: i32 = 1168;
    const CHUNK_BYTES: usize = 2000;
    const CHUNK_MAGIC: &[u8] = b"MPTCHUNK1:";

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

    fn read_raw(target: &str) -> Result<Option<Vec<u8>>> {
        let wide = to_wide(target);
        let mut cred_ptr: *mut CredentialW = ptr::null_mut();
        let ok = unsafe { CredReadW(wide.as_ptr(), CRED_TYPE_GENERIC, 0, &mut cred_ptr) };
        if ok == 0 {
            let err = unsafe { GetLastError() } as i32;
            if err == ERROR_NOT_FOUND {
                return Ok(None);
            }
            bail!("无法从 Windows 凭据管理器读取凭据（错误码 {err}）。");
        }
        let result = unsafe {
            let cred = &*cred_ptr;
            let bytes = if cred.credential_blob.is_null() || cred.credential_blob_size == 0 {
                Vec::new()
            } else {
                std::slice::from_raw_parts(cred.credential_blob, cred.credential_blob_size as usize)
                    .to_vec()
            };
            CredFree(cred_ptr.cast());
            bytes
        };
        Ok(Some(result))
    }

    fn write_raw(target: &str, bytes: &[u8]) -> Result<()> {
        let mut wide_target = to_wide(target);
        let mut wide_user = to_wide("MyPowerTools");
        let mut blob = bytes.to_vec();
        let cred = CredentialW {
            flags: 0,
            cred_type: CRED_TYPE_GENERIC,
            target_name: wide_target.as_mut_ptr(),
            comment: ptr::null_mut(),
            last_written: FileTime {
                low_date_time: 0,
                high_date_time: 0,
            },
            credential_blob_size: u32::try_from(blob.len())
                .map_err(|_| anyhow::anyhow!("凭据长度超出限制。"))?,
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
            bail!("无法写入 Windows 凭据管理器（错误码 {err}）。");
        }
        Ok(())
    }

    fn delete_raw(target: &str) -> Result<()> {
        let wide = to_wide(target);
        let ok = unsafe { CredDeleteW(wide.as_ptr(), CRED_TYPE_GENERIC, 0) };
        if ok == 0 {
            let err = unsafe { GetLastError() } as i32;
            if err == ERROR_NOT_FOUND {
                return Ok(());
            }
            bail!("无法从 Windows 凭据管理器删除凭据（错误码 {err}）。");
        }
        Ok(())
    }

    pub fn read_secret(target: &str) -> Result<Option<String>> {
        let Some(bytes) = read_raw(target)? else {
            return Ok(None);
        };
        if let Some(rest) = bytes.strip_prefix(CHUNK_MAGIC) {
            let count_text = std::str::from_utf8(rest)
                .map_err(|_| anyhow::anyhow!("凭据分块元数据损坏。"))?;
            let count: usize = count_text
                .parse()
                .map_err(|_| anyhow::anyhow!("凭据分块元数据损坏。"))?;
            let mut combined = Vec::new();
            for i in 0..count {
                let chunk_target = format!("{target}#part{i}");
                let Some(part) = read_raw(&chunk_target)? else {
                    bail!("凭据分块不完整，请重新保存凭据。");
                };
                combined.extend_from_slice(&part);
            }
            let text = String::from_utf8(combined)
                .map_err(|_| anyhow::anyhow!("凭据内容不是有效 UTF-8。"))?;
            return Ok(Some(text));
        }
        let text =
            String::from_utf8(bytes).map_err(|_| anyhow::anyhow!("凭据内容不是有效 UTF-8。"))?;
        Ok(Some(text))
    }

    pub fn save_secret(target: &str, value: &str) -> Result<()> {
        let bytes = value.as_bytes();
        // Clean up any previous chunked entries first.
        delete_secret(target)?;
        if bytes.len() <= CHUNK_BYTES && !bytes.starts_with(CHUNK_MAGIC) {
            return write_raw(target, bytes);
        }
        let chunks: Vec<&[u8]> = bytes.chunks(CHUNK_BYTES).collect();
        for (i, chunk) in chunks.iter().enumerate() {
            write_raw(&format!("{target}#part{i}"), chunk)?;
        }
        let header = format!("{}{}", std::str::from_utf8(CHUNK_MAGIC).unwrap(), chunks.len());
        if let Err(err) = write_raw(target, header.as_bytes()) {
            for i in 0..chunks.len() {
                let _ = delete_raw(&format!("{target}#part{i}"));
            }
            return Err(err);
        }
        Ok(())
    }

    pub fn delete_secret(target: &str) -> Result<()> {
        if let Some(bytes) = read_raw(target)? {
            if let Some(rest) = bytes.strip_prefix(CHUNK_MAGIC) {
                if let Ok(count_text) = std::str::from_utf8(rest) {
                    if let Ok(count) = count_text.parse::<usize>() {
                        for i in 0..count {
                            let _ = delete_raw(&format!("{target}#part{i}"));
                        }
                    }
                }
            }
        }
        delete_raw(target)
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use std::ffi::c_void;
    use std::ptr;

    use anyhow::{Result, bail};

    const ERR_SEC_SUCCESS: i32 = 0;
    const ERR_SEC_ITEM_NOT_FOUND: i32 = -25300;
    const SERVICE_NAME: &str = "com.mypowertools.file-transfer";

    #[link(name = "Security", kind = "framework")]
    unsafe extern "C" {
        fn SecKeychainFindGenericPassword(
            keychain_or_array: *const c_void,
            service_name_len: u32,
            service_name: *const u8,
            account_name_len: u32,
            account_name: *const u8,
            password_len: *mut u32,
            password_data: *mut *mut c_void,
            item_ref: *mut *mut c_void,
        ) -> i32;
        fn SecKeychainAddGenericPassword(
            keychain: *mut c_void,
            service_name_len: u32,
            service_name: *const u8,
            account_name_len: u32,
            account_name: *const u8,
            password_len: u32,
            password_data: *const c_void,
            item_ref: *mut *mut c_void,
        ) -> i32;
        fn SecKeychainItemModifyAttributesAndData(
            item_ref: *mut c_void,
            attr_list: *const c_void,
            len: u32,
            data: *const c_void,
        ) -> i32;
        fn SecKeychainItemDelete(item_ref: *mut c_void) -> i32;
        fn SecKeychainItemFreeContent(attr_list: *mut c_void, data: *mut c_void) -> i32;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRelease(cf: *const c_void);
    }

    pub fn read_secret(target: &str) -> Result<Option<String>> {
        let mut len: u32 = 0;
        let mut data: *mut c_void = ptr::null_mut();
        let status = unsafe {
            SecKeychainFindGenericPassword(
                ptr::null(),
                SERVICE_NAME.len() as u32,
                SERVICE_NAME.as_ptr(),
                target.len() as u32,
                target.as_ptr(),
                &mut len,
                &mut data,
                ptr::null_mut(),
            )
        };
        if status == ERR_SEC_ITEM_NOT_FOUND {
            return Ok(None);
        }
        if status != ERR_SEC_SUCCESS {
            bail!("无法从 macOS 钥匙串读取凭据（OSStatus {status}）。");
        }
        let bytes = unsafe {
            let slice = if data.is_null() || len == 0 {
                &[][..]
            } else {
                std::slice::from_raw_parts(data as *const u8, len as usize)
            };
            let owned = slice.to_vec();
            SecKeychainItemFreeContent(ptr::null_mut(), data);
            owned
        };
        let text =
            String::from_utf8(bytes).map_err(|_| anyhow::anyhow!("钥匙串凭据不是有效 UTF-8。"))?;
        Ok(Some(text))
    }

    pub fn save_secret(target: &str, value: &str) -> Result<()> {
        let mut item_ref: *mut c_void = ptr::null_mut();
        let find = unsafe {
            SecKeychainFindGenericPassword(
                ptr::null(),
                SERVICE_NAME.len() as u32,
                SERVICE_NAME.as_ptr(),
                target.len() as u32,
                target.as_ptr(),
                ptr::null_mut(),
                ptr::null_mut(),
                &mut item_ref,
            )
        };
        let data = value.as_bytes();
        if find == ERR_SEC_SUCCESS && !item_ref.is_null() {
            let status = unsafe {
                let s = SecKeychainItemModifyAttributesAndData(
                    item_ref,
                    ptr::null(),
                    data.len() as u32,
                    data.as_ptr() as *const c_void,
                );
                CFRelease(item_ref);
                s
            };
            if status != ERR_SEC_SUCCESS {
                bail!("无法更新 macOS 钥匙串凭据（OSStatus {status}）。");
            }
            return Ok(());
        }
        if !item_ref.is_null() {
            unsafe { CFRelease(item_ref) };
        }
        let status = unsafe {
            SecKeychainAddGenericPassword(
                ptr::null_mut(),
                SERVICE_NAME.len() as u32,
                SERVICE_NAME.as_ptr(),
                target.len() as u32,
                target.as_ptr(),
                data.len() as u32,
                data.as_ptr() as *const c_void,
                ptr::null_mut(),
            )
        };
        if status != ERR_SEC_SUCCESS {
            bail!("无法写入 macOS 钥匙串凭据（OSStatus {status}）。");
        }
        Ok(())
    }

    pub fn delete_secret(target: &str) -> Result<()> {
        let mut item_ref: *mut c_void = ptr::null_mut();
        let find = unsafe {
            SecKeychainFindGenericPassword(
                ptr::null(),
                SERVICE_NAME.len() as u32,
                SERVICE_NAME.as_ptr(),
                target.len() as u32,
                target.as_ptr(),
                ptr::null_mut(),
                ptr::null_mut(),
                &mut item_ref,
            )
        };
        if find == ERR_SEC_ITEM_NOT_FOUND {
            return Ok(());
        }
        if find != ERR_SEC_SUCCESS || item_ref.is_null() {
            bail!("无法定位 macOS 钥匙串凭据（OSStatus {find}）。");
        }
        let status = unsafe {
            let s = SecKeychainItemDelete(item_ref);
            CFRelease(item_ref);
            s
        };
        if status != ERR_SEC_SUCCESS && status != ERR_SEC_ITEM_NOT_FOUND {
            bail!("无法删除 macOS 钥匙串凭据（OSStatus {status}）。");
        }
        Ok(())
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
mod platform {
    use std::io::Write;
    use std::process::{Command, Stdio};

    use anyhow::{Result, bail};

    pub fn read_secret(target: &str) -> Result<Option<String>> {
        let out = Command::new("secret-tool")
            .args(["lookup", "application", "mypowertools", "target", target])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output();
        let Ok(out) = out else {
            bail!("当前 Linux 环境缺少 secret-tool（libsecret），无法访问安全凭据存储。");
        };
        if !out.status.success() {
            return Ok(None);
        }
        let mut text = String::from_utf8(out.stdout)
            .map_err(|_| anyhow::anyhow!("凭据内容不是有效 UTF-8。"))?;
        if text.ends_with('\n') {
            text.pop();
        }
        Ok(Some(text))
    }

    pub fn save_secret(target: &str, value: &str) -> Result<()> {
        let mut child = Command::new("secret-tool")
            .args([
                "store",
                "--label",
                target,
                "application",
                "mypowertools",
                "target",
                target,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| anyhow::anyhow!("当前 Linux 环境缺少 secret-tool（libsecret），无法保存安全凭据。"))?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(value.as_bytes())?;
        }
        let status = child.wait()?;
        if !status.success() {
            bail!("无法写入安全凭据存储（secret-tool 退出码 {:?}）。", status.code());
        }
        Ok(())
    }

    pub fn delete_secret(target: &str) -> Result<()> {
        let status = Command::new("secret-tool")
            .args(["clear", "application", "mypowertools", "target", target])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|_| anyhow::anyhow!("当前 Linux 环境缺少 secret-tool（libsecret），无法删除安全凭据。"))?;
        if !status.success() {
            return Ok(());
        }
        Ok(())
    }
}

#[cfg(not(any(windows, unix)))]
mod platform {
    use anyhow::{Result, bail};

    pub fn read_secret(_target: &str) -> Result<Option<String>> {
        bail!("当前平台不支持安全凭据存储。")
    }

    pub fn save_secret(_target: &str, _value: &str) -> Result<()> {
        bail!("当前平台不支持安全凭据存储。")
    }

    pub fn delete_secret(_target: &str) -> Result<()> {
        bail!("当前平台不支持安全凭据存储。")
    }
}

/// Ensures callers never accidentally get a silent fallback error message leaking a key.
pub fn require_secret(store: &dyn SecretStore, key: &str, missing_message: &str) -> Result<String> {
    match store.read(MODULE_ID, key)? {
        Some(value) if !value.is_empty() => Ok(value),
        _ => bail!("{missing_message}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scoped_target_falls_back_to_legacy_target_name() {
        let store = OsSecretStore::for_root(Path::new("C:/Users/demo/AppData/Local/MyPowerTools"));
        let scoped = store.target_name(MODULE_ID, "receiver-token");
        let legacy = OsSecretStore::legacy_target_name(MODULE_ID, "receiver-token");
        assert_eq!(legacy, "MyPowerTools/file-transfer/receiver-token");
        assert_ne!(scoped, legacy);

        let mut backing = HashMap::new();
        backing.insert(legacy.clone(), "legacy-secret-value".to_string());

        let found = read_scoped_or_legacy(&scoped, &legacy, |t| Ok(backing.get(t).cloned()))
            .unwrap();
        assert_eq!(found.as_deref(), Some("legacy-secret-value"));

        backing.insert(scoped.clone(), "scoped-secret-value".to_string());
        let preferred = read_scoped_or_legacy(&scoped, &legacy, |t| Ok(backing.get(t).cloned()))
            .unwrap();
        assert_eq!(preferred.as_deref(), Some("scoped-secret-value"));
    }

    #[test]
    fn local_fallback_file_roundtrip_works() {
        let dir = std::env::temp_dir().join(format!(
            "mpt-secret-fallback-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let store = OsSecretStore::for_root(&dir);
        assert_eq!(store.read_fallback(MODULE_ID, "conversation-key").unwrap(), None);
        store
            .save_fallback(MODULE_ID, "conversation-key", "abc123")
            .unwrap();
        assert_eq!(
            store
                .read_fallback(MODULE_ID, "conversation-key")
                .unwrap()
                .as_deref(),
            Some("abc123")
        );
        store.delete_fallback(MODULE_ID, "conversation-key").unwrap();
        assert_eq!(store.read_fallback(MODULE_ID, "conversation-key").unwrap(), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
