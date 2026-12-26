//! Command dispatch implementing exact legacy module, service pipe, config, workflow,
//! and broker-request commands under `root = MPT_DATA_ROOT`.

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use crate::broker::{
    ACTION_ENSURE, ACTION_ID_APPLY, ACTION_ID_REMOVE, ACTION_REMOVE, BrokerExecutionOutcome,
    MAX_BROKER_RULES_PER_REQUEST, approve_broker_request, build_execute_request_args,
    probe_broker_availability,
};
use crate::config::{
    DeviceConfiguration, ForwardDeviceConfig, WifiDeviceConfig, cancel_broker_request,
    create_broker_request_for_broker, inspect_settings, list_broker_requests, load_settings,
    read_adb_path, save_settings,
};
use crate::model::{
    AdbPortProxyPlan, ERR_COMMAND_CANCELLED, ERR_NOT_FOUND, ERR_PERMISSION_REQUIRED,
    ERR_RUNTIME_UNAVAILABLE, ERR_SETTINGS_CONFLICT, ERR_VALIDATION_FAILED, MODULE_ID,
    SERVICE_UNIT_ID, command_failed, command_succeeded, create_apply_plan, create_revert_plan,
    default_settings, merge_settings, parse_adb_devices_detailed, parse_adb_socket_rules,
    parse_mappings, parse_portproxy_output, parse_rules_json, read_bool, read_str,
};
use crate::process::{
    ProcessRequest, ProcessResult, read_portproxy_readonly, resolve_adb_path,
};
use crate::redact::redact_secrets;
use crate::service::{RootRuntime, runtime_for};
use crate::workflow::{
    AdbForwardRequest, BrokerRuntime, CleanupState, WorkflowEnv, cleanup_forward_with_broker,
    load_persisted_workflow, preflight, run_forward_with_broker,
};

/// Executes an ADB Forwarder command rooted at `root` (`MPT_DATA_ROOT`).
///
/// Read-only state/config/settings/log queries perform no network calls and spawn no processes.
/// Portproxy mutations never run elevated commands; they persist a one-shot `mpt-broker` v2
/// approval request under `<root>/broker-requests/` and return `MPT_PERMISSION_REQUIRED`.
pub async fn execute(root: &Path, command: &str, args: Value) -> Result<Value> {
    execute_with_cancel(root, command, args, CancellationToken::new()).await
}

/// Executes an ADB Forwarder command with an explicit caller [`CancellationToken`].
pub async fn execute_with_cancel(
    root: &Path,
    command: &str,
    args: Value,
    cancel: CancellationToken,
) -> Result<Value> {
    let rt = runtime_for(root);
    let obj = match args {
        Value::Object(map) => map,
        Value::Null => Map::new(),
        _ => bail!("{ERR_VALIDATION_FAILED}: command args must be a JSON object."),
    };
    let invocation_id = read_str(&obj, "invocationId")
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(crate::config::random_hex_token_16bytes);
    let _cmd_guard = if command == "adb-forwarder.command.cancel" {
        None
    } else {
        Some(rt.register_command_cancel(&invocation_id, cancel.clone()))
    };

    execute_inner(&rt, command, &obj, &invocation_id, &cancel, false).await
}

fn execute_inner<'a>(
    rt: &'a RootRuntime,
    command: &'a str,
    args: &'a Map<String, Value>,
    invocation_id: &'a str,
    cancel: &'a CancellationToken,
    nested_execute: bool,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value>> + Send + 'a>> {
    Box::pin(async move {
        match command {
            // --- Legacy Service Pipe Commands ---
            "ping" => Ok(json!({
                "ok": true,
                "pong": true,
                "pid": std::process::id(),
                "unit": SERVICE_UNIT_ID,
            })),

            "state" | "serviceState" => {
                let state = rt.snapshot();
                let loaded = DeviceConfiguration::load_from_path(&rt.paths.config_path);
                let settings = load_settings(&rt.paths);
                let settings_diag = inspect_settings(&rt.paths);
                let hooks = rt.hooks();
                let now_ms = hooks.clock.now_unix_ms();
                let broker_requests = list_broker_requests(&rt.paths, now_ms);
                let broker_avail = probe_broker_availability(hooks.broker_launch_resolver.as_ref());
                let workflow = load_persisted_workflow(&rt.paths, hooks.workflow_state_key.as_ref());
                let (last_event_seq, events) = rt.events_since(0);
                let log_stats = rt.log_stats();
                Ok(json!({
                    "ok": true,
                    "command": command,
                    "data": state,
                    "state": state,
                    "settingsRevision": settings.revision,
                    "settings": settings.values,
                    "settingsError": settings_diag.combined_error(),
                    "configPath": loaded.config_path,
                    "configExists": loaded.exists,
                    "configError": if loaded.exists { loaded.error } else { String::new() },
                    "config": loaded.configuration,
                    "workflowActive": rt.workflow_active(),
                    "workflowState": workflow,
                    "brokerAvailable": broker_avail.available,
                    "brokerMessage": broker_avail.message,
                    "brokerAvailability": broker_avail,
                    "logStats": log_stats,
                    "pendingBrokerRequests": broker_requests,
                    "lastEventSeq": last_event_seq,
                    "events": events,
                }))
            }

            "refresh" => {
                let state = rt.refresh_once(true, cancel).await?;
                let loaded = DeviceConfiguration::load_from_path(&rt.paths.config_path);
                let settings = load_settings(&rt.paths);
                let settings_diag = inspect_settings(&rt.paths);
                let hooks = rt.hooks();
                let broker_requests = list_broker_requests(&rt.paths, hooks.clock.now_unix_ms());
                let broker_avail = probe_broker_availability(hooks.broker_launch_resolver.as_ref());
                let workflow = load_persisted_workflow(&rt.paths, hooks.workflow_state_key.as_ref());
                let (last_event_seq, events) = rt.events_since(0);
                let log_stats = rt.log_stats();
                Ok(json!({
                    "ok": true,
                    "command": "refresh",
                    "data": state,
                    "state": state,
                    "settingsRevision": settings.revision,
                    "settings": settings.values,
                    "settingsError": settings_diag.combined_error(),
                    "configPath": loaded.config_path,
                    "configExists": loaded.exists,
                    "configError": if loaded.exists { loaded.error } else { String::new() },
                    "config": loaded.configuration,
                    "workflowActive": rt.workflow_active(),
                    "workflowState": workflow,
                    "brokerAvailable": broker_avail.available,
                    "brokerMessage": broker_avail.message,
                    "brokerAvailability": broker_avail,
                    "logStats": log_stats,
                    "pendingBrokerRequests": broker_requests,
                    "lastEventSeq": last_event_seq,
                    "events": events,
                }))
            }

            "moduleStatus" => module_status(rt, cancel).await,

            "listCommands" => Ok(json!({
                "ok": true,
                "moduleId": MODULE_ID,
                "commands": command_descriptors(),
            })),

            "getSettingsSchema" => Ok(json!({
                "ok": true,
                "moduleId": MODULE_ID,
                "maxRulesPerBrokerRequest": MAX_BROKER_RULES_PER_REQUEST,
                "schema": settings_schema(),
            })),

            "execute" => {
                if nested_execute {
                    bail!("{ERR_VALIDATION_FAILED}: nested 'execute' command is not allowed.");
                }
                let inner_cmd = read_str(args, "commandId")
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| anyhow!("{ERR_VALIDATION_FAILED}: commandId is required."))?;
                let inner_args = args
                    .get("args")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                execute_inner(rt, &inner_cmd, &inner_args, invocation_id, cancel, true).await
            }

            "getSettings" => {
                let settings = load_settings(&rt.paths);
                let settings_diag = inspect_settings(&rt.paths);
                let loaded = DeviceConfiguration::load_from_path(&rt.paths.config_path);
                let hooks = rt.hooks();
                let broker_requests = list_broker_requests(&rt.paths, hooks.clock.now_unix_ms());
                let broker_avail = probe_broker_availability(hooks.broker_launch_resolver.as_ref());
                let workflow = load_persisted_workflow(&rt.paths, hooks.workflow_state_key.as_ref());
                Ok(json!({
                    "ok": true,
                    "moduleId": settings.module_id,
                    "revision": settings.revision,
                    "values": settings.values,
                    "settingsError": settings_diag.combined_error(),
                    "updatedAt": settings.updated_at,
                    "data": {
                        "moduleId": settings.module_id,
                        "revision": settings.revision,
                        "values": settings.values,
                        "updatedAt": settings.updated_at,
                    },
                    "configPath": loaded.config_path,
                    "configExists": loaded.exists,
                    "configError": if loaded.exists { loaded.error } else { String::new() },
                    "config": loaded.configuration,
                    "workflowActive": rt.workflow_active(),
                    "workflowState": workflow,
                    "brokerAvailable": broker_avail.available,
                    "brokerMessage": broker_avail.message,
                    "brokerAvailability": broker_avail,
                    "logStats": rt.log_stats(),
                    "pendingBrokerRequests": broker_requests,
                }))
            }

            "updateSettings" | "adb-forwarder.mappings.save" => {
                update_settings(rt, args).await
            }

            // --- Legacy Module Commands & Manifest Commands ---
            "adb-forwarder.diagnostics.summary" => {
                let summary = diagnostics_summary(rt, cancel).await?;
                Ok(command_succeeded(invocation_id, command, summary))
            }

            "adb-forwarder.devices.scan" => {
                let hooks = rt.hooks();
                let adb_path = resolve_adb_path(&read_adb_path(&rt.paths), hooks.is_macos);
                let res = run_adb_raw(rt, &adb_path, &["devices", "-l"], Duration::from_secs(10), cancel).await;
                let devices = if res.success() {
                    parse_adb_devices_detailed(&res.stdout)
                } else {
                    Vec::new()
                };
                let redacted = res.redacted_for_module(&["devices".to_string(), "-l".to_string()]);
                let mut payload = redacted.to_module_json(false);
                payload["devices"] = serde_json::to_value(&devices)?;
                payload["deviceCount"] = json!(devices.iter().filter(|d| d.authorized).count());
                payload["totalDetected"] = json!(devices.len());
                Ok(command_succeeded(invocation_id, command, payload))
            }

            "adb-forwarder.portproxy.list" => {
                let hooks = rt.hooks();
                let res = read_portproxy_readonly(hooks.runner.as_ref(), hooks.is_windows, cancel).await;
                let redacted = res.redacted_for_module(&[]);
                Ok(command_succeeded(
                    invocation_id,
                    command,
                    redacted.to_module_json(true),
                ))
            }

            "adb-forwarder.portproxy.plan" => {
                Ok(plan_portproxy(rt, invocation_id, command, args, cancel).await)
            }

            "adb-forwarder.portproxy.apply" => {
                Ok(request_portproxy_broker(rt, invocation_id, command, args, false, cancel).await)
            }

            "adb-forwarder.portproxy.revert" => {
                Ok(request_portproxy_broker(rt, invocation_id, command, args, true, cancel).await)
            }

            "adb-forwarder.forward.open" => {
                let state = rt.snapshot();
                let loaded = DeviceConfiguration::load_from_path(&rt.paths.config_path);
                let settings = load_settings(&rt.paths);
                Ok(json!({
                    "ok": true,
                    "navigation": { "type": "navigation", "toolId": MODULE_ID, "routeId": "forward" },
                    "state": state,
                    "settingsRevision": settings.revision,
                    "settings": settings.values,
                    "configPath": loaded.config_path,
                    "configExists": loaded.exists,
                    "configError": if loaded.exists { loaded.error } else { String::new() },
                    "config": loaded.configuration,
                }))
            }

            "adb-forwarder.diagnostics.open" => {
                let state = rt.snapshot();
                let hooks = rt.hooks();
                let logs = rt.read_logs(200);
                let broker_requests = list_broker_requests(&rt.paths, hooks.clock.now_unix_ms());
                Ok(json!({
                    "ok": true,
                    "navigation": { "type": "navigation", "toolId": MODULE_ID, "routeId": "diagnostics" },
                    "state": state,
                    "logs": logs,
                    "pendingBrokerRequests": broker_requests,
                }))
            }

            "adb-forwarder.logs.tail" => {
                let limit = args
                    .get("limit")
                    .and_then(Value::as_u64)
                    .map(|n| n.clamp(1, 1_000) as usize)
                    .unwrap_or(200);
                let logs = rt.read_logs(limit);
                Ok(json!({
                    "ok": true,
                    "navigation": { "type": "navigation", "toolId": MODULE_ID, "routeId": "diagnostics" },
                    "logs": logs,
                    "count": logs.len(),
                }))
            }

            // --- Config (devices.ini + adbPath) ---
            "adb-forwarder.config.get" => {
                let loaded = DeviceConfiguration::load_from_path(&rt.paths.config_path);
                let settings = load_settings(&rt.paths);
                let hooks = rt.hooks();
                let workflow = load_persisted_workflow(&rt.paths, hooks.workflow_state_key.as_ref());
                let broker_requests = list_broker_requests(&rt.paths, hooks.clock.now_unix_ms());
                Ok(json!({
                    "ok": true,
                    "moduleId": MODULE_ID,
                    "revision": settings.revision,
                    "values": settings.values,
                    "configPath": loaded.config_path,
                    "configExists": loaded.exists,
                    "configError": if loaded.exists { loaded.error } else { String::new() },
                    "config": loaded.configuration,
                    "workflowState": workflow,
                    "pendingBrokerRequests": broker_requests,
                }))
            }

            "adb-forwarder.config.save" => save_config_command(rt, args).await,

            // --- ADB forward / reverse management (non-elevated) ---
            "adb-forwarder.forwards.list" => list_socket_rules(rt, "forward", args, invocation_id, command, cancel).await,
            "adb-forwarder.reverses.list" => list_socket_rules(rt, "reverse", args, invocation_id, command, cancel).await,
            "adb-forwarder.forward.add" => mutate_socket_rule(rt, "forward", true, args, invocation_id, command, cancel).await,
            "adb-forwarder.forward.remove" => mutate_socket_rule(rt, "forward", false, args, invocation_id, command, cancel).await,
            "adb-forwarder.reverse.add" => mutate_socket_rule(rt, "reverse", true, args, invocation_id, command, cancel).await,
            "adb-forwarder.reverse.remove" => mutate_socket_rule(rt, "reverse", false, args, invocation_id, command, cancel).await,

            // --- Bounded Workflow Commands ---
            "adb-forwarder.workflow.state" => {
                let hooks = rt.hooks();
                let workflow = load_persisted_workflow(&rt.paths, hooks.workflow_state_key.as_ref());
                Ok(json!({
                    "ok": true,
                    "workflowState": workflow,
                }))
            }

            "adb-forwarder.workflow.preflight" => {
                let req = parse_workflow_request(args)?;
                let hooks = rt.hooks();
                let adb_path = resolve_adb_path(&read_adb_path(&rt.paths), hooks.is_macos);
                let env = WorkflowEnv {
                    paths: &rt.paths,
                    adb_path: &adb_path,
                    ssh_path: &hooks.ssh_path,
                    ssh_forward_path: &hooks.ssh_forward_path,
                    is_windows: hooks.is_windows,
                    runner: hooks.runner.as_ref(),
                    tcp: hooks.tcp.as_ref(),
                    clock: hooks.clock.as_ref(),
                    state_key: hooks.workflow_state_key.as_ref(),
                };
                let default_broker_available =
                    hooks.broker_launch_resolver.resolve().is_ok();
                let broker_available = read_bool(args, "brokerAvailable", default_broker_available);
                let pf = preflight(&env, &req, broker_available, cancel).await?;
                Ok(json!({
                    "ok": true,
                    "command": command,
                    "preflight": pf,
                }))
            }

            "adb-forwarder.workflow.start" => {
                let req = parse_workflow_request(args)?;
                let retry = read_bool(args, "retry", false);
                let prev_cleanup: Option<CleanupState> = if retry {
                    args.get("cleanupState")
                        .cloned()
                        .and_then(|v| serde_json::from_value(v).ok())
                } else {
                    None
                };
                let reason = read_str(args, "reason");
                let Some(wf_guard) = rt.try_begin_workflow(cancel) else {
                    bail!("{ERR_VALIDATION_FAILED}: 另一个工作流正在运行，请先取消或等待完成。");
                };
                let hooks = rt.hooks();
                let adb_path = resolve_adb_path(&read_adb_path(&rt.paths), hooks.is_macos);
                let env = WorkflowEnv {
                    paths: &rt.paths,
                    adb_path: &adb_path,
                    ssh_path: &hooks.ssh_path,
                    ssh_forward_path: &hooks.ssh_forward_path,
                    is_windows: hooks.is_windows,
                    runner: hooks.runner.as_ref(),
                    tcp: hooks.tcp.as_ref(),
                    clock: hooks.clock.as_ref(),
                    state_key: hooks.workflow_state_key.as_ref(),
                };
                let broker_rt = BrokerRuntime {
                    launch_resolver: hooks.broker_launch_resolver.as_ref(),
                    launcher: hooks.broker_launcher.as_ref(),
                };
                let wf = run_forward_with_broker(
                    &env,
                    &broker_rt,
                    &req,
                    prev_cleanup,
                    reason.as_deref(),
                    retry,
                    &wf_guard.cancel,
                )
                .await?;
                drop(wf_guard);
                let level = if wf.success {
                    "info"
                } else if wf.canceled || wf.approval_required {
                    "warning"
                } else {
                    "error"
                };
                rt.record_activity(level, &format!("workflow start: {}", wf.message))
                    .await;
                Ok(json!({
                    "ok": wf.success,
                    "command": command,
                    "workflow": wf,
                    "workflowActive": rt.workflow_active(),
                    "pendingBrokerRequests": list_broker_requests(&rt.paths, hooks.clock.now_unix_ms()),
                }))
            }

            "adb-forwarder.workflow.cleanup" => {
                let req = parse_workflow_request(args)?;
                let retry = read_bool(args, "retry", false);
                let hooks = rt.hooks();
                let cleanup: CleanupState = args
                    .get("cleanupState")
                    .cloned()
                    .and_then(|v| serde_json::from_value(v).ok())
                    .or_else(|| {
                        load_persisted_workflow(&rt.paths, hooks.workflow_state_key.as_ref())
                            .and_then(|p| serde_json::from_value(p.cleanup).ok())
                    })
                    .unwrap_or_default();
                let reason = read_str(args, "reason");
                let Some(wf_guard) = rt.try_begin_workflow(cancel) else {
                    bail!("{ERR_VALIDATION_FAILED}: 另一个工作流正在运行，请先取消或等待完成。");
                };
                let adb_path = resolve_adb_path(&read_adb_path(&rt.paths), hooks.is_macos);
                let env = WorkflowEnv {
                    paths: &rt.paths,
                    adb_path: &adb_path,
                    ssh_path: &hooks.ssh_path,
                    ssh_forward_path: &hooks.ssh_forward_path,
                    is_windows: hooks.is_windows,
                    runner: hooks.runner.as_ref(),
                    tcp: hooks.tcp.as_ref(),
                    clock: hooks.clock.as_ref(),
                    state_key: hooks.workflow_state_key.as_ref(),
                };
                let broker_rt = BrokerRuntime {
                    launch_resolver: hooks.broker_launch_resolver.as_ref(),
                    launcher: hooks.broker_launcher.as_ref(),
                };
                let wf = cleanup_forward_with_broker(
                    &env,
                    &broker_rt,
                    &req,
                    cleanup,
                    reason.as_deref(),
                    retry,
                    &wf_guard.cancel,
                )
                .await?;
                drop(wf_guard);
                let level = if wf.success {
                    "info"
                } else if wf.canceled || wf.approval_required {
                    "warning"
                } else {
                    "error"
                };
                rt.record_activity(level, &format!("workflow cleanup: {}", wf.message))
                    .await;
                Ok(json!({
                    "ok": wf.success,
                    "command": command,
                    "workflow": wf,
                    "workflowActive": rt.workflow_active(),
                    "pendingBrokerRequests": list_broker_requests(&rt.paths, hooks.clock.now_unix_ms()),
                }))
            }

            "adb-forwarder.workflow.cancel" => {
                let canceled = rt.cancel_active_workflow();
                if canceled {
                    rt.record_activity("warning", "workflow cancel signal sent")
                        .await;
                }
                Ok(json!({
                    "ok": true,
                    "canceled": canceled,
                    "workflowActive": rt.workflow_active(),
                    "message": if canceled {
                        "已发送工作流取消信号。"
                    } else {
                        "当前没有正在运行的工作流。"
                    },
                }))
            }

            "adb-forwarder.command.cancel" => {
                let target_id = read_str(args, "targetInvocationId")
                    .or_else(|| read_str(args, "invocationId"))
                    .filter(|s| !s.trim().is_empty());
                let canceled = match target_id {
                    Some(id) => rt.cancel_command(&id),
                    None => rt.cancel_active_workflow(),
                };
                Ok(json!({
                    "ok": true,
                    "canceled": canceled,
                    "workflowActive": rt.workflow_active(),
                }))
            }

            // --- Broker Request Management (no direct elevation) ---
            "adb-forwarder.broker.availability" => {
                let hooks = rt.hooks();
                let avail = probe_broker_availability(hooks.broker_launch_resolver.as_ref());
                Ok(json!({
                    "ok": true,
                    "brokerAvailable": avail.available,
                    "brokerMessage": avail.message,
                    "brokerAvailability": avail,
                    "directElevationEnabled": hooks.broker_launcher.is_enabled(),
                }))
            }

            "adb-forwarder.broker.requests.list" => {
                let hooks = rt.hooks();
                let requests = list_broker_requests(&rt.paths, hooks.clock.now_unix_ms());
                Ok(json!({
                    "ok": true,
                    "pendingBrokerRequests": requests,
                    "count": requests.len(),
                }))
            }

            "adb-forwarder.broker.requests.approve" => {
                let token = read_str(args, "token")
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| anyhow!("{ERR_VALIDATION_FAILED}: token is required."))?;
                let expected_digest = read_str(args, "expectedDigest")
                    .filter(|s| !s.trim().is_empty());
                let hooks = rt.hooks();
                let outcome = approve_broker_request(
                    &rt.paths,
                    &token,
                    expected_digest.as_deref(),
                    hooks.broker_launch_resolver.as_ref(),
                    hooks.broker_launcher.as_ref(),
                    hooks.clock.now_unix_ms(),
                    cancel,
                )
                .await;
                let requests = list_broker_requests(&rt.paths, hooks.clock.now_unix_ms());
                match outcome {
                    BrokerExecutionOutcome::Applied {
                        exit_code,
                        changed,
                        message,
                    } => {
                        rt.record_activity(
                            "info",
                            &format!("broker request approved exit={exit_code} changed={changed}: {message}"),
                        )
                        .await;
                        let pp_after =
                            read_portproxy_readonly(hooks.runner.as_ref(), hooks.is_windows, cancel)
                                .await;
                        let current_rules = if pp_after.success() {
                            parse_portproxy_output(&pp_after.stdout)
                        } else {
                            Vec::new()
                        };
                        Ok(command_succeeded(
                            invocation_id,
                            command,
                            json!({
                                "moduleId": MODULE_ID,
                                "token": token,
                                "exitCode": exit_code,
                                "changed": changed,
                                "message": message,
                                "currentRules": current_rules,
                                "pendingBrokerRequests": requests,
                            }),
                        ))
                    }
                    BrokerExecutionOutcome::ApprovalRequired { message } => {
                        let mut env = command_failed(
                            invocation_id,
                            command,
                            "permission-required",
                            ERR_PERMISSION_REQUIRED,
                            &message,
                            false,
                            Some(json!({
                                "moduleId": MODULE_ID,
                                "broker": "mpt-broker",
                                "requestToken": token,
                                "requiresBroker": true,
                            })),
                        );
                        env["pendingBrokerRequests"] =
                            serde_json::to_value(requests).unwrap_or(Value::Array(Vec::new()));
                        Ok(env)
                    }
                    BrokerExecutionOutcome::Failed {
                        exit_code,
                        code,
                        message,
                        ..
                    } => {
                        rt.record_activity(
                            "warning",
                            &format!("broker request failed exit={exit_code:?}: {message}"),
                        )
                        .await;
                        let mut env = command_failed(
                            invocation_id,
                            command,
                            "failed",
                            code,
                            &message,
                            false,
                            Some(json!({
                                "moduleId": MODULE_ID,
                                "broker": "mpt-broker",
                                "requestToken": token,
                                "exitCode": exit_code,
                            })),
                        );
                        env["pendingBrokerRequests"] =
                            serde_json::to_value(requests).unwrap_or(Value::Array(Vec::new()));
                        Ok(env)
                    }
                }
            }

            "adb-forwarder.broker.requests.cancel" => {
                let token = read_str(args, "token")
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| anyhow!("{ERR_VALIDATION_FAILED}: token is required."))?;
                let removed = cancel_broker_request(&rt.paths, &token)?;
                if removed {
                    let short = token.get(..8).unwrap_or(&token);
                    rt.record_activity("info", &format!("broker request canceled: {short}"))
                        .await;
                }
                let hooks = rt.hooks();
                let requests = list_broker_requests(&rt.paths, hooks.clock.now_unix_ms());
                Ok(json!({
                    "ok": true,
                    "removed": removed,
                    "pendingBrokerRequests": requests,
                }))
            }

            // --- USB / Device / Portproxy Events ---
            "adb-forwarder.events.poll" => {
                let since_seq = args.get("sinceSeq").and_then(Value::as_u64).unwrap_or(0);
                let (last_event_seq, events) = rt.events_since(since_seq);
                Ok(json!({
                    "ok": true,
                    "lastEventSeq": last_event_seq,
                    "events": events,
                }))
            }

            _ => bail!("{ERR_NOT_FOUND}: Command '{command}' is not implemented by AdbForwarder."),
        }
    })
}

async fn module_status(rt: &RootRuntime, cancel: &CancellationToken) -> Result<Value> {
    if cancel.is_cancelled() {
        bail!("{ERR_COMMAND_CANCELLED}: 状态检查已取消。");
    }
    let hooks = rt.hooks();
    let adb_path = resolve_adb_path(&read_adb_path(&rt.paths), hooks.is_macos);
    let adb = run_adb_raw(rt, &adb_path, &["version"], Duration::from_secs(3), cancel).await;
    if cancel.is_cancelled() {
        bail!("{ERR_COMMAND_CANCELLED}: 状态检查已取消。");
    }
    let devices = if adb.available {
        run_adb_raw(rt, &adb_path, &["devices", "-l"], Duration::from_secs(5), cancel).await
    } else {
        ProcessResult::missing(&adb_path, &format!("{adb_path} executable was not found on PATH."))
    };
    if cancel.is_cancelled() {
        bail!("{ERR_COMMAND_CANCELLED}: 状态检查已取消。");
    }
    let portproxy = read_portproxy_readonly(hooks.runner.as_ref(), hooks.is_windows, cancel).await;
    if cancel.is_cancelled() {
        bail!("{ERR_COMMAND_CANCELLED}: 状态检查已取消。");
    }
    let portproxy_rules = if portproxy.success() {
        parse_portproxy_output(&portproxy.stdout)
    } else {
        Vec::new()
    };

    let loaded = DeviceConfiguration::load_from_path(&rt.paths.config_path);
    let config_error = if loaded.exists {
        loaded.error.clone()
    } else {
        String::new()
    };
    let settings_diag = inspect_settings(&rt.paths);
    let settings_error = settings_diag.combined_error();
    let broker_avail = probe_broker_availability(hooks.broker_launch_resolver.as_ref());
    let now_ms = hooks.clock.now_unix_ms();
    let broker_requests = list_broker_requests(&rt.paths, now_ms);
    let pending_broker_count = broker_requests.iter().filter(|r| !r.expired).count();
    let expired_broker_count = broker_requests.iter().filter(|r| r.expired).count();
    let log_stats = rt.log_stats();
    let svc_state = rt.snapshot();
    let workflow_active = rt.workflow_active();

    let portproxy_check_ok = if hooks.is_windows {
        portproxy.success()
    } else {
        true
    };
    let checks = vec![
        json!({
            "id": "adb.available",
            "label": "ADB executable",
            "ok": adb.success(),
            "applicable": true,
            "message": redact_secrets(&adb.message()),
        }),
        json!({
            "id": "adb.devices",
            "label": "ADB devices",
            "ok": devices.success(),
            "applicable": true,
            "message": redact_secrets(&devices.message()),
        }),
        json!({
            "id": "windows.portproxy",
            "label": "Windows portproxy",
            "ok": portproxy_check_ok,
            "applicable": hooks.is_windows,
            "message": redact_secrets(&portproxy.message()),
        }),
        json!({
            "id": "windows.portproxy.rules",
            "label": "Portproxy rules",
            "ok": portproxy_check_ok,
            "applicable": hooks.is_windows,
            "message": if hooks.is_windows {
                format!("{} v4tov4 rule(s) detected.", portproxy_rules.len())
            } else {
                "Not applicable on this platform.".to_string()
            },
        }),
        json!({
            "id": "config.status",
            "label": "Device & settings config",
            "ok": config_error.is_empty() && settings_error.is_empty(),
            "applicable": true,
            "message": if !config_error.is_empty() {
                redact_secrets(&config_error)
            } else if !settings_error.is_empty() {
                redact_secrets(&settings_error)
            } else if loaded.exists {
                "Configuration loaded cleanly.".to_string()
            } else {
                "No devices.ini configured (idle mode).".to_string()
            },
        }),
        json!({
            "id": "broker.availability",
            "label": "Elevated broker",
            "ok": !hooks.is_windows || broker_avail.available,
            "applicable": hooks.is_windows,
            "message": redact_secrets(&broker_avail.message),
        }),
        json!({
            "id": "logs.health",
            "label": "Service log storage",
            "ok": log_stats.last_error.is_empty(),
            "applicable": true,
            "message": if log_stats.last_error.is_empty() {
                format!(
                    "{} byte(s), {} rotated backup(s), {} rotation(s).",
                    log_stats.bytes, log_stats.rotated_files, log_stats.rotation_count
                )
            } else {
                redact_secrets(&log_stats.last_error)
            },
        }),
    ];
    let all_ok = checks
        .iter()
        .filter(|c| c.get("applicable").and_then(Value::as_bool).unwrap_or(true))
        .all(|c| c.get("ok").and_then(Value::as_bool).unwrap_or(false));
    let summary = if all_ok {
        if hooks.is_windows {
            "ADB, configuration, logs, and Windows portproxy diagnostics are healthy.".to_string()
        } else {
            "ADB, configuration, and log diagnostics are healthy.".to_string()
        }
    } else {
        checks
            .iter()
            .filter(|c| c.get("applicable").and_then(Value::as_bool).unwrap_or(true))
            .filter(|c| !c.get("ok").and_then(Value::as_bool).unwrap_or(false))
            .map(|c| {
                format!(
                    "{}: {}",
                    c.get("label").and_then(Value::as_str).unwrap_or(""),
                    c.get("message").and_then(Value::as_str).unwrap_or("")
                )
            })
            .collect::<Vec<_>>()
            .join("; ")
    };

    let platform = if hooks.is_windows {
        "windows"
    } else if hooks.is_macos {
        "macos"
    } else {
        "portable"
    };
    let active_alerts = pending_broker_count + usize::from(!config_error.is_empty()) + usize::from(!settings_error.is_empty());
    let snapshot = json!({
        "moduleId": MODULE_ID,
        "platform": platform,
        "state": if all_ok { "running" } else { "degraded" },
        "summary": summary,
        "updatedAt": crate::time_util::format_unix_ms(now_ms),
        "checks": checks,
        "activeAlerts": active_alerts,
        "configValid": config_error.is_empty(),
        "configError": config_error,
        "settingsError": settings_error,
        "brokerAvailable": broker_avail.available,
        "brokerMessage": broker_avail.message,
        "workflowActive": workflow_active,
        "pendingBrokerCount": pending_broker_count,
        "expiredBrokerCount": expired_broker_count,
        "logStats": log_stats,
        "serviceHealth": svc_state.health,
        "serviceLastRefreshAt": svc_state.updated_at,
        "serviceLastError": svc_state.last_error,
        "serviceRefreshCount": svc_state.refresh_count,
    });
    Ok(json!({
        "ok": true,
        "data": snapshot.clone(),
        "status": snapshot,
    }))
}

async fn diagnostics_summary(rt: &RootRuntime, cancel: &CancellationToken) -> Result<Value> {
    if cancel.is_cancelled() {
        bail!("{ERR_COMMAND_CANCELLED}: 诊断已取消。");
    }
    let hooks = rt.hooks();
    let adb_path = resolve_adb_path(&read_adb_path(&rt.paths), hooks.is_macos);
    let adb_version = run_adb_raw(rt, &adb_path, &["version"], Duration::from_secs(3), cancel).await;
    if cancel.is_cancelled() {
        bail!("{ERR_COMMAND_CANCELLED}: 诊断已取消。");
    }
    let devices = if adb_version.available {
        run_adb_raw(rt, &adb_path, &["devices", "-l"], Duration::from_secs(10), cancel).await
    } else {
        ProcessResult::missing(&adb_path, &format!("{adb_path} executable was not found on PATH."))
    };
    if cancel.is_cancelled() {
        bail!("{ERR_COMMAND_CANCELLED}: 诊断已取消。");
    }
    let forwards = if adb_version.available {
        run_adb_raw(rt, &adb_path, &["forward", "--list"], Duration::from_secs(5), cancel).await
    } else {
        ProcessResult::missing(&adb_path, &format!("{adb_path} executable was not found on PATH."))
    };
    if cancel.is_cancelled() {
        bail!("{ERR_COMMAND_CANCELLED}: 诊断已取消。");
    }
    let reverses = if adb_version.available {
        run_adb_raw(rt, &adb_path, &["reverse", "--list"], Duration::from_secs(5), cancel).await
    } else {
        ProcessResult::missing(&adb_path, &format!("{adb_path} executable was not found on PATH."))
    };
    if cancel.is_cancelled() {
        bail!("{ERR_COMMAND_CANCELLED}: 诊断已取消。");
    }
    let portproxy = read_portproxy_readonly(hooks.runner.as_ref(), hooks.is_windows, cancel).await;
    if cancel.is_cancelled() {
        bail!("{ERR_COMMAND_CANCELLED}: 诊断已取消。");
    }

    let fwd_rules = if forwards.success() {
        parse_adb_socket_rules(&forwards.stdout, None)
    } else {
        Vec::new()
    };
    let rev_rules = if reverses.success() {
        parse_adb_socket_rules(&reverses.stdout, None)
    } else {
        Vec::new()
    };
    let device_details = if devices.success() {
        parse_adb_devices_detailed(&devices.stdout)
    } else {
        Vec::new()
    };
    let logs = rt.read_logs(100);
    let broker_requests = list_broker_requests(&rt.paths, hooks.clock.now_unix_ms());
    let broker_avail = probe_broker_availability(hooks.broker_launch_resolver.as_ref());
    let loaded = DeviceConfiguration::load_from_path(&rt.paths.config_path);
    let settings = load_settings(&rt.paths);
    let settings_diag = inspect_settings(&rt.paths);
    let workflow = load_persisted_workflow(&rt.paths, hooks.workflow_state_key.as_ref());

    Ok(json!({
        "moduleId": MODULE_ID,
        "dataDirectory": crate::config::safe_data_dir_label(&rt.paths.tool_data_dir),
        "platform": if hooks.is_windows { "windows" } else if hooks.is_macos { "macos" } else { "portable" },
        "adbVersion": adb_version.redacted_for_module(&["version".to_string()]).to_module_json(false),
        "devices": devices.redacted_for_module(&["devices".to_string(), "-l".to_string()]).to_module_json(false),
        "deviceDetails": device_details,
        "forwards": fwd_rules,
        "reverses": rev_rules,
        "portproxy": portproxy.redacted_for_module(&[]).to_module_json(true),
        "serviceState": rt.snapshot(),
        "settingsRevision": settings.revision,
        "settingsError": settings_diag.combined_error(),
        "configPath": loaded.config_path,
        "configExists": loaded.exists,
        "configError": if loaded.exists { loaded.error } else { String::new() },
        "workflowActive": rt.workflow_active(),
        "workflowState": workflow,
        "brokerAvailable": broker_avail.available,
        "brokerMessage": broker_avail.message,
        "brokerAvailability": broker_avail,
        "pendingBrokerRequests": broker_requests,
        "logStats": rt.log_stats(),
        "logs": logs,
    }))
}

async fn update_settings(rt: &RootRuntime, args: &Map<String, Value>) -> Result<Value> {
    let current = load_settings(&rt.paths);
    let expected = args
        .get("expectedRevision")
        .and_then(Value::as_u64)
        .unwrap_or(current.revision);
    if expected != current.revision {
        bail!(
            "{ERR_SETTINGS_CONFLICT}: Settings revision conflict: expected {expected}, current {}.",
            current.revision
        );
    }

    let patch = if let Some(Value::Object(p)) = args.get("patch") {
        p.clone()
    } else {
        let mut fallback = args.clone();
        fallback.remove("expectedRevision");
        fallback.remove("invocationId");
        fallback
    };

    if let Some(adb_val) = patch.get("adbPath") {
        let Some(s) = adb_val.as_str() else {
            bail!("{ERR_VALIDATION_FAILED}: adbPath must be a string.");
        };
        validate_adb_path(s)?;
    }
    if let Some(mode_val) = patch.get("applyMode") {
        let Some(s) = mode_val.as_str() else {
            bail!("{ERR_VALIDATION_FAILED}: applyMode must be 'brokered'.");
        };
        if !s.eq_ignore_ascii_case("brokered") {
            bail!("{ERR_VALIDATION_FAILED}: applyMode must be 'brokered'.");
        }
    }
    if let Some(mappings_val) = patch.get("mappings") {
        if !mappings_val.is_array() {
            bail!("{ERR_VALIDATION_FAILED}: mappings must be an array.");
        }
    }

    let merged = merge_settings(&merge_settings(&default_settings(), &current.values), &patch);
    if let Some(mode) = merged.get("applyMode").and_then(Value::as_str) {
        if !mode.eq_ignore_ascii_case("brokered") {
            bail!("{ERR_VALIDATION_FAILED}: applyMode must be 'brokered'.");
        }
    }
    if let Some(adb_str) = merged.get("adbPath").and_then(Value::as_str) {
        validate_adb_path(adb_str)?;
    }
    let (_, messages) = parse_mappings(&merged);
    if !messages.is_empty() {
        bail!("{ERR_VALIDATION_FAILED}: {}", messages.join("; "));
    }

    let next_rev = current.revision.checked_add(1).context("revision overflow")?;
    let previous_settings_bytes = std::fs::read(&rt.paths.settings_path).ok();
    let settings_bytes = serde_json::to_vec_pretty(&Value::Object(merged.clone()))?;
    crate::config::write_atomic_replace(&rt.paths.settings_path, &settings_bytes)?;
    if let Err(err) = crate::config::write_settings_revision(&rt.paths, next_rev) {
        if let Some(prev) = previous_settings_bytes {
            let _ = crate::config::write_atomic_replace(&rt.paths.settings_path, &prev);
        } else {
            let _ = std::fs::remove_file(&rt.paths.settings_path);
        }
        return Err(err);
    }

    rt.record_activity("info", &format!("settings updated to revision {next_rev}"))
        .await;
    rt.notify_settings_changed();
    let hooks = rt.hooks();
    let updated_at = crate::time_util::format_unix_ms(hooks.clock.now_unix_ms());
    let values_json = Value::Object(merged);
    let snapshot = json!({
        "moduleId": MODULE_ID,
        "revision": next_rev,
        "values": values_json.clone(),
        "updatedAt": updated_at,
    });
    let loaded = DeviceConfiguration::load_from_path(&rt.paths.config_path);
    Ok(json!({
        "ok": true,
        "moduleId": MODULE_ID,
        "revision": next_rev,
        "values": values_json,
        "updatedAt": updated_at,
        "data": snapshot,
        "configPath": loaded.config_path,
        "configExists": loaded.exists,
        "configError": if loaded.exists { loaded.error } else { String::new() },
        "config": loaded.configuration,
    }))
}

async fn save_config_command(rt: &RootRuntime, args: &Map<String, Value>) -> Result<Value> {
    let current = load_settings(&rt.paths);
    if let Some(expected) = args.get("expectedRevision").and_then(Value::as_u64) {
        if expected != current.revision {
            bail!(
                "{ERR_SETTINGS_CONFLICT}: Settings revision conflict: expected {expected}, current {}.",
                current.revision
            );
        }
    }

    // Validate adbPath BEFORE writing devices.ini so invalid input never leaves partial saves.
    let new_adb_path = match args.get("adbPath") {
        Some(Value::String(s)) => {
            let trimmed = s.trim().to_string();
            validate_adb_path(&trimmed)?;
            Some(trimmed)
        }
        Some(Value::Null) | None => None,
        Some(_) => bail!("{ERR_VALIDATION_FAILED}: adbPath must be a string."),
    };

    let config_val = args
        .get("config")
        .or_else(|| args.get("devices"))
        .cloned()
        .unwrap_or_else(|| Value::Object(args.clone()));
    let config = parse_device_configuration(&config_val)?;
    config.validate()?;

    let previous_ini_bytes = std::fs::read(&rt.paths.config_path).ok();
    config.save_to_path(&rt.paths.config_path)?;

    let mut next_rev = current.revision;
    let mut next_values = current.values;
    if let Some(adb_path) = new_adb_path {
        next_values.insert("adbPath".to_string(), Value::String(adb_path));
        next_rev = current.revision.checked_add(1).context("revision overflow")?;
        if let Err(err) = save_settings(&rt.paths, next_rev, &next_values) {
            if let Some(prev) = previous_ini_bytes {
                let _ = crate::config::write_atomic_replace(&rt.paths.config_path, &prev);
            } else {
                let _ = std::fs::remove_file(&rt.paths.config_path);
            }
            return Err(err);
        }
    }

    rt.record_activity(
        "info",
        &format!(
            "config saved: {} wired, {} wifi, revision {next_rev}",
            config.forward_devices.len(),
            config.wifi_devices.len()
        ),
    )
    .await;
    rt.notify_settings_changed();
    let loaded = DeviceConfiguration::load_from_path(&rt.paths.config_path);
    Ok(json!({
        "ok": true,
        "moduleId": MODULE_ID,
        "revision": next_rev,
        "values": next_values,
        "configPath": loaded.config_path,
        "configExists": loaded.exists,
        "configError": if loaded.exists { loaded.error } else { String::new() },
        "config": loaded.configuration,
    }))
}

fn validate_adb_path(value: &str) -> Result<()> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        bail!("{ERR_VALIDATION_FAILED}: ADB 可执行文件路径不能为空。");
    }
    if trimmed.chars().any(char::is_control) {
        bail!("{ERR_VALIDATION_FAILED}: ADB 可执行文件路径包含无效控制字符。");
    }
    Ok(())
}

fn parse_device_configuration(value: &Value) -> Result<DeviceConfiguration> {
    let obj = value
        .as_object()
        .ok_or_else(|| anyhow!("{ERR_VALIDATION_FAILED}: config must be an object."))?;
    let mut forward_devices = Vec::new();
    if let Some(arr) = obj.get("forwardDevices").and_then(Value::as_array) {
        for item in arr {
            let entry = item
                .as_object()
                .ok_or_else(|| anyhow!("{ERR_VALIDATION_FAILED}: forwardDevices item must be an object."))?;
            let device_id = read_str(entry, "deviceId").unwrap_or_default();
            let port = crate::model::read_port(entry, "port");
            forward_devices.push(ForwardDeviceConfig { device_id, port });
        }
    }
    let wakeup_pad_device_id = read_str(obj, "wakeupPadDeviceId").unwrap_or_default();
    let mut wifi_devices = Vec::new();
    if let Some(arr) = obj.get("wifiDevices").and_then(Value::as_array) {
        for item in arr {
            let entry = item
                .as_object()
                .ok_or_else(|| anyhow!("{ERR_VALIDATION_FAILED}: wifiDevices item must be an object."))?;
            let name = read_str(entry, "name").unwrap_or_default();
            let enabled = read_bool(entry, "enabled", true);
            let usb_serial = read_str(entry, "usbSerial").unwrap_or_default();
            let host = read_str(entry, "host").unwrap_or_default();
            let port = crate::model::read_port(entry, "port");
            let interval_seconds = entry
                .get("intervalSeconds")
                .map(|v| {
                    v.as_u64()
                        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
                        .unwrap_or(0)
                })
                .unwrap_or(60) as u32;
            wifi_devices.push(WifiDeviceConfig {
                name,
                enabled,
                usb_serial,
                host,
                port,
                interval_seconds,
            });
        }
    }
    Ok(DeviceConfiguration {
        forward_devices,
        wakeup_pad_device_id,
        wifi_devices,
    })
}

async fn plan_portproxy(
    rt: &RootRuntime,
    invocation_id: &str,
    command_id: &str,
    args: &Map<String, Value>,
    cancel: &CancellationToken,
) -> Value {
    match build_portproxy_plan(rt, args, false, cancel).await {
        Ok((plan, current_state)) => {
            let conflicts: Vec<Value> = plan
                .conflicting_apply_rules()
                .into_iter()
                .map(|(desired, existing)| {
                    json!({
                        "desired": desired,
                        "existing": existing,
                    })
                })
                .collect();
            let exceeds_limit = plan.to_apply.len() > MAX_BROKER_RULES_PER_REQUEST;
            command_succeeded(
                invocation_id,
                command_id,
                json!({
                    "moduleId": MODULE_ID,
                    "plan": plan,
                    "conflicts": conflicts,
                    "exceedsBrokerRuleLimit": exceeds_limit,
                    "maxRulesPerBrokerRequest": MAX_BROKER_RULES_PER_REQUEST,
                    "currentState": current_state.map(|s| s.redacted_for_module(&[]).to_module_json(true)),
                }),
            )
        }
        Err((code, messages)) => command_failed(
            invocation_id,
            command_id,
            "failed",
            code,
            &messages.join("; "),
            false,
            None,
        ),
    }
}

async fn request_portproxy_broker(
    rt: &RootRuntime,
    invocation_id: &str,
    command_id: &str,
    args: &Map<String, Value>,
    revert: bool,
    cancel: &CancellationToken,
) -> Value {
    let (plan, _current_state) = match build_portproxy_plan(rt, args, revert, cancel).await {
        Ok(res) => res,
        Err((code, messages)) => {
            return command_failed(
                invocation_id,
                command_id,
                "failed",
                code,
                &messages.join("; "),
                false,
                None,
            );
        }
    };

    let (action, action_id, fallback_reason, rules_for_request, remaining_removals) = if revert {
        (
            ACTION_REMOVE,
            ACTION_ID_REMOVE,
            "Revert configured ADB port forwarding rules through mpt-broker.",
            plan.to_remove.clone(),
            Vec::new(),
        )
    } else if !plan.to_apply.is_empty() {
        let conflicts = plan.conflicting_apply_rules();
        if !conflicts.is_empty() {
            let conflict_list = conflicts
                .iter()
                .map(|(desired, existing)| {
                    format!(
                        "{}:{} currently points to {}:{} (desired {}:{})",
                        desired.listen_address,
                        desired.listen_port,
                        existing.connect_address,
                        existing.connect_port,
                        desired.connect_address,
                        desired.connect_port,
                    )
                })
                .collect::<Vec<_>>()
                .join("; ");
            return command_failed(
                invocation_id,
                command_id,
                "failed",
                ERR_VALIDATION_FAILED,
                &format!(
                    "mpt-broker Ensure 不会覆盖已有冲突监听规则；请先申请移除旧规则后再应用：{conflict_list}"
                ),
                false,
                Some(json!({
                    "moduleId": MODULE_ID,
                    "requiresRevertFirst": true,
                    "conflicts": conflicts.iter().map(|(d, e)| json!({ "desired": d, "existing": e })).collect::<Vec<_>>(),
                    "plan": plan,
                })),
            );
        }
        (
            ACTION_ENSURE,
            ACTION_ID_APPLY,
            "Apply configured ADB port forwarding rules through mpt-broker.",
            plan.to_apply.clone(),
            plan.to_remove.clone(),
        )
    } else if !plan.to_remove.is_empty() {
        (
            ACTION_REMOVE,
            ACTION_ID_REMOVE,
            "Remove disabled ADB port forwarding rules through mpt-broker.",
            plan.to_remove.clone(),
            Vec::new(),
        )
    } else {
        return command_succeeded(
            invocation_id,
            command_id,
            json!({
                "moduleId": MODULE_ID,
                "noop": true,
                "changed": false,
                "message": "当前 PortProxy 状态已与配置一致，无需生成 Broker 审批请求。",
                "plan": plan,
            }),
        );
    };

    if rules_for_request.len() > MAX_BROKER_RULES_PER_REQUEST {
        return command_failed(
            invocation_id,
            command_id,
            "failed",
            ERR_VALIDATION_FAILED,
            &format!(
                "单次 mpt-broker 审批请求最多支持 {MAX_BROKER_RULES_PER_REQUEST} 条唯一规则（当前 {} 条），请拆分后提交。",
                rules_for_request.len()
            ),
            false,
            Some(json!({
                "moduleId": MODULE_ID,
                "maxRulesPerBrokerRequest": MAX_BROKER_RULES_PER_REQUEST,
                "requestedRuleCount": rules_for_request.len(),
                "plan": plan,
            })),
        );
    }

    let reason = read_str(args, "reason")
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| fallback_reason.to_string());

    let hooks = rt.hooks();
    let broker_launch = match hooks.broker_launch_resolver.resolve() {
        Ok(launch) => launch,
        Err(err) => {
            let mut env = command_failed(
                invocation_id,
                command_id,
                "failed",
                ERR_RUNTIME_UNAVAILABLE,
                &err,
                false,
                Some(json!({
                    "moduleId": MODULE_ID,
                    "broker": "mpt-broker",
                    "actionId": action_id,
                    "permissionLevel": "elevated",
                    "requiresBroker": true,
                    "scope": plan.scope(),
                    "reason": reason,
                })),
            );
            env["plan"] = serde_json::to_value(&plan).unwrap_or(Value::Null);
            return env;
        }
    };

    let request_record = match create_broker_request_for_broker(
        &rt.paths,
        &broker_launch,
        action,
        action_id,
        &rules_for_request,
        &plan.current_rules,
        Some(&plan),
        &reason,
        &remaining_removals,
        hooks.clock.now_unix_ms(),
    ) {
        Ok(rec) => rec,
        Err(err) => {
            return command_failed(
                invocation_id,
                command_id,
                "failed",
                ERR_VALIDATION_FAILED,
                &err.to_string(),
                false,
                None,
            );
        }
    };

    let staged = crate::broker::StagedBrokerApproval {
        token: request_record.token.clone(),
        request_path: std::path::PathBuf::from(&request_record.request_file),
        digest_sha256: request_record.digest.clone(),
        broker_path: std::path::PathBuf::from(&request_record.broker_path),
        broker_sha256: request_record.broker_sha256.clone(),
        pre_state_sha256: request_record.pre_state_sha256.clone(),
        action: request_record.action.clone(),
        rules: request_record.rules.clone(),
        created_at: request_record.created_at.clone(),
        expires_at: request_record.expires_at.clone(),
    };
    let broker_args = build_execute_request_args(&staged);
    let short_tok = request_record.token.get(..8).unwrap_or(&request_record.token);
    rt.record_activity(
        "info",
        &format!("broker request staged {short_tok} action={action} rules={}", rules_for_request.len()),
    )
    .await;

    let details = json!({
        "moduleId": MODULE_ID,
        "broker": "mpt-broker",
        "privilegedBroker": "PrivilegedBroker",
        "action": action,
        "actionId": action_id,
        "permissionLevel": "elevated",
        "requiresBroker": true,
        "scope": plan.scope(),
        "reason": reason,
        "expectedChange": plan.expected_change_json(),
        "rollback": plan.rollback,
        "desiredMappings": plan.desired_mappings,
        "currentRules": plan.current_rules,
        "warnings": plan.warnings,
        "remainingRemovals": remaining_removals,
        "partialFailurePolicy": "Execute rollback steps in order through NetworkBroker and append audit entries for each elevated action.",
        "requestFile": request_record.request_file,
        "requestToken": request_record.token,
        "requestDigest": request_record.digest,
        "brokerPath": request_record.broker_path,
        "brokerSha256": request_record.broker_sha256,
        "brokerArgs": broker_args,
        "expiresAt": request_record.expires_at,
        "preStateSha256": request_record.pre_state_sha256,
    });
    let mut envelope = command_failed(
        invocation_id,
        command_id,
        "permission-required",
        ERR_PERMISSION_REQUIRED,
        &format!("Broker approval required for {action_id}."),
        false,
        Some(details),
    );
    envelope["pendingBrokerRequests"] =
        serde_json::to_value(list_broker_requests(&rt.paths, hooks.clock.now_unix_ms()))
            .unwrap_or(Value::Array(Vec::new()));
    envelope["plan"] = serde_json::to_value(&plan).unwrap_or(Value::Null);
    envelope
}

async fn build_portproxy_plan(
    rt: &RootRuntime,
    args: &Map<String, Value>,
    revert: bool,
    cancel: &CancellationToken,
) -> std::result::Result<(AdbPortProxyPlan, Option<ProcessResult>), (&'static str, Vec<String>)> {
    if cancel.is_cancelled() {
        return Err((ERR_COMMAND_CANCELLED, vec!["操作已取消。".to_string()]));
    }
    let settings = load_settings(&rt.paths);
    let merged = merge_settings(&settings.values, args);
    let (mappings, messages) = parse_mappings(&merged);
    if !messages.is_empty() {
        return Err((ERR_VALIDATION_FAILED, messages));
    }

    let mut warnings = Vec::new();
    let mut current_state: Option<ProcessResult> = None;
    let current_rules = if let Some(arr) = merged.get("currentRules").and_then(Value::as_array) {
        parse_rules_json(arr)
    } else if let Some(text) = merged.get("currentPortProxyText").and_then(Value::as_str) {
        parse_portproxy_output(text)
    } else {
        let hooks = rt.hooks();
        let state = read_portproxy_readonly(hooks.runner.as_ref(), hooks.is_windows, cancel).await;
        if cancel.is_cancelled() {
            return Err((ERR_COMMAND_CANCELLED, vec!["操作已取消。".to_string()]));
        }
        let rules = if state.success() {
            parse_portproxy_output(&state.stdout)
        } else {
            warnings.push(state.message());
            Vec::new()
        };
        current_state = Some(state);
        rules
    };

    let plan = if revert {
        create_revert_plan(&mappings, &current_rules, &warnings)
    } else {
        create_apply_plan(&mappings, &current_rules, &warnings)
    };
    Ok((plan, current_state))
}

async fn list_socket_rules(
    rt: &RootRuntime,
    kind: &str,
    args: &Map<String, Value>,
    invocation_id: &str,
    command_id: &str,
    cancel: &CancellationToken,
) -> Result<Value> {
    let serial = read_str(args, "serial").filter(|s| !s.trim().is_empty());
    if let Some(s) = &serial {
        validate_safe_adb_token(s, "serial")?;
    }
    let hooks = rt.hooks();
    let adb_path = resolve_adb_path(&read_adb_path(&rt.paths), hooks.is_macos);
    let mut cmd_args = Vec::new();
    if let Some(s) = &serial {
        cmd_args.push("-s".to_string());
        cmd_args.push(s.clone());
    }
    cmd_args.push(kind.to_string());
    cmd_args.push("--list".to_string());
    let res = hooks
        .runner
        .run(
            ProcessRequest {
                program: adb_path,
                args: cmd_args.clone(),
                timeout: Duration::from_secs(6),
                stdin: None,
            },
            cancel,
        )
        .await;
    if cancel.is_cancelled() {
        return Ok(command_failed(
            invocation_id,
            command_id,
            "canceled",
            ERR_COMMAND_CANCELLED,
            "操作已取消。",
            false,
            None,
        ));
    }
    let rules = if res.success() {
        parse_adb_socket_rules(&res.stdout, serial.as_deref())
    } else {
        Vec::new()
    };
    let mut payload = res.redacted_for_module(&cmd_args).to_module_json(false);
    payload["rules"] = serde_json::to_value(rules)?;
    Ok(command_succeeded(invocation_id, command_id, payload))
}

async fn mutate_socket_rule(
    rt: &RootRuntime,
    kind: &str,
    add: bool,
    args: &Map<String, Value>,
    invocation_id: &str,
    command_id: &str,
    cancel: &CancellationToken,
) -> Result<Value> {
    let serial = read_str(args, "serial").filter(|s| !s.trim().is_empty());
    if let Some(s) = &serial {
        validate_safe_adb_token(s, "serial")?;
    }
    let local = read_str(args, "local").unwrap_or_default();
    let remote = read_str(args, "remote").unwrap_or_default();
    let all_interfaces = read_bool(args, "allInterfaces", false);

    let mut cmd_args = Vec::new();
    if let Some(s) = &serial {
        cmd_args.push("-s".to_string());
        cmd_args.push(s.clone());
    }
    if add {
        if kind == "forward" && all_interfaces {
            cmd_args.push("-a".to_string());
        }
        validate_socket_spec(&local, "local")?;
        validate_socket_spec(&remote, "remote")?;
        cmd_args.push(kind.to_string());
        if kind == "forward" {
            cmd_args.push(local);
            cmd_args.push(remote);
        } else {
            cmd_args.push(remote);
            cmd_args.push(local);
        }
    } else {
        let target = if kind == "forward" {
            validate_socket_spec(&local, "local")?;
            local
        } else {
            validate_socket_spec(&remote, "remote")?;
            remote
        };
        cmd_args.push(kind.to_string());
        cmd_args.push("--remove".to_string());
        cmd_args.push(target);
    }

    let hooks = rt.hooks();
    let adb_path = resolve_adb_path(&read_adb_path(&rt.paths), hooks.is_macos);
    let res = hooks
        .runner
        .run(
            ProcessRequest {
                program: adb_path,
                args: cmd_args.clone(),
                timeout: Duration::from_secs(8),
                stdin: None,
            },
            cancel,
        )
        .await;
    if cancel.is_cancelled() {
        return Ok(command_failed(
            invocation_id,
            command_id,
            "canceled",
            ERR_COMMAND_CANCELLED,
            "操作已取消。",
            false,
            None,
        ));
    }
    if !res.success() {
        return Ok(command_failed(
            invocation_id,
            command_id,
            "failed",
            ERR_VALIDATION_FAILED,
            &redact_secrets(&res.message()),
            false,
            None,
        ));
    }
    Ok(command_succeeded(
        invocation_id,
        command_id,
        res.redacted_for_module(&cmd_args).to_module_json(false),
    ))
}

fn validate_safe_adb_token(value: &str, name: &str) -> Result<()> {
    if value.trim().is_empty() || value.starts_with('-') || value.chars().any(char::is_control) {
        bail!("{ERR_VALIDATION_FAILED}: invalid {name} parameter.");
    }
    Ok(())
}

fn validate_socket_spec(spec: &str, name: &str) -> Result<()> {
    let trimmed = spec.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') || trimmed.chars().any(char::is_control) {
        bail!("{ERR_VALIDATION_FAILED}: invalid socket spec for {name}.");
    }
    let valid_prefix = ["tcp:", "localabstract:", "localreserved:", "localfilesystem:", "dev:", "jdwp:", "vsock:"]
        .iter()
        .any(|p| trimmed.starts_with(p));
    if !valid_prefix {
        bail!("{ERR_VALIDATION_FAILED}: {name} must start with a supported ADB socket prefix (e.g. tcp:5555).");
    }
    if let Some(port_str) = trimmed.strip_prefix("tcp:") {
        let port: u16 = port_str
            .parse()
            .map_err(|_| anyhow!("{ERR_VALIDATION_FAILED}: invalid tcp port in {name}."))?;
        if port == 0 {
            bail!("{ERR_VALIDATION_FAILED}: tcp port in {name} must be between 1 and 65535.");
        }
    }
    Ok(())
}

fn parse_workflow_request(args: &Map<String, Value>) -> Result<AdbForwardRequest> {
    let source = args
        .get("request")
        .and_then(Value::as_object)
        .unwrap_or(args);
    let req: AdbForwardRequest = serde_json::from_value(Value::Object(source.clone()))
        .map_err(|e| anyhow!("{ERR_VALIDATION_FAILED}: invalid workflow request: {e}"))?;
    req.validate()
        .map_err(|e| anyhow!("{ERR_VALIDATION_FAILED}: {e}"))?;
    Ok(req)
}

async fn run_adb_raw(
    rt: &RootRuntime,
    adb_path: &str,
    args: &[&str],
    timeout: Duration,
    cancel: &CancellationToken,
) -> ProcessResult {
    let hooks = rt.hooks();
    hooks
        .runner
        .run(
            ProcessRequest {
                program: adb_path.to_string(),
                args: args.iter().map(|s| s.to_string()).collect(),
                timeout,
                stdin: None,
            },
            cancel,
        )
        .await
}

fn settings_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "adbPath": { "type": "string", "default": "adb" },
            "applyMode": { "type": "string", "enum": ["brokered"], "default": "brokered" },
            "mappings": {
                "type": "array",
                "maxItems": MAX_BROKER_RULES_PER_REQUEST,
                "items": {
                    "type": "object",
                    "required": ["listenAddress", "listenPort", "connectAddress", "connectPort"],
                    "properties": {
                        "name": { "type": "string" },
                        "id": { "type": "string" },
                        "enabled": { "type": "boolean", "default": true },
                        "listenAddress": { "type": "string" },
                        "listenPort": { "type": "integer", "minimum": 1, "maximum": 65535 },
                        "connectAddress": { "type": "string" },
                        "connectPort": { "type": "integer", "minimum": 1, "maximum": 65535 }
                    }
                }
            }
        }
    })
}

fn command_descriptors() -> Value {
    json!([
        {
            "id": "getSettingsSchema",
            "moduleId": MODULE_ID,
            "title": "Get settings JSON schema",
            "subtitle": "Schema for adbPath, brokered applyMode, and portproxy mappings",
            "kind": "action",
            "category": "AdbForwarder"
        },
        {
            "id": "adb-forwarder.command.cancel",
            "moduleId": MODULE_ID,
            "title": "Cancel running command",
            "subtitle": "Signal cancellation for an active invocation or workflow",
            "kind": "action",
            "category": "AdbForwarder"
        },
        {
            "id": "adb-forwarder.broker.availability",
            "moduleId": MODULE_ID,
            "title": "Check mpt-broker availability",
            "subtitle": "Read-only check for installed elevated broker binary",
            "kind": "action",
            "category": "AdbForwarder"
        },
        {
            "id": "adb-forwarder.broker.requests.approve",
            "moduleId": MODULE_ID,
            "title": "Approve and execute broker request",
            "subtitle": "Re-verify digest and broker identity, then invoke host mpt-broker launcher",
            "kind": "action",
            "requiresElevation": true,
            "dangerLevel": "medium",
            "category": "AdbForwarder",
            "execution": { "type": "module.execute", "brokerApprovalOnly": true },
            "constraints": ["mutatesSystemState", "requiresElevatedWrites"]
        },
        {
            "id": "adb-forwarder.diagnostics.summary",
            "moduleId": MODULE_ID,
            "title": "Collect ADB forwarding diagnostics",
            "subtitle": "ADB devices and portproxy state",
            "kind": "action",
            "category": "AdbForwarder",
            "constraints": ["runsExternalProcesses"]
        },
        {
            "id": "adb-forwarder.devices.scan",
            "moduleId": MODULE_ID,
            "title": "Scan ADB devices",
            "subtitle": "Run adb devices -l",
            "kind": "action",
            "category": "AdbForwarder",
            "constraints": ["runsExternalProcesses"]
        },
        {
            "id": "adb-forwarder.portproxy.list",
            "moduleId": MODULE_ID,
            "title": "List Windows portproxy rules",
            "subtitle": "Read netsh interface portproxy state",
            "kind": "action",
            "category": "AdbForwarder",
            "constraints": ["runsExternalProcesses"]
        },
        {
            "id": "adb-forwarder.portproxy.plan",
            "moduleId": MODULE_ID,
            "title": "Plan portproxy changes",
            "subtitle": "Compare configured ADB mappings with current Windows state",
            "kind": "action",
            "category": "AdbForwarder",
            "constraints": ["runsExternalProcesses"]
        },
        {
            "id": "adb-forwarder.portproxy.apply",
            "moduleId": MODULE_ID,
            "title": "Request portproxy apply",
            "subtitle": "Create an audited NetworkBroker apply request",
            "kind": "action",
            "requiresElevation": true,
            "dangerLevel": "medium",
            "category": "AdbForwarder",
            "execution": { "type": "module.execute", "brokerApprovalOnly": true },
            "constraints": ["mutatesSystemState", "requiresElevatedWrites"],
            "parameters": [{
                "id": "reason",
                "label": "Reason",
                "type": "multiline",
                "required": false,
                "defaultValue": "Apply configured ADB port forwarding rules through NetworkBroker."
            }]
        },
        {
            "id": "adb-forwarder.portproxy.revert",
            "moduleId": MODULE_ID,
            "title": "Request portproxy revert",
            "subtitle": "Create an audited NetworkBroker revert request",
            "kind": "action",
            "requiresElevation": true,
            "dangerLevel": "medium",
            "category": "AdbForwarder",
            "execution": { "type": "module.execute", "brokerApprovalOnly": true },
            "constraints": ["mutatesSystemState", "requiresElevatedWrites"],
            "parameters": [{
                "id": "reason",
                "label": "Reason",
                "type": "multiline",
                "required": false,
                "defaultValue": "Revert configured ADB port forwarding rules through NetworkBroker."
            }]
        },
        {
            "id": "adb-forwarder.forward.open",
            "moduleId": MODULE_ID,
            "title": "Forward an ADB device",
            "subtitle": "Select a USB device and open the bounded forwarding workflow",
            "kind": "open",
            "category": "AdbForwarder",
            "execution": { "type": "navigation", "toolId": MODULE_ID, "routeId": "forward" }
        },
        {
            "id": "adb-forwarder.diagnostics.open",
            "moduleId": MODULE_ID,
            "title": "Open ADB forwarding diagnostics",
            "subtitle": "Navigate to diagnostics and port mapping state",
            "kind": "open",
            "category": "AdbForwarder",
            "execution": { "type": "navigation", "toolId": MODULE_ID, "routeId": "diagnostics" }
        },
        {
            "id": "adb-forwarder.logs.tail",
            "moduleId": MODULE_ID,
            "title": "Show ADB forwarding logs",
            "subtitle": "Open the latest Runner-side module logs",
            "kind": "open",
            "category": "AdbForwarder",
            "execution": { "type": "navigation", "toolId": MODULE_ID, "routeId": "diagnostics" }
        },
        {
            "id": "adb-forwarder.config.get",
            "moduleId": MODULE_ID,
            "title": "Get device configuration",
            "subtitle": "Read devices.ini and settings.json",
            "kind": "action",
            "category": "AdbForwarder"
        },
        {
            "id": "adb-forwarder.config.save",
            "moduleId": MODULE_ID,
            "title": "Save device configuration",
            "subtitle": "Validate and atomically update devices.ini and adbPath",
            "kind": "action",
            "category": "AdbForwarder"
        },
        {
            "id": "adb-forwarder.forwards.list",
            "moduleId": MODULE_ID,
            "title": "List ADB forwards",
            "subtitle": "Run adb forward --list",
            "kind": "action",
            "category": "AdbForwarder",
            "constraints": ["runsExternalProcesses"]
        },
        {
            "id": "adb-forwarder.reverses.list",
            "moduleId": MODULE_ID,
            "title": "List ADB reverses",
            "subtitle": "Run adb reverse --list",
            "kind": "action",
            "category": "AdbForwarder",
            "constraints": ["runsExternalProcesses"]
        },
        {
            "id": "adb-forwarder.forward.add",
            "moduleId": MODULE_ID,
            "title": "Add ADB forward",
            "subtitle": "Run adb forward <local> <remote>",
            "kind": "action",
            "category": "AdbForwarder",
            "constraints": ["runsExternalProcesses"]
        },
        {
            "id": "adb-forwarder.forward.remove",
            "moduleId": MODULE_ID,
            "title": "Remove ADB forward",
            "subtitle": "Run adb forward --remove <local>",
            "kind": "action",
            "category": "AdbForwarder",
            "constraints": ["runsExternalProcesses"]
        },
        {
            "id": "adb-forwarder.reverse.add",
            "moduleId": MODULE_ID,
            "title": "Add ADB reverse",
            "subtitle": "Run adb reverse <remote> <local>",
            "kind": "action",
            "category": "AdbForwarder",
            "constraints": ["runsExternalProcesses"]
        },
        {
            "id": "adb-forwarder.reverse.remove",
            "moduleId": MODULE_ID,
            "title": "Remove ADB reverse",
            "subtitle": "Run adb reverse --remove <remote>",
            "kind": "action",
            "category": "AdbForwarder",
            "constraints": ["runsExternalProcesses"]
        },
        {
            "id": "adb-forwarder.workflow.preflight",
            "moduleId": MODULE_ID,
            "title": "Preflight forwarding workflow",
            "subtitle": "Run read-only checks before starting forwarding",
            "kind": "action",
            "category": "AdbForwarder",
            "constraints": ["runsExternalProcesses"]
        },
        {
            "id": "adb-forwarder.workflow.start",
            "moduleId": MODULE_ID,
            "title": "Start forwarding workflow",
            "subtitle": "Run bounded forwarding workflow with broker-only portproxy requests",
            "kind": "action",
            "category": "AdbForwarder",
            "constraints": ["runsExternalProcesses"]
        },
        {
            "id": "adb-forwarder.workflow.cleanup",
            "moduleId": MODULE_ID,
            "title": "Cleanup forwarding workflow",
            "subtitle": "Clean up workflow-owned resources",
            "kind": "action",
            "category": "AdbForwarder",
            "constraints": ["runsExternalProcesses"]
        },
        {
            "id": "adb-forwarder.workflow.cancel",
            "moduleId": MODULE_ID,
            "title": "Cancel forwarding workflow",
            "subtitle": "Signal cancellation to the active workflow",
            "kind": "action",
            "category": "AdbForwarder"
        },
        {
            "id": "adb-forwarder.broker.requests.list",
            "moduleId": MODULE_ID,
            "title": "List broker requests",
            "subtitle": "List pending one-shot portproxy approval requests",
            "kind": "action",
            "category": "AdbForwarder"
        },
        {
            "id": "adb-forwarder.broker.requests.cancel",
            "moduleId": MODULE_ID,
            "title": "Cancel broker request",
            "subtitle": "Remove a pending portproxy approval request by token",
            "kind": "action",
            "category": "AdbForwarder"
        },
        {
            "id": "adb-forwarder.events.poll",
            "moduleId": MODULE_ID,
            "title": "Poll USB and forwarding events",
            "subtitle": "Read device, authorization, forward, reverse, and portproxy events",
            "kind": "action",
            "category": "AdbForwarder"
        }
    ])
}
