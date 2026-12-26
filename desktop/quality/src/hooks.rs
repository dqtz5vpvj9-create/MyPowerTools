//! 100-navigation memory-stability hook and 24-hour soak test plan/checkpoint/analyzer.

use crate::json::{JsonObj, JsonValue, parse_jsonl};
use crate::model::{EvidenceSource, MIB, format_mib, within_budget_f64};
use crate::time_util::{now_rfc3339_utc, parse_rfc3339_to_unix_secs};
use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

/// Thresholds for the 100-navigation stress hook.
#[derive(Clone, Debug)]
pub struct NavHookPolicy {
    pub min_navigations: usize,
    pub warmup_navigations: usize,
    pub max_private_growth_mib: f64,
    pub max_slope_kib_per_nav: f64,
    pub max_resident_growth_mib: Option<f64>,
    pub max_final_private_mib: Option<f64>,
}

impl Default for NavHookPolicy {
    fn default() -> Self {
        Self {
            min_navigations: 100,
            warmup_navigations: 10,
            max_private_growth_mib: 10.0,
            max_slope_kib_per_nav: 128.0,
            max_resident_growth_mib: None,
            max_final_private_mib: None,
        }
    }
}

/// One navigation checkpoint recorded by the shell UI harness.
#[derive(Clone, Debug)]
pub struct NavSample {
    pub index: usize,
    pub route: String,
    pub private_commit_bytes: u64,
    pub resident_bytes: u64,
    pub handle_count: Option<u64>,
    pub pids: Vec<u32>,
}

/// Analysis output for the 100-navigation stress hook.
#[derive(Clone, Debug)]
pub struct NavReport {
    pub source: EvidenceSource,
    pub navigation_count: usize,
    pub settled_sample_count: usize,
    pub start_private_bytes: u64,
    pub end_private_bytes: u64,
    pub peak_private_bytes: u64,
    pub private_growth_bytes: i64,
    pub private_slope_kib_per_nav: f64,
    pub start_resident_bytes: u64,
    pub end_resident_bytes: u64,
    pub peak_resident_bytes: u64,
    pub resident_growth_bytes: i64,
    pub process_churn: bool,
    pub issues: Vec<String>,
    pub qualifies_for_release: bool,
    pub passed: bool,
}

impl NavReport {
    pub fn to_json(&self) -> JsonValue {
        JsonObj::new()
            .insert("schema_version", JsonValue::from_u64(1))
            .insert("mode", JsonValue::String("nav-hook".to_owned()))
            .insert(
                "evidence_source",
                JsonValue::String(self.source.as_str().to_owned()),
            )
            .insert(
                "navigation_count",
                JsonValue::from_usize(self.navigation_count),
            )
            .insert(
                "settled_sample_count",
                JsonValue::from_usize(self.settled_sample_count),
            )
            .insert(
                "start_private_bytes",
                JsonValue::from_u64(self.start_private_bytes),
            )
            .insert(
                "end_private_bytes",
                JsonValue::from_u64(self.end_private_bytes),
            )
            .insert(
                "peak_private_bytes",
                JsonValue::from_u64(self.peak_private_bytes),
            )
            .insert(
                "private_growth_bytes",
                JsonValue::from_i64_exact_safe(self.private_growth_bytes),
            )
            .insert(
                "private_slope_kib_per_nav",
                JsonValue::from_f64(self.private_slope_kib_per_nav),
            )
            .insert(
                "start_resident_bytes",
                JsonValue::from_u64(self.start_resident_bytes),
            )
            .insert(
                "end_resident_bytes",
                JsonValue::from_u64(self.end_resident_bytes),
            )
            .insert(
                "peak_resident_bytes",
                JsonValue::from_u64(self.peak_resident_bytes),
            )
            .insert(
                "resident_growth_bytes",
                JsonValue::from_i64_exact_safe(self.resident_growth_bytes),
            )
            .insert("process_churn", JsonValue::Bool(self.process_churn))
            .insert(
                "issues",
                JsonValue::Array(
                    self.issues
                        .iter()
                        .map(|s| JsonValue::String(s.clone()))
                        .collect(),
                ),
            )
            .insert(
                "qualifies_for_release",
                JsonValue::Bool(self.qualifies_for_release),
            )
            .insert("passed", JsonValue::Bool(self.passed))
            .build()
    }
}

trait JsonValueI64Ext {
    fn from_i64_exact_safe(v: i64) -> JsonValue;
}

impl JsonValueI64Ext for JsonValue {
    fn from_i64_exact_safe(v: i64) -> JsonValue {
        JsonValue::Number(v as f64)
    }
}

/// Parses and analyzes a JSON or JSONL stream of navigation checkpoints.
pub fn analyze_nav_file(
    path: &Path,
    policy: &NavHookPolicy,
    require_live: bool,
) -> Result<NavReport, String> {
    let text = fs::read_to_string(path)
        .map_err(|e| format!("failed to read navigation file '{}': {e}", path.display()))?;
    let (source, samples) = parse_nav_stream(&text)?;
    Ok(analyze_nav_samples(&samples, source, policy, require_live))
}

/// Parses either a wrapper JSON object `{ "evidence_source": ..., "steps": [...] }` or JSONL lines.
pub fn parse_nav_stream(text: &str) -> Result<(EvidenceSource, Vec<NavSample>), String> {
    let trimmed = text.trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() {
        return Err("navigation checkpoint input is empty".to_owned());
    }
    if let Ok(doc) = JsonValue::parse_strict(trimmed) {
        if let Some(arr) = doc.get("steps").and_then(JsonValue::as_array) {
            let source = doc
                .get("evidence_source")
                .and_then(JsonValue::as_str)
                .and_then(EvidenceSource::parse)
                .unwrap_or(EvidenceSource::Fixture);
            let mut out = Vec::with_capacity(arr.len());
            for (i, item) in arr.iter().enumerate() {
                out.push(parse_nav_sample(item, i)?);
            }
            return Ok((source, out));
        }
        if let Some(arr) = doc.as_array() {
            let mut out = Vec::with_capacity(arr.len());
            for (i, item) in arr.iter().enumerate() {
                out.push(parse_nav_sample(item, i)?);
            }
            return Ok((EvidenceSource::Fixture, out));
        }
    }
    let lines = parse_jsonl(trimmed).map_err(|e| e.to_string())?;
    let mut source = EvidenceSource::LiveOs;
    let mut out = Vec::with_capacity(lines.len());
    for (i, item) in lines.iter().enumerate() {
        if item
            .get("evidence_source")
            .and_then(JsonValue::as_str)
            .and_then(EvidenceSource::parse)
            != Some(EvidenceSource::LiveOs)
        {
            source = EvidenceSource::Fixture;
        }
        out.push(parse_nav_sample(item, i)?);
    }
    Ok((source, out))
}

fn parse_nav_sample(v: &JsonValue, fallback_index: usize) -> Result<NavSample, String> {
    let index = v
        .get("index")
        .and_then(JsonValue::as_u64)
        .map(|n| n as usize)
        .unwrap_or(fallback_index);
    let route = v
        .get("route")
        .and_then(JsonValue::as_str)
        .unwrap_or("unknown")
        .to_owned();
    let private_commit_bytes = v
        .get("private_commit_bytes")
        .and_then(JsonValue::as_u64)
        .ok_or_else(|| format!("navigation step {index} missing private_commit_bytes"))?;
    let resident_bytes = v
        .get("resident_bytes")
        .and_then(JsonValue::as_u64)
        .ok_or_else(|| format!("navigation step {index} missing resident_bytes"))?;
    let handle_count = v.get("handle_count").and_then(JsonValue::as_u64);
    let pids = v
        .get("pids")
        .and_then(JsonValue::as_array)
        .map(|arr| arr.iter().filter_map(JsonValue::as_u32).collect())
        .unwrap_or_default();
    Ok(NavSample {
        index,
        route,
        private_commit_bytes,
        resident_bytes,
        handle_count,
        pids,
    })
}

/// Evaluates navigation samples for leak trend, total growth, cap, and process stability.
pub fn analyze_nav_samples(
    samples: &[NavSample],
    source: EvidenceSource,
    policy: &NavHookPolicy,
    require_live: bool,
) -> NavReport {
    let mut issues = Vec::new();
    if samples.is_empty() {
        return NavReport {
            source,
            navigation_count: 0,
            settled_sample_count: 0,
            start_private_bytes: 0,
            end_private_bytes: 0,
            peak_private_bytes: 0,
            private_growth_bytes: 0,
            private_slope_kib_per_nav: 0.0,
            start_resident_bytes: 0,
            end_resident_bytes: 0,
            peak_resident_bytes: 0,
            resident_growth_bytes: 0,
            process_churn: false,
            issues: vec!["no navigation samples provided".to_owned()],
            qualifies_for_release: false,
            passed: false,
        };
    }

    if require_live && source != EvidenceSource::LiveOs {
        issues.push("navigation evidence is not live_os".to_owned());
    }
    if samples.len() < policy.min_navigations {
        issues.push(format!(
            "navigation count {} is below required {}",
            samples.len(),
            policy.min_navigations
        ));
    }

    let first_pids: BTreeSet<u32> = samples[0].pids.iter().copied().collect();
    let mut process_churn = false;
    for s in samples {
        let cur: BTreeSet<u32> = s.pids.iter().copied().collect();
        if !first_pids.is_empty() && cur != first_pids {
            process_churn = true;
        }
    }
    if process_churn {
        issues.push("process group churn detected during navigation loop".to_owned());
    }

    let settled = if samples.len() > policy.warmup_navigations + 1 {
        &samples[policy.warmup_navigations..]
    } else {
        samples
    };

    let start_priv = settled[0].private_commit_bytes;
    let end_priv = settled[settled.len() - 1].private_commit_bytes;
    let peak_priv = samples
        .iter()
        .map(|s| s.private_commit_bytes)
        .max()
        .unwrap_or(0);
    let priv_growth = end_priv as i64 - start_priv as i64;

    let start_res = settled[0].resident_bytes;
    let end_res = settled[settled.len() - 1].resident_bytes;
    let peak_res = samples.iter().map(|s| s.resident_bytes).max().unwrap_or(0);
    let res_growth = end_res as i64 - start_res as i64;

    let xs: Vec<f64> = settled.iter().enumerate().map(|(i, _)| i as f64).collect();
    let ys_kib: Vec<f64> = settled
        .iter()
        .map(|s| s.private_commit_bytes as f64 / 1024.0)
        .collect();
    let slope_kib = ols_slope(&xs, &ys_kib);

    let priv_growth_mib = priv_growth as f64 / MIB as f64;
    if priv_growth_mib > policy.max_private_growth_mib + 1e-9 {
        issues.push(format!(
            "private memory grew by {priv_growth_mib:+.2} MiB across settled navigations (limit {:.2} MiB)",
            policy.max_private_growth_mib
        ));
    }
    if slope_kib > policy.max_slope_kib_per_nav + 1e-9 {
        issues.push(format!(
            "private memory slope {slope_kib:+.2} KiB/nav exceeds limit {:.2} KiB/nav",
            policy.max_slope_kib_per_nav
        ));
    }
    if let Some(max_res_mib) = policy.max_resident_growth_mib {
        let res_growth_mib = res_growth as f64 / MIB as f64;
        if res_growth_mib > max_res_mib + 1e-9 {
            issues.push(format!(
                "resident memory grew by {res_growth_mib:+.2} MiB (limit {max_res_mib:.2} MiB)"
            ));
        }
    }
    if let Some(max_final_mib) = policy.max_final_private_mib {
        let final_mib = end_priv as f64 / MIB as f64;
        if final_mib > max_final_mib + 1e-9 {
            issues.push(format!(
                "final private memory {} exceeds limit {max_final_mib:.2} MiB",
                format_mib(end_priv)
            ));
        }
    }

    let passed = issues.is_empty();
    let qualifies_for_release = passed
        && source == EvidenceSource::LiveOs
        && !process_churn
        && samples.len() >= 100;

    NavReport {
        source,
        navigation_count: samples.len(),
        settled_sample_count: settled.len(),
        start_private_bytes: start_priv,
        end_private_bytes: end_priv,
        peak_private_bytes: peak_priv,
        private_growth_bytes: priv_growth,
        private_slope_kib_per_nav: slope_kib,
        start_resident_bytes: start_res,
        end_resident_bytes: end_res,
        peak_resident_bytes: peak_res,
        resident_growth_bytes: res_growth,
        process_churn,
        issues,
        qualifies_for_release,
        passed,
    }
}

/// Configuration for generating or evaluating a 24-hour soak test session.
#[derive(Clone, Debug)]
pub struct SoakPolicy {
    pub min_duration_hours: f64,
    pub max_gap_secs: f64,
    pub max_private_slope_mib_per_hour: f64,
    pub max_resident_slope_mib_per_hour: Option<f64>,
    pub max_cpu_avg_percent: f64,
    pub max_shell_cpu_avg_percent: f64,
    pub max_handle_growth_per_hour: Option<f64>,
    pub sample_interval_secs: f64,
    pub checkpoint_interval_secs: f64,
}

impl Default for SoakPolicy {
    fn default() -> Self {
        Self {
            min_duration_hours: 24.0,
            max_gap_secs: 600.0,
            max_private_slope_mib_per_hour: 0.5,
            max_resident_slope_mib_per_hour: None,
            max_cpu_avg_percent: 1.0,
            max_shell_cpu_avg_percent: 0.1,
            max_handle_growth_per_hour: Some(5.0),
            sample_interval_secs: 60.0,
            checkpoint_interval_secs: 300.0,
        }
    }
}

/// Writes an initial 24-hour soak plan JSON (does NOT start a daemon or timer).
pub fn write_soak_plan(
    output_path: &Path,
    checkpoint_jsonl: &Path,
    policy: &SoakPolicy,
    scenario: &str,
) -> Result<(), String> {
    let plan = JsonObj::new()
        .insert("schema_version", JsonValue::from_u64(1))
        .insert("mode", JsonValue::String("soak-plan".to_owned()))
        .insert("created_at", JsonValue::String(now_rfc3339_utc()))
        .insert("scenario", JsonValue::String(scenario.to_owned()))
        .insert(
            "checkpoint_path",
            JsonValue::String(checkpoint_jsonl.display().to_string()),
        )
        .insert(
            "target_duration_hours",
            JsonValue::from_f64(policy.min_duration_hours),
        )
        .insert(
            "sample_interval_secs",
            JsonValue::from_f64(policy.sample_interval_secs),
        )
        .insert(
            "checkpoint_interval_secs",
            JsonValue::from_f64(policy.checkpoint_interval_secs),
        )
        .insert("max_gap_secs", JsonValue::from_f64(policy.max_gap_secs))
        .insert(
            "max_private_slope_mib_per_hour",
            JsonValue::from_f64(policy.max_private_slope_mib_per_hour),
        )
        .insert(
            "max_cpu_avg_percent",
            JsonValue::from_f64(policy.max_cpu_avg_percent),
        )
        .insert(
            "max_shell_cpu_avg_percent",
            JsonValue::from_f64(policy.max_shell_cpu_avg_percent),
        )
        .insert("background_daemon", JsonValue::Bool(false))
        .insert("persistence", JsonValue::String("caller_owned_file_only".to_owned()))
        .build();
    if let Some(parent) = output_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    fs::write(output_path, format!("{}\n", plan.to_json_pretty())).map_err(|e| e.to_string())
}

/// Appends one validated soak checkpoint JSONL line to `path` (single-shot, non-persistent).
pub fn append_soak_checkpoint(path: &Path, checkpoint: &JsonValue) -> Result<(), String> {
    validate_soak_checkpoint(checkpoint)?;
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| format!("failed to open checkpoint '{}': {e}", path.display()))?;
    writeln!(file, "{}", checkpoint.to_json_compact()).map_err(|e| e.to_string())
}

fn validate_soak_checkpoint(v: &JsonValue) -> Result<(f64, u64, u64), String> {
    let ts = v
        .get("timestamp_secs")
        .and_then(JsonValue::as_f64)
        .or_else(|| {
            v.get("captured_at")
                .and_then(JsonValue::as_str)
                .and_then(parse_rfc3339_to_unix_secs)
        })
        .ok_or_else(|| "soak checkpoint missing valid timestamp_secs or captured_at".to_owned())?;
    let priv_b = v
        .get("desktop_private_commit_bytes")
        .and_then(JsonValue::as_u64)
        .ok_or_else(|| "soak checkpoint missing desktop_private_commit_bytes".to_owned())?;
    let res_b = v
        .get("desktop_resident_bytes")
        .and_then(JsonValue::as_u64)
        .ok_or_else(|| "soak checkpoint missing desktop_resident_bytes".to_owned())?;
    Ok((ts, priv_b, res_b))
}

/// Analysis report for a 24-hour soak test checkpoint stream.
#[derive(Clone, Debug)]
pub struct SoakReport {
    pub source: EvidenceSource,
    pub checkpoint_count: usize,
    pub span_hours: f64,
    pub max_gap_secs: f64,
    pub private_slope_mib_per_hour: f64,
    pub resident_slope_mib_per_hour: f64,
    pub handle_growth_per_hour: Option<f64>,
    pub avg_total_cpu_percent: Option<f64>,
    pub avg_shell_cpu_percent: Option<f64>,
    pub process_churn: bool,
    pub error_count: usize,
    pub issues: Vec<String>,
    pub qualifies_for_release: bool,
    pub passed: bool,
}

impl SoakReport {
    pub fn to_json(&self) -> JsonValue {
        JsonObj::new()
            .insert("schema_version", JsonValue::from_u64(1))
            .insert("mode", JsonValue::String("soak-hook".to_owned()))
            .insert(
                "evidence_source",
                JsonValue::String(self.source.as_str().to_owned()),
            )
            .insert(
                "checkpoint_count",
                JsonValue::from_usize(self.checkpoint_count),
            )
            .insert("span_hours", JsonValue::from_f64(self.span_hours))
            .insert("max_gap_secs", JsonValue::from_f64(self.max_gap_secs))
            .insert(
                "private_slope_mib_per_hour",
                JsonValue::from_f64(self.private_slope_mib_per_hour),
            )
            .insert(
                "resident_slope_mib_per_hour",
                JsonValue::from_f64(self.resident_slope_mib_per_hour),
            )
            .insert(
                "handle_growth_per_hour",
                JsonValue::from_opt_f64(self.handle_growth_per_hour),
            )
            .insert(
                "avg_total_cpu_percent",
                JsonValue::from_opt_f64(self.avg_total_cpu_percent),
            )
            .insert(
                "avg_shell_cpu_percent",
                JsonValue::from_opt_f64(self.avg_shell_cpu_percent),
            )
            .insert("process_churn", JsonValue::Bool(self.process_churn))
            .insert("error_count", JsonValue::from_usize(self.error_count))
            .insert(
                "issues",
                JsonValue::Array(
                    self.issues
                        .iter()
                        .map(|s| JsonValue::String(s.clone()))
                        .collect(),
                ),
            )
            .insert(
                "qualifies_for_release",
                JsonValue::Bool(self.qualifies_for_release),
            )
            .insert("passed", JsonValue::Bool(self.passed))
            .build()
    }
}

/// Analyzes a JSONL or JSON array of 24-hour soak checkpoints.
pub fn analyze_soak_file(
    path: &Path,
    policy: &SoakPolicy,
    require_live: bool,
) -> Result<SoakReport, String> {
    let text = fs::read_to_string(path)
        .map_err(|e| format!("failed to read soak file '{}': {e}", path.display()))?;
    let trimmed = text.trim_start_matches('\u{feff}').trim();
    let entries = if let Ok(doc) = JsonValue::parse_strict(trimmed) {
        if let Some(arr) = doc.get("checkpoints").and_then(JsonValue::as_array) {
            arr.to_vec()
        } else if let Some(arr) = doc.as_array() {
            arr.to_vec()
        } else {
            vec![doc]
        }
    } else {
        parse_jsonl(trimmed).map_err(|e| e.to_string())?
    };

    if entries.len() < 2 {
        return Err("soak analysis requires at least 2 checkpoints".to_owned());
    }

    let mut source = EvidenceSource::LiveOs;
    let mut xs_hours = Vec::with_capacity(entries.len());
    let mut priv_mib = Vec::with_capacity(entries.len());
    let mut res_mib = Vec::with_capacity(entries.len());
    let mut handle_xs = Vec::new();
    let mut handle_ys = Vec::new();
    let mut cpu_vals = Vec::new();
    let mut shell_cpu_vals = Vec::new();
    let mut timestamps = Vec::with_capacity(entries.len());
    let mut first_pids: Option<BTreeSet<u32>> = None;
    let mut process_churn = false;
    let mut error_count = 0usize;
    let mut issues = Vec::new();

    for entry in &entries {
        if entry.get("evidence_source").and_then(JsonValue::as_str) != Some("live_os") {
            source = EvidenceSource::Fixture;
        }
        let (ts, pb, rb) = validate_soak_checkpoint(entry)?;
        timestamps.push(ts);
        priv_mib.push(pb as f64 / MIB as f64);
        res_mib.push(rb as f64 / MIB as f64);
        if let Some(h) = entry.get("handle_count").and_then(JsonValue::as_u64) {
            handle_xs.push(ts);
            handle_ys.push(h as f64);
        }
        if let Some(c) = entry.get("total_cpu_percent").and_then(JsonValue::as_f64) {
            cpu_vals.push(c);
        }
        if let Some(sc) = entry.get("shell_cpu_percent").and_then(JsonValue::as_f64) {
            shell_cpu_vals.push(sc);
        }
        if let Some(ec) = entry.get("error_count").and_then(JsonValue::as_u64) {
            error_count = error_count.saturating_add(ec as usize);
        }
        if let Some(pids_arr) = entry.get("pids").and_then(JsonValue::as_array) {
            let pid_set: BTreeSet<u32> = pids_arr.iter().filter_map(JsonValue::as_u32).collect();
            match &first_pids {
                None => first_pids = Some(pid_set),
                Some(expected) if &pid_set != expected => process_churn = true,
                _ => {}
            }
        }
    }

    let t0 = timestamps[0];
    let mut max_gap = 0.0f64;
    for pair in timestamps.windows(2) {
        let gap = pair[1] - pair[0];
        if gap <= 0.0 {
            issues.push(format!("non-monotonic soak checkpoint gap {gap:.3}s"));
        } else if gap > max_gap {
            max_gap = gap;
        }
    }
    for &t in &timestamps {
        xs_hours.push((t - t0) / 3600.0);
    }
    let span_hours = (timestamps[timestamps.len() - 1] - t0) / 3600.0;
    let priv_slope = ols_slope(&xs_hours, &priv_mib);
    let res_slope = ols_slope(&xs_hours, &res_mib);
    let handle_slope = if handle_xs.len() >= 2 {
        let h_hours: Vec<f64> = handle_xs.iter().map(|t| (t - t0) / 3600.0).collect();
        Some(ols_slope(&h_hours, &handle_ys))
    } else {
        None
    };

    let avg_cpu = if cpu_vals.is_empty() {
        None
    } else {
        Some(cpu_vals.iter().sum::<f64>() / cpu_vals.len() as f64)
    };
    let avg_shell_cpu = if shell_cpu_vals.is_empty() {
        None
    } else {
        Some(shell_cpu_vals.iter().sum::<f64>() / shell_cpu_vals.len() as f64)
    };

    if require_live && source != EvidenceSource::LiveOs {
        issues.push("soak evidence is not live_os".to_owned());
    }
    if span_hours + 1e-6 < policy.min_duration_hours {
        issues.push(format!(
            "soak span {span_hours:.2}h is below required {:.2}h",
            policy.min_duration_hours
        ));
    }
    if max_gap > policy.max_gap_secs + 1e-6 {
        issues.push(format!(
            "soak max checkpoint gap {max_gap:.1}s exceeds {:.1}s",
            policy.max_gap_secs
        ));
    }
    if priv_slope > policy.max_private_slope_mib_per_hour + 1e-9 {
        issues.push(format!(
            "private memory drift {priv_slope:+.3} MiB/h exceeds limit {:.3} MiB/h",
            policy.max_private_slope_mib_per_hour
        ));
    }
    if let (Some(max_res_slope), true) = (
        policy.max_resident_slope_mib_per_hour,
        policy
            .max_resident_slope_mib_per_hour
            .is_some_and(|m| res_slope > m + 1e-9),
    ) {
        issues.push(format!(
            "resident memory drift {res_slope:+.3} MiB/h exceeds limit {max_res_slope:.3} MiB/h"
        ));
    }
    if let (Some(max_h), Some(actual_h)) = (policy.max_handle_growth_per_hour, handle_slope) {
        if actual_h > max_h + 1e-9 {
            issues.push(format!(
                "handle/FD growth {actual_h:+.2}/h exceeds limit {max_h:.2}/h"
            ));
        }
    }
    if let Some(c) = avg_cpu.filter(|&c| !within_budget_f64(c, policy.max_cpu_avg_percent)) {
        issues.push(format!(
            "average total CPU {c:.4}% exceeds budget {:.4}%",
            policy.max_cpu_avg_percent
        ));
    }
    if let Some(sc) =
        avg_shell_cpu.filter(|&sc| !within_budget_f64(sc, policy.max_shell_cpu_avg_percent))
    {
        issues.push(format!(
            "average shell CPU {sc:.4}% exceeds budget {:.4}%",
            policy.max_shell_cpu_avg_percent
        ));
    }
    if process_churn {
        issues.push("process restart/churn detected during soak".to_owned());
    }
    if error_count > 0 {
        issues.push(format!("{error_count} error(s) recorded during soak"));
    }

    let passed = issues.is_empty();
    let qualifies_for_release = passed
        && source == EvidenceSource::LiveOs
        && span_hours + 1e-6 >= 24.0
        && !process_churn
        && error_count == 0;

    Ok(SoakReport {
        source,
        checkpoint_count: entries.len(),
        span_hours,
        max_gap_secs: max_gap,
        private_slope_mib_per_hour: priv_slope,
        resident_slope_mib_per_hour: res_slope,
        handle_growth_per_hour: handle_slope,
        avg_total_cpu_percent: avg_cpu,
        avg_shell_cpu_percent: avg_shell_cpu,
        process_churn,
        error_count,
        issues,
        qualifies_for_release,
        passed,
    })
}

/// Ordinary least squares slope `dy/dx` (returns 0.0 when variance in `x` is zero).
pub fn ols_slope(xs: &[f64], ys: &[f64]) -> f64 {
    let n = xs.len().min(ys.len());
    if n < 2 {
        return 0.0;
    }
    let nf = n as f64;
    let mx = xs.iter().take(n).sum::<f64>() / nf;
    let my = ys.iter().take(n).sum::<f64>() / nf;
    let mut num = 0.0f64;
    let mut den = 0.0f64;
    for (&x, &y) in xs.iter().zip(ys.iter()).take(n) {
        let dx = x - mx;
        num += dx * (y - my);
        den += dx * dx;
    }
    if den.abs() < 1e-18 {
        0.0
    } else {
        num / den
    }
}
