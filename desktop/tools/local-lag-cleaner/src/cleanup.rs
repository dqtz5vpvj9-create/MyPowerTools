//! Exact-parity `CleanupCoordinator` with strict allowlists, atomic single-use claim,
//! identity/evidence/CPU preflight, reversible rollback, audit logging, and NO self-elevation.

#![cfg(feature = "backend")]

#[cfg_attr(not(windows), allow(unused_imports))]
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use tokio_util::sync::CancellationToken;

use crate::audit::{
    append_audit, read_rollback_records, record_pending_plan_rollback,
    save_rollback_records,
};
use crate::broker_bridge::{
    BrokerGateway, build_cleaner_restart_request, run_service_restart_via_broker,
};
use crate::crypto_util::{fixed_hex_eq, is_hex, random_id_hex32, random_token_hex8};
#[cfg_attr(not(windows), allow(unused_imports))]
use crate::models::{
    CleanupAction, CleanupExecutionResult, CleanupItemResult, CleanupPlan, CleanupTarget,
    LagDiagnosticSnapshot, McpCleanupEvidenceKind, McpCleanupGroupEvidence, McpProcessGroup,
    McpSessionIdentity, RemediationRisk, RollbackKind,
};
use crate::report::write_atomically;
use crate::state::{CrossProcessLock, locks_for_root};
use crate::time_util::{
    TICKS_PER_MINUTE, TICKS_PER_SECOND, add_duration_ticks, format_utc_ticks, now_rfc3339,
    now_utc_ticks, parse_rfc3339_to_ticks,
};

const PENDING_PLAN_FILE: &str = "pending-cleanup.json";
const MAX_CLEANUP_TARGETS: usize = 256;
const MAX_PLAN_VALIDITY_SECS: i64 = 30 * 60;
#[cfg(windows)]
const WEFLOW_CPU_THRESHOLD: f64 = 25.0;
#[cfg(windows)]
const MCP_LIVE_CPU_THRESHOLD: f64 = 2.0;

#[derive(Debug, Clone, Copy)]
pub struct ServiceDefinition {
    pub service_name: &'static str,
    pub display_name: &'static str,
    pub impact: &'static str,
    pub may_disconnect: bool,
}

pub fn service_definition(action: CleanupAction) -> Option<ServiceDefinition> {
    match action {
        CleanupAction::DeliveryOptimization => Some(ServiceDefinition {
            service_name: "DoSvc",
            display_name: "Delivery Optimization",
            impact: "Windows 更新与应用分发会短暂暂停，随后恢复。",
            may_disconnect: false,
        }),
        CleanupAction::NvidiaContainer => Some(ServiceDefinition {
            service_name: "NVDisplay.ContainerLocalSystem",
            display_name: "NVIDIA Display Container",
            impact: "NVIDIA 控制面板和显示辅助功能会短暂中断。",
            may_disconnect: false,
        }),
        CleanupAction::RemoteDesktop => Some(ServiceDefinition {
            service_name: "TermService",
            display_name: "Remote Desktop Services",
            impact: "当前远程桌面连接会立即断开。",
            may_disconnect: true,
        }),
        CleanupAction::WindowsSearch => Some(ServiceDefinition {
            service_name: "WSearch",
            display_name: "Windows Search",
            impact: "索引和开始菜单搜索会短暂暂停，服务恢复后继续。",
            may_disconnect: false,
        }),
        CleanupAction::McpResidue | CleanupAction::WeFlow => None,
    }
}

pub fn is_allowlisted_service_name(name: &str) -> bool {
    matches!(
        name,
        "DoSvc"
            | "NVDisplay.ContainerLocalSystem"
            | "TermService"
            | "WSearch"
            | "UmRdpService"
            | "SessionEnv"
    )
}

fn action_for_service_name(name: &str) -> Option<CleanupAction> {
    match name {
        "DoSvc" => Some(CleanupAction::DeliveryOptimization),
        "NVDisplay.ContainerLocalSystem" => Some(CleanupAction::NvidiaContainer),
        "WSearch" => Some(CleanupAction::WindowsSearch),
        "TermService" | "UmRdpService" | "SessionEnv" => Some(CleanupAction::RemoteDesktop),
        _ => None,
    }
}

pub struct CleanupCoordinator {
    state_dir: PathBuf,
}

impl CleanupCoordinator {
    pub fn new(state_dir: impl Into<PathBuf>) -> Self {
        Self {
            state_dir: state_dir.into(),
        }
    }

    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    /// Creates and persists a pending cleanup plan under per-root and cross-process locks.
    /// Any existing unexpired plan is saved into `rollbacks.json` so overwriting is reversible.
    pub fn create_plan(
        &self,
        action: CleanupAction,
        snapshot: &LagDiagnosticSnapshot,
        validity: Option<Duration>,
    ) -> Result<CleanupPlan> {
        std::fs::create_dir_all(&self.state_dir).context("create cleanup state dir")?;
        let _xproc = CrossProcessLock::acquire_blocking(&self.state_dir)?;
        self.create_plan_locked(action, snapshot, validity)
    }

    pub async fn create_plan_async(
        &self,
        action: CleanupAction,
        snapshot: &LagDiagnosticSnapshot,
        validity: Option<Duration>,
    ) -> Result<CleanupPlan> {
        std::fs::create_dir_all(&self.state_dir).context("create cleanup state dir")?;
        let locks = locks_for_root(&self.state_dir);
        let _mem = locks.state_lock.lock().await;
        let _xproc = CrossProcessLock::acquire_async(&self.state_dir).await?;
        self.create_plan_locked(action, snapshot, validity)
    }

    fn create_plan_locked(
        &self,
        action: CleanupAction,
        snapshot: &LagDiagnosticSnapshot,
        validity: Option<Duration>,
    ) -> Result<CleanupPlan> {
        let (targets, mcp_evidence) = match action {
            CleanupAction::McpResidue => build_mcp_targets(snapshot)?,
            CleanupAction::WeFlow => (build_weflow_targets(snapshot)?, Vec::new()),
            _ => (Vec::new(), Vec::new()),
        };

        if matches!(action, CleanupAction::McpResidue | CleanupAction::WeFlow)
            && targets.is_empty()
        {
            anyhow::bail!(
                "[plan.rejected] {}",
                if action == CleanupAction::McpResidue {
                    "当前快速扫描没有同时满足身份、年龄、低 CPU、保留策略和可信会话证据的 MCP 清理目标。"
                } else {
                    "当前快照没有达到单核 CPU 门槛的 WeFlow 目标。"
                }
            );
        }
        if targets.len() > MAX_CLEANUP_TARGETS {
            anyhow::bail!(
                "[plan.rejected] 清理目标共 {} 个，超过单次上限 {}；请缩小范围后重新扫描。",
                targets.len(),
                MAX_CLEANUP_TARGETS
            );
        }

        // Preserve any previous unexpired plan as a reversible rollback entry before replacing.
        if let Some(prev) = self.read_pending_plan_raw()
            && validate_plan_shape(&prev).is_ok()
            && !is_expired(&prev)
        {
            let _ = record_pending_plan_rollback(
                &self.state_dir,
                format!("被新计划 {} 替换的旧计划（{}）", action.wire_name(), prev.action.label_zh()),
                prev,
            );
        }

        let (scope, impact, requires_admin, may_disconnect) = describe(action, &targets);
        let now = now_utc_ticks();
        let expires = match validity {
            Some(dur) => add_duration_ticks(now, dur),
            None => now.saturating_add(10 * TICKS_PER_MINUTE),
        };
        let is_service = service_definition(action).is_some();
        let plan = CleanupPlan {
            plan_id: random_id_hex32()?,
            confirmation_token: random_token_hex8()?,
            action,
            created_at_utc: format_utc_ticks(now),
            expires_at_utc: format_utc_ticks(expires),
            targets,
            scope,
            impact,
            requires_administrator: requires_admin,
            may_disconnect_session: may_disconnect,
            risk: match action {
                CleanupAction::RemoteDesktop
                | CleanupAction::McpResidue
                | CleanupAction::WeFlow => RemediationRisk::High,
                _ if is_service => RemediationRisk::Moderate,
                _ => RemediationRisk::High,
            },
            is_reversible: is_service && action != CleanupAction::RemoteDesktop,
            preconditions: match action {
                CleanupAction::McpResidue => vec![
                    "目标仍属于计划中明确列出的 MCP 成员".to_string(),
                    "PID、名称、启动时间、父子链和 MCP 标记全部一致".to_string(),
                    "执行前短采样单核 CPU 合计不高于 2%".to_string(),
                    "孤儿父进程仍缺失，或同一可信父进程下的更新会话仍存活".to_string(),
                ],
                CleanupAction::WeFlow => vec![
                    "目标仍为 WeFlow".to_string(),
                    "生成计划时单核 CPU 不低于 25%".to_string(),
                    "已保存应用内工作".to_string(),
                ],
                CleanupAction::RemoteDesktop => vec![
                    "当前具有带外恢复路径".to_string(),
                    "已接受远程会话立即断开".to_string(),
                ],
                _ => vec![
                    "服务当前处于 Running".to_string(),
                    "具备管理员权限".to_string(),
                    "已接受服务短暂中断".to_string(),
                ],
            },
            verification_plan: if is_service {
                "等待服务回到 Running，并记录真实 SCM 状态。".to_string()
            } else {
                "逐一等待计划 PID 退出，随后以同口径快速扫描复测资源变化。".to_string()
            },
            recovery_plan: match action {
                CleanupAction::McpResidue => {
                    "需要时由调用方重新建立 MCP 会话；已终止进程无法恢复原状态。".to_string()
                }
                CleanupAction::WeFlow => {
                    "需要时重新启动 WeFlow；未保存的应用状态无法恢复。".to_string()
                }
                CleanupAction::RemoteDesktop => "服务恢复后重新建立远程连接。".to_string(),
                _ => "启动失败时尽力将服务恢复到执行前的 Running 状态。".to_string(),
            },
            mcp_evidence,
        };

        let bytes = serde_json::to_vec_pretty(&plan).context("serialize cleanup plan")?;
        write_atomically(&self.pending_plan_path(), &bytes)?;
        let _ = append_audit(
            &self.state_dir,
            "plan.create",
            if requires_admin { "elevated" } else { "user" },
            &format!("plan={} action={}", plan.plan_id, action.wire_name()),
            "created pending cleanup approval preview",
            true,
            "created",
            &format!("targets={}", plan.targets.len()),
        );
        Ok(plan)
    }

    /// Creates a plan with an explicit already-past or custom UTC ticks expiry (for deterministic tests).
    #[cfg(test)]
    pub fn write_raw_plan_for_test(&self, plan: &CleanupPlan) -> Result<()> {
        std::fs::create_dir_all(&self.state_dir)?;
        let bytes = serde_json::to_vec(plan)?;
        write_atomically(&self.pending_plan_path(), &bytes)
    }

    pub fn try_read_pending_plan(&self) -> Option<CleanupPlan> {
        let _xproc = CrossProcessLock::acquire_blocking(&self.state_dir).ok()?;
        let plan = self.read_pending_plan_raw()?;
        validate_plan_shape(&plan).ok()?;
        Some(plan)
    }

    pub async fn try_read_pending_plan_async(&self) -> Option<CleanupPlan> {
        let locks = locks_for_root(&self.state_dir);
        let _mem = locks.state_lock.lock().await;
        let _xproc = CrossProcessLock::acquire_async(&self.state_dir).await.ok()?;
        let plan = self.read_pending_plan_raw()?;
        validate_plan_shape(&plan).ok()?;
        Some(plan)
    }

    /// Validates user confirmation without consuming or executing the plan.
    pub fn validate_pending_plan(
        &self,
        expected_plan_id: Option<&str>,
        expected_action: Option<CleanupAction>,
        confirmation_token: &str,
        allow_disconnect: bool,
        allow_service_restart: bool,
    ) -> Result<CleanupPlan> {
        let _xproc = CrossProcessLock::acquire_blocking(&self.state_dir)?;
        let plan = self
            .read_pending_plan_raw()
            .ok_or_else(|| anyhow::anyhow!("[plan.rejected] 没有待执行的清理计划，请先生成计划。"))?;
        validate_expected_plan(&plan, expected_plan_id, expected_action)?;
        validate_plan_shape(&plan)?;
        let requires_admin = service_definition(plan.action).is_some();
        let may_disconnect = service_definition(plan.action).is_some_and(|s| s.may_disconnect);
        validate_plan_auth(
            &plan,
            confirmation_token,
            allow_disconnect,
            allow_service_restart,
            requires_admin,
            may_disconnect,
            false,
        )?;
        Ok(plan)
    }

    pub async fn apply_pending_plan(
        &self,
        expected_plan_id: Option<&str>,
        expected_action: Option<CleanupAction>,
        confirmation_token: &str,
        allow_disconnect: bool,
        allow_service_restart: bool,
        cancel: &CancellationToken,
    ) -> Result<CleanupExecutionResult> {
        let locks = locks_for_root(&self.state_dir);
        let _mem = locks.state_lock.lock().await;
        let _xproc = CrossProcessLock::acquire_async(&self.state_dir).await?;

        let plan = self
            .read_pending_plan_raw()
            .ok_or_else(|| anyhow::anyhow!("[plan.rejected] 没有待执行的清理计划，请先生成计划。"))?;
        if let Err(err) = validate_expected_plan(&plan, expected_plan_id, expected_action) {
            let _ = append_audit(
                &self.state_dir,
                "cleanup.apply",
                "user",
                &format!("plan={}", plan.plan_id),
                "confirmation binding mismatch",
                false,
                "rejected",
                &err.to_string(),
            );
            return Err(err);
        }
        validate_plan_shape(&plan)?;

        let svc_def = service_definition(plan.action);
        let requires_admin = svc_def.is_some();
        let may_disconnect = svc_def.is_some_and(|s| s.may_disconnect);

        if let Err(err) = validate_plan_auth(
            &plan,
            confirmation_token,
            allow_disconnect,
            allow_service_restart,
            requires_admin,
            may_disconnect,
            true,
        ) {
            let _ = append_audit(
                &self.state_dir,
                "cleanup.apply",
                if requires_admin { "elevated" } else { "user" },
                &format!("plan={} action={}", plan.plan_id, plan.action.wire_name()),
                "validation or permission check failed before claim",
                false,
                "rejected",
                &err.to_string(),
            );
            return Err(err);
        }

        // Atomic single-use claim: move pending-cleanup.json -> claimed-cleanup-<planId>.json.
        let claimed_path = self.claimed_plan_path(&plan.plan_id);
        if claimed_path.exists() {
            anyhow::bail!(
                "[plan.rejected] 计划 {} 已存在执行领取记录；请检查上一次执行结果。",
                plan.plan_id
            );
        }
        std::fs::rename(self.pending_plan_path(), &claimed_path)
            .context("[io.failed] 原子领取待执行计划失败")?;

        let exec_res = self.execute_claimed(&plan, svc_def, cancel).await;
        // Always delete consumed claim (single-use plan cannot replay).
        let _ = std::fs::remove_file(&claimed_path);

        let result = match exec_res {
            Ok(items) => {
                let succeeded = !items.is_empty() && items.iter().all(|i| i.succeeded);
                let is_svc = svc_def.is_some();
                CleanupExecutionResult {
                    plan_id: plan.plan_id.clone(),
                    action: plan.action,
                    succeeded,
                    completed_at_utc: now_rfc3339(),
                    items,
                    verification_passed: succeeded,
                    verification_summary: if succeeded {
                        if is_svc {
                            "SCM 已确认服务恢复运行。".to_string()
                        } else {
                            "所有计划 PID 已退出；资源改善需要调用方另行执行同口径快速复测。".to_string()
                        }
                    } else {
                        "至少一个目标未通过执行后验证。".to_string()
                    },
                    recovery_summary: if succeeded {
                        plan.recovery_plan.clone()
                    } else {
                        "本次计划已消费；服务动作已尽力恢复原运行状态。需要重试时请重新快速扫描并生成新计划。".to_string()
                    },
                }
            }
            Err(err) => CleanupExecutionResult {
                plan_id: plan.plan_id.clone(),
                action: plan.action,
                succeeded: false,
                completed_at_utc: now_rfc3339(),
                items: vec![CleanupItemResult {
                    target: plan.scope.clone(),
                    succeeded: false,
                    message: err.to_string(),
                }],
                verification_passed: false,
                verification_summary: "执行前身份、关系、证据或活动度复核失败。".to_string(),
                recovery_summary:
                    "本次计划已消费，未继续操作目标。需要重试时请重新快速扫描并生成新计划。"
                        .to_string(),
            },
        };

        let _ = append_audit(
            &self.state_dir,
            "cleanup.apply",
            if requires_admin { "elevated" } else { "user" },
            &format!("plan={} action={}", plan.plan_id, plan.action.wire_name()),
            "consumed one-time approved cleanup plan",
            result.succeeded,
            if result.succeeded { "succeeded" } else { "failed" },
            result
                .items
                .first()
                .map(|i| i.message.as_str())
                .unwrap_or("completed"),
        );
        Ok(result)
    }

    /// Applies a pending Windows service restart plan through a typed `mpt-broker` gateway.
    ///
    /// Never self-elevates in-process, never holds `cleanup-state.lock` while invoking the broker
    /// (preventing cross-process deadlock with `mpt_broker::LocalLagCleanerCleanupExecutor`), and
    /// requires explicit plan ID, action, confirmation token, and consent flags.
    #[allow(clippy::too_many_arguments)]
    pub async fn apply_pending_plan_via_broker(
        &self,
        expected_plan_id: Option<&str>,
        expected_action: Option<CleanupAction>,
        confirmation_token: &str,
        allow_disconnect: bool,
        allow_service_restart: bool,
        gateway: Arc<dyn BrokerGateway>,
        cancel: &CancellationToken,
    ) -> Result<CleanupExecutionResult> {
        let request = {
            let locks = locks_for_root(&self.state_dir);
            let _mem = locks.state_lock.lock().await;
            let _xproc = CrossProcessLock::acquire_async(&self.state_dir).await?;

            let plan = self
                .read_pending_plan_raw()
                .ok_or_else(|| anyhow::anyhow!("[plan.rejected] 没有待执行的清理计划，请先生成计划。"))?;
            if let Err(err) = validate_expected_plan(&plan, expected_plan_id, expected_action) {
                let _ = append_audit(
                    &self.state_dir,
                    "cleanup.apply.broker",
                    "elevated",
                    &format!("plan={}", plan.plan_id),
                    "confirmation binding mismatch",
                    false,
                    "rejected",
                    &err.to_string(),
                );
                return Err(err);
            }
            validate_plan_shape(&plan)?;

            let svc_def = service_definition(plan.action).ok_or_else(|| {
                anyhow::anyhow!("[plan.rejected] 管理员 Broker 仅接受 Windows 服务重启计划。")
            })?;
            if !plan.targets.is_empty() {
                let err = anyhow::anyhow!("[plan.rejected] 服务重启计划不得包含进程目标。");
                let _ = append_audit(
                    &self.state_dir,
                    "cleanup.apply.broker",
                    "elevated",
                    &format!("plan={} action={}", plan.plan_id, plan.action.wire_name()),
                    "service restart plan contained process targets",
                    false,
                    "rejected",
                    &err.to_string(),
                );
                return Err(err);
            }
            if let Err(err) = validate_plan_auth(
                &plan,
                confirmation_token,
                allow_disconnect,
                allow_service_restart,
                true,
                svc_def.may_disconnect,
                false,
            ) {
                let _ = append_audit(
                    &self.state_dir,
                    "cleanup.apply.broker",
                    "elevated",
                    &format!("plan={} action={}", plan.plan_id, plan.action.wire_name()),
                    "validation or consent check failed before broker dispatch",
                    false,
                    "rejected",
                    &err.to_string(),
                );
                return Err(err);
            }

            build_cleaner_restart_request(
                &self.state_dir,
                &plan.plan_id,
                plan.action,
                confirmation_token,
                allow_disconnect,
                allow_service_restart,
                "user-confirmed Windows service restart via mpt-broker",
            )?
            // Lock guards drop here before invoking the broker executor.
        };

        let result = run_service_restart_via_broker(gateway, request.clone(), cancel.clone()).await;
        match &result {
            Ok(res) => {
                let _ = append_audit(
                    &self.state_dir,
                    "cleanup.apply.broker",
                    "elevated",
                    &format!("plan={} action={}", res.plan_id, res.action.wire_name()),
                    "executed approved service restart via mpt-broker",
                    res.succeeded,
                    if res.succeeded { "succeeded" } else { "failed" },
                    res.items
                        .first()
                        .map(|i| i.message.as_str())
                        .unwrap_or("completed"),
                );
            }
            Err(err) => {
                let _ = append_audit(
                    &self.state_dir,
                    "cleanup.apply.broker",
                    "elevated",
                    &format!("plan={}", request.plan_id),
                    "mpt-broker service restart failed or rejected",
                    false,
                    "failed",
                    &err.to_string(),
                );
            }
        }
        result
    }

    /// Cancels the pending cleanup plan reversibly by storing a rollback snapshot first.
    pub async fn cancel_pending_plan(
        &self,
        expected_plan_id: Option<&str>,
    ) -> Result<(bool, Option<String>, Option<String>)> {
        let locks = locks_for_root(&self.state_dir);
        let _mem = locks.state_lock.lock().await;
        let _xproc = CrossProcessLock::acquire_async(&self.state_dir).await?;

        let Some(plan) = self.read_pending_plan_raw() else {
            return Ok((false, None, None));
        };
        if let Some(exp) = expected_plan_id
            && plan.plan_id != exp
        {
            anyhow::bail!(
                "[plan.rejected] 待执行计划 ID 为 {}，与请求取消的 {} 不一致。",
                plan.plan_id,
                exp
            );
        }

        let plan_id = plan.plan_id.clone();
        let short_pid: String = plan_id.chars().take(8).collect();
        let rollback_id = if validate_plan_shape(&plan).is_ok() && !is_expired(&plan) {
            let rec = record_pending_plan_rollback(
                &self.state_dir,
                format!("已取消的计划：{} ({short_pid})", plan.action.label_zh()),
                plan,
            )?;
            Some(rec.rollback_id)
        } else {
            None
        };
        let _ = std::fs::remove_file(self.pending_plan_path());
        let _ = append_audit(
            &self.state_dir,
            "cleanup.cancel",
            "user",
            &format!("plan={plan_id}"),
            "user cancelled pending plan",
            true,
            "cancelled",
            rollback_id.as_deref().unwrap_or("expired-or-invalid-discarded"),
        );
        Ok((true, Some(plan_id), rollback_id))
    }

    /// Applies an allowlisted rollback record without confirming service mutations.
    /// Restoring a `PendingPlan` only restores a preview without executing any action;
    /// restoring `ServiceState` requires [`Self::apply_rollback_with_confirmation`].
    pub async fn apply_rollback(
        &self,
        rollback_id: &str,
        cancel: &CancellationToken,
    ) -> Result<serde_json::Value> {
        self.apply_rollback_with_confirmation(rollback_id, false, cancel)
            .await
    }

    /// Applies an allowlisted rollback record with explicit confirmation for service mutations.
    pub async fn apply_rollback_with_confirmation(
        &self,
        rollback_id: &str,
        confirmed: bool,
        cancel: &CancellationToken,
    ) -> Result<serde_json::Value> {
        self.apply_rollback_with_broker(rollback_id, confirmed, None, cancel)
            .await
    }

    /// Applies an allowlisted rollback record, delegating `ServiceState` restoration through
    /// `mpt-broker` when the current process is not already elevated.
    pub async fn apply_rollback_with_broker(
        &self,
        rollback_id: &str,
        confirmed: bool,
        broker_gateway: Option<Arc<dyn BrokerGateway>>,
        cancel: &CancellationToken,
    ) -> Result<serde_json::Value> {
        if !is_hex(rollback_id, 32) {
            anyhow::bail!("[validation.failed] rollbackId 必须为 32 位十六进制字符串。");
        }
        let locks = locks_for_root(&self.state_dir);
        let mut mem_guard = Some(locks.state_lock.lock().await);
        let mut xproc_guard = Some(CrossProcessLock::acquire_async(&self.state_dir).await?);

        let mut records = read_rollback_records(&self.state_dir);
        let Some(idx) = records.iter().position(|r| r.rollback_id == rollback_id) else {
            anyhow::bail!("[plan.rejected] 未找到回滚记录 {rollback_id}。");
        };
        let record = records[idx].clone();
        if !record.reversible {
            anyhow::bail!("[plan.rejected] 该记录标记为不可逆，无法回滚。");
        }
        if record.applied {
            anyhow::bail!("[plan.rejected] 该回滚记录已执行过。");
        }

        let mut displaced_record = None;
        let (succeeded, message) = match record.kind {
            RollbackKind::PendingPlan => {
                let Some(plan) = record.saved_plan.clone() else {
                    anyhow::bail!("[plan.rejected] 回滚记录缺少计划快照。");
                };
                validate_plan_shape(&plan)?;
                if is_expired(&plan) {
                    anyhow::bail!("[plan.rejected] 该已取消计划已过期，请重新扫描并生成新计划。");
                }
                // Preserve any displaced active pending plan so rollback never silently drops it.
                if let Some(existing) = self.read_pending_plan_raw()
                    && existing.plan_id != plan.plan_id
                    && validate_plan_shape(&existing).is_ok()
                    && !is_expired(&existing)
                {
                    let short_existing: String = existing.plan_id.chars().take(8).collect();
                    displaced_record = Some(crate::models::RollbackRecord {
                        rollback_id: random_id_hex32()?,
                        created_at_utc: now_rfc3339(),
                        kind: RollbackKind::PendingPlan,
                        description: format!(
                            "回滚时保留的原待执行计划：{} ({short_existing})",
                            existing.action.label_zh()
                        ),
                        reversible: true,
                        applied: false,
                        applied_at_utc: None,
                        saved_plan: Some(existing),
                        services: Vec::new(),
                    });
                }
                let bytes = serde_json::to_vec_pretty(&plan)?;
                write_atomically(&self.pending_plan_path(), &bytes)?;
                let short_pid: String = plan.plan_id.chars().take(8).collect();
                (
                    true,
                    format!(
                        "已恢复待执行计划 {short_pid}（{}）；未自动执行任何清理操作。",
                        plan.action.label_zh()
                    ),
                )
            }
            RollbackKind::ServiceState => {
                if !confirmed {
                    let _ = append_audit(
                        &self.state_dir,
                        "rollback.apply",
                        "elevated",
                        &format!("rollback={rollback_id}"),
                        "service rollback rejected without explicit confirmation",
                        false,
                        "rejected",
                        "confirmed=false",
                    );
                    anyhow::bail!(
                        "[plan.rejected] 恢复 Windows 服务运行状态需要显式确认 (confirmed=true)。"
                    );
                }
                if record.services.is_empty() {
                    anyhow::bail!("[plan.rejected] 回滚记录没有服务状态项。");
                }
                for item in &record.services {
                    if !is_allowlisted_service_name(&item.service_name) {
                        anyhow::bail!(
                            "[permission.required] 服务 {} 不在允许的回滚白名单内。",
                            item.service_name
                        );
                    }
                }
                #[cfg(windows)]
                let direct_elevated = crate::win_ffi::is_administrator();
                #[cfg(not(windows))]
                let direct_elevated = false;

                if direct_elevated {
                    #[cfg(windows)]
                    {
                        let res = win_service::restore_services(&record.services, cancel).await?;
                        let ok = res.iter().all(|(_, ok, _)| *ok);
                        let detail = res
                            .iter()
                            .map(|(n, ok, m)| {
                                format!("{n}: {} ({m})", if *ok { "已恢复" } else { "失败" })
                            })
                            .collect::<Vec<_>>()
                            .join("；");
                        (ok, detail)
                    }
                    #[cfg(not(windows))]
                    unreachable!()
                } else if let Some(gateway) = broker_gateway {
                    let mut actions_to_restore: Vec<CleanupAction> = Vec::new();
                    for item in &record.services {
                        if !item.previous_running {
                            continue;
                        }
                        if let Some(action) = action_for_service_name(&item.service_name)
                            && !actions_to_restore.contains(&action)
                        {
                            actions_to_restore.push(action);
                        }
                    }
                    if actions_to_restore.is_empty() {
                        (true, "回滚前服务未处于运行状态，无需重启。".to_string())
                    } else {
                        let saved_pending_bytes = std::fs::read(self.pending_plan_path()).ok();
                        let mut all_ok = true;
                        let mut summaries = Vec::new();
                        let mut broker_err: Option<anyhow::Error> = None;

                        for action in actions_to_restore {
                            let (scope, impact, requires_admin, may_disconnect) =
                                describe(action, &[]);
                            let now = now_utc_ticks();
                            let expires = now.saturating_add(10 * TICKS_PER_MINUTE);
                            let temp_plan = CleanupPlan {
                                plan_id: random_id_hex32()?,
                                confirmation_token: random_token_hex8()?,
                                action,
                                created_at_utc: format_utc_ticks(now),
                                expires_at_utc: format_utc_ticks(expires),
                                targets: Vec::new(),
                                scope,
                                impact,
                                requires_administrator: requires_admin,
                                may_disconnect_session: may_disconnect,
                                risk: RemediationRisk::Moderate,
                                is_reversible: action != CleanupAction::RemoteDesktop,
                                preconditions: Vec::new(),
                                verification_plan: "通过 Broker 恢复服务运行状态。".to_string(),
                                recovery_plan: "失败时请检查 Windows 服务管理器。".to_string(),
                                mcp_evidence: Vec::new(),
                            };
                            let req = build_cleaner_restart_request(
                                &self.state_dir,
                                &temp_plan.plan_id,
                                action,
                                &temp_plan.confirmation_token,
                                may_disconnect,
                                true,
                                "user-confirmed service state rollback via mpt-broker",
                            )?;
                            let plan_bytes = serde_json::to_vec_pretty(&temp_plan)?;
                            write_atomically(&self.pending_plan_path(), &plan_bytes)?;

                            // Release locks before invoking mpt-broker to prevent cross-process deadlock.
                            drop(xproc_guard.take());
                            drop(mem_guard.take());

                            let run_res = run_service_restart_via_broker(
                                Arc::clone(&gateway),
                                req,
                                cancel.clone(),
                            )
                            .await;

                            mem_guard = Some(locks.state_lock.lock().await);
                            xproc_guard = Some(CrossProcessLock::acquire_async(&self.state_dir).await?);

                            match run_res {
                                Ok(exec_res) => {
                                    if !exec_res.succeeded {
                                        all_ok = false;
                                    }
                                    let item_summary = exec_res
                                        .items
                                        .iter()
                                        .map(|i| {
                                            format!(
                                                "{}: {} ({})",
                                                i.target,
                                                if i.succeeded { "已恢复" } else { "失败" },
                                                i.message
                                            )
                                        })
                                        .collect::<Vec<_>>()
                                        .join("；");
                                    summaries.push(if item_summary.is_empty() {
                                        exec_res.verification_summary
                                    } else {
                                        item_summary
                                    });
                                }
                                Err(err) => {
                                    broker_err = Some(err);
                                    break;
                                }
                            }
                        }

                        // Restore any previous pending-cleanup.json that existed before rollback.
                        match saved_pending_bytes {
                            Some(bytes) => {
                                let _ = write_atomically(&self.pending_plan_path(), &bytes);
                            }
                            None => {
                                let _ = std::fs::remove_file(self.pending_plan_path());
                            }
                        }

                        if let Some(err) = broker_err {
                            return Err(err);
                        }
                        records = read_rollback_records(&self.state_dir);
                        (all_ok, summaries.join("；"))
                    }
                } else {
                    #[cfg(windows)]
                    {
                        anyhow::bail!(
                            "[permission.required] 恢复 Windows 服务需要管理员权限，且未配置可用的 Broker 通道。"
                        );
                    }
                    #[cfg(not(windows))]
                    {
                        let _ = cancel;
                        anyhow::bail!("[platform.unsupported] 服务状态回滚仅支持 Windows。");
                    }
                }
            }
        };

        let _ = (&mem_guard, &xproc_guard);
        if let Some(target_idx) = records.iter().position(|r| r.rollback_id == rollback_id) {
            records[target_idx].applied = succeeded;
            records[target_idx].applied_at_utc = succeeded.then(now_rfc3339);
        }
        if let Some(extra) = displaced_record {
            records.push(extra);
            if records.len() > 64 {
                let drop_count = records.len() - 64;
                records.drain(0..drop_count);
            }
        }
        save_rollback_records(&self.state_dir, &records)?;
        let _ = append_audit(
            &self.state_dir,
            "rollback.apply",
            match record.kind {
                RollbackKind::PendingPlan => "user",
                RollbackKind::ServiceState => "elevated",
            },
            &format!("rollback={rollback_id}"),
            "user requested reversible rollback",
            succeeded,
            if succeeded { "succeeded" } else { "failed" },
            &message,
        );
        Ok(serde_json::json!({
            "rollbackId": rollback_id,
            "kind": record.kind,
            "succeeded": succeeded,
            "message": message,
        }))
    }

    async fn execute_claimed(
        &self,
        plan: &CleanupPlan,
        svc_def: Option<ServiceDefinition>,
        cancel: &CancellationToken,
    ) -> Result<Vec<CleanupItemResult>> {
        if let Some(svc) = svc_def {
            if !plan.targets.is_empty() {
                anyhow::bail!("服务重启计划不得包含进程目标。");
            }
            #[cfg(windows)]
            {
                return win_service::restart_service(&self.state_dir, svc, cancel).await;
            }
            #[cfg(not(windows))]
            {
                let _ = (svc, cancel);
                anyhow::bail!("服务重启仅支持 Windows。");
            }
        }
        if matches!(plan.action, CleanupAction::McpResidue | CleanupAction::WeFlow) {
            return stop_processes(plan, cancel).await;
        }
        anyhow::bail!("清理计划包含未知动作。")
    }

    fn read_pending_plan_raw(&self) -> Option<CleanupPlan> {
        let bytes = std::fs::read(self.pending_plan_path()).ok()?;
        serde_json::from_slice::<CleanupPlan>(&bytes).ok()
    }

    fn pending_plan_path(&self) -> PathBuf {
        self.state_dir.join(PENDING_PLAN_FILE)
    }

    fn claimed_plan_path(&self, plan_id: &str) -> PathBuf {
        self.state_dir.join(format!("claimed-cleanup-{plan_id}.json"))
    }
}

fn describe(action: CleanupAction, targets: &[CleanupTarget]) -> (String, String, bool, bool) {
    match action {
        CleanupAction::McpResidue => (
            format!("{} 个明确列出的旧 computer-use MCP 成员进程", targets.len()),
            "会结束旧 MCP 会话；最新会话组会保留。".to_string(),
            false,
            false,
        ),
        CleanupAction::WeFlow => (
            format!("{} 个持续高 CPU 的 WeFlow 进程", targets.len()),
            "未保存的 WeFlow 工作可能丢失。".to_string(),
            false,
            false,
        ),
        _ => {
            let svc = service_definition(action).expect("service action defined");
            (
                format!("Windows 服务 {} ({})", svc.display_name, svc.service_name),
                svc.impact.to_string(),
                true,
                svc.may_disconnect,
            )
        }
    }
}

fn is_expired(plan: &CleanupPlan) -> bool {
    let Some(exp) = parse_rfc3339_to_ticks(&plan.expires_at_utc) else {
        return true;
    };
    now_utc_ticks() > exp
}

fn validate_expected_plan(
    plan: &CleanupPlan,
    expected_plan_id: Option<&str>,
    expected_action: Option<CleanupAction>,
) -> Result<()> {
    if let Some(exp_id) = expected_plan_id
        && plan.plan_id != exp_id
    {
        anyhow::bail!(
            "[plan.rejected] 待执行计划 ID 为 {}，与调用方确认的 {} 不一致。",
            plan.plan_id,
            exp_id
        );
    }
    if let Some(exp_action) = expected_action
        && plan.action != exp_action
    {
        anyhow::bail!(
            "[plan.rejected] 待执行计划动作为 {}，与调用方确认的 {} 不一致。",
            plan.action.wire_name(),
            exp_action.wire_name()
        );
    }
    Ok(())
}

pub fn validate_plan_shape(plan: &CleanupPlan) -> Result<()> {
    if !is_hex(&plan.plan_id, 32) {
        anyhow::bail!("[plan.rejected] 待执行计划 ID 格式无效。");
    }
    if !is_hex(&plan.confirmation_token, 8) {
        anyhow::bail!("[plan.rejected] 待执行计划确认令牌格式无效。");
    }
    if plan.targets.len() > MAX_CLEANUP_TARGETS {
        anyhow::bail!(
            "[plan.rejected] 计划包含 {} 个目标，超过单次上限 {}。",
            plan.targets.len(),
            MAX_CLEANUP_TARGETS
        );
    }
    let created = parse_rfc3339_to_ticks(&plan.created_at_utc)
        .ok_or_else(|| anyhow::anyhow!("[plan.rejected] 待执行计划创建时间格式无效。"))?;
    let expires = parse_rfc3339_to_ticks(&plan.expires_at_utc)
        .ok_or_else(|| anyhow::anyhow!("[plan.rejected] 待执行计划过期时间格式无效。"))?;
    if expires <= created || expires - created > MAX_PLAN_VALIDITY_SECS * TICKS_PER_SECOND {
        anyhow::bail!("[plan.rejected] 待执行计划有效期无效或超过 30 分钟上限。");
    }
    for target in &plan.targets {
        if target.process_id <= 0
            || target.start_time_utc_ticks <= 0
            || target.process_name.trim().is_empty()
            || target.process_name.len() > 260
        {
            anyhow::bail!("[plan.rejected] 待执行计划包含无效进程身份。");
        }
    }
    if plan.action == CleanupAction::McpResidue && plan.mcp_evidence.is_empty() {
        anyhow::bail!("[plan.rejected] MCP 计划缺少候选证据。");
    }
    Ok(())
}

fn validate_plan_auth(
    plan: &CleanupPlan,
    confirmation_token: &str,
    allow_disconnect: bool,
    allow_service_restart: bool,
    requires_admin: bool,
    may_disconnect: bool,
    check_admin: bool,
) -> Result<()> {
    if is_expired(plan) {
        anyhow::bail!("[plan.rejected] 清理计划已过期，请重新扫描并生成计划。");
    }
    if !fixed_hex_eq(&plan.confirmation_token, confirmation_token.trim()) {
        anyhow::bail!("[plan.rejected] 确认令牌不匹配。");
    }
    if plan.targets.len() > MAX_CLEANUP_TARGETS {
        anyhow::bail!(
            "[plan.rejected] 计划包含 {} 个目标，超过单次上限 {}。",
            plan.targets.len(),
            MAX_CLEANUP_TARGETS
        );
    }
    if requires_admin && !allow_service_restart {
        anyhow::bail!("[plan.rejected] 该计划会重启 Windows 服务；请显式确认服务重启。");
    }
    if may_disconnect && !allow_disconnect {
        anyhow::bail!("[plan.rejected] 该计划会断开远程桌面；请显式确认允许断开会话。");
    }
    if check_admin && requires_admin && !is_current_process_admin() {
        anyhow::bail!(
            "[permission.required] 该计划需要管理员权限。当前进程不会自动提权，请以管理员权限启动宿主后重试。"
        );
    }
    Ok(())
}

fn is_current_process_admin() -> bool {
    #[cfg(windows)]
    {
        crate::win_ffi::is_administrator()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

fn build_mcp_targets(
    snapshot: &LagDiagnosticSnapshot,
) -> Result<(Vec<CleanupTarget>, Vec<McpCleanupGroupEvidence>)> {
    #[cfg(windows)]
    {
        let table = crate::win_probes::read_process_table();
        let mut targets = Vec::new();
        let mut evidence = Vec::new();
        let mut seen = HashSet::new();
        for group in snapshot.mcp_groups.iter().filter(|g| g.is_cleanup_candidate) {
            validate_mcp_snapshot_group(group, &table)?;
            let members_by_id: HashMap<i32, _> =
                group.members.iter().map(|m| (m.process_id, m)).collect();
            let mut pids = group.process_ids.clone();
            pids.sort_unstable();
            for pid in pids {
                if !seen.insert(pid) {
                    anyhow::bail!("[plan.rejected] MCP 快速扫描在多个候选组中重复列出 PID {pid}。");
                }
                let member = members_by_id[&pid];
                let expected_ticks = member.start_time_utc.as_deref().and_then(parse_rfc3339_to_ticks);
                let mut target = capture_live_target(pid, expected_ticks, Some(&member.name))?;
                target.parent_process_id = member.parent_process_id;
                target.mcp_group_root_process_id = group.root_process_id;
                target.is_mcp_direct_match = member.is_direct_match;
                if member.is_direct_match && !is_live_mcp_direct_match(&target, member.parent_process_id) {
                    anyhow::bail!("[plan.rejected] PID {pid} 已失去快速扫描时的 MCP 标记，请重新扫描。");
                }
                targets.push(target);
                if targets.len() > MAX_CLEANUP_TARGETS {
                    anyhow::bail!(
                        "[plan.rejected] MCP 清理目标超过单次上限 {MAX_CLEANUP_TARGETS}；请缩小范围后重新扫描。"
                    );
                }
            }
            if !group.members.iter().any(|m| m.is_direct_match) {
                anyhow::bail!(
                    "[plan.rejected] MCP 候选组 {} 没有直接 MCP 标记，计划已拒绝。",
                    group.root_process_id
                );
            }
            evidence.push(McpCleanupGroupEvidence {
                root_process_id: group.root_process_id,
                parent_process_id: group.parent_process_id,
                kind: group.cleanup_evidence,
                confidence: group.evidence_confidence,
                superseding_sessions: group.superseding_sessions.clone(),
                parent_process_name: group.parent_process_name.clone(),
                parent_start_time_utc_ticks: group
                    .parent_start_time_utc
                    .as_deref()
                    .and_then(parse_rfc3339_to_ticks)
                    .unwrap_or(0),
                minimum_age_minutes: group.minimum_cleanup_age_minutes,
                maximum_cpu_percent_one_core: MCP_LIVE_CPU_THRESHOLD,
            });
        }
        verify_mcp_cpu_sample_blocking(&targets, &evidence)?;
        Ok((targets, evidence))
    }
    #[cfg(not(windows))]
    {
        let _ = snapshot;
        anyhow::bail!("[platform.unsupported] MCP 清理计划仅支持 Windows。");
    }
}

fn build_weflow_targets(snapshot: &LagDiagnosticSnapshot) -> Result<Vec<CleanupTarget>> {
    #[cfg(windows)]
    {
        let mut out = Vec::new();
        for p in &snapshot.we_flow_processes {
            if let Some(ref start_str) = p.start_time_utc
                && p.cpu_percent_one_core >= WEFLOW_CPU_THRESHOLD
            {
                let ticks = parse_rfc3339_to_ticks(start_str);
                out.push(capture_live_target(p.process_id, ticks, Some("WeFlow"))?);
            }
        }
        Ok(out)
    }
    #[cfg(not(windows))]
    {
        let _ = snapshot;
        anyhow::bail!("[platform.unsupported] WeFlow 清理计划仅支持 Windows。");
    }
}

#[cfg(windows)]
fn validate_mcp_topology(
    root_pid: i32,
    root_parent_pid: i32,
    parent_by_pid: &HashMap<i32, i32>,
) -> Result<()> {
    match parent_by_pid.get(&root_pid) {
        Some(&actual) if actual == root_parent_pid => {}
        _ => anyhow::bail!("[plan.rejected] MCP 根进程 {root_pid} 的父进程关系无效。"),
    }
    for &pid in parent_by_pid.keys() {
        let mut cur = pid;
        let mut visited = HashSet::new();
        while cur != root_pid {
            if !visited.insert(cur) {
                anyhow::bail!("[plan.rejected] MCP 成员 {pid} 父子链出现环。");
            }
            let Some(&parent) = parent_by_pid.get(&cur) else {
                anyhow::bail!("[plan.rejected] MCP 成员 {pid} 无法回溯到根进程 {root_pid}。");
            };
            if !parent_by_pid.contains_key(&parent) {
                anyhow::bail!("[plan.rejected] MCP 成员 {pid} 无法沿计划父子链回溯到根进程 {root_pid}。");
            }
            cur = parent;
        }
    }
    Ok(())
}

#[cfg(windows)]
fn validate_mcp_snapshot_group(
    group: &McpProcessGroup,
    table: &HashMap<i32, crate::win_probes::NativeProcessEntry>,
) -> Result<()> {
    if group.cleanup_evidence == McpCleanupEvidenceKind::None {
        anyhow::bail!("[plan.rejected] MCP 候选组 {} 缺少可信候选证据。", group.root_process_id);
    }
    if group.members.is_empty() {
        anyhow::bail!("[plan.rejected] MCP 候选组 {} 的成员快照不完整。", group.root_process_id);
    }
    let member_set: HashSet<i32> = group.members.iter().map(|m| m.process_id).collect();
    let pid_set: HashSet<i32> = group.process_ids.iter().copied().collect();
    if member_set.len() != group.members.len() || member_set != pid_set {
        anyhow::bail!("[plan.rejected] MCP 候选组 {} 的成员快照不完整。", group.root_process_id);
    }
    let parent_map: HashMap<i32, i32> = group
        .members
        .iter()
        .map(|m| (m.process_id, m.parent_process_id))
        .collect();
    validate_mcp_topology(group.root_process_id, group.parent_process_id, &parent_map)?;
    for m in &group.members {
        if m.start_time_utc.is_none() {
            anyhow::bail!("[plan.rejected] MCP 成员 {} 缺少启动时间。", m.process_id);
        }
        match table.get(&m.process_id) {
            Some(live) if live.parent_process_id == m.parent_process_id => {}
            _ => anyhow::bail!("[plan.rejected] MCP 成员 {} 的父进程关系已变化，请重新扫描。", m.process_id),
        }
    }
    let root_ticks = group
        .root_start_time_utc
        .as_deref()
        .and_then(parse_rfc3339_to_ticks)
        .unwrap_or(0);
    let parent_ticks = group
        .parent_start_time_utc
        .as_deref()
        .and_then(parse_rfc3339_to_ticks)
        .unwrap_or(0);
    validate_mcp_evidence_state(
        group.root_process_id,
        group.parent_process_id,
        group.cleanup_evidence,
        &group.parent_process_name,
        parent_ticks,
        &group.superseding_sessions,
        root_ticks,
        table,
    )
}

#[cfg(windows)]
fn capture_live_target(
    pid: i32,
    expected_start_ticks: Option<i64>,
    expected_name: Option<&str>,
) -> Result<CleanupTarget> {
    if pid <= 0 || pid == 4 || pid as u32 == std::process::id() {
        anyhow::bail!("[plan.rejected] 进程 {pid} 属于受保护目标，无法加入清理计划。");
    }
    let (name, start_ticks) = crate::win_probes::try_read_process_identity(pid)
        .ok_or_else(|| anyhow::anyhow!("[plan.rejected] 进程 {pid} 已退出或无法核对身份，请重新扫描。"))?;
    if let Some(exp) = expected_start_ticks
        && (start_ticks - exp).abs() > TICKS_PER_SECOND
    {
        anyhow::bail!("[plan.rejected] 进程 {pid} 的启动时间已变化，请重新扫描。");
    }
    if let Some(exp_name) = expected_name
        && !exp_name.trim().is_empty()
        && !name.eq_ignore_ascii_case(exp_name)
    {
        anyhow::bail!("[plan.rejected] 进程 {pid} 的名称已变化，请重新扫描。");
    }
    Ok(CleanupTarget {
        process_id: pid,
        start_time_utc_ticks: start_ticks,
        process_name: name,
        kill_process_tree: false,
        parent_process_id: 0,
        mcp_group_root_process_id: 0,
        is_mcp_direct_match: false,
    })
}

#[cfg(windows)]
fn is_live_mcp_direct_match(target: &CleanupTarget, parent_pid: i32) -> bool {
    let input = crate::mcp::ProcessAnalysisInput {
        process_id: target.process_id,
        parent_process_id: parent_pid,
        name: target.process_name.clone(),
        start_time_utc: Some(format_utc_ticks(target.start_time_utc_ticks)),
        cpu_percent_one_core: 0.0,
        private_bytes: 0,
        handle_count: 0,
        executable_path: crate::win_probes::try_read_image_path(target.process_id),
        command_line: crate::win_probes::try_read_command_line(target.process_id),
    };
    crate::mcp::is_direct_match(&input)
}

#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
fn validate_mcp_evidence_state(
    root_pid: i32,
    parent_pid: i32,
    kind: McpCleanupEvidenceKind,
    parent_name: &str,
    parent_ticks: i64,
    superseding: &[McpSessionIdentity],
    root_ticks: i64,
    table: &HashMap<i32, crate::win_probes::NativeProcessEntry>,
) -> Result<()> {
    match kind {
        McpCleanupEvidenceKind::OrphanedParent => {
            if parent_pid > 0 && table.contains_key(&parent_pid) {
                anyhow::bail!("MCP 根进程 {root_pid} 的父进程 {parent_pid} 已重新出现，孤儿证据失效。");
            }
            Ok(())
        }
        McpCleanupEvidenceKind::SupersededByNewerSameParent => {
            if !table.contains_key(&parent_pid)
                || parent_name.trim().is_empty()
                || parent_ticks <= 0
                || !crate::mcp::is_trusted_launching_process_name(parent_name)
            {
                anyhow::bail!("MCP 根进程 {root_pid} 的可信父进程证据失效。");
            }
            verify_live_identity(parent_pid, parent_name, parent_ticks, "可信父进程")?;
            if superseding.is_empty() {
                anyhow::bail!("MCP 根进程 {root_pid} 缺少更新会话身份。");
            }
            for s in superseding {
                let s_root_ticks = s
                    .root_start_time_utc
                    .as_deref()
                    .and_then(parse_rfc3339_to_ticks)
                    .ok_or_else(|| anyhow::anyhow!("更新会话 {} 缺少启动时间。", s.root_process_id))?;
                if s.parent_process_id != parent_pid || s_root_ticks <= root_ticks {
                    anyhow::bail!("MCP 更新会话 {} 已失去同父替代证据。", s.root_process_id);
                }
                match table.get(&s.root_process_id) {
                    Some(live) if live.parent_process_id == parent_pid => {}
                    _ => anyhow::bail!("MCP 更新会话 {} 已失去同父替代证据。", s.root_process_id),
                }
                verify_live_identity(
                    s.root_process_id,
                    &s.root_process_name,
                    s_root_ticks,
                    "更新会话根进程",
                )?;
                let m_ticks = s
                    .marker_start_time_utc
                    .as_deref()
                    .and_then(parse_rfc3339_to_ticks)
                    .ok_or_else(|| anyhow::anyhow!("更新会话 {} 的标记进程缺少启动时间。", s.root_process_id))?;
                match table.get(&s.marker_process_id) {
                    Some(live) if live.parent_process_id == s.marker_parent_process_id => {}
                    _ => anyhow::bail!("MCP 更新会话 {} 的标记进程已变化。", s.root_process_id),
                }
                verify_live_identity(
                    s.marker_process_id,
                    &s.marker_process_name,
                    m_ticks,
                    "更新会话标记进程",
                )?;
                let marker_target = CleanupTarget {
                    process_id: s.marker_process_id,
                    start_time_utc_ticks: m_ticks,
                    process_name: s.marker_process_name.clone(),
                    kill_process_tree: false,
                    parent_process_id: s.marker_parent_process_id,
                    mcp_group_root_process_id: s.root_process_id,
                    is_mcp_direct_match: true,
                };
                if !is_live_mcp_direct_match(&marker_target, s.marker_parent_process_id) {
                    anyhow::bail!("MCP 更新会话 {} 已失去 MCP 标记。", s.root_process_id);
                }
            }
            Ok(())
        }
        McpCleanupEvidenceKind::None => {
            anyhow::bail!("MCP 根进程 {root_pid} 的证据类型无效。");
        }
    }
}

#[cfg(windows)]
fn verify_live_identity(pid: i32, expected_name: &str, expected_ticks: i64, role: &str) -> Result<()> {
    let (name, ticks) = crate::win_probes::try_read_process_identity(pid)
        .ok_or_else(|| anyhow::anyhow!("{role} {expected_name} ({pid}) 已退出。"))?;
    if (ticks - expected_ticks).abs() > TICKS_PER_SECOND || !name.eq_ignore_ascii_case(expected_name) {
        anyhow::bail!("{role} {expected_name} ({pid}) 的身份已变化。");
    }
    Ok(())
}

#[cfg(windows)]
fn verify_mcp_cpu_sample_blocking(
    targets: &[CleanupTarget],
    evidence: &[McpCleanupGroupEvidence],
) -> Result<()> {
    if targets.is_empty() {
        return Ok(());
    }
    let mut initial = Vec::with_capacity(targets.len());
    for t in targets {
        verify_live_identity(t.process_id, &t.process_name, t.start_time_utc_ticks, "MCP 采样目标")?;
        let cpu = crate::win_probes::try_read_process_cpu_ticks(t.process_id)
            .ok_or_else(|| anyhow::anyhow!("无法读取 MCP 采样目标 {} CPU 时间。", t.process_id))?;
        initial.push((t, cpu));
    }
    let start = std::time::Instant::now();
    std::thread::sleep(Duration::from_millis(750));
    let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
    check_mcp_cpu_deltas(&initial, evidence, elapsed_ms)
}

#[cfg(windows)]
async fn verify_mcp_cpu_sample_async(
    targets: &[CleanupTarget],
    evidence: &[McpCleanupGroupEvidence],
    cancel: &CancellationToken,
) -> Result<()> {
    if targets.is_empty() {
        return Ok(());
    }
    let mut initial = Vec::with_capacity(targets.len());
    for t in targets {
        verify_live_identity(t.process_id, &t.process_name, t.start_time_utc_ticks, "MCP 采样目标")?;
        let cpu = crate::win_probes::try_read_process_cpu_ticks(t.process_id)
            .ok_or_else(|| anyhow::anyhow!("无法读取 MCP 采样目标 {} CPU 时间。", t.process_id))?;
        initial.push((t, cpu));
    }
    let start = std::time::Instant::now();
    tokio::select! {
        _ = cancel.cancelled() => anyhow::bail!("MCP 执行前采样已取消。"),
        _ = tokio::time::sleep(Duration::from_millis(750)) => {}
    }
    let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
    check_mcp_cpu_deltas(&initial, evidence, elapsed_ms)
}

#[cfg(windows)]
fn check_mcp_cpu_deltas(
    initial: &[(&CleanupTarget, u64)],
    evidence: &[McpCleanupGroupEvidence],
    elapsed_ms: f64,
) -> Result<()> {
    let ev_map: HashMap<i32, &McpCleanupGroupEvidence> =
        evidence.iter().map(|e| (e.root_process_id, e)).collect();
    let mut group_deltas: HashMap<i32, u64> = HashMap::new();
    for &(t, init_ticks) in initial {
        let cur = crate::win_probes::try_read_process_cpu_ticks(t.process_id)
            .ok_or_else(|| anyhow::anyhow!("MCP 采样目标 {} 已退出，请重新扫描。", t.process_id))?;
        *group_deltas.entry(t.mcp_group_root_process_id).or_insert(0) += cur.saturating_sub(init_ticks);
    }
    for (root_pid, delta_ticks) in group_deltas {
        let ev = ev_map
            .get(&root_pid)
            .ok_or_else(|| anyhow::anyhow!("MCP CPU 采样组 {root_pid} 缺少证据配置。"))?;
        let delta_ms = (delta_ticks as f64) / 10_000.0;
        let cpu_one_core = delta_ms / elapsed_ms.max(1.0) * 100.0;
        let threshold = MCP_LIVE_CPU_THRESHOLD.min(ev.maximum_cpu_percent_one_core.max(0.0));
        if cpu_one_core > threshold {
            anyhow::bail!(
                "MCP 目标组 {root_pid} 的执行前短采样为单核 {cpu_one_core:.1}%，高于 {threshold:.1}% 门槛。"
            );
        }
    }
    Ok(())
}

async fn stop_processes(
    plan: &CleanupPlan,
    cancel: &CancellationToken,
) -> Result<Vec<CleanupItemResult>> {
    if plan.targets.is_empty() {
        return Ok(vec![CleanupItemResult {
            target: plan.scope.clone(),
            succeeded: false,
            message: "计划中没有可执行目标。".to_string(),
        }]);
    }
    let self_pid = std::process::id() as i32;
    let mut seen = HashSet::new();
    for t in &plan.targets {
        if !seen.insert(t.process_id) {
            anyhow::bail!("计划包含重复 PID {}。", t.process_id);
        }
        if t.process_id <= 0 || t.process_id == 4 || t.process_id == self_pid {
            anyhow::bail!("计划包含受保护 PID {}。", t.process_id);
        }
        if t.kill_process_tree {
            anyhow::bail!("PID {} 请求结束动态进程树，计划已拒绝。", t.process_id);
        }
    }

    #[cfg(windows)]
    {
        return win_proc::stop_verified_processes(plan, cancel).await;
    }
    #[cfg(not(windows))]
    {
        let _ = cancel;
        let t = &plan.targets[0];
        anyhow::bail!(
            "目标 {} ({}) 已退出或当前平台不支持进程清理；整份计划已拒绝。",
            t.process_name,
            t.process_id
        );
    }
}

#[cfg(windows)]
mod win_proc {
    use super::*;
    use crate::win_ffi::{
        EnumWindows, GetWindowThreadProcessId, Handle, OwnedHandle, OpenProcess,
        PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE, PostMessageW, SYNCHRONIZE,
        TerminateProcess, WAIT_OBJECT_0, WM_CLOSE, WaitForSingleObject,
    };

    pub async fn stop_verified_processes(
        plan: &CleanupPlan,
        cancel: &CancellationToken,
    ) -> Result<Vec<CleanupItemResult>> {
        // Preflight identity check across ALL targets before touching any process.
        for t in &plan.targets {
            let (name, start_ticks) = crate::win_probes::try_read_process_identity(t.process_id)
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "目标 {} ({}) 已退出；整份计划已拒绝。",
                        t.process_name,
                        t.process_id
                    )
                })?;
            if (start_ticks - t.start_time_utc_ticks).abs() > TICKS_PER_SECOND
                || !name.eq_ignore_ascii_case(&t.process_name)
            {
                anyhow::bail!(
                    "目标 {} ({}) 的身份已变化；整份计划已拒绝。",
                    t.process_name,
                    t.process_id
                );
            }
            if plan.action == CleanupAction::WeFlow && !name.eq_ignore_ascii_case("WeFlow") {
                anyhow::bail!("PID {} 已失去 WeFlow 身份；整份计划已拒绝。", t.process_id);
            }
        }

        if plan.action == CleanupAction::McpResidue {
            let table = crate::win_probes::read_process_table();
            let ev_by_root: HashMap<i32, &McpCleanupGroupEvidence> =
                plan.mcp_evidence.iter().map(|e| (e.root_process_id, e)).collect();
            let mut groups: HashMap<i32, Vec<&CleanupTarget>> = HashMap::new();
            for t in &plan.targets {
                if t.mcp_group_root_process_id <= 0 {
                    anyhow::bail!("MCP 计划的目标组与候选证据无法一一对应。");
                }
                groups.entry(t.mcp_group_root_process_id).or_default().push(t);
            }
            if groups.len() != ev_by_root.len() {
                anyhow::bail!("MCP 计划的目标组与候选证据无法一一对应。");
            }
            for (&root_pid, targets) in &groups {
                let ev = ev_by_root
                    .get(&root_pid)
                    .ok_or_else(|| anyhow::anyhow!("MCP 目标组 {root_pid} 缺少候选证据。"))?;
                let mut parent_map = HashMap::new();
                for t in targets {
                    match table.get(&t.process_id) {
                        Some(live) if live.parent_process_id == t.parent_process_id => {}
                        _ => anyhow::bail!(
                            "MCP 成员 {} 的父进程关系已变化；整份计划已拒绝。",
                            t.process_id
                        ),
                    }
                    parent_map.insert(t.process_id, t.parent_process_id);
                    if t.is_mcp_direct_match && !is_live_mcp_direct_match(t, t.parent_process_id) {
                        anyhow::bail!(
                            "MCP 成员 {} 已失去直接 MCP 标记；整份计划已拒绝。",
                            t.process_id
                        );
                    }
                }
                if !targets.iter().any(|t| t.is_mcp_direct_match) {
                    anyhow::bail!("MCP 目标组 {root_pid} 缺少直接 MCP 标记成员。");
                }
                validate_mcp_topology(root_pid, ev.parent_process_id, &parent_map)?;
                let newest = targets.iter().map(|t| t.start_time_utc_ticks).max().unwrap_or(0);
                let min_age_mins = ev.minimum_age_minutes.clamp(5, 24 * 60);
                if now_utc_ticks() - newest < i64::from(min_age_mins) * TICKS_PER_MINUTE {
                    anyhow::bail!("MCP 目标组 {root_pid} 尚未达到计划年龄门槛。");
                }
                let root_ticks = targets
                    .iter()
                    .find(|t| t.process_id == root_pid)
                    .map(|t| t.start_time_utc_ticks)
                    .unwrap_or(0);
                validate_mcp_evidence_state(
                    root_pid,
                    ev.parent_process_id,
                    ev.kind,
                    &ev.parent_process_name,
                    ev.parent_start_time_utc_ticks,
                    &ev.superseding_sessions,
                    root_ticks,
                    &table,
                )?;
            }
            verify_mcp_cpu_sample_async(&plan.targets, &plan.mcp_evidence, cancel).await?;
        }

        let mut results = Vec::with_capacity(plan.targets.len());
        let mut gracefully_exited = HashSet::new();
        if plan.action == CleanupAction::WeFlow {
            let pids: HashSet<i32> = plan.targets.iter().map(|t| t.process_id).collect();
            post_close_to_pids(&pids);
            let deadline = std::time::Instant::now() + Duration::from_secs(8);
            for t in &plan.targets {
                let rem = deadline.saturating_duration_since(std::time::Instant::now());
                if !rem.is_zero() && wait_for_pid_exit(t.process_id, rem, cancel).await {
                    gracefully_exited.insert(t.process_id);
                }
            }
        }

        for t in &plan.targets {
            if cancel.is_cancelled() {
                anyhow::bail!("清理过程已取消。");
            }
            let label = format!("{} ({})", t.process_name, t.process_id);
            if gracefully_exited.contains(&t.process_id)
                || crate::win_probes::try_read_process_identity(t.process_id).is_none()
            {
                results.push(CleanupItemResult {
                    target: label,
                    succeeded: true,
                    message: "进程已正常退出。".to_string(),
                });
                continue;
            }
            let raw = unsafe {
                OpenProcess(
                    PROCESS_TERMINATE | SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
                    0,
                    t.process_id as u32,
                )
            };
            let Some(handle) = OwnedHandle::from_raw(raw) else {
                results.push(CleanupItemResult {
                    target: label,
                    succeeded: false,
                    message: "无法打开目标进程句柄。".to_string(),
                });
                continue;
            };
            let ok = unsafe { TerminateProcess(handle.raw(), 1) } != 0;
            if !ok {
                results.push(CleanupItemResult {
                    target: label,
                    succeeded: false,
                    message: format!("TerminateProcess 失败 (Win32 {})。", unsafe {
                        crate::win_ffi::GetLastError()
                    }),
                });
                continue;
            }
            let waited = unsafe { WaitForSingleObject(handle.raw(), 5_000) } == WAIT_OBJECT_0;
            results.push(CleanupItemResult {
                target: label,
                succeeded: waited,
                message: if waited {
                    "已结束计划中的单个进程。".to_string()
                } else {
                    "终止请求已发送，进程在五秒内仍未退出。".to_string()
                },
            });
        }
        Ok(results)
    }

    fn post_close_to_pids(pids: &HashSet<i32>) {
        struct CloseCtx<'a> {
            pids: &'a HashSet<i32>,
        }
        unsafe extern "system" fn cb(hwnd: Handle, lparam: isize) -> i32 {
            unsafe {
                let mut pid: u32 = 0;
                let _ = GetWindowThreadProcessId(hwnd, &mut pid);
                let ctx = &*(lparam as *const CloseCtx<'_>);
                if ctx.pids.contains(&(pid as i32)) {
                    let _ = PostMessageW(hwnd, WM_CLOSE, 0, 0);
                }
            }
            1
        }
        let ctx = CloseCtx { pids };
        unsafe {
            let _ = EnumWindows(cb, (&ctx as *const CloseCtx<'_>) as isize);
        }
    }

    async fn wait_for_pid_exit(pid: i32, timeout: Duration, cancel: &CancellationToken) -> bool {
        let raw = unsafe { OpenProcess(SYNCHRONIZE, 0, pid as u32) };
        let Some(handle) = OwnedHandle::from_raw(raw) else {
            return true;
        };
        let deadline = std::time::Instant::now() + timeout;
        loop {
            if unsafe { WaitForSingleObject(handle.raw(), 0) } == WAIT_OBJECT_0 {
                return true;
            }
            if std::time::Instant::now() >= deadline || cancel.is_cancelled() {
                return false;
            }
            tokio::select! {
                _ = cancel.cancelled() => return false,
                _ = tokio::time::sleep(Duration::from_millis(100)) => {}
            }
        }
    }
}

#[cfg(windows)]
mod win_service {
    use super::*;
    use crate::audit::record_service_state_rollback;
    use crate::models::ServiceRollbackItem;
    use crate::win_ffi::{
        ControlService, ERROR_INSUFFICIENT_BUFFER, ERROR_MORE_DATA, ERROR_SERVICE_ALREADY_RUNNING,
        EnumDependentServicesW, EnumServiceStatusW, GetLastError, Handle, OpenSCManagerW,
        OpenServiceW, OwnedServiceHandle, QueryServiceStatusEx, SC_MANAGER_CONNECT,
        SC_STATUS_PROCESS_INFO, SERVICE_ACTIVE, SERVICE_CONTROL_STOP, SERVICE_ENUMERATE_DEPENDENTS,
        SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_START, SERVICE_START_PENDING, SERVICE_STOP,
        SERVICE_STOP_PENDING, SERVICE_STOPPED, ServiceStatus, ServiceStatusProcess, StartServiceW,
        from_wide_ptr, to_wide,
    };

    pub async fn restart_service(
        state_dir: &Path,
        def: ServiceDefinition,
        cancel: &CancellationToken,
    ) -> Result<Vec<CleanupItemResult>> {
        let scm_raw = unsafe { OpenSCManagerW(core::ptr::null(), core::ptr::null(), SC_MANAGER_CONNECT) };
        let Some(scm) = OwnedServiceHandle::from_raw(scm_raw) else {
            return Ok(vec![CleanupItemResult {
                target: def.display_name.to_string(),
                succeeded: false,
                message: format!("无法连接服务控制管理器（Win32 {}）。", unsafe { GetLastError() }),
            }]);
        };
        let svc_w = to_wide(def.service_name);
        let svc_raw = unsafe {
            OpenServiceW(
                scm.raw(),
                svc_w.as_ptr(),
                SERVICE_QUERY_STATUS | SERVICE_ENUMERATE_DEPENDENTS | SERVICE_START | SERVICE_STOP,
            )
        };
        let Some(svc) = OwnedServiceHandle::from_raw(svc_raw) else {
            return Ok(vec![CleanupItemResult {
                target: def.display_name.to_string(),
                succeeded: false,
                message: format!("无法打开服务（Win32 {}）。", unsafe { GetLastError() }),
            }]);
        };
        let initial = query_status(svc.raw())?;
        if initial.dw_current_state == SERVICE_STOPPED {
            return Ok(vec![CleanupItemResult {
                target: def.display_name.to_string(),
                succeeded: false,
                message: "服务原本处于停止状态；已拒绝改变其状态。".to_string(),
            }]);
        }
        if initial.dw_current_state != SERVICE_RUNNING {
            return Ok(vec![CleanupItemResult {
                target: def.display_name.to_string(),
                succeeded: false,
                message: format!(
                    "服务当前状态为 {}；仅允许重启稳定运行中的服务。",
                    state_name(initial.dw_current_state)
                ),
            }]);
        }

        let dependents = if def.service_name == "TermService" {
            enum_active_dependents(svc.raw())?
        } else {
            Vec::new()
        };

        // Record reversible service-state rollback entry before stopping anything.
        let mut rb_items = vec![ServiceRollbackItem {
            service_name: def.service_name.to_string(),
            display_name: def.display_name.to_string(),
            previous_running: true,
        }];
        for (sn, dn) in &dependents {
            rb_items.push(ServiceRollbackItem {
                service_name: sn.clone(),
                display_name: dn.clone(),
                previous_running: true,
            });
        }
        let _ = record_service_state_rollback(
            state_dir,
            format!("重启前状态快照：{} ({})", def.display_name, def.service_name),
            rb_items,
        );

        let scm_addr = scm.raw() as usize;
        let svc_addr = svc.raw() as usize;
        let restart_res: Result<()> = async {
            for (dep_name, dep_disp) in &dependents {
                stop_named_service(scm_addr, dep_name, dep_disp, cancel).await?;
            }
            stop_service(svc_addr, def.display_name, cancel).await?;
            start_service(svc_addr, def.display_name, cancel).await?;
            for (dep_name, dep_disp) in dependents.iter().rev() {
                start_named_service(scm_addr, dep_name, dep_disp, cancel).await?;
            }
            Ok(())
        }
        .await;

        match restart_res {
            Ok(()) => Ok(vec![CleanupItemResult {
                target: def.display_name.to_string(),
                succeeded: true,
                message: if dependents.is_empty() {
                    "服务已重新启动并确认处于运行状态。".to_string()
                } else {
                    format!(
                        "服务已重新启动并确认处于运行状态；同时恢复 {} 个依赖服务。",
                        dependents.len()
                    )
                },
            }]),
            Err(err) => {
                let rec_main = ensure_running(svc_addr).await;
                let mut rec_deps = true;
                for (dep_name, _) in dependents.iter().rev() {
                    rec_deps &= ensure_named_running(scm_addr, dep_name).await;
                }
                let tail = if rec_main && rec_deps {
                    "已恢复目标服务和依赖服务到运行状态。"
                } else {
                    "恢复运行失败，请立即在服务管理器或回滚列表检查目标服务及其依赖服务。"
                };
                Ok(vec![CleanupItemResult {
                    target: def.display_name.to_string(),
                    succeeded: false,
                    message: format!("服务重启失败：{err} {tail}"),
                }])
            }
        }
    }

    pub async fn restore_services(
        services: &[ServiceRollbackItem],
        cancel: &CancellationToken,
    ) -> Result<Vec<(String, bool, String)>> {
        let scm_raw = unsafe { OpenSCManagerW(core::ptr::null(), core::ptr::null(), SC_MANAGER_CONNECT) };
        let Some(scm) = OwnedServiceHandle::from_raw(scm_raw) else {
            anyhow::bail!("无法连接服务控制管理器（Win32 {}）。", unsafe { GetLastError() });
        };
        let scm_addr = scm.raw() as usize;
        let mut results = Vec::new();
        for item in services {
            if !item.previous_running {
                continue;
            }
            match start_named_service(scm_addr, &item.service_name, &item.display_name, cancel).await {
                Ok(()) => results.push((item.service_name.clone(), true, "Running".to_string())),
                Err(err) => results.push((item.service_name.clone(), false, err.to_string())),
            }
        }
        Ok(results)
    }

    fn enum_active_dependents(svc: Handle) -> Result<Vec<(String, String)>> {
        let mut needed: u32 = 0;
        let mut count: u32 = 0;
        let ok = unsafe {
            EnumDependentServicesW(
                svc,
                SERVICE_ACTIVE,
                core::ptr::null_mut(),
                0,
                &mut needed,
                &mut count,
            )
        };
        if ok != 0 {
            return Ok(Vec::new());
        }
        let err = unsafe { GetLastError() };
        if (err != ERROR_MORE_DATA && err != ERROR_INSUFFICIENT_BUFFER) || needed == 0 {
            if err == 0 {
                return Ok(Vec::new());
            }
            anyhow::bail!("枚举服务依赖项失败（Win32 {err}）。");
        }
        let mut buf = vec![0u8; needed as usize];
        let ok2 = unsafe {
            EnumDependentServicesW(
                svc,
                SERVICE_ACTIVE,
                buf.as_mut_ptr(),
                needed,
                &mut needed,
                &mut count,
            )
        };
        if ok2 == 0 {
            anyhow::bail!("枚举服务依赖项失败（Win32 {}）。", unsafe { GetLastError() });
        }
        let mut deps = Vec::new();
        let entry_size = core::mem::size_of::<EnumServiceStatusW>();
        for i in 0..count as usize {
            let off = i * entry_size;
            if off + entry_size > buf.len() {
                break;
            }
            let item = unsafe {
                core::ptr::read_unaligned(buf.as_ptr().add(off).cast::<EnumServiceStatusW>())
            };
            if item.service_status.dw_current_state == SERVICE_RUNNING {
                let sname = unsafe { from_wide_ptr(item.lp_service_name) };
                let dname = unsafe { from_wide_ptr(item.lp_display_name) };
                if !sname.trim().is_empty() {
                    deps.push((sname.clone(), if dname.trim().is_empty() { sname } else { dname }));
                }
            }
        }
        Ok(deps)
    }

    async fn stop_named_service(
        scm_addr: usize,
        name: &str,
        disp: &str,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let w = to_wide(name);
        let raw = unsafe {
            OpenServiceW(
                scm_addr as Handle,
                w.as_ptr(),
                SERVICE_QUERY_STATUS | SERVICE_START | SERVICE_STOP,
            )
        };
        let Some(h) = OwnedServiceHandle::from_raw(raw) else {
            anyhow::bail!("无法打开依赖服务 {disp}（Win32 {}）。", unsafe { GetLastError() });
        };
        stop_service(h.raw() as usize, disp, cancel).await
    }

    async fn start_named_service(
        scm_addr: usize,
        name: &str,
        disp: &str,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let w = to_wide(name);
        let raw = unsafe {
            OpenServiceW(
                scm_addr as Handle,
                w.as_ptr(),
                SERVICE_QUERY_STATUS | SERVICE_START | SERVICE_STOP,
            )
        };
        let Some(h) = OwnedServiceHandle::from_raw(raw) else {
            anyhow::bail!("无法打开服务 {disp}（Win32 {}）。", unsafe { GetLastError() });
        };
        start_service(h.raw() as usize, disp, cancel).await
    }

    async fn stop_service(svc_addr: usize, disp: &str, cancel: &CancellationToken) -> Result<()> {
        let st = query_status(svc_addr as Handle)?;
        if st.dw_current_state == SERVICE_STOPPED {
            return Ok(());
        }
        if st.dw_current_state != SERVICE_RUNNING {
            anyhow::bail!("服务 {disp} 当前状态为 {}，无法停止。", state_name(st.dw_current_state));
        }
        let mut out_status = ServiceStatus::default();
        if unsafe { ControlService(svc_addr as Handle, SERVICE_CONTROL_STOP, &mut out_status) } == 0 {
            anyhow::bail!("停止服务 {disp} 失败（Win32 {}）。", unsafe { GetLastError() });
        }
        wait_state(svc_addr, SERVICE_STOPPED, Duration::from_secs(30), cancel).await.map(|_| ())
    }

    async fn start_service(svc_addr: usize, disp: &str, cancel: &CancellationToken) -> Result<()> {
        let ok = unsafe { StartServiceW(svc_addr as Handle, 0, core::ptr::null()) };
        if ok == 0 {
            let err = unsafe { GetLastError() };
            if err != ERROR_SERVICE_ALREADY_RUNNING {
                anyhow::bail!("启动服务 {disp} 失败（Win32 {err}）。");
            }
        }
        wait_state(svc_addr, SERVICE_RUNNING, Duration::from_secs(30), cancel).await.map(|_| ())
    }

    async fn ensure_running(svc_addr: usize) -> bool {
        let Ok(mut st) = query_status(svc_addr as Handle) else {
            return false;
        };
        if st.dw_current_state == SERVICE_RUNNING {
            return true;
        }
        let none_cancel = CancellationToken::new();
        if st.dw_current_state == SERVICE_STOP_PENDING {
            let Ok(next) = wait_state(svc_addr, SERVICE_STOPPED, Duration::from_secs(30), &none_cancel).await else {
                return false;
            };
            st = next;
        }
        if st.dw_current_state == SERVICE_STOPPED {
            let ok = unsafe { StartServiceW(svc_addr as Handle, 0, core::ptr::null()) };
            if ok == 0 && unsafe { GetLastError() } != ERROR_SERVICE_ALREADY_RUNNING {
                return false;
            }
        } else if st.dw_current_state != SERVICE_START_PENDING {
            return false;
        }
        wait_state(svc_addr, SERVICE_RUNNING, Duration::from_secs(30), &none_cancel)
            .await
            .is_ok()
    }

    async fn ensure_named_running(scm_addr: usize, name: &str) -> bool {
        let w = to_wide(name);
        let raw = unsafe {
            OpenServiceW(
                scm_addr as Handle,
                w.as_ptr(),
                SERVICE_QUERY_STATUS | SERVICE_START | SERVICE_STOP,
            )
        };
        let Some(h) = OwnedServiceHandle::from_raw(raw) else {
            return false;
        };
        ensure_running(h.raw() as usize).await
    }

    fn query_status(svc: Handle) -> Result<ServiceStatusProcess> {
        let mut st = ServiceStatusProcess::default();
        let mut needed: u32 = 0;
        let ok = unsafe {
            QueryServiceStatusEx(
                svc,
                SC_STATUS_PROCESS_INFO,
                (&mut st as *mut ServiceStatusProcess).cast(),
                core::mem::size_of::<ServiceStatusProcess>() as u32,
                &mut needed,
            )
        };
        if ok == 0 {
            anyhow::bail!("查询服务状态失败（Win32 {}）。", unsafe { GetLastError() });
        }
        Ok(st)
    }

    async fn wait_state(
        svc_addr: usize,
        expected: u32,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<ServiceStatusProcess> {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            if cancel.is_cancelled() {
                anyhow::bail!("等待服务状态已取消。");
            }
            let st = query_status(svc_addr as Handle)?;
            if st.dw_current_state == expected {
                return Ok(st);
            }
            if std::time::Instant::now() >= deadline {
                anyhow::bail!(
                    "等待服务进入 {} 超时；当前状态为 {}。",
                    state_name(expected),
                    state_name(st.dw_current_state)
                );
            }
            let hint_ms = (st.dw_wait_hint / 10).clamp(100, 1_000);
            tokio::select! {
                _ = cancel.cancelled() => anyhow::bail!("等待服务状态已取消。"),
                _ = tokio::time::sleep(Duration::from_millis(u64::from(hint_ms))) => {}
            }
        }
    }

    fn state_name(state: u32) -> &'static str {
        match state {
            SERVICE_STOPPED => "Stopped",
            SERVICE_START_PENDING => "StartPending",
            SERVICE_STOP_PENDING => "StopPending",
            SERVICE_RUNNING => "Running",
            _ => "Unknown",
        }
    }
}
