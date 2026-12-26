//! Platform identity, minimum macOS 13.0 version guard, and capability registry
//! mirroring `src/MyPowerTools.Platform.Mac/MacPlatformPack.cs`.

use serde::{Deserialize, Serialize};

use crate::error::MacError;

/// Minimum supported macOS version (`13.0.0`, Ventura).
pub const MINIMUM_MACOS_VERSION: (usize, usize, usize) = (13, 0, 0);

/// Identifies the OS and CPU architecture (e.g. `macos-arm64`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlatformId {
    pub operating_system: String,
    pub architecture: String,
}

impl PlatformId {
    /// Returns a `PlatformId` for macOS with the current compile-time architecture.
    pub fn macos_current_arch() -> Self {
        Self::new("macos", current_arch())
    }

    /// Returns a `PlatformId` for the running host OS and architecture.
    pub fn current() -> Self {
        let os = if cfg!(target_os = "macos") {
            "macos"
        } else if cfg!(target_os = "windows") {
            "windows"
        } else if cfg!(target_os = "android") {
            "android"
        } else {
            "linux"
        };
        Self::new(os, current_arch())
    }

    pub fn new(operating_system: impl Into<String>, architecture: impl Into<String>) -> Self {
        Self {
            operating_system: operating_system.into(),
            architecture: architecture.into(),
        }
    }

    /// Runtime identifier string (`<os>-<arch>`).
    pub fn rid(&self) -> String {
        format!("{}-{}", self.operating_system, self.architecture)
    }

    /// Matches empty string (all platforms), bare OS name, or full RID, case-insensitively.
    pub fn matches(&self, platform: &str) -> bool {
        let normalized = platform.trim().to_ascii_lowercase();
        if normalized.is_empty() {
            return true;
        }
        normalized == self.operating_system.to_ascii_lowercase()
            || normalized == self.rid().to_ascii_lowercase()
    }
}

fn current_arch() -> &'static str {
    if cfg!(target_arch = "aarch64") {
        "arm64"
    } else if cfg!(target_arch = "x86_64") {
        "x64"
    } else if cfg!(target_arch = "x86") {
        "x86"
    } else if cfg!(target_arch = "arm") {
        "arm"
    } else {
        std::env::consts::ARCH
    }
}

/// Which host process owns the macOS status item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PlatformTrayHost {
    Runner,
    Shell,
}

/// Descriptor for a single platform capability (parity with `CapabilityDescriptor`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityDescriptor {
    pub id: String,
    pub permission_level: String,
    pub supported: bool,
    pub provider: String,
    pub message: String,
}

impl CapabilityDescriptor {
    const fn static_entry(
        id: &'static str,
        permission_level: &'static str,
        supported: bool,
        provider: &'static str,
        message: &'static str,
    ) -> CapabilityDescriptorOwned {
        CapabilityDescriptorOwned {
            id,
            permission_level,
            supported,
            provider,
            message,
        }
    }
}

struct CapabilityDescriptorOwned {
    id: &'static str,
    permission_level: &'static str,
    supported: bool,
    provider: &'static str,
    message: &'static str,
}

impl CapabilityDescriptorOwned {
    fn to_descriptor(&self) -> CapabilityDescriptor {
        CapabilityDescriptor {
            id: self.id.to_owned(),
            permission_level: self.permission_level.to_owned(),
            supported: self.supported,
            provider: self.provider.to_owned(),
            message: self.message.to_owned(),
        }
    }
}

const MAC_CAPABILITIES: &[CapabilityDescriptorOwned] = &[
    CapabilityDescriptor::static_entry(
        "tray",
        "user",
        true,
        "macOS Status Item",
        "Native AppKit NSStatusItem provider with Codex quota monitoring.",
    ),
    CapabilityDescriptor::static_entry(
        "hotkey.global",
        "user",
        true,
        "Carbon RegisterEventHotKey",
        "Global hotkey provider registers Carbon hot keys on a dedicated event queue thread.",
    ),
    CapabilityDescriptor::static_entry(
        "notification.desktop",
        "user",
        true,
        "UserNotifications",
        "Native UserNotifications provider with activation delegate available.",
    ),
    CapabilityDescriptor::static_entry(
        "clipboard.image",
        "sensitive",
        true,
        "NSPasteboard",
        "Native NSPasteboard PNG image and text provider available.",
    ),
    CapabilityDescriptor::static_entry(
        "keyboard.shortcut",
        "user",
        true,
        "CoreGraphics CGEvent",
        "Sends configurable shortcuts to the frontmost application; requires Accessibility approval.",
    ),
    CapabilityDescriptor::static_entry(
        "network.ssh",
        "user",
        true,
        "macOS OpenSSH",
        "The system /usr/bin/ssh client is used for SSH transfers.",
    ),
    CapabilityDescriptor::static_entry(
        "web.surface",
        "user",
        true,
        "WKWebView",
        "Native WKWebView surface provider is handled by the desktop web host.",
    ),
    CapabilityDescriptor::static_entry(
        "autostart.user",
        "user",
        true,
        "launchd agent",
        "Per-user launchd agent provider available.",
    ),
    CapabilityDescriptor::static_entry(
        "service.user",
        "user",
        true,
        "launchd agent",
        "Per-user launchd service provider available.",
    ),
    CapabilityDescriptor::static_entry(
        "service.system",
        "elevated",
        false,
        "launchd daemon",
        "Provider compiles but privileged native implementation is pending.",
    ),
    CapabilityDescriptor::static_entry(
        "privilege.elevated",
        "elevated",
        false,
        "privileged helper",
        "Provider compiles but privileged native implementation is pending.",
    ),
    CapabilityDescriptor::static_entry(
        "display.profile",
        "user",
        true,
        "CoreGraphics",
        "Display capability is routed to module native hosts.",
    ),
    CapabilityDescriptor::static_entry(
        "network.portForwarding",
        "elevated",
        false,
        "pfctl",
        "Provider compiles but privileged native implementation is pending.",
    ),
    CapabilityDescriptor::static_entry(
        "ipc.local",
        "user",
        true,
        "Unix domain socket",
        "UDS IPC available.",
    ),
    CapabilityDescriptor::static_entry(
        "secret.store",
        "sensitive",
        true,
        "Local encrypted files",
        "Per-profile encrypted storage in a private directory.",
    ),
    CapabilityDescriptor::static_entry(
        "process.inspect",
        "user",
        true,
        "libproc",
        "Same-user process group and physical footprint inspection via libproc.",
    ),
    CapabilityDescriptor::static_entry(
        "adb.devices",
        "user",
        true,
        "adb CLI",
        "adb is resolved from PATH and the well-known macOS SDK locations.",
    ),
];

/// Returns all 17 macOS capability descriptors in legacy `MacPlatformPack` parity order.
pub fn mac_capabilities() -> Vec<CapabilityDescriptor> {
    MAC_CAPABILITIES.iter().map(|c| c.to_descriptor()).collect()
}

/// Resolves a capability descriptor by ID (case-insensitive).
pub fn resolve_capability(id: &str) -> CapabilityDescriptor {
    MAC_CAPABILITIES
        .iter()
        .find(|entry| entry.id.eq_ignore_ascii_case(id))
        .map(|entry| entry.to_descriptor())
        .unwrap_or_else(|| CapabilityDescriptor {
            id: id.to_owned(),
            permission_level: "unknown".to_owned(),
            supported: false,
            provider: "none".to_owned(),
            message: "Capability is not registered on this platform.".to_owned(),
        })
}

/// Returns the running macOS `(major, minor, patch)` version, or `None` off macOS.
pub fn current_macos_version() -> Option<(usize, usize, usize)> {
    #[cfg(target_os = "macos")]
    {
        let info = objc2_foundation::NSProcessInfo::processInfo();
        let ver = info.operatingSystemVersion();
        Some((
            ver.majorVersion.max(0) as usize,
            ver.minorVersion.max(0) as usize,
            ver.patchVersion.max(0) as usize,
        ))
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// Checks that the current host runs macOS 13.0 or newer.
pub fn ensure_macos_13() -> Result<(), MacError> {
    let Some(version) = current_macos_version() else {
        return Err(MacError::unsupported_platform(
            "macos",
            "This operation requires macOS 13.0 or newer.",
        ));
    };
    if version < MINIMUM_MACOS_VERSION {
        return Err(MacError::UnsupportedOsVersion {
            found: version,
            minimum: MINIMUM_MACOS_VERSION,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capability_registry_matches_legacy_surface() {
        let caps = mac_capabilities();
        assert_eq!(caps.len(), 17);
        assert!(resolve_capability("TRAY").supported);
        assert!(resolve_capability("hotkey.global").supported);
        assert!(resolve_capability("notification.desktop").supported);
        assert!(resolve_capability("clipboard.image").supported);
        assert!(resolve_capability("keyboard.shortcut").supported);
        assert!(resolve_capability("autostart.user").supported);
        assert!(resolve_capability("service.user").supported);
        assert!(!resolve_capability("service.system").supported);
        assert!(!resolve_capability("privilege.elevated").supported);
        assert!(!resolve_capability("network.portForwarding").supported);
        let unknown = resolve_capability("does.not.exist");
        assert!(!unknown.supported);
        assert_eq!(unknown.provider, "none");
    }

    #[test]
    fn platform_id_matches_os_rid_and_empty() {
        let id = PlatformId::new("macos", "arm64");
        assert_eq!(id.rid(), "macos-arm64");
        assert!(id.matches(""));
        assert!(id.matches("MACOS"));
        assert!(id.matches("macos-arm64"));
        assert!(!id.matches("macos-x64"));
        assert!(!id.matches("windows"));
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn ensure_macos_13_reports_unsupported_off_macos() {
        assert_eq!(current_macos_version(), None);
        assert_eq!(ensure_macos_13().unwrap_err().state_code(), "unsupported");
    }
}
