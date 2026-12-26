//! Standalone `mpt-web` executable.
//!
//! Exit codes:
//! - `0`: clean shutdown or completed/cancelled cloud sign-in
//! - `1`: runtime/host failure
//! - `2`: invalid CLI arguments or policy violation

use std::io::{self, Write};
use std::process::ExitCode;

use mpt_web::cli::{CliCommand, parse_cli_args, usage_text};
use mpt_web::cloud_auth::CloudAuthorizationResult;
use mpt_web::error::HostError;
use mpt_web::platform::{run_cloud_login, run_standalone_surface};
use mpt_web::protocol::{HostEvent, SurfaceState};

fn main() -> ExitCode {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    let command = match parse_cli_args(raw_args) {
        Ok(cmd) => cmd,
        Err(err) => {
            emit_failure(&err);
            let _ = writeln!(io::stderr(), "{}", err.message());
            return ExitCode::from(2);
        }
    };

    match command {
        CliCommand::Help => {
            let _ = io::stdout().write_all(usage_text().as_bytes());
            ExitCode::SUCCESS
        }
        CliCommand::Version => {
            let _ = writeln!(io::stdout(), "mpt-web {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        CliCommand::CloudLogin(provider) => match run_cloud_login(provider) {
            Ok(Some(result)) => match result.to_stdout_json() {
                Ok(line) => {
                    let mut out = io::stdout().lock();
                    if writeln!(out, "{line}").is_err() || out.flush().is_err() {
                        return ExitCode::from(1);
                    }
                    ExitCode::SUCCESS
                }
                Err(_) => {
                    let mut out = io::stdout().lock();
                    let _ = writeln!(out, "{}", CloudAuthorizationResult::cancelled_stdout_line());
                    let _ = out.flush();
                    ExitCode::from(1)
                }
            },
            Ok(None) => {
                let mut out = io::stdout().lock();
                let _ = writeln!(out, "{}", CloudAuthorizationResult::cancelled_stdout_line());
                let _ = out.flush();
                ExitCode::SUCCESS
            }
            Err(err) => {
                let mut out = io::stdout().lock();
                let _ = writeln!(out, "{}", CloudAuthorizationResult::cancelled_stdout_line());
                let _ = out.flush();
                let _ = writeln!(io::stderr(), "{}", err.message());
                ExitCode::from(1)
            }
        },
        CliCommand::Surface(args) => match run_standalone_surface(args) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                emit_failure(&err);
                let _ = writeln!(io::stderr(), "{}", err.message());
                ExitCode::from(1)
            }
        },
    }
}

fn emit_failure(err: &HostError) {
    let state = if matches!(err, HostError::Unavailable(_)) {
        SurfaceState::Unavailable
    } else {
        SurfaceState::Failed
    };
    let mut out = io::stdout().lock();
    let _ = HostEvent::state(std::process::id(), state, &err.message(), err.phase())
        .write_line(&mut out);
}
