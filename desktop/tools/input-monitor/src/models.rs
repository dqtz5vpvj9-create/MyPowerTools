//! Domain models and wire DTOs matching the legacy InputMonitor.Core contract.

use chrono::{DateTime, FixedOffset};
use serde::{Deserialize, Serialize};

pub const MODULE_ID: &str = "input-monitor";
pub const SERVICE_UNIT_NAME: &str = "input-monitor.service";
pub const MODULE_VERSION: &str = "0.1.3";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum InputEventKind {
    KeyDown,
    KeyUp,
    FlagsChanged,
    LeftClick,
    RightClick,
    Scroll,
    MouseMoveSample,
}

impl InputEventKind {
    pub const fn as_storage(self) -> &'static str {
        match self {
            Self::KeyDown => "keyDown",
            Self::KeyUp => "keyUp",
            Self::FlagsChanged => "flagsChanged",
            Self::LeftClick => "leftClick",
            Self::RightClick => "rightClick",
            Self::Scroll => "scroll",
            Self::MouseMoveSample => "mouseMoveSample",
        }
    }

    pub fn parse_storage(value: &str) -> Option<Self> {
        match value {
            "keyDown" => Some(Self::KeyDown),
            "keyUp" => Some(Self::KeyUp),
            "flagsChanged" => Some(Self::FlagsChanged),
            "leftClick" => Some(Self::LeftClick),
            "rightClick" => Some(Self::RightClick),
            "scroll" => Some(Self::Scroll),
            "mouseMoveSample" => Some(Self::MouseMoveSample),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AppCategory {
    Development,
    Browser,
    Office,
    Design,
    Social,
    Media,
    #[default]
    Other,
}

impl AppCategory {
    pub const ALL: [Self; 7] = [
        Self::Development,
        Self::Browser,
        Self::Office,
        Self::Design,
        Self::Social,
        Self::Media,
        Self::Other,
    ];

    pub const fn as_storage(self) -> &'static str {
        match self {
            Self::Development => "development",
            Self::Browser => "browser",
            Self::Office => "office",
            Self::Design => "design",
            Self::Social => "social",
            Self::Media => "media",
            Self::Other => "other",
        }
    }

    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Development => "开发",
            Self::Browser => "浏览器",
            Self::Office => "办公",
            Self::Design => "设计",
            Self::Social => "社交",
            Self::Media => "影音",
            Self::Other => "其他",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "development" => Some(Self::Development),
            "browser" => Some(Self::Browser),
            "office" => Some(Self::Office),
            "design" => Some(Self::Design),
            "social" => Some(Self::Social),
            "media" => Some(Self::Media),
            "other" => Some(Self::Other),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FatigueActivitySource {
    Keyboard,
    Mouse,
    App,
}

#[derive(Debug, Clone, PartialEq)]
pub struct InputEventRecord {
    pub kind: InputEventKind,
    pub timestamp_ns: u64,
    pub wall_time: DateTime<FixedOffset>,
    pub x: Option<f64>,
    pub y: Option<f64>,
    pub key_code: Option<i64>,
    pub characters: Option<String>,
    pub modifiers: u64,
    pub scroll_delta: i64,
    pub is_auto_repeat: bool,
    pub move_delta: f64,
    pub key_bucket: Option<String>,
}

impl InputEventRecord {
    pub fn new(kind: InputEventKind, timestamp_ns: u64, wall_time: DateTime<FixedOffset>) -> Self {
        Self {
            kind,
            timestamp_ns,
            wall_time,
            x: None,
            y: None,
            key_code: None,
            characters: None,
            modifiers: 0,
            scroll_delta: 0,
            is_auto_repeat: false,
            move_delta: 0.0,
            key_bucket: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct FrontAppSession {
    pub bundle_id: String,
    pub app_name: String,
    pub window_title: Option<String>,
    pub start: DateTime<FixedOffset>,
    pub end: Option<DateTime<FixedOffset>>,
    pub category: AppCategory,
}

impl FrontAppSession {
    pub fn duration_seconds(&self) -> Option<f64> {
        let end = self.end?;
        Some((end - self.start).num_milliseconds() as f64 / 1000.0)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaySummary {
    pub day: String,
    pub key_count: i32,
    pub click_count: i32,
    pub scroll_count: i32,
    pub key_duration_ms: i64,
    pub move_distance: f64,
    pub active_input_seconds: f64,
    pub active_app_seconds: f64,
}

impl DaySummary {
    pub fn is_empty(&self) -> bool {
        self.key_count == 0
            && self.click_count == 0
            && self.scroll_count == 0
            && self.key_duration_ms == 0
            && self.move_distance == 0.0
            && self.active_input_seconds == 0.0
            && self.active_app_seconds == 0.0
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct AppUsageSummary {
    pub app_name: String,
    pub bundle_id: String,
    pub category: AppCategory,
    pub total_seconds: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyHeatItem {
    pub label: String,
    pub count: i32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MetricsSnapshot {
    pub day: String,
    pub key_count: i32,
    pub click_count: i32,
    pub scroll_count: i32,
    pub move_distance: f64,
    pub key_duration_ms: i64,
    pub active_input_seconds: f64,
    pub active_app_seconds: f64,
    pub interaction_seconds: f64,
}

impl MetricsSnapshot {
    pub fn from_summary(summary: &DaySummary, interaction_seconds: f64) -> Self {
        Self {
            day: summary.day.clone(),
            key_count: summary.key_count,
            click_count: summary.click_count,
            scroll_count: summary.scroll_count,
            move_distance: summary.move_distance,
            key_duration_ms: summary.key_duration_ms,
            active_input_seconds: summary.active_input_seconds,
            active_app_seconds: summary.active_app_seconds,
            interaction_seconds,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FatigueSnapshot {
    pub value: f64,
    pub threshold: f64,
    pub is_resting: bool,
    pub is_paused: bool,
    pub percentage: i32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveSnapshot {
    pub metrics: MetricsSnapshot,
    pub fatigue: FatigueSnapshot,
    pub front_app_name: Option<String>,
    pub capture_running: bool,
    pub screen_locked: bool,
    pub storage_notice: Option<String>,
    pub rest_remaining_seconds: i64,
    pub rest_total_seconds: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScreenBounds {
    pub origin_x: i32,
    pub origin_y: i32,
    pub width: i32,
    pub height: i32,
    pub is_primary: bool,
    pub name: String,
}

impl ScreenBounds {
    pub fn default_primary() -> Self {
        Self {
            origin_x: 0,
            origin_y: 0,
            width: 1920,
            height: 1080,
            is_primary: true,
            name: "主屏".to_string(),
        }
    }

    pub fn contains(&self, x: f64, y: f64) -> bool {
        let w = self.width.max(1) as f64;
        let h = self.height.max(1) as f64;
        let ox = self.origin_x as f64;
        let oy = self.origin_y as f64;
        x >= ox && x < ox + w && y >= oy && y < oy + h
    }
}

#[derive(Debug, Clone)]
pub struct StatsQuery {
    pub day: Option<String>,
    pub grain: String,
    pub dimension: String,
    pub category: Option<String>,
    pub screen_width: i32,
    pub screen_height: i32,
    pub screen_origin_x: i32,
    pub screen_origin_y: i32,
    pub screens: Vec<ScreenBounds>,
}

impl Default for StatsQuery {
    fn default() -> Self {
        Self {
            day: None,
            grain: "day".to_string(),
            dimension: "keyboard".to_string(),
            category: None,
            screen_width: 1920,
            screen_height: 1080,
            screen_origin_x: 0,
            screen_origin_y: 0,
            screens: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrackHeatMap {
    pub name: String,
    pub is_primary: bool,
    pub sample_count: i32,
    pub counts: Vec<i32>,
    pub cols: i32,
    pub rows: i32,
    pub width: i32,
    pub height: i32,
}

impl TrackHeatMap {
    pub const LONG_SIDE: i32 = 48;

    pub fn grid_size(width: i32, height: i32) -> (i32, i32) {
        let w = width.max(1);
        let h = height.max(1);
        if w >= h {
            let rows = ((Self::LONG_SIDE as f64) * (h as f64) / (w as f64))
                .round()
                .clamp(12.0, 64.0) as i32;
            (Self::LONG_SIDE, rows)
        } else {
            let cols = ((Self::LONG_SIDE as f64) * (w as f64) / (h as f64))
                .round()
                .clamp(12.0, 64.0) as i32;
            (cols, Self::LONG_SIDE)
        }
    }

    pub fn from_points(points: &[(f64, f64)], screen: &ScreenBounds) -> Self {
        let width = screen.width.max(1);
        let height = screen.height.max(1);
        let (cols, rows) = Self::grid_size(width, height);
        let mut counts = vec![0i32; (cols * rows) as usize];
        let mut sample_count = 0i32;
        for &(x, y) in points {
            if !screen.contains(x, y) {
                continue;
            }
            let col = (((x - screen.origin_x as f64) / width as f64) * cols as f64)
                .floor()
                .clamp(0.0, (cols - 1) as f64) as i32;
            let row = (((y - screen.origin_y as f64) / height as f64) * rows as f64)
                .floor()
                .clamp(0.0, (rows - 1) as f64) as i32;
            counts[(row * cols + col) as usize] += 1;
            sample_count += 1;
        }
        Self {
            name: if screen.name.trim().is_empty() {
                "显示器".to_string()
            } else {
                screen.name.clone()
            },
            is_primary: screen.is_primary,
            sample_count,
            counts,
            cols,
            rows,
            width,
            height,
        }
    }

    pub fn fallback_screens(query: &StatsQuery) -> Vec<ScreenBounds> {
        if !query.screens.is_empty() {
            return query.screens.clone();
        }
        let width = if query.screen_width > 0 {
            query.screen_width
        } else {
            1920
        };
        let height = if query.screen_height > 0 {
            query.screen_height
        } else {
            1080
        };
        vec![ScreenBounds {
            origin_x: query.screen_origin_x,
            origin_y: query.screen_origin_y,
            width,
            height,
            is_primary: true,
            name: "主屏".to_string(),
        }]
    }
}
