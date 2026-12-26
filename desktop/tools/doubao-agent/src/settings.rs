//! Settings persistence, secret env storage, URL/TOML generation, and module settings validation.

use crate::constants::{
    CANONICAL_MCP_BASE_URL, CANONICAL_PLANNER_BASE_URL, CANONICAL_TOOL_BASE_URL,
    DEFAULT_PLANNER_API_BASE_URL, FALLBACK_MODELS, MAX_INSTRUCTION_CHARS, MAX_OVERLAY_DURATION_MS,
    MAX_OVERLAY_RADIUS, MAX_SECRET_CHARS, MAX_SYSTEM_PROMPT_CHARS, MCP_HEALTH_PATH,
    MIN_OVERLAY_DURATION_MS, MIN_OVERLAY_RADIUS, MODULE_ID, PLANNER_HEALTH_PATH,
    PREFERRED_DEFAULT_MODEL_NAME, TOOL_HEALTH_PATH,
};
use crate::models::{
    ModuleSettings, OperationResult, SecretConfiguration, SecretUpdate, SessionState,
};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use url::Url;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Resolved data-root paths (strictly isolated inside `root` unless explicitly overridden by env).
#[derive(Debug, Clone)]
pub struct ResolvedPaths {
    pub data_root: PathBuf,
    pub runtime_root: PathBuf,
    pub secret_file: PathBuf,
    pub settings_file: PathBuf,
    pub module_settings_file: PathBuf,
    pub planner_override_config: PathBuf,
    pub logs_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub secure_state_file: PathBuf,
    pub legacy_state_file: PathBuf,
    pub heartbeat_file: PathBuf,
}

impl ResolvedPaths {
    pub fn from_root(root: &Path) -> Self {
        let runtime_root = non_empty_env_path("DOUBAO_COMPUTER_USE_ROOT")
            .unwrap_or_else(|| root.join("runtime"));
        let secret_file = non_empty_env_path("DOUBAO_COMPUTER_USE_ENV")
            .unwrap_or_else(|| root.join("secrets").join("doubao-computer-use.env"));
        let logs_dir = root.join("logs");
        Self {
            data_root: root.to_path_buf(),
            runtime_root,
            secret_file,
            settings_file: root.join("settings.json"),
            module_settings_file: root.join("module-settings.json"),
            planner_override_config: root.join("planner.override.toml"),
            secure_state_file: logs_dir.join("mypowertools-secure-runtime.json"),
            legacy_state_file: logs_dir.join("local-computer-use.pids.json"),
            heartbeat_file: root.join("doubao-agent-controller.heartbeat"),
            logs_dir,
            cache_dir: root.join("cache"),
        }
    }
}

fn non_empty_env_path(key: &str) -> Option<PathBuf> {
    std::env::var_os(key)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// Validates and normalizes `plannerApiBaseUrl`.
pub fn normalize_planner_api_base_url(value: &str) -> Result<String, String> {
    let trimmed = value.trim();
    let invalid = "模型 API Base URL 无效。";
    let parsed = Url::parse(trimmed).map_err(|_| invalid.to_string())?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(invalid.to_string());
    }
    if parsed.host_str().is_none_or(|host| host.is_empty()) {
        return Err(invalid.to_string());
    }
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(invalid.to_string());
    }
    Ok(parsed.as_str().trim_end_matches('/').to_string())
}

/// Clamps and normalizes persisted UI session preferences.
pub fn normalize_session(state: &mut SessionState) {
    let model = state.selected_model_name.trim();
    state.selected_model_name = if model.is_empty() {
        PREFERRED_DEFAULT_MODEL_NAME.to_string()
    } else {
        model.to_string()
    };

    if state.instruction.trim().is_empty() {
        state.instruction = crate::constants::DEFAULT_TASK_INSTRUCTION.to_string();
    } else {
        state.instruction = state
            .instruction
            .chars()
            .take(MAX_INSTRUCTION_CHARS)
            .collect();
    }

    state.system_prompt = state
        .system_prompt
        .chars()
        .take(MAX_SYSTEM_PROMPT_CHARS)
        .collect();
    state.overlay_x = state.overlay_x.max(0);
    state.overlay_y = state.overlay_y.max(0);
    state.overlay_duration_ms = state
        .overlay_duration_ms
        .clamp(MIN_OVERLAY_DURATION_MS, MAX_OVERLAY_DURATION_MS);
    state.overlay_radius = state
        .overlay_radius
        .clamp(MIN_OVERLAY_RADIUS, MAX_OVERLAY_RADIUS);

    state.planner_api_base_url = normalize_planner_api_base_url(&state.planner_api_base_url)
        .unwrap_or_else(|_| DEFAULT_PLANNER_API_BASE_URL.to_string());
}

pub fn load_session(path: &Path) -> SessionState {
    let Ok(raw) = fs::read_to_string(path) else {
        return SessionState::default();
    };
    let mut state: SessionState = serde_json::from_str(&raw).unwrap_or_default();
    normalize_session(&mut state);
    state
}

pub fn persist_session(paths: &ResolvedPaths, session: &mut SessionState) -> anyhow::Result<()> {
    normalize_session(session);
    let json = serde_json::to_string_pretty(session)?;
    write_text_atomic(&paths.settings_file, &json, false)?;
    let override_toml = build_planner_override_toml(&session.planner_api_base_url);
    write_text_atomic(&paths.planner_override_config, &override_toml, false)?;
    Ok(())
}

pub fn load_module_settings(path: &Path) -> ModuleSettings {
    let Ok(raw) = fs::read_to_string(path) else {
        return ModuleSettings::default();
    };
    let Ok(value) = serde_json::from_str::<Value>(&raw) else {
        return ModuleSettings::default();
    };
    apply_module_settings_from_value(&value)
}

pub fn save_module_settings(path: &Path, settings: &ModuleSettings) -> anyhow::Result<()> {
    let json = serde_json::to_string_pretty(settings)?;
    write_text_atomic(path, &json, false)
}

/// Exact settings schema from `DoubaoAgentModule.GetSettingsSchemaAsync`.
pub fn module_settings_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "plannerBaseUrl": {
                "type": "string",
                "const": CANONICAL_PLANNER_BASE_URL,
                "default": CANONICAL_PLANNER_BASE_URL,
                "readOnly": true
            },
            "toolBaseUrl": {
                "type": "string",
                "const": CANONICAL_TOOL_BASE_URL,
                "default": CANONICAL_TOOL_BASE_URL,
                "readOnly": true
            },
            "mcpBaseUrl": {
                "type": "string",
                "const": CANONICAL_MCP_BASE_URL,
                "default": CANONICAL_MCP_BASE_URL,
                "readOnly": true
            },
            "plannerHealthPath": {
                "type": "string",
                "const": PLANNER_HEALTH_PATH,
                "default": PLANNER_HEALTH_PATH,
                "readOnly": true
            },
            "toolHealthPath": {
                "type": "string",
                "const": TOOL_HEALTH_PATH,
                "default": TOOL_HEALTH_PATH,
                "readOnly": true
            },
            "mcpHealthPath": {
                "type": "string",
                "const": MCP_HEALTH_PATH,
                "default": MCP_HEALTH_PATH,
                "readOnly": true
            },
            "redactSensitiveOutput": {
                "type": "boolean",
                "default": true
            }
        }
    })
}

/// Validates a module settings patch against fixed canonical endpoints.
pub fn validate_module_settings_patch(patch: &Value) -> (bool, Vec<String>) {
    let Some(map) = patch.as_object() else {
        return (false, vec!["settings patch must be an object.".to_string()]);
    };
    let expected = [
        ("plannerBaseUrl", CANONICAL_PLANNER_BASE_URL),
        ("toolBaseUrl", CANONICAL_TOOL_BASE_URL),
        ("mcpBaseUrl", CANONICAL_MCP_BASE_URL),
        ("plannerHealthPath", PLANNER_HEALTH_PATH),
        ("toolHealthPath", TOOL_HEALTH_PATH),
        ("mcpHealthPath", MCP_HEALTH_PATH),
    ];
    let mut errors = Vec::new();
    for (key, canonical) in expected {
        if let Some(node) = map.get(key)
            && !node.is_null()
            && node.as_str() != Some(canonical)
        {
            errors.push(format!("{key} is fixed to '{canonical}'."));
        }
    }
    (errors.is_empty(), errors)
}

/// Forces canonical loopback endpoints and reads `redactSensitiveOutput` only.
pub fn apply_module_settings_from_value(values: &Value) -> ModuleSettings {
    let mut settings = ModuleSettings::default();
    if let Some(redact) = values.get("redactSensitiveOutput").and_then(Value::as_bool) {
        settings.redact_sensitive_output = redact;
    }
    settings
}

pub fn module_settings_snapshot_json(settings: &ModuleSettings, revision: u64) -> Value {
    json!({
        "moduleId": MODULE_ID,
        "revision": revision,
        "values": settings,
        "updatedAt": chrono::Utc::now().to_rfc3339(),
    })
}

/// Reads key-value pairs from a `.env` file (case-insensitive lookup via uppercase keys).
pub fn read_env_file_values(path: &Path) -> BTreeMap<String, String> {
    let mut values = BTreeMap::new();
    let Ok(content) = fs::read_to_string(path) else {
        return values;
    };
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some(sep) = trimmed.find('=') else {
            continue;
        };
        let name = trimmed[..sep].trim();
        if name.is_empty() {
            continue;
        }
        let value = trimmed[sep + 1..]
            .trim()
            .trim_matches(|ch| ch == '"' || ch == '\'');
        values.insert(name.to_ascii_uppercase(), value.to_string());
    }
    values
}

pub fn read_env_value(secret_file: &Path, name: &str) -> String {
    let upper = name.to_ascii_uppercase();
    let file_values = read_env_file_values(secret_file);
    if let Some(value) = file_values.get(&upper)
        && !value.trim().is_empty()
    {
        return value.trim().to_string();
    }
    std::env::var(name)
        .or_else(|_| std::env::var(&upper))
        .ok()
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

pub fn read_tool_auth_key(runtime_root: &Path, secret_file: &Path) -> String {
    let secret = read_env_value(secret_file, "AUTH_KEY");
    if !secret.is_empty() {
        return secret;
    }
    let config_path = runtime_root.join("tool_server").join("config.toml");
    let Ok(content) = fs::read_to_string(config_path) else {
        return String::new();
    };
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some(sep) = trimmed.find('=') else {
            continue;
        };
        if trimmed[..sep].trim().eq_ignore_ascii_case("auth_key") {
            return trimmed[sep + 1..]
                .trim()
                .trim_matches(|ch| ch == '"' || ch == '\'')
                .to_string();
        }
    }
    String::new()
}

pub fn read_secret_configuration(secret_file: &Path) -> SecretConfiguration {
    SecretConfiguration {
        ark_api_key_configured: !read_env_value(secret_file, "ARK_API_KEY").is_empty(),
        auth_key_configured: !read_env_value(secret_file, "AUTH_KEY").is_empty(),
        auth_api_key_configured: !read_env_value(secret_file, "AUTH_API_KEY").is_empty(),
    }
}

/// Collects configured secret values so callers can scrub accidental literal echoes from outputs.
/// Returned longest-first to avoid leaving trailing substrings after replacement.
pub fn collect_known_secrets(secret_file: &Path, runtime_root: &Path) -> Vec<String> {
    let mut values = Vec::new();
    for name in ["ARK_API_KEY", "AUTH_KEY", "AUTH_API_KEY"] {
        let value = read_env_value(secret_file, name);
        if !value.is_empty() {
            values.push(value);
        }
    }
    let tool_key = read_tool_auth_key(runtime_root, secret_file);
    if !tool_key.is_empty() {
        values.push(tool_key);
    }
    values.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    values.dedup();
    values
}

/// Returns `true` only when the caller passed an explicit boolean `"userApproved": true`.
pub fn parse_user_approval(args: &Map<String, Value>) -> bool {
    args.get("userApproved").and_then(Value::as_bool) == Some(true)
}

/// Standard fail-closed error returned when explicit user approval is absent.
pub fn explicit_approval_error(action_label: &str) -> OperationResult {
    OperationResult::err(
        format!("{action_label}需要用户明确确认。"),
        "approval-required",
    )
}

pub fn validate_secret_update(update: &SecretUpdate) -> Option<String> {
    for (name, value) in [
        ("ARK_API_KEY", update.ark_api_key.as_str()),
        ("AUTH_API_KEY", update.auth_api_key.as_str()),
        ("AUTH_KEY", update.auth_key.as_str()),
    ] {
        if value.chars().count() > MAX_SECRET_CHARS {
            return Some(format!("{name} 长度超过 {MAX_SECRET_CHARS} 个字符。"));
        }
        if value.chars().any(|ch| matches!(ch, '\r' | '\n' | '\0')) {
            return Some(format!("{name} 包含无效换行或空字符。"));
        }
    }
    None
}

pub fn validate_effective_authentication(
    secret_file: &Path,
    update: &SecretUpdate,
) -> Option<String> {
    let mut values = read_env_file_values(secret_file);
    apply_secret_update(&mut values, "AUTH_KEY", &update.auth_key);
    apply_secret_update(&mut values, "AUTH_API_KEY", &update.auth_api_key);

    let auth_key = read_effective(&values, "AUTH_KEY");
    let auth_api_key = read_effective(&values, "AUTH_API_KEY");
    if auth_key.is_empty() && !auth_api_key.is_empty() {
        return Some(
            "AUTH_API_KEY 需要对应的 AUTH_KEY；也可以仅配置 AUTH_KEY，由本地运行时自动继承。"
                .to_string(),
        );
    }
    if !auth_key.is_empty() && !auth_api_key.is_empty() && auth_key != auth_api_key {
        return Some(
            "AUTH_KEY 与 AUTH_API_KEY 必须相同；也可以留空 AUTH_API_KEY，由本地运行时自动继承。"
                .to_string(),
        );
    }
    None
}

fn read_effective(values: &BTreeMap<String, String>, key: &str) -> String {
    if let Some(value) = values.get(key)
        && !value.trim().is_empty()
    {
        return value.trim().to_string();
    }
    std::env::var(key)
        .ok()
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

fn apply_secret_update(values: &mut BTreeMap<String, String>, name: &str, raw: &str) {
    let trimmed = raw.trim();
    if !trimmed.is_empty() {
        values.insert(name.to_string(), trimmed.to_string());
    }
}

pub fn save_secrets_atomic(secret_file: &Path, update: &SecretUpdate) -> anyhow::Result<()> {
    let mut values = read_env_file_values(secret_file);
    apply_secret_update(&mut values, "ARK_API_KEY", &update.ark_api_key);
    apply_secret_update(&mut values, "AUTH_KEY", &update.auth_key);
    apply_secret_update(&mut values, "AUTH_API_KEY", &update.auth_api_key);

    let mut payload = String::new();
    for (key, value) in &values {
        payload.push_str(key);
        payload.push('=');
        payload.push_str(value);
        payload.push('\n');
    }
    write_text_atomic(secret_file, &payload, true)
}

/// Generates `planner.override.toml` without ever embedding secrets.
pub fn build_planner_override_toml(base_url: &str) -> String {
    let escaped_base = escape_toml(base_url);
    let mut out = String::from(
        "# Generated by MyPowerTools. Secrets remain in the per-user env file.\n",
    );
    for (name, display_name) in FALLBACK_MODELS {
        let section = name.replace('-', "_");
        out.push_str(&format!(
            "\n[models.'{section}']\nname = \"{}\"\nbase_url = \"{escaped_base}\"\napi_key = \"\"\nmax_action = 100\nmax_images = 5\ndisplay_name = \"{}\"\n",
            escape_toml(name),
            escape_toml(display_name)
        ));
    }
    out.push_str(
        "\n[sandbox]\n\
         mcp_server_endpoint = \"http://127.0.0.1:38080/sse\"\n\
         manager_endpoint = \"\"\n\
         manager_req_timeout = 10\n\
         tool_server_endpoint_format = \"http://{sandbox_primary_ip}:38102\"\n\
         \n[planner]\n\
         step_interval = 3\n\
         action_wait_interval = 10\n\
         auth_api_key = \"\"\n\
         \n[log]\n\
         env = \"dev\"\n\
         filename = \"planner.log\"\n\
         backup_count = 5\n\
         max_bytes = 104857600\n",
    );
    out
}

fn escape_toml(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace(['\r', '\n'], "")
}

/// Writes UTF-8 (no BOM) atomically via a temp sibling file and optional current-user restriction.
pub fn write_text_atomic(
    path: &Path,
    content: &str,
    restrict_to_current_user: bool,
) -> anyhow::Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("配置文件目录无效。"))?;
    fs::create_dir_all(dir)?;
    let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    let temp_path = dir.join(format!(
        ".{file_name}.{}.{nanos}.{seq}.tmp",
        std::process::id()
    ));

    let write_res = (|| -> anyhow::Result<()> {
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        if restrict_to_current_user {
            use std::os::unix::fs::OpenOptionsExt;
            // Create private files with 0o600 from creation to avoid a world-readable window.
            options.mode(0o600);
        }
        let mut file = options.open(&temp_path)?;
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
        drop(file);
        if restrict_to_current_user {
            crate::platform::restrict_file_access(&temp_path)?;
        }
        fs::rename(&temp_path, path)?;
        if restrict_to_current_user {
            crate::platform::restrict_file_access(path)?;
        }
        Ok(())
    })();

    if write_res.is_err() && temp_path.exists() {
        let _ = fs::remove_file(&temp_path);
    }
    write_res
}

/// Parses a `JsonObject` into `Map`, rejecting non-object values except `null`.
pub fn args_object(args: &Value) -> anyhow::Result<Map<String, Value>> {
    match args {
        Value::Null => Ok(Map::new()),
        Value::Object(map) => Ok(map.clone()),
        _ => anyhow::bail!("命令参数必须是 JSON 对象。"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn planner_api_base_url_validation_rejects_bad_urls() {
        assert_eq!(
            normalize_planner_api_base_url("https://ark.example.test/api/v3/").unwrap(),
            "https://ark.example.test/api/v3"
        );
        assert!(normalize_planner_api_base_url("ftp://example.com").is_err());
        assert!(normalize_planner_api_base_url("https://user:pass@example.com/v3").is_err());
        assert!(normalize_planner_api_base_url("https://example.com/v3?a=1").is_err());
        assert!(normalize_planner_api_base_url("https://example.com/v3#frag").is_err());
    }

    #[test]
    fn module_settings_fix_canonical_endpoints() {
        let schema = module_settings_schema();
        assert_eq!(schema["properties"]["plannerBaseUrl"]["readOnly"], true);
        assert_eq!(
            schema["properties"]["plannerBaseUrl"]["const"],
            CANONICAL_PLANNER_BASE_URL
        );
        let (ok, errors) = validate_module_settings_patch(&json!({
            "plannerBaseUrl": "http://localhost:38189",
            "toolHealthPath": "/other"
        }));
        assert!(!ok);
        assert_eq!(errors.len(), 2);

        let applied = apply_module_settings_from_value(&json!({
            "plannerBaseUrl": "http://127.0.0.1:9999",
            "toolBaseUrl": "http://127.0.0.1:9998",
            "mcpBaseUrl": "http://127.0.0.1:9997",
            "plannerHealthPath": "/wrong",
            "toolHealthPath": "/wrong",
            "mcpHealthPath": "/wrong",
            "redactSensitiveOutput": false
        }));
        assert_eq!(applied.planner_base_url, CANONICAL_PLANNER_BASE_URL);
        assert_eq!(applied.tool_base_url, CANONICAL_TOOL_BASE_URL);
        assert_eq!(applied.mcp_base_url, CANONICAL_MCP_BASE_URL);
        assert!(!applied.redact_sensitive_output);
    }

    #[test]
    fn planner_override_toml_never_contains_secrets() {
        let toml = build_planner_override_toml("https://ark.example.test/api/v3");
        assert!(toml.contains("https://ark.example.test/api/v3"));
        assert!(toml.contains("api_key = \"\""));
        assert!(toml.contains("auth_api_key = \"\""));
        assert!(toml.contains("doubao-seed-2-0-lite-260428"));
    }
}
