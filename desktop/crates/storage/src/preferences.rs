//! Shell tool preferences (favorites/recent), appearance theme, and user labels.
//!
//! Mirrors `ShellToolPreferencesStore` (`state/tool-preferences.json`) and
//! `ShellAppearanceService` (`state/shell-preferences.json`) in
//! `src/MyPowerTools.Shell.Avalonia/Services/`, and adds [`LabelsStore`]
//! (`state/labels.json`) for persistent display labels/aliases.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::atomic::{atomic_write_json, preserve_unreadable_copy, read_json};
use crate::error::{Result, StorageError};
use crate::timestamp::{cmp_ignore_case, eq_ignore_case, now_utc_rfc3339};

/// Maximum number of recent tool IDs retained, matching `ShellToolPreferencesStore`.
pub const MAX_RECENT_TOOLS: usize = 20;

/// Theme value matching `ShellAppearanceService.SystemTheme`.
pub const SYSTEM_THEME: &str = "system";
/// Theme value matching `ShellAppearanceService.LightTheme`.
pub const LIGHT_THEME: &str = "light";
/// Theme value matching `ShellAppearanceService.DarkTheme`.
pub const DARK_THEME: &str = "dark";

/// Compact UI scale preset (90% zoom).
pub const UI_SCALE_COMPACT: &str = "compact";
/// Standard UI scale preset (100% zoom, default).
pub const UI_SCALE_STANDARD: &str = "standard";
/// Comfortable UI scale preset (115% zoom).
pub const UI_SCALE_COMFORTABLE: &str = "comfortable";
/// Large UI scale preset (130% zoom).
pub const UI_SCALE_LARGE: &str = "large";

/// Optional product-ID canonicalizer callback matching `ToolProductIdentity.ProductId`.
pub type ProductIdNormalizer = Box<dyn Fn(&str) -> String + Send + Sync>;

/// Canonicalize a tool implementation ID into its product ID, matching
/// `MyPowerTools.Shell.Avalonia.Services.ToolProductIdentity.ProductId`.
pub fn canonical_tool_product_id(implementation_id: &str) -> String {
    let trimmed = implementation_id.trim();
    match trimmed.to_ascii_lowercase().as_str() {
        "remote-notifications-android" => "remote-notifications".to_string(),
        "remote-commands-android" => "remote-commands".to_string(),
        _ => trimmed.to_owned(),
    }
}

/// Persisted favorites and recent tool list matching `ShellToolPreferences` (camelCase on disk).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolPreferences {
    #[serde(default)]
    pub favorite_tool_ids: Vec<String>,
    #[serde(default)]
    pub recent_tool_ids: Vec<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

struct ToolPreferencesInner {
    current: Option<ToolPreferences>,
    preserve_unreadable: bool,
    preserved_files: Vec<PathBuf>,
    last_read_error: Option<String>,
}

/// Thread-safe store matching `ShellToolPreferencesStore`.
pub struct ToolPreferencesStore {
    path: PathBuf,
    normalizer: ProductIdNormalizer,
    inner: Mutex<ToolPreferencesInner>,
}

impl ToolPreferencesStore {
    pub fn new(state_dir: &Path) -> Self {
        Self::with_path(state_dir.join("tool-preferences.json"), Box::new(|id| id.to_owned()))
    }

    pub fn with_path(path: PathBuf, normalizer: ProductIdNormalizer) -> Self {
        Self {
            path,
            normalizer,
            inner: Mutex::new(ToolPreferencesInner {
                current: None,
                preserve_unreadable: false,
                preserved_files: Vec::new(),
                last_read_error: None,
            }),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn last_read_error(&self) -> Option<String> {
        self.inner.lock().unwrap().last_read_error.clone()
    }

    pub fn preserved_files(&self) -> Vec<PathBuf> {
        self.inner.lock().unwrap().preserved_files.clone()
    }

    pub fn current(&self) -> ToolPreferences {
        let mut guard = self.inner.lock().unwrap();
        self.load_locked(&mut guard).clone()
    }

    pub fn is_favorite(&self, tool_id: &str) -> bool {
        let product_id = (self.normalizer)(tool_id);
        let mut guard = self.inner.lock().unwrap();
        self.load_locked(&mut guard)
            .favorite_tool_ids
            .iter()
            .any(|id| eq_ignore_case(id, &product_id))
    }

    pub fn set_favorite(&self, tool_id: &str, favorite: bool) -> Result<ToolPreferences> {
        let product_id = (self.normalizer)(tool_id);
        let mut guard = self.inner.lock().unwrap();
        let mut next = self.load_locked(&mut guard).clone();
        if favorite {
            next.favorite_tool_ids.push(product_id);
            next.favorite_tool_ids = self.normalize_ids(next.favorite_tool_ids);
        } else {
            next.favorite_tool_ids
                .retain(|id| !eq_ignore_case(id, &product_id));
        }
        self.save_locked(&mut guard, &next)?;
        guard.current = Some(next.clone());
        Ok(next)
    }

    pub fn record_opened(&self, tool_id: &str) -> Result<ToolPreferences> {
        let mut guard = self.inner.lock().unwrap();
        let mut next = self.load_locked(&mut guard).clone();
        let mut combined = Vec::with_capacity(next.recent_tool_ids.len() + 1);
        combined.push(tool_id.to_owned());
        combined.extend(next.recent_tool_ids);
        let mut normalized = self.normalize_ids(combined);
        normalized.truncate(MAX_RECENT_TOOLS);
        next.recent_tool_ids = normalized;
        self.save_locked(&mut guard, &next)?;
        guard.current = Some(next.clone());
        Ok(next)
    }

    pub(crate) fn clear_cache(&self) {
        let mut guard = self.inner.lock().unwrap();
        guard.current = None;
        guard.preserve_unreadable = false;
        guard.last_read_error = None;
    }

    fn load_locked<'a>(&self, guard: &'a mut ToolPreferencesInner) -> &'a ToolPreferences {
        if guard.current.is_none() {
            let loaded = match read_json::<ToolPreferences>(&self.path) {
                Ok(Some(mut value)) => {
                    value.favorite_tool_ids = self.normalize_ids(value.favorite_tool_ids);
                    let mut recent = self.normalize_ids(value.recent_tool_ids);
                    recent.truncate(MAX_RECENT_TOOLS);
                    value.recent_tool_ids = recent;
                    guard.last_read_error = None;
                    value
                }
                Ok(None) => {
                    guard.last_read_error = None;
                    ToolPreferences::default()
                }
                Err(err) => {
                    // Keep original corrupt bytes untouched until the next explicit write.
                    guard.preserve_unreadable = true;
                    guard.last_read_error = Some(err.to_string());
                    ToolPreferences::default()
                }
            };
            guard.current = Some(loaded);
        }
        guard.current.as_ref().unwrap()
    }

    fn save_locked(&self, guard: &mut ToolPreferencesInner, next: &ToolPreferences) -> Result<()> {
        if guard.preserve_unreadable {
            if let Some(copy) = preserve_unreadable_copy(&self.path)? {
                guard.preserved_files.push(copy);
            }
            guard.preserve_unreadable = false;
        }
        atomic_write_json(&self.path, next)
    }

    fn normalize_ids(&self, ids: Vec<String>) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for id in ids {
            if id.trim().is_empty() {
                continue;
            }
            let canonical = (self.normalizer)(&id);
            if canonical.trim().is_empty() {
                continue;
            }
            if out.iter().any(|existing| eq_ignore_case(existing, &canonical)) {
                continue;
            }
            out.push(canonical);
        }
        out
    }
}

/// Normalize a theme string matching `ShellAppearanceService.NormalizeTheme`.
pub fn normalize_theme(theme: &str) -> &'static str {
    match theme.trim().to_ascii_lowercase().as_str() {
        LIGHT_THEME => LIGHT_THEME,
        DARK_THEME => DARK_THEME,
        _ => SYSTEM_THEME,
    }
}

fn default_theme() -> String {
    SYSTEM_THEME.to_string()
}

/// Normalize a persisted UI scale preset name.
pub fn normalize_ui_scale(scale: &str) -> &'static str {
    match scale.trim().to_ascii_lowercase().as_str() {
        UI_SCALE_COMPACT => UI_SCALE_COMPACT,
        UI_SCALE_COMFORTABLE => UI_SCALE_COMFORTABLE,
        UI_SCALE_LARGE => UI_SCALE_LARGE,
        _ => UI_SCALE_STANDARD,
    }
}

/// Convert a UI scale preset name into its native CPUI zoom factor.
pub fn ui_scale_factor(scale: &str) -> f32 {
    match normalize_ui_scale(scale) {
        UI_SCALE_COMPACT => 0.90,
        UI_SCALE_COMFORTABLE => 1.15,
        UI_SCALE_LARGE => 1.30,
        _ => 1.0,
    }
}

fn default_ui_scale() -> String {
    UI_SCALE_STANDARD.to_string()
}

/// Persisted shell appearance preferences (`state/shell-preferences.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShellPreferences {
    #[serde(default = "default_theme")]
    pub theme: String,
    #[serde(default = "default_ui_scale")]
    pub ui_scale: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl Default for ShellPreferences {
    fn default() -> Self {
        Self {
            theme: SYSTEM_THEME.to_string(),
            ui_scale: UI_SCALE_STANDARD.to_string(),
            extra: BTreeMap::new(),
        }
    }
}

struct AppearanceInner {
    current: Option<ShellPreferences>,
    preserve_unreadable: bool,
    preserved_files: Vec<PathBuf>,
    last_read_error: Option<String>,
}

/// Thread-safe appearance store matching `ShellAppearanceService`, upgraded to
/// atomic same-directory replace, unknown-field preservation, and corrupt-file preservation.
pub struct AppearanceStore {
    path: PathBuf,
    inner: Mutex<AppearanceInner>,
}

impl AppearanceStore {
    pub fn new(state_dir: &Path) -> Self {
        Self::with_path(state_dir.join("shell-preferences.json"))
    }

    pub fn with_path(path: PathBuf) -> Self {
        Self {
            path,
            inner: Mutex::new(AppearanceInner {
                current: None,
                preserve_unreadable: false,
                preserved_files: Vec::new(),
                last_read_error: None,
            }),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn last_read_error(&self) -> Option<String> {
        self.inner.lock().unwrap().last_read_error.clone()
    }

    pub fn preserved_files(&self) -> Vec<PathBuf> {
        self.inner.lock().unwrap().preserved_files.clone()
    }

    pub fn preferences(&self) -> ShellPreferences {
        let mut guard = self.inner.lock().unwrap();
        self.load_locked(&mut guard).clone()
    }

    pub fn current_theme(&self) -> String {
        let mut guard = self.inner.lock().unwrap();
        self.load_locked(&mut guard).theme.clone()
    }

    pub fn current_ui_scale(&self) -> String {
        let mut guard = self.inner.lock().unwrap();
        self.load_locked(&mut guard).ui_scale.clone()
    }

    pub fn set_theme(&self, theme: &str) -> Result<ShellPreferences> {
        let mut guard = self.inner.lock().unwrap();
        let mut next = self.load_locked(&mut guard).clone();
        next.theme = normalize_theme(theme).to_string();
        if guard.preserve_unreadable {
            if let Some(copy) = preserve_unreadable_copy(&self.path)? {
                guard.preserved_files.push(copy);
            }
            guard.preserve_unreadable = false;
        }
        atomic_write_json(&self.path, &next)?;
        guard.current = Some(next.clone());
        Ok(next)
    }

    pub fn set_ui_scale(&self, scale: &str) -> Result<ShellPreferences> {
        let mut guard = self.inner.lock().unwrap();
        let mut next = self.load_locked(&mut guard).clone();
        next.ui_scale = normalize_ui_scale(scale).to_string();
        if guard.preserve_unreadable {
            if let Some(copy) = preserve_unreadable_copy(&self.path)? {
                guard.preserved_files.push(copy);
            }
            guard.preserve_unreadable = false;
        }
        atomic_write_json(&self.path, &next)?;
        guard.current = Some(next.clone());
        Ok(next)
    }

    pub(crate) fn clear_cache(&self) {
        let mut guard = self.inner.lock().unwrap();
        guard.current = None;
        guard.preserve_unreadable = false;
        guard.last_read_error = None;
    }

    fn load_locked<'a>(&self, guard: &'a mut AppearanceInner) -> &'a ShellPreferences {
        if guard.current.is_none() {
            let loaded = match read_json::<Value>(&self.path) {
                Ok(Some(Value::Object(mut obj))) => {
                    let raw_theme = obj
                        .remove("theme")
                        .and_then(|v| v.as_str().map(str::to_owned))
                        .unwrap_or_default();
                    let raw_ui_scale = obj
                        .remove("uiScale")
                        .and_then(|v| v.as_str().map(str::to_owned))
                        .unwrap_or_default();
                    let extra: BTreeMap<String, Value> = obj.into_iter().collect();
                    guard.last_read_error = None;
                    ShellPreferences {
                        theme: normalize_theme(&raw_theme).to_string(),
                        ui_scale: normalize_ui_scale(&raw_ui_scale).to_string(),
                        extra,
                    }
                }
                Ok(Some(_)) => {
                    guard.preserve_unreadable = true;
                    guard.last_read_error =
                        Some("shell-preferences.json must be a JSON object.".to_string());
                    ShellPreferences::default()
                }
                Ok(None) => {
                    guard.last_read_error = None;
                    ShellPreferences::default()
                }
                Err(err) => {
                    guard.preserve_unreadable = true;
                    guard.last_read_error = Some(err.to_string());
                    ShellPreferences::default()
                }
            };
            guard.current = Some(loaded);
        }
        guard.current.as_ref().unwrap()
    }
}

fn default_revision_one() -> u64 {
    1
}

/// Persisted custom user labels (`state/labels.json`).
///
/// No standalone labels store exists in the legacy `.NET` `MyPowerTools.Runtime`
/// assembly; this typed store preserves unknown fields and corrupt files for
/// desktop tools, modules, or commands needing custom display labels.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LabelsSnapshot {
    #[serde(default = "default_revision_one")]
    pub revision: u64,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    #[serde(default)]
    pub scopes: BTreeMap<String, BTreeMap<String, String>>,
    #[serde(default)]
    pub updated_at: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl Default for LabelsSnapshot {
    fn default() -> Self {
        Self {
            revision: 1,
            labels: BTreeMap::new(),
            scopes: BTreeMap::new(),
            updated_at: now_utc_rfc3339(),
            extra: BTreeMap::new(),
        }
    }
}

struct LabelsInner {
    current: Option<LabelsSnapshot>,
    preserve_unreadable: bool,
    preserved_files: Vec<PathBuf>,
    last_read_error: Option<String>,
}

/// Thread-safe persistent labels store (`state/labels.json`).
pub struct LabelsStore {
    path: PathBuf,
    inner: Mutex<LabelsInner>,
}

impl LabelsStore {
    pub fn new(state_dir: &Path) -> Self {
        Self::with_path(state_dir.join("labels.json"))
    }

    pub fn with_path(path: PathBuf) -> Self {
        Self {
            path,
            inner: Mutex::new(LabelsInner {
                current: None,
                preserve_unreadable: false,
                preserved_files: Vec::new(),
                last_read_error: None,
            }),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn last_read_error(&self) -> Option<String> {
        self.inner.lock().unwrap().last_read_error.clone()
    }

    pub fn preserved_files(&self) -> Vec<PathBuf> {
        self.inner.lock().unwrap().preserved_files.clone()
    }

    pub fn snapshot(&self) -> LabelsSnapshot {
        let mut guard = self.inner.lock().unwrap();
        self.load_locked(&mut guard).clone()
    }

    pub fn get(&self, key: &str) -> Option<String> {
        let mut guard = self.inner.lock().unwrap();
        let snap = self.load_locked(&mut guard);
        find_ci_value(&snap.labels, key).cloned()
    }

    pub fn list(&self) -> BTreeMap<String, String> {
        let mut guard = self.inner.lock().unwrap();
        self.load_locked(&mut guard).labels.clone()
    }

    /// Set a label for `key`. Blank/whitespace labels remove the key.
    pub fn set(&self, key: &str, label: &str) -> Result<LabelsSnapshot> {
        let k = key.trim();
        if k.is_empty() {
            return Err(StorageError::invalid_input("label key cannot be empty."));
        }
        let mut guard = self.inner.lock().unwrap();
        let mut next = self.load_locked(&mut guard).clone();
        remove_ci_key(&mut next.labels, k);
        let trimmed_label = label.trim();
        if !trimmed_label.is_empty() {
            next.labels.insert(k.to_owned(), trimmed_label.to_owned());
        }
        next.revision += 1;
        next.updated_at = now_utc_rfc3339();
        self.save_locked(&mut guard, &next)?;
        guard.current = Some(next.clone());
        Ok(next)
    }

    pub fn remove(&self, key: &str) -> Result<LabelsSnapshot> {
        self.set(key, "")
    }

    pub fn get_scoped(&self, scope: &str, key: &str) -> Option<String> {
        let mut guard = self.inner.lock().unwrap();
        let snap = self.load_locked(&mut guard);
        let bucket = find_ci_value(&snap.scopes, scope)?;
        find_ci_value(bucket, key).cloned()
    }

    pub fn set_scoped(&self, scope: &str, key: &str, label: &str) -> Result<LabelsSnapshot> {
        let s = scope.trim();
        let k = key.trim();
        if s.is_empty() || k.is_empty() {
            return Err(StorageError::invalid_input(
                "label scope and key cannot be empty.",
            ));
        }
        let mut guard = self.inner.lock().unwrap();
        let mut next = self.load_locked(&mut guard).clone();
        let existing_scope = next
            .scopes
            .keys()
            .find(|cand| cmp_ignore_case(cand, s).is_eq())
            .cloned()
            .unwrap_or_else(|| s.to_owned());
        let bucket = next.scopes.entry(existing_scope.clone()).or_default();
        remove_ci_key(bucket, k);
        let trimmed_label = label.trim();
        if !trimmed_label.is_empty() {
            bucket.insert(k.to_owned(), trimmed_label.to_owned());
        }
        if bucket.is_empty() {
            next.scopes.remove(&existing_scope);
        }
        next.revision += 1;
        next.updated_at = now_utc_rfc3339();
        self.save_locked(&mut guard, &next)?;
        guard.current = Some(next.clone());
        Ok(next)
    }

    pub(crate) fn clear_cache(&self) {
        let mut guard = self.inner.lock().unwrap();
        guard.current = None;
        guard.preserve_unreadable = false;
        guard.last_read_error = None;
    }

    fn load_locked<'a>(&self, guard: &'a mut LabelsInner) -> &'a LabelsSnapshot {
        if guard.current.is_none() {
            let loaded = match read_json::<LabelsSnapshot>(&self.path) {
                Ok(Some(snap)) => {
                    guard.last_read_error = None;
                    snap
                }
                Ok(None) => {
                    guard.last_read_error = None;
                    LabelsSnapshot::default()
                }
                Err(err) => {
                    guard.preserve_unreadable = true;
                    guard.last_read_error = Some(err.to_string());
                    LabelsSnapshot::default()
                }
            };
            guard.current = Some(loaded);
        }
        guard.current.as_ref().unwrap()
    }

    fn save_locked(&self, guard: &mut LabelsInner, next: &LabelsSnapshot) -> Result<()> {
        if guard.preserve_unreadable {
            if let Some(copy) = preserve_unreadable_copy(&self.path)? {
                guard.preserved_files.push(copy);
            }
            guard.preserve_unreadable = false;
        }
        atomic_write_json(&self.path, next)
    }
}

fn find_ci_value<'a, V>(map: &'a BTreeMap<String, V>, key: &str) -> Option<&'a V> {
    map.get(key).or_else(|| {
        map.iter()
            .find(|(k, _)| eq_ignore_case(k, key))
            .map(|(_, v)| v)
    })
}

fn remove_ci_key<V>(map: &mut BTreeMap<String, V>, key: &str) {
    let matches: Vec<String> = map
        .keys()
        .filter(|k| eq_ignore_case(k, key))
        .cloned()
        .collect();
    for k in matches {
        map.remove(&k);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::timestamp::unique_hex_id;
    use std::fs;

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "mpt-storage-prefs-{label}-{}",
                unique_hex_id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn favorites_recent_cap_and_corrupt_preservation() {
        let dir = TestDir::new("tool-prefs");
        let path = dir.0.join("tool-preferences.json");
        fs::write(
            &path,
            r#"{"favoriteToolIds":["Alpha","alpha"," "],"recentToolIds":["r1"],"extra":true}"#,
        )
        .unwrap();

        let store = ToolPreferencesStore::with_path(path.clone(), Box::new(|id| id.to_owned()));
        assert!(store.is_favorite("ALPHA"));
        for i in 0..25 {
            store.record_opened(&format!("tool-{i}")).unwrap();
        }
        let cur = store.current();
        assert_eq!(cur.recent_tool_ids.len(), MAX_RECENT_TOOLS);
        assert_eq!(cur.recent_tool_ids[0], "tool-24");

        let disk: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(disk["extra"], true);

        // Corrupt file preserved on next explicit write.
        fs::write(&path, b"{not-json").unwrap();
        let corrupt = ToolPreferencesStore::with_path(path.clone(), Box::new(|id| id.to_owned()));
        assert!(corrupt.current().favorite_tool_ids.is_empty());
        assert!(corrupt.last_read_error().is_some());
        corrupt.set_favorite("paste-image", true).unwrap();
        assert_eq!(corrupt.preserved_files().len(), 1);
        assert_eq!(fs::read(&corrupt.preserved_files()[0]).unwrap(), b"{not-json");
    }

    #[test]
    fn appearance_normalizes_and_preserves_unknown_fields() {
        let dir = TestDir::new("appearance");
        let path = dir.0.join("shell-preferences.json");
        fs::write(&path, r#"{"theme":"  DARK ","sidebarWidth":240}"#).unwrap();

        let store = AppearanceStore::new(&dir.0);
        assert_eq!(store.current_theme(), "dark");
        assert_eq!(store.current_ui_scale(), "standard");
        store.set_theme("weird").unwrap();
        assert_eq!(store.current_theme(), "system");
        store.set_ui_scale("comfortable").unwrap();
        assert_eq!(store.current_ui_scale(), "comfortable");
        assert!((ui_scale_factor("comfortable") - 1.15).abs() < f32::EPSILON);

        let disk: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(disk["theme"], "system");
        assert_eq!(disk["uiScale"], "comfortable");
        assert_eq!(disk["sidebarWidth"], 240);
    }

    #[test]
    fn labels_support_flat_and_scoped_entries() {
        let dir = TestDir::new("labels");
        let store = LabelsStore::new(&dir.0);
        store.set("paste-image", "  Quick Paste ").unwrap();
        assert_eq!(store.get("PASTE-IMAGE").as_deref(), Some("Quick Paste"));
        store.set_scoped("device", "dev-1", "Pixel").unwrap();
        assert_eq!(store.get_scoped("DEVICE", "DEV-1").as_deref(), Some("Pixel"));
        store.set("paste-image", "   ").unwrap();
        assert!(store.get("paste-image").is_none());
    }
}
