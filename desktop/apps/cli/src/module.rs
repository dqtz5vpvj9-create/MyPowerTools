//! `mpt module list|enable|disable` with live HostControl IPC and offline `modules.enabled.json` parity.

use crate::args::{get_option, has_flag, positional_args, write_line_tolerant};
use crate::ipc_clients::HostControlClient;
use crate::paths::{make_absolute_lossy, resolve_data_root};
use crate::redact::redact;
use crate::time_util::now_rfc3339;
use crate::tool::host_endpoint_option;
use crate::tools::discover_packages;
use mpt_protocol::{host, struct_to_json};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Path, PathBuf};

/// Persistent module enable/disable profile matching `ModuleStateStore.cs` (`state/modules.enabled.json`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModuleStateSnapshot {
    #[serde(rename = "Revision", alias = "revision")]
    pub revision: u64,
    #[serde(rename = "DisabledModules", alias = "disabledModules", default)]
    pub disabled_modules: Vec<String>,
    #[serde(rename = "UpdatedAt", alias = "updatedAt", default)]
    pub updated_at: String,
    #[serde(rename = "DefaultMode", alias = "defaultMode", default = "default_mode")]
    pub default_mode: String,
    #[serde(rename = "EnabledModules", alias = "enabledModules", default)]
    pub enabled_modules: Option<Vec<String>>,
}

fn default_mode() -> String {
    "enabled".to_owned()
}

impl Default for ModuleStateSnapshot {
    fn default() -> Self {
        Self {
            revision: 1,
            disabled_modules: Vec::new(),
            updated_at: now_rfc3339(),
            default_mode: default_mode(),
            enabled_modules: None,
        }
    }
}

impl ModuleStateSnapshot {
    /// Returns true if `module_id` is enabled under this profile (case-insensitive).
    pub fn is_enabled(&self, module_id: &str) -> bool {
        let disabled = self
            .disabled_modules
            .iter()
            .any(|id| id.eq_ignore_ascii_case(module_id));
        if self.default_mode.eq_ignore_ascii_case("allowlist") {
            let listed = self
                .enabled_modules
                .as_deref()
                .unwrap_or(&[])
                .iter()
                .any(|id| id.eq_ignore_ascii_case(module_id));
            listed && !disabled
        } else {
            !disabled
        }
    }

    /// Updates enable/disable state matching `ModuleStateStore.SetModuleEnabled`.
    pub fn set_enabled(&mut self, module_id: &str, enabled: bool) {
        let mut disabled: BTreeSet<String> = self
            .disabled_modules
            .iter()
            .cloned()
            .collect();
        let mut enabled_set: BTreeSet<String> = self
            .enabled_modules
            .clone()
            .unwrap_or_default()
            .into_iter()
            .collect();

        remove_ci(&mut disabled, module_id);
        remove_ci(&mut enabled_set, module_id);

        if self.default_mode.eq_ignore_ascii_case("allowlist") {
            if enabled {
                enabled_set.insert(module_id.to_owned());
            } else {
                disabled.insert(module_id.to_owned());
            }
        } else if !enabled {
            disabled.insert(module_id.to_owned());
        }

        let mut d_vec: Vec<String> = disabled.into_iter().collect();
        d_vec.sort_by_key(|id| id.to_ascii_lowercase());
        let mut e_vec: Vec<String> = enabled_set.into_iter().collect();
        e_vec.sort_by_key(|id| id.to_ascii_lowercase());

        self.revision = self.revision.saturating_add(1);
        self.disabled_modules = d_vec;
        self.enabled_modules = Some(e_vec);
        self.updated_at = now_rfc3339();
    }
}

fn remove_ci(set: &mut BTreeSet<String>, target: &str) {
    set.retain(|item| !item.eq_ignore_ascii_case(target));
}

/// Loads `<data_root>/state/modules.enabled.json`, returning defaults if absent.
pub fn load_module_state(data_root: &Path) -> Result<ModuleStateSnapshot, String> {
    let path = data_root.join("state").join("modules.enabled.json");
    if !path.is_file() {
        return Ok(ModuleStateSnapshot::default());
    }
    let text = std::fs::read_to_string(&path)
        .map_err(|err| format!("Failed to read {}: {err}", path.display()))?;
    serde_json::from_str(&text)
        .map_err(|err| format!("Invalid JSON in {}: {err}", path.display()))
}

/// Atomically writes `<data_root>/state/modules.enabled.json`.
pub fn save_module_state(data_root: &Path, snapshot: &ModuleStateSnapshot) -> Result<(), String> {
    let state_dir = data_root.join("state");
    std::fs::create_dir_all(&state_dir)
        .map_err(|err| format!("Failed to create {}: {err}", state_dir.display()))?;
    let path = state_dir.join("modules.enabled.json");
    let temp = state_dir.join("modules.enabled.json.tmp");
    let body = serde_json::to_string_pretty(snapshot)
        .map_err(|err| format!("Failed to serialize module state: {err}"))?;
    std::fs::write(&temp, body)
        .map_err(|err| format!("Failed to write {}: {err}", temp.display()))?;
    std::fs::rename(&temp, &path)
        .map_err(|err| format!("Failed to replace {}: {err}", path.display()))?;
    Ok(())
}

/// Formats a `host::ModuleDetail` into camelCase JSON matching `proto/mpt_host_control_v1.proto`.
pub fn module_detail_json(detail: &host::ModuleDetail) -> Value {
    json!({
        "moduleId": detail.module_id,
        "packageId": detail.package_id,
        "displayName": detail.display_name,
        "state": detail.state,
        "summary": detail.summary,
        "detailSurface": detail.detail_surface.as_ref().map(struct_to_json),
        "diagnostics": detail.diagnostics.iter().map(|d| json!({
            "id": d.id,
            "label": d.label,
            "state": d.state,
            "detail": d.detail,
        })).collect::<Vec<_>>(),
        "permissions": detail.permissions.iter().map(|p| json!({
            "id": p.id,
            "level": p.level,
            "capability": p.capability,
            "reason": p.reason,
        })).collect::<Vec<_>>(),
        "requirements": detail.requirements.iter().map(|r| json!({
            "capability": r.capability,
            "required": r.required,
            "reason": r.reason,
        })).collect::<Vec<_>>(),
    })
}

/// Handles `mpt module list|detail|enable|disable`.
pub async fn run_module<W: Write + ?Sized, E: Write + ?Sized>(
    args: &[String],
    repo_root: &Path,
    stdout: &mut W,
    stderr: &mut E,
) -> i32 {
    let subcommand = args.first().map(String::as_str).unwrap_or("list");
    let rest = args.get(1..).unwrap_or(&[]);
    let explicit_offline =
        get_option(args, "--modules").is_some() || get_option(args, "--data-root").is_some();
    let json_mode = has_flag(args, "--json");
    let endpoint = host_endpoint_option(args);

    if subcommand == "detail" {
        let Some(module_id) = positional_args(rest).into_iter().next() else {
            write_line_tolerant(stderr, "mpt module detail <module-id> [--json]");
            return 2;
        };
        let data_root = crate::paths::parse_optional_data_root(get_option(args, "--data-root"));
        let mut client = match HostControlClient::connect(endpoint, data_root.as_deref()).await {
            Ok(c) => c,
            Err(err) => {
                write_line_tolerant(stderr, &redact(&err.to_string()));
                return 1;
            }
        };
        return match client.get_module_detail(module_id).await {
            Ok(detail) => {
                if json_mode {
                    write_line_tolerant(
                        stdout,
                        &serde_json::to_string_pretty(&module_detail_json(&detail))
                            .unwrap_or_default(),
                    );
                } else {
                    write_line_tolerant(
                        stdout,
                        &format!(
                            "{} ({}) state={} - {}",
                            detail.module_id, detail.package_id, detail.state, detail.display_name
                        ),
                    );
                    if !detail.summary.is_empty() {
                        write_line_tolerant(stdout, &format!("  {}", detail.summary));
                    }
                    for diag in &detail.diagnostics {
                        write_line_tolerant(
                            stdout,
                            &format!("  diag: {} [{}] {}", diag.id, diag.state, diag.detail),
                        );
                    }
                }
                0
            }
            Err(status) => {
                write_line_tolerant(
                    stderr,
                    &format!("Module detail request failed: {}", redact(status.message())),
                );
                1
            }
        };
    }

    if !explicit_offline && matches!(subcommand, "list" | "enable" | "disable") {
        let id = positional_args(rest).into_iter().next();
        if subcommand != "list" && id.is_none_or(|s| s.trim().is_empty()) {
            write_line_tolerant(stderr, "mpt module <enable|disable> <module-id>");
            return 2;
        }
        match HostControlClient::connect(endpoint, None).await {
            Ok(mut client) => {
                if subcommand == "list" {
                    let include_disabled = has_flag(rest, "--include-disabled");
                    match client.list_modules(include_disabled).await {
                        Ok(resp) => {
                            let mut modules = resp.modules;
                            modules.sort_by_key(|m| m.display_name.to_ascii_lowercase());
                            if json_mode {
                                let filtered: Vec<_> = modules
                                    .iter()
                                    .filter(|m| m.enabled || include_disabled)
                                    .map(|m| {
                                        json!({
                                            "moduleId": m.module_id,
                                            "packageId": m.package_id,
                                            "displayName": m.display_name,
                                            "enabled": m.enabled,
                                            "state": m.state,
                                            "summary": m.summary,
                                        })
                                    })
                                    .collect();
                                write_line_tolerant(
                                    stdout,
                                    &serde_json::to_string_pretty(&filtered).unwrap_or_default(),
                                );
                            } else {
                                for item in modules {
                                    if !item.enabled && !include_disabled {
                                        continue;
                                    }
                                    let flag = if item.enabled { "enabled" } else { "disabled" };
                                    write_line_tolerant(
                                        stdout,
                                        &format!(
                                            "{} {flag} {} - {}",
                                            item.module_id, item.state, item.display_name
                                        ),
                                    );
                                }
                            }
                            return 0;
                        }
                        Err(err) => {
                            if endpoint.is_some() {
                                write_line_tolerant(
                                    stderr,
                                    &format!("Module list failed: {}", redact(err.message())),
                                );
                                return 1;
                            }
                            write_line_tolerant(
                                stderr,
                                &format!(
                                    "Runner unavailable ({}). Showing saved component settings only.",
                                    redact(err.message())
                                ),
                            );
                            return offline_module_list(rest, repo_root, json_mode, stdout, stderr);
                        }
                    }
                } else {
                    let enable = subcommand == "enable";
                    let module_id = id.unwrap();
                    match client.set_module_enabled(module_id, enable).await {
                        Ok(detail) => {
                            let label = if enable { "enabled" } else { "disabled" };
                            if json_mode {
                                write_line_tolerant(
                                    stdout,
                                    &json!({
                                        "moduleId": detail.module_id,
                                        "enabled": enable,
                                        "state": detail.state,
                                    })
                                    .to_string(),
                                );
                            } else {
                                write_line_tolerant(
                                    stdout,
                                    &format!("{module_id}: {label} ({})", detail.state),
                                );
                            }
                            return 0;
                        }
                        Err(err) => {
                            // Never retry a write RPC offline after transport failure.
                            write_line_tolerant(
                                stderr,
                                &format!(
                                    "Could not confirm the component change. Check Runner and list again. {}",
                                    redact(err.message())
                                ),
                            );
                            return 1;
                        }
                    }
                }
            }
            Err(err) => {
                if subcommand == "list" && endpoint.is_none() {
                    write_line_tolerant(
                        stderr,
                        "Runner unavailable. Showing saved component settings only.",
                    );
                    return offline_module_list(rest, repo_root, json_mode, stdout, stderr);
                }
                if subcommand == "list" {
                    write_line_tolerant(
                        stderr,
                        &format!("Module list failed: {}", redact(&err.to_string())),
                    );
                    return 1;
                }
                write_line_tolerant(
                    stderr,
                    &format!(
                        "Could not confirm the component change. Check Runner and list again. {}",
                        redact(&err.to_string())
                    ),
                );
                return 1;
            }
        }
    }

    match subcommand {
        "list" => offline_module_list(rest, repo_root, json_mode, stdout, stderr),
        "enable" => offline_module_set(rest, repo_root, true, json_mode, stdout, stderr),
        "disable" => offline_module_set(rest, repo_root, false, json_mode, stdout, stderr),
        _ => {
            write_line_tolerant(
                stderr,
                "mpt module <list|detail|enable|disable> [module-id] [--include-disabled] [--modules <dir>] [--data-root <dir>]",
            );
            2
        }
    }
}

fn resolve_package_root(args: &[String], repo_root: &Path) -> PathBuf {
    get_option(args, "--modules")
        .map(Path::new)
        .map(make_absolute_lossy)
        .unwrap_or_else(|| repo_root.join("modules"))
}

fn offline_module_list<W: Write + ?Sized, E: Write + ?Sized>(
    args: &[String],
    repo_root: &Path,
    json_mode: bool,
    stdout: &mut W,
    stderr: &mut E,
) -> i32 {
    let data_root = match resolve_data_root(get_option(args, "--data-root")) {
        Ok(d) => d,
        Err(err) => {
            write_line_tolerant(stderr, &err.to_string());
            return 1;
        }
    };
    let state = match load_module_state(&data_root) {
        Ok(s) => s,
        Err(err) => {
            write_line_tolerant(stderr, &err);
            return 1;
        }
    };
    let pkg_root = resolve_package_root(args, repo_root);
    let packages = match discover_packages(&pkg_root) {
        Ok(p) => p,
        Err(err) => {
            write_line_tolerant(stderr, &err);
            return 1;
        }
    };

    let include_disabled = has_flag(args, "--include-disabled");
    let mut rows: Vec<_> = packages
        .into_iter()
        .flat_map(|p| p.modules)
        .map(|m| {
            let enabled = state.is_enabled(&m.manifest.id);
            let status = if enabled { "stopped" } else { "disabled" };
            (m.manifest.id, m.manifest.display_name, m.manifest.package_id, enabled, status)
        })
        .filter(|row| row.3 || include_disabled)
        .collect();
    rows.sort_by_key(|row| row.1.to_ascii_lowercase());

    if json_mode {
        let items: Vec<_> = rows
            .into_iter()
            .map(|(id, name, pkg, enabled, status)| {
                json!({
                    "moduleId": id,
                    "packageId": pkg,
                    "displayName": name,
                    "enabled": enabled,
                    "state": status,
                })
            })
            .collect();
        write_line_tolerant(
            stdout,
            &serde_json::to_string_pretty(&items).unwrap_or_default(),
        );
    } else {
        for (id, name, _, enabled, status) in rows {
            let label = if enabled { "enabled" } else { "disabled" };
            write_line_tolerant(stdout, &format!("{id} {label} {status} - {name}"));
        }
    }
    0
}

fn offline_module_set<W: Write + ?Sized, E: Write + ?Sized>(
    args: &[String],
    repo_root: &Path,
    enabled: bool,
    json_mode: bool,
    stdout: &mut W,
    stderr: &mut E,
) -> i32 {
    let Some(module_id) = positional_args(args).into_iter().next() else {
        write_line_tolerant(
            stdout,
            "mpt module <enable|disable> <module-id> [--modules <package-root>] [--data-root <dir>]",
        );
        return 2;
    };
    let data_root = match resolve_data_root(get_option(args, "--data-root")) {
        Ok(d) => d,
        Err(err) => {
            write_line_tolerant(stderr, &err.to_string());
            return 1;
        }
    };
    let pkg_root = resolve_package_root(args, repo_root);
    let packages = match discover_packages(&pkg_root) {
        Ok(p) => p,
        Err(err) => {
            write_line_tolerant(stderr, &err);
            return 1;
        }
    };
    let found = packages
        .iter()
        .flat_map(|p| &p.modules)
        .find(|m| m.manifest.id.eq_ignore_ascii_case(module_id));
    let Some(module) = found else {
        write_line_tolerant(stderr, &format!("Module not found: {module_id}"));
        return 1;
    };
    let mut state = match load_module_state(&data_root) {
        Ok(s) => s,
        Err(err) => {
            write_line_tolerant(stderr, &err);
            return 1;
        }
    };
    state.set_enabled(&module.manifest.id, enabled);
    if let Err(err) = save_module_state(&data_root, &state) {
        write_line_tolerant(stderr, &err);
        return 1;
    }

    let label = if enabled { "enabled" } else { "disabled" };
    let status = if enabled { "stopped" } else { "disabled" };
    if json_mode {
        write_line_tolerant(
            stdout,
            &json!({
                "moduleId": module.manifest.id,
                "enabled": enabled,
                "state": status,
            })
            .to_string(),
        );
    } else {
        write_line_tolerant(stdout, &format!("{}: {label} ({status})", module.manifest.id));
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[tokio::test]
    async fn offline_enable_disable_persists_state_matching_legacy_format() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("mpt-cli-mod-{}-{nanos}", std::process::id()));
        let modules = root.join("modules");
        let pkg = modules.join("demo-pkg");
        let data = root.join("data");
        std::fs::create_dir_all(&pkg).unwrap();
        std::fs::write(
            pkg.join("module.json"),
            r#"{
              "schemaVersion": "1.0",
              "id": "doubao-agent",
              "packageId": "demo-pkg",
              "displayName": "Doubao Agent",
              "version": "1.0.0",
              "moduleSdk": "1.0",
              "entrypoints": [{ "kind": "grpc-ipc", "priority": 100 }],
              "capabilities": ["status"]
            }"#,
        )
        .unwrap();

        let args = |items: &[&str]| -> Vec<String> { items.iter().map(|s| (*s).to_owned()).collect() };
        let mod_s = modules.to_string_lossy().into_owned();
        let data_s = data.to_string_lossy().into_owned();

        let mut out = Vec::new();
        let code = run_module(
            &args(&["disable", "doubao-agent", "--modules", &mod_s, "--data-root", &data_s]),
            &root,
            &mut out,
            &mut Vec::new(),
        )
        .await;
        assert_eq!(code, 0);
        assert!(String::from_utf8(out).unwrap().contains("doubao-agent: disabled (disabled)"));

        let mut visible = Vec::new();
        run_module(
            &args(&["list", "--modules", &mod_s, "--data-root", &data_s]),
            &root,
            &mut visible,
            &mut Vec::new(),
        )
        .await;
        assert!(!String::from_utf8(visible).unwrap().contains("doubao-agent "));

        let mut all = Vec::new();
        run_module(
            &args(&["list", "--include-disabled", "--modules", &mod_s, "--data-root", &data_s]),
            &root,
            &mut all,
            &mut Vec::new(),
        )
        .await;
        assert!(String::from_utf8(all).unwrap().contains("doubao-agent disabled disabled"));

        let saved_json = std::fs::read_to_string(data.join("state").join("modules.enabled.json")).unwrap();
        assert!(saved_json.contains("\"DisabledModules\""));

        let mut enabled_out = Vec::new();
        let code = run_module(
            &args(&["enable", "doubao-agent", "--modules", &mod_s, "--data-root", &data_s]),
            &root,
            &mut enabled_out,
            &mut Vec::new(),
        )
        .await;
        assert_eq!(code, 0);
        assert!(String::from_utf8(enabled_out).unwrap().contains("doubao-agent: enabled"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn inline_data_root_equals_flag_selects_offline_profile() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("mpt-cli-mod-eq-{}-{nanos}", std::process::id()));
        let modules = root.join("modules");
        let pkg = modules.join("demo-pkg");
        let data = root.join("data");
        std::fs::create_dir_all(&pkg).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(
            pkg.join("module.json"),
            r#"{
              "schemaVersion": "1.0",
              "id": "demo.inline",
              "packageId": "demo-pkg",
              "displayName": "Inline Demo",
              "version": "1.0.0",
              "moduleSdk": "1.0",
              "entrypoints": [{ "kind": "grpc-ipc", "priority": 100 }],
              "capabilities": ["status"]
            }"#,
        )
        .unwrap();

        let args = vec![
            "list".to_owned(),
            format!("--modules={}", modules.display()),
            format!("--data-root={}", data.display()),
        ];
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_module(&args, &root, &mut out, &mut err).await;
        assert_eq!(code, 0);
        assert!(String::from_utf8(out).unwrap().contains("demo.inline enabled stopped"));
        assert!(err.is_empty());

        let _ = std::fs::remove_dir_all(&root);
    }
}
