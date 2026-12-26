//! Command router exporting `execute` and `run` with strict allowlists and exact wire parity.

#![cfg(feature = "backend")]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::audit::{append_audit, read_audit_entries, read_rollback_records_sanitized};
use crate::broker_bridge::{
    BrokerGateway, FileHandleBrokerTuple, build_file_handle_request,
    run_file_handle_diagnostic_via_broker,
};
use crate::cleanup::CleanupCoordinator;
use crate::crypto_util::is_hex;
#[cfg_attr(not(windows), allow(unused_imports))]
use crate::models::{
    CleanupAction, DiagnosticDomain, FindingConfidence, LagCleanerOptions, LagDiagnosticSnapshot,
    LagFinding, LagSeverity, MeasurementStatus, ProbeCoverage, RUNTIME_VERSION, RemediationRisk,
    TOOL_ID,
};
use crate::report::{read_history, write_reports};
use crate::state::{locks_for_root, resolve_data_directory};
use crate::time_util::now_rfc3339;
use crate::trend::apply_history;

pub const KNOWN_COMMANDS: &[&str] = &[
    "local-lag-cleaner.health",
    "local-lag-cleaner.scan.quick",
    "local-lag-cleaner.scan.deep",
    "local-lag-cleaner.scan.file-handles-elevated",
    "local-lag-cleaner.plan.mcp",
    "local-lag-cleaner.plan.weflow",
    "local-lag-cleaner.plan.delivery-optimization",
    "local-lag-cleaner.plan.nvidia-container",
    "local-lag-cleaner.plan.windows-search",
    "local-lag-cleaner.plan.remote-desktop",
    "local-lag-cleaner.care.last",
    "local-lag-cleaner.report.last",
    "local-lag-cleaner.cleanup.pending",
    "local-lag-cleaner.cleanup.apply",
    // Additive rollback and audit commands:
    "local-lag-cleaner.cleanup.cancel",
    "local-lag-cleaner.audit.list",
    "local-lag-cleaner.rollback.list",
    "local-lag-cleaner.rollback.apply",
];

const APPLY_ALLOWED_KEYS: &[&str] = &[
    "planId",
    "expectedAction",
    "confirmationToken",
    "allowDisconnect",
    "allowServiceRestart",
];

const CANCEL_ALLOWED_KEYS: &[&str] = &["planId"];
const ROLLBACK_APPLY_ALLOWED_KEYS: &[&str] = &["rollbackId", "confirmed"];

pub async fn execute(root: &Path, command: &str, args: Value) -> Result<Value> {
    execute_inner(root, command, args, None).await
}

/// Executes a command using an injected typed `mpt-broker` gateway for elevated service
/// restarts and bounded PID 4 `File` handle path attribution.
///
/// Never self-elevates when no gateway is provided and requires explicit confirmation tokens
/// and consent flags before dispatching any state-changing broker request.
pub async fn execute_with_broker(
    root: &Path,
    command: &str,
    args: Value,
    gateway: Arc<dyn BrokerGateway>,
) -> Result<Value> {
    execute_inner(root, command, args, Some(gateway)).await
}

async fn execute_inner(
    root: &Path,
    command: &str,
    args: Value,
    broker_gateway: Option<Arc<dyn BrokerGateway>>,
) -> Result<Value> {
    let args_obj = args
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("[validation.failed] args 必须为 JSON 对象。"))?;
    validate_command_and_args(command, args_obj)?;

    let data_dir = resolve_data_directory(root)?;
    let reports_dir = data_dir.join("reports");
    let coordinator = CleanupCoordinator::new(&data_dir);
    let cancel = CancellationToken::new();

    match command {
        "local-lag-cleaner.health" => Ok(json!({
            "toolId": TOOL_ID,
            "state": if cfg!(windows) { "ready" } else { "unsupported" },
            "runtimeVersion": RUNTIME_VERSION,
            "time": now_rfc3339(),
        })),
        "local-lag-cleaner.care.last" => Ok(read_last_care(&data_dir.join("latest-care.json"))),
        "local-lag-cleaner.report.last" => Ok(read_last_report(&reports_dir)),
        "local-lag-cleaner.cleanup.pending" => {
            let plan = coordinator.try_read_pending_plan_async().await;
            Ok(match plan {
                Some(p) => serde_json::to_value(p)?,
                None => Value::Null,
            })
        }
        "local-lag-cleaner.scan.quick" => {
            let opts = load_options(&data_dir, false);
            run_scan(&data_dir, &reports_dir, opts, &cancel).await
        }
        "local-lag-cleaner.scan.deep" => {
            let opts = load_options(&data_dir, true);
            run_scan(&data_dir, &reports_dir, opts, &cancel).await
        }
        "local-lag-cleaner.scan.file-handles-elevated" => {
            run_elevated_file_handles(&data_dir, &reports_dir, broker_gateway, &cancel).await
        }
        "local-lag-cleaner.plan.mcp" => {
            create_plan_from_scan(&coordinator, &data_dir, &reports_dir, CleanupAction::McpResidue, &cancel).await
        }
        "local-lag-cleaner.plan.weflow" => {
            create_plan_from_scan(&coordinator, &data_dir, &reports_dir, CleanupAction::WeFlow, &cancel).await
        }
        "local-lag-cleaner.plan.delivery-optimization" => {
            create_plan_from_scan(
                &coordinator,
                &data_dir,
                &reports_dir,
                CleanupAction::DeliveryOptimization,
                &cancel,
            )
            .await
        }
        "local-lag-cleaner.plan.nvidia-container" => {
            create_plan_from_scan(
                &coordinator,
                &data_dir,
                &reports_dir,
                CleanupAction::NvidiaContainer,
                &cancel,
            )
            .await
        }
        "local-lag-cleaner.plan.windows-search" => {
            create_plan_from_scan(
                &coordinator,
                &data_dir,
                &reports_dir,
                CleanupAction::WindowsSearch,
                &cancel,
            )
            .await
        }
        "local-lag-cleaner.plan.remote-desktop" => {
            create_plan_from_scan(
                &coordinator,
                &data_dir,
                &reports_dir,
                CleanupAction::RemoteDesktop,
                &cancel,
            )
            .await
        }
        "local-lag-cleaner.cleanup.apply" => {
            let plan_id = required_hex_str(args_obj, "planId", 32)?;
            let action = required_cleanup_action(args_obj, "expectedAction")?;
            let token = required_hex_str(args_obj, "confirmationToken", 8)?;
            let allow_disconnect = optional_bool(args_obj, "allowDisconnect")?;
            let allow_service_restart = optional_bool(args_obj, "allowServiceRestart")?;
            let result = if action.is_service_action()
                && let Some(gateway) = broker_gateway
            {
                coordinator
                    .apply_pending_plan_via_broker(
                        Some(&plan_id),
                        Some(action),
                        &token,
                        allow_disconnect,
                        allow_service_restart,
                        gateway,
                        &cancel,
                    )
                    .await?
            } else {
                coordinator
                    .apply_pending_plan(
                        Some(&plan_id),
                        Some(action),
                        &token,
                        allow_disconnect,
                        allow_service_restart,
                        &cancel,
                    )
                    .await?
            };
            Ok(serde_json::to_value(result)?)
        }
        "local-lag-cleaner.cleanup.cancel" => {
            let expected = match args_obj.get("planId") {
                None | Some(Value::Null) => None,
                Some(_) => Some(required_hex_str(args_obj, "planId", 32)?),
            };
            let (cancelled, plan_id, rollback_id) =
                coordinator.cancel_pending_plan(expected.as_deref()).await?;
            Ok(json!({
                "cancelled": cancelled,
                "planId": plan_id,
                "rollbackId": rollback_id,
            }))
        }
        "local-lag-cleaner.audit.list" => {
            let entries = read_audit_entries(&data_dir, 128);
            Ok(json!({ "entries": entries }))
        }
        "local-lag-cleaner.rollback.list" => {
            let entries = read_rollback_records_sanitized(&data_dir);
            Ok(json!({ "entries": entries }))
        }
        "local-lag-cleaner.rollback.apply" => {
            let rollback_id = required_hex_str(args_obj, "rollbackId", 32)?;
            let confirmed = optional_bool(args_obj, "confirmed")?;
            coordinator
                .apply_rollback_with_confirmation(&rollback_id, confirmed, &cancel)
                .await
        }
        _ => anyhow::bail!("[command.not-found] 未知命令 '{command}'。"),
    }
}

/// On-demand tool: no persistent background service unit is required.
/// Returns `Ok(())` immediately if already cancelled; otherwise rejects unknown units with zero polling.
pub async fn run(_root: PathBuf, unit: String, cancel: CancellationToken) -> Result<()> {
    if cancel.is_cancelled() {
        return Ok(());
    }
    anyhow::bail!(
        "[command.not-found] local-lag-cleaner 仅支持按需诊断，不包含常驻后台服务单元 '{unit}'。"
    );
}

fn validate_command_and_args(command: &str, args: &serde_json::Map<String, Value>) -> Result<()> {
    if !KNOWN_COMMANDS.contains(&command) {
        anyhow::bail!("[command.not-found] 未知命令 '{command}'。");
    }
    match command {
        "local-lag-cleaner.cleanup.apply" => {
            for k in args.keys() {
                if !APPLY_ALLOWED_KEYS.contains(&k.as_str()) {
                    anyhow::bail!("[validation.failed] cleanup.apply 包含未知参数 '{k}'。");
                }
            }
            let _ = required_hex_str(args, "planId", 32)?;
            let _ = required_cleanup_action(args, "expectedAction")?;
            let _ = required_hex_str(args, "confirmationToken", 8)?;
            let _ = optional_bool(args, "allowDisconnect")?;
            let _ = optional_bool(args, "allowServiceRestart")?;
            Ok(())
        }
        "local-lag-cleaner.cleanup.cancel" => {
            for k in args.keys() {
                if !CANCEL_ALLOWED_KEYS.contains(&k.as_str()) {
                    anyhow::bail!("[validation.failed] cleanup.cancel 包含未知参数 '{k}'。");
                }
            }
            if let Some(v) = args.get("planId")
                && !v.is_null()
            {
                let _ = required_hex_str(args, "planId", 32)?;
            }
            Ok(())
        }
        "local-lag-cleaner.rollback.apply" => {
            for k in args.keys() {
                if !ROLLBACK_APPLY_ALLOWED_KEYS.contains(&k.as_str()) {
                    anyhow::bail!("[validation.failed] rollback.apply 包含未知参数 '{k}'。");
                }
            }
            let _ = required_hex_str(args, "rollbackId", 32)?;
            let _ = optional_bool(args, "confirmed")?;
            Ok(())
        }
        _ => {
            if !args.is_empty() {
                anyhow::bail!("[validation.failed] 命令 '{command}' 不接受参数。");
            }
            Ok(())
        }
    }
}

fn required_hex_str(
    args: &serde_json::Map<String, Value>,
    key: &str,
    len: usize,
) -> Result<String> {
    let val = args
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("[validation.failed] {key} 必须为非空字符串。"))?;
    if !is_hex(val, len) {
        anyhow::bail!("[validation.failed] {key} 必须为 {len} 位十六进制字符串。");
    }
    Ok(val.to_string())
}

fn required_cleanup_action(
    args: &serde_json::Map<String, Value>,
    key: &str,
) -> Result<CleanupAction> {
    let val = args
        .get(key)
        .ok_or_else(|| anyhow::anyhow!("[validation.failed] {key} 为必填参数。"))?;
    if !val.is_string() {
        anyhow::bail!("[validation.failed] {key} 必须为支持的字符串动作值。");
    }
    serde_json::from_value::<CleanupAction>(val.clone())
        .map_err(|_| anyhow::anyhow!("[validation.failed] {key} 必须为支持的字符串动作值。"))
}

fn optional_bool(args: &serde_json::Map<String, Value>, key: &str) -> Result<bool> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => anyhow::bail!("[validation.failed] {key} 必须为布尔值。"),
    }
}

fn load_options(data_dir: &Path, deep: bool) -> LagCleanerOptions {
    let settings_path = data_dir.join("settings.json");
    if let Ok(bytes) = std::fs::read(settings_path)
        && let Ok(val) = serde_json::from_slice::<Value>(&bytes)
    {
        return LagCleanerOptions::from_settings_json(deep, &val);
    }
    LagCleanerOptions {
        sample_seconds: if deep { 15 } else { 5 },
        ..LagCleanerOptions::default()
    }
    .normalize()
}

fn read_last_care(path: &Path) -> Value {
    let Ok(bytes) = std::fs::read(path) else {
        return json!({});
    };
    serde_json::from_slice::<Value>(&bytes).unwrap_or_else(|_| json!({}))
}

fn read_last_report(reports_dir: &Path) -> Value {
    let json_path = reports_dir.join("latest.json");
    let md_path = reports_dir.join("latest.md");
    let Ok(bytes) = std::fs::read(&json_path) else {
        return json!({});
    };
    let Ok(snapshot) = serde_json::from_slice::<LagDiagnosticSnapshot>(&bytes) else {
        return json!({});
    };
    json!({
        "snapshot": snapshot,
        "jsonReportPath": json_path.to_string_lossy(),
        "markdownReportPath": if md_path.is_file() { md_path.to_string_lossy().into_owned() } else { String::new() },
    })
}

async fn run_scan(
    data_dir: &Path,
    reports_dir: &Path,
    options: LagCleanerOptions,
    cancel: &CancellationToken,
) -> Result<Value> {
    let locks = locks_for_root(data_dir);
    let _guard = locks.scan_lock.lock().await;
    #[cfg(windows)]
    {
        let history = read_history(reports_dir, 32);
        let scanned = crate::win_probes::scan(options, cancel).await?;
        let snapshot = apply_history(scanned, &history);
        let paths = write_reports(&snapshot, reports_dir)?;
        let _ = append_audit(
            data_dir,
            "scan",
            "user",
            "local-machine",
            "on-demand diagnostic scan",
            true,
            "succeeded",
            &format!("health={} findings={}", snapshot.health_score(), snapshot.findings.len()),
        );
        Ok(json!({
            "snapshot": snapshot,
            "jsonReportPath": paths.json_path.to_string_lossy(),
            "markdownReportPath": paths.markdown_path.to_string_lossy(),
            "historyJsonPath": paths.history_json_path.to_string_lossy(),
        }))
    }
    #[cfg(not(windows))]
    {
        let _ = (reports_dir, options, cancel, read_history, apply_history, write_reports, append_audit);
        anyhow::bail!("[platform.unsupported] 本机卡顿专清目前支持 Windows。");
    }
}

async fn create_plan_from_scan(
    coordinator: &CleanupCoordinator,
    data_dir: &Path,
    reports_dir: &Path,
    action: CleanupAction,
    cancel: &CancellationToken,
) -> Result<Value> {
    let payload = run_scan(data_dir, reports_dir, load_options(data_dir, false), cancel).await?;
    let snapshot: LagDiagnosticSnapshot = serde_json::from_value(
        payload
            .get("snapshot")
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("快速扫描未返回计划输入。"))?,
    )
    .context("快速扫描结果无法读取。")?;
    let plan = coordinator.create_plan_async(action, &snapshot, None).await?;
    Ok(serde_json::to_value(plan)?)
}

async fn run_elevated_file_handles(
    data_dir: &Path,
    reports_dir: &Path,
    broker_gateway: Option<Arc<dyn BrokerGateway>>,
    cancel: &CancellationToken,
) -> Result<Value> {
    let latest_path = reports_dir.join("latest.json");
    if !latest_path.is_file() {
        anyhow::bail!("[diagnostic.baseline-required] 请先完成一次快速或深度扫描，再执行管理员 File 归因。");
    }
    let bytes = std::fs::read(&latest_path).context("[io.failed] 读取 latest.json 失败")?;
    let snapshot: LagDiagnosticSnapshot = serde_json::from_slice(&bytes)
        .map_err(|_| anyhow::anyhow!("[diagnostic.baseline-invalid] 现有诊断快照无法解析。"))?;
    let file_type = snapshot
        .system_handle_types
        .iter()
        .find(|t| t.type_name.eq_ignore_ascii_case("File") && t.system_handle_count > 0)
        .ok_or_else(|| {
            anyhow::anyhow!("[diagnostic.file-handles-unavailable] 现有诊断快照没有 PID 4 File 句柄类型索引。")
        })?;

    if let Some(gateway) = broker_gateway {
        let locks = locks_for_root(data_dir);
        let _guard = locks.scan_lock.lock().await;
        let request = build_file_handle_request(
            file_type.object_type_index,
            file_type.system_handle_count,
            512,
            "bounded read-only PID 4 File path sampling via mpt-broker",
        )?;
        let result = run_file_handle_diagnostic_via_broker(gateway, request, cancel.clone()).await?;
        return persist_elevated_file_handles(data_dir, reports_dir, snapshot, result);
    }

    #[cfg(windows)]
    {
        let locks = locks_for_root(data_dir);
        let _guard = locks.scan_lock.lock().await;
        let result = crate::win_probes::scan_elevated_file_handles(
            file_type.object_type_index,
            file_type.system_handle_count,
            512,
            cancel,
        )?;
        persist_elevated_file_handles(data_dir, reports_dir, snapshot, result)
    }
    #[cfg(not(windows))]
    {
        let _ = (data_dir, file_type, cancel);
        anyhow::bail!("[platform.unsupported] 管理员 File 句柄归因仅支持 Windows。");
    }
}

fn persist_elevated_file_handles(
    data_dir: &Path,
    reports_dir: &Path,
    mut updated: LagDiagnosticSnapshot,
    (attr, path_groups, filter_instances, debug_enabled): FileHandleBrokerTuple,
) -> Result<Value> {
    updated.findings.retain(|f| {
        !matches!(
            f.code.as_str(),
            "system-file-path-attribution-permission"
                | "system-file-path-attribution"
                | "system-file-filter-instances"
        )
    });
    let mut finding = LagFinding::new(
        LagSeverity::Info,
        "system-file-path-attribution",
        if attr.requires_kernel_driver {
            "管理员诊断已确认 PID 4 内核访问边界"
        } else if attr.requires_administrator {
            "File 路径归因需要管理员权限"
        } else {
            "已解析 System File 路径来源"
        },
        if path_groups.is_empty() {
            attr.summary.clone()
        } else {
            path_groups
                .iter()
                .take(10)
                .map(|g| {
                    format!(
                        "{} [{}] {}（{:.1}%）",
                        g.path_group, g.file_kind, g.sample_count, g.sample_share_percent
                    )
                })
                .collect::<Vec<_>>()
                .join("；")
        },
        if attr.requires_kernel_driver {
            "现存 PID 4 句柄的单体路径需要受信任内核驱动或内核调试器；继续使用卷实例、Pool Tag 与 Minifilter ETW 定位创建链。"
        } else if attr.requires_administrator {
            "当前进程不会自动提权；请以管理员权限启动宿主后重试。"
        } else {
            "将占比最高的卷和目录与过滤器实例、容器状态及文件 I/O 事件对照。"
        },
        false,
        "",
    );
    finding.domain = DiagnosticDomain::KernelDrivers;
    finding.confidence = if attr.resolved_path_samples > 0 {
        FindingConfidence::High
    } else {
        FindingConfidence::Medium
    };
    finding.score = 0;
    finding.remediation_risk = RemediationRisk::ReadOnly;
    updated.findings.push(finding);

    if !filter_instances.is_empty() {
        let mut fi = LagFinding::new(
            LagSeverity::Info,
            "system-file-filter-instances",
            "已枚举卷上的 minifilter 实例",
            format!("共采集 {} 个实时挂载实例。", filter_instances.len()),
            "将卷实例与 WC*/FM* Pool Tag、容器运行状态对照。",
            false,
            "",
        );
        fi.domain = DiagnosticDomain::KernelDrivers;
        fi.confidence = FindingConfidence::High;
        fi.score = 0;
        updated.findings.push(fi);
    }

    updated
        .coverage
        .retain(|c| !c.probe.eq_ignore_ascii_case("system-file-handle-paths"));
    updated.coverage.push(ProbeCoverage {
        probe: "system-file-handle-paths".to_string(),
        status: if attr.resolved_path_samples > 0 {
            MeasurementStatus::Available
        } else {
            MeasurementStatus::Partial
        },
        message: attr.summary.clone(),
    });
    updated.system_file_attribution = Some(attr.clone());
    updated.system_file_path_groups = path_groups;
    updated.file_system_filter_instances = filter_instances;

    let paths = write_reports(&updated, reports_dir)?;
    let _ = append_audit(
        data_dir,
        "scan.file-handles-elevated",
        if debug_enabled { "elevated" } else { "user" },
        "pid4-file-handles",
        "bounded read-only PID 4 File path sampling",
        !attr.requires_administrator,
        if attr.requires_administrator {
            "permission-required"
        } else {
            "succeeded"
        },
        &format!(
            "sampled={} resolved={}",
            attr.requested_samples, attr.resolved_path_samples
        ),
    );
    Ok(json!({
        "snapshot": updated,
        "jsonReportPath": paths.json_path.to_string_lossy(),
        "markdownReportPath": paths.markdown_path.to_string_lossy(),
        "historyJsonPath": paths.history_json_path.to_string_lossy(),
        "debugPrivilegeEnabled": debug_enabled,
    }))
}
