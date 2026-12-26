use std::io::{self, BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::consent::{
    CloseTarget, NoopProcessController, ProcessController, classify_close_target,
};
use crate::engine::{
    EngineConfig, LocalInstallOptions, OtaEngine, ProgressEvent, UninstallOptions, UpdateOptions,
};
use crate::error::{Result, UpdaterError};
use crate::layout::{DistributionMode, current_runtime_identifier};
use crate::package_store::{
    PackageStore, PackageTrustPolicy, verify_package_trust, write_hash_manifest,
    write_local_signature_hook,
};
use crate::windows_ui::{InstallerUiConfig, InstallerUiOptions, run_windows_ui_with_options};

/// Parsed command-line request preserving legacy flags from
/// `MyPowerTools.Cli` (`Program.cs`, `MacOtaCommand.cs`), `InstallerArguments.cs`,
/// `ota-update.ps1`, `install-windows.ps1`, and `uninstall-windows.ps1`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliCommand {
    Status,
    Check,
    Apply,
    Install,
    Uninstall,
    Recover,
    Rollback { package_id: String },
    Repair { package_id: String },
    PackageHash { package_dir: PathBuf },
    PackageSignLocal { package_dir: PathBuf },
    PackageTrust { package_dir: PathBuf, strict: bool },
    Ui,
    Help,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedCli {
    pub command: CliCommand,
    pub channel: Option<String>,
    pub feed_source: Option<String>,
    pub download_base_url: Option<String>,
    pub install_root: Option<PathBuf>,
    pub data_root: Option<PathBuf>,
    pub state_root: Option<PathBuf>,
    pub package_root: Option<PathBuf>,
    pub store_root: Option<PathBuf>,
    pub public_key_hex: Option<String>,
    pub public_key_path: Option<PathBuf>,
    pub current_version: Option<String>,
    pub version: Option<String>,
    pub distribution_mode: DistributionMode,
    pub runtime_identifier: Option<String>,
    pub force: bool,
    pub allow_unsigned: bool,
    pub explicit_yes: bool,
    pub auto_update: bool,
    pub dry_run: bool,
    pub create_start_menu_shortcut: bool,
    pub create_desktop_shortcut: bool,
    pub enable_autostart: bool,
    pub start_runner: bool,
    pub open_app: bool,
    pub no_runtime_restart: bool,
    pub apply_deletes: bool,
    pub keep_backup: bool,
    pub skip_full_recovery: bool,
    pub remove_data: bool,
    pub excluded_pids: Vec<u32>,
    pub bootstrapped: bool,
    pub strict: bool,
    pub launch_ui: bool,
}

impl Default for ParsedCli {
    fn default() -> Self {
        Self {
            command: CliCommand::Status,
            channel: None,
            feed_source: None,
            download_base_url: None,
            install_root: None,
            data_root: None,
            state_root: None,
            package_root: None,
            store_root: None,
            public_key_hex: None,
            public_key_path: None,
            current_version: None,
            version: None,
            distribution_mode: DistributionMode::Full,
            runtime_identifier: None,
            force: false,
            allow_unsigned: false,
            explicit_yes: false,
            auto_update: false,
            dry_run: false,
            create_start_menu_shortcut: true,
            create_desktop_shortcut: false,
            enable_autostart: false,
            start_runner: true,
            open_app: true,
            no_runtime_restart: false,
            apply_deletes: true,
            keep_backup: false,
            skip_full_recovery: false,
            remove_data: false,
            excluded_pids: Vec::new(),
            bootstrapped: false,
            strict: false,
            launch_ui: false,
        }
    }
}

/// Parses CLI arguments (excluding `argv[0]`).
pub fn parse_args<I, S>(args: I) -> Result<ParsedCli>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let raw: Vec<String> = args.into_iter().map(Into::into).collect();
    let mut parsed = ParsedCli::default();

    let mut desktop_pos = false;
    let mut desktop_neg = false;
    let mut autostart_pos = false;
    let mut autostart_neg = false;
    let mut runner_pos = false;
    let mut runner_neg = false;

    let mut positionals: Vec<String> = Vec::new();
    let mut idx = 0usize;

    while idx < raw.len() {
        let arg = raw[idx].as_str();
        let next_val = |i: &mut usize, flag: &str| -> Result<String> {
            *i += 1;
            raw.get(*i).cloned().ok_or_else(|| {
                UpdaterError::InvalidArgument(format!("flag '{flag}' requires a value"))
            })
        };

        // Handle `--flag=value` forms for key options.
        if let Some((key, val)) = arg.split_once('=') {
            match key.to_ascii_lowercase().as_str() {
                "--channel" | "-channel" => parsed.channel = Some(val.to_owned()),
                "--feed" | "--feed-url" | "-feedurl" | "-localfeedpath" => {
                    parsed.feed_source = Some(val.to_owned())
                }
                "--download-base-url" | "-downloadbaseurl" | "-localpackageroot" => {
                    parsed.download_base_url = Some(val.to_owned())
                }
                "--app" | "--app-bundle" | "--install-dir" | "--install-root" | "-installdir"
                | "-installroot" => parsed.install_root = Some(PathBuf::from(val)),
                "--data-root" | "-dataroot" => parsed.data_root = Some(PathBuf::from(val)),
                "--state-root" | "-stateroot" => parsed.state_root = Some(PathBuf::from(val)),
                "--package-root" | "-packageroot" => parsed.package_root = Some(PathBuf::from(val)),
                "--store-root" => parsed.store_root = Some(PathBuf::from(val)),
                "--public-key-hex" | "-publickeyhex" => {
                    parsed.public_key_hex = Some(val.to_owned())
                }
                "--public-key-path" | "-publickeypath" => {
                    parsed.public_key_path = Some(PathBuf::from(val))
                }
                "--current-version" | "-currentversion" => {
                    parsed.current_version = Some(val.to_owned())
                }
                "--version" | "-version" => parsed.version = Some(val.to_owned()),
                "--distribution" | "-distribution" => {
                    parsed.distribution_mode = DistributionMode::parse(val)?
                }
                "--rid" => parsed.runtime_identifier = Some(val.to_owned()),
                "--exclude-pid" => {
                    let pid = val.parse::<u32>().map_err(|_| {
                        UpdaterError::InvalidArgument(format!("invalid pid '{val}'"))
                    })?;
                    parsed.excluded_pids.push(pid);
                }
                _ => {
                    return Err(UpdaterError::InvalidArgument(format!(
                        "unknown option '{arg}'"
                    )));
                }
            }
            idx += 1;
            continue;
        }

        match arg.to_ascii_lowercase().as_str() {
            "-h" | "--help" | "help" if positionals.is_empty() && raw.len() == 1 => {
                parsed.command = CliCommand::Help;
                return Ok(parsed);
            }
            "-h" | "--help" => {
                parsed.command = CliCommand::Help;
                return Ok(parsed);
            }
            "--channel" | "-channel" => parsed.channel = Some(next_val(&mut idx, arg)?),
            "--feed" | "--feed-url" | "-feedurl" | "-localfeedpath" => {
                parsed.feed_source = Some(next_val(&mut idx, arg)?)
            }
            "--download-base-url" | "-downloadbaseurl" | "-localpackageroot" => {
                parsed.download_base_url = Some(next_val(&mut idx, arg)?)
            }
            "--app" | "--app-bundle" | "--install-dir" | "--install-root" | "-installdir"
            | "-installroot" => parsed.install_root = Some(PathBuf::from(next_val(&mut idx, arg)?)),
            "--data-root" | "-dataroot" => {
                parsed.data_root = Some(PathBuf::from(next_val(&mut idx, arg)?))
            }
            "--state-root" | "-stateroot" => {
                parsed.state_root = Some(PathBuf::from(next_val(&mut idx, arg)?))
            }
            "--package-root" | "-packageroot" => {
                parsed.package_root = Some(PathBuf::from(next_val(&mut idx, arg)?))
            }
            "--store-root" => parsed.store_root = Some(PathBuf::from(next_val(&mut idx, arg)?)),
            "--public-key-hex" | "-publickeyhex" => {
                parsed.public_key_hex = Some(next_val(&mut idx, arg)?)
            }
            "--public-key-path" | "-publickeypath" => {
                parsed.public_key_path = Some(PathBuf::from(next_val(&mut idx, arg)?))
            }
            "--current-version" | "-currentversion" => {
                parsed.current_version = Some(next_val(&mut idx, arg)?)
            }
            "--version" | "-version" => parsed.version = Some(next_val(&mut idx, arg)?),
            "--distribution" | "-distribution" => {
                let v = next_val(&mut idx, arg)?;
                parsed.distribution_mode = DistributionMode::parse(&v)?;
            }
            "--rid" => parsed.runtime_identifier = Some(next_val(&mut idx, arg)?),
            "--exclude-pid" => {
                let val = next_val(&mut idx, arg)?;
                let pid = val
                    .parse::<u32>()
                    .map_err(|_| UpdaterError::InvalidArgument(format!("invalid pid '{val}'")))?;
                parsed.excluded_pids.push(pid);
            }
            "--force" | "-force" => parsed.force = true,
            "--allow-unsigned" | "-allowunsigned" => parsed.allow_unsigned = true,
            "--yes" | "-y" => parsed.explicit_yes = true,
            "--update" => parsed.auto_update = true,
            "--dry-run" | "-dryrun" => parsed.dry_run = true,
            "--no-start-menu-shortcut" | "-nostartmenushortcut" => {
                parsed.create_start_menu_shortcut = false
            }
            "--desktop-shortcut" | "-desktopshortcut" => {
                desktop_pos = true;
                parsed.create_desktop_shortcut = true;
            }
            "--no-desktop-shortcut" | "-nodesktopshortcut" => {
                desktop_neg = true;
                parsed.create_desktop_shortcut = false;
            }
            "--enable-autostart" | "-enableautostart" => {
                autostart_pos = true;
                parsed.enable_autostart = true;
            }
            "--no-autostart" | "-noautostart" => {
                autostart_neg = true;
                parsed.enable_autostart = false;
            }
            "--start-runner" | "-startrunner" => {
                runner_pos = true;
                parsed.start_runner = true;
            }
            "--no-start-runner" | "-nostartrunner" => {
                runner_neg = true;
                parsed.start_runner = false;
            }
            "--no-open-app" | "-noopenapp" => parsed.open_app = false,
            "--no-runtime-restart" | "-noruntimerestart" => parsed.no_runtime_restart = true,
            "--no-apply-deletes" | "-noapplydeletes" => parsed.apply_deletes = false,
            "--keep-backup" | "-keepbackup" => parsed.keep_backup = true,
            "--skip-full-recovery" | "-skipfullrecoveryonhealthfailure" => {
                parsed.skip_full_recovery = true
            }
            "--remove-data" | "-removedata" => parsed.remove_data = true,
            "--bootstrapped" => parsed.bootstrapped = true,
            "--strict" => parsed.strict = true,
            "--ui" => parsed.launch_ui = true,
            "--no-ui" => parsed.launch_ui = false,
            "--json" => {}
            other if other.starts_with('-') => {
                return Err(UpdaterError::InvalidArgument(format!(
                    "unknown option '{arg}'"
                )));
            }
            _ => positionals.push(arg.to_owned()),
        }
        idx += 1;
    }

    if desktop_pos && desktop_neg {
        return Err(UpdaterError::InvalidArgument(
            "--desktop-shortcut and --no-desktop-shortcut cannot be used together".to_owned(),
        ));
    }
    if autostart_pos && autostart_neg {
        return Err(UpdaterError::InvalidArgument(
            "--enable-autostart and --no-autostart cannot be used together".to_owned(),
        ));
    }
    if runner_pos && runner_neg {
        return Err(UpdaterError::InvalidArgument(
            "--start-runner and --no-start-runner cannot be used together".to_owned(),
        ));
    }

    // Handle optional `ota` prefix for parity with `mpt ota check|apply|status`.
    let effective: Vec<&str> = match positionals.first().map(String::as_str) {
        Some("ota") => positionals[1..].iter().map(String::as_str).collect(),
        _ => positionals.iter().map(String::as_str).collect(),
    };

    parsed.command = match effective.as_slice() {
        [] if parsed.launch_ui => CliCommand::Ui,
        [] => CliCommand::Status,
        ["status"] => CliCommand::Status,
        ["check"] => CliCommand::Check,
        ["apply"] | ["update"] | ["upgrade"] => {
            if parsed.launch_ui {
                CliCommand::Ui
            } else {
                CliCommand::Apply
            }
        }
        ["install"] => {
            if parsed.launch_ui {
                CliCommand::Ui
            } else {
                CliCommand::Install
            }
        }
        ["uninstall"] => CliCommand::Uninstall,
        ["recover"] => CliCommand::Recover,
        ["ui"] => CliCommand::Ui,
        ["help"] => CliCommand::Help,
        ["rollback", pkg_id] => CliCommand::Rollback {
            package_id: (*pkg_id).to_owned(),
        },
        ["repair", pkg_id] => CliCommand::Repair {
            package_id: (*pkg_id).to_owned(),
        },
        ["package", "hash", dir] => CliCommand::PackageHash {
            package_dir: PathBuf::from(dir),
        },
        ["package", "sign-local", dir] => CliCommand::PackageSignLocal {
            package_dir: PathBuf::from(dir),
        },
        ["package", "trust", dir] => CliCommand::PackageTrust {
            package_dir: PathBuf::from(dir),
            strict: parsed.strict,
        },
        other => {
            return Err(UpdaterError::InvalidArgument(format!(
                "unknown command '{}'; run 'mpt-updater --help'",
                other.join(" ")
            )));
        }
    };

    Ok(parsed)
}

/// Execution context injected by `main()` or deterministic tests.
pub struct CliContext<'a> {
    pub default_install_root: PathBuf,
    pub default_data_root: PathBuf,
    pub default_store_root: PathBuf,
    pub is_interactive: bool,
    pub close_targets: Vec<CloseTarget>,
    pub stdout: &'a mut dyn Write,
    pub stderr: &'a mut dyn Write,
    pub read_line: &'a mut dyn FnMut() -> Result<String>,
}

/// Builds platform default install/data/store directories without mutating process env.
pub fn default_roots() -> (PathBuf, PathBuf, PathBuf) {
    #[cfg(windows)]
    {
        let local = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\MyPowerTools"));
        let install = local.join("Programs").join("MyPowerTools");
        let data = local.join("MyPowerTools");
        let store = data.join("packages");
        (install, data, store)
    }
    #[cfg(target_os = "macos")]
    {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/tmp"));
        let install = home.join("Applications").join("MyPowerTools.app");
        let data = home
            .join("Library")
            .join("Application Support")
            .join("MyPowerTools");
        let store = data.join("packages");
        (install, data, store)
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/tmp"));
        let install = home.join(".local").join("share").join("MyPowerTools");
        let data = home.join(".config").join("MyPowerTools");
        let store = data.join("packages");
        (install, data, store)
    }
}

/// Runs the CLI from process arguments, returning a process exit code.
pub fn run_from_env() -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (install, data, store) = default_roots();
    let interactive = io::stdin().is_terminal();
    let mut stdout = io::stdout();
    let mut stderr = io::stderr();
    let mut reader = || -> Result<String> {
        let mut line = String::new();
        io::stdin().lock().read_line(&mut line)?;
        Ok(line)
    };
    let mut ctx = CliContext {
        default_install_root: install,
        default_data_root: data,
        default_store_root: store,
        is_interactive: interactive,
        close_targets: Vec::new(),
        stdout: &mut stdout,
        stderr: &mut stderr,
        read_line: &mut reader,
    };

    let run = || -> Result<i32> {
        let parsed = parse_args(args.iter().cloned())?;
        if let Some(exit) = crate::handoff::handoff(&args, &parsed, &ctx.default_install_root)? {
            return Ok(exit);
        }
        let controller = crate::reopen::ReopeningController::new();
        let result = run_cli_with_controller(args, &mut ctx, &controller);
        // A failed rollback may have left a partial install on disk.
        // The transaction writes its marker inside its own subdirectory.
        if !matches!(&result, Err(UpdaterError::RollbackFailed { .. })) {
            let restore =
                controller.restore(&parsed, &ctx.default_install_root, &ctx.default_data_root);
            if result.is_ok() {
                restore?;
            }
        }
        result
    };
    match run() {
        Ok(code) => code,
        Err(err) => {
            let _ = writeln!(io::stderr(), "error: {err}");
            exit_code_for_error(&err)
        }
    }
}

pub fn exit_code_for_error(err: &UpdaterError) -> i32 {
    match err {
        UpdaterError::InvalidArgument(_) => 2,
        UpdaterError::NotFound(_) | UpdaterError::NetworkDisabled(_) => 3,
        _ => 1,
    }
}

/// Executes a parsed command using `NoopProcessController` (no external process side effects).
pub fn run_cli<I, S>(args: I, ctx: &mut CliContext<'_>) -> Result<i32>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    run_cli_with_controller(args, ctx, &NoopProcessController)
}

/// Executes a parsed command using the provided `ProcessController` for scanning and
/// stopping consented target processes.
pub fn run_cli_with_controller<I, S>(
    args: I,
    ctx: &mut CliContext<'_>,
    controller: &dyn ProcessController,
) -> Result<i32>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let parsed = parse_args(args)?;
    if parsed.command == CliCommand::Help {
        write_help(ctx.stdout)?;
        return Ok(0);
    }

    let install_root = parsed
        .install_root
        .clone()
        .unwrap_or_else(|| ctx.default_install_root.clone());
    let data_root = parsed
        .data_root
        .clone()
        .unwrap_or_else(|| ctx.default_data_root.clone());
    let state_root = parsed
        .state_root
        .clone()
        .unwrap_or_else(|| data_root.join("ota-state"));
    let store_root = parsed
        .store_root
        .clone()
        .unwrap_or_else(|| ctx.default_store_root.clone());

    let mut cfg = EngineConfig::new(install_root, data_root);
    cfg.state_root = state_root;
    cfg.distribution_mode = parsed.distribution_mode;
    if let Some(rid) = parsed.runtime_identifier.clone() {
        cfg.runtime_identifier = rid;
    }

    let engine = OtaEngine::offline(cfg.clone());
    let stderr_ptr = &mut *ctx.stderr;
    let mut progress = |ev: ProgressEvent| {
        let _ = writeln!(stderr_ptr, "{}", ev.to_stderr_line());
    };

    match parsed.command {
        CliCommand::Help => unreachable!(),
        CliCommand::Status => {
            let status = engine.status();
            write_json(ctx.stdout, &status)?;
            Ok(0)
        }
        CliCommand::Check => {
            let opts = UpdateOptions {
                channel: parsed.channel,
                feed_source: parsed.feed_source,
                download_base_url: parsed.download_base_url,
                public_key_hex: parsed.public_key_hex,
                public_key_path: parsed.public_key_path,
                current_version_override: parsed.current_version,
                allow_unsigned: parsed.allow_unsigned,
                force: parsed.force,
                ..UpdateOptions::default()
            };
            let outcome = engine.check(&opts, &mut progress)?;
            write_json(ctx.stdout, &outcome.report)?;
            Ok(0)
        }
        CliCommand::Apply => {
            let opts = UpdateOptions {
                channel: parsed.channel,
                feed_source: parsed.feed_source,
                download_base_url: parsed.download_base_url,
                public_key_hex: parsed.public_key_hex,
                public_key_path: parsed.public_key_path,
                current_version_override: parsed.current_version,
                allow_unsigned: parsed.allow_unsigned,
                force: parsed.force,
                explicit_yes: parsed.explicit_yes,
                is_interactive: ctx.is_interactive,
                apply_deletes: parsed.apply_deletes,
                keep_backup: parsed.keep_backup,
                skip_full_recovery_on_health_failure: parsed.skip_full_recovery,
            };
            let report = engine.apply_with_controller(
                &opts,
                ctx.close_targets.clone(),
                &parsed.excluded_pids,
                controller,
                || (ctx.read_line)(),
                &mut progress,
            )?;
            write_json(ctx.stdout, &report)?;
            Ok(if report.success { 0 } else { 1 })
        }
        CliCommand::Install => {
            let package_root = parsed.package_root.ok_or_else(|| {
                UpdaterError::InvalidArgument("install requires --package-root <dir>".to_owned())
            })?;
            let version = parsed.version.ok_or_else(|| {
                UpdaterError::InvalidArgument("install requires --version <x.y.z>".to_owned())
            })?;
            let opts = LocalInstallOptions {
                package_root,
                version,
                channel: parsed.channel.unwrap_or_else(|| "stable".to_owned()),
                force: parsed.force,
                dry_run: parsed.dry_run,
                keep_backup: parsed.keep_backup,
                create_desktop_shortcut: parsed.create_desktop_shortcut,
                create_start_menu_shortcut: parsed.create_start_menu_shortcut,
                enable_autostart: parsed.enable_autostart,
                explicit_yes: parsed.explicit_yes,
                is_interactive: ctx.is_interactive,
            };
            let report = engine.install_local_package_with_controller(
                &opts,
                &ctx.close_targets,
                &parsed.excluded_pids,
                controller,
                || (ctx.read_line)(),
                &mut progress,
            )?;
            write_json(ctx.stdout, &report)?;
            Ok(0)
        }
        CliCommand::Uninstall => {
            let report = engine.uninstall(&UninstallOptions {
                remove_data: parsed.remove_data,
                force_custom_path: parsed.force,
                dry_run: parsed.dry_run,
            })?;
            write_json(ctx.stdout, &report)?;
            Ok(0)
        }
        CliCommand::Recover => {
            let report = engine.recover()?;
            write_json(ctx.stdout, &report)?;
            Ok(0)
        }
        CliCommand::Rollback { package_id } => {
            let store = PackageStore::new(store_root)?;
            let res = store.rollback(&package_id)?;
            write_json(
                ctx.stdout,
                &serde_json::json!({
                    "success": res.success,
                    "packageId": res.package_id,
                    "targetPath": res.target_path.display().to_string(),
                    "issues": res.issues,
                }),
            )?;
            Ok(if res.success { 0 } else { 1 })
        }
        CliCommand::Repair { package_id } => {
            let store = PackageStore::new(store_root)?;
            let issues = store.repair(&package_id)?;
            let ok = issues.iter().all(|i| i.severity != "error");
            write_json(
                ctx.stdout,
                &serde_json::json!({
                    "success": ok,
                    "packageId": package_id,
                    "issues": issues,
                }),
            )?;
            Ok(if ok { 0 } else { 1 })
        }
        CliCommand::PackageHash { package_dir } => {
            let path = write_hash_manifest(&package_dir, None, &[])?;
            writeln!(ctx.stdout, "{}", path.display())?;
            Ok(0)
        }
        CliCommand::PackageSignLocal { package_dir } => {
            let signer = std::env::var("USERNAME")
                .or_else(|_| std::env::var("USER"))
                .unwrap_or_else(|_| "local".to_owned());
            let path = write_local_signature_hook(&package_dir, None, &signer)?;
            writeln!(ctx.stdout, "{}", path.display())?;
            Ok(0)
        }
        CliCommand::PackageTrust {
            package_dir,
            strict,
        } => {
            let policy = if strict {
                PackageTrustPolicy::STRICT_SIGNED
            } else {
                PackageTrustPolicy::LOCAL_DEVELOPMENT
            };
            let report = verify_package_trust(&package_dir, policy)?;
            let trusted = report.is_trusted();
            write_json(
                ctx.stdout,
                &serde_json::json!({
                    "packageId": report.package_id,
                    "version": report.version,
                    "policy": report.policy,
                    "state": report.state,
                    "trusted": trusted,
                    "hashManifest": report.hash_manifest_path,
                    "signaturePath": report.signature_path,
                    "issues": report.issues,
                }),
            )?;
            Ok(if trusted { 0 } else { 1 })
        }
        CliCommand::Ui => {
            let ui_cfg = InstallerUiConfig {
                engine_config: cfg,
                channel: parsed.channel.unwrap_or_else(|| "stable".to_owned()),
                feed_source: parsed.feed_source,
                package_root: parsed.package_root,
                target_version: parsed.version,
                allow_unsigned: parsed.allow_unsigned,
                force: parsed.force,
                auto_update: parsed.auto_update,
                close_targets: ctx.close_targets.clone(),
            };
            let ui_opts = InstallerUiOptions {
                excluded_pids: parsed.excluded_pids,
                public_key_hex: parsed.public_key_hex,
                public_key_path: parsed.public_key_path,
                download_base_url: parsed.download_base_url,
                current_version_override: parsed.current_version,
                keep_backup: parsed.keep_backup,
                apply_deletes: parsed.apply_deletes,
                skip_full_recovery_on_health_failure: parsed.skip_full_recovery,
                create_desktop_shortcut: parsed.create_desktop_shortcut,
                create_start_menu_shortcut: parsed.create_start_menu_shortcut,
                enable_autostart: parsed.enable_autostart,
            };
            run_windows_ui_with_options(ui_cfg, ui_opts)?;
            Ok(0)
        }
    }
}

/// Helper exposed for callers that classify process lists into `CloseTarget`s.
pub fn classify_process_list(
    entries: &[(&str, &str, &str)],
    install_root: &Path,
) -> Vec<CloseTarget> {
    let mut found = Vec::new();
    for (name, exe, cmd) in entries {
        if let Some(target) = classify_close_target(name, exe, cmd, install_root)
            && !found.iter().any(|t: &CloseTarget| t.id == target.id)
        {
            found.push(target);
        }
    }
    found
}

fn write_json<T: Serialize>(writer: &mut dyn Write, value: &T) -> Result<()> {
    let text = serde_json::to_string_pretty(value)?;
    writeln!(writer, "{text}")?;
    Ok(())
}

fn write_help(writer: &mut dyn Write) -> Result<()> {
    writeln!(
        writer,
        "Usage: mpt-updater <command> [options]

Commands:
  status                        Show installed release, layout state, and last OTA reports
  check                         Verify feed schema & Ed25519 signature and check version
  apply | update | upgrade      Apply verified feed update with consent, backup & rollback
  install                       Install or migrate from --package-root and --version
  uninstall                     Uninstall install root (retains user data unless --remove-data)
  recover                       Recover interrupted swap/rollback transactions
  rollback <package-id>         Restore a package from its .rollback backup
  repair <package-id>           Verify integrity & trust of an installed package
  package hash <dir>            Write shared/package.hashes.json
  package sign-local <dir>      Write unsigned local development signature hook
  package trust <dir>           Verify package integrity and trust [--strict]
  ui                            Launch native CPUI (=0.4.3) Windows installer/upgrader UI

Options (kebab-case and PowerShell PascalCase aliases accepted):
  --channel, -Channel <name>            stable | nightly | local
  --feed, --feed-url, -FeedUrl <src>    Local feed path or file:// URI
  --download-base-url <dir|url>         Asset directory override
  --install-dir, --install-root, --app  Target installation directory
  --data-root, -DataRoot <dir>          User data root (retained by default)
  --state-root, -StateRoot <dir>        OTA state directory
  --package-root, -PackageRoot <dir>    Local staged binary directory for install
  --store-root <dir>                    Package store directory
  --public-key-hex <64-hex>             Trusted Ed25519 public key override
  --public-key-path <file>              Trusted Ed25519 public key file
  --current-version <x.y.z>             Override detected current version
  --version <x.y.z>                     Target version for local install
  --distribution full|web               Distribution mode (web is win-x64 only)
  --rid <rid>                           Runtime identifier override (default: {rid})
  --force, -Force                       Allow reinstall or downgrade override
  --allow-unsigned, -AllowUnsigned      Permit unsigned local/dev feeds
  --yes, -y                             Confirm consent non-interactively
  --update                              Mark UI flow as in-app update
  --dry-run, -DryRun                    Plan without mutating disk
  --desktop-shortcut / --no-desktop-shortcut
  --enable-autostart / --no-autostart
  --start-runner / --no-start-runner
  --no-start-menu-shortcut
  --no-open-app
  --no-runtime-restart
  --no-apply-deletes
  --keep-backup
  --skip-full-recovery
  --remove-data                         Delete user data on uninstall (strictly guarded)
  --exclude-pid <pid>                   Process id excluded from close targets
  --bootstrapped                        Running from copied bootstrap updater
  --strict                              Enforce strict signed package trust policy
  --ui / --no-ui                        Launch or suppress CPUI installer window
  -h, --help                            Show this help text",
        rid = current_runtime_identifier()
    )?;
    Ok(())
}
