//! A/B performance comparison harness between baseline and candidate measurement reports.

use crate::json::{JsonObj, JsonValue};
use crate::model::MIB;
use std::collections::{BTreeMap, BTreeSet};

/// Policy thresholds controlling whether an A/B candidate regresses against baseline.
#[derive(Clone, Debug, PartialEq)]
pub struct ComparePolicy {
    pub max_private_regression_mib: Option<f64>,
    pub max_private_regression_percent: Option<f64>,
    pub max_resident_regression_mib: Option<f64>,
    pub max_cpu_regression_percent: Option<f64>,
    pub require_matching_scenario: bool,
    pub require_matching_platform: bool,
    pub require_release_qualified: bool,
}

impl Default for ComparePolicy {
    fn default() -> Self {
        Self {
            max_private_regression_mib: Some(0.0),
            max_private_regression_percent: None,
            max_resident_regression_mib: None,
            max_cpu_regression_percent: Some(0.0),
            require_matching_scenario: true,
            require_matching_platform: true,
            require_release_qualified: true,
        }
    }
}

/// Delta metrics for a named bucket or binary.
#[derive(Clone, Debug, PartialEq)]
pub struct MetricDelta {
    pub name: String,
    pub baseline_private_bytes: Option<u64>,
    pub candidate_private_bytes: Option<u64>,
    pub private_delta_bytes: Option<i64>,
    pub private_delta_percent: Option<f64>,
    pub baseline_resident_bytes: Option<u64>,
    pub candidate_resident_bytes: Option<u64>,
    pub resident_delta_bytes: Option<i64>,
    pub baseline_cpu_percent: Option<f64>,
    pub candidate_cpu_percent: Option<f64>,
    pub cpu_delta_percent: Option<f64>,
}

impl MetricDelta {
    pub fn to_json(&self) -> JsonValue {
        JsonObj::new()
            .insert("name", JsonValue::String(self.name.clone()))
            .insert(
                "baseline_private_bytes",
                JsonValue::from_opt_u64(self.baseline_private_bytes),
            )
            .insert(
                "candidate_private_bytes",
                JsonValue::from_opt_u64(self.candidate_private_bytes),
            )
            .insert(
                "private_delta_bytes",
                JsonValue::from_opt_i64(self.private_delta_bytes),
            )
            .insert(
                "private_delta_mib",
                JsonValue::from_opt_f64(self.private_delta_bytes.map(|d| d as f64 / MIB as f64)),
            )
            .insert(
                "private_delta_percent",
                JsonValue::from_opt_f64(self.private_delta_percent),
            )
            .insert(
                "baseline_resident_bytes",
                JsonValue::from_opt_u64(self.baseline_resident_bytes),
            )
            .insert(
                "candidate_resident_bytes",
                JsonValue::from_opt_u64(self.candidate_resident_bytes),
            )
            .insert(
                "resident_delta_bytes",
                JsonValue::from_opt_i64(self.resident_delta_bytes),
            )
            .insert(
                "resident_delta_mib",
                JsonValue::from_opt_f64(self.resident_delta_bytes.map(|d| d as f64 / MIB as f64)),
            )
            .insert(
                "baseline_cpu_percent",
                JsonValue::from_opt_f64(self.baseline_cpu_percent),
            )
            .insert(
                "candidate_cpu_percent",
                JsonValue::from_opt_f64(self.candidate_cpu_percent),
            )
            .insert(
                "cpu_delta_percent",
                JsonValue::from_opt_f64(self.cpu_delta_percent),
            )
            .build()
    }
}

/// Complete A/B comparison result.
#[derive(Clone, Debug)]
pub struct CompareReport {
    pub platform: String,
    pub scenario: String,
    pub desktop_delta: MetricDelta,
    pub bucket_deltas: Vec<MetricDelta>,
    pub binary_deltas: Vec<MetricDelta>,
    pub regressions: Vec<String>,
    pub warnings: Vec<String>,
    pub passed: bool,
}

impl CompareReport {
    pub fn to_json(&self) -> JsonValue {
        JsonObj::new()
            .insert("schema_version", JsonValue::from_u64(1))
            .insert("mode", JsonValue::String("compare".to_owned()))
            .insert("platform", JsonValue::String(self.platform.clone()))
            .insert("scenario", JsonValue::String(self.scenario.clone()))
            .insert("desktop", self.desktop_delta.to_json())
            .insert(
                "buckets",
                JsonValue::Array(self.bucket_deltas.iter().map(MetricDelta::to_json).collect()),
            )
            .insert(
                "binaries",
                JsonValue::Array(self.binary_deltas.iter().map(MetricDelta::to_json).collect()),
            )
            .insert(
                "regressions",
                JsonValue::Array(
                    self.regressions
                        .iter()
                        .map(|s| JsonValue::String(s.clone()))
                        .collect(),
                ),
            )
            .insert(
                "warnings",
                JsonValue::Array(
                    self.warnings
                        .iter()
                        .map(|s| JsonValue::String(s.clone()))
                        .collect(),
                ),
            )
            .insert("passed", JsonValue::Bool(self.passed))
            .build()
    }

    pub fn to_markdown(&self) -> String {
        let mut md = String::new();
        md.push_str(&format!(
            "# A/B Performance Comparison ({} / {})\n\n",
            self.platform, self.scenario
        ));
        md.push_str(&format!(
            "Verdict: **{}**\n\n",
            if self.passed { "PASS" } else { "FAIL" }
        ));
        md.push_str("| Group | Base Private | Cand Private | Δ Private | Base Resident | Cand Resident | Δ CPU (1-core) |\n");
        md.push_str("|---|---:|---:|---:|---:|---:|---:|\n");
        let fmt_mib_opt = |b: Option<u64>| {
            b.map(|v| format!("{:.2} MiB", v as f64 / MIB as f64))
                .unwrap_or_else(|| "n/a".to_owned())
        };
        let fmt_dmib = |d: Option<i64>| {
            d.map(|v| format!("{:+.2} MiB", v as f64 / MIB as f64))
                .unwrap_or_else(|| "n/a".to_owned())
        };
        let fmt_dcpu = |d: Option<f64>| {
            d.map(|v| format!("{v:+.3}%"))
                .unwrap_or_else(|| "n/a".to_owned())
        };
        for row in std::iter::once(&self.desktop_delta).chain(self.bucket_deltas.iter()) {
            md.push_str(&format!(
                "| {} | {} | {} | {} | {} | {} | {} |\n",
                row.name,
                fmt_mib_opt(row.baseline_private_bytes),
                fmt_mib_opt(row.candidate_private_bytes),
                fmt_dmib(row.private_delta_bytes),
                fmt_mib_opt(row.baseline_resident_bytes),
                fmt_mib_opt(row.candidate_resident_bytes),
                fmt_dcpu(row.cpu_delta_percent),
            ));
        }
        if !self.regressions.is_empty() {
            md.push_str("\n## Regressions\n");
            for r in &self.regressions {
                md.push_str(&format!("- {r}\n"));
            }
        }
        if !self.warnings.is_empty() {
            md.push_str("\n## Warnings\n");
            for w in &self.warnings {
                md.push_str(&format!("- {w}\n"));
            }
        }
        md
    }
}

/// Compares two serialized `MeasurementReport` JSON documents.
pub fn compare_reports(
    baseline: &JsonValue,
    candidate: &JsonValue,
    policy: &ComparePolicy,
) -> Result<CompareReport, String> {
    let base_platform = baseline
        .get("platform")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| "baseline missing 'platform'".to_owned())?;
    let cand_platform = candidate
        .get("platform")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| "candidate missing 'platform'".to_owned())?;
    let base_scenario = baseline
        .get("scenario")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| "baseline missing 'scenario'".to_owned())?;
    let cand_scenario = candidate
        .get("scenario")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| "candidate missing 'scenario'".to_owned())?;

    let mut regressions = Vec::new();
    let mut warnings = Vec::new();

    if policy.require_matching_platform && base_platform != cand_platform {
        return Err(format!(
            "platform mismatch: baseline={base_platform}, candidate={cand_platform}"
        ));
    }
    if policy.require_matching_scenario && base_scenario != cand_scenario {
        return Err(format!(
            "scenario mismatch: baseline={base_scenario}, candidate={cand_scenario}"
        ));
    }

    let base_arch = baseline.get("architecture").and_then(JsonValue::as_str);
    let cand_arch = candidate.get("architecture").and_then(JsonValue::as_str);
    if let Some((a, b)) = base_arch.zip(cand_arch).filter(|(a, b)| a != b) {
        warnings.push(format!("architecture differs: baseline={a}, candidate={b}"));
    }

    if policy.require_release_qualified {
        if baseline.get("qualifies_for_release").and_then(JsonValue::as_bool) != Some(true) {
            regressions.push("baseline report does not qualify for release acceptance".to_owned());
        }
        if candidate.get("qualifies_for_release").and_then(JsonValue::as_bool) != Some(true) {
            regressions.push("candidate report does not qualify for release acceptance".to_owned());
        }
    }

    let base_priv = baseline
        .get("desktop_private_commit_bytes")
        .and_then(JsonValue::as_u64);
    let cand_priv = candidate
        .get("desktop_private_commit_bytes")
        .and_then(JsonValue::as_u64);
    let base_res = baseline
        .get("desktop_resident_bytes")
        .and_then(JsonValue::as_u64);
    let cand_res = candidate
        .get("desktop_resident_bytes")
        .and_then(JsonValue::as_u64);
    let base_cpu = baseline.get("total_cpu_percent").and_then(JsonValue::as_f64);
    let cand_cpu = candidate
        .get("total_cpu_percent")
        .and_then(JsonValue::as_f64);

    let desktop_delta = build_delta("desktop", base_priv, cand_priv, base_res, cand_res, base_cpu, cand_cpu);

    if let Some(max_mib) = policy.max_private_regression_mib {
        match desktop_delta.private_delta_bytes {
            Some(delta_bytes) => {
                let delta_mib = delta_bytes as f64 / MIB as f64;
                if delta_mib > max_mib + 1e-9 {
                    regressions.push(format!(
                        "desktop private memory regressed by {delta_mib:+.2} MiB (limit {max_mib:+.2} MiB)"
                    ));
                }
            }
            None => regressions.push("desktop private memory delta is incomplete".to_owned()),
        }
    }
    if let (Some(max_pct), Some(pct)) = (
        policy.max_private_regression_percent,
        desktop_delta.private_delta_percent,
    ) {
        if pct > max_pct + 1e-9 {
            regressions.push(format!(
                "desktop private memory regressed by {pct:+.2}% (limit {max_pct:+.2}%)"
            ));
        }
    }
    if let (Some(max_res_mib), Some(delta_bytes)) = (
        policy.max_resident_regression_mib,
        desktop_delta.resident_delta_bytes,
    ) {
        let delta_mib = delta_bytes as f64 / MIB as f64;
        if delta_mib > max_res_mib + 1e-9 {
            regressions.push(format!(
                "desktop resident memory regressed by {delta_mib:+.2} MiB (limit {max_res_mib:+.2} MiB)"
            ));
        }
    }
    if let Some(max_cpu) = policy.max_cpu_regression_percent {
        match desktop_delta.cpu_delta_percent {
            Some(dc) if dc > max_cpu + 1e-9 => {
                regressions.push(format!(
                    "desktop single-core CPU regressed by {dc:+.4}% (limit {max_cpu:+.4}%)"
                ));
            }
            None => regressions.push("desktop CPU delta is incomplete".to_owned()),
            _ => {}
        }
    }

    let mut bucket_deltas = Vec::new();
    for bucket in ["shell", "background", "webview", "third_party"] {
        let bb = baseline.get("buckets").and_then(|o| o.get(bucket));
        let cb = candidate.get("buckets").and_then(|o| o.get(bucket));
        bucket_deltas.push(build_delta(
            bucket,
            bb.and_then(|o| o.get("private_commit_bytes")).and_then(JsonValue::as_u64),
            cb.and_then(|o| o.get("private_commit_bytes")).and_then(JsonValue::as_u64),
            bb.and_then(|o| o.get("resident_bytes")).and_then(JsonValue::as_u64),
            cb.and_then(|o| o.get("resident_bytes")).and_then(JsonValue::as_u64),
            bb.and_then(|o| o.get("total_cpu_percent")).and_then(JsonValue::as_f64),
            cb.and_then(|o| o.get("total_cpu_percent")).and_then(JsonValue::as_f64),
        ));
    }

    let base_bins = aggregate_by_binary(baseline);
    let cand_bins = aggregate_by_binary(candidate);
    let all_names: BTreeSet<String> = base_bins.keys().chain(cand_bins.keys()).cloned().collect();
    let binary_deltas = all_names
        .into_iter()
        .map(|name| {
            let b = base_bins.get(&name);
            let c = cand_bins.get(&name);
            build_delta(
                &name,
                b.and_then(|t| t.0),
                c.and_then(|t| t.0),
                b.and_then(|t| t.1),
                c.and_then(|t| t.1),
                b.and_then(|t| t.2),
                c.and_then(|t| t.2),
            )
        })
        .collect();

    let passed = regressions.is_empty();
    Ok(CompareReport {
        platform: cand_platform.to_owned(),
        scenario: cand_scenario.to_owned(),
        desktop_delta,
        bucket_deltas,
        binary_deltas,
        regressions,
        warnings,
        passed,
    })
}

fn build_delta(
    name: &str,
    base_priv: Option<u64>,
    cand_priv: Option<u64>,
    base_res: Option<u64>,
    cand_res: Option<u64>,
    base_cpu: Option<f64>,
    cand_cpu: Option<f64>,
) -> MetricDelta {
    let private_delta_bytes = match (base_priv, cand_priv) {
        (Some(a), Some(b)) => Some(b as i64 - a as i64),
        _ => None,
    };
    let private_delta_percent = match (base_priv, private_delta_bytes) {
        (Some(a), Some(d)) if a > 0 => Some(d as f64 / a as f64 * 100.0),
        _ => None,
    };
    let resident_delta_bytes = match (base_res, cand_res) {
        (Some(a), Some(b)) => Some(b as i64 - a as i64),
        _ => None,
    };
    let cpu_delta_percent = match (base_cpu, cand_cpu) {
        (Some(a), Some(b)) => Some(b - a),
        _ => None,
    };
    MetricDelta {
        name: name.to_owned(),
        baseline_private_bytes: base_priv,
        candidate_private_bytes: cand_priv,
        private_delta_bytes,
        private_delta_percent,
        baseline_resident_bytes: base_res,
        candidate_resident_bytes: cand_res,
        resident_delta_bytes,
        baseline_cpu_percent: base_cpu,
        candidate_cpu_percent: cand_cpu,
        cpu_delta_percent,
    }
}

fn aggregate_by_binary(
    report: &JsonValue,
) -> BTreeMap<String, (Option<u64>, Option<u64>, Option<f64>)> {
    let mut out: BTreeMap<String, (Option<u64>, Option<u64>, Option<f64>)> = BTreeMap::new();
    let Some(procs) = report.get("processes").and_then(JsonValue::as_array) else {
        return out;
    };
    for p in procs {
        let Some(raw_name) = p.get("name").and_then(JsonValue::as_str) else {
            continue;
        };
        let key = crate::model::canonical_binary_name(raw_name).to_ascii_lowercase();
        let priv_b = p.get("private_commit_bytes").and_then(JsonValue::as_u64);
        let res_b = p.get("resident_bytes").and_then(JsonValue::as_u64);
        let cpu = p.get("total_cpu_percent").and_then(JsonValue::as_f64);
        let entry = out.entry(key).or_insert((Some(0), Some(0), Some(0.0)));
        entry.0 = match (entry.0, priv_b) {
            (Some(a), Some(b)) => Some(a.saturating_add(b)),
            _ => None,
        };
        entry.1 = match (entry.1, res_b) {
            (Some(a), Some(b)) => Some(a.saturating_add(b)),
            _ => None,
        };
        entry.2 = match (entry.2, cpu) {
            (Some(a), Some(b)) => Some(a + b),
            _ => None,
        };
    }
    out
}
