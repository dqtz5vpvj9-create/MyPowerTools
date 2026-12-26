//! Per-user Windows URL protocol registration (`HKCU\Software\Classes\<scheme>`).
//!
//! Matches the `HKCU:\Software\Classes\mypowertools` protocol scheme cleaned up by
//! `scripts/configure-user-services.ps1` and invoked by Windows shell activation.

use std::path::Path;

use crate::activation::PRODUCT_SCHEME;
use crate::autostart::quote_path_arg;
use crate::error::PlatformError;
use crate::wide::has_interior_nul;

/// Specification for a per-user URL protocol handler under `HKEY_CURRENT_USER\Software\Classes`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtocolRegistration {
    pub scheme: String,
    pub description: String,
    pub command: String,
    pub icon_location: Option<String>,
}

/// One registry string value produced from a [`ProtocolRegistration`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistryStringEntry {
    /// Subkey path relative to `HKEY_CURRENT_USER`.
    pub subkey: String,
    /// Value name (`None` writes the key's `(Default)` value).
    pub value_name: Option<String>,
    /// UTF-16 `REG_SZ` string content.
    pub value: String,
}

impl ProtocolRegistration {
    /// Builds the standard `mypowertools://` protocol registration pointing at `launcher_exe`.
    pub fn for_mypowertools(
        launcher_exe: &Path,
        data_root: Option<&Path>,
        icon_location: Option<String>,
    ) -> Result<Self, PlatformError> {
        let exe_str = launcher_exe.to_str().ok_or_else(|| {
            PlatformError::Validation("Launcher path contains non-UTF-8 characters.".to_owned())
        })?;
        if exe_str.trim().is_empty() || has_interior_nul(exe_str) {
            return Err(PlatformError::Validation(
                "Launcher path is empty or contains NUL characters.".to_owned(),
            ));
        }

        let mut parts = vec![quote_path_arg(exe_str)];
        if let Some(root) = data_root {
            let root_str = root.to_str().ok_or_else(|| {
                PlatformError::Validation("Data root path contains non-UTF-8 characters.".to_owned())
            })?;
            if has_interior_nul(root_str) {
                return Err(PlatformError::Validation(
                    "Data root path must not contain NUL characters.".to_owned(),
                ));
            }
            parts.push("--data-root".to_owned());
            parts.push(quote_path_arg(root_str));
        }
        parts.push("\"%1\"".to_owned());

        Ok(Self {
            scheme: PRODUCT_SCHEME.to_owned(),
            description: "MyPowerTools".to_owned(),
            command: parts.join(" "),
            icon_location,
        })
    }
}

/// Validates an RFC 3986 URL scheme name for safe use as a Windows Classes subkey.
pub fn validate_protocol_scheme(scheme: &str) -> Result<(), PlatformError> {
    if scheme.is_empty() || scheme.len() > 64 {
        return Err(PlatformError::Validation(
            "Protocol scheme must be between 1 and 64 ASCII characters.".to_owned(),
        ));
    }
    let mut bytes = scheme.bytes();
    let Some(first) = bytes.next() else {
        return Err(PlatformError::Validation(
            "Protocol scheme is required.".to_owned(),
        ));
    };
    if !first.is_ascii_alphabetic()
        || !bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    {
        return Err(PlatformError::Validation(format!(
            "Protocol scheme '{scheme}' contains invalid characters."
        )));
    }
    Ok(())
}

/// Expands a [`ProtocolRegistration`] into deterministic `HKCU` registry entries.
pub fn build_protocol_registry_entries(
    registration: &ProtocolRegistration,
) -> Result<Vec<RegistryStringEntry>, PlatformError> {
    validate_protocol_scheme(&registration.scheme)?;
    if registration.description.trim().is_empty() || has_interior_nul(&registration.description) {
        return Err(PlatformError::Validation(
            "Protocol description must be non-empty and free of NUL characters.".to_owned(),
        ));
    }
    if registration.command.trim().is_empty() || has_interior_nul(&registration.command) {
        return Err(PlatformError::Validation(
            "Protocol command must be non-empty and free of NUL characters.".to_owned(),
        ));
    }
    if let Some(icon) = &registration.icon_location {
        if icon.trim().is_empty() || has_interior_nul(icon) {
            return Err(PlatformError::Validation(
                "Protocol icon location must be non-empty and free of NUL characters.".to_owned(),
            ));
        }
    }

    let scheme_lower = registration.scheme.to_ascii_lowercase();
    let root = format!(r"Software\Classes\{scheme_lower}");
    let mut entries = vec![
        RegistryStringEntry {
            subkey: root.clone(),
            value_name: None,
            value: format!("URL:{}", registration.description),
        },
        RegistryStringEntry {
            subkey: root.clone(),
            value_name: Some("URL Protocol".to_owned()),
            value: String::new(),
        },
    ];
    if let Some(icon) = &registration.icon_location {
        entries.push(RegistryStringEntry {
            subkey: format!(r"{root}\DefaultIcon"),
            value_name: None,
            value: icon.clone(),
        });
    }
    entries.push(RegistryStringEntry {
        subkey: format!(r"{root}\shell\open\command"),
        value_name: None,
        value: registration.command.clone(),
    });
    Ok(entries)
}

/// Registers a per-user URL protocol handler under `HKCU\Software\Classes\<scheme>`.
#[cfg(windows)]
pub fn register_protocol(registration: &ProtocolRegistration) -> Result<(), PlatformError> {
    use crate::autostart::RegKey;

    let entries = build_protocol_registry_entries(registration)?;
    for entry in entries {
        let key = RegKey::create_hkcu_write(&entry.subkey)?;
        key.set_string(entry.value_name.as_deref(), &entry.value)?;
    }
    Ok(())
}

/// Non-Windows stub returning [`PlatformError::Unsupported`].
#[cfg(not(windows))]
pub fn register_protocol(_registration: &ProtocolRegistration) -> Result<(), PlatformError> {
    Err(PlatformError::Unsupported(
        "Windows URL protocol registration requires Windows.",
    ))
}

/// Reads the registered `shell\open\command` value for `scheme` under `HKCU\Software\Classes`.
#[cfg(windows)]
pub fn read_registered_protocol_command(scheme: &str) -> Result<Option<String>, PlatformError> {
    use crate::autostart::RegKey;

    validate_protocol_scheme(scheme)?;
    let subkey = format!(
        r"Software\Classes\{}\shell\open\command",
        scheme.to_ascii_lowercase()
    );
    let Some(key) = RegKey::open_hkcu_read(&subkey)? else {
        return Ok(None);
    };
    key.query_string(None)
}

/// Non-Windows stub returning [`PlatformError::Unsupported`].
#[cfg(not(windows))]
pub fn read_registered_protocol_command(_scheme: &str) -> Result<Option<String>, PlatformError> {
    Err(PlatformError::Unsupported(
        "Windows URL protocol registration requires Windows.",
    ))
}

/// Deletes `HKCU\Software\Classes\<scheme>` recursively (idempotent when absent).
#[cfg(windows)]
pub fn unregister_protocol(scheme: &str) -> Result<(), PlatformError> {
    use crate::autostart::RegKey;

    validate_protocol_scheme(scheme)?;
    let subkey = format!(r"Software\Classes\{}", scheme.to_ascii_lowercase());
    RegKey::delete_hkcu_tree(&subkey)
}

/// Non-Windows stub returning [`PlatformError::Unsupported`].
#[cfg(not(windows))]
pub fn unregister_protocol(_scheme: &str) -> Result<(), PlatformError> {
    Err(PlatformError::Unsupported(
        "Windows URL protocol registration requires Windows.",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocol_registry_entries_match_windows_url_scheme_layout() {
        let reg = ProtocolRegistration::for_mypowertools(
            Path::new(r"C:\Program Files\MyPowerTools\MyPowerTools.exe"),
            Some(Path::new(r"C:\Users\Alice\AppData\Local\MyPowerTools")),
            Some(r"C:\Program Files\MyPowerTools\assets\MyPowerTools.ico,0".to_owned()),
        )
        .expect("registration builds");

        let entries = build_protocol_registry_entries(&reg).expect("entries build");
        assert_eq!(entries.len(), 4);
        assert_eq!(entries[0].subkey, r"Software\Classes\mypowertools");
        assert_eq!(entries[0].value_name, None);
        assert_eq!(entries[0].value, "URL:MyPowerTools");
        assert_eq!(entries[1].value_name.as_deref(), Some("URL Protocol"));
        assert_eq!(entries[1].value, "");
        assert_eq!(
            entries[2].subkey,
            r"Software\Classes\mypowertools\DefaultIcon"
        );
        assert_eq!(
            entries[3].subkey,
            r"Software\Classes\mypowertools\shell\open\command"
        );
        assert_eq!(
            entries[3].value,
            r#""C:\Program Files\MyPowerTools\MyPowerTools.exe" --data-root "C:\Users\Alice\AppData\Local\MyPowerTools" "%1""#
        );
    }

    #[test]
    fn protocol_scheme_validation_rejects_unsafe_names() {
        assert!(validate_protocol_scheme("mypowertools").is_ok());
        assert!(validate_protocol_scheme("my-app+v1.0").is_ok());
        assert!(validate_protocol_scheme("").is_err());
        assert!(validate_protocol_scheme("1invalid").is_err());
        assert!(validate_protocol_scheme(r"foo\bar").is_err());
        assert!(validate_protocol_scheme("foo bar").is_err());
    }
}
