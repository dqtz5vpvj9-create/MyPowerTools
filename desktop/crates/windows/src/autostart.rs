//! Per-user Windows autostart registration (`HKCU\Software\Microsoft\Windows\CurrentVersion\Run`).
//!
//! Matches `WindowsAutostartService` in `src/MyPowerTools.Platform.Windows/WindowsPlatformPack.cs`
//! and command-line quoting rules in `scripts/configure-user-services.ps1`.

use std::path::Path;

use crate::error::PlatformError;
use crate::wide::has_interior_nul;

/// Registry subkey under `HKEY_CURRENT_USER` holding per-user logon commands.
pub const RUN_KEY_PATH: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

/// State of an autostart entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutostartState {
    Enabled,
    Disabled,
    Invalid,
}

/// Snapshot returned by [`get_autostart`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutostartStatus {
    pub id: String,
    pub state: AutostartState,
    pub detail: String,
}

/// Validates an HKCU Run registry value name (matches `WindowsAutostartService.ValidateId`).
pub fn validate_autostart_id(id: &str) -> Result<(), PlatformError> {
    if id.trim().is_empty() {
        return Err(PlatformError::Validation(
            "Autostart id is required.".to_owned(),
        ));
    }
    if has_interior_nul(id)
        || id
            .chars()
            .any(|ch| matches!(ch, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|'))
    {
        return Err(PlatformError::Validation(
            "Autostart id contains characters that are invalid for a Windows Run value name."
                .to_owned(),
        ));
    }
    Ok(())
}

/// Validates an autostart command line string.
pub fn validate_autostart_command(command: &str) -> Result<(), PlatformError> {
    if command.trim().is_empty() {
        return Err(PlatformError::Validation(
            "Autostart command is required.".to_owned(),
        ));
    }
    if has_interior_nul(command) {
        return Err(PlatformError::Validation(
            "Autostart command must not contain NUL characters.".to_owned(),
        ));
    }
    Ok(())
}

/// Quotes one argument using the Windows `CommandLineToArgvW` convention.
///
/// Mirrors `ConvertTo-WindowsCommandLineArgument` in `scripts/configure-user-services.ps1`.
pub fn quote_windows_command_arg(value: &str) -> String {
    if !value.is_empty() && !value.chars().any(|ch| ch.is_whitespace() || ch == '"') {
        return value.to_owned();
    }

    quote_path_arg(value)
}

/// Always quote a path in a Windows protocol registration, even without spaces.
pub(crate) fn quote_path_arg(value:&str)->String{
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in value.chars() {
        if ch == '\\' {
            backslashes += 1;
            continue;
        }
        if ch == '"' {
            for _ in 0..(backslashes * 2 + 1) {
                out.push('\\');
            }
            out.push('"');
            backslashes = 0;
            continue;
        }
        for _ in 0..backslashes {
            out.push('\\');
        }
        backslashes = 0;
        out.push(ch);
    }
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

/// Builds a quoted Windows Run command line from an executable path and arguments.
pub fn build_autostart_command(executable: &Path, args: &[&str]) -> Result<String, PlatformError> {
    let exe_str = executable.to_str().ok_or_else(|| {
        PlatformError::Validation("Autostart executable path contains non-UTF-8 characters.".to_owned())
    })?;
    if exe_str.trim().is_empty() || has_interior_nul(exe_str) {
        return Err(PlatformError::Validation(
            "Autostart executable path is invalid.".to_owned(),
        ));
    }

    let mut parts = Vec::with_capacity(1 + args.len());
    parts.push(quote_windows_command_arg(exe_str));
    for arg in args {
        if has_interior_nul(arg) {
            return Err(PlatformError::Validation(
                "Autostart argument must not contain NUL characters.".to_owned(),
            ));
        }
        parts.push(quote_windows_command_arg(arg));
    }
    Ok(parts.join(" "))
}

/// Reads the current status of an autostart entry under `HKCU\...\Run`.
#[cfg(windows)]
pub fn get_autostart(id: &str) -> Result<AutostartStatus, PlatformError> {
    if let Err(err) = validate_autostart_id(id) {
        return Ok(AutostartStatus {
            id: id.to_owned(),
            state: AutostartState::Invalid,
            detail: err.to_string(),
        });
    }

    let Some(key) = RegKey::open_hkcu_read(RUN_KEY_PATH)? else {
        return Ok(AutostartStatus {
            id: id.to_owned(),
            state: AutostartState::Disabled,
            detail: format!("No HKCU Run entry exists for '{id}'."),
        });
    };

    match key.query_string(Some(id))? {
        Some(command) if !command.trim().is_empty() => Ok(AutostartStatus {
            id: id.to_owned(),
            state: AutostartState::Enabled,
            detail: command,
        }),
        _ => Ok(AutostartStatus {
            id: id.to_owned(),
            state: AutostartState::Disabled,
            detail: format!("No HKCU Run entry exists for '{id}'."),
        }),
    }
}

/// Non-Windows stub returning [`PlatformError::Unsupported`].
#[cfg(not(windows))]
pub fn get_autostart(_id: &str) -> Result<AutostartStatus, PlatformError> {
    Err(PlatformError::Unsupported(
        "Windows HKCU Run autostart requires Windows.",
    ))
}

/// Registers or updates an autostart entry under `HKCU\...\Run`.
#[cfg(windows)]
pub fn enable_autostart(id: &str, command: &str) -> Result<(), PlatformError> {
    validate_autostart_id(id)?;
    validate_autostart_command(command)?;
    let key = RegKey::create_hkcu_write(RUN_KEY_PATH)?;
    key.set_string(Some(id), command)
}

/// Non-Windows stub returning [`PlatformError::Unsupported`].
#[cfg(not(windows))]
pub fn enable_autostart(_id: &str, _command: &str) -> Result<(), PlatformError> {
    Err(PlatformError::Unsupported(
        "Windows HKCU Run autostart requires Windows.",
    ))
}

/// Removes an autostart entry under `HKCU\...\Run` (idempotent when absent).
#[cfg(windows)]
pub fn disable_autostart(id: &str) -> Result<(), PlatformError> {
    validate_autostart_id(id)?;
    let Some(key) = RegKey::open_hkcu_write(RUN_KEY_PATH)? else {
        return Ok(());
    };
    key.delete_value_if_exists(id)
}

/// Non-Windows stub returning [`PlatformError::Unsupported`].
#[cfg(not(windows))]
pub fn disable_autostart(_id: &str) -> Result<(), PlatformError> {
    Err(PlatformError::Unsupported(
        "Windows HKCU Run autostart requires Windows.",
    ))
}

#[cfg(windows)]
pub(crate) struct RegKey(windows_sys::Win32::System::Registry::HKEY);

#[cfg(windows)]
impl RegKey {
    pub(crate) fn open_hkcu_read(subkey: &str) -> Result<Option<Self>, PlatformError> {
        Self::open_hkcu(subkey, windows_sys::Win32::System::Registry::KEY_QUERY_VALUE)
    }

    pub(crate) fn open_hkcu_write(subkey: &str) -> Result<Option<Self>, PlatformError> {
        Self::open_hkcu(subkey, windows_sys::Win32::System::Registry::KEY_SET_VALUE)
    }

    fn open_hkcu(subkey: &str, access: u32) -> Result<Option<Self>, PlatformError> {
        use std::ptr;
        use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
        use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RegOpenKeyExW};
        use crate::wide::to_wide_null;

        let subkey_wide = to_wide_null(subkey);
        let mut handle = ptr::null_mut();
        let err = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                subkey_wide.as_ptr(),
                0,
                access,
                &mut handle,
            )
        };
        if err == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        if err != ERROR_SUCCESS {
            return Err(PlatformError::os("RegOpenKeyExW", err));
        }
        Ok(Some(Self(handle)))
    }

    pub(crate) fn create_hkcu_write(subkey: &str) -> Result<Self, PlatformError> {
        use std::ptr;
        use windows_sys::Win32::Foundation::ERROR_SUCCESS;
        use windows_sys::Win32::System::Registry::{
            HKEY_CURRENT_USER, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, RegCreateKeyExW,
        };
        use crate::wide::to_wide_null;

        let subkey_wide = to_wide_null(subkey);
        let mut handle = ptr::null_mut();
        let err = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                subkey_wide.as_ptr(),
                0,
                ptr::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE,
                ptr::null(),
                &mut handle,
                ptr::null_mut(),
            )
        };
        if err != ERROR_SUCCESS {
            return Err(PlatformError::os("RegCreateKeyExW", err));
        }
        Ok(Self(handle))
    }

    pub(crate) fn set_string(&self, value_name: Option<&str>, value: &str) -> Result<(), PlatformError> {
        use std::ptr;
        use windows_sys::Win32::Foundation::ERROR_SUCCESS;
        use windows_sys::Win32::System::Registry::{REG_SZ, RegSetValueExW};
        use crate::wide::{encode_wide_bytes, to_wide_null};

        let name_wide = value_name.map(to_wide_null);
        let name_ptr = name_wide.as_ref().map_or(ptr::null(), |buf| buf.as_ptr());
        let data = encode_wide_bytes(value);
        let data_len = u32::try_from(data.len())
            .map_err(|_| PlatformError::Validation("Registry value exceeds 4 GiB.".to_owned()))?;
        let err = unsafe {
            RegSetValueExW(self.0, name_ptr, 0, REG_SZ, data.as_ptr(), data_len)
        };
        if err != ERROR_SUCCESS {
            return Err(PlatformError::os("RegSetValueExW", err));
        }
        Ok(())
    }

    pub(crate) fn query_string(&self, value_name: Option<&str>) -> Result<Option<String>, PlatformError> {
        use std::ptr;
        use windows_sys::Win32::Foundation::{
            ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_SUCCESS,
        };
        use windows_sys::Win32::System::Registry::{REG_EXPAND_SZ, REG_SZ, RegQueryValueExW};
        use crate::wide::{from_wide_bytes, to_wide_null};

        let name_wide = value_name.map(to_wide_null);
        let name_ptr = name_wide.as_ref().map_or(ptr::null(), |buf| buf.as_ptr());
        let mut size = 256u32;

        loop {
            let mut buffer = vec![0u8; size as usize];
            let mut value_type = 0u32;
            let mut out_size = size;
            let err = unsafe {
                RegQueryValueExW(
                    self.0,
                    name_ptr,
                    ptr::null(),
                    &mut value_type,
                    buffer.as_mut_ptr(),
                    &mut out_size,
                )
            };
            if err == ERROR_FILE_NOT_FOUND {
                return Ok(None);
            }
            if err == ERROR_MORE_DATA {
                size = out_size.max(size.saturating_mul(2));
                continue;
            }
            if err != ERROR_SUCCESS {
                return Err(PlatformError::os("RegQueryValueExW", err));
            }
            if value_type != REG_SZ && value_type != REG_EXPAND_SZ {
                return Ok(None);
            }
            let used = (out_size as usize).min(buffer.len());
            return Ok(Some(from_wide_bytes(&buffer[..used])));
        }
    }

    pub(crate) fn delete_value_if_exists(&self, value_name: &str) -> Result<(), PlatformError> {
        use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
        use windows_sys::Win32::System::Registry::RegDeleteValueW;
        use crate::wide::to_wide_null;

        let name_wide = to_wide_null(value_name);
        let err = unsafe { RegDeleteValueW(self.0, name_wide.as_ptr()) };
        if err == ERROR_FILE_NOT_FOUND || err == ERROR_SUCCESS {
            return Ok(());
        }
        Err(PlatformError::os("RegDeleteValueW", err))
    }

    pub(crate) fn delete_hkcu_tree(subkey: &str) -> Result<(), PlatformError> {
        use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
        use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RegDeleteTreeW};
        use crate::wide::to_wide_null;

        let subkey_wide = to_wide_null(subkey);
        let err = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, subkey_wide.as_ptr()) };
        if err == ERROR_FILE_NOT_FOUND || err == ERROR_SUCCESS {
            return Ok(());
        }
        Err(PlatformError::os("RegDeleteTreeW", err))
    }
}

#[cfg(windows)]
impl Drop for RegKey {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                windows_sys::Win32::System::Registry::RegCloseKey(self.0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn autostart_id_and_command_validation_match_legacy_rules() {
        assert!(validate_autostart_id("MyPowerTools").is_ok());
        assert!(validate_autostart_id("MyPowerTools.ServiceManager").is_ok());
        assert!(validate_autostart_id("").is_err());
        assert!(validate_autostart_id("   ").is_err());
        for bad in [
            r"a\b", "a/b", "a:b", "a*b", "a?b", "a\"b", "a<b", "a>b", "a|b", "a\0b",
        ] {
            assert!(validate_autostart_id(bad).is_err(), "expected error for {bad:?}");
        }

        assert!(validate_autostart_command("app.exe").is_ok());
        assert!(validate_autostart_command("  ").is_err());
        assert!(validate_autostart_command("app.exe\0bad").is_err());
    }

    #[test]
    fn windows_command_arg_quoting_handles_spaces_quotes_and_trailing_backslashes() {
        assert_eq!(quote_windows_command_arg("--data-root"), "--data-root");
        assert_eq!(
            quote_windows_command_arg(r"C:\Program Files\MyPowerTools\mpt.exe"),
            r#""C:\Program Files\MyPowerTools\mpt.exe""#
        );
        assert_eq!(quote_windows_command_arg(""), r#""""#);
        assert_eq!(quote_windows_command_arg(r#"a"b"#), r#""a\"b""#);
        assert_eq!(quote_windows_command_arg(r"dir with space\"), r#""dir with space\\""#);
        assert_eq!(quote_windows_command_arg(r#"a\"b"#), r#""a\\\"b""#);
    }

    #[test]
    fn build_autostart_command_formats_runner_entry() {
        let cmd = build_autostart_command(
            Path::new(r"C:\Users\Alice Smith\AppData\Local\Programs\MyPowerTools\mpt-core.exe"),
            &["--data-root", r"C:\Users\Alice Smith\AppData\Local\MyPowerTools"],
        )
        .expect("command builds");
        assert_eq!(
            cmd,
            r#""C:\Users\Alice Smith\AppData\Local\Programs\MyPowerTools\mpt-core.exe" --data-root "C:\Users\Alice Smith\AppData\Local\MyPowerTools""#
        );
    }
}
