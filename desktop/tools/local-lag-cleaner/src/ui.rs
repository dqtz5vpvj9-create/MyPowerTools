//! Native Chinese CPUI `=0.4.3` compact professional interface for Local Lag Cleaner.
//!
//! Renders no global navigation or page title, contains no hardcoded mock state, and runs only
//! ordinary user-level diagnostics: emits a single read-only `report.last` query on initial `{}`
//! and, if no saved report exists on first visit, triggers one user-level `scan.quick` pass
//! (never elevated file-handle scans and never automatic cleanup).

use cpui::{Align, IconName, TableColumn, Tone, Ui};
use serde_json::{Value, json};

use crate::models::{
    AuditEntry, CleanupExecutionResult, CleanupPlan, LagDiagnosticSnapshot, LagFinding,
    LagSeverity, MeasurementStatus, RollbackKind, RollbackRecord, format_bytes, format_f64_1,
    format_u64_commas,
};
use crate::time_util::{format_utc_display, parse_rfc3339_to_ticks};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Tab {
    #[default]
    Overview,
    Details,
    Actions,
}

const TABS: [(Tab, &str); 3] = [
    (Tab::Overview, "诊断总览"),
    (Tab::Details, "详细数据"),
    (Tab::Actions, "处置与审计"),
];

const FIRST_RUN_STEPS: [(&str, &str); 3] = [
    (
        "1. 自动检查常用指标",
        "只读采样 CPU、内存、磁盘响应、卡住窗口与后台进程，无需弹窗授权。",
    ),
    (
        "2. 先看懂卡顿来源",
        "优先展示健康分、主要问题和排查建议，数据仅保存在本机。",
    ),
    (
        "3. 预览确认后再处理",
        "清理旧会话或退出高占用程序前会先列出目标清单与影响，确认后才会执行。",
    ),
];

const FIRST_RUN_TIPS: [&str; 4] = [
    "切换窗口发卡：先查看整机 CPU 与「关键进程」，留意持续占满资源的程序。",
    "打开文件或软件变慢：重点检查磁盘响应延迟、系统盘剩余空间与内存换页压力。",
    "长时间未关机后变慢：若内核内存池或系统句柄数持续偏高，保存工作后重启更有效。",
    "安全原则：本工具不会强行清空系统缓存，也不会在未预览确认时关闭你的程序。",
];

pub struct Page {
    tab: Tab,
    initialized: bool,
    auto_quick_scan_emitted: bool,
    pending_auto_quick_scan: bool,
    last_snapshot: Option<Value>,
    report: Option<LagDiagnosticSnapshot>,
    report_path: String,
    pending_plan: Option<CleanupPlan>,
    last_execution: Option<CleanupExecutionResult>,
    audit_entries: Vec<AuditEntry>,
    rollback_entries: Vec<RollbackRecord>,
    last_notice: String,
    // Confirmation form state (user approval preview before any cleanup/change).
    token_input: String,
    allow_service_restart: bool,
    allow_disconnect: bool,
    confirmed_service_rollback_id: Option<String>,
    filter_text: String,
    last_error: Option<String>,
    busy: bool,
    last_command: Option<String>,
}

impl Default for Page {
    fn default() -> Self {
        Self {
            tab: Tab::Overview,
            initialized: false,
            auto_quick_scan_emitted: false,
            pending_auto_quick_scan: false,
            last_snapshot: None,
            report: None,
            report_path: String::new(),
            pending_plan: None,
            last_execution: None,
            audit_entries: Vec::new(),
            rollback_entries: Vec::new(),
            last_notice: String::new(),
            token_input: String::new(),
            allow_service_restart: false,
            allow_disconnect: false,
            confirmed_service_rollback_id: None,
            filter_text: String::new(),
            last_error: None,
            busy: false,
            last_command: None,
        }
    }
}

impl Page {
    /// Renders the compact diagnostic/remediation workspace and optionally emits `(command, args)`.
    pub fn show(&mut self, ui: &mut Ui<'_>, snapshot: &Value) -> Option<(String, Value)> {
        let mut emit: Option<(String, Value)> = None;

        // Ingest snapshot only when it actually changed (zero per-frame allocations when idle).
        if self.last_snapshot.as_ref() != Some(snapshot) {
            self.ingest_snapshot(snapshot);
            self.last_snapshot = Some(snapshot.clone());
        }

        // First call with `{}`: issue one safe read-only report query (never elevated scans).
        let is_empty_initial = snapshot.as_object().is_some_and(|m| m.is_empty());
        if !self.initialized && is_empty_initial && !self.busy {
            self.initialized = true;
            return Some(("local-lag-cleaner.report.last".to_string(), json!({})));
        }
        self.initialized = true;

        // First visit with no saved report: automatically run one ordinary user-level quick scan.
        if self.pending_auto_quick_scan && !self.busy && self.report.is_none() {
            self.pending_auto_quick_scan = false;
            self.auto_quick_scan_emitted = true;
            emit = Some(("local-lag-cleaner.scan.quick".to_string(), json!({})));
        }

        let busy = self.busy;
        ui.column().w_fill().h_fill().gap(8).children(|ui| {
            // Compact action toolbar (no global page title/nav, no admin/UAC actions).
            ui.flow().w_fill().gap(6).items_center().children(|ui| {
                let (sev_label, sev_tone) = match self.report.as_ref().map(|r| r.overall_severity())
                {
                    Some(sev) => severity_badge(sev),
                    None => ("待检测", Tone::Neutral),
                };
                ui.badge(sev_label).tone(sev_tone);

                if ui
                    .button("刷新报告")
                    .outline()
                    .small()
                    .icon(IconName::Refresh)
                    .disabled(busy)
                    .clicked()
                {
                    emit = Some(("local-lag-cleaner.report.last".to_string(), json!({})));
                }
                if ui
                    .button("5 秒快速扫描")
                    .primary()
                    .small()
                    .disabled(busy)
                    .clicked()
                {
                    emit = Some(("local-lag-cleaner.scan.quick".to_string(), json!({})));
                }
                if ui
                    .button("15 秒深度扫描")
                    .outline()
                    .small()
                    .disabled(busy)
                    .clicked()
                {
                    emit = Some(("local-lag-cleaner.scan.deep".to_string(), json!({})));
                }
                if ui
                    .button("查看待确认计划")
                    .outline()
                    .small()
                    .disabled(busy)
                    .clicked()
                {
                    self.tab = Tab::Actions;
                    emit = Some(("local-lag-cleaner.cleanup.pending".to_string(), json!({})));
                }
                if let Some(plan) = &self.pending_plan {
                    ui.badge(format!("待确认：{}", plan.action.label_zh())).warning();
                }
            });

            if busy {
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    ui.progress(None::<f64>);
                    let cmd_label = self
                        .last_command
                        .as_deref()
                        .map(command_label_zh)
                        .unwrap_or("诊断任务");
                    ui.text(format!("正在执行：{cmd_label}…")).text_sm().muted();
                });
            }

            if let Some(err) = &self.last_error
                && !err.trim().is_empty()
            {
                let (friendly, is_soft) = friendly_error_text(err);
                if is_soft {
                    ui.alert(friendly).title("操作提示").warning();
                } else {
                    ui.alert(friendly).title("执行未完成").danger();
                }
            } else if !self.last_notice.is_empty() {
                ui.alert(self.last_notice.as_str()).tone(Tone::Accent);
            }

            ui.tabs(&mut self.tab, &TABS).line();

            ui.scroll().w_fill().h_fill().gap(8).children(|ui| match self.tab {
                Tab::Overview => {
                    if let Some(cmd) = self.render_overview(ui) {
                        emit = Some(cmd);
                    }
                }
                Tab::Details => self.render_details(ui),
                Tab::Actions => {
                    if let Some(cmd) = self.render_actions(ui, busy) {
                        emit = Some(cmd);
                    }
                }
            });
        });

        emit
    }

    fn ingest_snapshot(&mut self, snapshot: &Value) {
        self.busy = snapshot
            .get("_busy")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        self.last_error = snapshot
            .get("_error")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(ToString::to_string);
        self.last_command = snapshot
            .get("_command")
            .and_then(Value::as_str)
            .map(ToString::to_string);

        if self.last_error.is_some() {
            return;
        }
        let Some(cmd) = self.last_command.as_deref() else {
            return;
        };

        match cmd {
            "local-lag-cleaner.report.last"
            | "local-lag-cleaner.scan.quick"
            | "local-lag-cleaner.scan.deep" => {
                if let Some(snap_val) = snapshot.get("snapshot")
                    && let Ok(parsed) =
                        serde_json::from_value::<LagDiagnosticSnapshot>(snap_val.clone())
                {
                    let count = parsed.findings.len();
                    let score = parsed.health_score();
                    self.report = Some(parsed);
                    self.pending_auto_quick_scan = false;
                    self.report_path = snapshot
                        .get("markdownReportPath")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    self.last_notice = format!("已更新诊断结果：健康分 {score}/100，发现 {count} 项。");
                } else if cmd == "local-lag-cleaner.report.last" {
                    if !self.auto_quick_scan_emitted && !self.busy && self.report.is_none() {
                        self.pending_auto_quick_scan = true;
                        self.last_notice =
                            "尚未发现历史报告，正在自动执行一次 5 秒快速扫描…".to_string();
                    } else if self.report.is_none() {
                        self.last_notice =
                            "暂未找到已保存报告，可点击「5 秒快速扫描」立即检测。".to_string();
                    }
                }
            }
            "local-lag-cleaner.plan.mcp"
            | "local-lag-cleaner.plan.weflow"
            | "local-lag-cleaner.plan.delivery-optimization"
            | "local-lag-cleaner.plan.nvidia-container"
            | "local-lag-cleaner.plan.windows-search"
            | "local-lag-cleaner.plan.remote-desktop" => {
                if let Ok(plan) = serde_json::from_value::<CleanupPlan>(strip_host_keys(snapshot)) {
                    self.last_notice = format!(
                        "已生成待确认计划（{}），请核对目标与影响后输入确认码再执行。",
                        plan.action.label_zh()
                    );
                    self.token_input.clear();
                    self.allow_service_restart = false;
                    self.allow_disconnect = false;
                    self.pending_plan = Some(plan);
                    self.tab = Tab::Actions;
                }
            }
            "local-lag-cleaner.cleanup.pending" => {
                let cleaned = strip_host_keys(snapshot);
                if cleaned.is_null() || cleaned.as_object().is_some_and(|m| m.is_empty()) {
                    self.pending_plan = None;
                } else if let Ok(plan) = serde_json::from_value::<CleanupPlan>(cleaned) {
                    self.pending_plan = Some(plan);
                }
            }
            "local-lag-cleaner.cleanup.apply" => {
                if let Ok(res) =
                    serde_json::from_value::<CleanupExecutionResult>(strip_host_keys(snapshot))
                {
                    self.last_notice = if res.succeeded {
                        format!("计划已执行完成：{}", res.verification_summary)
                    } else {
                        format!("计划未完全成功：{}", res.recovery_summary)
                    };
                    self.last_execution = Some(res);
                    self.pending_plan = None;
                    self.token_input.clear();
                    self.allow_service_restart = false;
                    self.allow_disconnect = false;
                    self.tab = Tab::Actions;
                }
            }
            "local-lag-cleaner.cleanup.cancel" => {
                let cancelled = snapshot
                    .get("cancelled")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if cancelled {
                    self.pending_plan = None;
                    self.token_input.clear();
                    self.allow_service_restart = false;
                    self.allow_disconnect = false;
                    let rb = snapshot
                        .get("rollbackId")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    self.last_notice = if rb.is_empty() {
                        "已取消待执行计划。".to_string()
                    } else {
                        format!("已取消待执行计划，可在下方回滚记录中恢复（{}）。", short_id(rb))
                    };
                }
            }
            "local-lag-cleaner.audit.list" => {
                if let Some(arr) = snapshot.get("entries")
                    && let Ok(entries) = serde_json::from_value::<Vec<AuditEntry>>(arr.clone())
                {
                    self.audit_entries = entries;
                }
            }
            "local-lag-cleaner.rollback.list" => {
                if let Some(arr) = snapshot.get("entries")
                    && let Ok(entries) = serde_json::from_value::<Vec<RollbackRecord>>(arr.clone())
                {
                    self.rollback_entries = entries;
                }
            }
            "local-lag-cleaner.rollback.apply" => {
                let msg = snapshot
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("已完成回滚操作。");
                self.confirmed_service_rollback_id = None;
                self.last_notice = msg.to_string();
            }
            _ => {}
        }
    }

    fn render_overview(&mut self, ui: &mut Ui<'_>) -> Option<(String, Value)> {
        let Some(snap) = self.report.as_ref() else {
            return render_first_run_guide(ui, self.busy);
        };
        let mut next_tab: Option<Tab> = None;

        // Present actionable diagnostic summary first for non-technical users.
        ui.card().p(10).gap(6).children(|ui| {
            ui.row().w_fill().gap(8).items_center().children(|ui| {
                ui.heading("本次诊断结论");
                let (sev_label, sev_tone) = severity_badge(snap.overall_severity());
                ui.badge(sev_label).tone(sev_tone);
                ui.badge(format!("健康分 {} / 100", snap.health_score()))
                    .tone(sev_tone);
                ui.spacer();
                if ui.button("查看详细数据").outline().small().clicked() {
                    next_tab = Some(Tab::Details);
                }
                if ui.button("预览安全清理").outline().small().clicked() {
                    next_tab = Some(Tab::Actions);
                }
            });
            if snap.findings.is_empty() {
                ui.text("当前各项常用指标运行平稳，暂未发现明显卡顿来源。")
                    .text_sm()
                    .muted();
            } else {
                for (idx, f) in snap.findings.iter().take(3).enumerate() {
                    let (title, _, recommendation) = sanitize_finding_copy(f);
                    let (label, tone) = severity_badge(f.severity);
                    ui.key(idx, |ui| {
                        ui.row().w_fill().gap(6).items_center().children(|ui| {
                            ui.badge(label).tone(tone);
                            ui.text(title).text_sm().font_semibold();
                            ui.text(recommendation).text_sm().muted().truncate().w_fill();
                        });
                    });
                }
            }
        });

        let cpu_text = match &snap.signals {
            Some(s) => format!(
                "{}% 平均 / {}% P95",
                format_f64_1(s.average_cpu_percent),
                format_f64_1(s.p95_cpu_percent)
            ),
            None => format!("{}%", format_f64_1(snap.total_cpu_percent)),
        };
        let sched_text = match &snap.signals {
            Some(s) => format!(
                "队列 {}｜DPC {}%",
                format_f64_1(s.peak_processor_queue_length),
                format_f64_1(s.peak_dpc_interrupt_percent)
            ),
            None => "暂未采样".to_string(),
        };
        let paging_text = match &snap.signals {
            Some(s) => format!("{} 页/秒峰值", format_f64_1(s.peak_pages_input_per_second)),
            None => "暂未采样".to_string(),
        };
        let disk_text = match &snap.signals {
            Some(s) => format!(
                "{} ms｜队列 {}",
                format_f64_1(s.peak_disk_latency_milliseconds),
                format_f64_1(s.peak_disk_queue_length)
            ),
            None => "暂未采样".to_string(),
        };
        let gpu_text = match &snap.gpu {
            Some(g) if g.status == MeasurementStatus::Available => format!(
                "{:.0}%｜{:.0} °C",
                g.utilization_percent, g.temperature_celsius
            ),
            _ => "暂未获取到".to_string(),
        };
        let idle_text = match &snap.system_context {
            Some(c) if c.is_user_idle => format!("静置 {:.0} 秒", c.user_idle_seconds),
            Some(c) => format!("活动 {:.0} 秒", c.user_idle_seconds),
            None => "暂未记录".to_string(),
        };
        let power_text = match &snap.system_context {
            Some(c) => format!("{}｜{}", c.power_source, c.active_power_plan),
            None => "暂未记录".to_string(),
        };

        let tiles = [
            ("综合健康分", format!("{} / 100", snap.health_score()), format!("{} 项发现", snap.findings.len())),
            ("整机 CPU", cpu_text, format!("{} 逻辑核", snap.logical_processor_count)),
            (
                "物理内存",
                format!("{}%", format_f64_1(snap.physical_used_percent)),
                format!("{} / {}", format_bytes(snap.physical_used_bytes), format_bytes(snap.physical_total_bytes)),
            ),
            ("调度与中断", sched_text, "同一采样窗口".to_string()),
            ("内存换页压力", paging_text, "每秒从磁盘读入页面峰值".to_string()),
            ("磁盘响应延迟", disk_text, "全盘汇总".to_string()),
            ("显卡与温度", gpu_text, snap.gpu.as_ref().map(|g| g.adapter.clone()).unwrap_or_default()),
            (
                "内核内存池",
                format_bytes(snap.kernel_total_bytes),
                format!("分页 {} / 非分页 {}", format_bytes(snap.kernel_paged_bytes), format_bytes(snap.kernel_non_paged_bytes)),
            ),
            (
                "系统句柄数",
                format_u64_commas(u64::from(snap.system_handle_count)),
                format!("全机 {}", format_u64_commas(u64::from(snap.total_handle_count))),
            ),
            (
                "进程 / 线程",
                format!(
                    "{} / {}",
                    format_u64_commas(u64::from(snap.process_count)),
                    format_u64_commas(u64::from(snap.thread_count))
                ),
                format!("压缩 {}", format_bytes(snap.memory_compression_bytes)),
            ),
            ("静置与电源", idle_text, power_text),
            (
                "旧会话候选 / 已运行",
                format!("{} 进程", snap.mcp_cleanup_candidate_count()),
                format!("连续运行 {} 天", format_f64_1(snap.uptime_days)),
            ),
        ];

        ui.grid(165).gap(6).children(|ui| {
            for (label, value, sub) in tiles {
                ui.card().p(10).gap(3).children(|ui| {
                    ui.text(label).text_sm().muted();
                    ui.text(value).font_semibold().truncate();
                    if !sub.is_empty() {
                        ui.text(sub).text_sm().muted().truncate();
                    }
                });
            }
        });

        if let Some(trend) = &snap.trend {
            ui.card().p(10).gap(4).children(|ui| {
                ui.row().gap(6).items_center().children(|ui| {
                    ui.text("同次开机趋势").font_semibold();
                    ui.badge(if trend.available { "有效" } else { "样本不足" })
                        .tone(if trend.available { Tone::Accent } else { Tone::Neutral });
                });
                ui.text(trend.summary.as_str()).text_sm().muted();
            });
        }

        let domains = snap.domain_health();
        ui.card().p(10).gap(6).children(|ui| {
            ui.heading("八个诊断域");
            let cols = [
                TableColumn::new("领域").w(120),
                TableColumn::new("状态").w(60),
                TableColumn::new("发现").w(50).align(Align::End),
                TableColumn::new("扣分").w(50).align(Align::End),
                TableColumn::new("摘要").w_fill(),
            ];
            ui.table(&cols, domains.len())
                .row_height(24)
                .h(220)
                .show(|row, idx| {
                    let d = &domains[idx];
                    row.text(d.domain.label_zh()).truncate();
                    row.cell(|ui| {
                        let tone = match d.severity {
                            LagSeverity::Critical => Tone::Danger,
                            LagSeverity::Warning => Tone::Warning,
                            LagSeverity::Info => Tone::Success,
                        };
                        ui.badge(d.severity.label_zh()).tone(tone);
                    });
                    row.text(d.finding_count).muted();
                    row.text(d.score).muted();
                    let summary = if contains_permission_jargon(&d.summary) {
                        "部分底层明细受系统保护，可结合常用指标排查"
                    } else {
                        d.summary.as_str()
                    };
                    row.text(summary).text_sm().muted().truncate();
                });
        });

        if !snap.recommendations.is_empty() {
            ui.card().p(10).gap(4).children(|ui| {
                ui.heading("处理顺序");
                for (i, rec) in snap.recommendations.iter().enumerate() {
                    let text = if contains_permission_jargon(rec) {
                        "日常排查可先处理上方高占用进程或观察磁盘响应；受系统保护项无需额外授权。"
                    } else {
                        rec.as_str()
                    };
                    ui.text(format!("{}. {text}", i + 1)).text_sm();
                }
            });
        }

        let captured = parse_rfc3339_to_ticks(&snap.captured_at_utc)
            .map(format_utc_display)
            .unwrap_or_else(|| snap.captured_at_utc.clone());
        ui.row().w_fill().gap(8).children(|ui| {
            ui.text(format!("采样时间：{captured}（{} 秒）", format_f64_1(snap.sample_seconds)))
                .text_sm()
                .muted();
            if !self.report_path.is_empty() {
                ui.text(format!("报告：{}", self.report_path))
                    .text_sm()
                    .muted()
                    .truncate()
                    .w_fill();
            }
        });

        if let Some(tab) = next_tab {
            self.tab = tab;
        }
        None
    }

    fn render_details(&mut self, ui: &mut Ui<'_>) {
        let Some(snap) = &self.report else {
            ui.empty("无详细诊断数据")
                .icon(IconName::Info)
                .description("请先完成一次扫描或刷新已保存报告。");
            return;
        };

        ui.row().w_fill().gap(6).items_center().children(|ui| {
            ui.text_input(&mut self.filter_text)
                .placeholder("按进程名、问题标题或关键词筛选")
                .small()
                .w(240);
            if !self.filter_text.is_empty() && ui.button("清除").ghost().small().clicked() {
                self.filter_text.clear();
            }
        });
        let q = self.filter_text.trim().to_ascii_lowercase();

        // Findings & causal chains
        ui.card().p(10).gap(6).children(|ui| {
            ui.heading("诊断发现与因果链");
            let filtered: Vec<_> = snap
                .findings
                .iter()
                .filter(|f| {
                    let (title, evidence, _) = sanitize_finding_copy(f);
                    q.is_empty()
                        || title.to_ascii_lowercase().contains(&q)
                        || evidence.to_ascii_lowercase().contains(&q)
                        || f.code.to_ascii_lowercase().contains(&q)
                })
                .collect();
            if filtered.is_empty() {
                ui.text("当前筛选下没有发现项。").text_sm().muted();
            } else {
                for (idx, f) in filtered.iter().enumerate() {
                    let (title, evidence, recommendation) = sanitize_finding_copy(f);
                    ui.key(idx, |ui| {
                        let tone = match f.severity {
                            LagSeverity::Critical => Tone::Danger,
                            LagSeverity::Warning => Tone::Warning,
                            LagSeverity::Info => Tone::Success,
                        };
                        ui.card().p(8).gap(4).children(|ui| {
                            ui.flow().w_fill().gap(6).items_center().children(|ui| {
                                ui.badge(f.severity.label_zh()).tone(tone);
                                ui.text(title).font_semibold();
                                ui.badge(f.domain.label_zh());
                                ui.text(format!(
                                    "可信度 {}｜风险 {}",
                                    f.confidence.label_zh(),
                                    f.remediation_risk.label_zh()
                                ))
                                .text_sm()
                                .muted();
                            });
                            ui.text(evidence).text_sm().muted();
                            if !f.causal_chain.is_empty() {
                                ui.text(format!("因果链：{}", f.causal_chain))
                                    .text_sm()
                                    .muted();
                            }
                            ui.text(format!("处理方法：{recommendation}")).text_sm();
                        });
                    });
                }
            }
        });

        // Process breakdown
        if !snap.process_breakdown.is_empty() {
            let rows: Vec<_> = snap
                .process_breakdown
                .iter()
                .filter(|r| {
                    q.is_empty()
                        || r.name.to_ascii_lowercase().contains(&q)
                        || r.known_role.to_ascii_lowercase().contains(&q)
                })
                .take(32)
                .collect();
            ui.card().p(10).gap(6).children(|ui| {
                ui.heading("后台进程拆分（breakdown）");
                let cols = [
                    TableColumn::new("进程组").w(140),
                    TableColumn::new("角色").w(130),
                    TableColumn::new("数量").w(50).align(Align::End),
                    TableColumn::new("线程").w(60).align(Align::End),
                    TableColumn::new("私有提交").w(85).align(Align::End),
                    TableColumn::new("CPU").w(60).align(Align::End),
                    TableColumn::new("句柄").w(70).align(Align::End),
                    TableColumn::new("示例 PID").w_fill(),
                ];
                ui.table(&cols, rows.len())
                    .row_height(24)
                    .h(200)
                    .show(|row, idx| {
                        let r = rows[idx];
                        row.text(r.name.as_str()).truncate();
                        row.text(if r.known_role.is_empty() { "—" } else { &r.known_role })
                            .muted()
                            .truncate();
                        row.text(r.process_count);
                        row.text(r.thread_count);
                        row.text(format_bytes(r.private_bytes));
                        row.text(format!("{}%", format_f64_1(r.cpu_percent_machine)));
                        row.text(r.handle_count);
                        let pids = r
                            .sample_process_ids
                            .iter()
                            .map(ToString::to_string)
                            .collect::<Vec<_>>()
                            .join(", ");
                        row.text(pids).muted().truncate();
                    });
            });
        }

        // Top processes
        if !snap.top_cpu_processes.is_empty() || !snap.top_memory_processes.is_empty() {
            let mut merged = Vec::new();
            for p in snap
                .top_cpu_processes
                .iter()
                .chain(snap.top_io_processes.iter())
                .chain(snap.top_memory_processes.iter())
            {
                if !merged.iter().any(|x: &&crate::models::ProcessSnapshot| x.process_id == p.process_id)
                    && (q.is_empty()
                        || p.name.to_ascii_lowercase().contains(&q)
                        || p.known_role.to_ascii_lowercase().contains(&q))
                {
                    merged.push(p);
                }
                if merged.len() >= 24 {
                    break;
                }
            }
            ui.card().p(10).gap(6).children(|ui| {
                ui.heading("关键进程（CPU / 内存 / I/O / 句柄）");
                let cols = [
                    TableColumn::new("进程").w(140),
                    TableColumn::new("PID").w(60).align(Align::End),
                    TableColumn::new("整机 CPU").w(70).align(Align::End),
                    TableColumn::new("私有提交").w(85).align(Align::End),
                    TableColumn::new("I/O/秒").w(85).align(Align::End),
                    TableColumn::new("句柄").w(70).align(Align::End),
                    TableColumn::new("线程").w_fill().align(Align::End),
                ];
                ui.table(&cols, merged.len())
                    .row_height(24)
                    .h(200)
                    .show(|row, idx| {
                        let p = merged[idx];
                        row.text(p.name.as_str()).truncate();
                        row.text(p.process_id).muted();
                        row.text(format!("{}%", format_f64_1(p.cpu_percent_machine)));
                        row.text(format_bytes(p.private_bytes));
                        let bps = (p.read_bytes_per_second + p.write_bytes_per_second).max(0.0) as u64;
                        row.text(format!("{}/s", format_bytes(bps)));
                        row.text(p.handle_count);
                        row.text(p.thread_count);
                    });
            });
        }

        // System handle types + File attribution
        if !snap.system_handle_types.is_empty() || snap.system_file_attribution.is_some() {
            ui.collapsible("System 句柄类型与 File 归因")
                .default_open(true)
                .children(|ui| {
                    if !snap.system_handle_types.is_empty() {
                        let cols = [
                            TableColumn::new("对象类型").w(140),
                            TableColumn::new("索引").w(60).align(Align::End),
                            TableColumn::new("PID 4").w(100).align(Align::End),
                            TableColumn::new("占比").w(75).align(Align::End),
                            TableColumn::new("全机").w_fill().align(Align::End),
                        ];
                        let rows = &snap.system_handle_types;
                        ui.table(&cols, rows.len().min(20))
                            .row_height(24)
                            .h(160)
                            .show(|row, idx| {
                                let t = &rows[idx];
                                row.text(t.type_name.as_str());
                                row.text(t.object_type_index).muted();
                                row.text(format_u64_commas(t.system_handle_count));
                                row.text(format!("{:.2}%", t.system_share_percent));
                                row.text(format_u64_commas(t.all_process_handle_count));
                            });
                    }
                    if let Some(attr) = &snap.system_file_attribution {
                        if attr.requires_administrator
                            || attr.requires_kernel_driver
                            || contains_permission_jargon(&attr.summary)
                        {
                            ui.text("部分底层文件句柄明细受系统保护，日常排查请优先参考上方进程占用、卡顿发现与磁盘延迟数据。")
                                .text_sm()
                                .muted();
                        } else {
                            ui.text(attr.summary.as_str()).text_sm().muted();
                        }
                    }
                    if !snap.system_file_path_groups.is_empty() {
                        let cols = [
                            TableColumn::new("路径组").w(220),
                            TableColumn::new("类型").w(75),
                            TableColumn::new("样本").w(60).align(Align::End),
                            TableColumn::new("占比").w(70).align(Align::End),
                            TableColumn::new("示例").w_fill(),
                        ];
                        let rows = &snap.system_file_path_groups;
                        ui.table(&cols, rows.len().min(16))
                            .row_height(24)
                            .h(140)
                            .show(|row, idx| {
                                let g = &rows[idx];
                                row.text(g.path_group.as_str()).truncate();
                                row.text(g.file_kind.as_str()).muted();
                                row.text(g.sample_count);
                                row.text(format!("{:.1}%", g.sample_share_percent));
                                row.text(g.examples.join("；")).muted().truncate();
                            });
                    }
                    if !snap.file_system_filters.is_empty() {
                        let cols = [
                            TableColumn::new("过滤服务").w(110),
                            TableColumn::new("状态").w(60),
                            TableColumn::new("判断").w(120),
                            TableColumn::new("Altitude").w(80),
                            TableColumn::new("证据").w_fill(),
                        ];
                        let rows = &snap.file_system_filters;
                        ui.table(&cols, rows.len().min(24))
                            .row_height(24)
                            .h(150)
                            .show(|row, idx| {
                                let fl = &rows[idx];
                                row.text(fl.service_name.as_str());
                                row.text(if fl.running { "运行" } else { "停止" }).muted();
                                row.text(fl.likelihood.as_str()).truncate();
                                row.text(fl.altitudes.as_str()).muted().truncate();
                                row.text(fl.evidence.as_str()).muted().truncate();
                            });
                    }
                    if !snap.file_system_filter_instances.is_empty() {
                        let cols = [
                            TableColumn::new("过滤器").w(110),
                            TableColumn::new("卷").w(180),
                            TableColumn::new("Altitude").w(80),
                            TableColumn::new("实例").w(150),
                            TableColumn::new("Frame").w(60),
                            TableColumn::new("状态").w_fill(),
                        ];
                        let rows = &snap.file_system_filter_instances;
                        ui.table(&cols, rows.len().min(64))
                            .row_height(24)
                            .h(140)
                            .show(|row, idx| {
                                let inst = &rows[idx];
                                row.text(inst.filter_name.as_str());
                                row.text(inst.volume_name.as_str()).truncate();
                                row.text(inst.altitude.as_str()).muted();
                                row.text(inst.instance_name.as_str()).truncate();
                                row.text(inst.frame.as_str()).muted();
                                row.text(inst.volume_status.as_str()).muted();
                            });
                    }
                });
        }

        // Pool tags & Drives & Probe coverage
        if !snap.pool_tags.is_empty() {
            ui.collapsible("内核池标签 (Pool Tags)").children(|ui| {
                let cols = [
                    TableColumn::new("标签").w(80),
                    TableColumn::new("分页池").w(95).align(Align::End),
                    TableColumn::new("非分页池").w(95).align(Align::End),
                    TableColumn::new("合计").w(95).align(Align::End),
                    TableColumn::new("未释放(分页/非分页)").w_fill().align(Align::End),
                ];
                let rows = &snap.pool_tags;
                ui.table(&cols, rows.len().min(16))
                    .row_height(24)
                    .h(150)
                    .show(|row, idx| {
                        let t = &rows[idx];
                        row.text(t.tag.as_str()).mono();
                        row.text(format_bytes(t.paged_bytes));
                        row.text(format_bytes(t.non_paged_bytes));
                        row.text(format_bytes(t.total_bytes));
                        row.text(format!(
                            "{} / {}",
                            format_u64_commas(u64::from(t.paged_outstanding_allocations)),
                            format_u64_commas(u64::from(t.non_paged_outstanding_allocations))
                        ))
                        .muted();
                    });
            });
        }

        if !snap.drives.is_empty() {
            ui.collapsible("磁盘空间").children(|ui| {
                let cols = [
                    TableColumn::new("卷").w(70),
                    TableColumn::new("可用").w(95).align(Align::End),
                    TableColumn::new("总量").w(95).align(Align::End),
                    TableColumn::new("可用比例").w(80).align(Align::End),
                    TableColumn::new("系统盘").w_fill(),
                ];
                let rows = &snap.drives;
                ui.table(&cols, rows.len())
                    .row_height(24)
                    .h(120)
                    .show(|row, idx| {
                        let d = &rows[idx];
                        row.text(d.name.as_str());
                        row.text(format_bytes(d.free_bytes));
                        row.text(format_bytes(d.total_bytes));
                        row.text(format!("{}%", format_f64_1(d.free_percent)));
                        row.text(if d.is_system_drive { "是" } else { "否" }).muted();
                    });
            });
        }

        ui.card().p(10).gap(6).children(|ui| {
            ui.heading("检测项目覆盖情况");
            let rows: Vec<_> = snap
                .coverage
                .iter()
                .filter(|c| {
                    q.is_empty()
                        || c.probe.to_ascii_lowercase().contains(&q)
                        || c.message.to_ascii_lowercase().contains(&q)
                })
                .collect();
            let cols = [
                TableColumn::new("检测项目").w(165),
                TableColumn::new("状态").w(76),
                TableColumn::new("说明").w_fill(),
            ];
            ui.table(&cols, rows.len())
                .row_height(24)
                .h(180)
                .show(|row, idx| {
                    let c = rows[idx];
                    row.text(c.probe.as_str()).mono().truncate();
                    row.cell(|ui| {
                        let (label, tone) = match c.status {
                            MeasurementStatus::Available => (c.status.label_zh(), Tone::Success),
                            MeasurementStatus::Partial => (c.status.label_zh(), Tone::Warning),
                            MeasurementStatus::Unavailable => ("暂未获取", Tone::Neutral),
                        };
                        ui.badge(label).tone(tone);
                    });
                    let msg = if contains_permission_jargon(&c.message) {
                        "该项受系统保护，不影响日常性能排查"
                    } else {
                        c.message.as_str()
                    };
                    row.text(msg).text_sm().muted().truncate();
                });
        });
    }

    fn render_actions(&mut self, ui: &mut Ui<'_>, busy: bool) -> Option<(String, Value)> {
        let mut emit: Option<(String, Value)> = None;

        // Step 1: Generate approval preview plan (never auto-executes).
        ui.card().p(10).gap(6).children(|ui| {
            ui.heading("生成处置预览（先预览、后确认）");
            ui.text("点击下方按钮仅执行快速检查并生成预览清单，不会直接关闭程序或改动系统。")
                .text_sm()
                .muted();
            ui.flow().w_fill().gap(6).children(|ui| {
                let user_actions = [
                    ("预览清理旧会话（MCP）", "local-lag-cleaner.plan.mcp"),
                    ("预览退出高占用 WeFlow", "local-lag-cleaner.plan.weflow"),
                ];
                for (label, cmd) in user_actions {
                    if ui.button(label).outline().small().disabled(busy).clicked() {
                        emit = Some((cmd.to_string(), json!({})));
                    }
                }
            });
            ui.collapsible("更多系统服务重启预览（按需使用）")
                .default_open(false)
                .children(|ui| {
                    ui.text("重启系统服务可能导致对应功能短暂中断；点击仅生成预览清单。")
                        .text_sm()
                        .muted();
                    ui.flow().w_fill().gap(6).children(|ui| {
                        let service_actions = [
                            (
                                "预览重启下载优化（Delivery Optimization）",
                                "local-lag-cleaner.plan.delivery-optimization",
                            ),
                            (
                                "预览重启显卡辅助（NVIDIA Container）",
                                "local-lag-cleaner.plan.nvidia-container",
                            ),
                            (
                                "预览重启文件搜索（Windows Search）",
                                "local-lag-cleaner.plan.windows-search",
                            ),
                            (
                                "预览重启远程桌面（会断开连接）",
                                "local-lag-cleaner.plan.remote-desktop",
                            ),
                        ];
                        for (label, cmd) in service_actions {
                            if ui.button(label).outline().small().disabled(busy).clicked() {
                                emit = Some((cmd.to_string(), json!({})));
                            }
                        }
                    });
                });
        });

        // Step 2: Explicit user approval preview & confirmation token entry.
        if let Some(plan) = self.pending_plan.clone() {
            ui.card().p(12).gap(6).children(|ui| {
                ui.row().w_fill().gap(6).items_center().children(|ui| {
                    ui.heading("待确认计划预览");
                    ui.badge(plan.action.label_zh()).warning();
                    ui.badge(format!("风险 {}", plan.risk.label_zh()))
                        .tone(if plan.risk == crate::models::RemediationRisk::High {
                            Tone::Danger
                        } else {
                            Tone::Warning
                        });
                    ui.badge(if plan.is_reversible { "可逆" } else { "不可逆" })
                        .tone(if plan.is_reversible {
                            Tone::Success
                        } else {
                            Tone::Neutral
                        });
                });

                ui.text(format!("计划 ID：{}", plan.plan_id)).text_sm().mono();
                ui.text(format!("确认令牌：{}", plan.confirmation_token))
                    .text_sm()
                    .mono()
                    .font_semibold();
                ui.text(format!("影响范围：{}", plan.scope)).text_sm();
                ui.text(format!("预期影响：{}", plan.impact)).text_sm().muted();
                ui.text(format!("过期时间：{}", plan.expires_at_utc))
                    .text_sm()
                    .muted();
                if !plan.preconditions.is_empty() {
                    let preconds: Vec<&str> = plan
                        .preconditions
                        .iter()
                        .map(|p| sanitize_precondition(p))
                        .collect();
                    ui.text(format!("前置条件：{}", preconds.join("；")))
                        .text_sm()
                        .muted();
                }
                ui.text(format!("验证计划：{}", plan.verification_plan))
                    .text_sm()
                    .muted();
                ui.text(format!("恢复方案：{}", plan.recovery_plan))
                    .text_sm()
                    .muted();

                if !plan.targets.is_empty() {
                    let cols = [
                        TableColumn::new("PID").w(70).align(Align::End),
                        TableColumn::new("进程名").w(160),
                        TableColumn::new("父 PID").w(70).align(Align::End),
                        TableColumn::new("直接匹配").w_fill(),
                    ];
                    let targets = &plan.targets;
                    ui.table(&cols, targets.len())
                        .row_height(24)
                        .h(120)
                        .show(|row, idx| {
                            let t = &targets[idx];
                            row.text(t.process_id);
                            row.text(t.process_name.as_str()).truncate();
                            row.text(t.parent_process_id).muted();
                            row.text(if t.is_mcp_direct_match { "是" } else { "关联子/桥接进程" })
                                .muted();
                        });
                }

                let requires_service_confirm =
                    plan.requires_administrator || plan.action.is_service_action();
                let may_disconnect =
                    plan.may_disconnect_session || plan.action.may_disconnect();
                if requires_service_confirm {
                    ui.alert("此操作会短暂重启对应系统服务。若当前账号无权完成，系统会安全取消并保持现状。")
                        .warning();
                    ui.checkbox(&mut self.allow_service_restart, "我已确认允许重启上述系统服务");
                }
                if may_disconnect {
                    ui.alert("警告：重启远程桌面服务会立即断开当前远程桌面连接。")
                        .danger();
                    ui.checkbox(&mut self.allow_disconnect, "我已确认允许断开当前远程会话");
                }

                let token_trimmed = self.token_input.trim().to_ascii_uppercase();
                let can_execute = cleanup_gate_ready(
                    &plan,
                    &self.token_input,
                    self.allow_service_restart,
                    self.allow_disconnect,
                );

                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    ui.text("输入 8 位确认码：").text_sm();
                    ui.text_input(&mut self.token_input)
                        .placeholder("如 A1B2C3D4")
                        .mono()
                        .small()
                        .w(140);
                    if ui
                        .button("执行已确认计划")
                        .danger()
                        .small()
                        .icon(IconName::Check)
                        .disabled(busy || !can_execute)
                        .clicked()
                    {
                        emit = Some((
                            "local-lag-cleaner.cleanup.apply".to_string(),
                            json!({
                                "planId": plan.plan_id,
                                "expectedAction": plan.action,
                                "confirmationToken": token_trimmed,
                                "allowServiceRestart": self.allow_service_restart,
                                "allowDisconnect": self.allow_disconnect,
                            }),
                        ));
                    }
                    if ui
                        .button("取消并保存回滚")
                        .outline()
                        .small()
                        .icon(IconName::Trash)
                        .disabled(busy)
                        .clicked()
                    {
                        emit = Some((
                            "local-lag-cleaner.cleanup.cancel".to_string(),
                            json!({ "planId": plan.plan_id }),
                        ));
                    }
                });
            });
        }

        // Step 3: Last execution result.
        if let Some(res) = &self.last_execution {
            ui.card().p(10).gap(6).children(|ui| {
                ui.row().gap(6).items_center().children(|ui| {
                    ui.heading("最近执行结果");
                    ui.badge(if res.succeeded { "成功" } else { "失败" })
                        .tone(if res.succeeded {
                            Tone::Success
                        } else {
                            Tone::Danger
                        });
                });
                ui.text(res.verification_summary.as_str()).text_sm();
                ui.text(res.recovery_summary.as_str()).text_sm().muted();
                if !res.items.is_empty() {
                    let cols = [
                        TableColumn::new("状态").w(60),
                        TableColumn::new("目标").w(180),
                        TableColumn::new("说明").w_fill(),
                    ];
                    let items = &res.items;
                    ui.table(&cols, items.len())
                        .row_height(24)
                        .h(120)
                        .show(|row, idx| {
                            let item = &items[idx];
                            row.cell(|ui| {
                                ui.badge(if item.succeeded { "成功" } else { "失败" }).tone(
                                    if item.succeeded {
                                        Tone::Success
                                    } else {
                                        Tone::Danger
                                    },
                                );
                            });
                            row.text(item.target.as_str()).truncate();
                            row.text(item.message.as_str()).muted().truncate();
                        });
                }
            });
        }

        // Step 4: Reversible rollback entries.
        ui.card().p(10).gap(6).children(|ui| {
            ui.row().w_fill().gap(8).items_center().children(|ui| {
                ui.heading("可逆回滚记录");
                ui.spacer();
                if ui
                    .button("刷新回滚")
                    .outline()
                    .small()
                    .icon(IconName::Refresh)
                    .disabled(busy)
                    .clicked()
                {
                    emit = Some(("local-lag-cleaner.rollback.list".to_string(), json!({})));
                }
            });
            if self.rollback_entries.is_empty() {
                ui.text("暂无回滚记录（取消或替换计划、重启服务前会自动保存）。")
                    .text_sm()
                    .muted();
            } else {
                for (idx, rec) in self.rollback_entries.iter().rev().take(12).enumerate() {
                    ui.key(idx, |ui| {
                        ui.row().w_fill().gap(8).items_center().children(|ui| {
                            ui.badge(rec.kind.label_zh()).tone(if rec.applied {
                                Tone::Neutral
                            } else {
                                Tone::Accent
                            });
                            ui.text(rec.description.as_str())
                                .text_sm()
                                .truncate()
                                .w_fill();
                            ui.text(short_id(&rec.rollback_id))
                                .text_sm()
                                .mono()
                                .muted();
                            if rec.reversible && !rec.applied {
                                let is_svc_rb = rec.kind == RollbackKind::ServiceState;
                                let mut confirmed = self
                                    .confirmed_service_rollback_id
                                    .as_deref()
                                    == Some(rec.rollback_id.as_str());
                                if is_svc_rb {
                                    ui.checkbox(&mut confirmed, "确认恢复服务");
                                    if confirmed {
                                        self.confirmed_service_rollback_id =
                                            Some(rec.rollback_id.clone());
                                    } else if self.confirmed_service_rollback_id.as_deref()
                                        == Some(rec.rollback_id.as_str())
                                    {
                                        self.confirmed_service_rollback_id = None;
                                    }
                                }
                                let can_apply = !is_svc_rb || confirmed;
                                if ui
                                    .button("回滚")
                                    .outline()
                                    .small()
                                    .disabled(busy || !can_apply)
                                    .clicked()
                                {
                                    emit = Some((
                                        "local-lag-cleaner.rollback.apply".to_string(),
                                        json!({
                                            "rollbackId": rec.rollback_id,
                                            "confirmed": can_apply,
                                        }),
                                    ));
                                }
                            } else if rec.applied {
                                ui.badge("已执行");
                            }
                        });
                    });
                }
            }
        });

        // Step 5: Audit trail.
        ui.card().p(10).gap(6).children(|ui| {
            ui.row().w_fill().gap(8).items_center().children(|ui| {
                ui.heading("审计日志");
                ui.spacer();
                if ui
                    .button("刷新审计")
                    .outline()
                    .small()
                    .icon(IconName::Refresh)
                    .disabled(busy)
                    .clicked()
                {
                    emit = Some(("local-lag-cleaner.audit.list".to_string(), json!({})));
                }
            });
            if self.audit_entries.is_empty() {
                ui.text("暂无审计记录。").text_sm().muted();
            } else {
                let cols = [
                    TableColumn::new("时间").w(150),
                    TableColumn::new("动作").w(140),
                    TableColumn::new("结果").w(90),
                    TableColumn::new("目标").w(160),
                    TableColumn::new("详情").w_fill(),
                ];
                let total = self.audit_entries.len();
                let show_count = total.min(64);
                ui.table(&cols, show_count)
                    .row_height(24)
                    .h(180)
                    .show(|row, idx| {
                        let e = &self.audit_entries[total - 1 - idx];
                        let ts = parse_rfc3339_to_ticks(&e.timestamp_utc)
                            .map(format_utc_display)
                            .unwrap_or_else(|| e.timestamp_utc.clone());
                        row.text(ts).muted().truncate();
                        row.text(e.action_id.as_str()).mono().truncate();
                        row.cell(|ui| {
                            ui.badge(e.result.as_str()).tone(if e.succeeded {
                                Tone::Success
                            } else {
                                Tone::Warning
                            });
                        });
                        row.text(e.target.as_str()).truncate();
                        row.text(e.detail.as_str()).muted().truncate();
                    });
            }
        });

        ui.separator();
        ui.text("说明：驱动更新、PoolTag 深度分析、分页文件调整与系统重启保留为独立维护步骤；本工具不会清空 standby list 或强制 trim working set。")
            .text_sm()
            .muted();

        emit
    }
}

fn render_first_run_guide(ui: &mut Ui<'_>, busy: bool) -> Option<(String, Value)> {
    let mut emit = None;
    ui.card().p(12).gap(8).children(|ui| {
        ui.flow().w_fill().gap(8).items_center().children(|ui| {
            ui.heading("欢迎使用本机卡顿专清");
            ui.badge("日常普通模式").tone(Tone::Success);
        });
        ui.text("无需额外授权或弹窗确认，直接读取 CPU、内存、磁盘响应、卡住窗口与后台进程等常用信息，帮你快速找出卡顿原因。")
            .text_sm()
            .muted();
        ui.flow().w_fill().gap(6).items_center().children(|ui| {
            if ui
                .button("立即 5 秒快速扫描")
                .primary()
                .small()
                .disabled(busy)
                .clicked()
            {
                emit = Some(("local-lag-cleaner.scan.quick".to_string(), json!({})));
            }
            if ui
                .button("15 秒深度扫描")
                .outline()
                .small()
                .disabled(busy)
                .clicked()
            {
                emit = Some(("local-lag-cleaner.scan.deep".to_string(), json!({})));
            }
            if ui
                .button("刷新报告")
                .outline()
                .small()
                .icon(IconName::Refresh)
                .disabled(busy)
                .clicked()
            {
                emit = Some(("local-lag-cleaner.report.last".to_string(), json!({})));
            }
        });
    });

    ui.grid(220).gap(6).children(|ui| {
        for (title, body) in FIRST_RUN_STEPS {
            ui.card().p(10).gap(4).children(|ui| {
                ui.text(title).font_semibold();
                ui.text(body).text_sm().muted();
            });
        }
    });

    ui.card().p(10).gap(4).children(|ui| {
        ui.heading("常见卡顿快速自查指南");
        for tip in FIRST_RUN_TIPS {
            ui.text(format!("• {tip}")).text_sm().muted();
        }
    });

    emit
}

fn severity_badge(severity: LagSeverity) -> (&'static str, Tone) {
    match severity {
        LagSeverity::Critical => ("严重", Tone::Danger),
        LagSeverity::Warning => ("需关注", Tone::Warning),
        LagSeverity::Info => ("正常", Tone::Success),
    }
}

fn command_label_zh(cmd: &str) -> &'static str {
    match cmd {
        "local-lag-cleaner.report.last" => "读取上次报告",
        "local-lag-cleaner.scan.quick" => "5 秒快速扫描",
        "local-lag-cleaner.scan.deep" => "15 秒深度扫描",
        "local-lag-cleaner.plan.mcp" => "生成旧会话清理预览",
        "local-lag-cleaner.plan.weflow" => "生成 WeFlow 退出预览",
        "local-lag-cleaner.plan.delivery-optimization" => "生成下载优化服务重启预览",
        "local-lag-cleaner.plan.nvidia-container" => "生成显卡辅助服务重启预览",
        "local-lag-cleaner.plan.windows-search" => "生成文件搜索服务重启预览",
        "local-lag-cleaner.plan.remote-desktop" => "生成远程桌面服务重启预览",
        "local-lag-cleaner.cleanup.pending" => "读取待确认计划",
        "local-lag-cleaner.cleanup.apply" => "执行已确认计划",
        "local-lag-cleaner.cleanup.cancel" => "取消待确认计划",
        "local-lag-cleaner.audit.list" => "读取操作记录",
        "local-lag-cleaner.rollback.list" => "读取回滚记录",
        "local-lag-cleaner.rollback.apply" => "执行回滚",
        _ => "诊断任务",
    }
}

fn contains_permission_jargon(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    text.contains("管理员")
        || text.contains("提权")
        || lower.contains("uac")
        || lower.contains("sedebug")
}

fn sanitize_finding_copy(f: &LagFinding) -> (&str, &str, &str) {
    let is_file_attr_notice = f.code == "system-file-path-attribution-permission"
        || (f.code == "system-file-path-attribution"
            && (contains_permission_jargon(&f.title)
                || contains_permission_jargon(&f.evidence)
                || contains_permission_jargon(&f.recommendation)));
    if is_file_attr_notice {
        return (
            "部分底层文件来源受系统保护",
            "系统限制了部分底层文件句柄明细的直接读取。",
            "日常排查不受影响，请优先查看上方高占用进程、磁盘延迟与卡顿发现。",
        );
    }
    (f.title.as_str(), f.evidence.as_str(), f.recommendation.as_str())
}

fn sanitize_precondition(text: &str) -> &str {
    if contains_permission_jargon(text) {
        "仅在当前系统允许的范围内执行（如受限会安全取消）"
    } else {
        text
    }
}

fn friendly_error_text(raw: &str) -> (String, bool) {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    if trimmed.contains("[diagnostic.baseline-required]") {
        return (
            "请先完成一次「5 秒快速扫描」，再查看或更新诊断结果。".to_string(),
            true,
        );
    }
    if trimmed.contains("[platform.unsupported]") {
        return (
            "当前系统不支持实时采样，你仍可查看已有报告和下方排查指南。".to_string(),
            true,
        );
    }
    if contains_permission_jargon(trimmed)
        || trimmed.contains("拒绝访问")
        || lower.contains("access is denied")
        || lower.contains("access denied")
        || lower.contains("permission")
    {
        return (
            "部分系统操作受当前账号范围限制，已安全跳过；日常卡顿排查不受影响，可继续查看结果或处理可清理项。"
                .to_string(),
            true,
        );
    }
    let without_code = if let Some(rest) = trimmed.strip_prefix('[')
        && let Some((_, after)) = rest.split_once("] ")
    {
        after.trim()
    } else {
        trimmed
    };
    let msg = if without_code.is_empty() {
        "本次操作暂未完成，请稍后重试。".to_string()
    } else {
        without_code.to_string()
    };
    (msg, false)
}

fn cleanup_gate_ready(
    plan: &CleanupPlan,
    token_input: &str,
    allow_service_restart: bool,
    allow_disconnect: bool,
) -> bool {
    let requires_service_confirm =
        plan.requires_administrator || plan.action.is_service_action();
    let may_disconnect = plan.may_disconnect_session || plan.action.may_disconnect();
    let token_trimmed = token_input.trim();
    let token_ok =
        token_trimmed.len() == 8 && token_trimmed.bytes().all(|b| b.is_ascii_hexdigit());
    let flags_ok = (!requires_service_confirm || allow_service_restart)
        && (!may_disconnect || allow_disconnect);
    token_ok && flags_ok
}

fn short_id(value: &str) -> String {
    value.chars().take(8).collect()
}

fn strip_host_keys(value: &Value) -> Value {
    let Some(obj) = value.as_object() else {
        return value.clone();
    };
    let mut cleaned = serde_json::Map::new();
    for (k, v) in obj {
        if !k.starts_with('_') {
            cleaned.insert(k.clone(), v.clone());
        }
    }
    Value::Object(cleaned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_ingests_report_pending_plan_error_and_busy_without_mock_state() {
        let mut page = Page::default();
        assert!(page.report.is_none());
        assert!(page.pending_plan.is_none());
        assert!(page.audit_entries.is_empty());
        assert!(page.rollback_entries.is_empty());

        page.ingest_snapshot(&json!({
            "_command": "local-lag-cleaner.report.last",
            "_route": "overview",
            "_busy": false,
            "markdownReportPath": "C:\\tmp\\latest.md",
            "snapshot": {
                "capturedAtUtc": "2026-07-28T00:00:00.0000000Z",
                "sampleSeconds": 5.0,
                "logicalProcessorCount": 8,
                "processCount": 123
            }
        }));
        assert_eq!(page.report.as_ref().unwrap().process_count, 123);
        assert_eq!(page.report_path, "C:\\tmp\\latest.md");
        assert!(page.last_error.is_none());

        page.ingest_snapshot(&json!({
            "_command": "local-lag-cleaner.scan.quick",
            "_busy": true,
            "_error": "scan failed"
        }));
        assert!(page.busy);
        assert_eq!(page.last_error.as_deref(), Some("scan failed"));
        // Previous report stays visible across unrelated errors.
        assert_eq!(page.report.as_ref().unwrap().process_count, 123);

        page.ingest_snapshot(&json!({
            "_command": "local-lag-cleaner.plan.delivery-optimization",
            "_busy": false,
            "planId": "0123456789abcdef0123456789abcdef",
            "confirmationToken": "A1B2C3D4",
            "action": "delivery-optimization",
            "createdAtUtc": "2026-07-28T00:00:00.0000000Z",
            "expiresAtUtc": "2026-07-28T00:10:00.0000000Z",
            "targets": [],
            "scope": "Delivery Optimization",
            "impact": "短暂中断",
            "requiresAdministrator": true,
            "mayDisconnectSession": false
        }));
        assert!(page.pending_plan.is_some());
        assert_eq!(page.tab, Tab::Actions);

        page.ingest_snapshot(&json!({
            "_command": "local-lag-cleaner.cleanup.pending",
            "_busy": false
        }));
        assert!(page.pending_plan.is_none());
    }

    struct OffscreenHarness {
        page: Page,
        snapshot: Value,
        emitted: Vec<(String, Value)>,
    }

    impl cpui::App for OffscreenHarness {
        fn ui(&mut self, ui: &mut cpui::Ui<'_>) {
            if let Some(cmd) = self.page.show(ui, &self.snapshot) {
                self.emitted.push(cmd);
            }
        }
    }

    fn rich_offline_snapshot() -> Value {
        json!({
            "_command": "local-lag-cleaner.report.last",
            "_busy": false,
            "markdownReportPath": r"C:\Users\%USERNAME%\reports\latest.md",
            "snapshot": {
                "capturedAtUtc": "2026-07-28T00:00:00.0000000Z",
                "sampleSeconds": 5.0,
                "logicalProcessorCount": 8,
                "totalCpuPercent": 18.5,
                "physicalTotalBytes": 68_719_476_736u64,
                "physicalUsedBytes": 21_474_836_480u64,
                "physicalUsedPercent": 31.25,
                "commitTotalBytes": 25_769_803_776u64,
                "commitLimitBytes": 137_438_953_472u64,
                "commitUsedPercent": 18.75,
                "kernelPagedBytes": 268_435_456u64,
                "kernelNonPagedBytes": 134_217_728u64,
                "kernelTotalBytes": 402_653_184u64,
                "systemHandleCount": 120_000,
                "totalHandleCount": 240_000,
                "processCount": 210,
                "threadCount": 2_400,
                "uptimeDays": 2.5,
                "recommendations": ["保留报告并观察趋势。"],
                "signals": {
                    "averageCpuPercent": 18.5,
                    "peakCpuPercent": 42.0,
                    "p95CpuPercent": 35.0,
                    "peakProcessorQueueLength": 2.0,
                    "peakDpcInterruptPercent": 1.2,
                    "peakPagesInputPerSecond": 10.0,
                    "peakDiskLatencyMilliseconds": 4.2,
                    "peakDiskQueueLength": 1.0
                },
                "systemContext": {
                    "userIdleSeconds": 180.0,
                    "isUserIdle": true,
                    "activePowerPlan": "平衡",
                    "powerSource": "交流电",
                    "startupEntryCount": 6,
                    "pendingReboot": false,
                    "osDescription": "Windows"
                },
                "processBreakdown": [{
                    "name": "svchost",
                    "knownRole": "Delivery Optimization",
                    "processCount": 12,
                    "threadCount": 240,
                    "privateBytes": 536_870_912u64,
                    "workingSetBytes": 805_306_368u64,
                    "handleCount": 4_800,
                    "cpuPercentMachine": 2.5,
                    "sampleProcessIds": [120, 121]
                }],
                "systemHandleTypes": [{
                    "objectTypeIndex": 37,
                    "typeName": "File",
                    "systemHandleCount": 100_000,
                    "allProcessHandleCount": 150_000,
                    "systemSharePercent": 83.33
                }],
                "fileSystemFilters": [{
                    "serviceName": "wcifs",
                    "displayName": "Windows Container Isolation",
                    "loadOrderGroup": "FSFilter Virtualization",
                    "altitudes": "189900",
                    "driverPath": r"C:\Windows\System32\drivers\wcifs.sys",
                    "company": "Microsoft Corporation",
                    "version": "10.0",
                    "running": true,
                    "isMicrosoft": true,
                    "likelihood": "强相关候选",
                    "evidence": "WC* Pool Tag"
                }],
                "fileSystemFilterInstances": [{
                    "filterName": "wcifs",
                    "volumeName": r"C:\Users\%USERNAME%\数据卷",
                    "altitude": "189900",
                    "instanceName": "wcifs Instance",
                    "frame": "0",
                    "volumeStatus": "Attached"
                }],
                "drives": [{
                    "name": "C:\\",
                    "driveType": "Fixed",
                    "totalBytes": 512_000_000_000u64,
                    "freeBytes": 200_000_000_000u64,
                    "freePercent": 39.06,
                    "isSystemDrive": true
                }],
                "coverage": [{
                    "probe": "pdh",
                    "status": "available",
                    "message": "5/5 complete aligned samples."
                }]
            }
        })
    }

    #[test]
    fn offscreen_empty_initial_emits_single_report_last_and_settles_idle() {
        let mut target = cpui::Offscreen::new(1100.0, 760.0, 1.0).expect("offscreen target");
        let mut ctx = cpui::Context::new(cpui::Theme::dark());
        let mut app = OffscreenHarness {
            page: Page::default(),
            snapshot: json!({}),
            emitted: Vec::new(),
        };

        let first = ctx.frame(&mut target, &mut app);
        assert!(first.drawn);
        assert_eq!((target.snapshot().width, target.snapshot().height), (1100, 760));
        assert_eq!(target.snapshot().pixels.len(), 1100 * 760);
        assert_eq!(app.emitted.len(), 1);
        assert_eq!(app.emitted[0].0, "local-lag-cleaner.report.last");

        // Second frame with unchanged `{}` emits nothing and incurs zero redraw damage.
        let second = ctx.frame(&mut target, &mut app);
        assert_eq!(app.emitted.len(), 1);
        let third = ctx.frame(&mut target, &mut app);
        assert_eq!(app.emitted.len(), 1);
        assert_eq!(third.damaged, 0.0, "second={second:?} third={third:?}");
    }

    #[test]
    fn offscreen_renders_all_tabs_and_themes_without_panicking() {
        let mut target = cpui::Offscreen::new(1100.0, 760.0, 1.0).expect("offscreen target");
        let mut app = OffscreenHarness {
            page: Page::default(),
            snapshot: rich_offline_snapshot(),
            emitted: Vec::new(),
        };

        let mut dark_ctx = cpui::Context::new(cpui::Theme::dark());
        assert!(dark_ctx.frame(&mut target, &mut app).drawn);
        let overview_dark = target.snapshot().pixels.clone();
        assert_eq!(dark_ctx.frame(&mut target, &mut app).damaged, 0.0);

        // Light theme renders distinct pixels from dark theme.
        let mut light_ctx = cpui::Context::new(cpui::Theme::light());
        assert!(light_ctx.frame(&mut target, &mut app).drawn);
        let overview_light = target.snapshot().pixels.clone();
        assert_ne!(overview_dark, overview_light);

        // Details tab renders findings, breakdown, filters, filter instances, and drives.
        app.page.tab = Tab::Details;
        assert!(dark_ctx.frame(&mut target, &mut app).drawn);
        let details_dark = target.snapshot().pixels.clone();
        assert_ne!(overview_dark, details_dark);

        // Actions tab renders pending RemoteDesktop plan, ServiceState rollback guard, and audit.
        app.snapshot = json!({
            "_command": "local-lag-cleaner.plan.remote-desktop",
            "_busy": false,
            "planId": "0123456789abcdef0123456789abcdef",
            "confirmationToken": "A1B2C3D4",
            "action": "remote-desktop",
            "createdAtUtc": "2026-07-28T00:00:00.0000000Z",
            "expiresAtUtc": "2026-07-28T00:10:00.0000000Z",
            "targets": [],
            "scope": "Windows 服务 Remote Desktop Services (TermService)",
            "impact": "当前远程桌面连接会立即断开。",
            "requiresAdministrator": true,
            "mayDisconnectSession": true,
            "risk": "high",
            "isReversible": false
        });
        assert!(dark_ctx.frame(&mut target, &mut app).drawn);
        app.snapshot = json!({
            "_command": "local-lag-cleaner.rollback.list",
            "_busy": false,
            "entries": [{
                "rollbackId": "fedcba9876543210fedcba9876543210",
                "createdAtUtc": "2026-07-28T00:00:00.0000000Z",
                "kind": "service-state",
                "description": "重启前状态快照：Delivery Optimization (DoSvc)",
                "reversible": true,
                "applied": false,
                "appliedAtUtc": null,
                "savedPlan": null,
                "services": [{
                    "serviceName": "DoSvc",
                    "displayName": "Delivery Optimization",
                    "previousRunning": true
                }]
            }]
        });
        assert!(dark_ctx.frame(&mut target, &mut app).drawn);
        app.snapshot = json!({
            "_command": "local-lag-cleaner.audit.list",
            "_busy": false,
            "entries": [{
                "auditId": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "timestampUtc": "2026-07-28T00:00:00.0000000Z",
                "moduleId": "local-lag-cleaner",
                "actionId": "plan.create",
                "permissionLevel": "elevated",
                "target": "plan=01234567 action=remote-desktop",
                "reason": "created preview",
                "succeeded": true,
                "result": "created",
                "detail": "targets=0"
            }]
        });
        assert!(dark_ctx.frame(&mut target, &mut app).drawn);
        let actions_dark = target.snapshot().pixels.clone();
        assert_ne!(details_dark, actions_dark);
        assert!(app.emitted.is_empty(), "rendering offline snapshots must not auto-emit commands");
    }

    #[test]
    fn lag_first_run_uses_user_diagnostics() {
        let mut target = cpui::Offscreen::new(1100.0, 760.0, 1.0).expect("offscreen target");
        let mut ctx = cpui::Context::new(cpui::Theme::dark());
        let mut app = OffscreenHarness {
            page: Page::default(),
            snapshot: json!({}),
            emitted: Vec::new(),
        };

        // Frame 1: empty initial state queries saved report first (never elevated handles).
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.emitted.len(), 1);
        assert_eq!(app.emitted[0].0, "local-lag-cleaner.report.last");

        // Frame 2: empty report.last triggers one ordinary user-level quick scan and renders guide.
        app.snapshot = json!({
            "_command": "local-lag-cleaner.report.last",
            "_busy": false
        });
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let guide_pixels = target.snapshot().pixels.clone();
        assert_eq!(app.emitted.len(), 2);
        assert_eq!(app.emitted[1].0, "local-lag-cleaner.scan.quick");
        assert!(app.page.auto_quick_scan_emitted);
        assert!(!app.page.pending_auto_quick_scan);
        assert!(app.page.report.is_none());
        assert!(!contains_permission_jargon(&app.page.last_notice));

        // Frame 3: repeated empty report.last settles with no scan loop and zero redraw damage.
        let settled = ctx.frame(&mut target, &mut app);
        assert_eq!(app.emitted.len(), 2);
        assert_eq!(settled.damaged, 0.0);

        // Frame 4: quick scan result populates useful findings and renders distinct overview UI.
        app.snapshot = json!({
            "_command": "local-lag-cleaner.scan.quick",
            "_busy": false,
            "snapshot": {
                "capturedAtUtc": "2026-07-28T00:00:00.0000000Z",
                "sampleSeconds": 5.0,
                "logicalProcessorCount": 8,
                "totalCpuPercent": 64.0,
                "physicalTotalBytes": 17_179_869_184u64,
                "physicalUsedBytes": 12_884_901_888u64,
                "physicalUsedPercent": 75.0,
                "processCount": 180,
                "threadCount": 2_100,
                "findings": [
                    {
                        "severity": "warning",
                        "code": "cpu-high",
                        "title": "后台程序占用偏高",
                        "evidence": "某后台进程持续占用 CPU。",
                        "recommendation": "先查看关键进程，必要时在处置页生成预览。",
                        "domain": "cpu-scheduling",
                        "confidence": "high",
                        "score": 15,
                        "remediationRisk": "read-only"
                    },
                    {
                        "severity": "info",
                        "code": "system-file-path-attribution",
                        "title": "File 路径归因需要管理员权限",
                        "evidence": "需要 SeDebugPrivilege。",
                        "recommendation": "请以管理员权限启动宿主后重试。",
                        "domain": "kernel-drivers",
                        "confidence": "medium",
                        "score": 0,
                        "remediationRisk": "read-only"
                    }
                ],
                "systemFileAttribution": {
                    "totalFileHandles": 1000,
                    "requestedSamples": 0,
                    "attemptedSamples": 0,
                    "duplicatedSamples": 0,
                    "resolvedPathSamples": 0,
                    "requiresAdministrator": true,
                    "requiresKernelDriver": false,
                    "summary": "需要管理员权限读取 PID 4 File 路径。",
                    "nativeErrorCode": 5
                }
            }
        });
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let result_pixels = target.snapshot().pixels.clone();
        assert_ne!(guide_pixels, result_pixels);
        assert!(app.page.report.is_some());
        assert_eq!(app.emitted.len(), 2);
        assert!(
            app.emitted
                .iter()
                .all(|(cmd, _)| !cmd.contains("file-handles-elevated") && cmd != "local-lag-cleaner.cleanup.apply"),
            "unexpected emitted commands: {:?}",
            app.emitted
        );

        // Details tab renders sanitized attribution without admin/UAC jargon.
        app.page.tab = Tab::Details;
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let legacy_finding = &app.page.report.as_ref().unwrap().findings[1];
        let (title, evidence, rec) = sanitize_finding_copy(legacy_finding);
        assert!(!contains_permission_jargon(title));
        assert!(!contains_permission_jargon(evidence));
        assert!(!contains_permission_jargon(rec));
        assert!(!contains_permission_jargon(sanitize_precondition("具备管理员权限")));

        // Built-in first-run guide copy and friendly error fallback avoid jargon and dead-ends.
        for (heading, body) in FIRST_RUN_STEPS {
            assert!(!contains_permission_jargon(heading));
            assert!(!contains_permission_jargon(body));
            assert!(!heading.contains("未安装") && !body.contains("未安装"));
            assert!(!heading.contains("缺失") && !body.contains("缺失"));
        }
        for tip in FIRST_RUN_TIPS {
            assert!(!contains_permission_jargon(tip));
            assert!(!tip.contains("未安装") && !tip.contains("缺失"));
        }
        let (err_msg, is_soft) = friendly_error_text("[access.denied] Access is denied (UAC required)");
        assert!(is_soft);
        assert!(!contains_permission_jargon(&err_msg));
        let (unsupported_msg, unsupported_soft) =
            friendly_error_text("[platform.unsupported] 本机卡顿专清目前支持 Windows。");
        assert!(unsupported_soft);
        assert!(!unsupported_msg.contains("未安装") && !unsupported_msg.contains("缺失"));

        // Command labels are plain Chinese and never leak elevated command ids.
        assert_eq!(command_label_zh("local-lag-cleaner.scan.quick"), "5 秒快速扫描");
        assert_eq!(command_label_zh("local-lag-cleaner.scan.file-handles-elevated"), "诊断任务");

        // Error during quick scan never triggers a retry loop and preserves raw error on state.
        let mut failed_app = OffscreenHarness {
            page: Page::default(),
            snapshot: json!({
                "_command": "local-lag-cleaner.report.last",
                "_busy": false
            }),
            emitted: Vec::new(),
        };
        assert!(ctx.frame(&mut target, &mut failed_app).drawn);
        assert_eq!(failed_app.emitted.len(), 1);
        assert_eq!(failed_app.emitted[0].0, "local-lag-cleaner.scan.quick");
        failed_app.snapshot = json!({
            "_command": "local-lag-cleaner.scan.quick",
            "_busy": false,
            "_error": "Access is denied"
        });
        assert!(ctx.frame(&mut target, &mut failed_app).drawn);
        assert_eq!(failed_app.page.last_error.as_deref(), Some("Access is denied"));
        assert_eq!(failed_app.emitted.len(), 1);
        assert!(ctx.frame(&mut target, &mut failed_app).drawn);
        assert_eq!(failed_app.emitted.len(), 1);

        // Pre-existing saved report skips auto quick scan and shows results immediately.
        let mut existing_app = OffscreenHarness {
            page: Page::default(),
            snapshot: rich_offline_snapshot(),
            emitted: Vec::new(),
        };
        assert!(ctx.frame(&mut target, &mut existing_app).drawn);
        assert!(existing_app.emitted.is_empty());
        assert!(!existing_app.page.auto_quick_scan_emitted);

        // Destructive cleanup remains gated behind concrete preview + token + explicit consent.
        app.page.ingest_snapshot(&json!({
            "_command": "local-lag-cleaner.plan.remote-desktop",
            "_busy": false,
            "planId": "0123456789abcdef0123456789abcdef",
            "confirmationToken": "A1B2C3D4",
            "action": "remote-desktop",
            "createdAtUtc": "2026-07-28T00:00:00.0000000Z",
            "expiresAtUtc": "2026-07-28T00:10:00.0000000Z",
            "targets": [],
            "scope": "Remote Desktop Services",
            "impact": "远程连接会断开。",
            "requiresAdministrator": true,
            "mayDisconnectSession": true,
            "risk": "high",
            "isReversible": false
        }));
        let plan = app.page.pending_plan.as_ref().expect("preview plan");
        assert!(!cleanup_gate_ready(plan, "", false, false));
        assert!(!cleanup_gate_ready(plan, "A1B2C3D4", false, false));
        assert!(!cleanup_gate_ready(plan, "A1B2C3D4", true, false));
        assert!(!cleanup_gate_ready(plan, "A1B2C3D4", false, true));
        assert!(!cleanup_gate_ready(plan, "BADTOKEN", true, true));
        assert!(cleanup_gate_ready(plan, "A1B2C3D4", true, true));
    }
}
