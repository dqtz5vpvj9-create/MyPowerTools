//! Delegation of OTA and package lifecycle subcommands to the sibling Rust `mpt-updater` binary,
//! plus routing of `package list` and `*.mpt.json` / `custom.*` quick web panel operations to live
//! Runner `HostControl`.
//!
//! No PowerShell scripts or `.NET` binaries are invoked. Callers may override the updater path
//! explicitly with `MPT_UPDATER_BIN`.

use crate::args::{get_option, has_flag, has_help_flag, write_line_tolerant};
use crate::paths::{expand_env_vars, make_absolute_lossy, resolve_data_root_from};
use crate::redact::redact;
use serde_json::{Value, json};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;

/// Env var overriding the sibling `mpt-updater` executable path.
pub const UPDATER_BIN_ENV: &str = "MPT_UPDATER_BIN";

/// Boolean flags accepted by `mpt-updater` (used to extract positionals accurately).
const UPDATER_BOOLEAN_FLAGS: &[&str] = &[
    "--force",
    "-force",
    "--allow-unsigned",
    "-allowunsigned",
    "--yes",
    "-y",
    "--update",
    "--dry-run",
    "-dryrun",
    "--no-start-menu-shortcut",
    "-nostartmenushortcut",
    "--desktop-shortcut",
    "-desktopshortcut",
    "--no-desktop-shortcut",
    "-nodesktopshortcut",
    "--enable-autostart",
    "-enableautostart",
    "--no-autostart",
    "-noautostart",
    "--start-runner",
    "-startrunner",
    "--no-start-runner",
    "-nostartrunner",
    "--no-open-app",
    "-noopenapp",
    "--no-runtime-restart",
    "-noruntimerestart",
    "--no-apply-deletes",
    "-noapplydeletes",
    "--keep-backup",
    "-keepbackup",
    "--skip-full-recovery",
    "-skipfullrecoveryonhealthfailure",
    "--remove-data",
    "-removedata",
    "--bootstrapped",
    "--strict",
    "--ui",
    "--no-ui",
    "--json",
    "--help",
    "-h",
];

/// Extracts positional arguments while skipping both `--kebab` and single-dash PowerShell flags
/// accepted by `mpt-updater`.
fn updater_positional_args<'a>(args: &'a [String]) -> Vec<&'a str> {
    let mut values = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let current = args[i].as_str();
        if current == "--" {
            for rest in &args[i + 1..] {
                values.push(rest.as_str());
            }
            break;
        }
        if !current.starts_with('-') || current == "-" {
            values.push(current);
            i += 1;
            continue;
        }
        if current.contains('=')
            || UPDATER_BOOLEAN_FLAGS
                .iter()
                .any(|flag| flag.eq_ignore_ascii_case(current))
        {
            i += 1;
            continue;
        }
        if let Some(next) = args.get(i + 1) {
            if !next.starts_with('-') {
                i += 2;
                continue;
            }
        }
        i += 1;
    }
    values
}

/// Parsed progress line emitted to stderr by `mpt-updater`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdaterProgressLine {
    Download {
        file: String,
        received: u64,
        total: Option<u64>,
        percent: Option<u8>,
    },
    Stage {
        stage: String,
        message: String,
    },
}

/// Parses a single stderr progress line emitted by `mpt-updater` (`download-progress` JSON or `[stage] msg`).
pub fn parse_updater_progress_line(line: &str) -> Option<UpdaterProgressLine> {
    let trimmed = line.trim();
    if trimmed.starts_with('{') {
        let val: Value = serde_json::from_str(trimmed).ok()?;
        if val.get("event").and_then(Value::as_str) == Some("download-progress") {
            return Some(UpdaterProgressLine::Download {
                file: val
                    .get("file")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                received: val.get("received").and_then(Value::as_u64)?,
                total: val.get("total").and_then(Value::as_u64),
                percent: val
                    .get("percent")
                    .and_then(Value::as_u64)
                    .map(|p| p.min(100) as u8),
            });
        }
        return None;
    }
    let rest = trimmed.strip_prefix('[')?;
    let (stage, msg) = rest.split_once(']')?;
    if stage.is_empty() || !stage.bytes().all(|b| b.is_ascii_lowercase()) {
        return None;
    }
    Some(UpdaterProgressLine::Stage {
        stage: stage.to_owned(),
        message: msg.trim().to_owned(),
    })
}

/// Platform executable filename for the sibling updater binary.
pub fn updater_file_name() -> &'static str {
    if cfg!(target_os = "windows") {
        "mpt-updater.exe"
    } else {
        "mpt-updater"
    }
}

/// Candidate paths checked for the sibling `mpt-updater` binary.
pub fn updater_candidates(exe_dir: &Path, explicit_override: Option<&str>) -> Vec<PathBuf> {
    if let Some(raw) = explicit_override.map(str::trim).filter(|s| !s.is_empty()) {
        return vec![PathBuf::from(raw)];
    }
    let name = updater_file_name();
    let mut candidates = vec![exe_dir.join(name)];
    if let Some(parent) = exe_dir.parent() {
        candidates.push(parent.join("updater").join(name));
        candidates.push(parent.join(name));
    }
    candidates
}

/// Resolves the first existing `mpt-updater` binary from `candidates`.
pub fn resolve_updater_binary(exe_dir: &Path, explicit_override: Option<&str>) -> Option<PathBuf> {
    updater_candidates(exe_dir, explicit_override)
        .into_iter()
        .find(|path| path.is_file())
}

fn normalize_updater_flag_name(flag: &str) -> Option<&'static str> {
    match flag.to_ascii_lowercase().as_str() {
        "-channel" => Some("--channel"),
        "-feedurl" => Some("--feed-url"),
        "-localfeedpath" => Some("--feed"),
        "-localpackageroot" | "-downloadbaseurl" => Some("--download-base-url"),
        "-installdir" | "-installroot" => Some("--install-root"),
        "-dataroot" => Some("--data-root"),
        "-stateroot" => Some("--state-root"),
        "-packageroot" => Some("--package-root"),
        "-publickeyhex" => Some("--public-key-hex"),
        "-publickeypath" => Some("--public-key-path"),
        "-currentversion" => Some("--current-version"),
        "-version" => Some("--version"),
        "-distribution" => Some("--distribution"),
        "-force" => Some("--force"),
        "-allowunsigned" => Some("--allow-unsigned"),
        "-dryrun" => Some("--dry-run"),
        "-removedata" => Some("--remove-data"),
        "-y" => Some("--yes"),
        _ => None,
    }
}

fn normalize_updater_arg(arg: &str) -> String {
    if let Some((key, val)) = arg.split_once('=') {
        if let Some(norm) = normalize_updater_flag_name(key) {
            return format!("{norm}={val}");
        }
        return arg.to_owned();
    }
    normalize_updater_flag_name(arg)
        .map(str::to_owned)
        .unwrap_or_else(|| arg.to_owned())
}

/// Builds the argument list forwarded to `mpt-updater`, normalizing legacy PowerShell-style
/// flags into kebab-case CLI flags.
pub fn build_updater_args(subcommand: &str, args: &[String]) -> Vec<String> {
    build_updater_args_with_data_root(subcommand, args, None)
}

/// Builds the argument list forwarded to `mpt-updater`, forwarding `MPT_DATA_ROOT` as
/// `--data-root` (or `--store-root <root>/packages` for `rollback`/`repair`) when not explicitly
/// specified, because `mpt-updater` does not read `MPT_DATA_ROOT` itself.
pub fn build_updater_args_with_data_root(
    subcommand: &str,
    args: &[String],
    env_data_root: Option<&str>,
) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len() + 4);
    out.push(subcommand.to_owned());

    if subcommand == "ota" && args.is_empty() {
        out.push("status".to_owned());
    } else {
        for arg in args {
            out.push(normalize_updater_arg(arg));
        }
    }

    if has_help_flag(args) {
        return out;
    }

    let explicit_data_root = get_option(args, "--data-root")
        .or_else(|| get_option(args, "-DataRoot"))
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let env_root = env_data_root.map(str::trim).filter(|s| !s.is_empty());
    let explicit_store_root = get_option(args, "--store-root")
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if matches!(subcommand, "ota" | "install" | "uninstall" | "update" | "recover")
        && explicit_data_root.is_none()
        && let Some(root) = env_root
    {
        out.push("--data-root".to_owned());
        out.push(root.to_owned());
    }

    if matches!(subcommand, "rollback" | "repair") && explicit_store_root.is_none() {
        if let Some(root) = explicit_data_root.or(env_root) {
            let expanded = make_absolute_lossy(Path::new(&expand_env_vars(root)));
            let store = expanded.join("packages");
            out.push("--store-root".to_owned());
            out.push(store.to_string_lossy().into_owned());
        }
    }

    out
}

/// Returns true when the invoked `mpt-updater` subcommand emits structured JSON on stdout.
pub fn updater_expects_json(subcommand: &str, forwarded_args: &[String]) -> bool {
    if forwarded_args
        .iter()
        .any(|a| a == "--help" || a == "-h" || a.eq_ignore_ascii_case("help"))
    {
        return false;
    }
    match subcommand {
        "package" => forwarded_args
            .get(1)
            .is_some_and(|s| s.eq_ignore_ascii_case("trust")),
        "ota" | "install" | "uninstall" | "update" | "recover" | "rollback" | "repair" => true,
        _ => false,
    }
}

/// Validates JSON output returned by a zero-exit `mpt-updater` invocation so malformed or
/// contradictory output is never treated as a successful operation.
pub fn validate_updater_stdout(
    subcommand: &str,
    forwarded_args: &[String],
    stdout_text: &str,
) -> Result<Value, String> {
    let trimmed = stdout_text.trim();
    if trimmed.is_empty() {
        return Err("mpt-updater exited 0 without producing JSON output.".to_owned());
    }
    let val: Value = serde_json::from_str(trimmed)
        .map_err(|err| format!("mpt-updater emitted invalid JSON: {err}"))?;
    if !val.is_object() {
        return Err("mpt-updater JSON output must be an object.".to_owned());
    }

    let effective = if subcommand == "ota" {
        forwarded_args
            .get(1)
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_else(|| "status".to_owned())
    } else if subcommand == "package" {
        format!(
            "package {}",
            forwarded_args
                .get(1)
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_default()
        )
    } else {
        subcommand.to_ascii_lowercase()
    };

    match effective.as_str() {
        "package trust" => match val.get("trusted").and_then(Value::as_bool) {
            Some(true) => Ok(val),
            Some(false) => Err("Package trust report returned trusted=false.".to_owned()),
            None => Err("Package trust report is missing boolean field 'trusted'.".to_owned()),
        },
        "rollback" | "repair" | "apply" | "install" | "uninstall" | "update" => {
            match val.get("success").and_then(Value::as_bool) {
                Some(true) => Ok(val),
                Some(false) => Err(format!("Updater '{effective}' report returned success=false.")),
                None => Err(format!(
                    "Updater '{effective}' report is missing boolean field 'success'."
                )),
            }
        }
        "status" => {
            if val.get("schemaVersion").is_none() || val.get("existingInstall").is_none() {
                return Err(
                    "Updater status report is missing 'schemaVersion' or 'existingInstall'."
                        .to_owned(),
                );
            }
            Ok(val)
        }
        "check" => {
            if val.get("latestVersion").is_none() || val.get("available").is_none() {
                return Err(
                    "Updater check report is missing 'latestVersion' or 'available'.".to_owned(),
                );
            }
            Ok(val)
        }
        _ => Ok(val),
    }
}

fn emit_cli_error<W: Write + ?Sized, E: Write + ?Sized>(
    subcommand: &str,
    args: &[String],
    code: &str,
    message: &str,
    exit_code: i32,
    stdout: &mut W,
    stderr: &mut E,
) -> i32 {
    write_line_tolerant(stderr, message);
    if has_flag(args, "--json") {
        let envelope = json!({
            "ok": false,
            "command": subcommand,
            "data": null,
            "error": {
                "code": code,
                "message": message,
            }
        });
        write_line_tolerant(stdout, &envelope.to_string());
    }
    exit_code
}

/// Dispatches `package`, `pack`, `install`, `uninstall`, `update`, `ota`, `recover`, `rollback`,
/// and `repair` against the actual `mpt-updater` CLI and live `mpt-core` `HostControl` APIs.
pub async fn run_package_command<W: Write + ?Sized, E: Write + ?Sized>(
    subcommand: &str,
    args: &[String],
    stdout: &mut W,
    stderr: &mut E,
) -> i32 {
    match subcommand {
        "package" => {
            let sub = args.first().map(|s| s.to_ascii_lowercase()).unwrap_or_default();
            match sub.as_str() {
                "list" => crate::tool::run_package_list(&args[1..], stdout, stderr).await,
                "hash" | "sign-local" | "trust" => {
                    if !has_help_flag(&args[1..])
                        && updater_positional_args(&args[1..]).is_empty()
                    {
                        return emit_cli_error(
                            "package",
                            args,
                            "invalid_arguments",
                            &format!("mpt package {sub} <package-dir> [--strict]"),
                            2,
                            stdout,
                            stderr,
                        );
                    }
                    run_delegated("package", args, stdout, stderr).await
                }
                "" | "help" | "--help" | "-h" => {
                    write_line_tolerant(
                        stdout,
                        "mpt package <list|hash|sign-local|trust> [package-dir] [--include-disabled] [--strict] [--json]",
                    );
                    if sub.is_empty() { 2 } else { 0 }
                }
                other => emit_cli_error(
                    "package",
                    args,
                    "unknown_subcommand",
                    &format!("Unknown package subcommand '{other}'. Use list|hash|sign-local|trust."),
                    2,
                    stdout,
                    stderr,
                ),
            }
        }
        "pack" => emit_cli_error(
            "pack",
            args,
            "not_supported",
            "mpt pack is not yet supported by the pure-Rust mpt-updater CLI (no .NET ToolScaffolder fallback).",
            2,
            stdout,
            stderr,
        ),
        "install" => {
            if has_help_flag(args)
                || get_option(args, "--package-root").is_some()
                || get_option(args, "-PackageRoot").is_some()
            {
                return run_delegated("install", args, stdout, stderr).await;
            }
            let pos = updater_positional_args(args);
            if let Some(target) = pos.first().copied() {
                if target.to_ascii_lowercase().ends_with(".mpt.json") {
                    let abs = make_absolute_lossy(Path::new(target));
                    let abs_s = abs.to_string_lossy().into_owned();
                    return crate::tool::run_host_package_op(
                        "install", &abs_s, args, stdout, stderr,
                    )
                    .await;
                }
            }
            emit_cli_error(
                "install",
                args,
                "invalid_arguments",
                "mpt install requires --package-root <dir> --version <x.y.z> (for mpt-updater), or a <file.mpt.json> quick web panel path (for mpt-core). Built-in tools ship with the desktop app.",
                2,
                stdout,
                stderr,
            )
        }
        "uninstall" => {
            if has_help_flag(args) {
                return run_delegated("uninstall", args, stdout, stderr).await;
            }
            let pos = updater_positional_args(args);
            if let Some(pkg_id) = pos.first().copied() {
                if pkg_id.starts_with("custom.") && get_option(args, "--store-root").is_none() {
                    return crate::tool::run_host_package_op(
                        "uninstall", pkg_id, args, stdout, stderr,
                    )
                    .await;
                }
                return emit_cli_error(
                    "uninstall",
                    args,
                    "invalid_arguments",
                    "mpt-updater uninstall removes the desktop application (omit <package-id>). mpt-core only uninstalls custom.<id> web shortcuts; disable built-in tools with 'mpt module disable <id>'.",
                    2,
                    stdout,
                    stderr,
                );
            }
            run_delegated("uninstall", args, stdout, stderr).await
        }
        "update" => {
            if has_help_flag(args) {
                return run_delegated("update", args, stdout, stderr).await;
            }
            let pos = updater_positional_args(args);
            if !pos.is_empty()
                || get_option(args, "--package-root").is_some()
                || get_option(args, "-PackageRoot").is_some()
            {
                return emit_cli_error(
                    "update",
                    args,
                    "invalid_arguments",
                    "mpt-updater update is an alias for 'ota apply' (desktop OTA update), not a package-store install. Use 'mpt ota apply' or 'mpt install --package-root <dir> --version <x.y.z>'.",
                    2,
                    stdout,
                    stderr,
                );
            }
            run_delegated("update", args, stdout, stderr).await
        }
        "rollback" | "repair" => {
            if has_help_flag(args) {
                return run_delegated(subcommand, args, stdout, stderr).await;
            }
            let pos = updater_positional_args(args);
            let Some(pkg_id) = pos.first().copied() else {
                return emit_cli_error(
                    subcommand,
                    args,
                    "invalid_arguments",
                    &format!("mpt {subcommand} <package-id> [--store-root <dir>]"),
                    2,
                    stdout,
                    stderr,
                );
            };
            if pkg_id.starts_with("custom.") && get_option(args, "--store-root").is_none() {
                return crate::tool::run_host_package_op(subcommand, pkg_id, args, stdout, stderr)
                    .await;
            }
            run_delegated(subcommand, args, stdout, stderr).await
        }
        _ => run_delegated(subcommand, args, stdout, stderr).await,
    }
}

/// Delegates `ota`, `recover`, `install`, `uninstall`, `update`, `rollback`, `repair`, or `package`
/// to the sibling `mpt-updater` executable, streaming stderr progress lines live and validating
/// JSON output on exit code 0.
pub async fn run_delegated<W: Write + ?Sized, E: Write + ?Sized>(
    subcommand: &str,
    args: &[String],
    stdout: &mut W,
    stderr: &mut E,
) -> i32 {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."));
    let override_bin = std::env::var(UPDATER_BIN_ENV).ok();
    let Some(updater_bin) = resolve_updater_binary(&exe_dir, override_bin.as_deref()) else {
        let message = format!(
            "Sibling updater '{}' was not found next to mpt. Set {UPDATER_BIN_ENV} or install mpt-updater to run '{subcommand}'.",
            updater_file_name()
        );
        return emit_cli_error(subcommand, args, "updater_missing", &message, 3, stdout, stderr);
    };

    let env_data_root = std::env::var(mpt_protocol::DATA_ROOT_ENV).ok();
    let effective_env_root = env_data_root
        .as_deref()
        .and_then(|raw| resolve_data_root_from(None, Some(raw)).ok())
        .filter(|_| env_data_root.as_deref().is_some_and(|s| !s.trim().is_empty()))
        .map(|p| p.to_string_lossy().into_owned());
    let forwarded = build_updater_args_with_data_root(
        subcommand,
        args,
        effective_env_root.as_deref(),
    );

    let mut cmd = Command::new(&updater_bin);
    cmd.args(&forwarded)
        .stdin(Stdio::inherit())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => {
            let msg = format!(
                "Unable to start '{}' for '{subcommand}': {}",
                updater_bin.display(),
                redact(&err.to_string())
            );
            return emit_cli_error(
                subcommand,
                args,
                "updater_launch_failed",
                &msg,
                2,
                stdout,
                stderr,
            );
        }
    };

    let child_stdout = child.stdout.take();
    let child_stderr = child.stderr.take();
    let mut captured_stdout = String::new();

    let stdout_fut = async {
        if let Some(out_pipe) = child_stdout {
            let mut reader = BufReader::new(out_pipe);
            let mut buf = Vec::new();
            loop {
                buf.clear();
                match reader.read_until(b'\n', &mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let line = String::from_utf8_lossy(&buf);
                        let trimmed = line.trim_end_matches(['\r', '\n']);
                        write_line_tolerant(stdout, trimmed);
                        captured_stdout.push_str(&line);
                    }
                }
            }
        }
    };
    let stderr_fut = async {
        if let Some(err_pipe) = child_stderr {
            let mut reader = BufReader::new(err_pipe);
            let mut buf = Vec::new();
            loop {
                buf.clear();
                match reader.read_until(b'\n', &mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let line = String::from_utf8_lossy(&buf);
                        let trimmed = line.trim_end_matches(['\r', '\n']);
                        write_line_tolerant(stderr, trimmed);
                    }
                }
            }
        }
    };

    tokio::join!(stdout_fut, stderr_fut);

    let exit_code = match child.wait().await {
        Ok(status) => status.code().unwrap_or(1),
        Err(err) => {
            write_line_tolerant(
                stderr,
                &format!("Failed waiting for mpt-updater: {}", redact(&err.to_string())),
            );
            return 1;
        }
    };

    if exit_code == 0 && updater_expects_json(subcommand, &forwarded) {
        if let Err(err) = validate_updater_stdout(subcommand, &forwarded, &captured_stdout) {
            write_line_tolerant(stderr, &format!("Updater output validation failed: {err}"));
            return 1;
        }
    }

    exit_code
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn normalizes_ota_flags_and_preserves_other_subcommands() {
        let ota_args: Vec<String> = ["check", "-Channel", "nightly", "-Force", "-AllowUnsigned", "-y"]
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        assert_eq!(
            build_updater_args("ota", &ota_args),
            vec!["ota", "check", "--channel", "nightly", "--force", "--allow-unsigned", "--yes"]
        );
        assert_eq!(build_updater_args("ota", &[]), vec!["ota", "status"]);

        let pkg_args: Vec<String> = ["trust", "modules/demo", "--strict"]
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        assert_eq!(
            build_updater_args("package", &pkg_args),
            vec!["package", "trust", "modules/demo", "--strict"]
        );

        let ota_with_env = build_updater_args_with_data_root(
            "ota",
            &["check".to_owned(), "-LocalFeedPath=C:/f.json".to_owned()],
            Some("/tmp/mpt-data"),
        );
        assert_eq!(
            ota_with_env,
            vec!["ota", "check", "--feed=C:/f.json", "--data-root", "/tmp/mpt-data"]
        );

        let rollback_with_data = build_updater_args_with_data_root(
            "rollback",
            &["sample-pkg".to_owned(), "--data-root".to_owned(), "/tmp/mpt-data".to_owned()],
            None,
        );
        assert_eq!(rollback_with_data[0], "rollback");
        assert!(rollback_with_data.contains(&"--store-root".to_owned()));
        assert!(rollback_with_data.iter().any(|a| a.ends_with("packages")));
    }

    #[test]
    fn parses_updater_progress_and_validates_json_contracts() {
        let dl = parse_updater_progress_line(
            r#"{"event":"download-progress","file":"MyPowerTools-win-x64.zip","received":50,"total":100,"percent":50}"#,
        )
        .unwrap();
        assert_eq!(
            dl,
            UpdaterProgressLine::Download {
                file: "MyPowerTools-win-x64.zip".to_owned(),
                received: 50,
                total: Some(100),
                percent: Some(50),
            }
        );
        let stage = parse_updater_progress_line("[verify] signature ok").unwrap();
        assert_eq!(
            stage,
            UpdaterProgressLine::Stage {
                stage: "verify".to_owned(),
                message: "signature ok".to_owned(),
            }
        );

        assert!(updater_expects_json("ota", &["ota".to_owned(), "status".to_owned()]));
        assert!(updater_expects_json("package", &["package".to_owned(), "trust".to_owned(), "d".to_owned()]));
        assert!(!updater_expects_json("package", &["package".to_owned(), "hash".to_owned(), "d".to_owned()]));
        assert!(!updater_expects_json("ota", &["ota".to_owned(), "--help".to_owned()]));

        assert!(
            validate_updater_stdout(
                "package",
                &["package".to_owned(), "trust".to_owned(), "d".to_owned()],
                r#"{"trusted":true,"state":"verified"}"#,
            )
            .is_ok()
        );
        assert!(
            validate_updater_stdout(
                "package",
                &["package".to_owned(), "trust".to_owned(), "d".to_owned()],
                r#"{"trusted":false}"#,
            )
            .is_err()
        );
        assert!(
            validate_updater_stdout("rollback", &["rollback".to_owned(), "pkg".to_owned()], "not-json")
                .is_err()
        );
        assert!(
            validate_updater_stdout(
                "ota",
                &["ota".to_owned(), "check".to_owned()],
                r#"{"latestVersion":"1.2.3","available":true}"#,
            )
            .is_ok()
        );
    }

    #[tokio::test]
    async fn rejects_unsupported_legacy_pack_update_and_install_shapes() {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_package_command(
            "pack",
            &["tool".to_owned(), "demo".to_owned(), "--json".to_owned()],
            &mut out,
            &mut err,
        )
        .await;
        assert_eq!(code, 2);
        let parsed: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(parsed["ok"], false);
        assert_eq!(parsed["error"]["code"], "not_supported");

        let mut out = Vec::new();
        let code = run_package_command(
            "update",
            &["modules/demo".to_owned()],
            &mut out,
            &mut Vec::new(),
        )
        .await;
        assert_eq!(code, 2);

        let mut out = Vec::new();
        let code = run_package_command(
            "install",
            &["modules/demo".to_owned()],
            &mut out,
            &mut Vec::new(),
        )
        .await;
        assert_eq!(code, 2);

        let mut out = Vec::new();
        let code = run_package_command(
            "uninstall",
            &["built-in-pkg".to_owned()],
            &mut out,
            &mut Vec::new(),
        )
        .await;
        assert_eq!(code, 2);

        let mut out = Vec::new();
        let code = run_package_command(
            "package",
            &["trust".to_owned()],
            &mut out,
            &mut Vec::new(),
        )
        .await;
        assert_eq!(code, 2);

        let ps_args: Vec<String> = ["-RemoveData", "-Channel", "nightly", "-Force", "-y"]
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        assert!(updater_positional_args(&ps_args).is_empty());
        let with_id: Vec<String> = ["-DataRoot", "/tmp/d", "sample-pkg", "-DryRun"]
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        assert_eq!(updater_positional_args(&with_id), vec!["sample-pkg"]);
    }

    #[test]
    fn resolves_override_and_sibling_candidates() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("mpt-cli-updater-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let fake_bin = dir.join(updater_file_name());
        std::fs::write(&fake_bin, b"").unwrap();

        assert_eq!(resolve_updater_binary(&dir, None), Some(fake_bin.clone()));
        let override_cands = updater_candidates(&dir, Some("/custom/mpt-updater"));
        assert_eq!(override_cands, vec![PathBuf::from("/custom/mpt-updater")]);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
