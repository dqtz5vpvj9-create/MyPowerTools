//! Explicit CLI contract and subprocess runner for D02's shared `mpt-updater` binary.

use std::fmt;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::constants::MACOS13_FEED_PREFIX;
use crate::feed::MacArch;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Subcommand passed to `mpt-updater`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdaterCommand {
    Check,
    Apply,
    Status,
}

impl UpdaterCommand {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Check => "check",
            Self::Apply => "apply",
            Self::Status => "status",
        }
    }
}

/// Complete, explicit parameters passed to `mpt-updater`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdaterConfig {
    /// Explicit override path to `mpt-updater`.
    pub updater_path: Option<PathBuf>,
    /// Target `MyPowerTools.app` bundle path.
    pub app_bundle_path: PathBuf,
    /// Product data directory (`~/Library/Application Support/MyPowerTools`).
    pub data_root: PathBuf,
    /// OTA channel (`stable`, `nightly`, or `local` with `feed_url`).
    pub channel: String,
    /// Separate macOS 13+ feed platform tag (`macos13-arm64` or `macos13-x64`),
    /// passed to `mpt-updater` via `--rid`.
    pub feed_platform: String,
    /// Explicit feed URL or local feed file path.
    pub feed_url: Option<String>,
    /// Reinstall even when current or newer.
    pub force: bool,
    /// Accept an unsigned feed (local/nightly validation only).
    pub allow_unsigned: bool,
    /// Launch `MyPowerTools.app` after apply completes.
    pub relaunch: bool,
    /// Process IDs that `mpt-updater` must spare while stopping bundle processes.
    pub exclude_pids: Vec<u32>,
}

impl UpdaterConfig {
    /// Creates a config targeting the current compile-time macOS 13+ architecture tag.
    pub fn new(app_bundle_path: PathBuf, data_root: PathBuf, channel: String) -> Self {
        Self {
            updater_path: None,
            app_bundle_path,
            data_root,
            channel,
            feed_platform: format!("{MACOS13_FEED_PREFIX}-{}", MacArch::current().as_str()),
            feed_url: None,
            force: false,
            allow_unsigned: false,
            relaunch: true,
            exclude_pids: Vec::new(),
        }
    }
}

/// Progress event emitted on stderr by `mpt-updater` during check/apply.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProgressReport {
    pub stage: String,
    pub message: String,
    pub received_bytes: Option<u64>,
    pub total_bytes: Option<u64>,
    pub percent: Option<u8>,
    pub asset: Option<String>,
}

/// Result returned by `mpt-updater check`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CheckResult {
    pub installed: bool,
    pub available: bool,
    pub current_version: Option<String>,
    pub latest_version: Option<String>,
    pub reason: Option<String>,
    pub platform: Option<String>,
    pub channel: Option<String>,
    pub signed: Option<bool>,
    pub error: Option<String>,
}

/// Health summary nested inside `ApplyResult`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct HealthReport {
    pub ok: bool,
    pub expected_version: Option<String>,
    pub failed_count: Option<usize>,
    pub endpoint: Option<String>,
    pub detail: Option<String>,
}

/// Result returned by `mpt-updater apply`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ApplyResult {
    pub success: bool,
    pub up_to_date: bool,
    pub from_version: Option<String>,
    pub to_version: Option<String>,
    pub latest_version: Option<String>,
    pub reason: Option<String>,
    pub error: Option<String>,
    pub rolled_back: Option<bool>,
    pub data_retained: Option<bool>,
    pub relaunched: Option<bool>,
    pub health: Option<HealthReport>,
}

/// Result returned by `mpt-updater status`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct StatusResult {
    pub schema_version: Option<u64>,
    pub platform: Option<String>,
    pub installed: Option<Value>,
    pub last_check: Option<Value>,
    pub last_update: Option<Value>,
    pub health: Option<Value>,
}

/// Error returned when locating, invoking, or decoding `mpt-updater`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdaterError {
    NotFound(String),
    LaunchFailed(String),
    InvalidOutput(String),
    CommandFailed {
        exit_code: Option<i32>,
        message: String,
    },
}

impl fmt::Display for UpdaterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound(detail) => write!(f, "未找到更新器 mpt-updater：{detail}"),
            Self::LaunchFailed(detail) => write!(f, "无法启动 mpt-updater：{detail}"),
            Self::InvalidOutput(detail) => write!(f, "mpt-updater 返回的结果无法解析：{detail}"),
            Self::CommandFailed { exit_code, message } => {
                if let Some(code) = exit_code {
                    write!(f, "{message}（退出码 {code}）")
                } else {
                    f.write_str(message)
                }
            }
        }
    }
}

impl std::error::Error for UpdaterError {}

/// Abstraction over invoking `mpt-updater` so controller and GUI tests stay deterministic.
pub trait UpdaterRunner: Send + Sync + 'static {
    fn check(&self, config: &UpdaterConfig) -> Result<CheckResult, UpdaterError>;
    fn apply(
        &self,
        config: &UpdaterConfig,
        on_progress: &(dyn Fn(ProgressReport) + Send + Sync),
    ) -> Result<ApplyResult, UpdaterError>;
    fn status(&self, config: &UpdaterConfig) -> Result<StatusResult, UpdaterError>;
}

/// Production runner invoking D02's `mpt-updater` binary via explicit argv (no shell).
#[derive(Debug, Default, Clone, Copy)]
pub struct CliUpdaterRunner;

impl UpdaterRunner for CliUpdaterRunner {
    fn check(&self, config: &UpdaterConfig) -> Result<CheckResult, UpdaterError> {
        let exe_dir = current_exe_dir();
        let updater = resolve_updater_path(
            config.updater_path.as_deref(),
            exe_dir.as_deref(),
            Some(config.app_bundle_path.as_path()),
        )?;
        let args = build_updater_args(UpdaterCommand::Check, config);
        let (status, stdout, stderr) = run_command(&updater, &args, &|_| {})?;
        let trimmed = stdout.trim();
        if !trimmed.is_empty()
            && let Ok(parsed) = parse_check_result(trimmed)
        {
            if let Some(err) = parsed.error.as_deref().filter(|e| !e.trim().is_empty())
                && !status.success()
            {
                return Err(UpdaterError::CommandFailed {
                    exit_code: status.code(),
                    message: err.to_owned(),
                });
            }
            if status.success() {
                return Ok(parsed);
            }
        }
        Err(UpdaterError::CommandFailed {
            exit_code: status.code(),
            message: diagnostic_message(&stderr, &stdout),
        })
    }

    fn apply(
        &self,
        config: &UpdaterConfig,
        on_progress: &(dyn Fn(ProgressReport) + Send + Sync),
    ) -> Result<ApplyResult, UpdaterError> {
        let exe_dir = current_exe_dir();
        let updater = resolve_updater_path(
            config.updater_path.as_deref(),
            exe_dir.as_deref(),
            Some(config.app_bundle_path.as_path()),
        )?;
        let args = build_updater_args(UpdaterCommand::Apply, config);
        let (status, stdout, stderr) = run_command(&updater, &args, on_progress)?;
        if let Ok(parsed) = parse_apply_result(&stdout) {
            return Ok(parsed);
        }
        if !status.success() {
            return Ok(ApplyResult {
                success: false,
                error: Some(diagnostic_message(&stderr, &stdout)),
                ..ApplyResult::default()
            });
        }
        Err(UpdaterError::InvalidOutput(diagnostic_message(
            &stdout, &stderr,
        )))
    }

    fn status(&self, config: &UpdaterConfig) -> Result<StatusResult, UpdaterError> {
        let exe_dir = current_exe_dir();
        let updater = resolve_updater_path(
            config.updater_path.as_deref(),
            exe_dir.as_deref(),
            Some(config.app_bundle_path.as_path()),
        )?;
        let args = build_updater_args(UpdaterCommand::Status, config);
        let (status, stdout, stderr) = run_command(&updater, &args, &|_| {})?;
        if !status.success() {
            return Err(UpdaterError::CommandFailed {
                exit_code: status.code(),
                message: diagnostic_message(&stderr, &stdout),
            });
        }
        parse_status_result(&stdout)
    }
}

/// Builds the explicit argument vector matching `desktop/apps/updater/src/cli.rs`.
///
/// Arguments are always passed explicitly without relying on ambient environment defaults:
/// - `<check|apply|status>`
/// - `--channel <name>`
/// - `--rid <macos13-arm64|macos13-x64>`
/// - `--app-bundle <path>`
/// - `--data-root <path>`
/// - `--json` (progress lines are always emitted on stderr by `mpt-updater`)
/// - `--feed-url <url>` (when overridden)
/// - `--yes` (on `apply`, since the GUI button is explicit user confirmation)
/// - `--force` / `--allow-unsigned` / `--no-open-app` (when enabled)
/// - `--exclude-pid <pid>` (for every caller-provided exclusion)
pub fn build_updater_args(command: UpdaterCommand, config: &UpdaterConfig) -> Vec<String> {
    let mut args = vec![
        command.as_str().to_owned(),
        "--channel".to_owned(),
        config.channel.clone(),
        "--rid".to_owned(),
        config.feed_platform.clone(),
        "--app-bundle".to_owned(),
        config.app_bundle_path.to_string_lossy().into_owned(),
        "--data-root".to_owned(),
        config.data_root.to_string_lossy().into_owned(),
        "--json".to_owned(),
    ];
    if let Some(feed_url) = config
        .feed_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        args.push("--feed-url".to_owned());
        args.push(feed_url.to_owned());
    }
    if command == UpdaterCommand::Apply {
        args.push("--yes".to_owned());
    }
    if config.force {
        args.push("--force".to_owned());
    }
    if config.allow_unsigned {
        args.push("--allow-unsigned".to_owned());
    }
    if !config.relaunch {
        args.push("--no-open-app".to_owned());
    }
    for pid in &config.exclude_pids {
        args.push("--exclude-pid".to_owned());
        args.push(pid.to_string());
    }
    args
}

/// Resolves the `mpt-updater` binary path using deterministic, safe candidate ordering.
pub fn resolve_updater_path(
    explicit: Option<&Path>,
    exe_dir: Option<&Path>,
    app_bundle: Option<&Path>,
) -> Result<PathBuf, UpdaterError> {
    let bin_name = updater_file_name();
    if let Some(path) = explicit {
        return if path.is_file() {
            Ok(path.to_path_buf())
        } else {
            Err(UpdaterError::NotFound(path.display().to_string()))
        };
    }

    let mut candidates = Vec::new();
    if let Some(dir) = exe_dir {
        // Standalone MyPowerTools Installer.app ships mpt-updater next to mpt-installer-mac.
        candidates.push(dir.join(bin_name));
    }
    if let Some(bundle) = app_bundle {
        let mac_os = bundle.join("Contents").join("MacOS");
        candidates.push(mac_os.join(bin_name));
        candidates.push(mac_os.join("Cli").join(bin_name));
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        for entry in std::env::split_paths(&path_var) {
            if !entry.as_os_str().is_empty() && entry.is_absolute() {
                candidates.push(entry.join(bin_name));
            }
        }
    }

    candidates
        .into_iter()
        .find(|candidate| candidate.is_file())
        .ok_or_else(|| {
            UpdaterError::NotFound(format!(
                "已检查安装器同级目录、应用包 Contents/MacOS、Contents/MacOS/Cli 及 PATH，均未找到 {bin_name}"
            ))
        })
}

/// Parses a single stderr progress line emitted by `mpt-updater` (JSONL or `[stage] message`).
pub fn parse_progress_line(line: &str) -> Option<ProgressReport> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('{')
        && let Ok(value) = serde_json::from_str::<Value>(trimmed)
        && let Some(obj) = value.as_object()
    {
        let event = obj.get("event").and_then(Value::as_str).unwrap_or("");
        if event == "download-progress" {
            let file = obj
                .get("file")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let received = obj.get("received").and_then(Value::as_u64);
            let total = obj.get("total").and_then(Value::as_u64);
            let percent = obj
                .get("percent")
                .and_then(Value::as_u64)
                .map(|p| p.min(100) as u8);
            let message = match file.as_deref() {
                Some(name) => format!("正在下载 {name}"),
                None => "正在下载更新…".to_owned(),
            };
            return Some(ProgressReport {
                stage: "download".to_owned(),
                message,
                received_bytes: received,
                total_bytes: total,
                percent,
                asset: file,
            });
        }
        let stage = obj
            .get("stage")
            .and_then(Value::as_str)
            .unwrap_or("progress")
            .to_owned();
        let message = obj
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if !message.is_empty() || obj.get("receivedBytes").is_some() || obj.get("received").is_some()
        {
            return Some(ProgressReport {
                stage,
                message,
                received_bytes: obj
                    .get("receivedBytes")
                    .or_else(|| obj.get("received"))
                    .and_then(Value::as_u64),
                total_bytes: obj
                    .get("totalBytes")
                    .or_else(|| obj.get("total"))
                    .and_then(Value::as_u64),
                percent: obj
                    .get("percent")
                    .and_then(Value::as_u64)
                    .map(|p| p.min(100) as u8),
                asset: obj
                    .get("asset")
                    .or_else(|| obj.get("file"))
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            });
        }
    }

    if let Some(rest) = trimmed.strip_prefix('[')
        && let Some((stage, message)) = rest.split_once(']')
    {
        let stage = stage.trim();
        let message = message.trim();
        if !stage.is_empty() && !message.is_empty() {
            return Some(ProgressReport {
                stage: stage.to_owned(),
                message: message.to_owned(),
                received_bytes: None,
                total_bytes: None,
                percent: None,
                asset: None,
            });
        }
    }
    None
}

/// Extracts the JSON object payload from stdout, tolerating leading diagnostic lines.
pub fn extract_json_object(output: &str) -> Result<&str, UpdaterError> {
    let trimmed = output.trim();
    if trimmed.is_empty() {
        return Err(UpdaterError::InvalidOutput("输出为空".to_owned()));
    }
    if serde_json::from_str::<Value>(trimmed)
        .ok()
        .is_some_and(|v| v.is_object())
    {
        return Ok(trimmed);
    }
    for (idx, ch) in trimmed.char_indices() {
        if ch != '{' {
            continue;
        }
        let candidate = &trimmed[idx..];
        if serde_json::from_str::<Value>(candidate)
            .ok()
            .is_some_and(|v| v.is_object())
        {
            return Ok(candidate);
        }
    }
    Err(UpdaterError::InvalidOutput(trimmed.to_owned()))
}

/// Parses `mpt-updater check` JSON output.
pub fn parse_check_result(output: &str) -> Result<CheckResult, UpdaterError> {
    let json = extract_json_object(output)?;
    serde_json::from_str::<CheckResult>(json)
        .map_err(|err| UpdaterError::InvalidOutput(err.to_string()))
}

/// Parses `mpt-updater apply` JSON output.
pub fn parse_apply_result(output: &str) -> Result<ApplyResult, UpdaterError> {
    let json = extract_json_object(output)?;
    serde_json::from_str::<ApplyResult>(json)
        .map_err(|err| UpdaterError::InvalidOutput(err.to_string()))
}

/// Parses `mpt-updater status` JSON output.
pub fn parse_status_result(output: &str) -> Result<StatusResult, UpdaterError> {
    let json = extract_json_object(output)?;
    serde_json::from_str::<StatusResult>(json)
        .map_err(|err| UpdaterError::InvalidOutput(err.to_string()))
}

fn updater_file_name() -> &'static str {
    if cfg!(windows) {
        "mpt-updater.exe"
    } else {
        "mpt-updater"
    }
}

fn current_exe_dir() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(Path::to_path_buf))
}

fn run_command(
    program: &Path,
    args: &[String],
    on_progress: &(dyn Fn(ProgressReport) + Send + Sync),
) -> Result<(std::process::ExitStatus, String, String), UpdaterError> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = cmd
        .spawn()
        .map_err(|err| UpdaterError::LaunchFailed(err.to_string()))?;
    let stdout_pipe = child
        .stdout
        .take()
        .ok_or_else(|| UpdaterError::LaunchFailed("无法读取 stdout".to_owned()))?;
    let stderr_pipe = child
        .stderr
        .take()
        .ok_or_else(|| UpdaterError::LaunchFailed("无法读取 stderr".to_owned()))?;

    let stderr_output = std::thread::scope(|scope| {
        let stderr_handle = scope.spawn(move || -> String {
            let mut collected = String::new();
            let reader = BufReader::new(stderr_pipe);
            for line in reader.lines().map_while(Result::ok) {
                if let Some(report) = parse_progress_line(&line) {
                    on_progress(report);
                }
                if collected.len() < 4096 {
                    if !collected.is_empty() {
                        collected.push('\n');
                    }
                    collected.push_str(&line);
                }
            }
            collected
        });

        let mut stdout = String::new();
        let mut reader = BufReader::new(stdout_pipe);
        let _ = std::io::Read::read_to_string(&mut reader, &mut stdout);
        let status = child
            .wait()
            .map_err(|err| UpdaterError::LaunchFailed(err.to_string()))?;
        let stderr = stderr_handle.join().unwrap_or_default();
        Ok::<_, UpdaterError>((status, stdout, stderr))
    })?;

    Ok(stderr_output)
}

fn diagnostic_message(primary: &str, fallback: &str) -> String {
    let text = if !primary.trim().is_empty() {
        primary.trim()
    } else {
        fallback.trim()
    };
    if text.is_empty() {
        return "未知错误。".to_owned();
    }
    let truncated: String = text.chars().take(600).collect();
    if text.chars().count() > 600 {
        format!("{truncated}…")
    } else {
        truncated
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(prefix: &str) -> Self {
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "{prefix}-{}-{id}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn builds_explicit_updater_cli_args_for_check_and_apply() {
        let mut cfg = UpdaterConfig::new(
            PathBuf::from("/Users/me/Applications/MyPowerTools.app"),
            PathBuf::from("/Users/me/Library/Application Support/MyPowerTools"),
            "nightly".to_owned(),
        );
        cfg.feed_platform = "macos13-arm64".to_owned();
        cfg.feed_url = Some("https://example.invalid/channel-nightly-macos13-arm64.json".to_owned());
        cfg.force = true;
        cfg.allow_unsigned = true;
        cfg.relaunch = false;
        cfg.exclude_pids = vec![1234, 5678];

        let apply_args = build_updater_args(UpdaterCommand::Apply, &cfg);
        assert_eq!(apply_args[0], "apply");
        assert!(apply_args.contains(&"--yes".to_owned()));
        assert!(apply_args.contains(&"--channel".to_owned()));
        assert!(apply_args.contains(&"nightly".to_owned()));
        assert!(apply_args.contains(&"--rid".to_owned()));
        assert!(apply_args.contains(&"macos13-arm64".to_owned()));
        assert!(apply_args.contains(&"--app-bundle".to_owned()));
        assert!(apply_args.contains(&"--data-root".to_owned()));
        assert!(apply_args.contains(&"--feed-url".to_owned()));
        assert!(apply_args.contains(&"--force".to_owned()));
        assert!(apply_args.contains(&"--allow-unsigned".to_owned()));
        assert!(apply_args.contains(&"--no-open-app".to_owned()));
        assert!(apply_args.contains(&"--json".to_owned()));
        assert!(!apply_args.contains(&"--feed-platform".to_owned()));
        assert!(!apply_args.contains(&"--progress-jsonl".to_owned()));
        assert!(!apply_args.contains(&"--no-relaunch".to_owned()));
        assert!(apply_args.windows(2).any(|w| w == ["--exclude-pid", "1234"]));
        assert!(apply_args.windows(2).any(|w| w == ["--exclude-pid", "5678"]));

        let check_args = build_updater_args(UpdaterCommand::Check, &cfg);
        assert_eq!(check_args[0], "check");
        assert!(!check_args.contains(&"--yes".to_owned()));
    }

    #[test]
    fn resolves_updater_sibling_before_bundle_cli() {
        let temp = TempDir::new("mpt-resolve-updater");
        let exe_dir = temp.0.join("Installer.app/Contents/MacOS");
        let bundle = temp.0.join("MyPowerTools.app");
        let bundle_cli = bundle.join("Contents/MacOS/Cli");
        std::fs::create_dir_all(&exe_dir).unwrap();
        std::fs::create_dir_all(&bundle_cli).unwrap();
        let name = updater_file_name();
        let sibling = exe_dir.join(name);
        let cli = bundle_cli.join(name);
        std::fs::write(&cli, "cli").unwrap();
        assert_eq!(
            resolve_updater_path(None, Some(&exe_dir), Some(&bundle)).unwrap(),
            cli
        );
        std::fs::write(&sibling, "sibling").unwrap();
        assert_eq!(
            resolve_updater_path(None, Some(&exe_dir), Some(&bundle)).unwrap(),
            sibling
        );
        let missing = temp.0.join("missing-updater");
        assert!(resolve_updater_path(Some(&missing), Some(&exe_dir), Some(&bundle)).is_err());
    }

    #[test]
    fn parses_progress_jsonl_and_stage_lines() {
        let jsonl = r#"{"event":"download-progress","file":"MyPowerTools-macos13-arm64.zip","received":5242880,"total":10485760,"percent":50}"#;
        let report = parse_progress_line(jsonl).unwrap();
        assert_eq!(report.stage, "download");
        assert_eq!(report.received_bytes, Some(5_242_880));
        assert_eq!(report.total_bytes, Some(10_485_760));
        assert_eq!(report.percent, Some(50));
        assert_eq!(
            report.asset.as_deref(),
            Some("MyPowerTools-macos13-arm64.zip")
        );

        let stage = parse_progress_line("[verify] 正在校验应用包与代码签名…").unwrap();
        assert_eq!(stage.stage, "verify");
        assert_eq!(stage.message, "正在校验应用包与代码签名…");
        assert_eq!(parse_progress_line("   "), None);
    }

    #[test]
    fn extracts_and_parses_check_and_apply_json_with_leading_noise() {
        let check_raw = "notice: starting\n{\"installed\":true,\"available\":true,\"currentVersion\":\"0.3.26\",\"latestVersion\":\"0.3.27\",\"reason\":\"update-available\",\"signed\":true}";
        let check = parse_check_result(check_raw).unwrap();
        assert!(check.installed);
        assert!(check.available);
        assert_eq!(check.current_version.as_deref(), Some("0.3.26"));
        assert_eq!(check.latest_version.as_deref(), Some("0.3.27"));

        let apply_raw = "{\"success\":true,\"fromVersion\":\"0.3.26\",\"toVersion\":\"0.3.27\",\"health\":{\"ok\":true,\"detail\":\"connected\"}}";
        let apply = parse_apply_result(apply_raw).unwrap();
        assert!(apply.success);
        assert_eq!(apply.health.as_ref().map(|h| h.ok), Some(true));
    }
}
