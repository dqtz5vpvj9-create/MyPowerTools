//! Pure-Rust package, module, tool, command-index, and UI surface structural validation + `inspect`.

use crate::args::{get_option, has_flag, has_help_flag, positional_args, write_line_tolerant};
use crate::jsonc::{get_ci, get_str_ci, parse_jsonc};
use crate::paths::{make_absolute_lossy, resolve_package_relative};
use crate::tools::{
    DiscoveredModule, DiscoveredPackage, discover_packages, is_valid_id, is_valid_package_id,
    read_tool_manifest_file, validate_tool_manifest,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};
use std::io::Write;
use std::path::Path;

const ALLOWED_UI_STATES: &[&str] = &["loading", "ready", "error"];
const ALLOWED_UI_COMPONENTS: &[&str] = &[
    "MptDashboardCard",
    "MptModuleHeader",
    "MptStatusPill",
    "MptMetricGrid",
    "MptActionBar",
    "MptCommandButton",
    "MptSettingsSection",
    "MptSettingRow",
    "MptDataTable",
    "MptTimeline",
    "MptLogViewer",
    "MptEmptyState",
    "MptErrorView",
    "MptLoadingView",
    "MptPermissionPrompt",
    "MptDiagnosticPanel",
    "MptOverflowMenu",
    "MptWebViewFrame",
];

const ALLOWED_ENTRY_KINDS: &[&str] = &[
    "inproc-dotnet",
    "grpc-ipc",
    "package-runtime",
    "http",
    "jsonrpc-stdio",
];

const ALLOWED_COMMAND_KINDS: &[&str] = &["action", "open", "toggle", "search", "form"];

#[derive(Debug, Clone)]
pub struct ValidationIssue {
    pub path: String,
    pub severity: &'static str,
    pub message: String,
}

#[derive(Debug, Clone)]
pub struct PackageValidationReport {
    pub package_dir: String,
    pub issues: Vec<ValidationIssue>,
}

impl PackageValidationReport {
    pub fn is_valid(&self) -> bool {
        self.issues.iter().all(|i| i.severity != "error")
    }
}

/// Handles `mpt validate [tool <dir>|contracts [dir]|abi ...|<package-dir>]`.
pub fn run_validate<W: Write + ?Sized, E: Write + ?Sized>(
    args: &[String],
    repo_root: &Path,
    stdout: &mut W,
    stderr: &mut E,
) -> i32 {
    match args.first().map(String::as_str) {
        Some("tool") => run_validate_tool(&args[1..], stdout, stderr),
        Some("contracts") => run_validate_contracts(&args[1..], repo_root, stdout, stderr),
        Some("abi") => run_validate_abi(&args[1..], stdout, stderr),
        _ => {
            let dir = positional_args(args)
                .into_iter()
                .next()
                .map(Path::new)
                .map(make_absolute_lossy)
                .unwrap_or_else(|| repo_root.join("modules"));
            let reports = validate_package_root(&dir);
            match reports {
                Ok(list) => print_reports(&list, stdout),
                Err(err) => {
                    write_line_tolerant(stderr, &format!("error: {err}"));
                    1
                }
            }
        }
    }
}

fn run_validate_tool<W: Write + ?Sized, E: Write + ?Sized>(
    args: &[String],
    stdout: &mut W,
    stderr: &mut E,
) -> i32 {
    let target = args.first().map(String::as_str).unwrap_or("");
    if target.is_empty() {
        write_line_tolerant(stderr, "Tool directory was not found: ");
        return 2;
    }
    let path = make_absolute_lossy(Path::new(target));
    if !path.exists() {
        write_line_tolerant(stderr, &format!("Tool directory was not found: {target}"));
        return 2;
    }
    let (tool_dir, manifest_path) = if path.is_file() {
        (
            path.parent().map(Path::to_path_buf).unwrap_or_default(),
            path,
        )
    } else {
        (path.clone(), path.join("tool.json"))
    };
    if !manifest_path.is_file() {
        write_line_tolerant(
            stderr,
            &format!("tool.json was not found: {}", manifest_path.display()),
        );
        return 1;
    }

    let (manifest, _) = match read_tool_manifest_file(&manifest_path) {
        Ok(Some(res)) => res,
        Ok(None) => {
            write_line_tolerant(
                stderr,
                &format!("error: File carries no tool manifest signal: {}", manifest_path.display()),
            );
            return 1;
        }
        Err(err) => {
            write_line_tolerant(stderr, &format!("error: {err}"));
            return 1;
        }
    };

    let mut errors = validate_tool_manifest(&manifest);
    for route in &manifest.routes {
        let Some(surface) = &route.surface else {
            errors.push(format!("route '{}' requires a surface object.", route.route_id));
            continue;
        };
        if let Err(err) = validate_relative_asset(&tool_dir, &surface.static_root, "staticRoot", false) {
            errors.push(err);
        }
        if let Err(err) = validate_relative_asset(&tool_dir, &surface.assembly, "assembly", true) {
            errors.push(err);
        }
    }
    if let Some(settings) = &manifest.settings {
        if let Err(err) = validate_relative_asset(&tool_dir, &settings.schema, "settings.schema", false) {
            errors.push(err);
        }
    }

    if !errors.is_empty() {
        for err in errors {
            write_line_tolerant(stderr, &format!("error: {err}"));
        }
        return 1;
    }

    write_line_tolerant(
        stdout,
        &format!(
            "Tool validation passed: dev.{} ({}).",
            manifest.tool_id, manifest.r#type
        ),
    );
    0
}

fn validate_relative_asset(
    tool_dir: &Path,
    value: &str,
    label: &str,
    allow_missing_build_output: bool,
) -> Result<(), String> {
    if value.trim().is_empty() {
        return Ok(());
    }
    let lower = value.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        return Ok(());
    }
    let resolved = resolve_package_relative(tool_dir, value)
        .map_err(|err| format!("{label}: {err} ({value})"))?;
    if !allow_missing_build_output && !resolved.exists() {
        return Err(format!("{label} was not found: {}", resolved.display()));
    }
    Ok(())
}

fn run_validate_abi<W: Write + ?Sized, E: Write + ?Sized>(
    args: &[String],
    stdout: &mut W,
    stderr: &mut E,
) -> i32 {
    if has_help_flag(args) {
        write_line_tolerant(
            stdout,
            "Usage: mpt validate abi --host <RunnerDir> [--shell <ShellDir>] --modules <ModulesDir>",
        );
        write_line_tolerant(
            stdout,
            "Note: .NET PE assembly ABI validation is retired in the pure-Rust MyPowerTools CLI.",
        );
        return 0;
    }
    write_line_tolerant(
        stderr,
        "validate abi is unavailable in the pure-Rust CLI because .NET PE metadata inspection has been retired.",
    );
    2
}

fn run_validate_contracts<W: Write + ?Sized, E: Write + ?Sized>(
    args: &[String],
    repo_root: &Path,
    stdout: &mut W,
    stderr: &mut E,
) -> i32 {
    let dir = positional_args(args)
        .into_iter()
        .next()
        .map(Path::new)
        .map(make_absolute_lossy)
        .unwrap_or_else(|| repo_root.join("modules"));
    let _schemas = get_option(args, "--schemas");
    let packages = match discover_packages(&dir) {
        Ok(p) => p,
        Err(err) => {
            write_line_tolerant(stderr, &format!("error: {err}"));
            return 1;
        }
    };

    let mut issues = Vec::new();
    let mut command_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut module_count = 0usize;

    for pkg in &packages {
        if let Ok(report) = validate_package_directory(&pkg.directory) {
            issues.extend(report.issues.into_iter().filter(|i| i.severity == "error"));
        }
        for module in &pkg.modules {
            module_count += 1;
            let (cmd_count, surface_count, has_dash, settings_state, logs_state) =
                validate_module_contract(pkg, module, &mut issues, &mut command_counts);
            write_line_tolerant(
                stdout,
                &format!(
                    "contract: {} state=static commands={cmd_count} surfaces={surface_count} dashboard={has_dash} settings={settings_state} logs={logs_state}",
                    module.manifest.id
                ),
            );
        }
    }

    for (cmd_id, count) in command_counts {
        if count > 1 {
            issues.push(ValidationIssue {
                path: dir.to_string_lossy().into_owned(),
                severity: "error",
                message: format!("Duplicate command id '{cmd_id}'."),
            });
        }
    }

    for issue in &issues {
        write_line_tolerant(
            stdout,
            &format!("{}: {}: {}", issue.severity, issue.path, issue.message),
        );
    }

    let valid = issues.iter().all(|i| i.severity != "error");
    if valid {
        write_line_tolerant(
            stdout,
            &format!(
                "Module contract validation passed: {} packages, {module_count} modules.",
                packages.len()
            ),
        );
        0
    } else {
        1
    }
}

fn validate_module_contract(
    pkg: &DiscoveredPackage,
    module: &DiscoveredModule,
    issues: &mut Vec<ValidationIssue>,
    command_counts: &mut BTreeMap<String, usize>,
) -> (usize, usize, bool, &'static str, &'static str) {
    let mod_id = &module.manifest.id;
    let mut has_dash = false;
    let mut has_settings = false;
    let mut has_logs = false;
    let mut surface_count = 0usize;

    for rel in &module.manifest.ui_surfaces {
        let surface_path = match resolve_package_relative(&pkg.directory, rel)
            .or_else(|_| resolve_package_relative(&module.directory, rel))
        {
            Ok(p) => p,
            Err(err) => {
                issues.push(ValidationIssue {
                    path: rel.clone(),
                    severity: "error",
                    message: err,
                });
                continue;
            }
        };
        if !surface_path.is_file() {
            issues.push(ValidationIssue {
                path: surface_path.to_string_lossy().into_owned(),
                severity: "error",
                message: "UI surface file does not exist.".to_owned(),
            });
            continue;
        }
        surface_count += 1;
        if let Ok(text) = std::fs::read_to_string(&surface_path) {
            if let Ok(val) = parse_jsonc(&text) {
                if let Some(obj) = val.as_object() {
                    let kind = get_str_ci(obj, "kind").unwrap_or("");
                    if kind.eq_ignore_ascii_case("dashboard-card") {
                        has_dash = true;
                    } else if kind.eq_ignore_ascii_case("settings") {
                        has_settings = true;
                    } else if kind.eq_ignore_ascii_case("logs") {
                        has_logs = true;
                    }
                    if let Some(surface_mod) = get_str_ci(obj, "moduleId") {
                        if !surface_mod.eq_ignore_ascii_case(mod_id) {
                            issues.push(ValidationIssue {
                                path: surface_path.to_string_lossy().into_owned(),
                                severity: "error",
                                message: format!(
                                    "UI surface moduleId '{surface_mod}' does not match '{mod_id}'."
                                ),
                            });
                        }
                    }
                    check_ui_surface_contract(&surface_path, obj, issues);
                }
            }
        }
    }

    if !has_dash {
        issues.push(ValidationIssue {
            path: module.manifest_path.to_string_lossy().into_owned(),
            severity: "error",
            message: format!("Module '{mod_id}' does not declare a dashboard-card UI surface."),
        });
    }

    let caps_settings = module
        .manifest
        .capabilities
        .iter()
        .any(|c| c.eq_ignore_ascii_case("settings"));
    let caps_logs = module
        .manifest
        .capabilities
        .iter()
        .any(|c| c.eq_ignore_ascii_case("logs"));
    if caps_settings && !has_settings {
        issues.push(ValidationIssue {
            path: module.manifest_path.to_string_lossy().into_owned(),
            severity: "error",
            message: format!("Module '{mod_id}' declares settings but has no settings UI surface."),
        });
    }
    if caps_logs && !has_logs {
        issues.push(ValidationIssue {
            path: module.manifest_path.to_string_lossy().into_owned(),
            severity: "error",
            message: format!("Module '{mod_id}' declares logs but has no logs UI surface."),
        });
    }

    let cmd_ids = read_module_command_ids(pkg, module, issues);
    for id in &cmd_ids {
        *command_counts.entry(id.to_ascii_lowercase()).or_insert(0) += 1;
    }
    if cmd_ids.is_empty() {
        issues.push(ValidationIssue {
            path: module.manifest_path.to_string_lossy().into_owned(),
            severity: "error",
            message: format!("Module '{mod_id}' has no indexed commands."),
        });
    }

    let settings_state = if caps_settings {
        if has_settings { "static-surface" } else { "missing" }
    } else {
        "unsupported"
    };
    let logs_state = if caps_logs {
        if has_logs { "static-surface" } else { "missing" }
    } else {
        "unsupported"
    };

    (cmd_ids.len(), surface_count, has_dash, settings_state, logs_state)
}

fn check_ui_surface_contract(
    path: &Path,
    obj: &serde_json::Map<String, Value>,
    issues: &mut Vec<ValidationIssue>,
) {
    let states: HashSet<String> = get_ci(obj, "states")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(|s| s.to_ascii_lowercase())
                .collect()
        })
        .unwrap_or_default();
    for req in ALLOWED_UI_STATES {
        if !states.contains(*req) {
            issues.push(ValidationIssue {
                path: path.to_string_lossy().into_owned(),
                severity: "error",
                message: format!("Missing required UI state '{req}'."),
            });
        }
    }
    if let Some(uses) = get_ci(obj, "uses").and_then(Value::as_array) {
        for item in uses {
            if let Some(name) = item.as_str() {
                if !ALLOWED_UI_COMPONENTS.contains(&name) {
                    issues.push(ValidationIssue {
                        path: path.to_string_lossy().into_owned(),
                        severity: "error",
                        message: format!(
                            "Component '{name}' is outside the Shell component whitelist."
                        ),
                    });
                }
            }
        }
    }
}

fn read_module_command_ids(
    pkg: &DiscoveredPackage,
    module: &DiscoveredModule,
    issues: &mut Vec<ValidationIssue>,
) -> Vec<String> {
    let cmd_path = if let Some(rel) = module
        .manifest
        .static_indexes
        .get("commands")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        match resolve_package_relative(&pkg.directory, rel) {
            Ok(p) => Some(p),
            Err(err) => {
                issues.push(ValidationIssue {
                    path: rel.to_owned(),
                    severity: "error",
                    message: err,
                });
                None
            }
        }
    } else {
        let default = module.directory.join("commands.index.json");
        default.is_file().then_some(default)
    };

    let Some(path) = cmd_path else {
        return Vec::new();
    };
    if !path.is_file() {
        issues.push(ValidationIssue {
            path: path.to_string_lossy().into_owned(),
            severity: "error",
            message: "commands.index.json does not exist.".to_owned(),
        });
        return Vec::new();
    }
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(err) => {
            issues.push(ValidationIssue {
                path: path.to_string_lossy().into_owned(),
                severity: "error",
                message: err.to_string(),
            });
            return Vec::new();
        }
    };
    let parsed = match parse_jsonc(&text) {
        Ok(v) => v,
        Err(err) => {
            issues.push(ValidationIssue {
                path: path.to_string_lossy().into_owned(),
                severity: "error",
                message: err.to_string(),
            });
            return Vec::new();
        }
    };
    let arr = parsed
        .as_array()
        .or_else(|| parsed.as_object().and_then(|o| get_ci(o, "commands")?.as_array()));
    let Some(commands) = arr else {
        return Vec::new();
    };

    let mut ids = Vec::new();
    for entry in commands {
        let Some(obj) = entry.as_object() else {
            issues.push(ValidationIssue {
                path: path.to_string_lossy().into_owned(),
                severity: "error",
                message: "Command entry must be a JSON object.".to_owned(),
            });
            continue;
        };
        let id = get_str_ci(obj, "id").unwrap_or("");
        let title = get_str_ci(obj, "title").unwrap_or("");
        let kind = get_str_ci(obj, "kind").unwrap_or("");
        if id.is_empty() || title.is_empty() || !ALLOWED_COMMAND_KINDS.contains(&kind) {
            issues.push(ValidationIssue {
                path: path.to_string_lossy().into_owned(),
                severity: "error",
                message: format!(
                    "Command entry '{id}' failed command.schema.json validation (requires id, title, kind)."
                ),
            });
            continue;
        }
        ids.push(id.to_owned());
    }
    ids
}

/// Validates all packages discovered under `root`.
pub fn validate_package_root(root: &Path) -> Result<Vec<PackageValidationReport>, String> {
    let packages = discover_packages(root)?;
    let mut reports = Vec::with_capacity(packages.len());
    for pkg in packages {
        reports.push(validate_package_directory(&pkg.directory)?);
    }
    Ok(reports)
}

/// Validates a single package directory structurally.
pub fn validate_package_directory(package_dir: &Path) -> Result<PackageValidationReport, String> {
    let mut issues = Vec::new();
    let abs_dir = make_absolute_lossy(package_dir);
    let package_path = abs_dir.join("package.json");
    if !package_path.is_file() {
        issues.push(ValidationIssue {
            path: abs_dir.to_string_lossy().into_owned(),
            severity: "info",
            message: "Single-module package synthesized from module.json.".to_owned(),
        });
    }

    let pkg = match crate::tools::read_package_directory(&abs_dir) {
        Ok(p) => p,
        Err(err) => {
            issues.push(ValidationIssue {
                path: abs_dir.to_string_lossy().into_owned(),
                severity: "error",
                message: err,
            });
            return Ok(PackageValidationReport {
                package_dir: abs_dir.to_string_lossy().into_owned(),
                issues,
            });
        }
    };

    if package_path.is_file() {
        if pkg.manifest.schema_version.trim().is_empty() {
            issues.push(err_issue(&package_path, "package schemaVersion is required."));
        }
        if !is_valid_package_id(&pkg.manifest.id) {
            issues.push(err_issue(
                &package_path,
                &format!("package id '{}' must match ^[a-z0-9][a-z0-9-]*$.", pkg.manifest.id),
            ));
        }
        if pkg.manifest.display_name.trim().is_empty() {
            issues.push(err_issue(&package_path, "package displayName is required."));
        }
        if pkg.manifest.version.trim().is_empty() {
            issues.push(err_issue(&package_path, "package version is required."));
        }
    }

    for module in &pkg.modules {
        let m = &module.manifest;
        if m.schema_version.trim().is_empty() {
            issues.push(err_issue(&module.manifest_path, "module schemaVersion is required."));
        }
        if !is_valid_id(&m.id) {
            issues.push(err_issue(
                &module.manifest_path,
                &format!("module id '{}' must match ^[a-z0-9][a-z0-9.-]*$.", m.id),
            ));
        }
        if !is_valid_package_id(&m.package_id) {
            issues.push(err_issue(
                &module.manifest_path,
                &format!("module packageId '{}' must match ^[a-z0-9][a-z0-9-]*$.", m.package_id),
            ));
        }
        if m.entrypoints.is_empty() {
            issues.push(err_issue(
                &module.manifest_path,
                "module entrypoints must declare at least one entrypoint.",
            ));
        }
        for ep in &m.entrypoints {
            if !ALLOWED_ENTRY_KINDS.contains(&ep.kind.as_str()) {
                issues.push(err_issue(
                    &module.manifest_path,
                    &format!("Unknown entrypoint kind '{}'.", ep.kind),
                ));
            }
            if !(0..=100).contains(&ep.priority) {
                issues.push(err_issue(
                    &module.manifest_path,
                    &format!("Entrypoint priority {} must be within 0..=100.", ep.priority),
                ));
            }
        }
        for rel in &m.tools {
            match resolve_package_relative(&module.directory, rel) {
                Ok(tool_path) => match read_tool_manifest_file(&tool_path) {
                    Ok(Some((tool, _))) => {
                        for err in validate_tool_manifest(&tool) {
                            issues.push(err_issue(&tool_path, &err));
                        }
                    }
                    Ok(None) => issues.push(err_issue(&tool_path, "Tool manifest has no tool signal.")),
                    Err(err) => issues.push(err_issue(&tool_path, &err)),
                },
                Err(err) => issues.push(err_issue(&module.manifest_path, &err)),
            }
        }
        for rel in &m.ui_surfaces {
            match resolve_package_relative(&module.directory, rel) {
                Ok(surface_path) => {
                    if !surface_path.is_file() {
                        issues.push(err_issue(&surface_path, "Referenced file does not exist."));
                    }
                }
                Err(err) => issues.push(err_issue(&module.manifest_path, &err)),
            }
        }
        let _ = read_module_command_ids(&pkg, module, &mut issues);
    }

    Ok(PackageValidationReport {
        package_dir: abs_dir.to_string_lossy().into_owned(),
        issues,
    })
}

fn err_issue(path: &Path, msg: &str) -> ValidationIssue {
    ValidationIssue {
        path: path.to_string_lossy().into_owned(),
        severity: "error",
        message: msg.to_owned(),
    }
}

/// Prints validation reports in legacy format and returns exit code `0` or `1`.
pub fn print_reports<W: Write + ?Sized>(reports: &[PackageValidationReport], stdout: &mut W) -> i32 {
    let mut has_errors = false;
    for report in reports {
        let name = Path::new(&report.package_dir)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&report.package_dir);
        write_line_tolerant(
            stdout,
            &format!("{name}: {}", if report.is_valid() { "valid" } else { "invalid" }),
        );
        for issue in &report.issues {
            write_line_tolerant(
                stdout,
                &format!("  {}: {}: {}", issue.severity, issue.path, issue.message),
            );
            if issue.severity == "error" {
                has_errors = true;
            }
        }
    }
    if has_errors { 1 } else { 0 }
}

/// Handles `mpt inspect [package-dir] [--json]`.
pub fn run_inspect<W: Write + ?Sized, E: Write + ?Sized>(
    args: &[String],
    repo_root: &Path,
    stdout: &mut W,
    stderr: &mut E,
) -> i32 {
    let dir = positional_args(args)
        .into_iter()
        .next()
        .map(Path::new)
        .map(make_absolute_lossy)
        .unwrap_or_else(|| repo_root.join("modules"));
    let packages = match discover_packages(&dir) {
        Ok(list) => list,
        Err(err) => {
            write_line_tolerant(stderr, &format!("error: {err}"));
            return 1;
        }
    };

    if has_flag(args, "--json") {
        let items: Vec<Value> = packages
            .iter()
            .map(|p| {
                json!({
                    "id": p.manifest.id,
                    "version": p.manifest.version,
                    "displayName": p.manifest.display_name,
                    "directory": p.directory.to_string_lossy(),
                    "modules": p.modules.iter().map(|m| json!({
                        "id": m.manifest.id,
                        "displayName": m.manifest.display_name,
                        "entrypoints": m.manifest.entrypoints,
                        "capabilities": m.manifest.capabilities,
                        "requires": m.manifest.requires,
                        "permissions": m.manifest.permissions,
                    })).collect::<Vec<_>>()
                })
            })
            .collect();
        if let Ok(text) = serde_json::to_string_pretty(&items) {
            write_line_tolerant(stdout, &text);
        }
        return 0;
    }

    for package in &packages {
        write_line_tolerant(
            stdout,
            &format!(
                "{} {} - {}",
                package.manifest.id, package.manifest.version, package.manifest.display_name
            ),
        );
        for module in &package.modules {
            let entrypoints = module
                .manifest
                .entrypoints
                .iter()
                .map(|ep| format!("{}:{}", ep.kind, ep.priority))
                .collect::<Vec<_>>()
                .join(", ");
            write_line_tolerant(
                stdout,
                &format!(
                    "  {} - {} [{entrypoints}]",
                    module.manifest.id, module.manifest.display_name
                ),
            );
            let mut caps = module.manifest.capabilities.clone();
            caps.sort_by_key(|c| c.to_ascii_lowercase());
            let caps_text = if caps.is_empty() {
                "none".to_owned()
            } else {
                caps.join(", ")
            };
            write_line_tolerant(stdout, &format!("    capabilities: {caps_text}"));

            let mut reqs = module.manifest.requires.clone();
            reqs.sort_by_key(|r| r.capability.to_ascii_lowercase());
            for req in reqs {
                let kind = if req.required { "required" } else { "optional" };
                let reason = req.reason.unwrap_or_default();
                write_line_tolerant(
                    stdout,
                    &format!("    requires: {} {kind} - {reason}", req.capability),
                );
            }

            if module.manifest.permissions.is_empty() {
                write_line_tolerant(stdout, "    permissions: none");
                continue;
            }
            let mut perms = module.manifest.permissions.clone();
            perms.sort_by_key(|p| p.id.to_ascii_lowercase());
            for perm in perms {
                let cap = perm
                    .capability
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .map(|s| format!(" capability={s}"))
                    .unwrap_or_default();
                write_line_tolerant(
                    stdout,
                    &format!(
                        "    permission: {} level={}{cap} reason={}",
                        perm.id, perm.level, perm.reason
                    ),
                );
            }
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn validates_and_inspects_minimal_package_fixture() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("mpt-cli-validate-{}-{nanos}", std::process::id()));
        let pkg = root.join("sample-pkg");
        std::fs::create_dir_all(&pkg).unwrap();
        std::fs::write(
            pkg.join("module.json"),
            r#"{
              "schemaVersion": "1.0",
              "id": "sample.demo",
              "packageId": "sample-pkg",
              "displayName": "Sample Demo",
              "version": "1.0.0",
              "moduleSdk": "1.0",
              "entrypoints": [{ "kind": "grpc-ipc", "priority": 100, "command": "demo" }],
              "capabilities": ["status", "commands"],
              "permissions": [{ "id": "run-demo", "level": "user", "reason": "Demo run" }]
            }"#,
        )
        .unwrap();

        let reports = validate_package_root(&root).unwrap();
        assert_eq!(reports.len(), 1);
        assert!(reports[0].is_valid(), "{:?}", reports[0].issues);

        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_inspect(&[root.to_string_lossy().into_owned()], &root, &mut out, &mut err);
        assert_eq!(code, 0);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("sample-pkg 1.0.0 - Sample Demo"));
        assert!(text.contains("sample.demo - Sample Demo [grpc-ipc:100]"));
        assert!(text.contains("permission: run-demo level=user reason=Demo run"));

        let _ = std::fs::remove_dir_all(&root);
    }
}
