//! Classifies a tool's initial read response into a calm, user-facing readiness state.
//!
//! Pure classification only: it never performs I/O, inspects catalog defaults, or turns
//! inactive/optional status flags (`captureRunning: false`, `serviceActive: false`,
//! `listener.enabled: false`, `winSpaceMapsToShift: false`, etc.) into errors.

use serde_json::{Map, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Readiness {
    Unchecked,
    Loading,
    Ready,
    Action(&'static str),
    Retry,
}

const ENVELOPE_KEYS: &[&str] = &[
    "_busy",
    "_error",
    "_route",
    "_command",
    "_revision",
    "_event",
    "_externalRestWindow",
];

pub(crate) fn classify(id: &str, data: &Value) -> Readiness {
    let map = match data {
        Value::Null => return Readiness::Unchecked,
        Value::Array(items) if id == "nssm-manager" => {
            return if items.iter().all(Value::is_object) {
                Readiness::Ready
            } else {
                Readiness::Retry
            };
        }
        Value::Object(map) => map,
        _ => return Readiness::Retry,
    };

    match map.get("_busy") {
        Some(Value::Bool(true)) => return Readiness::Loading,
        Some(Value::Bool(false)) | Some(Value::Null) | None => {}
        Some(_) => return Readiness::Retry,
    }

    match map.get("_error") {
        Some(Value::String(err)) if !err.trim().is_empty() => return Readiness::Retry,
        Some(Value::String(_)) | Some(Value::Null) | None => {}
        Some(_) => return Readiness::Retry,
    }

    if !has_payload_keys(map) {
        return Readiness::Unchecked;
    }

    match id {
        "ddns" => classify_ddns(map),
        "adb-forwarder" => classify_adb_forwarder(map),
        "file-transfer" => classify_file_transfer(map),
        "remote-commands" => classify_remote_commands(map),
        "remote-notifications" => classify_remote_notifications(map),
        "remote-tool-gateway" => classify_remote_tool_gateway(map),
        "screenease" => classify_screenease(map),
        "screenshot" => classify_screenshot(map),
        "paste-image" => classify_paste_image(map),
        "smartbird-thermostat" => classify_smartbird(map),
        "doubao-agent" => classify_doubao(map),
        "ime-manager" => classify_ime_manager(map),
        "input-monitor" => classify_input_monitor(map),
        "local-lag-cleaner" => classify_local_lag_cleaner(map),
        "nssm-manager" => classify_nssm_manager(map),
        "audio-relay" => classify_audio_relay(map),
        "xbrd" => classify_xbrd(map),
        // Unknown tool IDs must never be counted as ready by default.
        _ => Readiness::Unchecked,
    }
}

fn classify_ddns(map: &Map<String, Value>) -> Readiness {
    const DIRECT_KEYS: &[&str] = &[
        "configured",
        "schemaVersion",
        "schema_version",
        "provider",
        "checkedAt",
        "checked_at",
        "checkedAtUtc",
        "checked_at_utc",
        "wanIp",
        "wan_ip",
        "domainIp",
        "domain_ip",
        "record",
        "recordId",
        "record_id",
        "updated",
        "message",
    ];
    const ENVELOPE_SECTION_KEYS: &[&str] = &["status", "ddnsStatus", "ddns.status"];

    let nested = match opt_object(map, ENVELOPE_SECTION_KEYS) {
        Ok(nested) => nested,
        Err(()) => return Readiness::Retry,
    };

    let target = if has_any_non_null_key(map, DIRECT_KEYS) {
        map
    } else if let Some(inner) = nested {
        if inner.is_empty() {
            return Readiness::Unchecked;
        }
        inner
    } else {
        return empty_or_retry(map, &[DIRECT_KEYS, ENVELOPE_SECTION_KEYS]);
    };

    let configured = match opt_bool(target, &["configured"]) {
        Ok(value) => value,
        Err(()) => return Readiness::Retry,
    };
    let updated_ok = opt_bool(target, &["updated"]).is_ok();
    let schema_ok = check_opt_u64_or_str(target, &["schemaVersion", "schema_version"]);
    let record_id_ok = check_opt_id(target, &["recordId", "record_id"]);
    let strings_ok = [
        "provider",
        "checkedAt",
        "checked_at",
        "checkedAtUtc",
        "checked_at_utc",
        "wanIp",
        "wan_ip",
        "domainIp",
        "domain_ip",
        "record",
        "message",
    ]
    .iter()
    .all(|key| check_opt_str(target, key));

    if !updated_ok || !schema_ok || !record_id_ok || !strings_ok {
        return Readiness::Retry;
    }
    if configured == Some(false) {
        return Readiness::Action("先完成 DDNS 配置");
    }
    if !has_any_non_null_key(target, DIRECT_KEYS) {
        return empty_or_retry(target, &[DIRECT_KEYS]);
    }
    Readiness::Ready
}

fn classify_adb_forwarder(map: &Map<String, Value>) -> Readiness {
    const KEYS: &[&str] = &[
        "adbAvailable",
        "adbVersion",
        "adbPath",
        "portProxyAvailable",
        "portproxyAvailable",
        "devices",
        "forwardDevices",
        "rules",
        "mappings",
        "savedMappings",
        "plan",
        "warnings",
        "workflow",
        "settings",
        "state",
        "status",
        "running",
        "active",
        "serviceActive",
        "forwarding",
        "tunnels",
        "steps",
        "checks",
        "revision",
    ];
    if !has_any_non_null_key(map, KEYS) {
        return empty_or_retry(map, &[KEYS]);
    }

    let adb_available = match opt_bool(map, &["adbAvailable"]) {
        Ok(value) => value,
        Err(()) => return Readiness::Retry,
    };
    let bools_ok = [
        "portProxyAvailable",
        "portproxyAvailable",
        "running",
        "active",
        "serviceActive",
        "forwarding",
    ]
    .iter()
    .all(|key| check_opt_bool(map, key));
    let strings_ok = ["adbVersion", "adbPath", "state", "status"]
        .iter()
        .all(|key| check_opt_str(map, key));
    let arrays_ok = [
        "devices",
        "forwardDevices",
        "rules",
        "mappings",
        "savedMappings",
        "warnings",
        "tunnels",
        "steps",
        "checks",
    ]
    .iter()
    .all(|key| check_opt_array(map, key));
    let objects_ok = ["plan", "workflow", "settings"]
        .iter()
        .all(|key| check_opt_object(map, key));
    let revision_ok = check_opt_u64_or_str(map, &["revision"]);

    if !bools_ok || !strings_ok || !arrays_ok || !objects_ok || !revision_ok {
        return Readiness::Retry;
    }
    if adb_available == Some(false) {
        return Readiness::Action("连接手机后刷新");
    }
    Readiness::Ready
}

fn classify_file_transfer(map: &Map<String, Value>) -> Readiness {
    const KEYS: &[&str] = &[
        "settings",
        "addresses",
        "receiving",
        "tailnetListener",
        "openListRunning",
        "adminUrl",
        "busy",
        "batchResult",
        "progress",
        "history",
        "localDeviceId",
        "localName",
        "peers",
        "cloud",
        "assistantRelay",
        "inbox",
    ];
    if !has_any_non_null_key(map, KEYS) {
        return empty_or_retry(map, &[KEYS]);
    }

    let settings = match opt_object(map, &["settings"]) {
        Ok(value) => value,
        Err(()) => return Readiness::Retry,
    };
    let peers = match opt_array(map, &["peers"]) {
        Ok(value) => value,
        Err(()) => return Readiness::Retry,
    };
    let settings_peers = match settings {
        Some(obj) => match opt_array(obj, &["peers"]) {
            Ok(value) => value,
            Err(()) => return Readiness::Retry,
        },
        None => None,
    };
    let history = match opt_array(map, &["history"]) {
        Ok(value) => value,
        Err(()) => return Readiness::Retry,
    };

    let bools_ok = ["receiving", "tailnetListener", "openListRunning", "busy"]
        .iter()
        .all(|key| check_opt_bool(map, key));
    let strings_ok = ["adminUrl", "localDeviceId", "localName"]
        .iter()
        .all(|key| check_opt_str(map, key));
    let addresses_ok = check_opt_array(map, "addresses");
    let objects_ok = [
        "batchResult",
        "progress",
        "cloud",
        "assistantRelay",
        "inbox",
    ]
    .iter()
    .all(|key| check_opt_object(map, key));

    if !bools_ok || !strings_ok || !addresses_ok || !objects_ok {
        return Readiness::Retry;
    }

    let effective_peers = peers.or(settings_peers);
    if effective_peers.is_some_and(Vec::is_empty) && history.is_none_or(Vec::is_empty) {
        return Readiness::Action("可先配对手机");
    }
    Readiness::Ready
}

fn classify_remote_commands(map: &Map<String, Value>) -> Readiness {
    const KEYS: &[&str] = &[
        "commands",
        "hosts",
        "knownHosts",
        "hostKeys",
        "trustedHostKeys",
        "history",
        "settings",
        "defaultHost",
        "commandsPath",
        "commandsError",
        "yaml",
        "yamlText",
        "activeInvocationId",
        "activeStage",
        "lastRunState",
        "lastRunSummary",
        "commandCount",
        "historyRetention",
        "commandTimeoutMinutes",
        "backgroundAvailable",
        "transportAvailable",
    ];
    if !has_any_non_null_key(map, KEYS) {
        return empty_or_retry(map, &[KEYS]);
    }

    let commands = match opt_array(map, &["commands"]) {
        Ok(value) => value,
        Err(()) => return Readiness::Retry,
    };
    let history = match opt_array(map, &["history"]) {
        Ok(value) => value,
        Err(()) => return Readiness::Retry,
    };
    let commands_error = match opt_str(map, &["commandsError"]) {
        Ok(value) => value,
        Err(()) => return Readiness::Retry,
    };

    let arrays_ok = ["hostKeys", "trustedHostKeys"]
        .iter()
        .all(|key| check_opt_array(map, key));
    let hosts_ok =
        check_opt_string_or_array(map, "hosts") && check_opt_string_or_array(map, "knownHosts");
    let strings_ok = [
        "defaultHost",
        "commandsPath",
        "yaml",
        "yamlText",
        "activeInvocationId",
        "activeStage",
        "lastRunState",
        "lastRunSummary",
    ]
    .iter()
    .all(|key| check_opt_str(map, key));
    let numbers_ok = ["commandCount", "historyRetention", "commandTimeoutMinutes"]
        .iter()
        .all(|key| check_opt_number(map, key));
    let bools_ok = ["backgroundAvailable", "transportAvailable"]
        .iter()
        .all(|key| check_opt_bool(map, key));
    let settings_ok = check_opt_object(map, "settings");

    if !arrays_ok || !hosts_ok || !strings_ok || !numbers_ok || !bools_ok || !settings_ok {
        return Readiness::Retry;
    }
    if is_non_empty_str(commands_error) {
        return Readiness::Retry;
    }

    let has_hosts = has_non_empty_host_source(map.get("hosts"))
        || has_non_empty_host_source(map.get("knownHosts"))
        || opt_str(map, &["defaultHost"])
            .ok()
            .flatten()
            .is_some_and(|s| !s.trim().is_empty());

    if commands.is_some_and(Vec::is_empty) && !has_hosts && history.is_none_or(Vec::is_empty) {
        return Readiness::Action("添加命令或主机");
    }
    Readiness::Ready
}

fn classify_remote_notifications(map: &Map<String, Value>) -> Readiness {
    const KEYS: &[&str] = &[
        "connectionState",
        "state",
        "status",
        "configured",
        "keyConfigured",
        "hasKey",
        "signingKeyConfigured",
        "serviceActive",
        "backgroundActive",
        "backgroundAvailable",
        "polling",
        "running",
        "messages",
        "notifications",
        "items",
        "history",
        "legacyHistory",
        "labels",
        "unread",
        "unreadCount",
        "count",
        "messageCount",
        "settings",
        "endpoint",
        "server",
        "inbox",
        "lastPoll",
        "lastPollAt",
        "lastError",
        "lastErrorCode",
        "healthText",
        "serverText",
        "channel",
        "host",
    ];
    if !has_any_non_null_key(map, KEYS) {
        return empty_or_retry(map, &[KEYS]);
    }

    let state = match opt_str(map, &["connectionState", "state", "status"]) {
        Ok(value) => value,
        Err(()) => return Readiness::Retry,
    };
    let configured = match opt_bool(map, &["configured"]) {
        Ok(value) => value,
        Err(()) => return Readiness::Retry,
    };
    let key_configured = match opt_bool(map, &["keyConfigured", "hasKey", "signingKeyConfigured"]) {
        Ok(value) => value,
        Err(()) => return Readiness::Retry,
    };
    let last_error = match opt_str(map, &["lastError"]) {
        Ok(value) => value,
        Err(()) => return Readiness::Retry,
    };
    let last_error_code = match opt_str(map, &["lastErrorCode"]) {
        Ok(value) => value,
        Err(()) => return Readiness::Retry,
    };

    let bools_ok = [
        "serviceActive",
        "backgroundActive",
        "backgroundAvailable",
        "polling",
        "running",
    ]
    .iter()
    .all(|key| check_opt_bool(map, key));
    let arrays_ok = [
        "messages",
        "notifications",
        "items",
        "history",
        "legacyHistory",
        "labels",
    ]
    .iter()
    .all(|key| check_opt_array(map, key));
    let numbers_ok = ["unread", "unreadCount", "count", "messageCount"]
        .iter()
        .all(|key| check_opt_number(map, key));
    let strings_ok = [
        "lastPoll",
        "lastPollAt",
        "healthText",
        "serverText",
        "channel",
        "host",
    ]
    .iter()
    .all(|key| check_opt_str(map, key));
    let objects_ok = ["settings", "inbox"]
        .iter()
        .all(|key| check_opt_object(map, key));
    let server_ok = check_opt_string_or_object(map, "server");
    let endpoint_ok = check_opt_string_or_object(map, "endpoint");

    if !bools_ok
        || !arrays_ok
        || !numbers_ok
        || !strings_ok
        || !objects_ok
        || !server_ok
        || !endpoint_ok
    {
        return Readiness::Retry;
    }

    let endpoint_found = match map.get("endpoint").and_then(Value::as_object) {
        Some(obj) => match opt_bool(obj, &["found"]) {
            Ok(value) => value,
            Err(()) => return Readiness::Retry,
        },
        None => None,
    };

    if lower_eq_any(state, &["starting"]) {
        return Readiness::Loading;
    }
    if configured == Some(false) || endpoint_found == Some(false) {
        return Readiness::Action("先配置通知连接");
    }
    if key_configured == Some(false) {
        return Readiness::Action("连接已有通知账户");
    }
    if lower_eq_any(state, &["auth"]) || lower_eq_any(last_error_code, &["MPT_PERMISSION_REQUIRED"])
    {
        return Readiness::Action("重新验证通知连接");
    }
    if lower_eq_any(state, &["error", "failed", "unavailable"]) || is_non_empty_str(last_error) {
        return Readiness::Retry;
    }
    Readiness::Ready
}

fn classify_remote_tool_gateway(map: &Map<String, Value>) -> Readiness {
    const KEYS: &[&str] = &[
        "device",
        "listener",
        "grants",
        "pending",
        "invocations",
        "audit",
        "defaultPort",
        "catalog",
        "catalogError",
        "hostReachable",
        "settings",
        "listenerError",
    ];
    if !has_any_non_null_key(map, KEYS) {
        return empty_or_retry(map, &[KEYS]);
    }

    let listener = match opt_object(map, &["listener"]) {
        Ok(value) => value,
        Err(()) => return Readiness::Retry,
    };
    let grants = match opt_array(map, &["grants"]) {
        Ok(value) => value,
        Err(()) => return Readiness::Retry,
    };
    let pending = match opt_array(map, &["pending"]) {
        Ok(value) => value,
        Err(()) => return Readiness::Retry,
    };
    let invocations = match opt_array(map, &["invocations"]) {
        Ok(value) => value,
        Err(()) => return Readiness::Retry,
    };
    let host_reachable = match opt_bool(map, &["hostReachable"]) {
        Ok(value) => value,
        Err(()) => return Readiness::Retry,
    };
    let listener_error = match opt_str(map, &["listenerError"]) {
        Ok(value) => value,
        Err(()) => return Readiness::Retry,
    };
    let catalog_error = match opt_str(map, &["catalogError"]) {
        Ok(value) => value,
        Err(()) => return Readiness::Retry,
    };

    let objects_ok = ["device", "catalog", "settings"]
        .iter()
        .all(|key| check_opt_object(map, key));
    let audit_ok = check_opt_array(map, "audit");
    let port_ok = check_opt_number(map, "defaultPort");
    let listener_ok = listener.is_none_or(|obj| {
        ["enabled", "running"]
            .iter()
            .all(|key| check_opt_bool(obj, key))
            && ["address", "endpoint", "message"]
                .iter()
                .all(|key| check_opt_str(obj, key))
            && check_opt_number(obj, "port")
            && check_opt_array(obj, "availableAddresses")
    });

    if !objects_ok || !audit_ok || !port_ok || !listener_ok {
        return Readiness::Retry;
    }
    if is_non_empty_str(listener_error) || is_non_empty_str(catalog_error) {
        return Readiness::Retry;
    }
    if host_reachable == Some(false) {
        return Readiness::Retry;
    }
    if grants.is_some_and(Vec::is_empty)
        && pending.is_none_or(Vec::is_empty)
        && invocations.is_none_or(Vec::is_empty)
    {
        return Readiness::Action("可先配对手机");
    }
    Readiness::Ready
}

fn classify_screenease(map: &Map<String, Value>) -> Readiness {
    const KEYS: &[&str] = &[
        "effect",
        "profiles",
        "activeProfileId",
        "profileId",
        "displays",
        "nativeWriter",
        "schedule",
        "reminder",
        "reminderState",
        "eyeCareEnabled",
        "enabled",
        "colorTemperature",
        "colorTemperatureKelvin",
        "brightness",
        "brightnessPercent",
        "state",
        "status",
    ];
    if !has_any_non_null_key(map, KEYS) {
        return empty_or_retry(map, &[KEYS]);
    }

    let objects_ok = [
        "effect",
        "nativeWriter",
        "schedule",
        "reminder",
        "reminderState",
    ]
    .iter()
    .all(|key| check_opt_object(map, key));
    let arrays_ok = ["profiles", "displays"]
        .iter()
        .all(|key| check_opt_array(map, key));
    let bools_ok = ["eyeCareEnabled", "enabled"]
        .iter()
        .all(|key| check_opt_bool(map, key));
    let strings_ok = ["activeProfileId", "profileId", "state", "status"]
        .iter()
        .all(|key| check_opt_str(map, key));
    let numbers_ok = [
        "colorTemperature",
        "colorTemperatureKelvin",
        "brightness",
        "brightnessPercent",
    ]
    .iter()
    .all(|key| check_opt_number(map, key));

    if !objects_ok || !arrays_ok || !bools_ok || !strings_ok || !numbers_ok {
        return Readiness::Retry;
    }
    Readiness::Ready
}

fn classify_screenshot(map: &Map<String, Value>) -> Readiness {
    const KEYS: &[&str] = &[
        "settings",
        "history",
        "items",
        "recent",
        "captures",
        "captureRunning",
        "capturing",
        "running",
        "active",
        "serviceActive",
        "available",
        "supported",
        "permissionGranted",
        "hasPermission",
        "helperAvailable",
        "saveDirectory",
        "outputDir",
        "lastCapturePath",
        "lastCapture",
        "count",
        "captureCount",
        "state",
        "status",
    ];
    if !has_any_non_null_key(map, KEYS) {
        return empty_or_retry(map, &[KEYS]);
    }

    let permission = match opt_bool(map, &["permissionGranted", "hasPermission"]) {
        Ok(value) => value,
        Err(()) => return Readiness::Retry,
    };
    let state = match opt_str(map, &["state", "status"]) {
        Ok(value) => value,
        Err(()) => return Readiness::Retry,
    };

    let bools_ok = [
        "captureRunning",
        "capturing",
        "running",
        "active",
        "serviceActive",
        "available",
        "supported",
        "helperAvailable",
    ]
    .iter()
    .all(|key| check_opt_bool(map, key));
    let arrays_ok = ["history", "items", "recent", "captures"]
        .iter()
        .all(|key| check_opt_array(map, key));
    let settings_ok = check_opt_object(map, "settings");
    let strings_ok = ["saveDirectory", "outputDir", "lastCapturePath"]
        .iter()
        .all(|key| check_opt_str(map, key));
    let last_capture_ok = check_opt_string_or_object(map, "lastCapture");
    let numbers_ok = ["count", "captureCount"]
        .iter()
        .all(|key| check_opt_number(map, key));

    if !bools_ok || !arrays_ok || !settings_ok || !strings_ok || !last_capture_ok || !numbers_ok {
        return Readiness::Retry;
    }
    if permission == Some(false) {
        return Readiness::Action("允许屏幕录制");
    }
    if lower_eq_any(state, &["error", "failed", "unavailable"]) {
        return Readiness::Retry;
    }
    Readiness::Ready
}

fn classify_paste_image(map: &Map<String, Value>) -> Readiness {
    const STRUCTURAL_KEYS: &[&str] = &[
        "state",
        "State",
        "remoteHost",
        "remoteDirectory",
        "uploadTimeoutSeconds",
        "afterUploadShortcut",
        "keyboardShortcutAvailable",
        "checks",
        "settings",
        "history",
        "items",
    ];
    const OPTIONAL_KEYS: &[&str] = &["summary", "Summary"];
    if !has_any_non_null_key(map, STRUCTURAL_KEYS) {
        return if has_any_non_null_key(map, OPTIONAL_KEYS) {
            Readiness::Retry
        } else {
            empty_or_retry(map, &[STRUCTURAL_KEYS, OPTIONAL_KEYS])
        };
    }

    let state = match opt_str(map, &["state", "State"]) {
        Ok(value) => value,
        Err(()) => return Readiness::Retry,
    };
    let remote_host = match opt_str(map, &["remoteHost"]) {
        Ok(value) => value,
        Err(()) => return Readiness::Retry,
    };
    let checks = match opt_array(map, &["checks"]) {
        Ok(value) => value,
        Err(()) => return Readiness::Retry,
    };

    let strings_ok = [
        "summary",
        "Summary",
        "remoteDirectory",
        "afterUploadShortcut",
    ]
    .iter()
    .all(|key| check_opt_str(map, key));
    let timeout_ok = check_opt_number(map, "uploadTimeoutSeconds");
    let shortcut_ok = check_opt_bool(map, "keyboardShortcutAvailable");
    let settings_ok = check_opt_object(map, "settings");
    let arrays_ok = ["history", "items"]
        .iter()
        .all(|key| check_opt_array(map, key));

    if !strings_ok || !timeout_ok || !shortcut_ok || !settings_ok || !arrays_ok {
        return Readiness::Retry;
    }

    let mut destination_invalid = false;
    let mut check_failed = false;
    if let Some(items) = checks {
        for item in items {
            let Some(obj) = item.as_object() else {
                return Readiness::Retry;
            };
            let check_id = match opt_str(obj, &["id", "Id"]) {
                Ok(value) => value,
                Err(()) => return Readiness::Retry,
            };
            let ok = match opt_bool(obj, &["ok", "Ok"]) {
                Ok(value) => value,
                Err(()) => return Readiness::Retry,
            };
            if opt_str(obj, &["label", "Label"]).is_err()
                || opt_str(obj, &["message", "Message"]).is_err()
            {
                return Readiness::Retry;
            }
            if ok == Some(false) {
                if check_id == Some("destination.valid") {
                    destination_invalid = true;
                } else {
                    check_failed = true;
                }
            }
        }
    }

    if remote_host.is_some_and(|h| h.trim().is_empty()) || destination_invalid {
        return Readiness::Action("选择图片保存位置");
    }
    if check_failed || lower_eq_any(state, &["degraded", "error", "failed", "unavailable"]) {
        return Readiness::Retry;
    }
    Readiness::Ready
}

fn classify_smartbird(map: &Map<String, Value>) -> Readiness {
    const KEYS: &[&str] = &[
        "configured",
        "enabled",
        "coolingEnabled",
        "mode",
        "last_key",
        "last_decision",
        "switch",
        "service",
        "serviceActive",
        "dashboardUri",
        "dashboard_uri",
        "baseUrl",
        "isOnline",
        "online",
        "clientCount",
        "client_count",
        "surfaceC",
        "surface_c",
        "statusTitle",
        "statusDetail",
        "errorCode",
        "error_code",
        "checkedAt",
        "config",
        "settings",
        "status",
        "devices",
    ];
    if !has_any_non_null_key(map, KEYS) {
        return empty_or_retry(map, &[KEYS]);
    }

    let configured = match opt_bool(map, &["configured"]) {
        Ok(value) => value,
        Err(()) => return Readiness::Retry,
    };
    let online = match opt_bool(map, &["isOnline", "online"]) {
        Ok(value) => value,
        Err(()) => return Readiness::Retry,
    };
    let base_url = match opt_str(map, &["baseUrl", "dashboardUri", "dashboard_uri"]) {
        Ok(value) => value,
        Err(()) => return Readiness::Retry,
    };
    let error_code = match opt_str(map, &["errorCode", "error_code"]) {
        Ok(value) => value,
        Err(()) => return Readiness::Retry,
    };
    let devices = match opt_array(map, &["devices"]) {
        Ok(value) => value,
        Err(()) => return Readiness::Retry,
    };
    let switch = match opt_object(map, &["switch"]) {
        Ok(value) => value,
        Err(()) => return Readiness::Retry,
    };
    let last_decision = match opt_object(map, &["last_decision"]) {
        Ok(value) => value,
        Err(()) => return Readiness::Retry,
    };
    let service = match opt_object(map, &["service"]) {
        Ok(value) => value,
        Err(()) => return Readiness::Retry,
    };

    let bools_ok = ["enabled", "coolingEnabled", "serviceActive"]
        .iter()
        .all(|key| check_opt_bool(map, key));
    let strings_ok = ["mode", "statusTitle", "statusDetail", "checkedAt"]
        .iter()
        .all(|key| check_opt_str(map, key));
    let numbers_ok = [
        "last_key",
        "clientCount",
        "client_count",
        "surfaceC",
        "surface_c",
    ]
    .iter()
    .all(|key| check_opt_number(map, key));
    let objects_ok = ["config", "settings"]
        .iter()
        .all(|key| check_opt_object(map, key));
    let status_ok = check_opt_string_or_object(map, "status");
    let switch_ok = switch.is_none_or(|obj| {
        [
            "desired_key",
            "reported_key",
            "client_count",
            "desiredKey",
            "reportedKey",
            "clientCount",
        ]
        .iter()
        .all(|key| check_opt_number(obj, key))
    });
    let decision_ok = last_decision.is_none_or(|obj| {
        [
            "surface_c",
            "dew_point_c",
            "off_threshold_c",
            "on_threshold_c",
        ]
        .iter()
        .all(|key| check_opt_number(obj, key))
    });
    let service_ok = service.is_none_or(|obj| check_opt_number(obj, "uptime_sec"));

    if !bools_ok
        || !strings_ok
        || !numbers_ok
        || !objects_ok
        || !status_ok
        || !switch_ok
        || !decision_ok
        || !service_ok
    {
        return Readiness::Retry;
    }

    if configured == Some(false)
        || base_url.is_some_and(|u| u.trim().is_empty())
        || devices.is_some_and(Vec::is_empty)
        || lower_eq_any(
            error_code,
            &["config-missing", "not-configured", "unconfigured"],
        )
    {
        return Readiness::Action("先配置温控设备");
    }
    if is_non_empty_str(error_code) || online == Some(false) {
        return Readiness::Retry;
    }
    Readiness::Ready
}

fn classify_doubao(map: &Map<String, Value>) -> Readiness {
    const KEYS: &[&str] = &[
        "runtimeInstalled",
        "runtime_installed",
        "secretConfigured",
        "secret_configured",
        "allServicesOnline",
        "all_services_online",
        "onlineServiceCount",
        "online_service_count",
        "isRefreshing",
        "refreshing",
        "serviceActive",
        "services",
        "models",
        "overlay",
        "configuration",
        "runtime",
        "logs",
        "state",
        "status",
    ];
    if !has_any_non_null_key(map, KEYS) {
        return empty_or_retry(map, &[KEYS]);
    }

    let refreshing = match opt_bool(map, &["isRefreshing", "refreshing"]) {
        Ok(value) => value,
        Err(()) => return Readiness::Retry,
    };
    let installed = match opt_bool(map, &["runtimeInstalled", "runtime_installed"]) {
        Ok(value) => value,
        Err(()) => return Readiness::Retry,
    };
    let secret_configured = match opt_bool(map, &["secretConfigured", "secret_configured"]) {
        Ok(value) => value,
        Err(()) => return Readiness::Retry,
    };
    let bools_ok = ["allServicesOnline", "all_services_online", "serviceActive"]
        .iter()
        .all(|key| check_opt_bool(map, key));
    let numbers_ok = ["onlineServiceCount", "online_service_count"]
        .iter()
        .all(|key| check_opt_number(map, key));
    let arrays_ok = ["services", "models", "logs"]
        .iter()
        .all(|key| check_opt_array(map, key));
    let objects_ok = ["overlay", "configuration", "runtime"]
        .iter()
        .all(|key| check_opt_object(map, key));
    let strings_ok = ["state", "status"]
        .iter()
        .all(|key| check_opt_str(map, key));

    if !bools_ok || !numbers_ok || !arrays_ok || !objects_ok || !strings_ok {
        return Readiness::Retry;
    }
    if refreshing == Some(true) {
        return Readiness::Loading;
    }
    if installed == Some(false) || secret_configured == Some(false) {
        return Readiness::Action("登录豆包账户");
    }
    Readiness::Ready
}

fn classify_ime_manager(map: &Map<String, Value>) -> Readiness {
    const KEYS: &[&str] = &[
        "supported",
        "enabled",
        "available",
        "catalog",
        "items",
        "defaultTipString",
        "hotkeys",
        "winSpaceMapsToShift",
        "platform",
        "state",
        "status",
    ];
    let nested = match opt_object(map, &["snapshot"]) {
        Ok(value) => value,
        Err(()) => return Readiness::Retry,
    };
    let target = if let Some(inner) = nested {
        if inner.is_empty() && !has_any_non_null_key(map, KEYS) {
            return Readiness::Unchecked;
        }
        inner
    } else {
        map
    };

    if !has_any_non_null_key(target, KEYS) {
        return if nested.is_some() {
            empty_or_retry(target, &[KEYS])
        } else {
            empty_or_retry(target, &[KEYS, &["snapshot"]])
        };
    }

    let supported = match opt_bool(target, &["supported"]) {
        Ok(value) => value,
        Err(()) => return Readiness::Retry,
    };
    let state = match opt_str(target, &["state", "status"]) {
        Ok(value) => value,
        Err(()) => return Readiness::Retry,
    };
    let bools_ok = check_opt_bool(target, "winSpaceMapsToShift");
    let arrays_ok = ["enabled", "available", "catalog", "items"]
        .iter()
        .all(|key| check_opt_array(target, key));
    let strings_ok = ["defaultTipString", "platform"]
        .iter()
        .all(|key| check_opt_str(target, key));
    let hotkeys_ok = check_opt_object(target, "hotkeys");

    if !bools_ok || !arrays_ok || !strings_ok || !hotkeys_ok {
        return Readiness::Retry;
    }
    if supported == Some(false) || lower_eq_any(state, &["unsupported", "error", "failed"]) {
        return Readiness::Retry;
    }
    Readiness::Ready
}

fn classify_input_monitor(map: &Map<String, Value>) -> Readiness {
    const KEYS: &[&str] = &[
        "fatigue",
        "restTotalSeconds",
        "restRemainingSeconds",
        "captureRunning",
        "capturing",
        "captureEnabled",
        "paused",
        "remindersPaused",
        "serviceActive",
        "running",
        "isResting",
        "today",
        "stats",
        "daily",
        "summary",
        "settings",
        "config",
        "timeline",
        "hourly",
        "apps",
        "history",
        "days",
        "date",
        "day",
        "state",
        "status",
    ];
    if !has_any_non_null_key(map, KEYS) {
        return empty_or_retry(map, &[KEYS]);
    }

    let objects_ok = [
        "fatigue", "today", "stats", "daily", "summary", "settings", "config",
    ]
    .iter()
    .all(|key| check_opt_object(map, key));
    let arrays_ok = ["timeline", "hourly", "apps", "history", "days"]
        .iter()
        .all(|key| check_opt_array(map, key));
    let bools_ok = [
        "captureRunning",
        "capturing",
        "captureEnabled",
        "paused",
        "remindersPaused",
        "serviceActive",
        "running",
        "isResting",
    ]
    .iter()
    .all(|key| check_opt_bool(map, key));
    let numbers_ok = ["restTotalSeconds", "restRemainingSeconds"]
        .iter()
        .all(|key| check_opt_number(map, key));
    let state = match opt_str(map, &["state", "status"]) {
        Ok(value) => value,
        Err(()) => return Readiness::Retry,
    };
    let strings_ok = ["date", "day"].iter().all(|key| check_opt_str(map, key));

    if !objects_ok || !arrays_ok || !bools_ok || !numbers_ok || !strings_ok {
        return Readiness::Retry;
    }
    if lower_eq_any(state, &["error", "failed"]) {
        return Readiness::Retry;
    }
    Readiness::Ready
}

fn classify_local_lag_cleaner(map: &Map<String, Value>) -> Readiness {
    const KEYS: &[&str] = &[
        "snapshot",
        "report",
        "jsonReportPath",
        "markdownReportPath",
        "historyJsonPath",
        "findings",
        "capturedAt",
        "summary",
    ];
    if !has_any_non_null_key(map, KEYS) {
        return empty_or_retry(map, &[KEYS]);
    }

    let snapshot = match opt_object(map, &["snapshot", "report"]) {
        Ok(value) => value,
        Err(()) => return Readiness::Retry,
    };
    let summary_ok = check_opt_object(map, "summary");
    let json_path = match opt_str(map, &["jsonReportPath"]) {
        Ok(value) => value,
        Err(()) => return Readiness::Retry,
    };
    let strings_ok = ["markdownReportPath", "historyJsonPath", "capturedAt"]
        .iter()
        .all(|key| check_opt_str(map, key));
    let findings_ok = check_opt_array(map, "findings");

    if !summary_ok || !strings_ok || !findings_ok {
        return Readiness::Retry;
    }
    if snapshot.is_some_and(Map::is_empty) && !is_non_empty_str(json_path) {
        return Readiness::Unchecked;
    }
    Readiness::Ready
}

fn classify_nssm_manager(map: &Map<String, Value>) -> Readiness {
    const LIST_KEYS: &[&str] = &["data", "services", "items"];
    const META_KEYS: &[&str] = &["elevated", "platform", "version"];
    let elevated_ok = check_opt_bool(map, "elevated");
    let strings_ok = ["platform", "version"]
        .iter()
        .all(|key| check_opt_str(map, key));
    if !elevated_ok || !strings_ok {
        return Readiness::Retry;
    }
    if !has_any_non_null_key(map, LIST_KEYS) {
        return empty_or_retry(map, &[LIST_KEYS, META_KEYS]);
    }

    let list_ok = LIST_KEYS.iter().all(|key| match map.get(*key) {
        None | Some(Value::Null) => true,
        Some(Value::Array(items)) => items.iter().all(Value::is_object),
        Some(_) => false,
    });

    if !list_ok {
        return Readiness::Retry;
    }
    Readiness::Ready
}

fn classify_audio_relay(map: &Map<String, Value>) -> Readiness {
    const KEYS: &[&str] = &[
        "platform",
        "installed",
        "running",
        "processIds",
        "version",
        "executablePath",
        "downloadsUrl",
        "sendAudioGuideUrl",
        "microphoneGuideUrl",
        "launched",
    ];
    if !has_any_non_null_key(map, KEYS) {
        return empty_or_retry(map, &[KEYS]);
    }

    let platform = match opt_str(map, &["platform"]) {
        Ok(value) => value,
        Err(()) => return Readiness::Retry,
    };
    let installed = match opt_bool(map, &["installed"]) {
        Ok(value) => value,
        Err(()) => return Readiness::Retry,
    };
    let bools_ok = ["running", "launched"]
        .iter()
        .all(|key| check_opt_bool(map, key));
    let pids_ok = check_opt_array(map, "processIds");
    let strings_ok = [
        "version",
        "executablePath",
        "downloadsUrl",
        "sendAudioGuideUrl",
        "microphoneGuideUrl",
    ]
    .iter()
    .all(|key| check_opt_str(map, key));

    if !bools_ok || !pids_ok || !strings_ok {
        return Readiness::Retry;
    }
    if lower_eq_any(platform, &["unsupported"]) {
        return Readiness::Retry;
    }
    if installed == Some(false) {
        return Readiness::Action("连接音频设备");
    }
    Readiness::Ready
}

fn classify_xbrd(map: &Map<String, Value>) -> Readiness {
    const KEYS: &[&str] = &[
        "sources",
        "items",
        "tasks",
        "todos",
        "rows",
        "device",
        "settings",
        "config",
        "notes",
        "plan",
        "status",
        "panelUrl",
        "url",
        "baseUrl",
        "endpoint",
        "routerUrl",
        "lastError",
        "error",
        "connected",
        "online",
        "configured",
        "serviceActive",
        "running",
        "active",
    ];
    if !has_any_non_null_key(map, KEYS) {
        return empty_or_retry(map, &[KEYS]);
    }

    let configured = match opt_bool(map, &["configured"]) {
        Ok(value) => value,
        Err(()) => return Readiness::Retry,
    };
    let connected = match opt_bool(map, &["connected", "online"]) {
        Ok(value) => value,
        Err(()) => return Readiness::Retry,
    };
    let error = match opt_str(map, &["lastError", "error"]) {
        Ok(value) => value,
        Err(()) => return Readiness::Retry,
    };
    let arrays_ok = ["sources", "items", "tasks", "todos", "rows"]
        .iter()
        .all(|key| check_opt_array(map, key));
    let objects_ok = ["device", "settings", "config"]
        .iter()
        .all(|key| check_opt_object(map, key));
    let flex_ok = check_opt_object_or_array(map, "notes")
        && check_opt_object_or_array(map, "plan")
        && check_opt_string_or_object(map, "status");
    let strings_ok = ["panelUrl", "url", "baseUrl", "endpoint", "routerUrl"]
        .iter()
        .all(|key| check_opt_str(map, key));
    let bools_ok = ["serviceActive", "running", "active"]
        .iter()
        .all(|key| check_opt_bool(map, key));

    if !arrays_ok || !objects_ok || !flex_ok || !strings_ok || !bools_ok {
        return Readiness::Retry;
    }
    if configured == Some(false) {
        return Readiness::Action("先配置 XBRD 设备");
    }
    if is_non_empty_str(error) || connected == Some(false) {
        return Readiness::Retry;
    }
    Readiness::Ready
}

fn has_payload_keys(map: &Map<String, Value>) -> bool {
    map.keys().any(|key| !ENVELOPE_KEYS.contains(&key.as_str()))
}

fn has_any_non_null_key(map: &Map<String, Value>, keys: &[&str]) -> bool {
    keys.iter()
        .any(|key| map.get(*key).is_some_and(|v| !v.is_null()))
}

fn empty_or_retry(map: &Map<String, Value>, known_groups: &[&[&str]]) -> Readiness {
    let only_known = map.keys().all(|key| {
        ENVELOPE_KEYS.contains(&key.as_str())
            || known_groups
                .iter()
                .any(|group| group.contains(&key.as_str()))
    });
    if only_known {
        Readiness::Unchecked
    } else {
        Readiness::Retry
    }
}

fn has_non_empty_host_source(value: Option<&Value>) -> bool {
    match value {
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::String(text)) => !text.trim().is_empty(),
        _ => false,
    }
}

fn opt_bool(map: &Map<String, Value>, keys: &[&str]) -> Result<Option<bool>, ()> {
    let mut found = None;
    for key in keys {
        if let Some(value) = map.get(*key)
            && !value.is_null()
        {
            let b = value.as_bool().ok_or(())?;
            if found.is_none() {
                found = Some(b);
            }
        }
    }
    Ok(found)
}

fn opt_str<'a>(map: &'a Map<String, Value>, keys: &[&str]) -> Result<Option<&'a str>, ()> {
    let mut found = None;
    for key in keys {
        if let Some(value) = map.get(*key)
            && !value.is_null()
        {
            let s = value.as_str().ok_or(())?;
            if found.is_none() {
                found = Some(s);
            }
        }
    }
    Ok(found)
}

fn opt_array<'a>(map: &'a Map<String, Value>, keys: &[&str]) -> Result<Option<&'a Vec<Value>>, ()> {
    let mut found = None;
    for key in keys {
        if let Some(value) = map.get(*key)
            && !value.is_null()
        {
            let arr = value.as_array().ok_or(())?;
            if found.is_none() {
                found = Some(arr);
            }
        }
    }
    Ok(found)
}

fn opt_object<'a>(
    map: &'a Map<String, Value>,
    keys: &[&str],
) -> Result<Option<&'a Map<String, Value>>, ()> {
    let mut found = None;
    for key in keys {
        if let Some(value) = map.get(*key)
            && !value.is_null()
        {
            let obj = value.as_object().ok_or(())?;
            if found.is_none() {
                found = Some(obj);
            }
        }
    }
    Ok(found)
}

fn check_opt_bool(map: &Map<String, Value>, key: &str) -> bool {
    map.get(key).is_none_or(|v| v.is_null() || v.is_boolean())
}

fn check_opt_str(map: &Map<String, Value>, key: &str) -> bool {
    map.get(key).is_none_or(|v| v.is_null() || v.is_string())
}

fn check_opt_array(map: &Map<String, Value>, key: &str) -> bool {
    map.get(key).is_none_or(|v| v.is_null() || v.is_array())
}

fn check_opt_object(map: &Map<String, Value>, key: &str) -> bool {
    map.get(key).is_none_or(|v| v.is_null() || v.is_object())
}

fn check_opt_number(map: &Map<String, Value>, key: &str) -> bool {
    map.get(key).is_none_or(|v| v.is_null() || v.is_number())
}

fn check_opt_string_or_array(map: &Map<String, Value>, key: &str) -> bool {
    map.get(key)
        .is_none_or(|v| v.is_null() || v.is_string() || v.is_array())
}

fn check_opt_string_or_object(map: &Map<String, Value>, key: &str) -> bool {
    map.get(key)
        .is_none_or(|v| v.is_null() || v.is_string() || v.is_object())
}

fn check_opt_object_or_array(map: &Map<String, Value>, key: &str) -> bool {
    map.get(key)
        .is_none_or(|v| v.is_null() || v.is_object() || v.is_array())
}

fn check_opt_id(map: &Map<String, Value>, keys: &[&str]) -> bool {
    keys.iter().all(|key| match map.get(*key) {
        None | Some(Value::Null) | Some(Value::String(_)) => true,
        Some(Value::Number(n)) => n.as_u64().is_some(),
        Some(_) => false,
    })
}

fn check_opt_u64_or_str(map: &Map<String, Value>, keys: &[&str]) -> bool {
    keys.iter().all(|key| match map.get(*key) {
        None | Some(Value::Null) => true,
        Some(Value::Number(n)) => n.as_u64().is_some(),
        Some(Value::String(s)) => s.trim().parse::<u64>().is_ok(),
        Some(_) => false,
    })
}

fn is_non_empty_str(value: Option<&str>) -> bool {
    value.is_some_and(|s| !s.trim().is_empty())
}

fn lower_eq_any(value: Option<&str>, candidates: &[&str]) -> bool {
    value.is_some_and(|s| {
        let trimmed = s.trim();
        candidates
            .iter()
            .any(|candidate| trimmed.eq_ignore_ascii_case(candidate))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const JARGON: &[&str] = &[
        "broker",
        "uac",
        "elevated",
        "admin",
        "管理员",
        "组件",
        "模块",
        "服务单元",
        "进程",
        "namedpipe",
        "ipc",
        "grpc",
        "sidecar",
        "dll",
        "systemd",
        "launchd",
        "tailnet",
        "runtime",
        "daemon",
        "守护",
        "宿主",
    ];

    fn assert_plain_action(readiness: Readiness) -> &'static str {
        match readiness {
            Readiness::Action(label) => {
                assert!(!label.trim().is_empty(), "empty action label");
                let lower = label.to_ascii_lowercase();
                for word in JARGON {
                    assert!(
                        !lower.contains(word),
                        "action label {label:?} leaked jargon {word:?}"
                    );
                }
                label
            }
            other => panic!("expected Action, got {other:?}"),
        }
    }

    #[test]
    fn first_read_actual_outcomes_drive_readiness() {
        // Unchecked / empty envelopes (never count unopened catalog entries as ready).
        for id in [
            "ddns",
            "adb-forwarder",
            "file-transfer",
            "remote-commands",
            "remote-notifications",
            "remote-tool-gateway",
            "screenease",
            "screenshot",
            "paste-image",
            "smartbird-thermostat",
            "doubao-agent",
            "ime-manager",
            "input-monitor",
            "local-lag-cleaner",
            "nssm-manager",
            "audio-relay",
            "xbrd",
            "custom.example",
            "unknown-tool",
        ] {
            assert_eq!(
                classify(id, &Value::Null),
                Readiness::Unchecked,
                "{id} null"
            );
            assert_eq!(classify(id, &json!({})), Readiness::Unchecked, "{id} empty");
            assert_eq!(
                classify(id, &json!({"_busy": false, "_error": "", "_route": "main"})),
                Readiness::Unchecked,
                "{id} envelope-only"
            );
            assert_eq!(
                classify(id, &json!({"_busy": true, "_error": "stale"})),
                Readiness::Loading,
                "{id} busy"
            );
            assert_eq!(
                classify(id, &json!({"_busy": false, "_error": "read failed"})),
                Readiness::Retry,
                "{id} error"
            );
            assert_eq!(
                classify(id, &json!({"_busy": "yes"})),
                Readiness::Retry,
                "{id} malformed _busy"
            );
            assert_eq!(
                classify(id, &json!({"_error": 500})),
                Readiness::Retry,
                "{id} malformed _error"
            );
            assert_eq!(
                classify(id, &json!("not-json")),
                Readiness::Retry,
                "{id} string"
            );
            assert_eq!(
                classify(id, &json!({"summary": "non-json fallback"})),
                match id {
                    "unknown-tool" | "custom.example" => Readiness::Unchecked,
                    _ => Readiness::Retry,
                },
                "{id} summary fallback"
            );
        }

        // Unknown tools with arbitrary objects must not be reported as Ready.
        assert_eq!(
            classify("custom.example", &json!({"state": "ready", "ok": true})),
            Readiness::Unchecked
        );
        // Whitespace-only _error is not a failure.
        assert_eq!(
            classify(
                "ddns",
                &json!({"schemaVersion": 1, "updated": false, "_error": "   "})
            ),
            Readiness::Ready
        );
        // Busy takes precedence over an unconfigured payload while a refresh runs.
        assert_eq!(
            classify("ddns", &json!({"_busy": true, "configured": false})),
            Readiness::Loading
        );

        // 1. ddns (ddns.status)
        assert_plain_action(classify(
            "ddns",
            &json!({
                "schemaVersion": 1,
                "provider": "tencent-dnspod",
                "configured": false,
                "checkedAt": null,
                "wanIp": null,
                "domainIp": null,
                "updated": false,
                "message": "ddns-config.json was not found."
            }),
        ));
        assert_eq!(
            classify(
                "ddns",
                &json!({
                    "schemaVersion": 1,
                    "checkedAt": null,
                    "wanIp": null,
                    "domainIp": null,
                    "updated": false,
                    "message": "No update has run yet."
                })
            ),
            Readiness::Ready
        );
        assert_eq!(
            classify(
                "ddns",
                &json!({
                    "schemaVersion": 1,
                    "provider": "tencent-dnspod",
                    "checkedAt": "2026-12-26 12:00:00",
                    "checkedAtUtc": "2026-12-26T04:00:00Z",
                    "wanIp": "203.0.113.10",
                    "domainIp": "203.0.113.10",
                    "record": "dorm.example.com",
                    "recordId": "123456",
                    "updated": false,
                    "message": "IP dont need UPDATE..."
                })
            ),
            Readiness::Ready
        );
        assert_plain_action(classify("ddns", &json!({"status": {"configured": false}})));
        assert_eq!(
            classify("ddns", &json!({"configured": "false"})),
            Readiness::Retry
        );

        // 2. adb-forwarder (adb-forwarder.state)
        assert_eq!(
            classify(
                "adb-forwarder",
                &json!({
                    "adbAvailable": true,
                    "adbVersion": "Android Debug Bridge version 1.0.41",
                    "portProxyAvailable": false,
                    "running": false,
                    "serviceActive": false,
                    "devices": [],
                    "rules": [],
                    "mappings": [],
                    "warnings": []
                })
            ),
            Readiness::Ready
        );
        assert_plain_action(classify(
            "adb-forwarder",
            &json!({"adbAvailable": false, "devices": []}),
        ));
        assert_eq!(
            classify("adb-forwarder", &json!({"devices": "invalid"})),
            Readiness::Retry
        );

        // 3. file-transfer (file-transfer.inspect)
        assert_plain_action(classify(
            "file-transfer",
            &json!({
                "settings": {"deviceId": "pc-fixture", "receiveDirectory": "tmp", "peers": []},
                "addresses": [],
                "receiving": false,
                "tailnetListener": false,
                "openListRunning": false,
                "busy": false,
                "batchResult": null,
                "progress": null,
                "history": [],
                "localDeviceId": "pc-fixture",
                "localName": "FIXTURE-PC",
                "peers": [],
                "cloud": {},
                "assistantRelay": {},
                "inbox": {}
            }),
        ));
        assert_eq!(
            classify(
                "file-transfer",
                &json!({
                    "receiving": false,
                    "tailnetListener": false,
                    "openListRunning": false,
                    "busy": true,
                    "peers": [{"deviceId": "phone-1"}],
                    "history": []
                })
            ),
            Readiness::Ready
        );
        assert_eq!(
            classify(
                "file-transfer",
                &json!({"peers": [], "history": [{"id": "1"}]})
            ),
            Readiness::Ready
        );
        assert_eq!(
            classify("file-transfer", &json!({"peers": "none"})),
            Readiness::Retry
        );

        // 4. remote-commands (remote-commands.workspace.load)
        assert_plain_action(classify(
            "remote-commands",
            &json!({"commands": [], "hosts": [], "history": [], "commandsError": ""}),
        ));
        assert_eq!(
            classify(
                "remote-commands",
                &json!({
                    "commands": [{"id": "echo", "label": "Echo"}],
                    "hosts": [],
                    "backgroundAvailable": false,
                    "transportAvailable": false
                })
            ),
            Readiness::Ready
        );
        assert_eq!(
            classify(
                "remote-commands",
                &json!({"commands": [], "commandsError": "invalid yaml"})
            ),
            Readiness::Retry
        );
        assert_eq!(
            classify("remote-commands", &json!({"commands": "bad"})),
            Readiness::Retry
        );

        // 5. remote-notifications (remote-notifications.state)
        assert_eq!(
            classify(
                "remote-notifications",
                &json!({
                    "connectionState": "idle",
                    "configured": true,
                    "keyConfigured": true,
                    "serviceActive": false,
                    "backgroundActive": false,
                    "polling": false,
                    "messages": [],
                    "labels": [],
                    "lastError": ""
                })
            ),
            Readiness::Ready
        );
        assert_plain_action(classify(
            "remote-notifications",
            &json!({"connectionState": "idle", "configured": false, "messages": []}),
        ));
        assert_plain_action(classify(
            "remote-notifications",
            &json!({"endpoint": {"found": false}, "legacyHistory": []}),
        ));
        assert_plain_action(classify(
            "remote-notifications",
            &json!({"connectionState": "idle", "keyConfigured": false, "lastError": "missing key"}),
        ));
        assert_plain_action(classify(
            "remote-notifications",
            &json!({"connectionState": "auth", "lastError": "HTTP 401"}),
        ));
        assert_eq!(
            classify(
                "remote-notifications",
                &json!({"connectionState": "starting", "serviceActive": false})
            ),
            Readiness::Loading
        );
        assert_eq!(
            classify(
                "remote-notifications",
                &json!({"connectionState": "error", "lastError": "network timeout"})
            ),
            Readiness::Retry
        );

        // 6. remote-tool-gateway (remote-tool-gateway.inspect)
        assert_plain_action(classify(
            "remote-tool-gateway",
            &json!({
                "device": {"name": "FIXTURE-PC", "platform": "windows"},
                "listener": {
                    "enabled": false,
                    "running": false,
                    "address": "",
                    "port": 0,
                    "endpoint": "",
                    "message": "监听未开启",
                    "availableAddresses": []
                },
                "grants": [],
                "pending": [],
                "invocations": [],
                "audit": [],
                "defaultPort": 49541,
                "catalog": {"tools": [], "commands": []},
                "hostReachable": true,
                "settings": {"listenAddress": "", "port": 49541, "listenerEnabled": false},
                "listenerError": ""
            }),
        ));
        assert_eq!(
            classify(
                "remote-tool-gateway",
                &json!({
                    "listener": {"enabled": false, "running": false},
                    "grants": [{"grantId": "g1", "deviceName": "Phone"}],
                    "hostReachable": true,
                    "listenerError": ""
                })
            ),
            Readiness::Ready
        );
        assert_eq!(
            classify(
                "remote-tool-gateway",
                &json!({"grants": [{"grantId": "g1"}], "listenerError": "port busy"})
            ),
            Readiness::Retry
        );
        assert_eq!(
            classify("remote-tool-gateway", &json!({"hostReachable": false})),
            Readiness::Retry
        );
        assert_eq!(
            classify("remote-tool-gateway", &json!({"listener": "disabled"})),
            Readiness::Retry
        );

        // 7. screenease (screenease.status.summary)
        assert_eq!(
            classify(
                "screenease",
                &json!({
                    "effect": {"enabled": false, "profileId": "long-read"},
                    "profiles": [{"id": "long-read", "brightness": 85, "colorTemperature": 5000}],
                    "displays": [],
                    "nativeWriter": {"supported": false, "available": false, "state": "unsupported"},
                    "schedule": {"useNightValues": false, "useSchedule": false},
                    "reminder": {"enabled": false}
                })
            ),
            Readiness::Ready
        );
        assert_eq!(
            classify("screenease", &json!({"profiles": "bad"})),
            Readiness::Retry
        );

        // 8. screenshot (screenshot.status)
        assert_eq!(
            classify(
                "screenshot",
                &json!({
                    "captureRunning": false,
                    "serviceActive": false,
                    "settings": {"active": false},
                    "history": []
                })
            ),
            Readiness::Ready
        );
        assert_plain_action(classify(
            "screenshot",
            &json!({"permissionGranted": false, "captureRunning": false}),
        ));
        assert_eq!(
            classify("screenshot", &json!({"captureRunning": "false"})),
            Readiness::Retry
        );

        // 9. paste-image (paste-image.inspect)
        assert_eq!(
            classify(
                "paste-image",
                &json!({
                    "State": "running",
                    "Summary": "Ready to upload clipboard images.",
                    "remoteHost": "example-host",
                    "remoteDirectory": "/tmp",
                    "uploadTimeoutSeconds": 30,
                    "afterUploadShortcut": "Ctrl+Shift+V",
                    "keyboardShortcutAvailable": false,
                    "checks": [
                        {"Id": "openssh.ssh", "Label": "OpenSSH ssh", "Ok": true, "Message": "Available."},
                        {"Id": "clipboard.native", "Label": "Native clipboard", "Ok": true, "Message": "Available."},
                        {"Id": "destination.valid", "Label": "Remote destination", "Ok": true, "Message": "example-host:/tmp"}
                    ]
                })
            ),
            Readiness::Ready
        );
        assert_plain_action(classify(
            "paste-image",
            &json!({
                "state": "degraded",
                "remoteHost": "",
                "remoteDirectory": "/tmp",
                "checks": [{"id": "destination.valid", "ok": false, "message": "missing host"}]
            }),
        ));
        assert_eq!(
            classify(
                "paste-image",
                &json!({
                    "state": "degraded",
                    "remoteHost": "example-host",
                    "checks": [{"id": "openssh.ssh", "ok": false, "message": "missing"}]
                })
            ),
            Readiness::Retry
        );

        // 10. smartbird-thermostat (smartbird-thermostat.snapshot.get)
        assert_eq!(
            classify(
                "smartbird-thermostat",
                &json!({
                    "enabled": false,
                    "mode": "dewpoint_protection",
                    "last_key": 0,
                    "last_decision": {
                        "surface_c": 29.3,
                        "dew_point_c": 27.1,
                        "off_threshold_c": 32.1,
                        "on_threshold_c": 36.1
                    },
                    "switch": {"desired_key": 0, "reported_key": 0, "client_count": 1},
                    "service": {"uptime_sec": 110551},
                    "serviceActive": false
                })
            ),
            Readiness::Ready
        );
        assert_plain_action(classify(
            "smartbird-thermostat",
            &json!({"configured": false, "isOnline": false}),
        ));
        assert_plain_action(classify(
            "smartbird-thermostat",
            &json!({"baseUrl": "", "isOnline": false}),
        ));
        assert_plain_action(classify("smartbird-thermostat", &json!({"devices": []})));
        assert_eq!(
            classify(
                "smartbird-thermostat",
                &json!({"isOnline": false, "errorCode": "ServiceUnavailable"})
            ),
            Readiness::Retry
        );

        // 11. doubao-agent (doubao-agent.snapshot.local)
        assert_eq!(
            classify(
                "doubao-agent",
                &json!({
                    "runtimeInstalled": true,
                    "secretConfigured": true,
                    "allServicesOnline": false,
                    "onlineServiceCount": 0,
                    "serviceActive": false,
                    "services": [],
                    "models": [],
                    "overlay": {"isRunning": false}
                })
            ),
            Readiness::Ready
        );
        assert_plain_action(classify(
            "doubao-agent",
            &json!({"runtimeInstalled": true, "secretConfigured": false}),
        ));
        assert_plain_action(classify(
            "doubao-agent",
            &json!({"runtimeInstalled": false, "secretConfigured": false}),
        ));
        assert_eq!(
            classify(
                "doubao-agent",
                &json!({"isRefreshing": true, "runtimeInstalled": true})
            ),
            Readiness::Loading
        );

        // 12. ime-manager (ime-manager.snapshot)
        assert_eq!(
            classify(
                "ime-manager",
                &json!({
                    "snapshot": {
                        "supported": true,
                        "enabled": ["0804:00000804"],
                        "available": [],
                        "defaultTipString": "0804:00000804",
                        "winSpaceMapsToShift": false
                    }
                })
            ),
            Readiness::Ready
        );
        assert_eq!(
            classify("ime-manager", &json!({"snapshot": {}})),
            Readiness::Unchecked
        );
        assert_eq!(
            classify("ime-manager", &json!({"snapshot": {"supported": false}})),
            Readiness::Retry
        );

        // 13. input-monitor (input-monitor.snapshot)
        assert_eq!(
            classify(
                "input-monitor",
                &json!({
                    "captureRunning": false,
                    "serviceActive": false,
                    "paused": true,
                    "remindersPaused": true,
                    "fatigue": {"isResting": false},
                    "restTotalSeconds": 60,
                    "restRemainingSeconds": 0,
                    "stats": {}
                })
            ),
            Readiness::Ready
        );

        // 14. local-lag-cleaner (local-lag-cleaner.report.last)
        assert_eq!(
            classify("local-lag-cleaner", &json!({"snapshot": null})),
            Readiness::Unchecked
        );
        assert_eq!(
            classify("local-lag-cleaner", &json!({"snapshot": {}})),
            Readiness::Unchecked
        );
        assert_eq!(
            classify(
                "local-lag-cleaner",
                &json!({
                    "snapshot": {"capturedAt": "2026-12-26T00:00:00Z", "findings": []},
                    "jsonReportPath": "fixture/latest.json",
                    "markdownReportPath": ""
                })
            ),
            Readiness::Ready
        );

        // 15. nssm-manager (nssm-manager.list)
        assert_eq!(classify("nssm-manager", &json!([])), Readiness::Ready);
        assert_eq!(
            classify(
                "nssm-manager",
                &json!({"data": [], "_command": "nssm-manager.list"})
            ),
            Readiness::Ready
        );
        assert_eq!(
            classify(
                "nssm-manager",
                &json!({"data": [{"name": "svc-a", "state": "Stopped", "startupType": "Manual"}]})
            ),
            Readiness::Ready
        );
        assert_eq!(
            classify("nssm-manager", &json!({"data": [1, 2, 3]})),
            Readiness::Retry
        );

        // 16. audio-relay (audio-relay.snapshot)
        assert_eq!(
            classify(
                "audio-relay",
                &json!({
                    "platform": "windows",
                    "installed": true,
                    "running": false,
                    "processIds": [],
                    "version": "0.27.5"
                })
            ),
            Readiness::Ready
        );
        assert_plain_action(classify(
            "audio-relay",
            &json!({"platform": "windows", "installed": false, "running": false}),
        ));
        assert_eq!(
            classify("audio-relay", &json!({"platform": "unsupported"})),
            Readiness::Retry
        );

        // 17. xbrd (xbrd.snapshot)
        assert_eq!(
            classify(
                "xbrd",
                &json!({"sources": [{"id": "s1"}], "serviceActive": false, "running": false})
            ),
            Readiness::Ready
        );
        assert_plain_action(classify("xbrd", &json!({"configured": false})));
        assert_eq!(
            classify("xbrd", &json!({"connected": false})),
            Readiness::Retry
        );
        assert_eq!(
            classify("xbrd", &json!({"lastError": "unreachable"})),
            Readiness::Retry
        );
    }

    #[test]
    fn readiness_traits_and_malformed_nested_fields() {
        let state: Readiness = Readiness::Unchecked;
        let copied = state;
        assert_eq!(state, copied);
        assert!(format!("{copied:?}").contains("Unchecked"));

        assert_eq!(
            classify("ddns", &json!({"status": "not-an-object"})),
            Readiness::Retry
        );
        assert_eq!(
            classify("ddns", &json!({"schemaVersion": "bad"})),
            Readiness::Retry
        );
        assert_eq!(
            classify("ddns", &json!({"wan_ip": "203.0.113.10", "updated": false})),
            Readiness::Ready
        );
        assert_eq!(classify("ddns", &json!({"recordId": -1})), Readiness::Retry);
        assert_eq!(
            classify("file-transfer", &json!({"settings": {"peers": "bad"}})),
            Readiness::Retry
        );
        assert_eq!(
            classify(
                "remote-tool-gateway",
                &json!({"listener": {"port": "not-a-port"}, "grants": [{"grantId": "g1"}]})
            ),
            Readiness::Retry
        );
        assert_eq!(
            classify(
                "paste-image",
                &json!({"remoteHost": "example-host", "checks": [{"id": "x", "ok": "yes"}]})
            ),
            Readiness::Retry
        );
        assert_eq!(
            classify(
                "smartbird-thermostat",
                &json!({"switch": {"client_count": "one"}})
            ),
            Readiness::Retry
        );
        assert_eq!(
            classify("ime-manager", &json!({"snapshot": []})),
            Readiness::Retry
        );
        assert_eq!(
            classify("local-lag-cleaner", &json!({"snapshot": "bad"})),
            Readiness::Retry
        );
        assert_eq!(
            classify("nssm-manager", &json!(["not-an-object"])),
            Readiness::Retry
        );
        assert_eq!(
            classify(
                "remote-notifications",
                &json!({"endpoint": {"found": "nope"}})
            ),
            Readiness::Retry
        );
        assert_eq!(
            classify("ddns", &json!({"unexpected": true})),
            Readiness::Retry
        );
        assert_eq!(
            classify("ime-manager", &json!({"snapshot": null})),
            Readiness::Unchecked
        );
        assert_eq!(
            classify("paste-image", &json!({"summary": null})),
            Readiness::Unchecked
        );
        assert_eq!(
            classify("nssm-manager", &json!({"elevated": "nope"})),
            Readiness::Retry
        );
        assert_eq!(
            classify(
                "ddns",
                &json!({"_busy": null, "_error": null, "configured": null})
            ),
            Readiness::Unchecked
        );
    }
}
