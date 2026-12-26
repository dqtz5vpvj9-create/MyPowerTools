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
    #[cfg(windows)]
    let gateway: Option<Arc<dyn BrokerGateway>> = {
        let request_base = mpt_broker::protected::local_app_data_dir()
            .map(|d| d.join("MyPowerTools").join("broker-requests"))
            .unwrap_or_else(|| root.join("broker-requests"));
        let audit_path = root
            .join("state")
            .join("tools")
            .join(TOOL_ID)
            .join("broker-audit.jsonl");
        Some(Arc::new(crate::broker_bridge::MptBrokerGateway::for_current_host(
            request_base,
            audit_path,
        )))
    };
    #[cfg(not(windows))]
    let gateway: Option<Arc<dyn BrokerGateway>> = None;
    execute_inner(root, command, args, gateway).await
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
    execute_inner_with_provider(root, command, args, broker_gateway, None).await
}

async fn execute_inner_with_provider(
    root: &Path,
    command: &str,
    args: Value,
    broker_gateway: Option<Arc<dyn BrokerGateway>>,
    scan_provider: Option<Arc<dyn crate::providers::DiagnosticProvider>>,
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
            run_scan(&data_dir, &reports_dir, opts, scan_provider, &cancel).await
        }
        "local-lag-cleaner.scan.deep" => {
            let opts = load_options(&data_dir, true);
            run_scan(&data_dir, &reports_dir, opts, scan_provider, &cancel).await
        }
        "local-lag-cleaner.scan.file-handles-elevated" => {
            run_elevated_file_handles(&data_dir, &reports_dir, broker_gateway, &cancel).await
        }
        "local-lag-cleaner.plan.mcp" => {
            create_plan_from_scan(
                &coordinator,
                &data_dir,
                &reports_dir,
                CleanupAction::McpResidue,
                scan_provider,
                &cancel,
            )
            .await
        }
        "local-lag-cleaner.plan.weflow" => {
            create_plan_from_scan(
                &coordinator,
                &data_dir,
                &reports_dir,
                CleanupAction::WeFlow,
                scan_provider,
                &cancel,
            )
            .await
        }
        "local-lag-cleaner.plan.delivery-optimization" => {
            create_plan_from_scan(
                &coordinator,
                &data_dir,
                &reports_dir,
                CleanupAction::DeliveryOptimization,
                scan_provider,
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
                scan_provider,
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
                scan_provider,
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
                scan_provider,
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
                .apply_rollback_with_broker(&rollback_id, confirmed, broker_gateway, &cancel)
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
    scan_provider: Option<Arc<dyn crate::providers::DiagnosticProvider>>,
    cancel: &CancellationToken,
) -> Result<Value> {
    let locks = locks_for_root(data_dir);
    let _guard = locks.scan_lock.lock().await;
    if let Some(provider) = scan_provider {
        let history = read_history(reports_dir, 32);
        let snapshot =
            crate::providers::scan_with_provider(provider.as_ref(), options, &history, cancel)?;
        return persist_scan_snapshot(data_dir, reports_dir, snapshot);
    }
    #[cfg(windows)]
    {
        let history = read_history(reports_dir, 32);
        let scanned = crate::win_probes::scan(options, cancel).await?;
        let snapshot = apply_history(scanned, &history);
        persist_scan_snapshot(data_dir, reports_dir, snapshot)
    }
    #[cfg(not(windows))]
    {
        let _ = (reports_dir, options, cancel, read_history, apply_history);
        anyhow::bail!("[platform.unsupported] 本机卡顿专清目前支持 Windows。");
    }
}

fn persist_scan_snapshot(
    data_dir: &Path,
    reports_dir: &Path,
    snapshot: LagDiagnosticSnapshot,
) -> Result<Value> {
    let paths = write_reports(&snapshot, reports_dir)?;
    let (result_label, detail) = summarize_scan_audit(&snapshot);
    let _ = append_audit(
        data_dir,
        "scan",
        "user",
        "local-machine",
        "on-demand diagnostic scan",
        true,
        result_label,
        &detail,
    );
    Ok(json!({
        "snapshot": snapshot,
        "jsonReportPath": paths.json_path.to_string_lossy(),
        "markdownReportPath": paths.markdown_path.to_string_lossy(),
        "historyJsonPath": paths.history_json_path.to_string_lossy(),
    }))
}

fn summarize_scan_audit(snapshot: &LagDiagnosticSnapshot) -> (&'static str, String) {
    const OPTIONAL_PROTECTED_PROBES: &[&str] = &[
        "kernel-pool-tags",
        "system-handle-types",
        "system-file-handle-paths",
        "file-system-filters",
    ];
    let partial_count = snapshot
        .coverage
        .iter()
        .filter(|c| c.status == MeasurementStatus::Partial)
        .count();
    let unavailable_count = snapshot
        .coverage
        .iter()
        .filter(|c| c.status == MeasurementStatus::Unavailable)
        .count();
    let critical_incomplete = snapshot
        .findings
        .iter()
        .any(|f| f.code == "diagnostic-coverage-incomplete");
    let protected_degraded = snapshot.coverage.iter().any(|c| {
        OPTIONAL_PROTECTED_PROBES
            .iter()
            .any(|p| c.probe.eq_ignore_ascii_case(p))
            && c.status != MeasurementStatus::Available
    });
    let result_label = if critical_incomplete || protected_degraded {
        "partial"
    } else {
        "succeeded"
    };
    let detail = format!(
        "health={} findings={} partial={} unavailable={}",
        snapshot.health_score(),
        snapshot.findings.len(),
        partial_count,
        unavailable_count
    );
    (result_label, detail)
}

async fn create_plan_from_scan(
    coordinator: &CleanupCoordinator,
    data_dir: &Path,
    reports_dir: &Path,
    action: CleanupAction,
    scan_provider: Option<Arc<dyn crate::providers::DiagnosticProvider>>,
    cancel: &CancellationToken,
) -> Result<Value> {
    let payload = run_scan(
        data_dir,
        reports_dir,
        load_options(data_dir, false),
        scan_provider,
        cancel,
    )
    .await?;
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
            "请点击「管理员 File 归因」通过 UAC 提权执行，或以管理员权限启动宿主后重试。"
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

    use mpt_broker::client::{CleanerRestartRequest, FileHandleDiagnosticRequest};

    use crate::models::{
        CleanupExecutionResult, DriveSnapshot, GpuSnapshot, HandleTypeSnapshot, ProcessSnapshot,
        StabilityEventSummary, SystemContextSnapshot, SystemFileHandleAttribution,
        SystemSignalSample,
    };
    use crate::providers::{
        DiagnosticSnapshotInputs, FixtureDiagnosticProvider, ProviderProcessRecord,
    };

    const MIB: u64 = 1024 * 1024;
    const GIB: u64 = 1024 * MIB;
    static COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "mpt-llc-svc-{label}-{}-{n}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("mkdir");
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[derive(Default)]
    struct RejectingBrokerGateway {
        restart_calls: AtomicUsize,
        file_handle_calls: AtomicUsize,
    }

    impl BrokerGateway for RejectingBrokerGateway {
        fn execute_service_restart(
            &self,
            _request: &CleanerRestartRequest,
            _cancel: Option<&AtomicBool>,
        ) -> Result<CleanupExecutionResult> {
            self.restart_calls.fetch_add(1, Ordering::SeqCst);
            anyhow::bail!("standard scan must never invoke broker service restart")
        }

        fn execute_file_handle_diagnostic(
            &self,
            _request: &FileHandleDiagnosticRequest,
            _cancel: Option<&AtomicBool>,
        ) -> Result<FileHandleBrokerTuple> {
            self.file_handle_calls.fetch_add(1, Ordering::SeqCst);
            anyhow::bail!("standard scan must never invoke broker file-handle diagnostic")
        }
    }

    fn base_accessible_inputs(captured_at_utc: &str) -> DiagnosticSnapshotInputs {
        let required_probes = [
            "pdh",
            "drive-space",
            "user-idle",
            "pending-reboot",
            "startup-items",
            "reliability-events",
            "window-responsiveness",
        ];
        let coverage = required_probes
            .iter()
            .map(|probe| ProbeCoverage {
                probe: (*probe).to_string(),
                status: MeasurementStatus::Available,
                message: "accessible fixture ok".to_string(),
            })
            .collect();
        DiagnosticSnapshotInputs {
            captured_at_utc: captured_at_utc.to_string(),
            sample_seconds: 5.0,
            logical_processor_count: 8,
            fallback_total_cpu_percent: 9.5,
            physical_total_bytes: 64 * GIB,
            physical_available_bytes: 48 * GIB,
            commit_total_bytes: 20 * GIB,
            commit_limit_bytes: 128 * GIB,
            kernel_paged_bytes: 256 * MIB,
            kernel_non_paged_bytes: 256 * MIB,
            kernel_total_bytes: 512 * MIB,
            total_handle_count: 180_000,
            process_count: 150,
            thread_count: 1_500,
            uptime_days: 2.0,
            processes: vec![ProviderProcessRecord {
                public: ProcessSnapshot {
                    process_id: 4,
                    name: "System".to_string(),
                    handle_count: 120_000,
                    thread_count: 120,
                    ..ProcessSnapshot::default()
                },
                ..ProviderProcessRecord::default()
            }],
            signal_samples: vec![SystemSignalSample {
                captured_at_utc: captured_at_utc.to_string(),
                total_cpu_percent: 12.5,
                processor_queue_length: 1.0,
                context_switches_per_second: 1_200.0,
                dpc_percent: 0.3,
                interrupt_percent: 0.2,
                pages_input_per_second: 1.0,
                page_reads_per_second: 1.0,
                disk_busy_percent: 4.0,
                disk_latency_milliseconds: 1.5,
                disk_queue_length: 0.2,
                disk_bytes_per_second: 2_048.0,
            }],
            drives: vec![DriveSnapshot {
                name: "C:\\".to_string(),
                drive_type: "Fixed".to_string(),
                total_bytes: 500 * GIB,
                free_bytes: 250 * GIB,
                free_percent: 50.0,
                is_system_drive: true,
            }],
            gpu: GpuSnapshot {
                status: MeasurementStatus::Unavailable,
                message: "nvidia-smi.exe not found.".to_string(),
                ..GpuSnapshot::default()
            },
            stability_events: StabilityEventSummary {
                window: "24h".to_string(),
                ..StabilityEventSummary::default()
            },
            system_context: Some(SystemContextSnapshot {
                user_idle_seconds: 120.0,
                is_user_idle: true,
                active_power_plan: "平衡".to_string(),
                power_source: "交流电".to_string(),
                startup_entry_count: 4,
                pending_reboot: false,
                os_description: "Windows".to_string(),
            }),
            coverage,
            ..DiagnosticSnapshotInputs::default()
        }
    }

    #[test]
    fn standard_scan_completes_without_broker() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        rt.block_on(async {
            let root = TempDir::new("std-scan");
            let data_dir = resolve_data_directory(root.path()).expect("data dir");
            let gateway = Arc::new(RejectingBrokerGateway::default());
            let gateway_dyn: Arc<dyn BrokerGateway> = gateway.clone();

            // Case A: core user-mode probes succeed while protected PID 4/pool/filter probes skip or deny.
            let mut degraded = base_accessible_inputs("2026-07-28T12:00:00.0000000Z");
            degraded.coverage.extend([
                ProbeCoverage {
                    probe: "kernel-pool-tags".to_string(),
                    status: MeasurementStatus::Unavailable,
                    message: "NTSTATUS 0xc0000022 (Win32 5).".to_string(),
                },
                ProbeCoverage {
                    probe: "system-handle-types".to_string(),
                    status: MeasurementStatus::Available,
                    message: "PID 4 handle type counts read.".to_string(),
                },
                ProbeCoverage {
                    probe: "system-file-handle-paths".to_string(),
                    status: MeasurementStatus::Partial,
                    message: "PID 4 rejected PROCESS_DUP_HANDLE for the current token.".to_string(),
                },
                ProbeCoverage {
                    probe: "file-system-filters".to_string(),
                    status: MeasurementStatus::Unavailable,
                    message: "0 filter drivers accessible.".to_string(),
                },
            ]);
            degraded.system_handle_types = vec![HandleTypeSnapshot {
                object_type_index: 37,
                type_name: "File".to_string(),
                system_handle_count: 120_000,
                all_process_handle_count: 150_000,
                system_share_percent: 80.0,
            }];
            degraded.system_file_attribution = Some(SystemFileHandleAttribution {
                total_file_handles: 120_000,
                requested_samples: 512,
                attempted_samples: 0,
                duplicated_samples: 0,
                resolved_path_samples: 0,
                requires_administrator: true,
                summary: "PID 4 rejected PROCESS_DUP_HANDLE for the current token.".to_string(),
                requires_kernel_driver: false,
                native_error_code: 5,
            });
            let degraded_provider: Arc<dyn crate::providers::DiagnosticProvider> =
                Arc::new(FixtureDiagnosticProvider::new(degraded));

            for cmd in ["local-lag-cleaner.scan.quick", "local-lag-cleaner.scan.deep"] {
                let res = execute_inner_with_provider(
                    root.path(),
                    cmd,
                    json!({}),
                    Some(Arc::clone(&gateway_dyn)),
                    Some(Arc::clone(&degraded_provider)),
                )
                .await
                .expect("standard scan must complete without broker");
                let snap: LagDiagnosticSnapshot =
                    serde_json::from_value(res["snapshot"].clone()).expect("snapshot json");
                assert_eq!(snap.total_cpu_percent, 12.5);
                assert_eq!(snap.physical_used_bytes, 16 * GIB);
                assert_eq!(snap.process_count, 150);
                assert_eq!(snap.system_handle_count, 120_000);
                assert_eq!(snap.drives.len(), 1);
                assert_eq!(snap.drives[0].name, "C:\\");
                assert_eq!(
                    snap.system_context.as_ref().map(|c| c.startup_entry_count),
                    Some(4)
                );
                assert_eq!(
                    snap.coverage
                        .iter()
                        .find(|c| c.probe == "kernel-pool-tags")
                        .map(|c| c.status),
                    Some(MeasurementStatus::Unavailable)
                );
                assert_eq!(
                    snap.coverage
                        .iter()
                        .find(|c| c.probe == "system-file-handle-paths")
                        .map(|c| c.status),
                    Some(MeasurementStatus::Partial)
                );
                assert_eq!(
                    snap.coverage
                        .iter()
                        .find(|c| c.probe == "file-system-filters")
                        .map(|c| c.status),
                    Some(MeasurementStatus::Unavailable)
                );
                let attr = snap.system_file_attribution.as_ref().expect("attribution");
                assert!(attr.requires_administrator);
                assert_eq!(attr.native_error_code, 5);
                assert_eq!(attr.resolved_path_samples, 0);
                assert!(snap.system_file_path_groups.is_empty());
                assert!(snap.file_system_filter_instances.is_empty());
                assert!(
                    snap.findings
                        .iter()
                        .any(|f| f.code == "system-file-path-attribution-permission")
                );
                assert!(Path::new(res["jsonReportPath"].as_str().expect("json path")).is_file());
                assert!(
                    Path::new(res["markdownReportPath"].as_str().expect("md path")).is_file()
                );
                let audit = read_audit_entries(&data_dir, 16);
                let last = audit.last().expect("scan audit entry");
                assert_eq!(last.action_id, "scan");
                assert_eq!(last.permission_level, "user");
                assert!(last.succeeded);
                assert_eq!(last.result, "partial");
                assert!(last.detail.contains("partial=1"));
                assert!(last.detail.contains("unavailable=2"));
            }

            let loaded = execute_inner_with_provider(
                root.path(),
                "local-lag-cleaner.report.last",
                json!({}),
                Some(Arc::clone(&gateway_dyn)),
                None,
            )
            .await
            .expect("report.last");
            assert_eq!(loaded["snapshot"]["systemHandleCount"], json!(120_000));

            // Case B: core PDH probe also unavailable alongside skipped protected probes.
            let mut core_partial = base_accessible_inputs("2026-07-28T12:05:00.0000000Z");
            core_partial.signal_samples.clear();
            core_partial.coverage.retain(|c| c.probe != "pdh");
            core_partial.coverage.extend([
                ProbeCoverage {
                    probe: "pdh".to_string(),
                    status: MeasurementStatus::Unavailable,
                    message: "PdhOpenQueryW failed".to_string(),
                },
                ProbeCoverage {
                    probe: "system-handle-types".to_string(),
                    status: MeasurementStatus::Unavailable,
                    message: "access denied".to_string(),
                },
            ]);
            let core_partial_provider: Arc<dyn crate::providers::DiagnosticProvider> =
                Arc::new(FixtureDiagnosticProvider::new(core_partial));
            let partial_res = execute_inner_with_provider(
                root.path(),
                "local-lag-cleaner.scan.quick",
                json!({}),
                Some(Arc::clone(&gateway_dyn)),
                Some(core_partial_provider),
            )
            .await
            .expect("partial scan must complete without broker");
            let partial_snap: LagDiagnosticSnapshot =
                serde_json::from_value(partial_res["snapshot"].clone()).expect("partial snapshot");
            assert_eq!(partial_snap.total_cpu_percent, 9.5);
            assert_eq!(partial_snap.physical_used_bytes, 16 * GIB);
            assert!(
                partial_snap
                    .findings
                    .iter()
                    .any(|f| f.code == "diagnostic-coverage-incomplete")
            );
            assert!(
                !partial_snap
                    .findings
                    .iter()
                    .any(|f| f.code == "baseline-healthy")
            );
            let partial_audit = read_audit_entries(&data_dir, 16);
            let partial_last = partial_audit.last().expect("partial audit entry");
            assert!(partial_last.succeeded);
            assert_eq!(partial_last.result, "partial");

            // Case C: all core probes available and only optional non-privileged GPU absent.
            let mut healthy = base_accessible_inputs("2026-07-28T12:10:00.0000000Z");
            healthy.coverage.extend([
                ProbeCoverage {
                    probe: "nvidia-gpu".to_string(),
                    status: MeasurementStatus::Unavailable,
                    message: "nvidia-smi.exe not found.".to_string(),
                },
                ProbeCoverage {
                    probe: "system-handle-types".to_string(),
                    status: MeasurementStatus::Available,
                    message: "below trigger".to_string(),
                },
            ]);
            let healthy_provider: Arc<dyn crate::providers::DiagnosticProvider> =
                Arc::new(FixtureDiagnosticProvider::new(healthy));
            let healthy_res = execute_inner_with_provider(
                root.path(),
                "local-lag-cleaner.scan.quick",
                json!({}),
                Some(gateway_dyn),
                Some(healthy_provider),
            )
            .await
            .expect("healthy scan must complete without broker");
            let healthy_snap: LagDiagnosticSnapshot =
                serde_json::from_value(healthy_res["snapshot"].clone()).expect("healthy snapshot");
            assert!(
                healthy_snap
                    .findings
                    .iter()
                    .any(|f| f.code == "baseline-healthy")
            );
            let healthy_audit = read_audit_entries(&data_dir, 16);
            let healthy_last = healthy_audit.last().expect("healthy audit entry");
            assert!(healthy_last.succeeded);
            assert_eq!(healthy_last.result, "succeeded");
            assert!(healthy_last.detail.contains("partial=0 unavailable=1"));

            // Never called or staged anything through the broker.
            assert_eq!(gateway.restart_calls.load(Ordering::SeqCst), 0);
            assert_eq!(gateway.file_handle_calls.load(Ordering::SeqCst), 0);
            assert!(!root.path().join("broker-requests").exists());
        });
    }
}
