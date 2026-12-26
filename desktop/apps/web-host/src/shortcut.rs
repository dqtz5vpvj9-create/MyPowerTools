//! Shortcut message decoding, configuration, and bridge script assembly.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::error::bound_message;
use crate::policy::OriginPolicy;
use crate::protocol::MAXIMUM_STATE_MESSAGE_LENGTH;
use crate::redact::redact_secrets;

pub const MAXIMUM_SHORTCUT_MESSAGE_LENGTH: usize = 4096;
pub const MAXIMUM_GESTURE_LENGTH: usize = 32;
pub const SHORTCUT_FORWARDING_JS: &str = include_str!("shortcut_forwarding.js");

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebShortcutBinding {
    pub gesture: String,
    pub allow_in_text_input: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WebShortcutConfiguration {
    bindings: Vec<WebShortcutBinding>,
}

impl WebShortcutConfiguration {
    pub fn new(bindings: Vec<WebShortcutBinding>) -> Self {
        Self { bindings }
    }

    pub fn update(&mut self, bindings: Vec<WebShortcutBinding>) {
        self.bindings = bindings;
    }

    pub fn bindings(&self) -> &[WebShortcutBinding] {
        &self.bindings
    }

    pub fn payload(&self) -> Value {
        let items: Vec<Value> = self
            .bindings
            .iter()
            .map(|b| {
                json!({
                    "gesture": b.gesture,
                    "allowInTextInput": b.allow_in_text_input,
                })
            })
            .collect();
        json!({
            "type": "shortcut-bindings",
            "bindings": items,
        })
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(&self.payload()).unwrap_or_else(|_| {
            "{\"type\":\"shortcut-bindings\",\"bindings\":[]}".to_owned()
        })
    }
}

/// Decoded shortcut message matching `MyPowerTools.WebSurface.Avalonia.WebShortcutMessage`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebShortcutMessage {
    pub gesture: String,
    /// Legacy bare gestures conservatively default to `text_input = true`.
    pub text_input: bool,
}

impl WebShortcutMessage {
    pub fn parse(raw: &str) -> Option<Self> {
        if raw.trim().is_empty() || raw.len() > MAXIMUM_SHORTCUT_MESSAGE_LENGTH {
            return None;
        }
        let trimmed = raw.trim();
        if !trimmed.starts_with('{') {
            if trimmed.chars().count() > MAXIMUM_GESTURE_LENGTH {
                return None;
            }
            return Some(Self {
                gesture: trimmed.to_owned(),
                text_input: true,
            });
        }

        let value: Value = serde_json::from_str(trimmed).ok()?;
        let obj = value.as_object()?;
        let gesture = obj.get("gesture")?.as_str()?;
        let text_input = obj.get("textInput")?.as_bool()?;
        if gesture.trim().is_empty() || gesture.chars().count() > MAXIMUM_GESTURE_LENGTH {
            return None;
        }
        Some(Self {
            gesture: gesture.to_owned(),
            text_input,
        })
    }
}

/// Formats a sanitized bridge failure envelope matching `AvaloniaWebSurfaceService.CreateBridgeFailure`.
pub fn create_bridge_failure(request_json: &str, message: &str) -> String {
    let mut id = String::new();
    let mut req_type = "bridge".to_owned();
    if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(request_json) {
        if let Some(v) = obj.get("id").and_then(Value::as_str) {
            id = v.to_owned();
        }
        if let Some(v) = obj.get("type").and_then(Value::as_str) {
            req_type = v.to_owned();
        }
    }
    let safe_msg = bound_message(&redact_secrets(message), MAXIMUM_STATE_MESSAGE_LENGTH);
    json!({
        "version": "1.0",
        "id": id,
        "type": format!("{req_type}.result"),
        "error": {
            "code": "bridge.request.failed",
            "message": safe_msg,
        }
    })
    .to_string()
}

/// Builds the document-start bootstrap script for WKWebView / trusted hosts,
/// installing CSP, `globalThis.chrome.webview` bridge shim (only when `bridge_enabled`),
/// and shortcut forwarding limited strictly to trusted origins.
pub fn build_document_start_script(origin_policy: &OriginPolicy, bridge_enabled: bool) -> String {
    let origins_json =
        serde_json::to_string(&origin_policy.allowed_origin_strings()).unwrap_or_else(|_| "[]".into());
    let csp_json =
        serde_json::to_string(&origin_policy.build_csp()).unwrap_or_else(|_| "\"default-src 'self'; object-src 'none'\"".into());
    let bridge_flag = if bridge_enabled { "true" } else { "false" };
    format!(
        r#"(() => {{
  const trustedOrigins = {origins_json};
  const trusted = trustedOrigins.some(origin => origin.startsWith('file:')
    ? location.href.startsWith(origin)
    : location.origin === origin.replace(/\/$/, ''));
  if (!trusted) return;
  const csp = {csp_json};
  const installCsp = () => {{
    if (document.querySelector('meta[data-mpt-origin-policy]')) return;
    const meta = document.createElement('meta');
    meta.httpEquiv = 'Content-Security-Policy';
    meta.content = csp;
    meta.dataset.mptOriginPolicy = '1';
    (document.head || document.documentElement).prepend(meta);
  }};
  installCsp();
  const bridgeEnabled = {bridge_flag};
  const listeners = new Set();
  const bridge = {{
    postMessage(payload) {{
      if (payload && typeof payload === 'object' && '__mptShortcut' in payload) {{
        window.webkit?.messageHandlers?.mptHost?.postMessage({{
          kind: 'shortcut',
          value: JSON.stringify(payload.__mptShortcut)
        }});
        return;
      }}
      if (!bridgeEnabled) return;
      window.webkit?.messageHandlers?.mptBridge?.postMessage(payload);
    }},
    addEventListener(type, callback) {{
      if (type === 'message' && typeof callback === 'function') listeners.add(callback);
    }},
    removeEventListener(type, callback) {{
      if (type === 'message') listeners.delete(callback);
    }}
  }};
  globalThis.chrome = globalThis.chrome || {{}};
  globalThis.chrome.webview = bridge;
  globalThis.__mptReceive = payload => {{
    const event = {{ data: payload }};
    for (const callback of Array.from(listeners)) {{
      try {{ callback(event); }} catch {{}}
    }}
  }};
  {SHORTCUT_FORWARDING_JS}
}})();"#
    )
}
