//! Pure data model parsed from the host JSON snapshot.
//!
//! Every optional field (`services[].autostart`, `ota`, `hotkeys`, package trust metadata, and
//! extended service/schema fields) is only populated when the host snapshot actually supplies it;
//! missing data is never fabricated.

use std::collections::BTreeMap;

use cpui::{IconName, Tone};
use serde_json::{Map, Value, json};

/// Management center routes handled by this crate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Route {
    System,
    Settings,
    Modules,
    Services,
    Packages,
    Permissions,
}

impl Route {
    pub(crate) const ALL: [Route; 6] = [
        Route::System,
        Route::Settings,
        Route::Modules,
        Route::Services,
        Route::Packages,
        Route::Permissions,
    ];

    pub(crate) const HUB_DESTINATIONS: [Route; 5] = [
        Route::Settings,
        Route::Modules,
        Route::Services,
        Route::Packages,
        Route::Permissions,
    ];

    pub(crate) fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "settings" => Route::Settings,
            "modules" => Route::Modules,
            "services" => Route::Services,
            "packages" => Route::Packages,
            "permissions" => Route::Permissions,
            _ => Route::System,
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Route::System => "system",
            Route::Settings => "settings",
            Route::Modules => "modules",
            Route::Services => "services",
            Route::Packages => "packages",
            Route::Permissions => "permissions",
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Route::System => "系统总览",
            Route::Settings => "设置",
            Route::Modules => "功能组件",
            Route::Services => "后台服务",
            Route::Packages => "更新与安装包",
            Route::Permissions => "权限记录",
        }
    }

    pub(crate) fn description(self) -> &'static str {
        match self {
            Route::System => "集中管理功能组件、后台服务、软件更新、设置与权限记录。",
            Route::Settings => "调整外观主题、各工具设置与快捷键。",
            Route::Modules => "开启或关闭各项功能组件，关闭后仍会保留你的设置。",
            Route::Services => "查看后台服务运行状态与开机自启设置，支持一键启动、停止或重启。",
            Route::Packages => "检查并升级到最新版本，管理内置工具与已安装的扩展包。",
            Route::Permissions => "查看需要系统权限的操作历史、执行结果与说明。",
        }
    }

    pub(crate) fn icon(self) -> IconName {
        match self {
            Route::System => IconName::Wrench,
            Route::Settings => IconName::Settings,
            Route::Modules => IconName::Modules,
            Route::Services => IconName::Server,
            Route::Packages => IconName::Package,
            Route::Permissions => IconName::ShieldCheck,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ToolEntry {
    pub(crate) id: String,
    pub(crate) title: String,
    pub(crate) description: String,
    pub(crate) state: String,
    pub(crate) enabled: bool,
    pub(crate) module: String,
}

#[derive(Debug, Clone)]
pub(crate) struct ModuleEntry {
    pub(crate) id: String,
    pub(crate) title: String,
    pub(crate) description: String,
    pub(crate) state: String,
    pub(crate) enabled: bool,
    pub(crate) tools: Vec<ToolEntry>,
}

#[derive(Debug, Clone)]
pub(crate) struct ServiceEntry {
    pub(crate) id: String,
    pub(crate) title: String,
    pub(crate) state: String,
    pub(crate) execution_mode: String,
    pub(crate) generation: u64,
    pub(crate) pid: u64,
    pub(crate) last_error: String,
    pub(crate) uptime: String,
    pub(crate) restart_count: u64,
    pub(crate) tool_id: String,
    pub(crate) autostart: Option<bool>,
    pub(crate) version: Option<String>,
    pub(crate) ready: Option<bool>,
    pub(crate) readiness_message: Option<String>,
    pub(crate) restart_policy: Option<String>,
    pub(crate) exit_code: Option<i64>,
}

impl ServiceEntry {
    pub(crate) fn normalized_state(&self) -> String {
        self.state.trim().to_ascii_lowercase()
    }

    pub(crate) fn is_running(&self) -> bool {
        matches!(
            self.normalized_state().as_str(),
            "active"
                | "running"
                | "activating"
                | "starting"
                | "degraded"
                | "deactivating"
                | "stopping"
        )
    }

    pub(crate) fn is_healthy(&self) -> bool {
        matches!(
            self.normalized_state().as_str(),
            "active" | "running" | "healthy" | "ready" | "ok"
        ) && self.ready != Some(false)
            && self.last_error.is_empty()
    }

    pub(crate) fn needs_attention(&self) -> bool {
        matches!(
            self.normalized_state().as_str(),
            "failed" | "error" | "degraded" | "warning"
        ) || !self.last_error.is_empty()
    }

    pub(crate) fn can_start(&self) -> bool {
        matches!(
            self.normalized_state().as_str(),
            "inactive" | "stopped" | "failed" | "error" | "unknown" | ""
        )
    }

    pub(crate) fn can_stop(&self) -> bool {
        self.is_running()
    }

    pub(crate) fn execution_mode_label(&self) -> String {
        match self.execution_mode.trim().to_ascii_lowercase().as_str() {
            "managed" => "独立运行".to_owned(),
            "process" => "独立运行".to_owned(),
            "embedded" => "内置运行".to_owned(),
            "external" => "外部服务".to_owned(),
            other => other.to_owned(),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct HotkeyEntry {
    pub(crate) id: String,
    pub(crate) module_id: String,
    pub(crate) command_id: String,
    pub(crate) gesture: String,
    pub(crate) default_gesture: Option<String>,
    pub(crate) scope: Option<String>,
    pub(crate) state: String,
    pub(crate) message: Option<String>,
    pub(crate) disabled: bool,
}

impl HotkeyEntry {
    pub(crate) fn is_conflict(&self) -> bool {
        self.state.trim().eq_ignore_ascii_case("conflict")
    }
}

#[derive(Debug, Clone)]
pub(crate) struct PackageTrustIssue {
    pub(crate) path: Option<String>,
    pub(crate) severity: String,
    pub(crate) message: String,
}

impl PackageTrustIssue {
    pub(crate) fn is_error(&self) -> bool {
        self.severity.trim().eq_ignore_ascii_case("error")
    }
}

#[derive(Debug, Clone)]
pub(crate) struct PackageEntry {
    pub(crate) id: String,
    pub(crate) title: String,
    pub(crate) version: String,
    pub(crate) state: String,
    pub(crate) publisher: Option<String>,
    pub(crate) directory: Option<String>,
    pub(crate) hashes: Option<String>,
    pub(crate) trust_state: Option<String>,
    pub(crate) trust_policy: Option<String>,
    pub(crate) signature_path: Option<String>,
    pub(crate) signing_hook: Option<String>,
    pub(crate) trust_issue_count: Option<u64>,
    pub(crate) module_count: Option<u64>,
    pub(crate) shared_runtime_count: Option<u64>,
    pub(crate) module_ids: Vec<String>,
    pub(crate) trust_issues: Vec<PackageTrustIssue>,
}

impl PackageEntry {
    pub(crate) fn has_metadata(&self) -> bool {
        self.publisher.is_some()
            || self.directory.is_some()
            || self.hashes.is_some()
            || self.trust_state.is_some()
            || self.trust_policy.is_some()
            || self.signature_path.is_some()
            || self.signing_hook.is_some()
            || self.trust_issue_count.is_some()
            || self.module_count.is_some()
            || self.shared_runtime_count.is_some()
            || !self.module_ids.is_empty()
            || !self.trust_issues.is_empty()
    }

    pub(crate) fn effective_issue_count(&self) -> u64 {
        self.trust_issue_count
            .unwrap_or(self.trust_issues.len() as u64)
    }

    pub(crate) fn needs_attention(&self) -> bool {
        let trust_bad = self.trust_state.as_deref().is_some_and(|s| {
            matches!(
                s.trim().to_ascii_lowercase().as_str(),
                "untrusted"
                    | "tampered"
                    | "missing-signature"
                    | "invalid-trust-manifest"
                    | "unsigned-local-trust"
                    | "warning"
                    | "warn"
                    | "failed"
                    | "error"
            )
        });
        let state_bad = matches!(
            self.state.trim().to_ascii_lowercase().as_str(),
            "untrusted"
                | "tampered"
                | "missing-signature"
                | "invalid-trust-manifest"
                | "unsigned-local-trust"
                | "warning"
                | "warn"
                | "failed"
                | "error"
                | "degraded"
        );
        trust_bad
            || state_bad
            || self.effective_issue_count() > 0
            || self.trust_issues.iter().any(PackageTrustIssue::is_error)
    }

    pub(crate) fn is_trusted(&self) -> bool {
        if self.needs_attention() {
            return false;
        }
        let check = |raw: &str| {
            matches!(
                raw.trim().to_ascii_lowercase().as_str(),
                "trusted"
                    | "verified"
                    | "local-trust"
                    | "signature-hook"
                    | "installed"
                    | "ready"
                    | "ok"
                    | "healthy"
            )
        };
        self.trust_state.as_deref().is_some_and(check) || check(&self.state)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OtaCloseTarget {
    pub(crate) id: String,
    pub(crate) display_name: String,
}

#[derive(Debug, Clone)]
pub(crate) struct OtaProgress {
    pub(crate) file: Option<String>,
    pub(crate) received_bytes: Option<u64>,
    pub(crate) total_bytes: Option<u64>,
    pub(crate) percent: Option<f64>,
    pub(crate) text: Option<String>,
    pub(crate) stage: Option<String>,
}

impl OtaProgress {
    pub(crate) fn ratio(&self) -> Option<f64> {
        if let (Some(received), Some(total)) = (self.received_bytes, self.total_bytes)
            && total > 0
        {
            return Some((received as f64 / total as f64).clamp(0.0, 1.0));
        }
        self.percent.and_then(|p| {
            if p.is_finite() {
                Some((p / 100.0).clamp(0.0, 1.0))
            } else {
                None
            }
        })
    }

    pub(crate) fn summary_text(&self) -> String {
        if let Some(text) = &self.text {
            return text.clone();
        }
        if let (Some(received), Some(total)) = (self.received_bytes, self.total_bytes)
            && total > 0
        {
            let pct = (received as f64 * 100.0 / total as f64).clamp(0.0, 100.0);
            return format!(
                "{} / {} ({pct:.0}%)",
                format_bytes(received),
                format_bytes(total)
            );
        }
        if let Some(received) = self.received_bytes {
            return format_bytes(received);
        }
        if let Some(percent) = self.percent {
            return format!("{:.0}%", percent.clamp(0.0, 100.0));
        }
        String::new()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OtaInstallerInfo {
    pub(crate) name: Option<String>,
    pub(crate) kind: Option<String>,
    pub(crate) channel: Option<String>,
    pub(crate) platform: Option<String>,
    pub(crate) distribution: Option<String>,
    pub(crate) source: Option<String>,
    pub(crate) file_name: Option<String>,
    pub(crate) path: Option<String>,
    pub(crate) url: Option<String>,
    pub(crate) version: Option<String>,
    pub(crate) size_bytes: Option<u64>,
    pub(crate) sha256: Option<String>,
    pub(crate) signature: Option<String>,
    pub(crate) managed: Option<bool>,
}

impl OtaInstallerInfo {
    pub(crate) fn is_empty(&self) -> bool {
        self.name.is_none()
            && self.kind.is_none()
            && self.channel.is_none()
            && self.platform.is_none()
            && self.distribution.is_none()
            && self.source.is_none()
            && self.file_name.is_none()
            && self.path.is_none()
            && self.url.is_none()
            && self.version.is_none()
            && self.size_bytes.is_none()
            && self.sha256.is_none()
            && self.signature.is_none()
            && self.managed.is_none()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OtaClosureInfo {
    pub(crate) title: Option<String>,
    pub(crate) intro: Option<String>,
    pub(crate) footnote: Option<String>,
    pub(crate) targets: Vec<OtaCloseTarget>,
    pub(crate) explicit_empty: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OtaPackageState {
    Absent,
    Null,
    Valid { asset: String },
    Invalid,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OtaConsentContext {
    pub(crate) current_version: String,
    pub(crate) latest_version: String,
    pub(crate) overlay_version: Option<String>,
    pub(crate) closure: Option<OtaClosureInfo>,
    pub(crate) installer_name: Option<String>,
}

impl OtaConsentContext {
    pub(crate) fn to_json(&self) -> Value {
        let mut val = json!({
            "currentVersion": self.current_version,
            "latestVersion": self.latest_version,
        });
        let map = val.as_object_mut().expect("object");
        if let Some(overlay) = &self.overlay_version {
            map.insert("overlayVersion".to_owned(), json!(overlay));
        }
        if let Some(installer) = &self.installer_name {
            map.insert("installerName".to_owned(), json!(installer));
        }
        if let Some(closure) = &self.closure {
            let targets: Vec<Value> = closure
                .targets
                .iter()
                .map(|t| json!({ "id": t.id, "displayName": t.display_name }))
                .collect();
            let mut c = json!({ "targets": targets });
            let cm = c.as_object_mut().expect("object");
            if let Some(title) = &closure.title {
                cm.insert("title".to_owned(), json!(title));
            }
            if let Some(intro) = &closure.intro {
                cm.insert("intro".to_owned(), json!(intro));
            }
            if let Some(note) = &closure.footnote {
                cm.insert("footnote".to_owned(), json!(note));
            }
            if closure.explicit_empty {
                cm.insert("explicitEmpty".to_owned(), json!(true));
            }
            map.insert("closure".to_owned(), c);
        }
        val
    }
}

#[derive(Debug, Clone)]
pub(crate) struct OtaSnapshot {
    pub(crate) current_version: Option<String>,
    pub(crate) latest_version: Option<String>,
    pub(crate) overlay_version: Option<String>,
    pub(crate) available: Option<bool>,
    pub(crate) signed: Option<bool>,
    pub(crate) mode: Option<String>,
    pub(crate) has_delta: Option<bool>,
    pub(crate) busy: Option<bool>,
    pub(crate) status: Option<String>,
    pub(crate) reason: Option<String>,
    pub(crate) message: Option<String>,
    pub(crate) error: Option<String>,
    pub(crate) channel: Option<String>,
    pub(crate) source: Option<String>,
    pub(crate) checked_at: Option<String>,
    pub(crate) state_file: Option<String>,
    pub(crate) health_ok: Option<bool>,
    pub(crate) health_message: Option<String>,
    pub(crate) managed_install: Option<bool>,
    pub(crate) installed: Option<bool>,
    pub(crate) installer_meta_invalid: bool,
    pub(crate) progress: Option<OtaProgress>,
    pub(crate) closure: Option<OtaClosureInfo>,
    pub(crate) installer: Option<OtaInstallerInfo>,
    pub(crate) package_state: OtaPackageState,
    pub(crate) invalid_reason: Option<&'static str>,
}

impl OtaSnapshot {
    pub(crate) fn is_busy(&self) -> bool {
        self.busy == Some(true)
            || self.status.as_deref().is_some_and(|s| {
                matches!(
                    s.trim().to_ascii_lowercase().as_str(),
                    "checking" | "downloading" | "applying" | "installing" | "updating"
                )
            })
    }

    pub(crate) fn has_version_info(&self) -> bool {
        self.current_version.is_some()
            || self.latest_version.is_some()
            || self.overlay_version.is_some()
    }

    pub(crate) fn has_metadata(&self) -> bool {
        self.channel.is_some()
            || self.mode.is_some()
            || self.signed.is_some()
            || self.source.is_some()
            || self.checked_at.is_some()
            || self.state_file.is_some()
            || self.has_delta.is_some()
            || self.health_ok.is_some()
            || self.health_message.is_some()
            || self.managed_install.is_some()
            || self.installed.is_some()
            || self.installer.as_ref().is_some_and(|i| !i.is_empty())
    }

    /// Validates this snapshot against `apps/desktop/src/update.rs` invariants and returns the
    /// immutable `(channel, consent)` pair to display and bind into `ota.apply`.
    pub(crate) fn validated_apply_target(
        &self,
    ) -> Result<(Option<String>, OtaConsentContext), &'static str> {
        if self.error.is_some() {
            return Err("更新检查存在错误，请先重新检查更新。");
        }
        if let Some(reason) = self.invalid_reason {
            return Err(reason);
        }
        if self.available != Some(true) {
            return Err("当前没有可安装的更新，请先重新检查。");
        }
        match self.signed {
            Some(true) => {}
            Some(false) => return Err("更新文件未通过安全校验，已停止更新。"),
            None => return Err("缺少安全校验信息，请重新检查更新。"),
        }
        let channel = self
            .channel
            .as_deref()
            .map(|raw| parse_valid_channel(raw).ok_or("更新通道无效，已停止更新。"))
            .transpose()?;
        let current_version = self
            .current_version
            .as_deref()
            .filter(|v| parse_ota_version(v).is_some())
            .ok_or("缺少有效的当前版本号，请重新检查更新。")?
            .to_owned();
        let latest_version = self
            .latest_version
            .as_deref()
            .filter(|v| parse_ota_version(v).is_some())
            .ok_or("缺少有效的目标版本号，请重新检查更新。")?
            .to_owned();
        if parse_ota_version(&latest_version) <= parse_ota_version(&current_version) {
            return Err("当前已是最新版本，无需更新。");
        }
        let overlay_version = match self.mode.as_deref() {
            Some("dev-overlay") => Some(
                self.overlay_version
                    .clone()
                    .unwrap_or_else(|| "dev-overlay".to_owned()),
            ),
            Some(_) if self.overlay_version.is_some() => {
                return Err("版本信息不一致，请重新检查更新。");
            }
            _ => self.overlay_version.clone(),
        };
        if overlay_version
            .as_deref()
            .is_some_and(|v| valid_consent_text(v, 128).is_none())
        {
            return Err("版本标记异常，已停止更新。");
        }
        let installer_name = match &self.package_state {
            OtaPackageState::Valid { asset } => Some(asset.clone()),
            OtaPackageState::Null => None,
            OtaPackageState::Invalid => {
                return Err("安装包信息无效，已停止更新。");
            }
            OtaPackageState::Absent => self
                .installer
                .as_ref()
                .and_then(|i| i.file_name.as_deref().or(i.name.as_deref()))
                .map(|raw| valid_consent_text(raw, 256).ok_or("安装包名称异常，已停止更新。"))
                .transpose()?,
        };
        Ok((
            channel,
            OtaConsentContext {
                current_version,
                latest_version,
                overlay_version,
                closure: self.closure.clone(),
                installer_name,
            },
        ))
    }

    /// Returns the validated `(channel, consent)` pair when this snapshot represents a standard
    /// installed, signed, strictly newer, exact-channel update eligible for single-click apply on
    /// hosts that explicitly report top-level `maintenanceEnrolled: true`.
    pub(crate) fn direct_apply_target(&self) -> Option<(String, OtaConsentContext)> {
        if self.mode.as_deref() != Some("installed")
            || self.overlay_version.is_some()
            || self.installed == Some(false)
            || self.managed_install == Some(false)
            || self.installer_meta_invalid
        {
            return None;
        }
        let (channel, consent) = self.validated_apply_target().ok()?;
        let channel = channel?;
        if consent.overlay_version.is_some() {
            return None;
        }
        if let Some(installer) = &self.installer {
            if installer.managed == Some(false) {
                return None;
            }
            if let Some(inst_channel) = installer.channel.as_deref()
                && parse_valid_channel(inst_channel).as_deref() != Some(channel.as_str())
            {
                return None;
            }
            if let Some(inst_version) = installer.version.as_deref()
                && parse_ota_version(inst_version) != parse_ota_version(&consent.latest_version)
            {
                return None;
            }
        }
        Some((channel, consent))
    }
}

#[derive(Debug, Clone)]
pub(crate) struct AuditEntry {
    pub(crate) module: String,
    pub(crate) action: String,
    pub(crate) time: String,
    pub(crate) result: String,
    pub(crate) reason: String,
}

impl AuditEntry {
    pub(crate) fn is_failure(&self) -> bool {
        matches!(
            self.result.trim().to_ascii_lowercase().as_str(),
            "denied"
                | "deny"
                | "failed"
                | "fail"
                | "error"
                | "rejected"
                | "blocked"
                | "cancelled"
                | "canceled"
        )
    }

    pub(crate) fn is_success(&self) -> bool {
        matches!(
            self.result.trim().to_ascii_lowercase().as_str(),
            "allowed"
                | "allow"
                | "ok"
                | "succeeded"
                | "success"
                | "approved"
                | "passed"
                | "completed"
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FieldKind {
    String,
    Boolean,
    Integer,
    Number,
    Enum,
    Object,
    Array,
}

impl FieldKind {
    pub(crate) fn label(&self) -> &'static str {
        match self {
            FieldKind::String => "文本",
            FieldKind::Boolean => "开关",
            FieldKind::Integer => "整数",
            FieldKind::Number => "数值",
            FieldKind::Enum => "选项",
            FieldKind::Object => "高级配置",
            FieldKind::Array => "列表配置",
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct SchemaField {
    pub(crate) key: String,
    pub(crate) label: String,
    pub(crate) description: String,
    pub(crate) kind: FieldKind,
    pub(crate) options: Vec<String>,
    pub(crate) default_text: String,
    pub(crate) default_bool: bool,
    pub(crate) read_only: bool,
    pub(crate) required: bool,
    pub(crate) minimum: Option<f64>,
    pub(crate) maximum: Option<f64>,
    pub(crate) min_length: Option<u64>,
    pub(crate) max_length: Option<u64>,
    pub(crate) constant_value: Option<String>,
}

impl SchemaField {
    pub(crate) fn constraint_summary(&self) -> String {
        let mut parts = Vec::new();
        if self.read_only {
            parts.push("只读".to_owned());
        }
        if self.required {
            parts.push("必填".to_owned());
        }
        if let Some(min) = self.minimum {
            parts.push(format!("最小 {}", format_number(min)));
        }
        if let Some(max) = self.maximum {
            parts.push(format!("最大 {}", format_number(max)));
        }
        if let Some(min_len) = self.min_length {
            parts.push(format!("最少 {min_len} 字符"));
        }
        if let Some(max_len) = self.max_length {
            parts.push(format!("最多 {max_len} 字符"));
        }
        if let Some(constant) = &self.constant_value {
            parts.push(format!("固定值 {constant}"));
        }
        parts.join(" · ")
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ModuleSettingsData {
    pub(crate) revision: u64,
    pub(crate) fields: Vec<SchemaField>,
    pub(crate) raw_json: String,
}

#[derive(Debug, Clone)]
pub(crate) struct SnapshotData {
    pub(crate) route: Route,
    pub(crate) busy: bool,
    pub(crate) maintenance_enrolled: bool,
    pub(crate) error: String,
    pub(crate) theme: String,
    pub(crate) ui_scale: String,
    pub(crate) modules: Vec<ModuleEntry>,
    pub(crate) services: Vec<ServiceEntry>,
    pub(crate) packages: Vec<PackageEntry>,
    pub(crate) audit: Vec<AuditEntry>,
    pub(crate) hotkeys: Vec<HotkeyEntry>,
    pub(crate) ota: Option<OtaSnapshot>,
    pub(crate) module_settings: BTreeMap<String, ModuleSettingsData>,
    pub(crate) settings_modules: Vec<String>,
}

impl SnapshotData {
    pub(crate) fn from_value(snapshot: &Value) -> Self {
        let route = Route::parse(get_str(snapshot, "_route"));
        let busy = snapshot
            .get("_busy")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let maintenance_enrolled = snapshot
            .get("maintenanceEnrolled")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let error = get_str(snapshot, "_error").trim().to_owned();
        let theme = normalize_theme(get_str(snapshot, "theme")).to_owned();
        let ui_scale = normalize_ui_scale(get_str(snapshot, "uiScale")).to_owned();

        let tools = parse_tools(snapshot.get("tools"));
        let modules = group_modules(&tools);
        let services = parse_services(snapshot.get("services"));
        let packages = parse_packages(snapshot.get("packages"));
        let audit = parse_audit(snapshot.get("audit"));
        let hotkeys = parse_hotkeys(snapshot.get("hotkeys"));
        let ota = parse_ota(snapshot.get("ota"));
        let module_settings = parse_module_settings(snapshot.get("moduleSettings"));

        let mut settings_set: Vec<String> = module_settings.keys().cloned().collect();
        for module in &modules {
            if !module.id.is_empty() && !settings_set.contains(&module.id) {
                settings_set.push(module.id.clone());
            }
        }
        settings_set.sort_by_key(|id| id.to_ascii_lowercase());

        Self {
            route,
            busy,
            maintenance_enrolled,
            error,
            theme,
            ui_scale,
            modules,
            services,
            packages,
            audit,
            hotkeys,
            ota,
            module_settings,
            settings_modules: settings_set,
        }
    }

    pub(crate) fn module_title(&self, module_id: &str) -> Option<&str> {
        self.modules
            .iter()
            .find(|m| m.id == module_id)
            .map(|m| m.title.as_str())
            .filter(|title| !title.is_empty() && *title != module_id)
    }

    pub(crate) fn hotkeys_for_module(&self, module_id: &str) -> Vec<&HotkeyEntry> {
        self.hotkeys
            .iter()
            .filter(|h| h.module_id.eq_ignore_ascii_case(module_id))
            .collect()
    }

    pub(crate) fn services_for_module(&self, module: &ModuleEntry) -> Vec<&ServiceEntry> {
        self.services
            .iter()
            .filter(|svc| {
                !svc.tool_id.is_empty()
                    && (svc.tool_id.eq_ignore_ascii_case(&module.id)
                        || module
                            .tools
                            .iter()
                            .any(|t| t.id.eq_ignore_ascii_case(&svc.tool_id)))
            })
            .collect()
    }

    pub(crate) fn ota_apply_stale_reason(
        &self,
        channel: &Option<String>,
        consent: &OtaConsentContext,
    ) -> Option<&'static str> {
        let Some(ota) = &self.ota else {
            return Some("更新检查信息已清空或失效，请取消后重新检查更新。");
        };
        if ota.is_busy() {
            return Some("正在处理其他更新任务，请稍候再试。");
        }
        match ota.validated_apply_target() {
            Err(reason) => Some(reason),
            Ok((live_channel, live_consent))
                if live_channel != *channel || live_consent != *consent =>
            {
                Some("更新信息已变化，当前确认已过期。请取消后重新查看并确认最新更新。")
            }
            Ok(_) => None,
        }
    }
}

pub(crate) fn normalize_theme(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "light" => "light",
        "dark" => "dark",
        _ => "system",
    }
}

pub(crate) fn theme_label(theme: &str) -> &'static str {
    match normalize_theme(theme) {
        "light" => "浅色",
        "dark" => "深色",
        _ => "跟随系统",
    }
}

pub(crate) fn normalize_ui_scale(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "compact" => "compact",
        "comfortable" => "comfortable",
        "large" => "large",
        _ => "standard",
    }
}

pub(crate) fn ui_scale_label(scale: &str) -> &'static str {
    match normalize_ui_scale(scale) {
        "compact" => "紧凑 (90%)",
        "comfortable" => "舒适 (115%)",
        "large" => "偏大 (130%)",
        _ => "标准 (100%)",
    }
}

pub(crate) fn format_uptime_seconds(secs: u64) -> String {
    if secs >= 86_400 {
        let days = secs / 86_400;
        let hours = (secs % 86_400) / 3_600;
        format!("{days}d {hours}h")
    } else if secs >= 3_600 {
        let hours = secs / 3_600;
        let mins = (secs % 3_600) / 60;
        format!("{hours}h {mins}m")
    } else if secs >= 60 {
        let mins = secs / 60;
        format!("{mins}m")
    } else {
        format!("{secs}s")
    }
}

pub(crate) fn format_version(version: &str) -> String {
    let trimmed = version.trim();
    if trimmed.is_empty() {
        String::new()
    } else if trimmed.starts_with('v') || trimmed.starts_with('V') {
        trimmed.to_owned()
    } else {
        format!("v{trimmed}")
    }
}

pub(crate) fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let value = bytes as f64;
    if value >= GB {
        format!("{:.2} GB", value / GB)
    } else if value >= MB {
        format!("{:.1} MB", value / MB)
    } else if value >= KB {
        format!("{:.0} KB", value / KB)
    } else {
        format!("{bytes} B")
    }
}

pub(crate) fn format_number(value: f64) -> String {
    if value.fract() == 0.0 && value.abs() < 1e15 {
        format!("{value:.0}")
    } else {
        format!("{value}")
    }
}

pub(crate) fn channel_label(raw: &str) -> &str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "stable" => "正式版",
        "beta" => "公测版",
        "nightly" | "canary" | "dev" => "测试版",
        _ => raw.trim(),
    }
}

pub(crate) fn install_mode_label(raw: &str) -> &str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "installed" => "正式安装版",
        "dev-overlay" => "测试覆盖版",
        "portable" => "便携版",
        _ => raw.trim(),
    }
}

pub(crate) fn state_label(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "active" | "running" => "运行中".to_owned(),
        "inactive" | "stopped" => "已停止".to_owned(),
        "activating" | "starting" => "启动中".to_owned(),
        "deactivating" | "stopping" => "停止中".to_owned(),
        "degraded" => "部分异常".to_owned(),
        "warning" | "warn" => "警告".to_owned(),
        "failed" | "error" => "异常".to_owned(),
        "disabled" => "已停用".to_owned(),
        "enabled" => "已启用".to_owned(),
        "ready" => "已就绪".to_owned(),
        "healthy" | "ok" => "正常".to_owned(),
        "trusted" | "installed" | "verified" => "安全可信".to_owned(),
        "local-trust" => "本地可信".to_owned(),
        "signature-hook" => "已通过安全校验".to_owned(),
        "unsigned-local-trust" => "本地未校验".to_owned(),
        "missing-signature" => "未通过安全校验".to_owned(),
        "invalid-trust-manifest" => "校验文件异常".to_owned(),
        "untrusted" | "tampered" => "存在安全风险".to_owned(),
        "conflict" => "冲突".to_owned(),
        "registered" => "已注册".to_owned(),
        "allowed" | "allow" | "approved" => "已允许".to_owned(),
        "denied" | "deny" | "rejected" | "blocked" => "已拒绝".to_owned(),
        "succeeded" | "success" | "passed" | "completed" => "成功".to_owned(),
        "cancelled" | "canceled" => "已取消".to_owned(),
        "unknown" | "" => "未知".to_owned(),
        _ => raw.trim().to_owned(),
    }
}

pub(crate) fn state_tone(raw: &str) -> Tone {
    match raw.trim().to_ascii_lowercase().as_str() {
        "active" | "running" | "healthy" | "ready" | "ok" | "enabled" | "trusted" | "installed"
        | "verified" | "local-trust" | "registered" | "allowed" | "allow" | "approved"
        | "succeeded" | "success" | "passed" | "completed" => Tone::Success,
        "activating" | "starting" | "deactivating" | "stopping" | "signature-hook" => Tone::Accent,
        "degraded" | "warning" | "warn" | "untrusted" | "unsigned-local-trust" => Tone::Warning,
        "failed"
        | "error"
        | "tampered"
        | "missing-signature"
        | "invalid-trust-manifest"
        | "conflict"
        | "denied"
        | "deny"
        | "rejected"
        | "blocked" => Tone::Danger,
        _ => Tone::Neutral,
    }
}

pub(crate) fn ota_status_label(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "idle" => "空闲".to_owned(),
        "checking" => "正在检查".to_owned(),
        "downloading" => "下载中".to_owned(),
        "applying" | "installing" | "updating" => "升级中".to_owned(),
        "available" | "update-available" => "发现新版本".to_owned(),
        "up-to-date" | "current" => "已是最新版本".to_owned(),
        "applied" | "succeeded" | "success" => "已更新".to_owned(),
        "failed" | "error" => "更新失败".to_owned(),
        other => other.to_owned(),
    }
}

pub(crate) fn ota_status_tone(raw: &str) -> Tone {
    match raw.trim().to_ascii_lowercase().as_str() {
        "checking" | "downloading" | "applying" | "installing" | "updating" | "available"
        | "update-available" => Tone::Accent,
        "up-to-date" | "current" | "applied" | "succeeded" | "success" => Tone::Success,
        "failed" | "error" => Tone::Danger,
        _ => Tone::Neutral,
    }
}

fn get_str<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or("")
}

fn get_opt_str(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn get_opt_str_any(value: &Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| get_opt_str(value, key))
}

fn get_opt_bool(value: &Value, key: &str) -> Option<bool> {
    value.get(key).and_then(Value::as_bool)
}

fn get_opt_bool_any(value: &Value, keys: &[&str]) -> Option<bool> {
    keys.iter().find_map(|key| get_opt_bool(value, key))
}

fn get_opt_u64(value: &Value, key: &str) -> Option<u64> {
    match value.get(key) {
        Some(Value::Number(n)) => n
            .as_u64()
            .or_else(|| n.as_i64().filter(|v| *v >= 0).map(|v| v as u64)),
        Some(Value::String(s)) => s.trim().parse::<u64>().ok(),
        _ => None,
    }
}

fn get_opt_u64_any(value: &Value, keys: &[&str]) -> Option<u64> {
    keys.iter().find_map(|key| get_opt_u64(value, key))
}

fn get_opt_i64(value: &Value, key: &str) -> Option<i64> {
    match value.get(key) {
        Some(Value::Number(n)) => n.as_i64(),
        Some(Value::String(s)) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn get_opt_f64(value: &Value, key: &str) -> Option<f64> {
    match value.get(key) {
        Some(Value::Number(n)) => n.as_f64().filter(|f| f.is_finite()),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok().filter(|f| f.is_finite()),
        _ => None,
    }
}

fn get_u64(value: &Value, key: &str) -> u64 {
    get_opt_u64(value, key).unwrap_or(0)
}

fn get_uptime(value: &Value) -> String {
    match value.get("uptime") {
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                "—".to_owned()
            } else {
                trimmed.to_owned()
            }
        }
        Some(Value::Number(n)) => n
            .as_u64()
            .or_else(|| n.as_f64().map(|f| f.max(0.0) as u64))
            .map(format_uptime_seconds)
            .unwrap_or_else(|| "—".to_owned()),
        _ => "—".to_owned(),
    }
}

fn parse_tools(value: Option<&Value>) -> Vec<ToolEntry> {
    let Some(items) = value.and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let id = get_str(item, "id").trim().to_owned();
            if id.is_empty() {
                return None;
            }
            let raw_title = get_str(item, "title").trim();
            let title = if raw_title.is_empty() {
                id.clone()
            } else {
                raw_title.to_owned()
            };
            let description = get_str(item, "description").trim().to_owned();
            let state = get_str(item, "state").trim().to_owned();
            let enabled = item
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let module = get_str(item, "module").trim().to_owned();
            Some(ToolEntry {
                id,
                title,
                description,
                state,
                enabled,
                module,
            })
        })
        .collect()
}

fn group_modules(tools: &[ToolEntry]) -> Vec<ModuleEntry> {
    let mut order: Vec<String> = Vec::new();
    let mut grouped: BTreeMap<String, Vec<ToolEntry>> = BTreeMap::new();
    for tool in tools {
        let key = if tool.module.is_empty() {
            tool.id.clone()
        } else {
            tool.module.clone()
        };
        if !grouped.contains_key(&key) {
            order.push(key.clone());
        }
        grouped.entry(key).or_default().push(tool.clone());
    }

    let mut modules = Vec::with_capacity(order.len());
    for id in order {
        let Some(entries) = grouped.remove(&id) else {
            continue;
        };
        let enabled = entries.iter().any(|t| t.enabled);
        let first = &entries[0];
        let title = if entries.len() == 1 {
            first.title.clone()
        } else {
            let joined = entries
                .iter()
                .map(|t| t.title.as_str())
                .collect::<Vec<_>>()
                .join(" / ");
            if joined.is_empty() {
                id.clone()
            } else {
                joined
            }
        };
        let description = first.description.clone();
        let state = if let Some(err) = entries.iter().find(|t| {
            matches!(
                t.state.trim().to_ascii_lowercase().as_str(),
                "failed" | "error" | "degraded"
            )
        }) {
            err.state.clone()
        } else if !first.state.is_empty() {
            first.state.clone()
        } else if enabled {
            "enabled".to_owned()
        } else {
            "disabled".to_owned()
        };
        modules.push(ModuleEntry {
            id,
            title,
            description,
            state,
            enabled,
            tools: entries,
        });
    }
    modules
}

fn parse_services(value: Option<&Value>) -> Vec<ServiceEntry> {
    let Some(items) = value.and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let id = get_str(item, "id").trim().to_owned();
            if id.is_empty() {
                return None;
            }
            let raw_title = get_str(item, "title").trim();
            let title = if raw_title.is_empty() {
                id.clone()
            } else {
                raw_title.to_owned()
            };
            let readiness = item.get("readiness").and_then(Value::as_object);
            let ready = get_opt_bool(item, "ready")
                .or_else(|| readiness.and_then(|r| r.get("ok").and_then(Value::as_bool)));
            let readiness_message = readiness
                .and_then(|r| r.get("message").and_then(Value::as_str))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            Some(ServiceEntry {
                id,
                title,
                state: get_str(item, "state").trim().to_owned(),
                execution_mode: get_str(item, "executionMode").trim().to_owned(),
                generation: get_u64(item, "generation"),
                pid: get_u64(item, "pid"),
                last_error: get_str(item, "lastError").trim().to_owned(),
                uptime: get_uptime(item),
                restart_count: get_u64(item, "restartCount"),
                tool_id: get_str(item, "toolId").trim().to_owned(),
                autostart: get_opt_bool(item, "autostart"),
                version: get_opt_str(item, "version"),
                ready,
                readiness_message,
                restart_policy: get_opt_str(item, "restartPolicy"),
                exit_code: get_opt_i64(item, "exitCode"),
            })
        })
        .collect()
}

fn parse_hotkeys(value: Option<&Value>) -> Vec<HotkeyEntry> {
    let Some(items) = value.and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let id = get_opt_str(item, "id").unwrap_or_default();
            let module_id = get_opt_str_any(item, &["moduleId", "module"]).unwrap_or_default();
            let command_id = get_opt_str_any(item, &["commandId", "command"]).unwrap_or_default();
            let gesture = get_opt_str(item, "gesture").unwrap_or_default();
            if id.is_empty() && command_id.is_empty() && gesture.is_empty() {
                return None;
            }
            Some(HotkeyEntry {
                id,
                module_id,
                command_id,
                gesture,
                default_gesture: get_opt_str(item, "defaultGesture"),
                scope: get_opt_str(item, "scope"),
                state: get_opt_str(item, "state").unwrap_or_default(),
                message: get_opt_str(item, "message"),
                disabled: get_opt_bool(item, "disabled").unwrap_or(false),
            })
        })
        .collect()
}

fn parse_trust_issues(value: Option<&Value>) -> Vec<PackageTrustIssue> {
    let Some(items) = value.and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| match item {
            Value::String(s) => {
                let message = s.trim();
                (!message.is_empty()).then(|| PackageTrustIssue {
                    path: None,
                    severity: "warning".to_owned(),
                    message: message.to_owned(),
                })
            }
            Value::Object(_) => {
                let message = get_opt_str(item, "message")?;
                let severity =
                    get_opt_str(item, "severity").unwrap_or_else(|| "warning".to_owned());
                Some(PackageTrustIssue {
                    path: get_opt_str(item, "path"),
                    severity,
                    message,
                })
            }
            _ => None,
        })
        .collect()
}

fn parse_packages(value: Option<&Value>) -> Vec<PackageEntry> {
    let Some(items) = value.and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let id = get_str(item, "id").trim().to_owned();
            if id.is_empty() {
                return None;
            }
            let raw_title = get_str(item, "title").trim();
            let title = if raw_title.is_empty() {
                id.clone()
            } else {
                raw_title.to_owned()
            };
            let trust_obj = item.get("trust").filter(|v| v.is_object());
            let trust_state = get_opt_str(item, "trustState")
                .or_else(|| trust_obj.and_then(|t| get_opt_str(t, "state")));
            let trust_policy = get_opt_str(item, "trustPolicy")
                .or_else(|| trust_obj.and_then(|t| get_opt_str(t, "policy")));
            let signature_path = get_opt_str(item, "signaturePath")
                .or_else(|| trust_obj.and_then(|t| get_opt_str(t, "signaturePath")));
            let signing_hook = get_opt_str(item, "signingHook")
                .or_else(|| trust_obj.and_then(|t| get_opt_str(t, "signingHook")));
            let trust_issue_count = get_opt_u64(item, "trustIssueCount")
                .or_else(|| trust_obj.and_then(|t| get_opt_u64(t, "issueCount")));
            let hashes = get_opt_str(item, "hashes").or_else(|| {
                trust_obj.and_then(|t| get_opt_str_any(t, &["hashes", "hashManifest"]))
            });
            let trust_issues = {
                let direct = parse_trust_issues(item.get("trustIssues"));
                if !direct.is_empty() {
                    direct
                } else {
                    let from_issues = parse_trust_issues(item.get("issues"));
                    if !from_issues.is_empty() {
                        from_issues
                    } else {
                        trust_obj
                            .map(|t| parse_trust_issues(t.get("issues")))
                            .unwrap_or_default()
                    }
                }
            };
            let module_ids = item
                .get("moduleIds")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned)
                        .collect()
                })
                .unwrap_or_default();

            Some(PackageEntry {
                id,
                title,
                version: get_str(item, "version").trim().to_owned(),
                state: get_str(item, "state").trim().to_owned(),
                publisher: get_opt_str(item, "publisher"),
                directory: get_opt_str(item, "directory"),
                hashes,
                trust_state,
                trust_policy,
                signature_path,
                signing_hook,
                trust_issue_count,
                module_count: get_opt_u64(item, "moduleCount"),
                shared_runtime_count: get_opt_u64(item, "sharedRuntimeCount"),
                module_ids,
                trust_issues,
            })
        })
        .collect()
}

fn parse_ota_version(value: &str) -> Option<(u64, u64, u64)> {
    let mut parts = value.split('.');
    let parse_part = |p: Option<&str>| {
        let s = p?;
        (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
            .then(|| s.parse::<u64>().ok())
            .flatten()
    };
    let major = parse_part(parts.next())?;
    let minor = parse_part(parts.next())?;
    let patch = parse_part(parts.next())?;
    parts.next().is_none().then_some((major, minor, patch))
}

fn parse_valid_channel(raw: &str) -> Option<String> {
    let mut bytes = raw.bytes();
    let first = bytes.next()?;
    (raw.len() <= 32
        && first.is_ascii_alphanumeric()
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
    .then(|| raw.to_ascii_lowercase())
    .filter(|s| s != "local")
}

fn valid_consent_text(raw: &str, max_chars: usize) -> Option<String> {
    let trimmed = raw.trim();
    (!trimmed.is_empty()
        && !trimmed.chars().any(char::is_control)
        && trimmed.chars().count() <= max_chars)
        .then(|| trimmed.to_owned())
}

fn opt_consent_text(
    obj: &Value,
    key: &str,
    max_chars: usize,
    invalid: &mut Option<&'static str>,
) -> Option<String> {
    match obj.get(key) {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.trim().is_empty() => None,
        Some(Value::String(s)) => valid_consent_text(s, max_chars).or_else(|| {
            invalid.get_or_insert("更新确认信息包含非法文本或超出长度限制。");
            None
        }),
        Some(_) => {
            invalid.get_or_insert("更新确认信息字段格式无效。");
            None
        }
    }
}

fn parse_ota_targets(value: &Value, invalid: &mut Option<&'static str>) -> Vec<OtaCloseTarget> {
    let Some(items) = value.as_array() else {
        invalid.get_or_insert("待关闭程序列表异常，已停止更新。");
        return Vec::new();
    };
    let mut seen = std::collections::BTreeSet::new();
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let target = match item {
            Value::String(s) => valid_consent_text(s, 128).map(|name| OtaCloseTarget {
                id: name.clone(),
                display_name: name,
            }),
            Value::Object(_) => {
                let display = get_opt_str_any(item, &["displayName", "title", "name", "id"])
                    .and_then(|s| valid_consent_text(&s, 256));
                let id = match item.get("id") {
                    Some(Value::String(s)) => valid_consent_text(s, 128),
                    Some(_) => None,
                    None => display.as_deref().and_then(|s| valid_consent_text(s, 128)),
                };
                id.zip(display)
                    .map(|(id, display_name)| OtaCloseTarget { id, display_name })
            }
            _ => None,
        };
        let Some(target) = target else {
            invalid.get_or_insert("待关闭程序列表异常，已停止更新。");
            continue;
        };
        if !seen.insert(target.id.to_ascii_lowercase()) {
            invalid.get_or_insert("待关闭程序列表异常，已停止更新。");
            continue;
        }
        out.push(target);
    }
    out
}

fn parse_ota_closure(ota: &Value, invalid: &mut Option<&'static str>) -> Option<OtaClosureInfo> {
    if let Some(closure) = ota.get("closure").filter(|v| !v.is_null()) {
        match closure {
            Value::Array(_) => {
                let targets = parse_ota_targets(closure, invalid);
                return Some(OtaClosureInfo {
                    title: None,
                    intro: None,
                    footnote: None,
                    explicit_empty: targets.is_empty(),
                    targets,
                });
            }
            Value::Object(_) => {
                let targets_node = closure
                    .get("targets")
                    .or_else(|| closure.get("closeTargets"))
                    .or_else(|| closure.get("items"));
                let targets = match targets_node {
                    None | Some(Value::Null) => Vec::new(),
                    Some(node) => parse_ota_targets(node, invalid),
                };
                let explicit_empty_raw = match closure.get("explicitEmpty") {
                    None | Some(Value::Null) => None,
                    Some(Value::Bool(b)) => Some(*b),
                    Some(_) => {
                        invalid.get_or_insert("待关闭程序列表异常，已停止更新。");
                        None
                    }
                };
                if explicit_empty_raw.is_some_and(|flag| flag != targets.is_empty()) {
                    invalid.get_or_insert("待关闭程序列表异常，已停止更新。");
                }
                let explicit_empty = explicit_empty_raw
                    .unwrap_or(targets_node.is_some_and(Value::is_array) && targets.is_empty());
                let title = opt_consent_text(closure, "title", 256, invalid);
                let intro = opt_consent_text(closure, "intro", 1024, invalid);
                let footnote = opt_consent_text(closure, "footnote", 1024, invalid);
                if title.is_some()
                    || intro.is_some()
                    || footnote.is_some()
                    || !targets.is_empty()
                    || explicit_empty
                    || targets_node.is_some()
                {
                    return Some(OtaClosureInfo {
                        title,
                        intro,
                        footnote,
                        targets,
                        explicit_empty,
                    });
                }
            }
            _ => {
                invalid.get_or_insert("待关闭程序信息异常，已停止更新。");
            }
        }
    }
    ["closeTargets", "targets", "programsToClose"]
        .iter()
        .find_map(|key| ota.get(*key).filter(|v| v.is_array()))
        .map(|arr| {
            let targets = parse_ota_targets(arr, invalid);
            OtaClosureInfo {
                title: None,
                intro: None,
                footnote: None,
                explicit_empty: targets.is_empty(),
                targets,
            }
        })
}

fn parse_ota_progress(value: Option<&Value>) -> Option<OtaProgress> {
    let val = value?;
    match val {
        Value::Number(n) => {
            let percent = n.as_f64().filter(|f| f.is_finite())?;
            Some(OtaProgress {
                file: None,
                received_bytes: None,
                total_bytes: None,
                percent: Some(percent),
                text: None,
                stage: None,
            })
        }
        Value::Object(_) => {
            let progress = OtaProgress {
                file: get_opt_str(val, "file"),
                received_bytes: get_opt_u64_any(val, &["receivedBytes", "received"]),
                total_bytes: get_opt_u64_any(val, &["totalBytes", "total"]),
                percent: get_opt_f64(val, "percent").or_else(|| get_opt_f64(val, "percentValue")),
                text: get_opt_str(val, "text"),
                stage: get_opt_str_any(val, &["stage", "phase"]),
            };
            let has_any = progress.file.is_some()
                || progress.received_bytes.is_some()
                || progress.total_bytes.is_some()
                || progress.percent.is_some()
                || progress.text.is_some()
                || progress.stage.is_some();
            has_any.then_some(progress)
        }
        _ => None,
    }
}

fn parse_ota_installer(ota: &Value) -> Option<OtaInstallerInfo> {
    let mut info = match ota.get("installer") {
        Some(Value::String(s)) => {
            let name = s.trim();
            OtaInstallerInfo {
                name: (!name.is_empty()).then(|| name.to_owned()),
                kind: None,
                channel: None,
                platform: None,
                distribution: None,
                source: None,
                file_name: None,
                path: None,
                url: None,
                version: None,
                size_bytes: None,
                sha256: None,
                signature: None,
                managed: None,
            }
        }
        Some(obj @ Value::Object(_)) => OtaInstallerInfo {
            name: get_opt_str(obj, "name"),
            kind: get_opt_str_any(obj, &["kind", "format", "type"]),
            channel: get_opt_str(obj, "channel"),
            platform: get_opt_str_any(obj, &["platform", "rid"]),
            distribution: get_opt_str_any(obj, &["distribution", "mode"]),
            source: get_opt_str(obj, "source"),
            file_name: get_opt_str(obj, "fileName"),
            path: get_opt_str(obj, "path"),
            url: get_opt_str(obj, "url"),
            version: get_opt_str(obj, "version"),
            size_bytes: get_opt_u64_any(obj, &["sizeBytes", "size"]),
            sha256: get_opt_str(obj, "sha256"),
            signature: get_opt_str(obj, "signature"),
            managed: get_opt_bool(obj, "managed"),
        },
        _ => OtaInstallerInfo {
            name: None,
            kind: None,
            channel: None,
            platform: None,
            distribution: None,
            source: None,
            file_name: None,
            path: None,
            url: None,
            version: None,
            size_bytes: None,
            sha256: None,
            signature: None,
            managed: None,
        },
    };

    if info.name.is_none() {
        info.name = get_opt_str(ota, "installerName");
    }
    if info.path.is_none() {
        info.path = get_opt_str(ota, "installerPath");
    }
    if info.url.is_none() {
        info.url = get_opt_str(ota, "installerUrl");
    }
    if info.platform.is_none() {
        info.platform = get_opt_str_any(ota, &["platform", "rid"]);
    }
    if info.distribution.is_none() {
        info.distribution = get_opt_str(ota, "distribution");
    }
    if let Some(pkg) = ota.get("package").filter(|v| v.is_object()) {
        if info.kind.is_none() {
            info.kind = get_opt_str(pkg, "kind");
        }
        if info.file_name.is_none() {
            info.file_name = get_opt_str(pkg, "asset");
        }
        if info.size_bytes.is_none() {
            info.size_bytes = get_opt_u64_any(pkg, &["size", "sizeBytes"]);
        }
        if info.sha256.is_none() {
            info.sha256 = get_opt_str(pkg, "sha256");
        }
    }

    (!info.is_empty()).then_some(info)
}

fn parse_ota(value: Option<&Value>) -> Option<OtaSnapshot> {
    let ota = value.filter(|v| v.is_object())?;
    let mut invalid_reason = None;
    for key in ["currentVersion", "latestVersion", "channel", "mode"] {
        match ota.get(key) {
            None | Some(Value::Null) => {}
            Some(Value::String(s)) if !s.chars().any(char::is_control) => {
                if key == "channel" && parse_valid_channel(s).is_none() {
                    invalid_reason.get_or_insert("更新通道无效，已停止更新。");
                }
            }
            Some(_) => {
                invalid_reason.get_or_insert("更新信息格式异常，请重新检查更新。");
            }
        }
    }
    if [
        "signed",
        "available",
        "updateAvailable",
        "installed",
        "isVelopackManagedInstall",
        "managedInstall",
    ]
    .iter()
    .any(|k| ota.get(*k).is_some_and(|v| !v.is_null() && !v.is_boolean()))
    {
        invalid_reason.get_or_insert("更新状态异常，请重新检查更新。");
    }
    if let (Some(a), Some(b)) = (
        get_opt_bool(ota, "available"),
        get_opt_bool(ota, "updateAvailable"),
    ) && a != b
    {
        invalid_reason.get_or_insert("更新状态不一致，请重新检查更新。");
    }
    let installer_meta_invalid = match ota.get("installer") {
        None | Some(Value::Null) | Some(Value::String(_)) => false,
        Some(Value::Object(obj)) => {
            obj.get("channel").is_some_and(|v| {
                !v.is_null() && v.as_str().is_none_or(|s| parse_valid_channel(s).is_none())
            }) || obj.get("version").is_some_and(|v| {
                !v.is_null() && v.as_str().is_none_or(|s| parse_ota_version(s).is_none())
            }) || obj
                .get("managed")
                .is_some_and(|v| !v.is_null() && !v.is_boolean())
                || obj
                    .get("sha256")
                    .is_some_and(|v| !v.is_null() && !v.is_string())
        }
        Some(_) => true,
    } || ota.get("package").and_then(Value::as_object).is_some_and(
        |pkg| {
            pkg.get("sha256")
                .is_some_and(|v| !v.is_null() && !v.is_string())
        },
    ) || {
        let pkg_sha = ota
            .get("package")
            .filter(|v| v.is_object())
            .and_then(|pkg| get_opt_str(pkg, "sha256"));
        let inst_sha = ota
            .get("installer")
            .filter(|v| v.is_object())
            .and_then(|inst| get_opt_str(inst, "sha256"));
        matches!((pkg_sha, inst_sha), (Some(a), Some(b)) if !a.eq_ignore_ascii_case(&b))
    };
    let package_state = match ota.get("package") {
        None => OtaPackageState::Absent,
        Some(Value::Null) => OtaPackageState::Null,
        Some(Value::Object(pkg)) => pkg
            .get("asset")
            .and_then(Value::as_str)
            .and_then(|s| valid_consent_text(s, 256))
            .map_or_else(
                || {
                    invalid_reason.get_or_insert("安装包信息无效，已停止更新。");
                    OtaPackageState::Invalid
                },
                |asset| OtaPackageState::Valid { asset },
            ),
        Some(_) => {
            invalid_reason.get_or_insert("安装包信息无效，已停止更新。");
            OtaPackageState::Invalid
        }
    };
    let mode = get_opt_str(ota, "mode");
    let raw_overlay = opt_consent_text(ota, "overlayVersion", 128, &mut invalid_reason);
    let overlay_version = raw_overlay
        .or_else(|| (mode.as_deref() == Some("dev-overlay")).then(|| "dev-overlay".to_owned()));
    let closure = parse_ota_closure(ota, &mut invalid_reason);
    let health = ota.get("health").filter(|v| v.is_object());
    let snap = OtaSnapshot {
        current_version: get_opt_str(ota, "currentVersion"),
        latest_version: get_opt_str(ota, "latestVersion"),
        overlay_version,
        available: get_opt_bool_any(ota, &["available", "updateAvailable"]),
        signed: get_opt_bool(ota, "signed"),
        mode,
        has_delta: get_opt_bool(ota, "hasDelta"),
        busy: get_opt_bool(ota, "busy"),
        status: get_opt_str(ota, "status"),
        reason: get_opt_str(ota, "reason"),
        message: get_opt_str(ota, "message"),
        error: get_opt_str(ota, "error"),
        channel: get_opt_str(ota, "channel"),
        source: get_opt_str(ota, "source"),
        checked_at: get_opt_str_any(ota, &["checkedAt", "checkedAtUtc"]),
        state_file: get_opt_str(ota, "stateFile"),
        health_ok: get_opt_bool(ota, "healthOk")
            .or_else(|| health.and_then(|h| get_opt_bool(h, "ok"))),
        health_message: health.and_then(|h| get_opt_str(h, "message")),
        managed_install: get_opt_bool_any(ota, &["isVelopackManagedInstall", "managedInstall"]),
        installed: get_opt_bool(ota, "installed"),
        installer_meta_invalid,
        progress: parse_ota_progress(ota.get("progress")),
        closure,
        installer: parse_ota_installer(ota),
        package_state,
        invalid_reason,
    };
    let has_any = snap.current_version.is_some()
        || snap.latest_version.is_some()
        || snap.overlay_version.is_some()
        || snap.available.is_some()
        || snap.signed.is_some()
        || snap.mode.is_some()
        || snap.has_delta.is_some()
        || snap.busy.is_some()
        || snap.status.is_some()
        || snap.reason.is_some()
        || snap.message.is_some()
        || snap.error.is_some()
        || snap.channel.is_some()
        || snap.source.is_some()
        || snap.checked_at.is_some()
        || snap.state_file.is_some()
        || snap.health_ok.is_some()
        || snap.health_message.is_some()
        || snap.managed_install.is_some()
        || snap.installed.is_some()
        || snap.installer_meta_invalid
        || snap.progress.is_some()
        || snap.closure.is_some()
        || snap.installer.is_some()
        || !matches!(snap.package_state, OtaPackageState::Absent)
        || snap.invalid_reason.is_some();
    has_any.then_some(snap)
}

fn parse_audit(value: Option<&Value>) -> Vec<AuditEntry> {
    let Some(items) = value.and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .map(|item| AuditEntry {
            module: get_str(item, "module").trim().to_owned(),
            action: get_str(item, "action").trim().to_owned(),
            time: get_str(item, "time").trim().to_owned(),
            result: get_str(item, "result").trim().to_owned(),
            reason: get_str(item, "reason").trim().to_owned(),
        })
        .collect()
}

fn parse_module_settings(value: Option<&Value>) -> BTreeMap<String, ModuleSettingsData> {
    let mut out = BTreeMap::new();
    let Some(map) = value.and_then(Value::as_object) else {
        return out;
    };
    for (module_id, entry) in map {
        let revision = get_u64(entry, "revision");
        let values_obj = parse_object_or_json_string(entry.get("values"));
        let schema_obj = parse_object_or_json_string(entry.get("schema"));
        let fields = build_schema_fields(schema_obj.as_ref(), values_obj.as_ref());
        let raw_json = values_obj
            .as_ref()
            .and_then(|obj| serde_json::to_string_pretty(obj).ok())
            .unwrap_or_else(|| "{}".to_owned());
        out.insert(
            module_id.clone(),
            ModuleSettingsData {
                revision,
                fields,
                raw_json,
            },
        );
    }
    out
}

fn parse_object_or_json_string(value: Option<&Value>) -> Option<Map<String, Value>> {
    match value {
        Some(Value::Object(map)) => Some(map.clone()),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return None;
            }
            match serde_json::from_str::<Value>(trimmed) {
                Ok(Value::Object(map)) => Some(map),
                _ => None,
            }
        }
        _ => None,
    }
}

fn build_schema_fields(
    schema: Option<&Map<String, Value>>,
    values: Option<&Map<String, Value>>,
) -> Vec<SchemaField> {
    let Some(schema) = schema else {
        return Vec::new();
    };
    let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
        return Vec::new();
    };
    let required: Vec<String> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();

    let mut keys: Vec<&String> = properties.keys().collect();
    keys.sort_by_key(|k| k.to_ascii_lowercase());

    let mut fields = Vec::with_capacity(keys.len());
    for key in keys {
        let Some(prop) = properties.get(key).and_then(Value::as_object) else {
            continue;
        };
        let label = prop
            .get("title")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(key)
            .to_owned();
        let description = prop
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        let current_value = values.and_then(|v| v.get(key));
        let default_value = prop.get("default");
        let const_value = prop.get("const");
        let effective = current_value.or(default_value).or(const_value);

        let options: Vec<String> = prop
            .get("enum")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .map(value_to_editor_text)
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();

        let type_str = prop
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("string")
            .trim()
            .to_ascii_lowercase();

        let kind = if !options.is_empty() {
            FieldKind::Enum
        } else {
            match type_str.as_str() {
                "boolean" => FieldKind::Boolean,
                "integer" => FieldKind::Integer,
                "number" => FieldKind::Number,
                "object" => FieldKind::Object,
                "array" => FieldKind::Array,
                _ => FieldKind::String,
            }
        };

        let mut default_text = effective.map(value_to_editor_text).unwrap_or_default();
        if kind == FieldKind::Enum && !options.is_empty() && !options.contains(&default_text) {
            if let Some(matched) = options
                .iter()
                .find(|opt| opt.eq_ignore_ascii_case(&default_text))
            {
                default_text = matched.clone();
            } else {
                default_text = options[0].clone();
            }
        }
        let default_bool = effective.and_then(Value::as_bool).unwrap_or(false);
        let constant_value = const_value.map(value_to_editor_text);
        let read_only = prop
            .get("readOnly")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || constant_value.is_some();

        fields.push(SchemaField {
            key: key.clone(),
            label,
            description,
            kind,
            options,
            default_text,
            default_bool,
            read_only,
            required: required.iter().any(|r| r == key),
            minimum: prop.get("minimum").and_then(Value::as_f64),
            maximum: prop.get("maximum").and_then(Value::as_f64),
            min_length: prop.get("minLength").and_then(Value::as_u64),
            max_length: prop.get("maxLength").and_then(Value::as_u64),
            constant_value,
        });
    }
    fields
}

pub(crate) fn value_to_editor_text(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Object(_) | Value::Array(_) => {
            serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
        }
        _ => value.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_empty_snapshot_without_mock_entries() {
        let snap = SnapshotData::from_value(&json!({}));
        assert_eq!(snap.route, Route::System);
        assert!(!snap.busy);
        assert!(snap.error.is_empty());
        assert_eq!(snap.theme, "system");
        assert!(snap.modules.is_empty());
        assert!(snap.services.is_empty());
        assert!(snap.packages.is_empty());
        assert!(snap.audit.is_empty());
        assert!(snap.hotkeys.is_empty());
        assert!(snap.ota.is_none());
        assert!(snap.settings_modules.is_empty());
    }

    #[test]
    fn groups_tools_by_module_and_formats_uptime() {
        let raw = json!({
            "_route": "modules",
            "tools": [
                {"id": "t1", "title": "粘贴图片", "description": "快捷粘贴", "state": "ready", "enabled": true, "module": "paste-image"},
                {"id": "t2", "title": "图片预览", "description": "预览", "state": "disabled", "enabled": false, "module": "paste-image"},
                {"id": "t3", "title": "输入法", "description": "切换", "state": "disabled", "enabled": false, "module": ""}
            ],
            "services": [
                {"id": "svc-1", "title": "通知服务", "state": "active", "executionMode": "managed", "generation": 3, "pid": 4242, "lastError": "", "uptime": 3725, "restartCount": 1, "toolId": "remote-notifications"}
            ]
        });
        let snap = SnapshotData::from_value(&raw);
        assert_eq!(snap.route, Route::Modules);
        assert_eq!(snap.modules.len(), 2);
        assert_eq!(snap.modules[0].id, "paste-image");
        assert!(snap.modules[0].enabled);
        assert_eq!(snap.modules[0].tools.len(), 2);
        assert_eq!(snap.modules[1].id, "t3");
        assert!(!snap.modules[1].enabled);
        assert_eq!(snap.services[0].uptime, "1h 2m");
        assert_eq!(snap.services[0].generation, 3);
        assert_eq!(snap.services[0].pid, 4242);
        assert_eq!(snap.services[0].autostart, None);
    }

    #[test]
    fn parses_optional_service_autostart_and_ota_and_trust_without_fabrication() {
        let raw = json!({
            "services": [
                {
                    "id": "svc-a",
                    "title": "服务 A",
                    "state": "active",
                    "executionMode": "managed",
                    "generation": 2,
                    "pid": 100,
                    "lastError": "",
                    "uptime": 120,
                    "restartCount": 0,
                    "toolId": "alpha",
                    "autostart": true,
                    "version": "2.1.0",
                    "readiness": { "ok": true, "message": "管道就绪" }
                },
                {
                    "id": "svc-b",
                    "title": "服务 B",
                    "state": "inactive",
                    "executionMode": "embedded",
                    "generation": 1,
                    "pid": 0,
                    "lastError": "",
                    "uptime": 0,
                    "restartCount": 0,
                    "toolId": "beta"
                }
            ],
            "ota": {
                "currentVersion": "1.0.0",
                "latestVersion": "1.2.0",
                "available": true,
                "status": "downloading",
                "progress": {
                    "file": "MyPowerTools-win-x64.zip",
                    "receivedBytes": 5_242_880,
                    "totalBytes": 10_485_760
                },
                "closure": {
                    "targets": [
                        { "id": "shell", "displayName": "MyPowerTools" },
                        { "id": "runner", "displayName": "MyPowerTools Runner" }
                    ],
                    "footnote": "升级后将自动重新启动。"
                },
                "installer": {
                    "kind": "velopack",
                    "platform": "win-x64",
                    "distribution": "full",
                    "fileName": "MyPowerTools-1.2.0-full.nupkg",
                    "sizeBytes": 52_428_800
                }
            },
            "packages": [
                {
                    "id": "pkg-a",
                    "title": "包 A",
                    "version": "1.0.0",
                    "state": "installed",
                    "publisher": "MyPowerTools",
                    "trustState": "unsigned-local-trust",
                    "trustPolicy": "local",
                    "hashes": "shared/package.hashes.json",
                    "signaturePath": "shared/package.signature.json",
                    "trustIssueCount": 1,
                    "moduleIds": ["alpha"],
                    "issues": [
                        { "path": "shared/package.signature.json", "severity": "warning", "message": "本地未签名包" }
                    ]
                },
                {
                    "id": "pkg-b",
                    "title": "包 B",
                    "version": "0.1.0",
                    "state": "ready"
                }
            ],
            "hotkeys": [
                {
                    "id": "hk-1",
                    "moduleId": "alpha",
                    "commandId": "alpha.run",
                    "gesture": "Ctrl+Shift+A",
                    "defaultGesture": "Ctrl+Alt+A",
                    "state": "conflict",
                    "message": "与系统快捷键冲突"
                }
            ]
        });
        let snap = SnapshotData::from_value(&raw);
        assert_eq!(snap.services[0].autostart, Some(true));
        assert_eq!(snap.services[0].ready, Some(true));
        assert_eq!(snap.services[0].version.as_deref(), Some("2.1.0"));
        assert_eq!(snap.services[1].autostart, None);
        assert_eq!(snap.services[1].execution_mode_label(), "内置运行");

        let ota = snap.ota.as_ref().expect("ota parsed");
        assert_eq!(ota.current_version.as_deref(), Some("1.0.0"));
        assert_eq!(ota.latest_version.as_deref(), Some("1.2.0"));
        assert_eq!(ota.available, Some(true));
        let prog = ota.progress.as_ref().expect("progress parsed");
        assert_eq!(prog.ratio(), Some(0.5));
        assert_eq!(prog.summary_text(), "5.0 MB / 10.0 MB (50%)");
        assert_eq!(ota.closure.as_ref().unwrap().targets.len(), 2);
        assert_eq!(
            ota.installer.as_ref().unwrap().platform.as_deref(),
            Some("win-x64")
        );

        assert!(snap.packages[0].has_metadata());
        assert!(snap.packages[0].needs_attention());
        assert_eq!(snap.packages[0].effective_issue_count(), 1);
        assert!(!snap.packages[1].has_metadata());
        assert!(snap.packages[1].is_trusted());

        assert_eq!(snap.hotkeys_for_module("alpha").len(), 1);
        assert!(snap.hotkeys[0].is_conflict());
    }

    #[test]
    fn parses_module_settings_from_string_or_object_schema() {
        let raw = json!({
            "moduleSettings": {
                "alpha": {
                    "schema": r#"{"properties":{"retries":{"type":"integer","minimum":1,"maximum":5},"mode":{"type":"string","enum":["fast","safe"]},"tag":{"type":"string","minLength":2,"maxLength":10}},"required":["retries"]}"#,
                    "values": {"retries": 3, "mode": "safe", "tag": "dev"},
                    "revision": 7
                },
                "beta": {
                    "schema": {"properties": {"enabled": {"type": "boolean", "title": "启用同步"}}},
                    "values": {"enabled": true},
                    "revision": 2
                }
            }
        });
        let snap = SnapshotData::from_value(&raw);
        let alpha = snap.module_settings.get("alpha").unwrap();
        assert_eq!(alpha.revision, 7);
        assert_eq!(alpha.fields.len(), 3);
        assert_eq!(alpha.fields[0].key, "mode");
        assert_eq!(alpha.fields[0].kind, FieldKind::Enum);
        assert_eq!(alpha.fields[0].default_text, "safe");
        assert_eq!(alpha.fields[1].key, "retries");
        assert_eq!(alpha.fields[1].kind, FieldKind::Integer);
        assert!(alpha.fields[1].required);
        assert_eq!(alpha.fields[1].minimum, Some(1.0));
        assert_eq!(alpha.fields[1].maximum, Some(5.0));
        assert_eq!(alpha.fields[2].key, "tag");
        assert_eq!(alpha.fields[2].min_length, Some(2));
        assert_eq!(alpha.fields[2].max_length, Some(10));

        let beta = snap.module_settings.get("beta").unwrap();
        assert_eq!(beta.revision, 2);
        assert_eq!(beta.fields[0].label, "启用同步");
        assert!(beta.fields[0].default_bool);
    }

    #[test]
    fn parses_real_ota_check_report_and_blocks_invalid_consent_states() {
        let report = json!({
            "checkedAtUtc": "2026-12-26T04:55:00Z",
            "channel": "Nightly",
            "platform": "win-x64",
            "mode": "dev-overlay",
            "installed": true,
            "currentVersion": "1.0.0",
            "latestVersion": "1.2.0",
            "available": true,
            "reason": "update-available",
            "signed": true,
            "package": {
                "kind": "full",
                "asset": "MyPowerTools-win-x64.zip",
                "sha256": "abc123",
                "size": 2048
            },
            "installer": { "kind": "velopack", "name": "OtherInstaller" }
        });
        let ota = SnapshotData::from_value(&json!({ "ota": report }))
            .ota
            .unwrap();
        assert_eq!(ota.checked_at.as_deref(), Some("2026-12-26T04:55:00Z"));
        assert_eq!(ota.mode.as_deref(), Some("dev-overlay"));
        assert_eq!(ota.signed, Some(true));
        let (channel, consent) = ota.validated_apply_target().expect("valid report");
        assert_eq!(channel.as_deref(), Some("nightly"));
        assert_eq!(consent.overlay_version.as_deref(), Some("dev-overlay"));
        assert_eq!(
            consent.installer_name.as_deref(),
            Some("MyPowerTools-win-x64.zip")
        );
        assert_eq!(
            consent.to_json(),
            json!({
                "currentVersion": "1.0.0",
                "latestVersion": "1.2.0",
                "overlayVersion": "dev-overlay",
                "installerName": "MyPowerTools-win-x64.zip"
            })
        );

        let mut base = report;
        base["mode"] = json!("installed");
        for bad in [
            json!({ "currentVersion": "1.0.0", "latestVersion": "1.2.0", "available": true }),
            {
                let mut v = base.clone();
                v["signed"] = json!(false);
                v
            },
            {
                let mut v = base.clone();
                v["available"] = json!(false);
                v
            },
            {
                let mut v = base.clone();
                v["currentVersion"] = json!("v1.0.0");
                v
            },
            {
                let mut v = base.clone();
                v["channel"] = json!("local");
                v
            },
            {
                let mut v = base.clone();
                v["overlayVersion"] = json!("dev-1");
                v
            },
            {
                let mut v = base.clone();
                v["package"] = json!({ "kind": "full" });
                v
            },
            {
                let mut v = base.clone();
                v["closure"] = json!({ "targets": [{ "id": "a", "displayName": "A" }, { "id": "A", "displayName": "Dup" }] });
                v
            },
            {
                let mut v = base.clone();
                v["closure"] = json!({ "targets": [], "explicitEmpty": false });
                v
            },
        ] {
            let parsed = SnapshotData::from_value(&json!({ "ota": bad }))
                .ota
                .unwrap();
            assert!(
                parsed.validated_apply_target().is_err(),
                "expected block for {bad}"
            );
        }

        // package: null omits installerName rather than falling back to installer.name/kind.
        base["package"] = Value::Null;
        let (_, null_pkg) = SnapshotData::from_value(&json!({ "ota": base }))
            .ota
            .unwrap()
            .validated_apply_target()
            .expect("null package allowed");
        assert_eq!(null_pkg.installer_name, None);
    }

    #[test]
    fn blocks_downgrade_and_validates_enrolled_direct_apply_eligibility() {
        let valid_ota = json!({
            "checkedAtUtc": "2026-12-26T04:55:00Z",
            "channel": "stable",
            "platform": "win-x64",
            "mode": "installed",
            "installed": true,
            "currentVersion": "1.2.0",
            "latestVersion": "1.10.0",
            "available": true,
            "signed": true,
            "package": {
                "kind": "full",
                "asset": "MyPowerTools-win-x64.zip",
                "sha256": "abc123",
                "size": 2048
            },
            "installer": {
                "kind": "velopack",
                "channel": "stable",
                "version": "1.10.0",
                "managed": true,
                "sha256": "ABC123"
            }
        });

        let enrolled = SnapshotData::from_value(&json!({
            "maintenanceEnrolled": true,
            "ota": valid_ota
        }));
        assert!(enrolled.maintenance_enrolled);
        let (ch, consent) = enrolled
            .ota
            .as_ref()
            .unwrap()
            .direct_apply_target()
            .expect("eligible installed signed newer update");
        assert_eq!(ch, "stable");
        assert_eq!(consent.current_version, "1.2.0");
        assert_eq!(consent.latest_version, "1.10.0");

        for not_enrolled in [
            json!({ "ota": valid_ota }),
            json!({ "maintenanceEnrolled": false, "ota": valid_ota }),
            json!({ "maintenanceEnrolled": "true", "ota": valid_ota }),
            json!({ "maintenanceEnrolled": 1, "ota": valid_ota }),
            json!({
                "ota": {
                    "maintenanceEnrolled": true,
                    "channel": "stable",
                    "mode": "installed",
                    "installed": true,
                    "currentVersion": "1.0.0",
                    "latestVersion": "1.2.0",
                    "available": true,
                    "signed": true
                }
            }),
        ] {
            assert!(
                !SnapshotData::from_value(&not_enrolled).maintenance_enrolled,
                "expected not enrolled for {not_enrolled}"
            );
        }

        // Downgrade, equal version, and contradictory availability fail validated_apply_target.
        for bad in [
            {
                let mut v = valid_ota.clone();
                v["latestVersion"] = json!("1.1.0");
                v
            },
            {
                let mut v = valid_ota.clone();
                v["latestVersion"] = json!("1.2.0");
                v
            },
            {
                let mut v = valid_ota.clone();
                v["updateAvailable"] = json!(false);
                v
            },
        ] {
            let parsed = SnapshotData::from_value(&json!({ "ota": bad }))
                .ota
                .unwrap();
            assert!(
                parsed.validated_apply_target().is_err(),
                "expected block for {bad}"
            );
            assert!(
                parsed.direct_apply_target().is_none(),
                "expected no direct apply for {bad}"
            );
        }

        // Dev/custom installs, missing channel, or mismatched installer metadata stay ineligible.
        for ineligible in [
            {
                let mut v = valid_ota.clone();
                v["mode"] = json!("dev-overlay");
                v
            },
            {
                let mut v = valid_ota.clone();
                v["mode"] = json!("custom");
                v
            },
            {
                let mut v = valid_ota.clone();
                v["mode"] = json!("portable");
                v
            },
            {
                let mut v = valid_ota.clone();
                v.as_object_mut().unwrap().remove("mode");
                v
            },
            {
                let mut v = valid_ota.clone();
                v["installed"] = json!(false);
                v
            },
            {
                let mut v = valid_ota.clone();
                v["installed"] = json!("true");
                v
            },
            {
                let mut v = valid_ota.clone();
                v["managedInstall"] = json!(false);
                v
            },
            {
                let mut v = valid_ota.clone();
                v["isVelopackManagedInstall"] = json!(false);
                v
            },
            {
                let mut v = valid_ota.clone();
                v.as_object_mut().unwrap().remove("channel");
                v
            },
            {
                let mut v = valid_ota.clone();
                v["channel"] = json!("local");
                v
            },
            {
                let mut v = valid_ota.clone();
                v["signed"] = json!(false);
                v
            },
            {
                let mut v = valid_ota.clone();
                v["installer"]["managed"] = json!(false);
                v
            },
            {
                let mut v = valid_ota.clone();
                v["installer"]["channel"] = json!("nightly");
                v
            },
            {
                let mut v = valid_ota.clone();
                v["installer"]["channel"] = json!("");
                v
            },
            {
                let mut v = valid_ota.clone();
                v["installer"]["channel"] = json!(123);
                v
            },
            {
                let mut v = valid_ota.clone();
                v["installer"]["version"] = json!("1.9.0");
                v
            },
            {
                let mut v = valid_ota.clone();
                v["installer"]["version"] = json!(123);
                v
            },
            {
                let mut v = valid_ota.clone();
                v["installer"]["sha256"] = json!("deadbeef");
                v
            },
        ] {
            let parsed = SnapshotData::from_value(&json!({ "ota": ineligible }))
                .ota
                .unwrap();
            assert!(
                parsed.direct_apply_target().is_none(),
                "expected no direct apply for {ineligible}"
            );
        }
    }

    #[test]
    fn rejects_conflicting_installer_and_package_hashes() {
        let base = json!({
            "checkedAtUtc": "2026-12-26T04:55:00Z",
            "channel": "stable",
            "platform": "win-x64",
            "mode": "installed",
            "installed": true,
            "currentVersion": "1.2.0",
            "latestVersion": "1.10.0",
            "available": true,
            "signed": true,
            "package": {
                "kind": "full",
                "asset": "MyPowerTools-win-x64.zip",
                "sha256": "abc123",
                "size": 2048
            },
            "installer": {
                "kind": "velopack",
                "channel": "stable",
                "version": "1.10.0",
                "managed": true,
                "sha256": "abc123"
            }
        });

        for (pkg_sha, inst_sha) in [
            (json!("abc123"), json!("deadbeef")),
            (json!(" abc123 "), json!(" deadbeef ")),
            (json!(123), json!("abc123")),
            (json!("abc123"), json!(123)),
        ] {
            let mut ota = base.clone();
            ota["package"]["sha256"] = pkg_sha;
            ota["installer"]["sha256"] = inst_sha;
            let parsed = SnapshotData::from_value(&json!({ "ota": ota }))
                .ota
                .unwrap();
            assert!(
                parsed.installer_meta_invalid,
                "expected invalid metadata for {ota}"
            );
            assert!(
                parsed.direct_apply_target().is_none(),
                "expected no direct apply for {ota}"
            );
        }

        let mut matching = base;
        matching["package"]["sha256"] = json!(" abc123 ");
        matching["installer"]["sha256"] = json!("ABC123");
        let parsed = SnapshotData::from_value(&json!({ "ota": matching }))
            .ota
            .unwrap();
        assert!(!parsed.installer_meta_invalid);
        assert!(parsed.direct_apply_target().is_some());
    }
}
