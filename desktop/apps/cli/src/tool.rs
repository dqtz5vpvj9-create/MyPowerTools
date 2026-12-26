//! `mpt tool list|get|refresh|commands` and `HostControl` package helpers matching `mpt-core`.

use crate::args::{get_option, has_flag, positional_args, write_line_tolerant};
use crate::ipc_clients::HostControlClient;
use crate::paths::parse_optional_data_root;
use crate::redact::redact;
use crate::tools::{TOOL_DIRS_ENV, discover_development_tools, resolve_tool_directories};
use mpt_protocol::{host, struct_to_json};
use serde_json::{Value, json};
use std::io::Write;
use std::path::{Path, PathBuf};

/// Resolves the HostControl endpoint option (`--endpoint-address` or `mpt-core` alias `--endpoint`).
pub fn host_endpoint_option(args: &[String]) -> Option<&str> {
    get_option(args, "--endpoint-address").or_else(|| get_option(args, "--endpoint"))
}

/// Formats a `host::ToolDescriptor` into camelCase JSON matching `proto/mpt_host_control_v1.proto`.
pub fn tool_descriptor_json(tool: &host::ToolDescriptor) -> Value {
    json!({
        "toolId": tool.tool_id,
        "ownerModuleId": tool.owner_module_id,
        "title": tool.title,
        "description": tool.description,
        "icon": tool.icon,
        "category": tool.category,
        "primaryRouteId": tool.primary_route_id,
        "state": tool.state,
        "stateSummary": tool.state_summary,
        "availability": tool.availability,
        "toolType": tool.tool_type,
        "sourceDirectory": tool.source_directory,
        "routes": tool.routes.iter().map(|r| json!({
            "routeId": r.route_id,
            "surfaceId": r.surface_id,
            "title": r.title,
            "icon": r.icon,
            "surfaceKind": r.surface_kind,
            "source": r.source,
            "staticRoot": r.static_root,
            "assembly": r.assembly,
            "type": r.r#type,
            "openExternal": r.open_external,
            "allowedOrigins": r.allowed_origins,
        })).collect::<Vec<_>>(),
        "homeCard": tool.home_card.as_ref().map(|h| json!({
            "summary": h.summary,
            "primaryActionLabel": h.primary_action_label,
            "statusBinding": h.status_binding,
            "order": h.order,
        })),
        "runtime": tool.runtime.as_ref().map(|rt| json!({
            "transport": rt.transport,
            "endpoint": rt.endpoint,
            "command": rt.command,
            "args": rt.args,
            "healthPath": rt.health_path,
            "logsPath": rt.logs_path,
            "timeoutMs": rt.timeout_ms,
            "remote": rt.remote,
        })),
        "settings": tool.settings.as_ref().map(|s| json!({
            "schemaPath": s.schema_path,
            "valuesPath": s.values_path,
            "secrets": s.secrets,
        })),
        "commands": tool.commands.iter().map(|c| json!({
            "id": c.id,
            "title": c.title,
            "description": c.description,
            "method": c.method,
            "path": c.path,
        })).collect::<Vec<_>>(),
    })
}

/// Formats a `host::CommandItem` into camelCase JSON matching `proto/mpt_host_control_v1.proto`.
pub fn command_item_json(cmd: &host::CommandItem) -> Value {
    json!({
        "commandId": cmd.command_id,
        "moduleId": cmd.module_id,
        "title": cmd.title,
        "subtitle": cmd.subtitle,
        "icon": cmd.icon,
        "dangerLevel": cmd.danger_level,
        "requiresElevation": cmd.requires_elevation,
        "kind": cmd.kind,
        "category": cmd.category,
        "execution": cmd.execution.as_ref().map(struct_to_json),
        "parameters": cmd.parameters.iter().map(|p| json!({
            "id": p.id,
            "label": p.label,
            "type": p.r#type,
            "required": p.required,
            "defaultValue": p.default_value,
        })).collect::<Vec<_>>(),
        "constraints": cmd.constraints,
        "supportsProgress": cmd.supports_progress,
        "supportsCancellation": cmd.supports_cancellation,
    })
}

/// Formats a `host::PackageSummary` into camelCase JSON matching `proto/mpt_host_control_v1.proto`.
pub fn package_summary_json(pkg: &host::PackageSummary) -> Value {
    json!({
        "packageId": pkg.package_id,
        "displayName": pkg.display_name,
        "version": pkg.version,
        "publisher": pkg.publisher,
        "directory": pkg.directory,
        "hashes": pkg.hashes,
        "moduleCount": pkg.module_count,
        "sharedRuntimeCount": pkg.shared_runtime_count,
        "moduleIds": pkg.module_ids,
        "trustState": pkg.trust_state,
        "trustPolicy": pkg.trust_policy,
        "signaturePath": pkg.signature_path,
        "trustIssueCount": pkg.trust_issue_count,
    })
}

/// Formats a `host::PackageOperationResult` into camelCase JSON.
pub fn package_op_result_json(res: &host::PackageOperationResult) -> Value {
    json!({
        "success": res.success,
        "operation": res.operation,
        "packageId": res.package_id,
        "targetPath": res.target_path,
        "message": res.message,
        "packageCount": res.package_count,
        "moduleCount": res.module_count,
        "issues": res.issues.iter().map(|i| json!({
            "path": i.path,
            "severity": i.severity,
            "message": i.message,
        })).collect::<Vec<_>>(),
    })
}

/// Handles `mpt tool <list|get|refresh|commands> ...`.
pub async fn run_tool<W: Write + ?Sized, E: Write + ?Sized>(
    args: &[String],
    repo_root: &Path,
    stdout: &mut W,
    stderr: &mut E,
) -> i32 {
    let subcommand = args
        .first()
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| "list".to_owned());
    let rest = args.get(1..).unwrap_or(&[]);
    let json_mode = has_flag(args, "--json");
    let endpoint = host_endpoint_option(args);
    let data_root = parse_optional_data_root(get_option(args, "--data-root"));

    match subcommand.as_str() {
        "list" => {
            let include_disabled = has_flag(rest, "--include-disabled");
            let explicit_modules = get_option(rest, "--modules");
            if explicit_modules.is_none() {
                match HostControlClient::connect(endpoint, data_root.as_deref()).await {
                    Ok(mut client) => match client.list_tools(include_disabled).await {
                        Ok(resp) => {
                            let mut tools = resp.tools;
                            if !include_disabled {
                                tools.retain(|t| t.state != "disabled");
                            }
                            tools.sort_by_key(|t| t.title.to_ascii_lowercase());
                            write_tool_list(&tools, json_mode, stdout);
                            return 0;
                        }
                        Err(status) => {
                            if endpoint.is_some() {
                                write_line_tolerant(
                                    stderr,
                                    &format!("Tool request failed: {}", redact(status.message())),
                                );
                                return 1;
                            }
                            write_line_tolerant(
                                stderr,
                                &format!(
                                    "Runner unavailable ({}). Showing offline discovered tools only.",
                                    redact(status.message())
                                ),
                            );
                        }
                    },
                    Err(err) => {
                        if endpoint.is_some() {
                            write_line_tolerant(
                                stderr,
                                &format!("Tool request failed: {}", redact(&err.to_string())),
                            );
                            return 1;
                        }
                        write_line_tolerant(
                            stderr,
                            "Runner unavailable. Showing offline discovered tools only.",
                        );
                    }
                }
            }
            offline_tool_list(rest, repo_root, json_mode, stdout, stderr)
        }
        "get" => {
            let Some(tool_id) = positional_args(rest).into_iter().next() else {
                write_line_tolerant(stderr, "mpt tool get <tool-id> [--json]");
                return 2;
            };
            let mut client = match HostControlClient::connect(endpoint, data_root.as_deref()).await {
                Ok(c) => c,
                Err(err) => {
                    write_line_tolerant(stderr, &redact(&err.to_string()));
                    return 1;
                }
            };
            match client.get_tool(tool_id).await {
                Ok(tool) => {
                    if json_mode {
                        write_line_tolerant(
                            stdout,
                            &serde_json::to_string_pretty(&tool_descriptor_json(&tool))
                                .unwrap_or_default(),
                        );
                    } else {
                        write_line_tolerant(
                            stdout,
                            &format!(
                                "{} ({}) state={} type={} - {}",
                                tool.tool_id,
                                tool.owner_module_id,
                                tool.state,
                                tool.tool_type,
                                tool.title
                            ),
                        );
                        if !tool.description.is_empty() {
                            write_line_tolerant(stdout, &format!("  {}", tool.description));
                        }
                        for route in &tool.routes {
                            write_line_tolerant(
                                stdout,
                                &format!(
                                    "  route: {} kind={} source={}",
                                    route.route_id, route.surface_kind, route.source
                                ),
                            );
                        }
                        for cmd in &tool.commands {
                            write_line_tolerant(
                                stdout,
                                &format!("  command: {} - {}", cmd.id, cmd.title),
                            );
                        }
                    }
                    0
                }
                Err(status) => {
                    write_line_tolerant(
                        stderr,
                        &format!("Tool request failed: {}", redact(status.message())),
                    );
                    1
                }
            }
        }
        "refresh" => {
            let mut client = match HostControlClient::connect(endpoint, data_root.as_deref()).await {
                Ok(c) => c,
                Err(err) => {
                    write_line_tolerant(stderr, &redact(&err.to_string()));
                    return 1;
                }
            };
            match client.refresh_tools().await {
                Ok(resp) => {
                    let mut tools = resp.tools;
                    tools.sort_by_key(|t| t.title.to_ascii_lowercase());
                    write_tool_list(&tools, json_mode, stdout);
                    0
                }
                Err(status) => {
                    write_line_tolerant(
                        stderr,
                        &format!("Tool refresh failed: {}", redact(status.message())),
                    );
                    1
                }
            }
        }
        "commands" => {
            let query = positional_args(rest).into_iter().next().unwrap_or("");
            let include_dynamic = has_flag(rest, "--include-dynamic");
            let mut client = match HostControlClient::connect(endpoint, data_root.as_deref()).await {
                Ok(c) => c,
                Err(err) => {
                    write_line_tolerant(stderr, &redact(&err.to_string()));
                    return 1;
                }
            };
            match client.list_commands(query, include_dynamic).await {
                Ok(resp) => {
                    if json_mode {
                        let items: Vec<Value> =
                            resp.commands.iter().map(command_item_json).collect();
                        write_line_tolerant(
                            stdout,
                            &serde_json::to_string_pretty(&items).unwrap_or_default(),
                        );
                    } else {
                        for cmd in resp.commands {
                            let stream_flag = if cmd.supports_progress {
                                " [progress]"
                            } else {
                                ""
                            };
                            let cancel_flag = if cmd.supports_cancellation {
                                " [cancellable]"
                            } else {
                                ""
                            };
                            write_line_tolerant(
                                stdout,
                                &format!(
                                    "{} ({}) - {}{}{}",
                                    cmd.command_id,
                                    cmd.module_id,
                                    cmd.title,
                                    stream_flag,
                                    cancel_flag
                                ),
                            );
                        }
                    }
                    0
                }
                Err(status) => {
                    write_line_tolerant(
                        stderr,
                        &format!("Command listing failed: {}", redact(status.message())),
                    );
                    1
                }
            }
        }
        _ => {
            write_line_tolerant(
                stderr,
                "mpt tool <list|get|refresh|commands> [id|query] [--include-disabled] [--include-dynamic] [--json]",
            );
            2
        }
    }
}

fn write_tool_list<W: Write + ?Sized>(
    tools: &[host::ToolDescriptor],
    json_mode: bool,
    stdout: &mut W,
) {
    if json_mode {
        let items: Vec<Value> = tools.iter().map(tool_descriptor_json).collect();
        write_line_tolerant(
            stdout,
            &serde_json::to_string_pretty(&items).unwrap_or_default(),
        );
    } else {
        for tool in tools {
            write_line_tolerant(
                stdout,
                &format!(
                    "{} {} [{}] - {}",
                    tool.tool_id, tool.state, tool.tool_type, tool.title
                ),
            );
        }
    }
}

fn offline_tool_list<W: Write + ?Sized, E: Write + ?Sized>(
    args: &[String],
    repo_root: &Path,
    json_mode: bool,
    stdout: &mut W,
    stderr: &mut E,
) -> i32 {
    let data_root = match crate::paths::resolve_data_root(get_option(args, "--data-root")) {
        Ok(d) => d,
        Err(err) => {
            write_line_tolerant(stderr, &err.to_string());
            return 1;
        }
    };
    let explicit_modules = get_option(args, "--modules").map(PathBuf::from);
    let roots = if let Some(dir) = explicit_modules {
        vec![dir]
    } else {
        let env_dirs = std::env::var(TOOL_DIRS_ENV).ok();
        resolve_tool_directories(repo_root, &data_root, env_dirs.as_deref(), &[])
    };
    let discovered = discover_development_tools(&roots);
    if json_mode {
        let items: Vec<Value> = discovered
            .iter()
            .map(|p| {
                let first_error = p.modules.iter().find_map(|m| m.load_error.as_deref());
                let tool_id = p
                    .tool_manifest
                    .as_ref()
                    .map(|t| t.tool_id.as_str())
                    .unwrap_or(p.manifest.id.as_str());
                json!({
                    "mode": "offline",
                    "toolId": tool_id,
                    "packageId": p.manifest.id,
                    "title": p.manifest.display_name,
                    "state": if first_error.is_some() { "error" } else { "offline" },
                    "error": first_error,
                    "directory": p.directory.to_string_lossy(),
                })
            })
            .collect();
        write_line_tolerant(
            stdout,
            &serde_json::to_string_pretty(&items).unwrap_or_default(),
        );
    } else {
        for p in discovered {
            let first_error = p.modules.iter().find_map(|m| m.load_error.as_deref());
            let tool_id = p
                .tool_manifest
                .as_ref()
                .map(|t| t.tool_id.as_str())
                .unwrap_or(p.manifest.id.as_str());
            if let Some(err) = first_error {
                write_line_tolerant(stdout, &format!("{tool_id} error - {err}"));
            } else {
                write_line_tolerant(
                    stdout,
                    &format!("{tool_id} offline - {}", p.manifest.display_name),
                );
            }
        }
    }
    0
}

/// Handles `mpt package list [--include-disabled] [--json]` over `HostControl`.
pub async fn run_package_list<W: Write + ?Sized, E: Write + ?Sized>(
    args: &[String],
    stdout: &mut W,
    stderr: &mut E,
) -> i32 {
    let json_mode = has_flag(args, "--json");
    let include_disabled = has_flag(args, "--include-disabled");
    let endpoint = host_endpoint_option(args);
    let data_root = parse_optional_data_root(get_option(args, "--data-root"));

    let mut client = match HostControlClient::connect(endpoint, data_root.as_deref()).await {
        Ok(c) => c,
        Err(err) => {
            write_line_tolerant(stderr, &redact(&err.to_string()));
            return 1;
        }
    };
    match client.list_packages(include_disabled).await {
        Ok(resp) => {
            let mut pkgs = resp.packages;
            pkgs.sort_by_key(|p| p.package_id.to_ascii_lowercase());
            if json_mode {
                let items: Vec<Value> = pkgs.iter().map(package_summary_json).collect();
                write_line_tolerant(
                    stdout,
                    &serde_json::to_string_pretty(&items).unwrap_or_default(),
                );
            } else {
                for pkg in pkgs {
                    write_line_tolerant(
                        stdout,
                        &format!(
                            "{} {} trust={} policy={} modules={} - {}",
                            pkg.package_id,
                            pkg.version,
                            pkg.trust_state,
                            pkg.trust_policy,
                            pkg.module_count,
                            pkg.display_name
                        ),
                    );
                }
            }
            0
        }
        Err(status) => {
            write_line_tolerant(
                stderr,
                &format!("Package listing failed: {}", redact(status.message())),
            );
            1
        }
    }
}

/// Executes a `HostControl` package operation (`install`, `uninstall`, `rollback`, `repair`)
/// for `.mpt.json` quick web panels (`custom.<id>`).
pub async fn run_host_package_op<W: Write + ?Sized, E: Write + ?Sized>(
    operation: &str,
    target: &str,
    args: &[String],
    stdout: &mut W,
    stderr: &mut E,
) -> i32 {
    let json_mode = has_flag(args, "--json");
    let endpoint = host_endpoint_option(args);
    let data_root = parse_optional_data_root(get_option(args, "--data-root"));

    let mut client = match HostControlClient::connect(endpoint, data_root.as_deref()).await {
        Ok(c) => c,
        Err(err) => {
            write_line_tolerant(stderr, &redact(&err.to_string()));
            return 1;
        }
    };
    let res = match operation {
        "install" => client.install_package(target).await,
        "uninstall" => client.uninstall_package(target).await,
        "rollback" => client.rollback_package(target).await,
        "repair" => client.repair_package(target).await,
        _ => {
            write_line_tolerant(stderr, &format!("Unsupported package operation: {operation}"));
            return 2;
        }
    };
    match res {
        Ok(op) => {
            if json_mode {
                write_line_tolerant(
                    stdout,
                    &serde_json::to_string_pretty(&package_op_result_json(&op)).unwrap_or_default(),
                );
            } else {
                let state = if op.success { "success" } else { "failed" };
                let msg = if op.message.is_empty() {
                    &op.target_path
                } else {
                    &op.message
                };
                write_line_tolerant(stdout, &format!("{}: {state} {msg}", op.package_id));
                for issue in &op.issues {
                    write_line_tolerant(
                        stdout,
                        &format!("  {}: {}: {}", issue.severity, issue.path, issue.message),
                    );
                }
            }
            if op.success { 0 } else { 1 }
        }
        Err(status) => {
            write_line_tolerant(
                stderr,
                &format!("Package {operation} failed: {}", redact(status.message())),
            );
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_tool_command_and_package_json_matching_proto() {
        let tool = host::ToolDescriptor {
            tool_id: "remote-notifications".to_owned(),
            owner_module_id: "android-tools.notifications".to_owned(),
            title: "Remote Notifications".to_owned(),
            state: "ready".to_owned(),
            tool_type: "builtin".to_owned(),
            routes: vec![host::ToolRoute {
                route_id: "main".to_owned(),
                surface_id: "remote-notifications.main".to_owned(),
                surface_kind: "cpui".to_owned(),
                ..Default::default()
            }],
            commands: vec![host::ToolCommand {
                id: "android-tools.notifications.sync-now".to_owned(),
                title: "Sync".to_owned(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let t_json = tool_descriptor_json(&tool);
        assert_eq!(t_json["toolId"], "remote-notifications");
        assert_eq!(t_json["routes"][0]["surfaceKind"], "cpui");
        assert_eq!(
            t_json["commands"][0]["id"],
            "android-tools.notifications.sync-now"
        );

        let cmd = host::CommandItem {
            command_id: "desktop.favorite".to_owned(),
            module_id: "desktop".to_owned(),
            title: "Favorite".to_owned(),
            supports_progress: false,
            supports_cancellation: true,
            ..Default::default()
        };
        let c_json = command_item_json(&cmd);
        assert_eq!(c_json["commandId"], "desktop.favorite");
        assert_eq!(c_json["supportsCancellation"], true);

        let pkg = host::PackageSummary {
            package_id: "custom.notes".to_owned(),
            display_name: "Notes".to_owned(),
            version: "1".to_owned(),
            trust_state: "web".to_owned(),
            trust_policy: "isolated".to_owned(),
            module_count: 1,
            module_ids: vec!["custom.notes".to_owned()],
            ..Default::default()
        };
        let p_json = package_summary_json(&pkg);
        assert_eq!(p_json["packageId"], "custom.notes");
        assert_eq!(p_json["trustPolicy"], "isolated");
    }

    #[tokio::test]
    async fn offline_tool_list_discovers_fixture_tools_and_reports_errors() {
        let nanos = crate::time_util::now_utc().1;
        let root = std::env::temp_dir().join(format!(
            "mpt-cli-tool-cmd-{}-{nanos}",
            std::process::id()
        ));
        let tools_dir = root.join("tools");
        let data_dir = root.join("data");
        std::fs::create_dir_all(&tools_dir).unwrap();
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::write(
            tools_dir.join("notes.mpt.json"),
            r#"{"title":"Notes","url":"https://notes.example.test/"}"#,
        )
        .unwrap();
        let broken = tools_dir.join("bad-tool");
        std::fs::create_dir_all(&broken).unwrap();
        std::fs::write(broken.join("tool.json"), "{").unwrap();

        let args = vec![
            "list".to_owned(),
            "--modules".to_owned(),
            tools_dir.to_string_lossy().into_owned(),
            "--data-root".to_owned(),
            data_dir.to_string_lossy().into_owned(),
            "--json".to_owned(),
        ];
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_tool(&args, &root, &mut out, &mut err).await;
        assert_eq!(code, 0);
        let parsed: Value = serde_json::from_slice(&out).unwrap();
        let arr = parsed.as_array().unwrap();
        assert_eq!(arr.len(), 2);
        assert!(arr.iter().any(|v| v["toolId"] == "custom.notes" && v["state"] == "offline"));
        assert!(arr.iter().any(|v| v["state"] == "error"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn explicit_endpoint_failure_does_not_fall_back_silently() {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let root = std::env::temp_dir();
        let args = vec![
            "list".to_owned(),
            "--endpoint-address".to_owned(),
            "http://127.0.0.1:9999".to_owned(),
        ];
        let code = run_tool(&args, &root, &mut out, &mut err).await;
        assert_eq!(code, 1);
        assert!(out.is_empty());
        assert!(!err.is_empty());
    }
}
