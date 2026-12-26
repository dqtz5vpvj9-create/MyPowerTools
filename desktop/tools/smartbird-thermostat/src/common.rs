//! Pure `std` + `serde_json` constants and validators shared by `backend` and `ui`.

pub const MODULE_ID: &str = "smartbird-thermostat";
pub const MODULE_VERSION: &str = "0.2.0";
pub const CANONICAL_BASE_URL: &str = "http://127.0.0.1:19002";
#[cfg_attr(not(all(test, feature = "ui")), allow(dead_code))]
pub const CANONICAL_DASHBOARD_PORT: u16 = 19002;
pub const CANONICAL_SCHEDULED_TASK_NAME: &str = "SmartBirdThermostat";
pub const ENERGY_TASK_NAME: &str = "EnergyServer";
pub const DEFAULT_ENERGY_SERVER_URL: &str = "http://127.0.0.1:18988";
pub const ENERGY_SERVER_PORT: u16 = 18988;
pub const DEFAULT_STATUS_PATH: &str = "/api/status";
pub const DEFAULT_EVENTS_PATH: &str = "/api/events";
pub const DEFAULT_ENERGY_STATUS_PATH: &str = "/api/energy/status";
pub const DEFAULT_ADB_PATH: &str = "adb";

/// Error code constants aligned with `MyPowerTools.Protocol.MptErrorCodes`.
#[cfg_attr(not(feature = "backend"), allow(dead_code))]
pub mod error_codes {
    pub const VALIDATION_FAILED: &str = "MPT_VALIDATION_FAILED";
    pub const NOT_FOUND: &str = "MPT_NOT_FOUND";
    pub const RUNTIME_UNAVAILABLE: &str = "MPT_RUNTIME_UNAVAILABLE";
    pub const COMMAND_CANCELLED: &str = "MPT_COMMAND_CANCELLED";
    pub const COMMAND_TIMEOUT: &str = "MPT_COMMAND_TIMEOUT";
}

/// Parses an absolute `http://127.0.0.1:<port>[/...]` URL without credentials.
///
/// Mirrors `SmartBirdThermostatToolService.IsSupportedDashboardOrigin`.
pub fn parse_supported_dashboard_port(raw: &str) -> Option<u16> {
    let trimmed = raw.trim();
    if trimmed.bytes().any(|b| b.is_ascii_control()) {
        return None;
    }
    let rest = trimmed
        .get(..7)
        .filter(|s| s.eq_ignore_ascii_case("http://"))
        .map(|_| &trimmed[7..])?;

    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.contains(['@', '\\']) || authority.bytes().any(|b| b.is_ascii_whitespace()) {
        return None;
    }

    let (host, port_str) = if let Some((h, p)) = authority.split_once(':') {
        if p.contains(':') {
            return None;
        }
        (h, p)
    } else {
        (authority, "80")
    };

    if host != "127.0.0.1" {
        return None;
    }
    if port_str.is_empty()
        || port_str.starts_with('0')
        || !port_str.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let port: u16 = port_str.parse().ok()?;
    Some(port)
}

/// Checks whether `raw` matches the strict canonical SmartBird dashboard origin
/// (`http://127.0.0.1:19002`, no credentials).
///
/// Mirrors `SmartBirdThermostatToolService.IsDashboardOrigin`.
#[cfg_attr(not(all(test, feature = "ui")), allow(dead_code))]
pub fn is_dashboard_origin(raw: &str) -> bool {
    parse_supported_dashboard_port(raw) == Some(CANONICAL_DASHBOARD_PORT)
}

/// Checks whether `raw` is a supported SmartBird dashboard URL while excluding
/// the sibling Energy Server port (`18988`).
pub fn is_supported_dashboard_url(raw: &str) -> bool {
    parse_supported_dashboard_port(raw).is_some_and(|port| port != ENERGY_SERVER_PORT)
}

pub fn normalize_dashboard_url(raw: &str) -> String {
    match parse_supported_dashboard_port(raw) {
        Some(port) if port != ENERGY_SERVER_PORT => format!("http://127.0.0.1:{port}/"),
        _ => format!("{CANONICAL_BASE_URL}/"),
    }
}

#[cfg_attr(not(feature = "backend"), allow(dead_code))]
pub fn has_same_dashboard_origin(allowed: &str, target: &str) -> bool {
    matches!(
        (
            parse_supported_dashboard_port(allowed),
            parse_supported_dashboard_port(target)
        ),
        (Some(a), Some(b)) if a == b
    )
}

/// Validates local Energy Server URLs (`http://127.0.0.1:<port>/` with no userinfo,
/// query string, fragment, or non-root path).
#[cfg_attr(not(feature = "ui"), allow(dead_code))]
pub fn is_valid_local_energy_url(raw: &str) -> bool {
    let trimmed = raw.trim();
    let Some(rest) = trimmed
        .get(..7)
        .filter(|s| s.eq_ignore_ascii_case("http://"))
        .map(|_| &trimmed[7..])
    else {
        return false;
    };
    if rest.contains(['?', '#']) {
        return false;
    }
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    if path != "/" || authority.contains('@') {
        return false;
    }
    let (host, port_str) = match authority.split_once(':') {
        Some((h, p)) if !p.contains(':') => (h, p),
        None => (authority, "80"),
        _ => return false,
    };
    host == "127.0.0.1" && port_str.parse::<u16>().is_ok_and(|p| p >= 1)
}

#[cfg_attr(not(feature = "ui"), allow(dead_code))]
pub fn mode_label(mode: &str) -> &'static str {
    match mode {
        "dewpoint_protection" => "露点保护",
        "experiment_unconditional" => "能耗实验",
        _ => "状态待确认",
    }
}

#[cfg_attr(not(feature = "ui"), allow(dead_code))]
pub fn cooling_label(enabled: Option<bool>) -> &'static str {
    match enabled {
        Some(true) => "制冷开启",
        Some(false) => "制冷关闭",
        None => "制冷状态待确认",
    }
}

#[cfg_attr(not(feature = "ui"), allow(dead_code))]
pub fn is_required_check(id: &str) -> bool {
    matches!(id, "smartbird.status" | "energy-server.status" | "adb.devices")
}
