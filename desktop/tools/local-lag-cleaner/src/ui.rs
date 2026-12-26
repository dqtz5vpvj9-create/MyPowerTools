//! Native Chinese CPUI `=0.4.3` compact professional interface for Local Lag Cleaner.
//!
//! Renders no global navigation or page title, contains no hardcoded mock state, and runs only
//! ordinary user-level diagnostics: emits a single read-only `report.last` query on initial `{}`
//! and, if no saved report exists on first visit, triggers one user-level `scan.quick` pass
//! (never elevated file-handle scans and never automatic cleanup).

use cpui::{Align, IconName, TableColumn, Tone, Ui};
use serde_json::{Value, json};

use crate::models::{
    AuditEntry, CleanupExecutionResult, CleanupPlan, LagDiagnosticSnapshot, LagSeverity,
    MeasurementStatus, RollbackKind, RollbackRecord, format_bytes, format_f64_1,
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
    (Tab::Overview, "体检总览"),
    (Tab::Details, "详细数据"),
    (Tab::Actions, "一键修复与记录"),
];

const FIRST_RUN_STEPS: [(&str, &str); 3] = [
    (
        "1. 快速全面体检",
        "自动检测 CPU、内存、硬盘响应、卡顿窗口与后台程序，找出拖慢电脑的原因。",
    ),
    (
        "2. 定位卡顿来源",
        "直观展示健康评分、问题原因与解决建议，体检报告仅保存在本机。",
    ),
    (
        "3. 一键安全清理",
        "支持清理卡死的后台程序或重启异常系统服务，操作前自动备份，随时可恢复。",
    ),
];

const FIRST_RUN_TIPS: [&str; 4] = [
    "切换窗口发卡：先查看 CPU 占用与「高占用程序」，关闭持续占满资源的软件。",
    "打开文件或软件变慢：重点检查硬盘响应速度、系统盘剩余空间与内存占用。",
    "长时间未关机后变慢：如果电脑已连续运行多天，保存好文件后重启通常最有效。",
    "日常维护建议：保持系统盘至少 15% 可用空间，能明显减少打开文件时的卡顿。",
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
    // One-click remediation & rollback state.
    auto_apply_pending: bool,
    pending_auto_apply: Option<CleanupPlan>,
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
            auto_apply_pending: false,
            pending_auto_apply: None,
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
        } else if !self.busy
            && let Some(plan) = self.pending_auto_apply.take()
        {
            emit = Some(build_apply_command(&plan));
        }

        let busy = self.busy;
        ui.column().w_fill().h_fill().gap(8).children(|ui| {
            // Compact action toolbar (no global page title/nav).
            ui.flow().w_fill().gap(6).items_center().children(|ui| {
                let (sev_label, sev_tone) = match self.report.as_ref().map(|r| r.overall_severity())
                {
                    Some(sev) => severity_badge(sev),
                    None => ("待检测", Tone::Neutral),
                };
                ui.badge(sev_label).tone(sev_tone);

                if ui
                    .button("读取上次结果")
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
                    .button("深度文件占用检测（需管理员）")
                    .outline()
                    .small()
                    .disabled(busy || self.report.is_none())
                    .tooltip("使用管理员权限深入检查占用系统文件的程序")
                    .clicked()
                {
                    emit = Some((
                        "local-lag-cleaner.scan.file-handles-elevated".to_string(),
                        json!({}),
                    ));
                }
                if ui
                    .button("查看待处理项")
                    .outline()
                    .small()
                    .disabled(busy)
                    .clicked()
                {
                    self.tab = Tab::Actions;
                    emit = Some(("local-lag-cleaner.cleanup.pending".to_string(), json!({})));
                }
                if let Some(plan) = &self.pending_plan {
                    ui.badge(format!("待处理：{}", plan.action.label_zh())).warning();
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
                ui.alert(err.as_str()).title("执行未完成").danger();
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
            self.auto_apply_pending = false;
            self.pending_auto_apply = None;
            return;
        }
        let Some(cmd) = self.last_command.as_deref() else {
            return;
        };

        match cmd {
            "local-lag-cleaner.report.last"
            | "local-lag-cleaner.scan.quick"
            | "local-lag-cleaner.scan.deep"
            | "local-lag-cleaner.scan.file-handles-elevated" => {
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
                    self.last_notice = if cmd == "local-lag-cleaner.scan.file-handles-elevated" {
                        format!("深度文件占用检测已完成：健康分 {score}/100，发现 {count} 个问题。")
                    } else {
                        format!("体检已完成：健康分 {score}/100，发现 {count} 个问题。")
                    };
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
                    let trigger_apply = self.auto_apply_pending;
                    self.auto_apply_pending = false;
                    self.last_notice = if trigger_apply {
                        format!("正在处理：{}…", plan.action.label_zh())
                    } else {
                        format!("已准备好处理方案（{}），点击即可开始。", plan.action.label_zh())
                    };
                    if trigger_apply {
                        self.pending_auto_apply = Some(plan.clone());
                    }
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
                        format!("处理完成：{}", res.verification_summary)
                    } else {
                        format!("部分项目未完成：{}", res.recovery_summary)
                    };
                    self.last_execution = Some(res);
                    self.pending_plan = None;
                    self.auto_apply_pending = false;
                    self.pending_auto_apply = None;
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
                    self.auto_apply_pending = false;
                    self.pending_auto_apply = None;
                    let rb = snapshot
                        .get("rollbackId")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    self.last_notice = if rb.is_empty() {
                        "已取消本次操作。".to_string()
                    } else {
                        format!("已取消本次操作，如需恢复可在下方记录中找回（{}）。", short_id(rb))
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
                    .unwrap_or("已完成恢复操作。");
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
                ui.heading("本次体检结论");
                let (sev_label, sev_tone) = severity_badge(snap.overall_severity());
                ui.badge(sev_label).tone(sev_tone);
                ui.badge(format!("健康分 {} / 100", snap.health_score()))
                    .tone(sev_tone);
                ui.spacer();
                if ui.button("查看详细数据").outline().small().clicked() {
                    next_tab = Some(Tab::Details);
                }
                if ui.button("前往一键修复").outline().small().clicked() {
                    next_tab = Some(Tab::Actions);
                }
            });
            if snap.findings.is_empty() {
                ui.text("当前电脑各项指标运行平稳，没有发现明显卡顿。")
                    .text_sm()
                    .muted();
            } else {
                for (idx, f) in snap.findings.iter().take(3).enumerate() {
                    let (label, tone) = severity_badge(f.severity);
                    ui.key(idx, |ui| {
                        ui.row().w_fill().gap(6).items_center().children(|ui| {
                            ui.badge(label).tone(tone);
                            ui.text(f.title.as_str()).text_sm().font_semibold();
                            ui.text(f.recommendation.as_str())
                                .text_sm()
                                .muted()
                                .truncate()
                                .w_fill();
                        });
                    });
                }
            }
        });

        let cpu_text = match &snap.signals {
            Some(s) => format!(
                "平均 {}% / 峰值 {}%",
                format_f64_1(s.average_cpu_percent),
                format_f64_1(s.p95_cpu_percent)
            ),
            None => format!("{}%", format_f64_1(snap.total_cpu_percent)),
        };
        let sched_text = match &snap.signals {
            Some(s) => format!(
                "等待队列 {}｜中断 {}%",
                format_f64_1(s.peak_processor_queue_length),
                format_f64_1(s.peak_dpc_interrupt_percent)
            ),
            None => "暂未检测".to_string(),
        };
        let paging_text = match &snap.signals {
            Some(s) => format!("峰值 {} 次/秒", format_f64_1(s.peak_pages_input_per_second)),
            None => "暂未检测".to_string(),
        };
        let disk_text = match &snap.signals {
            Some(s) => format!(
                "{} ms｜队列 {}",
                format_f64_1(s.peak_disk_latency_milliseconds),
                format_f64_1(s.peak_disk_queue_length)
            ),
            None => "暂未检测".to_string(),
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
            ("健康评分", format!("{} / 100", snap.health_score()), format!("{} 个问题", snap.findings.len())),
            ("CPU 占用", cpu_text, format!("{} 核处理器", snap.logical_processor_count)),
            (
                "内存占用",
                format!("{}%", format_f64_1(snap.physical_used_percent)),
                format!("{} / {}", format_bytes(snap.physical_used_bytes), format_bytes(snap.physical_total_bytes)),
            ),
            ("系统响应", sched_text, "本次检测区间".to_string()),
            ("虚拟内存压力", paging_text, "内存不足时的硬盘读写".to_string()),
            ("硬盘响应速度", disk_text, "全盘汇总".to_string()),
            ("显卡与温度", gpu_text, snap.gpu.as_ref().map(|g| g.adapter.clone()).unwrap_or_default()),
            (
                "系统核心内存",
                format_bytes(snap.kernel_total_bytes),
                format!("分页 {} / 非分页 {}", format_bytes(snap.kernel_paged_bytes), format_bytes(snap.kernel_non_paged_bytes)),
            ),
            (
                "系统资源占用",
                format_u64_commas(u64::from(snap.system_handle_count)),
                format!("全机 {}", format_u64_commas(u64::from(snap.total_handle_count))),
            ),
            (
                "运行程序数",
                format!(
                    "{} / {}",
                    format_u64_commas(u64::from(snap.process_count)),
                    format_u64_commas(u64::from(snap.thread_count))
                ),
                format!("内存压缩 {}", format_bytes(snap.memory_compression_bytes)),
            ),
            ("电源模式", idle_text, power_text),
            (
                "可清理残留 / 开机时长",
                format!("{} 个", snap.mcp_cleanup_candidate_count()),
                format!("已连续运行 {} 天", format_f64_1(snap.uptime_days)),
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
                    ui.text("本次开机变化趋势").font_semibold();
                    ui.badge(if trend.available { "有效" } else { "数据不足" })
                        .tone(if trend.available { Tone::Accent } else { Tone::Neutral });
                });
                ui.text(trend.summary.as_str()).text_sm().muted();
            });
        }

        let domains = snap.domain_health();
        ui.card().p(10).gap(6).children(|ui| {
            ui.heading("各项体检状态");
            let cols = [
                TableColumn::new("检查项").w(120),
                TableColumn::new("状态").w(60),
                TableColumn::new("问题数").w(50).align(Align::End),
                TableColumn::new("扣分").w(50).align(Align::End),
                TableColumn::new("说明").w_fill(),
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
                    row.text(d.summary.as_str()).text_sm().muted().truncate();
                });
        });

        if !snap.recommendations.is_empty() {
            ui.card().p(10).gap(4).children(|ui| {
                ui.heading("建议处理顺序");
                for (i, rec) in snap.recommendations.iter().enumerate() {
                    ui.text(format!("{}. {rec}", i + 1)).text_sm();
                }
            });
        }

        let captured = parse_rfc3339_to_ticks(&snap.captured_at_utc)
            .map(format_utc_display)
            .unwrap_or_else(|| snap.captured_at_utc.clone());
        ui.row().w_fill().gap(8).children(|ui| {
            ui.text(format!("体检时间：{captured}（用时 {} 秒）", format_f64_1(snap.sample_seconds)))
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
            ui.heading("发现的问题与原因");
            let filtered: Vec<_> = snap
                .findings
                .iter()
                .filter(|f| {
                    q.is_empty()
                        || f.title.to_ascii_lowercase().contains(&q)
                        || f.evidence.to_ascii_lowercase().contains(&q)
                        || f.code.to_ascii_lowercase().contains(&q)
                })
                .collect();
            if filtered.is_empty() {
                ui.text("当前筛选下没有发现问题。").text_sm().muted();
            } else {
                for (idx, f) in filtered.iter().enumerate() {
                    ui.key(idx, |ui| {
                        let tone = match f.severity {
                            LagSeverity::Critical => Tone::Danger,
                            LagSeverity::Warning => Tone::Warning,
                            LagSeverity::Info => Tone::Success,
                        };
                        ui.card().p(8).gap(4).children(|ui| {
                            ui.flow().w_fill().gap(6).items_center().children(|ui| {
                                ui.badge(f.severity.label_zh()).tone(tone);
                                ui.text(f.title.as_str()).font_semibold();
                                ui.badge(f.domain.label_zh());
                                ui.text(format!(
                                    "准确度 {}｜影响程度 {}",
                                    f.confidence.label_zh(),
                                    f.remediation_risk.label_zh()
                                ))
                                .text_sm()
                                .muted();
                            });
                            ui.text(f.evidence.as_str()).text_sm().muted();
                            if !f.causal_chain.is_empty() {
                                ui.text(format!("原因分析：{}", f.causal_chain))
                                    .text_sm()
                                    .muted();
                            }
                            ui.text(format!("处理建议：{}", f.recommendation)).text_sm();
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
                ui.heading("后台程序分组统计");
                let cols = [
                    TableColumn::new("程序分组").w(140),
                    TableColumn::new("用途").w(130),
                    TableColumn::new("数量").w(50).align(Align::End),
                    TableColumn::new("线程").w(60).align(Align::End),
                    TableColumn::new("占用内存").w(85).align(Align::End),
                    TableColumn::new("CPU").w(60).align(Align::End),
                    TableColumn::new("资源数").w(70).align(Align::End),
                    TableColumn::new("进程编号").w_fill(),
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
                ui.heading("高占用程序");
                let cols = [
                    TableColumn::new("程序名").w(140),
                    TableColumn::new("编号").w(60).align(Align::End),
                    TableColumn::new("CPU").w(70).align(Align::End),
                    TableColumn::new("占用内存").w(85).align(Align::End),
                    TableColumn::new("硬盘读写").w(85).align(Align::End),
                    TableColumn::new("资源数").w(70).align(Align::End),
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
            ui.collapsible("系统文件占用详情")
                .default_open(true)
                .children(|ui| {
                    if !snap.system_handle_types.is_empty() {
                        let cols = [
                            TableColumn::new("资源类型").w(140),
                            TableColumn::new("编号").w(60).align(Align::End),
                            TableColumn::new("系统核心").w(100).align(Align::End),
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
                        ui.text(attr.summary.as_str()).text_sm().muted();
                    }
                    if !snap.system_file_path_groups.is_empty() {
                        let cols = [
                            TableColumn::new("文件位置").w(220),
                            TableColumn::new("类型").w(75),
                            TableColumn::new("数量").w(60).align(Align::End),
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
                            TableColumn::new("文件监控组件").w(110),
                            TableColumn::new("状态").w(60),
                            TableColumn::new("相关度").w(120),
                            TableColumn::new("优先级").w(80),
                            TableColumn::new("说明").w_fill(),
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
                            TableColumn::new("监控组件").w(110),
                            TableColumn::new("磁盘卷").w(180),
                            TableColumn::new("优先级").w(80),
                            TableColumn::new("实例").w(150),
                            TableColumn::new("层级").w(60),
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
            ui.collapsible("系统核心内存详情").children(|ui| {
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
            ui.heading("各项检测完成情况");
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
                    row.text(c.message.as_str()).text_sm().muted().truncate();
                });
        });
    }

    fn render_actions(&mut self, ui: &mut Ui<'_>, busy: bool) -> Option<(String, Value)> {
        let mut emit: Option<(String, Value)> = None;

        // Step 1: One-click remediation actions (user processes + 4 Windows services via UAC broker).
        ui.card().p(10).gap(6).children(|ui| {
            ui.heading("一键加速与修复");
            ui.text("清理程序前会自动确认目标安全；重启系统服务时会弹出 Windows 管理员确认窗口。")
                .text_sm()
                .muted();
            ui.flow().w_fill().gap(6).children(|ui| {
                let user_actions = [
                    ("清理多余后台助手（MCP）", "local-lag-cleaner.plan.mcp"),
                    ("关闭高占用 WeFlow", "local-lag-cleaner.plan.weflow"),
                ];
                for (label, cmd) in user_actions {
                    if ui.button(label).outline().small().disabled(busy).clicked() {
                        self.auto_apply_pending = true;
                        emit = Some((cmd.to_string(), json!({})));
                    }
                }
            });
            ui.collapsible("重启卡顿的系统服务（需管理员确认）")
                .default_open(true)
                .children(|ui| {
                    ui.text("重启以下常用系统服务前会自动记录原状态，出错可随时恢复。")
                        .text_sm()
                        .muted();
                    ui.flow().w_fill().gap(6).children(|ui| {
                        let service_actions = [
                            (
                                "重启下载优化服务",
                                "local-lag-cleaner.plan.delivery-optimization",
                            ),
                            (
                                "重启显卡辅助服务",
                                "local-lag-cleaner.plan.nvidia-container",
                            ),
                            (
                                "重启文件搜索服务",
                                "local-lag-cleaner.plan.windows-search",
                            ),
                            (
                                "重启远程桌面服务（会断开连接）",
                                "local-lag-cleaner.plan.remote-desktop",
                            ),
                        ];
                        for (label, cmd) in service_actions {
                            if ui.button(label).outline().small().disabled(busy).clicked() {
                                self.auto_apply_pending = true;
                                emit = Some((cmd.to_string(), json!({})));
                            }
                        }
                    });
                });
        });

        // Step 2: Pending plan details with one-click execution (uses plan token automatically).
        if let Some(plan) = self.pending_plan.clone() {
            ui.card().p(12).gap(6).children(|ui| {
                ui.row().w_fill().gap(6).items_center().children(|ui| {
                    ui.heading("待处理详情");
                    ui.badge(plan.action.label_zh()).warning();
                    ui.badge(format!("影响 {}", plan.risk.label_zh()))
                        .tone(if plan.risk == crate::models::RemediationRisk::High {
                            Tone::Danger
                        } else {
                            Tone::Warning
                        });
                    ui.badge(if plan.is_reversible { "可恢复" } else { "不可恢复" })
                        .tone(if plan.is_reversible {
                            Tone::Success
                        } else {
                            Tone::Neutral
                        });
                });

                ui.text(format!("任务编号：{}", plan.plan_id)).text_sm().mono();
                ui.text(format!("确认编号：{}", plan.confirmation_token))
                    .text_sm()
                    .mono()
                    .font_semibold();
                ui.text(format!("涉及内容：{}", plan.scope)).text_sm();
                ui.text(format!("预期影响：{}", plan.impact)).text_sm().muted();
                ui.text(format!("过期时间：{}", plan.expires_at_utc))
                    .text_sm()
                    .muted();
                if !plan.preconditions.is_empty() {
                    ui.text(format!("注意事项：{}", plan.preconditions.join("；")))
                        .text_sm()
                        .muted();
                }
                ui.text(format!("完成后检查：{}", plan.verification_plan))
                    .text_sm()
                    .muted();
                ui.text(format!("恢复方式：{}", plan.recovery_plan))
                    .text_sm()
                    .muted();

                if !plan.targets.is_empty() {
                    let cols = [
                        TableColumn::new("编号").w(70).align(Align::End),
                        TableColumn::new("程序名").w(160),
                        TableColumn::new("父编号").w(70).align(Align::End),
                        TableColumn::new("类型").w_fill(),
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
                            row.text(if t.is_mcp_direct_match { "主程序" } else { "关联程序" })
                                .muted();
                        });
                }

                let requires_service_confirm =
                    plan.requires_administrator || plan.action.is_service_action();
                let may_disconnect =
                    plan.may_disconnect_session || plan.action.may_disconnect();
                if requires_service_confirm {
                    ui.alert("此操作需要管理员权限以重启系统服务，请在弹出的系统窗口中点击“是”。")
                        .warning();
                }
                if may_disconnect {
                    ui.alert("警告：重启远程桌面服务会立即断开当前远程桌面连接。")
                        .danger();
                }

                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    if ui
                        .button("立即开始处理")
                        .danger()
                        .small()
                        .icon(IconName::Check)
                        .disabled(busy)
                        .clicked()
                    {
                        emit = Some(build_apply_command(&plan));
                    }
                    if ui
                        .button("取消本次操作")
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
                ui.heading("历史备份与恢复");
                ui.spacer();
                if ui
                    .button("刷新记录")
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
                ui.text("暂无备份记录（重启服务或取消操作时会自动保存）。")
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
                                    .button("恢复")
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
                                ui.badge("已恢复");
                            }
                        });
                    });
                }
            }
        });

        // Step 5: Audit trail.
        ui.card().p(10).gap(6).children(|ui| {
            ui.row().w_fill().gap(8).items_center().children(|ui| {
                ui.heading("操作历史");
                ui.spacer();
                if ui
                    .button("刷新历史")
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
                ui.text("暂无操作历史。").text_sm().muted();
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
        ui.text("提示：如果电脑已连续开机多天且整体较卡，建议保存文件后重启电脑。")
            .text_sm()
            .muted();

        emit
    }
}

fn render_first_run_guide(ui: &mut Ui<'_>, busy: bool) -> Option<(String, Value)> {
    let mut emit = None;
    ui.card().p(12).gap(8).children(|ui| {
        ui.flow().w_fill().gap(8).items_center().children(|ui| {
            ui.heading("欢迎使用电脑卡顿体检");
            ui.badge("一键检测").tone(Tone::Success);
        });
        ui.text("一键检查 CPU、内存、硬盘响应、卡顿窗口与后台程序，帮你快速找出电脑变慢的原因。")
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
                .button("读取上次结果")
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

fn build_apply_command(plan: &CleanupPlan) -> (String, Value) {
    (
        "local-lag-cleaner.cleanup.apply".to_string(),
        json!({
            "planId": plan.plan_id,
            "expectedAction": plan.action,
            "confirmationToken": plan.confirmation_token,
            "allowServiceRestart": plan.requires_administrator || plan.action.is_service_action(),
            "allowDisconnect": plan.may_disconnect_session || plan.action.may_disconnect(),
        }),
    )
}

fn command_label_zh(cmd: &str) -> &'static str {
    match cmd {
        "local-lag-cleaner.report.last" => "读取上次结果",
        "local-lag-cleaner.scan.quick" => "5 秒快速扫描",
        "local-lag-cleaner.scan.deep" => "15 秒深度扫描",
        "local-lag-cleaner.scan.file-handles-elevated" => "深度文件占用检测",
        "local-lag-cleaner.plan.mcp" => "清理多余后台助手（MCP）",
        "local-lag-cleaner.plan.weflow" => "关闭高占用 WeFlow",
        "local-lag-cleaner.plan.delivery-optimization" => "重启下载优化服务",
        "local-lag-cleaner.plan.nvidia-container" => "重启显卡辅助服务",
        "local-lag-cleaner.plan.windows-search" => "重启文件搜索服务",
        "local-lag-cleaner.plan.remote-desktop" => "重启远程桌面服务",
        "local-lag-cleaner.cleanup.pending" => "读取待处理项",
        "local-lag-cleaner.cleanup.apply" => "正在执行修复",
        "local-lag-cleaner.cleanup.cancel" => "取消待处理项",
        "local-lag-cleaner.audit.list" => "读取操作历史",
        "local-lag-cleaner.rollback.list" => "读取备份记录",
        "local-lag-cleaner.rollback.apply" => "正在恢复备份",
        _ => "体检任务",
    }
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

        // Frame 3: repeated empty report.last settles with no scan loop and zero redraw damage.
        let settled = ctx.frame(&mut target, &mut app);
        assert_eq!(app.emitted.len(), 2);
        assert_eq!(settled.damaged, 0.0);

        // Frame 4: quick scan result populates real findings verbatim and renders distinct overview UI.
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
                        "recommendation": "先查看关键进程，必要时在处置页执行清理。",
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
                        "recommendation": "请点击「管理员 File 归因」通过 UAC 提权执行。",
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

        // Details tab renders verbatim diagnostic findings without censorship.
        app.page.tab = Tab::Details;
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let admin_finding = &app.page.report.as_ref().unwrap().findings[1];
        assert_eq!(admin_finding.title, "File 路径归因需要管理员权限");

        // Elevated file-handle scan response is ingested cleanly and has honest label.
        assert_eq!(command_label_zh("local-lag-cleaner.scan.quick"), "5 秒快速扫描");
        assert_eq!(
            command_label_zh("local-lag-cleaner.scan.file-handles-elevated"),
            "深度文件占用检测"
        );
        app.page.ingest_snapshot(&json!({
            "_command": "local-lag-cleaner.scan.file-handles-elevated",
            "_busy": false,
            "markdownReportPath": r"C:\tmp\latest.md",
            "snapshot": {
                "capturedAtUtc": "2026-07-28T00:05:00.0000000Z",
                "sampleSeconds": 5.0,
                "logicalProcessorCount": 8,
                "processCount": 181
            }
        }));
        assert_eq!(app.page.report.as_ref().unwrap().process_count, 181);
        assert!(app.page.last_notice.contains("深度文件占用检测"));

        // Error during quick scan never triggers a retry loop and preserves raw error verbatim.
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

        // One-click remediation applies directly using the plan's confirmation token.
        app.page.auto_apply_pending = true;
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
        let plan = app.page.pending_auto_apply.as_ref().expect("queued one-click apply");
        let (apply_cmd, apply_args) = build_apply_command(plan);
        assert_eq!(apply_cmd, "local-lag-cleaner.cleanup.apply");
        assert_eq!(apply_args["confirmationToken"], "A1B2C3D4");
        assert_eq!(apply_args["allowServiceRestart"], true);
        assert_eq!(apply_args["allowDisconnect"], true);
    }
}
