//! Runtime data directory layout, path derivation, and filename sanitization.
//!
//! Mirrors `MyPowerTools.Runtime.RuntimePaths` and the path conventions used by
//! `SettingsStore`, `ModuleStateStore`, `HotkeyStore`, `RuntimeProcessPolicyStore`,
//! `ModuleEventStore`, `LogRouter`, `ShellToolPreferencesStore`, and
//! `ShellAppearanceService`.

use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::error::{Result, StorageError};

/// Standard subdirectories under the MyPowerTools data root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimePaths {
    pub root: PathBuf,
    pub settings: PathBuf,
    pub logs: PathBuf,
    pub state: PathBuf,
    pub packages: PathBuf,
}

impl RuntimePaths {
    /// Construct the layout for `root` without touching the filesystem.
    pub fn new(root: PathBuf) -> Self {
        let settings = root.join("settings");
        let logs = root.join("logs");
        let state = root.join("state");
        let packages = root.join("packages");
        Self {
            root,
            settings,
            logs,
            state,
            packages,
        }
    }

    /// Construct the layout and eagerly create all standard directories,
    /// matching `RuntimePaths.Create(root)`.
    pub fn create(root: PathBuf) -> Result<Self> {
        let paths = Self::new(root);
        paths.ensure_dirs()?;
        Ok(paths)
    }

    /// Ensure `root`, `settings`, `logs`, `state`, and `packages` exist.
    pub fn ensure_dirs(&self) -> Result<()> {
        for dir in [
            &self.root,
            &self.settings,
            &self.logs,
            &self.state,
            &self.packages,
        ] {
            fs::create_dir_all(dir).map_err(|source| StorageError::io(dir, source))?;
        }
        Ok(())
    }

    /// Resolve the default platform data root (`MPT_DATA_ROOT` override, then
    /// OS local application data directory joined with `MyPowerTools`) without
    /// reading or creating any files.
    pub fn default_data_root() -> Option<PathBuf> {
        let target_os = if cfg!(windows) {
            "windows"
        } else if cfg!(target_os = "macos") {
            "macos"
        } else {
            "unix"
        };
        Self::resolve_default_data_root_with(target_os, |key| std::env::var(key).ok())
    }

    /// Pure, testable variant of [`Self::default_data_root`].
    pub fn resolve_default_data_root_with<F>(target_os: &str, mut env_get: F) -> Option<PathBuf>
    where
        F: FnMut(&str) -> Option<String>,
    {
        if let Some(override_root) = env_get("MPT_DATA_ROOT") {
            let trimmed = override_root.trim();
            if !trimmed.is_empty() {
                return Some(PathBuf::from(trimmed));
            }
        }

        match target_os {
            "windows" => {
                if let Some(local) = env_get("LOCALAPPDATA") {
                    let trimmed = local.trim();
                    if !trimmed.is_empty() {
                        return Some(PathBuf::from(trimmed).join("MyPowerTools"));
                    }
                }
                if let Some(profile) = env_get("USERPROFILE") {
                    let trimmed = profile.trim();
                    if !trimmed.is_empty() {
                        return Some(
                            PathBuf::from(trimmed)
                                .join("AppData")
                                .join("Local")
                                .join("MyPowerTools"),
                        );
                    }
                }
                None
            }
            "macos" => {
                let home = env_get("HOME")?;
                let trimmed = home.trim();
                if trimmed.is_empty() {
                    return None;
                }
                Some(
                    PathBuf::from(trimmed)
                        .join("Library")
                        .join("Application Support")
                        .join("MyPowerTools"),
                )
            }
            _ => {
                if let Some(xdg) = env_get("XDG_DATA_HOME") {
                    let trimmed = xdg.trim();
                    if trimmed.starts_with('/') {
                        return Some(PathBuf::from(trimmed).join("MyPowerTools"));
                    }
                }
                let home = env_get("HOME")?;
                let trimmed = home.trim();
                if trimmed.is_empty() {
                    return None;
                }
                Some(
                    PathBuf::from(trimmed)
                        .join(".local")
                        .join("share")
                        .join("MyPowerTools"),
                )
            }
        }
    }

    /// `settings/{module_id}.settings.json`
    pub fn module_settings_path(&self, module_id: &str) -> Result<PathBuf> {
        validate_id_segment(module_id, "module_id")?;
        Ok(self.settings.join(format!("{module_id}.settings.json")))
    }

    /// `settings/{module_id}.settings.json.bak`
    pub fn module_settings_backup_path(&self, module_id: &str) -> Result<PathBuf> {
        validate_id_segment(module_id, "module_id")?;
        Ok(self.settings.join(format!("{module_id}.settings.json.bak")))
    }

    /// `settings/tool-directories.json`
    pub fn tool_directories_path(&self) -> PathBuf {
        self.settings.join("tool-directories.json")
    }

    /// `custom-tools`
    pub fn custom_tools_dir(&self) -> PathBuf {
        self.root.join("custom-tools")
    }

    /// `state/modules.enabled.json`
    pub fn modules_enabled_path(&self) -> PathBuf {
        self.state.join("modules.enabled.json")
    }

    /// `state/hotkeys.json`
    pub fn hotkeys_path(&self) -> PathBuf {
        self.state.join("hotkeys.json")
    }

    /// `state/tool-preferences.json`
    pub fn tool_preferences_path(&self) -> PathBuf {
        self.state.join("tool-preferences.json")
    }

    /// `state/shell-preferences.json`
    pub fn shell_preferences_path(&self) -> PathBuf {
        self.state.join("shell-preferences.json")
    }

    /// `state/labels.json`
    pub fn labels_path(&self) -> PathBuf {
        self.state.join("labels.json")
    }

    /// `state/notification-read-state.json`
    pub fn notification_read_state_path(&self) -> PathBuf {
        self.state.join("notification-read-state.json")
    }

    /// `state/notification-history.jsonl`
    pub fn notification_history_path(&self) -> PathBuf {
        self.state.join("notification-history.jsonl")
    }

    /// `state/dev-source-mappings.json`
    pub fn dev_source_mappings_path(&self) -> PathBuf {
        self.state.join("dev-source-mappings.json")
    }

    /// `state/mac-window-memory`
    pub fn mac_window_memory_path(&self) -> PathBuf {
        self.state.join("mac-window-memory")
    }

    /// `state/mac-exit-ui-on-close`
    pub fn mac_exit_ui_on_close_path(&self) -> PathBuf {
        self.state.join("mac-exit-ui-on-close")
    }

    /// `state/legacy-migration-state.json`
    pub fn legacy_migration_state_path(&self) -> PathBuf {
        self.state.join("legacy-migration-state.json")
    }

    /// `state/runtime.process-policies.json`
    pub fn process_policies_path(&self) -> PathBuf {
        self.state.join("runtime.process-policies.json")
    }

    /// `state/module-events`
    pub fn module_events_dir(&self) -> PathBuf {
        self.state.join("module-events")
    }

    /// `state/module-events/cursors.json`
    pub fn module_event_cursors_path(&self) -> PathBuf {
        self.module_events_dir().join("cursors.json")
    }

    /// `state/module-events/{safe_file_name(module_id)}.jsonl`
    pub fn module_event_history_path(&self, module_id: &str) -> PathBuf {
        self.module_events_dir()
            .join(format!("{}.jsonl", safe_file_name(module_id)))
    }

    /// `logs/{sanitize_log_name(module_id)}.jsonl`
    pub fn module_log_path(&self, module_id: &str) -> PathBuf {
        self.logs
            .join(format!("{}.jsonl", sanitize_log_name(module_id)))
    }

    /// `state/backups`
    pub fn backups_dir(&self) -> PathBuf {
        self.state.join("backups")
    }

    /// `state/modules`
    pub fn modules_data_root(&self) -> PathBuf {
        self.state.join("modules")
    }

    /// `state/tools`
    pub fn tools_data_root(&self) -> PathBuf {
        self.state.join("tools")
    }

    /// `state/tools/{tool_id}`
    pub fn tool_data_dir(&self, tool_id: &str) -> Result<PathBuf> {
        validate_id_segment(tool_id, "tool_id")?;
        Ok(self.tools_data_root().join(tool_id))
    }

    /// `state/modules/{module_id}/data`
    pub fn module_data_dir(&self, module_id: &str) -> Result<PathBuf> {
        validate_id_segment(module_id, "module_id")?;
        Ok(self.modules_data_root().join(module_id).join("data"))
    }

    /// `state/modules/{module_id}/cache`
    pub fn module_cache_dir(&self, module_id: &str) -> Result<PathBuf> {
        validate_id_segment(module_id, "module_id")?;
        Ok(self.state.join("modules").join(module_id).join("cache"))
    }

    /// `logs/{module_id}`
    pub fn module_log_dir(&self, module_id: &str) -> Result<PathBuf> {
        validate_id_segment(module_id, "module_id")?;
        Ok(self.logs.join(module_id))
    }

    /// Resolve a relative path under `root` (rejecting traversal outside `root`),
    /// or return an absolute path unchanged.
    pub fn resolve_path(&self, path: &Path) -> Result<PathBuf> {
        if path.is_absolute() {
            return Ok(path.to_path_buf());
        }
        let mut depth: usize = 0;
        let mut clean = PathBuf::new();
        for comp in path.components() {
            match comp {
                Component::CurDir => {}
                Component::Normal(part) => {
                    clean.push(part);
                    depth += 1;
                }
                Component::ParentDir => {
                    if depth == 0 {
                        return Err(StorageError::invalid_input(format!(
                            "relative path escapes storage root: '{}'",
                            path.display()
                        )));
                    }
                    clean.pop();
                    depth -= 1;
                }
                Component::Prefix(_) | Component::RootDir => {
                    return Err(StorageError::invalid_input(format!(
                        "unexpected path prefix in relative path: '{}'",
                        path.display()
                    )));
                }
            }
        }
        if clean.as_os_str().is_empty() {
            return Err(StorageError::invalid_input("storage path cannot be empty."));
        }
        Ok(self.root.join(clean))
    }
}

/// Validate that an identifier is safe to use as a single path component.
pub fn validate_id_segment(id: &str, kind: &str) -> Result<()> {
    if id.trim().is_empty() {
        return Err(StorageError::invalid_input(format!("{kind} cannot be empty.")));
    }
    if id == "." || id == ".." {
        return Err(StorageError::invalid_input(format!(
            "{kind} cannot be '.' or '..'."
        )));
    }
    if id.chars().any(|ch| {
        matches!(
            ch,
            '/' | '\\' | ':' | '\0' | '<' | '>' | '"' | '|' | '?' | '*'
        ) || ch.is_control()
    }) {
        return Err(StorageError::invalid_input(format!(
            "{kind} '{id}' contains invalid path characters."
        )));
    }
    if id.ends_with('.') || id.ends_with(' ') {
        return Err(StorageError::invalid_input(format!(
            "{kind} '{id}' cannot end with a dot or space."
        )));
    }
    Ok(())
}

/// Sanitize a module ID for log filenames, matching `LogRouter.Sanitize`.
/// Keeps alphanumeric characters, `.`, and `-`; replaces everything else with `_`.
pub fn sanitize_log_name(value: &str) -> String {
    if value.is_empty() {
        return "_".to_string();
    }
    let sanitized: String = value
        .chars()
        .map(|ch| {
            if ch.is_alphanumeric() || ch == '.' || ch == '-' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    if sanitized == "." || sanitized == ".." {
        sanitized.replace('.', "_")
    } else {
        sanitized
    }
}

/// Sanitize a module ID for event history filenames, matching `ModuleEventStore.SafeFileName`
/// across both Windows and Unix.
pub fn safe_file_name(value: &str) -> String {
    if value.is_empty() {
        return "_".to_string();
    }
    let sanitized: String = value
        .chars()
        .map(|ch| {
            if ch.is_control()
                || matches!(
                    ch,
                    '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*'
                )
            {
                '_'
            } else {
                ch
            }
        })
        .collect();
    if sanitized == "." || sanitized == ".." {
        sanitized.replace('.', "_")
    } else {
        sanitized
    }
}

/// Return `true` when `candidate` is lexically inside `root`.
/// On Windows, prefix comparison is ASCII case-insensitive.
pub fn is_within(root: &Path, candidate: &Path) -> bool {
    let mut root_parts = root.components();
    let mut cand_parts = candidate.components();
    loop {
        match (root_parts.next(), cand_parts.next()) {
            (None, Some(_)) => return true,
            (None, None) => return false,
            (Some(_), None) => return false,
            (Some(r), Some(c)) => {
                if !components_equal(r, c) {
                    return false;
                }
            }
        }
    }
}

fn components_equal(a: Component<'_>, b: Component<'_>) -> bool {
    if cfg!(windows) {
        a.as_os_str()
            .to_string_lossy()
            .eq_ignore_ascii_case(&b.as_os_str().to_string_lossy())
    } else {
        a == b
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_default_roots_for_all_platforms() {
        let win = RuntimePaths::resolve_default_data_root_with("windows", |k| match k {
            "LOCALAPPDATA" => Some("C:\\Users\\demo\\AppData\\Local".to_string()),
            _ => None,
        });
        assert_eq!(
            win,
            Some(PathBuf::from("C:\\Users\\demo\\AppData\\Local").join("MyPowerTools"))
        );

        let mac = RuntimePaths::resolve_default_data_root_with("macos", |k| match k {
            "HOME" => Some("/Users/demo".to_string()),
            _ => None,
        });
        assert_eq!(
            mac,
            Some(
                PathBuf::from("/Users/demo")
                    .join("Library")
                    .join("Application Support")
                    .join("MyPowerTools")
            )
        );

        let linux = RuntimePaths::resolve_default_data_root_with("unix", |k| match k {
            "XDG_DATA_HOME" => Some("/var/data".to_string()),
            "HOME" => Some("/home/demo".to_string()),
            _ => None,
        });
        assert_eq!(linux, Some(PathBuf::from("/var/data").join("MyPowerTools")));

        let overridden = RuntimePaths::resolve_default_data_root_with("macos", |k| match k {
            "MPT_DATA_ROOT" => Some("/tmp/custom-mpt".to_string()),
            "HOME" => Some("/Users/demo".to_string()),
            _ => None,
        });
        assert_eq!(overridden, Some(PathBuf::from("/tmp/custom-mpt")));
    }

    #[test]
    fn sanitizes_names_and_rejects_traversal() {
        assert_eq!(sanitize_log_name("paste-image.v2"), "paste-image.v2");
        assert_eq!(sanitize_log_name("a/b:c"), "a_b_c");
        assert_eq!(sanitize_log_name(".."), "__");
        assert_eq!(safe_file_name("a/b:c*?"), "a_b_c__");
        assert!(validate_id_segment("com.mpt.paste-image", "module_id").is_ok());
        assert!(validate_id_segment("../evil", "module_id").is_err());
        assert!(validate_id_segment("a\\b", "module_id").is_err());
        assert!(validate_id_segment("trailing.", "module_id").is_err());

        let paths = RuntimePaths::new(PathBuf::from("/tmp/mpt-root"));
        assert!(paths.resolve_path(Path::new("../escape.json")).is_err());
        assert!(paths.resolve_path(Path::new("state/../../escape")).is_err());
        assert_eq!(
            paths.resolve_path(Path::new("state/custom.json")).unwrap(),
            PathBuf::from("/tmp/mpt-root").join("state").join("custom.json")
        );
    }
}
