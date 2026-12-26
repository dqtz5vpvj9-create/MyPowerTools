//! Safe CPUI caller bridge from `ota.check` / `ota.apply` to the colocated
//! `mpt-updater` Rust CLI.
//!
//! Security and layout invariants:
//! - Only `ota.check` and `ota.apply` are accepted; arbitrary executables,
//!   paths, feeds, keys, `--force`, `--allow-unsigned`, and `--exclude-pid`
//!   arguments are never accepted or forwarded.
//! - Only a regular, non-symlink colocated `mpt-updater` binary (or
//!   `<bundle>.app/Contents/MacOS/mpt-updater` inside a macOS bundle) is run.
//! - On macOS, nested helper bundles resolve back to the outermost `.app`
//!   container so bundle layout and signing remain intact.
//! - On Windows, child processes always launch with `CREATE_NO_WINDOW`.
//! - `ota.apply` requires explicit user confirmation (`confirmed: true`) and a
//!   `consent` object matching the `mpt-system` consent schema, then re-runs
//!   `check` and verifies version, channel, signed status, dev-overlay notice,
//!   and installer asset identity match before passing `--no-ui --yes`.

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Map, Value};
use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

const UPDATER_BINARY_STEM: &str = "mpt-updater";
const ACTIVE_VERSION_POINTER_FILE: &str = "active-version.json";
const VERSION_PINNED_SUBDIR_PREFIX: &str = "app-";
#[cfg(any(windows, test))]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const CHECK_TIMEOUT: Duration = Duration::from_secs(120);
const APPLY_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const MAX_OUTPUT_BYTES: usize = 4 * 1024 * 1024;
const MAX_ERROR_CHARS: usize = 512;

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
    },
    Apply {
        channel: Option<String>,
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
        let std_cmd = build_command(layout, argv, &std::env::temp_dir(), cfg!(windows))?;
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
    match request {
        UpdateRequest::Check { channel } => {
            let argv = build_check_argv(&layout.install_root, channel.as_deref());
            let output = executor.exec(layout, &argv, CHECK_TIMEOUT).await?;
            let (value, _) = parse_check_output(output)?;
            Ok(value)
        }
        UpdateRequest::Apply { channel, consent } => {
            let check_argv = build_check_argv(&layout.install_root, channel.as_deref());
            let check_output = executor.exec(layout, &check_argv, CHECK_TIMEOUT).await?;
            let (_, check_report) = parse_check_output(check_output)?;
            verify_consent_matches_check(&consent, channel.as_deref(), &check_report)?;

            let apply_argv = build_apply_argv(&layout.install_root, channel.as_deref());
            let apply_output = executor.exec(layout, &apply_argv, APPLY_TIMEOUT).await?;
            parse_apply_output(apply_output)
        }
    }
}

fn parse_request(command: &str, args: &Value) -> Result<UpdateRequest> {
    match command {
        "ota.check" => Ok(UpdateRequest::Check {
            channel: parse_check_args(args)?,
        }),
        "ota.apply" => {
            let (channel, consent) = parse_apply_args(args)?;
            Ok(UpdateRequest::Apply { channel, consent })
        }
        _ => bail!("不支持的更新操作"),
    }
}

fn parse_check_args(args: &Value) -> Result<Option<String>> {
    match args {
        Value::Null => Ok(None),
        Value::Object(obj) => {
            ensure_allowed_keys(obj, &["channel"], "ota.check")?;
            parse_optional_channel(obj.get("channel"))
        }
        _ => bail!("ota.check 参数必须是 JSON 对象或 null"),
    }
}

fn parse_apply_args(args: &Value) -> Result<(Option<String>, ConsentExpectation)> {
    let obj = args
        .as_object()
        .context("缺少用户明确确认，ota.apply 参数必须是 JSON 对象")?;
    ensure_allowed_keys(obj, &["confirmed", "consent", "channel"], "ota.apply")?;
    ensure!(
        obj.get("confirmed").and_then(Value::as_bool) == Some(true),
        "缺少用户明确确认，已拒绝应用更新"
    );
    let channel = parse_optional_channel(obj.get("channel"))?;
    let consent_val = obj
        .get("consent")
        .context("缺少与系统确认框匹配的更新同意信息，已拒绝应用更新")?;
    let consent = parse_consent(consent_val)?;
    Ok((channel, consent))
}

fn parse_consent(value: &Value) -> Result<ConsentExpectation> {
    let obj = value
        .as_object()
        .context("更新同意信息必须是 JSON 对象")?;
    ensure_allowed_keys(
        obj,
        &[
            "currentVersion",
            "latestVersion",
            "overlayVersion",
            "installerName",
            "closure",
        ],
        "ota.apply.consent",
    )?;

    let current_version = parse_required_version(obj.get("currentVersion"), "currentVersion")?;
    let latest_version = parse_required_version(obj.get("latestVersion"), "latestVersion")?;
    let overlay_version = parse_optional_text(obj.get("overlayVersion"), "overlayVersion", 128)?;
    let installer_name = parse_optional_text(obj.get("installerName"), "installerName", 256)?;
    if let Some(closure) = obj.get("closure")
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
    let obj = value
        .as_object()
        .context("closure 信息必须是 JSON 对象")?;
    ensure_allowed_keys(
        obj,
        &["title", "intro", "footnote", "targets", "explicitEmpty"],
        "ota.apply.consent.closure",
    )?;
    let _ = parse_optional_text(obj.get("title"), "closure.title", 256)?;
    let _ = parse_optional_text(obj.get("intro"), "closure.intro", 1024)?;
    let _ = parse_optional_text(obj.get("footnote"), "closure.footnote", 1024)?;

    let targets = obj
        .get("targets")
        .and_then(Value::as_array)
        .context("closure.targets 必须是数组")?;
    let mut seen_ids = BTreeSet::new();
    for item in targets {
        let target = item
            .as_object()
            .context("closure.targets 项必须是 JSON 对象")?;
        ensure_allowed_keys(
            target,
            &["id", "displayName"],
            "ota.apply.consent.closure.targets",
        )?;
        let id = parse_required_text(target.get("id"), "closure.targets[].id", 128)?;
        let _ = parse_required_text(
            target.get("displayName"),
            "closure.targets[].displayName",
            256,
        )?;
        ensure!(
            seen_ids.insert(id.to_ascii_lowercase()),
            "closure.targets 包含重复的目标 ID：{id}"
        );
    }

    if let Some(explicit_empty_val) = obj.get("explicitEmpty")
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
    ensure!(
        !raw.is_empty() && raw.len() <= 32,
        "更新渠道名称无效"
    );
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
    ensure!(
        normalized != "local",
        "不支持通过桌面更新桥接切换到 local 渠道"
    );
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
    ensure!(
        trimmed.chars().count() <= max_chars,
        "{field} 长度超过限制"
    );
    Ok(trimmed.to_owned())
}

fn build_check_argv(install_root: &Path, channel: Option<&str>) -> Vec<OsString> {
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
    argv
}

fn build_apply_argv(install_root: &Path, channel: Option<&str>) -> Vec<OsString> {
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
    argv.push(OsString::from("--no-ui"));
    argv.push(OsString::from("--yes"));
    argv
}

fn parse_check_output(output: ExecOutput) -> Result<(Value, CheckReport)> {
    ensure!(
        output.success,
        "更新器检查失败（退出码 {}）：{}",
        output.status_text,
        extract_failure_detail(&output.stdout, &output.stderr)
    );
    let value = parse_bounded_json(&output.stdout, "更新器没有返回有效的版本信息")?;
    let report = parse_check_report(&value)?;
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
    let obj = value.as_object().context("更新器返回结果必须是 JSON 对象")?;
    ensure!(
        obj.get("success").and_then(Value::as_bool) == Some(true),
        "更新器报告更新失败：{}",
        extract_failure_detail(&output.stdout, &output.stderr)
    );
    Ok(value)
}

fn parse_bounded_json(bytes: &[u8], err_msg: &'static str) -> Result<Value> {
    ensure!(bytes.len() <= MAX_OUTPUT_BYTES, "更新器输出超过大小限制");
    serde_json::from_slice(bytes).context(err_msg)
}

fn parse_check_report(value: &Value) -> Result<CheckReport> {
    let obj = value
        .as_object()
        .context("更新检查结果必须是 JSON 对象")?;
    let channel = parse_required_text(obj.get("channel"), "check.channel", 32)?;
    let mode = parse_required_text(obj.get("mode"), "check.mode", 32)?;
    let current_version = parse_required_version(obj.get("currentVersion"), "check.currentVersion")?;
    let latest_version = parse_required_version(obj.get("latestVersion"), "check.latestVersion")?;
    let available = obj
        .get("available")
        .and_then(Value::as_bool)
        .context("check.available 必须是布尔值")?;
    let signed = obj
        .get("signed")
        .and_then(Value::as_bool)
        .context("check.signed 必须是布尔值")?;
    let reason = obj
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let package_asset = match obj.get("package") {
        None | Some(Value::Null) => None,
        Some(Value::Object(pkg)) => Some(parse_required_text(
            pkg.get("asset"),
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
    check: &CheckReport,
) -> Result<()> {
    ensure!(
        check.available,
        "当前没有可应用的更新（{}），已取消执行",
        if check.reason.is_empty() {
            "unavailable"
        } else {
            &check.reason
        }
    );
    ensure!(check.signed, "更新源未签名，已拒绝应用更新");
    if let Some(ch) = requested_channel {
        ensure!(
            check.channel.eq_ignore_ascii_case(ch),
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
    if check.mode == "dev-overlay" {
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
    Ok(())
}

fn extract_failure_detail(stdout: &[u8], stderr: &[u8]) -> String {
    if stdout.len() <= MAX_OUTPUT_BYTES
        && let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(stdout)
        && let Some(err) = obj
            .get("error")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        return truncate_chars(err, MAX_ERROR_CHARS);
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
        meta.file_type().is_symlink() || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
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
    dir.file_name()
        .and_then(OsStr::to_str)
        .is_some_and(|name| {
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
        ensure!(
            !is_symlink_entry(dir),
            "拒绝在符号链接应用包中执行更新"
        );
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

fn resolve_windows_version_pinned_root(exe_dir: &Path) -> Result<Option<PathBuf>> {
    let Some(leaf) = exe_dir.file_name().and_then(OsStr::to_str) else {
        return Ok(None);
    };
    let Some(ver) = leaf.strip_prefix(VERSION_PINNED_SUBDIR_PREFIX) else {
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
    let Ok(bytes) = fs::read(&pointer) else {
        return Ok(None);
    };
    if bytes.len() > 64 * 1024 {
        return Ok(None);
    }
    let Ok(json) = serde_json::from_slice::<Value>(&bytes) else {
        return Ok(None);
    };
    let Some(app_subdir) = json.get("appSubdir").and_then(Value::as_str) else {
        return Ok(None);
    };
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

fn build_command(
    layout: &UpdaterLayout,
    argv: &[OsString],
    work_dir: &Path,
    is_windows: bool,
) -> Result<Command> {
    ensure!(
        layout.updater_path.is_absolute()
            && has_expected_updater_name(&layout.updater_path, is_windows)
            && !is_symlink_entry(&layout.updater_path)
            && is_regular_non_symlink_file(&layout.updater_path),
        "更新器路径校验失败，拒绝启动"
    );
    ensure!(
        matches!(
            argv.first().and_then(|s| s.to_str()),
            Some("check" | "apply")
        ),
        "拒绝执行非预期的更新器子命令"
    );

    let mut cmd = Command::new(&layout.updater_path);
    cmd.args(argv)
        .current_dir(work_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    Ok(cmd)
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
    fn builds_exact_check_and_apply_argv_without_unsafe_flags() {
        let root = Path::new("/opt/MyPowerTools.app");
        assert_eq!(
            build_check_argv(root, None),
            os_strs(&["check", "--json", "--install-root", "/opt/MyPowerTools.app"])
        );
        assert_eq!(
            build_check_argv(root, Some("nightly")),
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
            build_apply_argv(root, None),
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
            build_apply_argv(root, Some("stable")),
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

        let all = build_apply_argv(root, Some("stable"));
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
                "channel": "local",
                "consent": { "currentVersion": "1.0.0", "latestVersion": "1.2.0" }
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
                "allowUnsigned": true,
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
            json!({ "channel": "local" }),
            json!({ "channel": "LOCAL" }),
            json!({ "channel": "stable;id" }),
            json!({ "channel": "a".repeat(33) }),
            json!({ "executable": "C:/Windows/System32/cmd.exe" }),
            json!({ "feedUrl": "file:///tmp/channel.json" }),
            json!({ "allowUnsigned": true }),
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
            "stable", "installed", "1.0.0", "1.2.0", true, true,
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
            "stable", "installed", "1.0.0", "1.3.0", true, true,
        ))]);
        let mismatch_req =
            parse_request("ota.apply", &valid_apply_args()).expect("valid apply syntax");
        assert!(block_on(run_request(mismatch_req, &layout, &mismatch_exec)).is_err());
        assert_eq!(mismatch_exec.calls().len(), 1);

        // 3) ota.apply rejects unavailable or unsigned check results without invoking apply.
        for (available, signed) in [(false, true), (true, false)] {
            let blocked_exec = ScriptedExecutor::new(vec![ok_json(&check_fixture(
                "stable", "installed", "1.0.0", "1.2.0", available, signed,
            ))]);
            let req = parse_request("ota.apply", &valid_apply_args()).expect("apply syntax");
            assert!(block_on(run_request(req, &layout, &blocked_exec)).is_err());
            assert_eq!(blocked_exec.calls().len(), 1);
        }

        // 4) ota.apply enforces dev-overlay acknowledgement both ways.
        let overlay_exec = ScriptedExecutor::new(vec![ok_json(&check_fixture(
            "stable",
            "dev-overlay",
            "1.0.0",
            "1.2.0",
            true,
            true,
        ))]);
        let no_overlay_req =
            parse_request("ota.apply", &valid_apply_args()).expect("apply syntax");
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
        assert!(block_on(run_request(unexpected_overlay_req, &layout, &non_overlay_exec)).is_err());
        assert_eq!(non_overlay_exec.calls().len(), 1);

        // 5) ota.apply rejects mismatched installerName against package.asset.
        let asset_mismatch_exec = ScriptedExecutor::new(vec![ok_json(&check_fixture(
            "stable", "installed", "1.0.0", "1.2.0", true, true,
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
                "nightly", "installed", "1.0.0", "1.2.0", true, true,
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
                "stable", "installed", "1.0.0", "1.2.0", true, true,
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
                "stable", "installed", "1.0.0", "1.2.0", true, true,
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

        let argv = build_check_argv(&layout.install_root, Some("stable"));
        let cmd = build_command(&layout, &argv, &work_dir, cfg!(windows)).expect("build cmd");
        assert_eq!(cmd.get_program(), layout.updater_path.as_os_str());
        assert_eq!(
            cmd.get_args().map(OsStr::to_os_string).collect::<Vec<_>>(),
            argv
        );
        assert_eq!(cmd.get_current_dir(), Some(work_dir.as_path()));

        // Arbitrary executable path is rejected even if passed via UpdaterLayout.
        let bad_layout = UpdaterLayout {
            updater_path: layout.install_root.join(if cfg!(windows) {
                "cmd.exe"
            } else {
                "sh"
            }),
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
}
