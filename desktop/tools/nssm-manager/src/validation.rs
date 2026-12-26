//! Validation and quoting helpers matching legacy `NssmRegistryStore`,
//! `NssmManagerViewModel`, and `NssmServiceApprovalExecutor`.

use crate::models::{
    MAX_ARG_STRING_LEN, MAX_IO_PATH_LEN, MAX_SERVICE_NAME_LEN, NssmExitAction, NssmExitRule,
    NssmHook, NssmServiceConfiguration, PRIORITY_CLASSES,
};
use crate::settings::{is_valid_hook, parse_affinity_mask};

pub const MAX_START_ARGUMENTS: usize = 4_096;
pub const MAX_START_ARGUMENT_LEN: usize = 32_768;
pub const SECRET_PIPE_PREFIX: &str = "mpt-nssm-secret-";
pub const MAX_SECRET_PIPE_LEN: usize = 128;

pub fn validate_service_name(name: &str) -> Result<(), String> {
    if name.trim().is_empty()
        || name.len() > MAX_SERVICE_NAME_LEN
        || name.encode_utf16().count() > MAX_SERVICE_NAME_LEN
        || name == "."
        || name == ".."
        || name.contains(['\\', '/', '\0', ':'])
        || name.chars().any(char::is_control)
    {
        return Err("Service name is invalid.".to_string());
    }
    Ok(())
}

pub fn validate_required_arg(value: &str, name: &str) -> Result<(), String> {
    if value.trim().is_empty()
        || value.len() > MAX_ARG_STRING_LEN
        || value.contains('\0')
        || value.chars().any(char::is_control)
    {
        return Err(format!("{name} is invalid."));
    }
    Ok(())
}

pub fn validate_io_path(name: &str, path: &str) -> Result<(), String> {
    if path.contains('\0') || path.chars().any(char::is_control) {
        return Err(format!("{name} contains invalid control character."));
    }
    let utf16_len = path.encode_utf16().count();
    if utf16_len >= MAX_IO_PATH_LEN {
        return Err(format!("{name} path is too long."));
    }
    Ok(())
}

/// Validates a non-empty absolute executable path without NUL, control characters,
/// or `..` parent traversal segments.
pub fn validate_absolute_executable_path(name: &str, path: &str) -> Result<(), String> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err(format!("{name} is required."));
    }
    if path.contains('\0') || path.chars().any(char::is_control) {
        return Err(format!("{name} contains invalid control character."));
    }
    if path.encode_utf16().count() >= MAX_IO_PATH_LEN {
        return Err(format!("{name} path is too long."));
    }
    if !is_absolute_any_platform(trimmed) {
        return Err(format!("{name} must be an absolute path."));
    }
    if has_parent_dir_segment(trimmed) {
        return Err(format!("{name} must not contain parent traversal segments."));
    }
    Ok(())
}

/// Validates that `path` is an absolute path targeting `nssm-manager.exe` (case-insensitive).
pub fn validate_managed_executable_path(path: &str) -> Result<(), String> {
    validate_absolute_executable_path("executablePath", path)?;
    let trimmed = path.trim();
    let file_name = trimmed
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(trimmed);
    if !file_name.eq_ignore_ascii_case("nssm-manager.exe") {
        return Err("Managed executable path is invalid.".to_string());
    }
    Ok(())
}

/// Validates a service `ImagePath` string against empty, NUL, control characters, and length.
pub fn validate_image_path_arg(path: &str) -> Result<(), String> {
    if path.trim().is_empty()
        || path.contains('\0')
        || path.chars().any(char::is_control)
        || path.encode_utf16().count() >= MAX_IO_PATH_LEN
    {
        return Err("Service ImagePath is invalid.".to_string());
    }
    Ok(())
}

/// Validates the protected DPAPI secret pipe name matching `mpt-broker::nssm`.
pub fn validate_secret_pipe_name(pipe_name: &str) -> Result<(), String> {
    if pipe_name.trim().is_empty()
        || pipe_name.len() > MAX_SECRET_PIPE_LEN
        || !pipe_name.starts_with(SECRET_PIPE_PREFIX)
        || pipe_name.contains(['\\', '/', '\0'])
        || pipe_name.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err("Password pipe name is invalid.".to_string());
    }
    Ok(())
}

/// Validates `startArguments` for `nssm-manager.control` matching `mpt-broker::nssm`.
pub fn validate_start_arguments(args: &[String]) -> Result<(), String> {
    if args.len() > MAX_START_ARGUMENTS
        || args
            .iter()
            .any(|s| s.len() > MAX_START_ARGUMENT_LEN || s.contains('\0'))
    {
        return Err("startArguments is invalid.".to_string());
    }
    Ok(())
}

fn is_absolute_any_platform(path: &str) -> bool {
    let bytes = path.as_bytes();
    let is_win_drive = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/');
    let is_win_unc = path.starts_with(r"\\") && path.len() > 2;
    let is_unix_abs = path.starts_with('/');
    is_win_drive || is_win_unc || is_unix_abs
}

fn has_parent_dir_segment(path: &str) -> bool {
    path.split(['\\', '/']).any(|seg| seg == "..")
}

pub fn validate_priority(priority: &str) -> Result<(), String> {
    if !PRIORITY_CLASSES
        .iter()
        .any(|candidate| candidate.eq_ignore_ascii_case(priority))
    {
        return Err(format!("Invalid priority '{priority}'."));
    }
    Ok(())
}

pub fn validate_affinity(affinity: &str) -> Result<(), String> {
    if affinity.trim().is_empty() {
        return Err("CPU 亲和性不能为空。".to_string());
    }
    if affinity.eq_ignore_ascii_case("All") || affinity.eq_ignore_ascii_case("Default") {
        return Ok(());
    }
    let _ = parse_affinity_mask(affinity)?;
    Ok(())
}

pub fn validate_hook(event: &str, action: &str) -> Result<(), String> {
    if !is_valid_hook(event, action) {
        return Err(format!("Invalid NSSM hook '{event}/{action}'."));
    }
    Ok(())
}

pub fn validate_environment_entries(label: &str, entries: &[String]) -> Result<(), String> {
    for item in entries {
        if item.contains('\0') {
            return Err(format!("{label} contains NUL character."));
        }
        match item.find('=') {
            Some(pos) if pos > 0 => {}
            _ => return Err("Environment values must use KEY=VALUE form.".to_string()),
        }
    }
    Ok(())
}

/// Validates a full `NssmServiceConfiguration` and returns all errors and non-fatal warnings.
pub fn validate_configuration_detailed(
    config: &NssmServiceConfiguration,
) -> (Vec<String>, Vec<String>) {
    let mut errors = Vec::new();
    let mut warnings = Vec::new();

    if let Err(err) = validate_service_name(&config.name) {
        errors.push(err);
    }
    if config.application.trim().is_empty() {
        errors.push("Application is required.".to_string());
    } else if let Err(err) = validate_io_path("Application", &config.application) {
        errors.push(err);
    }
    if config.app_parameters.contains('\0') {
        errors.push("AppParameters contains NUL character.".to_string());
    }
    if let Err(err) = validate_io_path("AppDirectory", &config.app_directory) {
        errors.push(err);
    }
    if config.service_account.contains('\0') || config.service_account.chars().any(char::is_control)
    {
        errors.push("ServiceAccount contains invalid control character.".to_string());
    }

    for (name, path) in [
        ("AppStdin", config.app_stdin.as_str()),
        ("AppStdout", config.app_stdout.as_str()),
        ("AppStderr", config.app_stderr.as_str()),
    ] {
        if let Err(err) = validate_io_path(name, path) {
            errors.push(err);
        }
    }

    if let Err(err) = validate_environment_entries("Environment", &config.environment) {
        errors.push(err);
    }
    if let Err(err) = validate_environment_entries("EnvironmentExtra", &config.environment_extra) {
        errors.push(err);
    }
    if let Err(err) = validate_environment_entries("ServiceEnvironment", &config.service_environment)
    {
        errors.push(err);
    }

    if config.interactive && !config.service_account.eq_ignore_ascii_case("LocalSystem") {
        errors.push("Interactive services must run as LocalSystem.".to_string());
    }

    if let Err(err) = validate_priority(&config.priority) {
        errors.push(err);
    }
    if let Err(err) = validate_affinity(&config.affinity) {
        errors.push(err);
    }

    for hook in &config.hooks {
        if let Err(err) = validate_hook(&hook.event, &hook.action) {
            errors.push(err);
        }
        if hook.command.contains('\0') || hook.command.chars().any(char::is_control) {
            errors.push(format!(
                "Hook '{}/{}' command contains invalid control character.",
                hook.event, hook.action
            ));
        }
    }

    let mut seen_exit_codes = std::collections::BTreeSet::new();
    for rule in &config.exit_rules {
        if let Some(code) = rule.exit_code {
            if !seen_exit_codes.insert(code) {
                warnings.push(format!("退出码 {code} 存在重复规则，后者可能覆盖前者。"));
            }
        }
    }
    let mut seen_hooks = std::collections::BTreeSet::new();
    for hook in &config.hooks {
        let key = format!(
            "{}/{}",
            hook.event.to_ascii_lowercase(),
            hook.action.to_ascii_lowercase()
        );
        if !seen_hooks.insert(key) {
            warnings.push(format!(
                "Hook '{}/{}' 存在重复项，后者可能覆盖前者。",
                hook.event, hook.action
            ));
        }
    }

    // Non-fatal advisories matching Win32/NSSM editor constraints.
    if config.app_stdin_share_mode > 7
        || config.app_stdout_share_mode > 7
        || config.app_stderr_share_mode > 7
    {
        warnings.push("文件共享模式建议在 0..=7 范围内。".to_string());
    }
    if !(1..=5).contains(&config.app_stdin_creation_disposition)
        || !(1..=5).contains(&config.app_stdout_creation_disposition)
        || !(1..=5).contains(&config.app_stderr_creation_disposition)
    {
        warnings.push("文件创建方式 (CreationDisposition) 建议在 1..=5 范围内。".to_string());
    }
    if config.stop_method_skip > 15 {
        warnings.push("停止跳过位掩码超出常规范围 (0..=15)。".to_string());
    }
    if config.rotate_online && !config.rotate_files {
        warnings.push("启用在线轮转前通常需要同时启用启动前轮转 (AppRotateFiles)。".to_string());
    }
    if config.interactive {
        warnings.push("交互式服务仅在 LocalSystem 账户下生效，现代 Windows 会话可能隔离界面。".to_string());
    }
    if config.priority.eq_ignore_ascii_case("REALTIME_PRIORITY_CLASS") {
        warnings.push("REALTIME_PRIORITY_CLASS 可能导致系统响应迟滞，请谨慎使用。".to_string());
    }

    (errors, warnings)
}

pub fn validate_configuration(config: &NssmServiceConfiguration) -> Result<Vec<String>, String> {
    let (errors, warnings) = validate_configuration_detailed(config);
    if let Some(first) = errors.into_iter().next() {
        return Err(first);
    }
    Ok(warnings)
}

pub fn parse_lines(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

pub fn parse_exit_rules_text(text: &str) -> Result<Vec<NssmExitRule>, String> {
    let mut rules = Vec::new();
    for line in parse_lines(text) {
        let Some((code_str, action_str)) = line.split_once('=') else {
            return Err(format!("无效退出规则：{line}"));
        };
        let code_trimmed = code_str.trim();
        let exit_code = if code_trimmed.is_empty()
            || code_trimmed.eq_ignore_ascii_case("default")
        {
            None
        } else {
            Some(
                code_trimmed
                    .parse::<u32>()
                    .map_err(|_| format!("无效退出规则：{line}"))?,
            )
        };
        let action = NssmExitAction::from_name(action_str)
            .ok_or_else(|| format!("无效退出规则：{line}"))?;
        rules.push(NssmExitRule { exit_code, action });
    }
    Ok(rules)
}

pub fn format_exit_rules_text(rules: &[NssmExitRule]) -> String {
    rules
        .iter()
        .map(|rule| match rule.exit_code {
            Some(code) => format!("{code}={}", rule.action.as_str()),
            None => format!("Default={}", rule.action.as_str()),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn parse_hooks_text(text: &str) -> Result<Vec<NssmHook>, String> {
    let mut hooks = Vec::new();
    for line in parse_lines(text) {
        let Some((path, command)) = line.split_once('=') else {
            return Err(format!("无效 Hook：{line}"));
        };
        let Some((event, action)) = path.split_once('/') else {
            return Err(format!("无效 Hook：{line}"));
        };
        let event = event.trim();
        let action = action.trim();
        validate_hook(event, action).map_err(|_| format!("无效 Hook：{line}"))?;
        hooks.push(NssmHook {
            event: event.to_string(),
            action: action.to_string(),
            command: command.to_string(),
        });
    }
    Ok(hooks)
}

pub fn format_hooks_text(hooks: &[NssmHook]) -> String {
    hooks
        .iter()
        .map(|hook| format!("{}/{}={}", hook.event, hook.action, hook.command))
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn validate_control_action(action: &str) -> Result<&'static str, String> {
    match action.trim().to_ascii_lowercase().as_str() {
        "start" => Ok("start"),
        "stop" => Ok("stop"),
        "restart" => Ok("restart"),
        "pause" => Ok("pause"),
        "continue" => Ok("continue"),
        "rotate" => Ok("rotate"),
        _ => Err("Control action is invalid.".to_string()),
    }
}

/// Quotes a single argument according to Windows `CommandLineToArgvW` rules,
/// matching `NssmServiceApprovalExecutor.QuoteWindowsArgument`.
pub fn quote_windows_argument(value: &str) -> String {
    if !value.is_empty() && !value.chars().any(|c| c.is_whitespace() || c == '"') {
        return value.to_string();
    }
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    let mut slashes = 0usize;
    for ch in value.chars() {
        if ch == '\\' {
            slashes += 1;
            continue;
        }
        if ch == '"' {
            for _ in 0..(slashes * 2 + 1) {
                out.push('\\');
            }
            out.push('"');
            slashes = 0;
            continue;
        }
        for _ in 0..slashes {
            out.push('\\');
        }
        slashes = 0;
        out.push(ch);
    }
    for _ in 0..(slashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

/// Ensures a service executable path is formatted cleanly for SCM ImagePath.
pub fn quote_simple_path(path: &str) -> String {
    if path.starts_with('"') || !path.contains(' ') {
        path.to_string()
    } else {
        format!("\"{path}\"")
    }
}

/// Rejects plain-JSON password fields so secrets never bypass the protected Broker pipe.
pub fn reject_plain_password_fields(
    args: &serde_json::Map<String, serde_json::Value>,
) -> Result<(), String> {
    if contains_password_field_recursive(args) {
        return Err("Passwords must use the protected Broker pipe transport.".to_string());
    }
    Ok(())
}

fn contains_password_field_recursive(map: &serde_json::Map<String, serde_json::Value>) -> bool {
    for (key, value) in map {
        if key.eq_ignore_ascii_case("password")
            || key.eq_ignore_ascii_case("servicePassword")
            || key.eq_ignore_ascii_case("service_password")
        {
            return true;
        }
        if let Some(nested) = value.as_object() {
            if contains_password_field_recursive(nested) {
                return true;
            }
        }
    }
    false
}
