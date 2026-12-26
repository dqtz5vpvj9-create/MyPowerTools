use crate::tip::{Guid, TipKind};
use serde::ser::SerializeStruct;
use serde::{Deserialize, Serialize, Serializer};
use std::fmt;

pub type InputMethodKind = TipKind;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[repr(i32)]
pub enum SwitchHotkey {
    LeftAltShift = 1,
    CtrlShift = 2,
    NotAssigned = 3,
    GraveAccent = 4,
}

impl SwitchHotkey {
    pub const fn as_code(self) -> i32 {
        self as i32
    }

    pub const fn from_code(value: i32) -> Option<Self> {
        match value {
            1 => Some(Self::LeftAltShift),
            2 => Some(Self::CtrlShift),
            3 => Some(Self::NotAssigned),
            4 => Some(Self::GraveAccent),
            _ => None,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::LeftAltShift => "左 Alt + Shift",
            Self::CtrlShift => "Ctrl + Shift",
            Self::NotAssigned => "未分配",
            Self::GraveAccent => "波浪号键 ` ~",
        }
    }

    pub const fn wire_name(self) -> &'static str {
        match self {
            Self::LeftAltShift => "left-alt-shift",
            Self::CtrlShift => "ctrl-shift",
            Self::NotAssigned => "not-assigned",
            Self::GraveAccent => "grave-accent",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SwitchHotkeys {
    pub language_hotkey: SwitchHotkey,
    pub layout_hotkey: SwitchHotkey,
}

impl SwitchHotkeys {
    pub const WINDOWS_DEFAULT: Self = Self {
        language_hotkey: SwitchHotkey::LeftAltShift,
        layout_hotkey: SwitchHotkey::CtrlShift,
    };
}

impl Default for SwitchHotkeys {
    fn default() -> Self {
        Self::WINDOWS_DEFAULT
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InputMethodInfo {
    pub tip_string: String,
    pub language_id: u16,
    pub language_name: String,
    pub display_name: String,
    pub kind: InputMethodKind,
    pub is_enabled: bool,
    pub is_default: bool,
    pub processor_clsid: Guid,
    pub profile_guid: Guid,
    pub keyboard_layout_id: u32,
}

impl InputMethodInfo {
    pub fn kind_label(&self) -> &'static str {
        if self.kind == InputMethodKind::TextService {
            "输入法"
        } else {
            "键盘布局"
        }
    }

    pub fn summary(&self) -> String {
        format!("{} · {}", self.language_name, self.display_name)
    }
}

impl Serialize for InputMethodInfo {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut s = serializer.serialize_struct("InputMethodInfo", 12)?;
        s.serialize_field("tipString", &self.tip_string)?;
        s.serialize_field("languageId", &self.language_id)?;
        s.serialize_field("languageName", &self.language_name)?;
        s.serialize_field("displayName", &self.display_name)?;
        s.serialize_field("kind", &self.kind)?;
        s.serialize_field("isEnabled", &self.is_enabled)?;
        s.serialize_field("isDefault", &self.is_default)?;
        s.serialize_field("processorClsid", &self.processor_clsid)?;
        s.serialize_field("profileGuid", &self.profile_guid)?;
        s.serialize_field("keyboardLayoutId", &self.keyboard_layout_id)?;
        s.serialize_field("kindLabel", self.kind_label())?;
        s.serialize_field("summary", &self.summary())?;
        s.end()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InputMethodSnapshot {
    pub platform: String,
    pub enabled: Vec<InputMethodInfo>,
    pub available: Vec<InputMethodInfo>,
    pub default_tip_string: Option<String>,
    pub hotkeys: SwitchHotkeys,
    #[serde(default)]
    pub win_space_maps_to_shift: bool,
}

impl InputMethodSnapshot {
    pub fn unsupported() -> Self {
        Self {
            platform: "unsupported".to_owned(),
            enabled: Vec::new(),
            available: Vec::new(),
            default_tip_string: None,
            hotkeys: SwitchHotkeys::WINDOWS_DEFAULT,
            win_space_maps_to_shift: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InputMethodPlan {
    pub enabled_tip_strings: Vec<String>,
    pub default_tip_string: String,
    pub hotkeys: SwitchHotkeys,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InputMethodPlanDiff {
    pub added: Vec<String>,
    pub removed: Vec<String>,
    pub order_changed: bool,
    pub default_changed: bool,
    pub hotkeys_changed: bool,
}

impl InputMethodPlanDiff {
    pub fn has_changes(&self) -> bool {
        !self.added.is_empty()
            || !self.removed.is_empty()
            || self.order_changed
            || self.default_changed
            || self.hotkeys_changed
    }
}

impl Serialize for InputMethodPlanDiff {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut s = serializer.serialize_struct("InputMethodPlanDiff", 6)?;
        s.serialize_field("added", &self.added)?;
        s.serialize_field("removed", &self.removed)?;
        s.serialize_field("orderChanged", &self.order_changed)?;
        s.serialize_field("defaultChanged", &self.default_changed)?;
        s.serialize_field("hotkeysChanged", &self.hotkeys_changed)?;
        s.serialize_field("hasChanges", &self.has_changes())?;
        s.end()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InputMethodApplyResult {
    pub snapshot: InputMethodSnapshot,
    pub diff: InputMethodPlanDiff,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InputMethodReadOptions {
    #[serde(default)]
    pub include_all_keyboard_layouts: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum InputMethodConflictKind {
    HotkeyDuplicate,
    DuplicateTip,
    DefaultNotEnabled,
    EmptyEnabled,
    UninstalledEnabled,
    WinSpaceTaskNotInstalled,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InputMethodConflict {
    pub kind: InputMethodConflictKind,
    pub severity: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tip_string: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupRecord {
    pub schema_version: u32,
    pub created_at: String,
    pub relative_path: String,
    pub snapshot: InputMethodSnapshot,
    pub plan: InputMethodPlan,
    pub win_space_maps_to_shift: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct InputRemapTaskState {
    #[serde(alias = "taskName")]
    pub task_name: String,
    #[serde(alias = "protectedHostPath")]
    pub protected_host_path: String,
    #[serde(alias = "sourceLength")]
    pub source_length: i64,
    #[serde(alias = "sourceWriteTimeUtcTicks")]
    pub source_write_time_utc_ticks: i64,
    #[serde(alias = "installedAt")]
    pub installed_at: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WinSpaceTaskStatus {
    pub task_name: String,
    pub installed: bool,
    pub state_present: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protected_host_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub installed_at: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RemapInstallState {
    Unsupported,
    NotInstalled,
    InstalledRust,
    MigrationRequired,
    StaleState,
    RemapMissing,
    LegacyRemapOnly,
    BrokerMissing,
    LegacyBrokerOnly,
    UntrustedHost,
}

impl RemapInstallState {
    pub const fn wire_name(self) -> &'static str {
        match self {
            Self::Unsupported => "unsupported",
            Self::NotInstalled => "not-installed",
            Self::InstalledRust => "installed-rust",
            Self::MigrationRequired => "migration-required",
            Self::StaleState => "stale-state",
            Self::RemapMissing => "remap-missing",
            Self::LegacyRemapOnly => "legacy-remap-only",
            Self::BrokerMissing => "broker-missing",
            Self::LegacyBrokerOnly => "legacy-broker-only",
            Self::UntrustedHost => "untrusted-host",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActionAvailability {
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl ActionAvailability {
    pub fn enabled() -> Self {
        Self {
            enabled: true,
            reason_code: None,
            reason: None,
        }
    }

    pub fn disabled(code: impl Into<String>, reason: impl Into<String>) -> Self {
        Self {
            enabled: false,
            reason_code: Some(code.into()),
            reason: Some(reason.into()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemapHostMetadata {
    pub schema_version: u32,
    pub task_name: String,
    pub source_file_name: String,
    pub source_path: String,
    pub source_sha256: String,
    pub protected_host_path: String,
    pub protected_sha256: String,
    pub broker_file_name: String,
    pub broker_sha256: String,
    pub installed_at: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemapActionStatus {
    pub state: RemapInstallState,
    pub task_name: String,
    pub installed: bool,
    pub migration_required: bool,
    pub state_present: bool,
    pub remap_available: bool,
    pub broker_available: bool,
    pub legacy_remap_detected: bool,
    pub legacy_broker_detected: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remap_executable: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub broker_executable: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protected_host_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub installed_source_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_remap_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub installed_at: Option<String>,
    pub install_action: ActionAvailability,
    pub migrate_action: ActionAvailability,
    pub uninstall_action: ActionAvailability,
    pub toggle_action: ActionAvailability,
    pub verify_action: ActionAvailability,
    pub summary: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemapActionAuditEntry {
    pub timestamp: String,
    pub action: String,
    pub source_file_name: String,
    pub broker_file_name: String,
    pub result: String,
    pub detail: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuntimeError {
    pub code: &'static str,
    pub message: String,
}

impl RuntimeError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl fmt::Display for RuntimeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RuntimeError {}

/// Formats `SystemTime` as RFC 3339 UTC (`YYYY-MM-DDTHH:MM:SS.mmmZ`).
pub fn format_rfc3339_utc(time: std::time::SystemTime) -> String {
    let duration = time
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let total_secs = duration.as_secs() as i64;
    let millis = duration.subsec_millis();
    format_unix_secs_rfc3339(total_secs, millis)
}

pub fn format_unix_secs_rfc3339(total_secs: i64, millis: u32) -> String {
    let days = total_secs.div_euclid(86_400);
    let secs_of_day = total_secs.rem_euclid(86_400);
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

pub fn format_unix_secs_compact(total_secs: i64, millis: u32) -> String {
    let days = total_secs.div_euclid(86_400);
    let secs_of_day = total_secs.rem_euclid(86_400);
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}{month:02}{day:02}T{hour:02}{minute:02}{second:02}{millis:03}Z")
}

/// Howard Hinnant's civil-from-days algorithm (days since 1970-01-01).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = y + i64::from(m <= 2);
    (y, m as u32, d as u32)
}
