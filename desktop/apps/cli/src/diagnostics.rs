//! `mpt diagnostics` and `mpt doctor` (live Runner HostControl with offline manifest fallback).

use crate::args::{get_option, has_flag, write_line_tolerant};
use crate::ipc_clients::HostControlClient;
use crate::module::load_module_state;
use crate::paths::{
    current_platform_rid, make_absolute_lossy, parse_optional_data_root, resolve_data_root,
};
use crate::redact::redact;
use crate::time_util::format_proto_timestamp;
use crate::tool::host_endpoint_option;
use crate::tools::{discover_development_tools, discover_packages, resolve_tool_directories};
use crate::validate::validate_package_root;
use mpt_protocol::host;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;
use std::time::Duration;

/// Returns true when a `RuntimeProcessDiagnostics` entry represents a running unit/process.
/// Built-in embedded units always report `process_id == 0`; judge liveness by `state`, never PID.
pub fn is_diagnostic_process_running(proc_info: &host::RuntimeProcessDiagnostics) -> bool {
    matches!(
        proc_info.state.to_ascii_lowercase().as_str(),
        "active" | "running" | "degraded"
    )
}

/// Handles `mpt diagnostics [--modules <package-root>] [--data-root <dir>] [--endpoint-address <addr>] [--json]`.
pub async fn run_diagnostics<W: Write + ?Sized, E: Write + ?Sized>(
    args: &[String],
    repo_root: &Path,
    stdout: &mut W,
    stderr: &mut E,
) -> i32 {
    let json_mode = has_flag(args, "--json");
    let explicit_modules = get_option(args, "--modules");
    let endpoint = host_endpoint_option(args);
    let data_root_opt = parse_optional_data_root(get_option(args, "--data-root"));

    if explicit_modules.is_none() {
        match HostControlClient::connect(endpoint, data_root_opt.as_deref()).await {
            Ok(mut client) => match client.get_runtime_diagnostics().await {
                Ok(diag) => {
                    print_live_diagnostics(&diag, json_mode, stdout);
                    return 0;
                }
                Err(status) => {
                    if endpoint.is_some() {
                        write_line_tolerant(
                            stderr,
                            &format!("Diagnostics request failed: {}", redact(status.message())),
                        );
                        return 1;
                    }
                    write_line_tolerant(
                        stderr,
                        &format!(
                            "Runner unavailable ({}). Showing offline manifest diagnostics only.",
                            redact(status.message())
                        ),
                    );
                }
            },
            Err(err) => {
                if endpoint.is_some() {
                    write_line_tolerant(
                        stderr,
                        &format!("Diagnostics request failed: {}", redact(&err.to_string())),
                    );
                    return 1;
                }
                write_line_tolerant(
                    stderr,
                    "Runner unavailable. Showing offline manifest diagnostics only.",
                );
            }
        }
    }

    offline_diagnostics(args, repo_root, json_mode, stdout, stderr)
}

fn buffer_stats_json(s: &host::HistoryBufferStats) -> Value {
    json!({
        "retainedCount": s.retained_count,
        "retainedBytes": s.retained_bytes,
        "maxEntries": s.max_entries,
        "maxBytes": s.max_bytes,
        "maxRecordBytes": s.max_record_bytes,
        "addedCount": s.added_count,
        "evictedCount": s.evicted_count,
        "truncatedCount": s.truncated_count,
        "truncatedBytes": s.truncated_bytes,
        "rejectedCount": s.rejected_count,
        "unreadCount": s.unread_count,
        "evictedUnreadCount": s.evicted_unread_count,
        "lastEvictedRecordTime": s.last_evicted_record_time.as_ref().map(format_proto_timestamp),
        "lastEvictedUnreadRecordTime": s.last_evicted_unread_record_time.as_ref().map(format_proto_timestamp),
        "unretainedCompletionCount": s.unretained_completion_count,
    })
}

/// Formats live `RuntimeDiagnostics` into camelCase JSON, preserving embedded `pid == 0` + `generation`.
pub fn live_diagnostics_json(diag: &host::RuntimeDiagnostics) -> Value {
    let counts = diag.counts.as_ref();
    let paths = diag.paths.as_ref();
    let runtime = if diag.dotnet_version.is_empty() {
        "rust".to_owned()
    } else {
        diag.dotnet_version.clone()
    };
    json!({
        "mode": "live",
        "runnerVersion": diag.runner_version,
        "hostControlProtocol": diag.host_control_protocol_version,
        "moduleProtocol": diag.module_protocol_version,
        "platform": diag.platform_rid,
        "runtime": runtime,
        "osDescription": diag.os_description,
        "processArchitecture": diag.process_architecture,
        "startedAt": diag.started_at.as_ref().map(format_proto_timestamp),
        "collectedAt": diag.collected_at.as_ref().map(format_proto_timestamp),
        "eventSeq": diag.current_event_seq,
        "coreResources": diag.core_resources.as_ref().map(|r| json!({
            "pid": r.pid, "privateBytes": r.private_bytes, "residentBytes": r.resident_bytes,
            "cpuTimeUs": r.cpu_time_us, "physicalFootprintBytes": r.physical_footprint_bytes
        })),
        "counts": counts.map(|c| json!({
            "packageCount": c.package_count,
            "moduleCount": c.module_count,
            "enabledModuleCount": c.enabled_module_count,
            "disabledModuleCount": c.disabled_module_count,
            "runningModuleCount": c.running_module_count,
            "degradedModuleCount": c.degraded_module_count,
            "errorModuleCount": c.error_module_count,
            "commandCount": c.command_count,
            "dynamicCommandCount": c.dynamic_command_count,
            "notificationCount": c.notification_count,
            "commandHistoryCount": c.command_history_count,
        })),
        "paths": paths.map(|p| json!({
            "root": p.root,
            "settings": p.settings,
            "logs": p.logs,
            "state": p.state,
            "packages": p.packages,
            "packageRoot": p.package_root,
        })),
        "transports": diag.transports.iter().map(|t| json!({
            "kind": t.kind,
            "runtimeRegistered": t.runtime_registered,
            "moduleCount": t.module_count,
        })).collect::<Vec<_>>(),
        "processes": diag.processes.iter().map(|p| {
            let embedded = p.transport_kind.eq_ignore_ascii_case("embedded");
            json!({
                "transportKind": p.transport_kind,
                "poolKey": p.pool_key,
                "state": p.state,
                "running": is_diagnostic_process_running(p),
                "embedded": embedded,
                "processId": p.process_id,
                "generation": if embedded { Some(p.start_count) } else { None },
                "startCount": p.start_count,
                "restartLimit": p.restart_limit,
                "lastStartedAt": p.last_started_at.as_ref().map(format_proto_timestamp),
                "restartPolicy": p.restart_policy,
                "policyReason": redact(&p.policy_reason),
                "policyExpiresAt": p.policy_expires_at.as_ref().map(format_proto_timestamp),
                "endpoint": p.endpoint,
                "moduleIds": p.module_ids,
                "lastStderr": redact(&p.last_stderr),
            })
        }).collect::<Vec<_>>(),
        "processPolicyHistory": diag.process_policy_history.iter().map(|entry| json!({
            "revision": entry.revision,
            "time": entry.time.as_ref().map(format_proto_timestamp),
            "source": entry.source,
            "transportKind": entry.transport_kind,
            "poolKey": entry.pool_key,
            "restartPolicy": entry.restart_policy,
            "reason": redact(&entry.reason),
            "expiresAt": entry.expires_at.as_ref().map(format_proto_timestamp),
            "moduleIds": entry.module_ids,
        })).collect::<Vec<_>>(),
        "modules": diag.modules.iter().map(|m| json!({
            "moduleId": m.module_id,
            "packageId": m.package_id,
            "displayName": m.display_name,
            "state": m.state,
            "enabled": m.enabled,
            "transportKind": m.transport_kind,
            "summary": m.summary,
            "diagnosticCount": m.diagnostic_count,
            "supervisorState": m.supervisor_state,
            "consecutiveFailureCount": m.consecutive_failure_count,
            "observationCount": m.observation_count,
            "supervisorAction": m.supervisor_action,
            "moduleEnabledState": m.module_enabled_state,
            "transportActiveState": m.transport_active_state,
            "toolRuntimeState": m.tool_runtime_state,
        })).collect::<Vec<_>>(),
        "hotkeys": diag.hotkeys.iter().map(|h| json!({
            "id": h.id,
            "moduleId": h.module_id,
            "commandId": h.command_id,
            "gesture": h.gesture,
            "scope": h.scope,
            "state": h.state,
            "message": h.message,
            "isDefault": h.is_default,
            "defaultGesture": h.default_gesture,
        })).collect::<Vec<_>>(),
        "commandHistoryBuffer": diag.command_history_buffer.as_ref().map(buffer_stats_json),
        "notificationHistoryBuffer": diag.notification_history_buffer.as_ref().map(buffer_stats_json),
    })
}

fn print_live_diagnostics<W: Write + ?Sized>(
    diag: &host::RuntimeDiagnostics,
    json_mode: bool,
    stdout: &mut W,
) {
    if json_mode {
        let obj = live_diagnostics_json(diag);
        write_line_tolerant(stdout, &serde_json::to_string_pretty(&obj).unwrap_or_default());
        return;
    }

    write_line_tolerant(stdout, &format!("runner: {}", diag.runner_version));
    write_line_tolerant(
        stdout,
        &format!("hostControlProtocol: {}", diag.host_control_protocol_version),
    );
    write_line_tolerant(
        stdout,
        &format!("moduleProtocol: {}", diag.module_protocol_version),
    );
    write_line_tolerant(stdout, &format!("platform: {}", diag.platform_rid));
    if diag.dotnet_version.is_empty() {
        write_line_tolerant(stdout, "runtime: rust");
    } else {
        write_line_tolerant(stdout, &format!("dotnet: {}", diag.dotnet_version));
    }
    write_line_tolerant(stdout, &format!("eventSeq: {}", diag.current_event_seq));

    if let Some(counts) = diag.counts.as_ref() {
        write_line_tolerant(stdout, &format!("packages: {}", counts.package_count));
        write_line_tolerant(
            stdout,
            &format!(
                "modules: {} enabled={} disabled={} running={} degraded={} error={}",
                counts.module_count,
                counts.enabled_module_count,
                counts.disabled_module_count,
                counts.running_module_count,
                counts.degraded_module_count,
                counts.error_module_count,
            ),
        );
        write_line_tolerant(
            stdout,
            &format!(
                "commands: {} dynamic={}",
                counts.command_count, counts.dynamic_command_count
            ),
        );
        write_line_tolerant(stdout, &format!("notifications: {}", counts.notification_count));
    }

    if let Some(paths) = diag.paths.as_ref() {
        write_line_tolerant(stdout, &format!("paths.root: {}", paths.root));
        write_line_tolerant(stdout, &format!("paths.packageRoot: {}", paths.package_root));
    }

    for transport in &diag.transports {
        write_line_tolerant(
            stdout,
            &format!(
                "transport: {} registered={} modules={}",
                transport.kind, transport.runtime_registered, transport.module_count
            ),
        );
    }

    for proc_info in &diag.processes {
        let modules = proc_info.module_ids.join(",");
        let embedded = proc_info.transport_kind.eq_ignore_ascii_case("embedded");
        let gen_text = if embedded {
            format!(" generation={}", proc_info.start_count)
        } else {
            String::new()
        };
        let reason = if proc_info.policy_reason.trim().is_empty() {
            String::new()
        } else {
            format!(" reason={}", redact(&proc_info.policy_reason))
        };
        let expires = proc_info
            .policy_expires_at
            .as_ref()
            .map(|t| format!(" expires={}", format_proto_timestamp(t)))
            .unwrap_or_default();
        write_line_tolerant(
            stdout,
            &format!(
                "process: {} pool={} state={} pid={}{gen_text} starts={}/{} policy={}{reason}{expires} endpoint={} modules={modules}",
                proc_info.transport_kind,
                proc_info.pool_key,
                proc_info.state,
                proc_info.process_id,
                proc_info.start_count,
                proc_info.restart_limit,
                proc_info.restart_policy,
                proc_info.endpoint
            ),
        );
    }

    for entry in &diag.process_policy_history {
        let modules = entry.module_ids.join(",");
        let time = entry
            .time
            .as_ref()
            .map(format_proto_timestamp)
            .unwrap_or_default();
        let expires = entry
            .expires_at
            .as_ref()
            .map(|t| format!(" expires={}", format_proto_timestamp(t)))
            .unwrap_or_default();
        write_line_tolerant(
            stdout,
            &format!(
                "process-policy: rev={} time={time} source={} {} pool={} policy={} reason={}{expires} modules={modules}",
                entry.revision, entry.source, entry.transport_kind, entry.pool_key, entry.restart_policy, entry.reason
            ),
        );
    }

    for module in &diag.modules {
        write_line_tolerant(
            stdout,
            &format!(
                "module: {} state={} transport={} selection=\"{}\" diagnostics={} supervisor={} failures={} observations={} action={}",
                module.module_id,
                module.state,
                module.transport_kind,
                module.transport_selection_reason,
                module.diagnostic_count,
                module.supervisor_state,
                module.consecutive_failure_count,
                module.observation_count,
                module.supervisor_action
            ),
        );
        for sel in &module.transport_selection_diagnostics {
            write_line_tolerant(stdout, &format!("module-transport: {} {sel}", module.module_id));
        }
    }
}

fn offline_diagnostics<W: Write + ?Sized, E: Write + ?Sized>(
    args: &[String],
    repo_root: &Path,
    json_mode: bool,
    stdout: &mut W,
    stderr: &mut E,
) -> i32 {
    let data_root = match resolve_data_root(get_option(args, "--data-root")) {
        Ok(d) => d,
        Err(err) => {
            write_line_tolerant(stderr, &err.to_string());
            return 1;
        }
    };
    let state = match load_module_state(&data_root) {
        Ok(s) => s,
        Err(err) => {
            write_line_tolerant(stderr, &err);
            return 1;
        }
    };
    let pkg_root = get_option(args, "--modules")
        .map(Path::new)
        .map(make_absolute_lossy)
        .unwrap_or_else(|| repo_root.join("modules"));
    let packages = match discover_packages(&pkg_root) {
        Ok(p) => p,
        Err(err) => {
            write_line_tolerant(stderr, &err);
            return 1;
        }
    };

    let mut module_count = 0usize;
    let mut enabled_count = 0usize;
    let mut disabled_count = 0usize;
    let mut transport_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut module_rows = Vec::new();

    for pkg in &packages {
        for m in &pkg.modules {
            module_count += 1;
            let enabled = state.is_enabled(&m.manifest.id);
            if enabled {
                enabled_count += 1;
            } else {
                disabled_count += 1;
            }
            let primary_transport = m
                .manifest
                .entrypoints
                .first()
                .map(|ep| ep.kind.clone())
                .unwrap_or_else(|| "none".to_owned());
            *transport_counts.entry(primary_transport.clone()).or_insert(0) += 1;
            module_rows.push((m.manifest.id.clone(), enabled, primary_transport));
        }
    }

    if json_mode {
        let obj = json!({
            "mode": "offline",
            "runnerVersion": mpt_protocol::HOST_VERSION,
            "hostControlProtocol": mpt_protocol::HOST_CONTROL_PROTOCOL_VERSION,
            "moduleProtocol": mpt_protocol::MODULE_PROTOCOL_VERSION,
            "platform": current_platform_rid(),
            "runtime": "rust",
            "packages": packages.len(),
            "modules": module_count,
            "enabledModules": enabled_count,
            "disabledModules": disabled_count,
            "paths": {
                "root": data_root.to_string_lossy(),
                "packageRoot": pkg_root.to_string_lossy(),
            },
            "transports": transport_counts,
        });
        write_line_tolerant(stdout, &serde_json::to_string_pretty(&obj).unwrap_or_default());
        return 0;
    }

    write_line_tolerant(stdout, &format!("runner: {}", mpt_protocol::HOST_VERSION));
    write_line_tolerant(
        stdout,
        &format!(
            "hostControlProtocol: {}",
            mpt_protocol::HOST_CONTROL_PROTOCOL_VERSION
        ),
    );
    write_line_tolerant(
        stdout,
        &format!("moduleProtocol: {}", mpt_protocol::MODULE_PROTOCOL_VERSION),
    );
    write_line_tolerant(stdout, &format!("platform: {}", current_platform_rid()));
    write_line_tolerant(stdout, "runtime: rust (offline)");
    write_line_tolerant(stdout, "eventSeq: 0");
    write_line_tolerant(stdout, &format!("packages: {}", packages.len()));
    write_line_tolerant(
        stdout,
        &format!("modules: {module_count} enabled={enabled_count} disabled={disabled_count}"),
    );
    write_line_tolerant(stdout, &format!("paths.root: {}", data_root.display()));
    write_line_tolerant(stdout, &format!("paths.packageRoot: {}", pkg_root.display()));
    for (kind, count) in transport_counts {
        write_line_tolerant(
            stdout,
            &format!("transport: {kind} registered=false modules={count}"),
        );
    }
    for (id, enabled, transport) in module_rows {
        let mod_state = if enabled { "offline" } else { "disabled" };
        write_line_tolerant(
            stdout,
            &format!(
                "module: {id} state={mod_state} transport={transport} selection=\"offline-manifest\" diagnostics=0 supervisor=offline failures=0 observations=0 action=none"
            ),
        );
    }
    0
}

/// Handles `mpt doctor [--modules <dir>] [--data-root <dir>] [--json]`.
pub async fn run_doctor<W: Write + ?Sized, E: Write + ?Sized>(
    args: &[String],
    repo_root: &Path,
    stdout: &mut W,
    stderr: &mut E,
) -> i32 {
    let pkg_root = get_option(args, "--modules")
        .map(Path::new)
        .map(make_absolute_lossy)
        .unwrap_or_else(|| repo_root.join("modules"));
    let data_root = resolve_data_root(get_option(args, "--data-root")).ok();

    let reports = match validate_package_root(&pkg_root) {
        Ok(r) => r,
        Err(err) => {
            write_line_tolerant(stderr, &format!("error: {err}"));
            return 1;
        }
    };
    let error_count: usize = reports
        .iter()
        .flat_map(|r| &r.issues)
        .filter(|i| i.severity == "error")
        .count();
    let module_count: usize = discover_packages(&pkg_root)
        .map(|pkgs| pkgs.iter().map(|p| p.modules.len()).sum())
        .unwrap_or(0);

    let env_dirs = std::env::var(crate::tools::TOOL_DIRS_ENV).ok();
    let ext_tools = data_root
        .as_deref()
        .map(|dr| {
            let roots = resolve_tool_directories(repo_root, dr, env_dirs.as_deref(), &[]);
            discover_development_tools(&roots)
        })
        .unwrap_or_default();

    let endpoint = host_endpoint_option(args);
    let runner_online = match HostControlClient::connect(endpoint, data_root.as_deref()).await {
        Ok(mut client) => match client.ping(Duration::from_secs(2)).await {
            Ok(resp) => resp.state == "running",
            Err(status) => {
                if endpoint.is_some() {
                    write_line_tolerant(
                        stderr,
                        &format!("Warning: Runner ping failed: {}", redact(status.message())),
                    );
                }
                false
            }
        },
        Err(err) => {
            if endpoint.is_some() {
                write_line_tolerant(
                    stderr,
                    &format!("Warning: Runner unreachable: {}", redact(&err.to_string())),
                );
            }
            false
        }
    };

    if has_flag(args, "--json") {
        let obj = json!({
            "repo": repo_root.to_string_lossy(),
            "platform": current_platform_rid(),
            "runtime": "rust",
            "packagesChecked": reports.len(),
            "errors": error_count,
            "modules": module_count,
            "externalTools": ext_tools.len(),
            "runnerReachable": runner_online,
        });
        write_line_tolerant(stdout, &serde_json::to_string_pretty(&obj).unwrap_or_default());
    } else {
        write_line_tolerant(stdout, &format!("repo: {}", repo_root.display()));
        write_line_tolerant(stdout, &format!("platform: {}", current_platform_rid()));
        write_line_tolerant(stdout, "runtime: rust");
        write_line_tolerant(
            stdout,
            &format!("packages: {} checked, errors: {error_count}", reports.len()),
        );
        write_line_tolerant(stdout, &format!("modules: {module_count}"));
        write_line_tolerant(stdout, &format!("externalTools: {}", ext_tools.len()));
        write_line_tolerant(
            stdout,
            &format!("runner: {}", if runner_online { "reachable" } else { "offline" }),
        );
    }

    if error_count == 0 { 0 } else { 1 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[tokio::test]
    async fn offline_diagnostics_and_doctor_report_fixture_counts() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("mpt-cli-diag-{}-{nanos}", std::process::id()));
        let pkg = root.join("modules").join("demo");
        let data = root.join("data");
        std::fs::create_dir_all(&pkg).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(
            pkg.join("module.json"),
            r#"{
              "schemaVersion": "1.0",
              "id": "demo.mod",
              "packageId": "demo",
              "displayName": "Demo",
              "version": "1.0.0",
              "moduleSdk": "1.0",
              "entrypoints": [{ "kind": "grpc-ipc", "priority": 100 }],
              "capabilities": ["status"]
            }"#,
        )
        .unwrap();

        let args = [
            "--modules".to_owned(),
            root.join("modules").to_string_lossy().into_owned(),
            "--data-root".to_owned(),
            data.to_string_lossy().into_owned(),
        ];
        let mut out = Vec::new();
        let code = run_diagnostics(&args, &root, &mut out, &mut Vec::new()).await;
        assert_eq!(code, 0);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("runner: 0.2.0"));
        assert!(text.contains("modules: 1 enabled=1 disabled=0"));
        assert!(text.contains("transport: grpc-ipc"));

        let mut doc_out = Vec::new();
        let code = run_doctor(&args, &root, &mut doc_out, &mut Vec::new()).await;
        assert_eq!(code, 0);
        let doc_text = String::from_utf8(doc_out).unwrap();
        assert!(doc_text.contains("packages: 1 checked, errors: 0"));
        assert!(doc_text.contains("modules: 1"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn live_diagnostics_treats_embedded_pid_zero_as_running_with_generation() {
        let diag = host::RuntimeDiagnostics {
            runner_version: "0.2.0".to_owned(),
            host_control_protocol_version: "1.0".to_owned(),
            module_protocol_version: "1.0".to_owned(),
            platform_rid: "win-x64".to_owned(),
            dotnet_version: String::new(),
            counts: Some(host::RuntimeCountDiagnostics {
                package_count: 1,
                module_count: 1,
                enabled_module_count: 1,
                running_module_count: 1,
                ..Default::default()
            }),
            processes: vec![host::RuntimeProcessDiagnostics {
                transport_kind: "embedded".to_owned(),
                pool_key: "file-transfer.service".to_owned(),
                state: "active".to_owned(),
                process_id: 0,
                start_count: 4,
                restart_limit: 5,
                restart_policy: "automatic".to_owned(),
                module_ids: vec!["file-transfer".to_owned()],
                last_stderr: "token=secret123".to_owned(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let json_val = live_diagnostics_json(&diag);
        assert_eq!(json_val["runtime"], "rust");
        assert_eq!(json_val["processes"][0]["embedded"], true);
        assert_eq!(json_val["processes"][0]["running"], true);
        assert_eq!(json_val["processes"][0]["processId"], 0);
        assert_eq!(json_val["processes"][0]["generation"], 4);
        assert_eq!(json_val["processes"][0]["lastStderr"], "token=****");

        let mut text_out = Vec::new();
        print_live_diagnostics(&diag, false, &mut text_out);
        let text = String::from_utf8(text_out).unwrap();
        assert!(text.contains("runtime: rust"));
        assert!(!text.contains("dotnet:"));
        assert!(text.contains("pid=0 generation=4"));
    }

    #[tokio::test]
    async fn explicit_endpoint_failure_returns_error_without_offline_fallback() {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let args = [
            "--endpoint-address".to_owned(),
            "http://127.0.0.1:9999".to_owned(),
        ];
        let code = run_diagnostics(&args, &std::env::temp_dir(), &mut out, &mut err).await;
        assert_eq!(code, 1);
        assert!(out.is_empty());
        assert!(!err.is_empty());
    }
}
