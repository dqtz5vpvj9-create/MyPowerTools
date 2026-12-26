//! Core data models, parsers, validators, and planners with wire parity to legacy MyPowerTools.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

pub const MODULE_ID: &str = "adb-forwarder";
pub const MODULE_VERSION: &str = "0.2.0";
pub const SERVICE_UNIT_ID: &str = "adb-forwarder.service";
pub const INTERNAL_PORT_OFFSET: u16 = 15_000;
pub const MAX_FORWARD_PORT: u16 = 65_535 - INTERNAL_PORT_OFFSET; // 50535

pub const ERR_PERMISSION_REQUIRED: &str = "MPT_PERMISSION_REQUIRED";
pub const ERR_SETTINGS_CONFLICT: &str = "MPT_SETTINGS_CONFLICT";
pub const ERR_VALIDATION_FAILED: &str = "MPT_VALIDATION_FAILED";
pub const ERR_NOT_FOUND: &str = "MPT_NOT_FOUND";
pub const ERR_COMMAND_TIMEOUT: &str = "MPT_COMMAND_TIMEOUT";
pub const ERR_COMMAND_CANCELLED: &str = "MPT_COMMAND_CANCELLED";
pub const ERR_RUNTIME_UNAVAILABLE: &str = "MPT_RUNTIME_UNAVAILABLE";
pub const ERR_SCOPE_DENIED: &str = "MPT_SCOPE_DENIED";

/// PortProxy mapping configured in settings or command arguments.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdbPortMapping {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub listen_address: String,
    pub listen_port: u16,
    pub connect_address: String,
    pub connect_port: u16,
}

impl AdbPortMapping {
    pub fn listen_key(&self) -> String {
        format!("{}:{}", normalize_addr(&self.listen_address), self.listen_port)
    }

    pub fn scope(&self) -> String {
        format!(
            "{}:{}->{}:{}",
            self.listen_address, self.listen_port, self.connect_address, self.connect_port
        )
    }

    pub fn to_rule(&self) -> PortProxyRuleSnapshot {
        PortProxyRuleSnapshot {
            listen_address: self.listen_address.clone(),
            listen_port: self.listen_port,
            connect_address: self.connect_address.clone(),
            connect_port: self.connect_port,
        }
    }
}

/// Snapshot of a single Windows `netsh interface portproxy` v4tov4 rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PortProxyRuleSnapshot {
    pub listen_address: String,
    pub listen_port: u16,
    pub connect_address: String,
    pub connect_port: u16,
}

impl PortProxyRuleSnapshot {
    pub fn listen_key(&self) -> String {
        format!("{}:{}", normalize_addr(&self.listen_address), self.listen_port)
    }

    pub fn scope(&self) -> String {
        format!(
            "{}:{}->{}:{}",
            self.listen_address, self.listen_port, self.connect_address, self.connect_port
        )
    }

    pub fn same_endpoint(&self, mapping: &AdbPortMapping) -> bool {
        self.listen_key().eq_ignore_ascii_case(&mapping.listen_key())
    }

    pub fn same_rule(&self, mapping: &AdbPortMapping) -> bool {
        self.same_endpoint(mapping)
            && normalize_addr(&self.connect_address)
                .eq_ignore_ascii_case(&normalize_addr(&mapping.connect_address))
            && self.connect_port == mapping.connect_port
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PortProxyRollbackStep {
    pub operation: String,
    pub rule: PortProxyRuleSnapshot,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdbPortProxyPlan {
    pub desired_mappings: Vec<AdbPortMapping>,
    pub current_rules: Vec<PortProxyRuleSnapshot>,
    pub to_apply: Vec<PortProxyRuleSnapshot>,
    pub to_remove: Vec<PortProxyRuleSnapshot>,
    pub rollback: Vec<PortProxyRollbackStep>,
    pub warnings: Vec<String>,
    pub has_changes: bool,
}

impl AdbPortProxyPlan {
    pub fn scope(&self) -> String {
        if self.desired_mappings.is_empty() {
            "adb-forwarder portproxy rules".to_string()
        } else {
            self.desired_mappings
                .iter()
                .map(AdbPortMapping::scope)
                .collect::<Vec<_>>()
                .join(", ")
        }
    }

    pub fn expected_change_json(&self) -> Value {
        json!({
            "apply": self.to_apply,
            "remove": self.to_remove,
        })
    }

    /// Returns `(desired_rule, existing_conflicting_rule)` pairs where `mpt-broker`'s
    /// `Ensure` action would fail with exit code `3` instead of overwriting.
    pub fn conflicting_apply_rules(&self) -> Vec<(PortProxyRuleSnapshot, PortProxyRuleSnapshot)> {
        let mut conflicts = Vec::new();
        for target in &self.to_apply {
            let key = target.listen_key();
            if let Some(existing) = self
                .current_rules
                .iter()
                .find(|r| r.listen_key().eq_ignore_ascii_case(&key))
            {
                let same_connect = normalize_addr(&existing.connect_address)
                    .eq_ignore_ascii_case(&normalize_addr(&target.connect_address))
                    && existing.connect_port == target.connect_port;
                if !same_connect {
                    conflicts.push((target.clone(), existing.clone()));
                }
            }
        }
        conflicts
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PortProxyPrecondition {
    pub listen_address: String,
    pub listen_port: u16,
    pub exists: bool,
    pub connect_address: String,
    pub connect_port: u16,
}

impl PortProxyPrecondition {
    pub fn try_capture(
        target_rules: &[PortProxyRuleSnapshot],
        current_rules: &[PortProxyRuleSnapshot],
    ) -> Result<Vec<PortProxyPrecondition>, String> {
        crate::broker::capture_preconditions(target_rules, current_rules)
    }

    pub fn capture(
        target_rules: &[PortProxyRuleSnapshot],
        current_rules: &[PortProxyRuleSnapshot],
    ) -> Vec<PortProxyPrecondition> {
        let mut items: Vec<PortProxyPrecondition> = target_rules
            .iter()
            .map(|target| {
                let norm_listen = normalize_addr(&target.listen_address);
                if let Some(existing) = current_rules.iter().find(|rule| {
                    normalize_addr(&rule.listen_address) == norm_listen
                        && rule.listen_port == target.listen_port
                }) {
                    PortProxyPrecondition {
                        listen_address: norm_listen,
                        listen_port: existing.listen_port,
                        exists: true,
                        connect_address: normalize_addr(&existing.connect_address),
                        connect_port: existing.connect_port,
                    }
                } else {
                    PortProxyPrecondition {
                        listen_address: norm_listen,
                        listen_port: target.listen_port,
                        exists: false,
                        connect_address: String::new(),
                        connect_port: 0,
                    }
                }
            })
            .collect();
        items.sort_by(|a, b| {
            normalize_addr(&a.listen_address)
                .cmp(&normalize_addr(&b.listen_address))
                .then(a.listen_port.cmp(&b.listen_port))
        });
        items
    }

    /// Computes canonical SHA-256 digest matching `mpt_broker::AdbPortProxyPreState::hash`.
    pub fn hash_all(preconditions: &[PortProxyPrecondition]) -> String {
        crate::broker::hash_preconditions(preconditions)
    }
}

pub fn normalize_addr(value: &str) -> String {
    crate::broker::normalize_ip_or_host(value)
}

/// Parses `netsh interface portproxy show v4tov4` stdout.
pub fn parse_portproxy_output(output: &str) -> Vec<PortProxyRuleSnapshot> {
    if output.trim().is_empty() {
        return Vec::new();
    }
    let normalized = output.replace("\r\n", "\n").replace('\r', "\n");
    let mut rules = Vec::new();
    for line in normalized.split('\n') {
        let columns: Vec<&str> = line.split_whitespace().collect();
        if columns.len() != 4 {
            continue;
        }
        if !looks_like_address(columns[0]) || !looks_like_address(columns[2]) {
            continue;
        }
        let Ok(listen_port) = columns[1].parse::<u16>() else {
            continue;
        };
        let Ok(connect_port) = columns[3].parse::<u16>() else {
            continue;
        };
        if listen_port == 0 || connect_port == 0 {
            continue;
        }
        rules.push(PortProxyRuleSnapshot {
            listen_address: columns[0].to_string(),
            listen_port,
            connect_address: columns[2].to_string(),
            connect_port,
        });
    }
    rules
}

fn looks_like_address(value: &str) -> bool {
    if value.trim().is_empty() {
        return false;
    }
    if value.eq_ignore_ascii_case("Address")
        || value.eq_ignore_ascii_case("Listen")
        || value.eq_ignore_ascii_case("Connect")
        || value.starts_with('-')
    {
        return false;
    }
    value.chars().any(|c| c.is_ascii_digit())
        || value.contains('.')
        || value.contains(':')
        || value == "*"
        || value.eq_ignore_ascii_case("localhost")
}

/// Parses and validates `mappings` (array) or `mapping` (single object) from a JSON object.
pub fn parse_mappings(source: &Map<String, Value>) -> (Vec<AdbPortMapping>, Vec<String>) {
    let mut messages = Vec::new();
    let mut mappings = Vec::new();

    if let Some(arr) = source.get("mappings").and_then(Value::as_array) {
        for (i, item) in arr.iter().enumerate() {
            let Some(obj) = item.as_object() else {
                messages.push(format!("mappings[{i}] must be an object."));
                continue;
            };
            mappings.push(parse_mapping(obj, i));
        }
    } else if let Some(obj) = source.get("mapping").and_then(Value::as_object) {
        mappings.push(parse_mapping(obj, 0));
    }

    messages.extend(validate_mappings(&mappings));
    (mappings, messages)
}

pub fn parse_rules_json(array: &[Value]) -> Vec<PortProxyRuleSnapshot> {
    array
        .iter()
        .filter_map(|item| {
            let obj = item.as_object()?;
            let listen_address = read_str(obj, "listenAddress").unwrap_or_default();
            let connect_address = read_str(obj, "connectAddress").unwrap_or_default();
            let listen_port = read_port(obj, "listenPort");
            let connect_port = read_port(obj, "connectPort");
            if listen_address.trim().is_empty()
                || connect_address.trim().is_empty()
                || listen_port == 0
                || connect_port == 0
            {
                return None;
            }
            Some(PortProxyRuleSnapshot {
                listen_address,
                listen_port,
                connect_address,
                connect_port,
            })
        })
        .collect()
}

pub fn validate_mappings(mappings: &[AdbPortMapping]) -> Vec<String> {
    let mut messages = Vec::new();
    for (i, mapping) in mappings.iter().enumerate() {
        if mapping.id.trim().is_empty() {
            messages.push(format!("mappings[{i}].id is required."));
        }
        if mapping.listen_address.trim().is_empty() {
            messages.push(format!("mappings[{i}].listenAddress is required."));
        } else if !crate::broker::is_safe_address_token(&mapping.listen_address) {
            messages.push(format!(
                "mappings[{i}].listenAddress contains unsupported characters."
            ));
        }
        if mapping.connect_address.trim().is_empty() {
            messages.push(format!("mappings[{i}].connectAddress is required."));
        } else if !crate::broker::is_safe_address_token(&mapping.connect_address) {
            messages.push(format!(
                "mappings[{i}].connectAddress contains unsupported characters."
            ));
        }
        if mapping.listen_port == 0 {
            messages.push(format!(
                "mappings[{i}].listenPort must be between 1 and 65535."
            ));
        }
        if mapping.connect_port == 0 {
            messages.push(format!(
                "mappings[{i}].connectPort must be between 1 and 65535."
            ));
        }
    }

    let mut counts: HashMap<String, usize> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    for mapping in mappings.iter().filter(|m| m.enabled) {
        let key = mapping.listen_key();
        let entry = counts.entry(key.clone()).or_insert(0);
        if *entry == 0 {
            order.push(key);
        }
        *entry += 1;
    }
    for key in order {
        if counts.get(&key).copied().unwrap_or(0) > 1 {
            messages.push(format!(
                "enabled mappings contain duplicate listen endpoint {key}."
            ));
        }
    }
    messages
}

fn parse_mapping(obj: &Map<String, Value>, index: usize) -> AdbPortMapping {
    let listen_address = read_str(obj, "listenAddress").unwrap_or_default();
    let listen_port = read_port(obj, "listenPort");
    let connect_address = read_str(obj, "connectAddress").unwrap_or_default();
    let connect_port = read_port(obj, "connectPort");
    let id = read_str(obj, "id")
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| stable_id(&listen_address, listen_port, &connect_address, connect_port, index));
    let name = read_str(obj, "name")
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| id.clone());
    let enabled = read_bool(obj, "enabled", true);

    AdbPortMapping {
        id: id.trim().to_string(),
        name: name.trim().to_string(),
        enabled,
        listen_address: listen_address.trim().to_string(),
        listen_port,
        connect_address: connect_address.trim().to_string(),
        connect_port,
    }
}

fn stable_id(
    listen_address: &str,
    listen_port: u16,
    connect_address: &str,
    connect_port: u16,
    index: usize,
) -> String {
    let raw = format!("{listen_address}-{listen_port}-{connect_address}-{connect_port}");
    let trimmed = raw.trim_matches('-');
    let material = if trimmed.is_empty() || trimmed == "0-0" {
        format!("mapping-{}", index + 1)
    } else {
        trimmed.to_string()
    };
    material
        .to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect()
}

pub fn create_apply_plan(
    mappings: &[AdbPortMapping],
    current_rules: &[PortProxyRuleSnapshot],
    extra_warnings: &[String],
) -> AdbPortProxyPlan {
    let enabled_desired: Vec<&AdbPortMapping> = mappings.iter().filter(|m| m.enabled).collect();
    let configured_listen_keys: HashSet<String> = mappings.iter().map(AdbPortMapping::listen_key).collect();
    let mut current_by_listen: HashMap<String, PortProxyRuleSnapshot> = HashMap::new();
    for rule in current_rules {
        current_by_listen
            .entry(rule.listen_key())
            .or_insert_with(|| rule.clone());
    }

    let to_apply_mappings: Vec<&AdbPortMapping> = enabled_desired
        .iter()
        .copied()
        .filter(|m| !current_rules.iter().any(|r| r.same_rule(m)))
        .collect();
    let to_remove: Vec<PortProxyRuleSnapshot> = current_rules
        .iter()
        .filter(|r| configured_listen_keys.contains(&r.listen_key()))
        .filter(|r| !enabled_desired.iter().any(|m| r.same_rule(m)))
        .cloned()
        .collect();

    let mut rollback = Vec::new();
    for mapping in &to_apply_mappings {
        let key = mapping.listen_key();
        if let Some(existing) = current_by_listen.get(&key) {
            rollback.push(PortProxyRollbackStep {
                operation: "apply".to_string(),
                rule: existing.clone(),
                reason: format!("Restore previous rule {}.", existing.scope()),
            });
        } else {
            rollback.push(PortProxyRollbackStep {
                operation: "remove".to_string(),
                rule: mapping.to_rule(),
                reason: format!("Remove newly applied rule {}.", mapping.scope()),
            });
        }
    }
    for rule in &to_remove {
        let key = rule.listen_key();
        if to_apply_mappings
            .iter()
            .any(|m| m.listen_key().eq_ignore_ascii_case(&key))
        {
            continue;
        }
        rollback.push(PortProxyRollbackStep {
            operation: "apply".to_string(),
            rule: rule.clone(),
            reason: format!("Restore removed rule {}.", rule.scope()),
        });
    }

    let to_apply: Vec<PortProxyRuleSnapshot> = to_apply_mappings.iter().map(|m| m.to_rule()).collect();
    let mut warnings = extra_warnings.to_vec();
    if mappings.is_empty() {
        warnings.push("No configured mappings were supplied.".to_string());
    }
    if to_apply.is_empty() && to_remove.is_empty() {
        warnings.push("Current portproxy state already matches configured mappings.".to_string());
    }
    let has_changes = !to_apply.is_empty() || !to_remove.is_empty();

    AdbPortProxyPlan {
        desired_mappings: mappings.to_vec(),
        current_rules: current_rules.to_vec(),
        to_apply,
        to_remove,
        rollback,
        warnings,
        has_changes,
    }
}

pub fn create_revert_plan(
    mappings: &[AdbPortMapping],
    current_rules: &[PortProxyRuleSnapshot],
    extra_warnings: &[String],
) -> AdbPortProxyPlan {
    let configured_listen_keys: HashSet<String> = mappings.iter().map(AdbPortMapping::listen_key).collect();
    let to_remove: Vec<PortProxyRuleSnapshot> = current_rules
        .iter()
        .filter(|r| configured_listen_keys.contains(&r.listen_key()))
        .cloned()
        .collect();
    let rollback: Vec<PortProxyRollbackStep> = to_remove
        .iter()
        .map(|rule| PortProxyRollbackStep {
            operation: "apply".to_string(),
            rule: rule.clone(),
            reason: format!("Restore removed rule {}.", rule.scope()),
        })
        .collect();

    let mut warnings = extra_warnings.to_vec();
    if mappings.is_empty() {
        warnings.push("No configured mappings were supplied.".to_string());
    }
    if to_remove.is_empty() {
        warnings.push("No active portproxy rules match configured mappings.".to_string());
    }
    let has_changes = !to_remove.is_empty();

    AdbPortProxyPlan {
        desired_mappings: mappings.to_vec(),
        current_rules: current_rules.to_vec(),
        to_apply: Vec::new(),
        to_remove,
        rollback,
        warnings,
        has_changes,
    }
}

/// Checks whether a serial looks like a wireless `host:port` endpoint.
pub fn is_network_serial(serial: &str) -> bool {
    if serial.trim().is_empty() {
        return false;
    }
    if let Some(pos) = serial.rfind(':') {
        if pos > 0 && pos < serial.len() - 1 {
            if let Ok(port) = serial[pos + 1..].parse::<u16>() {
                return port > 0;
            }
        }
    }
    false
}

pub fn network_port(serial: &str) -> u16 {
    serial
        .rfind(':')
        .and_then(|pos| serial[pos + 1..].parse::<u16>().ok())
        .unwrap_or(0)
}

/// Parsed ADB device from `adb devices -l`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdbDevice {
    pub id: String,
    pub state: String,
    pub authorized: bool,
    pub model: String,
    pub product: String,
    pub transport_id: String,
    pub connection_type: String,
}

impl AdbDevice {
    pub fn from_columns(id: &str, state: &str, attrs: &HashMap<String, String>) -> Self {
        let model = attrs
            .get("model")
            .map(|m| m.replace('_', " "))
            .unwrap_or_else(|| "Unknown device".to_string());
        let product = attrs.get("product").cloned().unwrap_or_default();
        let transport_id = attrs.get("transport_id").cloned().unwrap_or_default();
        let connection_type = if is_network_serial(id) {
            "wireless".to_string()
        } else {
            "usb".to_string()
        };
        let authorized = state.eq_ignore_ascii_case("device");
        Self {
            id: id.to_string(),
            state: state.to_string(),
            authorized,
            model,
            product,
            transport_id,
            connection_type,
        }
    }
}

/// Parses `adb devices -l` stdout into structured devices.
pub fn parse_adb_devices_detailed(output: &str) -> Vec<AdbDevice> {
    let normalized = output.replace("\r\n", "\n");
    let mut devices = Vec::new();
    for raw in normalized.split('\n') {
        let line = raw.trim();
        if line.is_empty()
            || starts_with_ignore_ascii_case(line, "List of devices")
            || line.starts_with('*')
        {
            continue;
        }
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 2 {
            continue;
        }
        let mut attrs = HashMap::new();
        for token in &cols[2..] {
            if let Some((k, v)) = token.split_once(':') {
                attrs.insert(k.to_ascii_lowercase(), v.to_string());
            }
        }
        devices.push(AdbDevice::from_columns(cols[0], cols[1], &attrs));
    }
    devices
}

/// Parses `adb devices -l` stdout into a serial -> raw state map.
pub fn parse_adb_devices_map(output: &str) -> HashMap<String, String> {
    parse_adb_devices_detailed(output)
        .into_iter()
        .map(|d| (d.id, d.state))
        .collect()
}

/// Counts online (non-offline, non-unauthorized? matches legacy: non-offline non-`*` lines after header).
pub fn count_adb_devices(output: &str) -> usize {
    let normalized = output.replace("\r\n", "\n");
    normalized
        .split('\n')
        .skip(1)
        .map(str::trim)
        .filter(|line| {
            !line.is_empty()
                && !line.starts_with('*')
                && !contains_ignore_ascii_case(line, "offline")
        })
        .count()
}

/// Parsed entry from `adb forward --list` or `adb reverse --list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdbSocketRule {
    pub serial: String,
    pub local: String,
    pub remote: String,
}

/// Parses `adb forward --list` or `adb reverse --list`.
pub fn parse_adb_socket_rules(output: &str, default_serial: Option<&str>) -> Vec<AdbSocketRule> {
    let normalized = output.replace("\r\n", "\n");
    let mut rules = Vec::new();
    for raw in normalized.split('\n') {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('*') {
            continue;
        }
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() >= 3 {
            rules.push(AdbSocketRule {
                serial: cols[0].to_string(),
                local: cols[1].to_string(),
                remote: cols[2].to_string(),
            });
        } else if cols.len() == 2 {
            if let Some(serial) = default_serial {
                rules.push(AdbSocketRule {
                    serial: serial.to_string(),
                    local: cols[0].to_string(),
                    remote: cols[1].to_string(),
                });
            }
        }
    }
    rules
}

pub fn has_adb_forward(output: &str, serial: &str, local_port: u16, device_port: u16) -> bool {
    let local = format!("tcp:{local_port}");
    let remote = format!("tcp:{device_port}");
    parse_adb_socket_rules(output, None).iter().any(|r| {
        r.serial == serial
            && r.local.eq_ignore_ascii_case(&local)
            && r.remote.eq_ignore_ascii_case(&remote)
    })
}

pub fn has_adb_forward_conflict(
    output: &str,
    serial: &str,
    local_port: u16,
    device_port: u16,
) -> bool {
    let local = format!("tcp:{local_port}");
    let remote = format!("tcp:{device_port}");
    parse_adb_socket_rules(output, None).iter().any(|r| {
        r.local.eq_ignore_ascii_case(&local)
            && (r.serial != serial || !r.remote.eq_ignore_ascii_case(&remote))
    })
}

pub fn has_portproxy_rule(
    output: &str,
    listen_address: &str,
    listen_port: u16,
    connect_address: &str,
    connect_port: u16,
) -> bool {
    let norm_listen = normalize_addr(listen_address);
    let norm_connect = normalize_addr(connect_address);
    parse_portproxy_output(output).iter().any(|r| {
        normalize_addr(&r.listen_address) == norm_listen
            && r.listen_port == listen_port
            && normalize_addr(&r.connect_address) == norm_connect
            && r.connect_port == connect_port
    })
}

pub fn has_portproxy_conflict(
    output: &str,
    listen_address: &str,
    listen_port: u16,
    connect_address: &str,
    connect_port: u16,
) -> bool {
    let norm_listen = normalize_addr(listen_address);
    let norm_connect = normalize_addr(connect_address);
    parse_portproxy_output(output).iter().any(|r| {
        normalize_addr(&r.listen_address) == norm_listen
            && r.listen_port == listen_port
            && (normalize_addr(&r.connect_address) != norm_connect
                || r.connect_port != connect_port)
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdbForwardDeviceState {
    pub device_id: String,
    pub public_port: u16,
    pub internal_port: u16,
    pub status: String,
    pub authorized: bool,
    pub last_seen_online: String,
    pub port_proxy_ready: bool,
    pub adb_forward_ready: bool,
    pub last_action: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdbWifiDeviceState {
    pub name: String,
    pub enabled: bool,
    pub usb_serial: String,
    pub host: String,
    pub port: u16,
    pub interval_seconds: u32,
    pub status: String,
    pub last_action: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdbModuleEvent {
    pub module_id: String,
    pub seq: u64,
    pub event_type: String,
    pub timestamp: String,
    pub payload: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdbServiceState {
    pub pid: u32,
    pub updated_at: String,
    pub health: String,
    pub summary: String,
    pub adb_path: String,
    pub configuration_path: String,
    pub wakeup_pad_device_id: String,
    pub forward_devices: Vec<AdbForwardDeviceState>,
    pub wifi_devices: Vec<AdbWifiDeviceState>,
    pub port_proxy_rules: Vec<PortProxyRuleSnapshot>,
    #[serde(default)]
    pub adb_forward_rules: Vec<AdbSocketRule>,
    #[serde(default)]
    pub adb_reverse_rules: Vec<AdbSocketRule>,
    pub recent_activity: Vec<String>,
    #[serde(default)]
    pub detected_devices: HashMap<String, String>,
    #[serde(default)]
    pub device_details: Vec<AdbDevice>,
    #[serde(default)]
    pub last_event_seq: u64,
    #[serde(default)]
    pub config_error: String,
    #[serde(default)]
    pub last_error: String,
    #[serde(default)]
    pub last_refresh_duration_ms: u64,
    #[serde(default)]
    pub refresh_count: u64,
    #[serde(default)]
    pub workflow_active: bool,
    #[serde(default)]
    pub broker_available: bool,
    #[serde(default)]
    pub broker_message: String,
    #[serde(default)]
    pub pending_broker_count: usize,
    #[serde(default)]
    pub log_file_bytes: u64,
    #[serde(default)]
    pub rotated_log_count: usize,
    #[serde(default)]
    pub log_rotation_count: u64,
    #[serde(default)]
    pub last_log_error: String,
}

impl AdbServiceState {
    pub fn starting(pid: u32, configuration_path: &str) -> Self {
        Self {
            pid,
            updated_at: crate::time_util::now_rfc3339(),
            health: "starting".to_string(),
            summary: "正在初始化 ADB 转发服务".to_string(),
            adb_path: "adb".to_string(),
            configuration_path: configuration_path.to_string(),
            wakeup_pad_device_id: String::new(),
            forward_devices: Vec::new(),
            wifi_devices: Vec::new(),
            port_proxy_rules: Vec::new(),
            adb_forward_rules: Vec::new(),
            adb_reverse_rules: Vec::new(),
            recent_activity: Vec::new(),
            detected_devices: HashMap::new(),
            device_details: Vec::new(),
            last_event_seq: 0,
            config_error: String::new(),
            last_error: String::new(),
            last_refresh_duration_ms: 0,
            refresh_count: 0,
            workflow_active: false,
            broker_available: false,
            broker_message: String::new(),
            pending_broker_count: 0,
            log_file_bytes: 0,
            rotated_log_count: 0,
            log_rotation_count: 0,
            last_log_error: String::new(),
        }
    }
}

/// Default settings JSON matching `AdbForwarderModule.DefaultSettings()`.
pub fn default_settings() -> Map<String, Value> {
    let mut map = Map::new();
    map.insert("adbPath".to_string(), Value::String("adb".to_string()));
    map.insert(
        "applyMode".to_string(),
        Value::String("brokered".to_string()),
    );
    map.insert("mappings".to_string(), Value::Array(Vec::new()));
    map
}

pub fn merge_settings(base: &Map<String, Value>, patch: &Map<String, Value>) -> Map<String, Value> {
    let mut merged = base.clone();
    for (k, v) in patch {
        merged.insert(k.clone(), v.clone());
    }
    merged
}

pub fn normalize_device_state(raw: &str) -> &'static str {
    if raw.eq_ignore_ascii_case("device") {
        "online"
    } else if raw.eq_ignore_ascii_case("unauthorized") {
        "unauthorized"
    } else if raw.eq_ignore_ascii_case("offline") {
        "offline"
    } else {
        "disconnected"
    }
}

pub fn command_succeeded(invocation_id: &str, command_id: &str, output: Value) -> Value {
    let summary = serde_json::to_string(&output).unwrap_or_default();
    json!({
        "invocationId": invocation_id,
        "commandId": command_id,
        "state": "succeeded",
        "ok": true,
        "summary": summary,
        "data": output,
    })
}

pub fn command_failed(
    invocation_id: &str,
    command_id: &str,
    state: &str,
    code: &str,
    message: &str,
    retryable: bool,
    details: Option<Value>,
) -> Value {
    let mut error = json!({
        "code": code,
        "message": message,
        "retryable": retryable,
    });
    if let Some(d) = details {
        error["details"] = d;
    }
    json!({
        "invocationId": invocation_id,
        "commandId": command_id,
        "state": state,
        "ok": false,
        "summary": "",
        "error": error,
    })
}

pub fn read_str(obj: &Map<String, Value>, key: &str) -> Option<String> {
    obj.get(key).and_then(Value::as_str).map(str::to_string)
}

pub fn read_port(obj: &Map<String, Value>, key: &str) -> u16 {
    let Some(val) = obj.get(key) else {
        return 0;
    };
    if let Some(n) = val.as_u64() {
        return if (1..=65_535).contains(&n) { n as u16 } else { 0 };
    }
    if let Some(n) = val.as_i64() {
        return if (1..=65_535).contains(&n) { n as u16 } else { 0 };
    }
    if let Some(f) = val.as_f64() {
        if f.is_finite() && f.fract().abs() < f64::EPSILON && (1.0..=65_535.0).contains(&f) {
            return f as u16;
        }
        return 0;
    }
    if let Some(s) = val.as_str() {
        return s
            .trim()
            .parse::<u16>()
            .ok()
            .filter(|&p| p >= 1)
            .unwrap_or(0);
    }
    0
}

pub fn read_bool(obj: &Map<String, Value>, key: &str, default: bool) -> bool {
    match obj.get(key) {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" => true,
            "false" | "0" | "no" => false,
            _ => default,
        },
        _ => default,
    }
}

pub fn compact_first_line(value: &str) -> String {
    let line = value.lines()
        .next()
        .map(str::trim)
        .unwrap_or("");
    if line.is_empty() {
        "命令执行失败".to_string()
    } else {
        line.to_string()
    }
}

pub fn trim_output(value: &str, limit_chars: usize) -> String {
    let trimmed = value.replace('\0', "").trim().to_string();
    let mut chars = trimmed.chars();
    let truncated: String = chars.by_ref().take(limit_chars).collect();
    if chars.next().is_some() {
        format!("{truncated}...")
    } else {
        truncated
    }
}

fn starts_with_ignore_ascii_case(haystack: &str, prefix: &str) -> bool {
    haystack.len() >= prefix.len()
        && haystack.is_char_boundary(prefix.len())
        && haystack[..prefix.len()].eq_ignore_ascii_case(prefix)
}

fn contains_ignore_ascii_case(haystack: &str, needle: &str) -> bool {
    haystack
        .to_ascii_lowercase()
        .contains(&needle.to_ascii_lowercase())
}
