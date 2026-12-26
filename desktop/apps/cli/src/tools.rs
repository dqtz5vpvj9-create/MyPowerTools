//! External package, module, `tool.json`, and `*.mpt.json` quick-panel discovery and parsing.
//!
//! Mirrors `PackageReader.cs`, `WebSurfaceDefaults.cs`, `ToolDiscoveryConfiguration.cs`,
//! `StandalonePackageNormalizer.cs`, and `ToolRegistry.cs`.

use crate::jsonc::{contains_key_ci, get_ci, get_str_ci, parse_jsonc, remove_key_ci};
use crate::paths::{expand_env_vars, make_absolute_lossy, path_dedup_key, resolve_package_relative};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

/// Environment variable listing additional tool discovery roots.
pub const TOOL_DIRS_ENV: &str = "MPT_TOOL_DIRS";

/// Default user-writable custom tools and quick web panels directory under data root.
pub const CUSTOM_TOOLS_DIR_NAME: &str = "custom-tools";

/// Defaults shared with `WebSurfaceDefaults.cs` so quick panels normalize to schema-valid tools.
pub mod web_defaults {
    pub const SCHEMA_VERSION: &str = "1.0";
    pub const TOOL_TYPE: &str = "web-surface";
    pub const ICON: &str = "tool.external";
    pub const CATEGORY: &str = "Custom panels";
    pub const AVAILABILITY: &str = "available";
    pub const PRIMARY_ROUTE_ID: &str = "main";
    pub const ROUTE_TITLE: &str = "Overview";
    pub const SURFACE_KIND: &str = "web";
    pub const SURFACE_OPEN_EXTERNAL: bool = true;
    pub const HOME_CARD_PRIMARY_ACTION_LABEL: &str = "Open";
    pub const HOME_CARD_ORDER: i64 = 500;
}

/// Checks `^[a-z0-9][a-z0-9.-]*$` (toolId, ownerModuleId, surfaceId, module id).
pub fn is_valid_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.is_empty() || !bytes[0].is_ascii_lowercase() && !bytes[0].is_ascii_digit() {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'.' || *b == b'-')
}

/// Checks `^[a-z][a-z0-9.-]*$` (used by `create tool --id`).
pub fn is_valid_scaffold_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.is_empty() || !bytes[0].is_ascii_lowercase() {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'.' || *b == b'-')
}

/// Checks `^[a-z0-9][a-z0-9-]*$` (package id).
pub fn is_valid_package_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.is_empty() || !bytes[0].is_ascii_lowercase() && !bytes[0].is_ascii_digit() {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
}

/// Checks `^[a-z0-9][a-z0-9._/-]*$` (routeId).
pub fn is_valid_route_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.is_empty() || !bytes[0].is_ascii_lowercase() && !bytes[0].is_ascii_digit() {
        return false;
    }
    bytes.iter().all(|b| {
        b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(*b, b'.' | b'_' | b'/' | b'-')
    })
}

/// Checks `^[a-z0-9][a-z0-9._-]*$` (tool command id).
pub fn is_valid_command_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.is_empty() || !bytes[0].is_ascii_lowercase() && !bytes[0].is_ascii_digit() {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(*b, b'.' | b'_' | b'-'))
}

/// Derives a schema-valid `toolId` from a quick-panel file stem (e.g. `"My Panel"` -> `"custom.my-panel"`).
pub fn derive_tool_id_from_file_name(stem: &str) -> String {
    let mut sanitized = String::with_capacity(stem.len());
    let mut prev_dash = false;
    for ch in stem.chars() {
        if ch.is_ascii_alphanumeric() {
            sanitized.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !sanitized.is_empty() {
            sanitized.push('-');
            prev_dash = true;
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

/// Returns true if `obj` matches the minimal quick web panel shape (`url` present, no `routes`).
pub fn is_quick_panel_candidate(obj: &Map<String, Value>) -> bool {
    if contains_key_ci(obj, "routes") {
        return false;
    }
    get_str_ci(obj, "url").is_some_and(|u| !u.trim().is_empty())
}

/// Validates that a quick-panel URL is an absolute `http://` or `https://` URI with a host.
pub fn validate_http_url(url: &str, source_description: &str) -> Result<(), String> {
    let trimmed = url.trim();
    if trimmed.is_empty() || trimmed.bytes().any(|b| b.is_ascii_control() || b == b' ') {
        return Err(format!(
            "Quick web panel '{source_description}' must declare an absolute http(s) \"url\"; got '{url}'."
        ));
    }
    let lower = trimmed.to_ascii_lowercase();
    let after_scheme = if let Some(rest) = lower.strip_prefix("http://") {
        &trimmed[trimmed.len() - rest.len()..]
    } else if let Some(rest) = lower.strip_prefix("https://") {
        &trimmed[trimmed.len() - rest.len()..]
    } else {
        return Err(format!(
            "Quick web panel '{source_description}' must declare an absolute http(s) \"url\"; got '{url}'."
        ));
    };
    let authority = after_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default();
    if authority.is_empty() || authority.starts_with(':') || authority.contains('@') {
        return Err(format!(
            "Quick web panel '{source_description}' must declare an absolute http(s) \"url\" without credentials; got '{url}'."
        ));
    }
    Ok(())
}

/// Normalizes a minimal quick-panel object into a strict-schema-valid web-surface tool manifest.
pub fn normalize_quick_panel(
    raw: &Map<String, Value>,
    file_name_stem: &str,
    source_description: &str,
) -> Result<Map<String, Value>, String> {
    let url = get_str_ci(raw, "url").ok_or_else(|| {
        format!("Quick web panel '{source_description}' is missing its \"url\".")
    })?;
    validate_http_url(url, source_description)?;

    let tool_id = match get_str_ci(raw, "toolId").filter(|s| !s.trim().is_empty()) {
        Some(explicit) => explicit.to_owned(),
        None => derive_tool_id_from_file_name(file_name_stem),
    };
    if !is_valid_id(&tool_id) {
        return Err(format!(
            "Quick web panel '{source_description}' has an invalid toolId '{tool_id}' (must match ^[a-z0-9][a-z0-9.-]*$)."
        ));
    }

    let title = get_str_ci(raw, "title")
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| humanize_stem(file_name_stem));

    let defaults = json!({
        "schemaVersion": web_defaults::SCHEMA_VERSION,
        "toolId": tool_id,
        "title": title,
        "description": format!("Quick panel for {url}"),
        "icon": web_defaults::ICON,
        "category": web_defaults::CATEGORY,
        "type": web_defaults::TOOL_TYPE,
        "availability": web_defaults::AVAILABILITY,
        "primaryRouteId": web_defaults::PRIMARY_ROUTE_ID,
        "routes": [{
            "routeId": web_defaults::PRIMARY_ROUTE_ID,
            "surfaceId": format!("{tool_id}.{}", web_defaults::PRIMARY_ROUTE_ID),
            "title": web_defaults::ROUTE_TITLE,
            "surface": {
                "kind": web_defaults::SURFACE_KIND,
                "source": url,
                "openExternal": web_defaults::SURFACE_OPEN_EXTERNAL,
                "allowedOrigins": []
            }
        }],
        "homeCard": {
            "summary": format!("Open {title}"),
            "primaryActionLabel": web_defaults::HOME_CARD_PRIMARY_ACTION_LABEL,
            "order": web_defaults::HOME_CARD_ORDER
        },
        "development": {
            "loose": true
        }
    });

    let mut overrides = raw.clone();
    remove_key_ci(&mut overrides, "url");
    let defaults_map = defaults
        .as_object()
        .cloned()
        .unwrap_or_default();
    Ok(deep_merge_objects(&defaults_map, &overrides))
}

fn deep_merge_objects(defaults: &Map<String, Value>, overrides: &Map<String, Value>) -> Map<String, Value> {
    let mut result = defaults.clone();
    for (key, value) in overrides {
        let existing_key = result
            .keys()
            .find(|k| k.eq_ignore_ascii_case(key))
            .cloned();
        if let Some(ref existing) = existing_key {
            if let (Some(base_obj), Some(over_obj)) = (
                result.get(existing).and_then(Value::as_object),
                value.as_object(),
            ) {
                let merged = deep_merge_objects(base_obj, over_obj);
                result.insert(existing.clone(), Value::Object(merged));
                continue;
            }
        }
        if let Some(existing) = existing_key {
            if existing != *key {
                result.remove(&existing);
            }
        }
        result.insert(key.clone(), value.clone());
    }
    result
}

fn humanize_stem(stem: &str) -> String {
    let words: Vec<String> = stem
        .split(['-', '_', '.', ' '])
        .filter(|w| !w.is_empty())
        .map(|w| {
            let mut chars = w.chars();
            match chars.next() {
                Some(first) => {
                    let mut s = first.to_uppercase().to_string();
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

/// Derives the quick-panel stem from a `*.mpt.json` path (e.g. `foo.mpt.json` -> `foo`).
pub fn quick_panel_stem(path: &Path) -> String {
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("panel");
    if stem.len() >= 4
        && stem
            .get(stem.len() - 4..)
            .is_some_and(|tail| tail.eq_ignore_ascii_case(".mpt"))
    {
        stem[..stem.len() - 4].to_owned()
    } else {
        stem.to_owned()
    }
}

/// Resolves tool discovery directories matching `ToolDiscoveryConfiguration.Resolve`.
pub fn resolve_tool_directories(
    app_root: &Path,
    data_root: &Path,
    env_tool_dirs: Option<&str>,
    cli_dirs: &[PathBuf],
) -> Vec<PathBuf> {
    let mut raw_paths: Vec<PathBuf> = Vec::new();
    let full_app_root = make_absolute_lossy(app_root);
    raw_paths.push(full_app_root.join("tools"));
    raw_paths.push(data_root.join(CUSTOM_TOOLS_DIR_NAME));

    for sibling in discover_sibling_portable_tool_dirs(&full_app_root) {
        raw_paths.push(sibling);
    }

    let configured_path = data_root.join("settings").join("tool-directories.json");
    if let Ok(text) = std::fs::read_to_string(&configured_path) {
        if let Ok(parsed) = parse_jsonc(&text) {
            let arr = parsed
                .as_array()
                .or_else(|| parsed.as_object().and_then(|o| get_ci(o, "directories")?.as_array()));
            if let Some(items) = arr {
                for item in items {
                    if let Some(raw) = item.as_str() {
                        if !raw.trim().is_empty() {
                            raw_paths.push(make_absolute_lossy(Path::new(&expand_env_vars(raw.trim()))));
                        }
                    }
                }
            }
        }
    }

    if let Some(env_val) = env_tool_dirs.filter(|s| !s.trim().is_empty()) {
        for dir in std::env::split_paths(env_val) {
            let text = dir.to_string_lossy();
            if !text.trim().is_empty() {
                raw_paths.push(make_absolute_lossy(Path::new(&expand_env_vars(text.trim()))));
            }
        }
    }

    for dir in cli_dirs {
        let text = dir.to_string_lossy();
        if !text.trim().is_empty() {
            raw_paths.push(make_absolute_lossy(Path::new(&expand_env_vars(text.trim()))));
        }
    }

    let mut seen = HashSet::new();
    let mut deduped = Vec::new();
    for path in raw_paths {
        let key = path_dedup_key(&path);
        if seen.insert(key) {
            deduped.push(path);
        }
    }
    deduped
}

fn discover_sibling_portable_tool_dirs(full_app_root: &Path) -> Vec<PathBuf> {
    let Some(parent) = full_app_root.parent() else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(parent) else {
        return Vec::new();
    };
    let app_key = path_dedup_key(full_app_root);
    let mut candidates = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() || path_dedup_key(&path) == app_key {
            continue;
        }
        let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
        if name
            .get(..3)
            .is_none_or(|prefix| !prefix.eq_ignore_ascii_case("mpt"))
        {
            continue;
        }
        if contains_standalone_manifest(&path) {
            candidates.push(path);
        }
    }
    candidates.sort_by(|a, b| {
        let an = a.file_name().and_then(|s| s.to_str()).unwrap_or("").to_ascii_lowercase();
        let bn = b.file_name().and_then(|s| s.to_str()).unwrap_or("").to_ascii_lowercase();
        an.cmp(&bn)
    });
    candidates
}

fn contains_standalone_manifest(dir: &Path) -> bool {
    dir.join("module.json").is_file()
        || dir.join("tool.json").is_file()
        || dir.join("ui").join("tool.json").is_file()
        || dir.join("app").join("module.json").is_file()
        || dir.join("app").join("tool.json").is_file()
}

/// Parsed package manifest (`package.json` or synthesized from `module.json` / `tool.json`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackageManifest {
    #[serde(default)]
    pub schema_version: String,
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub display_name: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub publisher: Option<String>,
    #[serde(default)]
    pub min_host_version: Option<String>,
    #[serde(default)]
    pub modules: Vec<String>,
    #[serde(default)]
    pub hashes: Option<String>,
}

/// Parsed entrypoint inside `module.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EntrypointManifest {
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub priority: i32,
    #[serde(default)]
    pub platforms: Vec<String>,
    #[serde(default)]
    pub assembly: Option<String>,
    #[serde(default)]
    pub r#type: Option<String>,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub runtime_id: Option<String>,
    #[serde(default)]
    pub service: Option<String>,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub compat: bool,
    #[serde(default)]
    pub startup_cost: Option<i32>,
}

/// Parsed module requirement entry.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RequirementManifest {
    #[serde(default)]
    pub capability: String,
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub reason: Option<String>,
}

/// Parsed module/tool permission entry.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionManifest {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub level: String,
    #[serde(default)]
    pub capability: Option<String>,
    #[serde(default)]
    pub reason: String,
}

/// Parsed module manifest (`module.json` or synthesized for a development tool).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModuleManifest {
    #[serde(default)]
    pub schema_version: String,
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub package_id: String,
    #[serde(default)]
    pub display_name: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub module_sdk: String,
    #[serde(default)]
    pub entrypoints: Vec<EntrypointManifest>,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub requires: Vec<RequirementManifest>,
    #[serde(default)]
    pub permissions: Vec<PermissionManifest>,
    #[serde(default)]
    pub surfaces: Vec<String>,
    #[serde(default)]
    pub ui_surfaces: Vec<String>,
    #[serde(default)]
    pub tools: Vec<String>,
    #[serde(default)]
    pub static_indexes: BTreeMap<String, Value>,
}

/// Parsed tool surface declaration inside a route.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolSurfaceManifest {
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub static_root: String,
    #[serde(default)]
    pub assembly: String,
    #[serde(default)]
    pub r#type: String,
    #[serde(default)]
    pub open_external: bool,
    #[serde(default)]
    pub allowed_origins: Vec<String>,
}

/// Parsed tool route declaration.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolRouteManifest {
    #[serde(default)]
    pub route_id: String,
    #[serde(default)]
    pub surface_id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub icon: String,
    #[serde(default)]
    pub surface: Option<ToolSurfaceManifest>,
}

/// Parsed tool home-card metadata.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolHomeCardManifest {
    #[serde(default)]
    pub summary: String,
    #[serde(default = "default_open_label")]
    pub primary_action_label: String,
    #[serde(default)]
    pub status_binding: String,
    #[serde(default)]
    pub order: i64,
}

impl Default for ToolHomeCardManifest {
    fn default() -> Self {
        Self {
            summary: String::new(),
            primary_action_label: default_open_label(),
            status_binding: String::new(),
            order: 0,
        }
    }
}

fn default_open_label() -> String {
    "Open".to_owned()
}

fn default_health_path() -> String {
    "/api/status".to_owned()
}

fn default_timeout_ms() -> i64 {
    5000
}

fn default_availability() -> String {
    "available".to_owned()
}

fn default_data_retention() -> String {
    "preserve".to_owned()
}

fn default_settings_schema() -> String {
    "settings.schema.json".to_owned()
}

fn default_settings_values() -> String {
    "settings.json".to_owned()
}

/// Parsed tool runtime block (supports `loopback-http`, `remote-http`, `stdio-jsonrpc`, `named-pipe-grpc`, `none`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolRuntimeManifest {
    #[serde(default)]
    pub transport: String,
    #[serde(default)]
    pub endpoint: String,
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default = "default_health_path")]
    pub health_path: String,
    #[serde(default)]
    pub logs_path: String,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: i64,
    #[serde(default)]
    pub remote: bool,
}

impl Default for ToolRuntimeManifest {
    fn default() -> Self {
        Self {
            transport: String::new(),
            endpoint: String::new(),
            command: String::new(),
            args: Vec::new(),
            health_path: default_health_path(),
            logs_path: String::new(),
            timeout_ms: default_timeout_ms(),
            remote: false,
        }
    }
}

/// Parsed tool settings paths.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolSettingsManifest {
    #[serde(default = "default_settings_schema")]
    pub schema: String,
    #[serde(default = "default_settings_values")]
    pub values: String,
    #[serde(default)]
    pub secrets: Vec<String>,
}

impl Default for ToolSettingsManifest {
    fn default() -> Self {
        Self {
            schema: default_settings_schema(),
            values: default_settings_values(),
            secrets: Vec::new(),
        }
    }
}

/// Parsed tool command metadata.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCommandManifest {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub method: String,
    #[serde(default)]
    pub path: String,
}

/// Parsed tool shortcut binding.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolShortcutBinding {
    #[serde(default)]
    pub gesture: String,
    #[serde(default = "default_platform_all")]
    pub platform: String,
}

fn default_platform_all() -> String {
    "all".to_owned()
}

/// Parsed tool shortcut entry.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolShortcutManifest {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub context: String,
    #[serde(default)]
    pub allow_in_text_input: bool,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub bindings: Vec<ToolShortcutBinding>,
}

/// Parsed `tool.json` or normalized `*.mpt.json` manifest.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolManifest {
    #[serde(default)]
    pub schema_version: String,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub tool_id: String,
    #[serde(default)]
    pub owner_module_id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub icon: String,
    #[serde(default)]
    pub category: String,
    #[serde(default = "default_availability")]
    pub availability: String,
    #[serde(default)]
    pub r#type: String,
    #[serde(default)]
    pub primary_route_id: String,
    #[serde(default)]
    pub routes: Vec<ToolRouteManifest>,
    #[serde(default)]
    pub home_card: ToolHomeCardManifest,
    #[serde(default)]
    pub runtime: Option<ToolRuntimeManifest>,
    #[serde(default)]
    pub settings: Option<ToolSettingsManifest>,
    #[serde(default)]
    pub commands: Vec<ToolCommandManifest>,
    #[serde(default)]
    pub permissions: Vec<PermissionManifest>,
    #[serde(default)]
    pub data_roots: Vec<String>,
    #[serde(default = "default_data_retention")]
    pub data_retention: String,
    #[serde(default)]
    pub shortcuts: Vec<ToolShortcutManifest>,
}

impl Default for ToolManifest {
    fn default() -> Self {
        Self {
            schema_version: String::new(),
            version: None,
            tool_id: String::new(),
            owner_module_id: String::new(),
            title: String::new(),
            description: String::new(),
            icon: String::new(),
            category: String::new(),
            availability: default_availability(),
            r#type: String::new(),
            primary_route_id: String::new(),
            routes: Vec::new(),
            home_card: ToolHomeCardManifest::default(),
            runtime: None,
            settings: None,
            commands: Vec::new(),
            permissions: Vec::new(),
            data_roots: Vec::new(),
            data_retention: default_data_retention(),
            shortcuts: Vec::new(),
        }
    }
}

/// Discovered module inside a package (carries `load_error` for broken dev tools).
#[derive(Debug, Clone)]
pub struct DiscoveredModule {
    pub directory: PathBuf,
    pub manifest_path: PathBuf,
    pub manifest: ModuleManifest,
    pub load_error: Option<String>,
}

/// Discovered package (`package.json`, standalone `module.json`, or synthesized dev tool).
#[derive(Debug, Clone)]
pub struct DiscoveredPackage {
    pub directory: PathBuf,
    pub manifest: PackageManifest,
    pub modules: Vec<DiscoveredModule>,
    pub is_development_tool: bool,
    pub tool_manifest: Option<ToolManifest>,
}

/// Reads and parses a `tool.json` or `*.mpt.json` file with quick-panel normalization and
/// `${settings.<name>}` expansion.
///
/// Returns `Ok(None)` when a `*.mpt.json` file has no tool signal (`url`, `toolId`, or `routes`).
pub fn read_tool_manifest_file(path: &Path) -> Result<Option<(ToolManifest, Map<String, Value>)>, String> {
    let raw_text = std::fs::read_to_string(path)
        .map_err(|err| format!("Failed to read {}: {err}", path.display()))?;
    let parsed = parse_jsonc(&raw_text)
        .map_err(|err| format!("Invalid JSON in {}: {err}", path.display()))?;
    let raw_obj = parsed
        .as_object()
        .ok_or_else(|| format!("Tool manifest must be a JSON object: {}", path.display()))?;

    let file_name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
    let is_mpt_json = file_name.to_ascii_lowercase().ends_with(".mpt.json");
    if is_mpt_json
        && !contains_key_ci(raw_obj, "url")
        && !contains_key_ci(raw_obj, "toolId")
        && !contains_key_ci(raw_obj, "routes")
    {
        return Ok(None);
    }

    let source_desc = path.to_string_lossy();
    let stem = if file_name.eq_ignore_ascii_case("tool.json") {
        path.parent()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .unwrap_or("panel")
            .to_owned()
    } else {
        quick_panel_stem(path)
    };

    let normalized_obj = if is_quick_panel_candidate(raw_obj) {
        normalize_quick_panel(raw_obj, &stem, &source_desc)?
    } else {
        raw_obj.clone()
    };

    let canonical_obj = canonicalize_tool_object(&normalized_obj);
    let mut manifest: ToolManifest = serde_json::from_value(Value::Object(canonical_obj.clone()))
        .map_err(|err| format!("Could not parse tool manifest {}: {err}", path.display()))?;

    if manifest.tool_id.trim().is_empty() {
        return Err(format!("toolId is required: {}", path.display()));
    }

    if let Some(tool_dir) = path.parent() {
        let settings_values = load_tool_setting_values(tool_dir, manifest.settings.as_ref())?;
        expand_manifest_settings(&mut manifest, &settings_values)?;
    }

    Ok(Some((manifest, canonical_obj)))
}

/// Converts top-level and known nested keys to camelCase so case-insensitive JSON manifests map
/// accurately into typed serde structs without pulling in extra crates.
fn canonicalize_tool_object(obj: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    for (k, v) in obj {
        let key = match k.to_ascii_lowercase().as_str() {
            "schemaversion" => "schemaVersion",
            "version" => "version",
            "toolid" => "toolId",
            "ownermoduleid" => "ownerModuleId",
            "title" => "title",
            "description" => "description",
            "icon" => "icon",
            "category" => "category",
            "availability" => "availability",
            "type" => "type",
            "primaryrouteid" => "primaryRouteId",
            "routes" => "routes",
            "homecard" => "homeCard",
            "runtime" => "runtime",
            "settings" => "settings",
            "commands" => "commands",
            "permissions" => "permissions",
            "dataroots" => "dataRoots",
            "dataretention" => "dataRetention",
            "shortcuts" => "shortcuts",
            _ => k.as_str(),
        };
        let mapped = match key {
            "routes" => map_array_objects(v, canonicalize_route_object),
            "homeCard" => v
                .as_object()
                .map(|o| Value::Object(canonicalize_home_card(o)))
                .unwrap_or_else(|| v.clone()),
            "runtime" => v
                .as_object()
                .map(|o| Value::Object(canonicalize_runtime(o)))
                .unwrap_or_else(|| v.clone()),
            "settings" => v
                .as_object()
                .map(|o| Value::Object(canonicalize_settings(o)))
                .unwrap_or_else(|| v.clone()),
            "commands" => map_array_objects(v, canonicalize_command),
            "permissions" => map_array_objects(v, canonicalize_permission),
            "shortcuts" => map_array_objects(v, canonicalize_shortcut),
            _ => v.clone(),
        };
        out.insert(key.to_owned(), mapped);
    }
    out
}

fn map_array_objects(value: &Value, f: fn(&Map<String, Value>) -> Map<String, Value>) -> Value {
    match value.as_array() {
        Some(items) => Value::Array(
            items
                .iter()
                .map(|item| {
                    item.as_object()
                        .map(|o| Value::Object(f(o)))
                        .unwrap_or_else(|| item.clone())
                })
                .collect(),
        ),
        None => value.clone(),
    }
}

fn canonicalize_route_object(obj: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    for (k, v) in obj {
        let key = match k.to_ascii_lowercase().as_str() {
            "routeid" => "routeId",
            "surfaceid" => "surfaceId",
            "title" => "title",
            "icon" => "icon",
            "surface" => "surface",
            _ => k.as_str(),
        };
        let mapped = if key == "surface" {
            v.as_object()
                .map(|o| Value::Object(canonicalize_surface(o)))
                .unwrap_or_else(|| v.clone())
        } else {
            v.clone()
        };
        out.insert(key.to_owned(), mapped);
    }
    out
}

fn canonicalize_surface(obj: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    for (k, v) in obj {
        let key = match k.to_ascii_lowercase().as_str() {
            "kind" => "kind",
            "source" => "source",
            "staticroot" => "staticRoot",
            "assembly" => "assembly",
            "type" => "type",
            "openexternal" => "openExternal",
            "allowedorigins" => "allowedOrigins",
            _ => k.as_str(),
        };
        out.insert(key.to_owned(), v.clone());
    }
    out
}

fn canonicalize_home_card(obj: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    for (k, v) in obj {
        let key = match k.to_ascii_lowercase().as_str() {
            "summary" => "summary",
            "primaryactionlabel" => "primaryActionLabel",
            "statusbinding" => "statusBinding",
            "order" => "order",
            _ => k.as_str(),
        };
        out.insert(key.to_owned(), v.clone());
    }
    out
}

fn canonicalize_runtime(obj: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    for (k, v) in obj {
        let key = match k.to_ascii_lowercase().as_str() {
            "transport" => "transport",
            "endpoint" => "endpoint",
            "command" => "command",
            "args" => "args",
            "healthpath" => "healthPath",
            "logspath" => "logsPath",
            "timeoutms" => "timeoutMs",
            "remote" => "remote",
            _ => k.as_str(),
        };
        out.insert(key.to_owned(), v.clone());
    }
    out
}

fn canonicalize_settings(obj: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    for (k, v) in obj {
        let key = match k.to_ascii_lowercase().as_str() {
            "schema" => "schema",
            "values" => "values",
            "secrets" => "secrets",
            _ => k.as_str(),
        };
        out.insert(key.to_owned(), v.clone());
    }
    out
}

fn canonicalize_command(obj: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    for (k, v) in obj {
        let key = match k.to_ascii_lowercase().as_str() {
            "id" => "id",
            "title" => "title",
            "description" => "description",
            "method" => "method",
            "path" => "path",
            _ => k.as_str(),
        };
        out.insert(key.to_owned(), v.clone());
    }
    out
}

fn canonicalize_permission(obj: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    for (k, v) in obj {
        let key = match k.to_ascii_lowercase().as_str() {
            "id" => "id",
            "level" => "level",
            "capability" => "capability",
            "reason" => "reason",
            _ => k.as_str(),
        };
        out.insert(key.to_owned(), v.clone());
    }
    out
}

fn canonicalize_shortcut(obj: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    for (k, v) in obj {
        let key = match k.to_ascii_lowercase().as_str() {
            "id" => "id",
            "title" => "title",
            "context" => "context",
            "allowintextinput" => "allowInTextInput",
            "description" => "description",
            "bindings" => "bindings",
            _ => k.as_str(),
        };
        out.insert(key.to_owned(), v.clone());
    }
    out
}

fn load_tool_setting_values(
    tool_dir: &Path,
    settings: Option<&ToolSettingsManifest>,
) -> Result<BTreeMap<String, String>, String> {
    let mut map = BTreeMap::new();
    let Some(settings) = settings else {
        return Ok(map);
    };
    if settings.values.trim().is_empty() {
        return Ok(map);
    }
    let values_path = resolve_package_relative(tool_dir, &settings.values)?;
    if !values_path.is_file() {
        return Ok(map);
    }
    let text = std::fs::read_to_string(&values_path)
        .map_err(|err| format!("Failed to read settings values {}: {err}", values_path.display()))?;
    let parsed = parse_jsonc(&text)
        .map_err(|err| format!("Invalid JSON in {}: {err}", values_path.display()))?;
    if let Some(obj) = parsed.as_object() {
        for (k, v) in obj {
            let val_str = match v {
                Value::String(s) => s.clone(),
                Value::Null => String::new(),
                other => other.to_string(),
            };
            map.insert(k.to_ascii_lowercase(), val_str);
        }
    }
    Ok(map)
}

/// Expands `${settings.<name>}` placeholders against the tool's settings values map.
pub fn expand_settings_tokens(
    input: &str,
    settings: &BTreeMap<String, String>,
) -> Result<String, String> {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        if after
            .get(..9)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("settings."))
        {
            let name_start = &after[9..];
            if let Some(end) = name_start.find('}') {
                let name = &name_start[..end];
                if !name.is_empty()
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
                {
                    let key = name.to_ascii_lowercase();
                    let val = settings.get(&key).map(String::as_str).unwrap_or("");
                    if val.trim().is_empty() {
                        return Err(format!("Required tool setting '{name}' is missing or empty."));
                    }
                    out.push_str(val);
                    rest = &name_start[end + 1..];
                    continue;
                }
            }
        }
        out.push_str("${");
        rest = after;
    }
    out.push_str(rest);
    Ok(out)
}

fn expand_manifest_settings(
    manifest: &mut ToolManifest,
    settings: &BTreeMap<String, String>,
) -> Result<(), String> {
    if let Some(runtime) = &mut manifest.runtime {
        if !runtime.endpoint.is_empty() {
            runtime.endpoint = expand_settings_tokens(&runtime.endpoint, settings)?;
        }
        if !runtime.command.is_empty() {
            runtime.command = expand_settings_tokens(&runtime.command, settings)?;
        }
    }
    for route in &mut manifest.routes {
        if let Some(surface) = &mut route.surface {
            if !surface.source.is_empty() {
                surface.source = expand_settings_tokens(&surface.source, settings)?;
            }
            if !surface.static_root.is_empty() {
                surface.static_root = expand_settings_tokens(&surface.static_root, settings)?;
            }
            if !surface.assembly.is_empty() {
                surface.assembly = expand_settings_tokens(&surface.assembly, settings)?;
            }
        }
    }
    let mut expanded_roots = Vec::with_capacity(manifest.data_roots.len());
    for root in &manifest.data_roots {
        if !root.trim().is_empty() {
            expanded_roots.push(expand_settings_tokens(root, settings)?);
        }
    }
    manifest.data_roots = expanded_roots;
    Ok(())
}

/// Validates a parsed `ToolManifest` against the `schemas/tool.schema.json` contract rules.
pub fn validate_tool_manifest(manifest: &ToolManifest) -> Vec<String> {
    let mut errors = Vec::new();
    if manifest.schema_version.trim().is_empty() {
        errors.push("schemaVersion is required.".to_owned());
    }
    if !is_valid_id(&manifest.tool_id) {
        errors.push(format!(
            "toolId '{}' must match ^[a-z0-9][a-z0-9.-]*$.",
            manifest.tool_id
        ));
    }
    if !manifest.owner_module_id.is_empty() && !is_valid_id(&manifest.owner_module_id) {
        errors.push(format!(
            "ownerModuleId '{}' must match ^[a-z0-9][a-z0-9.-]*$.",
            manifest.owner_module_id
        ));
    }
    if manifest.title.trim().is_empty() {
        errors.push("title is required.".to_owned());
    }
    if manifest.description.trim().is_empty() {
        errors.push("description is required.".to_owned());
    }
    if manifest.icon.trim().is_empty() {
        errors.push("icon is required.".to_owned());
    }
    if manifest.category.trim().is_empty() {
        errors.push("category is required.".to_owned());
    }
    if !matches!(
        manifest.availability.as_str(),
        "available" | "paused" | "in-development"
    ) {
        errors.push(format!(
            "availability '{}' must be available, paused, or in-development.",
            manifest.availability
        ));
    }
    if !manifest.r#type.is_empty()
        && !matches!(
            manifest.r#type.as_str(),
            "dotnet-surface" | "web-surface" | "native-tool" | "headless-tool"
        )
    {
        errors.push(format!(
            "type '{}' must be dotnet-surface, web-surface, native-tool, or headless-tool.",
            manifest.r#type
        ));
    }
    if manifest.primary_route_id.trim().is_empty() || !is_valid_route_id(&manifest.primary_route_id)
    {
        errors.push("primaryRouteId is required and must match ^[a-z0-9][a-z0-9._/-]*$.".to_owned());
    }
    if manifest.routes.is_empty() {
        errors.push("routes must declare at least one route.".to_owned());
    }
    let mut route_ids = HashSet::new();
    for route in &manifest.routes {
        if !is_valid_route_id(&route.route_id) {
            errors.push(format!("Invalid routeId '{}'.", route.route_id));
        }
        if !route_ids.insert(route.route_id.to_ascii_lowercase()) {
            errors.push(format!("Duplicate routeId '{}'.", route.route_id));
        }
        if !is_valid_id(&route.surface_id) {
            errors.push(format!("Invalid surfaceId '{}'.", route.surface_id));
        }
        if let Some(surface) = &route.surface {
            if !matches!(
                surface.kind.as_str(),
                "web" | "dotnet" | "native" | "headless" | "declarative"
            ) {
                errors.push(format!(
                    "Route '{}' surface.kind '{}' is invalid.",
                    route.route_id, surface.kind
                ));
            }
        }
    }
    if !manifest.primary_route_id.is_empty()
        && !route_ids.contains(&manifest.primary_route_id.to_ascii_lowercase())
    {
        errors.push(format!(
            "Primary route '{}' was not declared in routes.",
            manifest.primary_route_id
        ));
    }
    if manifest.home_card.summary.trim().is_empty() {
        errors.push("homeCard.summary is required.".to_owned());
    }
    if manifest.home_card.order < 0 {
        errors.push("homeCard.order must be >= 0.".to_owned());
    }
    if let Some(runtime) = &manifest.runtime {
        if !runtime.transport.is_empty()
            && !matches!(
                runtime.transport.as_str(),
                "stdio-jsonrpc" | "named-pipe-grpc" | "loopback-http" | "remote-http" | "none"
            )
        {
            errors.push(format!(
                "runtime.transport '{}' is invalid.",
                runtime.transport
            ));
        }
        if !(100..=120_000).contains(&runtime.timeout_ms) {
            errors.push(format!(
                "runtime.timeoutMs ({}) must be between 100 and 120000.",
                runtime.timeout_ms
            ));
        }
        if runtime.transport == "stdio-jsonrpc" && runtime.command.trim().is_empty() {
            errors.push("stdio-jsonrpc runtime requires a non-empty command.".to_owned());
        }
    }
    for cmd in &manifest.commands {
        if !is_valid_command_id(&cmd.id) {
            errors.push(format!("Invalid command id '{}'.", cmd.id));
        }
        if cmd.title.trim().is_empty() {
            errors.push(format!("Command '{}' requires a non-empty title.", cmd.id));
        }
    }
    if !matches!(
        manifest.data_retention.as_str(),
        "preserve" | "purge-on-request"
    ) {
        errors.push(format!(
            "dataRetention '{}' must be preserve or purge-on-request.",
            manifest.data_retention
        ));
    }
    for shortcut in &manifest.shortcuts {
        if shortcut.id.trim().is_empty() || shortcut.title.trim().is_empty() {
            errors.push("Shortcut entries require non-empty id and title.".to_owned());
        }
        for binding in &shortcut.bindings {
            if binding.gesture.trim().is_empty() {
                errors.push(format!("Shortcut '{}' binding requires gesture.", shortcut.id));
            }
            if !matches!(
                binding.platform.as_str(),
                "all" | "windows" | "macos" | "linux"
            ) {
                errors.push(format!(
                    "Shortcut '{}' has invalid platform '{}'.",
                    shortcut.id, binding.platform
                ));
            }
        }
    }
    errors
}

/// Discovers standard packages (`package.json` / `module.json`) under `root_dir`.
pub fn discover_packages(root_dir: &Path) -> Result<Vec<DiscoveredPackage>, String> {
    if !root_dir.is_dir() {
        return Err(format!("Package directory not found: {}", root_dir.display()));
    }
    if root_dir.join("package.json").is_file() || root_dir.join("module.json").is_file() {
        return Ok(vec![read_package_directory(root_dir)?]);
    }
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(root_dir)
        .map_err(|err| format!("Failed to read {}: {err}", root_dir.display()))?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_dir()
                && !p
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase()
                    .ends_with(".rollback")
                && (p.join("package.json").is_file() || p.join("module.json").is_file())
        })
        .collect();
    dirs.sort_by(|a, b| {
        let an = a.file_name().and_then(|s| s.to_str()).unwrap_or("").to_ascii_lowercase();
        let bn = b.file_name().and_then(|s| s.to_str()).unwrap_or("").to_ascii_lowercase();
        an.cmp(&bn)
    });
    let mut out = Vec::with_capacity(dirs.len());
    for dir in dirs {
        out.push(read_package_directory(&dir)?);
    }
    Ok(out)
}

/// Reads a single package directory containing `package.json` or standalone `module.json`.
pub fn read_package_directory(package_dir: &Path) -> Result<DiscoveredPackage, String> {
    let abs_dir = make_absolute_lossy(package_dir);
    let package_path = abs_dir.join("package.json");
    if package_path.is_file() {
        let text = std::fs::read_to_string(&package_path)
            .map_err(|err| format!("Failed to read {}: {err}", package_path.display()))?;
        let raw = parse_jsonc(&text)
            .map_err(|err| format!("Invalid JSON in {}: {err}", package_path.display()))?;
        let manifest: PackageManifest = parse_case_insensitive_package(&raw, &package_path)?;
        let mut modules = Vec::with_capacity(manifest.modules.len());
        for rel in &manifest.modules {
            let mod_path = resolve_package_relative(&abs_dir, rel)?;
            modules.push(read_module_definition(&mod_path)?);
        }
        return Ok(DiscoveredPackage {
            directory: abs_dir,
            manifest,
            modules,
            is_development_tool: false,
            tool_manifest: None,
        });
    }

    let module_path = abs_dir.join("module.json");
    if !module_path.is_file() {
        return Err(format!(
            "Expected package.json or module.json in {}",
            abs_dir.display()
        ));
    }
    let module = read_module_definition(&module_path)?;
    let synthetic = PackageManifest {
        schema_version: module.manifest.schema_version.clone(),
        id: module.manifest.package_id.clone(),
        display_name: module.manifest.display_name.clone(),
        version: module.manifest.version.clone(),
        publisher: None,
        min_host_version: None,
        modules: vec!["module.json".to_owned()],
        hashes: None,
    };
    Ok(DiscoveredPackage {
        directory: abs_dir,
        manifest: synthetic,
        modules: vec![module],
        is_development_tool: false,
        tool_manifest: None,
    })
}

/// Reads a single `module.json` file.
pub fn read_module_definition(module_path: &Path) -> Result<DiscoveredModule, String> {
    let abs_path = make_absolute_lossy(module_path);
    let text = std::fs::read_to_string(&abs_path)
        .map_err(|err| format!("Failed to read {}: {err}", abs_path.display()))?;
    let raw = parse_jsonc(&text)
        .map_err(|err| format!("Invalid JSON in {}: {err}", abs_path.display()))?;
    let manifest = parse_case_insensitive_module(&raw, &abs_path)?;
    let dir = abs_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default();
    Ok(DiscoveredModule {
        directory: dir,
        manifest_path: abs_path,
        manifest,
        load_error: None,
    })
}

/// Discovers external development tools (`tool.json`, `*.mpt.json`, `app/tool.json`, and
/// standalone `module.json` / `app/module.json`) across the provided roots.
/// Malformed entries become error-card packages instead of aborting discovery.
pub fn discover_development_tools(roots: &[PathBuf]) -> Vec<DiscoveredPackage> {
    let mut results = Vec::new();
    let mut seen = HashSet::new();

    for raw_root in roots {
        let root = make_absolute_lossy(raw_root);
        if !root.is_dir() {
            continue;
        }

        let mut candidates = Vec::new();
        if root.join("tool.json").is_file() {
            candidates.push(root.clone());
        } else if let Ok(entries) = std::fs::read_dir(&root) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_dir() {
                    let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
                    if !name.to_ascii_lowercase().ends_with(".rollback")
                        && !name.eq_ignore_ascii_case("shared-ui")
                    {
                        candidates.push(p);
                    }
                }
            }
        }
        candidates.sort_by(|a, b| {
            let an = a.file_name().and_then(|s| s.to_str()).unwrap_or("").to_ascii_lowercase();
            let bn = b.file_name().and_then(|s| s.to_str()).unwrap_or("").to_ascii_lowercase();
            an.cmp(&bn)
        });

        for dir in candidates {
            let tool_json = dir.join("tool.json");
            if tool_json.is_file() {
                let key = path_dedup_key(&tool_json);
                if seen.insert(key) {
                    let stem = dir
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("tool")
                        .to_owned();
                    let pkg = match read_tool_manifest_file(&tool_json) {
                        Ok(Some((manifest, _))) => {
                            synthesize_dev_package(&dir, &tool_json, "tool.json", manifest)
                        }
                        Ok(None) => continue,
                        Err(err) => synthesize_failed_dev_package(&dir, &tool_json, &stem, &err),
                    };
                    results.push(pkg);
                }
                continue;
            }

            let app_tool_json = dir.join("app").join("tool.json");
            if app_tool_json.is_file() {
                let key = path_dedup_key(&app_tool_json);
                if seen.insert(key) {
                    let stem = dir
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("tool")
                        .to_owned();
                    let pkg = match read_tool_manifest_file(&app_tool_json) {
                        Ok(Some((manifest, _))) => {
                            synthesize_dev_package(&dir, &app_tool_json, "app/tool.json", manifest)
                        }
                        Ok(None) => continue,
                        Err(err) => {
                            synthesize_failed_dev_package(&dir, &app_tool_json, &stem, &err)
                        }
                    };
                    results.push(pkg);
                }
                continue;
            }

            let standalone_module = if dir.join("module.json").is_file() {
                Some(dir.join("module.json"))
            } else if dir.join("app").join("module.json").is_file() {
                Some(dir.join("app").join("module.json"))
            } else {
                None
            };
            if let Some(mod_path) = standalone_module {
                let key = path_dedup_key(&mod_path);
                if seen.insert(key) {
                    let stem = dir
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("module")
                        .to_owned();
                    match read_module_definition(&mod_path) {
                        Ok(module) => {
                            let manifest = PackageManifest {
                                schema_version: module.manifest.schema_version.clone(),
                                id: module.manifest.package_id.clone(),
                                display_name: module.manifest.display_name.clone(),
                                version: module.manifest.version.clone(),
                                publisher: Some("standalone".to_owned()),
                                min_host_version: Some(mpt_protocol::HOST_VERSION.to_owned()),
                                modules: vec!["module.json".to_owned()],
                                hashes: None,
                            };
                            results.push(DiscoveredPackage {
                                directory: dir.clone(),
                                manifest,
                                modules: vec![module],
                                is_development_tool: true,
                                tool_manifest: None,
                            });
                        }
                        Err(err) => {
                            results.push(synthesize_failed_dev_package(&dir, &mod_path, &stem, &err));
                        }
                    }
                }
            }
        }

        // Quick web panels: standalone *.mpt.json files directly under root.
        if let Ok(entries) = std::fs::read_dir(&root) {
            let mut mpt_files: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.is_file()
                        && p.file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("")
                            .to_ascii_lowercase()
                            .ends_with(".mpt.json")
                })
                .collect();
            mpt_files.sort_by(|a, b| {
                let an = a.file_name().and_then(|s| s.to_str()).unwrap_or("").to_ascii_lowercase();
                let bn = b.file_name().and_then(|s| s.to_str()).unwrap_or("").to_ascii_lowercase();
                an.cmp(&bn)
            });
            for file in mpt_files {
                let key = path_dedup_key(&file);
                if !seen.insert(key) {
                    continue;
                }
                let file_name = file
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("panel.mpt.json")
                    .to_owned();
                let stem = quick_panel_stem(&file);
                match read_tool_manifest_file(&file) {
                    Ok(Some((manifest, _))) => {
                        results.push(synthesize_dev_package(&root, &file, &file_name, manifest));
                    }
                    Ok(None) => {}
                    Err(err) => {
                        results.push(synthesize_failed_dev_package(&root, &file, &stem, &err));
                    }
                }
            }
        }
    }

    results
}

fn synthesize_dev_package(
    tool_dir: &Path,
    manifest_path: &Path,
    relative_tool_path: &str,
    tool: ToolManifest,
) -> DiscoveredPackage {
    let module_id = if tool.owner_module_id.trim().is_empty() {
        tool.tool_id.clone()
    } else {
        tool.owner_module_id.clone()
    };
    let version = tool
        .version
        .clone()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "0.1.0".to_owned());
    let package_id = format!("dev.{}", tool.tool_id);
    let entrypoints = create_dev_entrypoints(&tool);
    let module = ModuleManifest {
        schema_version: "1.0".to_owned(),
        id: module_id,
        package_id: package_id.clone(),
        display_name: tool.title.clone(),
        version: version.clone(),
        module_sdk: "1.0".to_owned(),
        entrypoints,
        capabilities: vec![
            "status",
            "commands",
            "settings",
            "logs",
            "events",
            "detailPage",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect(),
        requires: Vec::new(),
        permissions: tool.permissions.clone(),
        surfaces: Vec::new(),
        ui_surfaces: Vec::new(),
        tools: vec![relative_tool_path.to_owned()],
        static_indexes: BTreeMap::new(),
    };
    let package = PackageManifest {
        schema_version: "1.0".to_owned(),
        id: package_id,
        display_name: tool.title.clone(),
        version,
        publisher: Some("development".to_owned()),
        min_host_version: Some(mpt_protocol::HOST_VERSION.to_owned()),
        modules: vec![relative_tool_path.to_owned()],
        hashes: None,
    };
    DiscoveredPackage {
        directory: tool_dir.to_path_buf(),
        manifest: package,
        modules: vec![DiscoveredModule {
            directory: tool_dir.to_path_buf(),
            manifest_path: manifest_path.to_path_buf(),
            manifest: module,
            load_error: None,
        }],
        is_development_tool: true,
        tool_manifest: Some(tool),
    }
}

fn synthesize_failed_dev_package(
    dir: &Path,
    source_path: &Path,
    identity_name: &str,
    message: &str,
) -> DiscoveredPackage {
    let display = if identity_name.trim().is_empty() {
        source_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("tool")
    } else {
        identity_name
    };
    let error_id = format!("dev.{}", derive_tool_id_from_file_name(display));
    let module = ModuleManifest {
        schema_version: "1.0".to_owned(),
        id: error_id.clone(),
        package_id: error_id.clone(),
        display_name: display.to_owned(),
        version: "0.1.0".to_owned(),
        module_sdk: "1.0".to_owned(),
        ..ModuleManifest::default()
    };
    let package = PackageManifest {
        schema_version: "1.0".to_owned(),
        id: error_id,
        display_name: display.to_owned(),
        version: "0.1.0".to_owned(),
        publisher: Some("development".to_owned()),
        min_host_version: Some(mpt_protocol::HOST_VERSION.to_owned()),
        modules: Vec::new(),
        hashes: None,
    };
    DiscoveredPackage {
        directory: make_absolute_lossy(dir),
        manifest: package,
        modules: vec![DiscoveredModule {
            directory: make_absolute_lossy(dir),
            manifest_path: make_absolute_lossy(source_path),
            manifest: module,
            load_error: Some(message.to_owned()),
        }],
        is_development_tool: true,
        tool_manifest: None,
    }
}

fn create_dev_entrypoints(tool: &ToolManifest) -> Vec<EntrypointManifest> {
    let Some(runtime) = &tool.runtime else {
        return Vec::new();
    };
    if runtime.transport.trim().is_empty() || runtime.transport.eq_ignore_ascii_case("none") {
        return Vec::new();
    }
    let transport=runtime.transport.to_ascii_lowercase();
    let kind = match transport.as_str() {
        "loopback-http" => "http",
        "stdio-jsonrpc" => "jsonrpc-stdio",
        "named-pipe-grpc" => "grpc-ipc",
        other => other,
    };
    vec![EntrypointManifest {
        kind: kind.to_owned(),
        priority: 100,
        command: (!runtime.command.trim().is_empty()).then(|| runtime.command.clone()),
        args: runtime.args.clone(),
        base_url: (!runtime.endpoint.trim().is_empty()).then(|| runtime.endpoint.clone()),
        compat: kind == "jsonrpc-stdio",
        ..EntrypointManifest::default()
    }]
}

fn parse_case_insensitive_package(raw: &Value, path: &Path) -> Result<PackageManifest, String> {
    let obj = raw
        .as_object()
        .ok_or_else(|| format!("Package manifest must be a JSON object: {}", path.display()))?;
    let mut out = Map::new();
    for (k, v) in obj {
        let key = match k.to_ascii_lowercase().as_str() {
            "schemaversion" => "schemaVersion",
            "id" => "id",
            "displayname" => "displayName",
            "version" => "version",
            "publisher" => "publisher",
            "minhostversion" => "minHostVersion",
            "modules" => "modules",
            "hashes" => "hashes",
            _ => continue,
        };
        out.insert(key.to_owned(), v.clone());
    }
    serde_json::from_value(Value::Object(out))
        .map_err(|err| format!("Could not parse package manifest {}: {err}", path.display()))
}

fn parse_case_insensitive_module(raw: &Value, path: &Path) -> Result<ModuleManifest, String> {
    let obj = raw
        .as_object()
        .ok_or_else(|| format!("Module manifest must be a JSON object: {}", path.display()))?;
    let mut out = Map::new();
    for (k, v) in obj {
        let key = match k.to_ascii_lowercase().as_str() {
            "schemaversion" => "schemaVersion",
            "id" => "id",
            "packageid" => "packageId",
            "displayname" => "displayName",
            "version" => "version",
            "modulesdk" => "moduleSdk",
            "entrypoints" => "entrypoints",
            "capabilities" => "capabilities",
            "requires" => "requires",
            "permissions" => "permissions",
            "surfaces" => "surfaces",
            "uisurfaces" => "uiSurfaces",
            "tools" => "tools",
            "staticindexes" => "staticIndexes",
            _ => continue,
        };
        let mapped = match key {
            "entrypoints" => map_array_objects(v, canonicalize_entrypoint),
            "requires" => map_array_objects(v, canonicalize_requirement),
            "permissions" => map_array_objects(v, canonicalize_permission),
            _ => v.clone(),
        };
        out.insert(key.to_owned(), mapped);
    }
    serde_json::from_value(Value::Object(out))
        .map_err(|err| format!("Could not parse module manifest {}: {err}", path.display()))
}

fn canonicalize_entrypoint(obj: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    for (k, v) in obj {
        let key = match k.to_ascii_lowercase().as_str() {
            "kind" => "kind",
            "priority" => "priority",
            "platforms" => "platforms",
            "assembly" => "assembly",
            "type" => "type",
            "command" => "command",
            "args" => "args",
            "runtimeid" => "runtimeId",
            "service" => "service",
            "baseurl" => "baseUrl",
            "compat" => "compat",
            "startupcost" => "startupCost",
            _ => continue,
        };
        out.insert(key.to_owned(), v.clone());
    }
    out
}

fn canonicalize_requirement(obj: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    for (k, v) in obj {
        let key = match k.to_ascii_lowercase().as_str() {
            "capability" => "capability",
            "required" => "required",
            "reason" => "reason",
            _ => continue,
        };
        out.insert(key.to_owned(), v.clone());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "mpt-cli-tools-{label}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn quick_panel_derivation_and_normalization_match_legacy() {
        assert_eq!(derive_tool_id_from_file_name("grafana"), "custom.grafana");
        assert_eq!(derive_tool_id_from_file_name("My Panel"), "custom.my-panel");
        assert_eq!(derive_tool_id_from_file_name("foo_bar v2"), "custom.foo-bar-v2");
        assert_eq!(derive_tool_id_from_file_name("--weird--"), "custom.weird");
        assert_eq!(derive_tool_id_from_file_name(""), "custom.panel");

        let raw: Map<String, Value> = serde_json::from_value(json!({
            "title": "My Dashboard",
            "url": "http://192.168.1.42:8080"
        }))
        .unwrap();
        assert!(is_quick_panel_candidate(&raw));
        let normalized = normalize_quick_panel(&raw, "my-dashboard", "my-dashboard.mpt.json").unwrap();
        assert_eq!(normalized["toolId"], "custom.my-dashboard");
        assert_eq!(normalized["type"], "web-surface");
        assert_eq!(normalized["category"], "Custom panels");
        assert!(!normalized.contains_key("url"));
        assert_eq!(normalized["routes"][0]["surface"]["source"], "http://192.168.1.42:8080");
        assert_eq!(normalized["routes"][0]["surface"]["openExternal"], true);
    }

    #[test]
    fn quick_panel_overrides_deep_merge_and_rejects_bad_urls() {
        let raw: Map<String, Value> = serde_json::from_value(json!({
            "title": "My Dashboard",
            "url": "http://192.168.1.42:8080",
            "toolId": "my.custom.panel",
            "category": "Monitoring",
            "homeCard": { "order": 100 },
            "routes": [{
                "routeId": "main",
                "surfaceId": "my.custom.panel.main",
                "surface": { "kind": "web", "source": "http://192.168.1.42:8080", "openExternal": false }
            }]
        }))
        .unwrap();
        assert!(!is_quick_panel_candidate(&raw));

        let bad_urls = [
            "not-a-url",
            "ftp://example.com",
            "",
            "http://",
            "https://user:pw@example.test/",
        ];
        for url in bad_urls {
            let bad: Map<String, Value> = serde_json::from_value(json!({
                "title": "Bad",
                "url": url
            }))
            .unwrap();
            assert!(normalize_quick_panel(&bad, "bad", "bad.mpt.json").is_err(), "url={url}");
        }
    }

    #[test]
    fn discovers_tool_json_mpt_json_and_ignores_settings_mpt_json() {
        let root = unique_temp_dir("discover");
        let tools_dir = root.join("tools");
        let native_dir = tools_dir.join("native-demo");
        std::fs::create_dir_all(&native_dir).unwrap();
        std::fs::write(
            native_dir.join("settings.mpt.json"),
            r#"{"panelUrl":"http://127.0.0.1:18991/","apiEndpoint":"http://127.0.0.1:18991"}"#,
        )
        .unwrap();
        std::fs::write(
            native_dir.join("tool.json"),
            r#"{
              "schemaVersion": "1.0",
              "version": "0.1.0",
              "toolId": "external.native.proof",
              "title": "External native proof",
              "description": "Loaded from fixture.",
              "icon": "tool.external",
              "category": "Tests",
              "type": "native-tool",
              "primaryRouteId": "main",
              "routes": [{
                "routeId": "main",
                "surfaceId": "external.native.proof.main",
                "surface": { "kind": "native", "source": "${settings.panelUrl}" }
              }],
              "homeCard": { "summary": "Native proof" },
              "runtime": {
                "transport": "stdio-jsonrpc",
                "command": "demo-bin",
                "args": ["--mode", "stdio"],
                "timeoutMs": 3000
              },
              "settings": { "values": "settings.mpt.json" }
            }"#,
        )
        .unwrap();
        // Quick panel file
        std::fs::write(
            tools_dir.join("Grafana Panel.mpt.json"),
            r#"{"title":"Grafana","url":"https://127.0.0.1:3000/"}"#,
        )
        .unwrap();
        // Settings-only *.mpt.json must be ignored
        std::fs::write(tools_dir.join("prefs.mpt.json"), r#"{"theme":"dark"}"#).unwrap();
        // Broken tool becomes an error card instead of emptying the catalog
        let broken = tools_dir.join("broken-tool");
        std::fs::create_dir_all(&broken).unwrap();
        std::fs::write(broken.join("tool.json"), "{").unwrap();

        let discovered = discover_development_tools(&[tools_dir]);
        assert_eq!(discovered.len(), 3);

        let native = discovered
            .iter()
            .find(|p| p.manifest.id == "dev.external.native.proof")
            .unwrap();
        let tm = native.tool_manifest.as_ref().unwrap();
        assert!(validate_tool_manifest(tm).is_empty());
        assert_eq!(tm.runtime.as_ref().unwrap().transport, "stdio-jsonrpc");
        assert_eq!(native.modules[0].manifest.entrypoints[0].kind, "jsonrpc-stdio");
        assert_eq!(
            tm.routes[0].surface.as_ref().unwrap().source,
            "http://127.0.0.1:18991/"
        );

        let panel = discovered
            .iter()
            .find(|p| p.manifest.id == "dev.custom.grafana-panel")
            .unwrap();
        assert!(panel.modules[0].load_error.is_none());

        let err_pkg = discovered
            .iter()
            .find(|p| p.manifest.id == "dev.custom.broken-tool")
            .unwrap();
        assert!(err_pkg.modules[0].load_error.is_some());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn resolve_tool_directories_dedups_and_includes_custom_tools() {
        let sandbox = unique_temp_dir("roots");
        let app = sandbox.join("app");
        let data = sandbox.join("data");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        let extra = sandbox.join("extra tools");
        let upper = PathBuf::from(extra.to_string_lossy().to_uppercase());
        let resolved = resolve_tool_directories(&app, &data, None, &[extra.clone(), upper]);

        let keys: Vec<String> = resolved.iter().map(|p| path_dedup_key(p)).collect();
        let app_idx = keys
            .iter()
            .position(|k| *k == path_dedup_key(&app.join("tools")))
            .unwrap();
        let custom_idx = keys
            .iter()
            .position(|k| *k == path_dedup_key(&data.join(CUSTOM_TOOLS_DIR_NAME)))
            .unwrap();
        assert!(custom_idx > app_idx);
        assert_eq!(
            keys.iter().filter(|k| **k == path_dedup_key(&extra)).count(),
            1
        );

        let _ = std::fs::remove_dir_all(&sandbox);
    }
}
