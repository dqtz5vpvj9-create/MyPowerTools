//! Shared data models, presentation helpers, deduplication rules, and wire
//! protocol parsers for Remote Notifications.
//!
//! Kept free of heavy backend or UI dependencies so both `backend` and `ui`
//! feature builds share identical semantics and wire compatibility with the
//! legacy .NET desktop integration and NotifyApp Android client.

use std::collections::{HashSet, VecDeque};

use serde::{Deserialize, Deserializer, Serialize, de};

pub(crate) fn deserialize_null_as_empty_string<'de, D>(
    deserializer: D,
) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Option::<String>::deserialize(deserializer)?.unwrap_or_default())
}

pub(crate) fn deserialize_string_or_number_or_null<'de, D>(
    deserializer: D,
) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(deserialize_opt_string_or_number(deserializer)?.unwrap_or_default())
}

pub(crate) fn deserialize_opt_string_or_number<'de, D>(
    deserializer: D,
) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    struct StringOrNumberVisitor;

    impl<'de> de::Visitor<'de> for StringOrNumberVisitor {
        type Value = Option<String>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a string, number, or null")
        }

        fn visit_none<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_unit<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_some<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
        where
            D: Deserializer<'de>,
        {
            deserializer.deserialize_any(self)
        }

        fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
            Ok(Some(v.to_owned()))
        }

        fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
            Ok(Some(v))
        }

        fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
            Ok(Some(v.to_string()))
        }

        fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
            Ok(Some(v.to_string()))
        }

        fn visit_f64<E>(self, v: f64) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            if v.is_finite() {
                Ok(Some(v.to_string()))
            } else {
                Err(E::custom("timestamp number must be finite"))
            }
        }
    }

    deserializer.deserialize_option(StringOrNumberVisitor)
}

pub const TOOL_ID: &str = "remote-notifications";
pub const MODULE_ID: &str = "android-tools.notifications";
pub const PACKAGE_ID: &str = "android-tools-suite";
pub const PRIMARY_ROUTE_ID: &str = "inbox";
pub const SERVICE_UNIT_ID: &str = "remote-notifications.service";
pub const DEFAULT_PIPE_NAME: &str = "remote-notifications.core";
pub const APP_USER_MODEL_ID: &str = "MyPowerTools.Desktop";
pub const PROTOCOL_SCHEME: &str = "mypowertools";
pub const ACTIVATION_ARG_NAME: &str = "--remote-notification-activation";

pub const DEFAULT_PROTOCOL: &str = "https";
pub const DEFAULT_HOST: &str = "message.lixinrui000.cn";
pub const DEFAULT_PORT: u16 = 8888;
pub const DEFAULT_CHANNEL: &str = "default";
pub const DEFAULT_POLL_INTERVAL_SECONDS: u32 = 5;
pub const DEFAULT_PRIVATE_KEY_PATH: &str = "~/.ssh/id_ed25519";

pub const FILTER_ALL: &str = "__all__";
pub const UNLABELED: &str = "(unlabeled)";
pub const CLAUDE_TASK_LABEL: &str = "Claude Task";
pub const TASK_COMPLETED_TEXT: &str = "Task completed";
pub const QUOTED_REQUEST_REFERENCE_HEADING: &str = "For reference";
pub const SYSTEM_HEALTH_LABEL_PREFIX: &str = "CHRS 健康";
pub const MAXIMUM_MESSAGES: usize = 500;
pub const MAXIMUM_RECENT_HASHES: usize = 200;
pub const MAXIMUM_SEEN_MESSAGE_IDS: usize = 5000;
pub const CLAUDE_DUPLICATE_WINDOW_SECONDS: i64 = 15 * 60;
pub const CODEX_CAMPAIGN_CALLBACK_MARKER: &str = "[AutoDroid Campaign callback subagent]";

/// Exact source identities confirmed from Claude's explicit task-notification
/// ancestry. Repairs records written before `content_kind=agent_internal`.
pub const HISTORICAL_CLAUDE_INTERNAL_EVENT_IDS: &[&str] = &[
    "d814dbaf-30a9-4fb4-a009-c0b178a39b39",
    "6c132e39-35af-4b8e-b5b1-269f78853985",
    "d3ff8b80-ad87-4dee-bc19-0429a8e15912",
    "6e2820e0-2a3e-48f3-a489-8b1c25a9d875",
    "8d2da7e9-e2e0-4308-a99e-9d98e1c3abd2",
    "038a6a87-8162-4f66-96d7-7b4d46ebf12d",
    "7235671c-a2e9-4716-8806-3938c401c2a8",
];

/// Persisted notification record. Serializes with PascalCase keys matching the
/// legacy `history.json` written by `RemoteNotificationsLegacyStore`, while
/// accepting PascalCase, camelCase, and snake_case on deserialization.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct RemoteNotificationRecord {
    #[serde(
        default,
        alias = "id",
        alias = "message_id",
        alias = "MessageId",
        deserialize_with = "deserialize_null_as_empty_string"
    )]
    pub id: String,
    #[serde(
        default,
        alias = "channel",
        deserialize_with = "deserialize_null_as_empty_string"
    )]
    pub channel: String,
    #[serde(
        default,
        alias = "message",
        deserialize_with = "deserialize_null_as_empty_string"
    )]
    pub message: String,
    #[serde(
        default,
        alias = "icon",
        deserialize_with = "deserialize_null_as_empty_string"
    )]
    pub icon: String,
    #[serde(
        default,
        alias = "timestamp",
        deserialize_with = "deserialize_string_or_number_or_null"
    )]
    pub timestamp: String,
    #[serde(
        default,
        alias = "serverTimestamp",
        alias = "server_timestamp",
        deserialize_with = "deserialize_string_or_number_or_null"
    )]
    pub server_timestamp: String,
    #[serde(
        default,
        alias = "sessionId",
        alias = "session_id",
        deserialize_with = "deserialize_null_as_empty_string"
    )]
    pub session_id: String,
    #[serde(
        default,
        alias = "sessionName",
        alias = "session_name",
        deserialize_with = "deserialize_null_as_empty_string"
    )]
    pub session_name: String,
    #[serde(
        default,
        alias = "sourceClient",
        alias = "source_client",
        deserialize_with = "deserialize_null_as_empty_string"
    )]
    pub source_client: String,
    #[serde(
        default,
        alias = "sourceEventId",
        alias = "source_event_id",
        deserialize_with = "deserialize_null_as_empty_string"
    )]
    pub source_event_id: String,
    #[serde(
        default,
        alias = "sourceMessageId",
        alias = "source_message_id",
        deserialize_with = "deserialize_null_as_empty_string"
    )]
    pub source_message_id: String,
    #[serde(
        default,
        alias = "contentKind",
        alias = "content_kind",
        deserialize_with = "deserialize_null_as_empty_string"
    )]
    pub content_kind: String,
    #[serde(
        default,
        alias = "stopReason",
        alias = "stop_reason",
        deserialize_with = "deserialize_null_as_empty_string"
    )]
    pub stop_reason: String,
}

impl RemoteNotificationRecord {
    /// Returns the raw timestamp used for chronological sorting (`server_timestamp`
    /// preferred over client `timestamp`).
    pub fn sort_timestamp(&self) -> &str {
        if !self.server_timestamp.trim().is_empty() {
            &self.server_timestamp
        } else {
            &self.timestamp
        }
    }

    /// Normalizes blank `channel` and `icon` fields to protocol defaults.
    pub fn normalized(mut self, default_channel: &str) -> Self {
        if self.channel.trim().is_empty() {
            self.channel = if default_channel.trim().is_empty() {
                DEFAULT_CHANNEL.to_owned()
            } else {
                default_channel.trim().to_owned()
            };
        }
        if self.icon.trim().is_empty() {
            self.icon = "info".to_owned();
        }
        self
    }

    /// Computes the stable ID (`id` when present, otherwise `fallback_id`).
    #[cfg(feature = "backend")]
    pub fn stable_id(&self) -> String {
        if !self.id.trim().is_empty() {
            self.id.clone()
        } else {
            self.fallback_id()
        }
    }

    /// Computes the legacy deterministic fallback ID:
    /// `"n" + lowercase_hex(SHA1(channel + '\0' + message + '\0' + icon + '\0' + timestamp))[..24]`.
    #[cfg(feature = "backend")]
    pub fn fallback_id(&self) -> String {
        use sha1::{Digest, Sha1};

        let channel = if self.channel.trim().is_empty() {
            DEFAULT_CHANNEL
        } else {
            &self.channel
        };
        let icon = if self.icon.trim().is_empty() {
            "info"
        } else {
            &self.icon
        };
        let mut hasher = Sha1::new();
        hasher.update(channel.as_bytes());
        hasher.update([0u8]);
        hasher.update(self.message.as_bytes());
        hasher.update([0u8]);
        hasher.update(icon.as_bytes());
        hasher.update([0u8]);
        hasher.update(self.timestamp.as_bytes());
        let digest = hasher.finalize();
        let hex = encode_hex_lower(&digest);
        format!("n{}", &hex[..24])
    }

    /// Computes the Android NotifyApp (`NotificationRepository.kt`) semantic dedup key
    /// for Claude transcript events:
    /// `"claude-event:<session_id>:<source_message_id>:<source_event_id>:<sha256(message.trim())[..24]>"`.
    /// Returns `None` when the record is not a Claude event carrying a session ID and
    /// at least one of `source_event_id` or `source_message_id`.
    #[cfg(feature = "backend")]
    pub fn claude_semantic_event_key(&self) -> Option<String> {
        use sha2::{Digest, Sha256};

        if !self.source_client.trim().eq_ignore_ascii_case("claude") {
            return None;
        }
        if self.session_id.trim().is_empty() {
            return None;
        }
        if self.source_event_id.trim().is_empty() && self.source_message_id.trim().is_empty() {
            return None;
        }
        let digest = Sha256::digest(self.message.trim().as_bytes());
        let hex = encode_hex_lower(&digest);
        Some(format!(
            "claude-event:{}:{}:{}:{}",
            self.session_id,
            self.source_message_id,
            self.source_event_id,
            &hex[..24]
        ))
    }
}

/// Product settings stored at `<data_root>/settings.json` (camelCase JSON).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteNotificationSettings {
    #[serde(default = "default_protocol", alias = "Protocol", alias = "serverProtocol")]
    pub protocol: String,
    #[serde(default = "default_host", alias = "Host", alias = "serverHost")]
    pub host: String,
    #[serde(default = "default_port", alias = "Port", alias = "serverPort")]
    pub port: u16,
    #[serde(default = "default_channel", alias = "Channel", alias = "defaultChannel")]
    pub channel: String,
    #[serde(default = "default_poll_interval", alias = "PollIntervalSeconds")]
    pub poll_interval_seconds: u32,
    #[serde(default = "default_private_key_path", alias = "PrivateKeyPath")]
    pub private_key_path: String,
    #[serde(default, alias = "KeepWindowsBanners")]
    pub keep_windows_banners: bool,
}

fn default_protocol() -> String {
    DEFAULT_PROTOCOL.to_owned()
}
fn default_host() -> String {
    DEFAULT_HOST.to_owned()
}
fn default_port() -> u16 {
    DEFAULT_PORT
}
fn default_channel() -> String {
    DEFAULT_CHANNEL.to_owned()
}
fn default_poll_interval() -> u32 {
    DEFAULT_POLL_INTERVAL_SECONDS
}
fn default_private_key_path() -> String {
    DEFAULT_PRIVATE_KEY_PATH.to_owned()
}

impl Default for RemoteNotificationSettings {
    fn default() -> Self {
        Self {
            protocol: default_protocol(),
            host: default_host(),
            port: default_port(),
            channel: default_channel(),
            poll_interval_seconds: default_poll_interval(),
            private_key_path: default_private_key_path(),
            keep_windows_banners: false,
        }
    }
}

impl RemoteNotificationSettings {
    pub fn endpoint(&self) -> String {
        format!("{}://{}:{}", self.protocol, self.host, self.port)
    }

    pub fn normalize(&self) -> Self {
        Self {
            protocol: self.protocol.trim().to_ascii_lowercase(),
            host: self.host.trim().to_owned(),
            port: self.port,
            channel: self.channel.trim().to_owned(),
            poll_interval_seconds: self.poll_interval_seconds,
            private_key_path: self.private_key_path.trim().to_owned(),
            keep_windows_banners: self.keep_windows_banners,
        }
    }

    /// Validates settings matching `RemoteNotificationSettings.Validate()` in C#.
    pub fn validate(&self) -> Result<Self, String> {
        let s = self.normalize();
        if s.protocol != "http" && s.protocol != "https" {
            return Err("Protocol must be http or https.".to_owned());
        }
        if s.host.is_empty()
            || s.host.chars().any(char::is_whitespace)
            || s.host.contains('/')
            || s.host.contains('\\')
        {
            return Err(
                "Host must contain a DNS name or IP address without a scheme or path.".to_owned(),
            );
        }
        if s.port == 0 {
            return Err("Port must be between 1 and 65535.".to_owned());
        }
        if s.channel.is_empty()
            || s.channel.chars().count() > 128
            || s.channel.chars().any(char::is_control)
        {
            return Err("Channel must contain 1 to 128 printable characters.".to_owned());
        }
        if !(5..=3600).contains(&s.poll_interval_seconds) {
            return Err("Poll interval must be between 5 and 3600 seconds.".to_owned());
        }
        if s.private_key_path.is_empty() {
            return Err("SSH private key path is required.".to_owned());
        }
        if s.private_key_path.chars().any(char::is_control) {
            return Err("SSH private key path is invalid: contains control character.".to_owned());
        }
        if s.private_key_path.to_ascii_uppercase().contains("PRIVATE KEY") {
            return Err(
                "SSH private key path must be a file path, not private key material.".to_owned(),
            );
        }
        Ok(s)
    }
}

/// Snapshot loaded from `history.json` paired with `keepWindowsBanners`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RemoteNotificationsSnapshot {
    pub messages_oldest_first: Vec<RemoteNotificationRecord>,
    pub known_labels: Vec<String>,
    pub filter_label: Option<String>,
    pub persistent_windows_toasts: bool,
    pub seen_message_ids: Vec<String>,
}

/// Result of a single signed HTTP pull.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullResult {
    pub state: String,
    pub notifications: Vec<RemoteNotificationRecord>,
    pub error: String,
}

impl PullResult {
    pub fn is_success(&self) -> bool {
        self.state == "ok" || self.state == "idle"
    }
}

/// Result of splitting a leading quote block or trailing `For reference:` appendix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuotedRequestParts {
    pub reply_body: String,
    pub quoted_request: String,
}

/// Extracts the `[label]` prefix from the start of a message or any line start.
/// Returns `"(unlabeled)"` when no valid non-empty bracketed label exists.
pub fn extract_label(message: &str) -> String {
    if message.is_empty() {
        return UNLABELED.to_owned();
    }
    let bytes = message.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'[' {
            let is_line_start = i == 0 || bytes[i - 1] == b'\n' || bytes[i - 1] == b'\r';
            if is_line_start
                && let Some(rel_close) = message[i + 1..].find(']')
                && rel_close > 0
            {
                return message[i + 1..i + 1 + rel_close].to_owned();
            }
        }
        i += 1;
    }
    UNLABELED.to_owned()
}

/// Removes a leading `[label]` prefix if present and returns the trimmed body.
pub fn strip_label_prefix(message: &str) -> &str {
    let label = extract_label(message);
    if label != UNLABELED {
        let prefix = format!("[{label}]");
        if let Some(rest) = message.strip_prefix(&prefix) {
            return rest.trim_start();
        }
    }
    message
}

/// Strips a leading quoted request block or trailing `For reference:` appendix.
pub fn strip_leading_quoted_request(message: &str) -> String {
    split_quoted_request(message).reply_body
}

/// Splits an inbox message into `(reply_body, quoted_request)` matching desktop
/// `RemoteNotificationsLegacyStore.SplitQuotedRequest` and NotifyApp.
pub fn split_quoted_request(message: &str) -> QuotedRequestParts {
    if message.is_empty() {
        return QuotedRequestParts {
            reply_body: String::new(),
            quoted_request: String::new(),
        };
    }

    let normalized = message.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> = normalized.split('\n').collect();
    let mut body_start = 0usize;
    let mut leading_quote = String::new();
    let mut index = 0usize;
    while index < lines.len() && is_markdown_quote_line(lines[index]) {
        index += 1;
    }

    if index > 0 {
        let mut after_quotes = index;
        while after_quotes < lines.len() && lines[after_quotes].trim().is_empty() {
            after_quotes += 1;
        }
        let remainder = lines[after_quotes..].join("\n");
        if extract_label(&remainder) != UNLABELED {
            leading_quote = lines[..index].join("\n").trim_end().to_owned();
            body_start = after_quotes;
        }
    }

    let body_lines = &lines[body_start..];
    let (reply_lines, trailing_quote) = split_trailing_reference_appendix(body_lines);
    let reply_body = reply_lines.join("\n").trim_end().to_owned();
    let quoted_request = if !trailing_quote.is_empty() {
        trailing_quote
    } else {
        leading_quote
    };
    QuotedRequestParts {
        reply_body,
        quoted_request,
    }
}

/// Re-attaches a quoted request as a trailing `For reference:` appendix.
pub fn attach_quoted_request(reply_body: &str, quoted_request: &str) -> String {
    let body = reply_body.trim_end();
    let quote = quoted_request.trim();
    if quote.is_empty() {
        return body.to_owned();
    }
    format!("{body}\n\n---\n\n{QUOTED_REQUEST_REFERENCE_HEADING}:\n\n{quote}")
}

fn split_trailing_reference_appendix<'a>(lines: &'a [&'a str]) -> (&'a [&'a str], String) {
    let mut end = lines.len();
    while end > 0 && lines[end - 1].trim().is_empty() {
        end -= 1;
    }
    let quote_end = end;
    let mut quote_start = end;
    while quote_start > 0 && is_markdown_quote_line(lines[quote_start - 1]) {
        quote_start -= 1;
    }
    if quote_start == quote_end {
        return (lines, String::new());
    }

    let mut before_quotes = quote_start;
    while before_quotes > 0 && lines[before_quotes - 1].trim().is_empty() {
        before_quotes -= 1;
    }
    if before_quotes == 0 || !is_reference_heading(lines[before_quotes - 1]) {
        return (lines, String::new());
    }

    let mut cut = before_quotes - 1;
    while cut > 0 && lines[cut - 1].trim().is_empty() {
        cut -= 1;
    }
    if cut > 0 && is_horizontal_rule(lines[cut - 1]) {
        cut -= 1;
        while cut > 0 && lines[cut - 1].trim().is_empty() {
            cut -= 1;
        }
    }

    let trailing = lines[quote_start..quote_end].join("\n").trim_end().to_owned();
    (&lines[..cut], trailing)
}

fn is_markdown_quote_line(line: &str) -> bool {
    line.trim_start().starts_with('>')
}

fn is_horizontal_rule(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.len() >= 3
        && (trimmed.chars().all(|c| c == '-')
            || trimmed.chars().all(|c| c == '*')
            || trimmed.chars().all(|c| c == '_'))
}

fn is_reference_heading(line: &str) -> bool {
    let mut trimmed = line.trim();
    while let Some(rest) = trimmed.strip_prefix('#') {
        trimmed = rest.trim_start();
    }
    trimmed = trimmed.trim_matches(|c| c == '*' || c == '_').trim();
    if let Some(rest) = trimmed.strip_suffix(':').or_else(|| trimmed.strip_suffix('：')) {
        trimmed = rest.trim_end();
    }
    trimmed = trimmed.trim_matches(['*','_']).trim();
    trimmed.eq_ignore_ascii_case(QUOTED_REQUEST_REFERENCE_HEADING) || trimmed == "原文仅供参考"
}

/// Formats the inbox display message matching desktop `RemoteNotificationMessageViewModel.DisplayMessage`:
/// splits leading/trailing quotes, removes a redundant leading `[label]` prefix, and re-attaches
/// any quoted request as a trailing `For reference:` appendix without double-wrapping.
pub fn format_display_message(message: &str) -> String {
    let parts = split_quoted_request(message);
    let label = extract_label(&parts.reply_body);
    let body = if label != UNLABELED {
        let prefix = format!("[{label}]");
        parts
            .reply_body
            .strip_prefix(&prefix)
            .map(str::trim_start)
            .unwrap_or(&parts.reply_body)
    } else {
        parts.reply_body.as_str()
    };
    attach_quoted_request(body, &parts.quoted_request)
}

pub fn is_claude_task_notification(record: &RemoteNotificationRecord) -> bool {
    let stripped = strip_leading_quoted_request(&record.message);
    extract_label(&stripped) == CLAUDE_TASK_LABEL
}

pub fn is_task_completed_record(record: &RemoteNotificationRecord) -> bool {
    let source = record.source_client.trim();
    let icon = record.icon.trim();
    let is_claude_family = source.eq_ignore_ascii_case("claude")
        || source.eq_ignore_ascii_case("cursor")
        || icon.eq_ignore_ascii_case("claude")
        || icon.eq_ignore_ascii_case("cursor");
    if !is_claude_family {
        return false;
    }
    let stripped = strip_leading_quoted_request(&record.message);
    let body = strip_label_prefix(stripped.trim());
    body.eq_ignore_ascii_case(TASK_COMPLETED_TEXT)
        || body.eq_ignore_ascii_case(&format!("{TASK_COMPLETED_TEXT}."))
}

pub fn is_internal_agent_communication(record: &RemoteNotificationRecord) -> bool {
    let kind = record.content_kind.trim();
    kind.eq_ignore_ascii_case("agent_internal")
        || kind.eq_ignore_ascii_case("claude_agent_internal")
}

pub fn is_system_health_record(record: &RemoteNotificationRecord) -> bool {
    if record
        .content_kind
        .trim()
        .eq_ignore_ascii_case("system_health")
    {
        return true;
    }
    record
        .source_client
        .trim()
        .eq_ignore_ascii_case("chris-health")
        && record
            .message
            .trim_start()
            .strip_prefix('[')
            .is_some_and(|rest| rest.starts_with(SYSTEM_HEALTH_LABEL_PREFIX))
}

/// Returns `true` for records that belong in the user-facing inbox (excluding
/// internal agent communications and historical internal callbacks).
pub fn is_visible_inbox_record(record: &RemoteNotificationRecord) -> bool {
    !is_internal_agent_communication(record)
        && !is_historical_claude_internal_event(record)
        && !is_historical_codex_internal_callback(record)
}

/// Returns the suppression reason if a record must not raise an OS banner,
/// matching `RemoteNotificationAndroidBanner` and `RemoteNotificationWindowsToastPublisher`.
pub fn banner_suppression_reason(record: &RemoteNotificationRecord) -> Option<&'static str> {
    if is_system_health_record(record) {
        return Some("silent-system-health");
    }
    if is_claude_task_notification(record) {
        return Some("silent-claude-task");
    }
    if !is_visible_inbox_record(record) {
        return Some("silent-agent-internal");
    }
    None
}

pub fn is_historical_claude_internal_event(record: &RemoteNotificationRecord) -> bool {
    if !record.source_client.trim().eq_ignore_ascii_case("claude") {
        return false;
    }
    let event_id = record.source_event_id.trim();
    HISTORICAL_CLAUDE_INTERNAL_EVENT_IDS
        .iter()
        .any(|id| id.eq_ignore_ascii_case(event_id))
}

pub fn is_historical_codex_internal_callback(record: &RemoteNotificationRecord) -> bool {
    record.message.contains(CODEX_CAMPAIGN_CALLBACK_MARKER)
}

fn append_task_completed(message: &str) -> String {
    let parts = split_quoted_request(message);
    let reply = parts.reply_body.trim_end();
    if reply.is_empty()
        || reply
            .to_ascii_lowercase()
            .ends_with(&TASK_COMPLETED_TEXT.to_ascii_lowercase())
    {
        return attach_quoted_request(reply, &parts.quoted_request);
    }
    attach_quoted_request(&format!("{reply}\n\n{TASK_COMPLETED_TEXT}"), &parts.quoted_request)
}

fn claude_duplicate_key(record: &RemoteNotificationRecord) -> Option<String> {
    let source = record.source_client.trim();
    let icon = record.icon.trim();
    if !source.eq_ignore_ascii_case("claude") && !icon.eq_ignore_ascii_case("claude") {
        return None;
    }
    let session = record.session_id.trim();
    if session.is_empty() {
        return None;
    }
    let stripped = strip_leading_quoted_request(&record.message);
    let body = strip_label_prefix(stripped.trim());
    if body.trim().is_empty() {
        return None;
    }
    Some(format!("{session}\0{body}"))
}

/// Parses an RFC 3339 / ISO 8601 timestamp (allowing whitespace and missing
/// offset, assumed UTC) or numeric Unix epoch timestamp (10-digit seconds with
/// optional fractional part, or 12-13 digit milliseconds matching Android
/// `NotificationHistoryJson`) into UTC Unix epoch milliseconds. Pure Rust so both
/// `backend` and `ui` feature builds share identical sorting and relative-time behavior.
pub fn parse_timestamp_epoch_ms(value: &str) -> Option<i64> {
    let s = value.trim();
    if let Some(ms) = parse_unix_epoch_ms(s) {
        return Some(ms);
    }
    if s.len() < 10 {
        return None;
    }
    let bytes = s.as_bytes();
    let year: i64 = s.get(0..4)?.parse().ok()?;
    let sep1 = *bytes.get(4)?;
    if sep1 != b'-' && sep1 != b'/' {
        return None;
    }
    let month: u32 = s.get(5..7)?.parse().ok()?;
    let sep2 = *bytes.get(7)?;
    if sep2 != b'-' && sep2 != b'/' {
        return None;
    }
    let day: u32 = s.get(8..10)?.parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let max_day = days_in_month(year, month);
    if day > max_day {
        return None;
    }

    let rest = s[10..].trim_start();
    let (hour, minute, second, millis, tz_rest) = if rest.is_empty() {
        (0u32, 0u32, 0u32, 0i64, "")
    } else {
        let rest = rest
            .strip_prefix('T')
            .or_else(|| rest.strip_prefix('t'))
            .unwrap_or(rest)
            .trim_start();
        if rest.len() < 5 {
            return None;
        }
        let hour: u32 = rest.get(0..2)?.parse().ok()?;
        if *rest.as_bytes().get(2)? != b':' {
            return None;
        }
        let minute: u32 = rest.get(3..5)?.parse().ok()?;
        let mut cursor = 5usize;
        let (second, millis) = if rest.as_bytes().get(cursor) == Some(&b':') {
            let sec: u32 = rest.get(cursor + 1..cursor + 3)?.parse().ok()?;
            cursor += 3;
            let mut ms = 0i64;
            if rest.as_bytes().get(cursor) == Some(&b'.') {
                cursor += 1;
                let frac_start = cursor;
                while cursor < rest.len() && rest.as_bytes()[cursor].is_ascii_digit() {
                    cursor += 1;
                }
                let frac = &rest[frac_start..cursor];
                let mut padded = [b'0'; 3];
                for (dst, src) in padded.iter_mut().zip(frac.bytes()) {
                    *dst = src;
                }
                ms = std::str::from_utf8(&padded).ok()?.parse::<i64>().ok()?;
            }
            (sec, ms)
        } else {
            (0, 0)
        };
        if hour > 23 || minute > 59 || second > 60 {
            return None;
        }
        (hour, minute, second.min(59), millis, rest[cursor..].trim())
    };

    let offset_secs: i64 = if tz_rest.is_empty() || tz_rest.eq_ignore_ascii_case("Z") {
        0
    } else {
        let sign: i64 = if tz_rest.starts_with('+') {
            1
        } else if tz_rest.starts_with('-') {
            -1
        } else {
            return None;
        };
        let tz = &tz_rest[1..];
        let (tz_h, tz_m) = if let Some((h, m)) = tz.split_once(':') {
            (h.parse::<i64>().ok()?, m.parse::<i64>().ok()?)
        } else if tz.len() == 4 {
            (
                tz[..2].parse::<i64>().ok()?,
                tz[2..4].parse::<i64>().ok()?,
            )
        } else if tz.len() == 2 {
            (tz.parse::<i64>().ok()?, 0)
        } else {
            return None;
        };
        if tz_h > 23 || tz_m > 59 {
            return None;
        }
        sign * (tz_h * 3600 + tz_m * 60)
    };

    let days = days_from_civil(year, month, day);
    let secs = days * 86_400 + i64::from(hour) * 3600 + i64::from(minute) * 60 + i64::from(second)
        - offset_secs;
    Some(secs * 1000 + millis)
}

fn parse_unix_epoch_ms(s: &str) -> Option<i64> {
    if s.is_empty() {
        return None;
    }
    if let Some((secs_str, frac_str)) = s.split_once('.') {
        if (9..=11).contains(&secs_str.len())
            && secs_str.bytes().all(|b| b.is_ascii_digit())
            && !frac_str.is_empty()
            && frac_str.bytes().all(|b| b.is_ascii_digit())
        {
            let secs: i64 = secs_str.parse().ok()?;
            let mut padded = [b'0'; 3];
            for (dst, src) in padded.iter_mut().zip(frac_str.bytes()) {
                *dst = src;
            }
            let ms: i64 = std::str::from_utf8(&padded).ok()?.parse().ok()?;
            return secs.checked_mul(1000)?.checked_add(ms);
        }
        return None;
    }
    if !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    // 10 digits covers Unix seconds 2001-09-09..2286-11-20 (avoids 8-digit YYYYMMDD).
    if s.len() == 10 {
        let secs: i64 = s.parse().ok()?;
        return secs.checked_mul(1000);
    }
    // 12-13 digits covers Unix milliseconds 1973-03-03..2286-11-20 (avoids 14-digit YYYYMMDDHHMMSS).
    if s.len() == 12 || s.len() == 13 {
        return s.parse::<i64>().ok();
    }
    None
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 30,
    }
}

/// Howard Hinnant's civil-to-days algorithm (days since 1970-01-01).
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let m = i64::from(m);
    let d = i64::from(d);
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Collapses bursty Claude Stop hook replays within a 15-minute window for the
/// same `(session_id, body)` tuple and sorts ascending by `(timestamp, id)`.
pub fn collapse_claude_stop_duplicates(
    messages_oldest_first: &[RemoteNotificationRecord],
) -> Vec<RemoteNotificationRecord> {
    if messages_oldest_first.len() < 2 {
        return messages_oldest_first.to_vec();
    }

    let mut ordered = messages_oldest_first.to_vec();
    ordered.sort_by(|a, b| {
        let ta = parse_timestamp_epoch_ms(a.sort_timestamp()).unwrap_or(i64::MIN);
        let tb = parse_timestamp_epoch_ms(b.sort_timestamp()).unwrap_or(i64::MIN);
        ta.cmp(&tb).then_with(|| a.id.cmp(&b.id))
    });

    let mut kept: Vec<RemoteNotificationRecord> = Vec::with_capacity(ordered.len());
    let mut recent: std::collections::HashMap<String, (usize, i64)> =
        std::collections::HashMap::new();
    let window_ms = CLAUDE_DUPLICATE_WINDOW_SECONDS * 1000;

    for message in ordered {
        let (Some(key), Some(ts)) = (
            claude_duplicate_key(&message),
            parse_timestamp_epoch_ms(message.sort_timestamp()),
        ) else {
            kept.push(message);
            continue;
        };

        if let Some((prev_idx, prev_ts)) = recent.get_mut(&key)
            && ts >= *prev_ts
            && ts - *prev_ts <= window_ms
        {
            kept[*prev_idx] = message;
            *prev_ts = ts;
            continue;
        }

        recent.insert(key, (kept.len(), ts));
        kept.push(message);
    }

    kept.sort_by(|a, b| {
        let ta = parse_timestamp_epoch_ms(a.sort_timestamp()).unwrap_or(i64::MIN);
        let tb = parse_timestamp_epoch_ms(b.sort_timestamp()).unwrap_or(i64::MIN);
        ta.cmp(&tb).then_with(|| a.id.cmp(&b.id))
    });
    kept
}

/// Merges completion-only Claude/Cursor hook records (`Task completed`) onto
/// the nearest reply in the same `session_id` (preferring an earlier-or-equal
/// reply by timestamp and `id`, matching Android `NotificationRepository.nearestReply`).
pub fn merge_task_completed_records(
    messages_oldest_first: &[RemoteNotificationRecord],
) -> Vec<RemoteNotificationRecord> {
    if messages_oldest_first.is_empty() {
        return Vec::new();
    }

    let replies: Vec<(usize, &RemoteNotificationRecord)> = messages_oldest_first
        .iter()
        .enumerate()
        .filter(|(_, record)| !is_task_completed_record(record))
        .collect();
    let mut completion_for_reply: std::collections::HashMap<usize, &RemoteNotificationRecord> =
        std::collections::HashMap::new();

    for (entry_idx, entry) in messages_oldest_first.iter().enumerate() {
        if !is_task_completed_record(entry) {
            continue;
        }
        let session_id = entry.session_id.trim();
        if session_id.is_empty() {
            continue;
        }
        let entry_ts = parse_timestamp_epoch_ms(entry.sort_timestamp());
        let target = if let Some(completion_ts) = entry_ts {
            replies
                .iter()
                .filter(|(_, cand)| {
                    cand.session_id.trim() == session_id
                        && parse_timestamp_epoch_ms(cand.sort_timestamp())
                            .is_some_and(|t| t <= completion_ts)
                })
                .max_by(|(_, a), (_, b)| {
                    let ta = parse_timestamp_epoch_ms(a.sort_timestamp()).unwrap_or(i64::MIN);
                    let tb = parse_timestamp_epoch_ms(b.sort_timestamp()).unwrap_or(i64::MIN);
                    ta.cmp(&tb).then_with(|| a.id.cmp(&b.id))
                })
                .or_else(|| {
                    replies
                        .iter()
                        .filter(|(_, cand)| {
                            cand.session_id.trim() == session_id
                                && parse_timestamp_epoch_ms(cand.sort_timestamp())
                                    .is_some_and(|t| t > completion_ts)
                        })
                        .min_by(|(_, a), (_, b)| {
                            let ta = parse_timestamp_epoch_ms(a.sort_timestamp()).unwrap_or(i64::MAX);
                            let tb = parse_timestamp_epoch_ms(b.sort_timestamp()).unwrap_or(i64::MAX);
                            ta.cmp(&tb).then_with(|| a.id.cmp(&b.id))
                        })
                })
                .or_else(|| {
                    replies
                        .iter()
                        .rev()
                        .find(|(idx, cand)| *idx < entry_idx && cand.session_id.trim() == session_id)
                        .or_else(|| {
                            replies
                                .iter()
                                .find(|(idx, cand)| *idx > entry_idx && cand.session_id.trim() == session_id)
                        })
                })
        } else {
            replies
                .iter()
                .rev()
                .find(|(idx, cand)| *idx < entry_idx && cand.session_id.trim() == session_id)
                .or_else(|| {
                    replies
                        .iter()
                        .find(|(idx, cand)| *idx > entry_idx && cand.session_id.trim() == session_id)
                })
        };
        if let Some((target_idx, _)) = target {
            completion_for_reply.insert(*target_idx, entry);
        }
    }

    replies
        .into_iter()
        .map(|(idx, record)| {
            if let Some(completion) = completion_for_reply.get(&idx) {
                let mut updated = record.clone();
                updated.message = append_task_completed(&record.message);
                if !completion.timestamp.trim().is_empty() {
                    updated.timestamp = completion.timestamp.clone();
                }
                if !completion.server_timestamp.trim().is_empty() {
                    updated.server_timestamp = completion.server_timestamp.clone();
                }
                updated
            } else {
                record.clone()
            }
        })
        .collect()
}

/// Full cleanup pipeline matching `RemoteNotificationsLegacyStore.CleanupClaudeStopNoise`.
pub fn cleanup_claude_stop_noise(
    messages_oldest_first: &[RemoteNotificationRecord],
) -> Vec<RemoteNotificationRecord> {
    let collapsed = collapse_claude_stop_duplicates(messages_oldest_first);
    let cleaned: Vec<RemoteNotificationRecord> = collapsed
        .into_iter()
        .filter(|message| {
            !is_internal_agent_communication(message)
                && !is_historical_claude_internal_event(message)
                && !is_historical_codex_internal_callback(message)
        })
        .collect();
    merge_task_completed_records(&cleaned)
}

/// Computes label order (newest active label first, deduplicated).
pub fn labels_for(messages_oldest_first: &[RemoteNotificationRecord]) -> Vec<String> {
    let mut labels = Vec::new();
    let mut seen = HashSet::new();
    for message in messages_oldest_first.iter().rev() {
        let label = extract_label(&message.message);
        if seen.insert(label.clone()) {
            labels.push(label);
        }
    }
    labels
}

/// Checks whether a label should appear in the inbox chip strip.
pub fn is_chip_label(label: &str) -> bool {
    !label.is_empty()
        && label != CLAUDE_TASK_LABEL
        && !label.starts_with(SYSTEM_HEALTH_LABEL_PREFIX)
}

/// Bounded FIFO deduplication ring matching `RemoteNotificationSeenIdRing`.
#[derive(Debug, Clone)]
pub struct SeenIdRing {
    capacity: usize,
    order: VecDeque<String>,
    ids: HashSet<String>,
}

impl SeenIdRing {
    pub fn new<I, S>(initial_ids: I, capacity: usize) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut ring = Self {
            capacity: capacity.max(1),
            order: VecDeque::new(),
            ids: HashSet::new(),
        };
        for id in initial_ids {
            ring.remember(&id.into());
        }
        ring
    }

    pub fn len(&self) -> usize {
        self.order.len()
    }

    pub fn is_empty(&self) -> bool {
        self.order.is_empty()
    }

    pub fn oldest_first(&self) -> Vec<String> {
        self.order.iter().cloned().collect()
    }

    pub fn contains(&self, message_id: &str) -> bool {
        !message_id.trim().is_empty() && self.ids.contains(message_id)
    }

    /// Returns `true` iff none of `message_ids` were already seen, and remembers
    /// all non-whitespace IDs regardless.
    pub fn try_accept(&mut self, message_ids: &[&str]) -> bool {
        let duplicate = message_ids.iter().any(|id| self.contains(id));
        for id in message_ids {
            self.remember(id);
        }
        !duplicate
    }

    pub fn remember(&mut self, message_id: &str) {
        if message_id.trim().is_empty() || !self.ids.insert(message_id.to_owned()) {
            return;
        }
        if self.order.len() == self.capacity
            && let Some(evicted) = self.order.pop_front()
        {
            self.ids.remove(&evicted);
        }
        self.order.push_back(message_id.to_owned());
    }
}

/// Toast payload matching `WorkerToastEnvelope` / `RemoteNotificationToastEnvelope`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToastEnvelope {
    pub message_id: String,
    pub title: String,
    pub body: String,
    pub scenario: String,
    pub tag: String,
    pub group: String,
    pub launch_uri: String,
}

/// Banner preview matching `RemoteNotificationAndroidBanner.Build` (never publishes).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BannerPreview {
    pub message_id: String,
    pub title: String,
    pub body: String,
    pub launch_uri: String,
    pub state: String,
    pub suppressed: bool,
    pub scenario: String,
    pub tag: String,
    pub group: String,
}

impl BannerPreview {
    /// Builds a banner preview from `record` without sending any OS notification.
    pub fn from_record(
        record: &RemoteNotificationRecord,
        message_id: &str,
        persistent: bool,
    ) -> Self {
        let resolved_id = resolve_toast_message_id(record, message_id);
        if let Some(reason) = banner_suppression_reason(record) {
            return Self {
                message_id: resolved_id,
                title: String::new(),
                body: String::new(),
                launch_uri: String::new(),
                state: reason.to_owned(),
                suppressed: true,
                scenario: String::new(),
                tag: String::new(),
                group: String::new(),
            };
        }
        let env = ToastEnvelope::from_record(record, &resolved_id, persistent);
        Self {
            message_id: env.message_id,
            title: env.title,
            body: env.body,
            launch_uri: env.launch_uri,
            state: if persistent {
                "reminder".to_owned()
            } else {
                "banner".to_owned()
            },
            suppressed: false,
            scenario: env.scenario,
            tag: env.tag,
            group: env.group,
        }
    }
}

fn resolve_toast_message_id(record: &RemoteNotificationRecord, message_id: &str) -> String {
    if !message_id.trim().is_empty() {
        return message_id.to_owned();
    }
    #[cfg(feature = "backend")]
    {
        record.stable_id()
    }
    #[cfg(not(feature = "backend"))]
    {
        record.id.clone()
    }
}

impl ToastEnvelope {
    /// Builds a toast envelope identical in shape to the legacy Windows toast publisher
    /// and `RemoteNotificationAndroidBanner`.
    pub fn from_record(record: &RemoteNotificationRecord, message_id: &str, persistent: bool) -> Self {
        let resolved_id = resolve_toast_message_id(record, message_id);
        let source_message = strip_leading_quoted_request(&record.message);
        let label = extract_label(&source_message);
        let has_label = label != UNLABELED;
        let title_raw = if has_label {
            label.clone()
        } else if !record.channel.trim().is_empty() {
            record.channel.clone()
        } else {
            "Notification".to_owned()
        };
        let body_raw = if has_label {
            let prefix = format!("[{label}]");
            source_message
                .strip_prefix(&prefix)
                .map(|s| s.trim_start())
                .unwrap_or(&source_message)
        } else {
            source_message.as_str()
        };
        let title = normalize_toast_text(&title_raw, 140);
        let body = normalize_toast_text(body_raw, 900);
        let tag = truncate_utf16_units(&resolved_id, 16);
        let launch_uri = format!(
            "{PROTOCOL_SCHEME}://remote-notification?id={}",
            url_encode(&resolved_id)
        );
        Self {
            message_id: resolved_id,
            title: if title.is_empty() {
                "MyPowerTools".to_owned()
            } else {
                title
            },
            body,
            scenario: if persistent {
                "reminder".to_owned()
            } else {
                String::new()
            },
            tag,
            group: "page1".to_owned(),
            launch_uri,
        }
    }

    /// Generates Windows `ToastGeneric` XML identical to `ToXml()` in legacy C#.
    pub fn to_xml(&self) -> String {
        let scenario = if !self.scenario.is_empty() {
            format!(" scenario=\"{}\"", xml_escape(&self.scenario))
        } else {
            String::new()
        };
        format!(
            "<toast{scenario} activationType=\"protocol\" launch=\"{}\">\
             <visual><binding template=\"ToastGeneric\">\
             <text>{}</text><text>{}</text>\
             </binding></visual><audio silent=\"true\"/></toast>",
            xml_escape(&self.launch_uri),
            xml_escape(&self.title),
            xml_escape(&self.body),
        )
    }
}

pub fn normalize_toast_text(value: &str, max_chars: usize) -> String {
    let cleaned: String = value
        .chars()
        .map(|c| {
            if c == '\t' || c == '\n' || c == '\r' || c >= ' ' {
                c
            } else {
                ' '
            }
        })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let char_count = collapsed.chars().count();
    if char_count <= max_chars {
        collapsed
    } else if max_chars <= 3 {
        collapsed.chars().take(max_chars).collect()
    } else {
        let mut out: String = collapsed.chars().take(max_chars - 3).collect();
        out.push_str("...");
        out
    }
}

pub fn xml_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

/// RFC 3986 percent encoding matching .NET `Uri.EscapeDataString`.
pub fn url_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push(HEX_UPPER[(byte >> 4) as usize] as char);
            out.push(HEX_UPPER[(byte & 0x0f) as usize] as char);
        }
    }
    out
}

/// Percent-decodes query component bytes (treats `%XX` literally, preserves `+` as `+`).
pub fn url_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

const HEX_UPPER: &[u8; 16] = b"0123456789ABCDEF";
#[cfg(feature = "backend")]
const HEX_LOWER: &[u8; 16] = b"0123456789abcdef";

#[cfg(feature = "backend")]
pub fn encode_hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX_LOWER[(b >> 4) as usize] as char);
        out.push(HEX_LOWER[(b & 0x0f) as usize] as char);
    }
    out
}

#[cfg(feature = "backend")]
pub fn encode_hex_upper(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX_UPPER[(b >> 4) as usize] as char);
        out.push(HEX_UPPER[(b & 0x0f) as usize] as char);
    }
    out
}

/// Truncates `value` to at most `max_units` UTF-16 code units without splitting
/// a Unicode scalar value (ensures WinRT toast `Tag`/`Group` limits hold even for emoji).
pub fn truncate_utf16_units(value: &str, max_units: usize) -> String {
    let mut out = String::new();
    let mut used = 0usize;
    for ch in value.chars() {
        let needed = ch.len_utf16();
        if used + needed > max_units {
            break;
        }
        out.push(ch);
        used += needed;
    }
    out
}

/// Parses `mypowertools://remote-notification?id=<id>` (or a single-wrapped
/// `mypowertools://activate?payload=<ToolActivationRequest>` targeting `remote-notifications`)
/// into the extracted message id.
pub fn parse_activation_uri(raw: &str) -> Option<String> {
    parse_activation_uri_inner(raw, true)
}

fn parse_activation_uri_inner(raw: &str, allow_product_wrapper: bool) -> Option<String> {
    let trimmed = raw.trim().trim_matches('"');
    let (scheme, rest) = trimmed.split_once("://")?;
    if !scheme.eq_ignore_ascii_case(PROTOCOL_SCHEME) {
        return None;
    }
    let (host, after_host) = match rest.split_once('?') {
        Some((h, q)) => (h, Some(q)),
        None => (rest, None),
    };
    let host = host.trim_end_matches('/');
    let query = after_host?.split('#').next()?;

    if host.eq_ignore_ascii_case("remote-notification") {
        for pair in query.split('&') {
            if let Some((k, v)) = pair.split_once('=')
                && url_decode(k).eq_ignore_ascii_case("id")
            {
                let decoded = url_decode(v);
                if !decoded.trim().is_empty() {
                    return Some(decoded);
                }
            }
        }
        return None;
    }

    if allow_product_wrapper && host.eq_ignore_ascii_case("activate") {
        for pair in query.split('&') {
            if let Some((k, v)) = pair.split_once('=')
                && url_decode(k).eq_ignore_ascii_case("payload")
            {
                let decoded = url_decode(v);
                if decoded.len() > 24 * 1024 {
                    return None;
                }
                let Ok(val) = serde_json::from_str::<serde_json::Value>(&decoded) else {
                    return None;
                };
                let tool_id = val
                    .get("toolId")
                    .or_else(|| val.get("ToolId"))
                    .and_then(serde_json::Value::as_str)?;
                if !tool_id.eq_ignore_ascii_case(TOOL_ID) {
                    return None;
                }
                let inner_uri = val
                    .get("activationUri")
                    .or_else(|| val.get("ActivationUri"))
                    .and_then(serde_json::Value::as_str)?;
                return parse_activation_uri_inner(inner_uri, false);
            }
        }
    }

    None
}

/// Extracts a launch URI from `--remote-notification-activation <uri>`,
/// `--remote-notification-activation=<uri>`, or a bare `mypowertools://remote-notification...`
/// / `mypowertools://activate?...` argument.
pub fn parse_launch_uri_arg(args: &[String]) -> Option<String> {
    for i in 0..args.len() {
        let current = args[i].trim().trim_matches('"');
        if current.eq_ignore_ascii_case(ACTIVATION_ARG_NAME)
            && let Some(val) = args.get(i + 1)
        {
            let trimmed = val.trim().trim_matches('"');
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
        if let Some((flag, val)) = current.split_once('=')
            && flag.eq_ignore_ascii_case(ACTIVATION_ARG_NAME)
        {
            let trimmed = val.trim().trim_matches('"');
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
        if starts_with_ignore_ascii_case(current, "mypowertools://remote-notification")
            || starts_with_ignore_ascii_case(current, "mypowertools://activate")
        {
            return Some(current.to_owned());
        }
    }
    None
}

fn starts_with_ignore_ascii_case(value: &str, prefix: &str) -> bool {
    value.len() >= prefix.len()
        && value.is_char_boundary(prefix.len())
        && value[..prefix.len()].eq_ignore_ascii_case(prefix)
}

/// Redacts `sig=...` values from URLs or error strings (case-insensitive).
pub fn sanitize_signature(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = String::with_capacity(value.len());
    let mut i = 0;
    while i < bytes.len() {
        if i + 4 <= bytes.len() && bytes[i..i + 4].eq_ignore_ascii_case(b"sig=") {
            out.push_str("sig=<redacted>");
            i += 4;
            while i < bytes.len()
                && !matches!(bytes[i], b'&' | b')')
                && !bytes[i].is_ascii_whitespace()
            {
                i += 1;
            }
            continue;
        }
        let ch = value[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    out.trim().to_owned()
}

/// Resolves chronological session chain positions matching `RemoteNotificationSessionChain`.
#[cfg(feature = "backend")]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionChainInfo {
    pub index: usize,
    pub count: usize,
    pub previous_id: Option<String>,
    pub next_id: Option<String>,
    pub message_ids: Vec<String>,
}

#[cfg(feature = "backend")]
pub fn resolve_session_chain(
    messages_oldest_first: &[RemoteNotificationRecord],
    current: &RemoteNotificationRecord,
) -> Option<SessionChainInfo> {
    if current.session_id.trim().is_empty() {
        return None;
    }
    let chain: Vec<&RemoteNotificationRecord> = messages_oldest_first
        .iter()
        .filter(|m| m.session_id == current.session_id)
        .collect();
    if chain.is_empty() {
        return None;
    }
    let cur_stable = current.stable_id();
    let cur_fallback = current.fallback_id();
    let index = chain
        .iter()
        .position(|m| m.stable_id() == cur_stable || m.fallback_id() == cur_fallback)?;
    let message_ids: Vec<String> = chain.iter().map(|m| m.stable_id()).collect();
    let previous_id = index.checked_sub(1).and_then(|i| message_ids.get(i)).cloned();
    let next_id = message_ids.get(index + 1).cloned();
    Some(SessionChainInfo {
        index,
        count: chain.len(),
        previous_id,
        next_id,
        message_ids,
    })
}

/// Formats relative time in concise Chinese using epoch milliseconds.
pub fn format_relative_time_zh(ts_ms: i64, now_ms: i64) -> String {
    let diff_secs = (now_ms - ts_ms) / 1000;
    if diff_secs < 0 {
        return "刚刚".to_owned();
    }
    if diff_secs < 60 {
        return "刚刚".to_owned();
    }
    if diff_secs < 3600 {
        return format!("{} 分钟前", diff_secs / 60);
    }
    if diff_secs < 86_400 {
        return format!("{} 小时前", diff_secs / 3600);
    }
    let days = diff_secs / 86_400;
    if days == 1 {
        return "昨天".to_owned();
    }
    if days < 30 {
        return format!("{days} 天前");
    }
    format!("{} 个月前", (days / 30).max(1))
}

/// Session display label matching desktop `RemoteNotificationMessageViewModel.SessionDisplay`:
/// `"<name> · <short_id>…"` or `"Session <short_id>…"`.
pub fn session_display(record: &RemoteNotificationRecord) -> String {
    let sid = record.session_id.trim();
    let short_id = if sid.is_empty() {
        String::new()
    } else if sid.chars().count() <= 8 {
        sid.to_owned()
    } else {
        format!("{}…", sid.chars().take(8).collect::<String>())
    };
    let name = record.session_name.trim();
    if !name.is_empty() && !short_id.is_empty() {
        format!("{name} · {short_id}")
    } else if !name.is_empty() {
        name.to_owned()
    } else if !short_id.is_empty() {
        format!("Session {short_id}")
    } else {
        String::new()
    }
}

/// Case-insensitive substring match across label, message, channel, session id/name, and source client.
pub fn matches_search(record: &RemoteNotificationRecord, query: &str) -> bool {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return true;
    }
    record.message.to_lowercase().contains(&q)
        || record.channel.to_lowercase().contains(&q)
        || record.session_id.to_lowercase().contains(&q)
        || record.session_name.to_lowercase().contains(&q)
        || record.source_client.to_lowercase().contains(&q)
}

/// Formats filtered notifications as a plain-text timeline for clipboard export.
pub fn format_timeline_text(messages_newest_first: &[RemoteNotificationRecord]) -> String {
    messages_newest_first
        .iter()
        .map(|m| {
            let label = extract_label(&m.message);
            let ts = if !m.timestamp.trim().is_empty() {
                m.timestamp.trim()
            } else {
                m.server_timestamp.trim()
            };
            format!("[{ts}] {label}\n{}", m.message.trim_end())
        })
        .collect::<Vec<_>>()
        .join("\n\n---\n\n")
}

/// Maps legacy error states and raw error strings into friendly Chinese summaries.
pub fn build_error_summary_zh(state: &str, error: &str) -> String {
    if state.eq_ignore_ascii_case("auth") {
        return "请检查设备 SSH 签名私钥后重试同步。".to_owned();
    }
    let lower = error.to_ascii_lowercase();
    if lower.contains("localhost:80")
        && (lower.contains("connection refused") || lower.contains("unavailable"))
    {
        return "本地 MyPowerTools 服务不可用，请重启应用后重试。".to_owned();
    }
    if lower.contains("canceled") || lower.contains("cancelled") {
        return "同步已取消，可随时重试。".to_owned();
    }
    if lower.contains("timed out") || lower.contains("timeout") {
        return "请求超时，请检查网络连接后重试。".to_owned();
    }
    if lower.contains("unavailable") {
        return "通知服务暂时不可用，请稍后重试。".to_owned();
    }
    "请检查连接配置和网络状态后重试。".to_owned()
}

/// Returns the static command catalog matching `commands.index.json`.
pub fn command_descriptors() -> serde_json::Value {
    serde_json::json!([
        {
            "id": "android-tools.notifications.open-inbox",
            "title": "打开远程通知收件箱",
            "subtitle": "跳转到通知历史与未读状态",
            "kind": "open",
            "category": "Android Tools"
        },
        {
            "id": "android-tools.notifications.server.check",
            "title": "检查通知服务",
            "subtitle": "读取服务、签名、投递与收件箱状态",
            "kind": "action",
            "category": "Android Tools"
        },
        {
            "id": "android-tools.notifications.sync-now",
            "title": "立即同步通知",
            "subtitle": "通过受管服务执行一次签名拉取",
            "kind": "action",
            "category": "Android Tools",
            "timeoutMs": 20000
        },
        {
            "id": "android-tools.notifications.inbox.summary",
            "title": "汇总通知收件箱",
            "subtitle": "显示持久化消息与主题数量",
            "kind": "action",
            "category": "Android Tools"
        },
        {
            "id": "android-tools.notifications.test-event",
            "title": "创建测试通知",
            "subtitle": "通过受管服务写入并投递一条测试消息",
            "kind": "action",
            "category": "Android Tools"
        }
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_label_requires_line_start() {
        assert_eq!(extract_label("[Codex] Build done"), "Codex");
        assert_eq!(extract_label("> quoted [not-label]\n[Claude] Hi"), "Claude");
        assert_eq!(extract_label("prefix [Mid] text"), UNLABELED);
        assert_eq!(extract_label("[] empty"), UNLABELED);
        assert_eq!(extract_label(""), UNLABELED);
    }

    #[test]
    fn split_and_attach_quoted_request_leading_and_trailing() {
        let leading = "> How do I fix it?\n> Line 2\n\n[Codex] Run tests.";
        let parts = split_quoted_request(leading);
        assert_eq!(parts.reply_body, "[Codex] Run tests.");
        assert_eq!(parts.quoted_request, "> How do I fix it?\n> Line 2");

        let reattached = attach_quoted_request(&parts.reply_body, &parts.quoted_request);
        assert_eq!(
            reattached,
            "[Codex] Run tests.\n\n---\n\nFor reference:\n\n> How do I fix it?\n> Line 2"
        );
        let roundtrip = split_quoted_request(&reattached);
        assert_eq!(roundtrip.reply_body, "[Codex] Run tests.");
        assert_eq!(roundtrip.quoted_request, "> How do I fix it?\n> Line 2");

        let zh = "[Codex] 已完成。\n\n---\n\n### **原文仅供参考**：\n\n> 帮我检查日志";
        let zh_parts = split_quoted_request(zh);
        assert_eq!(zh_parts.reply_body, "[Codex] 已完成。");
        assert_eq!(zh_parts.quoted_request, "> 帮我检查日志");
    }

    #[test]
    fn claude_stop_dedup_and_noise_cleanup() {
        let r1 = RemoteNotificationRecord {
            id: "1".into(),
            message: "[Proj] Done first".into(),
            source_client: "claude".into(),
            session_id: "sess-1".into(),
            timestamp: "2026-01-01T10:00:00Z".into(),
            ..Default::default()
        };
        let r2 = RemoteNotificationRecord {
            id: "2".into(),
            message: "[Proj] Done first".into(),
            source_client: "claude".into(),
            session_id: "sess-1".into(),
            timestamp: "2026-01-01T10:05:00Z".into(),
            ..Default::default()
        };
        let internal = RemoteNotificationRecord {
            id: "3".into(),
            message: "[Proj] internal".into(),
            content_kind: "agent_internal".into(),
            timestamp: "2026-01-01T10:06:00Z".into(),
            ..Default::default()
        };
        let codex_cb = RemoteNotificationRecord {
            id: "4".into(),
            message: format!("[Proj] {CODEX_CAMPAIGN_CALLBACK_MARKER} ping"),
            timestamp: "2026-01-01T10:07:00Z".into(),
            ..Default::default()
        };
        let completed = RemoteNotificationRecord {
            id: "5".into(),
            message: "[Proj] Task completed.".into(),
            source_client: "claude".into(),
            session_id: "sess-1".into(),
            timestamp: "2026-01-01T10:08:00Z".into(),
            ..Default::default()
        };
        let hist_internal = RemoteNotificationRecord {
            id: "6".into(),
            message: "[Proj] old".into(),
            source_client: "claude".into(),
            source_event_id: HISTORICAL_CLAUDE_INTERNAL_EVENT_IDS[0].into(),
            timestamp: "2026-01-01T10:09:00Z".into(),
            ..Default::default()
        };

        let out = cleanup_claude_stop_noise(&[r1, r2, internal, codex_cb, completed, hist_internal]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].id, "2");
        assert_eq!(out[0].message, "[Proj] Done first\n\nTask completed");
        assert_eq!(out[0].timestamp, "2026-01-01T10:08:00Z");
    }

    #[test]
    fn seen_ring_evicts_oldest() {
        let mut ring = SeenIdRing::new(["a", "b"], 3);
        assert!(!ring.try_accept(&["b", "c"]));
        assert_eq!(ring.len(), 3);
        assert!(ring.try_accept(&["d"]));
        assert!(!ring.contains("a"));
        assert!(ring.contains("b"));
        assert!(ring.contains("c"));
        assert!(ring.contains("d"));
    }

    #[test]
    fn toast_envelope_xml_and_activation_uri_roundtrip() {
        let rec = RemoteNotificationRecord {
            id: "msg-abc-1234567890-xyz".into(),
            channel: "default".into(),
            message: "> user ask\n\n[Demo] Hello <world> & \"friends\"".into(),
            ..Default::default()
        };
        let env = ToastEnvelope::from_record(&rec, &rec.id, true);
        assert_eq!(env.title, "Demo");
        assert_eq!(env.body, "Hello <world> & \"friends\"");
        assert_eq!(env.scenario, "reminder");
        assert_eq!(env.tag.chars().count(), 16);
        assert_eq!(env.group, "page1");
        let xml = env.to_xml();
        assert!(xml.contains("scenario=\"reminder\""));
        assert!(xml.contains("&lt;world&gt; &amp; &quot;friends&quot;"));
        assert_eq!(
            parse_activation_uri(&env.launch_uri).as_deref(),
            Some("msg-abc-1234567890-xyz")
        );
    }

    #[test]
    fn settings_validation_matches_legacy_bounds() {
        let mut s = RemoteNotificationSettings::default();
        assert!(s.validate().is_ok());

        s.protocol = "ftp".into();
        assert!(s.validate().is_err());

        s = RemoteNotificationSettings::default();
        s.poll_interval_seconds = 4;
        assert!(s.validate().is_err());

        s = RemoteNotificationSettings::default();
        s.host = "example.com/path".into();
        assert!(s.validate().is_err());

        s = RemoteNotificationSettings::default();
        s.port = 0;
        assert!(s.validate().is_err());

        s = RemoteNotificationSettings::default();
        s.channel = " ".into();
        assert!(s.validate().is_err());
    }

    #[test]
    fn sanitize_signature_redacts_query_token() {
        let err = "GET https://x/pull?channel=d&sig=secret_token==&limit=20 failed (sig=other)";
        let clean = sanitize_signature(err);
        assert!(!clean.contains("secret_token"));
        assert!(!clean.contains("other"));
        assert!(clean.contains("sig=<redacted>"));
    }

    #[test]
    fn launch_uri_arg_supports_both_forms() {
        let args1 = vec![
            "exe".into(),
            "--remote-notification-activation".into(),
            "\"mypowertools://remote-notification?id=a%20b\"".into(),
        ];
        assert_eq!(
            parse_launch_uri_arg(&args1).as_deref(),
            Some("mypowertools://remote-notification?id=a%20b")
        );
        let args2 = vec!["--remote-notification-activation=mypowertools://remote-notification?id=42".into()];
        assert_eq!(
            parse_launch_uri_arg(&args2).as_deref(),
            Some("mypowertools://remote-notification?id=42")
        );
    }

    #[test]
    fn timestamp_parsing_and_relative_time_zh() {
        let t1 = parse_timestamp_epoch_ms("2026-01-01T00:00:00Z").unwrap();
        let t2 = parse_timestamp_epoch_ms("2026-01-01T08:00:00+08:00").unwrap();
        assert_eq!(t1, t2);
        assert_eq!(format_relative_time_zh(t1, t1 + 30_000), "刚刚");
        assert_eq!(format_relative_time_zh(t1, t1 + 5 * 60_000), "5 分钟前");
        assert_eq!(format_relative_time_zh(t1, t1 + 3 * 3600_000), "3 小时前");
        assert_eq!(format_relative_time_zh(t1, t1 + 86_400_000), "昨天");
    }

    #[test]
    fn system_health_and_claude_task_classification() {
        let health = RemoteNotificationRecord {
            content_kind: "system_health".into(),
            message: "[CHRS 健康] OK".into(),
            ..Default::default()
        };
        assert!(is_system_health_record(&health));

        let legacy_health = RemoteNotificationRecord {
            source_client: "chris-health".into(),
            message: "[CHRS 健康恢复] 队列正常".into(),
            ..Default::default()
        };
        assert!(is_system_health_record(&legacy_health));

        let unbracketed = RemoteNotificationRecord {
            source_client: "chris-health".into(),
            message: "CHRS 健康 without brackets".into(),
            ..Default::default()
        };
        assert!(!is_system_health_record(&unbracketed));

        let task = RemoteNotificationRecord {
            message: "> prompt\n\n[Claude Task] background finished".into(),
            ..Default::default()
        };
        assert!(is_claude_task_notification(&task));
        assert_eq!(banner_suppression_reason(&health), Some("silent-system-health"));
        assert_eq!(banner_suppression_reason(&task), Some("silent-claude-task"));
        assert!(!is_chip_label(CLAUDE_TASK_LABEL));
        assert!(!is_chip_label("CHRS 健康恢复"));
        assert!(is_chip_label("Codex"));
    }

    #[test]
    fn banner_parity_fixtures_cover_labels_quotes_truncation_and_suppression() {
        // Mirrors BannerAndInboxParityTests.cs cases.
        let cases = [
            ("[Codex] build finished", "Codex", "build finished"),
            ("no label here at all", "default", "no label here at all"),
            (
                "[Claude] > earlier question\n\n[Claude] the answer\n\n---\n\nFor reference:\n\n> earlier question",
                "Claude",
                "> earlier question [Claude] the answer",
            ),
            (
                "[Claude] 中文通知：构建完成，包含较长的正文内容用于确认截断行为是否一致。",
                "Claude",
                "中文通知：构建完成，包含较长的正文内容用于确认截断行为是否一致。",
            ),
        ];
        for (msg, expected_title, expected_body) in cases {
            let rec = RemoteNotificationRecord {
                id: "n1".into(),
                channel: "default".into(),
                message: msg.into(),
                icon: "claude".into(),
                source_client: "claude".into(),
                ..Default::default()
            };
            let preview = BannerPreview::from_record(&rec, "n1", false);
            assert!(!preview.suppressed);
            assert_eq!(preview.state, "banner");
            assert_eq!(preview.title, expected_title);
            assert_eq!(preview.body, expected_body);
            assert_eq!(preview.launch_uri, "mypowertools://remote-notification?id=n1");
        }

        // Blank channel + unlabeled -> "Notification"
        let blank_ch = RemoteNotificationRecord {
            id: "u1".into(),
            message: "plain alert".into(),
            ..Default::default()
        };
        assert_eq!(BannerPreview::from_record(&blank_ch, "u1", false).title, "Notification");

        // 1200-char body truncates cleanly at 900 chars ending with "..."
        let long_rec = RemoteNotificationRecord {
            id: "long-1".into(),
            channel: "default".into(),
            message: format!("[Codex] {}", "x".repeat(1200)),
            ..Default::default()
        };
        let long_env = ToastEnvelope::from_record(&long_rec, "long-1", true);
        assert_eq!(long_env.body.chars().count(), 900);
        assert!(long_env.body.ends_with("..."));
        assert_eq!(long_env.scenario, "reminder");

        // Agent-internal & historical Codex callbacks stay silent.
        let internal = RemoteNotificationRecord {
            id: "int-1".into(),
            content_kind: "agent_internal".into(),
            message: "[Claude] internal".into(),
            ..Default::default()
        };
        assert_eq!(banner_suppression_reason(&internal), Some("silent-agent-internal"));
        assert!(BannerPreview::from_record(&internal, "int-1", false).suppressed);
        assert!(!is_visible_inbox_record(&internal));

        let codex_cb = RemoteNotificationRecord {
            id: "cb-1".into(),
            message: format!("[Codex] {CODEX_CAMPAIGN_CALLBACK_MARKER} ping"),
            ..Default::default()
        };
        assert_eq!(banner_suppression_reason(&codex_cb), Some("silent-agent-internal"));
        assert!(!is_visible_inbox_record(&codex_cb));
    }

    #[test]
    fn tag_truncation_respects_utf16_code_unit_limit() {
        let emoji_id = "😀😀😀😀😀😀😀😀😀😀"; // 10 emoji = 20 UTF-16 units
        let trunc = truncate_utf16_units(emoji_id, 16);
        assert_eq!(trunc.encode_utf16().count(), 16);
        assert_eq!(trunc.chars().count(), 8);

        let rec = RemoteNotificationRecord {
            id: emoji_id.into(),
            message: "[Demo] emoji id".into(),
            ..Default::default()
        };
        let env = ToastEnvelope::from_record(&rec, emoji_id, false);
        assert!(env.tag.encode_utf16().count() <= 16);
    }

    #[test]
    fn format_display_message_matches_legacy_quote_rules() {
        assert_eq!(
            format_display_message("[alpha] **Build complete**\n\nOpen the artifact."),
            "**Build complete**\n\nOpen the artifact."
        );
        assert_eq!(
            format_display_message("> Dear editor\n> Line 2\n\n[ars] 可以发送。"),
            "可以发送。\n\n---\n\nFor reference:\n\n> Dear editor\n> Line 2"
        );
        assert_eq!(
            format_display_message("[alpha] done\n\n---\n\nFor reference:\n\n> ask"),
            "done\n\n---\n\nFor reference:\n\n> ask"
        );
        assert_eq!(
            format_display_message("[alpha] Suggested email:\n\n> Dear editor\n> Thank you."),
            "Suggested email:\n\n> Dear editor\n> Thank you."
        );
    }

    #[test]
    fn activation_uri_supports_encoded_keys_cjk_and_product_wrapper() {
        let direct = "mypowertools://remote-notification?%69d=message%20%26%20%E6%B5%8B%E8%AF%95";
        assert_eq!(parse_activation_uri(direct).as_deref(), Some("message & 测试"));

        let payload = serde_json::json!({
            "ToolId": "remote-notifications",
            "RouteId": "inbox",
            "ActivationUri": "mypowertools://remote-notification?id=msg%2F42",
            "SuppressShellWindow": true
        })
        .to_string();
        let wrapped = format!("mypowertools://activate?payload={}", url_encode(&payload));
        assert_eq!(parse_activation_uri(&wrapped).as_deref(), Some("msg/42"));

        let other_tool = serde_json::json!({
            "ToolId": "other-tool",
            "RouteId": "main",
            "ActivationUri": "mypowertools://remote-notification?id=spoofed"
        })
        .to_string();
        let bad_wrapped = format!("mypowertools://activate?payload={}", url_encode(&other_tool));
        assert_eq!(parse_activation_uri(&bad_wrapped), None);

        let bare_args = vec![
            "exe".into(),
            "mypowertools://remote-notification?id=bare-7".into(),
        ];
        assert_eq!(
            parse_launch_uri_arg(&bare_args).as_deref(),
            Some("mypowertools://remote-notification?id=bare-7")
        );
    }

    #[test]
    fn settings_reject_pem_key_material_and_control_chars_in_path() {
        let mut s = RemoteNotificationSettings::default();
        s.private_key_path = "-----BEGIN OPENSSH PRIVATE KEY-----\nsecret".into();
        assert!(s.validate().is_err());

        s.private_key_path = "/tmp/key\nnext".into();
        assert!(s.validate().is_err());
    }

    #[test]
    fn session_display_and_v2_record_fixture() {
        let v2_json = r#"{
            "schema_version": 2,
            "id": "example-message-id",
            "client_msg_id": "example-client-message-id",
            "message": "[Remote Notifications] Task completed",
            "channel": "default",
            "icon": "codex",
            "timestamp": "2026-08-09T00:00:00+00:00",
            "session_id": "00000000-0000-0000-0000-000000000000",
            "session_name": "Remote Notifications end-to-end",
            "source_client": "codex"
        }"#;
        let rec: RemoteNotificationRecord = serde_json::from_str(v2_json).unwrap();
        assert_eq!(rec.id, "example-message-id");
        assert_eq!(rec.source_client, "codex");
        assert_eq!(
            session_display(&rec),
            "Remote Notifications end-to-end · 00000000…"
        );
        let id_only = RemoteNotificationRecord {
            session_id: "abcdef123456".into(),
            ..Default::default()
        };
        assert_eq!(session_display(&id_only), "Session abcdef12…");
    }

    #[test]
    fn android_history_json_fixture_parses_numeric_timestamp_nulls_and_unknown_fields() {
        // Exact wire shape emitted/accepted by NotificationHistoryJson.kt.
        let android_json = r#"[
            {
                "id": "android-1",
                "channel": "default",
                "message": "[Claude] android reply",
                "icon": "claude",
                "timestamp": 1767261600000,
                "session_id": "sess-android",
                "session_name": "Android Session",
                "source_client": "claude",
                "source_event_id": "evt-1",
                "source_message_id": "msg-1",
                "content_kind": null,
                "stop_reason": "end_turn",
                "future_extra_field": {"nested": [1, 2, 3]}
            },
            {
                "id": "android-2",
                "channel": null,
                "message": "plain body",
                "icon": null,
                "timestamp": "1767261605000",
                "session_id": null,
                "session_name": null,
                "source_client": null,
                "source_event_id": null,
                "source_message_id": null,
                "content_kind": null,
                "stop_reason": null
            }
        ]"#;
        let items: Vec<RemoteNotificationRecord> = serde_json::from_str(android_json).unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].id, "android-1");
        assert_eq!(items[0].timestamp, "1767261600000");
        assert_eq!(items[0].session_id, "sess-android");
        assert_eq!(items[0].session_name, "Android Session");
        assert_eq!(items[0].source_client, "claude");
        assert_eq!(items[0].source_event_id, "evt-1");
        assert_eq!(items[0].source_message_id, "msg-1");
        assert_eq!(items[0].content_kind, "");
        assert_eq!(items[0].stop_reason, "end_turn");

        let normalized = items[1].clone().normalized(DEFAULT_CHANNEL);
        assert_eq!(normalized.channel, "default");
        assert_eq!(normalized.icon, "info");
        assert_eq!(normalized.timestamp, "1767261605000");

        let iso_ms = parse_timestamp_epoch_ms("2026-01-01T10:00:00Z").unwrap();
        assert_eq!(parse_timestamp_epoch_ms(&items[0].timestamp), Some(iso_ms));
        assert_eq!(parse_timestamp_epoch_ms("1767261600"), Some(iso_ms));
        assert_eq!(parse_timestamp_epoch_ms("1767261600.25"), Some(iso_ms + 250));
        assert_eq!(parse_timestamp_epoch_ms("20260101"), None);
        assert_eq!(parse_timestamp_epoch_ms("20260101120000"), None);
    }

    #[test]
    fn android_push_payload_fixtures_match_fcm_and_unified_push_fields() {
        // UnifiedPushReceiver.kt JSON message payload
        let up_json = r#"{
            "id": "up-1",
            "channel": "ops",
            "message": "> run check\n\n[Claude Task] background finished",
            "icon": "claude",
            "timestamp": "2026-01-01T10:00:00Z",
            "session_id": "sess-up",
            "session_name": "UP Session",
            "source_client": "claude",
            "source_event_id": "evt-up",
            "source_message_id": "msg-up",
            "content_kind": "",
            "stop_reason": "end_turn",
            "truncated": "0"
        }"#;
        let up_rec: RemoteNotificationRecord = serde_json::from_str(up_json).unwrap();
        assert!(is_claude_task_notification(&up_rec));
        assert_eq!(
            banner_suppression_reason(&up_rec),
            Some("silent-claude-task")
        );

        // NotifyFirebaseService.kt string-map data payload
        let fcm_data = serde_json::json!({
            "title": "Build",
            "id": "fcm-1",
            "channel": "default",
            "message": "[Codex] deployment ready",
            "icon": "codex",
            "timestamp": "1767261600000",
            "session_id": "sess-fcm-123456",
            "session_name": "Deploy",
            "source_client": "codex",
            "source_event_id": "",
            "source_message_id": "",
            "content_kind": "",
            "stop_reason": "stop",
            "truncated": "0"
        });
        let fcm_rec: RemoteNotificationRecord = serde_json::from_value(fcm_data).unwrap();
        assert_eq!(fcm_rec.id, "fcm-1");
        assert_eq!(fcm_rec.session_id, "sess-fcm-123456");
        let preview = BannerPreview::from_record(&fcm_rec, "fcm-1", false);
        assert!(!preview.suppressed);
        assert_eq!(preview.title, "Codex");
        assert_eq!(preview.body, "deployment ready");
        assert_eq!(session_display(&fcm_rec), "Deploy · sess-fcm…");
    }

    #[cfg(feature = "backend")]
    #[test]
    fn claude_semantic_event_key_matches_android_repository_formula() {
        use sha2::{Digest, Sha256};

        let rec = RemoteNotificationRecord {
            id: "transport-1".into(),
            source_client: "Claude".into(),
            session_id: "sess-42".into(),
            source_message_id: "msg-7".into(),
            source_event_id: "evt-9".into(),
            message: "  [Proj] hello world  ".into(),
            ..Default::default()
        };
        let digest = encode_hex_lower(&Sha256::digest("  [Proj] hello world  ".trim().as_bytes()));
        let expected = format!("claude-event:sess-42:msg-7:evt-9:{}", &digest[..24]);
        assert_eq!(rec.claude_semantic_event_key().as_deref(), Some(expected.as_str()));

        // Fresh transport id produces the identical semantic key.
        let mut retry = rec.clone();
        retry.id = "transport-2".into();
        assert_eq!(retry.claude_semantic_event_key(), rec.claude_semantic_event_key());

        // Missing source_event_id AND source_message_id returns None.
        let mut no_ids = rec.clone();
        no_ids.source_event_id.clear();
        no_ids.source_message_id.clear();
        assert_eq!(no_ids.claude_semantic_event_key(), None);

        // Non-Claude client returns None.
        let mut codex = rec;
        codex.source_client = "codex".into();
        assert_eq!(codex.claude_semantic_event_key(), None);
    }

    #[test]
    fn collapse_and_completion_merge_handle_unsorted_and_equal_timestamps() {
        // Out-of-order Stop duplicates within 15 minutes still collapse properly.
        let later = RemoteNotificationRecord {
            id: "b".into(),
            source_client: "claude".into(),
            session_id: "s1".into(),
            message: "[Proj] Done".into(),
            timestamp: "1767262500000".into(), // 10:15:00Z (exactly 15 min after 10:00:00Z)
            ..Default::default()
        };
        let earlier = RemoteNotificationRecord {
            id: "a".into(),
            source_client: "claude".into(),
            session_id: "s1".into(),
            message: "[Proj] Done".into(),
            timestamp: "1767261600000".into(), // 10:00:00Z
            ..Default::default()
        };
        let beyond = RemoteNotificationRecord {
            id: "c".into(),
            source_client: "claude".into(),
            session_id: "s1".into(),
            message: "[Proj] Done".into(),
            timestamp: "1767263401000".into(), // 10:30:01Z (15m01s after b)
            ..Default::default()
        };
        let collapsed = collapse_claude_stop_duplicates(&[beyond, later, earlier]);
        assert_eq!(collapsed.len(), 2);
        assert_eq!(collapsed[0].id, "b");
        assert_eq!(collapsed[1].id, "c");

        // Equal timestamp: completion id "a" still attaches to reply id "b" (<= rule).
        let comp = RemoteNotificationRecord {
            id: "a".into(),
            source_client: "cursor".into(),
            session_id: "s2".into(),
            message: "[Proj] Task completed".into(),
            timestamp: "2026-01-01T10:00:00Z".into(),
            ..Default::default()
        };
        let reply = RemoteNotificationRecord {
            id: "b".into(),
            source_client: "cursor".into(),
            session_id: "s2".into(),
            message: "[Proj] Finished patch".into(),
            timestamp: "2026-01-01T10:00:00Z".into(),
            ..Default::default()
        };
        let merged = merge_task_completed_records(&[comp, reply]);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].id, "b");
        assert_eq!(merged[0].message, "[Proj] Finished patch\n\nTask completed");
    }
}
