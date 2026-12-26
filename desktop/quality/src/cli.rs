//! Strictly typed, least-privilege CLI parser and command runner for `mpt-quality`.
//!
//! Exit codes:
//! - `0`: command succeeded and all required checks/budgets passed
//! - `1`: gate, audit, measurement, comparison, or hook check failed (or runtime error)
//! - `2`: invalid CLI arguments or unknown flags

use crate::audit::{AuditOptions, ReleaseLayout, audit_release, is_valid_version_triplet};
use crate::budget::{
    BudgetPolicy, DEFAULT_BACKGROUND_BUDGET_MIB, DEFAULT_CPU_BUDGET_PERCENT,
    DEFAULT_DESKTOP_BUDGET_MIB, DEFAULT_INTERVAL_SECS, DEFAULT_MAC_MIN_DURATION_SECS,
    DEFAULT_SHELL_BUDGET_MIB, DEFAULT_SHELL_CPU_BUDGET_PERCENT, DEFAULT_WARMUP_SECS, mib_to_bytes,
};
use crate::compare::{ComparePolicy, compare_reports};
use crate::gate::{GateInputs, GateProfile, evaluate_gate};
use crate::hooks::{
    NavHookPolicy, SoakPolicy, analyze_nav_file, analyze_soak_file, append_soak_checkpoint,
    write_soak_plan,
};
use crate::json::{JsonObj, JsonValue};
use crate::model::{
    OFFICIAL_BINARIES, Platform, Scenario, SnapshotErrorAcceptance, SnapshotErrorKind,
};
use crate::process_tree::{
    MeasureOptions, SelectionConfig, evaluate_measurement_series, evaluate_snapshot,
    run_live_measurement,
};
use crate::sampler::{FixtureSampler, ProcessSampler, native_sampler};
use crate::workspace::check_workspace;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

/// Exit code returned by the CLI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExitCode {
    Pass = 0,
    Fail = 1,
    Usage = 2,
}

impl ExitCode {
    pub fn as_i32(self) -> i32 {
        self as i32
    }
}

/// Top-level typed CLI command.
#[derive(Clone, Debug)]
pub enum Command {
    Help,
    Snapshot(SnapshotArgs),
    Measure(MeasureArgs),
    Compare(CompareArgs),
    AuditRelease(AuditArgs),
    NavHook(NavHookArgs),
    SoakHook(SoakHookArgs),
    Gate(GateArgs),
    CheckWorkspace(WorkspaceArgs),
}

#[derive(Clone, Debug)]
pub struct SnapshotArgs {
    pub target_root: Option<String>,
    pub binaries: Vec<String>,
    pub output: Option<PathBuf>,
    pub platform: Platform,
    pub acceptance: SnapshotErrorAcceptance,
    pub from_fixture: Option<PathBuf>,
}

#[derive(Clone, Debug)]
pub struct MeasureArgs {
    pub scenario: Scenario,
    pub output: PathBuf,
    pub warmup_secs: f64,
    pub duration_secs: f64,
    pub interval_secs: f64,
    pub target_root: Option<String>,
    pub binaries: Vec<String>,
    pub require_binaries: Vec<String>,
    pub forbid_binaries: Vec<String>,
    pub budget: BudgetPolicy,
    pub allow_diagnostic: bool,
    pub require_live_evidence: bool,
    pub acceptance: SnapshotErrorAcceptance,
    pub module_state: Option<String>,
    pub app_version: Option<String>,
    pub git_commit: Option<String>,
    pub from_fixture: Option<PathBuf>,
}

#[derive(Clone, Debug)]
pub struct CompareArgs {
    pub baseline: PathBuf,
    pub candidate: PathBuf,
    pub output: Option<PathBuf>,
    pub markdown_output: Option<PathBuf>,
    pub policy: ComparePolicy,
}

#[derive(Clone, Debug)]
pub struct AuditArgs {
    pub release_dir: PathBuf,
    pub options: AuditOptions,
    pub output: Option<PathBuf>,
}

#[derive(Clone, Debug)]
pub struct NavHookArgs {
    pub input: PathBuf,
    pub policy: NavHookPolicy,
    pub require_live: bool,
    pub output: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SoakMode {
    Init,
    Checkpoint,
    Analyze,
}

#[derive(Clone, Debug)]
pub struct SoakHookArgs {
    pub mode: SoakMode,
    pub plan_output: Option<PathBuf>,
    pub checkpoint_file: PathBuf,
    pub input_report: Option<PathBuf>,
    pub scenario: Scenario,
    pub policy: SoakPolicy,
    pub require_live: bool,
    pub output: Option<PathBuf>,
}

#[derive(Clone, Debug)]
pub struct GateArgs {
    pub inputs: GateInputs,
    pub output: Option<PathBuf>,
}

#[derive(Clone, Debug)]
pub struct WorkspaceArgs {
    pub repo_root: PathBuf,
    pub output: Option<PathBuf>,
}

/// Parses CLI arguments (excluding argv[0]) strictly without allowing unknown flags.
pub fn parse_args(args: &[String]) -> Result<Command, String> {
    if args.is_empty() {
        return Ok(Command::Help);
    }
    let sub = args[0].as_str();
    let rest = &args[1..];
    match sub {
        "-h" | "--help" | "help" => Ok(Command::Help),
        "snapshot" => parse_snapshot(rest).map(Command::Snapshot),
        "measure" => parse_measure(rest).map(Command::Measure),
        "compare" => parse_compare(rest).map(Command::Compare),
        "audit-release" => parse_audit(rest).map(Command::AuditRelease),
        "nav-hook" => parse_nav_hook(rest).map(Command::NavHook),
        "soak-hook" => parse_soak_hook(rest).map(Command::SoakHook),
        "gate" => parse_gate(rest).map(Command::Gate),
        "check-workspace" => parse_workspace(rest).map(Command::CheckWorkspace),
        other => Err(format!("unknown subcommand '{other}'; run with --help")),
    }
}

/// Executes a parsed CLI command and writes output strictly to stdout/stderr or caller-supplied paths.
pub fn run(args: &[String]) -> ExitCode {
    let command = match parse_args(args) {
        Ok(cmd) => cmd,
        Err(msg) => {
            eprintln!("error: {msg}");
            return ExitCode::Usage;
        }
    };
    match execute(command) {
        Ok(code) => code,
        Err(msg) => {
            eprintln!("error: {msg}");
            ExitCode::Fail
        }
    }
}

fn execute(command: Command) -> Result<ExitCode, String> {
    match command {
        Command::Help => {
            println!("{}", help_text());
            Ok(ExitCode::Pass)
        }
        Command::Snapshot(args) => {
            args.acceptance.validate()?;
            if args.from_fixture.is_none() && args.platform != Platform::current() {
                return Err(format!(
                    "live snapshot platform '{}' does not match current OS '{}'",
                    args.platform,
                    Platform::current()
                ));
            }
            let selection = SelectionConfig {
                target_binaries: default_or_custom_binaries(&args.binaries),
                target_root: args.target_root,
            };
            let sampler: Box<dyn ProcessSampler> = match &args.from_fixture {
                Some(path) => Box::new(FixtureSampler::from_file(path)?),
                None => native_sampler(),
            };
            let before = sampler.sample(&selection, 0.0)?;
            let after = sampler.sample(&selection, 0.0)?;
            let report = evaluate_snapshot(&before, &after, &args.acceptance);
            let json = report.to_json();
            emit_json(&json, args.output.as_deref())?;
            Ok(if report.passed {
                ExitCode::Pass
            } else {
                ExitCode::Fail
            })
        }
        Command::Measure(args) => {
            args.budget.validate()?;
            args.acceptance.validate()?;
            let selection = SelectionConfig {
                target_binaries: default_or_custom_binaries(&args.binaries),
                target_root: args.target_root,
            };
            let options = MeasureOptions {
                scenario: args.scenario,
                warmup_secs: args.warmup_secs,
                budget: args.budget,
                required_binaries: args.require_binaries,
                forbidden_binaries: args.forbid_binaries,
                allow_diagnostic: args.allow_diagnostic,
                require_live_evidence: args.require_live_evidence,
                acceptance: args.acceptance,
                module_state_path: args.module_state,
                app_version: args.app_version,
                git_commit: args.git_commit,
            };
            let report = match &args.from_fixture {
                Some(path) => {
                    let fixture = FixtureSampler::from_file(path)?;
                    let filtered: Vec<_> = fixture
                        .snapshots()
                        .iter()
                        .map(|s| {
                            let mut c = s.clone();
                            c.processes = crate::process_tree::select_process_tree(
                                &s.processes,
                                &selection,
                                s.platform,
                            );
                            c
                        })
                        .collect();
                    evaluate_measurement_series(&filtered, &options)?
                }
                None => {
                    let sampler = native_sampler();
                    run_live_measurement(
                        sampler.as_ref(),
                        &selection,
                        &options,
                        args.duration_secs,
                        args.interval_secs,
                    )?
                }
            };
            let json = report.to_json();
            emit_json(&json, Some(&args.output))?;
            Ok(if report.passed {
                ExitCode::Pass
            } else {
                ExitCode::Fail
            })
        }
        Command::Compare(args) => {
            let base_text = fs::read_to_string(&args.baseline)
                .map_err(|e| format!("read baseline '{}': {e}", args.baseline.display()))?;
            let cand_text = fs::read_to_string(&args.candidate)
                .map_err(|e| format!("read candidate '{}': {e}", args.candidate.display()))?;
            let base_json = JsonValue::parse(&base_text)
                .map_err(|e| format!("parse baseline '{}': {e}", args.baseline.display()))?;
            let cand_json = JsonValue::parse(&cand_text)
                .map_err(|e| format!("parse candidate '{}': {e}", args.candidate.display()))?;
            let report = compare_reports(&base_json, &cand_json, &args.policy)?;
            if let Some(ref md_path) = args.markdown_output {
                write_text_file(md_path, &report.to_markdown())?;
            }
            emit_json(&report.to_json(), args.output.as_deref())?;
            Ok(if report.passed {
                ExitCode::Pass
            } else {
                ExitCode::Fail
            })
        }
        Command::AuditRelease(args) => {
            let report = audit_release(&args.release_dir, &args.options)?;
            emit_json(&report.to_json(), args.output.as_deref())?;
            Ok(if report.passed {
                ExitCode::Pass
            } else {
                ExitCode::Fail
            })
        }
        Command::NavHook(args) => {
            let report = analyze_nav_file(&args.input, &args.policy, args.require_live)?;
            emit_json(&report.to_json(), args.output.as_deref())?;
            Ok(if report.passed {
                ExitCode::Pass
            } else {
                ExitCode::Fail
            })
        }
        Command::SoakHook(args) => match args.mode {
            SoakMode::Init => {
                let plan_path = args
                    .plan_output
                    .as_deref()
                    .ok_or_else(|| "--plan-output is required for --mode init".to_owned())?;
                write_soak_plan(
                    plan_path,
                    &args.checkpoint_file,
                    &args.policy,
                    args.scenario.as_str(),
                )?;
                let out = JsonObj::new()
                    .insert("schema_version", JsonValue::from_u64(1))
                    .insert("mode", JsonValue::String("soak-init".to_owned()))
                    .insert(
                        "plan_output",
                        JsonValue::String(plan_path.display().to_string()),
                    )
                    .insert(
                        "checkpoint_file",
                        JsonValue::String(args.checkpoint_file.display().to_string()),
                    )
                    .insert("background_daemon", JsonValue::Bool(false))
                    .insert("passed", JsonValue::Bool(true))
                    .build();
                emit_json(&out, args.output.as_deref())?;
                Ok(ExitCode::Pass)
            }
            SoakMode::Checkpoint => {
                let report_path = args
                    .input_report
                    .as_deref()
                    .ok_or_else(|| "--input-report is required for --mode checkpoint".to_owned())?;
                let text = fs::read_to_string(report_path)
                    .map_err(|e| format!("read input report '{}': {e}", report_path.display()))?;
                let doc = JsonValue::parse(&text)
                    .map_err(|e| format!("parse input report '{}': {e}", report_path.display()))?;
                let pids = doc
                    .get("processes")
                    .and_then(JsonValue::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|p| p.get("pid").and_then(JsonValue::as_u32))
                            .map(|pid| JsonValue::from_u64(u64::from(pid)))
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                let handle_total: Option<u64> = doc
                    .get("processes")
                    .and_then(JsonValue::as_array)
                    .and_then(|arr| {
                        if arr.is_empty() {
                            return None;
                        }
                        let mut sum = 0u64;
                        for p in arr {
                            sum = sum.saturating_add(p.get("handle_count").and_then(JsonValue::as_u64)?);
                        }
                        Some(sum)
                    });
                let err_count = doc
                    .get("unresolved_errors")
                    .and_then(JsonValue::as_array)
                    .map(|v| v.len())
                    .unwrap_or(0);
                let cp = JsonObj::new()
                    .insert(
                        "captured_at",
                        doc.get("measured_at")
                            .cloned()
                            .unwrap_or_else(|| JsonValue::String(crate::time_util::now_rfc3339_utc())),
                    )
                    .insert(
                        "evidence_source",
                        doc.get("evidence_source")
                            .cloned()
                            .unwrap_or_else(|| JsonValue::String("fixture".to_owned())),
                    )
                    .insert(
                        "desktop_private_commit_bytes",
                        doc.get("desktop_private_commit_bytes")
                            .cloned()
                            .unwrap_or(JsonValue::Null),
                    )
                    .insert(
                        "desktop_resident_bytes",
                        doc.get("desktop_resident_bytes")
                            .cloned()
                            .unwrap_or(JsonValue::Null),
                    )
                    .insert(
                        "total_cpu_percent",
                        doc.get("total_cpu_percent")
                            .cloned()
                            .unwrap_or(JsonValue::Null),
                    )
                    .insert(
                        "shell_cpu_percent",
                        doc.get("shell_cpu_percent")
                            .cloned()
                            .unwrap_or(JsonValue::Null),
                    )
                    .insert("handle_count", JsonValue::from_opt_u64(handle_total))
                    .insert("error_count", JsonValue::from_usize(err_count))
                    .insert("pids", JsonValue::Array(pids))
                    .build();
                append_soak_checkpoint(&args.checkpoint_file, &cp)?;
                emit_json(&cp, args.output.as_deref())?;
                Ok(ExitCode::Pass)
            }
            SoakMode::Analyze => {
                let report = analyze_soak_file(&args.checkpoint_file, &args.policy, args.require_live)?;
                emit_json(&report.to_json(), args.output.as_deref())?;
                Ok(if report.passed {
                    ExitCode::Pass
                } else {
                    ExitCode::Fail
                })
            }
        },
        Command::Gate(args) => {
            let report = evaluate_gate(&args.inputs);
            emit_json(&report.to_json(), args.output.as_deref())?;
            Ok(if report.passed {
                ExitCode::Pass
            } else {
                ExitCode::Fail
            })
        }
        Command::CheckWorkspace(args) => {
            let report = check_workspace(&args.repo_root);
            emit_json(&report.to_json(), args.output.as_deref())?;
            Ok(if report.passed {
                ExitCode::Pass
            } else {
                ExitCode::Fail
            })
        }
    }
}

fn default_or_custom_binaries(custom: &[String]) -> Vec<String> {
    if custom.is_empty() {
        OFFICIAL_BINARIES.iter().map(|s| (*s).to_owned()).collect()
    } else {
        custom.to_vec()
    }
}

fn emit_json(value: &JsonValue, output: Option<&Path>) -> Result<(), String> {
    let text = format!("{}\n", value.to_json_pretty());
    if let Some(path) = output {
        write_text_file(path, &text)?;
    } else {
        print!("{text}");
    }
    Ok(())
}

fn write_text_file(path: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create dir '{}': {e}", parent.display()))?;
    }
    fs::write(path, content).map_err(|e| format!("failed to write '{}': {e}", path.display()))
}

struct ArgCursor<'a> {
    args: &'a [String],
    pos: usize,
    seen_single: BTreeSet<String>,
}

impl<'a> ArgCursor<'a> {
    fn new(args: &'a [String]) -> Self {
        Self {
            args,
            pos: 0,
            seen_single: BTreeSet::new(),
        }
    }

    fn next_flag(&mut self) -> Option<&'a str> {
        let item = self.args.get(self.pos)?;
        self.pos += 1;
        Some(item.as_str())
    }

    fn mark_single(&mut self, flag: &str) -> Result<(), String> {
        if !self.seen_single.insert(flag.to_owned()) {
            return Err(format!("duplicate flag '{flag}'"));
        }
        Ok(())
    }

    fn take_value(&mut self, flag: &str) -> Result<String, String> {
        let val = self
            .args
            .get(self.pos)
            .ok_or_else(|| format!("flag '{flag}' requires a value"))?;
        if val.is_empty() {
            return Err(format!("flag '{flag}' must not be empty"));
        }
        self.pos += 1;
        Ok(val.clone())
    }

    fn take_single_value(&mut self, flag: &str) -> Result<String, String> {
        self.mark_single(flag)?;
        self.take_value(flag)
    }

    fn take_single_f64(&mut self, flag: &str) -> Result<f64, String> {
        let raw = self.take_single_value(flag)?;
        let n = raw
            .parse::<f64>()
            .map_err(|_| format!("invalid float for '{flag}': '{raw}'"))?;
        if !n.is_finite() {
            return Err(format!("flag '{flag}' must be finite (got '{raw}')"));
        }
        Ok(n)
    }

    fn take_single_u64(&mut self, flag: &str) -> Result<u64, String> {
        let raw = self.take_single_value(flag)?;
        raw.parse::<u64>()
            .map_err(|_| format!("invalid integer for '{flag}': '{raw}'"))
    }

    fn take_single_usize(&mut self, flag: &str) -> Result<usize, String> {
        let raw = self.take_single_value(flag)?;
        raw.parse::<usize>()
            .map_err(|_| format!("invalid unsigned integer for '{flag}': '{raw}'"))
    }
}

fn parse_error_kind(raw: &str) -> Result<SnapshotErrorKind, String> {
    SnapshotErrorKind::parse(raw).ok_or_else(|| {
        format!(
            "unknown snapshot error kind '{raw}'; valid values: {}",
            SnapshotErrorKind::all_names().join(", ")
        )
    })
}

fn parse_snapshot(args: &[String]) -> Result<SnapshotArgs, String> {
    let mut cur = ArgCursor::new(args);
    let mut target_root = None;
    let mut binaries = Vec::new();
    let mut output = None;
    let mut platform = Platform::current();
    let mut acceptance = SnapshotErrorAcceptance::default();
    let mut from_fixture = None;

    while let Some(flag) = cur.next_flag() {
        match flag {
            "--target-root" => target_root = Some(cur.take_single_value(flag)?),
            "--binary" => binaries.push(cur.take_value(flag)?),
            "--output" => output = Some(PathBuf::from(cur.take_single_value(flag)?)),
            "--platform" => {
                let raw = cur.take_single_value(flag)?;
                platform = Platform::parse(&raw)
                    .ok_or_else(|| format!("invalid platform '{raw}' (auto|windows|macos|linux)"))?;
            }
            "--accept-snapshot-error" => {
                acceptance
                    .accepted_kinds
                    .insert(parse_error_kind(&cur.take_value(flag)?)?);
            }
            "--accept-snapshot-error-reason" => {
                acceptance.reason = Some(cur.take_single_value(flag)?);
            }
            "--from-fixture" => from_fixture = Some(PathBuf::from(cur.take_single_value(flag)?)),
            "--no-elevate" => cur.mark_single(flag)?,
            other => return Err(format!("unknown snapshot flag '{other}'")),
        }
    }
    acceptance.validate()?;
    Ok(SnapshotArgs {
        target_root,
        binaries,
        output,
        platform,
        acceptance,
        from_fixture,
    })
}

fn parse_measure(args: &[String]) -> Result<MeasureArgs, String> {
    let mut cur = ArgCursor::new(args);
    let mut scenario = Scenario::IdleBaseline;
    let mut output: Option<PathBuf> = None;
    let mut warmup_secs = DEFAULT_WARMUP_SECS;
    let mut duration_secs = DEFAULT_MAC_MIN_DURATION_SECS;
    let mut interval_secs = DEFAULT_INTERVAL_SECS;
    let mut target_root = None;
    let mut binaries = Vec::new();
    let mut require_binaries = Vec::new();
    let mut forbid_binaries = Vec::new();
    let mut bg_mib = DEFAULT_BACKGROUND_BUDGET_MIB;
    let mut desktop_mib = DEFAULT_DESKTOP_BUDGET_MIB;
    let mut shell_mib = DEFAULT_SHELL_BUDGET_MIB;
    let mut cpu_pct = DEFAULT_CPU_BUDGET_PERCENT;
    let mut shell_cpu_pct = DEFAULT_SHELL_CPU_BUDGET_PERCENT;
    let mut mac_min_secs = DEFAULT_MAC_MIN_DURATION_SECS;
    let mut enforce_resident = false;
    let mut allow_diagnostic = false;
    let mut require_live_evidence = true;
    let mut acceptance = SnapshotErrorAcceptance::default();
    let mut module_state = None;
    let mut app_version = None;
    let mut git_commit = None;
    let mut from_fixture = None;

    while let Some(flag) = cur.next_flag() {
        match flag {
            "--scenario" => {
                let raw = cur.take_single_value(flag)?;
                scenario = Scenario::parse(&raw)
                    .ok_or_else(|| format!("invalid scenario '{raw}'"))?;
            }
            "--output" => output = Some(PathBuf::from(cur.take_single_value(flag)?)),
            "--warmup-secs" => warmup_secs = cur.take_single_f64(flag)?,
            "--duration-secs" => duration_secs = cur.take_single_f64(flag)?,
            "--interval-secs" => interval_secs = cur.take_single_f64(flag)?,
            "--target-root" => target_root = Some(cur.take_single_value(flag)?),
            "--binary" => binaries.push(cur.take_value(flag)?),
            "--require-binary" => require_binaries.push(cur.take_value(flag)?),
            "--forbid-binary" => forbid_binaries.push(cur.take_value(flag)?),
            "--background-budget-mib" => bg_mib = cur.take_single_f64(flag)?,
            "--desktop-budget-mib" => desktop_mib = cur.take_single_f64(flag)?,
            "--shell-budget-mib" => shell_mib = cur.take_single_f64(flag)?,
            "--cpu-budget-percent" => cpu_pct = cur.take_single_f64(flag)?,
            "--shell-cpu-budget-percent" => shell_cpu_pct = cur.take_single_f64(flag)?,
            "--mac-min-duration-secs" => mac_min_secs = cur.take_single_f64(flag)?,
            "--enforce-resident" => {
                cur.mark_single(flag)?;
                enforce_resident = true;
            }
            "--allow-diagnostic" => {
                cur.mark_single(flag)?;
                allow_diagnostic = true;
                require_live_evidence = false;
            }
            "--accept-snapshot-error" => {
                acceptance
                    .accepted_kinds
                    .insert(parse_error_kind(&cur.take_value(flag)?)?);
            }
            "--accept-snapshot-error-reason" => {
                acceptance.reason = Some(cur.take_single_value(flag)?);
            }
            "--module-state" => module_state = Some(cur.take_single_value(flag)?),
            "--app-version" => app_version = Some(cur.take_single_value(flag)?),
            "--git-commit" => git_commit = Some(cur.take_single_value(flag)?),
            "--from-fixture" => from_fixture = Some(PathBuf::from(cur.take_single_value(flag)?)),
            "--no-elevate" => cur.mark_single(flag)?,
            other => return Err(format!("unknown measure flag '{other}'")),
        }
    }

    let output = output.ok_or_else(|| "measure requires --output <file>".to_owned())?;
    let budget = BudgetPolicy {
        background_max_bytes: mib_to_bytes(bg_mib),
        desktop_max_bytes: mib_to_bytes(desktop_mib),
        shell_max_bytes: mib_to_bytes(shell_mib),
        total_cpu_max_percent: cpu_pct,
        shell_cpu_max_percent: shell_cpu_pct,
        mac_min_duration_secs: mac_min_secs,
        min_warmup_secs: DEFAULT_WARMUP_SECS,
        enforce_resident,
    };
    budget.validate()?;
    acceptance.validate()?;

    Ok(MeasureArgs {
        scenario,
        output,
        warmup_secs,
        duration_secs,
        interval_secs,
        target_root,
        binaries,
        require_binaries,
        forbid_binaries,
        budget,
        allow_diagnostic,
        require_live_evidence,
        acceptance,
        module_state,
        app_version,
        git_commit,
        from_fixture,
    })
}

fn parse_compare(args: &[String]) -> Result<CompareArgs, String> {
    let mut cur = ArgCursor::new(args);
    let mut baseline = None;
    let mut candidate = None;
    let mut output = None;
    let mut markdown_output = None;
    let mut policy = ComparePolicy::default();

    while let Some(flag) = cur.next_flag() {
        match flag {
            "--baseline" => baseline = Some(PathBuf::from(cur.take_single_value(flag)?)),
            "--candidate" => candidate = Some(PathBuf::from(cur.take_single_value(flag)?)),
            "--output" => output = Some(PathBuf::from(cur.take_single_value(flag)?)),
            "--markdown-output" => {
                markdown_output = Some(PathBuf::from(cur.take_single_value(flag)?))
            }
            "--max-private-regression-mib" => {
                policy.max_private_regression_mib = Some(cur.take_single_f64(flag)?);
            }
            "--max-private-regression-percent" => {
                policy.max_private_regression_percent = Some(cur.take_single_f64(flag)?);
            }
            "--max-resident-regression-mib" => {
                policy.max_resident_regression_mib = Some(cur.take_single_f64(flag)?);
            }
            "--max-cpu-regression-percent" => {
                policy.max_cpu_regression_percent = Some(cur.take_single_f64(flag)?);
            }
            "--allow-mismatched-pair" => {
                cur.mark_single(flag)?;
                policy.require_matching_scenario = false;
                policy.require_matching_platform = false;
            }
            "--allow-diagnostic" => {
                cur.mark_single(flag)?;
                policy.require_release_qualified = false;
            }
            other => return Err(format!("unknown compare flag '{other}'")),
        }
    }
    let baseline = baseline.ok_or_else(|| "compare requires --baseline <file>".to_owned())?;
    let candidate = candidate.ok_or_else(|| "compare requires --candidate <file>".to_owned())?;
    Ok(CompareArgs {
        baseline,
        candidate,
        output,
        markdown_output,
        policy,
    })
}

fn parse_audit(args: &[String]) -> Result<AuditArgs, String> {
    let mut cur = ArgCursor::new(args);
    let mut release_dir = None;
    let mut options = AuditOptions::default();
    let mut output = None;
    let mut custom_bins = Vec::new();

    while let Some(flag) = cur.next_flag() {
        match flag {
            "--release-dir" => release_dir = Some(PathBuf::from(cur.take_single_value(flag)?)),
            "--platform" => {
                let raw = cur.take_single_value(flag)?;
                options.platform = Platform::parse(&raw)
                    .ok_or_else(|| format!("invalid platform '{raw}'"))?;
            }
            "--layout" => {
                let raw = cur.take_single_value(flag)?;
                options.layout = ReleaseLayout::parse(&raw).ok_or_else(|| {
                    format!(
                        "invalid layout '{raw}' (auto|windows-flat|macos-app|macos-installer|generic)"
                    )
                })?;
            }
            "--manifest" => {
                options.manifest_path = Some(PathBuf::from(cur.take_single_value(flag)?))
            }
            "--expected-binary" => custom_bins.push(cur.take_value(flag)?),
            "--allow-rust-sidecar" => {
                options
                    .allowed_rust_sidecars
                    .insert(cur.take_value(flag)?);
            }
            "--allow-third-party" => {
                options
                    .allowed_third_party
                    .insert(cur.take_value(flag)?.to_ascii_lowercase());
            }
            "--expected-version" => {
                let raw = cur.take_single_value(flag)?;
                if !is_valid_version_triplet(&raw) {
                    return Err(format!("invalid --expected-version '{raw}' (expected X.Y.Z)"));
                }
                options.expected_version = Some(raw);
            }
            "--strict" => {
                cur.mark_single(flag)?;
                options.strict = true;
            }
            "--max-total-bytes" => options.max_total_bytes = Some(cur.take_single_u64(flag)?),
            "--output" => output = Some(PathBuf::from(cur.take_single_value(flag)?)),
            other => return Err(format!("unknown audit-release flag '{other}'")),
        }
    }
    if !custom_bins.is_empty() {
        options.expected_binaries = custom_bins;
    }
    let release_dir =
        release_dir.ok_or_else(|| "audit-release requires --release-dir <dir>".to_owned())?;
    Ok(AuditArgs {
        release_dir,
        options,
        output,
    })
}

fn parse_nav_hook(args: &[String]) -> Result<NavHookArgs, String> {
    let mut cur = ArgCursor::new(args);
    let mut input = None;
    let mut policy = NavHookPolicy::default();
    let mut require_live = true;
    let mut output = None;

    while let Some(flag) = cur.next_flag() {
        match flag {
            "--input" => input = Some(PathBuf::from(cur.take_single_value(flag)?)),
            "--min-navigations" => policy.min_navigations = cur.take_single_usize(flag)?,
            "--warmup-navs" => policy.warmup_navigations = cur.take_single_usize(flag)?,
            "--max-private-growth-mib" => policy.max_private_growth_mib = cur.take_single_f64(flag)?,
            "--max-slope-kib-per-nav" => policy.max_slope_kib_per_nav = cur.take_single_f64(flag)?,
            "--max-resident-growth-mib" => {
                policy.max_resident_growth_mib = Some(cur.take_single_f64(flag)?)
            }
            "--max-final-private-mib" => {
                policy.max_final_private_mib = Some(cur.take_single_f64(flag)?)
            }
            "--allow-diagnostic" => {
                cur.mark_single(flag)?;
                require_live = false;
            }
            "--output" => output = Some(PathBuf::from(cur.take_single_value(flag)?)),
            other => return Err(format!("unknown nav-hook flag '{other}'")),
        }
    }
    let input = input.ok_or_else(|| "nav-hook requires --input <file>".to_owned())?;
    Ok(NavHookArgs {
        input,
        policy,
        require_live,
        output,
    })
}

fn parse_soak_hook(args: &[String]) -> Result<SoakHookArgs, String> {
    let mut cur = ArgCursor::new(args);
    let mut mode = SoakMode::Analyze;
    let mut plan_output = None;
    let mut checkpoint_file = None;
    let mut input_report = None;
    let mut scenario = Scenario::IdleBaseline;
    let mut policy = SoakPolicy::default();
    let mut require_live = true;
    let mut output = None;

    while let Some(flag) = cur.next_flag() {
        match flag {
            "--mode" => {
                let raw = cur.take_single_value(flag)?;
                mode = match raw.to_ascii_lowercase().as_str() {
                    "init" => SoakMode::Init,
                    "checkpoint" => SoakMode::Checkpoint,
                    "analyze" => SoakMode::Analyze,
                    _ => return Err(format!("invalid soak-hook mode '{raw}' (init|checkpoint|analyze)")),
                };
            }
            "--plan-output" => plan_output = Some(PathBuf::from(cur.take_single_value(flag)?)),
            "--checkpoint-file" => {
                checkpoint_file = Some(PathBuf::from(cur.take_single_value(flag)?))
            }
            "--input-report" => input_report = Some(PathBuf::from(cur.take_single_value(flag)?)),
            "--scenario" => {
                let raw = cur.take_single_value(flag)?;
                scenario = Scenario::parse(&raw)
                    .ok_or_else(|| format!("invalid scenario '{raw}'"))?;
            }
            "--min-hours" => policy.min_duration_hours = cur.take_single_f64(flag)?,
            "--max-gap-secs" => policy.max_gap_secs = cur.take_single_f64(flag)?,
            "--max-private-slope-mib-per-hour" => {
                policy.max_private_slope_mib_per_hour = cur.take_single_f64(flag)?
            }
            "--max-cpu-percent" => policy.max_cpu_avg_percent = cur.take_single_f64(flag)?,
            "--max-shell-cpu-percent" => {
                policy.max_shell_cpu_avg_percent = cur.take_single_f64(flag)?
            }
            "--max-handle-growth-per-hour" => {
                policy.max_handle_growth_per_hour = Some(cur.take_single_f64(flag)?)
            }
            "--sample-interval-secs" => {
                policy.sample_interval_secs = cur.take_single_f64(flag)?
            }
            "--checkpoint-interval-secs" => {
                policy.checkpoint_interval_secs = cur.take_single_f64(flag)?
            }
            "--allow-diagnostic" => {
                cur.mark_single(flag)?;
                require_live = false;
            }
            "--output" => output = Some(PathBuf::from(cur.take_single_value(flag)?)),
            other => return Err(format!("unknown soak-hook flag '{other}'")),
        }
    }
    let checkpoint_file =
        checkpoint_file.ok_or_else(|| "soak-hook requires --checkpoint-file <file>".to_owned())?;
    match mode {
        SoakMode::Init if plan_output.is_none() => {
            return Err("soak-hook --mode init requires --plan-output <file>".to_owned());
        }
        SoakMode::Checkpoint if input_report.is_none() => {
            return Err("soak-hook --mode checkpoint requires --input-report <file>".to_owned());
        }
        _ => {}
    }
    Ok(SoakHookArgs {
        mode,
        plan_output,
        checkpoint_file,
        input_report,
        scenario,
        policy,
        require_live,
        output,
    })
}

fn parse_gate(args: &[String]) -> Result<GateArgs, String> {
    let mut cur = ArgCursor::new(args);
    let mut inputs = GateInputs::default();
    let mut output = None;

    while let Some(flag) = cur.next_flag() {
        match flag {
            "--profile" => {
                let raw = cur.take_single_value(flag)?;
                inputs.profile = Some(
                    GateProfile::parse(&raw)
                        .ok_or_else(|| format!("invalid gate profile '{raw}'"))?,
                );
            }
            "--workspace-report" => {
                inputs.workspace_report = Some(PathBuf::from(cur.take_single_value(flag)?))
            }
            "--release-audit" => {
                inputs.release_audit = Some(PathBuf::from(cur.take_single_value(flag)?))
            }
            "--idle-baseline" => {
                inputs.idle_baseline = Some(PathBuf::from(cur.take_single_value(flag)?))
            }
            "--shell-visible" => {
                inputs.shell_visible = Some(PathBuf::from(cur.take_single_value(flag)?))
            }
            "--shell-hidden" => {
                inputs.shell_hidden = Some(PathBuf::from(cur.take_single_value(flag)?))
            }
            "--shell-closed" => {
                inputs.shell_closed = Some(PathBuf::from(cur.take_single_value(flag)?))
            }
            "--webview-active" => {
                inputs.webview_active = Some(PathBuf::from(cur.take_single_value(flag)?))
            }
            "--ab-compare" => inputs.ab_compare = Some(PathBuf::from(cur.take_single_value(flag)?)),
            "--nav-100" => inputs.nav_100 = Some(PathBuf::from(cur.take_single_value(flag)?)),
            "--soak-24h" => inputs.soak_24h = Some(PathBuf::from(cur.take_single_value(flag)?)),
            "--allow-diagnostic" => {
                cur.mark_single(flag)?;
                inputs.allow_diagnostic = true;
            }
            "--output" => output = Some(PathBuf::from(cur.take_single_value(flag)?)),
            other => return Err(format!("unknown gate flag '{other}'")),
        }
    }
    Ok(GateArgs { inputs, output })
}

fn parse_workspace(args: &[String]) -> Result<WorkspaceArgs, String> {
    let mut cur = ArgCursor::new(args);
    let mut repo_root = PathBuf::from(".");
    let mut output = None;

    while let Some(flag) = cur.next_flag() {
        match flag {
            "--repo-root" => repo_root = PathBuf::from(cur.take_single_value(flag)?),
            "--output" => output = Some(PathBuf::from(cur.take_single_value(flag)?)),
            other => return Err(format!("unknown check-workspace flag '{other}'")),
        }
    }
    Ok(WorkspaceArgs { repo_root, output })
}

pub fn help_text() -> &'static str {
    "mpt-quality - MyPowerTools Rust desktop quality gate (read-only, least privilege)

SUBCOMMANDS:
  snapshot         Capture a one-off read-only process-tree snapshot
  measure          Timed idle/scenario measurement against memory & CPU budgets
  compare          A/B performance comparison (baseline vs candidate JSON)
  audit-release    Verify platform Rust release layout (incl. mpt-capture & sidecars) and reject .NET
  nav-hook         Analyze 100-navigation checkpoint stream for memory leaks
  soak-hook        Initialize, append checkpoint, or analyze 24h soak stream
  gate             Evaluate combined release gate from real evidence JSONs
  check-workspace  Offline static check for desktop/, scripts, and CI workflow

DEFAULT RELEASE BUDGETS:
  background: 100 MiB   shell: 60 MiB   desktop (shell+bg): 160 MiB
  cpu (1-core): 1.0%    shell cpu (1-core): 0.1%   macOS min duration: 120s

LEAST PRIVILEGE:
  Never elevates, never deploys, never kills, never persists, never launches apps.
  Use --accept-snapshot-error <KIND> --accept-snapshot-error-reason <TEXT> to
  explicitly accept eligible snapshot errors."
}
