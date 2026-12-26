//! Platform abstraction for display enumeration, optional OS input capture,
//! foreground app tracking, and rest completion sound.

use chrono::{DateTime, FixedOffset};
use tokio::sync::mpsc::UnboundedSender;
use tokio_util::sync::CancellationToken;

use crate::categories::AppCategoryMap;
use crate::models::{FrontAppSession, InputEventRecord, ScreenBounds};

#[cfg(target_os = "windows")]
mod windows;
#[cfg(not(target_os = "windows"))]
mod noop;

#[cfg(target_os = "windows")]
use self::windows as imp;
#[cfg(not(target_os = "windows"))]
use self::noop as imp;

#[derive(Debug, Clone)]
pub struct RestCompletionSound {
    pub enabled: bool,
    pub name: String,
    pub volume: f64,
}

#[derive(Debug)]
pub enum PlatformEvent {
    Input(InputEventRecord),
    SessionCompleted(FrontAppSession),
    Heartbeat(DateTime<FixedOffset>, bool),
    SystemResumed(DateTime<FixedOffset>),
}

pub trait PlatformBackend: Send {
    fn is_capture_running(&self) -> bool;
    fn is_screen_locked(&self) -> bool;
    fn current_app_name(&self) -> Option<String>;
    fn start(
        &mut self,
        tx: UnboundedSender<PlatformEvent>,
        cancel: CancellationToken,
    ) -> anyhow::Result<()>;
    fn stop(&mut self);
    fn update_track_sample_distance(&mut self, pixels: f64);
    fn update_heartbeat_interval_secs(&mut self, seconds: f64);
}

pub fn enumerate_displays() -> Vec<ScreenBounds> {
    if suppress_live_capture() {
        return vec![ScreenBounds::default_primary()];
    }
    imp::enumerate_displays()
}

pub fn is_windows_platform() -> bool {
    cfg!(target_os = "windows")
}

pub fn suppress_live_capture() -> bool {
    if cfg!(test) {
        return true;
    }
    if let Some(val) = std::env::var_os("MPT_DISABLE_INPUT_CAPTURE")
        && !val.to_string_lossy().trim().is_empty()
    {
        return true;
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(stem) = exe.file_stem().and_then(|s| s.to_str())
    {
        let lower = stem.to_ascii_lowercase();
        if lower.contains("testhost") || lower.contains("vstest") {
            return true;
        }
    }
    false
}

pub fn play_completion_sound(sound: &RestCompletionSound) {
    if suppress_live_capture() || !sound.enabled || sound.volume <= 0.0 {
        return;
    }
    imp::play_completion_sound(sound);
}

pub fn create_platform_backend(
    categories: AppCategoryMap,
    sample_distance: f64,
    heartbeat_seconds: f64,
) -> Option<Box<dyn PlatformBackend>> {
    if suppress_live_capture() {
        return None;
    }
    imp::create_backend(categories, sample_distance, heartbeat_seconds)
}
