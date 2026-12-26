//! Safe CPUI caller bridge from `ota.check` / `ota.apply` to the colocated
//! `mpt-updater` Rust CLI.
//!
//! Security and layout invariants:
//! - Only `ota.check` and `ota.apply` are accepted; arbitrary executables,
//!   paths, feeds, keys, `--force`, and `--exclude-pid` arguments are never
//!   accepted or forwarded.
//! - The `local` channel and `--allow-unsigned` (`allowUnsigned: true`) are
//!   supported when explicitly requested by the caller.
//! - Only a regular, non-symlink colocated `mpt-updater` binary (or
//!   `<bundle>.app/Contents/MacOS/mpt-updater` inside a macOS bundle) is run.
//! - On macOS, nested helper bundles resolve back to the outermost `.app`
//!   container so bundle layout and signing remain intact.
//! - On Windows, child processes always launch with `CREATE_NO_WINDOW`.
//! - `ota.apply` requires explicit user confirmation (`confirmed: true`) and a
//!   `consent` object matching the `mpt-system` consent schema, then re-runs
//!   `check` and verifies version, channel, signed status (unless
//!   `allowUnsigned: true`), dev-overlay notice, and installer asset identity
//!   match before passing `--no-ui --yes`.

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Map, Value};
use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::fs;
#[cfg(any(windows, test))]
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

const UPDATER_BINARY_STEM: &str = "mpt-updater";
const ACTIVE_VERSION_POINTER_FILE: &str = "active-version.json";
const DEV_OVERLAY_MARKER: &str = "dev-update.manifest.json";
const VERSION_PINNED_SUBDIR_PREFIX: &str = "app-";
const CHANNEL_KEYS: &[&str] = &["channel", "Channel"];
const MODE_KEYS: &[&str] = &["mode", "Mode"];
const CURRENT_VERSION_KEYS: &[&str] = &["currentVersion", "current_version", "CurrentVersion"];
const LATEST_VERSION_KEYS: &[&str] = &["latestVersion", "latest_version", "LatestVersion"];
const OVERLAY_VERSION_KEYS: &[&str] = &["overlayVersion", "overlay_version", "OverlayVersion"];
const INSTALLER_NAME_KEYS: &[&str] = &["installerName", "installer_name", "InstallerName"];
const CLOSURE_KEYS: &[&str] = &["closure", "Closure"];
const CLOSURE_TITLE_KEYS: &[&str] = &["title", "Title"];
const CLOSURE_INTRO_KEYS: &[&str] = &["intro", "Intro"];
const CLOSURE_FOOTNOTE_KEYS: &[&str] = &["footnote", "Footnote"];
const CLOSURE_TARGETS_KEYS: &[&str] = &["targets", "Targets"];
const CLOSURE_EXPLICIT_EMPTY_KEYS: &[&str] = &["explicitEmpty", "explicit_empty", "ExplicitEmpty"];
const TARGET_ID_KEYS: &[&str] = &["id", "Id"];
const TARGET_DISPLAY_NAME_KEYS: &[&str] = &["displayName", "display_name", "DisplayName"];
const AVAILABLE_KEYS: &[&str] = &["available", "Available"];
const SIGNED_KEYS: &[&str] = &["signed", "Signed"];
const ALLOW_UNSIGNED_KEYS: &[&str] = &["allowUnsigned", "allow_unsigned"];
const REASON_KEYS: &[&str] = &["reason", "Reason"];
const PACKAGE_KEYS: &[&str] = &["package", "Package"];
const ASSET_KEYS: &[&str] = &["asset", "Asset"];
const SUCCESS_KEYS: &[&str] = &["success", "Success"];
const ERROR_KEYS: &[&str] = &["error", "Error"];
const APP_SUBDIR_KEYS: &[&str] = &["appSubdir", "app_subdir", "AppSubdir"];
const POINTER_VERSION_KEYS: &[&str] = &["version", "Version"];
const CONSENT_KEY_GROUPS: &[(&str, &[&str])] = &[
    ("currentVersion", CURRENT_VERSION_KEYS),
    ("latestVersion", LATEST_VERSION_KEYS),
    ("overlayVersion", OVERLAY_VERSION_KEYS),
    ("installerName", INSTALLER_NAME_KEYS),
    ("closure", CLOSURE_KEYS),
];
const CLOSURE_KEY_GROUPS: &[(&str, &[&str])] = &[
    ("title", CLOSURE_TITLE_KEYS),
    ("intro", CLOSURE_INTRO_KEYS),
    ("footnote", CLOSURE_FOOTNOTE_KEYS),
    ("targets", CLOSURE_TARGETS_KEYS),
    ("explicitEmpty", CLOSURE_EXPLICIT_EMPTY_KEYS),
];
const TARGET_KEY_GROUPS: &[(&str, &[&str])] = &[
    ("id", TARGET_ID_KEYS),
    ("displayName", TARGET_DISPLAY_NAME_KEYS),
];
#[cfg(any(windows, test))]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const CHECK_TIMEOUT: Duration = Duration::from_secs(120);
const APPLY_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const MAX_OUTPUT_BYTES: usize = 4 * 1024 * 1024;
const MAX_ERROR_CHARS: usize = 512;
#[cfg(any(windows, test))]
const MAX_UPDATER_COPY_BYTES: u64 = 256 * 1024 * 1024;
#[cfg(any(windows, test))]
const UPDATER_COPY_BUFFER_BYTES: usize = 64 * 1024;
#[cfg(any(windows, test))]
const STAGED_APPLY_DIR_PREFIX: &str = "mpt-updater-apply-";

#[derive(Debug, Clone, PartialEq, Eq)]
struct UpdaterLayout {
    updater_path: PathBuf,
    install_root: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ConsentExpectation {
    current_version: String,
    latest_version: String,
    overlay_version: Option<String>,
    installer_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum UpdateRequest {
    Check {
        channel: Option<String>,
        allow_unsigned: bool,
    },
    Apply {
        channel: Option<String>,
        allow_unsigned: bool,
        consent: ConsentExpectation,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CheckReport {
    channel: String,
    mode: String,
    current_version: String,
    latest_version: String,
    available: bool,
    reason: String,
    signed: bool,
    package_asset: Option<String>,
}

struct ExecOutput {
    success: bool,
    status_text: String,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

trait UpdaterExecutor {
    async fn exec(
        &self,
        layout: &UpdaterLayout,
        argv: &[OsString],
        timeout: Duration,
    ) -> Result<ExecOutput>;
}

struct ProcessExecutor;

impl UpdaterExecutor for ProcessExecutor {
    async fn exec(
        &self,
        layout: &UpdaterLayout,
        argv: &[OsString],
        timeout: Duration,
    ) -> Result<ExecOutput> {
        #[cfg(windows)]
        {
            let temp_root = std::env::temp_dir();
            if is_apply_argv(argv) {
                let (std_cmd, mut staged) =
                    prepare_windows_apply_command(layout, argv, &temp_root)?;
                let mut cmd = tokio::process::Command::from(std_cmd);
                cmd.kill_on_drop(kill_on_drop_for_exec(argv, true));
                let child = cmd.spawn().context("无法启动更新器进程")?;
                staged.release_read_lock();
                staged.mark_spawned();
                let output = tokio::time::timeout(timeout, child.wait_with_output())
                    .await
                    .with_context(|| format!("更新器执行超时（{} 秒）", timeout.as_secs()))?
                    .context("无法读取更新器进程输出")?;
                staged.cleanup();
                return Ok(ExecOutput {
                    success: output.status.success(),
                    status_text: output.status.to_string(),
                    stdout: output.stdout,
                    stderr: output.stderr,
                });
            }
            let std_cmd = build_command(layout, argv, &temp_root, true)?;
            let mut cmd = tokio::process::Command::from(std_cmd);
            cmd.kill_on_drop(kill_on_drop_for_exec(argv, true));
            let output = tokio::time::timeout(timeout, cmd.output())
                .await
                .with_context(|| format!("更新器执行超时（{} 秒）", timeout.as_secs()))?
                .context("无法启动更新器进程")?;
            Ok(ExecOutput {
                success: output.status.success(),
                status_text: output.status.to_string(),
                stdout: output.stdout,
                stderr: output.stderr,
            })
        }
        #[cfg(not(windows))]
        {
            let std_cmd = build_command(layout, argv, &std::env::temp_dir(), false)?;
            let mut cmd = tokio::process::Command::from(std_cmd);
            cmd.kill_on_drop(true);
            let output = tokio::time::timeout(timeout, cmd.output())
                .await
                .with_context(|| format!("更新器执行超时（{} 秒）", timeout.as_secs()))?
                .context("无法启动更新器进程")?;
            Ok(ExecOutput {
                success: output.status.success(),
                status_text: output.status.to_string(),
                stdout: output.stdout,
                stderr: output.stderr,
            })
        }
    }
}

/// Bridges `ota.check` and `ota.apply` from the CPUI desktop host to the
/// colocated `mpt-updater` sibling Rust CLI.
pub(crate) async fn run(command: &str, args: &Value) -> Result<Value> {
    let request = parse_request(command, args)?;
    let layout = resolve_current_updater_layout()?;
    run_request(request, &layout, &ProcessExecutor).await
}

async fn run_request<E: UpdaterExecutor>(
    request: UpdateRequest,
    layout: &UpdaterLayout,
    executor: &E,
) -> Result<Value> {
    let default_dev_overlay = install_has_dev_overlay_marker(layout);
    match request {
        UpdateRequest::Check {
            channel,
            allow_unsigned,
        } => {
            let argv = build_check_argv(&layout.install_root, channel.as_deref(), allow_unsigned);
            let output = executor.exec(layout, &argv, CHECK_TIMEOUT).await?;
            let (value, _) = parse_check_output(output, default_dev_overlay)?;
            Ok(value)
        }
        UpdateRequest::Apply {
            channel,
            allow_unsigned,
            consent,
        } => {
            let check_argv =
                build_check_argv(&layout.install_root, channel.as_deref(), allow_unsigned);
            let check_output = executor.exec(layout, &check_argv, CHECK_TIMEOUT).await?;
            let (_, check_report) = parse_check_output(check_output, default_dev_overlay)?;
            let verified_channel = verify_consent_matches_check(
                &consent,
                channel.as_deref(),
                allow_unsigned,
                &check_report,
            )?;

            // Pin apply to the verified channel so a background change between check
            // and apply cannot silently switch channels when none was requested.
            let apply_channel = channel.as_deref().unwrap_or(&verified_channel);
            let apply_argv =
                build_apply_argv(&layout.install_root, Some(apply_channel), allow_unsigned);
            let apply_output = executor.exec(layout, &apply_argv, APPLY_TIMEOUT).await?;
            parse_apply_output(apply_output)
        }
    }
}

fn parse_request(command: &str, args: &Value) -> Result<UpdateRequest> {
    match command {
        "ota.check" => {
            let (channel, allow_unsigned) = parse_check_args(args)?;
            Ok(UpdateRequest::Check {
                channel,
                allow_unsigned,
            })
        }
        "ota.apply" => {
            let (channel, allow_unsigned, consent) = parse_apply_args(args)?;
            Ok(UpdateRequest::Apply {
                channel,
                allow_unsigned,
                consent,
            })
        }
        _ => bail!("不支持的更新操作"),
    }
}

fn parse_optional_allow_unsigned(obj: &Map<String, Value>) -> Result<bool> {
    match get_unique_field(obj, ALLOW_UNSIGNED_KEYS, "allowUnsigned")? {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => bail!("allowUnsigned 必须是布尔值"),
    }
}

fn parse_check_args(args: &Value) -> Result<(Option<String>, bool)> {
    match args {
        Value::Null => Ok((None, false)),
        Value::Object(obj) => {
            ensure_allowed_keys(obj, &["channel", "allowUnsigned", "allow_unsigned"], "ota.check")?;
            let channel = parse_optional_channel(obj.get("channel"))?;
            let allow_unsigned = parse_optional_allow_unsigned(obj)?;
            Ok((channel, allow_unsigned))
        }
        _ => bail!("ota.check 参数必须是 JSON 对象或 null"),
    }
}

fn parse_apply_args(args: &Value) -> Result<(Option<String>, bool, ConsentExpectation)> {
    let obj = args
        .as_object()
        .context("缺少用户明确确认，ota.apply 参数必须是 JSON 对象")?;
    ensure_allowed_keys(
        obj,
        &[
            "confirmed",
            "consent",
            "channel",
            "allowUnsigned",
            "allow_unsigned",
        ],
        "ota.apply",
    )?;
    ensure!(
        obj.get("confirmed").and_then(Value::as_bool) == Some(true),
        "缺少用户明确确认，已拒绝应用更新"
    );
    let channel = parse_optional_channel(obj.get("channel"))?;
    let allow_unsigned = parse_optional_allow_unsigned(obj)?;
    let consent_val = obj
        .get("consent")
        .context("缺少与系统确认框匹配的更新同意信息，已拒绝应用更新")?;
    let consent = parse_consent(consent_val)?;
    Ok((channel, allow_unsigned, consent))
}

fn parse_consent(value: &Value) -> Result<ConsentExpectation> {
    let obj = value.as_object().context("更新同意信息必须是 JSON 对象")?;
    ensure_allowed_keys_with_aliases(obj, CONSENT_KEY_GROUPS, "ota.apply.consent")?;

    let current_version = parse_required_version(
        get_unique_field(obj, CURRENT_VERSION_KEYS, "currentVersion")?,
        "currentVersion",
    )?;
    let latest_version = parse_required_version(
        get_unique_field(obj, LATEST_VERSION_KEYS, "latestVersion")?,
        "latestVersion",
    )?;
    let overlay_version = parse_optional_text(
        get_unique_field(obj, OVERLAY_VERSION_KEYS, "overlayVersion")?,
        "overlayVersion",
        128,
    )?;
    let installer_name = parse_optional_text(
        get_unique_field(obj, INSTALLER_NAME_KEYS, "installerName")?,
        "installerName",
        256,
    )?;
    if let Some(closure) = get_unique_field(obj, CLOSURE_KEYS, "closure")?
        && !closure.is_null()
    {
        validate_closure(closure)?;
    }

    Ok(ConsentExpectation {
        current_version,
        latest_version,
        overlay_version,
        installer_name,
    })
}

fn validate_closure(value: &Value) -> Result<()> {
    let obj = value.as_object().context("closure 信息必须是 JSON 对象")?;
    ensure_allowed_keys_with_aliases(obj, CLOSURE_KEY_GROUPS, "ota.apply.consent.closure")?;
    let _ = parse_optional_text(
        get_unique_field(obj, CLOSURE_TITLE_KEYS, "closure.title")?,
        "closure.title",
        256,
    )?;
    let _ = parse_optional_text(
        get_unique_field(obj, CLOSURE_INTRO_KEYS, "closure.intro")?,
        "closure.intro",
        1024,
    )?;
    let _ = parse_optional_text(
        get_unique_field(obj, CLOSURE_FOOTNOTE_KEYS, "closure.footnote")?,
        "closure.footnote",
        1024,
    )?;

    let targets = get_unique_field(obj, CLOSURE_TARGETS_KEYS, "closure.targets")?
        .and_then(Value::as_array)
        .context("closure.targets 必须是数组")?;
    let mut seen_ids = BTreeSet::new();
    for item in targets {
        let target = item
            .as_object()
            .context("closure.targets 项必须是 JSON 对象")?;
        ensure_allowed_keys_with_aliases(
            target,
            TARGET_KEY_GROUPS,
            "ota.apply.consent.closure.targets",
        )?;
        let id = parse_required_text(
            get_unique_field(target, TARGET_ID_KEYS, "closure.targets[].id")?,
            "closure.targets[].id",
            128,
        )?;
        let _ = parse_required_text(
            get_unique_field(
                target,
                TARGET_DISPLAY_NAME_KEYS,
                "closure.targets[].displayName",
            )?,
            "closure.targets[].displayName",
            256,
        )?;
        ensure!(
            seen_ids.insert(id.to_ascii_lowercase()),
            "closure.targets 包含重复的目标 ID：{id}"
        );
    }

    if let Some(explicit_empty_val) =
        get_unique_field(obj, CLOSURE_EXPLICIT_EMPTY_KEYS, "closure.explicitEmpty")?
        && !explicit_empty_val.is_null()
    {
        let explicit_empty = explicit_empty_val
            .as_bool()
            .context("closure.explicitEmpty 必须是布尔值")?;
        ensure!(
            explicit_empty == targets.is_empty(),
            "closure.explicitEmpty 与 targets 列表不一致"
        );
    }

    Ok(())
}

fn get_unique_field<'a>(
    obj: &'a Map<String, Value>,
    aliases: &[&str],
    field: &str,
) -> Result<Option<&'a Value>> {
    let mut found: Option<(&str, &'a Value)> = None;
    for &alias in aliases {
        if let Some(value) = obj.get(alias)
            && let Some((prev, _)) = found.replace((alias, value))
        {
            bail!("{field} 包含重复的别名字段：{prev} 与 {alias}");
        }
    }
    Ok(found.map(|(_, value)| value))
}

fn ensure_allowed_keys_with_aliases(
    obj: &Map<String, Value>,
    groups: &[(&str, &[&str])],
    scope: &str,
) -> Result<()> {
    for key in obj.keys() {
        ensure!(
            groups
                .iter()
                .any(|(_, aliases)| aliases.contains(&key.as_str())),
            "{scope} 包含不支持的字段：{key}"
        );
    }
    for (canonical, aliases) in groups {
        let _ = get_unique_field(obj, aliases, canonical)?;
    }
    Ok(())
}

fn ensure_allowed_keys(obj: &Map<String, Value>, allowed: &[&str], scope: &str) -> Result<()> {
    for key in obj.keys() {
        ensure!(
            allowed.contains(&key.as_str()),
            "{scope} 包含不支持的字段：{key}"
        );
    }
    Ok(())
}

fn parse_optional_channel(value: Option<&Value>) -> Result<Option<String>> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(raw)) => parse_channel(raw).map(Some),
        Some(_) => bail!("channel 必须是字符串"),
    }
}

fn parse_channel(raw: &str) -> Result<String> {
    ensure!(!raw.is_empty() && raw.len() <= 32, "更新渠道名称无效");
    let mut chars = raw.bytes();
    let Some(first) = chars.next() else {
        bail!("更新渠道名称无效");
    };
    ensure!(
        first.is_ascii_alphanumeric()
            && chars.all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
        "更新渠道名称无效"
    );
    let normalized = raw.to_ascii_lowercase();
    Ok(normalized)
}

fn parse_required_version(value: Option<&Value>, field: &str) -> Result<String> {
    let raw = value
        .and_then(Value::as_str)
        .with_context(|| format!("缺少 {field}"))?;
    ensure!(
        is_valid_ota_version(raw),
        "{field} 版本格式无效：{raw}（需要 major.minor.patch）"
    );
    Ok(raw.to_owned())
}

fn is_valid_ota_version(value: &str) -> bool {
    let mut parts = value.split('.');
    let valid_part = |part: Option<&str>| -> bool {
        part.is_some_and(|text| {
            !text.is_empty()
                && text.bytes().all(|b| b.is_ascii_digit())
                && text.parse::<u64>().is_ok()
        })
    };
    valid_part(parts.next())
        && valid_part(parts.next())
        && valid_part(parts.next())
        && parts.next().is_none()
}

fn parse_required_text(value: Option<&Value>, field: &str, max_chars: usize) -> Result<String> {
    let raw = value
        .and_then(Value::as_str)
        .with_context(|| format!("缺少 {field}"))?;
    validate_text(raw, field, max_chars)
}

fn parse_optional_text(
    value: Option<&Value>,
    field: &str,
    max_chars: usize,
) -> Result<Option<String>> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(raw)) => validate_text(raw, field, max_chars).map(Some),
        Some(_) => bail!("{field} 必须是字符串"),
    }
}

fn validate_text(raw: &str, field: &str, max_chars: usize) -> Result<String> {
    let trimmed = raw.trim();
    ensure!(!trimmed.is_empty(), "{field} 不能为空");
    ensure!(
        !trimmed.chars().any(char::is_control),
        "{field} 包含非法控制字符"
    );
    ensure!(trimmed.chars().count() <= max_chars, "{field} 长度超过限制");
    Ok(trimmed.to_owned())
}

fn build_check_argv(
    install_root: &Path,
    channel: Option<&str>,
    allow_unsigned: bool,
) -> Vec<OsString> {
    let mut argv = vec![
        OsString::from("check"),
        OsString::from("--json"),
        OsString::from("--install-root"),
        install_root.as_os_str().to_os_string(),
    ];
    if let Some(ch) = channel {
        argv.push(OsString::from("--channel"));
        argv.push(OsString::from(ch));
    }
    if allow_unsigned {
        argv.push(OsString::from("--allow-unsigned"));
    }
    argv
}

fn build_apply_argv(
    install_root: &Path,
    channel: Option<&str>,
    allow_unsigned: bool,
) -> Vec<OsString> {
    let mut argv = vec![
        OsString::from("apply"),
        OsString::from("--json"),
        OsString::from("--install-root"),
        install_root.as_os_str().to_os_string(),
    ];
    if let Some(ch) = channel {
        argv.push(OsString::from("--channel"));
        argv.push(OsString::from(ch));
    }
    if allow_unsigned {
        argv.push(OsString::from("--allow-unsigned"));
    }
    argv.push(OsString::from("--no-ui"));
    argv.push(OsString::from("--yes"));
    argv
}

fn parse_check_output(
    output: ExecOutput,
    default_dev_overlay: bool,
) -> Result<(Value, CheckReport)> {
    ensure!(
        output.success,
        "更新器检查失败（退出码 {}）：{}",
        output.status_text,
        extract_failure_detail(&output.stdout, &output.stderr)
    );
    let value = parse_bounded_json(&output.stdout, "更新器没有返回有效的版本信息")?;
    let report = parse_check_report(&value, default_dev_overlay)?;
    Ok((value, report))
}

fn parse_apply_output(output: ExecOutput) -> Result<Value> {
    ensure!(
        output.success,
        "更新器未完成本次更新（退出码 {}）：{}",
        output.status_text,
        extract_failure_detail(&output.stdout, &output.stderr)
    );
    let value = parse_bounded_json(&output.stdout, "更新器没有返回有效的更新结果")?;
    let obj = value
        .as_object()
        .context("更新器返回结果必须是 JSON 对象")?;
    ensure!(
        get_unique_field(obj, SUCCESS_KEYS, "apply.success")?.and_then(Value::as_bool)
            == Some(true),
        "更新器报告更新失败：{}",
        extract_failure_detail(&output.stdout, &output.stderr)
    );
    Ok(value)
}

fn strip_utf8_bom(bytes: &[u8]) -> &[u8] {
    bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes)
}

fn parse_bounded_json(bytes: &[u8], err_msg: &'static str) -> Result<Value> {
    ensure!(bytes.len() <= MAX_OUTPUT_BYTES, "更新器输出超过大小限制");
    serde_json::from_slice(strip_utf8_bom(bytes)).context(err_msg)
}

fn parse_check_report(value: &Value, default_dev_overlay: bool) -> Result<CheckReport> {
    let obj = value.as_object().context("更新检查结果必须是 JSON 对象")?;
    let channel = parse_required_text(
        get_unique_field(obj, CHANNEL_KEYS, "check.channel")?,
        "check.channel",
        32,
    )?;
    // Legacy native check payloads omit `mode`; fall back to the local overlay marker
    // check so dev-overlay consent cannot be bypassed when `mode` is absent.
    let mode = match get_unique_field(obj, MODE_KEYS, "check.mode")? {
        None | Some(Value::Null) => {
            if default_dev_overlay {
                "dev-overlay".to_owned()
            } else {
                "installed".to_owned()
            }
        }
        Some(mode_val) => parse_required_text(Some(mode_val), "check.mode", 32)?,
    };
    let current_version = parse_required_version(
        get_unique_field(obj, CURRENT_VERSION_KEYS, "check.currentVersion")?,
        "check.currentVersion",
    )?;
    let latest_version = parse_required_version(
        get_unique_field(obj, LATEST_VERSION_KEYS, "check.latestVersion")?,
        "check.latestVersion",
    )?;
    let available = get_unique_field(obj, AVAILABLE_KEYS, "check.available")?
        .and_then(Value::as_bool)
        .context("check.available 必须是布尔值")?;
    let signed = get_unique_field(obj, SIGNED_KEYS, "check.signed")?
        .and_then(Value::as_bool)
        .context("check.signed 必须是布尔值")?;
    let reason = get_unique_field(obj, REASON_KEYS, "check.reason")?
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let package_asset = match get_unique_field(obj, PACKAGE_KEYS, "check.package")? {
        None | Some(Value::Null) => None,
        Some(Value::Object(pkg)) => Some(parse_required_text(
            get_unique_field(pkg, ASSET_KEYS, "check.package.asset")?,
            "check.package.asset",
            256,
        )?),
        Some(_) => bail!("check.package 必须是 JSON 对象或 null"),
    };
    Ok(CheckReport {
        channel,
        mode,
        current_version,
        latest_version,
        available,
        reason,
        signed,
        package_asset,
    })
}

fn verify_consent_matches_check(
    consent: &ConsentExpectation,
    requested_channel: Option<&str>,
    allow_unsigned: bool,
    check: &CheckReport,
) -> Result<String> {
    ensure!(
        check.available,
        "当前没有可应用的更新（{}），已取消执行",
        if check.reason.is_empty() {
            "unavailable"
        } else {
            &check.reason
        }
    );
    ensure!(
        check.signed || allow_unsigned,
        "更新源未签名，已拒绝应用更新"
    );
    let verified_channel = parse_channel(&check.channel)?;
    if let Some(ch) = requested_channel {
        ensure!(
            verified_channel.eq_ignore_ascii_case(ch),
            "更新渠道不一致（期望 {ch}，实际 {}），已拒绝应用更新",
            check.channel
        );
    }
    ensure!(
        check.current_version == consent.current_version,
        "当前版本已变化（确认 {}，实际 {}），请重新检查并确认后再更新",
        consent.current_version,
        check.current_version
    );
    ensure!(
        check.latest_version == consent.latest_version,
        "目标版本已变化（确认 {}，实际 {}），请重新检查并确认后再更新",
        consent.latest_version,
        check.latest_version
    );
    if check.mode.eq_ignore_ascii_case("dev-overlay") {
        ensure!(
            consent.overlay_version.is_some(),
            "当前为开发覆盖安装，需要明确确认覆盖提示后才能升级"
        );
    } else {
        ensure!(
            consent.overlay_version.is_none(),
            "确认信息包含开发覆盖标记，但当前并非开发覆盖安装，已拒绝应用更新"
        );
    }
    if let Some(expected_asset) = consent.installer_name.as_deref() {
        ensure!(
            check.package_asset.as_deref() == Some(expected_asset),
            "安装包资产与用户确认内容不一致，已拒绝应用更新"
        );
    }
    Ok(verified_channel)
}

fn extract_failure_detail(stdout: &[u8], stderr: &[u8]) -> String {
    if stdout.len() <= MAX_OUTPUT_BYTES
        && let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(strip_utf8_bom(stdout))
        && let Ok(Some(Value::String(raw_err))) = get_unique_field(&obj, ERROR_KEYS, "error")
    {
        let err = raw_err.trim();
        if !err.is_empty() {
            return truncate_chars(err, MAX_ERROR_CHARS);
        }
    }
    let stderr_text = String::from_utf8_lossy(stderr);
    if let Some(line) = stderr_text
        .lines()
        .rev()
        .map(str::trim)
        .find(|s| !s.is_empty())
    {
        return truncate_chars(line, MAX_ERROR_CHARS);
    }
    "未返回错误详情".to_owned()
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

fn updater_file_name(is_windows: bool) -> &'static str {
    if is_windows {
        "mpt-updater.exe"
    } else {
        UPDATER_BINARY_STEM
    }
}

fn has_expected_updater_name(path: &Path, is_windows: bool) -> bool {
    let expected = updater_file_name(is_windows);
    let Some(name) = path.file_name().and_then(OsStr::to_str) else {
        return false;
    };
    if is_windows {
        name.eq_ignore_ascii_case(expected)
    } else {
        name == expected
    }
}

fn is_symlink_metadata(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        meta.file_type().is_symlink()
            || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

fn is_symlink_entry(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|meta| is_symlink_metadata(&meta))
        .unwrap_or(false)
}

fn is_regular_non_symlink_file(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|meta| !is_symlink_metadata(&meta) && meta.is_file())
        .unwrap_or(false)
}

fn is_real_non_symlink_dir(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|meta| !is_symlink_metadata(&meta) && meta.is_dir())
        .unwrap_or(false)
}

fn has_app_extension(dir: &Path) -> bool {
    dir.file_name().and_then(OsStr::to_str).is_some_and(|name| {
        let bytes = name.as_bytes();
        bytes.len() > 4 && bytes[bytes.len() - 4..].eq_ignore_ascii_case(b".app")
    })
}

/// Resolves the outermost macOS `.app` bundle containing `start_dir`, matching
/// `OtaUpdaterLocator.FindMacBundleRoot` while rejecting symlinked bundle entries.
fn find_mac_bundle_root(start_dir: &Path) -> Result<Option<PathBuf>> {
    let mut outermost: Option<PathBuf> = None;
    for dir in start_dir.ancestors() {
        if !has_app_extension(dir) {
            continue;
        }
        ensure!(!is_symlink_entry(dir), "拒绝在符号链接应用包中执行更新");
        let contents = dir.join("Contents");
        ensure!(
            !is_symlink_entry(&contents),
            "拒绝使用符号链接的 Contents 目录"
        );
        let info_plist = contents.join("Info.plist");
        ensure!(
            !is_symlink_entry(&info_plist),
            "拒绝使用符号链接的 Info.plist"
        );
        if is_real_non_symlink_dir(dir)
            && is_real_non_symlink_dir(&contents)
            && is_regular_non_symlink_file(&info_plist)
        {
            outermost = Some(dir.to_path_buf());
        }
    }
    Ok(outermost)
}

fn strip_ascii_prefix_ignore_case<'a>(value: &'a str, prefix: &str) -> Option<&'a str> {
    let head = value.get(..prefix.len())?;
    if head.eq_ignore_ascii_case(prefix) {
        value.get(prefix.len()..)
    } else {
        None
    }
}

fn install_has_dev_overlay_marker(layout: &UpdaterLayout) -> bool {
    let has_marker = |dir: &Path| {
        let marker = dir.join(DEV_OVERLAY_MARKER);
        is_symlink_entry(&marker) || is_regular_non_symlink_file(&marker)
    };
    if has_marker(&layout.install_root) {
        return true;
    }
    layout
        .updater_path
        .parent()
        .is_some_and(|dir| dir != layout.install_root.as_path() && has_marker(dir))
}

fn resolve_windows_version_pinned_root(exe_dir: &Path) -> Result<Option<PathBuf>> {
    let Some(leaf) = exe_dir.file_name().and_then(OsStr::to_str) else {
        return Ok(None);
    };
    let Some(ver) = strip_ascii_prefix_ignore_case(leaf, VERSION_PINNED_SUBDIR_PREFIX) else {
        return Ok(None);
    };
    if !is_valid_ota_version(ver) {
        return Ok(None);
    }
    let Some(parent) = exe_dir.parent() else {
        return Ok(None);
    };
    let pointer = parent.join(ACTIVE_VERSION_POINTER_FILE);
    ensure!(
        !is_symlink_entry(&pointer),
        "拒绝读取符号链接的 active-version.json"
    );
    if !is_regular_non_symlink_file(&pointer) {
        return Ok(None);
    }
    ensure!(
        !is_symlink_entry(exe_dir),
        "拒绝在符号链接版本目录中执行更新"
    );
    let Ok(bytes) = fs::read(&pointer) else {
        return Ok(None);
    };
    if bytes.len() > 64 * 1024 {
        return Ok(None);
    }
    let Ok(json) = serde_json::from_slice::<Value>(strip_utf8_bom(&bytes)) else {
        return Ok(None);
    };
    let Some(obj) = json.as_object() else {
        return Ok(None);
    };
    let Ok(Some(app_subdir_val)) = get_unique_field(obj, APP_SUBDIR_KEYS, "appSubdir") else {
        return Ok(None);
    };
    let Some(app_subdir) = app_subdir_val.as_str() else {
        return Ok(None);
    };
    match get_unique_field(obj, POINTER_VERSION_KEYS, "version") {
        Ok(None | Some(Value::Null)) => {}
        Ok(Some(Value::String(pointer_ver))) if pointer_ver == ver => {}
        _ => return Ok(None),
    }
    let normalized = app_subdir.trim().replace('\\', "/");
    let trimmed = normalized.trim_end_matches('/');
    if trimmed.eq_ignore_ascii_case(leaf) && is_real_non_symlink_dir(parent) {
        return Ok(Some(parent.to_path_buf()));
    }
    Ok(None)
}

fn resolve_current_updater_layout() -> Result<UpdaterLayout> {
    let current_exe = std::env::current_exe().context("无法确定当前程序路径")?;
    resolve_updater_layout(&current_exe, cfg!(target_os = "macos"), cfg!(windows))
}

fn resolve_updater_layout(
    current_exe: &Path,
    is_macos: bool,
    is_windows: bool,
) -> Result<UpdaterLayout> {
    ensure!(current_exe.is_absolute(), "当前程序路径必须是绝对路径");
    let exe_dir = current_exe.parent().context("找不到安装目录")?;
    let binary_name = updater_file_name(is_windows);

    let (install_root, candidates) = if is_macos {
        if let Some(bundle_root) = find_mac_bundle_root(exe_dir)? {
            let macos_dir = bundle_root.join("Contents").join("MacOS");
            ensure!(
                !is_symlink_entry(&macos_dir),
                "拒绝使用符号链接的 Contents/MacOS 目录"
            );
            let mut list = vec![macos_dir.join(binary_name)];
            let sibling = exe_dir.join(binary_name);
            if sibling != list[0] {
                list.push(sibling);
            }
            (bundle_root, list)
        } else {
            (exe_dir.to_path_buf(), vec![exe_dir.join(binary_name)])
        }
    } else if is_windows {
        if let Some(pinned_root) = resolve_windows_version_pinned_root(exe_dir)? {
            (
                pinned_root.clone(),
                vec![exe_dir.join(binary_name), pinned_root.join(binary_name)],
            )
        } else {
            (exe_dir.to_path_buf(), vec![exe_dir.join(binary_name)])
        }
    } else {
        (exe_dir.to_path_buf(), vec![exe_dir.join(binary_name)])
    };

    ensure!(!is_symlink_entry(&install_root), "拒绝使用符号链接安装目录");
    ensure!(is_real_non_symlink_dir(&install_root), "安装目录不存在");

    for candidate in candidates {
        ensure!(
            has_expected_updater_name(&candidate, is_windows),
            "拒绝执行非预期的更新器文件名"
        );
        ensure!(
            !is_symlink_entry(&candidate),
            "拒绝执行符号链接更新器，请修复安装"
        );
        if is_regular_non_symlink_file(&candidate) {
            return Ok(UpdaterLayout {
                updater_path: candidate,
                install_root,
            });
        }
    }

    bail!("缺少组件 {binary_name}，请修复安装")
}

fn ensure_safe_argv(layout: &UpdaterLayout, argv: &[OsString]) -> Result<()> {
    let mut iter = argv.iter();
    let subcommand = iter.next().and_then(|s| s.to_str());
    ensure!(
        matches!(subcommand, Some("check" | "apply")),
        "拒绝执行非预期的更新器子命令"
    );
    ensure!(
        iter.next()
            .is_some_and(|s| s.as_os_str() == OsStr::new("--json")),
        "拒绝缺少 --json 的更新器调用"
    );
    ensure!(
        iter.next()
            .is_some_and(|s| s.as_os_str() == OsStr::new("--install-root")),
        "拒绝缺少 --install-root 的更新器调用"
    );
    ensure!(
        iter.next()
            .is_some_and(|s| s.as_os_str() == layout.install_root.as_os_str()),
        "更新器 --install-root 与当前安装目录不一致"
    );

    let mut next = iter.next();
    if next.is_some_and(|s| s.as_os_str() == OsStr::new("--channel")) {
        let channel = iter
            .next()
            .and_then(|s| s.to_str())
            .context("更新器 --channel 参数无效")?;
        let _ = parse_channel(channel)?;
        next = iter.next();
    }
    if next.is_some_and(|s| s.as_os_str() == OsStr::new("--allow-unsigned")) {
        next = iter.next();
    }

    if subcommand == Some("check") {
        ensure!(next.is_none(), "更新器 check 包含未预期的参数");
    } else {
        ensure!(
            next.is_some_and(|s| s.as_os_str() == OsStr::new("--no-ui"))
                && iter
                    .next()
                    .is_some_and(|s| s.as_os_str() == OsStr::new("--yes"))
                && iter.next().is_none(),
            "更新器 apply 参数不符合安全约束"
        );
    }
    Ok(())
}

fn configure_hidden_piped_command(cmd: &mut Command) {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
}

fn build_command(
    layout: &UpdaterLayout,
    argv: &[OsString],
    work_dir: &Path,
    is_windows: bool,
) -> Result<Command> {
    ensure!(
        layout.install_root.is_absolute()
            && !is_symlink_entry(&layout.install_root)
            && is_real_non_symlink_dir(&layout.install_root),
        "安装目录校验失败，拒绝启动"
    );
    ensure!(
        layout.updater_path.is_absolute()
            && has_expected_updater_name(&layout.updater_path, is_windows)
            && layout.updater_path.starts_with(&layout.install_root)
            && !is_symlink_entry(&layout.updater_path)
            && is_regular_non_symlink_file(&layout.updater_path),
        "更新器路径校验失败，拒绝启动"
    );
    ensure_safe_argv(layout, argv)?;

    let mut cmd = Command::new(&layout.updater_path);
    cmd.args(argv).current_dir(work_dir);
    configure_hidden_piped_command(&mut cmd);
    Ok(cmd)
}

#[cfg(any(windows, test))]
fn is_apply_argv(argv: &[OsString]) -> bool {
    argv.first()
        .is_some_and(|s| s.as_os_str() == OsStr::new("apply"))
}

#[cfg(any(windows, test))]
fn kill_on_drop_for_exec(argv: &[OsString], is_windows: bool) -> bool {
    !(is_windows && is_apply_argv(argv))
}

#[cfg(any(windows, test))]
struct StagedApplyUpdater {
    dir: PathBuf,
    executable_path: PathBuf,
    created_file: bool,
    spawned: bool,
    read_lock: Option<fs::File>,
}

#[cfg(any(windows, test))]
impl StagedApplyUpdater {
    fn executable_path(&self) -> &Path {
        &self.executable_path
    }

    fn release_read_lock(&mut self) {
        self.read_lock = None;
    }

    fn mark_spawned(&mut self) {
        self.spawned = true;
    }

    fn cleanup(&mut self) {
        self.release_read_lock();
        if self.created_file
            && is_regular_non_symlink_file(&self.executable_path)
            && fs::remove_file(&self.executable_path).is_ok()
        {
            self.created_file = false;
        }
        if is_real_non_symlink_dir(&self.dir) {
            let _ = fs::remove_dir(&self.dir);
        }
    }
}

#[cfg(any(windows, test))]
impl Drop for StagedApplyUpdater {
    fn drop(&mut self) {
        // Keep the private copy intact if the desktop exits while apply is still running.
        if !self.spawned {
            self.cleanup();
        } else {
            self.release_read_lock();
        }
    }
}

#[cfg(any(windows, test))]
fn path_starts_with(path: &Path, base: &Path, case_insensitive: bool) -> bool {
    let mut path_components = path.components();
    for base_component in base.components() {
        let Some(path_component) = path_components.next() else {
            return false;
        };
        let matches = if case_insensitive {
            match (
                path_component.as_os_str().to_str(),
                base_component.as_os_str().to_str(),
            ) {
                (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
                _ => path_component == base_component,
            }
        } else {
            path_component == base_component
        };
        if !matches {
            return false;
        }
    }
    true
}

#[cfg(any(windows, test))]
fn ensure_no_reparse_between(root: &Path, descendant: &Path) -> Result<()> {
    let mut current = descendant;
    loop {
        ensure!(!is_symlink_entry(current), "拒绝访问符号链接或重解析点路径");
        if current == root {
            return Ok(());
        }
        current = current.parent().context("更新器路径不在安装目录之内")?;
    }
}

#[cfg(any(windows, test))]
fn open_regular_read_no_follow(path: &Path) -> Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        const FILE_SHARE_READ: u32 = 0x0000_0001;
        options
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    #[cfg(not(windows))]
    {
        ensure!(
            is_regular_non_symlink_file(path),
            "更新器路径不是常规文件，拒绝打开"
        );
    }
    let file = options.open(path).context("无法打开更新器文件")?;
    let meta = file.metadata().context("无法读取更新器元数据")?;
    ensure!(
        !is_symlink_metadata(&meta) && meta.is_file(),
        "更新器不是常规文件，拒绝打开"
    );
    Ok(file)
}

#[cfg(any(windows, test))]
fn create_staged_file_new(path: &Path) -> Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options
            .share_mode(0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    options.open(path).context("无法创建临时更新器副本")
}

#[cfg(any(windows, test))]
fn read_chunk_bounded<R: Read>(reader: &mut R, buf: &mut [u8]) -> Result<usize> {
    loop {
        match reader.read(buf) {
            Ok(n) => return Ok(n),
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err).context("读取更新器文件失败"),
        }
    }
}

#[cfg(any(windows, test))]
fn read_exact_or_eof<R: Read>(reader: &mut R, buf: &mut [u8]) -> Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        let n = read_chunk_bounded(reader, &mut buf[filled..])?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    Ok(filled)
}

#[cfg(any(windows, test))]
fn copy_bounded<R: Read, W: Write>(
    source: &mut R,
    dest: &mut W,
    expected_len: u64,
    max_bytes: u64,
) -> Result<u64> {
    ensure!(
        expected_len > 0 && expected_len <= max_bytes,
        "更新器文件大小超出允许范围"
    );
    let mut buf = vec![0u8; UPDATER_COPY_BUFFER_BYTES];
    let mut total: u64 = 0;
    loop {
        let remaining = max_bytes.saturating_sub(total);
        // Probe one byte past max_bytes so growth during copy fails closed.
        let limit = if remaining == 0 {
            1
        } else {
            usize::try_from(remaining)
                .unwrap_or(buf.len())
                .min(buf.len())
        };
        let read = read_chunk_bounded(source, &mut buf[..limit])?;
        if read == 0 {
            break;
        }
        if remaining == 0 {
            bail!("更新器文件超过允许的大小限制");
        }
        let next_total = total
            .checked_add(read as u64)
            .context("更新器文件大小溢出")?;
        ensure!(next_total <= max_bytes, "更新器文件超过允许的大小限制");
        ensure!(next_total <= expected_len, "更新器文件在复制期间发生变化");
        dest.write_all(&buf[..read])
            .context("写入临时更新器副本失败")?;
        total = next_total;
    }
    ensure!(total == expected_len, "更新器文件在复制期间发生变化");
    Ok(total)
}

#[cfg(any(windows, test))]
fn verify_exact_bytes_bounded<R1: Read, R2: Read>(
    source: &mut R1,
    staged: &mut R2,
    expected_len: u64,
    max_bytes: u64,
) -> Result<()> {
    ensure!(
        expected_len > 0 && expected_len <= max_bytes,
        "临时更新器副本大小超出允许范围"
    );
    let mut src_buf = vec![0u8; UPDATER_COPY_BUFFER_BYTES];
    let mut dst_buf = vec![0u8; UPDATER_COPY_BUFFER_BYTES];
    let mut total: u64 = 0;
    loop {
        let remaining = max_bytes.saturating_sub(total);
        let limit = if remaining == 0 {
            1
        } else {
            usize::try_from(remaining)
                .unwrap_or(src_buf.len())
                .min(src_buf.len())
        };
        let src_read = read_exact_or_eof(source, &mut src_buf[..limit])?;
        let dst_read = read_exact_or_eof(staged, &mut dst_buf[..limit])?;
        if src_read == 0 && dst_read == 0 {
            break;
        }
        if remaining == 0 {
            bail!("更新器校验超出允许的大小限制");
        }
        ensure!(
            src_read == dst_read && src_buf[..src_read] == dst_buf[..dst_read],
            "临时更新器副本与原始文件字节不一致，已拒绝执行"
        );
        let next_total = total
            .checked_add(src_read as u64)
            .context("更新器校验大小溢出")?;
        ensure!(
            next_total <= max_bytes && next_total <= expected_len,
            "更新器文件在校验期间发生变化"
        );
        total = next_total;
    }
    ensure!(
        total == expected_len,
        "临时更新器副本大小与原始文件不一致，已拒绝执行"
    );
    Ok(())
}

#[cfg(any(windows, test))]
fn stage_verified_apply_updater(
    layout: &UpdaterLayout,
    temp_root: &Path,
) -> Result<StagedApplyUpdater> {
    ensure!(
        temp_root.is_absolute()
            && !is_symlink_entry(temp_root)
            && is_real_non_symlink_dir(temp_root),
        "临时目录校验失败，拒绝复制更新器"
    );
    ensure!(
        layout.install_root.is_absolute()
            && !is_symlink_entry(&layout.install_root)
            && is_real_non_symlink_dir(&layout.install_root),
        "安装目录校验失败，拒绝复制更新器"
    );
    ensure!(
        layout.updater_path.is_absolute()
            && has_expected_updater_name(&layout.updater_path, true)
            && layout.updater_path.starts_with(&layout.install_root),
        "更新器路径校验失败，拒绝复制更新器"
    );
    ensure_no_reparse_between(&layout.install_root, &layout.updater_path)?;

    let canon_temp = fs::canonicalize(temp_root).context("无法解析临时目录")?;
    let canon_install = fs::canonicalize(&layout.install_root).context("无法解析安装目录")?;
    let canon_source = fs::canonicalize(&layout.updater_path).context("无法解析更新器路径")?;
    ensure!(
        !path_starts_with(&canon_temp, &canon_install, true),
        "临时目录不能位于安装目录之内，拒绝复制更新器"
    );
    ensure!(
        path_starts_with(&canon_source, &canon_install, true),
        "更新器真实路径不在安装目录之内，拒绝复制更新器"
    );

    let mut source = open_regular_read_no_follow(&layout.updater_path)?;
    let source_meta = source.metadata().context("无法读取更新器元数据")?;
    ensure!(
        !is_symlink_metadata(&source_meta) && source_meta.is_file(),
        "更新器不是常规文件，拒绝复制"
    );
    let expected_len = source_meta.len();
    ensure!(
        expected_len > 0 && expected_len <= MAX_UPDATER_COPY_BYTES,
        "更新器文件大小超出允许范围"
    );

    let stage_dir = temp_root.join(format!(
        "{STAGED_APPLY_DIR_PREFIX}{}",
        uuid::Uuid::new_v4().simple()
    ));
    fs::create_dir(&stage_dir).context("无法创建更新器临时目录")?;
    let mut staged = StagedApplyUpdater {
        executable_path: stage_dir.join(updater_file_name(true)),
        dir: stage_dir,
        created_file: false,
        spawned: false,
        read_lock: None,
    };
    ensure!(
        !is_symlink_entry(&staged.dir) && is_real_non_symlink_dir(&staged.dir),
        "更新器临时目录不是常规目录，拒绝复制"
    );
    let canon_stage = fs::canonicalize(&staged.dir).context("无法解析更新器临时目录")?;
    ensure!(
        !path_starts_with(&canon_stage, &canon_install, true)
            && !path_starts_with(&canon_install, &canon_stage, true),
        "更新器临时目录与安装目录重叠，拒绝复制"
    );

    let mut dest = create_staged_file_new(&staged.executable_path)?;
    staged.created_file = true;
    let copied_len = copy_bounded(&mut source, &mut dest, expected_len, MAX_UPDATER_COPY_BYTES)?;
    dest.flush().context("刷新临时更新器副本失败")?;
    let dest_meta = dest.metadata().context("无法读取临时更新器副本元数据")?;
    ensure!(
        !is_symlink_metadata(&dest_meta) && dest_meta.is_file() && dest_meta.len() == copied_len,
        "临时更新器副本元数据校验失败"
    );
    drop(dest);

    let source_after_meta = source.metadata().context("无法读取更新器元数据")?;
    ensure!(
        !is_symlink_metadata(&source_after_meta)
            && source_after_meta.is_file()
            && source_after_meta.len() == copied_len,
        "更新器文件在复制期间发生变化"
    );

    let mut staged_read = open_regular_read_no_follow(&staged.executable_path)?;
    let staged_read_meta = staged_read
        .metadata()
        .context("无法读取临时更新器副本元数据")?;
    ensure!(
        !is_symlink_metadata(&staged_read_meta)
            && staged_read_meta.is_file()
            && staged_read_meta.len() == copied_len,
        "临时更新器副本元数据校验失败"
    );
    let canon_staged =
        fs::canonicalize(&staged.executable_path).context("无法解析临时更新器副本路径")?;
    ensure!(
        path_starts_with(&canon_staged, &canon_stage, true)
            && !path_starts_with(&canon_staged, &canon_install, true),
        "临时更新器副本路径校验失败"
    );

    source
        .seek(SeekFrom::Start(0))
        .context("无法重置原始更新器读取位置")?;
    staged_read
        .seek(SeekFrom::Start(0))
        .context("无法重置临时更新器读取位置")?;
    verify_exact_bytes_bounded(
        &mut source,
        &mut staged_read,
        copied_len,
        MAX_UPDATER_COPY_BYTES,
    )?;

    let source_verified_meta = source.metadata().context("无法读取更新器元数据")?;
    let staged_verified_meta = staged_read
        .metadata()
        .context("无法读取临时更新器副本元数据")?;
    ensure!(
        !is_symlink_metadata(&source_verified_meta)
            && source_verified_meta.is_file()
            && source_verified_meta.len() == copied_len
            && !is_symlink_metadata(&staged_verified_meta)
            && staged_verified_meta.is_file()
            && staged_verified_meta.len() == copied_len,
        "更新器文件在校验期间发生变化"
    );

    // Release the source handle before spawn so apply can replace install_root files,
    // while keeping staged_read open until spawn completes to block concurrent swaps.
    drop(source);
    staged.read_lock = Some(staged_read);
    Ok(staged)
}

#[cfg(any(windows, test))]
fn build_staged_apply_command(verified_original: &Command, staged_exe: &Path) -> Command {
    let mut cmd = Command::new(staged_exe);
    cmd.args(verified_original.get_args());
    if let Some(work_dir) = verified_original.get_current_dir() {
        cmd.current_dir(work_dir);
    }
    configure_hidden_piped_command(&mut cmd);
    cmd
}

#[cfg(any(windows, test))]
fn prepare_windows_apply_command(
    layout: &UpdaterLayout,
    argv: &[OsString],
    temp_root: &Path,
) -> Result<(Command, StagedApplyUpdater)> {
    let verified_original = build_command(layout, argv, temp_root, true)?;
    ensure!(is_apply_argv(argv), "仅 apply 操作允许使用临时副本执行");
    let staged = stage_verified_apply_updater(layout, temp_root)?;
    let cmd = build_staged_apply_command(&verified_original, staged.executable_path());
    Ok((cmd, staged))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::cell::RefCell;
    use std::collections::VecDeque;

    struct ScriptedExecutor {
        calls: RefCell<Vec<(PathBuf, Vec<OsString>, Duration)>>,
        replies: RefCell<VecDeque<Result<ExecOutput>>>,
    }

    impl ScriptedExecutor {
        fn new(replies: Vec<Result<ExecOutput>>) -> Self {
            Self {
                calls: RefCell::new(Vec::new()),
                replies: RefCell::new(replies.into_iter().collect()),
            }
        }

        fn calls(&self) -> Vec<(PathBuf, Vec<OsString>, Duration)> {
            self.calls.borrow().clone()
        }
    }

    impl UpdaterExecutor for ScriptedExecutor {
        async fn exec(
            &self,
            layout: &UpdaterLayout,
            argv: &[OsString],
            timeout: Duration,
        ) -> Result<ExecOutput> {
            self.calls
                .borrow_mut()
                .push((layout.updater_path.clone(), argv.to_vec(), timeout));
            self.replies
                .borrow_mut()
                .pop_front()
                .expect("unexpected extra updater invocation")
        }
    }

    fn ok_json(value: &Value) -> Result<ExecOutput> {
        Ok(ExecOutput {
            success: true,
            status_text: "exit code: 0".to_owned(),
            stdout: serde_json::to_vec(value).expect("serialize fixture"),
            stderr: Vec::new(),
        })
    }

    fn check_fixture(
        channel: &str,
        mode: &str,
        current: &str,
        latest: &str,
        available: bool,
        signed: bool,
    ) -> Value {
        json!({
            "checkedAtUtc": "2026-12-26T04:55:00Z",
            "channel": channel,
            "platform": "win-x64",
            "mode": mode,
            "installed": true,
            "currentVersion": current,
            "latestVersion": latest,
            "available": available,
            "reason": if available { "update-available" } else { "up-to-date" },
            "signed": signed,
            "package": {
                "kind": "full",
                "asset": "MyPowerTools-win-x64.zip",
                "sha256": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                "size": 1024
            }
        })
    }

    fn valid_apply_args() -> Value {
        json!({
            "confirmed": true,
            "consent": {
                "currentVersion": "1.0.0",
                "latestVersion": "1.2.0",
                "installerName": "MyPowerTools-win-x64.zip",
                "closure": {
                    "title": "需要关闭以下正在运行的程序",
                    "intro": "以下程序正在使用需要更新的文件。",
                    "footnote": "升级后将自动重新启动。",
                    "targets": [
                        { "id": "shell", "displayName": "MyPowerTools" }
                    ]
                }
            }
        })
    }

    fn create_flat_fixture(dir: &Path, is_windows: bool) -> (PathBuf, UpdaterLayout) {
        let install = dir.join("MyPowerTools");
        fs::create_dir_all(&install).expect("create install dir");
        let exe = install.join(if is_windows {
            "MyPowerTools.exe"
        } else {
            "MyPowerTools"
        });
        let updater = install.join(updater_file_name(is_windows));
        fs::write(&exe, b"app").expect("write exe");
        fs::write(&updater, b"updater").expect("write updater");
        (
            exe,
            UpdaterLayout {
                updater_path: updater,
                install_root: install,
            },
        )
    }

    fn create_mac_bundle(bundle: &Path) {
        fs::create_dir_all(bundle.join("Contents").join("MacOS")).expect("create macos dir");
        fs::write(bundle.join("Contents").join("Info.plist"), b"<plist/>").expect("write plist");
    }

    fn block_on<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("build runtime")
            .block_on(future)
    }

    fn os_strs(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    #[test]
    fn builds_exact_check_and_apply_argv_with_optional_channel_and_unsigned() {
        let root = Path::new("/opt/MyPowerTools.app");
        assert_eq!(
            build_check_argv(root, None, false),
            os_strs(&["check", "--json", "--install-root", "/opt/MyPowerTools.app"])
        );
        assert_eq!(
            build_check_argv(root, Some("nightly"), false),
            os_strs(&[
                "check",
                "--json",
                "--install-root",
                "/opt/MyPowerTools.app",
                "--channel",
                "nightly",
            ])
        );
        assert_eq!(
            build_check_argv(root, Some("local"), true),
            os_strs(&[
                "check",
                "--json",
                "--install-root",
                "/opt/MyPowerTools.app",
                "--channel",
                "local",
                "--allow-unsigned",
            ])
        );
        assert_eq!(
            build_apply_argv(root, None, false),
            os_strs(&[
                "apply",
                "--json",
                "--install-root",
                "/opt/MyPowerTools.app",
                "--no-ui",
                "--yes",
            ])
        );
        assert_eq!(
            build_apply_argv(root, Some("stable"), false),
            os_strs(&[
                "apply",
                "--json",
                "--install-root",
                "/opt/MyPowerTools.app",
                "--channel",
                "stable",
                "--no-ui",
                "--yes",
            ])
        );
        assert_eq!(
            build_apply_argv(root, Some("local"), true),
            os_strs(&[
                "apply",
                "--json",
                "--install-root",
                "/opt/MyPowerTools.app",
                "--channel",
                "local",
                "--allow-unsigned",
                "--no-ui",
                "--yes",
            ])
        );

        let all = build_apply_argv(root, Some("stable"), false);
        for forbidden in [
            "--force",
            "--allow-unsigned",
            "--feed",
            "--feed-url",
            "--download-base-url",
            "--public-key-hex",
            "--public-key-path",
            "--exclude-pid",
            "--ui",
        ] {
            assert!(!all.iter().any(|arg| arg == forbidden));
        }
    }

    #[test]
    fn rejects_unknown_commands_missing_consent_and_smuggled_fields() {
        for bad_cmd in [
            "",
            "ota.install",
            "ota.uninstall",
            "ota.recover",
            "web.open",
            "cmd.exe",
            "ota.check --force",
        ] {
            assert!(parse_request(bad_cmd, &json!({})).is_err(), "{bad_cmd}");
        }

        // Explicit local channel and allowUnsigned opt-in are accepted.
        assert_eq!(
            parse_request("ota.check", &json!({ "channel": "LOCAL", "allowUnsigned": true }))
                .expect("local unsigned check"),
            UpdateRequest::Check {
                channel: Some("local".to_owned()),
                allow_unsigned: true,
            }
        );
        let mut local_apply = valid_apply_args();
        local_apply["channel"] = json!("local");
        local_apply["allowUnsigned"] = json!(true);
        assert!(parse_request("ota.apply", &local_apply).is_ok());

        // Current unpatched crates/system payload (`{}`) must never authorize apply.
        assert!(parse_request("ota.apply", &json!({})).is_err());

        for bad_args in [
            json!(null),
            json!([]),
            json!({ "confirmed": false, "consent": valid_apply_args()["consent"] }),
            json!({ "confirmed": "true", "consent": valid_apply_args()["consent"] }),
            json!({ "confirmed": true }),
            json!({ "confirmed": true, "consent": {} }),
            json!({
                "confirmed": true,
                "consent": { "currentVersion": "1.0.0" }
            }),
            json!({
                "confirmed": true,
                "consent": { "latestVersion": "1.2.0" }
            }),
            json!({
                "confirmed": true,
                "consent": { "currentVersion": "v1.0.0", "latestVersion": "1.2.0" }
            }),
            json!({
                "confirmed": true,
                "consent": { "currentVersion": "1.0", "latestVersion": "1.2.0" }
            }),
            json!({
                "confirmed": true,
                "consent": { "currentVersion": "1.0.0", "latestVersion": "1.2.0-beta" }
            }),
            json!({
                "confirmed": true,
                "channel": "-stable",
                "consent": { "currentVersion": "1.0.0", "latestVersion": "1.2.0" }
            }),
            json!({
                "confirmed": true,
                "executable": "/bin/sh",
                "consent": { "currentVersion": "1.0.0", "latestVersion": "1.2.0" }
            }),
            json!({
                "confirmed": true,
                "feed": "https://evil.example/channel.json",
                "consent": { "currentVersion": "1.0.0", "latestVersion": "1.2.0" }
            }),
            json!({
                "confirmed": true,
                "force": true,
                "consent": { "currentVersion": "1.0.0", "latestVersion": "1.2.0" }
            }),
            json!({
                "confirmed": true,
                "allowUnsigned": "true",
                "consent": { "currentVersion": "1.0.0", "latestVersion": "1.2.0" }
            }),
            json!({
                "confirmed": true,
                "installRoot": "/tmp/other",
                "consent": { "currentVersion": "1.0.0", "latestVersion": "1.2.0" }
            }),
            json!({
                "confirmed": true,
                "consent": {
                    "currentVersion": "1.0.0",
                    "latestVersion": "1.2.0",
                    "closure": {}
                }
            }),
            json!({
                "confirmed": true,
                "consent": {
                    "currentVersion": "1.0.0",
                    "latestVersion": "1.2.0",
                    "closure": { "targets": [], "explicitEmpty": false }
                }
            }),
            json!({
                "confirmed": true,
                "consent": {
                    "currentVersion": "1.0.0",
                    "latestVersion": "1.2.0",
                    "closure": {
                        "targets": [{ "id": "shell", "displayName": "MyPowerTools" }],
                        "explicitEmpty": true
                    }
                }
            }),
            json!({
                "confirmed": true,
                "consent": {
                    "currentVersion": "1.0.0",
                    "latestVersion": "1.2.0",
                    "closure": {
                        "targets": [
                            { "id": "shell", "displayName": "MyPowerTools" },
                            { "id": "SHELL", "displayName": "Duplicate" }
                        ]
                    }
                }
            }),
            json!({
                "confirmed": true,
                "consent": {
                    "currentVersion": "1.0.0",
                    "latestVersion": "1.2.0",
                    "closure": {
                        "targets": [{ "id": "shell", "displayName": "Bad\nName" }]
                    }
                }
            }),
        ] {
            assert!(
                parse_request("ota.apply", &bad_args).is_err(),
                "expected rejection for {bad_args}"
            );
        }

        for bad_check in [
            json!([]),
            json!("stable"),
            json!({ "channel": "stable;id" }),
            json!({ "channel": "a".repeat(33) }),
            json!({ "executable": "C:/Windows/System32/cmd.exe" }),
            json!({ "feedUrl": "file:///tmp/channel.json" }),
            json!({ "allowUnsigned": "yes" }),
        ] {
            assert!(
                parse_request("ota.check", &bad_check).is_err(),
                "expected rejection for {bad_check}"
            );
        }
    }

    #[test]
    fn resolves_macos_outer_bundle_and_flat_and_pinned_windows_layouts() {
        let temp = tempfile::tempdir().expect("tempdir");

        // Nested helper bundle resolves to the outermost container bundle and prefers
        // container's mpt-updater over any copy inside the helper bundle.
        let container = temp.path().join("Applications").join("MyPowerTools.app");
        let helper = container
            .join("Contents")
            .join("MacOS")
            .join("Helpers")
            .join("MyPowerTools Shell.app");
        create_mac_bundle(&container);
        create_mac_bundle(&helper);
        let container_updater = container.join("Contents").join("MacOS").join("mpt-updater");
        let helper_updater = helper.join("Contents").join("MacOS").join("mpt-updater");
        let helper_exe = helper.join("Contents").join("MacOS").join("MyPowerTools");
        fs::write(&container_updater, b"outer").expect("write outer updater");
        fs::write(&helper_updater, b"inner").expect("write inner updater");
        fs::write(&helper_exe, b"exe").expect("write helper exe");

        let resolved = resolve_updater_layout(&helper_exe, true, false).expect("nested bundle");
        assert_eq!(resolved.install_root, container);
        assert_eq!(resolved.updater_path, container_updater);

        // Flat .app bundle layout with nested Shell/ directory still points to container root.
        let shell_dir = container.join("Contents").join("MacOS").join("Shell");
        fs::create_dir_all(&shell_dir).expect("create shell dir");
        let flat_exe = shell_dir.join("MyPowerTools");
        fs::write(&flat_exe, b"exe").expect("write flat exe");
        let resolved_flat = resolve_updater_layout(&flat_exe, true, false).expect("flat bundle");
        assert_eq!(resolved_flat.install_root, container);
        assert_eq!(resolved_flat.updater_path, container_updater);

        // Lookalike `.app` without Contents/Info.plist and non-ASCII names are safe.
        let lookalike = temp.path().join("notes.app").join("应用ab");
        fs::create_dir_all(&lookalike).expect("create lookalike");
        let lookalike_exe = lookalike.join("MyPowerTools");
        let lookalike_updater = lookalike.join("mpt-updater");
        fs::write(&lookalike_exe, b"exe").expect("write exe");
        fs::write(&lookalike_updater, b"updater").expect("write updater");
        let resolved_lookalike =
            resolve_updater_layout(&lookalike_exe, true, false).expect("lookalike");
        assert_eq!(resolved_lookalike.install_root, lookalike);
        assert_eq!(resolved_lookalike.updater_path, lookalike_updater);

        // Windows version-pinned layout resolves install_root above app-<version>,
        // while rejecting leading-slash or traversal pointers.
        let win_root = temp.path().join("Programs").join("MyPowerTools");
        let app_dir = win_root.join("app-1.2.3");
        fs::create_dir_all(&app_dir).expect("create app dir");
        fs::write(
            win_root.join(ACTIVE_VERSION_POINTER_FILE),
            r#"{"appSubdir":"/app-1.2.3","version":"1.2.3"}"#,
        )
        .expect("write bad pointer");
        let win_exe = app_dir.join("MyPowerTools.exe");
        let win_updater = app_dir.join("mpt-updater.exe");
        fs::write(&win_exe, b"exe").expect("write win exe");
        fs::write(&win_updater, b"updater").expect("write win updater");
        let resolved_bad_pointer =
            resolve_updater_layout(&win_exe, false, true).expect("bad pointer stays local");
        assert_eq!(resolved_bad_pointer.install_root, app_dir);
        assert_eq!(resolved_bad_pointer.updater_path, win_updater);

        fs::write(
            win_root.join(ACTIVE_VERSION_POINTER_FILE),
            r#"{"appSubdir":"app-1.2.3","version":"1.2.3"}"#,
        )
        .expect("write pointer");
        let resolved_win = resolve_updater_layout(&win_exe, false, true).expect("pinned win");
        assert_eq!(resolved_win.install_root, win_root);
        assert_eq!(resolved_win.updater_path, win_updater);

        // Missing sibling updater fails closed without PATH fallback.
        let empty = temp.path().join("missing-updater");
        fs::create_dir_all(&empty).expect("create empty");
        let lone_exe = empty.join("MyPowerTools.exe");
        fs::write(&lone_exe, b"exe").expect("write lone exe");
        assert!(resolve_updater_layout(&lone_exe, false, true).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinked_updater_and_macos_bundle() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().expect("tempdir");
        let target_dir = temp.path().join("outside");
        fs::create_dir_all(&target_dir).expect("create outside");
        let fake_updater = target_dir.join("mpt-updater");
        fs::write(&fake_updater, b"evil").expect("write fake updater");

        let install = temp.path().join("install");
        fs::create_dir_all(&install).expect("create install");
        let exe = install.join("MyPowerTools");
        fs::write(&exe, b"exe").expect("write exe");
        symlink(&fake_updater, install.join("mpt-updater")).expect("symlink updater");
        assert!(resolve_updater_layout(&exe, false, false).is_err());

        let real_bundle = temp.path().join("Real.app");
        create_mac_bundle(&real_bundle);
        let linked_bundle = temp.path().join("Linked.app");
        symlink(&real_bundle, &linked_bundle).expect("symlink bundle");
        let linked_exe = linked_bundle
            .join("Contents")
            .join("MacOS")
            .join("MyPowerTools");
        assert!(resolve_updater_layout(&linked_exe, true, false).is_err());
    }

    #[test]
    fn run_request_bridges_exact_argv_and_gates_apply_on_matching_consent() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (_, layout) = create_flat_fixture(temp.path(), cfg!(windows));
        let root_str = layout.install_root.as_os_str().to_os_string();

        // 1) ota.check emits exact argv and returns parsed JSON.
        let check_exec = ScriptedExecutor::new(vec![ok_json(&check_fixture(
            "stable",
            "installed",
            "1.0.0",
            "1.2.0",
            true,
            true,
        ))]);
        let check_req = parse_request("ota.check", &json!({})).expect("check request");
        let check_res = block_on(run_request(check_req, &layout, &check_exec)).expect("check ok");
        assert_eq!(check_res["latestVersion"], "1.2.0");
        assert_eq!(check_exec.calls().len(), 1);
        assert_eq!(
            check_exec.calls()[0].1,
            vec![
                OsString::from("check"),
                OsString::from("--json"),
                OsString::from("--install-root"),
                root_str.clone(),
            ]
        );

        // 2) ota.apply rejects mismatched target version after check without invoking apply.
        let mismatch_exec = ScriptedExecutor::new(vec![ok_json(&check_fixture(
            "stable",
            "installed",
            "1.0.0",
            "1.3.0",
            true,
            true,
        ))]);
        let mismatch_req =
            parse_request("ota.apply", &valid_apply_args()).expect("valid apply syntax");
        assert!(block_on(run_request(mismatch_req, &layout, &mismatch_exec)).is_err());
        assert_eq!(mismatch_exec.calls().len(), 1);

        // 3) ota.apply rejects unavailable or unsigned check results by default,
        //    and allows unsigned feeds when allowUnsigned: true is explicitly requested.
        for (available, signed) in [(false, true), (true, false)] {
            let blocked_exec = ScriptedExecutor::new(vec![ok_json(&check_fixture(
                "stable",
                "installed",
                "1.0.0",
                "1.2.0",
                available,
                signed,
            ))]);
            let req = parse_request("ota.apply", &valid_apply_args()).expect("apply syntax");
            assert!(block_on(run_request(req, &layout, &blocked_exec)).is_err());
            assert_eq!(blocked_exec.calls().len(), 1);
        }

        let unsigned_ok_exec = ScriptedExecutor::new(vec![
            ok_json(&check_fixture(
                "local",
                "installed",
                "1.0.0",
                "1.2.0",
                true,
                false,
            )),
            ok_json(&json!({
                "success": true,
                "channel": "local",
                "fromVersion": "1.0.0",
                "toVersion": "1.2.0"
            })),
        ]);
        let mut unsigned_args = valid_apply_args();
        unsigned_args["channel"] = json!("local");
        unsigned_args["allowUnsigned"] = json!(true);
        let unsigned_req =
            parse_request("ota.apply", &unsigned_args).expect("unsigned local apply syntax");
        let unsigned_res =
            block_on(run_request(unsigned_req, &layout, &unsigned_ok_exec)).expect("unsigned ok");
        assert_eq!(unsigned_res["channel"], "local");
        assert_eq!(unsigned_ok_exec.calls().len(), 2);
        assert!(
            unsigned_ok_exec.calls()[0]
                .1
                .contains(&OsString::from("--allow-unsigned"))
        );
        assert!(
            unsigned_ok_exec.calls()[1]
                .1
                .contains(&OsString::from("--allow-unsigned"))
        );

        // 4) ota.apply enforces dev-overlay acknowledgement both ways.
        let overlay_exec = ScriptedExecutor::new(vec![ok_json(&check_fixture(
            "stable",
            "dev-overlay",
            "1.0.0",
            "1.2.0",
            true,
            true,
        ))]);
        let no_overlay_req = parse_request("ota.apply", &valid_apply_args()).expect("apply syntax");
        assert!(block_on(run_request(no_overlay_req, &layout, &overlay_exec)).is_err());
        assert_eq!(overlay_exec.calls().len(), 1);

        let overlay_ok_exec = ScriptedExecutor::new(vec![
            ok_json(&check_fixture(
                "stable",
                "dev-overlay",
                "1.0.0",
                "1.2.0",
                true,
                true,
            )),
            ok_json(&json!({
                "success": true,
                "channel": "stable",
                "fromVersion": "1.0.0",
                "toVersion": "1.2.0"
            })),
        ]);
        let mut overlay_args = valid_apply_args();
        overlay_args["consent"]["overlayVersion"] = json!("dev-abc123");
        let overlay_ok_req = parse_request("ota.apply", &overlay_args).expect("overlay syntax");
        assert!(block_on(run_request(overlay_ok_req, &layout, &overlay_ok_exec)).is_ok());
        assert_eq!(overlay_ok_exec.calls().len(), 2);

        let non_overlay_exec = ScriptedExecutor::new(vec![ok_json(&check_fixture(
            "stable",
            "installed",
            "1.0.0",
            "1.2.0",
            true,
            true,
        ))]);
        let unexpected_overlay_req =
            parse_request("ota.apply", &overlay_args).expect("overlay syntax");
        assert!(
            block_on(run_request(
                unexpected_overlay_req,
                &layout,
                &non_overlay_exec
            ))
            .is_err()
        );
        assert_eq!(non_overlay_exec.calls().len(), 1);

        // 5) ota.apply rejects mismatched installerName against package.asset.
        let asset_mismatch_exec = ScriptedExecutor::new(vec![ok_json(&check_fixture(
            "stable",
            "installed",
            "1.0.0",
            "1.2.0",
            true,
            true,
        ))]);
        let mut wrong_asset_args = valid_apply_args();
        wrong_asset_args["consent"]["installerName"] = json!("OtherPackage.zip");
        let wrong_asset_req =
            parse_request("ota.apply", &wrong_asset_args).expect("asset mismatch syntax");
        assert!(block_on(run_request(wrong_asset_req, &layout, &asset_mismatch_exec)).is_err());
        assert_eq!(asset_mismatch_exec.calls().len(), 1);

        // 6) ota.apply with matching explicit consent invokes check then exact apply argv.
        let ok_exec = ScriptedExecutor::new(vec![
            ok_json(&check_fixture(
                "nightly",
                "installed",
                "1.0.0",
                "1.2.0",
                true,
                true,
            )),
            ok_json(&json!({
                "success": true,
                "channel": "nightly",
                "fromVersion": "1.0.0",
                "toVersion": "1.2.0"
            })),
        ]);
        let mut apply_args = valid_apply_args();
        apply_args["channel"] = json!("nightly");
        let apply_req = parse_request("ota.apply", &apply_args).expect("apply syntax");
        let apply_res = block_on(run_request(apply_req, &layout, &ok_exec)).expect("apply ok");
        assert_eq!(apply_res["toVersion"], "1.2.0");
        let calls = ok_exec.calls();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].0, layout.updater_path);
        assert_eq!(
            calls[0].1,
            vec![
                OsString::from("check"),
                OsString::from("--json"),
                OsString::from("--install-root"),
                root_str.clone(),
                OsString::from("--channel"),
                OsString::from("nightly"),
            ]
        );
        assert_eq!(
            calls[1].1,
            vec![
                OsString::from("apply"),
                OsString::from("--json"),
                OsString::from("--install-root"),
                root_str,
                OsString::from("--channel"),
                OsString::from("nightly"),
                OsString::from("--no-ui"),
                OsString::from("--yes"),
            ]
        );

        // 7) ota.apply fails if updater reports success: false even on exit code 0.
        let fail_body_exec = ScriptedExecutor::new(vec![
            ok_json(&check_fixture(
                "stable",
                "installed",
                "1.0.0",
                "1.2.0",
                true,
                true,
            )),
            ok_json(&json!({
                "success": false,
                "error": "health check failed"
            })),
        ]);
        let req = parse_request("ota.apply", &valid_apply_args()).expect("apply syntax");
        let err = block_on(run_request(req, &layout, &fail_body_exec)).expect_err("must fail");
        assert!(err.to_string().contains("health check failed"));

        // 8) ota.apply fails if updater exits non-zero and surfaces JSON error detail.
        let nonzero_exec = ScriptedExecutor::new(vec![
            ok_json(&check_fixture(
                "stable",
                "installed",
                "1.0.0",
                "1.2.0",
                true,
                true,
            )),
            Ok(ExecOutput {
                success: false,
                status_text: "exit code: 1".to_owned(),
                stdout: br#"{"success":false,"error":"signature check failed"}"#.to_vec(),
                stderr: Vec::new(),
            }),
        ]);
        let req = parse_request("ota.apply", &valid_apply_args()).expect("apply syntax");
        let err = block_on(run_request(req, &layout, &nonzero_exec)).expect_err("must fail");
        assert!(err.to_string().contains("signature check failed"));
    }

    #[test]
    fn command_builder_anchors_program_pipes_and_cwd() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (_, layout) = create_flat_fixture(temp.path(), cfg!(windows));
        let work_dir = temp.path().join("work");
        fs::create_dir_all(&work_dir).expect("create work dir");

        let argv = build_check_argv(&layout.install_root, Some("stable"), false);
        let cmd = build_command(&layout, &argv, &work_dir, cfg!(windows)).expect("build cmd");
        assert_eq!(cmd.get_program(), layout.updater_path.as_os_str());
        assert_eq!(
            cmd.get_args().map(OsStr::to_os_string).collect::<Vec<_>>(),
            argv
        );
        assert_eq!(cmd.get_current_dir(), Some(work_dir.as_path()));

        // Arbitrary executable path is rejected even if passed via UpdaterLayout.
        let bad_layout = UpdaterLayout {
            updater_path: layout
                .install_root
                .join(if cfg!(windows) { "cmd.exe" } else { "sh" }),
            install_root: layout.install_root.clone(),
        };
        assert!(build_command(&bad_layout, &argv, &work_dir, cfg!(windows)).is_err());

        // Unexpected subcommand is rejected at command build time.
        assert!(
            build_command(
                &layout,
                &os_strs(&["uninstall", "--remove-data"]),
                &work_dir,
                cfg!(windows)
            )
            .is_err()
        );
        assert_eq!(CREATE_NO_WINDOW, 0x0800_0000);
    }

    #[test]
    fn extract_failure_detail_handles_json_error_and_utf8_stderr() {
        assert_eq!(
            extract_failure_detail(r#"{"success":false,"error":"签名无效"}"#.as_bytes(), b""),
            "签名无效"
        );
        assert_eq!(
            extract_failure_detail(b"", b"progress line\n  fatal: bad feed \n\n"),
            "fatal: bad feed"
        );
        let long = "错".repeat(MAX_ERROR_CHARS + 20);
        assert_eq!(
            truncate_chars(&long, MAX_ERROR_CHARS).chars().count(),
            MAX_ERROR_CHARS
        );
    }

    #[test]
    fn native_upgrade_keeps_channel_and_owner_binding() {
        let temp = tempfile::tempdir().expect("tempdir");
        let work_dir = temp.path().join("work");
        fs::create_dir_all(&work_dir).expect("create work dir");

        // Flat official native install keeps updater bound to install_root and blocks
        // mismatched --install-root, outside updater paths, and unsafe flags.
        let (flat_exe, flat_layout) = create_flat_fixture(temp.path(), true);
        let resolved_flat = resolve_updater_layout(&flat_exe, false, true).expect("flat layout");
        assert_eq!(resolved_flat, flat_layout);
        let flat_argv = build_check_argv(&flat_layout.install_root, Some("stable"), false);
        let cmd = build_command(&flat_layout, &flat_argv, &work_dir, true).expect("flat cmd");
        assert_eq!(cmd.get_program(), flat_layout.updater_path.as_os_str());
        assert_eq!(CREATE_NO_WINDOW, 0x0800_0000);

        let other_root = temp.path().join("other");
        fs::create_dir_all(&other_root).expect("create other root");
        let wrong_root_argv = build_check_argv(&other_root, Some("stable"), false);
        assert!(build_command(&flat_layout, &wrong_root_argv, &work_dir, true).is_err());

        let escaped_updater = other_root.join("mpt-updater.exe");
        fs::write(&escaped_updater, b"outside").expect("write outside updater");
        let escaped_layout = UpdaterLayout {
            updater_path: escaped_updater,
            install_root: flat_layout.install_root.clone(),
        };
        assert!(build_command(&escaped_layout, &flat_argv, &work_dir, true).is_err());

        let mut forced_argv = build_apply_argv(&flat_layout.install_root, Some("stable"), false);
        forced_argv.push(OsString::from("--force"));
        assert!(build_command(&flat_layout, &forced_argv, &work_dir, true).is_err());
        let local_argv = build_apply_argv(&flat_layout.install_root, Some("local"), true);
        assert!(build_command(&flat_layout, &local_argv, &work_dir, true).is_ok());

        // Version-pinned install rejects mismatched version pointers and accepts a
        // BOM-prefixed active-version.json with PascalCase/snake_case keys.
        let pinned_root = temp.path().join("pinned").join("MyPowerTools");
        let app_dir = pinned_root.join("app-1.2.0");
        fs::create_dir_all(&app_dir).expect("create app dir");
        let pinned_exe = app_dir.join("MyPowerTools.exe");
        let pinned_updater = app_dir.join("mpt-updater.exe");
        fs::write(&pinned_exe, b"exe").expect("write pinned exe");
        fs::write(&pinned_updater, b"updater").expect("write pinned updater");
        let pointer = pinned_root.join(ACTIVE_VERSION_POINTER_FILE);

        fs::write(&pointer, r#"{"appSubdir":"app-1.2.0","version":"1.2.1"}"#)
            .expect("write mismatched pointer");
        assert_eq!(
            resolve_updater_layout(&pinned_exe, false, true)
                .expect("mismatched pointer stays local")
                .install_root,
            app_dir
        );

        fs::write(
            &pointer,
            b"\xEF\xBB\xBF{\"AppSubdir\":\"app-1.2.0\",\"Version\":\"1.2.0\"}",
        )
        .expect("write bom pointer");
        let pinned_layout =
            resolve_updater_layout(&pinned_exe, false, true).expect("pinned layout");
        assert_eq!(pinned_layout.install_root, pinned_root);
        assert_eq!(pinned_layout.updater_path, pinned_updater);
        let pinned_root_os = pinned_root.as_os_str().to_os_string();

        // Explicit signed apply with known key casing variants and missing legacy `mode`
        // succeeds and pins apply to the verified channel from check.
        let legacy_check = json!({
            "Channel": "nightly",
            "current_version": "1.2.0",
            "LatestVersion": "1.3.0",
            "Available": true,
            "Signed": true,
            "Reason": "update-available",
            "Package": {
                "kind": "full",
                "Asset": "MyPowerTools-win-x64.zip"
            }
        });
        let legacy_apply = json!({
            "Success": true,
            "channel": "nightly",
            "fromVersion": "1.2.0",
            "toVersion": "1.3.0"
        });
        let alias_args = json!({
            "confirmed": true,
            "consent": {
                "current_version": "1.2.0",
                "LatestVersion": "1.3.0",
                "installer_name": "MyPowerTools-win-x64.zip",
                "Closure": {
                    "Title": "需要关闭以下正在运行的程序",
                    "Targets": [{ "Id": "shell", "DisplayName": "MyPowerTools" }]
                }
            }
        });
        let exec = ScriptedExecutor::new(vec![ok_json(&legacy_check), ok_json(&legacy_apply)]);
        let req = parse_request("ota.apply", &alias_args).expect("alias consent syntax");
        let res = block_on(run_request(req, &pinned_layout, &exec)).expect("apply succeeds");
        assert_eq!(res["Success"], true);
        let calls = exec.calls();
        assert_eq!(calls.len(), 2);
        assert_eq!(
            calls[0].1,
            vec![
                OsString::from("check"),
                OsString::from("--json"),
                OsString::from("--install-root"),
                pinned_root_os.clone(),
            ]
        );
        assert_eq!(
            calls[1].1,
            vec![
                OsString::from("apply"),
                OsString::from("--json"),
                OsString::from("--install-root"),
                pinned_root_os.clone(),
                OsString::from("--channel"),
                OsString::from("nightly"),
                OsString::from("--no-ui"),
                OsString::from("--yes"),
            ]
        );

        // Missing `mode` still requires dev-overlay acknowledgement when the marker exists.
        let overlay_root = temp.path().join("overlay").join("MyPowerTools");
        let overlay_app = overlay_root.join("app-1.2.0");
        fs::create_dir_all(&overlay_app).expect("create overlay app");
        fs::write(
            overlay_root.join(ACTIVE_VERSION_POINTER_FILE),
            r#"{"appSubdir":"app-1.2.0","version":"1.2.0"}"#,
        )
        .expect("write overlay pointer");
        let overlay_exe = overlay_app.join("MyPowerTools.exe");
        let overlay_updater = overlay_app.join("mpt-updater.exe");
        fs::write(&overlay_exe, b"exe").expect("write overlay exe");
        fs::write(&overlay_updater, b"updater").expect("write overlay updater");
        fs::write(overlay_app.join(DEV_OVERLAY_MARKER), b"{}").expect("write overlay marker");
        let overlay_layout =
            resolve_updater_layout(&overlay_exe, false, true).expect("overlay layout");

        let blocked_overlay_exec = ScriptedExecutor::new(vec![ok_json(&legacy_check)]);
        let req = parse_request("ota.apply", &alias_args).expect("alias syntax");
        assert!(block_on(run_request(req, &overlay_layout, &blocked_overlay_exec)).is_err());
        assert_eq!(blocked_overlay_exec.calls().len(), 1);

        let mut overlay_consent_args = alias_args.clone();
        overlay_consent_args["consent"]["OverlayVersion"] = json!("dev-123");
        let ok_overlay_exec =
            ScriptedExecutor::new(vec![ok_json(&legacy_check), ok_json(&legacy_apply)]);
        let req = parse_request("ota.apply", &overlay_consent_args).expect("overlay alias syntax");
        assert!(block_on(run_request(req, &overlay_layout, &ok_overlay_exec)).is_ok());
        assert_eq!(ok_overlay_exec.calls().len(), 2);

        // Local channel returned by check is accepted and pinned on apply.
        let local_check_exec = ScriptedExecutor::new(vec![
            ok_json(&check_fixture(
                "local",
                "installed",
                "1.2.0",
                "1.3.0",
                true,
                true,
            )),
            ok_json(&json!({
                "success": true,
                "channel": "local",
                "fromVersion": "1.2.0",
                "toVersion": "1.3.0"
            })),
        ]);
        let req = parse_request("ota.apply", &alias_args).expect("alias syntax");
        assert!(block_on(run_request(req, &pinned_layout, &local_check_exec)).is_ok());
        assert_eq!(local_check_exec.calls().len(), 2);

        // Same-version reinstall runs only when the engine marks the signed check available.
        let same_ver_args = json!({
            "confirmed": true,
            "consent": {
                "currentVersion": "1.2.0",
                "latestVersion": "1.2.0",
                "installerName": "MyPowerTools-win-x64.zip"
            }
        });
        let up_to_date_exec = ScriptedExecutor::new(vec![ok_json(&check_fixture(
            "stable",
            "installed",
            "1.2.0",
            "1.2.0",
            false,
            true,
        ))]);
        let req = parse_request("ota.apply", &same_ver_args).expect("same ver syntax");
        assert!(block_on(run_request(req, &pinned_layout, &up_to_date_exec)).is_err());
        assert_eq!(up_to_date_exec.calls().len(), 1);

        let unsigned_same_ver_exec = ScriptedExecutor::new(vec![ok_json(&json!({
            "channel": "stable",
            "mode": "installed",
            "currentVersion": "1.2.0",
            "latestVersion": "1.2.0",
            "available": true,
            "reason": "not-installed",
            "signed": false,
            "package": { "kind": "full", "asset": "MyPowerTools-win-x64.zip" }
        }))]);
        let req = parse_request("ota.apply", &same_ver_args).expect("same ver syntax");
        assert!(block_on(run_request(req, &pinned_layout, &unsigned_same_ver_exec)).is_err());
        assert_eq!(unsigned_same_ver_exec.calls().len(), 1);

        let allowed_reinstall_exec = ScriptedExecutor::new(vec![
            ok_json(&json!({
                "channel": "stable",
                "mode": "installed",
                "currentVersion": "1.2.0",
                "latestVersion": "1.2.0",
                "available": true,
                "reason": "not-installed",
                "signed": true,
                "package": { "kind": "full", "asset": "MyPowerTools-win-x64.zip" }
            })),
            ok_json(&json!({ "success": true, "toVersion": "1.2.0" })),
        ]);
        let req = parse_request("ota.apply", &same_ver_args).expect("same ver syntax");
        assert!(block_on(run_request(req, &pinned_layout, &allowed_reinstall_exec)).is_ok());
        assert_eq!(
            allowed_reinstall_exec.calls()[1].1,
            vec![
                OsString::from("apply"),
                OsString::from("--json"),
                OsString::from("--install-root"),
                pinned_root_os,
                OsString::from("--channel"),
                OsString::from("stable"),
                OsString::from("--no-ui"),
                OsString::from("--yes"),
            ]
        );

        // Duplicate conflicting alias keys fail closed in consent, check, and apply payloads.
        assert!(
            parse_request(
                "ota.apply",
                &json!({
                    "confirmed": true,
                    "consent": {
                        "currentVersion": "1.2.0",
                        "current_version": "1.1.0",
                        "latestVersion": "1.3.0"
                    }
                })
            )
            .is_err()
        );
        assert!(
            parse_check_report(
                &json!({
                    "channel": "stable",
                    "mode": "installed",
                    "currentVersion": "1.2.0",
                    "latestVersion": "1.3.0",
                    "latest_version": "1.4.0",
                    "available": true,
                    "signed": true
                }),
                false
            )
            .is_err()
        );
        assert!(
            parse_apply_output(ExecOutput {
                success: true,
                status_text: "exit code: 0".to_owned(),
                stdout: br#"{"success":true,"Success":false}"#.to_vec(),
                stderr: Vec::new(),
            })
            .is_err()
        );
    }

    #[test]
    fn apply_runs_verified_detached_updater_from_private_copy() {
        struct ChunkedReader<'a> {
            data: &'a [u8],
            chunk: usize,
        }

        impl Read for ChunkedReader<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let n = buf.len().min(self.chunk).min(self.data.len());
                buf[..n].copy_from_slice(&self.data[..n]);
                self.data = &self.data[n..];
                Ok(n)
            }
        }

        fn count_staged_dirs(root: &Path) -> usize {
            fs::read_dir(root)
                .expect("read temp root")
                .filter_map(Result::ok)
                .filter(|entry| {
                    entry
                        .file_name()
                        .to_str()
                        .is_some_and(|name| name.starts_with(STAGED_APPLY_DIR_PREFIX))
                })
                .count()
        }

        let temp = tempfile::tempdir().expect("tempdir");
        let temp_root = temp.path().join("user-temp");
        fs::create_dir_all(&temp_root).expect("create temp root");
        let (_, layout) = create_flat_fixture(temp.path(), true);
        let payload = b"MZ-fake-updater-payload-0123456789";
        fs::write(&layout.updater_path, payload).expect("write updater payload");

        let check_argv = build_check_argv(&layout.install_root, Some("stable"), false);
        let apply_argv = build_apply_argv(&layout.install_root, Some("stable"), false);

        // Windows apply detaches on drop; check and non-Windows keep kill_on_drop(true).
        assert!(!kill_on_drop_for_exec(&apply_argv, true));
        assert!(kill_on_drop_for_exec(&check_argv, true));
        assert!(kill_on_drop_for_exec(&apply_argv, false));
        assert!(kill_on_drop_for_exec(&check_argv, false));
        assert_eq!(CREATE_NO_WINDOW, 0x0800_0000);

        // Invalid subcommand, unsafe flags, and mismatched root fail before staging any dir.
        assert!(prepare_windows_apply_command(&layout, &check_argv, &temp_root).is_err());
        let mut forced_argv = apply_argv.clone();
        forced_argv.push(OsString::from("--force"));
        assert!(prepare_windows_apply_command(&layout, &forced_argv, &temp_root).is_err());
        let other_root = temp.path().join("other-root");
        fs::create_dir_all(&other_root).expect("create other root");
        let wrong_root_argv = build_apply_argv(&other_root, Some("stable"), false);
        assert!(prepare_windows_apply_command(&layout, &wrong_root_argv, &temp_root).is_err());
        let inside_temp = layout.install_root.join("nested-temp");
        fs::create_dir_all(&inside_temp).expect("create inside temp");
        assert!(prepare_windows_apply_command(&layout, &apply_argv, &inside_temp).is_err());
        assert!(prepare_windows_apply_command(&layout, &apply_argv, &layout.install_root).is_err());
        assert_eq!(count_staged_dirs(&temp_root), 0);
        assert_eq!(count_staged_dirs(&inside_temp), 0);
        assert_eq!(count_staged_dirs(&layout.install_root), 0);

        // Valid apply stages an exact byte copy in a fresh private temp dir outside install_root.
        let (cmd1, mut staged1) =
            prepare_windows_apply_command(&layout, &apply_argv, &temp_root).expect("stage first");
        let staged_path1 = staged1.executable_path().to_path_buf();
        let staged_dir1 = staged_path1.parent().expect("staged parent").to_path_buf();
        assert!(staged_path1.is_absolute());
        assert!(has_expected_updater_name(&staged_path1, true));
        assert!(staged_dir1.starts_with(&temp_root));
        assert!(!staged_dir1.starts_with(&layout.install_root));
        assert_ne!(staged_path1, layout.updater_path);
        assert_eq!(fs::read(&staged_path1).expect("read copy"), payload);
        assert_eq!(cmd1.get_program(), staged_path1.as_os_str());
        assert_eq!(
            cmd1.get_args().map(OsStr::to_os_string).collect::<Vec<_>>(),
            apply_argv
        );
        assert_eq!(cmd1.get_current_dir(), Some(temp_root.as_path()));

        // A second invocation receives a distinct unique private directory.
        let (_, staged2) =
            prepare_windows_apply_command(&layout, &apply_argv, &temp_root).expect("stage second");
        let staged_path2 = staged2.executable_path().to_path_buf();
        let staged_dir2 = staged_path2.parent().expect("staged parent").to_path_buf();
        assert_ne!(staged_dir1, staged_dir2);
        assert_eq!(count_staged_dirs(&temp_root), 2);

        // Dropping an unspawned staged copy cleans up both file and directory.
        drop(staged2);
        assert!(!staged_path2.exists());
        assert!(!staged_dir2.exists());
        assert_eq!(count_staged_dirs(&temp_root), 1);

        // Explicit cleanup after completion removes staged artifacts while keeping source intact.
        staged1.cleanup();
        assert!(!staged_path1.exists());
        assert!(!staged_dir1.exists());
        assert_eq!(count_staged_dirs(&temp_root), 0);
        assert_eq!(
            fs::read(&layout.updater_path).expect("source kept"),
            payload
        );

        // Dropping after mark_spawned preserves the private copy for a detached running child.
        let (_, mut spawned) =
            prepare_windows_apply_command(&layout, &apply_argv, &temp_root).expect("stage spawned");
        let spawned_path = spawned.executable_path().to_path_buf();
        let spawned_dir = spawned_path.parent().expect("spawned parent").to_path_buf();
        spawned.release_read_lock();
        spawned.mark_spawned();
        drop(spawned);
        assert!(spawned_path.is_file());
        assert!(spawned_dir.is_dir());
        let _ = fs::remove_file(&spawned_path);
        let _ = fs::remove_dir(&spawned_dir);

        // Even when temp_root is an ancestor of install_root, staged copy stays outside install_root.
        let (_, mut ancestor_staged) =
            prepare_windows_apply_command(&layout, &apply_argv, temp.path())
                .expect("ancestor temp root");
        let ancestor_dir = ancestor_staged
            .executable_path()
            .parent()
            .expect("ancestor staged dir")
            .to_path_buf();
        assert!(!ancestor_dir.starts_with(&layout.install_root));
        assert!(!layout.install_root.starts_with(&ancestor_dir));
        ancestor_staged.cleanup();
        assert!(!ancestor_dir.exists());

        // create_new refuses to overwrite an existing file.
        let existing = temp_root.join("existing.exe");
        fs::write(&existing, b"keep-me").expect("write existing");
        assert!(create_staged_file_new(&existing).is_err());
        assert_eq!(fs::read(&existing).expect("read existing"), b"keep-me");

        // Bounded copy and byte-by-byte verification catch truncation, growth, limits, and tampering.
        let mut empty_out = Vec::new();
        assert!(
            copy_bounded(
                &mut ChunkedReader {
                    data: b"",
                    chunk: 4
                },
                &mut empty_out,
                0,
                16
            )
            .is_err()
        );
        let mut short_out = Vec::new();
        assert!(
            copy_bounded(
                &mut ChunkedReader {
                    data: b"abc",
                    chunk: 2,
                },
                &mut short_out,
                4,
                16
            )
            .is_err()
        );
        let mut grown_out = Vec::new();
        assert!(
            copy_bounded(
                &mut ChunkedReader {
                    data: b"abcde",
                    chunk: 2,
                },
                &mut grown_out,
                4,
                16
            )
            .is_err()
        );
        let mut over_out = Vec::new();
        assert!(
            copy_bounded(
                &mut ChunkedReader {
                    data: b"abcde",
                    chunk: 2,
                },
                &mut over_out,
                4,
                4
            )
            .is_err()
        );
        assert!(
            verify_exact_bytes_bounded(
                &mut ChunkedReader {
                    data: b"abcdef",
                    chunk: 2,
                },
                &mut ChunkedReader {
                    data: b"abcdef",
                    chunk: 5,
                },
                6,
                6,
            )
            .is_ok()
        );
        assert!(
            verify_exact_bytes_bounded(
                &mut ChunkedReader {
                    data: b"abcdef",
                    chunk: 2,
                },
                &mut ChunkedReader {
                    data: b"abcdeg",
                    chunk: 5,
                },
                6,
                6,
            )
            .is_err()
        );
        assert!(
            verify_exact_bytes_bounded(
                &mut ChunkedReader {
                    data: b"abcdefg",
                    chunk: 2,
                },
                &mut ChunkedReader {
                    data: b"abcdefg",
                    chunk: 5,
                },
                6,
                6,
            )
            .is_err()
        );

        // Empty updater binary is rejected without leaving staged temp dirs.
        fs::write(&layout.updater_path, b"").expect("write empty updater");
        assert!(prepare_windows_apply_command(&layout, &apply_argv, &temp_root).is_err());
        assert_eq!(count_staged_dirs(&temp_root), 0);

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            fs::write(&layout.updater_path, payload).expect("restore updater payload");
            let linked_temp = temp.path().join("linked-temp");
            symlink(&temp_root, &linked_temp).expect("symlink temp root");
            assert!(prepare_windows_apply_command(&layout, &apply_argv, &linked_temp).is_err());

            let real_sub = temp.path().join("real-sub");
            fs::create_dir_all(&real_sub).expect("create real sub");
            let real_sub_updater = real_sub.join("mpt-updater.exe");
            fs::write(&real_sub_updater, payload).expect("write real sub updater");
            let linked_sub = layout.install_root.join("app-1.2.3");
            symlink(&real_sub, &linked_sub).expect("symlink intermediate dir");
            let linked_layout = UpdaterLayout {
                updater_path: linked_sub.join("mpt-updater.exe"),
                install_root: layout.install_root.clone(),
            };
            let linked_argv = build_apply_argv(&linked_layout.install_root, Some("stable"), false);
            assert!(
                prepare_windows_apply_command(&linked_layout, &linked_argv, &temp_root).is_err()
            );
            assert_eq!(count_staged_dirs(&temp_root), 0);
        }
    }
}
