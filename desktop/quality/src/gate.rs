//! Combined production quality gate evaluator enforcing real evidence across profiles.

use crate::json::{JsonObj, JsonValue};
use std::fs;
use std::path::PathBuf;

/// Gate enforcement profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GateProfile {
    CiOffline,
    WindowsRelease,
    MacOsRelease,
    FullRelease,
}

impl GateProfile {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "ci-offline" | "ci_offline" | "ci" => Some(Self::CiOffline),
            "windows-release" | "windows_release" | "windows" => Some(Self::WindowsRelease),
            "macos-release" | "macos_release" | "macos" => Some(Self::MacOsRelease),
            "full-release" | "full_release" | "full" => Some(Self::FullRelease),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::CiOffline => "ci-offline",
            Self::WindowsRelease => "windows-release",
            Self::MacOsRelease => "macos-release",
            Self::FullRelease => "full-release",
        }
    }
}

/// Inputs supplying real evidence JSON paths to `evaluate_gate`.
#[derive(Clone, Debug, Default)]
pub struct GateInputs {
    pub profile: Option<GateProfile>,
    pub workspace_report: Option<PathBuf>,
    pub release_audit: Option<PathBuf>,
    pub idle_baseline: Option<PathBuf>,
    pub shell_visible: Option<PathBuf>,
    pub shell_hidden: Option<PathBuf>,
    pub shell_closed: Option<PathBuf>,
    pub webview_active: Option<PathBuf>,
    pub ab_compare: Option<PathBuf>,
    pub nav_100: Option<PathBuf>,
    pub soak_24h: Option<PathBuf>,
    pub allow_diagnostic: bool,
}

/// Status of one gate check item.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckStatus {
    Pass,
    Fail,
    Incomplete,
    Skipped,
}

impl CheckStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Fail => "fail",
            Self::Incomplete => "incomplete",
            Self::Skipped => "skipped",
        }
    }
}

/// One line item in the combined quality gate report.
#[derive(Clone, Debug)]
pub struct GateCheckItem {
    pub id: String,
    pub required: bool,
    pub status: CheckStatus,
    pub detail: String,
    pub evidence_path: Option<String>,
}

impl GateCheckItem {
    pub fn to_json(&self) -> JsonValue {
        JsonObj::new()
            .insert("id", JsonValue::String(self.id.clone()))
            .insert("required", JsonValue::Bool(self.required))
            .insert("status", JsonValue::String(self.status.as_str().to_owned()))
            .insert("detail", JsonValue::String(self.detail.clone()))
            .insert(
                "evidence_path",
                JsonValue::from_opt_str(self.evidence_path.as_deref()),
            )
            .build()
    }
}

/// Overall gate evaluation result.
#[derive(Clone, Debug)]
pub struct GateReport {
    pub profile: GateProfile,
    pub allow_diagnostic: bool,
    pub checks: Vec<GateCheckItem>,
    pub passed: bool,
}

impl GateReport {
    pub fn to_json(&self) -> JsonValue {
        JsonObj::new()
            .insert("schema_version", JsonValue::from_u64(1))
            .insert("mode", JsonValue::String("gate".to_owned()))
            .insert(
                "profile",
                JsonValue::String(self.profile.as_str().to_owned()),
            )
            .insert("allow_diagnostic", JsonValue::Bool(self.allow_diagnostic))
            .insert(
                "checks",
                JsonValue::Array(self.checks.iter().map(GateCheckItem::to_json).collect()),
            )
            .insert("passed", JsonValue::Bool(self.passed))
            .build()
    }
}

/// Evaluates all supplied evidence reports against the requested gate profile.
pub fn evaluate_gate(inputs: &GateInputs) -> GateReport {
    let profile = inputs.profile.unwrap_or(GateProfile::CiOffline);
    let require_live = !inputs.allow_diagnostic;
    let is_release = !matches!(profile, GateProfile::CiOffline);

    let mut checks = Vec::new();
    checks.push(check_simple_report(
        "G1-workspace-hygiene",
        true,
        inputs.workspace_report.as_ref(),
        "passed",
        None,
    ));
    checks.push(check_simple_report(
        "G2-release-audit-no-dotnet",
        is_release,
        inputs.release_audit.as_ref(),
        "passed",
        Some("dotnet_clean"),
    ));
    checks.push(check_evidence_report(
        "G3-idle-baseline",
        is_release,
        inputs.idle_baseline.as_ref(),
        require_live,
        matches!(profile, GateProfile::MacOsRelease | GateProfile::FullRelease),
    ));
    checks.push(check_evidence_report(
        "G4-shell-visible",
        is_release,
        inputs.shell_visible.as_ref(),
        require_live,
        false,
    ));
    checks.push(check_evidence_report(
        "G5-shell-hidden",
        is_release,
        inputs.shell_hidden.as_ref(),
        require_live,
        matches!(profile, GateProfile::MacOsRelease | GateProfile::FullRelease),
    ));
    checks.push(check_evidence_report(
        "G6-shell-closed",
        matches!(profile, GateProfile::MacOsRelease | GateProfile::FullRelease),
        inputs.shell_closed.as_ref(),
        require_live,
        matches!(profile, GateProfile::MacOsRelease | GateProfile::FullRelease),
    ));
    checks.push(check_evidence_report(
        "G7-webview-breakdown",
        false,
        inputs.webview_active.as_ref(),
        require_live,
        false,
    ));
    checks.push(check_simple_report(
        "G8-ab-compare",
        false,
        inputs.ab_compare.as_ref(),
        "passed",
        None,
    ));
    checks.push(check_evidence_report(
        "G9-navigation-100",
        is_release,
        inputs.nav_100.as_ref(),
        require_live,
        false,
    ));
    checks.push(check_evidence_report(
        "G10-soak-24h",
        matches!(profile, GateProfile::FullRelease),
        inputs.soak_24h.as_ref(),
        require_live,
        false,
    ));

    let passed = checks
        .iter()
        .all(|c| !c.required || c.status == CheckStatus::Pass);

    GateReport {
        profile,
        allow_diagnostic: inputs.allow_diagnostic,
        checks,
        passed,
    }
}

fn check_simple_report(
    id: &str,
    required: bool,
    path: Option<&PathBuf>,
    pass_field: &str,
    extra_bool_field: Option<&str>,
) -> GateCheckItem {
    let Some(p) = path else {
        return GateCheckItem {
            id: id.to_owned(),
            required,
            status: if required {
                CheckStatus::Incomplete
            } else {
                CheckStatus::Skipped
            },
            detail: if required {
                "required evidence report not supplied".to_owned()
            } else {
                "optional report omitted".to_owned()
            },
            evidence_path: None,
        };
    };
    let path_str = p.display().to_string();
    let Ok(text) = fs::read_to_string(p) else {
        return GateCheckItem {
            id: id.to_owned(),
            required,
            status: CheckStatus::Fail,
            detail: format!("failed to read report '{path_str}'"),
            evidence_path: Some(path_str),
        };
    };
    let Ok(json) = JsonValue::parse(&text) else {
        return GateCheckItem {
            id: id.to_owned(),
            required,
            status: CheckStatus::Fail,
            detail: format!("invalid JSON in report '{path_str}'"),
            evidence_path: Some(path_str),
        };
    };
    let ok = json.get(pass_field).and_then(JsonValue::as_bool) == Some(true);
    let extra_ok = extra_bool_field
        .map(|k| json.get(k).and_then(JsonValue::as_bool) == Some(true))
        .unwrap_or(true);
    if ok && extra_ok {
        GateCheckItem {
            id: id.to_owned(),
            required,
            status: CheckStatus::Pass,
            detail: "check passed".to_owned(),
            evidence_path: Some(path_str),
        }
    } else {
        GateCheckItem {
            id: id.to_owned(),
            required,
            status: CheckStatus::Fail,
            detail: format!("{pass_field}={ok}, extra_ok={extra_ok}"),
            evidence_path: Some(path_str),
        }
    }
}

fn check_evidence_report(
    id: &str,
    required: bool,
    path: Option<&PathBuf>,
    require_live: bool,
    require_mac_120s: bool,
) -> GateCheckItem {
    let Some(p) = path else {
        return GateCheckItem {
            id: id.to_owned(),
            required,
            status: if required {
                CheckStatus::Incomplete
            } else {
                CheckStatus::Skipped
            },
            detail: if required {
                "required live evidence report not supplied".to_owned()
            } else {
                "optional evidence report omitted".to_owned()
            },
            evidence_path: None,
        };
    };
    let path_str = p.display().to_string();
    let Ok(text) = fs::read_to_string(p) else {
        return GateCheckItem {
            id: id.to_owned(),
            required,
            status: CheckStatus::Fail,
            detail: format!("failed to read report '{path_str}'"),
            evidence_path: Some(path_str),
        };
    };
    let Ok(json) = JsonValue::parse(&text) else {
        return GateCheckItem {
            id: id.to_owned(),
            required,
            status: CheckStatus::Fail,
            detail: format!("invalid JSON in report '{path_str}'"),
            evidence_path: Some(path_str),
        };
    };

    let mut problems = Vec::new();
    if json.get("passed").and_then(JsonValue::as_bool) != Some(true) {
        problems.push("passed != true");
    }
    if require_live {
        if json.get("evidence_source").and_then(JsonValue::as_str) != Some("live_os") {
            problems.push("evidence_source must be 'live_os'");
        }
        if json.get("qualifies_for_release").and_then(JsonValue::as_bool) != Some(true) {
            problems.push("qualifies_for_release != true");
        }
    }
    if require_mac_120s
        && json
            .get("elapsed_secs")
            .and_then(JsonValue::as_f64)
            .is_some_and(|elapsed| elapsed + 1e-6 < 120.0)
    {
        problems.push("elapsed_secs < 120.0s required for macOS power acceptance");
    }
    if problems.is_empty() {
        GateCheckItem {
            id: id.to_owned(),
            required,
            status: CheckStatus::Pass,
            detail: "evidence verified and within budgets".to_owned(),
            evidence_path: Some(path_str),
        }
    } else {
        GateCheckItem {
            id: id.to_owned(),
            required,
            status: CheckStatus::Fail,
            detail: problems.join("; "),
            evidence_path: Some(path_str),
        }
    }
}
