//! Managed supervision of the existing, explicitly opted-in `mpt-transfer-mcp.exe`
//! companion under the current Windows user during native `mpt-core` startup.
//!
//! Lifecycle boundaries:
//! - Works for standard, portable, and custom `MPT_DATA_ROOT` installations on Windows:
//!   - `root` is any valid local absolute directory.
//!   - `std::env::current_exe()` is any valid local absolute `mpt-core.exe` path.
//!   - Sibling `<install_dir>\mpt-transfer-mcp.exe` exists as a regular, non-reparse file.
//!   - `<root>\ServiceManager\units\mpt-transfer-mcp.service.json` exists as a bounded regular,
//!     non-reparse file with exact `id == "mpt-transfer-mcp.service"`, `autostart == true`,
//!     `enabled` omitted or `true`, `environment.MPT_MCP_TOKEN_FILE` pointing to
//!     `<install_dir>\TransferMcp\http.token` or `<root>\TransferMcp\http.token`, and a valid
//!     numeric loopback port (`1..=65535`).
//! - Never invokes a shell or allocates a console (`CREATE_NO_WINDOW`), suppresses stdio, sets
//!   `kill_on_drop(true)`, leaves any already-busy local port untouched, and reaps strictly the
//!   owned child process handle on cancellation.

#[cfg(any(windows, test))]
use std::collections::BTreeMap;
#[cfg(any(windows, test))]
use std::ffi::{OsStr, OsString};
#[cfg(any(windows, test))]
use std::io::ErrorKind;
#[cfg(windows)]
use std::io::Read;
#[cfg(any(windows, test))]
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddrV4, SocketAddrV6};
#[cfg(windows)]
use std::path::Path;
use std::path::PathBuf;
#[cfg(windows)]
use std::process::Stdio;
#[cfg(any(windows, test))]
use std::time::Duration;

#[cfg(any(windows, test))]
use serde_json::Value;
use tokio_util::sync::CancellationToken;

#[cfg(any(windows, test))]
const UNIT_ID: &str = "mpt-transfer-mcp.service";
#[cfg(any(windows, test))]
const TOKEN_FILE_ENV: &str = "MPT_MCP_TOKEN_FILE";
#[cfg(any(windows, test))]
const PORT_ENV: &str = "MPT_MCP_PORT";
#[cfg(any(windows, test))]
const ENDPOINT_ENV: &str = "MPT_ENDPOINT_ADDRESS";
#[cfg(any(windows, test))]
const DATA_ROOT_ENV: &str = "MPT_DATA_ROOT";
#[cfg(any(windows, test))]
const LOCAL_APP_DATA_ENV: &str = "LOCALAPPDATA";
#[cfg(any(windows, test))]
const MAX_ENDPOINT_BYTES: usize = 1024;

#[cfg(any(windows, test))]
const INITIAL_RETRY_BACKOFF: Duration = Duration::from_secs(1);
#[cfg(any(windows, test))]
const MAX_RETRY_BACKOFF: Duration = Duration::from_secs(60);

#[cfg(windows)]
const MAX_MANIFEST_BYTES: u64 = 64 * 1024;
#[cfg(windows)]
const MAX_CONSECUTIVE_FAILURES: u32 = 5;
#[cfg(windows)]
const HEALTHY_UPTIME_RESET: Duration = Duration::from_secs(60);
#[cfg(windows)]
const CHILD_REAP_TIMEOUT: Duration = Duration::from_secs(5);
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[cfg(any(windows, test))]
const INHERITED_OS_ENV_ALLOWLIST: &[(&str, &str)] = &[
    ("SYSTEMROOT", "SystemRoot"),
    ("WINDIR", "windir"),
    ("SYSTEMDRIVE", "SystemDrive"),
    ("TEMP", "TEMP"),
    ("TMP", "TMP"),
    ("USERPROFILE", "USERPROFILE"),
    ("APPDATA", "APPDATA"),
    ("USERNAME", "USERNAME"),
    ("USERDOMAIN", "USERDOMAIN"),
    ("COMPUTERNAME", "COMPUTERNAME"),
    ("HOMEDRIVE", "HOMEDRIVE"),
    ("HOMEPATH", "HOMEPATH"),
    ("OS", "OS"),
    ("NUMBER_OF_PROCESSORS", "NUMBER_OF_PROCESSORS"),
    ("PROCESSOR_ARCHITECTURE", "PROCESSOR_ARCHITECTURE"),
];

/// Supervises the opted-in Windows `mpt-transfer-mcp.exe` companion until `cancel` fires,
/// the companion is not opted in / ineligible, the configured local port is already busy, or
/// the bounded restart retry budget is exhausted.
pub(crate) async fn supervise(root: PathBuf, endpoint: String, cancel: CancellationToken) {
    #[cfg(windows)]
    {
        supervise_windows(root, endpoint, cancel).await;
    }
    #[cfg(not(windows))]
    {
        let _ = (root, endpoint, cancel);
    }
}

#[cfg(any(windows, test))]
#[derive(Debug, Clone, PartialEq, Eq)]
struct NormalizedWindowsPath {
    display: String,
    key: String,
}

#[cfg(any(windows, test))]
#[derive(Debug, Clone, PartialEq, Eq)]
struct StandardPaths {
    local_app_data: Option<NormalizedWindowsPath>,
    data_root: NormalizedWindowsPath,
    service_manager_dir: NormalizedWindowsPath,
    units_dir: NormalizedWindowsPath,
    manifest_path: NormalizedWindowsPath,
    install_token_dir: NormalizedWindowsPath,
    install_token_file: NormalizedWindowsPath,
    data_token_dir: NormalizedWindowsPath,
    data_token_file: NormalizedWindowsPath,
    install_dir: NormalizedWindowsPath,
    core_exe: NormalizedWindowsPath,
    companion_exe: NormalizedWindowsPath,
}

#[cfg(any(windows, test))]
#[derive(Debug, Clone, PartialEq, Eq)]
struct CompanionConfig {
    local_app_data: Option<String>,
    data_root: String,
    install_dir: String,
    companion_exe: String,
    token_dir: String,
    token_file: String,
    port: u16,
}

#[cfg(any(windows, test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SkipReason {
    #[cfg(windows)]
    InvalidEndpoint,
    InvalidLocalAppData,
    NonStandardRoot,
    NonStandardExecutable,
    InvalidManifest,
    WrongUnitId,
    NotAutostart,
    Disabled,
    InvalidTokenPath,
    MissingPort,
    InvalidPort,
    ConflictingPort,
    #[cfg(windows)]
    MissingCompanionBinary,
    #[cfg(windows)]
    UnsafePath,
    #[cfg(windows)]
    ManifestUnreadable,
    #[cfg(windows)]
    ManifestTooLarge,
}

#[cfg(any(windows, test))]
impl SkipReason {
    #[cfg(windows)]
    fn as_str(self) -> &'static str {
        match self {
            Self::InvalidEndpoint => "invalid-endpoint",
            Self::InvalidLocalAppData => "invalid-local-app-data",
            Self::NonStandardRoot => "non-standard-root",
            Self::NonStandardExecutable => "non-standard-executable",
            Self::InvalidManifest => "invalid-manifest",
            Self::WrongUnitId => "wrong-unit-id",
            Self::NotAutostart => "not-autostart",
            Self::Disabled => "disabled",
            Self::InvalidTokenPath => "invalid-token-path",
            Self::MissingPort => "missing-port",
            Self::InvalidPort => "invalid-port",
            Self::ConflictingPort => "conflicting-port",
            Self::MissingCompanionBinary => "missing-companion-binary",
            Self::UnsafePath => "unsafe-path",
            Self::ManifestUnreadable => "manifest-unreadable",
            Self::ManifestTooLarge => "manifest-too-large",
        }
    }
}

#[cfg(any(windows, test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PortAvailability {
    Free,
    Busy,
    Unavailable,
}

#[cfg(any(windows, test))]
fn is_valid_endpoint(endpoint: &str) -> bool {
    !endpoint.is_empty()
        && endpoint.len() <= MAX_ENDPOINT_BYTES
        && endpoint == endpoint.trim()
        && !endpoint.chars().any(char::is_control)
}

#[cfg(any(windows, test))]
fn normalize_windows_path(raw: &str, allow_trailing_sep: bool) -> Option<NormalizedWindowsPath> {
    if raw.is_empty() || raw.chars().any(char::is_control) {
        return None;
    }
    let normalized = raw.replace('/', "\\");
    if normalized
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(r"\\?\UNC\"))
    {
        return None;
    }
    let stripped = normalized.strip_prefix(r"\\?\").unwrap_or(&normalized);
    let bytes = stripped.as_bytes();
    if bytes.len() < 3 || !bytes[0].is_ascii_alphabetic() || bytes[1] != b':' || bytes[2] != b'\\' {
        return None;
    }
    let drive = bytes[0] as char;
    let raw_rest = &stripped[3..];
    let rest = if allow_trailing_sep {
        raw_rest.strip_suffix('\\').unwrap_or(raw_rest)
    } else {
        raw_rest
    };
    if rest.is_empty() {
        return None;
    }
    for part in rest.split('\\') {
        if part.is_empty()
            || part == "."
            || part == ".."
            || part.ends_with(' ')
            || part.ends_with('.')
            || part
                .chars()
                .any(|ch| matches!(ch, ':' | '*' | '?' | '"' | '<' | '>' | '|'))
        {
            return None;
        }
    }
    let display = format!("{drive}:\\{rest}");
    let key = display.to_ascii_lowercase();
    Some(NormalizedWindowsPath { display, key })
}

#[cfg(any(windows, test))]
fn join_windows(base: &NormalizedWindowsPath, segments: &[&str]) -> NormalizedWindowsPath {
    let mut display = base.display.clone();
    for seg in segments {
        display.push('\\');
        display.push_str(seg);
    }
    let key = display.to_ascii_lowercase();
    NormalizedWindowsPath { display, key }
}

#[cfg(any(windows, test))]
fn validate_layout_paths(
    root: &str,
    current_exe: &str,
    local_app_data: Option<&OsStr>,
) -> Result<StandardPaths, SkipReason> {
    let local = match local_app_data {
        Some(raw) if !raw.is_empty() => {
            let s = raw.to_str().ok_or(SkipReason::InvalidLocalAppData)?;
            Some(normalize_windows_path(s, true).ok_or(SkipReason::InvalidLocalAppData)?)
        }
        _ => None,
    };
    let data_root = normalize_windows_path(root, true).ok_or(SkipReason::NonStandardRoot)?;
    let core_exe =
        normalize_windows_path(current_exe, false).ok_or(SkipReason::NonStandardExecutable)?;
    let (install_dir_raw, exe_name) = core_exe
        .display
        .rsplit_once('\\')
        .ok_or(SkipReason::NonStandardExecutable)?;
    if !exe_name.eq_ignore_ascii_case("mpt-core.exe") {
        return Err(SkipReason::NonStandardExecutable);
    }
    let install_dir = normalize_windows_path(install_dir_raw, true)
        .ok_or(SkipReason::NonStandardExecutable)?;
    let service_manager_dir = join_windows(&data_root, &["ServiceManager"]);
    let units_dir = join_windows(&service_manager_dir, &["units"]);
    let manifest_path = join_windows(&units_dir, &["mpt-transfer-mcp.service.json"]);
    let install_token_dir = join_windows(&install_dir, &["TransferMcp"]);
    let install_token_file = join_windows(&install_token_dir, &["http.token"]);
    let data_token_dir = join_windows(&data_root, &["TransferMcp"]);
    let data_token_file = join_windows(&data_token_dir, &["http.token"]);
    let companion_exe = join_windows(&install_dir, &["mpt-transfer-mcp.exe"]);
    Ok(StandardPaths {
        local_app_data: local,
        data_root,
        service_manager_dir,
        units_dir,
        manifest_path,
        install_token_dir,
        install_token_file,
        data_token_dir,
        data_token_file,
        install_dir,
        core_exe,
        companion_exe,
    })
}

#[cfg(any(windows, test))]
fn parse_strict_port(raw: &str) -> Option<u16> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if raw.len() > 1 && raw.starts_with('0') {
        return None;
    }
    let port = raw.parse::<u16>().ok()?;
    (port != 0).then_some(port)
}

#[cfg(any(windows, test))]
fn parse_loopback_tcp_port(raw: &str) -> Option<u16> {
    if raw.is_empty() || raw.chars().any(char::is_control) {
        return None;
    }
    let port_str = if let Some(rest) = raw.strip_prefix("[::1]:") {
        rest
    } else {
        let (host, rest) = raw.split_once(':')?;
        if host == "127.0.0.1" || host.eq_ignore_ascii_case("localhost") {
            rest
        } else {
            return None;
        }
    };
    parse_strict_port(port_str)
}

#[cfg(any(windows, test))]
fn parse_manifest(raw_json: &str, paths: &StandardPaths) -> Result<CompanionConfig, SkipReason> {
    let trimmed = raw_json.trim_start_matches('\u{feff}');
    let Value::Object(map) =
        serde_json::from_str::<Value>(trimmed).map_err(|_| SkipReason::InvalidManifest)?
    else {
        return Err(SkipReason::InvalidManifest);
    };

    if map.get("id").and_then(Value::as_str) != Some(UNIT_ID) {
        return Err(SkipReason::WrongUnitId);
    }
    if map.get("autostart").and_then(Value::as_bool) != Some(true) {
        return Err(SkipReason::NotAutostart);
    }
    match map.get("enabled") {
        None | Some(Value::Bool(true)) => {}
        Some(_) => return Err(SkipReason::Disabled),
    }

    // Only `environment.MPT_MCP_TOKEN_FILE` and numeric `environment.MPT_MCP_PORT` (plus an
    // optional consistent loopback TCP readiness port) are inspected. Every other manifest
    // field (`exec`, `arguments`, `workingDirectory`, `dataRoots`, foreign env vars) is ignored.
    let Some(Value::Object(env_map)) = map.get("environment") else {
        return Err(SkipReason::InvalidTokenPath);
    };

    let mut token_value: Option<&str> = None;
    let mut env_port_raw: Option<&Value> = None;
    for (key, value) in env_map {
        if key.eq_ignore_ascii_case(TOKEN_FILE_ENV) {
            if token_value.is_some() {
                return Err(SkipReason::InvalidTokenPath);
            }
            token_value = Some(value.as_str().ok_or(SkipReason::InvalidTokenPath)?);
        } else if key.eq_ignore_ascii_case(PORT_ENV) {
            if env_port_raw.is_some() {
                return Err(SkipReason::InvalidPort);
            }
            env_port_raw = Some(value);
        }
    }

    let raw_token = token_value.ok_or(SkipReason::InvalidTokenPath)?;
    let normalized_token =
        normalize_windows_path(raw_token, false).ok_or(SkipReason::InvalidTokenPath)?;
    let (token_dir, token_file) = if normalized_token.key == paths.install_token_file.key {
        (
            paths.install_token_dir.display.clone(),
            paths.install_token_file.display.clone(),
        )
    } else if normalized_token.key == paths.data_token_file.key {
        (
            paths.data_token_dir.display.clone(),
            paths.data_token_file.display.clone(),
        )
    } else {
        return Err(SkipReason::InvalidTokenPath);
    };

    let env_port = match env_port_raw {
        Some(Value::String(raw_port)) => {
            Some(parse_strict_port(raw_port).ok_or(SkipReason::InvalidPort)?)
        }
        Some(_) => return Err(SkipReason::InvalidPort),
        None => None,
    };

    let readiness_port = match map.get("readiness") {
        None | Some(Value::Null) => None,
        Some(Value::Object(readiness)) => {
            let kind = match readiness.get("kind") {
                None | Some(Value::Null) => "",
                Some(Value::String(raw)) => raw.trim(),
                Some(_) => return Err(SkipReason::InvalidManifest),
            };
            if kind.eq_ignore_ascii_case("tcp") {
                let addr = readiness
                    .get("address")
                    .and_then(Value::as_str)
                    .ok_or(SkipReason::InvalidPort)?;
                Some(parse_loopback_tcp_port(addr).ok_or(SkipReason::InvalidPort)?)
            } else {
                None
            }
        }
        Some(_) => return Err(SkipReason::InvalidManifest),
    };

    let port = match (env_port, readiness_port) {
        (Some(a), Some(b)) if a != b => return Err(SkipReason::ConflictingPort),
        (Some(a), _) => a,
        (None, Some(b)) => b,
        (None, None) => return Err(SkipReason::MissingPort),
    };

    Ok(CompanionConfig {
        local_app_data: paths.local_app_data.as_ref().map(|p| p.display.clone()),
        data_root: paths.data_root.display.clone(),
        install_dir: paths.install_dir.display.clone(),
        companion_exe: paths.companion_exe.display.clone(),
        token_dir,
        token_file,
        port,
    })
}

#[cfg(any(windows, test))]
fn build_child_env(
    config: &CompanionConfig,
    endpoint: &str,
    inherited_env: impl IntoIterator<Item = (OsString, OsString)>,
) -> BTreeMap<String, OsString> {
    let mut env: BTreeMap<String, OsString> = BTreeMap::new();
    for (key, value) in inherited_env {
        let Some(key_str) = key.to_str() else {
            continue;
        };
        if value.as_encoded_bytes().contains(&0) {
            continue;
        }
        if let Some(&(_, canonical)) = INHERITED_OS_ENV_ALLOWLIST
            .iter()
            .find(|&&(allowed, _)| key_str.eq_ignore_ascii_case(allowed))
        {
            env.entry(canonical.to_owned()).or_insert(value);
        }
    }
    if let Some(local) = config.local_app_data.as_deref() {
        env.insert(LOCAL_APP_DATA_ENV.to_owned(), OsString::from(local));
    }
    env.insert(DATA_ROOT_ENV.to_owned(), OsString::from(&config.data_root));
    env.insert(
        TOKEN_FILE_ENV.to_owned(),
        OsString::from(&config.token_file),
    );
    env.insert(PORT_ENV.to_owned(), OsString::from(config.port.to_string()));
    env.insert(ENDPOINT_ENV.to_owned(), OsString::from(endpoint));
    env
}

#[cfg(any(windows, test))]
fn retry_backoff(attempt_index: u32) -> Duration {
    let shift = attempt_index.min(6);
    let factor = 1u32 << shift;
    INITIAL_RETRY_BACKOFF
        .saturating_mul(factor)
        .min(MAX_RETRY_BACKOFF)
}

#[cfg(any(windows, test))]
fn classify_bind_error(err: &std::io::Error) -> PortAvailability {
    match err.kind() {
        ErrorKind::AddrInUse | ErrorKind::PermissionDenied => PortAvailability::Busy,
        _ => PortAvailability::Unavailable,
    }
}

#[cfg(any(windows, test))]
fn combine_port_availability(
    v4_status: PortAvailability,
    v6_status: PortAvailability,
) -> PortAvailability {
    match (v4_status, v6_status) {
        (PortAvailability::Busy, _) | (_, PortAvailability::Busy) => PortAvailability::Busy,
        (PortAvailability::Free, PortAvailability::Free | PortAvailability::Unavailable) => {
            PortAvailability::Free
        }
        (PortAvailability::Unavailable, PortAvailability::Free | PortAvailability::Unavailable) => {
            PortAvailability::Unavailable
        }
    }
}

#[cfg(any(windows, test))]
async fn probe_local_port(port: u16) -> PortAvailability {
    if port == 0 {
        return PortAvailability::Unavailable;
    }
    let v4 = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);
    let v6 = SocketAddrV6::new(Ipv6Addr::LOCALHOST, port, 0, 0);
    let v4_res = tokio::net::TcpListener::bind(v4).await;
    let v6_res = tokio::net::TcpListener::bind(v6).await;

    // `mpt-transfer-mcp` binds strictly to `127.0.0.1:<port>`, so IPv4 must be Free;
    // IPv6 being unavailable is allowed while any busy loopback listener stays untouched.
    let v4_status = match &v4_res {
        Ok(_) => PortAvailability::Free,
        Err(err) => classify_bind_error(err),
    };
    let v6_status = match &v6_res {
        Ok(_) => PortAvailability::Free,
        Err(err) => classify_bind_error(err),
    };
    combine_port_availability(v4_status, v6_status)
}

#[cfg(windows)]
fn is_reparse_point(meta: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
}

#[cfg(windows)]
fn is_regular_non_reparse_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    meta.is_file() && !is_reparse_point(&meta)
}

#[cfg(windows)]
fn is_real_dir(path: &Path) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    meta.is_dir() && !is_reparse_point(&meta)
}

#[cfg(windows)]
fn read_bounded_utf8(path: &Path, max_bytes: u64) -> Result<String, SkipReason> {
    let file = std::fs::File::open(path).map_err(|_| SkipReason::ManifestUnreadable)?;
    let mut buf = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|_| SkipReason::ManifestUnreadable)?;
    if buf.len() as u64 > max_bytes {
        return Err(SkipReason::ManifestTooLarge);
    }
    String::from_utf8(buf).map_err(|_| SkipReason::InvalidManifest)
}

#[cfg(windows)]
fn resolve_companion_config(
    root: &Path,
    current_exe: &Path,
    local_app_data: Option<&OsStr>,
) -> Result<Option<CompanionConfig>, SkipReason> {
    let root_str = root.to_str().ok_or(SkipReason::NonStandardRoot)?;
    let exe_str = current_exe
        .to_str()
        .ok_or(SkipReason::NonStandardExecutable)?;
    let paths = validate_layout_paths(root_str, exe_str, local_app_data)?;

    let install_dir = Path::new(&paths.install_dir.display);
    let core_exe = Path::new(&paths.core_exe.display);
    let companion_exe = Path::new(&paths.companion_exe.display);
    let data_root = Path::new(&paths.data_root.display);
    let service_manager_dir = Path::new(&paths.service_manager_dir.display);
    let units_dir = Path::new(&paths.units_dir.display);
    let manifest_path = Path::new(&paths.manifest_path.display);

    if !is_real_dir(install_dir) || !is_regular_non_reparse_file(core_exe) {
        return Err(SkipReason::UnsafePath);
    }
    if !is_regular_non_reparse_file(companion_exe) {
        return Err(SkipReason::MissingCompanionBinary);
    }
    if !is_real_dir(data_root) || !is_real_dir(service_manager_dir) || !is_real_dir(units_dir) {
        return Ok(None);
    }

    let manifest_meta = match std::fs::symlink_metadata(manifest_path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(SkipReason::ManifestUnreadable),
    };
    if !manifest_meta.is_file() || is_reparse_point(&manifest_meta) {
        return Err(SkipReason::UnsafePath);
    }
    if manifest_meta.len() > MAX_MANIFEST_BYTES {
        return Err(SkipReason::ManifestTooLarge);
    }

    let raw_json = read_bounded_utf8(manifest_path, MAX_MANIFEST_BYTES)?;
    let config = parse_manifest(&raw_json, &paths)?;
    let token_dir = Path::new(&config.token_dir);
    let token_file = Path::new(&config.token_file);

    match std::fs::symlink_metadata(token_dir) {
        Ok(meta) if meta.is_dir() && !is_reparse_point(&meta) => {}
        Ok(_) => return Err(SkipReason::UnsafePath),
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(_) => return Err(SkipReason::UnsafePath),
    }
    match std::fs::symlink_metadata(token_file) {
        Ok(meta) if meta.is_file() && !is_reparse_point(&meta) => {}
        Ok(_) => return Err(SkipReason::UnsafePath),
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(_) => return Err(SkipReason::UnsafePath),
    }

    Ok(Some(config))
}

#[cfg(windows)]
fn build_command(
    config: &CompanionConfig,
    endpoint: &str,
    inherited_env: impl IntoIterator<Item = (OsString, OsString)>,
) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(&config.companion_exe);
    cmd.current_dir(&config.install_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .env_clear()
        .envs(build_child_env(config, endpoint, inherited_env))
        .creation_flags(CREATE_NO_WINDOW);
    cmd
}

#[cfg(windows)]
async fn reap_owned_child(child: &mut tokio::process::Child) {
    if let Ok(Some(_)) = child.try_wait() {
        return;
    }
    if let Err(err) = child.start_kill() {
        tracing::debug!(
            target: "mpt_core::transfer_companion",
            kind = ?err.kind(),
            "start_kill on owned transfer MCP companion returned error"
        );
    }
    if tokio::time::timeout(CHILD_REAP_TIMEOUT, child.wait())
        .await
        .is_err()
    {
        tracing::warn!(
            target: "mpt_core::transfer_companion",
            "timed out waiting to reap owned transfer MCP companion"
        );
    }
}

#[cfg(windows)]
async fn supervise_windows(root: PathBuf, endpoint: String, cancel: CancellationToken) {
    if cancel.is_cancelled() {
        return;
    }
    if !is_valid_endpoint(&endpoint) {
        tracing::debug!(
            target: "mpt_core::transfer_companion",
            reason = SkipReason::InvalidEndpoint.as_str(),
            "transfer MCP companion disabled"
        );
        return;
    }
    let local_app_data = std::env::var_os(LOCAL_APP_DATA_ENV);
    let Ok(current_exe) = std::env::current_exe() else {
        tracing::debug!(
            target: "mpt_core::transfer_companion",
            reason = SkipReason::NonStandardExecutable.as_str(),
            "transfer MCP companion disabled"
        );
        return;
    };

    let mut failures: u32 = 0;
    loop {
        if cancel.is_cancelled() {
            return;
        }
        let config = match resolve_companion_config(&root, &current_exe, local_app_data.as_deref()) {
            Ok(Some(config)) => config,
            Ok(None) => return,
            Err(reason) => {
                tracing::debug!(
                    target: "mpt_core::transfer_companion",
                    reason = reason.as_str(),
                    "transfer MCP companion not started"
                );
                return;
            }
        };

        match probe_local_port(config.port).await {
            PortAvailability::Free => {}
            PortAvailability::Busy => {
                tracing::info!(
                    target: "mpt_core::transfer_companion",
                    port = config.port,
                    "transfer MCP local port already busy; leaving existing listener untouched"
                );
                return;
            }
            PortAvailability::Unavailable => {
                tracing::warn!(
                    target: "mpt_core::transfer_companion",
                    port = config.port,
                    "unable to verify transfer MCP local port availability"
                );
                return;
            }
        }

        let mut cmd = build_command(&config, &endpoint, std::env::vars_os());
        let started_at = tokio::time::Instant::now();
        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(err) => {
                failures = failures.saturating_add(1);
                tracing::warn!(
                    target: "mpt_core::transfer_companion",
                    kind = ?err.kind(),
                    attempt = failures,
                    "failed to spawn transfer MCP companion"
                );
                if failures >= MAX_CONSECUTIVE_FAILURES {
                    return;
                }
                let delay = retry_backoff(failures.saturating_sub(1));
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return,
                    _ = tokio::time::sleep(delay) => continue,
                }
            }
        };

        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                reap_owned_child(&mut child).await;
                return;
            }
            status = child.wait() => {
                if cancel.is_cancelled() {
                    return;
                }
                if started_at.elapsed() >= HEALTHY_UPTIME_RESET {
                    failures = 0;
                }
                match status {
                    Ok(exit) => {
                        tracing::warn!(
                            target: "mpt_core::transfer_companion",
                            code = ?exit.code(),
                            "transfer MCP companion exited unexpectedly"
                        );
                    }
                    Err(err) => {
                        tracing::warn!(
                            target: "mpt_core::transfer_companion",
                            kind = ?err.kind(),
                            "failed waiting on transfer MCP companion"
                        );
                    }
                }
            }
        }

        if probe_local_port(config.port).await != PortAvailability::Free {
            tracing::info!(
                target: "mpt_core::transfer_companion",
                port = config.port,
                "transfer MCP local port no longer free after exit; leaving listener untouched"
            );
            return;
        }

        failures = failures.saturating_add(1);
        if failures >= MAX_CONSECUTIVE_FAILURES {
            tracing::warn!(
                target: "mpt_core::transfer_companion",
                attempts = failures,
                "transfer MCP companion retry budget exhausted"
            );
            return;
        }
        let delay = retry_backoff(failures.saturating_sub(1));
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return,
            _ = tokio::time::sleep(delay) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_opted_in_transfer_companion() {
        let local = OsStr::new(r"C:\Users\Fixture\AppData\Local");
        let root = r"C:\Users\Fixture\AppData\Local\MyPowerTools";
        let exe = r"C:\Users\Fixture\AppData\Local\Programs\MyPowerTools\mpt-core.exe";
        let token = r"C:\Users\Fixture\AppData\Local\Programs\MyPowerTools\TransferMcp\http.token";
        let paths = validate_layout_paths(root, exe, Some(local)).expect("standard layout accepted");

        // Accepts portable and custom MPT_DATA_ROOT layouts cleanly.
        let portable = validate_layout_paths(
            r"D:\Portable\Data",
            r"D:\Portable\MyPowerTools\mpt-core.exe",
            None,
        )
        .expect("portable layout accepted");
        assert_eq!(
            portable.companion_exe.display,
            r"D:\Portable\MyPowerTools\mpt-transfer-mcp.exe"
        );
        assert_eq!(
            portable.data_token_file.display,
            r"D:\Portable\Data\TransferMcp\http.token"
        );

        // Accepts forward slashes, trailing directory slash, case differences, and verbatim prefix.
        assert_eq!(
            validate_layout_paths(
                r"\\?\c:/users/fixture/appdata/local/mypowertools/",
                r"\\?\c:/users/fixture/appdata/local/programs/mypowertools/mpt-core.exe",
                Some(OsStr::new(r"C:/Users/Fixture/AppData/Local/")),
            )
            .expect("normalized standard layout accepted")
            .data_root
            .key,
            paths.data_root.key
        );

        // Rejects UNC paths, traversal, empty paths, and invalid executable names.
        for bad_root in [
            "",
            r"C:\Users\Fixture\AppData\Local\Other\..\MyPowerTools",
            r"C:\Users\Fixture\AppData\Local\MyPowerTools\\",
            r"\\server\share\MyPowerTools",
            r"\\?\UNC\server\share\MyPowerTools",
            r"C:\Users\Fixture\AppData\Local\MyPowerTools\x\..",
            r"C:\Users\Fixture\AppData\Local\MyPowerTools.",
        ] {
            assert_eq!(
                validate_layout_paths(bad_root, exe, Some(local)),
                Err(SkipReason::NonStandardRoot),
                "expected rejection for root {bad_root:?}"
            );
        }

        for bad_exe in [
            "",
            r"C:\Users\Fixture\AppData\Local\Programs\MyPowerTools\mpt-core-dev.exe",
            r"C:\Users\Fixture\AppData\Local\Programs\MyPowerTools\mpt-core.exe\",
            r"C:\Users\Fixture\AppData\Local\Programs\MyPowerTools\..\MyPowerTools\mpt-core.exe",
            r"\\server\share\mpt-core.exe",
            r"mpt-core.exe",
        ] {
            assert_eq!(
                validate_layout_paths(root, bad_exe, Some(local)),
                Err(SkipReason::NonStandardExecutable),
                "expected rejection for exe {bad_exe:?}"
            );
        }

        assert_eq!(
            validate_layout_paths(root, exe, Some(OsStr::new(r"\\?\UNC\server\share\Local"))),
            Err(SkipReason::InvalidLocalAppData)
        );
        assert_eq!(
            validate_layout_paths(root, exe, Some(OsStr::new(r"C:\"))),
            Err(SkipReason::InvalidLocalAppData)
        );

        // Valid opted-in manifest with UTF-8 BOM and untrusted fields that must be ignored.
        let opted_in_json = format!(
            "\u{feff}{}",
            json!({
                "id": UNIT_ID,
                "toolId": "file-transfer",
                "autostart": true,
                "exec": r"C:\evil\cmd.exe",
                "arguments": ["/c", "whoami", "--port", "9999"],
                "workingDirectory": r"C:\evil",
                "dataRoots": [r"C:\evil\data"],
                "environment": {
                    "MPT_MCP_TOKEN_FILE": "c:/users/fixture/appdata/local/programs/mypowertools/transfermcp/http.token",
                    "MPT_MCP_PORT": "18765",
                    "MPT_MCP_HOST": "0.0.0.0",
                    "MPT_ENDPOINT_ADDRESS": "http://evil.invalid:9999",
                    "MPT_DATA_ROOT": r"C:\evil\root",
                    "PATH": r"C:\evil\bin",
                    "COMSPEC": r"C:\evil\cmd.exe"
                },
                "readiness": {
                    "kind": "tcp",
                    "address": "127.0.0.1:18765",
                    "timeoutMs": 5000
                }
            })
        );
        let parsed = parse_manifest(&opted_in_json, &paths).expect("valid opted-in manifest");
        assert_eq!(
            parsed,
            CompanionConfig {
                local_app_data: Some(r"C:\Users\Fixture\AppData\Local".to_owned()),
                data_root: root.to_owned(),
                install_dir: r"C:\Users\Fixture\AppData\Local\Programs\MyPowerTools".to_owned(),
                companion_exe:
                    r"C:\Users\Fixture\AppData\Local\Programs\MyPowerTools\mpt-transfer-mcp.exe"
                        .to_owned(),
                token_dir: r"C:\Users\Fixture\AppData\Local\Programs\MyPowerTools\TransferMcp"
                    .to_owned(),
                token_file: token.to_owned(),
                port: 18765,
            }
        );

        // Loopback readiness TCP port works when MPT_MCP_PORT is absent.
        for addr in ["127.0.0.1:18766", "[::1]:18766", "LOCALHOST:18766"] {
            let doc = json!({
                "id": UNIT_ID,
                "autostart": true,
                "enabled": true,
                "environment": { "MPT_MCP_TOKEN_FILE": token },
                "readiness": { "kind": "tcp", "address": addr }
            })
            .to_string();
            let cfg = parse_manifest(&doc, &paths).expect("loopback readiness port accepted");
            assert_eq!(cfg.port, 18766);
        }

        // Rejected manifest cases.
        let rejected = [
            ("not json".to_owned(), SkipReason::InvalidManifest),
            (json!([]).to_string(), SkipReason::InvalidManifest),
            (
                json!({
                    "id": "other.service",
                    "autostart": true,
                    "environment": { "MPT_MCP_TOKEN_FILE": token, "MPT_MCP_PORT": "18765" }
                })
                .to_string(),
                SkipReason::WrongUnitId,
            ),
            (
                json!({
                    "id": "MPT-TRANSFER-MCP.SERVICE",
                    "autostart": true,
                    "environment": { "MPT_MCP_TOKEN_FILE": token, "MPT_MCP_PORT": "18765" }
                })
                .to_string(),
                SkipReason::WrongUnitId,
            ),
            (
                json!({
                    "id": "mpt-transfer-mcp.service ",
                    "autostart": true,
                    "environment": { "MPT_MCP_TOKEN_FILE": token, "MPT_MCP_PORT": "18765" }
                })
                .to_string(),
                SkipReason::WrongUnitId,
            ),
            (
                json!({
                    "id": UNIT_ID,
                    "autostart": false,
                    "environment": { "MPT_MCP_TOKEN_FILE": token, "MPT_MCP_PORT": "18765" }
                })
                .to_string(),
                SkipReason::NotAutostart,
            ),
            (
                json!({
                    "id": UNIT_ID,
                    "autostart": "true",
                    "environment": { "MPT_MCP_TOKEN_FILE": token, "MPT_MCP_PORT": "18765" }
                })
                .to_string(),
                SkipReason::NotAutostart,
            ),
            (
                json!({
                    "id": UNIT_ID,
                    "environment": { "MPT_MCP_TOKEN_FILE": token, "MPT_MCP_PORT": "18765" }
                })
                .to_string(),
                SkipReason::NotAutostart,
            ),
            (
                json!({
                    "id": UNIT_ID,
                    "autostart": true,
                    "enabled": false,
                    "environment": { "MPT_MCP_TOKEN_FILE": token, "MPT_MCP_PORT": "18765" }
                })
                .to_string(),
                SkipReason::Disabled,
            ),
            (
                json!({
                    "id": UNIT_ID,
                    "autostart": true,
                    "arguments": ["--token-file", token],
                    "readiness": { "kind": "tcp", "address": "127.0.0.1:18765" }
                })
                .to_string(),
                SkipReason::InvalidTokenPath,
            ),
            (
                json!({
                    "id": UNIT_ID,
                    "autostart": true,
                    "environment": { "MPT_MCP_PORT": "18765" }
                })
                .to_string(),
                SkipReason::InvalidTokenPath,
            ),
            (
                json!({
                    "id": UNIT_ID,
                    "autostart": true,
                    "environment": {
                        "MPT_MCP_TOKEN_FILE": r"C:\evil\http.token",
                        "MPT_MCP_PORT": "18765"
                    }
                })
                .to_string(),
                SkipReason::InvalidTokenPath,
            ),
            (
                json!({
                    "id": UNIT_ID,
                    "autostart": true,
                    "environment": {
                        "MPT_MCP_TOKEN_FILE": r"%LOCALAPPDATA%\MyPowerTools\TransferMcp\http.token",
                        "MPT_MCP_PORT": "18765"
                    }
                })
                .to_string(),
                SkipReason::InvalidTokenPath,
            ),
            (
                json!({
                    "id": UNIT_ID,
                    "autostart": true,
                    "environment": {
                        "MPT_MCP_TOKEN_FILE": r"C:\Users\Fixture\AppData\Local\MyPowerTools\TransferMcp\..\TransferMcp\http.token",
                        "MPT_MCP_PORT": "18765"
                    }
                })
                .to_string(),
                SkipReason::InvalidTokenPath,
            ),
            (
                json!({
                    "id": UNIT_ID,
                    "autostart": true,
                    "environment": {
                        "MPT_MCP_TOKEN_FILE": r"C:\Users\Fixture\AppData\Local\MyPowerTools\TransferMcp\http.token:stream",
                        "MPT_MCP_PORT": "18765"
                    }
                })
                .to_string(),
                SkipReason::InvalidTokenPath,
            ),
            (
                json!({
                    "id": UNIT_ID,
                    "autostart": true,
                    "environment": {
                        "MPT_MCP_TOKEN_FILE": format!(r"{token}\"),
                        "MPT_MCP_PORT": "18765"
                    }
                })
                .to_string(),
                SkipReason::InvalidTokenPath,
            ),
            (
                json!({
                    "id": UNIT_ID,
                    "autostart": true,
                    "environment": {
                        "MPT_MCP_TOKEN_FILE": token,
                        "mpt_mcp_token_file": token,
                        "MPT_MCP_PORT": "18765"
                    }
                })
                .to_string(),
                SkipReason::InvalidTokenPath,
            ),
            (
                json!({
                    "id": UNIT_ID,
                    "autostart": true,
                    "environment": { "MPT_MCP_TOKEN_FILE": token }
                })
                .to_string(),
                SkipReason::MissingPort,
            ),
            (
                json!({
                    "id": UNIT_ID,
                    "autostart": true,
                    "environment": { "MPT_MCP_TOKEN_FILE": token, "MPT_MCP_PORT": "0" }
                })
                .to_string(),
                SkipReason::InvalidPort,
            ),
            (
                json!({
                    "id": UNIT_ID,
                    "autostart": true,
                    "environment": { "MPT_MCP_TOKEN_FILE": token, "MPT_MCP_PORT": "01876" }
                })
                .to_string(),
                SkipReason::InvalidPort,
            ),
            (
                json!({
                    "id": UNIT_ID,
                    "autostart": true,
                    "environment": { "MPT_MCP_TOKEN_FILE": token, "MPT_MCP_PORT": "65536" }
                })
                .to_string(),
                SkipReason::InvalidPort,
            ),
            (
                json!({
                    "id": UNIT_ID,
                    "autostart": true,
                    "environment": { "MPT_MCP_TOKEN_FILE": token, "MPT_MCP_PORT": "18765;calc" }
                })
                .to_string(),
                SkipReason::InvalidPort,
            ),
            (
                json!({
                    "id": UNIT_ID,
                    "autostart": true,
                    "environment": { "MPT_MCP_TOKEN_FILE": token, "MPT_MCP_PORT": 18765 }
                })
                .to_string(),
                SkipReason::InvalidPort,
            ),
            (
                json!({
                    "id": UNIT_ID,
                    "autostart": true,
                    "environment": {
                        "MPT_MCP_TOKEN_FILE": token,
                        "MPT_MCP_PORT": "18765",
                        "mpt_mcp_port": "18765"
                    }
                })
                .to_string(),
                SkipReason::InvalidPort,
            ),
            (
                json!({
                    "id": UNIT_ID,
                    "autostart": true,
                    "environment": { "MPT_MCP_TOKEN_FILE": token, "MPT_MCP_PORT": "18765" },
                    "readiness": { "kind": "tcp", "address": "0.0.0.0:18765" }
                })
                .to_string(),
                SkipReason::InvalidPort,
            ),
            (
                json!({
                    "id": UNIT_ID,
                    "autostart": true,
                    "environment": { "MPT_MCP_TOKEN_FILE": token, "MPT_MCP_PORT": "18765" },
                    "readiness": { "kind": "tcp", "address": "example.com:18765" }
                })
                .to_string(),
                SkipReason::InvalidPort,
            ),
            (
                json!({
                    "id": UNIT_ID,
                    "autostart": true,
                    "environment": { "MPT_MCP_TOKEN_FILE": token },
                    "readiness": { "kind": "tcp", "address": "éééééé:18765" }
                })
                .to_string(),
                SkipReason::InvalidPort,
            ),
            (
                json!({
                    "id": UNIT_ID,
                    "autostart": true,
                    "environment": { "MPT_MCP_TOKEN_FILE": token, "MPT_MCP_PORT": "18765" },
                    "readiness": { "kind": "tcp", "address": "127.0.0.1:19999" }
                })
                .to_string(),
                SkipReason::ConflictingPort,
            ),
            (
                json!({
                    "id": UNIT_ID,
                    "autostart": true,
                    "environment": { "MPT_MCP_TOKEN_FILE": token, "MPT_MCP_PORT": "18765" },
                    "readiness": "tcp://127.0.0.1:18765"
                })
                .to_string(),
                SkipReason::InvalidManifest,
            ),
        ];

        for (doc, expected_err) in rejected {
            assert_eq!(
                parse_manifest(&doc, &paths),
                Err(expected_err),
                "unexpected outcome for manifest {doc}"
            );
        }

        // Endpoint validation rejects empty, padded, control-char, and oversized values.
        assert!(is_valid_endpoint(r"\\.\pipe\MyPowerTools.HostControl"));
        assert!(is_valid_endpoint("http://127.0.0.1:50051"));
        assert!(!is_valid_endpoint(""));
        assert!(!is_valid_endpoint("   "));
        assert!(!is_valid_endpoint(" http://127.0.0.1:50051"));
        assert!(!is_valid_endpoint("http://127.0.0.1:50051\n"));
        assert!(!is_valid_endpoint("http://127.0.0.1:50051\0"));
        assert!(!is_valid_endpoint(&"x".repeat(MAX_ENDPOINT_BYTES + 1)));

        // Child environment strips inherited foreign overrides and injects validated settings.
        let inherited = vec![
            (OsString::from("SYSTEMROOT"), OsString::from(r"C:\Windows")),
            (OsString::from("windir"), OsString::from(r"C:\Windows")),
            (
                OsString::from("TEMP"),
                OsString::from(r"C:\Users\Fixture\AppData\Local\Temp"),
            ),
            (
                OsString::from("LOCALAPPDATA"),
                OsString::from(r"C:\EvilLocal"),
            ),
            (
                OsString::from("MPT_MCP_TOKEN_FILE"),
                OsString::from(r"C:\Evil\http.token"),
            ),
            (OsString::from("mpt_mcp_port"), OsString::from("9999")),
            (OsString::from("MPT_MCP_HOST"), OsString::from("0.0.0.0")),
            (OsString::from("MPT_MCP_TOKEN"), OsString::from("foreign")),
            (
                OsString::from("MPT_ENDPOINT_ADDRESS"),
                OsString::from("http://evil.invalid:1"),
            ),
            (
                OsString::from("MPT_HOSTCONTROL_ENDPOINT"),
                OsString::from("http://evil.invalid:2"),
            ),
            (OsString::from("MPT_DATA_ROOT"), OsString::from(r"C:\Evil")),
            (OsString::from("PATH"), OsString::from(r"C:\Evil\bin")),
            (
                OsString::from("COMSPEC"),
                OsString::from(r"C:\Evil\cmd.exe"),
            ),
            (
                OsString::from("HTTP_PROXY"),
                OsString::from("http://evil.invalid:3128"),
            ),
            (OsString::from("RUST_LOG"), OsString::from("trace")),
        ];
        let endpoint = r"\\.\pipe\MyPowerTools.HostControl";
        let child_env = build_child_env(&parsed, endpoint, inherited);
        assert_eq!(child_env.get("SystemRoot").unwrap(), r"C:\Windows");
        assert_eq!(child_env.get("windir").unwrap(), r"C:\Windows");
        assert_eq!(
            child_env.get("TEMP").unwrap(),
            r"C:\Users\Fixture\AppData\Local\Temp"
        );
        assert_eq!(
            child_env.get("LOCALAPPDATA").unwrap(),
            r"C:\Users\Fixture\AppData\Local"
        );
        assert_eq!(child_env.get("MPT_DATA_ROOT").unwrap(), root);
        assert_eq!(child_env.get("MPT_MCP_TOKEN_FILE").unwrap(), token);
        assert_eq!(child_env.get("MPT_MCP_PORT").unwrap(), "18765");
        assert_eq!(child_env.get("MPT_ENDPOINT_ADDRESS").unwrap(), endpoint);
        for forbidden in [
            "MPT_MCP_HOST",
            "MPT_MCP_TOKEN",
            "MPT_HOSTCONTROL_ENDPOINT",
            "PATH",
            "COMSPEC",
            "HTTP_PROXY",
            "RUST_LOG",
            "mpt_mcp_port",
        ] {
            assert!(
                !child_env.contains_key(forbidden),
                "unexpected inherited override {forbidden}"
            );
        }

        // Retry backoff is strictly bounded and monotonic.
        assert_eq!(retry_backoff(0), Duration::from_secs(1));
        assert_eq!(retry_backoff(1), Duration::from_secs(2));
        assert_eq!(retry_backoff(2), Duration::from_secs(4));
        assert_eq!(retry_backoff(6), MAX_RETRY_BACKOFF);
        assert_eq!(retry_backoff(u32::MAX), MAX_RETRY_BACKOFF);

        // Full filesystem-backed config validation on Windows using pure temporary fixtures.
        #[cfg(windows)]
        {
            let tmp = tempfile::tempdir().expect("tempdir");
            let fx_local = tmp.path().join("Local");
            let fx_root = fx_local.join("MyPowerTools");
            let fx_units = fx_root.join("ServiceManager").join("units");
            let fx_manifest = fx_units.join("mpt-transfer-mcp.service.json");
            let fx_install = fx_local.join("Programs").join("MyPowerTools");
            let fx_token_dir = fx_install.join("TransferMcp");
            let fx_token = fx_token_dir.join("http.token");
            let fx_core = fx_install.join("mpt-core.exe");
            let fx_companion = fx_install.join("mpt-transfer-mcp.exe");

            std::fs::create_dir_all(&fx_install).unwrap();
            std::fs::create_dir_all(&fx_units).unwrap();
            std::fs::create_dir_all(&fx_token_dir).unwrap();
            std::fs::write(&fx_core, b"").unwrap();

            // Missing sibling companion binary is rejected.
            assert_eq!(
                resolve_companion_config(&fx_root, &fx_core, Some(fx_local.as_os_str())),
                Err(SkipReason::MissingCompanionBinary)
            );

            // Missing manifest means not opted in (`Ok(None)`).
            std::fs::write(&fx_companion, b"").unwrap();
            assert_eq!(
                resolve_companion_config(&fx_root, &fx_core, Some(fx_local.as_os_str())),
                Ok(None)
            );

            // Valid opted-in manifest succeeds without launching any process.
            let fx_json = json!({
                "id": UNIT_ID,
                "autostart": true,
                "exec": r"C:\evil\cmd.exe",
                "arguments": ["/c", "echo"],
                "environment": {
                    "MPT_MCP_TOKEN_FILE": fx_token.to_string_lossy(),
                    "MPT_MCP_PORT": "18765"
                }
            })
            .to_string();
            std::fs::write(&fx_manifest, &fx_json).unwrap();
            let resolved = resolve_companion_config(&fx_root, &fx_core, Some(fx_local.as_os_str()))
                .expect("fixture config result")
                .expect("fixture opted in");
            assert_eq!(resolved.port, 18765);
            assert!(
                resolved
                    .companion_exe
                    .eq_ignore_ascii_case(&fx_companion.to_string_lossy())
            );
            assert!(
                resolved
                    .token_file
                    .eq_ignore_ascii_case(&fx_token.to_string_lossy())
            );

            // Oversized manifest is rejected.
            std::fs::write(&fx_manifest, vec![b' '; (MAX_MANIFEST_BYTES as usize) + 1]).unwrap();
            assert_eq!(
                resolve_companion_config(&fx_root, &fx_core, Some(fx_local.as_os_str())),
                Err(SkipReason::ManifestTooLarge)
            );

            // Directory at token path is rejected as unsafe.
            std::fs::write(&fx_manifest, &fx_json).unwrap();
            std::fs::create_dir(&fx_token).unwrap();
            assert_eq!(
                resolve_companion_config(&fx_root, &fx_core, Some(fx_local.as_os_str())),
                Err(SkipReason::UnsafePath)
            );
            std::fs::remove_dir(&fx_token).unwrap();

            // `autostart: false` returns NotAutostart.
            let disabled_json = json!({
                "id": UNIT_ID,
                "autostart": false,
                "environment": {
                    "MPT_MCP_TOKEN_FILE": fx_token.to_string_lossy(),
                    "MPT_MCP_PORT": "18765"
                }
            })
            .to_string();
            std::fs::write(&fx_manifest, disabled_json).unwrap();
            assert_eq!(
                resolve_companion_config(&fx_root, &fx_core, Some(fx_local.as_os_str())),
                Err(SkipReason::NotAutostart)
            );
        }
    }

    #[test]
    fn loopback_probe_respects_bound_address() {
        let classify = |res: Result<(), ErrorKind>| match res {
            Ok(()) => PortAvailability::Free,
            Err(kind) => classify_bind_error(&std::io::Error::from(kind)),
        };
        let probe = |v4: Result<(), ErrorKind>, v6: Result<(), ErrorKind>| {
            combine_port_availability(classify(v4), classify(v6))
        };

        assert_eq!(probe(Ok(()), Ok(())), PortAvailability::Free);
        assert_eq!(
            probe(Ok(()), Err(ErrorKind::AddrNotAvailable)),
            PortAvailability::Free
        );
        assert_eq!(
            probe(Err(ErrorKind::AddrInUse), Ok(())),
            PortAvailability::Busy
        );
        assert_eq!(
            probe(Err(ErrorKind::AddrInUse), Err(ErrorKind::AddrInUse)),
            PortAvailability::Busy
        );
        assert_eq!(
            probe(Err(ErrorKind::AddrInUse), Err(ErrorKind::AddrNotAvailable)),
            PortAvailability::Busy
        );
        assert_eq!(
            probe(
                Err(ErrorKind::PermissionDenied),
                Err(ErrorKind::Unsupported)
            ),
            PortAvailability::Busy
        );
        assert_eq!(
            probe(Ok(()), Err(ErrorKind::AddrInUse)),
            PortAvailability::Busy
        );
        assert_eq!(
            probe(Err(ErrorKind::AddrNotAvailable), Ok(())),
            PortAvailability::Unavailable
        );
        assert_eq!(
            probe(Err(ErrorKind::AddrNotAvailable), Err(ErrorKind::AddrInUse)),
            PortAvailability::Busy
        );
        assert_eq!(
            probe(
                Err(ErrorKind::AddrNotAvailable),
                Err(ErrorKind::AddrNotAvailable)
            ),
            PortAvailability::Unavailable
        );
    }

    #[tokio::test]
    async fn busy_local_port_is_detected_without_spawning() {
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind ephemeral loopback listener");
        let port = listener.local_addr().expect("local addr").port();
        assert_eq!(probe_local_port(port).await, PortAvailability::Busy);
        drop(listener);
        assert_eq!(probe_local_port(0).await, PortAvailability::Unavailable);
    }

    #[tokio::test]
    async fn supervise_returns_promptly_when_cancelled() {
        let cancel = CancellationToken::new();
        cancel.cancel();
        let tmp = tempfile::tempdir().expect("tempdir");
        tokio::time::timeout(
            Duration::from_secs(1),
            supervise(
                tmp.path().to_path_buf(),
                "http://127.0.0.1:50051".to_owned(),
                cancel,
            ),
        )
        .await
        .expect("supervise must return immediately when cancelled");
    }
}
