//! Offline static quality checks for `desktop/`, scripts, and `.github/workflows/rust-desktop.yml`.

use crate::json::{JsonObj, JsonValue};
use std::fs;
use std::path::Path;

/// One static hygiene check result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspaceCheckRecord {
    pub id: String,
    pub passed: bool,
    pub detail: String,
}

impl WorkspaceCheckRecord {
    pub fn to_json(&self) -> JsonValue {
        JsonObj::new()
            .insert("id", JsonValue::String(self.id.clone()))
            .insert("passed", JsonValue::Bool(self.passed))
            .insert("detail", JsonValue::String(self.detail.clone()))
            .build()
    }
}

/// Aggregate result for `check-workspace`.
#[derive(Clone, Debug)]
pub struct WorkspaceCheckReport {
    pub repo_root: String,
    pub records: Vec<WorkspaceCheckRecord>,
    pub passed: bool,
}

impl WorkspaceCheckReport {
    pub fn to_json(&self) -> JsonValue {
        JsonObj::new()
            .insert("schema_version", JsonValue::from_u64(1))
            .insert("mode", JsonValue::String("check-workspace".to_owned()))
            .insert("repo_root", JsonValue::String(self.repo_root.clone()))
            .insert(
                "records",
                JsonValue::Array(self.records.iter().map(WorkspaceCheckRecord::to_json).collect()),
            )
            .insert("passed", JsonValue::Bool(self.passed))
            .build()
    }
}

/// Runs deterministic offline hygiene checks on `desktop/` and `.github/workflows/rust-desktop.yml`.
pub fn check_workspace(repo_root: &Path) -> WorkspaceCheckReport {
    let mut records = Vec::new();
    records.push(check_workflow_policy(repo_root));
    records.push(check_desktop_no_dotnet_runtime(repo_root));
    records.push(check_quality_scripts_no_console_or_side_effects(repo_root));
    records.push(check_quality_crate_zero_deps(repo_root));
    let passed = records.iter().all(|r| r.passed);
    WorkspaceCheckReport {
        repo_root: repo_root.display().to_string(),
        records,
        passed,
    }
}

fn check_workflow_policy(repo_root: &Path) -> WorkspaceCheckRecord {
    let wf_path = repo_root.join(".github/workflows/rust-desktop.yml");
    let Ok(content) = fs::read_to_string(&wf_path) else {
        return WorkspaceCheckRecord {
            id: "W1-workflow-policy".to_owned(),
            passed: false,
            detail: format!("missing workflow file: {}", wf_path.display()),
        };
    };
    let mut problems = Vec::new();
    if content.contains("secrets.") {
        problems.push("workflow references GitHub secrets");
    }
    let has_pr = content.lines().any(|l| {
        let t = l.trim();
        t == "pull_request:" || t.starts_with("pull_request:")
    });
    let has_dispatch = content.lines().any(|l| {
        let t = l.trim();
        t == "workflow_dispatch:" || t.starts_with("workflow_dispatch:")
    });
    if !has_pr || !has_dispatch {
        problems.push("workflow must trigger on pull_request and workflow_dispatch");
    }
    for forbidden_trigger in ["push:", "schedule:", "release:", "repository_dispatch:"] {
        if has_on_section_trigger(&content, forbidden_trigger) {
            problems.push("workflow contains forbidden trigger (only pull_request and workflow_dispatch allowed)");
            break;
        }
    }
    if !content.contains("contents: read") {
        problems.push("workflow must declare least-privilege permissions (contents: read)");
    }
    for forbidden_deploy in ["contents: write", "packages: write", "id-token: write", "gh release create", "scp ", "ssh "] {
        if content.contains(forbidden_deploy) {
            problems.push("workflow contains forbidden write/deploy action");
            break;
        }
    }

    WorkspaceCheckRecord {
        id: "W1-workflow-policy".to_owned(),
        passed: problems.is_empty(),
        detail: if problems.is_empty() {
            "rust-desktop.yml uses pull_request + workflow_dispatch only, zero secrets, least-privilege read permissions".to_owned()
        } else {
            problems.join("; ")
        },
    }
}

fn has_on_section_trigger(yaml: &str, trigger_key: &str) -> bool {
    let mut in_on = false;
    for raw in yaml.lines() {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = raw.len() - raw.trim_start().len();
        if indent == 0 {
            in_on = trimmed == "on:";
            if trimmed.starts_with("on:") && trimmed.contains(trigger_key.trim_end_matches(':')) {
                return true;
            }
            continue;
        }
        if in_on && indent == 2 && trimmed.starts_with(trigger_key) {
            return true;
        }
    }
    false
}

fn check_desktop_no_dotnet_runtime(repo_root: &Path) -> WorkspaceCheckRecord {
    let desktop_dir = repo_root.join("desktop");
    if !desktop_dir.is_dir() {
        return WorkspaceCheckRecord {
            id: "W2-desktop-no-dotnet-runtime".to_owned(),
            passed: false,
            detail: format!("desktop directory missing: {}", desktop_dir.display()),
        };
    }
    let mut files = Vec::new();
    collect_source_files(&desktop_dir, &mut files);

    let forbidden_tokens = [
        "coreclr_initialize",
        "hostfxr_initialize",
        "Command::new(\"dotnet\")",
        "Command::new(\"dotnet.exe\")",
        ".csproj",
        "Microsoft.NETCore.App",
    ];
    let mut violations = Vec::new();
    let mut scanned = 0usize;
    for path in files {
        let rel = path
            .strip_prefix(repo_root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        // Skip the auditor and workspace checker themselves because they hold detection signatures.
        if rel == "desktop/quality/src/audit.rs" || rel == "desktop/quality/src/workspace.rs" {
            continue;
        }
        if rel.starts_with("desktop/quality/tests/") {
            continue;
        }
        let Ok(content) = fs::read_to_string(&path) else {
            continue;
        };
        scanned += 1;
        for token in forbidden_tokens {
            if content.contains(token) {
                violations.push(format!("{rel} contains '{token}'"));
            }
        }
    }
    WorkspaceCheckRecord {
        id: "W2-desktop-no-dotnet-runtime".to_owned(),
        passed: violations.is_empty(),
        detail: if violations.is_empty() {
            format!("scanned {scanned} desktop source files; zero .NET runtime dependencies")
        } else {
            violations.join("; ")
        },
    }
}

fn check_quality_scripts_no_console_or_side_effects(repo_root: &Path) -> WorkspaceCheckRecord {
    let scripts_dir = repo_root.join("desktop/quality/scripts");
    if !scripts_dir.is_dir() {
        return WorkspaceCheckRecord {
            id: "W3-quality-scripts-hygiene".to_owned(),
            passed: true,
            detail: "no desktop/quality/scripts directory present".to_owned(),
        };
    }
    let mut violations = Vec::new();
    let mut scanned = 0usize;
    let Ok(entries) = fs::read_dir(&scripts_dir) else {
        return WorkspaceCheckRecord {
            id: "W3-quality-scripts-hygiene".to_owned(),
            passed: false,
            detail: "unable to read desktop/quality/scripts".to_owned(),
        };
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let Ok(content) = fs::read_to_string(&path) else {
            continue;
        };
        scanned += 1;
        if name.ends_with(".ps1") {
            let lines: Vec<&str> = content.lines().collect();
            for (idx, line) in lines.iter().enumerate() {
                if line.contains("Start-Process") && !line.trim_start().starts_with('#') {
                    let block = lines[idx..lines.len().min(idx + 12)].join("\n");
                    let hidden = block.contains("-WindowStyle Hidden")
                        || block.contains("-NoNewWindow")
                        || block.contains("CreateNoWindow = $true");
                    if !hidden {
                        violations.push(format!(
                            "{name}:{} Start-Process without console window suppression",
                            idx + 1
                        ));
                    }
                }
            }
            for bad in ["Stop-Process", "taskkill", "schtasks", "Register-ScheduledTask", "scp ", "ssh "] {
                if content.lines().any(|l| !l.trim_start().starts_with('#') && l.contains(bad)) {
                    violations.push(format!("{name} contains forbidden side-effect token '{bad}'"));
                }
            }
        } else if name.ends_with(".sh") {
            for bad in ["kill ", "pkill ", "killall ", "launchctl ", "crontab ", "scp ", "ssh ", "open -a "] {
                if content.lines().any(|l| !l.trim_start().starts_with('#') && l.contains(bad)) {
                    violations.push(format!("{name} contains forbidden side-effect token '{bad}'"));
                }
            }
        }
    }
    WorkspaceCheckRecord {
        id: "W3-quality-scripts-hygiene".to_owned(),
        passed: violations.is_empty(),
        detail: if violations.is_empty() {
            format!("scanned {scanned} quality scripts; no visible console launches or deploy/kill/persist actions")
        } else {
            violations.join("; ")
        },
    }
}

fn check_quality_crate_zero_deps(repo_root: &Path) -> WorkspaceCheckRecord {
    let manifest_path = repo_root.join("desktop/quality/Cargo.toml");
    let Ok(content) = fs::read_to_string(&manifest_path) else {
        return WorkspaceCheckRecord {
            id: "W4-quality-crate-offline".to_owned(),
            passed: false,
            detail: format!("missing {}", manifest_path.display()),
        };
    };
    let mut in_deps = false;
    let mut dep_lines = Vec::new();
    for raw in content.lines() {
        let t = raw.trim();
        if t.starts_with('[') && t.ends_with(']') {
            in_deps = t == "[dependencies]" || t == "[dev-dependencies]" || t == "[build-dependencies]";
            continue;
        }
        if in_deps && !t.is_empty() && !t.starts_with('#') {
            dep_lines.push(t.to_owned());
        }
    }
    let has_ed2024 = content.contains("edition = \"2024\"");
    let passed = has_ed2024 && dep_lines.is_empty();
    WorkspaceCheckRecord {
        id: "W4-quality-crate-offline".to_owned(),
        passed,
        detail: if passed {
            "desktop/quality uses edition 2024 with zero external dependencies".to_owned()
        } else if !has_ed2024 {
            "desktop/quality Cargo.toml missing edition = \"2024\"".to_owned()
        } else {
            format!("unexpected external dependencies: {}", dep_lines.join(", "))
        },
    }
}

fn collect_source_files(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if name == "target" || name == ".git" {
            continue;
        }
        if path.is_dir() {
            collect_source_files(&path, out);
        } else if matches!(
            path.extension().and_then(|e| e.to_str()),
            Some("rs") | Some("toml")
        ) {
            out.push(path);
        }
    }
}
