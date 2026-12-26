//! Native global hotkey dispatch for static catalog module hotkeys.
//!
//! Native Windows and macOS hotkey callbacks call [`Core::handle_native_hotkey`] from
//! dedicated OS message/event threads with a [`tokio::runtime::Handle`]:
//! - Built-in shell/tray actions (`show`, `desktop.show`, `palette`, `desktop.palette`,
//!   `controls`, `close-shell-only`, `quit`) delegate directly to [`Core::tray_action`].
//! - Module hotkeys resolve **exclusively** from the static [`mpt_catalog::desktop_tools`]
//!   catalog's `tool.hotkeys` entries (never from user override command strings, dynamic
//!   panels, or remote inputs), matched by `mpt_storage::legacy_shortcut_id(&tool.module, id)`.
//! - Matched commands are scheduled onto the provided Tokio handle with
//!   `__mptHotkeyReceivedUtc` and `__mptCommandDispatchUtc` so they run headlessly via
//!   [`Core::dispatch`] even when no shell window is open.
//! - Unknown, forged, duplicate, cross-tool, invalid, or disabled-module bindings fail
//!   closed without dispatching commands, broadcasting events, or logging untrusted data.

use crate::Core;
use chrono::{SecondsFormat, Utc};
use mpt_catalog::Tool;
use mpt_protocol::{host::ExecuteCommandRequest, json_to_struct};
use serde_json::{Map, Value};
use uuid::Uuid;

const HOTKEY_RECEIVED_UTC_ARG: &str = "__mptHotkeyReceivedUtc";
const COMMAND_DISPATCH_UTC_ARG: &str = "__mptCommandDispatchUtc";
const MAX_BINDING_ID_LEN: usize = 512;
const MAX_HOTKEY_ID_LEN: usize = 128;
const MAX_COMMAND_ID_LEN: usize = 256;

#[cfg_attr(not(any(windows, target_os = "macos", test)), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
struct ResolvedModuleHotkey {
    tool_id: String,
    module_id: String,
    command_id: String,
}

#[cfg_attr(not(any(windows, target_os = "macos", test)), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
enum NativeHotkeyTarget<'a> {
    TrayAction(&'a str),
    ModuleCommand(ResolvedModuleHotkey),
}

#[cfg_attr(not(any(windows, target_os = "macos", test)), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
enum ModuleHotkeyMatch {
    None,
    Resolved(ResolvedModuleHotkey),
    Rejected,
}

impl Core {
    #[cfg_attr(not(any(windows, target_os = "macos", test)), allow(dead_code))]
    pub(crate) fn handle_native_hotkey(&self, id: &str, handle: &tokio::runtime::Handle) {
        let Some(target) = resolve_native_hotkey(id) else {
            return;
        };
        match target {
            NativeHotkeyTarget::TrayAction(action) => self.tray_action(action),
            NativeHotkeyTarget::ModuleCommand(command) => {
                if self.shutdown.is_cancelled() {
                    return;
                }
                let Some(owner) = mpt_catalog::desktop_tools()
                    .find(|tool| tool.id == command.tool_id && tool.module == command.module_id)
                else {
                    return;
                };
                if !self.catalog.read().enabled(owner) {
                    return;
                }
                let received_utc = utc_now_rfc3339();
                dispatch_resolved_hotkey(self, command, received_utc, handle);
            }
        }
    }
}

#[cfg_attr(not(any(windows, target_os = "macos", test)), allow(dead_code))]
fn is_native_shell_action(id: &str) -> bool {
    matches!(
        id,
        "quit"
            | "close-shell-only"
            | "palette"
            | "desktop.palette"
            | "controls"
            | "show"
            | "desktop.show"
    )
}

#[cfg_attr(not(any(windows, target_os = "macos", test)), allow(dead_code))]
fn resolve_native_hotkey(id: &str) -> Option<NativeHotkeyTarget<'_>> {
    if is_native_shell_action(id) {
        return Some(NativeHotkeyTarget::TrayAction(id));
    }
    match match_module_hotkey(mpt_catalog::desktop_tools(), id) {
        ModuleHotkeyMatch::Resolved(target) => {
            let owner = mpt_tools::owner(&target.command_id)?;
            if owner.id == target.tool_id && owner.module == target.module_id {
                Some(NativeHotkeyTarget::ModuleCommand(target))
            } else {
                None
            }
        }
        ModuleHotkeyMatch::None | ModuleHotkeyMatch::Rejected => None,
    }
}

#[cfg_attr(not(any(windows, target_os = "macos", test)), allow(dead_code))]
fn match_module_hotkey<'a>(
    tools: impl IntoIterator<Item = &'a Tool>,
    id: &str,
) -> ModuleHotkeyMatch {
    if !is_valid_binding_id(id) {
        return ModuleHotkeyMatch::None;
    }
    let tools: Vec<&'a Tool> = tools.into_iter().collect();
    let mut matched: Option<ResolvedModuleHotkey> = None;

    for &tool in &tools {
        if !mpt_catalog::safe_id(&tool.id) || !mpt_catalog::safe_id(&tool.module) {
            continue;
        }
        let Some(hotkeys) = tool.hotkeys.as_array() else {
            continue;
        };
        for entry in hotkeys {
            let Some(hotkey_id) = entry.get("id").and_then(Value::as_str) else {
                continue;
            };
            if !is_valid_hotkey_id(hotkey_id) {
                continue;
            }
            let binding_id = mpt_storage::legacy_shortcut_id(&tool.module, hotkey_id);
            if binding_id.is_empty() || !binding_id.eq_ignore_ascii_case(id) {
                continue;
            }
            if matched.is_some() {
                return ModuleHotkeyMatch::Rejected;
            }
            let Some(command_id) = entry.get("commandId").and_then(Value::as_str) else {
                return ModuleHotkeyMatch::Rejected;
            };
            if !is_valid_static_command_for_tool(&tools, tool, command_id) {
                return ModuleHotkeyMatch::Rejected;
            }
            matched = Some(ResolvedModuleHotkey {
                tool_id: tool.id.clone(),
                module_id: tool.module.clone(),
                command_id: command_id.to_owned(),
            });
        }
    }

    match matched {
        Some(resolved) => ModuleHotkeyMatch::Resolved(resolved),
        None => ModuleHotkeyMatch::None,
    }
}

#[cfg_attr(not(any(windows, target_os = "macos", test)), allow(dead_code))]
fn is_valid_binding_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_BINDING_ID_LEN
        && id == id.trim()
        && !id.chars().any(char::is_control)
}

#[cfg_attr(not(any(windows, target_os = "macos", test)), allow(dead_code))]
fn is_valid_hotkey_id(hotkey_id: &str) -> bool {
    !hotkey_id.is_empty()
        && hotkey_id.len() <= MAX_HOTKEY_ID_LEN
        && hotkey_id == hotkey_id.trim()
        && !hotkey_id.chars().any(char::is_control)
}

#[cfg_attr(not(any(windows, target_os = "macos", test)), allow(dead_code))]
fn is_valid_static_command_for_tool(tools: &[&Tool], owner: &Tool, command_id: &str) -> bool {
    if command_id.is_empty()
        || command_id.len() > MAX_COMMAND_ID_LEN
        || command_id != command_id.trim()
        || command_id.chars().any(char::is_control)
        || command_id
            .as_bytes()
            .get(..8)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"desktop."))
    {
        return false;
    }
    let on_owner = owner
        .commands
        .iter()
        .any(|cmd| cmd.get("id").and_then(Value::as_str) == Some(command_id));
    if !on_owner {
        return false;
    }
    let claimed_by_other = tools.iter().any(|other| {
        (other.id != owner.id || other.module != owner.module)
            && (other
                .commands
                .iter()
                .any(|cmd| cmd.get("id").and_then(Value::as_str) == Some(command_id))
                || (has_prefix_owner(other, command_id) && !has_prefix_owner(owner, command_id)))
    });
    !claimed_by_other
}

#[cfg_attr(not(any(windows, target_os = "macos", test)), allow(dead_code))]
fn has_prefix_owner(tool: &Tool, command_id: &str) -> bool {
    [tool.id.as_str(), tool.module.as_str()]
        .into_iter()
        .any(|prefix| {
            command_id
                .strip_prefix(prefix)
                .is_some_and(|suffix| suffix.starts_with('.'))
        })
}

#[cfg_attr(not(any(windows, target_os = "macos", test)), allow(dead_code))]
fn utc_now_rfc3339() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true)
}

#[cfg_attr(not(any(windows, target_os = "macos", test)), allow(dead_code))]
fn build_command_request(
    command_id: &str,
    received_utc: &str,
    dispatch_utc: &str,
) -> ExecuteCommandRequest {
    let mut args = Map::new();
    args.insert(
        HOTKEY_RECEIVED_UTC_ARG.to_owned(),
        Value::String(received_utc.to_owned()),
    );
    args.insert(
        COMMAND_DISPATCH_UTC_ARG.to_owned(),
        Value::String(dispatch_utc.to_owned()),
    );
    ExecuteCommandRequest {
        invocation_id: format!("hotkey-{}", Uuid::new_v4()),
        command_id: command_id.to_owned(),
        args: Some(json_to_struct(&Value::Object(args))),
    }
}

#[cfg_attr(not(any(windows, target_os = "macos", test)), allow(dead_code))]
fn dispatch_resolved_hotkey(
    core: &Core,
    target: ResolvedModuleHotkey,
    received_utc: String,
    handle: &tokio::runtime::Handle,
) {
    let core = core.clone();
    handle.spawn(async move {
        if core.shutdown.is_cancelled() {
            return;
        }
        let dispatch_utc = utc_now_rfc3339();
        let request = build_command_request(&target.command_id, &received_utc, &dispatch_utc);
        // Core::dispatch re-checks catalog.enabled(owner) before starting the command.
        if let Err(status) = core.dispatch(request) {
            core.logs.log(
                &target.module_id,
                "warning",
                &format!(
                    "hotkey command {} rejected ({:?})",
                    target.command_id,
                    status.code()
                ),
            );
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;
    use mpt_protocol::struct_to_json;
    use mpt_supervisor::Supervisor;
    use parking_lot::Mutex;
    use serde_json::json;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio_util::sync::CancellationToken;

    fn synthetic_tool(id: &str, module: &str, commands: Vec<Value>, hotkeys: Value) -> Tool {
        Tool {
            id: id.to_owned(),
            module: module.to_owned(),
            package: module.to_owned(),
            title: format!("Title {id}"),
            description: format!("Desc {id}"),
            category: "Tools".to_owned(),
            icon: "tool".to_owned(),
            version: "0.1.0".to_owned(),
            mac: true,
            primary: "main".to_owned(),
            pages: Vec::new(),
            units: Vec::new(),
            commands,
            shortcuts: Value::Null,
            hotkeys,
            activation: Value::Null,
            schema: Value::Null,
            permissions: Value::Null,
        }
    }

    fn test_core(
        root: &std::path::Path,
        launches: Arc<Mutex<Vec<(String, String, String)>>>,
    ) -> Core {
        Core::with_supervisor(root.to_path_buf(), |specs| {
            Supervisor::new(specs, |_unit, stop| async move {
                stop.cancelled().await;
                Ok(())
            })
        })
        .expect("build test core")
        .with_launcher(move |surface, tool, route| {
            launches
                .lock()
                .push((surface.to_owned(), tool.to_owned(), route.to_owned()));
            Ok(())
        })
    }

    #[test]
    fn native_shortcut_uses_catalog_owner() {
        let mut saw_paste_image = false;
        let mut checked = 0usize;

        for tool in mpt_catalog::desktop_tools() {
            let Some(hotkeys) = tool.hotkeys.as_array() else {
                continue;
            };
            for entry in hotkeys {
                let Some(hotkey_id) = entry.get("id").and_then(Value::as_str) else {
                    continue;
                };
                let expected_command = entry
                    .get("commandId")
                    .and_then(Value::as_str)
                    .expect("catalog hotkey commandId");
                let binding_id = mpt_storage::legacy_shortcut_id(&tool.module, hotkey_id);

                let expected = ResolvedModuleHotkey {
                    tool_id: tool.id.clone(),
                    module_id: tool.module.clone(),
                    command_id: expected_command.to_owned(),
                };
                assert_eq!(
                    resolve_native_hotkey(&binding_id),
                    Some(NativeHotkeyTarget::ModuleCommand(expected.clone())),
                    "binding {binding_id} must resolve to catalog owner {}",
                    tool.module
                );
                assert_eq!(
                    resolve_native_hotkey(&binding_id.to_ascii_uppercase()),
                    Some(NativeHotkeyTarget::ModuleCommand(expected.clone())),
                    "case-folded binding {binding_id} must keep catalog owner {}",
                    tool.module
                );
                let owner = mpt_tools::owner(expected_command).expect("static command owner");
                assert_eq!(owner.id, tool.id);
                assert_eq!(owner.module, tool.module);
                assert!(
                    tool.commands
                        .iter()
                        .any(|cmd| cmd.get("id").and_then(Value::as_str) == Some(expected_command))
                );
                assert_eq!(
                    resolve_native_hotkey(expected_command),
                    None,
                    "raw command id {expected_command} must not resolve as a native hotkey"
                );
                if tool.id == "paste-image" && hotkey_id == "upload-clipboard-image" {
                    assert_eq!(expected_command, "paste-image.upload");
                    saw_paste_image = true;
                }
                checked += 1;
            }
        }

        assert!(checked > 0, "expected at least one static module hotkey");
        assert!(saw_paste_image, "paste-image hotkey must exist in catalog");
    }

    #[test]
    fn module_hotkey_matching_enforces_same_tool_ownership_and_rejects_bad_entries() {
        let alpha = synthetic_tool(
            "alpha",
            "alpha-suite.alpha",
            vec![
                json!({ "id": "alpha.run" }),
                json!({ "id": "alpha.optional" }),
                json!({ "id": "alpha.shared" }),
                json!({ "id": "beta.spoofed" }),
                json!({ "id": "desktop.fake" }),
            ],
            json!([
                "not-an-object",
                { "id": "bad\nid", "commandId": "alpha.run" },
                {
                    "id": "run-now",
                    "default": "Ctrl+Alt+A",
                    "commandId": "alpha.run",
                    "enabledByDefault": true
                },
                {
                    "id": "optional-action",
                    "commandId": "alpha.optional",
                    "enabledByDefault": false
                },
                { "id": "cross-tool", "commandId": "beta.run" },
                { "id": "shared-cmd", "commandId": "alpha.shared" },
                { "id": "prefix-spoof", "commandId": "beta.spoofed" },
                { "id": "desktop-cmd", "commandId": "desktop.fake" },
                { "id": "missing-cmd", "command": "alpha.run", "command_id": "alpha.run" },
                { "id": "unregistered", "commandId": "alpha.unknown" },
                { "id": "padded", "commandId": " alpha.run " },
                { "id": "control-char", "commandId": "alpha.run\n" },
                { "id": "dup-local", "commandId": "alpha.run" },
                { "id": "dup-local", "commandId": "alpha.invalid" }
            ]),
        );
        let beta = synthetic_tool(
            "beta",
            "beta",
            vec![json!({ "id": "beta.run" }), json!({ "id": "alpha.shared" })],
            json!({ "not": "an-array" }),
        );
        let gamma = synthetic_tool(
            "gamma",
            "alpha-suite.alpha",
            vec![json!({ "id": "gamma.run" })],
            json!([{ "id": "dup-cross", "commandId": "gamma.run" }]),
        );
        let delta = synthetic_tool(
            "delta",
            "alpha-suite.alpha",
            vec![json!({ "id": "delta.run" })],
            json!([{ "id": "dup-cross", "commandId": "delta.run" }]),
        );
        let tools = [&alpha, &beta, &gamma, &delta];

        // Valid enabled-by-default entry uses tool.module for legacy binding id.
        let run_id = mpt_storage::legacy_shortcut_id(&alpha.module, "run-now");
        assert_eq!(
            match_module_hotkey(tools, &run_id),
            ModuleHotkeyMatch::Resolved(ResolvedModuleHotkey {
                tool_id: "alpha".to_owned(),
                module_id: "alpha-suite.alpha".to_owned(),
                command_id: "alpha.run".to_owned(),
            })
        );
        assert_eq!(
            match_module_hotkey(tools, &run_id.to_ascii_uppercase()),
            ModuleHotkeyMatch::Resolved(ResolvedModuleHotkey {
                tool_id: "alpha".to_owned(),
                module_id: "alpha-suite.alpha".to_owned(),
                command_id: "alpha.run".to_owned(),
            })
        );

        // User-bound entry with enabledByDefault=false and no default gesture still resolves.
        let opt_id = mpt_storage::legacy_shortcut_id(&alpha.module, "optional-action");
        assert_eq!(
            match_module_hotkey(tools, &opt_id),
            ModuleHotkeyMatch::Resolved(ResolvedModuleHotkey {
                tool_id: "alpha".to_owned(),
                module_id: "alpha-suite.alpha".to_owned(),
                command_id: "alpha.optional".to_owned(),
            })
        );

        for rejected in [
            "cross-tool",
            "shared-cmd",
            "prefix-spoof",
            "desktop-cmd",
            "missing-cmd",
            "unregistered",
            "padded",
            "control-char",
            "dup-local",
            "dup-cross",
        ] {
            let binding_id = mpt_storage::legacy_shortcut_id(&alpha.module, rejected);
            assert_eq!(
                match_module_hotkey(tools, &binding_id),
                ModuleHotkeyMatch::Rejected,
                "expected {rejected} ({binding_id}) to be rejected"
            );
        }

        // Non-array hotkeys and raw/invalid binding ids yield None.
        let beta_id = mpt_storage::legacy_shortcut_id(&beta.module, "run");
        assert_eq!(match_module_hotkey(tools, &beta_id), ModuleHotkeyMatch::None);
        assert_eq!(
            match_module_hotkey(tools, "alpha.run"),
            ModuleHotkeyMatch::None
        );
        assert_eq!(match_module_hotkey(tools, ""), ModuleHotkeyMatch::None);
        assert_eq!(match_module_hotkey(tools, "   "), ModuleHotkeyMatch::None);
        assert_eq!(
            match_module_hotkey(tools, &format!(" {run_id}")),
            ModuleHotkeyMatch::None
        );
        assert_eq!(
            match_module_hotkey(tools, &format!("{run_id}\n")),
            ModuleHotkeyMatch::None
        );
        let oversized = "a".repeat(MAX_BINDING_ID_LEN + 1);
        assert_eq!(
            match_module_hotkey(tools, &oversized),
            ModuleHotkeyMatch::None
        );
    }

    #[test]
    fn build_command_request_attaches_only_utc_profile_metadata() {
        let received = utc_now_rfc3339();
        let dispatched = utc_now_rfc3339();
        let req = build_command_request("paste-image.upload", &received, &dispatched);

        assert!(req.invocation_id.starts_with("hotkey-"));
        assert!(mpt_catalog::safe_id(&req.invocation_id));
        assert_eq!(req.command_id, "paste-image.upload");

        let args = struct_to_json(req.args.as_ref().expect("args struct"));
        let obj = args.as_object().expect("args object");
        assert_eq!(obj.len(), 2);

        let rec = obj[HOTKEY_RECEIVED_UTC_ARG].as_str().expect("received utc");
        let disp = obj[COMMAND_DISPATCH_UTC_ARG].as_str().expect("dispatch utc");
        assert!(rec.ends_with('Z'));
        assert!(disp.ends_with('Z'));
        let rec_dt = chrono::DateTime::parse_from_rfc3339(rec).expect("valid received rfc3339");
        let disp_dt = chrono::DateTime::parse_from_rfc3339(disp).expect("valid dispatch rfc3339");
        assert!(rec_dt <= disp_dt);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn native_shell_actions_delegate_to_tray_action_from_native_thread() {
        let temp = tempfile::tempdir().expect("tempdir");
        let launches = Arc::new(Mutex::new(Vec::new()));
        let core = test_core(temp.path(), Arc::clone(&launches));
        let handle = tokio::runtime::Handle::current();

        let stop = CancellationToken::new();
        let mut events = core.events.stream(0, stop.clone(), |_| true);

        let worker_core = core.clone();
        let worker_handle = handle.clone();
        std::thread::spawn(move || {
            for action in [
                "show",
                "desktop.show",
                "palette",
                "desktop.palette",
                "controls",
                "close-shell-only",
            ] {
                worker_core.handle_native_hotkey(action, &worker_handle);
            }
        })
        .join()
        .expect("native thread join");

        assert_eq!(
            *launches.lock(),
            vec![
                ("home".to_owned(), String::new(), String::new()),
                ("home".to_owned(), String::new(), String::new()),
                ("palette".to_owned(), String::new(), String::new()),
                ("palette".to_owned(), String::new(), String::new()),
                ("system".to_owned(), String::new(), String::new()),
            ]
        );

        let close_evt = tokio::time::timeout(Duration::from_secs(2), events.next())
            .await
            .expect("close event timeout")
            .expect("stream item")
            .expect("stream ok");
        assert_eq!(close_evt.source_id, "runner");
        assert_eq!(close_evt.r#type, "desktop.close");
        stop.cancel();

        core.handle_native_hotkey("quit", &handle);
        assert!(core.cancellation().is_cancelled());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unknown_disabled_and_cancelled_hotkeys_fail_closed_without_broadcast() {
        let temp = tempfile::tempdir().expect("tempdir");
        let launches = Arc::new(Mutex::new(Vec::new()));
        let core = test_core(temp.path(), Arc::clone(&launches));
        let handle = tokio::runtime::Handle::current();

        let binding_id = mpt_storage::legacy_shortcut_id("paste-image", "upload-clipboard-image");
        core.catalog
            .write()
            .disabled
            .insert("paste-image".to_owned());

        let worker_core = core.clone();
        let worker_handle = handle.clone();
        let disabled_binding = binding_id.clone();
        std::thread::spawn(move || {
            for id in [
                "",
                "   ",
                " show",
                "show ",
                "show\n",
                "paste-image.upload",
                "desktop.autostart",
                "remote-tool-gateway.grant.revoke",
                "file-transfer.forged",
                "custom.panel",
                &*disabled_binding,
            ] {
                worker_core.handle_native_hotkey(id, &worker_handle);
            }
        })
        .join()
        .expect("native thread join");

        // Re-enable module, cancel core, and confirm no dispatch occurs after shutdown.
        core.catalog.write().disabled.remove("paste-image");
        core.cancellation().cancel();
        let cancelled_core = core.clone();
        std::thread::spawn(move || {
            cancelled_core.handle_native_hotkey(&binding_id, &handle);
        })
        .join()
        .expect("cancelled native thread join");

        assert!(launches.lock().is_empty());
        assert_eq!(core.events.seq(), 0);
        assert_eq!(core.logs.seq(), 0);
        let (_, stats) = core.commands.history();
        assert_eq!(stats.added_count, 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dispatch_schedules_on_provided_handle_without_shell_or_secret_logging() {
        let temp = tempfile::tempdir().expect("tempdir");
        let launches = Arc::new(Mutex::new(Vec::new()));
        let core = test_core(temp.path(), Arc::clone(&launches));
        let handle = tokio::runtime::Handle::current();

        let stop = CancellationToken::new();
        let mut logs = core.logs.stream(0, stop.clone(), |_| true);

        let received = "2026-12-26T05:30:00.123456789Z".to_owned();
        let target = ResolvedModuleHotkey {
            tool_id: "test-tool".to_owned(),
            module_id: "test-module".to_owned(),
            command_id: "test-tool.nonexistent".to_owned(),
        };

        let worker_core = core.clone();
        let worker_received = received.clone();
        std::thread::spawn(move || {
            dispatch_resolved_hotkey(&worker_core, target, worker_received, &handle);
        })
        .join()
        .expect("native thread join");

        let entry = tokio::time::timeout(Duration::from_secs(2), logs.next())
            .await
            .expect("log entry timeout")
            .expect("log stream item")
            .expect("log stream ok");
        stop.cancel();

        assert_eq!(entry.module_id, "test-module");
        assert_eq!(entry.level, "warning");
        assert!(entry.message.contains("test-tool.nonexistent"));
        assert!(entry.message.contains("NotFound"));
        assert!(!entry.message.contains(&received));
        assert!(!entry.message.contains("__mpt"));
        assert!(launches.lock().is_empty());
        assert_eq!(core.events.seq(), 0);
        let (_, stats) = core.commands.history();
        assert_eq!(stats.added_count, 0);
    }
}
