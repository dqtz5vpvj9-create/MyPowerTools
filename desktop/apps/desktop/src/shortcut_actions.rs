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
    let Some((cmd_id, cmd_args)) = shortcut_command(id) else {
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
        if !has_unsupplied_required_params(cmd_id, cmd, &cmd_args) {
            return Some((cmd_id.to_owned(), cmd_args));
        }
    }
    (!on_tool).then(|| navigate_to(&tool.id, shortcut_route(tool, sc)))
}

fn shortcut_command(id: &str) -> Option<(&str, Value)> {
    match id {
        "input-monitor.ui.refresh" => Some(("input-monitor.snapshot", json!({}))),
        "input-monitor.ui.rest" => Some(("input-monitor.rest", json!({}))),
        // `input-monitor.pause` toggles reminders when `paused` is omitted.
        "input-monitor.ui.pause" => Some(("input-monitor.pause", json!({}))),
        "input-monitor.ui.today" => Some(("input-monitor.stats", json!({"grain": "day"}))),
        // Page-local navigation / toggle shortcuts navigate to the Input Monitor surface.
        "input-monitor.ui.previous-day"
        | "input-monitor.ui.next-day"
        | "input-monitor.ui.capture-toggle" => None,
        other => Some((other, json!({}))),
    }
}
fn has_unsupplied_required_params(cmd_id: &str, cmd: &Value, args: &Value) -> bool {
    if cmd_id == "input-monitor.pause" {
        return false;
    }
    let supplied = args.as_object();
    cmd.get("parameters")
        .and_then(Value::as_array)
        .is_some_and(|params| {
            params.iter().any(|p| {
                let required = p.get("required").and_then(Value::as_bool).unwrap_or(false);
                if !required {
                    return false;
                }
                let has_default = p
                    .get("defaultValue")
                    .is_some_and(|v| !v.is_null() && v.as_str() != Some(""));
                if has_default {
                    return false;
                }
                let param_id = p.get("id").and_then(Value::as_str).unwrap_or_default();
                !supplied.is_some_and(|obj| obj.contains_key(param_id))
            })
        })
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

    #[test]
    fn guards_native_disabled_and_resolves_tool_shortcuts_directly() {
        let (disabled, enabled) = (shell_fixture(false), shell_fixture(true));
        for id in ["palette", "show", "quit", "", "../escape", "runner.command-palette", "missing"] {
            assert!(resolve(id, &enabled).is_none(), "{id}");
        }
        for tool in mpt_catalog::desktop_tools() {
            for s in tool.shortcuts.as_array().into_iter().flatten() {
                let id = s["id"].as_str().unwrap();
                assert!(resolve(id, &disabled).is_none());
                if let Some((act, args)) = resolve(id, &enabled) {
                    if act == "navigate" {
                        let target = args["id"].as_str().unwrap();
                        assert!(BUILTINS.contains(&target) || tool_enabled(&enabled, target));
                    } else {
                        assert!(find_command(enabled.get("commands"), &act).is_some(), "{act}");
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
    fn input_monitor_manifest_shortcuts_execute_directly_or_navigate() {
        let mut shell = shell_fixture(true);
        // Tool shortcuts execute directly even when not currently viewing Input Monitor.
        assert_eq!(resolve("input-monitor.ui.refresh", &shell), Some(("input-monitor.snapshot".into(), json!({}))));
        assert_eq!(resolve("input-monitor.ui.rest", &shell), Some(("input-monitor.rest".into(), json!({}))));
        assert_eq!(resolve("input-monitor.ui.pause", &shell), Some(("input-monitor.pause".into(), json!({}))));
        assert_eq!(resolve("input-monitor.ui.today", &shell), Some(("input-monitor.stats".into(), json!({"grain": "day"}))));
        // UI-only shortcuts navigate to the Input Monitor surface when not already on it.
        for id in ["previous-day", "next-day", "capture-toggle"] {
            assert_eq!(
                resolve(&format!("input-monitor.ui.{id}"), &shell),
                Some(("navigate".into(), json!({"id": "input-monitor", "route": "stats"}))),
                "{id}"
            );
        }
        shell["_route"] = json!("input-monitor");
        for id in ["previous-day", "next-day", "capture-toggle"] {
            assert!(resolve(&format!("input-monitor.ui.{id}"), &shell).is_none(), "{id}");
        }
        let mut offline = shell.clone();
        offline["connected"] = json!(false);
        assert!(resolve("input-monitor.ui.refresh", &offline).is_none());
        if let Some(c) = shell["commands"].as_array_mut().unwrap().iter_mut().find(|c| c["id"] == "input-monitor.rest") {
            c["parameters"] = json!([{"id": "minutes", "required": true}]);
        }
        assert!(resolve("input-monitor.ui.rest", &shell).is_none());
    }
}
