//! macOS bundle layout rules, LaunchAgent plist generation, plist reading/stamping,
//! process selection, rollback helpers, and legacy .NET exclusion validation.

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::constants::{
    ACTIVATION_URL_SCHEME, BUNDLE_IDENTIFIER, BUNDLE_PUBLIC_KEY_REL_PATH,
    FORBIDDEN_LEGACY_ENTITLEMENTS, FORBIDDEN_LEGACY_EXTENSIONS, FORBIDDEN_LEGACY_NAMES,
    INSTALLER_BUNDLE_IDENTIFIER, MIN_MACOS_VERSION, PKG_INFO_CONTENT, PKG_INFO_REL_PATH,
    REMOTE_NOTIFICATIONS_HELPER_BUNDLE_ID, REQUIRED_APP_DIRECTORIES, REQUIRED_APP_EXECUTABLES,
    REQUIRED_INSTALLER_EXECUTABLES, ROLLBACK_FAILED_FILE, RUNNER_HELPER_BUNDLE_ID,
    RUNNER_HOSTED_MARKER, RUNNER_LABEL, SERVICE_MANAGER_HELPER_BUNDLE_ID, SERVICE_MANAGER_LABEL,
    SHELL_HELPER_BUNDLE_ID, WEB_HELPER_BUNDLE_ID,
};
use crate::feed::{is_macos_at_least, is_public_key_hex, is_valid_version};

/// Process whose executable lives strictly inside a target `.app` bundle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleProcess {
    pub pid: u32,
    pub executable_path: String,
}

/// Identity specification for a nested macOS helper bundle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HelperBundleSpec {
    pub bundle_name: &'static str,
    pub bundle_identifier: &'static str,
    pub executable_name: &'static str,
    pub requires_lsui_element: bool,
    pub requires_background_only: bool,
    pub required: bool,
}

/// Helper bundles recognized under `MyPowerTools.app/Contents/MacOS/Helpers/`.
pub const HELPER_BUNDLE_SPECS: [HelperBundleSpec; 5] = [
    HelperBundleSpec {
        bundle_name: "MyPowerTools Runner.app",
        bundle_identifier: RUNNER_HELPER_BUNDLE_ID,
        executable_name: "mpt-core",
        requires_lsui_element: true,
        requires_background_only: false,
        required: true,
    },
    HelperBundleSpec {
        bundle_name: "MyPowerTools Web.app",
        bundle_identifier: WEB_HELPER_BUNDLE_ID,
        executable_name: "mpt-web",
        requires_lsui_element: true,
        requires_background_only: false,
        required: true,
    },
    HelperBundleSpec {
        bundle_name: "MyPowerTools Shell.app",
        bundle_identifier: SHELL_HELPER_BUNDLE_ID,
        executable_name: "MyPowerTools",
        requires_lsui_element: true,
        requires_background_only: false,
        required: false,
    },
    HelperBundleSpec {
        bundle_name: "MyPowerTools ServiceManager.app",
        bundle_identifier: SERVICE_MANAGER_HELPER_BUNDLE_ID,
        executable_name: "mpt-core",
        requires_lsui_element: false,
        requires_background_only: true,
        required: false,
    },
    HelperBundleSpec {
        bundle_name: "MyPowerTools Remote Notifications.app",
        bundle_identifier: REMOTE_NOTIFICATIONS_HELPER_BUNDLE_ID,
        executable_name: "mpt-core",
        requires_lsui_element: true,
        requires_background_only: false,
        required: false,
    },
];

/// Structured inputs for generating a macOS LaunchAgent plist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentPlistSpec {
    pub label: String,
    pub program_arguments: Vec<String>,
    pub working_directory: String,
    pub logs_root: String,
}

/// Result of validating a macOS `.app` bundle layout without signing or executing it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleValidationReport {
    pub valid: bool,
    pub bundle_identifier: Option<String>,
    pub version: Option<String>,
    pub min_os_version: Option<String>,
    pub runner_hosted_services: bool,
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
}

/// Joins macOS path segments with `/` regardless of the host OS running the code/tests.
pub fn mac_path(segments: &[&str]) -> String {
    segments
        .iter()
        .enumerate()
        .map(|(index, segment)| {
            if index == 0 {
                segment.trim_end_matches('/')
            } else {
                segment.trim_matches('/')
            }
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// Returns `true` when `path` is strictly inside `root` on an ordinal `/` directory boundary.
pub fn is_inside(path: Option<&str>, root: &str) -> bool {
    let Some(path) = path else {
        return false;
    };
    let prefix = format!("{}/", root.trim_end_matches('/'));
    path.starts_with(&prefix)
}

/// Validates that user settings (`data_root`) are strictly isolated outside `app_bundle`.
pub fn validate_user_data_isolation(app_bundle: &str, data_root: &str) -> Result<(), String> {
    let app_norm = app_bundle.replace('\\', "/");
    let app_trimmed = app_norm.trim_end_matches('/');
    let data_norm = data_root.replace('\\', "/");
    let data_trimmed = data_norm.trim_end_matches('/');
    if data_trimmed.eq_ignore_ascii_case(app_trimmed)
        || data_trimmed
            .to_ascii_lowercase()
            .starts_with(&format!("{}/", app_trimmed.to_ascii_lowercase()))
    {
        return Err("数据目录不能位于应用包内部。".to_owned());
    }
    Ok(())
}

/// Decision for user opt-in LaunchAgent lifecycle during install or upgrade.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchAgentAction {
    /// Do not create or load a LaunchAgent (default for fresh installs).
    KeepDisabled,
    /// Preserve an existing LaunchAgent owned by the same bundle during upgrade.
    PreserveExisting,
    /// Explicitly opt in to creating/loading `com.mypowertools.runner`.
    Enable,
    /// Explicitly opt out and remove `com.mypowertools.runner`.
    Disable,
}

/// Computes the opt-in LaunchAgent lifecycle action for an install or upgrade.
///
/// Fresh installs never enable `com.mypowertools.runner` automatically; upgrades preserve
/// an existing agent unless the user explicitly opts in or opts out.
pub fn plan_launch_agent_action(
    is_upgrade: bool,
    existing_plist_present: bool,
    opt_in_enable: bool,
    opt_in_disable: bool,
) -> Result<LaunchAgentAction, String> {
    if opt_in_enable && opt_in_disable {
        return Err("不能同时指定启用和禁用 LaunchAgent。".to_owned());
    }
    if opt_in_disable {
        Ok(LaunchAgentAction::Disable)
    } else if opt_in_enable {
        Ok(LaunchAgentAction::Enable)
    } else if is_upgrade && existing_plist_present {
        Ok(LaunchAgentAction::PreserveExisting)
    } else {
        Ok(LaunchAgentAction::KeepDisabled)
    }
}

/// Builds the exact `ProgramArguments` vector accepted by `desktop/apps/core/src/main.rs`.
///
/// `mpt-core` runs colocated at `Contents/MacOS/mpt-core` so `runtime::launch` finds
/// `Contents/MacOS/MyPowerTools` and `mpt-screenshot` finds `Contents/MacOS/mpt-capture`.
/// Legacy `--modules` and `--deploy-root` flags are rejected by `mpt-core`'s clap parser.
pub fn runner_launch_agent_program_arguments(
    target_app: &str,
    data_root: &str,
    headless: bool,
) -> Vec<String> {
    let mut args = vec![
        mac_path(&[target_app, "Contents", "MacOS", "mpt-core"]),
        "--data-root".to_owned(),
        data_root.to_owned(),
    ];
    if headless {
        args.push("--headless".to_owned());
    }
    args
}

/// Builds LaunchAgent `ProgramArguments` for `mpt-core`.
///
/// Rejects `com.mypowertools.servicemanager` because Rust `mpt-core` hosts both
/// HostControl and ServiceManager services in a single process (`ServiceUnits/runner-hosted`).
pub fn launch_agent_program_arguments(
    label: &str,
    target_app: &str,
    data_root: &str,
) -> Result<Vec<String>, String> {
    match label {
        RUNNER_LABEL => Ok(runner_launch_agent_program_arguments(
            target_app, data_root, false,
        )),
        SERVICE_MANAGER_LABEL => Err(
            "mpt-core hosts ServiceManager directly (ServiceUnits/runner-hosted); do not install a new com.mypowertools.servicemanager LaunchAgent."
                .to_owned(),
        ),
        other => Err(format!("Unknown MyPowerTools LaunchAgent label: {other}")),
    }
}

/// Builds a LaunchAgent XML plist matching the legacy installer formatting byte-for-byte.
pub fn build_launch_agent_plist(spec: &AgentPlistSpec) -> String {
    let arguments: String = spec
        .program_arguments
        .iter()
        .map(|arg| format!("<string>{}</string>", xml_escape(arg)))
        .collect();
    let stdout_path = mac_path(&[&spec.logs_root, &format!("{}.log", spec.label)]);
    let stderr_path = mac_path(&[&spec.logs_root, &format!("{}.error.log", spec.label)]);
    [
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>".to_owned(),
        "<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">".to_owned(),
        "<plist version=\"1.0\">".to_owned(),
        "<dict>".to_owned(),
        format!("  <key>Label</key><string>{}</string>", xml_escape(&spec.label)),
        format!("  <key>ProgramArguments</key><array>{arguments}</array>"),
        format!(
            "  <key>WorkingDirectory</key><string>{}</string>",
            xml_escape(&spec.working_directory)
        ),
        "  <key>RunAtLoad</key><true/>".to_owned(),
        "  <key>KeepAlive</key><true/>".to_owned(),
        "  <key>ProcessType</key><string>Background</string>".to_owned(),
        format!(
            "  <key>StandardOutPath</key><string>{}</string>",
            xml_escape(&stdout_path)
        ),
        format!(
            "  <key>StandardErrorPath</key><string>{}</string>",
            xml_escape(&stderr_path)
        ),
        "</dict>".to_owned(),
        "</plist>".to_owned(),
    ]
    .join("\n")
}

/// Selects processes whose `ps -ww -u <uid> -o pid=,comm=` executable path starts inside
/// `bundle_path`, excluding launchd (`pid <= 1`) and `excluded_pids`.
pub fn select_bundle_processes(
    ps_output: &str,
    bundle_path: &str,
    excluded_pids: &[u32],
) -> Vec<BundleProcess> {
    let prefix = format!("{}/", bundle_path.trim_end_matches('/'));
    let mut seen: BTreeMap<u32, BundleProcess> = BTreeMap::new();
    for raw_line in ps_output.lines() {
        let trimmed = raw_line.trim_start();
        let Some(split_at) = trimmed.find(|c: char| c.is_whitespace()) else {
            continue;
        };
        let pid_text = &trimmed[..split_at];
        let Ok(pid) = pid_text.parse::<u32>() else {
            continue;
        };
        let executable = trimmed[split_at..].trim_start().trim_end();
        if pid <= 1
            || excluded_pids.contains(&pid)
            || !executable.starts_with(&prefix)
        {
            continue;
        }
        seen.insert(
            pid,
            BundleProcess {
                pid,
                executable_path: executable.to_owned(),
            },
        );
    }
    seen.into_values().collect()
}

/// Extracts the program path from `launchctl print gui/<uid>/<label>` output.
pub fn parse_launchctl_program(output: &str) -> Option<String> {
    let lines: Vec<&str> = output.lines().map(str::trim).collect();
    for line in &lines {
        if let Some(rest) = line.strip_prefix("program = ") {
            let value = rest.trim();
            if !value.is_empty() {
                return Some(value.to_owned());
            }
        }
    }
    for (index, line) in lines.iter().enumerate() {
        if line.starts_with("arguments = {")
            && let Some(next) = lines.get(index + 1)
            && !next.is_empty()
            && *next != "}"
        {
            return Some((*next).to_owned());
        }
    }
    None
}

/// Reads a top-level `<string>` value for `key` from an XML property list.
pub fn read_plist_string(plist_xml: &str, key: &str) -> Option<String> {
    let needle = format!("<key>{key}</key>");
    let start = plist_xml.find(&needle)?;
    let after_key = plist_xml[start + needle.len()..].trim_start();
    let rest = after_key.strip_prefix("<string>")?;
    let end = rest.find("</string>")?;
    Some(xml_unescape(rest[..end].trim()))
}

/// Reads a top-level boolean `<true/>` / `<false/>` value for `key` from an XML property list.
pub fn read_plist_bool(plist_xml: &str, key: &str) -> Option<bool> {
    let needle = format!("<key>{key}</key>");
    let start = plist_xml.find(&needle)?;
    let after_key = plist_xml[start + needle.len()..].trim_start();
    if after_key.starts_with("<true/>") {
        Some(true)
    } else if after_key.starts_with("<false/>") {
        Some(false)
    } else {
        None
    }
}

/// Reads all `<string>` entries nested under `ProgramArguments` inside an XML plist.
pub fn read_plist_program_arguments(plist_xml: &str) -> Vec<String> {
    read_plist_string_array(plist_xml, "ProgramArguments")
}

/// Validates that a LaunchAgent plist's executable (`ProgramArguments.0`) resides strictly
/// inside `target_app`.
pub fn validate_launch_agent_plist_ownership(
    plist_xml: &str,
    target_app: &str,
) -> Result<(), String> {
    let args = read_plist_program_arguments(plist_xml);
    let Some(program) = args.first().map(String::as_str) else {
        return Err("LaunchAgent plist 缺少 ProgramArguments.0。".to_owned());
    };
    if !is_inside(Some(program), target_app) {
        return Err(format!(
            "LaunchAgent 属于另一个安装位置（{program}），拒绝覆盖或移除。"
        ));
    }
    Ok(())
}

/// Reads all `<string>` entries nested under `CFBundleURLSchemes` inside an XML plist.
pub fn read_plist_url_schemes(plist_xml: &str) -> Vec<String> {
    read_plist_string_array(plist_xml, "CFBundleURLSchemes")
}

/// Checks that a hardened-runtime entitlements plist contains no legacy .NET relaxations.
pub fn validate_plist_no_legacy_entitlements(entitlements_xml: &str) -> Vec<String> {
    let uncommented = strip_xml_comments(entitlements_xml);
    FORBIDDEN_LEGACY_ENTITLEMENTS
        .iter()
        .filter(|key| read_plist_bool(&uncommented, key) == Some(true))
        .map(|key| format!("检测到禁止的旧版 .NET entitlement：{key}"))
        .collect()
}

fn read_plist_string_array(plist_xml: &str, key: &str) -> Vec<String> {
    let needle = format!("<key>{key}</key>");
    let Some(start) = plist_xml.find(&needle) else {
        return Vec::new();
    };
    let rest = &plist_xml[start + needle.len()..];
    let Some(arr_start) = rest.find("<array>") else {
        return Vec::new();
    };
    let inner = &rest[arr_start + "<array>".len()..];
    let Some(arr_end) = inner.find("</array>") else {
        return Vec::new();
    };
    let mut cursor = &inner[..arr_end];
    let mut items = Vec::new();
    while let Some(s_start) = cursor.find("<string>") {
        let after = &cursor[s_start + "<string>".len()..];
        let Some(s_end) = after.find("</string>") else {
            break;
        };
        items.push(xml_unescape(after[..s_end].trim()));
        cursor = &after[s_end + "</string>".len()..];
    }
    items
}

/// Stamps `CFBundleShortVersionString` and `CFBundleVersion` inside an XML Info.plist.
pub fn stamp_plist_version(plist_xml: &str, version: &str) -> Result<String, String> {
    if !is_valid_version(version) {
        return Err(format!("无效的版本号：{version}"));
    }
    let mut output = plist_xml.to_owned();
    for key in ["CFBundleShortVersionString", "CFBundleVersion"] {
        output = replace_plist_string(&output, key, version)
            .ok_or_else(|| format!("Info.plist 缺少键：{key}"))?;
    }
    Ok(output)
}

/// Generates the timestamped sibling backup bundle name used for atomic swaps and rollback.
pub fn build_backup_bundle_name(bundle_stem: &str, timestamp: &str, id: &str) -> String {
    format!("{bundle_stem}.backup.{timestamp}.{id}.app")
}

/// Generates the `ROLLBACK-FAILED.txt` diagnostic payload preserving recovery paths.
pub fn build_rollback_failed_marker(
    timestamp_rfc3339: &str,
    install_error: &str,
    rollback_error: &str,
    backup_app: &str,
    staged_app: &str,
    target_app: &str,
) -> String {
    format!(
        "macOS install/update failed at {timestamp_rfc3339}.\n\
         error={install_error}\n\
         rollback={rollback_error}\n\
         recovery: backup={backup_app}; staged={staged_app}; target={target_app}\n\
         marker={ROLLBACK_FAILED_FILE}\n"
    )
}

/// Validates a staged or installed `MyPowerTools.app` directory without running macOS tools.
pub fn validate_bundle_layout(
    app_bundle: &Path,
    expected_version: Option<&str>,
) -> BundleValidationReport {
    let mut errors = Vec::new();
    let mut warnings = Vec::new();
    let info_plist = app_bundle.join("Contents").join("Info.plist");
    let mut bundle_identifier = None;
    let mut version = None;
    let mut min_os_version = None;

    match std::fs::read_to_string(&info_plist) {
        Ok(xml) => {
            bundle_identifier = read_plist_string(&xml, "CFBundleIdentifier");
            if bundle_identifier.as_deref() != Some(BUNDLE_IDENTIFIER) {
                errors.push(format!(
                    "CFBundleIdentifier 应为 {BUNDLE_IDENTIFIER}，实际为 {:?}",
                    bundle_identifier
                ));
            }
            if read_plist_string(&xml, "CFBundleExecutable").as_deref() != Some("MyPowerTools") {
                errors.push("主应用 CFBundleExecutable 必须为 MyPowerTools。".to_owned());
            }
            version = read_plist_string(&xml, "CFBundleShortVersionString");
            match version.as_deref() {
                Some(ver) if is_valid_version(ver) => {
                    if let Some(expected) = expected_version
                        && ver != expected
                    {
                        errors.push(format!(
                            "安装包版本 {ver} 与更新源声明的 {expected} 不一致。"
                        ));
                    }
                }
                _ => errors.push(format!("主应用 CFBundleShortVersionString 无效：{version:?}")),
            }
            min_os_version = read_plist_string(&xml, "LSMinimumSystemVersion");
            if !min_os_version
                .as_deref()
                .is_some_and(|v| is_macos_at_least(v, 13))
            {
                errors.push(format!(
                    "主应用 LSMinimumSystemVersion 必须 >= {MIN_MACOS_VERSION}，实际为 {min_os_version:?}"
                ));
            }
            if read_plist_bool(&xml, "LSUIElement") != Some(true) {
                errors.push("主应用必须保留 LSUIElement=true（菜单栏优先，无 Dock 图标）。".to_owned());
            }
            let schemes = read_plist_url_schemes(&xml);
            if !schemes.iter().any(|s| s == ACTIVATION_URL_SCHEME) {
                errors.push(format!(
                    "主应用 Info.plist 必须声明 URL scheme '{ACTIVATION_URL_SCHEME}'。"
                ));
            }
        }
        Err(_) => errors.push("应用包缺少 Contents/Info.plist。".to_owned()),
    }

    validate_pkg_info(app_bundle, "主应用包", &mut errors);
    validate_public_key_file(
        &app_bundle.join(BUNDLE_PUBLIC_KEY_REL_PATH),
        &mut errors,
        &mut warnings,
    );

    for relative in REQUIRED_APP_EXECUTABLES {
        let full = app_bundle.join(relative);
        if !full.is_file() {
            errors.push(format!("应用包缺少必需的可执行文件：{relative}"));
        } else {
            check_executable_bit(&full, relative, &mut errors);
        }
    }
    for relative in REQUIRED_APP_DIRECTORIES {
        if !app_bundle.join(relative).is_dir() {
            errors.push(format!("应用包缺少必需的目录：{relative}"));
        }
    }

    let helpers_root = app_bundle.join("Contents").join("MacOS").join("Helpers");
    for spec in HELPER_BUNDLE_SPECS {
        let helper_app = helpers_root.join(spec.bundle_name);
        if !helper_app.is_dir() {
            if spec.required {
                errors.push(format!(
                    "缺少必需的 helper 应用包：Contents/MacOS/Helpers/{}",
                    spec.bundle_name
                ));
            }
            continue;
        }
        validate_helper_bundle(&helper_app, &spec, &mut errors);
    }

    scan_forbidden_legacy_artifacts(app_bundle, &mut errors);
    scan_escaping_symlinks(app_bundle, &mut errors);

    let runner_hosted_services = app_bundle
        .join("Contents")
        .join("MacOS")
        .join(RUNNER_HOSTED_MARKER)
        .is_file();
    if !runner_hosted_services {
        warnings.push(format!(
            "未检测到 Contents/MacOS/{RUNNER_HOSTED_MARKER}；若由 mpt-core 托管服务，请保留该标记。"
        ));
    }

    BundleValidationReport {
        valid: errors.is_empty(),
        bundle_identifier,
        version,
        min_os_version,
        runner_hosted_services,
        errors,
        warnings,
    }
}

/// Validates a standalone `MyPowerTools Installer.app` bundle layout.
pub fn validate_installer_bundle_layout(
    installer_app: &Path,
    expected_version: Option<&str>,
) -> BundleValidationReport {
    let mut errors = Vec::new();
    let mut warnings = Vec::new();
    let info_plist = installer_app.join("Contents").join("Info.plist");
    let mut bundle_identifier = None;
    let mut version = None;
    let mut min_os_version = None;

    match std::fs::read_to_string(&info_plist) {
        Ok(xml) => {
            bundle_identifier = read_plist_string(&xml, "CFBundleIdentifier");
            if bundle_identifier.as_deref() != Some(INSTALLER_BUNDLE_IDENTIFIER) {
                errors.push(format!(
                    "安装器 CFBundleIdentifier 应为 {INSTALLER_BUNDLE_IDENTIFIER}，实际为 {bundle_identifier:?}"
                ));
            }
            if read_plist_string(&xml, "CFBundleExecutable").as_deref() != Some("mpt-installer-mac")
            {
                errors.push("安装器 CFBundleExecutable 必须为 mpt-installer-mac。".to_owned());
            }
            version = read_plist_string(&xml, "CFBundleShortVersionString");
            match version.as_deref() {
                Some(ver) if is_valid_version(ver) => {
                    if let Some(expected) = expected_version
                        && ver != expected
                    {
                        errors.push(format!(
                            "安装器版本 {ver} 与期望版本 {expected} 不一致。"
                        ));
                    }
                }
                _ => errors.push(format!("安装器 CFBundleShortVersionString 无效：{version:?}")),
            }
            min_os_version = read_plist_string(&xml, "LSMinimumSystemVersion");
            if !min_os_version
                .as_deref()
                .is_some_and(|v| is_macos_at_least(v, 13))
            {
                errors.push(format!(
                    "安装器 LSMinimumSystemVersion 必须 >= {MIN_MACOS_VERSION}，实际为 {min_os_version:?}"
                ));
            }
        }
        Err(_) => errors.push("安装器缺少 Contents/Info.plist。".to_owned()),
    }

    validate_pkg_info(installer_app, "安装器", &mut errors);
    validate_public_key_file(
        &installer_app.join(BUNDLE_PUBLIC_KEY_REL_PATH),
        &mut errors,
        &mut warnings,
    );

    for relative in REQUIRED_INSTALLER_EXECUTABLES {
        let full = installer_app.join(relative);
        if !full.is_file() {
            errors.push(format!("安装器缺少必需的可执行文件：{relative}"));
        } else {
            check_executable_bit(&full, relative, &mut errors);
        }
    }

    scan_forbidden_legacy_artifacts(installer_app, &mut errors);
    scan_escaping_symlinks(installer_app, &mut errors);

    BundleValidationReport {
        valid: errors.is_empty(),
        bundle_identifier,
        version,
        min_os_version,
        runner_hosted_services: false,
        errors,
        warnings,
    }
}

fn validate_helper_bundle(helper_app: &Path, spec: &HelperBundleSpec, errors: &mut Vec<String>) {
    let plist_path = helper_app.join("Contents").join("Info.plist");
    let Ok(xml) = std::fs::read_to_string(&plist_path) else {
        errors.push(format!("helper 缺少 Info.plist：{}", spec.bundle_name));
        return;
    };
    let id = read_plist_string(&xml, "CFBundleIdentifier");
    if id.as_deref() != Some(spec.bundle_identifier) {
        errors.push(format!(
            "helper {} 标识应为 {}，实际为 {:?}",
            spec.bundle_name, spec.bundle_identifier, id
        ));
    }
    let exe = read_plist_string(&xml, "CFBundleExecutable");
    if exe.as_deref() != Some(spec.executable_name) {
        errors.push(format!(
            "helper {} CFBundleExecutable 应为 {}，实际为 {:?}",
            spec.bundle_name, spec.executable_name, exe
        ));
    }
    let min_os = read_plist_string(&xml, "LSMinimumSystemVersion");
    if !min_os.as_deref().is_some_and(|v| is_macos_at_least(v, 13)) {
        errors.push(format!(
            "helper {} LSMinimumSystemVersion 必须 >= {MIN_MACOS_VERSION}，实际为 {:?}",
            spec.bundle_name, min_os
        ));
    }
    if spec.requires_lsui_element && read_plist_bool(&xml, "LSUIElement") != Some(true) {
        errors.push(format!(
            "helper {} 必须设置 LSUIElement=true。",
            spec.bundle_name
        ));
    }
    if spec.requires_background_only && read_plist_bool(&xml, "LSBackgroundOnly") != Some(true) {
        errors.push(format!(
            "helper {} 必须设置 LSBackgroundOnly=true。",
            spec.bundle_name
        ));
    }
    let uncommented = strip_xml_comments(&xml);
    if uncommented.contains("<key>CFBundleURLTypes</key>") {
        errors.push(format!(
            "helper {} 不得声明 CFBundleURLTypes（仅外层 MyPowerTools.app 处理 URL 协议）。",
            spec.bundle_name
        ));
    }
    validate_pkg_info(helper_app, &format!("helper {}", spec.bundle_name), errors);
    let exe_path = helper_app
        .join("Contents")
        .join("MacOS")
        .join(spec.executable_name);
    if !exe_path.is_file() {
        errors.push(format!(
            "helper {} 缺少可执行文件：{}",
            spec.bundle_name, spec.executable_name
        ));
    }
}

fn validate_pkg_info(bundle_root: &Path, label: &str, errors: &mut Vec<String>) {
    let path = bundle_root.join(PKG_INFO_REL_PATH);
    match std::fs::read(&path) {
        Ok(bytes) => {
            if bytes != PKG_INFO_CONTENT.as_bytes() {
                errors.push(format!(
                    "{label} {PKG_INFO_REL_PATH} 内容必须为 '{PKG_INFO_CONTENT}'（8 字节无换行）。"
                ));
            }
        }
        Err(_) => errors.push(format!("{label} 缺少 {PKG_INFO_REL_PATH}。")),
    }
}

fn validate_public_key_file(path: &Path, errors: &mut Vec<String>, warnings: &mut Vec<String>) {
    if !path.is_file() {
        warnings.push(format!("未检测到 {BUNDLE_PUBLIC_KEY_REL_PATH}。"));
        return;
    }
    match std::fs::read_to_string(path) {
        Ok(content) => {
            let trimmed = content.trim().trim_start_matches('\u{FEFF}');
            if !is_public_key_hex(trimmed) {
                errors.push(format!(
                    "{BUNDLE_PUBLIC_KEY_REL_PATH} 必须是 64 位十六进制 Ed25519 公钥。"
                ));
            }
        }
        Err(_) => errors.push(format!("无法读取 {BUNDLE_PUBLIC_KEY_REL_PATH}。")),
    }
}

fn scan_escaping_symlinks(root: &Path, errors: &mut Vec<String>) {
    let Ok(canonical_root) = std::fs::canonicalize(root) else {
        return;
    };
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_symlink() {
                let escapes = match std::fs::canonicalize(&path) {
                    Ok(resolved) => resolved != canonical_root && !resolved.starts_with(&canonical_root),
                    Err(_) => true,
                };
                if escapes {
                    errors.push(format!(
                        "应用包包含逃逸或失效的符号链接：{}",
                        path.strip_prefix(root).unwrap_or(&path).display()
                    ));
                }
            } else if file_type.is_dir() {
                stack.push(path);
            }
        }
    }
}

fn scan_forbidden_legacy_artifacts(root: &Path, errors: &mut Vec<String>) {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if FORBIDDEN_LEGACY_NAMES.contains(&name_str) {
                errors.push(format!("检测到禁止的旧版 .NET 运行时/宿主残留：{name_str}"));
            }
            let lower = name_str.to_ascii_lowercase();
            if FORBIDDEN_LEGACY_EXTENSIONS
                .iter()
                .any(|ext| lower.ends_with(ext))
            {
                errors.push(format!("检测到禁止的旧版 .NET 文件：{name_str}"));
            }
            if let Ok(file_type) = entry.file_type()
                && file_type.is_dir()
                && !file_type.is_symlink()
            {
                stack.push(path);
            }
        }
    }
}

#[cfg(unix)]
fn check_executable_bit(path: &Path, relative: &str, errors: &mut Vec<String>) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(meta) = std::fs::metadata(path)
        && meta.permissions().mode() & 0o111 == 0
    {
        errors.push(format!("应用包中的文件不可执行：{relative}"));
    }
}

#[cfg(not(unix))]
fn check_executable_bit(_path: &Path, _relative: &str, _errors: &mut Vec<String>) {}

fn replace_plist_string(xml: &str, key: &str, value: &str) -> Option<String> {
    let needle = format!("<key>{key}</key>");
    let start = xml.find(&needle)?;
    let key_end = start + needle.len();
    let after_key = &xml[key_end..];
    let string_open_rel = after_key.find("<string>")?;
    // Ensure only whitespace sits between <key> and <string>.
    if !after_key[..string_open_rel].trim().is_empty() {
        return None;
    }
    let value_start = key_end + string_open_rel + "<string>".len();
    let value_end_rel = xml[value_start..].find("</string>")?;
    let value_end = value_start + value_end_rel;
    let mut result = String::with_capacity(xml.len() + value.len());
    result.push_str(&xml[..value_start]);
    result.push_str(&xml_escape(value));
    result.push_str(&xml[value_end..]);
    Some(result)
}

fn strip_xml_comments(xml: &str) -> String {
    let mut out = String::with_capacity(xml.len());
    let mut rest = xml;
    while let Some(start) = rest.find("<!--") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 4..];
        if let Some(end) = after.find("-->") {
            rest = &after[end + 3..];
        } else {
            return out;
        }
    }
    out.push_str(rest);
    out
}

fn xml_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

fn xml_unescape(value: &str) -> String {
    value
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempDir(std::path::PathBuf);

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

    fn write_file(path: &Path, content: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create parent");
        }
        std::fs::write(path, content).expect("write file");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(path).unwrap().permissions();
            perms.set_mode(0o755);
            let _ = std::fs::set_permissions(path, perms);
        }
    }

    fn create_valid_app_fixture(root: &Path, version: &str) -> std::path::PathBuf {
        let app = root.join("MyPowerTools.app");
        let main_plist = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>com.mypowertools.desktop</string>
  <key>CFBundleExecutable</key><string>MyPowerTools</string>
  <key>CFBundleShortVersionString</key><string>{version}</string>
  <key>CFBundleVersion</key><string>{version}</string>
  <key>LSMinimumSystemVersion</key><string>13.0</string>
  <key>LSUIElement</key><true/>
  <key>CFBundleURLTypes</key><array><dict>
    <key>CFBundleURLSchemes</key><array><string>mypowertools</string></array>
  </dict></array>
</dict></plist>"#
        );
        write_file(&app.join("Contents/Info.plist"), &main_plist);
        write_file(&app.join(PKG_INFO_REL_PATH), PKG_INFO_CONTENT);
        write_file(&app.join(BUNDLE_PUBLIC_KEY_REL_PATH), "0288efe271c9788b64eca7788fb074da696a08c890fb534ddef549a8648a1b4a");
        for rel in REQUIRED_APP_EXECUTABLES {
            write_file(&app.join(rel), "binary");
        }
        for rel in REQUIRED_APP_DIRECTORIES {
            std::fs::create_dir_all(app.join(rel)).unwrap();
        }
        write_file(
            &app.join("Contents/MacOS").join(RUNNER_HOSTED_MARKER),
            "1",
        );
        let runner_plist = format!(
            r#"<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>com.mypowertools.runner</string>
  <key>CFBundleExecutable</key><string>mpt-core</string>
  <key>CFBundleShortVersionString</key><string>{version}</string>
  <key>LSMinimumSystemVersion</key><string>13.0</string>
  <key>LSUIElement</key><true/>
</dict></plist>"#
        );
        write_file(
            &app.join("Contents/MacOS/Helpers/MyPowerTools Runner.app/Contents/Info.plist"),
            &runner_plist,
        );
        write_file(
            &app.join("Contents/MacOS/Helpers/MyPowerTools Runner.app").join(PKG_INFO_REL_PATH),
            PKG_INFO_CONTENT,
        );
        let web_plist = format!(
            r#"<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>com.mypowertools.web</string>
  <key>CFBundleExecutable</key><string>mpt-web</string>
  <key>CFBundleShortVersionString</key><string>{version}</string>
  <key>LSMinimumSystemVersion</key><string>13.0</string>
  <key>LSUIElement</key><true/>
</dict></plist>"#
        );
        write_file(
            &app.join("Contents/MacOS/Helpers/MyPowerTools Web.app/Contents/Info.plist"),
            &web_plist,
        );
        write_file(
            &app.join("Contents/MacOS/Helpers/MyPowerTools Web.app").join(PKG_INFO_REL_PATH),
            PKG_INFO_CONTENT,
        );
        app
    }

    #[test]
    fn launch_agent_plist_uses_colocated_mpt_core_and_escapes_special_chars() {
        let target = "/Users/me/Applications/MyPowerTools.app";
        let data = "/Users/me/Library/Application Support/MyPowerTools";
        let args = launch_agent_program_arguments(RUNNER_LABEL, target, data).unwrap();
        assert_eq!(
            args,
            vec![
                "/Users/me/Applications/MyPowerTools.app/Contents/MacOS/mpt-core",
                "--data-root",
                data,
            ]
        );
        assert!(launch_agent_program_arguments(SERVICE_MANAGER_LABEL, target, data).is_err());

        let headless_args = runner_launch_agent_program_arguments(target, data, true);
        assert_eq!(headless_args.last().map(String::as_str), Some("--headless"));

        let plist = build_launch_agent_plist(&AgentPlistSpec {
            label: RUNNER_LABEL.to_owned(),
            program_arguments: args,
            working_directory: format!("{target}/Contents/MacOS"),
            logs_root: "/Users/me/Library/Logs/MyPowerTools".to_owned(),
        });
        assert!(plist.contains("<key>Label</key><string>com.mypowertools.runner</string>"));
        assert!(plist.contains(
            "<string>/Users/me/Applications/MyPowerTools.app/Contents/MacOS/mpt-core</string>"
        ));
        assert!(!plist.contains("--modules"));
        assert!(!plist.contains("--deploy-root"));
        assert!(plist.contains("<key>RunAtLoad</key><true/>"));
        assert!(plist.contains("<key>KeepAlive</key><true/>"));
        assert!(plist.contains("<key>ProcessType</key><string>Background</string>"));
        assert!(validate_launch_agent_plist_ownership(&plist, target).is_ok());
        assert!(validate_launch_agent_plist_ownership(&plist, "/Other/MyPowerTools.app").is_err());

        let escaped = build_launch_agent_plist(&AgentPlistSpec {
            label: RUNNER_LABEL.to_owned(),
            program_arguments: vec!["/Users/a&b/<x>/mpt-core".to_owned()],
            working_directory: "/Users/a&b".to_owned(),
            logs_root: "/Users/a&b/Logs".to_owned(),
        });
        assert!(escaped.contains("<string>/Users/a&amp;b/&lt;x&gt;/mpt-core</string>"));
        assert_eq!(
            read_plist_string(&escaped, "WorkingDirectory").as_deref(),
            Some("/Users/a&b")
        );
        assert_eq!(
            read_plist_program_arguments(&escaped),
            vec!["/Users/a&b/<x>/mpt-core"]
        );
    }

    #[test]
    fn launch_agent_policy_is_opt_in_and_preserves_existing_on_upgrade() {
        assert_eq!(
            plan_launch_agent_action(false, false, false, false).unwrap(),
            LaunchAgentAction::KeepDisabled
        );
        assert_eq!(
            plan_launch_agent_action(false, false, true, false).unwrap(),
            LaunchAgentAction::Enable
        );
        assert_eq!(
            plan_launch_agent_action(true, true, false, false).unwrap(),
            LaunchAgentAction::PreserveExisting
        );
        assert_eq!(
            plan_launch_agent_action(true, false, false, false).unwrap(),
            LaunchAgentAction::KeepDisabled
        );
        assert_eq!(
            plan_launch_agent_action(true, true, false, true).unwrap(),
            LaunchAgentAction::Disable
        );
        assert!(plan_launch_agent_action(false, false, true, true).is_err());
    }

    #[test]
    fn rejects_missing_mpt_capture_bad_pkg_info_and_legacy_entitlements() {
        let temp = TempDir::new("mpt-bundle-capture");
        let app = create_valid_app_fixture(&temp.0, "0.3.27");
        std::fs::remove_file(app.join("Contents/MacOS/mpt-capture")).unwrap();
        let missing_capture = validate_bundle_layout(&app, Some("0.3.27"));
        assert!(!missing_capture.valid);
        assert!(missing_capture.errors.iter().any(|e| e.contains("mpt-capture")));
        write_file(&app.join("Contents/MacOS/mpt-capture"), "binary");

        write_file(&app.join(PKG_INFO_REL_PATH), "BAD!");
        let bad_pkg = validate_bundle_layout(&app, Some("0.3.27"));
        assert!(!bad_pkg.valid);
        assert!(bad_pkg.errors.iter().any(|e| e.contains("PkgInfo")));
        write_file(&app.join(PKG_INFO_REL_PATH), PKG_INFO_CONTENT);

        write_file(&app.join(BUNDLE_PUBLIC_KEY_REL_PATH), "not-hex");
        let bad_key = validate_bundle_layout(&app, Some("0.3.27"));
        assert!(!bad_key.valid);
        assert!(bad_key.errors.iter().any(|e| e.contains("Ed25519")));

        let bad_entitlements = r#"<plist><dict><key>com.apple.security.cs.allow-jit</key><true/></dict></plist>"#;
        assert_eq!(validate_plist_no_legacy_entitlements(bad_entitlements).len(), 1);
        assert!(validate_plist_no_legacy_entitlements("<plist><dict/></plist>").is_empty());
    }

    #[test]
    fn selects_only_processes_inside_bundle_and_parses_launchctl() {
        let bundle = "/Users/me/Applications/MyPowerTools.app";
        let ps = [
            "    1 /sbin/launchd",
            "  501 /Users/me/Applications/MyPowerTools.app/Contents/MacOS/MyPowerTools",
            "  502 /Users/me/Applications/MyPowerTools.app/Contents/MacOS/Helpers/MyPowerTools Runner.app/Contents/MacOS/mpt-core",
            "  503 /Users/me/Applications/MyPowerTools.app.old/Contents/MacOS/MyPowerTools",
            "  504 /usr/bin/vim",
            "  777 /Users/me/Applications/MyPowerTools.app/Contents/MacOS/Cli/mpt-updater",
            "  garbage line",
            "  502 /Users/me/Applications/MyPowerTools.app/Contents/MacOS/Helpers/MyPowerTools Runner.app/Contents/MacOS/mpt-core",
        ]
        .join("\n");
        let selected = select_bundle_processes(&ps, &format!("{bundle}/"), &[777]);
        assert_eq!(
            selected.iter().map(|p| p.pid).collect::<Vec<_>>(),
            vec![501, 502]
        );
        assert!(selected[1].executable_path.ends_with("mpt-core"));

        let launchctl_with_program = "gui/501/com.mypowertools.runner = {\n\tprogram = /A/mpt-core\n\targuments = {\n\t\t/ignored\n\t}\n}";
        assert_eq!(
            parse_launchctl_program(launchctl_with_program).as_deref(),
            Some("/A/mpt-core")
        );
        let launchctl_args_only = "gui/501/com.mypowertools.runner = {\n\targuments = {\n\t\t/B/mpt-core\n\t\t--modules\n\t}\n}";
        assert_eq!(
            parse_launchctl_program(launchctl_args_only).as_deref(),
            Some("/B/mpt-core")
        );
        assert_eq!(parse_launchctl_program("Could not find service"), None);
    }

    #[test]
    fn validates_rust_bundle_and_rejects_legacy_dotnet_and_url_schemes_on_helpers() {
        let temp = TempDir::new("mpt-bundle-valid");
        let app = create_valid_app_fixture(&temp.0, "0.3.27");
        let report = validate_bundle_layout(&app, Some("0.3.27"));
        assert!(report.valid, "errors: {:?}", report.errors);
        assert!(report.runner_hosted_services);

        // Inject forbidden legacy .NET DLL and confirm rejection.
        write_file(&app.join("Contents/MacOS/System.Private.CoreLib.dll"), "dll");
        let legacy_report = validate_bundle_layout(&app, Some("0.3.27"));
        assert!(!legacy_report.valid);
        assert!(legacy_report.errors.iter().any(|e| e.contains("System.Private.CoreLib.dll")));
        let _ = std::fs::remove_file(app.join("Contents/MacOS/System.Private.CoreLib.dll"));

        // Inject CFBundleURLTypes onto helper bundle and confirm rejection.
        let bad_web_plist = r#"<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>com.mypowertools.web</string>
  <key>CFBundleExecutable</key><string>mpt-web</string>
  <key>LSMinimumSystemVersion</key><string>13.0</string>
  <key>LSUIElement</key><true/>
  <key>CFBundleURLTypes</key><array/>
</dict></plist>"#;
        write_file(
            &app.join("Contents/MacOS/Helpers/MyPowerTools Web.app/Contents/Info.plist"),
            bad_web_plist,
        );
        let url_report = validate_bundle_layout(&app, Some("0.3.27"));
        assert!(!url_report.valid);
        assert!(url_report.errors.iter().any(|e| e.contains("CFBundleURLTypes")));
    }

    #[test]
    fn stamps_plist_version_and_checks_user_data_isolation() {
        let plist = "<dict>\n  <key>CFBundleShortVersionString</key>\n  <string>0.0.0</string>\n  <key>CFBundleVersion</key><string>0.0.0</string>\n</dict>";
        let stamped = stamp_plist_version(plist, "0.4.2").unwrap();
        assert_eq!(
            read_plist_string(&stamped, "CFBundleShortVersionString").as_deref(),
            Some("0.4.2")
        );
        assert_eq!(
            read_plist_string(&stamped, "CFBundleVersion").as_deref(),
            Some("0.4.2")
        );
        assert!(stamp_plist_version(plist, "bad").is_err());

        assert!(validate_user_data_isolation(
            "/Users/me/Applications/MyPowerTools.app",
            "/Users/me/Library/Application Support/MyPowerTools"
        )
        .is_ok());
        assert!(validate_user_data_isolation(
            "/Users/me/Applications/MyPowerTools.app",
            "/Users/me/Applications/MyPowerTools.app/data"
        )
        .is_err());
        assert!(is_inside(Some("/A/MyPowerTools.app/Contents/x"), "/A/MyPowerTools.app"));
        assert!(!is_inside(Some("/A/MyPowerTools.app.backup/Contents/x"), "/A/MyPowerTools.app"));
    }
}
