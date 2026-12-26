//! Display and overlay abstraction traits plus safe cross-platform fallbacks.

use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::state::{OverlaySettings, OverlayState};

pub type DisplayChangeCallback = Arc<dyn Fn() + Send + Sync>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DisplaySnapshot {
    pub id: String,
    pub name: String,
    pub state: String,
    pub width: i32,
    pub height: i32,
    pub refresh_rate_hz: i32,
    pub orientation: String,
    pub primary: bool,
    pub detail: String,
}

impl DisplaySnapshot {
    pub fn is_connected(&self) -> bool {
        self.width > 0
            && self.height > 0
            && matches!(
                self.state.trim().to_ascii_lowercase().as_str(),
                "connected" | "ready" | "available"
            )
    }

    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "state": self.state,
            "width": self.width,
            "height": self.height,
            "refreshRateHz": self.refresh_rate_hz,
            "orientation": self.orientation,
            "primary": self.primary,
            "detail": self.detail,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DisplayWriterStatus {
    pub available: bool,
    pub state: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayProfileIntent {
    pub profile_id: String,
    pub display_id: String,
    pub brightness: Option<i32>,
    pub color_temperature: Option<i32>,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrokerOperationResult {
    pub success: bool,
    pub state: String,
    pub message: String,
}

/// Platform display driver adapter (enumeration, capability probe, gamma apply/reset).
pub trait DisplayService: Send + Sync {
    fn list_displays(&self) -> Vec<DisplaySnapshot>;
    fn writer_status(&self) -> DisplayWriterStatus;
    fn apply_profile(&self, intent: &DisplayProfileIntent) -> BrokerOperationResult;

    /// Returns `Some(result)` when the driver supports resetting gamma ramps to identity.
    /// Returns `None` for logical-only/unsupported providers.
    fn reset(&self) -> Option<BrokerOperationResult> {
        None
    }
}

/// Platform click-through display overlay adapter.
pub trait OverlayService: Send + Sync {
    fn get_state(&self) -> OverlayState;
    fn apply(&self, settings: &OverlaySettings) -> anyhow::Result<OverlayState>;
    fn hide(&self) -> anyhow::Result<OverlayState>;

    /// Optionally starts watching OS display/power notifications and invokes `callback`.
    fn watch_displays(&self, _callback: DisplayChangeCallback) -> anyhow::Result<()> {
        Ok(())
    }

    /// Stops watching OS display/power notifications and releases any callback reference.
    fn unwatch_displays(&self) {}

    /// Registers an optional session-ending callback (e.g., Windows `WM_ENDSESSION`).
    fn set_session_end_handler(&self, _callback: Option<DisplayChangeCallback>) {}

    /// Hides overlay windows and shuts down any platform overlay worker/resources.
    fn shutdown(&self) {
        let _ = self.hide();
    }
}

/// Safe fallback display adapter used on platforms without native gamma drivers.
#[derive(Debug, Clone)]
pub struct UnsupportedDisplayService {
    pub state: String,
    pub message: String,
}

impl UnsupportedDisplayService {
    pub fn new(state: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            state: state.into(),
            message: message.into(),
        }
    }
}

impl DisplayService for UnsupportedDisplayService {
    fn list_displays(&self) -> Vec<DisplaySnapshot> {
        Vec::new()
    }

    fn writer_status(&self) -> DisplayWriterStatus {
        DisplayWriterStatus {
            available: false,
            state: self.state.clone(),
            message: self.message.clone(),
        }
    }

    fn apply_profile(&self, _intent: &DisplayProfileIntent) -> BrokerOperationResult {
        BrokerOperationResult {
            success: false,
            state: self.state.clone(),
            message: self.message.clone(),
        }
    }
}

/// Logical-only overlay adapter for macOS, Linux, and isolated tests.
#[derive(Debug)]
pub struct LogicalOverlayService {
    state: Mutex<OverlayState>,
}

impl Default for LogicalOverlayService {
    fn default() -> Self {
        Self {
            state: Mutex::new(OverlayState::hidden("#000000", "Screen overlay is hidden.")),
        }
    }
}

impl OverlayService for LogicalOverlayService {
    fn get_state(&self) -> OverlayState {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn apply(&self, settings: &OverlaySettings) -> anyhow::Result<OverlayState> {
        let normalized = settings.normalized();
        let next = if normalized.enabled {
            OverlayState {
                enabled: true,
                opacity_percent: normalized.opacity_percent,
                color_hex: normalized.color_hex,
                window_count: 0,
                state: "logical-only".to_owned(),
                message: "Overlay settings were saved; this platform exposes no native overlay windows.".to_owned(),
            }
        } else {
            OverlayState::hidden(&normalized.color_hex, "Screen overlay is hidden.")
        };
        *self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = next.clone();
        Ok(next)
    }

    fn hide(&self) -> anyhow::Result<OverlayState> {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let next = OverlayState::hidden(&guard.color_hex, "Screen overlay is hidden.");
        *guard = next.clone();
        Ok(next)
    }
}

pub fn display_list_json(displays: &[DisplaySnapshot]) -> Value {
    let items: Vec<Value> = displays.iter().map(DisplaySnapshot::to_json).collect();
    json!({
        "displayCount": displays.len(),
        "displays": items,
    })
}

pub fn create_platform_display_service() -> Arc<dyn DisplayService> {
    #[cfg(windows)]
    {
        return Arc::new(crate::platform_windows::WindowsGammaDisplayService::new());
    }
    #[cfg(target_os = "macos")]
    {
        return Arc::new(crate::platform_macos::MacGammaDisplayService::new());
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        Arc::new(UnsupportedDisplayService::new(
            "unsupported",
            "Native display gamma-ramp writes are not available on this platform.",
        ))
    }
}

pub fn create_platform_overlay_service() -> Arc<dyn OverlayService> {
    #[cfg(windows)]
    {
        return Arc::new(crate::platform_windows::WindowsOverlayService::new());
    }
    #[cfg(target_os = "macos")]
    {
        return Arc::new(crate::platform_macos::MacOverlayService::new());
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        Arc::new(LogicalOverlayService::default())
    }
}
