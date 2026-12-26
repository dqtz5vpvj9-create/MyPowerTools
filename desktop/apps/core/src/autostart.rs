//! Host-dispatched autostart control for `host.runner.autostart.{status,enable,disable}`.
//!
//! Security boundaries:
//! - Accepts only the three canonical `host.runner.autostart.*` commands.
//! - Manages only MyPowerTools's own runner autostart entry (`MyPowerTools.Runner`) bound
//!   to the exact running `mpt-core` executable (`std::env::current_exe()`).
//! - Rejects arbitrary commands, extra arguments, unknown JSON fields, foreign entry IDs,
//!   symlinks, and any attempt to overwrite or remove an existing entry that does not match
//!   the current `mpt-core` executable.
//! - Refuses mutating operations (`enable`, `disable`) when `MPT_RUST_DEV` is set.
//! - Uses `mpt_windows::autostart` on Windows and `mpt_macos::launchd` on macOS inside
//!   `tokio::task::spawn_blocking` so blocking OS I/O never stalls the Tokio reactor.

use std::ffi::OsStr;
#[cfg(any(target_os = "macos", test))]
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};

/// Canonical autostart entry ID matching legacy `MyPowerTools.Cli` (`--id` default).
pub(crate) const DEFAULT_AUTOSTART_ID: &str = "MyPowerTools.Runner";

const CMD_STATUS: &str = "host.runner.autostart.status";
const CMD_ENABLE: &str = "host.runner.autostart.enable";
const CMD_DISABLE: &str = "host.runner.autostart.disable";

#[cfg(any(windows, test))]
const WINDOWS_EXE_NAME: &str = "mpt-core.exe";
#[cfg(any(target_os = "macos", test))]
const UNIX_EXE_NAME: &str = "mpt-core";
#[cfg(any(target_os = "macos", test))]
const MAX_PLIST_BYTES: u64 = 64 * 1024;
const MAX_REASON_CHARS: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AutostartAction {
    Status,
    Enable,
    Disable,
}

impl AutostartAction {
    fn parse(command: &str) -> Result<Self> {
        match command {
            CMD_STATUS => Ok(Self::Status),
            CMD_ENABLE => Ok(Self::Enable),
            CMD_DISABLE => Ok(Self::Disable),
            _ => bail!("unsupported autostart command: {command}"),
        }
    }

    fn is_mutating(self) -> bool {
        matches!(self, Self::Enable | Self::Disable)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AutostartRequest {
    action: AutostartAction,
    id: String,
    command: Option<String>,
    dry_run: bool,
}

fn parse_request(command: &str, args: Value) -> Result<AutostartRequest> {
    let action = AutostartAction::parse(command)?;
    let map = match args {
        Value::Null => serde_json::Map::new(),
        Value::Object(map) => map,
        _ => bail!("autostart arguments must be a JSON object"),
    };

    let mut id: Option<String> = None;
    let mut requested_command: Option<String> = None;
    let mut dry_run = false;

    for (key, value) in map {
        match key.as_str() {
            "id" => match value {
                Value::Null => {}
                Value::String(raw) => {
                    ensure!(
                        raw == DEFAULT_AUTOSTART_ID,
                        "unauthorized autostart id: only '{DEFAULT_AUTOSTART_ID}' is permitted"
                    );
                    id = Some(raw);
                }
                _ => bail!("autostart 'id' must be a string"),
            },
            "command" => {
                ensure!(
                    action == AutostartAction::Enable,
                    "autostart 'command' is only permitted for enable"
                );
                match value {
                    Value::Null => {}
                    Value::String(raw) => {
                        ensure!(
                            !raw.trim().is_empty() && !raw.chars().any(char::is_control),
                            "autostart 'command' must be a non-empty single-line string"
                        );
                        requested_command = Some(raw);
                    }
                    _ => bail!("autostart 'command' must be a string"),
                }
            }
            "dryRun" => {
                ensure!(
                    action.is_mutating(),
                    "autostart 'dryRun' is only permitted for enable or disable"
                );
                match value {
                    Value::Null => {}
                    Value::Bool(flag) => dry_run = flag,
                    _ => bail!("autostart 'dryRun' must be a boolean"),
                }
            }
            "reason" => match value {
                Value::Null => {}
                Value::String(raw) => {
                    ensure!(
                        !raw.chars().any(char::is_control)
                            && raw.chars().count() <= MAX_REASON_CHARS,
                        "autostart 'reason' contains invalid characters or exceeds {MAX_REASON_CHARS} characters"
                    );
                }
                _ => bail!("autostart 'reason' must be a string"),
            },
            other => bail!("unexpected autostart argument: {other}"),
        }
    }

    Ok(AutostartRequest {
        action,
        id: id.unwrap_or_else(|| DEFAULT_AUTOSTART_ID.to_owned()),
        command: requested_command,
        dry_run,
    })
}

/// Refuses mutating autostart operations in dev builds (`MPT_RUST_DEV` set), matching `native.rs`.
fn ensure_not_dev_mode(action: AutostartAction, dev_flag: Option<&OsStr>) -> Result<()> {
    if action.is_mutating() && dev_flag.is_some() {
        bail!("autostart mutations are disabled when MPT_RUST_DEV is set");
    }
    Ok(())
}

/// Dispatches `host.runner.autostart.{status,enable,disable}` off the Tokio reactor.
pub(crate) async fn run(command: &str, args: Value) -> Result<Value> {
    let request = parse_request(command, args)?;
    ensure_not_dev_mode(request.action, std::env::var_os("MPT_RUST_DEV").as_deref())?;

    tokio::task::spawn_blocking(move || execute_blocking(request))
        .await
        .context("autostart worker task failed")?
}

fn execute_blocking(request: AutostartRequest) -> Result<Value> {
    #[cfg(windows)]
    {
        windows_impl::execute(request)
    }
    #[cfg(target_os = "macos")]
    {
        macos_impl::execute(request)
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        match request.action {
            AutostartAction::Status => Ok(status_payload(
                &request.id,
                "unsupported",
                false,
                false,
                false,
                "autostart is supported only on Windows and macOS",
            )),
            AutostartAction::Enable | AutostartAction::Disable => {
                bail!("autostart is supported only on Windows and macOS")
            }
        }
    }
}

fn status_payload(
    id: &str,
    state: &str,
    enabled: bool,
    managed: bool,
    matches_current_exe: bool,
    detail: &str,
) -> Value {
    json!({
        "id": id,
        "state": state,
        "enabled": enabled,
        "managed": managed,
        "matchesCurrentExecutable": matches_current_exe,
        "detail": detail,
    })
}

#[cfg(any(windows, target_os = "macos"))]
fn resolve_verified_current_exe() -> Result<(std::path::PathBuf, String)> {
    let exe = std::env::current_exe().context("failed to resolve current executable")?;
    let meta = std::fs::symlink_metadata(&exe)
        .context("failed to inspect current executable metadata")?;
    ensure!(
        meta.is_file(),
        "current executable must be a regular file (symlinks are not authorized)"
    );
    let exe_str = exe
        .to_str()
        .context("current executable path is not valid UTF-8")?
        .to_owned();
    #[cfg(windows)]
    let _ = normalize_windows_exe_path(&exe_str)?;
    #[cfg(target_os = "macos")]
    validate_unix_exe_path(&exe_str)?;
    Ok((exe, exe_str))
}

#[cfg(any(windows, test))]
fn normalize_windows_exe_path(path: &str) -> Result<String> {
    ensure!(!path.is_empty(), "executable path must not be empty");
    ensure!(
        !path.chars().any(char::is_control),
        "executable path must not contain control characters"
    );
    let normalized = path.replace('/', "\\");
    ensure!(
        !normalized.starts_with(r"\\?\UNC\"),
        "UNC executable paths are not authorized for autostart"
    );
    let stripped = normalized.strip_prefix(r"\\?\").unwrap_or(&normalized);
    let bytes = stripped.as_bytes();
    ensure!(
        bytes.len() > 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'\\',
        "executable path must be an absolute local Windows drive path"
    );
    let rest = &stripped[3..];
    let mut last = "";
    for part in rest.split('\\') {
        ensure!(
            !part.is_empty() && part != "." && part != "..",
            "executable path must be normalized without traversal segments"
        );
        ensure!(
            !part.ends_with(' ') && !part.ends_with('.'),
            "executable path contains disallowed trailing spaces or dots"
        );
        ensure!(
            !part
                .chars()
                .any(|ch| matches!(ch, ':' | '*' | '?' | '"' | '<' | '>' | '|')),
            "executable path contains invalid Windows path characters"
        );
        last = part;
    }
    ensure!(
        last.eq_ignore_ascii_case(WINDOWS_EXE_NAME),
        "autostart is restricted to MyPowerTools {WINDOWS_EXE_NAME}"
    );
    Ok(stripped.to_ascii_lowercase())
}

#[cfg(any(windows, test))]
fn parse_single_windows_exe(raw: &str) -> Result<&str> {
    ensure!(!raw.is_empty(), "autostart command must not be empty");
    ensure!(
        raw == raw.trim(),
        "autostart command must not have leading or trailing whitespace"
    );
    ensure!(
        !raw.chars().any(char::is_control),
        "autostart command must not contain control characters"
    );
    if let Some(inner) = raw.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        ensure!(
            !inner.is_empty() && !inner.contains('"'),
            "autostart command must reference a single executable path without arguments"
        );
        return Ok(inner);
    }
    ensure!(
        !raw.contains('"') && !raw.chars().any(char::is_whitespace),
        "autostart command must reference a single executable path without arguments"
    );
    Ok(raw)
}

#[cfg(any(windows, test))]
fn authorize_windows_command(command: &str, expected_exe: &str) -> Result<()> {
    let expected = normalize_windows_exe_path(expected_exe)?;
    let parsed = parse_single_windows_exe(command)?;
    let actual = normalize_windows_exe_path(parsed)?;
    ensure!(
        actual == expected,
        "autostart command does not match current mpt-core executable"
    );
    Ok(())
}

#[cfg(any(target_os = "macos", test))]
fn validate_unix_exe_path(path: &str) -> Result<()> {
    ensure!(!path.is_empty(), "executable path must not be empty");
    ensure!(
        !path.chars().any(char::is_control),
        "executable path must not contain control characters"
    );
    let Some(rest) = path.strip_prefix('/') else {
        bail!("executable path must be an absolute Unix path");
    };
    ensure!(!rest.is_empty(), "executable path must not be root");
    let mut last = "";
    for part in rest.split('/') {
        ensure!(
            !part.is_empty() && part != "." && part != "..",
            "executable path must be normalized without traversal segments"
        );
        last = part;
    }
    ensure!(
        last == UNIX_EXE_NAME,
        "autostart is restricted to MyPowerTools {UNIX_EXE_NAME}"
    );
    Ok(())
}

#[cfg(any(target_os = "macos", test))]
fn authorize_macos_command(command: &str, expected_exe: &str) -> Result<()> {
    validate_unix_exe_path(expected_exe)?;
    ensure!(
        command == expected_exe,
        "autostart command does not match current mpt-core executable"
    );
    Ok(())
}

#[cfg(any(target_os = "macos", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlistState {
    Absent,
    Matches,
    Foreign,
}

#[cfg(any(target_os = "macos", test))]
fn inspect_macos_plist(plist_path: &Path, expected_plist: &str) -> Result<PlistState> {
    let meta = match std::fs::symlink_metadata(plist_path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(PlistState::Absent),
        Err(err) => return Err(err).context("failed to inspect LaunchAgent plist metadata"),
    };
    if !meta.is_file() || meta.len() > MAX_PLIST_BYTES {
        return Ok(PlistState::Foreign);
    }
    let content = match std::fs::read_to_string(plist_path) {
        Ok(content) => content,
        Err(_) => return Ok(PlistState::Foreign),
    };
    if content == expected_plist {
        Ok(PlistState::Matches)
    } else {
        Ok(PlistState::Foreign)
    }
}

#[cfg(any(target_os = "macos", test))]
fn matches_macos_launchctl_job(expected_exe: &str, launchctl_stdout: &str) -> bool {
    if validate_unix_exe_path(expected_exe).is_err() {
        return false;
    }
    let lines: Vec<&str> = launchctl_stdout.lines().map(str::trim).collect();
    let mut program_lines = lines.iter().filter(|line| line.starts_with("program = "));
    if let Some(program_line) = program_lines.next() {
        if *program_line != format!("program = {expected_exe}") || program_lines.next().is_some() {
            return false;
        }
    }
    let mut arg_starts = lines
        .iter()
        .enumerate()
        .filter_map(|(idx, line)| (*line == "arguments = {").then_some(idx));
    let Some(first) = arg_starts.next() else {
        return false;
    };
    if arg_starts.next().is_some() {
        return false;
    }
    let Some(end_rel) = lines[first + 1..].iter().position(|line| *line == "}") else {
        return false;
    };
    let args = &lines[first + 1..first + 1 + end_rel];
    args.len() == 1 && args[0] == expected_exe
}

#[cfg(windows)]
mod windows_impl {
    use anyhow::{Result, bail};
    use mpt_windows::autostart::{
        AutostartState, build_autostart_command, disable_autostart, enable_autostart,
        get_autostart, validate_autostart_id,
    };
    use serde_json::{Value, json};

    use super::{
        AutostartAction, AutostartRequest, authorize_windows_command,
        resolve_verified_current_exe, status_payload,
    };

    const FOREIGN_ENTRY_DETAIL: &str =
        "Existing autostart entry does not match current mpt-core executable.";

    pub(super) fn execute(request: AutostartRequest) -> Result<Value> {
        validate_autostart_id(&request.id)?;
        match request.action {
            AutostartAction::Status => status(&request.id),
            AutostartAction::Enable => enable(&request),
            AutostartAction::Disable => disable(&request),
        }
    }

    fn status(id: &str) -> Result<Value> {
        let current_exe = std::env::current_exe().ok().and_then(|exe| {
            let meta = std::fs::symlink_metadata(&exe).ok()?;
            if !meta.is_file() {
                return None;
            }
            exe.to_str().map(str::to_owned)
        });
        let status = get_autostart(id)?;
        match status.state {
            AutostartState::Disabled => Ok(status_payload(
                id,
                "disabled",
                false,
                false,
                false,
                &status.detail,
            )),
            AutostartState::Invalid => Ok(status_payload(
                id,
                "invalid",
                false,
                false,
                false,
                &status.detail,
            )),
            AutostartState::Enabled => {
                let matches = current_exe
                    .as_deref()
                    .is_some_and(|exe| authorize_windows_command(&status.detail, exe).is_ok());
                let detail = if matches {
                    status.detail.as_str()
                } else {
                    FOREIGN_ENTRY_DETAIL
                };
                Ok(status_payload(id, "enabled", true, matches, matches, detail))
            }
        }
    }

    fn enable(request: &AutostartRequest) -> Result<Value> {
        let (exe, exe_str) = resolve_verified_current_exe()?;
        if let Some(raw) = request.command.as_deref() {
            authorize_windows_command(raw, &exe_str)?;
        }
        let canonical = build_autostart_command(&exe, &[])?;
        if request.dry_run {
            return Ok(json!({
                "id": request.id,
                "state": "dry-run",
                "ok": true,
                "dryRun": true,
                "command": canonical,
            }));
        }

        let existing = get_autostart(&request.id)?;
        match existing.state {
            AutostartState::Disabled => {}
            AutostartState::Enabled => {
                if authorize_windows_command(&existing.detail, &exe_str).is_err() {
                    bail!(
                        "refusing to overwrite autostart entry '{}' that does not match current mpt-core executable",
                        request.id
                    );
                }
            }
            AutostartState::Invalid => {
                bail!("invalid existing autostart entry: {}", existing.detail);
            }
        }

        enable_autostart(&request.id, &canonical)?;
        Ok(json!({
            "id": request.id,
            "state": "enabled",
            "ok": true,
            "enabled": true,
            "managed": true,
            "matchesCurrentExecutable": true,
            "command": canonical,
            "message": format!("Enabled HKCU Run autostart entry '{}'.", request.id),
        }))
    }

    fn disable(request: &AutostartRequest) -> Result<Value> {
        let (_exe, exe_str) = resolve_verified_current_exe()?;
        if request.dry_run {
            return Ok(json!({
                "id": request.id,
                "state": "dry-run",
                "ok": true,
                "dryRun": true,
            }));
        }

        let existing = get_autostart(&request.id)?;
        match existing.state {
            AutostartState::Disabled => Ok(json!({
                "id": request.id,
                "state": "disabled",
                "ok": true,
                "enabled": false,
                "managed": false,
                "matchesCurrentExecutable": false,
                "message": format!("Autostart entry '{}' is already disabled.", request.id),
            })),
            AutostartState::Invalid => {
                bail!("invalid existing autostart entry: {}", existing.detail);
            }
            AutostartState::Enabled => {
                if authorize_windows_command(&existing.detail, &exe_str).is_err() {
                    bail!(
                        "refusing to remove autostart entry '{}' that does not match current mpt-core executable",
                        request.id
                    );
                }
                disable_autostart(&request.id)?;
                Ok(json!({
                    "id": request.id,
                    "state": "disabled",
                    "ok": true,
                    "enabled": false,
                    "managed": false,
                    "matchesCurrentExecutable": false,
                    "message": format!("Disabled HKCU Run autostart entry '{}'.", request.id),
                }))
            }
        }
    }
}

#[cfg(target_os = "macos")]
mod macos_impl {
    use anyhow::{Result, bail, ensure};
    use mpt_macos::launchd::{
        LaunchdAgentSpec, LaunchdAutostart, SystemLaunchctlRunner, agent_plist_path,
        autostart_label, default_launch_agents_dir, render_agent_plist, validate_label,
    };
    use serde_json::{Value, json};

    use super::{
        AutostartAction, AutostartRequest, PlistState, authorize_macos_command,
        inspect_macos_plist, matches_macos_launchctl_job, resolve_verified_current_exe,
        status_payload, validate_unix_exe_path,
    };

    const FOREIGN_PLIST_DETAIL: &str =
        "Existing LaunchAgent plist does not match current mpt-core executable.";
    const FOREIGN_JOB_DETAIL: &str =
        "Existing launchd autostart entry does not match current mpt-core executable.";

    pub(super) fn execute(request: AutostartRequest) -> Result<Value> {
        validate_label(&request.id)?;
        match request.action {
            AutostartAction::Status => status(&request.id),
            AutostartAction::Enable => enable(&request),
            AutostartAction::Disable => disable(&request),
        }
    }

    fn build_expected_spec(label: &str, exe_str: &str) -> Result<(LaunchdAgentSpec, String)> {
        let spec = LaunchdAgentSpec::for_binary(label, exe_str, Vec::new());
        let plist = render_agent_plist(&spec)?;
        Ok((spec, plist))
    }

    fn status(id: &str) -> Result<Value> {
        let label = autostart_label(id)?;
        let launch_agents_dir = default_launch_agents_dir()?;
        let plist_path = agent_plist_path(&launch_agents_dir, &label)?;
        let current_exe = std::env::current_exe().ok().and_then(|exe| {
            let meta = std::fs::symlink_metadata(&exe).ok()?;
            if !meta.is_file() {
                return None;
            }
            let exe_str = exe.to_str()?;
            validate_unix_exe_path(exe_str).ok()?;
            Some(exe_str.to_owned())
        });
        let expected_plist = current_exe
            .as_deref()
            .and_then(|exe| build_expected_spec(&label, exe).ok().map(|(_, xml)| xml));
        let plist_state = match expected_plist.as_deref() {
            Some(xml) => inspect_macos_plist(&plist_path, xml)?,
            None => match std::fs::symlink_metadata(&plist_path) {
                Ok(_) => PlistState::Foreign,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => PlistState::Absent,
                Err(err) => return Err(err.into()),
            },
        };

        let manager = LaunchdAutostart::new(launch_agents_dir, SystemLaunchctlRunner);
        let status = manager.get(id)?;
        if status.state == "enabled" {
            let job_matches = current_exe
                .as_deref()
                .is_some_and(|exe| matches_macos_launchctl_job(exe, &status.detail));
            let matches = job_matches && plist_state != PlistState::Foreign;
            let detail = if matches {
                current_exe.as_deref().unwrap_or_default()
            } else if plist_state == PlistState::Foreign {
                FOREIGN_PLIST_DETAIL
            } else {
                FOREIGN_JOB_DETAIL
            };
            Ok(status_payload(id, "enabled", true, matches, matches, detail))
        } else if plist_state == PlistState::Foreign {
            Ok(status_payload(
                id,
                "disabled",
                false,
                false,
                false,
                FOREIGN_PLIST_DETAIL,
            ))
        } else {
            let detail = if plist_state == PlistState::Matches {
                "LaunchAgent plist is installed for current mpt-core executable but not loaded."
            } else {
                status.detail.as_str()
            };
            Ok(status_payload(id, "disabled", false, false, false, detail))
        }
    }

    fn enable(request: &AutostartRequest) -> Result<Value> {
        let (_exe, exe_str) = resolve_verified_current_exe()?;
        if let Some(raw) = request.command.as_deref() {
            authorize_macos_command(raw, &exe_str)?;
        }
        let label = autostart_label(&request.id)?;
        let (spec, expected_plist) = build_expected_spec(&label, &exe_str)?;
        if request.dry_run {
            return Ok(json!({
                "id": request.id,
                "state": "dry-run",
                "ok": true,
                "dryRun": true,
                "command": exe_str,
            }));
        }

        let launch_agents_dir = default_launch_agents_dir()?;
        let plist_path = agent_plist_path(&launch_agents_dir, &label)?;
        if inspect_macos_plist(&plist_path, &expected_plist)? == PlistState::Foreign {
            bail!(
                "refusing to overwrite LaunchAgent plist '{label}' that does not match current mpt-core executable"
            );
        }

        let manager = LaunchdAutostart::new(launch_agents_dir, SystemLaunchctlRunner);
        let existing = manager.get(&request.id)?;
        if existing.state == "enabled" && !matches_macos_launchctl_job(&exe_str, &existing.detail) {
            bail!(
                "refusing to replace launchd job '{label}' that does not match current mpt-core executable"
            );
        }

        let result = manager.enable_spec(&request.id, &spec)?;
        ensure!(result.success, "{}", result.message);
        Ok(json!({
            "id": request.id,
            "state": result.state,
            "ok": true,
            "enabled": true,
            "managed": true,
            "matchesCurrentExecutable": true,
            "command": exe_str,
            "message": result.message,
        }))
    }

    fn disable(request: &AutostartRequest) -> Result<Value> {
        let (_exe, exe_str) = resolve_verified_current_exe()?;
        if request.dry_run {
            return Ok(json!({
                "id": request.id,
                "state": "dry-run",
                "ok": true,
                "dryRun": true,
            }));
        }

        let label = autostart_label(&request.id)?;
        let (_spec, expected_plist) = build_expected_spec(&label, &exe_str)?;
        let launch_agents_dir = default_launch_agents_dir()?;
        let plist_path = agent_plist_path(&launch_agents_dir, &label)?;
        let plist_state = inspect_macos_plist(&plist_path, &expected_plist)?;
        if plist_state == PlistState::Foreign {
            bail!(
                "refusing to remove LaunchAgent plist '{label}' that does not match current mpt-core executable"
            );
        }

        let manager = LaunchdAutostart::new(launch_agents_dir, SystemLaunchctlRunner);
        let existing = manager.get(&request.id)?;
        if existing.state == "enabled" && !matches_macos_launchctl_job(&exe_str, &existing.detail) {
            bail!(
                "refusing to remove launchd job '{label}' that does not match current mpt-core executable"
            );
        }
        if plist_state == PlistState::Absent && existing.state != "enabled" {
            return Ok(json!({
                "id": request.id,
                "state": "disabled",
                "ok": true,
                "enabled": false,
                "managed": false,
                "matchesCurrentExecutable": false,
                "message": format!("launchd agent '{label}' is already disabled."),
            }));
        }

        let result = manager.disable(&request.id)?;
        ensure!(result.success, "{}", result.message);
        Ok(json!({
            "id": request.id,
            "state": result.state,
            "ok": true,
            "enabled": false,
            "managed": false,
            "matchesCurrentExecutable": false,
            "message": result.message,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn autostart_rejects_foreign_commands() {
        for bad_command in [
            "",
            "desktop.autostart",
            "host.runner.autostart",
            "host.runner.autostart.delete",
            "host.runner.autostart.status ",
            "host.runner.autostart.ENABLE",
            "shell.exec",
            "remote-tool-gateway.status",
        ] {
            assert!(
                run(bad_command, json!({})).await.is_err(),
                "expected rejection for command {bad_command:?}"
            );
        }

        for (cmd, args) in [
            (CMD_ENABLE, json!({ "command": "cmd.exe /c whoami" })),
            (CMD_ENABLE, json!({ "command": "/bin/zsh -lc whoami" })),
            (CMD_ENABLE, json!({ "id": "OtherApp" })),
            (CMD_ENABLE, json!({ "id": "MyPowerTools.ServiceManager" })),
            (CMD_ENABLE, json!({ "executable": "/bin/sh" })),
            (CMD_ENABLE, json!({ "args": ["--evil"] })),
            (CMD_ENABLE, json!(["not-an-object"])),
            (CMD_DISABLE, json!({ "id": "OtherApp" })),
            (CMD_DISABLE, json!({ "command": "notepad.exe" })),
            (CMD_STATUS, json!({ "id": "OtherApp" })),
            (CMD_STATUS, json!({ "command": "notepad.exe" })),
        ] {
            assert!(
                run(cmd, args.clone()).await.is_err(),
                "expected rejection for {cmd} with args {args}"
            );
        }
    }

    #[test]
    fn parse_request_defaults_id_and_rejects_invalid_fields() {
        let status = parse_request(CMD_STATUS, Value::Null).expect("default status");
        assert_eq!(status.action, AutostartAction::Status);
        assert_eq!(status.id, DEFAULT_AUTOSTART_ID);
        assert_eq!(status.command, None);
        assert!(!status.dry_run);

        let enable = parse_request(
            CMD_ENABLE,
            json!({
                "id": DEFAULT_AUTOSTART_ID,
                "reason": "user enabled startup",
                "dryRun": true,
            }),
        )
        .expect("valid enable");
        assert_eq!(enable.action, AutostartAction::Enable);
        assert_eq!(enable.id, DEFAULT_AUTOSTART_ID);
        assert!(enable.dry_run);

        let disable = parse_request(CMD_DISABLE, json!({ "dryRun": false }))
            .expect("valid disable");
        assert_eq!(disable.action, AutostartAction::Disable);
        assert!(!disable.dry_run);

        for (cmd, bad_args) in [
            (CMD_STATUS, json!({ "id": "mpt-core" })),
            (CMD_STATUS, json!({ "id": "MyPowerTools.Runner " })),
            (CMD_STATUS, json!({ "id": "MyPowerTools.ServiceManager" })),
            (CMD_STATUS, json!({ "id": "" })),
            (CMD_STATUS, json!({ "id": 42 })),
            (CMD_STATUS, json!({ "id": "a\\b" })),
            (CMD_STATUS, json!({ "id": "a/b" })),
            (CMD_STATUS, json!({ "id": "a\0b" })),
            (CMD_STATUS, json!({ "dryRun": true })),
            (CMD_STATUS, json!({ "command": "x" })),
            (CMD_DISABLE, json!({ "command": "x" })),
            (CMD_ENABLE, json!({ "dryRun": "yes" })),
            (CMD_ENABLE, json!({ "command": 123 })),
            (CMD_ENABLE, json!({ "command": "   " })),
            (CMD_ENABLE, json!({ "command": "mpt-core.exe\nwhoami" })),
            (CMD_ENABLE, json!({ "reason": "bad\nreason" })),
            (CMD_ENABLE, json!({ "reason": "r".repeat(MAX_REASON_CHARS + 1) })),
            (CMD_ENABLE, json!({ "program": "/bin/sh" })),
            (CMD_ENABLE, json!({ "programArguments": ["a"] })),
            (CMD_ENABLE, json!({ "workingDirectory": "/tmp" })),
            (CMD_ENABLE, json!({ "environment": { "A": "B" } })),
            (CMD_ENABLE, json!({ "keepAlive": true })),
        ] {
            assert!(
                parse_request(cmd, bad_args.clone()).is_err(),
                "expected parse error for {cmd} with {bad_args}"
            );
        }
    }

    #[test]
    fn dev_mode_refuses_mutating_operations_only() {
        for value in ["1", "0", "", "true"] {
            let flag = Some(OsStr::new(value));
            assert!(ensure_not_dev_mode(AutostartAction::Status, flag).is_ok());
            assert!(ensure_not_dev_mode(AutostartAction::Enable, flag).is_err());
            assert!(ensure_not_dev_mode(AutostartAction::Disable, flag).is_err());
        }
        assert!(ensure_not_dev_mode(AutostartAction::Status, None).is_ok());
        assert!(ensure_not_dev_mode(AutostartAction::Enable, None).is_ok());
        assert!(ensure_not_dev_mode(AutostartAction::Disable, None).is_ok());
    }

    #[test]
    fn windows_command_authorization_accepts_exact_current_exe_only() {
        let exe_spaced = r"C:\Users\Alice Smith\AppData\Local\Programs\MyPowerTools\mpt-core.exe";
        let exe_plain = r"C:\MyPowerTools\mpt-core.exe";

        assert!(authorize_windows_command(&format!("\"{exe_spaced}\""), exe_spaced).is_ok());
        assert!(
            authorize_windows_command(
                &format!("\"{}\"", exe_spaced.to_ascii_lowercase()),
                exe_spaced
            )
            .is_ok()
        );
        assert!(
            authorize_windows_command(&format!("\"{exe_spaced}\""), &format!(r"\\?\{exe_spaced}"))
                .is_ok()
        );
        assert!(authorize_windows_command(exe_plain, exe_plain).is_ok());
        assert!(authorize_windows_command(&format!("\"{exe_plain}\""), exe_plain).is_ok());

        for bad in [
            "",
            exe_spaced, // unquoted path containing spaces
            &format!(" \"{exe_spaced}\""),
            &format!("\"{exe_spaced}\" "),
            &format!("\"{exe_spaced}\" --data-root C:\\Data"),
            &format!("\"{exe_spaced}\" --no-tray"),
            &format!("\"{exe_spaced}\" && calc.exe"),
            &format!("{exe_plain} --no-tray"),
            &format!("{exe_plain}&calc.exe"),
            &format!("\"{exe_plain}"),
            &format!("\"\"{exe_plain}\"\""),
            &format!("\"{exe_plain}\0\""),
            &format!("\"{exe_plain}\n\""),
            r"C:\Other\mpt-core.exe",
            r"C:\MyPowerTools\MyPowerTools.Runner.exe",
            r"C:\MyPowerTools\mpt-core.exe.bat",
            r"C:\MyPowerTools\..\MyPowerTools\mpt-core.exe",
            r"C:\MyPowerTools\.\mpt-core.exe",
            r"C:\\MyPowerTools\mpt-core.exe",
            r"\\server\share\mpt-core.exe",
            r"mpt-core.exe",
            r"C:\MyPowerTools\mpt-core.exe.",
            r"C:\MyPowerTools \mpt-core.exe",
        ] {
            assert!(
                authorize_windows_command(bad, exe_spaced).is_err()
                    && authorize_windows_command(bad, exe_plain).is_err(),
                "expected rejection for Windows command {bad:?}"
            );
        }

        assert!(authorize_windows_command(r"C:\MyPowerTools\cmd.exe", r"C:\MyPowerTools\cmd.exe").is_err());
        assert!(authorize_windows_command(r"\\server\share\mpt-core.exe", r"\\server\share\mpt-core.exe").is_err());
    }

    #[test]
    fn macos_exe_plist_and_launchctl_authorization_accept_exact_current_exe_only() {
        let exe = "/Applications/My Power Tools.app/Contents/MacOS/mpt-core";
        assert!(validate_unix_exe_path(exe).is_ok());
        assert!(authorize_macos_command(exe, exe).is_ok());
        assert!(authorize_macos_command(&format!("{exe} --no-tray"), exe).is_err());
        assert!(authorize_macos_command("/Applications/Other.app/Contents/MacOS/mpt-core", exe).is_err());

        for bad_exe in [
            "",
            "/",
            "mpt-core",
            "Applications/mpt-core",
            "/Applications/mpt-core/",
            "/Applications//mpt-core",
            "/Applications/../Applications/mpt-core",
            "/Applications/./mpt-core",
            "/Applications/MyPowerTools.Runner",
            "/bin/zsh",
            "/Applications/mpt-core\n",
        ] {
            assert!(
                validate_unix_exe_path(bad_exe).is_err(),
                "expected rejection for Unix exe {bad_exe:?}"
            );
        }

        let expected_plist = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>
<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">
<plist version=\"1.0\">
<dict>
  <key>Label</key><string>com.mypowertools.autostart.{DEFAULT_AUTOSTART_ID}</string>
  <key>ProgramArguments</key>
  <array><string>{exe}</string></array>
  <key>RunAtLoad</key><true/>
  <key>ProcessType</key><string>Interactive</string>
</dict>
</plist>
"
        );

        let dir = tempfile::tempdir().expect("tempdir");
        let plist_path = dir.path().join("agent.plist");
        assert_eq!(inspect_macos_plist(&plist_path, &expected_plist).unwrap(), PlistState::Absent);

        std::fs::write(&plist_path, &expected_plist).unwrap();
        assert_eq!(inspect_macos_plist(&plist_path, &expected_plist).unwrap(), PlistState::Matches);

        let shell_plist = expected_plist.replace(
            &format!("<array><string>{exe}</string></array>"),
            &format!("<array><string>/bin/zsh</string><string>-lc</string><string>{exe}</string></array>"),
        );
        std::fs::write(&plist_path, shell_plist).unwrap();
        assert_eq!(inspect_macos_plist(&plist_path, &expected_plist).unwrap(), PlistState::Foreign);

        let env_plist = expected_plist.replace(
            "  <key>RunAtLoad</key><true/>\n",
            "  <key>EnvironmentVariables</key><dict><key>DYLD_INSERT_LIBRARIES</key><string>/tmp/x.dylib</string></dict>\n  <key>RunAtLoad</key><true/>\n",
        );
        assert_ne!(env_plist, expected_plist);
        std::fs::write(&plist_path, env_plist).unwrap();
        assert_eq!(inspect_macos_plist(&plist_path, &expected_plist).unwrap(), PlistState::Foreign);

        let extra_arg_plist = expected_plist.replace(
            &format!("<string>{exe}</string></array>"),
            &format!("<string>{exe}</string><string>--extra</string></array>"),
        );
        std::fs::write(&plist_path, extra_arg_plist).unwrap();
        assert_eq!(inspect_macos_plist(&plist_path, &expected_plist).unwrap(), PlistState::Foreign);

        let dir_path = dir.path().join("dir.plist");
        std::fs::create_dir(&dir_path).unwrap();
        assert_eq!(inspect_macos_plist(&dir_path, &expected_plist).unwrap(), PlistState::Foreign);

        let huge_path = dir.path().join("huge.plist");
        std::fs::write(&huge_path, vec![b'a'; (MAX_PLIST_BYTES as usize) + 1]).unwrap();
        assert_eq!(inspect_macos_plist(&huge_path, &expected_plist).unwrap(), PlistState::Foreign);

        #[cfg(unix)]
        {
            let link_path = dir.path().join("link.plist");
            std::fs::write(dir.path().join("target.plist"), &expected_plist).unwrap();
            std::os::unix::fs::symlink(dir.path().join("target.plist"), &link_path).unwrap();
            assert_eq!(inspect_macos_plist(&link_path, &expected_plist).unwrap(), PlistState::Foreign);
        }

        let valid_job = format!(
            "state = not running\n\tprogram = {exe}\n\targuments = {{\n\t\t{exe}\n\t}}\n\truns = 0"
        );
        assert!(matches_macos_launchctl_job(exe, &valid_job));
        assert!(matches_macos_launchctl_job(
            exe,
            &format!("state = running\n\targuments = {{\n\t\t{exe}\n\t}}\n")
        ));
        assert!(!matches_macos_launchctl_job(
            exe,
            &format!("program = /other/bin\n\targuments = {{\n\t\t{exe}\n\t}}\n")
        ));
        assert!(!matches_macos_launchctl_job(
            exe,
            &format!("program = {exe}\n\targuments = {{\n\t\t{exe}\n\t\t--extra\n\t}}\n")
        ));
        assert!(!matches_macos_launchctl_job(
            exe,
            &format!("program = {exe}\n\targuments = {{\n\t\t/other/mpt-core\n\t}}\n")
        ));
        assert!(!matches_macos_launchctl_job(exe, "state = running\n"));
        assert!(!matches_macos_launchctl_job(
            exe,
            &format!("arguments = {{\n\t\t{exe}\n")
        ));
        assert!(!matches_macos_launchctl_job(
            exe,
            &format!("arguments = {{\n\t\t{exe}\n\t}}\narguments = {{\n\t\t{exe}\n\t}}\n")
        ));
        assert!(!matches_macos_launchctl_job(
            exe,
            &format!("program = {exe}\nprogram = {exe}\narguments = {{\n\t\t{exe}\n\t}}\n")
        ));
    }
}
