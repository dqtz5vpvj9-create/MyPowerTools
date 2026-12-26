//! Pure-Rust MyPowerTools CLI (`mpt`) library and dispatcher.
//!
//! Covers runtime/module control, streaming command execution and cancellation, ServiceManager
//! control, diagnostics/doctor, DDNS, transfer CLI, broker audit, external tool discovery
//! (`tool.json`, `*.mpt.json`, bounded opt-in `native`/`stdio-jsonrpc`), and delegation of
//! OTA/package lifecycle commands to the sibling Rust `mpt-updater` binary.

pub mod args;
pub mod broker;
pub mod commands;
pub mod ddns;
pub mod diagnostics;
pub mod ipc_clients;
pub mod jsonc;
pub mod migration;
pub mod module;
pub mod paths;
pub mod redact;
pub mod runner;
pub mod scaffold;
pub mod secrets;
pub mod service;
pub mod settings;
pub mod stdio_jsonrpc;
pub mod time_util;
pub mod tool;
pub mod tools;
pub mod transfer;
pub mod updater;
pub mod validate;

use args::write_line_tolerant;
use paths::find_repository_root;
use std::io::Write;
use std::path::PathBuf;

/// Dispatches `mpt <command> [options]` and returns the process exit code.
pub async fn run<W: Write + ?Sized, E: Write + ?Sized>(
    args: &[String],
    stdout: &mut W,
    stderr: &mut E,
) -> i32 {
    let start_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(std::path::Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."));
    let repo_root = find_repository_root(&start_dir);
    run_with_repo_root(args, &repo_root, stdout, stderr).await
}

/// Dispatches `mpt <command> [options]` with an explicit repository/install root.
pub async fn run_with_repo_root<W: Write + ?Sized, E: Write + ?Sized>(
    args: &[String],
    repo_root: &std::path::Path,
    stdout: &mut W,
    stderr: &mut E,
) -> i32 {
    let mut command = args.first().map(String::as_str).unwrap_or("help");
    if command == "--help" || command == "-h" {
        command = "help";
    }
    let rest = args.get(1..).unwrap_or(&[]);

    match command {
        "transfer" => transfer::run_transfer(rest, stdout, stderr).await,
        "secrets" => secrets::run_secrets(rest, stdout, stderr),
        "migrate" => migration::run_migration(rest, stdout, stderr),
        "create" => scaffold::run_create(rest, stdout, stderr),
        "validate" => validate::run_validate(rest, repo_root, stdout, stderr),
        "inspect" => validate::run_inspect(rest, repo_root, stdout, stderr),
        "run" => commands::run_command(rest, stdout, stderr).await,
        "package" | "pack" | "install" | "uninstall" | "update" | "ota" | "recover"
        | "rollback" | "repair" => updater::run_package_command(command, rest, stdout, stderr).await,
        "tool" => tool::run_tool(rest, repo_root, stdout, stderr).await,
        "settings" => settings::run_settings(rest, stdout, stderr).await,
        "ddns" => ddns::run_ddns(rest, repo_root, stdout, stderr).await,
        "runner" => runner::run_runner(rest, stdout, stderr).await,
        "module" => module::run_module(rest, repo_root, stdout, stderr).await,
        "service" => service::run_service(rest, stdout, stderr).await,
        "broker" => broker::run_broker(rest, stdout, stderr).await,
        "diagnostics" => diagnostics::run_diagnostics(rest, repo_root, stdout, stderr).await,
        "doctor" => diagnostics::run_doctor(rest, repo_root, stdout, stderr).await,
        "ui" => {
            write_line_tolerant(
                stderr,
                "mpt ui visual testing is not bundled in the pure-Rust CLI (no .NET runtime fallback).",
            );
            2
        }
        "help" => print_help(stdout, 0),
        _ => print_help(stdout, 2),
    }
}

/// Prints CLI usage matching the legacy `MyPowerTools.Cli` command layout.
pub fn print_help<W: Write + ?Sized>(stdout: &mut W, exit_code: i32) -> i32 {
    let lines = [
        "Usage: mpt <command> [options]",
        "",
        "Tool Development:",
        "  create tool       --type web|dotnet|native|headless --id <id> --output <dir>",
        "  validate tool     <dir|file>",
        "  pack tool         <dir> [--output <file.mptpkg>] (not yet supported by mpt-updater)",
        "  validate          <package-dir> [--schemas <schema-dir>]",
        "  validate contracts [package-root] [--schemas <schema-dir>] [--data-root <dir>]",
        "  validate abi      --host <RunnerDir> [--shell <ShellDir>] --modules <ModulesDir> (retired)",
        "  inspect           <package-dir> [--json]",
        "  migrate           --from <legacy-dir> --data-root <target-dir> [--apply] [--json]",
        "",
        "Package Management (mpt-updater CLI and live HostControl for custom.*.mpt.json):",
        "  install           --package-root <dir> --version <x.y.z> | <file.mpt.json>",
        "  uninstall         [--remove-data] | custom.<id>",
        "  update            (OTA apply alias; use install --package-root for staged dirs)",
        "  recover           Recover interrupted OTA swap/rollback transactions",
        "  rollback          <package-id> [--store-root <dir>]",
        "  repair            <package-id> [--store-root <dir>]",
        "  package list      [--include-disabled] [--json]",
        "  package hash      <package-dir>",
        "  package sign-local <package-dir>",
        "  package trust     <package-dir> [--strict]",
        "  ota               check|apply|status [--channel <channel>] [--force] [--allow-unsigned] [--yes]",
        "",
        "Runtime & Services:",
        "  transfer          status|devices|conversations|send|receipts|wait|cancel|pair|join|invite|public|cloud|drop [--json]",
        "                    Uses the running Runner; MPT_HOSTCONTROL_ENDPOINT, MPT_ENDPOINT_ADDRESS, MPT_DATA_ROOT set defaults.",
        "  run               <command-id> [--args <json>|--args-file <path>] [--no-stream] [--timeout <sec>] [--json]",
        "                    --cancel <invocation-id> | --tool <dir|file> --allow-stdio-exec",
        "  tool              list|get|refresh|commands [id|query] [--include-disabled] [--include-dynamic] [--json]",
        "  settings          schema|get|set <module-id> [--expected-revision <rev> --patch <json>|--patch-file <path>] [--json]",
        "  module            list|detail|enable|disable <module-id> [--include-disabled] [--json]",
        "                    Uses the running Runner. --modules or --data-root selects an offline profile.",
        "  service           list|status|start|stop|restart|reload|shutdown|quiesce|logs [unit-id] [--tool <id>] [--state <state>] [--tail <n>] [--json]",
        "                    Uses MPT_SERVICEMANAGER_ENDPOINT and --endpoint-address/--service-endpoint.",
        "  runner ping       Check the running HostControl endpoint without starting a host.",
        "  runner autostart  [status|enable|disable] [--id <id>] [--dry-run]",
        "  runner process    <restart|pause|resume> <transport-kind> <pool-key>|.",
        "",
        "Network & Security:",
        "  ddns              status|update|list|watch [--config <path>] [--force] [--override-ip <ip>]",
        "  secrets import    --stdin (Linux validation)",
        "  broker audit      [--limit <n>] [--module <id>] [--action <id>] [--json]",
        "  broker secret     self-test [--module <id>] [--name <name>]",
        "  broker portproxy  list|apply|remove",
        "",
        "Diagnostics:",
        "  diagnostics       [--modules <package-root>] [--data-root <dir>] [--json]",
        "  doctor            [--modules <package-root>] [--data-root <dir>] [--json]",
        "",
        "Run 'mpt <command> --help' for more information on a specific command.",
    ];
    for line in lines {
        write_line_tolerant(stdout, line);
    }
    exit_code
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn help_and_unknown_command_exit_codes_match_legacy() {
        let root = std::env::temp_dir();
        let mut out = Vec::new();
        assert_eq!(run_with_repo_root(&["--help".to_owned()], &root, &mut out, &mut Vec::new()).await, 0);
        assert!(String::from_utf8(out).unwrap().contains("Usage: mpt <command> [options]"));

        assert_eq!(run_with_repo_root(&["-h".to_owned()], &root, &mut Vec::new(), &mut Vec::new()).await, 0);
        assert_eq!(run_with_repo_root(&["no-such-cmd".to_owned()], &root, &mut Vec::new(), &mut Vec::new()).await, 2);
        assert_eq!(run_with_repo_root(&["ui".to_owned()], &root, &mut Vec::new(), &mut Vec::new()).await, 2);
    }
}
