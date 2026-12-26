//! Exact-parity `LagTrendAnalyzer` using Theil-Sen median pairwise slope and positive interval ratio.

#![cfg(feature = "backend")]

use std::collections::HashMap;

use crate::models::{
    DiagnosticDomain, DiagnosticTrend, FindingConfidence, LagDiagnosticSnapshot, LagFinding,
    LagSeverity, RemediationRisk, format_bytes, format_f64_1, format_signed_commas,
};
use crate::time_util::{TICKS_PER_DAY, TICKS_PER_MINUTE, parse_rfc3339_to_ticks};

const MAX_HISTORY_SNAPSHOTS: usize = 8;
const MIN_HISTORY_SNAPSHOTS: usize = 3;
const REQUIRED_POSITIVE_INTERVAL_RATIO: f64 = 2.0 / 3.0;
const HANDLE_WARNING_RATE_PER_HOUR: f64 = 10_000.0;
const HANDLE_CRITICAL_RATE_PER_HOUR: f64 = 50_000.0;
const KERNEL_WARNING_RATE_PER_HOUR: f64 = 128.0 * 1024.0 * 1024.0;
const KERNEL_CRITICAL_RATE_PER_HOUR: f64 = 512.0 * 1024.0 * 1024.0;
const TICKS_PER_HOUR: f64 = 3_600.0 * 10_000_000.0;

pub fn apply(
    mut current: LagDiagnosticSnapshot,
    baseline: Option<&LagDiagnosticSnapshot>,
) -> LagDiagnosticSnapshot {
    let trend = compare(&current, baseline);
    if !trend.available {
        current.trend = Some(trend);
        return current;
    }

    let hours = (trend.baseline_age_minutes / 60.0).max(1.0 / 60.0);
    let handle_rate = trend.system_handle_delta as f64 / hours;
    let kernel_rate = trend.kernel_pool_delta_bytes as f64 / hours;
    if handle_rate >= HANDLE_WARNING_RATE_PER_HOUR || kernel_rate >= KERNEL_WARNING_RATE_PER_HOUR {
        let critical = handle_rate >= HANDLE_CRITICAL_RATE_PER_HOUR
            || kernel_rate >= KERNEL_CRITICAL_RATE_PER_HOUR;
        let mut finding = LagFinding::new(
            if critical {
                LagSeverity::Critical
            } else {
                LagSeverity::Warning
            },
            "kernel-growth-trend",
            "同一次开机内核资源持续增长",
            trend.summary.clone(),
            "保留本次与基线报告；安排重启后继续定点采样，使用 PoolTag、句柄类型和 WPR 定位增长来源。",
            false,
            "",
        );
        finding.domain = DiagnosticDomain::KernelDrivers;
        finding.confidence = FindingConfidence::High;
        finding.score = if critical { 25 } else { 16 };
        finding.remediation_risk = RemediationRisk::RestartRequired;
        finding.causal_chain =
            "同一次开机持续增长 → 排除单次峰值 → 内核对象或驱动池泄漏概率升高".to_string();
        current.findings.push(finding);
        sort_findings(&mut current.findings);
    }

    current.trend = Some(trend);
    current
}

pub fn apply_history(
    mut current: LagDiagnosticSnapshot,
    history: &[LagDiagnosticSnapshot],
) -> LagDiagnosticSnapshot {
    let analysis = analyze_history(&current, history);
    if !analysis.trend.available {
        current.trend = Some(analysis.trend);
        return current;
    }

    current.findings.retain(|f| f.code != "kernel-growth-trend");
    let handle_growth = analysis.handle_positive_ratio >= REQUIRED_POSITIVE_INTERVAL_RATIO
        && analysis.handle_rate_per_hour >= HANDLE_WARNING_RATE_PER_HOUR;
    let kernel_growth = analysis.kernel_positive_ratio >= REQUIRED_POSITIVE_INTERVAL_RATIO
        && analysis.kernel_rate_per_hour >= KERNEL_WARNING_RATE_PER_HOUR;
    if handle_growth || kernel_growth {
        let critical = (handle_growth
            && analysis.handle_rate_per_hour >= HANDLE_CRITICAL_RATE_PER_HOUR)
            || (kernel_growth && analysis.kernel_rate_per_hour >= KERNEL_CRITICAL_RATE_PER_HOUR);
        let mut finding = LagFinding::new(
            if critical {
                LagSeverity::Critical
            } else {
                LagSeverity::Warning
            },
            "kernel-growth-trend",
            "同一次开机内核资源持续增长",
            analysis.trend.summary.clone(),
            "保留本次与历史报告；安排重启后继续定点采样，使用 PoolTag、句柄类型和 WPR 定位增长来源。",
            false,
            "",
        );
        finding.domain = DiagnosticDomain::KernelDrivers;
        finding.confidence = FindingConfidence::High;
        finding.score = if critical { 25 } else { 16 };
        finding.remediation_risk = RemediationRisk::RestartRequired;
        finding.causal_chain =
            "同次开机多点稳健斜率与连续正增长 → 排除单次峰值 → 内核对象或驱动池泄漏概率升高"
                .to_string();
        current.findings.push(finding);
        sort_findings(&mut current.findings);
    }

    current.trend = Some(analysis.trend);
    current
}

pub fn compare(
    current: &LagDiagnosticSnapshot,
    baseline: Option<&LagDiagnosticSnapshot>,
) -> DiagnosticTrend {
    let Some(baseline) = baseline else {
        return unavailable("缺少同一次开机的历史基线。");
    };
    let (Some(cur_ticks), Some(base_ticks)) = (
        parse_rfc3339_to_ticks(&current.captured_at_utc),
        parse_rfc3339_to_ticks(&baseline.captured_at_utc),
    ) else {
        return unavailable("历史快照时间无法解析。");
    };
    let age_ticks = cur_ticks - base_ticks;
    let age_minutes = (age_ticks as f64 / TICKS_PER_MINUTE as f64).max(0.0);
    if age_ticks < 5 * TICKS_PER_MINUTE {
        return DiagnosticTrend {
            available: false,
            baseline_age_minutes: age_minutes,
            system_handle_delta: 0,
            kernel_pool_delta_bytes: 0,
            commit_delta_bytes: 0,
            process_count_delta: 0,
            summary: "历史间隔不足五分钟，暂不推断泄漏趋势。".to_string(),
        };
    }

    let (Some(cur_boot), Some(base_boot)) = (infer_boot_ticks(current), infer_boot_ticks(baseline))
    else {
        return unavailable("开机时间无法可靠推断。");
    };
    if (cur_boot - base_boot).abs() > 3 * TICKS_PER_MINUTE {
        return DiagnosticTrend {
            available: false,
            baseline_age_minutes: age_minutes,
            system_handle_delta: 0,
            kernel_pool_delta_bytes: 0,
            commit_delta_bytes: 0,
            process_count_delta: 0,
            summary: "历史快照来自另一次开机，已作为重启前基线保留。".to_string(),
        };
    }

    let handle_delta = i64::from(current.system_handle_count) - i64::from(baseline.system_handle_count);
    let kernel_delta = saturating_delta(current.kernel_total_bytes, baseline.kernel_total_bytes);
    let commit_delta = saturating_delta(current.commit_total_bytes, baseline.commit_total_bytes);
    let process_delta = current.process_count as i32 - baseline.process_count as i32;
    let hours = (age_minutes / 60.0).max(1.0 / 60.0);
    let handle_rate = (handle_delta as f64 / hours).round() as i64;
    let summary = format!(
        "{} 小时内：System 句柄 {}，内核池 {}，提交 {}，进程 {}；折算句柄增长 {}/小时。",
        format_f64_1(age_minutes / 60.0),
        format_signed_commas(handle_delta),
        format_signed_bytes(kernel_delta),
        format_signed_bytes(commit_delta),
        format_signed_commas(i64::from(process_delta)),
        format_signed_commas(handle_rate),
    );
    DiagnosticTrend {
        available: true,
        baseline_age_minutes: age_minutes,
        system_handle_delta: handle_delta,
        kernel_pool_delta_bytes: kernel_delta,
        commit_delta_bytes: commit_delta,
        process_count_delta: process_delta,
        summary,
    }
}

struct HistoryTrendAnalysis {
    trend: DiagnosticTrend,
    handle_rate_per_hour: f64,
    kernel_rate_per_hour: f64,
    handle_positive_ratio: f64,
    kernel_positive_ratio: f64,
}

fn analyze_history(
    current: &LagDiagnosticSnapshot,
    history: &[LagDiagnosticSnapshot],
) -> HistoryTrendAnalysis {
    let Some(cur_ctx) = current.system_context.as_ref() else {
        return unavailable_history("当前用户空闲状态未采集，无法建立同状态趋势。");
    };
    let Some(cur_ticks) = parse_rfc3339_to_ticks(&current.captured_at_utc) else {
        return unavailable_history("当前快照时间无法解析。");
    };
    let Some(cur_boot) = infer_boot_ticks(current) else {
        return unavailable_history("当前开机时间无法可靠推断。");
    };

    let mut dedup: HashMap<i64, &LagDiagnosticSnapshot> = HashMap::new();
    for item in history {
        let Some(ticks) = parse_rfc3339_to_ticks(&item.captured_at_utc) else {
            continue;
        };
        if ticks >= cur_ticks {
            continue;
        }
        let Some(boot) = infer_boot_ticks(item) else {
            continue;
        };
        if (boot - cur_boot).abs() > 3 * TICKS_PER_MINUTE {
            continue;
        }
        if !has_similar_sample_duration(item, current) {
            continue;
        }
        if item.system_context.as_ref().map(|c| c.is_user_idle) != Some(cur_ctx.is_user_idle) {
            continue;
        }
        dedup.insert(ticks, item);
    }

    let mut eligible: Vec<(i64, &LagDiagnosticSnapshot)> = dedup.into_iter().collect();
    eligible.sort_by_key(|(t, _)| std::cmp::Reverse(*t));
    eligible.truncate(MAX_HISTORY_SNAPSHOTS);
    if eligible.len() < MIN_HISTORY_SNAPSHOTS {
        return unavailable_history(format!(
            "有效历史快照仅 {} 个；至少需要 {} 个同次开机、同空闲状态样本。",
            eligible.len(),
            MIN_HISTORY_SNAPSHOTS
        ));
    }

    eligible.push((cur_ticks, current));
    eligible.sort_by_key(|(t, _)| *t);

    let span_ticks = eligible[eligible.len() - 1].0 - eligible[0].0;
    let span_minutes = (span_ticks as f64 / TICKS_PER_MINUTE as f64).max(0.0);
    if span_ticks < 15 * TICKS_PER_MINUTE {
        return unavailable_history(format!(
            "有效样本跨度 {} 分钟；至少需要 15 分钟。",
            format_f64_1(span_minutes)
        ));
    }

    let handle_rate = median_pairwise_slope(&eligible, |s| f64::from(s.system_handle_count));
    let kernel_rate = median_pairwise_slope(&eligible, |s| s.kernel_total_bytes as f64);
    let commit_rate = median_pairwise_slope(&eligible, |s| s.commit_total_bytes as f64);
    let process_rate = median_pairwise_slope(&eligible, |s| f64::from(s.process_count));
    let handle_pos = count_positive_intervals(&eligible, |s| f64::from(s.system_handle_count));
    let kernel_pos = count_positive_intervals(&eligible, |s| s.kernel_total_bytes as f64);
    let interval_count = eligible.len() - 1;
    let handle_pos_ratio = handle_pos as f64 / interval_count as f64;
    let kernel_pos_ratio = kernel_pos as f64 / interval_count as f64;

    let oldest = eligible[0].1;
    let handle_delta =
        i64::from(current.system_handle_count) - i64::from(oldest.system_handle_count);
    let kernel_delta = saturating_delta(current.kernel_total_bytes, oldest.kernel_total_bytes);
    let commit_delta = saturating_delta(current.commit_total_bytes, oldest.commit_total_bytes);
    let process_delta = current.process_count as i32 - oldest.process_count as i32;

    let summary = format!(
        "{} 个样本覆盖 {:.0} 分钟；稳健增长率：System 句柄 {}/小时，内核池 {}，提交 {}，进程 {}/小时；句柄正增长区间 {}/{}，内核池正增长区间 {}/{}。",
        eligible.len(),
        span_minutes,
        format_signed_commas(handle_rate.round() as i64),
        format_signed_rate(kernel_rate),
        format_signed_rate(commit_rate),
        format_signed_f64_1(process_rate),
        handle_pos,
        interval_count,
        kernel_pos,
        interval_count,
    );

    HistoryTrendAnalysis {
        trend: DiagnosticTrend {
            available: true,
            baseline_age_minutes: span_minutes,
            system_handle_delta: handle_delta,
            kernel_pool_delta_bytes: kernel_delta,
            commit_delta_bytes: commit_delta,
            process_count_delta: process_delta,
            summary,
        },
        handle_rate_per_hour: handle_rate,
        kernel_rate_per_hour: kernel_rate,
        handle_positive_ratio: handle_pos_ratio,
        kernel_positive_ratio: kernel_pos_ratio,
    }
}

fn unavailable(summary: impl Into<String>) -> DiagnosticTrend {
    DiagnosticTrend {
        available: false,
        baseline_age_minutes: 0.0,
        system_handle_delta: 0,
        kernel_pool_delta_bytes: 0,
        commit_delta_bytes: 0,
        process_count_delta: 0,
        summary: summary.into(),
    }
}

fn unavailable_history(summary: impl Into<String>) -> HistoryTrendAnalysis {
    HistoryTrendAnalysis {
        trend: unavailable(summary),
        handle_rate_per_hour: 0.0,
        kernel_rate_per_hour: 0.0,
        handle_positive_ratio: 0.0,
        kernel_positive_ratio: 0.0,
    }
}

fn infer_boot_ticks(snapshot: &LagDiagnosticSnapshot) -> Option<i64> {
    if !snapshot.uptime_days.is_finite() || snapshot.uptime_days < 0.0 {
        return None;
    }
    let captured = parse_rfc3339_to_ticks(&snapshot.captured_at_utc)?;
    let uptime_ticks = (snapshot.uptime_days * TICKS_PER_DAY as f64) as i64;
    Some(captured.saturating_sub(uptime_ticks))
}

fn has_similar_sample_duration(
    candidate: &LagDiagnosticSnapshot,
    current: &LagDiagnosticSnapshot,
) -> bool {
    if !candidate.sample_seconds.is_finite()
        || !current.sample_seconds.is_finite()
        || candidate.sample_seconds <= 0.0
        || current.sample_seconds <= 0.0
    {
        return false;
    }
    let max_d = candidate.sample_seconds.max(current.sample_seconds);
    (candidate.sample_seconds - current.sample_seconds).abs() / max_d <= 0.5
}

fn median_pairwise_slope(
    samples: &[(i64, &LagDiagnosticSnapshot)],
    value_of: impl Fn(&LagDiagnosticSnapshot) -> f64,
) -> f64 {
    let mut slopes = Vec::new();
    for left in 0..samples.len().saturating_sub(1) {
        for right in (left + 1)..samples.len() {
            let elapsed_hours = (samples[right].0 - samples[left].0) as f64 / TICKS_PER_HOUR;
            if elapsed_hours > 0.0 {
                slopes.push((value_of(samples[right].1) - value_of(samples[left].1)) / elapsed_hours);
            }
        }
    }
    if slopes.is_empty() {
        return 0.0;
    }
    slopes.sort_by(|a, b| a.total_cmp(b));
    let mid = slopes.len() / 2;
    if slopes.len() % 2 == 0 {
        (slopes[mid - 1] + slopes[mid]) / 2.0
    } else {
        slopes[mid]
    }
}

fn count_positive_intervals(
    samples: &[(i64, &LagDiagnosticSnapshot)],
    value_of: impl Fn(&LagDiagnosticSnapshot) -> f64,
) -> usize {
    samples
        .windows(2)
        .filter(|w| value_of(w[1].1) > value_of(w[0].1))
        .count()
}

fn saturating_delta(current: u64, baseline: u64) -> i64 {
    if current >= baseline {
        (current - baseline).min(i64::MAX as u64) as i64
    } else {
        let neg = baseline - current;
        if neg > i64::MAX as u64 {
            i64::MIN
        } else {
            -(neg as i64)
        }
    }
}

fn format_signed_bytes(value: i64) -> String {
    if value == 0 {
        return "0 B".to_string();
    }
    let prefix = if value > 0 { "+" } else { "-" };
    format!("{prefix}{}", format_bytes(value.unsigned_abs()))
}

fn format_signed_rate(bytes_per_hour: f64) -> String {
    if bytes_per_hour.abs() < 0.5 || !bytes_per_hour.is_finite() {
        return "0 B/小时".to_string();
    }
    let prefix = if bytes_per_hour > 0.0 { "+" } else { "-" };
    let mag = bytes_per_hour.abs().min(u64::MAX as f64).round() as u64;
    format!("{prefix}{}/小时", format_bytes(mag))
}

fn format_signed_f64_1(value: f64) -> String {
    if !value.is_finite() || value.abs() < 0.05 {
        return "0".to_string();
    }
    let prefix = if value > 0.0 { "+" } else { "" };
    format!("{prefix}{}", format_f64_1(value))
}

pub fn sort_findings(findings: &mut [LagFinding]) {
    findings.sort_by(|a, b| b.severity.cmp(&a.severity).then_with(|| b.score.cmp(&a.score)));
}
