//! Compatibility CLI router for `mpt-broker`.
//!
//! Only the seven explicitly declared subcommands are accepted; there is NO arbitrary
//! command execution surface. Unrecognized commands exit with code `2`.

use std::path::PathBuf;

use crate::audit::AuditLog;
use crate::file_handles::{SystemFileHandleDiagnosticExecutor, SystemFileHandleExecutionContext};
use crate::lag_cleaner::{LocalLagCleanerCleanupExecutor, LocalLagCleanerExecutionContext};
use crate::nssm::{NssmExecutionContext, NssmServiceApprovalExecutor};
use crate::portproxy::{AdbPortProxyApprovalExecutionContext, AdbPortProxyApprovalExecutor};
use crate::protected::{current_executable_path, default_data_root, is_protected_location};
use crate::task_installer::WindowsInputRemapTaskInstaller;

/// Parsed compatibility CLI command route.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrokerRoute {
    InputRemapInstall { data_root: PathBuf, source: PathBuf },
    InputRemapUninstall { data_root: PathBuf },
    InputRemapRun { data_root: PathBuf },
    PortProxyExecute { args: Vec<String> },
    DiagnosticsFileHandles { args: Vec<String> },
    CleanupLocalLagCleaner { args: Vec<String> },
    NssmServiceExecute { args: Vec<String> },
}

/// Parses legacy-compatible CLI arguments strictly. Returns `None` for any unknown or
/// malformed route (exit code `2`).
pub fn parse_route(
    args: &[String],
    env_data_root: Option<&str>,
    default_root: PathBuf,
) -> Option<BrokerRoute> {
    if args.len() < 2 {
        return None;
    }
    let first = args[0].as_str();
    let second = args[1].as_str();
    let rest = &args[2..];

    if first.eq_ignore_ascii_case("input-remap") && second.eq_ignore_ascii_case("install") {
        let source = get_option_ci(rest, "--source")?;
        if source.trim().is_empty() || source.contains('\0') {
            return None;
        }
        let data_root = parse_optional_data_root(rest, &default_root)?;
        if !only_allowed_flags(rest, &["--source", "--data-root"]) {
            return None;
        }
        return Some(BrokerRoute::InputRemapInstall {
            data_root,
            source: PathBuf::from(source),
        });
    }

    if first.eq_ignore_ascii_case("input-remap") && second.eq_ignore_ascii_case("uninstall") {
        let data_root = parse_optional_data_root(rest, &default_root)?;
        if !only_allowed_flags(rest, &["--data-root"]) {
            return None;
        }
        return Some(BrokerRoute::InputRemapUninstall { data_root });
    }

    if first.eq_ignore_ascii_case("input-remap") && second.eq_ignore_ascii_case("win-space-shift") {
        let fallback_root = env_data_root
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or(default_root);
        let data_root = parse_optional_data_root(rest, &fallback_root)?;
        if !only_allowed_flags(rest, &["--data-root"]) {
            return None;
        }
        return Some(BrokerRoute::InputRemapRun { data_root });
    }

    if first.eq_ignore_ascii_case("portproxy") && second.eq_ignore_ascii_case("execute-request") {
        return Some(BrokerRoute::PortProxyExecute {
            args: rest.to_vec(),
        });
    }

    if first.eq_ignore_ascii_case("diagnostics") && second.eq_ignore_ascii_case("file-handles") {
        return Some(BrokerRoute::DiagnosticsFileHandles {
            args: rest.to_vec(),
        });
    }

    if first.eq_ignore_ascii_case("cleanup") && second.eq_ignore_ascii_case("local-lag-cleaner") {
        return Some(BrokerRoute::CleanupLocalLagCleaner {
            args: rest.to_vec(),
        });
    }

    if first.eq_ignore_ascii_case("nssm-service") && second.eq_ignore_ascii_case("execute-request")
    {
        return Some(BrokerRoute::NssmServiceExecute {
            args: rest.to_vec(),
        });
    }

    None
}

/// Dispatches CLI arguments matching `MyPowerTools.ElevatedBroker/Program.cs`.
pub fn dispatch(args: &[String]) -> i32 {
    let env_root = std::env::var("MPT_DATA_ROOT").ok();
    let Some(route) = parse_route(args, env_root.as_deref(), default_data_root()) else {
        return 2;
    };

    match route {
        BrokerRoute::InputRemapInstall { data_root, source } => {
            WindowsInputRemapTaskInstaller::install(&data_root, &source)
        }
        BrokerRoute::InputRemapUninstall { data_root } => {
            WindowsInputRemapTaskInstaller::uninstall(&data_root)
        }
        BrokerRoute::InputRemapRun { data_root } => {
            if mpt_remap::run_blocking(&data_root).is_ok() {
                0
            } else {
                1
            }
        }
        BrokerRoute::PortProxyExecute { args } => {
            let Ok(audit) = open_broker_audit_log() else {
                return 4;
            };
            let Ok(ctx) = AdbPortProxyApprovalExecutionContext::create_default() else {
                return 4;
            };
            AdbPortProxyApprovalExecutor::execute(&args, &audit, &ctx)
        }
        BrokerRoute::DiagnosticsFileHandles { args } => {
            let Ok(audit) = open_broker_audit_log() else {
                return 3;
            };
            let Ok(ctx) = SystemFileHandleExecutionContext::create_default() else {
                return 3;
            };
            SystemFileHandleDiagnosticExecutor::execute(&args, &audit, &ctx)
        }
        BrokerRoute::CleanupLocalLagCleaner { args } => {
            let Ok(audit) = open_broker_audit_log() else {
                return 3;
            };
            let Ok(ctx) = LocalLagCleanerExecutionContext::create_default() else {
                return 3;
            };
            LocalLagCleanerCleanupExecutor::execute(&args, &audit, &ctx)
        }
        BrokerRoute::NssmServiceExecute { args } => {
            let Ok(audit) = open_broker_audit_log() else {
                return 5;
            };
            let Ok(ctx) = NssmExecutionContext::create_default() else {
                return 5;
            };
            NssmServiceApprovalExecutor::execute(&args, &audit, &ctx)
        }
    }
}

fn open_broker_audit_log() -> Result<AuditLog, crate::audit::AuditError> {
    let exe = current_executable_path().map_err(crate::audit::AuditError::Io)?;
    let broker_root = exe
        .parent()
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let audit_path = broker_root.join("Audit").join("broker-audit.jsonl");
    let protected_root = if is_protected_location(&exe).is_ok() {
        Some(broker_root.as_path())
    } else {
        None
    };
    AuditLog::new(audit_path, protected_root)
}

fn get_option_ci<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    let idx = args.iter().position(|a| a.eq_ignore_ascii_case(name))?;
    args.get(idx + 1).map(String::as_str)
}

fn parse_optional_data_root(args: &[String], fallback: &PathBuf) -> Option<PathBuf> {
    let Some(idx) = args
        .iter()
        .position(|a| a.eq_ignore_ascii_case("--data-root"))
    else {
        return Some(fallback.clone());
    };
    let val = args.get(idx + 1)?;
    if val.trim().is_empty() || val.contains('\0') {
        return None;
    }
    Some(PathBuf::from(val))
}

fn only_allowed_flags(args: &[String], allowed: &[&str]) -> bool {
    let mut i = 0usize;
    while i < args.len() {
        let flag = args[i].as_str();
        if !allowed.iter().any(|a| a.eq_ignore_ascii_case(flag)) {
            return false;
        }
        if i + 1 >= args.len() {
            return false;
        }
        i += 2;
    }
    true
}
