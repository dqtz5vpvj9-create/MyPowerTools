//! Non-Windows platform fallback. Keeps compilation clean on macOS and Linux
//! without attempting unsupported low-level global hooks.

use crate::categories::AppCategoryMap;
use crate::models::ScreenBounds;

use super::{PlatformBackend, RestCompletionSound};

pub fn enumerate_displays() -> Vec<ScreenBounds> {
    vec![ScreenBounds::default_primary()]
}

pub fn play_completion_sound(_sound: &RestCompletionSound) {}

pub fn create_backend(
    _categories: AppCategoryMap,
    _sample_distance: f64,
    _heartbeat_seconds: f64,
) -> Option<Box<dyn PlatformBackend>> {
    None
}
