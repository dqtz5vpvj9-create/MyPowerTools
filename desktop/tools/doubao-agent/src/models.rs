//! Serializable domain models matching the legacy Doubao Agent wire format.

use crate::constants::{
    DEFAULT_OVERLAY_DURATION_MS, DEFAULT_OVERLAY_RADIUS, DEFAULT_OVERLAY_X, DEFAULT_OVERLAY_Y,
    DEFAULT_PLANNER_API_BASE_URL, DEFAULT_SYSTEM_PROMPT, DEFAULT_TASK_INSTRUCTION,
    MAX_REPORT_CHARS, PREFERRED_DEFAULT_MODEL_NAME,
};
use serde::{Deserialize, Serialize};
use std::net::IpAddr;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OperationResult {
    pub success: bool,
    pub message: String,
    #[serde(default)]
    pub technical_details: String,
}

impl OperationResult {
    pub fn ok(message: impl Into<String>, technical_details: impl Into<String>) -> Self {
        Self {
            success: true,
            message: message.into(),
            technical_details: technical_details.into(),
        }
    }

    pub fn err(message: impl Into<String>, technical_details: impl Into<String>) -> Self {
        Self {
            success: false,
            message: message.into(),
            technical_details: technical_details.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TcpListenerState {
    pub address: String,
    pub port: u16,
    pub process_id: u32,
    pub is_loopback: bool,
}

impl TcpListenerState {
    pub fn new(address: impl Into<String>, port: u16, process_id: u32) -> Self {
        let addr = address.into();
        let is_loopback = addr
            .parse::<IpAddr>()
            .map(|ip| ip.is_loopback())
            .unwrap_or(false);
        Self {
            address: addr,
            port,
            process_id,
            is_loopback,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OwnedProcessState {
    pub id: String,
    pub process_id: u32,
    pub port: u16,
    pub started_at_utc: String,
    pub is_validated: bool,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeSecurityState {
    pub inspection_available: bool,
    pub is_safe: bool,
    pub has_owned_processes: bool,
    pub listeners: Vec<TcpListenerState>,
    pub detail: String,
    pub owned_processes: Vec<OwnedProcessState>,
}

impl RuntimeSecurityState {
    pub fn unverified(detail: impl Into<String>) -> Self {
        Self {
            inspection_available: false,
            is_safe: false,
            has_owned_processes: false,
            listeners: Vec::new(),
            detail: detail.into(),
            owned_processes: Vec::new(),
        }
    }

    pub fn verified_owned_processes(&self) -> Vec<&OwnedProcessState> {
        self.owned_processes
            .iter()
            .filter(|proc_state| proc_state.is_validated)
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceStatus {
    pub id: String,
    pub display_name: String,
    pub endpoint: String,
    pub is_online: bool,
    pub state_text: String,
    pub detail: String,
    pub status_code: Option<u16>,
    pub elapsed_ms: u64,
}

impl ServiceStatus {
    pub fn new(
        id: impl Into<String>,
        display_name: impl Into<String>,
        endpoint: impl Into<String>,
        is_online: bool,
        detail: impl Into<String>,
        status_code: Option<u16>,
        elapsed_ms: u64,
    ) -> Self {
        Self {
            id: id.into(),
            display_name: display_name.into(),
            endpoint: endpoint.into(),
            is_online,
            state_text: if is_online { "已连接" } else { "未连接" }.to_string(),
            detail: detail.into(),
            status_code,
            elapsed_ms,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentModel {
    pub name: String,
    pub display_name: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OverlayStatus {
    pub is_running: bool,
    pub is_visible: bool,
    pub is_ready: bool,
    pub exclusion_method: String,
    pub capture_protection_ok: Option<bool>,
    pub raw_json: String,
}

/// Policy controlling in-flight requests when a caller or IPC client disconnects.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CancelOnDisconnectPolicy {
    /// Immediately cancel in-flight requests/tasks when the caller or peer disconnects.
    #[default]
    CancelInFlight,
    /// Allow an accepted IPC request to finish even if the peer closes its write half.
    DetachAfterAccept,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NotificationEnvelope {
    pub source_module_id: String,
    pub topic: String,
    pub severity: String,
    pub title: String,
    pub body: String,
    pub created_at: String,
    pub event_id: String,
    pub metadata: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NotificationTestResult {
    pub module_id: String,
    pub command_id: String,
    pub event: String,
    pub event_type: String,
    pub execution_type: String,
    pub published: bool,
    pub requires_host_publication: bool,
    pub title: String,
    pub message: String,
    pub severity: String,
    pub created_at: String,
    pub event_id: String,
    pub sequence: u64,
    pub notification: NotificationEnvelope,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LogFileInfo {
    pub name: String,
    pub length: u64,
    pub updated_at: String,
    #[serde(default)]
    pub updated_at_utc: String,
    pub size_text: String,
}

impl LogFileInfo {
    pub fn new(name: String, length: u64, updated_at: String) -> Self {
        Self::with_utc(name, length, updated_at, String::new())
    }

    pub fn with_utc(name: String, length: u64, updated_at: String, updated_at_utc: String) -> Self {
        let size_text = if length < 1024 {
            format!("{length} B")
        } else if length < 1024 * 1024 {
            format!("{:.1} KB", length as f64 / 1024.0)
        } else {
            format!("{:.1} MB", length as f64 / (1024.0 * 1024.0))
        };
        Self {
            name,
            length,
            updated_at,
            updated_at_utc,
            size_text,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeProcess {
    pub id: String,
    pub display_name: String,
    pub port: u16,
    pub process_id: Option<u32>,
    pub process_is_running: bool,
    pub endpoint_is_online: bool,
    pub state_text: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeState {
    pub started_at: Option<String>,
    pub pid_file_exists: bool,
    pub processes: Vec<RuntimeProcess>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigurationState {
    pub tool_config_exists: bool,
    pub planner_config_exists: bool,
    pub secret_file_exists: bool,
    pub log_directory_exists: bool,
    pub secret_file_path: String,
    pub ark_api_key_configured: bool,
    pub auth_key_configured: bool,
    pub auth_api_key_configured: bool,
    pub settings_file_path: String,
    pub planner_override_config_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SecretConfiguration {
    pub ark_api_key_configured: bool,
    pub auth_key_configured: bool,
    pub auth_api_key_configured: bool,
}

#[derive(Clone, Default, PartialEq, Eq)]
pub struct SecretUpdate {
    pub ark_api_key: String,
    pub auth_key: String,
    pub auth_api_key: String,
}

impl SecretUpdate {
    pub fn is_empty(&self) -> bool {
        self.ark_api_key.trim().is_empty()
            && self.auth_key.trim().is_empty()
            && self.auth_api_key.trim().is_empty()
    }
}

impl std::fmt::Debug for SecretUpdate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mask = |value: &str| if value.is_empty() { "" } else { "****" };
        f.debug_struct("SecretUpdate")
            .field("ark_api_key", &mask(&self.ark_api_key))
            .field("auth_key", &mask(&self.auth_key))
            .field("auth_api_key", &mask(&self.auth_api_key))
            .finish()
    }
}

impl Drop for SecretUpdate {
    fn drop(&mut self) {
        crate::redact::zeroize_string(&mut self.ark_api_key);
        crate::redact::zeroize_string(&mut self.auth_key);
        crate::redact::zeroize_string(&mut self.auth_api_key);
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionState {
    #[serde(default)]
    pub auto_start_enabled: bool,
    #[serde(default = "default_model_name")]
    pub selected_model_name: String,
    #[serde(default = "default_instruction")]
    pub instruction: String,
    #[serde(default = "default_system_prompt")]
    pub system_prompt: String,
    #[serde(default)]
    pub show_system_prompt: bool,
    #[serde(default = "default_overlay_x")]
    pub overlay_x: i32,
    #[serde(default = "default_overlay_y")]
    pub overlay_y: i32,
    #[serde(default = "default_overlay_duration_ms")]
    pub overlay_duration_ms: i32,
    #[serde(default = "default_overlay_radius")]
    pub overlay_radius: i32,
    #[serde(default = "default_planner_api_base_url")]
    pub planner_api_base_url: String,
}

fn default_model_name() -> String {
    PREFERRED_DEFAULT_MODEL_NAME.to_string()
}
fn default_instruction() -> String {
    DEFAULT_TASK_INSTRUCTION.to_string()
}
fn default_system_prompt() -> String {
    DEFAULT_SYSTEM_PROMPT.to_string()
}
fn default_overlay_x() -> i32 {
    DEFAULT_OVERLAY_X
}
fn default_overlay_y() -> i32 {
    DEFAULT_OVERLAY_Y
}
fn default_overlay_duration_ms() -> i32 {
    DEFAULT_OVERLAY_DURATION_MS
}
fn default_overlay_radius() -> i32 {
    DEFAULT_OVERLAY_RADIUS
}
fn default_planner_api_base_url() -> String {
    DEFAULT_PLANNER_API_BASE_URL.to_string()
}

impl Default for SessionState {
    fn default() -> Self {
        Self {
            // Explicit opt-in: never auto-launch subprocesses without user consent.
            auto_start_enabled: false,
            selected_model_name: default_model_name(),
            instruction: default_instruction(),
            system_prompt: default_system_prompt(),
            show_system_prompt: false,
            overlay_x: default_overlay_x(),
            overlay_y: default_overlay_y(),
            overlay_duration_ms: default_overlay_duration_ms(),
            overlay_radius: default_overlay_radius(),
            planner_api_base_url: default_planner_api_base_url(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskRequest {
    pub instruction: String,
    pub model_name: String,
    pub system_prompt: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskEvent {
    pub received_at: String,
    pub kind: String,
    pub title: String,
    pub detail: String,
    pub action: String,
    pub screenshot_data_url: String,
    pub is_error: bool,
    pub raw_json: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ControllerSnapshot {
    pub pid: u32,
    pub security_safe: bool,
    pub security_detail: String,
    pub listeners: Vec<TcpListenerState>,
    pub owned_processes: Vec<OwnedProcessState>,
    pub tool_online: bool,
    pub planner_online: bool,
    pub mcp_online: bool,
    pub runtime_root: String,
    pub checked_at: String,
    pub restart_exhausted: bool,
}

/// Retains a chronological text report independently of the UI's 64-row trace window.
#[derive(Debug, Clone)]
pub struct RunReport {
    max_chars: usize,
    entries: String,
    request: Option<TaskRequest>,
    started_at: Option<String>,
    pub event_count: usize,
    pub is_truncated: bool,
}

impl Default for RunReport {
    fn default() -> Self {
        Self::new(MAX_REPORT_CHARS)
    }
}

impl RunReport {
    pub fn new(max_chars: usize) -> Self {
        Self {
            max_chars,
            entries: String::new(),
            request: None,
            started_at: None,
            event_count: 0,
            is_truncated: false,
        }
    }

    pub fn reset(&mut self, request: Option<TaskRequest>, started_at: Option<String>) {
        self.entries.clear();
        self.request = request;
        self.started_at = started_at;
        self.event_count = 0;
        self.is_truncated = false;
    }

    pub fn add(&mut self, event: &TaskEvent) {
        self.event_count += 1;
        if self.is_truncated {
            return;
        }
        // Screenshots and raw transport JSON remain in the live details pane, not the text report.
        let mut entry = format!(
            "[{}] {}: {}\n{}\n",
            event.received_at, event.kind, event.title, event.detail
        );
        if !event.action.trim().is_empty() {
            entry.push_str(&format!("Action: {}\n", event.action));
        }
        if event.is_error {
            entry.push_str("Result: error\n");
        }
        entry.push('\n');

        let current_chars = self.entries.chars().count();
        let remaining = self.max_chars.saturating_sub(current_chars);
        let entry_chars = entry.chars().count();
        if entry_chars > remaining {
            self.entries.extend(entry.chars().take(remaining));
            self.is_truncated = true;
        } else {
            self.entries.push_str(&entry);
        }
    }

    pub fn create_text(&self, status: &str, duration: &str) -> String {
        let model = self
            .request
            .as_ref()
            .map(|req| req.model_name.as_str())
            .unwrap_or("(no task submitted)");
        let instruction = self
            .request
            .as_ref()
            .map(|req| req.instruction.as_str())
            .unwrap_or("");
        let system_prompt = self
            .request
            .as_ref()
            .map(|req| req.system_prompt.as_str())
            .unwrap_or("");
        let started = self.started_at.as_deref().unwrap_or("");

        let mut text = format!(
            "Doubao Computer Use — task report\nStarted: {started}\nModel: {model}\nStatus: {status}\nDuration: {duration}\nEvents observed: {}\n\nInstruction:\n{instruction}\n\nSystem prompt:\n{system_prompt}\n\nChronological events:\n{}",
            self.event_count, self.entries
        );
        if self.is_truncated {
            text.push_str("\n[Report text limit reached; later event text is omitted.]\n");
        }
        text
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModuleSettings {
    pub planner_base_url: String,
    pub tool_base_url: String,
    pub mcp_base_url: String,
    pub planner_health_path: String,
    pub tool_health_path: String,
    pub mcp_health_path: String,
    pub redact_sensitive_output: bool,
}

impl Default for ModuleSettings {
    fn default() -> Self {
        Self {
            planner_base_url: crate::constants::CANONICAL_PLANNER_BASE_URL.to_string(),
            tool_base_url: crate::constants::CANONICAL_TOOL_BASE_URL.to_string(),
            mcp_base_url: crate::constants::CANONICAL_MCP_BASE_URL.to_string(),
            planner_health_path: crate::constants::PLANNER_HEALTH_PATH.to_string(),
            tool_health_path: crate::constants::TOOL_HEALTH_PATH.to_string(),
            mcp_health_path: crate::constants::MCP_HEALTH_PATH.to_string(),
            redact_sensitive_output: true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_keeps_more_than_ui_window_and_tracks_truncation() {
        let mut report = RunReport::default();
        report.reset(
            Some(TaskRequest {
                instruction: "original instruction".to_string(),
                model_name: "submitted-model".to_string(),
                system_prompt: "original system prompt".to_string(),
            }),
            Some("2026-09-05T10:00:00+09:00".to_string()),
        );
        for i in 0..100 {
            report.add(&TaskEvent {
                received_at: "2026-09-05T10:01:00+09:00".to_string(),
                kind: "agent_step".to_string(),
                title: "Step".to_string(),
                detail: format!("event-{i:03}"),
                action: "click".to_string(),
                screenshot_data_url: "data:image/png;base64,ignored".to_string(),
                is_error: false,
                raw_json: "raw-transport-payload".to_string(),
            });
        }
        let text = report.create_text("Complete", "10 seconds");
        assert!(text.contains("Events observed: 100"));
        assert!(text.contains("submitted-model"));
        assert!(text.contains("original instruction"));
        assert!(text.find("event-000").unwrap() < text.find("event-099").unwrap());
        assert!(!text.contains("raw-transport-payload"));
        assert!(!text.contains("data:image"));
        assert!(!report.is_truncated);

        let mut bounded = RunReport::new(80);
        bounded.add(&TaskEvent {
            received_at: "2026-09-05T10:01:00+09:00".to_string(),
            kind: "agent_step".to_string(),
            title: "Step".to_string(),
            detail: "x".repeat(300),
            action: "click".to_string(),
            screenshot_data_url: String::new(),
            is_error: false,
            raw_json: String::new(),
        });
        bounded.add(&TaskEvent {
            received_at: "2026-09-05T10:01:01+09:00".to_string(),
            kind: "agent_step".to_string(),
            title: "Step".to_string(),
            detail: "not retained".to_string(),
            action: String::new(),
            screenshot_data_url: String::new(),
            is_error: false,
            raw_json: String::new(),
        });
        assert!(bounded.is_truncated);
        assert_eq!(bounded.event_count, 2);
        assert!(
            bounded
                .create_text("Stopped", "1 second")
                .contains("later event text is omitted")
        );

        bounded.reset(
            Some(TaskRequest {
                instruction: "new task".to_string(),
                model_name: "new model".to_string(),
                system_prompt: String::new(),
            }),
            None,
        );
        assert_eq!(bounded.event_count, 0);
        assert!(!bounded.is_truncated);
        assert!(!bounded.create_text("Ready", "0 seconds").contains(&"x".repeat(20)));
    }

    #[test]
    fn secret_update_debug_never_exposes_plaintext() {
        let update = SecretUpdate {
            ark_api_key: "ark-top-secret".to_string(),
            auth_key: "auth-top-secret".to_string(),
            auth_api_key: String::new(),
        };
        let debug = format!("{update:?}");
        assert!(!debug.contains("ark-top-secret"));
        assert!(!debug.contains("auth-top-secret"));
        assert!(debug.contains("****"));
        assert!(!update.is_empty());
    }
}
