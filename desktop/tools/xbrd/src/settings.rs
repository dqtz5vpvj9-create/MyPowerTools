use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value};

use crate::time_util::{redact_sensitive, write_atomic};

pub const DEFAULT_PUBLISHER_URL: &str = "http://ow.lixinrui000.cn:8080";
pub const DEFAULT_PANEL_URL: &str = "http://ow.lixinrui000.cn:8080/panel.json";
pub const DEFAULT_INTERVAL_SECONDS: u64 = 300;
pub const MIN_INTERVAL_SECONDS: u64 = 5;
pub const DEFAULT_TIMEOUT_MS: u64 = 5_000;
const MIN_TIMEOUT_MS: u64 = 100;
const MAX_TIMEOUT_MS: u64 = 60_000;

/// Non-secret settings shared by `xbrd.mem.service` and `xbrd.codex-quota.service`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServiceSettings {
    pub publisher: String,
    pub enabled: bool,
    pub interval_seconds: u64,
}

impl ServiceSettings {
    pub fn from_env(source: &str) -> Self {
        let publisher = std::env::var("XBRD_PUBLISHER")
            .ok()
            .map(|s| s.trim().trim_end_matches('/').to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| DEFAULT_PUBLISHER_URL.to_string());

        let enabled = if source == "mem" {
            read_enabled_env(&["XBRD_MEM_ENABLED", "XBRD_ENABLE_MEM_SOURCE"])
        } else {
            read_enabled_env(&["XBRD_CODEX_ENABLED", "XBRD_ENABLE_CODEX_SOURCE"])
        }
        .unwrap_or(true);

        let interval_key = if source == "mem" {
            "XBRD_MEM_INTERVAL_SECONDS"
        } else {
            "XBRD_CODEX_INTERVAL_SECONDS"
        };
        let interval_seconds =
            read_positive_u64_env(interval_key, DEFAULT_INTERVAL_SECONDS).max(MIN_INTERVAL_SECONDS);

        Self {
            publisher,
            enabled,
            interval_seconds,
        }
    }
}

/// Reads `<settings.json>` at a publish boundary, never on a polling timer.
/// Matches `XbrdServiceSettingsReader` invariants:
/// - Missing, truncated, unreadable, or malformed JSON preserves the last known good configuration.
/// - Valid explicit `false` ALWAYS wins immediately even when sibling `publisherUrl` or interval is invalid.
/// - Missing fields retain previous values (cannot silently re-enable a disabled source).
/// - No secrets are read from `settings.json`.
pub struct ServiceSettingsReader {
    path: Option<PathBuf>,
    enabled_key: &'static str,
    interval_key: &'static str,
    current: ServiceSettings,
}

impl ServiceSettingsReader {
    pub fn new(source: &str, path: Option<PathBuf>, defaults: ServiceSettings) -> Self {
        let (enabled_key, interval_key) = if source == "mem" {
            ("enableMemSource", "memIntervalSeconds")
        } else {
            ("enableCodexSource", "codexIntervalSeconds")
        };
        Self {
            path,
            enabled_key,
            interval_key,
            current: defaults,
        }
    }

    pub fn current(&self) -> &ServiceSettings {
        &self.current
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn read(&mut self) -> ServiceSettings {
        let Some(path) = self.path.clone() else {
            return self.current.clone();
        };
        let Ok(raw) = std::fs::read_to_string(&path) else {
            return self.current.clone();
        };
        let trimmed = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
        let Ok(Value::Object(values)) = serde_json::from_str::<Value>(trimmed) else {
            return self.current.clone();
        };

        let mut enabled = self.current.enabled;
        if let Some(enabled_node) = values.get(self.enabled_key) {
            let Some(parsed) = parse_bool_strict(enabled_node) else {
                return self.current.clone();
            };
            enabled = parsed;
            if !enabled {
                // Explicit valid false always wins even if sibling fields fail validation.
                self.current.enabled = false;
            }
        }

        let mut publisher = self.current.publisher.clone();
        if let Some(publisher_node) = values.get("publisherUrl") {
            let Some(valid_url) = validate_publisher_url(publisher_node) else {
                return self.current.clone();
            };
            publisher = valid_url;
        }

        let mut interval = self.current.interval_seconds;
        if let Some(interval_node) = values.get(self.interval_key) {
            let Some(parsed) = parse_interval_seconds(interval_node) else {
                return self.current.clone();
            };
            interval = parsed.max(MIN_INTERVAL_SECONDS);
        }

        self.current = ServiceSettings {
            publisher,
            enabled,
            interval_seconds: interval,
        };
        self.current.clone()
    }
}

/// Non-secret tool settings snapshot used by `execute` and UI diagnostics.
#[derive(Clone, Debug)]
pub struct ToolSettings {
    pub publisher_url: String,
    pub panel_url: String,
    pub xbrd_repo_root: String,
    pub connection_timeout_ms: u64,
    pub auto_refresh: bool,
    pub enable_mem_source: bool,
    pub mem_interval_seconds: u64,
    pub enable_codex_source: bool,
    pub codex_interval_seconds: u64,
    pub origin: String,
    pub values_path: Option<PathBuf>,
    pub router_token_configured: bool,
    pub publisher_url_error: Option<String>,
    pub panel_url_error: Option<String>,
}

impl Default for ToolSettings {
    fn default() -> Self {
        Self {
            publisher_url: DEFAULT_PUBLISHER_URL.to_string(),
            panel_url: DEFAULT_PANEL_URL.to_string(),
            xbrd_repo_root: String::new(),
            connection_timeout_ms: DEFAULT_TIMEOUT_MS,
            auto_refresh: true,
            enable_mem_source: true,
            mem_interval_seconds: DEFAULT_INTERVAL_SECONDS,
            enable_codex_source: true,
            codex_interval_seconds: DEFAULT_INTERVAL_SECONDS,
            origin: "contract-default".to_string(),
            values_path: None,
            router_token_configured: false,
            publisher_url_error: None,
            panel_url_error: None,
        }
    }
}

impl ToolSettings {
    pub fn timeout(&self) -> std::time::Duration {
        std::time::Duration::from_millis(self.connection_timeout_ms.clamp(MIN_TIMEOUT_MS, MAX_TIMEOUT_MS))
    }

    pub fn is_valid(&self) -> bool {
        self.publisher_url_error.is_none() && self.panel_url_error.is_none()
    }

    /// Returns a redacted diagnostic JSON object (never contains `routerToken` value or secrets).
    pub fn to_diagnostics_json(&self) -> Value {
        serde_json::json!({
            "publisherUrl": self.publisher_url,
            "panelUrl": self.panel_url,
            "xbrdRepoRoot": self.xbrd_repo_root,
            "connectionTimeoutMs": self.connection_timeout_ms,
            "autoRefresh": self.auto_refresh,
            "enableMemSource": self.enable_mem_source,
            "memIntervalSeconds": self.mem_interval_seconds,
            "enableCodexSource": self.enable_codex_source,
            "codexIntervalSeconds": self.codex_interval_seconds,
            "origin": self.origin,
            "valuesPath": self.values_path.as_ref().map(|p| p.display().to_string()).unwrap_or_default(),
            "settingsValid": self.is_valid(),
            "routerTokenConfigured": self.router_token_configured,
            "publisherUrlError": self.publisher_url_error,
            "panelUrlError": self.panel_url_error,
            "declaredSecrets": ["routerToken"],
        })
    }
}

pub fn load_tool_settings(root: &Path, explicit_file: Option<&Path>) -> ToolSettings {
    let path = explicit_file
        .map(PathBuf::from)
        .or_else(|| resolve_settings_path(root));
    let token_configured = read_router_token(path.as_deref(), Some(root)).is_some();
    let Some(path) = path else {
        return ToolSettings {
            router_token_configured: token_configured,
            ..ToolSettings::default()
        };
    };
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return ToolSettings {
            router_token_configured: token_configured,
            ..ToolSettings::default()
        };
    };
    let trimmed = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(trimmed) else {
        return ToolSettings {
            router_token_configured: token_configured,
            ..ToolSettings::default()
        };
    };

    let mut cfg = ToolSettings {
        origin: "tool-settings".to_string(),
        values_path: Some(path),
        router_token_configured: token_configured,
        ..ToolSettings::default()
    };

    if let Some(node) = map.get("publisherUrl") {
        match node.as_str().map(validate_http_url_redacted) {
            Some(Ok(url)) => cfg.publisher_url = url.trim_end_matches('/').to_string(),
            Some(Err(msg)) => cfg.publisher_url_error = Some(format!("publisherUrl invalid: {msg}")),
            None => cfg.publisher_url_error = Some("publisherUrl must be a string.".to_string()),
        }
    }
    if let Some(node) = map.get("panelUrl") {
        match node.as_str().map(validate_http_url_redacted) {
            Some(Ok(url)) => cfg.panel_url = url,
            Some(Err(msg)) => cfg.panel_url_error = Some(format!("panelUrl invalid: {msg}")),
            None => cfg.panel_url_error = Some("panelUrl must be a string.".to_string()),
        }
    } else if map.contains_key("publisherUrl") && cfg.publisher_url_error.is_none() {
        cfg.panel_url = format!("{}/panel.json", cfg.publisher_url);
    }
    if let Some(repo) = map.get("xbrdRepoRoot").and_then(Value::as_str) {
        cfg.xbrd_repo_root = repo.trim().to_string();
    }
    if let Some(timeout) = map
        .get("connectionTimeoutMs")
        .and_then(parse_interval_seconds)
    {
        cfg.connection_timeout_ms = timeout.clamp(MIN_TIMEOUT_MS, MAX_TIMEOUT_MS);
    }
    if let Some(b) = map.get("autoRefresh").and_then(parse_bool_strict) {
        cfg.auto_refresh = b;
    }
    if let Some(b) = map.get("enableMemSource").and_then(parse_bool_strict) {
        cfg.enable_mem_source = b;
    }
    if let Some(i) = map
        .get("memIntervalSeconds")
        .and_then(parse_interval_seconds)
    {
        cfg.mem_interval_seconds = i.max(MIN_INTERVAL_SECONDS);
    }
    if let Some(b) = map.get("enableCodexSource").and_then(parse_bool_strict) {
        cfg.enable_codex_source = b;
    }
    if let Some(i) = map
        .get("codexIntervalSeconds")
        .and_then(parse_interval_seconds)
    {
        cfg.codex_interval_seconds = i.max(MIN_INTERVAL_SECONDS);
    }
    cfg
}

/// Validates and atomically applies a patch of tool settings.
/// Stores `routerToken` in a dedicated local secret file (never in `settings.json`) while
/// rejecting unknown secret keys so credentials cannot leak into `settings.json`.
pub fn update_tool_settings(path: &Path, patch: &Value) -> Result<ToolSettings> {
    let Some(patch_obj) = patch.as_object() else {
        bail!("Settings update payload must be a JSON object.");
    };

    let mut current: Map<String, Value> = if path.is_file() {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("Failed to read settings file {}", path.display()))?;
        let trimmed = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
        let parsed: Value = serde_json::from_str(trimmed)
            .with_context(|| format!("Existing settings file {} is invalid JSON", path.display()))?;
        parsed
            .as_object()
            .cloned()
            .context("Existing settings file must contain a JSON object.")?
    } else {
        Map::new()
    };

    let mut router_token_update: Option<Option<String>> = None;

    for (key, value) in patch_obj {
        if key.eq_ignore_ascii_case("routertoken") {
            match value {
                Value::Null => {
                    router_token_update = Some(None);
                }
                Value::String(raw) => {
                    let trimmed = raw.trim();
                    if trimmed.chars().any(char::is_control) {
                        bail!("routerToken must not contain control characters.");
                    }
                    router_token_update = Some((!trimmed.is_empty()).then(|| trimmed.to_string()));
                }
                _ => bail!("routerToken must be a string or null."),
            }
            continue;
        }
        if key.to_ascii_lowercase().contains("secret")
            || key.to_ascii_lowercase().contains("password")
            || key.to_ascii_lowercase().contains("token")
        {
            bail!("Refusing to store secret key '{key}' in settings.json; use the secret store.");
        }
        match key.as_str() {
            "publisherUrl" => {
                let raw = value
                    .as_str()
                    .context("publisherUrl must be a string.")?;
                let validated = validate_http_url_redacted(raw)
                    .map(|url| url.trim_end_matches('/').to_string())
                    .map_err(|e| anyhow::anyhow!("Invalid publisherUrl: {e}"))?;
                current.insert(key.clone(), Value::String(validated));
            }
            "panelUrl" => {
                let raw = value.as_str().context("panelUrl must be a string.")?;
                let validated = validate_http_url_redacted(raw)
                    .map_err(|e| anyhow::anyhow!("Invalid panelUrl: {e}"))?;
                current.insert(key.clone(), Value::String(validated));
            }
            "xbrdRepoRoot" => {
                let raw = value.as_str().context("xbrdRepoRoot must be a string.")?;
                current.insert(key.clone(), Value::String(raw.trim().to_string()));
            }
            "connectionTimeoutMs" => {
                let parsed = parse_interval_seconds(value)
                    .context("connectionTimeoutMs must be an integer.")?;
                current.insert(
                    key.clone(),
                    Value::from(parsed.clamp(MIN_TIMEOUT_MS, MAX_TIMEOUT_MS)),
                );
            }
            "autoRefresh" | "enableMemSource" | "enableCodexSource" => {
                let parsed = parse_bool_strict(value)
                    .with_context(|| format!("{key} must be a boolean."))?;
                current.insert(key.clone(), Value::Bool(parsed));
            }
            "memIntervalSeconds" | "codexIntervalSeconds" => {
                let parsed = parse_interval_seconds(value)
                    .with_context(|| format!("{key} must be an integer."))?;
                current.insert(key.clone(), Value::from(parsed.max(MIN_INTERVAL_SECONDS)));
            }
            other => bail!("Unknown XBRD setting key '{other}'."),
        }
    }

    if let Some(token_opt) = router_token_update {
        current.remove("routerToken");
        write_router_token_file(path, token_opt.as_deref())?;
    }

    let encoded = serde_json::to_vec_pretty(&Value::Object(current))
        .context("Failed to serialize updated XBRD settings")?;
    write_atomic(path, &encoded)?;
    Ok(load_tool_settings(Path::new(""), Some(path)))
}

pub fn router_token_file_path(settings_path: &Path) -> PathBuf {
    settings_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("router.token")
}

fn write_router_token_file(settings_path: &Path, token: Option<&str>) -> Result<()> {
    let token_path = router_token_file_path(settings_path);
    match token.filter(|s| !s.trim().is_empty()) {
        Some(value) => {
            write_atomic(&token_path, value.trim().as_bytes())?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&token_path, std::fs::Permissions::from_mode(0o600));
            }
        }
        None => {
            if token_path.exists() {
                let _ = std::fs::remove_file(&token_path);
            }
        }
    }
    Ok(())
}

/// Reads the configured `routerToken` from the local secret file (beside `settings_path` or
/// under the tool data root), falling back to `XBRD_ROUTER_TOKEN`.
pub fn read_router_token(settings_path: Option<&Path>, root: Option<&Path>) -> Option<String> {
    let mut candidates = Vec::new();
    if let Some(sp) = settings_path {
        candidates.push(router_token_file_path(sp));
    }
    if let Some(r) = root.filter(|p| !p.as_os_str().is_empty()) {
        candidates.push(resolve_tool_data_root(r).join("router.token"));
        candidates.push(r.join("modules").join("xbrd").join("router.token"));
    }
    for path in candidates {
        if let Ok(raw) = std::fs::read_to_string(&path) {
            let trimmed = raw.trim();
            if !trimmed.is_empty() && !trimmed.chars().any(char::is_control) {
                return Some(trimmed.to_string());
            }
        }
    }
    read_router_token_env()
}

pub fn resolve_settings_path(root: &Path) -> Option<PathBuf> {
    if let Some(configured) = std::env::var_os("XBRD_SETTINGS_FILE") {
        let s = configured.to_string_lossy();
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }

    if let Some(install_root) = std::env::var_os("MPT_INSTALL_ROOT") {
        let s = install_root.to_string_lossy();
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            return Some(
                PathBuf::from(trimmed)
                    .join("modules")
                    .join("xbrd")
                    .join("settings.json"),
            );
        }
    }

    let root_candidates = [
        root.join("modules").join("xbrd").join("settings.json"),
        root.join("state")
            .join("tools")
            .join("xbrd")
            .join("settings.json"),
    ];
    for candidate in root_candidates {
        if candidate.is_file() {
            return Some(candidate);
        }
    }

    // Installed layout fallback: <install>/service-units/<unit>/bin/<exe>
    if let Ok(exe) = std::env::current_exe()
        && let Some(bin) = exe.parent()
        && bin
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case("bin"))
        && let Some(unit_dir) = bin.parent()
        && let Some(units_dir) = unit_dir.parent()
        && units_dir
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case("service-units"))
        && let Some(install_root) = units_dir.parent()
    {
        return Some(
            install_root
                .join("modules")
                .join("xbrd")
                .join("settings.json"),
        );
    }

    None
}

pub fn resolve_tool_data_root(root: &Path) -> PathBuf {
    if let Some(configured) = std::env::var_os("MPT_TOOL_DATA_ROOT") {
        let s = configured.to_string_lossy();
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    root.join("state").join("tools").join("xbrd")
}

pub fn resolve_platform_heartbeat_path(root: &Path, unit_id: &str) -> PathBuf {
    root.join("state").join(format!("{unit_id}.heartbeat"))
}

pub fn validate_http_url_redacted(raw: &str) -> std::result::Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("URL must not be empty.".to_string());
    }
    let parsed = reqwest::Url::parse(trimmed)
        .map_err(|err| redact_sensitive(&format!("malformed URL: {err}"), &[]))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(format!(
            "unsupported scheme '{}'; expected http or https.",
            parsed.scheme()
        ));
    }
    if parsed.host_str().is_none() {
        return Err("URL must include a host.".to_string());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("URL must not embed userinfo credentials.".to_string());
    }
    Ok(trimmed.to_string())
}

pub fn validate_publisher_url(node: &Value) -> Option<String> {
    validate_http_url_redacted(node.as_str()?)
        .ok()
        .map(|url| url.trim_end_matches('/').to_string())
}

pub fn read_router_token_env() -> Option<String> {
    // CONTRACT section 3 reserves `routerToken`; v1 router API is unauthenticated.
    // Never log or persist this value.
    std::env::var("XBRD_ROUTER_TOKEN")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn parse_bool_strict(node: &Value) -> Option<bool> {
    match node {
        Value::Bool(b) => Some(*b),
        Value::String(s) => {
            if s.eq_ignore_ascii_case("true") {
                Some(true)
            } else if s.eq_ignore_ascii_case("false") {
                Some(false)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn parse_interval_seconds(node: &Value) -> Option<u64> {
    match node {
        Value::Number(n) => {
            let v = n.as_i64()?;
            if v < i64::from(i32::MIN) || v > i64::from(i32::MAX) {
                return None;
            }
            Some(v.max(0) as u64)
        }
        Value::String(s) => {
            let v = s.trim().parse::<i32>().ok()?;
            Some(i64::from(v).max(0) as u64)
        }
        _ => None,
    }
}

fn read_enabled_env(names: &[&str]) -> Option<bool> {
    for name in names {
        let Ok(raw) = std::env::var(name) else {
            continue;
        };
        let t = raw.trim();
        if t.is_empty() {
            continue;
        }
        if t.eq_ignore_ascii_case("true")
            || t == "1"
            || t.eq_ignore_ascii_case("yes")
            || t.eq_ignore_ascii_case("on")
        {
            return Some(true);
        }
        if t.eq_ignore_ascii_case("false")
            || t == "0"
            || t.eq_ignore_ascii_case("no")
            || t.eq_ignore_ascii_case("off")
        {
            return Some(false);
        }
    }
    None
}

fn read_positive_u64_env(name: &str, fallback: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(fallback)
}
