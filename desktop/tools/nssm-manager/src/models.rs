//! Wire-compatible data contracts matching `NssmManager.Contracts/Models.cs`.
//!
//! Legacy JSON uses `System.Text.Json` with `JsonSerializerDefaults.Web` (camelCase keys
//! and numeric enum values). All enums serialize as their exact .NET ordinal integers and
//! accept either numeric ordinals or case-insensitive string names on deserialization.

use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

pub const NSSM_VERSION: &str = "2.24.101";
pub const NSSM_UPSTREAM_VERSION: &str = "2.24-101-g897c7ad";

pub const PRIORITY_CLASSES: &[&str] = &[
    "REALTIME_PRIORITY_CLASS",
    "HIGH_PRIORITY_CLASS",
    "ABOVE_NORMAL_PRIORITY_CLASS",
    "NORMAL_PRIORITY_CLASS",
    "BELOW_NORMAL_PRIORITY_CLASS",
    "IDLE_PRIORITY_CLASS",
];

pub const PRIORITY_CONSTANTS: &[u32] = &[0x0100, 0x0080, 0x8000, 0x0020, 0x4000, 0x0040];

pub const HOOK_EVENTS: &[&str] = &["Start", "Stop", "Exit", "Power", "Rotate"];

pub const MAX_SERVICE_NAME_LEN: usize = 256;
pub const MAX_IO_PATH_LEN: usize = 32_767;
pub const MAX_ARG_STRING_LEN: usize = 4_096;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum NssmExitAction {
    #[default]
    Restart = 0,
    Ignore = 1,
    Exit = 2,
    Suicide = 3,
}

impl NssmExitAction {
    pub const ALL: &'static [Self] = &[Self::Restart, Self::Ignore, Self::Exit, Self::Suicide];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Restart => "Restart",
            Self::Ignore => "Ignore",
            Self::Exit => "Exit",
            Self::Suicide => "Suicide",
        }
    }

    pub fn label_zh(self) -> &'static str {
        match self {
            Self::Restart => "重启 (Restart)",
            Self::Ignore => "忽略 (Ignore)",
            Self::Exit => "退出 (Exit)",
            Self::Suicide => "强制退出 (Suicide)",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "restart" => Some(Self::Restart),
            "ignore" => Some(Self::Ignore),
            "exit" => Some(Self::Exit),
            "suicide" => Some(Self::Suicide),
            _ => None,
        }
    }

    pub fn from_ordinal(value: u64) -> Option<Self> {
        match value {
            0 => Some(Self::Restart),
            1 => Some(Self::Ignore),
            2 => Some(Self::Exit),
            3 => Some(Self::Suicide),
            _ => None,
        }
    }
}

impl fmt::Display for NssmExitAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for NssmExitAction {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u8(*self as u8)
    }
}

impl<'de> Deserialize<'de> for NssmExitAction {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl de::Visitor<'_> for Visitor {
            type Value = NssmExitAction;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("NssmExitAction integer (0..=3) or string name")
            }
            fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
                NssmExitAction::from_ordinal(v)
                    .ok_or_else(|| E::custom(format!("Invalid exit action ordinal: {v}")))
            }
            fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
                u64::try_from(v)
                    .ok()
                    .and_then(NssmExitAction::from_ordinal)
                    .ok_or_else(|| E::custom(format!("Invalid exit action ordinal: {v}")))
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                NssmExitAction::from_name(v)
                    .ok_or_else(|| E::custom(format!("Invalid exit action '{v}'.")))
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum NssmStartupType {
    #[default]
    Automatic = 0,
    DelayedAutomatic = 1,
    Manual = 2,
    Disabled = 3,
}

impl NssmStartupType {
    pub const ALL: &'static [Self] = &[
        Self::Automatic,
        Self::DelayedAutomatic,
        Self::Manual,
        Self::Disabled,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Automatic => "Automatic",
            Self::DelayedAutomatic => "DelayedAutomatic",
            Self::Manual => "Manual",
            Self::Disabled => "Disabled",
        }
    }

    pub fn scm_name(self) -> &'static str {
        match self {
            Self::Automatic => "SERVICE_AUTO_START",
            Self::DelayedAutomatic => "SERVICE_DELAYED_AUTO_START",
            Self::Manual => "SERVICE_DEMAND_START",
            Self::Disabled => "SERVICE_DISABLED",
        }
    }

    pub fn label_zh(self) -> &'static str {
        match self {
            Self::Automatic => "自动启动",
            Self::DelayedAutomatic => "延迟自动启动",
            Self::Manual => "手动启动",
            Self::Disabled => "已禁用",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "automatic" | "service_auto_start" => Some(Self::Automatic),
            "delayedautomatic" | "service_delayed_auto_start" => Some(Self::DelayedAutomatic),
            "manual" | "service_demand_start" => Some(Self::Manual),
            "disabled" | "service_disabled" => Some(Self::Disabled),
            _ => None,
        }
    }

    pub fn from_ordinal(value: u64) -> Option<Self> {
        match value {
            0 => Some(Self::Automatic),
            1 => Some(Self::DelayedAutomatic),
            2 => Some(Self::Manual),
            3 => Some(Self::Disabled),
            _ => None,
        }
    }
}

impl fmt::Display for NssmStartupType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for NssmStartupType {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u8(*self as u8)
    }
}

impl<'de> Deserialize<'de> for NssmStartupType {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl de::Visitor<'_> for Visitor {
            type Value = NssmStartupType;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("NssmStartupType integer (0..=3) or string name")
            }
            fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
                NssmStartupType::from_ordinal(v)
                    .ok_or_else(|| E::custom(format!("Invalid startup type ordinal: {v}")))
            }
            fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
                u64::try_from(v)
                    .ok()
                    .and_then(NssmStartupType::from_ordinal)
                    .ok_or_else(|| E::custom(format!("Invalid startup type ordinal: {v}")))
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                NssmStartupType::from_name(v)
                    .ok_or_else(|| E::custom(format!("Invalid startup type '{v}'.")))
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum NssmServiceState {
    #[default]
    Unknown = 0,
    Stopped = 1,
    StartPending = 2,
    StopPending = 3,
    Running = 4,
    ContinuePending = 5,
    PausePending = 6,
    Paused = 7,
}

impl NssmServiceState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "Unknown",
            Self::Stopped => "Stopped",
            Self::StartPending => "StartPending",
            Self::StopPending => "StopPending",
            Self::Running => "Running",
            Self::ContinuePending => "ContinuePending",
            Self::PausePending => "PausePending",
            Self::Paused => "Paused",
        }
    }

    pub fn label_zh(self) -> &'static str {
        match self {
            Self::Unknown => "未知",
            Self::Stopped => "已停止",
            Self::StartPending => "正在启动",
            Self::StopPending => "正在停止",
            Self::Running => "运行中",
            Self::ContinuePending => "正在恢复",
            Self::PausePending => "正在暂停",
            Self::Paused => "已暂停",
        }
    }

    pub fn from_scm_state(state: u32) -> Self {
        match state {
            1 => Self::Stopped,
            2 => Self::StartPending,
            3 => Self::StopPending,
            4 => Self::Running,
            5 => Self::ContinuePending,
            6 => Self::PausePending,
            7 => Self::Paused,
            _ => Self::Unknown,
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "unknown" => Some(Self::Unknown),
            "stopped" => Some(Self::Stopped),
            "startpending" => Some(Self::StartPending),
            "stoppending" => Some(Self::StopPending),
            "running" => Some(Self::Running),
            "continuepending" => Some(Self::ContinuePending),
            "pausepending" => Some(Self::PausePending),
            "paused" => Some(Self::Paused),
            _ => None,
        }
    }

    pub fn from_ordinal(value: u64) -> Option<Self> {
        match value {
            0 => Some(Self::Unknown),
            1 => Some(Self::Stopped),
            2 => Some(Self::StartPending),
            3 => Some(Self::StopPending),
            4 => Some(Self::Running),
            5 => Some(Self::ContinuePending),
            6 => Some(Self::PausePending),
            7 => Some(Self::Paused),
            _ => None,
        }
    }
}

impl fmt::Display for NssmServiceState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for NssmServiceState {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u8(*self as u8)
    }
}

impl<'de> Deserialize<'de> for NssmServiceState {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl de::Visitor<'_> for Visitor {
            type Value = NssmServiceState;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("NssmServiceState integer (0..=7) or string name")
            }
            fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
                NssmServiceState::from_ordinal(v)
                    .ok_or_else(|| E::custom(format!("Invalid service state ordinal: {v}")))
            }
            fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
                u64::try_from(v)
                    .ok()
                    .and_then(NssmServiceState::from_ordinal)
                    .ok_or_else(|| E::custom(format!("Invalid service state ordinal: {v}")))
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                NssmServiceState::from_name(v)
                    .ok_or_else(|| E::custom(format!("Invalid service state '{v}'.")))
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NssmSettingKind {
    String,
    ExpandString,
    Dword,
    MultiString,
    ExitAction,
    Hook,
    Affinity,
    Priority,
    Native,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NssmExitRule {
    pub exit_code: Option<u32>,
    pub action: NssmExitAction,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NssmHook {
    pub event: String,
    pub action: String,
    pub command: String,
}

fn default_service_account() -> String {
    "LocalSystem".to_string()
}
fn default_stdin_share() -> u32 {
    2
}
fn default_stdout_share() -> u32 {
    3
}
fn default_stderr_share() -> u32 {
    3
}
fn default_stdin_disposition() -> u32 {
    3
}
fn default_stdout_disposition() -> u32 {
    4
}
fn default_stderr_disposition() -> u32 {
    4
}
fn default_flags() -> u32 {
    128
}
fn default_delay_ms() -> u32 {
    1500
}
fn default_true() -> bool {
    true
}
fn default_priority() -> String {
    "NORMAL_PRIORITY_CLASS".to_string()
}
fn default_affinity() -> String {
    "All".to_string()
}

/// Complete NSSM service configuration matching `NssmServiceConfiguration` in C#.
///
/// `ServicePassword` is intentionally excluded from serialization and JSON deserialization:
/// passwords may only travel over the protected Broker named pipe transport.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct NssmServiceConfiguration {
    pub name: String,
    pub display_name: String,
    pub description: String,
    pub application: String,
    pub app_parameters: String,
    pub app_directory: String,
    #[serde(default = "default_service_account")]
    pub service_account: String,
    pub startup_type: NssmStartupType,
    pub interactive: bool,
    pub depend_on_service: Vec<String>,
    pub depend_on_group: Vec<String>,
    pub service_environment: Vec<String>,
    pub environment: Vec<String>,
    pub environment_extra: Vec<String>,
    pub app_stdin: String,
    pub app_stdout: String,
    pub app_stderr: String,
    #[serde(default = "default_stdin_share")]
    pub app_stdin_share_mode: u32,
    #[serde(default = "default_stdout_share")]
    pub app_stdout_share_mode: u32,
    #[serde(default = "default_stderr_share")]
    pub app_stderr_share_mode: u32,
    #[serde(default = "default_stdin_disposition")]
    pub app_stdin_creation_disposition: u32,
    #[serde(default = "default_stdout_disposition")]
    pub app_stdout_creation_disposition: u32,
    #[serde(default = "default_stderr_disposition")]
    pub app_stderr_creation_disposition: u32,
    #[serde(default = "default_flags")]
    pub app_stdin_flags_and_attributes: u32,
    #[serde(default = "default_flags")]
    pub app_stdout_flags_and_attributes: u32,
    #[serde(default = "default_flags")]
    pub app_stderr_flags_and_attributes: u32,
    pub app_stdout_copy_and_truncate: bool,
    pub app_stderr_copy_and_truncate: bool,
    pub redirect_hook_output: bool,
    pub rotate_files: bool,
    pub rotate_online: bool,
    pub rotate_seconds: u32,
    pub rotate_bytes: u64,
    pub rotate_delay_milliseconds: u32,
    pub timestamp_log: bool,
    pub restart_delay_milliseconds: u32,
    #[serde(default = "default_delay_ms")]
    pub throttle_delay_milliseconds: u32,
    pub stop_method_skip: u32,
    #[serde(default = "default_delay_ms")]
    pub stop_method_console_milliseconds: u32,
    #[serde(default = "default_delay_ms")]
    pub stop_method_window_milliseconds: u32,
    #[serde(default = "default_delay_ms")]
    pub stop_method_threads_milliseconds: u32,
    #[serde(default = "default_true")]
    pub kill_process_tree: bool,
    pub no_console: bool,
    #[serde(default = "default_priority")]
    pub priority: String,
    #[serde(default = "default_affinity")]
    pub affinity: String,
    pub default_exit_action: NssmExitAction,
    pub exit_rules: Vec<NssmExitRule>,
    pub hooks: Vec<NssmHook>,
}

impl Default for NssmServiceConfiguration {
    fn default() -> Self {
        Self {
            name: String::new(),
            display_name: String::new(),
            description: String::new(),
            application: String::new(),
            app_parameters: String::new(),
            app_directory: String::new(),
            service_account: default_service_account(),
            startup_type: NssmStartupType::Automatic,
            interactive: false,
            depend_on_service: Vec::new(),
            depend_on_group: Vec::new(),
            service_environment: Vec::new(),
            environment: Vec::new(),
            environment_extra: Vec::new(),
            app_stdin: String::new(),
            app_stdout: String::new(),
            app_stderr: String::new(),
            app_stdin_share_mode: default_stdin_share(),
            app_stdout_share_mode: default_stdout_share(),
            app_stderr_share_mode: default_stderr_share(),
            app_stdin_creation_disposition: default_stdin_disposition(),
            app_stdout_creation_disposition: default_stdout_disposition(),
            app_stderr_creation_disposition: default_stderr_disposition(),
            app_stdin_flags_and_attributes: default_flags(),
            app_stdout_flags_and_attributes: default_flags(),
            app_stderr_flags_and_attributes: default_flags(),
            app_stdout_copy_and_truncate: false,
            app_stderr_copy_and_truncate: false,
            redirect_hook_output: false,
            rotate_files: false,
            rotate_online: false,
            rotate_seconds: 0,
            rotate_bytes: 0,
            rotate_delay_milliseconds: 0,
            timestamp_log: false,
            restart_delay_milliseconds: 0,
            throttle_delay_milliseconds: default_delay_ms(),
            stop_method_skip: 0,
            stop_method_console_milliseconds: default_delay_ms(),
            stop_method_window_milliseconds: default_delay_ms(),
            stop_method_threads_milliseconds: default_delay_ms(),
            kill_process_tree: true,
            no_console: false,
            priority: default_priority(),
            affinity: default_affinity(),
            default_exit_action: NssmExitAction::Restart,
            exit_rules: Vec::new(),
            hooks: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NssmServiceSnapshot {
    pub name: String,
    pub display_name: String,
    pub description: String,
    pub application: String,
    pub image_path: String,
    pub state: NssmServiceState,
    pub startup_type: NssmStartupType,
    pub process_id: u32,
    pub is_nssm_compatible: bool,
    #[serde(alias = "isManagedByCsharp")]
    pub is_managed_by_c_sharp: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NssmOperationResult {
    pub success: bool,
    pub message: String,
    #[serde(default)]
    pub win32_error: i32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NssmProcessSnapshot {
    pub process_id: u32,
    pub depth: i32,
    pub image_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NssmRegistryValueSnapshot {
    pub name: String,
    pub kind: i32,
    pub string_value: Option<String>,
    pub multi_string_value: Option<Vec<String>>,
    pub dword_value: Option<u32>,
    /// Base64-encoded binary payload matching System.Text.Json `byte[]`.
    #[serde(default, with = "opt_base64")]
    pub binary_value: Option<Vec<u8>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NssmRegistryKeySnapshot {
    pub relative_path: String,
    pub values: Vec<NssmRegistryValueSnapshot>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NssmMigrationSnapshot {
    pub schema_version: i32,
    pub service_name: String,
    pub original_image_path: String,
    pub configuration: NssmServiceConfiguration,
    pub created_at: String,
    #[serde(default)]
    pub state: NssmServiceState,
    #[serde(default)]
    pub registry_keys: Option<Vec<NssmRegistryKeySnapshot>>,
}

mod opt_base64 {
    use serde::{Deserialize, Deserializer, Serializer};

    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

    pub fn serialize<S: Serializer>(
        value: &Option<Vec<u8>>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match value {
            Some(bytes) => serializer.serialize_str(&encode(bytes)),
            None => serializer.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Vec<u8>>, D::Error> {
        struct OptBytesVisitor;

        impl<'de> serde::de::Visitor<'de> for OptBytesVisitor {
            type Value = Option<Vec<u8>>;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("null, base64 string, or byte array")
            }

            fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(None)
            }

            fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(None)
            }

            fn visit_some<D: Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
                d.deserialize_any(BytesVisitor).map(Some)
            }

            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                decode(v).map(Some).map_err(E::custom)
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                let mut out = Vec::new();
                while let Some(b) = seq.next_element::<u8>()? {
                    out.push(b);
                }
                Ok(Some(out))
            }
        }

        struct BytesVisitor;

        impl<'de> serde::de::Visitor<'de> for BytesVisitor {
            type Value = Vec<u8>;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("base64 string or byte array")
            }

            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                decode(v).map_err(E::custom)
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                let mut out = Vec::new();
                while let Some(b) = seq.next_element::<u8>()? {
                    out.push(b);
                }
                Ok(out)
            }
        }

        deserializer.deserialize_option(OptBytesVisitor)
    }

    pub fn encode(input: &[u8]) -> String {
        let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
        for chunk in input.chunks(3) {
            let b0 = chunk[0];
            let b1 = if chunk.len() > 1 { chunk[1] } else { 0 };
            let b2 = if chunk.len() > 2 { chunk[2] } else { 0 };
            out.push(TABLE[(b0 >> 2) as usize] as char);
            out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
            if chunk.len() > 1 {
                out.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
            } else {
                out.push('=');
            }
            if chunk.len() > 2 {
                out.push(TABLE[(b2 & 0x3f) as usize] as char);
            } else {
                out.push('=');
            }
        }
        out
    }

    pub fn decode(input: &str) -> Result<Vec<u8>, &'static str> {
        let bytes = input.as_bytes();
        if bytes.is_empty() {
            return Ok(Vec::new());
        }
        if bytes.len() % 4 != 0 {
            return Err("Invalid base64 length");
        }
        let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
        let mut iter = bytes.chunks_exact(4).enumerate();
        let last_idx = bytes.len() / 4 - 1;
        for (idx, chunk) in &mut iter {
            let v0 = val(chunk[0]).ok_or("Invalid base64 character")?;
            let v1 = val(chunk[1]).ok_or("Invalid base64 character")?;
            let p2 = chunk[2] == b'=';
            let p3 = chunk[3] == b'=';
            if (p2 || p3) && idx != last_idx {
                return Err("Invalid base64 padding position");
            }
            if p2 && !p3 {
                return Err("Invalid base64 padding");
            }
            let v2 = if p2 {
                0
            } else {
                val(chunk[2]).ok_or("Invalid base64 character")?
            };
            let v3 = if p3 {
                0
            } else {
                val(chunk[3]).ok_or("Invalid base64 character")?
            };
            out.push((v0 << 2) | (v1 >> 4));
            if !p2 {
                out.push((v1 << 4) | (v2 >> 2));
            }
            if !p3 {
                out.push((v2 << 6) | v3);
            }
        }
        Ok(out)
    }

    fn val(byte: u8) -> Option<u8> {
        match byte {
            b'A'..=b'Z' => Some(byte - b'A'),
            b'a'..=b'z' => Some(byte - b'a' + 26),
            b'0'..=b'9' => Some(byte - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
}
