use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub const PROVIDER_TENCENT_DNSPOD: &str = "tencent-dnspod";
pub const DEFAULT_TTL_SECONDS: u32 = 600;
pub const DEFAULT_CHECK_INTERVAL_MINUTES: u64 = 1;
pub const SCHEMA_VERSION: u32 = 1;
pub const MAX_WATCH_BACKOFF: Duration = Duration::from_secs(3600);

static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DdnsConfig {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    #[serde(default = "default_provider")]
    pub provider: String,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub clear_same_name_records: bool,
    #[serde(default)]
    pub secret_id: String,
    #[serde(default)]
    pub secret_token: String,
    #[serde(default = "default_ip_source")]
    pub ip_source: String,
    #[serde(default)]
    pub adapter_description: String,
    #[serde(default)]
    pub main_domain: String,
    #[serde(default)]
    pub sub_domain: String,
    #[serde(default = "default_check_interval_minutes")]
    pub check_interval_minutes: i64,
    #[serde(default = "default_ttl_seconds")]
    pub ttl_seconds: i64,
    #[serde(default)]
    pub data_root: String,
}

impl std::fmt::Debug for DdnsConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DdnsConfig")
            .field("schema_version", &self.schema_version)
            .field("provider", &self.provider)
            .field("enabled", &self.enabled)
            .field("clear_same_name_records", &self.clear_same_name_records)
            .field("secret_id", &"<redacted>")
            .field("secret_token", &"<redacted>")
            .field("ip_source", &self.ip_source)
            .field("adapter_description", &self.adapter_description)
            .field("main_domain", &self.main_domain)
            .field("sub_domain", &self.sub_domain)
            .field("check_interval_minutes", &self.check_interval_minutes)
            .field("ttl_seconds", &self.ttl_seconds)
            .field("data_root", &self.data_root)
            .finish()
    }
}

fn default_schema_version() -> u32 {
    SCHEMA_VERSION
}

fn default_provider() -> String {
    PROVIDER_TENCENT_DNSPOD.to_string()
}

fn default_enabled() -> bool {
    true
}

fn default_ip_source() -> String {
    "adapter".to_string()
}

fn default_check_interval_minutes() -> i64 {
    DEFAULT_CHECK_INTERVAL_MINUTES as i64
}

fn default_ttl_seconds() -> i64 {
    DEFAULT_TTL_SECONDS as i64
}

impl DdnsConfig {
    pub fn validate(&self) -> Result<()> {
        if self.main_domain.trim().is_empty()
            || self.sub_domain.trim().is_empty()
            || self.secret_id.trim().is_empty()
            || self.secret_token.trim().is_empty()
        {
            bail!(
                "ddns-config.json is incomplete: mainDomain/subDomain/secretId/secretToken are required."
            );
        }

        let provider = self.provider.trim();
        if !provider.is_empty() && !provider.eq_ignore_ascii_case(PROVIDER_TENCENT_DNSPOD) {
            bail!(
                "Unsupported DDNS provider '{provider}'; only '{PROVIDER_TENCENT_DNSPOD}' is supported."
            );
        }

        let ip_source = self.normalized_ip_source();
        if !matches!(ip_source.as_str(), "adapter" | "internet" | "wan") {
            bail!("Unsupported ipSource '{ip_source}'; expected 'adapter', 'internet', or 'wan'.");
        }

        if self.ttl_seconds <= 0 {
            bail!("ttlSeconds must be a positive integer.");
        }

        Ok(())
    }

    pub fn normalized_ip_source(&self) -> String {
        let s = self.ip_source.trim().to_ascii_lowercase();
        if s.is_empty() {
            "adapter".to_string()
        } else {
            s
        }
    }

    pub fn interval_minutes(&self) -> u64 {
        self.check_interval_minutes.max(1) as u64
    }

    pub fn interval_duration(&self) -> Duration {
        Duration::from_secs(self.interval_minutes().saturating_mul(60))
    }

    pub fn ttl_string(&self) -> String {
        self.ttl_seconds.max(1).to_string()
    }

    pub fn record_name(&self) -> String {
        let domain = self.main_domain.trim();
        let sub = self.sub_domain.trim();
        if sub.is_empty() {
            domain.to_string()
        } else {
            format!("{sub}.{domain}")
        }
    }

    pub fn login_token(&self) -> String {
        format!("{},{}", self.secret_id.trim(), self.secret_token.trim())
    }

    pub fn redact(&self, text: &str) -> String {
        let mut out = text.to_string();
        let login = self.login_token();
        if login != "," {
            out = out.replace(&login, "<redacted>");
            let encoded_login = percent_encode_form(&login);
            if !encoded_login.is_empty() {
                out = out.replace(&encoded_login, "<redacted>");
            }
        }
        let token = self.secret_token.trim();
        if !token.is_empty() {
            out = out.replace(token, "<redacted>");
            let encoded_token = percent_encode_form(token);
            if !encoded_token.is_empty() {
                out = out.replace(&encoded_token, "<redacted>");
            }
        }
        let id = self.secret_id.trim();
        if id.len() >= 4 {
            out = out.replace(id, "<redacted>");
            let encoded_id = percent_encode_form(id);
            if !encoded_id.is_empty() {
                out = out.replace(&encoded_id, "<redacted>");
            }
        }
        redact_sensitive(&out)
    }

    pub fn has_credentials(&self) -> bool {
        !self.secret_id.trim().is_empty() && !self.secret_token.trim().is_empty()
    }

    /// Returns a strictly non-secret view of the effective configuration.
    pub fn to_safe_json(&self, config_path: &Path, data_root: &Path) -> Value {
        json!({
            "schemaVersion": self.schema_version,
            "provider": self.provider,
            "configured": true,
            "enabled": self.enabled,
            "clearSameNameRecords": self.clear_same_name_records,
            "hasCredentials": self.has_credentials(),
            "ipSource": self.normalized_ip_source(),
            "adapterDescription": self.adapter_description,
            "mainDomain": self.main_domain,
            "subDomain": self.sub_domain,
            "record": self.record_name(),
            "checkIntervalMinutes": self.interval_minutes(),
            "ttlSeconds": self.ttl_seconds.max(1),
            "configPath": config_path.display().to_string(),
            "dataRoot": data_root.display().to_string(),
            "declaredSecrets": ["secretId", "secretToken"],
        })
    }
}

/// Computes bounded exponential backoff for watch retries.
/// `consecutive_failures == 0` returns `base` unchanged.
pub fn compute_backoff(base: Duration, consecutive_failures: u32, max_backoff: Duration) -> Duration {
    let effective_max = max_backoff.max(base);
    if consecutive_failures == 0 {
        return base;
    }
    let shift = consecutive_failures.saturating_sub(1).min(20);
    let factor = 1u32.checked_shl(shift).unwrap_or(u32::MAX);
    base.saturating_mul(factor).min(effective_max)
}

/// Scrubs common credential patterns (`login_token=...`, `Bearer ...`, URL userinfo,
/// and secret-valued query/form keys) from diagnostic or error strings.
pub fn redact_sensitive(text: &str) -> String {
    let mut out = scrub_key_value_secret(text, "login_token=");
    out = scrub_key_value_secret(&out, "secret_token=");
    out = scrub_key_value_secret(&out, "secretToken=");
    out = scrub_key_value_secret(&out, "secret_id=");
    out = scrub_key_value_secret(&out, "secretId=");
    out = scrub_key_value_secret(&out, "api_key=");
    out = scrub_key_value_secret(&out, "password=");
    out = scrub_key_value_secret(&out, "token=");
    out = scrub_bearer(&out);
    scrub_url_userinfo(&out)
}

fn scrub_key_value_secret(input: &str, key_eq: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let needle = key_eq.to_ascii_lowercase();
    if !lower.contains(&needle) {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0;
    while let Some(rel) = lower[cursor..].find(&needle) {
        let start = cursor + rel;
        let val_start = start + needle.len();
        out.push_str(&input[cursor..val_start]);
        let rest = &input[val_start..];
        let val_end = rest
            .find(|c: char| {
                matches!(
                    c,
                    '&' | ' ' | '\t' | '\r' | '\n' | '"' | '\'' | ';' | ',' | ')' | ']' | '}'
                )
            })
            .unwrap_or(rest.len());
        if val_end == 0 {
            cursor = val_start;
            continue;
        }
        // Keep comma-separated DNSPod login_token (`id,token`) redacted as one unit.
        let end = if needle == "login_token=" && rest.as_bytes().get(val_end) == Some(&b',') {
            let after_comma = &rest[val_end + 1..];
            let second_end = after_comma
                .find(|c: char| {
                    matches!(
                        c,
                        '&' | ' ' | '\t' | '\r' | '\n' | '"' | '\'' | ';' | ')' | ']' | '}'
                    )
                })
                .unwrap_or(after_comma.len());
            val_end + 1 + second_end
        } else {
            val_end
        };
        out.push_str("<redacted>");
        cursor = val_start + end;
    }
    out.push_str(&input[cursor..]);
    out
}

fn scrub_bearer(input: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let needle = "bearer ";
    if !lower.contains(needle) {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0;
    while let Some(rel) = lower[cursor..].find(needle) {
        let start = cursor + rel;
        let val_start = start + needle.len();
        out.push_str(&input[cursor..val_start]);
        let rest = &input[val_start..];
        let val_end = rest
            .find(|c: char| matches!(c, ' ' | '\t' | '\r' | '\n' | '"' | '\'' | ';' | ')' | '}'))
            .unwrap_or(rest.len());
        if val_end > 0 {
            out.push_str("<redacted>");
            cursor = val_start + val_end;
        } else {
            cursor = val_start;
        }
    }
    out.push_str(&input[cursor..]);
    out
}

fn scrub_url_userinfo(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0;
    while let Some(rel) = input[cursor..].find("://") {
        let scheme_end = cursor + rel + 3;
        out.push_str(&input[cursor..scheme_end]);
        let rest = &input[scheme_end..];
        let authority_end = rest
            .find(|c: char| matches!(c, '/' | '?' | '#' | ' ' | '\t' | '\r' | '\n' | '"' | '\''))
            .unwrap_or(rest.len());
        let authority = &rest[..authority_end];
        if let Some(at_pos) = authority.rfind('@') {
            out.push_str("<redacted>@");
            out.push_str(&authority[at_pos + 1..]);
        } else {
            out.push_str(authority);
        }
        cursor = scheme_end + authority_end;
    }
    out.push_str(&input[cursor..]);
    out
}

#[derive(Clone, Debug)]
pub struct LoadedConfig {
    pub path: PathBuf,
    pub config: DdnsConfig,
    pub data_root: PathBuf,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DdnsState {
    pub schema_version: u32,
    pub provider: String,
    pub checked_at: String,
    pub checked_at_utc: String,
    pub wan_ip: String,
    pub domain_ip: String,
    pub record: String,
    pub record_id: String,
    pub updated: bool,
    pub message: String,
}

pub fn default_data_root(root: &Path) -> PathBuf {
    root.join("ddns")
}

pub fn resolve_config_path(root: &Path, explicit: Option<&str>) -> Result<PathBuf> {
    if let Some(raw) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        let candidate = PathBuf::from(raw);
        let resolved = if candidate.is_absolute() {
            candidate
        } else {
            let under_root = root.join(&candidate);
            if under_root.is_file() {
                under_root
            } else {
                candidate
            }
        };
        if resolved.is_file() {
            return Ok(resolved);
        }
        bail!("ddns-config.json was not found: {}", resolved.display());
    }

    let candidates = [
        root.join("ddns").join("ddns-config.json"),
        root.join("state")
            .join("tools")
            .join("ddns")
            .join("ddns-config.json"),
        root.join("tools").join("ddns").join("ddns-config.json"),
        root.join("ddns-config.json"),
    ];

    for candidate in &candidates {
        if candidate.is_file() {
            return Ok(candidate.clone());
        }
    }

    let looked = candidates
        .iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    bail!("ddns-config.json was not found. Looked in: {looked}")
}

pub fn resolve_data_root(root: &Path, config: &DdnsConfig) -> PathBuf {
    let raw = config.data_root.trim();
    if raw.is_empty() {
        return default_data_root(root);
    }
    let path = PathBuf::from(raw);
    if path.is_absolute() {
        path
    } else {
        root.join(path)
    }
}

pub fn load_config(root: &Path, explicit_path: Option<&str>) -> Result<LoadedConfig> {
    let path = resolve_config_path(root, explicit_path)?;
    let raw = std::fs::read_to_string(&path)
        .with_context(|| format!("Failed to read DDNS config at {}", path.display()))?;
    let trimmed = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    let config: DdnsConfig = serde_json::from_str(trimmed)
        .with_context(|| format!("Failed to parse DDNS config at {}", path.display()))?;
    config.validate()?;
    let data_root = resolve_data_root(root, &config);
    Ok(LoadedConfig {
        path,
        config,
        data_root,
    })
}

pub fn unconfigured_status(message: &str) -> Value {
    json!({
        "schemaVersion": SCHEMA_VERSION,
        "provider": PROVIDER_TENCENT_DNSPOD,
        "configured": false,
        "checkedAt": Value::Null,
        "wanIp": Value::Null,
        "domainIp": Value::Null,
        "updated": false,
        "message": message,
    })
}

pub fn empty_status() -> Value {
    json!({
        "schemaVersion": SCHEMA_VERSION,
        "checkedAt": Value::Null,
        "wanIp": Value::Null,
        "domainIp": Value::Null,
        "updated": false,
        "message": "No update has run yet.",
    })
}

pub fn format_timestamps(now: SystemTime) -> (String, String) {
    let dur = now.duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = dur.as_secs() as i64;
    let nanos = dur.subsec_nanos();
    let (year, month, day, hour, minute, second) = civil_from_unix_secs(secs);
    let human = format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}");
    let micros = nanos / 1000;
    let utc =
        format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{micros:06}Z");
    (human, utc)
}

/// Howard Hinnant's civil-from-days conversion for UTC Unix timestamps.
fn civil_from_unix_secs(unix_secs: i64) -> (i32, u32, u32, u32, u32, u32) {
    let days = unix_secs.div_euclid(86_400);
    let secs_of_day = unix_secs.rem_euclid(86_400) as u32;
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = (y + i64::from(m <= 2)) as i32;
    (year, m, d, hour, minute, second)
}

pub fn write_atomic(path: &Path, content: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create directory {}", parent.display()))?;
    }
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("ddns-state.json");
    let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_file_name(format!(".{file_name}.{}.{seq}.tmp", std::process::id()));
    std::fs::write(&tmp, content)
        .with_context(|| format!("Failed to write temp file {}", tmp.display()))?;
    if let Err(err) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err).with_context(|| format!("Failed to commit {}", path.display()));
    }
    Ok(())
}

pub fn append_log(path: &Path, line: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create log directory {}", parent.display()))?;
    }
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("Failed to open log file {}", path.display()))?;
    writeln!(file, "{line}")
        .with_context(|| format!("Failed to append to log file {}", path.display()))?;
    Ok(())
}

pub fn percent_encode_form(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'*' => {
                out.push(byte as char);
            }
            b' ' => out.push('+'),
            b => {
                const HEX: &[u8; 16] = b"0123456789ABCDEF";
                out.push('%');
                out.push(HEX[(b >> 4) as usize] as char);
                out.push(HEX[(b & 0x0f) as usize] as char);
            }
        }
    }
    out
}

pub fn encode_form_body(fields: &[(&str, &str)]) -> String {
    fields
        .iter()
        .map(|(k, v)| format!("{}={}", percent_encode_form(k), percent_encode_form(v)))
        .collect::<Vec<_>>()
        .join("&")
}
