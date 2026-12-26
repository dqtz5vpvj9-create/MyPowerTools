//! Pure mapping from `desktop.shortcut` catalog tool IDs to desktop intents.
//! Native shell shortcuts (`palette`, `show`) are handled before this runs.
use crate::pages::{BUILTINS, Intent};
use mpt_catalog::Tool;
use serde_json::{Value, json};

pub(super) fn resolve(id: &str, shell: &Value) -> Option<Intent> {
    if !mpt_catalog::safe_id(id)
        || matches!(id, "palette" | "show" | "quit" | "controls")
        || shell.get("connected").and_then(Value::as_bool) == Some(false)
    {
        return None;
    }
    let (tool, sc) = mpt_catalog::desktop_tools()
        .find_map(|t| Some((t, t.shortcuts.as_array()?.iter().find(|s| s["id"] == id)?)))?;
    if !tool_enabled(shell, &tool.id) {
        return None;
    }
    let on_tool = shell.get("_route").and_then(Value::as_str) == Some(tool.id.as_str());
    let Some(cmd_id) = shortcut_command_id(id) else {
        return (!on_tool).then(|| navigate_to(&tool.id, shortcut_route(tool, sc)));
    };
    let manifest = tool.commands.iter().find(|c| c["id"] == cmd_id);
    let live = find_command(shell.get("commands"), cmd_id).filter(|c| {
        c["module"].as_str().map_or_else(|| manifest.is_some(), |m| m == tool.module.as_str())
    });
    if let Some(cmd) = live {
        if cmd_id != "xbrd.open.panel" && cmd["execution"]["type"] == "navigation" {
            return navigation_intent(&cmd["execution"], shell, tool, sc);
        }
        if on_tool && is_safe_command(cmd_id, cmd) && manifest.is_none_or(|m| is_safe_command(cmd_id, m)) {
            return Some((cmd_id.to_owned(), json!({})));
        }
    }
    (!on_tool).then(|| navigate_to(&tool.id, shortcut_route(tool, sc)))
}

fn shortcut_command_id(id: &str) -> Option<&str> {
    match id {
        "input-monitor.ui.refresh" => Some("input-monitor.snapshot"),
        "input-monitor.ui.rest" => Some("input-monitor.rest"),
        // `input-monitor.pause` takes `paused` (rest.rs); others lack safe zero-arg commands.
        "input-monitor.ui.pause" | "input-monitor.ui.previous-day" | "input-monitor.ui.next-day"
        | "input-monitor.ui.today" | "input-monitor.ui.capture-toggle" => None,
        other => Some(other),
    }
}
fn find_command<'a>(cmds: Option<&'a Value>, id: &str) -> Option<&'a Value> {
    cmds?.as_array()?.iter().find(|c| c["id"] == id)
}
fn tool_enabled(shell: &Value, id: &str) -> bool {
    shell.get("tools").and_then(Value::as_array).is_some_and(|tools| {
        tools.iter().any(|t| t["id"] == id && t["enabled"] == true && t["state"] != "disabled")
    })
}
fn shortcut_route<'a>(tool: &'a Tool, sc: &Value) -> &'a str {
    let ctx = sc["context"].as_str().unwrap_or_default();
    if ctx.is_empty() || !mpt_catalog::safe_id(ctx) {
        return tool.primary.as_str();
    }
    tool.pages.iter().find(|p| p.id == ctx).map_or(tool.primary.as_str(), |p| p.id.as_str())
}
fn navigate_to(id: &str, route: &str) -> Intent {
    let args = if route.is_empty() { json!({"id": id}) } else { json!({"id": id, "route": route}) };
    ("navigate".to_owned(), args)
}
fn navigation_intent(exec: &Value, shell: &Value, fb: &Tool, sc: &Value) -> Option<Intent> {
    let first = |keys: &[&str]| keys.iter().find_map(|k| exec[*k].as_str().filter(|s| !s.is_empty()));
    let id = first(&["toolId", "id", "surface"]).unwrap_or(&fb.id);
    let route = first(&["routeId", "route"]).unwrap_or_default();
    let valid_route = route.is_empty() || mpt_catalog::safe_id(route);
    if !mpt_catalog::safe_id(id) || !valid_route || (!BUILTINS.contains(&id) && !tool_enabled(shell, id)) {
        return None;
    }
    let route = if !route.is_empty() { route } else if id == fb.id { shortcut_route(fb, sc) } else { "" };
    Some(navigate_to(id, route))
}
fn is_false_or_null(v: &Value) -> bool { v.is_null() || v.as_bool() == Some(false) }

fn is_safe_command(id: &str, cmd: &Value) -> bool {
    let destructive = id.split(['.', '-', '_']).any(|p| {
        matches!(p.to_ascii_lowercase().as_str(),
            "clear" | "delete" | "remove" | "uninstall" | "rollback"
            | "migrate" | "install" | "clean" | "revoke" | "purge")
    });
    let kind_ok = cmd.get("kind").is_none_or(|v| v.is_null() || matches!(v.as_str(), Some("" | "action" | "query")));
    let params_ok = cmd.get("parameters").is_none_or(|v| v.is_null() || v.as_array().is_some_and(Vec::is_empty));
    let danger_ok = ["danger", "dangerLevel"].iter().all(|k| {
        cmd.get(*k).is_none_or(|v| {
            v.is_null() || v.as_str().is_some_and(|s| matches!(s.to_ascii_lowercase().as_str(), "" | "none" | "low" | "normal"))
        })
    });
    !destructive && kind_ok && params_ok && danger_ok
        && cmd.get("requiresElevation").is_none_or(is_false_or_null)
        && !cmd.get("constraints").is_some_and(has_unsafe_constraint)
        && safe_execution(cmd.get("execution"))
}
fn safe_execution(exec: Option<&Value>) -> bool {
    let Some(opt) = exec.filter(|v| !v.is_null()).map(Value::as_object) else { return true };
    let Some(map) = opt else { return false };
    let type_ok = map.get("type").is_none_or(|v| {
        v.is_null() || matches!(v.as_str(), Some("" | "module.execute" | "tool.runtime" | "host.status.refresh"))
    });
    let flags = ["brokerApprovalOnly", "mutatesSystemState", "requiresElevatedWrites", "runsExternalProcesses"];
    let approval_ok = map.get("approval").is_none_or(|v| v.is_null() || v.as_str() == Some(""));
    type_ok && approval_ok
        && flags.iter().all(|k| map.get(*k).is_none_or(is_false_or_null))
        && !map.get("constraints").is_some_and(has_unsafe_constraint)
}
fn has_unsafe_constraint(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Array(items) => items.iter().any(|item| {
            item.as_str().is_none_or(|s| {
                matches!(s.to_ascii_lowercase().as_str(),
                    "mutatessystemstate" | "requireselevatedwrites" | "runsexternalprocesses")
            })
        }),
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shell_fixture(enabled: bool) -> Value {
        let state = if enabled { "ready" } else { "disabled" };
        let tools: Vec<_> = mpt_catalog::desktop_tools()
            .map(|t| json!({"id": t.id, "module": t.module, "enabled": enabled, "state": state}))
            .collect();
        let commands: Vec<_> = mpt_catalog::desktop_tools()
            .flat_map(|t| t.commands.iter().map(|c| { let mut c = c.clone(); c["module"] = json!(t.module); c }))
            .collect();
        json!({"connected": true, "tools": tools, "commands": commands})
    }
    fn catalog_cmd(tool: &str, id: &str) -> &'static Value {
        mpt_catalog::find(tool).unwrap().commands.iter().find(|c| c["id"] == id).unwrap()
    }

    #[test]
    fn guards_native_unsafe_disabled_and_navigation_shortcuts() {
        let (disabled, enabled) = (shell_fixture(false), shell_fixture(true));
        for id in ["palette", "show", "quit", "", "../escape", "runner.command-palette", "missing"] {
            assert!(resolve(id, &enabled).is_none(), "{id}");
        }
        for (tool, id) in [
            ("adb-forwarder", "adb-forwarder.portproxy.apply"),
            ("smartbird-thermostat", "smartbird-thermostat.config.save"),
            ("smartbird-thermostat", "smartbird-thermostat.service.restart"),
        ] {
            assert!(!is_safe_command(id, catalog_cmd(tool, id)), "{id}");
        }
        assert!(is_safe_command("screenease.effect.toggle", catalog_cmd("screenease", "screenease.effect.toggle")));
        assert!(!is_safe_command("x", &json!({"constraints": ["runsExternalProcesses"]})));
        assert!(!is_safe_command("x", &json!({"execution": {"type": "broker.request"}})));
        for tool in mpt_catalog::desktop_tools() {
            for s in tool.shortcuts.as_array().into_iter().flatten() {
                let id = s["id"].as_str().unwrap();
                assert!(resolve(id, &disabled).is_none());
                let mut on = enabled.clone();
                on["_route"] = json!(tool.id);
                if let Some((act, args)) = resolve(id, &on) {
                    if act == "navigate" {
                        let target = args["id"].as_str().unwrap();
                        assert!(BUILTINS.contains(&target) || tool_enabled(&on, target));
                    } else {
                        assert_ne!(act, "xbrd.open.panel");
                        assert!(is_safe_command(&act, find_command(on.get("commands"), &act).unwrap()));
                    }
                }
            }
        }
        let adb = mpt_catalog::find("adb-forwarder").unwrap();
        assert_eq!(shortcut_route(adb, &json!({"context": "settings"})), "settings");
        assert_eq!(shortcut_route(adb, &json!({"context": "missing"})), "forward");
        assert!(navigation_intent(&json!({"toolId": "screenease"}), &disabled, adb, &json!({})).is_none());
        assert_eq!(navigation_intent(&json!({"toolId": "screenease", "routeId": "profiles"}), &enabled, adb, &json!({})), Some(("navigate".into(), json!({"id": "screenease", "route": "profiles"}))));
        assert_eq!(navigation_intent(&json!({"toolId": "settings"}), &disabled, adb, &json!({})), Some(("navigate".into(), json!({"id": "settings"}))));
    }

    #[test]
    fn shortcut_route_supports_borrowed_override() {
        let adb = mpt_catalog::find("adb-forwarder").unwrap();
        let route: &'static str = {
            let override_sc = json!({"context": "settings"});
            shortcut_route(adb, &override_sc)
        };
        assert_eq!(route, "settings");
        for ctx in [json!(""), json!("../rules"), json!("missing"), json!(42)] {
            let fallback: &'static str = {
                let override_sc = json!({"context": ctx});
                shortcut_route(adb, &override_sc)
            };
            assert_eq!(fallback, "forward");
        }
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn input_monitor_manifest_shortcuts_map_safely() {
        let mut shell = shell_fixture(true);
        assert_eq!(resolve("input-monitor.ui.refresh", &shell), Some(("navigate".into(), json!({"id": "input-monitor", "route": "stats"}))));
        shell["_route"] = json!("input-monitor");
        assert_eq!(resolve("input-monitor.ui.refresh", &shell), Some(("input-monitor.snapshot".into(), json!({}))));
        assert_eq!(resolve("input-monitor.ui.rest", &shell), Some(("input-monitor.rest".into(), json!({}))));
        for id in ["pause", "previous-day", "next-day", "today", "capture-toggle"] {
            assert!(resolve(&format!("input-monitor.ui.{id}"), &shell).is_none(), "{id}");
        }
        assert!(!is_safe_command("input-monitor.data.clear", catalog_cmd("input-monitor", "input-monitor.data.clear")));
        assert!(!is_safe_command("local-lag-cleaner.cleanup.apply", catalog_cmd("local-lag-cleaner", "local-lag-cleaner.cleanup.apply")));
        let mut offline = shell.clone();
        offline["connected"] = json!(false);
        assert!(resolve("input-monitor.ui.refresh", &offline).is_none());
        if let Some(c) = shell["commands"].as_array_mut().unwrap().iter_mut().find(|c| c["id"] == "input-monitor.rest") {
            c["parameters"] = json!([{"id": "minutes", "required": true}]);
        }
        assert!(resolve("input-monitor.ui.rest", &shell).is_none());
    }
}
