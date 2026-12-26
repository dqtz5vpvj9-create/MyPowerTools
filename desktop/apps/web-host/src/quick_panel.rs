//! Quick web panel defaults (`WebSurfaceDefaults.cs` parity) and
//! native external URL fallback policy (restricted strictly to quick panels).

use serde_json::{Map, Value, json};
use url::Url;

use crate::error::HostError;
use crate::policy::{OriginPolicy, SurfaceKind, is_supported_tool_id, parse_http_url};

pub const SCHEMA_VERSION: &str = "1.0";
pub const TOOL_TYPE: &str = "web-surface";
pub const ICON: &str = "tool.external";
pub const CATEGORY: &str = "Custom panels";
pub const AVAILABILITY: &str = "available";
pub const PRIMARY_ROUTE_ID: &str = "main";
pub const ROUTE_TITLE: &str = "Overview";
pub const SURFACE_KIND_WIRE: &str = "web";
pub const SURFACE_OPEN_EXTERNAL: bool = true;
pub const HOME_CARD_PRIMARY_ACTION_LABEL: &str = "Open";
pub const HOME_CARD_ORDER: i64 = 500;

/// Derives a schema-valid toolId from a panel file name stem (`"My Panel"` -> `"custom.my-panel"`).
pub fn derive_tool_id_from_file_name(stem: &str) -> String {
    let mut sanitized = String::with_capacity(stem.len());
    let mut last_dash = false;
    for ch in stem.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() {
            sanitized.push(lower);
            last_dash = false;
        } else if !last_dash && !sanitized.is_empty() {
            sanitized.push('-');
            last_dash = true;
        }
    }
    while sanitized.ends_with('-') {
        sanitized.pop();
    }
    if sanitized.is_empty() {
        sanitized.push_str("panel");
    }
    format!("custom.{sanitized}")
}

/// Checks whether a parsed JSON value is a quick web panel candidate (has `"url"`, no `"routes"`).
pub fn is_quick_panel_candidate(raw: &Value) -> bool {
    let Some(obj) = raw.as_object() else {
        return false;
    };
    if obj.contains_key("routes") {
        return false;
    }
    obj.get("url")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
}

/// Normalizes a quick-panel JSON document into a full `web-surface` manifest object.
///
/// User-supplied fields win: nested objects merge deeply, arrays and scalars replace defaults,
/// and the `"url"` shortcut is consumed into `routes[0].surface.source`.
pub fn normalize_quick_panel(
    raw: &Value,
    file_name_stem: &str,
    source_description: &str,
) -> Result<Value, HostError> {
    let obj = raw.as_object().ok_or_else(|| {
        HostError::policy_violation(format!(
            "Quick web panel '{source_description}' must be a JSON object."
        ))
    })?;
    let url_str = obj
        .get("url")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            HostError::policy_violation(format!(
                "Quick web panel '{source_description}' is missing its \"url\"."
            ))
        })?;
    parse_http_url(url_str).map_err(|_| {
        HostError::policy_violation(format!(
            "Quick web panel '{source_description}' must declare an absolute http(s) \"url\" without credentials."
        ))
    })?;

    let explicit_tool_id = obj.get("toolId").and_then(Value::as_str);
    let tool_id = match explicit_tool_id {
        Some(id) if !id.trim().is_empty() => id.to_owned(),
        _ => derive_tool_id_from_file_name(file_name_stem),
    };
    let starts_valid = tool_id
        .bytes()
        .next()
        .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
    if !starts_valid
        || !is_supported_tool_id(&tool_id)
        || tool_id.chars().any(|c| c.is_ascii_uppercase() || c == '_')
    {
        return Err(HostError::policy_violation(format!(
            "Quick web panel '{source_description}' has an invalid toolId '{tool_id}'."
        )));
    }

    let title = obj
        .get("title")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| humanize(file_name_stem));

    let defaults = json!({
        "schemaVersion": SCHEMA_VERSION,
        "toolId": tool_id,
        "title": title,
        "description": format!("Quick panel for {url_str}"),
        "icon": ICON,
        "category": CATEGORY,
        "type": TOOL_TYPE,
        "availability": AVAILABILITY,
        "primaryRouteId": PRIMARY_ROUTE_ID,
        "routes": [
            {
                "routeId": PRIMARY_ROUTE_ID,
                "surfaceId": format!("{tool_id}.{PRIMARY_ROUTE_ID}"),
                "title": ROUTE_TITLE,
                "surface": {
                    "kind": SURFACE_KIND_WIRE,
                    "source": url_str,
                    "openExternal": SURFACE_OPEN_EXTERNAL,
                    "allowedOrigins": []
                }
            }
        ],
        "homeCard": {
            "summary": format!("Open {title}"),
            "primaryActionLabel": HOME_CARD_PRIMARY_ACTION_LABEL,
            "order": HOME_CARD_ORDER
        },
        "development": {
            "loose": true
        }
    });

    let mut overrides = obj.clone();
    overrides.remove("url");
    Ok(Value::Object(deep_merge(
        defaults.as_object().unwrap().clone(),
        overrides,
    )))
}

fn deep_merge(mut base: Map<String, Value>, overrides: Map<String, Value>) -> Map<String, Value> {
    for (key, value) in overrides {
        match (base.get_mut(&key), value) {
            (Some(Value::Object(existing)), Value::Object(patch)) => {
                let merged = deep_merge(std::mem::take(existing), patch);
                *existing = merged;
            }
            (_, replacement) => {
                base.insert(key, replacement);
            }
        }
    }
    base
}

fn humanize(stem: &str) -> String {
    let words: Vec<String> = stem
        .split(['-', '_', '.', ' '])
        .filter(|w| !w.is_empty())
        .map(|word| {
            let mut chars = word.chars();
            match chars.next() {
                Some(first) => {
                    let mut s = String::new();
                    s.push(first.to_ascii_uppercase());
                    s.push_str(chars.as_str());
                    s
                }
                None => String::new(),
            }
        })
        .collect();
    if words.is_empty() {
        "Panel".to_owned()
    } else {
        words.join(" ")
    }
}

/// Enforces that native system-browser external URL fallback is restricted strictly
/// to quick web panels with `open_external == true` and credential-free HTTP(S) URLs.
pub struct ExternalFallbackPolicy;

impl ExternalFallbackPolicy {
    pub fn evaluate(
        surface_kind: SurfaceKind,
        open_external: bool,
        target: &Url,
    ) -> Result<Url, HostError> {
        match surface_kind {
            SurfaceKind::QuickPanel => {}
            SurfaceKind::ToolSurface => {
                return Err(HostError::external_fallback_denied(
                    "Native external URL fallback is allowed for quick panels only.",
                ));
            }
            SurfaceKind::CloudLogin => {
                return Err(HostError::external_fallback_denied(
                    "Cloud login sessions cannot fall back to an external browser.",
                ));
            }
        }
        if !open_external {
            return Err(HostError::external_fallback_denied(
                "External fallback is disabled for this quick panel.",
            ));
        }
        if !OriginPolicy::is_external_url_allowed(target) {
            return Err(HostError::external_fallback_denied(
                "External fallback requires an absolute http(s) URL without embedded credentials.",
            ));
        }
        Ok(target.clone())
    }
}

/// Injectable launcher for external HTTP(S) URLs (enables side-effect-free unit tests).
pub trait ExternalUrlLauncher: Send + Sync {
    fn open(&self, url: &Url) -> Result<(), HostError>;
}
