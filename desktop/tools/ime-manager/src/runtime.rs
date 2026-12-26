use crate::models::{
    InputMethodPlan, InputMethodReadOptions, InputMethodSnapshot, RemapActionAuditEntry,
    RemapActionStatus, RuntimeError, SwitchHotkey, SwitchHotkeys, format_rfc3339_utc,
};
use crate::planner::{InputMethodCatalog, InputMethodPlatform, InputMethodPlanner};
use crate::remap::{self, ActionHostLayout, ActionPolicy};
use crate::store;
use crate::tip::{MAX_ENABLED_COUNT, ParsedTipString};
use serde_json::{Map, Value};
use std::path::Path;
use std::time::SystemTime;

pub const COMMAND_HEALTH: &str = "ime-manager.health";
pub const COMMAND_SNAPSHOT: &str = "ime-manager.snapshot";
pub const COMMAND_APPLY: &str = "ime-manager.apply";
pub const COMMAND_BACKUPS: &str = "ime-manager.backups";
pub const COMMAND_ROLLBACK: &str = "ime-manager.rollback";
pub const COMMAND_REMAP_STATUS: &str = "ime-manager.remap.status";
pub const COMMAND_REMAP_INSTALL: &str = "ime-manager.remap.install";
pub const COMMAND_REMAP_MIGRATE: &str = "ime-manager.remap.migrate";
pub const COMMAND_REMAP_UNINSTALL: &str = "ime-manager.remap.uninstall";

const SNAPSHOT_ALLOWED: &[&str] = &["includeAllKeyboardLayouts"];
const APPLY_ALLOWED: &[&str] = &[
    "enabledTipStrings",
    "expectedPlan",
    "expectedWinSpaceMapsToShift",
    "defaultTipString",
    "languageHotkey",
    "layoutHotkey",
    "winSpaceMapsToShift",
    "includeAllKeyboardLayouts",
];
const BACKUPS_ALLOWED: &[&str] = &["limit"];
const ROLLBACK_ALLOWED: &[&str] = &[
    "backupPath",
    "includeAllKeyboardLayouts",
    "restoreWinSpace",
    "expectedPlan",
    "expectedWinSpaceMapsToShift",
];
const REMAP_ACTION_ALLOWED: &[&str] = &["confirmed", "reason", "expectedState"];
const MAX_REASON_LEN: usize = 512;
const MAX_STATE_LEN: usize = 64;
const DEFAULT_BACKUP_LIST_LIMIT: usize = 20;
const MAX_BACKUP_LIST_LIMIT: usize = 50;

/// Injectable host discovery, policy, elevation launcher, and user-identity boundary.
pub struct ActionExecutionContext<'a> {
    pub hosts: &'a ActionHostLayout,
    pub policy: &'a ActionPolicy,
    pub launcher: &'a dyn remap::BrokerLauncher,
    pub identity: &'a dyn remap::UserIdentityProvider,
}

trait ActionExecutionRequestExt {
    fn remap_status(&self, root: &Path) -> RemapActionStatus;
}

impl ActionExecutionRequestExt for Option<&ActionExecutionContext<'_>> {
    fn remap_status(&self, root: &Path) -> RemapActionStatus {
        match self {
            Some(ctx) => remap::evaluate_action_status(root, ctx.hosts, ctx.policy),
            None => {
                let hosts = remap::discover_installed_action_hosts();
                let policy = ActionPolicy::default();
                remap::evaluate_action_status(root, &hosts, &policy)
            }
        }
    }
}

pub async fn execute(root: &Path, command: &str, args: Value) -> anyhow::Result<Value> {
    #[cfg(windows)]
    {
        let platform = crate::platform::windows::WindowsInputMethodPlatform;
        let hosts = remap::discover_installed_action_hosts();
        let policy = ActionPolicy::default();
        let launcher = remap::WindowsShellExecuteBrokerLauncher;
        let identity = remap::WindowsUserIdentityProvider;
        let actions = ActionExecutionContext {
            hosts: &hosts,
            policy: &policy,
            launcher: &launcher,
            identity: &identity,
        };
        execute_with_platform_and_actions(root, command, args, &platform, true, Some(&actions))
    }
    #[cfg(not(windows))]
    {
        let platform = crate::platform::UnsupportedPlatform;
        execute_with_platform_and_actions(root, command, args, &platform, false, None)
    }
}

pub fn execute_with_platform<P: InputMethodPlatform>(
    root: &Path,
    command: &str,
    args: Value,
    platform: &P,
    use_os_mutex: bool,
) -> anyhow::Result<Value> {
    execute_with_platform_and_actions(root, command, args, platform, use_os_mutex, None)
}

pub fn execute_with_platform_and_actions<P: InputMethodPlatform>(
    root: &Path,
    command: &str,
    args: Value,
    platform: &P,
    use_os_mutex: bool,
    actions: Option<&ActionExecutionContext<'_>>,
) -> anyhow::Result<Value> {
    let map = parse_args_object(args)?;
    validate_arguments(command, &map)?;

    match command {
        COMMAND_HEALTH => Ok(serde_json::json!({
            "toolId": store::TOOL_ID,
            "state": if platform.is_supported() { "ready" } else { "unsupported" },
            "runtimeVersion": env!("CARGO_PKG_VERSION"),
            "time": format_rfc3339_utc(SystemTime::now()),
        })),
        COMMAND_BACKUPS => {
            let limit = map
                .get("limit")
                .and_then(Value::as_u64)
                .map(|n| n as usize)
                .unwrap_or(DEFAULT_BACKUP_LIST_LIMIT);
            let backups = store::list_backups(root, limit);
            let mut out = serde_json::json!({
                "backups": backups,
            });
            if let Some(latest) = store::read_latest_backup(root) {
                out["lastBackup"] = serde_json::to_value(latest)?;
            }
            Ok(out)
        }
        COMMAND_REMAP_STATUS => {
            let task = remap::read_task_status(root);
            let remap_actions = actions.remap_status(root);
            let win_space = store::read_win_space_maps_to_shift(root).unwrap_or(false);
            let mut audit = store::read_action_audit(root);
            if audit.len() > 20 {
                let start = audit.len() - 20;
                audit.drain(..start);
            }
            Ok(serde_json::json!({
                "winSpaceTask": task,
                "remapActions": remap_actions,
                "winSpaceMapsToShift": win_space,
                "auditEntries": audit,
            }))
        }
        COMMAND_SNAPSHOT => {
            let task = remap::read_task_status(root);
            let remap_actions = actions.remap_status(root);
            if !platform.is_supported() {
                let snapshot = InputMethodSnapshot::unsupported();
                return Ok(serde_json::json!({
                    "snapshot": snapshot,
                    "conflicts": [],
                    "winSpaceTask": task,
                    "remapActions": remap_actions,
                }));
            }
            let options = read_options(&map);
            let catalog = InputMethodCatalog::new(platform);
            let mut snapshot = catalog
                .read(options)
                .map_err(|e| RuntimeError::new("runtime.failed", e.to_string()))?;
            snapshot.win_space_maps_to_shift =
                store::read_win_space_maps_to_shift(root).unwrap_or(false);
            let conflicts =
                InputMethodPlanner::detect_conflicts(&snapshot, Some(task.installed));
            let last_backup = store::read_latest_backup(root);
            let mut out = serde_json::json!({
                "snapshot": snapshot,
                "conflicts": conflicts,
                "winSpaceTask": task,
                "remapActions": remap_actions,
            });
            if let Some(backup) = last_backup {
                out["lastBackup"] = serde_json::to_value(backup)?;
            }
            Ok(out)
        }
        COMMAND_APPLY => with_apply_locks(root, platform, use_os_mutex, || {
            apply_with_lock(root, &map, platform, actions)
        }),
        COMMAND_ROLLBACK => with_apply_locks(root, platform, use_os_mutex, || {
            rollback_with_lock(root, &map, platform, actions)
        }),
        COMMAND_REMAP_INSTALL | COMMAND_REMAP_MIGRATE | COMMAND_REMAP_UNINSTALL => {
            if !platform.is_supported() {
                return Err(
                    RuntimeError::new("plan.rejected", "输入法管理器仅支持 Windows。").into(),
                );
            }
            let confirmed = map
                .get("confirmed")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !confirmed {
                return Err(RuntimeError::new(
                    "permission.required",
                    "执行受保护任务注册、迁移或卸载前需要用户明确确认。",
                )
                .into());
            }
            let ctx = actions.ok_or_else(|| {
                RuntimeError::new(
                    "permission.required",
                    "受保护任务操作需要显式宿主上下文，已拒绝直接调用。",
                )
            })?;
            let root_mutex = store::root_lock(root);
            let _root_guard = root_mutex.try_lock().map_err(|_| {
                RuntimeError::new("plan.rejected", "另一个输入法设置操作正在运行。")
            })?;
            execute_remap_command(root, command, &map, ctx)
        }
        _ => Err(RuntimeError::new("command.not-found", format!("未知命令 '{command}'。")).into()),
    }
}

fn with_apply_locks<P, F>(
    root: &Path,
    platform: &P,
    use_os_mutex: bool,
    f: F,
) -> anyhow::Result<Value>
where
    P: InputMethodPlatform,
    F: FnOnce() -> anyhow::Result<Value>,
{
    if !platform.is_supported() {
        return Err(RuntimeError::new("plan.rejected", "输入法管理器仅支持 Windows。").into());
    }

    let root_mutex = store::root_lock(root);
    let _root_guard = root_mutex
        .try_lock()
        .map_err(|_| RuntimeError::new("plan.rejected", "另一个输入法设置操作正在运行。"))?;

    #[cfg(windows)]
    let _os_guard = if use_os_mutex {
        Some(
            crate::platform::windows::NamedMutexGuard::try_acquire()
                .map_err(|e| RuntimeError::new("plan.rejected", e.to_string()))?,
        )
    } else {
        None
    };
    #[cfg(not(windows))]
    let _ = use_os_mutex;

    f()
}

fn execute_remap_command(
    root: &Path,
    command: &str,
    args: &Map<String, Value>,
    ctx: &ActionExecutionContext<'_>,
) -> anyhow::Result<Value> {
    let status = remap::evaluate_action_status(root, ctx.hosts, ctx.policy);
    if let Some(expected) = args.get("expectedState").and_then(Value::as_str)
        && !expected.eq_ignore_ascii_case(status.state.wire_name())
    {
        return Err(RuntimeError::new(
            "plan.rejected",
            format!(
                "受保护任务状态已变更（预期 {expected}，当前 {}），请刷新后重试。",
                status.state.wire_name()
            ),
        )
        .into());
    }

    let reason = args
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or("用户确认的 Win+Space 受保护任务操作")
        .to_owned();

    let request = match command {
        COMMAND_REMAP_INSTALL => {
            if !status.install_action.enabled {
                return Err(RuntimeError::new(
                    "plan.rejected",
                    status
                        .install_action
                        .reason
                        .unwrap_or_else(|| "当前不可执行注册操作。".to_owned()),
                )
                .into());
            }
            let source_path = ctx.hosts.remap_executable.clone().ok_or_else(|| {
                RuntimeError::new("plan.rejected", "未找到已安装的 Rust mpt-remap.exe。")
            })?;
            remap::RemapActionRequest::Install {
                data_root: root.to_path_buf(),
                source_path,
                reason,
            }
        }
        COMMAND_REMAP_MIGRATE => {
            if !status.migrate_action.enabled {
                return Err(RuntimeError::new(
                    "plan.rejected",
                    status
                        .migrate_action
                        .reason
                        .unwrap_or_else(|| "当前无需或不可执行迁移操作。".to_owned()),
                )
                .into());
            }
            let source_path = ctx.hosts.remap_executable.clone().ok_or_else(|| {
                RuntimeError::new("plan.rejected", "未找到已安装的 Rust mpt-remap.exe。")
            })?;
            remap::RemapActionRequest::Migrate {
                data_root: root.to_path_buf(),
                source_path,
                reason,
            }
        }
        COMMAND_REMAP_UNINSTALL => {
            if !status.uninstall_action.enabled {
                return Err(RuntimeError::new(
                    "plan.rejected",
                    status
                        .uninstall_action
                        .reason
                        .unwrap_or_else(|| "当前不可执行卸载操作。".to_owned()),
                )
                .into());
            }
            remap::RemapActionRequest::Uninstall {
                data_root: root.to_path_buf(),
                reason,
            }
        }
        _ => {
            return Err(
                RuntimeError::new("command.not-found", format!("未知命令 '{command}'。")).into(),
            );
        }
    };

    let outcome = remap::execute_remap_action(
        &request,
        ctx.hosts,
        ctx.policy,
        ctx.launcher,
        ctx.identity,
        true,
        None,
    )?;
    let task = remap::read_task_status(root);
    let mut payload = serde_json::json!({
        "action": outcome.action,
        "winSpaceTask": task,
        "remapActions": outcome.status,
        "brokerExecutable": outcome.broker_executable,
        "sourceFileName": outcome.source_file_name,
        "userSidVerified": outcome.user_sid_verified,
    });
    if let Some(staged) = outcome.staged_source_path {
        payload["stagedSourcePath"] = Value::String(staged);
    }
    Ok(payload)
}

fn apply_with_lock<P: InputMethodPlatform>(
    root: &Path,
    args: &Map<String, Value>,
    platform: &P,
    actions: Option<&ActionExecutionContext<'_>>,
) -> anyhow::Result<Value> {
    let enabled: Vec<String> = args["enabledTipStrings"]
        .as_array()
        .expect("validated array")
        .iter()
        .map(|v| {
            ParsedTipString::require_canonical(v.as_str().expect("validated str"))
                .expect("validated tip")
        })
        .collect();
    let default_tip = ParsedTipString::require_canonical(
        args["defaultTipString"].as_str().expect("validated str"),
    )
    .expect("validated default tip");
    let language_hotkey = parse_hotkey_value(&args["languageHotkey"], "languageHotkey")?;
    let layout_hotkey = parse_hotkey_value(&args["layoutHotkey"], "layoutHotkey")?;
    let plan = InputMethodPlan {
        enabled_tip_strings: enabled,
        default_tip_string: default_tip,
        hotkeys: SwitchHotkeys {
            language_hotkey,
            layout_hotkey,
        },
    };

    let previous_mapping = store::read_win_space_maps_to_shift(root);
    let win_space_maps_to_shift = match args.get("winSpaceMapsToShift").and_then(Value::as_bool) {
        Some(requested) => requested,
        None => previous_mapping.unwrap_or(false),
    };

    execute_plan_mutation(
        root,
        args,
        platform,
        actions,
        &plan,
        previous_mapping,
        win_space_maps_to_shift,
    )
}

fn rollback_with_lock<P: InputMethodPlatform>(
    root: &Path,
    args: &Map<String, Value>,
    platform: &P,
    actions: Option<&ActionExecutionContext<'_>>,
) -> anyhow::Result<Value> {
    let backup = match args.get("backupPath").and_then(Value::as_str) {
        Some(rel) => store::read_backup_by_relative_path(root, rel)
            .map_err(|e| RuntimeError::new("validation.failed", e.to_string()))?,
        None => store::read_latest_backup(root)
            .ok_or_else(|| RuntimeError::new("plan.rejected", "没有可用的备份记录。"))?,
    };

    let previous_mapping = store::read_win_space_maps_to_shift(root);
    let restore_ws = args
        .get("restoreWinSpace")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let win_space_maps_to_shift = if restore_ws {
        backup.win_space_maps_to_shift
    } else {
        previous_mapping.unwrap_or(false)
    };

    let res = execute_plan_mutation(
        root,
        args,
        platform,
        actions,
        &backup.plan,
        previous_mapping,
        win_space_maps_to_shift,
    );

    match res {
        Ok(mut payload) => {
            payload["restoredFrom"] = Value::String(backup.relative_path.clone());
            store::append_action_audit(
                root,
                &RemapActionAuditEntry {
                    timestamp: format_rfc3339_utc(SystemTime::now()),
                    action: "ime-manager.rollback".to_owned(),
                    source_file_name: String::new(),
                    broker_file_name: String::new(),
                    result: "succeeded".to_owned(),
                    detail: format!("restored from {}", backup.relative_path),
                },
            );
            Ok(payload)
        }
        Err(err) => {
            store::append_action_audit(
                root,
                &RemapActionAuditEntry {
                    timestamp: format_rfc3339_utc(SystemTime::now()),
                    action: "ime-manager.rollback".to_owned(),
                    source_file_name: String::new(),
                    broker_file_name: String::new(),
                    result: "failed".to_owned(),
                    detail: err.to_string(),
                },
            );
            Err(err)
        }
    }
}

fn execute_plan_mutation<P: InputMethodPlatform>(
    root: &Path,
    args: &Map<String, Value>,
    platform: &P,
    actions: Option<&ActionExecutionContext<'_>>,
    plan: &InputMethodPlan,
    previous_mapping: Option<bool>,
    win_space_maps_to_shift: bool,
) -> anyhow::Result<Value> {
    if let Some(expected_mapping) = args.get("expectedWinSpaceMapsToShift").and_then(Value::as_bool)
        && let Some(prev) = previous_mapping
        && expected_mapping != prev
    {
        return Err(
            RuntimeError::new("plan.rejected", "Win+Space 设置已更改，请刷新后重新应用。").into(),
        );
    }

    let expected_plan: Option<InputMethodPlan> = match args.get("expectedPlan") {
        None | Some(Value::Null) => None,
        Some(value) => Some(serde_json::from_value(value.clone()).map_err(|e| {
            RuntimeError::new("validation.failed", format!("expectedPlan 无效：{e}"))
        })?),
    };

    let win_space_changed = Some(win_space_maps_to_shift) != previous_mapping;
    let backup_path = std::cell::RefCell::new(None::<String>);
    let backup_written = std::cell::Cell::new(false);
    let prev_ws = previous_mapping.unwrap_or(false);

    let before_mutate = |snapshot: &InputMethodSnapshot, current_plan: &InputMethodPlan| {
        if !backup_written.get() {
            let mut snap_copy = snapshot.clone();
            snap_copy.win_space_maps_to_shift = prev_ws;
            let record = store::write_backup(root, &snap_copy, current_plan, prev_ws)?;
            *backup_path.borrow_mut() = Some(record.relative_path);
            backup_written.set(true);
        }
        Ok(())
    };

    let persist_settings = if win_space_changed {
        let root_ref = root;
        Some(move || store::write_win_space_maps_to_shift(root_ref, win_space_maps_to_shift))
    } else {
        None
    };

    let catalog = InputMethodCatalog::new(platform);
    let options = read_options(args);

    let mut result = catalog
        .apply(
            plan,
            options,
            expected_plan.as_ref(),
            Some(before_mutate),
            persist_settings,
        )
        .map_err(|e| RuntimeError::new("plan.rejected", e.to_string()))?;
    result.snapshot.win_space_maps_to_shift = win_space_maps_to_shift;

    let task = remap::read_task_status(root);
    let remap_actions = actions.remap_status(root);
    let conflicts = InputMethodPlanner::detect_conflicts(&result.snapshot, Some(task.installed));
    let mut payload = serde_json::to_value(&result)?;
    payload["conflicts"] = serde_json::to_value(conflicts)?;
    payload["winSpaceTask"] = serde_json::to_value(task)?;
    payload["remapActions"] = serde_json::to_value(remap_actions)?;
    if let Some(path) = backup_path.into_inner() {
        payload["backupPath"] = Value::String(path);
    }
    Ok(payload)
}

fn parse_args_object(args: Value) -> anyhow::Result<Map<String, Value>> {
    match args {
        Value::Null => Ok(Map::new()),
        Value::Object(map) => Ok(map),
        _ => Err(RuntimeError::new("request.invalid", "args 必须为对象。").into()),
    }
}

fn validate_arguments(command: &str, args: &Map<String, Value>) -> anyhow::Result<()> {
    let allowed: &[&str] = match command {
        COMMAND_HEALTH | COMMAND_REMAP_STATUS => &[],
        COMMAND_SNAPSHOT => SNAPSHOT_ALLOWED,
        COMMAND_APPLY => APPLY_ALLOWED,
        COMMAND_BACKUPS => BACKUPS_ALLOWED,
        COMMAND_ROLLBACK => ROLLBACK_ALLOWED,
        COMMAND_REMAP_INSTALL | COMMAND_REMAP_MIGRATE | COMMAND_REMAP_UNINSTALL => {
            REMAP_ACTION_ALLOWED
        }
        _ => {
            return Err(
                RuntimeError::new("command.not-found", format!("未知命令 '{command}'。")).into(),
            );
        }
    };

    for key in args.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(RuntimeError::new(
                "validation.failed",
                format!("命令 '{command}' 包含未知参数 '{key}'。"),
            )
            .into());
        }
    }

    match command {
        COMMAND_HEALTH => {
            if !args.is_empty() {
                return Err(RuntimeError::new("validation.failed", "health 不接受参数。").into());
            }
            return Ok(());
        }
        COMMAND_REMAP_STATUS => return Ok(()),
        COMMAND_BACKUPS => {
            if let Some(val) = args.get("limit") {
                let Some(n) = val.as_u64() else {
                    return Err(
                        RuntimeError::new("validation.failed", "limit 必须为正整数。").into(),
                    );
                };
                if !(1..=MAX_BACKUP_LIST_LIMIT as u64).contains(&n) {
                    return Err(RuntimeError::new(
                        "validation.failed",
                        format!("limit 必须位于 1 到 {MAX_BACKUP_LIST_LIMIT} 之间。"),
                    )
                    .into());
                }
            }
            return Ok(());
        }
        COMMAND_REMAP_INSTALL | COMMAND_REMAP_MIGRATE | COMMAND_REMAP_UNINSTALL => {
            if let Some(val) = args.get("confirmed")
                && !val.is_boolean()
            {
                return Err(
                    RuntimeError::new("validation.failed", "confirmed 必须为布尔值。").into(),
                );
            }
            validate_optional_bounded_str(args, "reason", MAX_REASON_LEN)?;
            validate_optional_bounded_str(args, "expectedState", MAX_STATE_LEN)?;
            return Ok(());
        }
        COMMAND_ROLLBACK => {
            validate_optional_bool(args, "includeAllKeyboardLayouts")?;
            validate_optional_bool(args, "restoreWinSpace")?;
            validate_optional_bool(args, "expectedWinSpaceMapsToShift")?;
            if let Some(val) = args.get("backupPath")
                && !val.is_null()
                && !val.is_string()
            {
                return Err(
                    RuntimeError::new("validation.failed", "backupPath 必须为字符串。").into(),
                );
            }
            if let Some(expected) = args.get("expectedPlan")
                && !expected.is_null()
                && !expected.is_object()
            {
                return Err(
                    RuntimeError::new("validation.failed", "expectedPlan 必须为对象。").into(),
                );
            }
            return Ok(());
        }
        _ => {}
    }

    validate_optional_bool(args, "includeAllKeyboardLayouts")?;

    if command == COMMAND_SNAPSHOT {
        return Ok(());
    }

    validate_optional_bool(args, "winSpaceMapsToShift")?;
    validate_optional_bool(args, "expectedWinSpaceMapsToShift")?;

    if let Some(expected) = args.get("expectedPlan")
        && !expected.is_null()
        && !expected.is_object()
    {
        return Err(
            RuntimeError::new("validation.failed", "expectedPlan 必须为对象。").into(),
        );
    }

    let enabled = args
        .get("enabledTipStrings")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            RuntimeError::new(
                "validation.failed",
                format!("enabledTipStrings 必须为 1 到 {MAX_ENABLED_COUNT} 项的数组。"),
            )
        })?;
    if enabled.is_empty() || enabled.len() > MAX_ENABLED_COUNT {
        return Err(RuntimeError::new(
            "validation.failed",
            format!("enabledTipStrings 必须为 1 到 {MAX_ENABLED_COUNT} 项的数组。"),
        )
        .into());
    }
    for item in enabled {
        let Some(tip) = item.as_str() else {
            return Err(RuntimeError::new(
                "validation.failed",
                "enabledTipStrings 只能包含有效的输入法标识。",
            )
            .into());
        };
        if ParsedTipString::try_parse(tip).is_none() {
            return Err(RuntimeError::new(
                "validation.failed",
                "enabledTipStrings 只能包含有效的输入法标识。",
            )
            .into());
        }
    }

    let default_tip = args
        .get("defaultTipString")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            RuntimeError::new("validation.failed", "defaultTipString 必须为有效的输入法标识。")
        })?;
    if ParsedTipString::try_parse(default_tip).is_none() {
        return Err(
            RuntimeError::new("validation.failed", "defaultTipString 必须为有效的输入法标识。")
                .into(),
        );
    }

    let lang = args.get("languageHotkey").ok_or_else(|| {
        RuntimeError::new(
            "validation.failed",
            "languageHotkey 必须为 left-alt-shift、ctrl-shift、not-assigned 或 grave-accent。",
        )
    })?;
    let _ = parse_hotkey_value(lang, "languageHotkey")?;

    let layout = args.get("layoutHotkey").ok_or_else(|| {
        RuntimeError::new(
            "validation.failed",
            "layoutHotkey 必须为 left-alt-shift、ctrl-shift、not-assigned 或 grave-accent。",
        )
    })?;
    let _ = parse_hotkey_value(layout, "layoutHotkey")?;

    Ok(())
}

fn validate_optional_bool(args: &Map<String, Value>, name: &str) -> anyhow::Result<()> {
    if let Some(value) = args.get(name)
        && !value.is_null()
        && !value.is_boolean()
    {
        return Err(
            RuntimeError::new("validation.failed", format!("{name} 必须为布尔值。")).into(),
        );
    }
    Ok(())
}

fn validate_optional_bounded_str(
    args: &Map<String, Value>,
    name: &str,
    max_len: usize,
) -> anyhow::Result<()> {
    if let Some(value) = args.get(name)
        && !value.is_null()
    {
        let Some(text) = value.as_str() else {
            return Err(
                RuntimeError::new("validation.failed", format!("{name} 必须为字符串。")).into(),
            );
        };
        if text.contains('\0') || text.len() > max_len {
            return Err(RuntimeError::new(
                "validation.failed",
                format!("{name} 长度或字符无效。"),
            )
            .into());
        }
    }
    Ok(())
}

fn parse_hotkey_value(value: &Value, name: &str) -> anyhow::Result<SwitchHotkey> {
    match value.as_str() {
        Some("left-alt-shift") => Ok(SwitchHotkey::LeftAltShift),
        Some("ctrl-shift") => Ok(SwitchHotkey::CtrlShift),
        Some("not-assigned") => Ok(SwitchHotkey::NotAssigned),
        Some("grave-accent") => Ok(SwitchHotkey::GraveAccent),
        _ => Err(RuntimeError::new(
            "validation.failed",
            format!("{name} 必须为 left-alt-shift、ctrl-shift、not-assigned 或 grave-accent。"),
        )
        .into()),
    }
}

fn read_options(args: &Map<String, Value>) -> InputMethodReadOptions {
    InputMethodReadOptions {
        include_all_keyboard_layouts: args
            .get("includeAllKeyboardLayouts")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    }
}
