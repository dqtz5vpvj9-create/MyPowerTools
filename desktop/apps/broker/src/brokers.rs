//! Core broker facades, contracts, and Windows `netsh` portproxy backend.
//!
//! Port of `MyPowerTools.Broker/PrivilegedBroker.cs`, `Brokers.cs`, and the portproxy
//! slice of `MyPowerTools.Platform.Windows/WindowsPlatformPack.cs`.

use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::audit::{AuditLog, BrokerAuditEntry};
use crate::protected::{resolve_system_executable, run_hidden_process};

const PERMISSION_REQUIRED_ERROR_CODE: &str = "MPT_PERMISSION_REQUIRED";

const BROKERED_PERMISSION_LEVELS: &[&str] = &[
    "elevated",
    "service",
    "serviceuser",
    "servicesystem",
    "sensitive",
    "broker",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceStatus {
    pub name: String,
    pub state: String,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PortProxyRule {
    pub listen_address: String,
    pub listen_port: i32,
    pub connect_address: String,
    pub connect_port: i32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrokerOperationResult {
    pub success: bool,
    pub state: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollback_id: Option<String>,
}

impl BrokerOperationResult {
    pub fn ok(state: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            success: true,
            state: state.into(),
            message: message.into(),
            rollback_id: None,
        }
    }

    pub fn err(state: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            success: false,
            state: state.into(),
            message: message.into(),
            rollback_id: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretReference {
    pub uri: String,
}

impl SecretReference {
    pub const SCHEME: &'static str = "secret://";

    pub fn create(module_id: &str, name: &str) -> Result<Self, String> {
        Self::validate_part(module_id, "moduleId")?;
        Self::validate_part(name, "name")?;
        Ok(Self {
            uri: format!("{}{module_id}/{name}", Self::SCHEME),
        })
    }

    pub fn try_get_parts(&self) -> Option<(&str, &str)> {
        let rest = if self.uri.len() >= Self::SCHEME.len()
            && self.uri[..Self::SCHEME.len()].eq_ignore_ascii_case(Self::SCHEME)
        {
            &self.uri[Self::SCHEME.len()..]
        } else {
            return None;
        };
        let (module_id, name) = rest.split_once('/')?;
        if name.contains('/') || !is_safe_secret_part(module_id) || !is_safe_secret_part(name) {
            return None;
        }
        Some((module_id, name))
    }

    pub fn validate_part(value: &str, param_name: &str) -> Result<(), String> {
        if !is_safe_secret_part(value) {
            return Err(format!(
                "{param_name}: Secret names must contain only letters, digits, dot, dash or underscore."
            ));
        }
        Ok(())
    }
}

fn is_safe_secret_part(value: &str) -> bool {
    !value.trim().is_empty()
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_'))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrivilegeRequest {
    pub action_id: String,
    pub permission_level: String,
    pub reason: String,
    pub module_id: String,
    pub scope: String,
    pub expected_change: String,
    pub rollback: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrivilegeDecision {
    pub requires_broker: bool,
    pub state: String,
    pub message: String,
    pub error_code: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrokerDecision {
    pub action_id: String,
    pub requires_broker: bool,
    pub error_code: String,
    pub reason: String,
}

pub trait ServiceManager: Send + Sync {
    fn get_status(&self, service_name: &str) -> ServiceStatus;
    fn start(&self, service_name: &str) -> BrokerOperationResult;
    fn stop(&self, service_name: &str) -> BrokerOperationResult;
}

pub trait NetworkBrokerBackend: Send + Sync {
    fn list_port_proxy_rules(&self) -> Result<Vec<PortProxyRule>, String>;
    fn apply_port_proxy_rule(&self, rule: &PortProxyRule) -> Result<BrokerOperationResult, String>;
    fn remove_port_proxy_rule(&self, rule: &PortProxyRule)
    -> Result<BrokerOperationResult, String>;
}

pub trait SecretStore: Send + Sync {
    fn save(&self, module_id: &str, name: &str, secret: &str) -> Result<SecretReference, String>;
    fn read(&self, reference: &SecretReference) -> Result<Option<String>, String>;
    fn delete(&self, reference: &SecretReference) -> Result<(), String>;
}

pub trait AutostartService: Send + Sync {
    fn get(&self, id: &str) -> ServiceStatus;
    fn enable(&self, id: &str, command: &str) -> BrokerOperationResult;
    fn disable(&self, id: &str) -> BrokerOperationResult;
}

/// Evaluates whether an action requires brokered elevation/consent and appends an audit record.
pub struct PrivilegedBroker<'a> {
    audit: &'a AuditLog,
}

impl<'a> PrivilegedBroker<'a> {
    pub fn new(audit: &'a AuditLog) -> Self {
        Self { audit }
    }

    pub fn evaluate(
        &self,
        action_id: &str,
        permission_level: &str,
        reason: &str,
        module_id: &str,
        scope: &str,
    ) -> BrokerDecision {
        let normalized = permission_level.trim();
        let requires_broker = BROKERED_PERMISSION_LEVELS
            .iter()
            .any(|lvl| lvl.eq_ignore_ascii_case(normalized));
        let error_code = if requires_broker {
            PERMISSION_REQUIRED_ERROR_CODE.to_owned()
        } else {
            String::new()
        };
        let decision = BrokerDecision {
            action_id: action_id.to_owned(),
            requires_broker,
            error_code,
            reason: reason.to_owned(),
        };
        self.audit.append(&BrokerAuditEntry::new(
            module_id,
            action_id,
            normalized,
            scope,
            reason,
            decision.requires_broker,
            "evaluated",
            "",
        ));
        decision
    }

    pub fn evaluate_request(&self, request: &PrivilegeRequest) -> PrivilegeDecision {
        let decision = self.evaluate(
            &request.action_id,
            &request.permission_level,
            &request.reason,
            &request.module_id,
            &request.scope,
        );
        PrivilegeDecision {
            requires_broker: decision.requires_broker,
            state: if decision.requires_broker {
                "permission-required".to_owned()
            } else {
                "allowed".to_owned()
            },
            message: decision.reason,
            error_code: decision.error_code,
        }
    }
}

pub struct ServiceBroker<'a, S: ServiceManager + ?Sized> {
    services: &'a S,
    audit: &'a AuditLog,
}

impl<'a, S: ServiceManager + ?Sized> ServiceBroker<'a, S> {
    pub fn new(services: &'a S, audit: &'a AuditLog) -> Self {
        Self { services, audit }
    }

    pub fn restart(
        &self,
        module_id: &str,
        service_name: &str,
        reason: &str,
    ) -> BrokerOperationResult {
        self.audit.append(&BrokerAuditEntry::new(
            module_id,
            "service.restart",
            "serviceUser",
            service_name,
            reason,
            true,
            "requested",
            format!("start {service_name}"),
        ));
        let stop = self.services.stop(service_name);
        if !stop.success {
            self.audit.append(&BrokerAuditEntry::new(
                module_id,
                "service.restart",
                "serviceUser",
                service_name,
                reason,
                true,
                &stop.state,
                &stop.message,
            ));
            return stop;
        }
        let start = self.services.start(service_name);
        self.audit.append(&BrokerAuditEntry::new(
            module_id,
            "service.restart",
            "serviceUser",
            service_name,
            reason,
            true,
            &start.state,
            &start.message,
        ));
        start
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortProxyChangeSet {
    pub apply: Vec<PortProxyRule>,
    pub remove: Vec<PortProxyRule>,
}

impl PortProxyChangeSet {
    pub fn is_empty(&self) -> bool {
        self.apply.is_empty() && self.remove.is_empty()
    }

    pub fn scope(&self) -> String {
        let mut parts = Vec::with_capacity(self.remove.len() + self.apply.len());
        for rule in &self.remove {
            parts.push(format!(
                "remove {}:{}",
                rule.listen_address, rule.listen_port
            ));
        }
        for rule in &self.apply {
            parts.push(format!(
                "apply {}:{}->{}:{}",
                rule.listen_address, rule.listen_port, rule.connect_address, rule.connect_port
            ));
        }
        parts.join("; ")
    }

    pub fn rollback_summary(&self) -> String {
        let mut parts = Vec::with_capacity(self.apply.len() + self.remove.len());
        for rule in &self.apply {
            parts.push(format!(
                "remove {}:{}",
                rule.listen_address, rule.listen_port
            ));
        }
        for rule in &self.remove {
            parts.push(format!(
                "apply {}:{}->{}:{}",
                rule.listen_address, rule.listen_port, rule.connect_address, rule.connect_port
            ));
        }
        parts.join("; ")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PortProxyRollbackAction {
    Apply(PortProxyRule),
    Remove(PortProxyRule),
}

pub struct NetworkBroker<'a, N: NetworkBrokerBackend + ?Sized> {
    network: &'a N,
    audit: &'a AuditLog,
    privileged: PrivilegedBroker<'a>,
}

impl<'a, N: NetworkBrokerBackend + ?Sized> NetworkBroker<'a, N> {
    pub fn new(network: &'a N, audit: &'a AuditLog) -> Self {
        Self {
            network,
            audit,
            privileged: PrivilegedBroker::new(audit),
        }
    }

    pub fn apply(
        &self,
        module_id: &str,
        rule: &PortProxyRule,
        reason: &str,
    ) -> BrokerOperationResult {
        let scope = format!(
            "{}:{}->{}:{}",
            rule.listen_address, rule.listen_port, rule.connect_address, rule.connect_port
        );
        let _ = self.privileged.evaluate(
            "network.portproxy.apply",
            "elevated",
            reason,
            module_id,
            &scope,
        );
        self.audit.append(&BrokerAuditEntry::new(
            module_id,
            "network.portproxy.apply",
            "elevated",
            &scope,
            reason,
            true,
            "requested",
            format!("remove {scope}"),
        ));
        let result = match self.network.apply_port_proxy_rule(rule) {
            Ok(res) => res,
            Err(err) => BrokerOperationResult::err("failed", err),
        };
        self.audit.append(&BrokerAuditEntry::new(
            module_id,
            "network.portproxy.apply",
            "elevated",
            &scope,
            reason,
            true,
            &result.state,
            &result.message,
        ));
        result
    }

    pub fn remove(
        &self,
        module_id: &str,
        rule: &PortProxyRule,
        reason: &str,
    ) -> BrokerOperationResult {
        let scope = format!("{}:{}", rule.listen_address, rule.listen_port);
        let _ = self.privileged.evaluate(
            "network.portproxy.remove",
            "elevated",
            reason,
            module_id,
            &scope,
        );
        self.audit.append(&BrokerAuditEntry::new(
            module_id,
            "network.portproxy.remove",
            "elevated",
            &scope,
            reason,
            true,
            "requested",
            format!("apply {scope}"),
        ));
        let result = match self.network.remove_port_proxy_rule(rule) {
            Ok(res) => res,
            Err(err) => BrokerOperationResult::err("failed", err),
        };
        self.audit.append(&BrokerAuditEntry::new(
            module_id,
            "network.portproxy.remove",
            "elevated",
            &scope,
            reason,
            true,
            &result.state,
            &result.message,
        ));
        result
    }

    pub fn apply_change_set(
        &self,
        module_id: &str,
        change_set: &PortProxyChangeSet,
        reason: &str,
    ) -> BrokerOperationResult {
        if change_set.is_empty() {
            self.audit.append(&BrokerAuditEntry::new(
                module_id,
                "network.portproxy.changeset",
                "elevated",
                "no changes",
                reason,
                true,
                "skipped",
                "",
            ));
            return BrokerOperationResult::ok("noop", "No portproxy changes were required.");
        }

        let scope = change_set.scope();
        let rollback_summary = change_set.rollback_summary();
        let _ = self.privileged.evaluate(
            "network.portproxy.changeset",
            "elevated",
            reason,
            module_id,
            &scope,
        );
        self.audit.append(&BrokerAuditEntry::new(
            module_id,
            "network.portproxy.changeset",
            "elevated",
            &scope,
            reason,
            true,
            "requested",
            &rollback_summary,
        ));

        let mut rollback = Vec::<PortProxyRollbackAction>::new();
        for rule in &change_set.remove {
            let result = self.remove(module_id, rule, reason);
            if !result.success {
                return self.rollback_failed_change_set(
                    module_id,
                    reason,
                    &scope,
                    result,
                    &mut rollback,
                );
            }
            rollback.push(PortProxyRollbackAction::Apply(rule.clone()));
        }
        for rule in &change_set.apply {
            let result = self.apply(module_id, rule, reason);
            if !result.success {
                return self.rollback_failed_change_set(
                    module_id,
                    reason,
                    &scope,
                    result,
                    &mut rollback,
                );
            }
            rollback.push(PortProxyRollbackAction::Remove(rule.clone()));
        }

        self.audit.append(&BrokerAuditEntry::new(
            module_id,
            "network.portproxy.changeset",
            "elevated",
            &scope,
            reason,
            true,
            "success",
            &rollback_summary,
        ));
        let rollback_id = crate::time_util::random_hex_token(16).ok();
        BrokerOperationResult {
            success: true,
            state: "success".to_owned(),
            message: format!(
                "Applied {} remove and {} apply portproxy operation(s).",
                change_set.remove.len(),
                change_set.apply.len()
            ),
            rollback_id,
        }
    }

    fn rollback_failed_change_set(
        &self,
        module_id: &str,
        reason: &str,
        scope: &str,
        failed: BrokerOperationResult,
        rollback: &mut Vec<PortProxyRollbackAction>,
    ) -> BrokerOperationResult {
        let rollback_reason = format!("Rollback after failed portproxy changeset: {reason}");
        self.audit.append(&BrokerAuditEntry::new(
            module_id,
            "network.portproxy.changeset",
            "elevated",
            scope,
            reason,
            true,
            &failed.state,
            &failed.message,
        ));
        if rollback.is_empty() {
            return BrokerOperationResult::err(failed.state, failed.message);
        }

        self.audit.append(&BrokerAuditEntry::new(
            module_id,
            "network.portproxy.rollback",
            "elevated",
            scope,
            &rollback_reason,
            true,
            "requested",
            "",
        ));
        let mut failures = Vec::new();
        while let Some(action) = rollback.pop() {
            let res = match action {
                PortProxyRollbackAction::Apply(rule) => {
                    self.apply(module_id, &rule, &rollback_reason)
                }
                PortProxyRollbackAction::Remove(rule) => {
                    self.remove(module_id, &rule, &rollback_reason)
                }
            };
            if !res.success {
                failures.push(res.message);
            }
        }
        if !failures.is_empty() {
            let message = format!(
                "{}; rollback failed: {}",
                failed.message,
                failures.join("; ")
            );
            self.audit.append(&BrokerAuditEntry::new(
                module_id,
                "network.portproxy.rollback",
                "elevated",
                scope,
                &rollback_reason,
                true,
                "rollback-failed",
                &message,
            ));
            return BrokerOperationResult::err("rollback-failed", message);
        }
        self.audit.append(&BrokerAuditEntry::new(
            module_id,
            "network.portproxy.rollback",
            "elevated",
            scope,
            &rollback_reason,
            true,
            "rolled-back",
            &failed.message,
        ));
        BrokerOperationResult::err(
            "rolled-back",
            format!("{}; completed rollback.", failed.message),
        )
    }
}

pub struct SecretBroker<'a, S: SecretStore + ?Sized> {
    secrets: &'a S,
    audit: &'a AuditLog,
}

impl<'a, S: SecretStore + ?Sized> SecretBroker<'a, S> {
    pub fn new(secrets: &'a S, audit: &'a AuditLog) -> Self {
        Self { secrets, audit }
    }

    pub fn save(
        &self,
        module_id: &str,
        name: &str,
        secret: &str,
        reason: &str,
    ) -> Result<SecretReference, String> {
        match self.secrets.save(module_id, name, secret) {
            Ok(reference) => {
                self.audit.append(&BrokerAuditEntry::new(
                    module_id,
                    "secret.save",
                    "sensitive",
                    &reference.uri,
                    reason,
                    true,
                    "success",
                    "delete secretRef",
                ));
                Ok(reference)
            }
            Err(err) => {
                let scope = SecretReference::create(module_id, name)
                    .map(|r| r.uri)
                    .unwrap_or_else(|_| "invalid secret reference".to_owned());
                self.audit.append(&BrokerAuditEntry::new(
                    module_id,
                    "secret.save",
                    "sensitive",
                    scope,
                    reason,
                    true,
                    "failed",
                    &err,
                ));
                Err(err)
            }
        }
    }

    pub fn read(
        &self,
        module_id: &str,
        reference: &SecretReference,
        reason: &str,
    ) -> Result<Option<String>, String> {
        match self.secrets.read(reference) {
            Ok(value) => {
                self.audit.append(&BrokerAuditEntry::new(
                    module_id,
                    "secret.read",
                    "sensitive",
                    &reference.uri,
                    reason,
                    true,
                    if value.is_some() { "found" } else { "missing" },
                    "",
                ));
                Ok(value)
            }
            Err(err) => {
                self.audit.append(&BrokerAuditEntry::new(
                    module_id,
                    "secret.read",
                    "sensitive",
                    &reference.uri,
                    reason,
                    true,
                    "failed",
                    &err,
                ));
                Err(err)
            }
        }
    }

    pub fn delete(
        &self,
        module_id: &str,
        reference: &SecretReference,
        reason: &str,
    ) -> Result<(), String> {
        match self.secrets.delete(reference) {
            Ok(()) => {
                self.audit.append(&BrokerAuditEntry::new(
                    module_id,
                    "secret.delete",
                    "sensitive",
                    &reference.uri,
                    reason,
                    true,
                    "success",
                    "",
                ));
                Ok(())
            }
            Err(err) => {
                self.audit.append(&BrokerAuditEntry::new(
                    module_id,
                    "secret.delete",
                    "sensitive",
                    &reference.uri,
                    reason,
                    true,
                    "failed",
                    &err,
                ));
                Err(err)
            }
        }
    }
}

pub struct AutostartBroker<'a, A: AutostartService + ?Sized> {
    autostart: &'a A,
    audit: &'a AuditLog,
}

impl<'a, A: AutostartService + ?Sized> AutostartBroker<'a, A> {
    pub fn new(autostart: &'a A, audit: &'a AuditLog) -> Self {
        Self { autostart, audit }
    }

    pub fn get(&self, module_id: &str, id: &str, reason: &str) -> ServiceStatus {
        self.audit.append(&BrokerAuditEntry::new(
            module_id,
            "autostart.status",
            "user",
            id,
            reason,
            false,
            "requested",
            "",
        ));
        let status = self.autostart.get(id);
        self.audit.append(&BrokerAuditEntry::new(
            module_id,
            "autostart.status",
            "user",
            id,
            reason,
            false,
            &status.state,
            &status.detail,
        ));
        status
    }

    pub fn enable(
        &self,
        module_id: &str,
        id: &str,
        command: &str,
        reason: &str,
    ) -> BrokerOperationResult {
        self.audit.append(&BrokerAuditEntry::new(
            module_id,
            "autostart.enable",
            "user",
            id,
            reason,
            false,
            "requested",
            format!("disable {id}"),
        ));
        let result = self.autostart.enable(id, command);
        self.audit.append(&BrokerAuditEntry::new(
            module_id,
            "autostart.enable",
            "user",
            id,
            reason,
            false,
            &result.state,
            &result.message,
        ));
        result
    }

    pub fn disable(&self, module_id: &str, id: &str, reason: &str) -> BrokerOperationResult {
        self.audit.append(&BrokerAuditEntry::new(
            module_id,
            "autostart.disable",
            "user",
            id,
            reason,
            false,
            "requested",
            "",
        ));
        let result = self.autostart.disable(id);
        self.audit.append(&BrokerAuditEntry::new(
            module_id,
            "autostart.disable",
            "user",
            id,
            reason,
            false,
            &result.state,
            &result.message,
        ));
        result
    }
}

/// Real Windows `netsh interface portproxy` backend resolving `netsh.exe` strictly from `System32`.
#[derive(Debug, Default)]
pub struct WindowsNetworkBroker;

impl WindowsNetworkBroker {
    pub fn parse_portproxy_output(output: &str) -> Vec<PortProxyRule> {
        let mut rules = Vec::new();
        for line in output.lines() {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() != 4 {
                continue;
            }
            if !is_safe_address_token(parts[0]) || !is_safe_address_token(parts[2]) {
                continue;
            }
            if parts[0].starts_with('-') || parts[2].starts_with('-') {
                continue;
            }
            if parts[0].eq_ignore_ascii_case("Address")
                || parts[2].eq_ignore_ascii_case("Address")
                || parts[0].chars().all(|c| c == '-')
            {
                continue;
            }
            let (Ok(listen_port), Ok(connect_port)) =
                (parts[1].parse::<i32>(), parts[3].parse::<i32>())
            else {
                continue;
            };
            if !(1..=65535).contains(&listen_port) || !(1..=65535).contains(&connect_port) {
                continue;
            }
            rules.push(PortProxyRule {
                listen_address: parts[0].to_owned(),
                listen_port,
                connect_address: parts[2].to_owned(),
                connect_port,
            });
        }
        rules
    }

    fn validate_rule(rule: &PortProxyRule, require_connect: bool) -> Option<BrokerOperationResult> {
        if rule.listen_address.trim().is_empty() || !is_safe_address_token(&rule.listen_address) {
            return Some(BrokerOperationResult::err(
                "validation-failed",
                "listenAddress is required and must be a valid address token.",
            ));
        }
        if require_connect
            && (rule.connect_address.trim().is_empty()
                || !is_safe_address_token(&rule.connect_address))
        {
            return Some(BrokerOperationResult::err(
                "validation-failed",
                "connectAddress is required and must be a valid address token.",
            ));
        }
        if !(1..=65535).contains(&rule.listen_port) {
            return Some(BrokerOperationResult::err(
                "validation-failed",
                "listenPort must be between 1 and 65535.",
            ));
        }
        if require_connect && !(1..=65535).contains(&rule.connect_port) {
            return Some(BrokerOperationResult::err(
                "validation-failed",
                "connectPort must be between 1 and 65535.",
            ));
        }
        None
    }

    #[cfg(windows)]
    fn run_netsh(args: &[String]) -> Result<(i32, String, String), String> {
        let netsh = resolve_system_executable("netsh.exe")?;
        let workdir = netsh.parent().map(Path::to_path_buf);
        run_hidden_process(
            &netsh,
            args,
            workdir.as_deref(),
            Duration::from_secs(10),
            1024 * 1024,
        )
        .map_err(|e| format!("Could not execute {}: {e}", netsh.display()))
    }

    #[cfg(windows)]
    fn is_elevated() -> bool {
        crate::win_native::is_current_process_elevated()
    }
}

pub(crate) fn is_safe_address_token(value: &str) -> bool {
    let trimmed = value.trim();
    !trimmed.is_empty()
        && trimmed.len() <= 253
        && !trimmed.starts_with('-')
        && !trimmed.contains("..")
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b':' | b'-' | b'_'))
}

fn truncate_detail(value: &str) -> String {
    let trimmed = value.trim();
    if trimmed.chars().count() <= 500 {
        trimmed.to_owned()
    } else {
        let mut out: String = trimmed.chars().take(500).collect();
        out.push_str("...");
        out
    }
}

impl NetworkBrokerBackend for WindowsNetworkBroker {
    fn list_port_proxy_rules(&self) -> Result<Vec<PortProxyRule>, String> {
        #[cfg(windows)]
        {
            let args = vec![
                "interface".to_owned(),
                "portproxy".to_owned(),
                "show".to_owned(),
                "v4tov4".to_owned(),
            ];
            let (code, stdout, stderr) = Self::run_netsh(&args)?;
            if code != 0 {
                return Err(format!(
                    "netsh portproxy list failed with code {code}: {}",
                    truncate_detail(&format!("{stderr}{stdout}"))
                ));
            }
            Ok(Self::parse_portproxy_output(&stdout))
        }
        #[cfg(not(windows))]
        {
            let _ = (
                Path::new(""),
                Duration::ZERO,
                resolve_system_executable,
                run_hidden_process,
            );
            Err("Windows portproxy requires Windows.".to_owned())
        }
    }

    fn apply_port_proxy_rule(&self, rule: &PortProxyRule) -> Result<BrokerOperationResult, String> {
        if let Some(err) = Self::validate_rule(rule, true) {
            return Ok(err);
        }
        #[cfg(windows)]
        {
            if !Self::is_elevated() {
                return Ok(BrokerOperationResult::err(
                    "permission-required",
                    format!(
                        "Applying {}:{} requires an elevated PrivilegedBroker process with NetworkBroker audit.",
                        rule.listen_address, rule.listen_port
                    ),
                ));
            }
            let args = vec![
                "interface".to_owned(),
                "portproxy".to_owned(),
                "add".to_owned(),
                "v4tov4".to_owned(),
                format!("listenaddress={}", rule.listen_address.trim()),
                format!("listenport={}", rule.listen_port),
                format!("connectaddress={}", rule.connect_address.trim()),
                format!("connectport={}", rule.connect_port),
            ];
            let (code, stdout, stderr) = Self::run_netsh(&args)?;
            if code == 0 {
                Ok(BrokerOperationResult::ok(
                    "success",
                    format!(
                        "Applied portproxy rule {}:{}->{}:{}.",
                        rule.listen_address,
                        rule.listen_port,
                        rule.connect_address,
                        rule.connect_port
                    ),
                ))
            } else {
                Ok(BrokerOperationResult::err(
                    "failed",
                    format!(
                        "netsh add failed with code {code}: {}",
                        truncate_detail(&format!("{stderr}{stdout}"))
                    ),
                ))
            }
        }
        #[cfg(not(windows))]
        {
            Ok(BrokerOperationResult::err(
                "unsupported",
                "Elevated portproxy approvals require Windows.",
            ))
        }
    }

    fn remove_port_proxy_rule(
        &self,
        rule: &PortProxyRule,
    ) -> Result<BrokerOperationResult, String> {
        if let Some(err) = Self::validate_rule(rule, false) {
            return Ok(err);
        }
        #[cfg(windows)]
        {
            if !Self::is_elevated() {
                return Ok(BrokerOperationResult::err(
                    "permission-required",
                    format!(
                        "Removing {}:{} requires an elevated PrivilegedBroker process with NetworkBroker audit.",
                        rule.listen_address, rule.listen_port
                    ),
                ));
            }
            let args = vec![
                "interface".to_owned(),
                "portproxy".to_owned(),
                "delete".to_owned(),
                "v4tov4".to_owned(),
                format!("listenaddress={}", rule.listen_address.trim()),
                format!("listenport={}", rule.listen_port),
            ];
            let (code, stdout, stderr) = Self::run_netsh(&args)?;
            if code == 0 {
                Ok(BrokerOperationResult::ok(
                    "success",
                    format!(
                        "Removed portproxy rule {}:{}.",
                        rule.listen_address, rule.listen_port
                    ),
                ))
            } else {
                Ok(BrokerOperationResult::err(
                    "failed",
                    format!(
                        "netsh delete failed with code {code}: {}",
                        truncate_detail(&format!("{stderr}{stdout}"))
                    ),
                ))
            }
        }
        #[cfg(not(windows))]
        {
            Ok(BrokerOperationResult::err(
                "unsupported",
                "Elevated portproxy approvals require Windows.",
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_netsh_portproxy_table_ignoring_headers() {
        let output = "\
Listen on ipv4:             Connect to ipv4:

Address         Port        Address         Port
--------------- ----------  --------------- ----------
127.0.0.1       65421       127.0.0.1       65422
0.0.0.0         5037        192.168.1.5     5037
bad             0           127.0.0.1       5037
---             1           ---             2
";
        let rules = WindowsNetworkBroker::parse_portproxy_output(output);
        assert_eq!(rules.len(), 2);
        assert_eq!(rules[0].listen_port, 65421);
        assert_eq!(rules[1].connect_address, "192.168.1.5");
        assert!(!is_safe_address_token("-bad"));
        assert!(!is_safe_address_token("127.0.0.1;whoami"));
    }

    #[test]
    fn validates_secret_references() {
        let r = SecretReference::create("adb-forwarder", "api_key.1-2").unwrap();
        assert_eq!(r.uri, "secret://adb-forwarder/api_key.1-2");
        assert_eq!(r.try_get_parts(), Some(("adb-forwarder", "api_key.1-2")));
        assert!(SecretReference::create("bad/id", "name").is_err());
        assert!(SecretReference::create("mod", "").is_err());
    }
}
