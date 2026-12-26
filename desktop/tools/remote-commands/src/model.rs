use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value, json};

pub const MODULE_ID: &str = "android-tools.remote-commands";
pub const PACKAGE_ID: &str = "android-tools-suite";
pub const TOOL_ID: &str = "remote-commands";
pub const ROUTE_WORKSPACE: &str = "workspace";
pub const DEFAULT_HOST: &str = "r743";
pub const DEFAULT_EXTERNAL_EDITOR: &str = "code";
pub const DEFAULT_HISTORY_RETENTION: usize = 500;
pub const MIN_HISTORY_RETENTION: usize = 10;
pub const MAX_HISTORY_RETENTION: usize = 5000;
pub const DEFAULT_SHELL_TIMEOUT_MS: u64 = 120_000;
pub const MIN_SHELL_TIMEOUT_MS: u64 = 1_000;
pub const DEFAULT_SSH_TIMEOUT_SECS: u64 = 30 * 60;
pub const MAX_HISTORY_JSONL_BYTES: u64 = 4 * 1024 * 1024;
pub const MAX_SHELL_OUTPUT_BYTES_PER_STREAM: usize = 256 * 1024;
pub const MAX_SHELL_OUTPUT_LINE_BYTES: usize = 4_096;
pub const MAX_SSH_OUTPUT_BYTES: usize = 512 * 1024;
pub const DEFAULT_CONDA_EXE: &str = "/home/lixr/miniconda3/bin/conda";

// Command IDs matching legacy manifests and runtime modules.
pub const CMD_CATALOG_OPEN: &str = "android-tools.remote-commands.catalog.open";
pub const CMD_HISTORY_OPEN: &str = "android-tools.remote-commands.history.open";
pub const CMD_CATALOG_SUMMARY: &str = "android-tools.remote-commands.catalog.summary";
pub const CMD_HISTORY_SUMMARY: &str = "android-tools.remote-commands.history.summary";
pub const CMD_RUN_PREFIX: &str = "android-tools.remote-commands.run.";
pub const CMD_STATUS: &str = "android-tools.remote-commands.status";
pub const CMD_MODULE_SETTINGS_SCHEMA: &str = "android-tools.remote-commands.settings.schema";
pub const CMD_MODULE_SETTINGS_GET: &str = "android-tools.remote-commands.settings.get";
pub const CMD_MODULE_SETTINGS_APPLY: &str = "android-tools.remote-commands.settings.apply";

// Desktop workspace commands emitted by the UI and supported by backend execute().
pub const CMD_WORKSPACE_LOAD: &str = "remote-commands.workspace.load";
pub const CMD_COMMANDS_VALIDATE: &str = "remote-commands.commands.validate";
pub const CMD_COMMANDS_SAVE: &str = "remote-commands.commands.save";
pub const CMD_SETTINGS_SAVE: &str = "remote-commands.settings.save";
pub const CMD_SESSION_SAVE: &str = "remote-commands.session.save";
pub const CMD_RUN: &str = "remote-commands.run";
pub const CMD_RERUN: &str = "remote-commands.rerun";
pub const CMD_CANCEL: &str = "remote-commands.cancel";
pub const CMD_OUTPUT_POLL: &str = "remote-commands.output.poll";
pub const CMD_HISTORY_CLEAR: &str = "remote-commands.history.clear";
pub const CMD_HISTORY_RESTORE: &str = "remote-commands.history.restore";
pub const CMD_EXTERNAL_EDITOR_OPEN: &str = "remote-commands.external-editor.open";

// Error codes matching MyPowerTools.Protocol.MptErrorCodes.
pub const ERR_NOT_FOUND: &str = "MPT_NOT_FOUND";
pub const ERR_VALIDATION_FAILED: &str = "MPT_VALIDATION_FAILED";
pub const ERR_COMMAND_CANCELLED: &str = "MPT_COMMAND_CANCELLED";
pub const ERR_COMMAND_TIMEOUT: &str = "MPT_COMMAND_TIMEOUT";
pub const ERR_RUNTIME_UNAVAILABLE: &str = "MPT_RUNTIME_UNAVAILABLE";
pub const ERR_SCOPE_DENIED: &str = "MPT_SCOPE_DENIED";
pub const ERR_PERMISSION_REQUIRED: &str = "MPT_PERMISSION_REQUIRED";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteCommandDefinition {
    pub id: String,
    pub label: String,
    pub command: String,
    pub description: String,
    pub command_type: String,
    pub host: String,
    pub input1_label: String,
    pub input1_placeholder: String,
    pub input2_label: String,
    pub input2_placeholder: String,
    pub show_second_input: bool,
}

impl RemoteCommandDefinition {
    pub fn uses_remote_host(&self) -> bool {
        !self.command_type.eq_ignore_ascii_case("py")
    }

    pub fn to_wire_json(&self) -> Value {
        json!({
            "id": self.id,
            "label": self.label,
            "command": self.command,
            "description": self.description,
            "type": self.command_type,
            "host": self.host,
            "input1Label": self.input1_label,
            "input1Placeholder": self.input1_placeholder,
            "input2Label": self.input2_label,
            "input2Placeholder": self.input2_placeholder,
            "showSecondInput": self.show_second_input,
            "usesRemoteHost": self.uses_remote_host(),
        })
    }

    pub fn from_wire_json(value: &Value) -> Option<Self> {
        let obj = value.as_object()?;
        let id = read_str_ci(obj, &["id"])?.trim().to_owned();
        let command = read_str_ci(obj, &["command"])?.to_owned();
        if id.is_empty() || command.is_empty() {
            return None;
        }
        let command_type = read_str_ci(obj, &["type", "commandType"])
            .unwrap_or("shell")
            .to_owned();
        let is_transform = command_type.eq_ignore_ascii_case("py");
        let label = read_str_ci(obj, &["label"])
            .filter(|s| !s.is_empty())
            .unwrap_or(&id)
            .to_owned();
        Some(Self {
            id,
            label,
            command,
            description: read_str_ci(obj, &["description"]).unwrap_or("").to_owned(),
            command_type,
            host: read_str_ci(obj, &["host"]).unwrap_or("").to_owned(),
            input1_label: read_str_ci(obj, &["input1Label", "input1_label"])
                .unwrap_or(if is_transform {
                    "Text input"
                } else {
                    "Primary input"
                })
                .to_owned(),
            input1_placeholder: read_str_ci(obj, &["input1Placeholder", "input1_placeholder"])
                .unwrap_or("Paste or type the command input.")
                .to_owned(),
            input2_label: read_str_ci(obj, &["input2Label", "input2_label"])
                .unwrap_or("Additional input")
                .to_owned(),
            input2_placeholder: read_str_ci(obj, &["input2Placeholder", "input2_placeholder"])
                .unwrap_or("Optional second input.")
                .to_owned(),
            show_second_input: read_bool_ci(obj, &["showSecondInput", "show_second_input"])
                .unwrap_or(false),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteCommandsSettings {
    pub default_host: String,
    pub external_editor: String,
    pub two_pane: bool,
    pub history_retention: usize,
    pub last_host: String,
    pub last_command_index: usize,
    pub known_hosts: String,
}

impl Default for RemoteCommandsSettings {
    fn default() -> Self {
        Self {
            default_host: DEFAULT_HOST.to_owned(),
            external_editor: DEFAULT_EXTERNAL_EDITOR.to_owned(),
            two_pane: false,
            history_retention: DEFAULT_HISTORY_RETENTION,
            last_host: String::new(),
            last_command_index: 0,
            known_hosts: DEFAULT_HOST.to_owned(),
        }
    }
}

impl RemoteCommandsSettings {
    pub fn normalized(&self) -> Self {
        let default_host = if is_valid_host(&self.default_host) {
            self.default_host.trim().to_owned()
        } else {
            DEFAULT_HOST.to_owned()
        };
        let last_host = if is_valid_host(&self.last_host) {
            self.last_host.trim().to_owned()
        } else {
            String::new()
        };
        let mut hosts = Vec::new();
        push_unique_host(&mut hosts, &default_host);
        for host in parse_known_hosts(&self.known_hosts) {
            push_unique_host(&mut hosts, &host);
        }
        push_unique_host(&mut hosts, &last_host);

        let external_editor = self.external_editor.trim();
        let external_editor = if external_editor.is_empty() {
            DEFAULT_EXTERNAL_EDITOR.to_owned()
        } else {
            external_editor.to_owned()
        };

        Self {
            default_host,
            external_editor,
            two_pane: self.two_pane,
            history_retention: self
                .history_retention
                .clamp(MIN_HISTORY_RETENTION, MAX_HISTORY_RETENTION),
            last_host,
            last_command_index: self.last_command_index,
            known_hosts: serialize_known_hosts(&hosts),
        }
    }

    pub fn host_options(&self, commands: &[RemoteCommandDefinition]) -> Vec<String> {
        let mut hosts = Vec::new();
        push_unique_host(&mut hosts, &self.default_host);
        for host in parse_known_hosts(&self.known_hosts) {
            push_unique_host(&mut hosts, &host);
        }
        for cmd in commands {
            push_unique_host(&mut hosts, &cmd.host);
        }
        push_unique_host(&mut hosts, &self.last_host);
        if hosts.is_empty() {
            hosts.push(DEFAULT_HOST.to_owned());
        }
        hosts
    }

    pub fn is_configured_host(&self, host: &str, commands: &[RemoteCommandDefinition]) -> bool {
        if !is_valid_host(host) {
            return false;
        }
        let target = host.trim();
        self.host_options(commands)
            .iter()
            .any(|candidate| candidate.eq_ignore_ascii_case(target))
    }

    /// Serializes using legacy PascalCase keys matching `RemoteCommandsStore.cs`.
    pub fn to_file_json(&self) -> Value {
        let normalized = self.normalized();
        json!({
            "DefaultHost": normalized.default_host,
            "ExternalEditor": normalized.external_editor,
            "TwoPane": normalized.two_pane,
            "HistoryRetention": normalized.history_retention,
            "LastHost": normalized.last_host,
            "LastCommandIndex": normalized.last_command_index,
            "KnownHosts": normalized.known_hosts,
        })
    }

    /// Serializes using camelCase keys for the JSON command wire.
    pub fn to_wire_json(&self) -> Value {
        let normalized = self.normalized();
        json!({
            "defaultHost": normalized.default_host,
            "externalEditor": normalized.external_editor,
            "twoPane": normalized.two_pane,
            "historyRetention": normalized.history_retention,
            "lastHost": normalized.last_host,
            "lastCommandIndex": normalized.last_command_index,
            "knownHosts": normalized.known_hosts,
        })
    }

    /// Reads settings case-insensitively (supports both legacy PascalCase and camelCase).
    pub fn from_json_value(value: &Value) -> Option<Self> {
        let obj = value.as_object()?;
        let defaults = Self::default();
        let default_host = read_opt_str_ci(obj, &["DefaultHost", "defaultHost"])?
            .unwrap_or(&defaults.default_host)
            .to_owned();
        let external_editor = read_opt_str_ci(obj, &["ExternalEditor", "externalEditor"])?
            .unwrap_or(&defaults.external_editor)
            .to_owned();
        let two_pane =
            read_opt_bool_ci(obj, &["TwoPane", "twoPane"])?.unwrap_or(defaults.two_pane);
        let history_retention = read_opt_i64_ci(obj, &["HistoryRetention", "historyRetention"])?
            .map(|n| {
                n.clamp(MIN_HISTORY_RETENTION as i64, MAX_HISTORY_RETENTION as i64) as usize
            })
            .unwrap_or(defaults.history_retention);
        let last_host = read_opt_str_ci(obj, &["LastHost", "lastHost"])?
            .unwrap_or("")
            .to_owned();
        let last_command_index =
            read_opt_i64_ci(obj, &["LastCommandIndex", "lastCommandIndex"])?
                .map(|n| n.max(0) as usize)
                .unwrap_or(0);
        let known_hosts = read_opt_str_ci(obj, &["KnownHosts", "knownHosts"])?
            .unwrap_or(DEFAULT_HOST)
            .to_owned();
        Some(
            Self {
                default_host,
                external_editor,
                two_pane,
                history_retention,
                last_host,
                last_command_index,
                known_hosts,
            }
            .normalized(),
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleSettings {
    pub commands_yaml_path: String,
    pub default_host: String,
    pub shell_execution_mode: String,
    pub history_retention: usize,
}

impl Default for ModuleSettings {
    fn default() -> Self {
        Self {
            commands_yaml_path: "auto".to_owned(),
            default_host: DEFAULT_HOST.to_owned(),
            shell_execution_mode: "explicit".to_owned(),
            history_retention: DEFAULT_HISTORY_RETENTION,
        }
    }
}

impl ModuleSettings {
    pub fn merged(&self, patch: &Map<String, Value>) -> Self {
        let mut next = self.clone();
        if let Some(value) = read_str_ci(patch, &["commandsYamlPath"]) {
            let trimmed = value.trim();
            next.commands_yaml_path = if trimmed.is_empty() {
                "auto".to_owned()
            } else {
                trimmed.to_owned()
            };
        }
        if let Some(value) = read_str_ci(patch, &["defaultHost"]) {
            if is_valid_host(value) {
                next.default_host = value.trim().to_owned();
            }
        }
        if let Some(value) = read_str_ci(patch, &["shellExecutionMode"]) {
            let lower = value.trim().to_ascii_lowercase();
            if lower == "preview" || lower == "explicit" {
                next.shell_execution_mode = lower;
            }
        }
        if let Some(value) = read_i64_ci(patch, &["historyRetention"]) {
            next.history_retention = value.clamp(
                MIN_HISTORY_RETENTION as i64,
                MAX_HISTORY_RETENTION as i64,
            ) as usize;
        }
        next
    }

    pub fn configured_catalog_path(&self) -> Option<&str> {
        let trimmed = self.commands_yaml_path.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("auto") {
            None
        } else {
            Some(trimmed)
        }
    }

    pub fn to_wire_json(&self) -> Value {
        json!({
            "commandsYamlPath": self.commands_yaml_path,
            "defaultHost": self.default_host,
            "shellExecutionMode": self.shell_execution_mode,
            "historyRetention": self.history_retention,
        })
    }

    pub fn schema_json() -> Value {
        json!({
            "type": "object",
            "properties": {
                "commandsYamlPath": { "type": "string", "default": "auto" },
                "defaultHost": { "type": "string", "default": DEFAULT_HOST },
                "shellExecutionMode": {
                    "type": "string",
                    "enum": ["preview", "explicit"],
                    "default": "explicit"
                },
                "historyRetention": {
                    "type": "integer",
                    "minimum": MIN_HISTORY_RETENTION,
                    "maximum": MAX_HISTORY_RETENTION,
                    "default": DEFAULT_HISTORY_RETENTION
                }
            }
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteCommandHistoryItem {
    pub timestamp: String,
    pub label: String,
    pub command: String,
    pub command_type: String,
    pub host: String,
    pub input1: String,
    pub input2: String,
    pub second_input_enabled: bool,
    pub output: String,
}

impl RemoteCommandHistoryItem {
    /// Serializes using legacy PascalCase keys matching `RemoteCommandsStore.cs`.
    pub fn to_file_json(&self) -> Value {
        json!({
            "Timestamp": self.timestamp,
            "Label": self.label,
            "Command": self.command,
            "Type": self.command_type,
            "Host": self.host,
            "Input1": self.input1,
            "Input2": self.input2,
            "SecondInputEnabled": self.second_input_enabled,
            "Output": self.output,
        })
    }

    /// Serializes using camelCase keys for the JSON command wire.
    pub fn to_wire_json(&self) -> Value {
        json!({
            "timestamp": self.timestamp,
            "label": self.label,
            "command": self.command,
            "type": self.command_type,
            "host": self.host,
            "input1": self.input1,
            "input2": self.input2,
            "secondInputEnabled": self.second_input_enabled,
            "output": self.output,
        })
    }

    /// Strictly parses a history row requiring all 9 fields to be present with expected types.
    /// Accepts both legacy PascalCase and camelCase field names.
    pub fn from_json_strict(value: &Value) -> Option<Self> {
        let obj = value.as_object()?;
        Some(Self {
            timestamp: read_str_ci(obj, &["Timestamp", "timestamp"])?.to_owned(),
            label: read_str_ci(obj, &["Label", "label"])?.to_owned(),
            command: read_str_ci(obj, &["Command", "command"])?.to_owned(),
            command_type: read_str_ci(obj, &["Type", "type"])?.to_owned(),
            host: read_str_ci(obj, &["Host", "host"])?.to_owned(),
            input1: read_str_ci(obj, &["Input1", "input1"])?.to_owned(),
            input2: read_str_ci(obj, &["Input2", "input2"])?.to_owned(),
            second_input_enabled: read_bool_ci(obj, &["SecondInputEnabled", "secondInputEnabled"])?,
            output: read_str_ci(obj, &["Output", "output"])?.to_owned(),
        })
    }
}

/// Exact parity with `RemoteCommandHistoryMatcher.Matches`.
pub fn matches_history_command(
    command_label: &str,
    command_text: &str,
    command_type: &str,
    history_label: &str,
    history_command: &str,
    history_type: &str,
) -> bool {
    command_label == history_label
        && command_text == history_command
        && command_type.eq_ignore_ascii_case(history_type)
}

pub fn is_valid_host(host: &str) -> bool {
    let trimmed = host.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') {
        return false;
    }
    !trimmed
        .chars()
        .any(|ch| ch.is_whitespace() || ch.is_control())
}

pub fn parse_known_hosts(text: &str) -> Vec<String> {
    let mut hosts = Vec::new();
    for line in text.replace("\r\n", "\n").split('\n') {
        push_unique_host(&mut hosts, line.trim());
    }
    hosts
}

pub fn serialize_known_hosts(hosts: &[String]) -> String {
    let mut normalized = Vec::new();
    for host in hosts {
        push_unique_host(&mut normalized, host);
    }
    normalized.join("\n")
}

pub fn push_unique_host(hosts: &mut Vec<String>, host: &str) {
    if !is_valid_host(host) {
        return;
    }
    let normalized = host.trim();
    if !hosts.iter().any(|h| h.eq_ignore_ascii_case(normalized)) {
        hosts.push(normalized.to_owned());
    }
}

pub fn read_str_ci<'a>(obj: &'a Map<String, Value>, names: &[&str]) -> Option<&'a str> {
    for name in names {
        if let Some(value) = obj.get(*name) {
            return value.as_str();
        }
    }
    for (key, value) in obj {
        if names.iter().any(|name| key.eq_ignore_ascii_case(name)) {
            return value.as_str();
        }
    }
    None
}

pub fn read_bool_ci(obj: &Map<String, Value>, names: &[&str]) -> Option<bool> {
    for name in names {
        if let Some(value) = obj.get(*name) {
            return value.as_bool();
        }
    }
    for (key, value) in obj {
        if names.iter().any(|name| key.eq_ignore_ascii_case(name)) {
            return value.as_bool();
        }
    }
    None
}

pub fn read_i64_ci(obj: &Map<String, Value>, names: &[&str]) -> Option<i64> {
    for name in names {
        if let Some(value) = obj.get(*name) {
            return value.as_i64();
        }
    }
    for (key, value) in obj {
        if names.iter().any(|name| key.eq_ignore_ascii_case(name)) {
            return value.as_i64();
        }
    }
    None
}

fn find_value_ci<'a>(obj: &'a Map<String, Value>, names: &[&str]) -> Option<&'a Value> {
    for name in names {
        if let Some(value) = obj.get(*name) {
            return Some(value);
        }
    }
    for (key, value) in obj {
        if names.iter().any(|name| key.eq_ignore_ascii_case(name)) {
            return Some(value);
        }
    }
    None
}

/// Returns `Some(None)` if absent or null, `Some(Some(s))` if string, `None` if wrong JSON type.
fn read_opt_str_ci<'a>(obj: &'a Map<String, Value>, names: &[&str]) -> Option<Option<&'a str>> {
    match find_value_ci(obj, names) {
        None | Some(Value::Null) => Some(None),
        Some(Value::String(s)) => Some(Some(s.as_str())),
        Some(_) => None,
    }
}

/// Returns `Some(None)` if absent or null, `Some(Some(b))` if bool, `None` if wrong JSON type.
fn read_opt_bool_ci(obj: &Map<String, Value>, names: &[&str]) -> Option<Option<bool>> {
    match find_value_ci(obj, names) {
        None | Some(Value::Null) => Some(None),
        Some(Value::Bool(b)) => Some(Some(*b)),
        Some(_) => None,
    }
}

/// Returns `Some(None)` if absent or null, `Some(Some(n))` if integer, `None` if wrong JSON type.
fn read_opt_i64_ci(obj: &Map<String, Value>, names: &[&str]) -> Option<Option<i64>> {
    match find_value_ci(obj, names) {
        None | Some(Value::Null) => Some(None),
        Some(Value::Number(n)) => n.as_i64().map(Some),
        Some(_) => None,
    }
}

pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn now_unix_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

/// Formats UTC epoch seconds as `"YYYY-MM-DD HH:MM:SS"`.
pub fn format_timestamp_utc(unix_secs: u64) -> String {
    let (year, month, day, hour, minute, second) = civil_from_unix_secs(unix_secs);
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}")
}

/// Formats UTC epoch seconds as `"YYYY-MM-DDTHH:MM:SSZ"`.
pub fn format_rfc3339_utc(unix_secs: u64) -> String {
    let (year, month, day, hour, minute, second) = civil_from_unix_secs(unix_secs);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

/// Formats UTC epoch seconds as `"HH:MM:SS"`.
pub fn format_hms_utc(unix_secs: u64) -> String {
    let (_, _, _, hour, minute, second) = civil_from_unix_secs(unix_secs);
    format!("{hour:02}:{minute:02}:{second:02}")
}

/// Howard Hinnant's civil-from-days algorithm (UTC, proleptic Gregorian calendar).
fn civil_from_unix_secs(unix_secs: u64) -> (i64, u32, u32, u32, u32, u32) {
    let days = (unix_secs / 86_400) as i64;
    let rem = (unix_secs % 86_400) as u32;
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);

    (year, m as u32, d as u32, hour, minute, second)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_validation_matches_legacy_rules() {
        assert!(is_valid_host("r743"));
        assert!(is_valid_host("user@host.example.com"));
        assert!(!is_valid_host(""));
        assert!(!is_valid_host("   "));
        assert!(!is_valid_host("-oProxyCommand=unsafe"));
        assert!(!is_valid_host("host with space"));
        assert!(!is_valid_host("host\nline"));
    }

    #[test]
    fn settings_normalization_and_round_trip() {
        let raw = RemoteCommandsSettings {
            default_host: " lab-01 ".to_owned(),
            external_editor: "   ".to_owned(),
            two_pane: true,
            history_retention: 99_999,
            last_host: "lab-02".to_owned(),
            last_command_index: 3,
            known_hosts: "lab-01\nLAB-01\n-bad\nlab-03".to_owned(),
        };
        let normalized = raw.normalized();
        assert_eq!(normalized.default_host, "lab-01");
        assert_eq!(normalized.external_editor, "code");
        assert_eq!(normalized.history_retention, 5000);
        assert_eq!(normalized.known_hosts, "lab-01\nlab-03\nlab-02");

        let file_json = normalized.to_file_json();
        let parsed = RemoteCommandsSettings::from_json_value(&file_json).unwrap();
        assert_eq!(parsed, normalized);

        let wire_json = normalized.to_wire_json();
        let parsed_wire = RemoteCommandsSettings::from_json_value(&wire_json).unwrap();
        assert_eq!(parsed_wire, normalized);
    }

    #[test]
    fn history_matcher_matches_exact_label_command_and_ci_type() {
        assert!(matches_history_command(
            "Build project",
            "./build.sh",
            "SSH",
            "Build project",
            "./build.sh",
            "ssh",
        ));
        assert!(!matches_history_command(
            "Build project",
            "./build-v2.sh",
            "ssh",
            "Build project",
            "./build.sh",
            "ssh",
        ));
    }

    #[test]
    fn timestamp_formatting_is_exact() {
        assert_eq!(format_timestamp_utc(0), "1970-01-01 00:00:00");
        assert_eq!(format_rfc3339_utc(1_700_000_000), "2023-11-14T22:13:20Z");
        assert_eq!(format_hms_utc(3_661), "01:01:01");
    }
}
