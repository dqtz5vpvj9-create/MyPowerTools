use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, anyhow};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;

use crate::model::{
    ERR_VALIDATION_FAILED, MAX_HISTORY_JSONL_BYTES, MAX_HISTORY_RETENTION,
    MIN_HISTORY_RETENTION, ModuleSettings, RemoteCommandDefinition, RemoteCommandHistoryItem,
    RemoteCommandsSettings, format_rfc3339_utc, now_unix_millis, now_unix_secs,
};
use crate::redact::redact_secrets;
use crate::yaml;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone)]
pub struct CatalogSnapshot {
    pub commands: Vec<RemoteCommandDefinition>,
    pub raw_yaml: String,
    pub source: String,
    pub summary: String,
    pub py_tool_count: usize,
    pub file_exists: bool,
}

impl CatalogSnapshot {
    pub fn to_summary_json(&self) -> Value {
        let commands: Vec<Value> = self
            .commands
            .iter()
            .map(|cmd| {
                json!({
                    "id": cmd.id,
                    "label": cmd.label,
                    "description": cmd.description,
                    "type": cmd.command_type,
                    "command": cmd.command,
                })
            })
            .collect();
        json!({
            "summary": self.summary,
            "source": self.source,
            "count": self.commands.len(),
            "commands": commands,
        })
    }
}

#[derive(Debug, Clone)]
pub struct HistorySummary {
    pub available: bool,
    pub mpt_history_count: usize,
    pub desktop_history_count: usize,
    pub legacy_history_available: bool,
    pub history_load_failed: bool,
    pub message: String,
}

impl HistorySummary {
    pub fn to_json(&self) -> Value {
        json!({
            "available": self.available,
            "myPowerToolsHistoryCount": self.mpt_history_count,
            "desktopHistoryCount": self.desktop_history_count,
            "legacyHistoryAvailable": self.legacy_history_available,
            "historyLoadFailed": self.history_load_failed,
            "message": self.message,
        })
    }
}

#[derive(Debug, Clone)]
pub struct RemoteCommandsStore {
    data_dir: PathBuf,
}

impl RemoteCommandsStore {
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            data_dir: data_dir.into(),
        }
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn commands_path(&self) -> PathBuf {
        self.data_dir.join("commands.yaml")
    }

    pub fn settings_path(&self) -> PathBuf {
        self.data_dir.join("settings.json")
    }

    pub fn history_path(&self) -> PathBuf {
        self.data_dir.join("history.json")
    }

    pub fn module_settings_path(&self) -> PathBuf {
        self.data_dir.join("module-settings.json")
    }

    pub fn module_history_path(&self) -> PathBuf {
        self.data_dir.join("remote-command-history.jsonl")
    }

    /// Ensures `<data_dir>` exists and seeds `DEFAULT_COMMANDS_YAML` into `commands.yaml`
    /// on fresh install (matching `RemoteCommandsStore.EnsureInitialized()`).
    pub async fn ensure_initialized(&self) -> Result<bool> {
        tokio::fs::create_dir_all(&self.data_dir)
            .await
            .context("Failed to create Remote Commands data directory")?;
        let local = self.commands_path();
        if !local.is_file() {
            write_atomic(&local, yaml::DEFAULT_COMMANDS_YAML).await?;
            return Ok(true);
        }
        Ok(false)
    }

    /// Reads the workspace catalog, seeding `DEFAULT_COMMANDS_YAML` into `commands.yaml`
    /// on fresh install (matching `RemoteCommandsStore.EnsureInitialized()`).
    pub async fn load_workspace_catalog(&self, configured_path: Option<&str>) -> CatalogSnapshot {
        if let Some(explicit) = configured_path {
            let path = PathBuf::from(explicit);
            if path.is_file() {
                return self.read_catalog_from_path(&path, "host-settings").await;
            }
        }

        let local = self.commands_path();
        if !local.is_file() {
            let _ = self.ensure_initialized().await;
        }
        if local.is_file() {
            return self.read_catalog_from_path(&local, "mpt-shared-data").await;
        }

        let commands = yaml::parse_commands(yaml::DEFAULT_COMMANDS_YAML);
        let py_tool_count = commands
            .iter()
            .filter(|cmd| cmd.command_type.eq_ignore_ascii_case("py"))
            .count();
        CatalogSnapshot {
            summary: format!(
                "{} command(s) loaded from built-in default template (not yet saved).",
                commands.len()
            ),
            commands,
            raw_yaml: yaml::DEFAULT_COMMANDS_YAML.to_owned(),
            source: "default-template".to_owned(),
            py_tool_count,
            file_exists: false,
        }
    }

    /// Reads the module catalog strictly from configured path or `<root>/commands.yaml`.
    /// Does not seed defaults when missing, matching `AndroidToolsRemoteCommandsModule`.
    pub async fn load_module_catalog(&self, configured_path: Option<&str>) -> CatalogSnapshot {
        if let Some(explicit) = configured_path {
            let path = PathBuf::from(explicit);
            if path.is_file() {
                return self.read_catalog_from_path(&path, "host-settings").await;
            }
        }

        let local = self.commands_path();
        if local.is_file() {
            return self.read_catalog_from_path(&local, "mpt-shared-data").await;
        }

        CatalogSnapshot {
            commands: Vec::new(),
            raw_yaml: String::new(),
            source: "missing".to_owned(),
            summary: "commands.yaml was not found in configured or tool data locations.".to_owned(),
            py_tool_count: 0,
            file_exists: false,
        }
    }

    async fn read_catalog_from_path(&self, path: &Path, source: &str) -> CatalogSnapshot {
        match tokio::fs::read_to_string(path).await {
            Ok(content) => {
                let commands = yaml::parse_commands(&content);
                let py_tool_count = commands
                    .iter()
                    .filter(|cmd| cmd.command_type.eq_ignore_ascii_case("py"))
                    .count();
                CatalogSnapshot {
                    summary: format!("{} command(s) imported from {source}.", commands.len()),
                    commands,
                    raw_yaml: content,
                    source: source.to_owned(),
                    py_tool_count,
                    file_exists: true,
                }
            }
            Err(err) => CatalogSnapshot {
                commands: Vec::new(),
                raw_yaml: String::new(),
                source: source.to_owned(),
                summary: format!("commands.yaml import failed: {}", redact_secrets(&err.to_string())),
                py_tool_count: 0,
                file_exists: true,
            },
        }
    }

    pub async fn save_commands(&self, raw_yaml: &str) -> Result<Vec<RemoteCommandDefinition>> {
        let commands = yaml::try_validate(raw_yaml)
            .map_err(|err| anyhow!("{ERR_VALIDATION_FAILED}: {err}"))?;
        write_atomic(&self.commands_path(), raw_yaml).await?;
        Ok(commands)
    }

    /// Returns `(settings, load_failed, error_message)`.
    /// When `settings.json` exists but cannot be parsed, defaults are returned and the file is
    /// left untouched.
    pub async fn load_settings(&self) -> (RemoteCommandsSettings, bool, Option<String>) {
        let path = self.settings_path();
        if !path.is_file() {
            return (RemoteCommandsSettings::default(), false, None);
        }

        let content = match tokio::fs::read_to_string(&path).await {
            Ok(text) => text,
            Err(err) => {
                return (
                    RemoteCommandsSettings::default(),
                    true,
                    Some(format!(
                        "settings.json could not be read ({}); defaults are used for this session.",
                        redact_secrets(&err.to_string())
                    )),
                );
            }
        };

        let parsed = serde_json::from_str::<Value>(&content)
            .ok()
            .and_then(|value| RemoteCommandsSettings::from_json_value(&value));
        match parsed {
            Some(settings) => (settings, false, None),
            None => (
                RemoteCommandsSettings::default(),
                true,
                Some(
                    "settings.json could not be parsed; defaults are used and the file is left untouched."
                        .to_owned(),
                ),
            ),
        }
    }

    pub async fn save_settings(
        &self,
        settings: &RemoteCommandsSettings,
    ) -> Result<RemoteCommandsSettings> {
        let normalized = settings.normalized();
        let text = serde_json::to_string_pretty(&normalized.to_file_json())
            .context("Failed to serialize settings.json")?;
        write_atomic(&self.settings_path(), &text).await?;
        Ok(normalized)
    }

    pub async fn load_module_settings(&self) -> ModuleSettings {
        let path = self.module_settings_path();
        let Ok(content) = tokio::fs::read_to_string(&path).await else {
            return ModuleSettings::default();
        };
        let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&content) else {
            return ModuleSettings::default();
        };
        ModuleSettings::default().merged(&map)
    }

    pub async fn save_module_settings(&self, settings: &ModuleSettings) -> Result<()> {
        let text = serde_json::to_string_pretty(&settings.to_wire_json())
            .context("Failed to serialize module-settings.json")?;
        write_atomic(&self.module_settings_path(), &text).await
    }

    /// Returns `(items, load_failed, error_message)`.
    /// When `history.json` exists but is invalid or contains incomplete rows, returns empty vec
    /// with `load_failed = true` and leaves the file untouched.
    pub async fn load_history(&self) -> (Vec<RemoteCommandHistoryItem>, bool, Option<String>) {
        let path = self.history_path();
        if !path.is_file() {
            return (Vec::new(), false, None);
        }

        let content = match tokio::fs::read_to_string(&path).await {
            Ok(text) => text,
            Err(err) => {
                return (
                    Vec::new(),
                    true,
                    Some(format!(
                        "history.json could not be read ({}); the file is left untouched until cleared.",
                        redact_secrets(&err.to_string())
                    )),
                );
            }
        };

        let parsed = serde_json::from_str::<Value>(&content)
            .ok()
            .and_then(|value| match value {
                Value::Array(rows) => {
                    let mut items = Vec::with_capacity(rows.len());
                    for row in &rows {
                        items.push(RemoteCommandHistoryItem::from_json_strict(row)?);
                    }
                    Some(items)
                }
                _ => None,
            });

        match parsed {
            Some(items) => (items, false, None),
            None => (
                Vec::new(),
                true,
                Some(
                    "history.json is invalid or incomplete; the file is left untouched until cleared."
                        .to_owned(),
                ),
            ),
        }
    }

    /// Appends a history item at index 0, enforcing retention cap in `10..=5000`.
    /// Skips writing when `history.json` failed to load so corrupt user data is preserved.
    pub async fn append_history(
        &self,
        item: RemoteCommandHistoryItem,
        retention: usize,
    ) -> Result<bool> {
        let (mut items, load_failed, _) = self.load_history().await;
        if load_failed {
            return Ok(false);
        }
        items.insert(0, item);
        let cap = retention.clamp(MIN_HISTORY_RETENTION, MAX_HISTORY_RETENTION);
        if items.len() > cap {
            items.truncate(cap);
        }
        let array: Vec<Value> = items.iter().map(RemoteCommandHistoryItem::to_file_json).collect();
        let text = serde_json::to_string_pretty(&Value::Array(array))
            .context("Failed to serialize history.json")?;
        write_atomic(&self.history_path(), &text).await?;
        Ok(true)
    }

    pub async fn clear_history(&self) -> Result<()> {
        write_atomic(&self.history_path(), "[]").await
    }

    /// Appends a single JSONL record to `remote-command-history.jsonl`, rotating to `.1` at 4 MiB.
    pub async fn append_module_history(
        &self,
        command_id: &str,
        command_type: &str,
        success: bool,
        state: &str,
        error_code: &str,
    ) -> Result<()> {
        tokio::fs::create_dir_all(&self.data_dir)
            .await
            .context("Failed to create data directory")?;
        let path = self.module_history_path();
        if let Ok(meta) = tokio::fs::metadata(&path).await {
            if meta.len() >= MAX_HISTORY_JSONL_BYTES {
                let rotated = self.data_dir.join("remote-command-history.jsonl.1");
                tokio::fs::rename(&path, &rotated)
                    .await
                    .context("Failed to rotate remote-command-history.jsonl")?;
            }
        }

        let entry = json!({
            "time": format_rfc3339_utc(now_unix_secs()),
            "commandId": command_id,
            "type": command_type,
            "success": success,
            "state": state,
            "errorCode": error_code,
        });
        let mut line = serde_json::to_string(&entry)
            .context("Failed to serialize module history entry")?;
        line.push('\n');

        let mut file = tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .await
            .context("Failed to open remote-command-history.jsonl")?;
        file.write_all(line.as_bytes())
            .await
            .context("Failed to append remote-command-history.jsonl")?;
        file.flush().await.ok();
        Ok(())
    }

    pub async fn load_history_summary(&self) -> HistorySummary {
        let jsonl_path = self.module_history_path();
        let mpt_history_count = match tokio::fs::read_to_string(&jsonl_path).await {
            Ok(content) => content.lines().filter(|l| !l.trim().is_empty()).count(),
            Err(_) => 0,
        };
        let (desktop_items, history_load_failed, _) = self.load_history().await;
        let desktop_history_count = desktop_items.len();

        let legacy_db = self.data_dir.join("history.db");
        if legacy_db.is_file() {
            let size = tokio::fs::metadata(&legacy_db)
                .await
                .map(|m| m.len())
                .unwrap_or(0);
            HistorySummary {
                available: true,
                mpt_history_count,
                desktop_history_count,
                legacy_history_available: true,
                history_load_failed,
                message: format!("Legacy history.db discovered in mpt-shared-data; {size} bytes."),
            }
        } else {
            HistorySummary {
                available: mpt_history_count > 0 || desktop_history_count > 0,
                mpt_history_count,
                desktop_history_count,
                legacy_history_available: false,
                history_load_failed,
                message: "No legacy powertool history.db was discovered.".to_owned(),
            }
        }
    }
}

pub fn unique_token_hex() -> String {
    let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id() as u128;
    let nanos = now_unix_millis();
    let mixed = ((nanos & 0xffff_ffff_ffff) << 80)
        ^ ((pid & 0xffff_ffff) << 48)
        ^ (seq as u128);
    format!("{mixed:032x}")
}

/// Writes `content` to a sibling temp file and atomically renames it over `path`, cleaning up the
/// temp file on failure so target files are never left truncated.
pub async fn write_atomic(path: &Path, content: &str) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| anyhow!("Remote Commands data path '{}' has no parent directory.", path.display()))?;
    tokio::fs::create_dir_all(parent)
        .await
        .with_context(|| format!("Failed to create directory '{}'", parent.display()))?;

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("data");
    let temp_path = parent.join(format!(".{file_name}.{}.tmp", unique_token_hex()));

    let write_result = async {
        let mut file = tokio::fs::File::create(&temp_path)
            .await
            .with_context(|| format!("Failed to create temp file '{}'", temp_path.display()))?;
        file.write_all(content.as_bytes())
            .await
            .with_context(|| format!("Failed to write temp file '{}'", temp_path.display()))?;
        file.sync_all()
            .await
            .with_context(|| format!("Failed to sync temp file '{}'", temp_path.display()))?;
        drop(file);
        tokio::fs::rename(&temp_path, path)
            .await
            .with_context(|| format!("Failed to replace '{}'", path.display()))?;
        Ok::<(), anyhow::Error>(())
    }
    .await;

    if write_result.is_err() {
        let _ = tokio::fs::remove_file(&temp_path).await;
    }
    write_result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("mpt-rc-store-{tag}-{}", unique_token_hex()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[tokio::test]
    async fn workspace_load_seeds_default_commands_yaml_on_fresh_root() {
        let dir = temp_dir("seed");
        let store = RemoteCommandsStore::new(&dir);
        let catalog = store.load_workspace_catalog(None).await;
        assert_eq!(catalog.commands.len(), 11);
        assert_eq!(catalog.source, "mpt-shared-data");
        assert!(catalog.file_exists);
        assert!(store.commands_path().is_file());
        assert_eq!(
            tokio::fs::read_to_string(store.commands_path()).await.unwrap(),
            yaml::DEFAULT_COMMANDS_YAML
        );
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn module_catalog_reports_missing_without_seeding() {
        let dir = temp_dir("modmissing");
        let store = RemoteCommandsStore::new(&dir);
        let catalog = store.load_module_catalog(None).await;
        assert_eq!(catalog.source, "missing");
        assert!(catalog.commands.is_empty());
        assert!(!store.commands_path().exists());
    }

    #[tokio::test]
    async fn round_trips_commands_settings_and_history_with_retention() {
        let dir = temp_dir("roundtrip");
        let store = RemoteCommandsStore::new(&dir);

        let saved_cmds = store.save_commands(yaml::DEFAULT_COMMANDS_YAML).await.unwrap();
        assert_eq!(saved_cmds.len(), 11);
        assert!(store.commands_path().is_file());

        let settings = RemoteCommandsSettings {
            default_host: "lab-01".to_owned(),
            external_editor: "code".to_owned(),
            two_pane: true,
            history_retention: 50,
            last_host: "lab-02".to_owned(),
            last_command_index: 3,
            known_hosts: "lab-01\nlab-02".to_owned(),
        };
        let saved = store.save_settings(&settings).await.unwrap();
        let (loaded, failed, err) = store.load_settings().await;
        assert!(!failed);
        assert!(err.is_none());
        assert_eq!(loaded, saved);

        for i in 0..15 {
            let item = RemoteCommandHistoryItem {
                timestamp: format!("2026-08-06 10:{i:02}:00"),
                label: format!("Command {i}"),
                command: "echo hi".to_owned(),
                command_type: "shell".to_owned(),
                host: "lab-01".to_owned(),
                input1: String::new(),
                input2: String::new(),
                second_input_enabled: false,
                output: "output".to_owned(),
            };
            assert!(store.append_history(item, 10).await.unwrap());
        }
        let (history, failed, _) = store.load_history().await;
        assert!(!failed);
        assert_eq!(history.len(), 10);
        assert_eq!(history[0].label, "Command 14");

        store.clear_history().await.unwrap();
        let (history, failed, _) = store.load_history().await;
        assert!(!failed);
        assert!(history.is_empty());

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn invalid_history_rows_preserve_file_and_skip_append() {
        for bad in ["[null]", "[{}]"] {
            let dir = temp_dir("badhist");
            tokio::fs::create_dir_all(&dir).await.unwrap();
            let path = dir.join("history.json");
            tokio::fs::write(&path, bad).await.unwrap();

            let store = RemoteCommandsStore::new(&dir);
            let (items, failed, _) = store.load_history().await;
            assert!(items.is_empty());
            assert!(failed);

            let appended = store
                .append_history(
                    RemoteCommandHistoryItem {
                        timestamp: "2026-01-01 00:00:00".to_owned(),
                        label: "x".to_owned(),
                        command: "echo".to_owned(),
                        command_type: "shell".to_owned(),
                        host: "h".to_owned(),
                        input1: String::new(),
                        input2: String::new(),
                        second_input_enabled: false,
                        output: String::new(),
                    },
                    10,
                )
                .await
                .unwrap();
            assert!(!appended);
            assert_eq!(tokio::fs::read_to_string(&path).await.unwrap(), bad);

            let _ = tokio::fs::remove_dir_all(&dir).await;
        }
    }

    #[tokio::test]
    async fn invalid_settings_file_preserves_contents() {
        let dir = temp_dir("badsettings");
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let path = dir.join("settings.json");
        let raw = "{not valid json";
        tokio::fs::write(&path, raw).await.unwrap();

        let store = RemoteCommandsStore::new(&dir);
        let (settings, failed, err) = store.load_settings().await;
        assert!(failed);
        assert!(err.is_some());
        assert_eq!(settings, RemoteCommandsSettings::default());
        assert_eq!(tokio::fs::read_to_string(&path).await.unwrap(), raw);

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }
}
