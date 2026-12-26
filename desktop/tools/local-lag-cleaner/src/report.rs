//! Exact-parity `LagReportWriter`: atomic JSON/Markdown reports and bounded history pruning.

#![cfg(feature = "backend")]

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::crypto_util::random_id_hex32;
use crate::models::{
    LagDiagnosticSnapshot, MeasurementStatus, ProcessSnapshot, format_bytes, format_f64_1,
    format_u64_commas,
};
use crate::time_util::{format_filename_stamp, format_utc_display, now_utc_ticks, parse_rfc3339_to_ticks};

const MAX_HISTORY_FILES: usize = 96;

#[derive(Debug, Clone)]
pub struct LagReportPaths {
    pub json_path: PathBuf,
    pub markdown_path: PathBuf,
    pub history_json_path: PathBuf,
}

pub fn write_reports(snapshot: &LagDiagnosticSnapshot, report_dir: &Path) -> Result<LagReportPaths> {
    std::fs::create_dir_all(report_dir).context("create report directory")?;
    let history_dir = report_dir.join("history");
    std::fs::create_dir_all(&history_dir).context("create history directory")?;

    let json_path = report_dir.join("latest.json");
    let markdown_path = report_dir.join("latest.md");
    let stamp = parse_rfc3339_to_ticks(&snapshot.captured_at_utc)
        .map(format_filename_stamp)
        .unwrap_or_else(|| format_filename_stamp(now_utc_ticks()));
    let id = random_id_hex32().unwrap_or_else(|_| "00000000000000000000000000000000".to_string());
    let history_path = history_dir.join(format!("{stamp}-{id}.json"));

    let json = serde_json::to_string_pretty(snapshot).context("serialize diagnostic snapshot")?;
    let markdown = to_markdown(snapshot);

    write_atomically(&json_path, json.as_bytes())?;
    write_atomically(&history_path, json.as_bytes())?;
    write_atomically(&markdown_path, markdown.as_bytes())?;
    trim_history(&history_dir, MAX_HISTORY_FILES);

    Ok(LagReportPaths {
        json_path,
        markdown_path,
        history_json_path: history_path,
    })
}

pub fn read_history(report_dir: &Path, max_files: usize) -> Vec<LagDiagnosticSnapshot> {
    let mut paths: Vec<(String, PathBuf)> = Vec::new();
    let history_dir = report_dir.join("history");
    if let Ok(entries) = std::fs::read_dir(&history_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("json"))
                && let Some(name) = path.file_name().and_then(|n| n.to_str())
            {
                paths.push((name.to_string(), path));
            }
        }
    }
    paths.sort_by(|a, b| b.0.cmp(&a.0));
    paths.truncate(max_files);

    let latest = report_dir.join("latest.json");
    let mut candidates: Vec<PathBuf> = paths.into_iter().map(|(_, p)| p).collect();
    if latest.is_file() {
        candidates.push(latest);
    }

    let mut snapshots = Vec::with_capacity(candidates.len());
    for path in candidates {
        if let Ok(bytes) = std::fs::read(&path)
            && let Ok(snap) = serde_json::from_slice::<LagDiagnosticSnapshot>(&bytes)
        {
            snapshots.push(snap);
        }
    }
    snapshots
}

pub fn write_atomically(path: &Path, bytes: &[u8]) -> Result<()> {
    let suffix = random_id_hex32().unwrap_or_else(|_| "tmp".to_string());
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("report");
    let temp = path.with_file_name(format!("{file_name}.{suffix}.tmp"));
    let write_res = (|| -> Result<()> {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
            .with_context(|| format!("create temp file {}", temp.display()))?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temp, path)
            .with_context(|| format!("replace {}", path.display()))?;
        Ok(())
    })();
    if write_res.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    write_res
}

fn trim_history(history_dir: &Path, keep: usize) {
    let Ok(entries) = std::fs::read_dir(history_dir) else {
        return;
    };
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = entries
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            let is_json = p
                .extension()
                .and_then(|x| x.to_str())
                .is_some_and(|x| x.eq_ignore_ascii_case("json"));
            if !is_json {
                return None;
            }
            let mtime = e
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            Some((mtime, p))
        })
        .collect();
    if files.len() <= keep {
        return;
    }
    files.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    for (_, path) in files.into_iter().skip(keep) {
        let _ = std::fs::remove_file(path);
    }
}

pub fn to_markdown(snapshot: &LagDiagnosticSnapshot) -> String {
    let mut out = String::with_capacity(4096);
    let _ = writeln!(out, "# 本机卡顿诊断报告");
    let _ = writeln!(out);
    let captured_label = parse_rfc3339_to_ticks(&snapshot.captured_at_utc)
        .map(format_utc_display)
        .unwrap_or_else(|| snapshot.captured_at_utc.clone());
    let _ = writeln!(out, "- 采样时间：{captured_label}");
    let _ = writeln!(out, "- 采样时长：{} 秒", format_f64_1(snapshot.sample_seconds));
    let _ = writeln!(out, "- 风险等级：{}", snapshot.overall_severity().label_zh());
    let _ = writeln!(out, "- CPU：{}%", format_f64_1(snapshot.total_cpu_percent));
    let _ = writeln!(
        out,
        "- 物理内存：{} / {} ({}%)",
        format_bytes(snapshot.physical_used_bytes),
        format_bytes(snapshot.physical_total_bytes),
        format_f64_1(snapshot.physical_used_percent)
    );
    let _ = writeln!(
        out,
        "- 提交内存：{} / {} ({}%)",
        format_bytes(snapshot.commit_total_bytes),
        format_bytes(snapshot.commit_limit_bytes),
        format_f64_1(snapshot.commit_used_percent)
    );
    let _ = writeln!(out, "- 内存压缩：{}", format_bytes(snapshot.memory_compression_bytes));
    let _ = writeln!(
        out,
        "- 内核池：分页 {}，非分页 {}，合计 {}",
        format_bytes(snapshot.kernel_paged_bytes),
        format_bytes(snapshot.kernel_non_paged_bytes),
        format_bytes(snapshot.kernel_total_bytes)
    );
    let _ = writeln!(
        out,
        "- 句柄：System {}，全机 {}",
        format_u64_commas(u64::from(snapshot.system_handle_count)),
        format_u64_commas(u64::from(snapshot.total_handle_count))
    );
    let _ = writeln!(
        out,
        "- 进程 / 线程：{} / {}",
        format_u64_commas(u64::from(snapshot.process_count)),
        format_u64_commas(u64::from(snapshot.thread_count))
    );
    let _ = writeln!(out, "- 连续运行：{} 天", format_f64_1(snapshot.uptime_days));
    let _ = writeln!(out, "- 综合健康分：{} / 100", snapshot.health_score());

    if let Some(ctx) = &snapshot.system_context {
        let _ = writeln!(
            out,
            "- 用户空闲：{:.0} 秒（{}）",
            ctx.user_idle_seconds,
            if ctx.is_user_idle {
                "满足静置条件"
            } else {
                "活动场景"
            }
        );
        let _ = writeln!(out, "- 电源：{}，计划 {}", ctx.power_source, ctx.active_power_plan);
        let _ = writeln!(
            out,
            "- 启动入口：{}，待重启：{}",
            ctx.startup_entry_count,
            if ctx.pending_reboot { "是" } else { "否" }
        );
    } else {
        let _ = writeln!(out, "- 系统上下文：未采集完整（用户空闲、启动项或待重启状态缺失）");
    }

    if let Some(sig) = &snapshot.signals {
        let _ = writeln!(
            out,
            "- CPU 统计：平均 {}%，P95 {}%，峰值 {}%（{} 个完整对齐采样）",
            format_f64_1(sig.average_cpu_percent),
            format_f64_1(sig.p95_cpu_percent),
            format_f64_1(sig.peak_cpu_percent),
            snapshot.signal_samples.len()
        );
        let _ = writeln!(
            out,
            "- 调度：处理器队列峰值 {}，DPC/中断峰值 {}%",
            format_f64_1(sig.peak_processor_queue_length),
            format_f64_1(sig.peak_dpc_interrupt_percent)
        );
        let _ = writeln!(
            out,
            "- 分页：Pages Input/sec 平均 {}、峰值 {}",
            format_f64_1(sig.average_pages_input_per_second),
            format_f64_1(sig.peak_pages_input_per_second)
        );
        let _ = writeln!(
            out,
            "- 存储：延迟平均 {} ms、峰值 {} ms，队列峰值 {}",
            format_f64_1(sig.average_disk_latency_milliseconds),
            format_f64_1(sig.peak_disk_latency_milliseconds),
            format_f64_1(sig.peak_disk_queue_length)
        );
    } else {
        let _ = writeln!(out, "- 调度 / 分页 / 存储：关键性能计数器未采集完整");
    }

    if let Some(gpu) = &snapshot.gpu
        && gpu.status == MeasurementStatus::Available
    {
        let _ = writeln!(
            out,
            "- GPU：{}，利用率 {}%，温度 {} °C，显存 {} / {}",
            gpu.adapter,
            format_f64_1(gpu.utilization_percent),
            format_f64_1(gpu.temperature_celsius),
            format_bytes(gpu.dedicated_memory_used_bytes),
            format_bytes(gpu.dedicated_memory_total_bytes)
        );
    }
    if let Some(trend) = &snapshot.trend {
        let _ = writeln!(out, "- 趋势：{}", trend.summary);
    }
    let _ = writeln!(out);

    let _ = writeln!(out, "## 诊断域");
    let _ = writeln!(out);
    let _ = writeln!(out, "| 领域 | 状态 | 发现 | 扣分 | 摘要 |");
    let _ = writeln!(out, "|---|---|---:|---:|---|");
    for d in snapshot.domain_health() {
        let _ = writeln!(
            out,
            "| {} | {} | {} | {} | {} |",
            d.domain.label_zh(),
            d.severity.label_zh(),
            d.finding_count,
            d.score,
            escape_md(&d.summary)
        );
    }
    let _ = writeln!(out);

    let _ = writeln!(out, "## 发现");
    let _ = writeln!(out);
    for f in &snapshot.findings {
        let _ = writeln!(out, "### [{}] {}", f.severity.label_zh(), f.title);
        let _ = writeln!(out);
        let _ = writeln!(out, "{}", f.evidence);
        let _ = writeln!(out);
        let _ = writeln!(
            out,
            "领域：{}；可信度：{}；处置风险：{}",
            f.domain.label_zh(),
            f.confidence.label_zh(),
            f.remediation_risk.label_zh()
        );
        let _ = writeln!(out);
        if !f.causal_chain.trim().is_empty() {
            let _ = writeln!(out, "因果链：{}", f.causal_chain);
            let _ = writeln!(out);
        }
        let _ = writeln!(out, "处理方法：{}", f.recommendation);
        let _ = writeln!(out);
    }

    if !snapshot.process_breakdown.is_empty() {
        let classified: i32 = snapshot
            .process_breakdown
            .iter()
            .map(|b| b.process_count)
            .sum();
        let _ = writeln!(out, "## 后台进程拆分");
        let _ = writeln!(out);
        let _ = writeln!(
            out,
            "按进程名和已知服务角色聚合；总进程 {} 个，已归类 {} 个。扫描期间进程创建、退出或权限差异会造成少量数量变化。",
            format_u64_commas(u64::from(snapshot.process_count)),
            format_u64_commas(classified.max(0) as u64)
        );
        let _ = writeln!(out);
        let _ = writeln!(
            out,
            "| 进程组 | 已知角色 | 数量 | 线程 | 私有提交 | 工作集 | 整机 CPU | 句柄 | 示例 PID |"
        );
        let _ = writeln!(out, "|---|---|---:|---:|---:|---:|---:|---:|---|");
        for g in snapshot.process_breakdown.iter().take(24) {
            let pids = g
                .sample_process_ids
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            let _ = writeln!(
                out,
                "| {} | {} | {} | {} | {} | {} | {}% | {} | {} |",
                escape_md(&g.name),
                escape_md(&g.known_role),
                format_u64_commas(g.process_count.max(0) as u64),
                format_u64_commas(g.thread_count.max(0) as u64),
                format_bytes(g.private_bytes),
                format_bytes(g.working_set_bytes),
                format_f64_1(g.cpu_percent_machine),
                format_u64_commas(g.handle_count.max(0) as u64),
                pids
            );
        }
        let _ = writeln!(out);
        let _ = writeln!(
            out,
            "处理方法：先按数量、线程和服务角色确认来源；有可信 MCP 残留时使用专清计划，其余目标逐项退出或停用后复测，避免批量结束 svchost 等系统宿主。"
        );
        let _ = writeln!(out);
    }

    append_process_table(&mut out, "CPU 前列", &snapshot.top_cpu_processes);
    append_process_table(&mut out, "内存前列", &snapshot.top_memory_processes);
    append_process_table(&mut out, "句柄前列", &snapshot.top_handle_processes);
    append_process_table(&mut out, "线程前列", &snapshot.top_thread_processes);
    append_process_table(&mut out, "进程读写前列", &snapshot.top_io_processes);

    if !snapshot.system_handle_types.is_empty() {
        let _ = writeln!(out, "## System 句柄类型拆分");
        let _ = writeln!(out);
        let _ = writeln!(out, "| 对象类型 | 类型索引 | PID 4 句柄 | PID 4 占比 | 全机同类型句柄 |");
        let _ = writeln!(out, "|---|---:|---:|---:|---:|");
        for t in snapshot.system_handle_types.iter().take(24) {
            let _ = writeln!(
                out,
                "| {} | {} | {} | {:.2}% | {} |",
                escape_md(&t.type_name),
                t.object_type_index,
                format_u64_commas(t.system_handle_count),
                t.system_share_percent,
                format_u64_commas(t.all_process_handle_count)
            );
        }
        let _ = writeln!(out);
        let _ = writeln!(
            out,
            "说明：该表按对象类型聚合 PID 4 句柄，可缩小到同步、文件、线程、IPC、会话等子系统；具体创建栈仍需增长对比或 ETW/驱动级跟踪。"
        );
        let _ = writeln!(out);
    }

    if !snapshot.system_file_handle_access.is_empty() {
        let _ = writeln!(out, "## System File 访问模式");
        let _ = writeln!(out);
        let _ = writeln!(out, "| GrantedAccess | 权限拆分 | 句柄 | File 占比 |");
        let _ = writeln!(out, "|---:|---|---:|---:|");
        for a in snapshot.system_file_handle_access.iter().take(24) {
            let _ = writeln!(
                out,
                "| `0x{:08x}` | {} | {} | {:.2}% |",
                a.granted_access_mask,
                escape_md(&a.rights),
                format_u64_commas(a.handle_count),
                a.share_percent
            );
        }
        let _ = writeln!(out);
    }

    if let Some(attr) = &snapshot.system_file_attribution {
        let _ = writeln!(out, "## System File 路径归因");
        let _ = writeln!(out);
        let _ = writeln!(out, "{}", attr.summary);
        let _ = writeln!(out);
        if !snapshot.system_file_path_groups.is_empty() {
            let _ = writeln!(out, "| 路径组 | 设备类型 | 样本 | 已解析样本占比 | 示例 |");
            let _ = writeln!(out, "|---|---|---:|---:|---|");
            for g in snapshot.system_file_path_groups.iter().take(24) {
                let examples = g.examples.join("<br>");
                let _ = writeln!(
                    out,
                    "| {} | {} | {} | {:.2}% | {} |",
                    escape_md(&g.path_group),
                    escape_md(&g.file_kind),
                    format_u64_commas(g.sample_count.max(0) as u64),
                    g.sample_share_percent,
                    escape_md(&examples)
                );
            }
            let _ = writeln!(out);
        }
    }

    if !snapshot.file_system_filters.is_empty() {
        let _ = writeln!(out, "## 文件系统过滤驱动来源候选");
        let _ = writeln!(out);
        let _ = writeln!(out, "| 服务 | 状态 | 来源判断 | 加载组 / Altitude | 公司 / 版本 | 驱动路径 | 证据 |");
        let _ = writeln!(out, "|---|---|---|---|---|---|---|");
        for fl in snapshot.file_system_filters.iter().take(32) {
            let _ = writeln!(
                out,
                "| {} | {} | {} | {} / {} | {} / {} | {} | {} |",
                escape_md(&fl.service_name),
                if fl.running { "运行" } else { "未运行" },
                escape_md(&fl.likelihood),
                escape_md(&fl.load_order_group),
                escape_md(&fl.altitudes),
                escape_md(&fl.company),
                escape_md(&fl.version),
                escape_md(&fl.driver_path),
                escape_md(&fl.evidence)
            );
        }
        let _ = writeln!(out);
        let _ = writeln!(
            out,
            "说明：过滤器清单提供注册、运行、加载组、Altitude、二进制厂商和 Pool Tag 相关性。单次清单只能形成候选，卷实例、路径样本和增长对照用于确认来源。"
        );
        let _ = writeln!(out);
    }

    if !snapshot.file_system_filter_instances.is_empty() {
        let _ = writeln!(out, "## 管理员 minifilter 卷实例");
        let _ = writeln!(out);
        let _ = writeln!(out, "| 过滤器 | 卷 | Altitude | 实例 | Frame | 卷状态 |");
        let _ = writeln!(out, "|---|---|---:|---|---:|---|");
        for inst in snapshot.file_system_filter_instances.iter().take(128) {
            let _ = writeln!(
                out,
                "| {} | {} | {} | {} | {} | {} |",
                escape_md(&inst.filter_name),
                escape_md(&inst.volume_name),
                escape_md(&inst.altitude),
                escape_md(&inst.instance_name),
                escape_md(&inst.frame),
                escape_md(&inst.volume_status)
            );
        }
        let _ = writeln!(out);
    }

    if !snapshot.pool_tags.is_empty() {
        let _ = writeln!(out, "## 内核池标签");
        let _ = writeln!(out);
        let _ = writeln!(out, "| 标签 | 分页池 | 非分页池 | 合计 | 分页未释放分配 | 非分页未释放分配 |");
        let _ = writeln!(out, "|---|---:|---:|---:|---:|---:|");
        for t in snapshot.pool_tags.iter().take(16) {
            let _ = writeln!(
                out,
                "| {} | {} | {} | {} | {} | {} |",
                escape_md(&t.tag),
                format_bytes(t.paged_bytes),
                format_bytes(t.non_paged_bytes),
                format_bytes(t.total_bytes),
                format_u64_commas(u64::from(t.paged_outstanding_allocations)),
                format_u64_commas(u64::from(t.non_paged_outstanding_allocations))
            );
        }
        let _ = writeln!(out);
    }

    if !snapshot.window_responsiveness.is_empty() {
        let _ = writeln!(out, "## 窗口响应性");
        let _ = writeln!(out);
        let _ = writeln!(out, "| 进程 | PID | 用户窗口 | 疑似无响应 | 状态 |");
        let _ = writeln!(out, "|---|---:|---:|---:|---|");
        for w in snapshot.window_responsiveness.iter().take(20) {
            let _ = writeln!(
                out,
                "| {} | {} | {} | {} | {} |",
                escape_md(&w.process_name),
                w.process_id,
                w.visible_window_count,
                w.hung_window_count,
                if w.hung_window_count > 0 {
                    "需复测"
                } else {
                    "未触发超时"
                }
            );
        }
        let _ = writeln!(out);
    }

    if !snapshot.drives.is_empty() {
        let _ = writeln!(out, "## 磁盘空间");
        let _ = writeln!(out);
        let _ = writeln!(out, "| 卷 | 类型 | 可用 | 总量 | 可用比例 | 系统盘 |");
        let _ = writeln!(out, "|---|---|---:|---:|---:|---|");
        for d in &snapshot.drives {
            let _ = writeln!(
                out,
                "| {} | {} | {} | {} | {}% | {} |",
                escape_md(&d.name),
                escape_md(&d.drive_type),
                format_bytes(d.free_bytes),
                format_bytes(d.total_bytes),
                format_f64_1(d.free_percent),
                if d.is_system_drive { "是" } else { "否" }
            );
        }
        let _ = writeln!(out);
    }

    let _ = writeln!(out, "## 探针覆盖");
    let _ = writeln!(out);
    let _ = writeln!(out, "| 探针 | 覆盖状态 | 说明 |");
    let _ = writeln!(out, "|---|---|---|");
    for c in &snapshot.coverage {
        let _ = writeln!(
            out,
            "| {} | {} | {} |",
            escape_md(&c.probe),
            c.status.label_zh(),
            escape_md(&c.message)
        );
    }
    let _ = writeln!(out);

    let _ = writeln!(out, "## 处理顺序");
    let _ = writeln!(out);
    for (idx, rec) in snapshot.recommendations.iter().enumerate() {
        let _ = writeln!(out, "{}. {}", idx + 1, rec);
    }

    out
}

fn append_process_table(out: &mut String, title: &str, processes: &[ProcessSnapshot]) {
    let _ = writeln!(out, "## {title}");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "| 进程 | 角色 | PID | 整机 CPU | 单核 CPU | 私有内存 | 读/秒 | 写/秒 | 句柄 | 线程 |"
    );
    let _ = writeln!(out, "|---|---|---:|---:|---:|---:|---:|---:|---:|---:|");
    for p in processes.iter().take(10) {
        let _ = writeln!(
            out,
            "| {} | {} | {} | {}% | {}% | {} | {} | {} | {} | {} |",
            escape_md(&p.name),
            escape_md(&p.known_role),
            p.process_id,
            format_f64_1(p.cpu_percent_machine),
            format_f64_1(p.cpu_percent_one_core),
            format_bytes(p.private_bytes),
            format_bytes(p.read_bytes_per_second.max(0.0) as u64),
            format_bytes(p.write_bytes_per_second.max(0.0) as u64),
            format_u64_commas(p.handle_count.max(0) as u64),
            format_u64_commas(p.thread_count.max(0) as u64)
        );
    }
    let _ = writeln!(out);
}

fn escape_md(value: &str) -> String {
    value
        .replace("\r\n", " ")
        .replace(['\r', '\n'], " ")
        .replace('|', "\\|")
}
