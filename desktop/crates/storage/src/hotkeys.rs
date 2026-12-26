//! Hotkey and shortcut override persistence (`state/hotkeys.json`) plus gesture parsing
//! and normalization.
//!
//! Mirrors `HotkeyStore.cs`, `HotkeyStore.Shortcuts.cs`, `ShortcutConfiguration.cs`,
//! and `KeyboardShortcutGesture` in `src/MyPowerTools.Platform.Abstractions/KeyboardShortcuts.cs`.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::atomic::{atomic_write_json, preserve_unreadable_copy};
use crate::error::{Result, StorageError};
use crate::timestamp::{cmp_ignore_case, eq_ignore_case, now_utc_rfc3339};

/// Settings module identifier matching `ShortcutCatalog.SettingsModuleId`.
pub const SHORTCUTS_SETTINGS_MODULE_ID: &str = "runner.shortcuts";

pub const MOD_ALT: u32 = 0x0001;
pub const MOD_CONTROL: u32 = 0x0002;
pub const MOD_SHIFT: u32 = 0x0004;
pub const MOD_WIN: u32 = 0x0008;

/// Platform-qualified binding matching `MyPowerTools.Abstractions.ShortcutBinding`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShortcutBinding {
    #[serde(rename = "Gesture", alias = "gesture")]
    pub gesture: String,
    #[serde(
        rename = "Platform",
        alias = "platform",
        default = "default_platform_all"
    )]
    pub platform: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl ShortcutBinding {
    pub fn new(gesture: impl Into<String>, platform: impl Into<String>) -> Self {
        Self {
            gesture: gesture.into(),
            platform: platform.into(),
            extra: BTreeMap::new(),
        }
    }
}

fn default_platform_all() -> String {
    "all".to_string()
}

fn default_command_args() -> String {
    "{}".to_string()
}

/// Action-level shortcut override matching `MyPowerTools.Runtime.ShortcutOverride`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShortcutOverride {
    #[serde(rename = "Id", alias = "id")]
    pub id: String,
    #[serde(rename = "Bindings", alias = "bindings")]
    pub bindings: Vec<ShortcutBinding>,
    #[serde(rename = "Disabled", alias = "disabled", default)]
    pub disabled: bool,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

/// Legacy module hotkey override matching `MyPowerTools.Runtime.HotkeyOverride`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HotkeyOverride {
    #[serde(rename = "ModuleId", alias = "moduleId")]
    pub module_id: String,
    #[serde(rename = "HotkeyId", alias = "hotkeyId")]
    pub hotkey_id: String,
    #[serde(rename = "Gesture", alias = "gesture")]
    pub gesture: String,
    #[serde(rename = "Disabled", alias = "disabled", default)]
    pub disabled: bool,
    #[serde(
        rename = "CommandArgsJson",
        alias = "commandArgsJson",
        default = "default_command_args"
    )]
    pub command_args_json: String,
    #[serde(
        rename = "Bindings",
        alias = "bindings",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub bindings: Option<Vec<ShortcutBinding>>,
    #[serde(
        rename = "UseDefaultBindings",
        alias = "useDefaultBindings",
        default
    )]
    pub use_default_bindings: bool,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

/// Persisted snapshot matching `MyPowerTools.Runtime.HotkeyStoreSnapshot` (PascalCase on disk).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HotkeyStoreSnapshot {
    #[serde(rename = "Revision", alias = "revision")]
    pub revision: u64,
    #[serde(rename = "Overrides", alias = "overrides")]
    pub overrides: Vec<HotkeyOverride>,
    #[serde(rename = "UpdatedAt", alias = "updatedAt")]
    pub updated_at: String,
    #[serde(rename = "Shortcuts", alias = "shortcuts", default)]
    pub shortcuts: Vec<ShortcutOverride>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

/// Projected shortcut configuration matching `MyPowerTools.Runtime.ShortcutConfiguration`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShortcutConfiguration {
    pub revision: u64,
    pub overrides: Vec<ShortcutOverride>,
}

/// Single edit within a transactional shortcut update matching `ShortcutEdit`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShortcutEdit {
    pub id: String,
    pub bindings: Vec<ShortcutBinding>,
    #[serde(default)]
    pub disabled: bool,
    #[serde(default)]
    pub reset: bool,
}

/// Minimal shortcut definition metadata needed to map edits back to legacy overrides.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ShortcutDefinitionRef {
    pub id: String,
    pub legacy_module_id: String,
    pub legacy_hotkey_id: String,
}

/// Parsed keyboard shortcut matching `KeyboardShortcutGesture`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyboardShortcutGesture {
    pub modifiers: u32,
    pub virtual_key: u32,
    pub normalized_gesture: String,
}

/// Format a legacy shortcut ID matching `ShortcutCatalog.LegacyId`.
pub fn legacy_shortcut_id(module_id: &str, hotkey_id: &str) -> String {
    let prefix = format!("{module_id}.");
    if hotkey_id.len() >= prefix.len() && eq_ignore_case(&hotkey_id[..prefix.len()], &prefix) {
        hotkey_id.to_owned()
    } else {
        format!("{module_id}.{hotkey_id}")
    }
}

/// Parse and normalize a gesture string matching `KeyboardShortcutGesture.TryParse`.
pub fn parse_gesture(gesture: &str, require_modifier: bool) -> Result<KeyboardShortcutGesture> {
    if gesture.trim().is_empty() {
        return Err(StorageError::invalid_input("Keyboard shortcut is required."));
    }

    let tokens: Vec<&str> = gesture
        .split('+')
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .collect();
    if tokens.is_empty() {
        return Err(StorageError::invalid_input("Keyboard shortcut is required."));
    }

    let mut modifiers = 0u32;
    let mut key_token: Option<&str> = None;
    for token in tokens {
        if let Some(m) = normalize_modifier(token) {
            modifiers |= m;
            continue;
        }
        if key_token.is_some() {
            return Err(StorageError::invalid_input(format!(
                "Keyboard shortcut '{gesture}' contains more than one key."
            )));
        }
        key_token = Some(token);
    }

    if require_modifier && modifiers == 0 {
        return Err(StorageError::invalid_input(
            "Hotkey gesture must include at least one modifier.",
        ));
    }

    let Some(key_token) = key_token else {
        return Err(StorageError::invalid_input(
            "Keyboard shortcut must include a key.",
        ));
    };

    let (virtual_key, normalized_key) = parse_key(key_token).ok_or_else(|| {
        StorageError::invalid_input(format!("Keyboard shortcut key '{key_token}' is unsupported."))
    })?;

    Ok(KeyboardShortcutGesture {
        modifiers,
        virtual_key,
        normalized_gesture: format_normalized_gesture(modifiers, &normalized_key),
    })
}

/// Normalize a gesture string matching `ShortcutCatalog.Normalize`.
pub fn normalize_gesture(gesture: &str) -> Result<String> {
    Ok(parse_gesture(gesture, false)?.normalized_gesture)
}

fn normalize_modifier(token: &str) -> Option<u32> {
    let t = token.trim();
    if eq_ignore_case(t, "Ctrl") || eq_ignore_case(t, "Control") {
        Some(MOD_CONTROL)
    } else if eq_ignore_case(t, "Alt") {
        Some(MOD_ALT)
    } else if eq_ignore_case(t, "Shift") {
        Some(MOD_SHIFT)
    } else if eq_ignore_case(t, "Win")
        || eq_ignore_case(t, "Windows")
        || eq_ignore_case(t, "Meta")
        || eq_ignore_case(t, "Cmd")
        || eq_ignore_case(t, "Command")
    {
        Some(MOD_WIN)
    } else {
        None
    }
}

fn parse_key(token: &str) -> Option<(u32, String)> {
    let t = token.trim();
    let bytes = t.as_bytes();
    if bytes.len() == 1 {
        let ch = bytes[0].to_ascii_uppercase();
        if ch.is_ascii_uppercase() || ch.is_ascii_digit() {
            return Some((u32::from(ch), (ch as char).to_string()));
        }
    }

    if (2..=3).contains(&bytes.len()) && (bytes[0] == b'F' || bytes[0] == b'f') {
        if bytes[1..].iter().all(|b| b.is_ascii_digit()) {
            if let Ok(num) = t[1..].parse::<u32>() {
                if (1..=24).contains(&num) {
                    return Some((0x70 + num - 1, format!("F{num}")));
                }
            }
        }
    }

    const NAMED_KEYS: &[(&str, u32)] = &[
        ("Space", 0x20),
        ("Tab", 0x09),
        ("Enter", 0x0D),
        ("Return", 0x0D),
        ("Escape", 0x1B),
        ("Esc", 0x1B),
        ("Backspace", 0x08),
        ("Delete", 0x2E),
        ("Del", 0x2E),
        ("Insert", 0x2D),
        ("Ins", 0x2D),
        ("Home", 0x24),
        ("End", 0x23),
        ("PageUp", 0x21),
        ("PgUp", 0x21),
        ("PageDown", 0x22),
        ("PgDn", 0x22),
        ("Left", 0x25),
        ("Up", 0x26),
        ("Right", 0x27),
        ("Down", 0x28),
        ("OemComma", 0xBC),
        ("OemPeriod", 0xBE),
        ("OemMinus", 0xBD),
        ("OemPlus", 0xBB),
        ("OemOpenBrackets", 0xDB),
        ("OemCloseBrackets", 0xDD),
        ("OemSemicolon", 0xBA),
        ("OemQuotes", 0xDE),
        ("OemQuestion", 0xBF),
        ("OemPipe", 0xDC),
        ("OemTilde", 0xC0),
    ];

    for &(name, vk) in NAMED_KEYS {
        if eq_ignore_case(t, name) {
            let canonical = match name {
                "Esc" => "Escape",
                "Return" => "Enter",
                "Del" => "Delete",
                "Ins" => "Insert",
                "PgUp" => "PageUp",
                "PgDn" => "PageDown",
                other => other,
            };
            return Some((vk, canonical.to_string()));
        }
    }
    None
}

fn format_normalized_gesture(modifiers: u32, key: &str) -> String {
    let mut parts = Vec::with_capacity(5);
    if (modifiers & MOD_CONTROL) == MOD_CONTROL {
        parts.push("Ctrl");
    }
    if (modifiers & MOD_ALT) == MOD_ALT {
        parts.push("Alt");
    }
    if (modifiers & MOD_SHIFT) == MOD_SHIFT {
        parts.push("Shift");
    }
    if (modifiers & MOD_WIN) == MOD_WIN {
        parts.push("Win");
    }
    parts.push(key);
    parts.join("+")
}

struct HotkeyInner {
    cache: Option<HotkeyStoreSnapshot>,
    preserved_corrupt: HashSet<PathBuf>,
}

/// Thread-safe synchronous store for `state/hotkeys.json`.
pub struct HotkeyStore {
    path: PathBuf,
    inner: Mutex<HotkeyInner>,
}

impl HotkeyStore {
    pub fn new(state_dir: &Path) -> Self {
        Self {
            path: state_dir.join("hotkeys.json"),
            inner: Mutex::new(HotkeyInner {
                cache: None,
                preserved_corrupt: HashSet::new(),
            }),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn snapshot(&self) -> Result<HotkeyStoreSnapshot> {
        let mut guard = self.inner.lock().unwrap();
        Ok(self.load_locked(&mut guard)?.clone())
    }

    pub fn get(&self, module_id: &str, hotkey_id: &str) -> Result<Option<HotkeyOverride>> {
        let mut guard = self.inner.lock().unwrap();
        let snap = self.load_locked(&mut guard)?;
        Ok(snap
            .overrides
            .iter()
            .find(|item| {
                eq_ignore_case(&item.module_id, module_id)
                    && eq_ignore_case(&item.hotkey_id, hotkey_id)
            })
            .cloned())
    }

    pub fn set(
        &self,
        module_id: &str,
        hotkey_id: &str,
        gesture: &str,
        disabled: bool,
        command_args_json: &str,
    ) -> Result<HotkeyStoreSnapshot> {
        let mut guard = self.inner.lock().unwrap();
        let current = self.load_locked(&mut guard)?.clone();

        let previous_extra = current
            .overrides
            .iter()
            .find(|item| {
                eq_ignore_case(&item.module_id, module_id)
                    && eq_ignore_case(&item.hotkey_id, hotkey_id)
            })
            .map(|item| item.extra.clone())
            .unwrap_or_default();

        let mut overrides: Vec<HotkeyOverride> = current
            .overrides
            .into_iter()
            .filter(|item| {
                !eq_ignore_case(&item.module_id, module_id)
                    || !eq_ignore_case(&item.hotkey_id, hotkey_id)
            })
            .collect();
        overrides.push(HotkeyOverride {
            module_id: module_id.to_owned(),
            hotkey_id: hotkey_id.to_owned(),
            gesture: gesture.trim().to_owned(),
            disabled,
            command_args_json: if command_args_json.trim().is_empty() {
                "{}".to_string()
            } else {
                command_args_json.to_owned()
            },
            bindings: None,
            use_default_bindings: false,
            extra: previous_extra,
        });
        overrides.sort_by(|a, b| {
            cmp_ignore_case(&a.module_id, &b.module_id)
                .then_with(|| cmp_ignore_case(&a.hotkey_id, &b.hotkey_id))
        });

        let legacy_id = legacy_shortcut_id(module_id, hotkey_id);
        let shortcuts = current
            .shortcuts
            .into_iter()
            .filter(|item| !eq_ignore_case(&item.id, &legacy_id))
            .collect();

        let next = HotkeyStoreSnapshot {
            revision: current.revision + 1,
            overrides,
            updated_at: now_utc_rfc3339(),
            shortcuts,
            extra: current.extra,
        };
        atomic_write_json(&self.path, &next)?;
        guard.cache = Some(next.clone());
        Ok(next)
    }

    pub fn reset(&self, module_id: &str, hotkey_id: &str) -> Result<HotkeyStoreSnapshot> {
        let mut guard = self.inner.lock().unwrap();
        let current = self.load_locked(&mut guard)?.clone();

        let overrides = current
            .overrides
            .into_iter()
            .filter(|item| {
                !eq_ignore_case(&item.module_id, module_id)
                    || !eq_ignore_case(&item.hotkey_id, hotkey_id)
            })
            .collect();
        let legacy_id = legacy_shortcut_id(module_id, hotkey_id);
        let shortcuts = current
            .shortcuts
            .into_iter()
            .filter(|item| !eq_ignore_case(&item.id, &legacy_id))
            .collect();

        let next = HotkeyStoreSnapshot {
            revision: current.revision + 1,
            overrides,
            updated_at: now_utc_rfc3339(),
            shortcuts,
            extra: current.extra,
        };
        atomic_write_json(&self.path, &next)?;
        guard.cache = Some(next.clone());
        Ok(next)
    }

    /// Project legacy overrides and action-level overrides into [`ShortcutConfiguration`],
    /// matching `HotkeyStore.ReadShortcuts`.
    pub fn read_shortcuts(&self) -> Result<ShortcutConfiguration> {
        let mut guard = self.inner.lock().unwrap();
        let snap = self.load_locked(&mut guard)?;
        Ok(project_shortcuts(snap))
    }

    /// Apply one atomic shortcut editor transaction matching `HotkeyStore.UpdateShortcuts`.
    pub fn update_shortcuts(
        &self,
        expected_revision: u64,
        edits: &[ShortcutEdit],
        definitions: &[ShortcutDefinitionRef],
    ) -> Result<ShortcutConfiguration> {
        let mut guard = self.inner.lock().unwrap();
        let current = self.load_locked(&mut guard)?.clone();

        if current.revision != expected_revision {
            return Err(StorageError::SettingsConflict {
                module_id: SHORTCUTS_SETTINGS_MODULE_ID.to_string(),
                current_revision: current.revision,
                expected_revision,
            });
        }

        let mut seen_ids: Vec<&str> = Vec::with_capacity(edits.len());
        for edit in edits {
            if edit.id.trim().is_empty() {
                return Err(StorageError::invalid_input("An action ID is required."));
            }
            if seen_ids.iter().any(|id| eq_ignore_case(id, &edit.id)) {
                return Err(StorageError::invalid_input(
                    "The import contains duplicate action IDs.",
                ));
            }
            seen_ids.push(&edit.id);
        }

        let mut legacy = current.overrides;
        let mut local = current.shortcuts;

        for edit in edits {
            let mut normalized_bindings: Vec<ShortcutBinding> = Vec::new();
            for binding in &edit.bindings {
                let platform = if binding.platform.trim().is_empty() {
                    "all".to_string()
                } else {
                    binding.platform.to_ascii_lowercase()
                };
                if !matches!(platform.as_str(), "all" | "windows" | "linux" | "macos") {
                    return Err(StorageError::invalid_input(format!(
                        "Unknown platform: {platform}"
                    )));
                }
                let gesture = normalize_gesture(&binding.gesture)?;
                let candidate = ShortcutBinding {
                    gesture,
                    platform,
                    extra: binding.extra.clone(),
                };
                if !normalized_bindings
                    .iter()
                    .any(|existing| existing.gesture == candidate.gesture && existing.platform == candidate.platform)
                {
                    normalized_bindings.push(candidate);
                }
            }

            let previous = legacy
                .iter()
                .find(|item| eq_ignore_case(&legacy_shortcut_id(&item.module_id, &item.hotkey_id), &edit.id))
                .cloned();
            let definition = definitions
                .iter()
                .find(|item| eq_ignore_case(&item.id, &edit.id));

            let module_id = definition
                .map(|d| d.legacy_module_id.as_str())
                .filter(|s| !s.is_empty())
                .or_else(|| previous.as_ref().map(|p| p.module_id.as_str()))
                .unwrap_or("")
                .to_owned();
            let hotkey_id = definition
                .map(|d| d.legacy_hotkey_id.as_str())
                .filter(|s| !s.is_empty())
                .or_else(|| previous.as_ref().map(|p| p.hotkey_id.as_str()))
                .unwrap_or("")
                .to_owned();

            local.retain(|item| !eq_ignore_case(&item.id, &edit.id));
            legacy.retain(|item| !eq_ignore_case(&legacy_shortcut_id(&item.module_id, &item.hotkey_id), &edit.id));

            if edit.reset {
                if let Some(prev) = previous {
                    if !prev.command_args_json.trim().is_empty() && prev.command_args_json != "{}" {
                        legacy.push(HotkeyOverride {
                            gesture: String::new(),
                            disabled: false,
                            bindings: None,
                            use_default_bindings: true,
                            ..prev
                        });
                    }
                }
                continue;
            }

            if !module_id.is_empty() && !hotkey_id.is_empty() {
                let primary = normalized_bindings
                    .first()
                    .map(|b| b.gesture.clone())
                    .unwrap_or_default();
                let args = previous
                    .as_ref()
                    .map(|p| p.command_args_json.clone())
                    .unwrap_or_else(|| "{}".to_string());
                legacy.push(HotkeyOverride {
                    module_id,
                    hotkey_id,
                    gesture: primary,
                    disabled: edit.disabled,
                    command_args_json: args,
                    bindings: Some(normalized_bindings),
                    use_default_bindings: false,
                    extra: previous.map(|p| p.extra).unwrap_or_default(),
                });
            } else {
                // Preserve uninstalled tools during import.
                local.push(ShortcutOverride {
                    id: edit.id.clone(),
                    bindings: normalized_bindings,
                    disabled: edit.disabled,
                    extra: BTreeMap::new(),
                });
            }
        }

        legacy.sort_by(|a, b| a.module_id.cmp(&b.module_id).then_with(|| a.hotkey_id.cmp(&b.hotkey_id)));
        local.sort_by(|a, b| a.id.cmp(&b.id));

        let next = HotkeyStoreSnapshot {
            revision: current.revision + 1,
            overrides: legacy,
            updated_at: now_utc_rfc3339(),
            shortcuts: local,
            extra: current.extra,
        };
        atomic_write_json(&self.path, &next)?;
        let projected = project_shortcuts(&next);
        guard.cache = Some(next);
        Ok(projected)
    }

    pub(crate) fn clear_cache(&self) {
        let mut guard = self.inner.lock().unwrap();
        guard.cache = None;
        guard.preserved_corrupt.clear();
    }

    fn load_locked<'a>(&self, guard: &'a mut HotkeyInner) -> Result<&'a HotkeyStoreSnapshot> {
        if guard.cache.is_none() {
            let loaded = match fs::read(&self.path) {
                Ok(bytes) => self.parse_and_validate(guard, &bytes)?,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => HotkeyStoreSnapshot {
                    revision: 0,
                    overrides: Vec::new(),
                    updated_at: now_utc_rfc3339(),
                    shortcuts: Vec::new(),
                    extra: BTreeMap::new(),
                },
                Err(source) => return Err(StorageError::io(&self.path, source)),
            };
            guard.cache = Some(loaded);
        }
        Ok(guard.cache.as_ref().unwrap())
    }

    fn parse_and_validate(
        &self,
        guard: &mut HotkeyInner,
        bytes: &[u8],
    ) -> Result<HotkeyStoreSnapshot> {
        let slice = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
        let text = match std::str::from_utf8(slice) {
            Ok(t) => t,
            Err(err) => {
                let preserved_to = self.preserve_once(guard);
                return Err(StorageError::CorruptData {
                    path: self.path.clone(),
                    preserved_to,
                    message: format!("hotkeys.json is not valid UTF-8: {err}"),
                });
            }
        };

        let value: Value = match serde_json::from_str(text) {
            Ok(v) => v,
            Err(err) => {
                let preserved_to = self.preserve_once(guard);
                return Err(StorageError::CorruptData {
                    path: self.path.clone(),
                    preserved_to,
                    message: err.to_string(),
                });
            }
        };

        let Some(obj) = value.as_object() else {
            let preserved_to = self.preserve_once(guard);
            return Err(StorageError::CorruptData {
                path: self.path.clone(),
                preserved_to,
                message: "hotkeys.json is not a settings object; its bytes have been left untouched."
                    .to_string(),
            });
        };

        // Match HotkeyStore.Load: Overrides must be a non-null array with no null entries;
        // Shortcuts may be omitted (legacy v1), but if present must be a non-null array with no nulls.
        let overrides_val = obj.get("Overrides").or_else(|| obj.get("overrides"));
        let overrides_ok = matches!(overrides_val, Some(Value::Array(arr)) if arr.iter().all(|item| item.is_object()));
        let shortcuts_val = obj.get("Shortcuts").or_else(|| obj.get("shortcuts"));
        let shortcuts_ok = match shortcuts_val {
            None => true,
            Some(Value::Array(arr)) => arr.iter().all(|item| item.is_object()),
            Some(_) => false,
        };
        if !overrides_ok || !shortcuts_ok {
            let preserved_to = self.preserve_once(guard);
            return Err(StorageError::CorruptData {
                path: self.path.clone(),
                preserved_to,
                message:
                    "hotkeys.json contains an invalid override list; its bytes have been left untouched."
                        .to_string(),
            });
        }

        serde_json::from_value(value).map_err(|err| {
            let preserved_to = self.preserve_once(guard);
            StorageError::CorruptData {
                path: self.path.clone(),
                preserved_to,
                message: err.to_string(),
            }
        })
    }

    fn preserve_once(&self, guard: &mut HotkeyInner) -> Option<PathBuf> {
        if guard.preserved_corrupt.contains(&self.path) {
            return None;
        }
        let copy = preserve_unreadable_copy(&self.path).ok().flatten();
        guard.preserved_corrupt.insert(self.path.clone());
        copy
    }
}

fn project_shortcuts(snapshot: &HotkeyStoreSnapshot) -> ShortcutConfiguration {
    let mut combined: Vec<ShortcutOverride> = Vec::new();
    for item in &snapshot.overrides {
        if !item.use_default_bindings
            && (item.bindings.is_some() || !item.gesture.trim().is_empty() || item.disabled)
        {
            let id = legacy_shortcut_id(&item.module_id, &item.hotkey_id);
            if combined.iter().any(|existing| eq_ignore_case(&existing.id, &id)) {
                continue;
            }
            let bindings = item
                .bindings
                .clone()
                .unwrap_or_else(|| vec![ShortcutBinding::new(item.gesture.clone(), "all")]);
            combined.push(ShortcutOverride {
                id,
                bindings,
                disabled: item.disabled,
                extra: BTreeMap::new(),
            });
        }
    }
    for item in &snapshot.shortcuts {
        if combined
            .iter()
            .any(|existing| eq_ignore_case(&existing.id, &item.id))
        {
            continue;
        }
        combined.push(item.clone());
    }
    ShortcutConfiguration {
        revision: snapshot.revision,
        overrides: combined,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::timestamp::unique_hex_id;

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "mpt-storage-hotkeys-{label}-{}",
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
    fn gesture_normalization_matches_dotnet() {
        assert_eq!(normalize_gesture("control+shift+esc").unwrap(), "Ctrl+Shift+Escape");
        assert_eq!(normalize_gesture("cmd+k").unwrap(), "Win+K");
        assert_eq!(normalize_gesture("alt+pgdn").unwrap(), "Alt+PageDown");
        assert_eq!(parse_gesture("f12", false).unwrap().virtual_key, 0x7B);
        assert!(parse_gesture("K", true).is_err());
        assert!(parse_gesture("Ctrl+A+B", false).is_err());
    }

    #[test]
    fn transactional_update_conflict_reset_and_unknown_fields() {
        let dir = TestDir::new("tx");
        let path = dir.0.join("hotkeys.json");
        fs::write(
            &path,
            r#"{
  "Revision": 1,
  "Overrides": [
    {
      "ModuleId": "paste",
      "HotkeyId": "upload",
      "Gesture": "Ctrl+Shift+V",
      "Disabled": false,
      "CommandArgsJson": "{\"target\":\"dev\"}",
      "FutureField": "kept"
    }
  ],
  "UpdatedAt": "2026-01-01T00:00:00.0000000+00:00",
  "TopLevelExtra": 99
}"#,
        )
        .unwrap();

        let store = HotkeyStore::new(&dir.0);
        let conflict = store
            .update_shortcuts(0, &[], &[])
            .unwrap_err();
        assert_eq!(conflict.error_code(), Some("MPT_SETTINGS_CONFLICT"));

        let defs = vec![ShortcutDefinitionRef {
            id: "paste.upload".to_string(),
            legacy_module_id: "paste".to_string(),
            legacy_hotkey_id: "upload".to_string(),
        }];
        let cfg = store
            .update_shortcuts(
                1,
                &[
                    ShortcutEdit {
                        id: "paste.upload".to_string(),
                        bindings: vec![ShortcutBinding::new("control+alt+v", "Windows")],
                        disabled: false,
                        reset: false,
                    },
                    ShortcutEdit {
                        id: "uninstalled.action".to_string(),
                        bindings: vec![ShortcutBinding::new("cmd+p", "macos")],
                        disabled: false,
                        reset: false,
                    },
                ],
                &defs,
            )
            .unwrap();
        assert_eq!(cfg.revision, 2);
        assert_eq!(cfg.overrides.len(), 2);

        let disk: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(disk["TopLevelExtra"], 99);
        assert_eq!(disk["Overrides"][0]["FutureField"], "kept");
        assert_eq!(disk["Overrides"][0]["Gesture"], "Ctrl+Alt+V");

        // Resetting a legacy override with non-empty CommandArgsJson preserves args via UseDefaultBindings.
        let reset_cfg = store
            .update_shortcuts(
                2,
                &[ShortcutEdit {
                    id: "paste.upload".to_string(),
                    bindings: vec![],
                    disabled: false,
                    reset: true,
                }],
                &defs,
            )
            .unwrap();
        assert_eq!(reset_cfg.revision, 3);
        let kept = store.get("paste", "upload").unwrap().unwrap();
        assert!(kept.use_default_bindings);
        assert_eq!(kept.command_args_json, r#"{"target":"dev"}"#);
    }

    #[test]
    fn invalid_hotkeys_json_leaves_bytes_untouched() {
        let dir = TestDir::new("invalid");
        let path = dir.0.join("hotkeys.json");
        let raw = br#"{"Revision":1,"Overrides":[],"Shortcuts":null,"UpdatedAt":"2026-01-01T00:00:00Z"}"#;
        fs::write(&path, raw).unwrap();

        let store = HotkeyStore::new(&dir.0);
        assert!(matches!(
            store.read_shortcuts().unwrap_err(),
            StorageError::CorruptData { .. }
        ));
        assert_eq!(fs::read(&path).unwrap(), raw);
    }
}
