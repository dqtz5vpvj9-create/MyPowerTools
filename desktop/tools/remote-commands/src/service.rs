use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use serde_json::{Map, Value, json};
use tokio::sync::{Notify, broadcast};
use tokio_util::sync::CancellationToken;

use crate::executor::{
    BoundedOutput, OpenSshProcessRunner, OutputCallback, ProcessRunner, SshCommandExecutor,
    is_unix_absolute_command, run_local_shell_command,
};
use crate::model::{
    CMD_CANCEL, CMD_CATALOG_OPEN, CMD_CATALOG_SUMMARY, CMD_COMMANDS_SAVE, CMD_COMMANDS_VALIDATE,
    CMD_EXTERNAL_EDITOR_OPEN, CMD_HISTORY_CLEAR, CMD_HISTORY_OPEN, CMD_HISTORY_RESTORE,
    CMD_HISTORY_SUMMARY, CMD_MODULE_SETTINGS_APPLY, CMD_MODULE_SETTINGS_GET,
    CMD_MODULE_SETTINGS_SCHEMA, CMD_OUTPUT_POLL, CMD_RERUN, CMD_RUN, CMD_RUN_PREFIX,
    CMD_SESSION_SAVE, CMD_SETTINGS_SAVE, CMD_STATUS, CMD_WORKSPACE_LOAD,
    DEFAULT_SHELL_TIMEOUT_MS, ERR_COMMAND_CANCELLED, ERR_COMMAND_TIMEOUT, ERR_NOT_FOUND,
    ERR_RUNTIME_UNAVAILABLE, ERR_VALIDATION_FAILED, MAX_HISTORY_RETENTION,
    MAX_SHELL_OUTPUT_BYTES_PER_STREAM, MAX_SHELL_OUTPUT_LINE_BYTES, MAX_SSH_OUTPUT_BYTES,
    MIN_HISTORY_RETENTION, MIN_SHELL_TIMEOUT_MS, MODULE_ID, ModuleSettings, PACKAGE_ID,
    ROUTE_WORKSPACE, RemoteCommandDefinition, RemoteCommandHistoryItem, RemoteCommandsSettings,
    TOOL_ID, format_hms_utc, format_rfc3339_utc, format_timestamp_utc, is_valid_host,
    matches_history_command, now_unix_secs, read_bool_ci, read_i64_ci, read_str_ci,
};
use crate::redact::redact_secrets;
use crate::store::{RemoteCommandsStore, unique_token_hex};
use crate::transforms;
use crate::yaml;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

static ROOT_REGISTRY: OnceLock<Mutex<HashMap<PathBuf, Arc<RootState>>>> = OnceLock::new();

#[derive(Debug, Clone)]
pub struct ModuleEvent {
    pub module_id: String,
    pub seq: u64,
    pub kind: String,
    pub timestamp: String,
    pub payload: Value,
}

#[derive(Debug, Clone)]
struct LastRunArgs {
    command: RemoteCommandDefinition,
    host: String,
    input1: String,
    input2: String,
    second_input_enabled: bool,
}

impl LastRunArgs {
    fn to_summary_json(&self) -> Value {
        let host_label = if self.command.uses_remote_host() && !self.host.is_empty() {
            self.host.as_str()
        } else {
            "本地"
        };
        json!({
            "commandId": self.command.id,
            "label": self.command.label,
            "command": self.command.command,
            "type": self.command.command_type,
            "host": self.host,
            "input1": self.input1,
            "input2": self.input2,
            "secondInputEnabled": self.second_input_enabled,
            "summary": format!("重跑 {} · {} · 使用上次输入", self.command.label, host_label),
        })
    }
}

struct ActiveRun {
    job_id: String,
    command_id: String,
    label: String,
    host: String,
    cancel: CancellationToken,
    started: Instant,
    output: Arc<Mutex<BoundedOutput>>,
    finished: bool,
    exit_code: Option<i32>,
    duration_ms: u64,
    status_kind: String,
    status_text: String,
}

impl ActiveRun {
    fn to_output_json(&self) -> Value {
        let (output, truncated) = {
            let guard = self.output.lock().unwrap_or_else(|e| e.into_inner());
            (guard.text().to_owned(), guard.truncated)
        };
        let duration_ms = if self.finished {
            self.duration_ms
        } else {
            self.started.elapsed().as_millis() as u64
        };
        json!({
            "jobId": self.job_id,
            "commandId": self.command_id,
            "label": self.label,
            "host": self.host,
            "running": !self.finished,
            "output": output,
            "truncated": truncated,
            "exitCode": self.exit_code,
            "durationMs": duration_ms,
            "statusKind": self.status_kind,
            "statusText": self.status_text,
        })
    }
}

struct RootState {
    active_run: Mutex<Option<ActiveRun>>,
    last_run: Mutex<Option<LastRunArgs>>,
    seq: Mutex<u64>,
    last_fingerprint: Mutex<String>,
    events_tx: broadcast::Sender<ModuleEvent>,
    changed: Notify,
}

impl RootState {
    fn new() -> Self {
        let (events_tx, _) = broadcast::channel(64);
        Self {
            active_run: Mutex::new(None),
            last_run: Mutex::new(None),
            seq: Mutex::new(0),
            last_fingerprint: Mutex::new(String::new()),
            events_tx,
            changed: Notify::new(),
        }
    }

    fn notify_changed(&self) {
        self.changed.notify_one();
    }

    fn emit_event(&self, kind: &str, payload: Value) {
        let seq = {
            let mut guard = self.seq.lock().unwrap_or_else(|e| e.into_inner());
            *guard += 1;
            *guard
        };
        let event = ModuleEvent {
            module_id: MODULE_ID.to_owned(),
            seq,
            kind: kind.to_owned(),
            timestamp: format_rfc3339_utc(now_unix_secs()),
            payload,
        };
        let _ = self.events_tx.send(event);
    }

    fn current_output_json(&self) -> Value {
        let guard = self.active_run.lock().unwrap_or_else(|e| e.into_inner());
        match guard.as_ref() {
            Some(run) => run.to_output_json(),
            None => idle_output_json(),
        }
    }

    fn current_last_run_json(&self) -> Value {
        let guard = self.last_run.lock().unwrap_or_else(|e| e.into_inner());
        match guard.as_ref() {
            Some(last) => last.to_summary_json(),
            None => Value::Null,
        }
    }
}

fn root_state(root: &Path) -> Arc<RootState> {
    let key = normalize_root_key(root);
    let registry = ROOT_REGISTRY.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = registry.lock().unwrap_or_else(|e| e.into_inner());
    map.entry(key)
        .or_insert_with(|| Arc::new(RootState::new()))
        .clone()
}

fn normalize_root_key(root: &Path) -> PathBuf {
    let abs = std::path::absolute(root).unwrap_or_else(|_| root.to_path_buf());
    #[cfg(windows)]
    {
        PathBuf::from(abs.to_string_lossy().to_ascii_lowercase())
    }
    #[cfg(not(windows))]
    {
        abs
    }
}

fn idle_output_json() -> Value {
    json!({
        "jobId": "",
        "commandId": "",
        "label": "",
        "host": "",
        "running": false,
        "output": "",
        "truncated": false,
        "exitCode": Value::Null,
        "durationMs": 0,
        "statusKind": "idle",
        "statusText": "空闲",
    })
}

pub(crate) trait EditorLauncher: Send + Sync {
    fn launch(&self, program: &Path, extra_args: &[String], file_path: &Path) -> Result<()>;

    fn open_default(&self, file_path: &Path) -> Result<()> {
        open_with_os_default(file_path)
    }
}

#[derive(Default)]
struct SystemEditorLauncher;

impl EditorLauncher for SystemEditorLauncher {
    fn launch(&self, program: &Path, extra_args: &[String], file_path: &Path) -> Result<()> {
        #[cfg(target_os = "macos")]
        let mut cmd = if program.is_dir()
            && program
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("app"))
        {
            let mut open_cmd = std::process::Command::new("/usr/bin/open");
            open_cmd.arg("-a").arg(program).arg(file_path);
            if !extra_args.is_empty() {
                open_cmd.arg("--args").args(extra_args);
            }
            open_cmd
        } else {
            let mut direct = std::process::Command::new(program);
            direct.args(extra_args).arg(file_path);
            direct
        };

        #[cfg(not(target_os = "macos"))]
        let mut cmd = {
            let mut direct = std::process::Command::new(program);
            direct.args(extra_args).arg(file_path);
            direct
        };

        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        cmd.spawn().map_err(|err| {
            anyhow!(
                "{ERR_RUNTIME_UNAVAILABLE}: Failed to launch external editor '{}': {}",
                redact_secrets(&program.to_string_lossy()),
                redact_secrets(&err.to_string())
            )
        })?;
        Ok(())
    }
}

fn open_with_os_default(file_path: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        use std::ffi::c_void;
        use std::os::windows::ffi::OsStrExt;
        use std::ptr;

        const SW_SHOWNORMAL: i32 = 1;

        #[link(name = "shell32")]
        unsafe extern "system" {
            fn ShellExecuteW(
                hwnd: *mut c_void,
                operation: *const u16,
                file: *const u16,
                parameters: *const u16,
                directory: *const u16,
                show_cmd: i32,
            ) -> isize;
        }

        let verb_w: Vec<u16> = "open\0".encode_utf16().collect();
        let file_w: Vec<u16> = file_path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let rc = unsafe {
            ShellExecuteW(
                ptr::null_mut(),
                verb_w.as_ptr(),
                file_w.as_ptr(),
                ptr::null(),
                ptr::null(),
                SW_SHOWNORMAL,
            )
        };
        if rc <= 32 {
            return Err(anyhow!(
                "{ERR_RUNTIME_UNAVAILABLE}: Failed to open '{}' with system default app (ShellExecuteW code {rc}).",
                redact_secrets(&file_path.to_string_lossy())
            ));
        }
        Ok(())
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("/usr/bin/open")
            .arg(file_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|err| {
                anyhow!(
                    "{ERR_RUNTIME_UNAVAILABLE}: Failed to open '{}' with system default app: {}",
                    redact_secrets(&file_path.to_string_lossy()),
                    redact_secrets(&err.to_string())
                )
            })?;
        Ok(())
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        std::process::Command::new("xdg-open")
            .arg(file_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|err| {
                anyhow!(
                    "{ERR_RUNTIME_UNAVAILABLE}: Failed to open '{}' with system default app: {}",
                    redact_secrets(&file_path.to_string_lossy()),
                    redact_secrets(&err.to_string())
                )
            })?;
        Ok(())
    }
}

pub async fn execute(root: &Path, command: &str, args: Value) -> Result<Value> {
    execute_with_deps(
        root,
        command,
        args,
        Arc::new(OpenSshProcessRunner),
        Arc::new(SystemEditorLauncher),
    )
    .await
}

pub async fn run(root: PathBuf, unit: String, cancel: CancellationToken) -> Result<()> {
    let normalized_unit = unit.trim();
    if !normalized_unit.is_empty()
        && normalized_unit != MODULE_ID
        && normalized_unit != TOOL_ID
        && normalized_unit != "remote-commands.service"
    {
        return Err(anyhow!(
            "{ERR_NOT_FOUND}: Unknown service unit '{normalized_unit}' for {MODULE_ID}."
        ));
    }

    let state = root_state(&root);
    let store = RemoteCommandsStore::new(&root);

    let (fp, payload) = compute_catalog_event_snapshot(&store).await;
    {
        let mut last_fp = state.last_fingerprint.lock().unwrap_or_else(|e| e.into_inner());
        *last_fp = fp;
    }
    let current_seq = *state.seq.lock().unwrap_or_else(|e| e.into_inner());
    if current_seq == 0 {
        state.emit_event("command.finished", payload);
    }

    // Idle completely without timers or polling; wake only on in-process state notifications or
    // shutdown cancellation.
    loop {
        tokio::select! {
            () = cancel.cancelled() => {
                cancel_active_run(&state);
                return Ok(());
            }
            () = state.changed.notified() => {
                let (next_fp, next_payload) = compute_catalog_event_snapshot(&store).await;
                let changed = {
                    let mut last_fp = state.last_fingerprint.lock().unwrap_or_else(|e| e.into_inner());
                    if *last_fp == next_fp {
                        false
                    } else {
                        *last_fp = next_fp;
                        true
                    }
                };
                if changed {
                    state.emit_event("command.finished", next_payload);
                }
            }
        }
    }
}

#[cfg(test)]
pub(crate) async fn execute_with_runner(
    root: &Path,
    command: &str,
    args: Value,
    runner: Arc<dyn ProcessRunner>,
) -> Result<Value> {
    execute_with_deps(root, command, args, runner, Arc::new(SystemEditorLauncher)).await
}

pub(crate) async fn execute_with_deps(
    root: &Path,
    command: &str,
    args: Value,
    runner: Arc<dyn ProcessRunner>,
    launcher: Arc<dyn EditorLauncher>,
) -> Result<Value> {
    let store = RemoteCommandsStore::new(root);
    let state = root_state(root);
    let args_obj = match &args {
        Value::Object(map) => map,
        Value::Null => {
            static EMPTY: OnceLock<Map<String, Value>> = OnceLock::new();
            EMPTY.get_or_init(Map::new)
        }
        _ => {
            return Err(anyhow!(
                "{ERR_VALIDATION_FAILED}: Command arguments must be a JSON object."
            ));
        }
    };

    match command {
        CMD_CATALOG_OPEN | CMD_WORKSPACE_LOAD => {
            build_workspace_snapshot(&store, &state, ROUTE_WORKSPACE).await
        }
        CMD_HISTORY_OPEN => build_workspace_snapshot(&store, &state, "history").await,
        CMD_CATALOG_SUMMARY => {
            let module_settings = store.load_module_settings().await;
            let catalog = store
                .load_module_catalog(module_settings.configured_catalog_path())
                .await;
            Ok(catalog.to_summary_json())
        }
        CMD_HISTORY_SUMMARY => Ok(store.load_history_summary().await.to_json()),
        CMD_STATUS => build_status_snapshot(&store, &state).await,
        CMD_MODULE_SETTINGS_SCHEMA => Ok(json!({
            "moduleId": MODULE_ID,
            "schema": ModuleSettings::schema_json(),
        })),
        CMD_MODULE_SETTINGS_GET => {
            let settings = store.load_module_settings().await;
            Ok(json!({
                "moduleId": MODULE_ID,
                "version": 1,
                "values": settings.to_wire_json(),
                "updatedAt": format_rfc3339_utc(now_unix_secs()),
            }))
        }
        CMD_MODULE_SETTINGS_APPLY => {
            let current = store.load_module_settings().await;
            let patch = match args_obj.get("values").and_then(Value::as_object) {
                Some(values) => values,
                None => args_obj,
            };
            let next = current.merged(patch);
            store.save_module_settings(&next).await?;
            state.notify_changed();
            Ok(json!({
                "moduleId": MODULE_ID,
                "version": 1,
                "values": next.to_wire_json(),
                "updatedAt": format_rfc3339_utc(now_unix_secs()),
            }))
        }
        CMD_COMMANDS_VALIDATE => {
            let raw_yaml = read_str_ci(args_obj, &["yaml", "content"]).unwrap_or("");
            match yaml::try_validate(raw_yaml) {
                Ok(commands) => Ok(json!({
                    "valid": true,
                    "error": Value::Null,
                    "count": commands.len(),
                    "commands": commands.iter().map(RemoteCommandDefinition::to_wire_json).collect::<Vec<_>>(),
                })),
                Err(err) => Ok(json!({
                    "valid": false,
                    "error": err,
                    "count": 0,
                    "commands": [],
                })),
            }
        }
        CMD_COMMANDS_SAVE => {
            let raw_yaml = read_str_ci(args_obj, &["yaml", "content"]).ok_or_else(|| {
                anyhow!("{ERR_VALIDATION_FAILED}: 'yaml' content is required.")
            })?;
            store.save_commands(raw_yaml).await?;
            state.notify_changed();
            build_workspace_snapshot(&store, &state, ROUTE_WORKSPACE).await
        }
        CMD_SETTINGS_SAVE => handle_settings_save(&store, &state, args_obj).await,
        CMD_SESSION_SAVE => handle_session_save(&store, &state, args_obj).await,
        CMD_HISTORY_CLEAR => {
            store.clear_history().await?;
            state.notify_changed();
            build_workspace_snapshot(&store, &state, "history").await
        }
        CMD_HISTORY_RESTORE => handle_history_restore(&store, args_obj).await,
        CMD_OUTPUT_POLL => Ok(state.current_output_json()),
        CMD_CANCEL => Ok(handle_cancel(&state, args_obj)),
        CMD_RUN => handle_workspace_run(&store, &state, args_obj, runner).await,
        CMD_RERUN => handle_workspace_rerun(&store, &state, args_obj, runner).await,
        CMD_EXTERNAL_EDITOR_OPEN => handle_external_editor_open(&store, args_obj, launcher).await,
        _ if command.len() > CMD_RUN_PREFIX.len()
            && command
                .get(..CMD_RUN_PREFIX.len())
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(CMD_RUN_PREFIX)) =>
        {
            let target_id = &command[CMD_RUN_PREFIX.len()..];
            handle_module_run(&store, &state, target_id, args_obj, runner).await
        }
        _ => Err(anyhow!(
            "{ERR_NOT_FOUND}: Command '{command}' is not implemented by {MODULE_ID}."
        )),
    }
}

async fn compute_catalog_event_snapshot(store: &RemoteCommandsStore) -> (String, Value) {
    let module_settings = store.load_module_settings().await;
    let catalog = store
        .load_module_catalog(module_settings.configured_catalog_path())
        .await;
    let history = store.load_history_summary().await;
    let fp = format!(
        "{}|{}|{}",
        catalog.commands.len(),
        history.mpt_history_count,
        catalog.source
    );
    let payload = json!({
        "title": "AndroidTools remote command catalog",
        "message": format!(
            "{} imported command(s); {} MyPowerTools history item(s).",
            catalog.commands.len(),
            history.mpt_history_count
        ),
        "commandCount": catalog.commands.len(),
        "historyCount": history.mpt_history_count,
        "source": catalog.source,
    });
    (fp, payload)
}

async fn build_status_snapshot(
    store: &RemoteCommandsStore,
    state: &RootState,
) -> Result<Value> {
    let module_settings = store.load_module_settings().await;
    let catalog = store
        .load_module_catalog(module_settings.configured_catalog_path())
        .await;
    let history = store.load_history_summary().await;
    let status_state = if catalog.commands.is_empty() {
        "degraded"
    } else {
        "running"
    };
    let active = state.current_output_json();
    Ok(json!({
        "moduleId": MODULE_ID,
        "packageId": PACKAGE_ID,
        "toolId": TOOL_ID,
        "state": status_state,
        "summary": catalog.summary,
        "timestamp": format_rfc3339_utc(now_unix_secs()),
        "checks": [
            {
                "id": "powertool.commands",
                "title": "commands.yaml",
                "ok": !catalog.commands.is_empty(),
                "message": catalog.summary,
            },
            {
                "id": "powertool.command-tools",
                "title": "Rust command tools",
                "ok": catalog.py_tool_count > 0,
                "message": format!("{} py command tool(s) mapped.", catalog.py_tool_count),
            },
            {
                "id": "powertool.history",
                "title": "Shared history",
                "ok": history.available,
                "message": history.message,
            }
        ],
        "activeRun": active,
    }))
}

async fn build_workspace_snapshot(
    store: &RemoteCommandsStore,
    state: &RootState,
    route: &str,
) -> Result<Value> {
    let module_settings = store.load_module_settings().await;
    let catalog = store
        .load_workspace_catalog(module_settings.configured_catalog_path())
        .await;
    let (settings, settings_load_failed, settings_error) = store.load_settings().await;
    let (history, history_load_failed, history_error) = store.load_history().await;
    let host_options = settings.host_options(&catalog.commands);
    let active_run = state.current_output_json();
    let last_run = state.current_last_run_json();

    Ok(json!({
        "moduleId": MODULE_ID,
        "toolId": TOOL_ID,
        "route": route,
        "commands": catalog.commands.iter().map(RemoteCommandDefinition::to_wire_json).collect::<Vec<_>>(),
        "commandsYaml": catalog.raw_yaml,
        "commandsYamlSource": catalog.source,
        "commandsYamlExists": catalog.file_exists,
        "commandsSummary": catalog.summary,
        "pyToolCount": catalog.py_tool_count,
        "settings": settings.to_wire_json(),
        "settingsLoadFailed": settings_load_failed,
        "settingsError": settings_error,
        "hostOptions": host_options,
        "history": history.iter().map(RemoteCommandHistoryItem::to_wire_json).collect::<Vec<_>>(),
        "historyLoadFailed": history_load_failed,
        "historyError": history_error,
        "activeRun": active_run,
        "lastRun": last_run,
        "moduleSettings": module_settings.to_wire_json(),
    }))
}

async fn handle_settings_save(
    store: &RemoteCommandsStore,
    state: &RootState,
    args: &Map<String, Value>,
) -> Result<Value> {
    let (existing, _, _) = store.load_settings().await;
    let source = args.get("settings").and_then(Value::as_object).unwrap_or(args);

    let known_hosts_raw = read_str_ci(source, &["knownHosts", "KnownHosts"])
        .unwrap_or(&existing.known_hosts);
    let mut hosts = Vec::new();
    for line in known_hosts_raw.replace("\r\n", "\n").split('\n') {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !is_valid_host(trimmed) {
            return Err(anyhow!(
                "{ERR_VALIDATION_FAILED}: A host must be an OpenSSH alias or destination without whitespace and cannot start with '-'."
            ));
        }
        if !hosts.iter().any(|h: &String| h.eq_ignore_ascii_case(trimmed)) {
            hosts.push(trimmed.to_owned());
        }
    }

    if let Some(arr) = source.get("hosts").and_then(Value::as_array) {
        hosts.clear();
        for item in arr {
            let Some(host) = item.as_str().map(str::trim) else {
                return Err(anyhow!(
                    "{ERR_VALIDATION_FAILED}: Host entries must be strings."
                ));
            };
            if !is_valid_host(host) {
                return Err(anyhow!(
                    "{ERR_VALIDATION_FAILED}: A host must be an OpenSSH alias or destination without whitespace and cannot start with '-'."
                ));
            }
            if !hosts.iter().any(|h| h.eq_ignore_ascii_case(host)) {
                hosts.push(host.to_owned());
            }
        }
    }

    if hosts.is_empty() {
        return Err(anyhow!(
            "{ERR_VALIDATION_FAILED}: At least one SSH host must remain available."
        ));
    }

    let default_host = read_str_ci(source, &["defaultHost", "DefaultHost"])
        .unwrap_or(&existing.default_host)
        .trim();
    if !is_valid_host(default_host) {
        return Err(anyhow!(
            "{ERR_VALIDATION_FAILED}: Choose a valid default SSH host."
        ));
    }
    if !hosts.iter().any(|h| h.eq_ignore_ascii_case(default_host)) {
        hosts.insert(0, default_host.to_owned());
    }

    let retention = match read_i64_ci(source, &["historyRetention", "HistoryRetention"]) {
        Some(value) => {
            if !(MIN_HISTORY_RETENTION as i64..=MAX_HISTORY_RETENTION as i64).contains(&value) {
                return Err(anyhow!(
                    "{ERR_VALIDATION_FAILED}: History retention must be an integer from {MIN_HISTORY_RETENTION} through {MAX_HISTORY_RETENTION}."
                ));
            }
            value as usize
        }
        None => existing.history_retention,
    };

    let external_editor = read_str_ci(source, &["externalEditor", "ExternalEditor"])
        .unwrap_or(&existing.external_editor)
        .trim();
    let external_editor = if external_editor.is_empty() {
        "code".to_owned()
    } else {
        external_editor.to_owned()
    };

    let two_pane = read_bool_ci(source, &["twoPane", "TwoPane"]).unwrap_or(existing.two_pane);
    let last_host = read_str_ci(source, &["lastHost", "LastHost"])
        .map(str::trim)
        .filter(|h| is_valid_host(h))
        .unwrap_or(&existing.last_host)
        .to_owned();
    let last_command_index =
        read_i64_ci(source, &["lastCommandIndex", "LastCommandIndex"])
            .map(|n| n.max(0) as usize)
            .unwrap_or(existing.last_command_index);

    let next = RemoteCommandsSettings {
        default_host: default_host.to_owned(),
        external_editor,
        two_pane,
        history_retention: retention,
        last_host,
        last_command_index,
        known_hosts: hosts.join("\n"),
    };
    store.save_settings(&next).await?;
    state.notify_changed();
    build_workspace_snapshot(store, state, ROUTE_WORKSPACE).await
}

async fn handle_session_save(
    store: &RemoteCommandsStore,
    state: &RootState,
    args: &Map<String, Value>,
) -> Result<Value> {
    let (existing, load_failed, _) = store.load_settings().await;
    if load_failed {
        return build_workspace_snapshot(store, state, ROUTE_WORKSPACE).await;
    }

    let last_host = read_str_ci(args, &["lastHost", "LastHost"])
        .map(str::trim)
        .filter(|h| h.is_empty() || is_valid_host(h))
        .unwrap_or(&existing.last_host)
        .to_owned();
    let last_command_index = read_i64_ci(args, &["lastCommandIndex", "LastCommandIndex"])
        .map(|n| n.max(0) as usize)
        .unwrap_or(existing.last_command_index);
    let two_pane = read_bool_ci(args, &["twoPane", "TwoPane"]).unwrap_or(existing.two_pane);

    let next = RemoteCommandsSettings {
        last_host,
        last_command_index,
        two_pane,
        ..existing
    };
    store.save_settings(&next).await?;
    build_workspace_snapshot(store, state, ROUTE_WORKSPACE).await
}

async fn handle_history_restore(
    store: &RemoteCommandsStore,
    args: &Map<String, Value>,
) -> Result<Value> {
    let module_settings = store.load_module_settings().await;
    let catalog = store
        .load_workspace_catalog(module_settings.configured_catalog_path())
        .await;
    let label = read_str_ci(args, &["label"]).unwrap_or("");
    let command_text = read_str_ci(args, &["command"]).unwrap_or("");
    let command_type = read_str_ci(args, &["type"]).unwrap_or("");

    let matched = catalog.commands.iter().enumerate().find(|(_, cmd)| {
        matches_history_command(
            &cmd.label,
            &cmd.command,
            &cmd.command_type,
            label,
            command_text,
            command_type,
        )
    });

    Ok(match matched {
        Some((index, cmd)) => json!({
            "found": true,
            "commandIndex": index,
            "commandId": cmd.id,
            "command": cmd.to_wire_json(),
        }),
        None => json!({
            "found": false,
            "message": "该命令已不存在",
        }),
    })
}

fn handle_cancel(state: &RootState, args: &Map<String, Value>) -> Value {
    let target_job_id = read_str_ci(args, &["jobId"])
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let mut guard = state.active_run.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(run) = guard.as_mut() {
        if !run.finished {
            if let Some(target) = target_job_id {
                if run.job_id != target {
                    return json!({
                        "cancelled": false,
                        "jobId": run.job_id,
                        "statusKind": run.status_kind,
                        "statusText": "目标任务已不在运行",
                        "activeRun": run.to_output_json(),
                    });
                }
            }
            run.cancel.cancel();
            run.status_kind = "error".to_owned();
            run.status_text = "正在取消...".to_owned();
            return json!({
                "cancelled": true,
                "jobId": run.job_id,
                "statusKind": run.status_kind,
                "statusText": run.status_text,
                "activeRun": run.to_output_json(),
            });
        }
    }
    let active_run = match guard.as_ref() {
        Some(run) => run.to_output_json(),
        None => idle_output_json(),
    };
    json!({
        "cancelled": false,
        "jobId": "",
        "statusKind": "idle",
        "statusText": "当前没有正在运行的命令",
        "activeRun": active_run,
    })
}

fn cancel_active_run(state: &RootState) {
    let guard = state.active_run.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(run) = guard.as_ref() {
        if !run.finished {
            run.cancel.cancel();
        }
    }
}

async fn handle_workspace_run(
    store: &RemoteCommandsStore,
    state: &RootState,
    args: &Map<String, Value>,
    runner: Arc<dyn ProcessRunner>,
) -> Result<Value> {
    let module_settings = store.load_module_settings().await;
    let catalog = store
        .load_workspace_catalog(module_settings.configured_catalog_path())
        .await;
    let (settings, _, _) = store.load_settings().await;

    let command = if let Some(cmd_id) = read_str_ci(args, &["commandId", "id"]) {
        catalog
            .commands
            .iter()
            .find(|cmd| cmd.id.eq_ignore_ascii_case(cmd_id.trim()))
            .cloned()
    } else if let Some(index) = read_i64_ci(args, &["commandIndex"]) {
        if index >= 0 {
            catalog.commands.get(index as usize).cloned()
        } else {
            None
        }
    } else {
        catalog.commands.first().cloned()
    }
    .ok_or_else(|| anyhow!("{ERR_NOT_FOUND}: Selected command was not found."))?;

    let input1 = read_str_ci(args, &["input1", "input", "text"])
        .unwrap_or("")
        .to_owned();
    let input2 = read_str_ci(args, &["input2"]).unwrap_or("").to_owned();
    let second_input_enabled = read_bool_ci(args, &["secondInputEnabled", "showSecondInput"])
        .unwrap_or(command.show_second_input || settings.two_pane);
    let requested_host = read_str_ci(args, &["host"]).unwrap_or("").trim();
    let resolved_host = if !command.host.trim().is_empty() {
        command.host.trim().to_owned()
    } else if !requested_host.is_empty() {
        requested_host.to_owned()
    } else {
        settings.default_host.clone()
    };

    if command.uses_remote_host() && !is_valid_host(&resolved_host) {
        return Err(anyhow!(
            "{ERR_VALIDATION_FAILED}: SSH host '{}' is invalid.",
            redact_secrets(&resolved_host)
        ));
    }

    let timeout = read_i64_ci(args, &["timeoutMs"])
        .map(|ms| Duration::from_millis(ms.max(MIN_SHELL_TIMEOUT_MS as i64) as u64));

    let job_id = read_str_ci(args, &["jobId"])
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned)
        .unwrap_or_else(unique_token_hex);

    run_workspace_core(
        store,
        state,
        &settings,
        LastRunArgs {
            command,
            host: resolved_host,
            input1,
            input2,
            second_input_enabled,
        },
        job_id,
        timeout,
        runner,
    )
    .await
}

async fn handle_workspace_rerun(
    store: &RemoteCommandsStore,
    state: &RootState,
    args: &Map<String, Value>,
    runner: Arc<dyn ProcessRunner>,
) -> Result<Value> {
    let last = {
        let guard = state.last_run.lock().unwrap_or_else(|e| e.into_inner());
        guard.clone()
    }
    .ok_or_else(|| anyhow!("{ERR_NOT_FOUND}: 尚未运行命令"))?;

    let module_settings = store.load_module_settings().await;
    let catalog = store
        .load_workspace_catalog(module_settings.configured_catalog_path())
        .await;
    if !catalog
        .commands
        .iter()
        .any(|cmd| cmd.id.eq_ignore_ascii_case(&last.command.id))
    {
        return Err(anyhow!("{ERR_NOT_FOUND}: 该命令已不存在"));
    }

    let (settings, _, _) = store.load_settings().await;
    if last.command.uses_remote_host() && !is_valid_host(&last.host) {
        return Err(anyhow!(
            "{ERR_VALIDATION_FAILED}: SSH host '{}' is invalid.",
            redact_secrets(&last.host)
        ));
    }

    let timeout = read_i64_ci(args, &["timeoutMs"])
        .map(|ms| Duration::from_millis(ms.max(MIN_SHELL_TIMEOUT_MS as i64) as u64));
    let job_id = unique_token_hex();
    run_workspace_core(store, state, &settings, last, job_id, timeout, runner).await
}

async fn run_workspace_core(
    store: &RemoteCommandsStore,
    state: &RootState,
    settings: &RemoteCommandsSettings,
    run_args: LastRunArgs,
    job_id: String,
    timeout: Option<Duration>,
    runner: Arc<dyn ProcessRunner>,
) -> Result<Value> {
    // Snapshot args and claim the active run slot before the first await so concurrent edits
    // cannot mutate rerun state or history, and double-runs are rejected cleanly.
    let cancel = CancellationToken::new();
    let output_buf = Arc::new(Mutex::new(BoundedOutput::new(MAX_SSH_OUTPUT_BYTES)));
    {
        let mut active = state.active_run.lock().unwrap_or_else(|e| e.into_inner());
        if active.as_ref().is_some_and(|r| !r.finished) {
            return Err(anyhow!(
                "{ERR_VALIDATION_FAILED}: Another command is already running."
            ));
        }
        *active = Some(ActiveRun {
            job_id: job_id.clone(),
            command_id: run_args.command.id.clone(),
            label: run_args.command.label.clone(),
            host: run_args.host.clone(),
            cancel: cancel.clone(),
            started: Instant::now(),
            output: Arc::clone(&output_buf),
            finished: false,
            exit_code: None,
            duration_ms: 0,
            status_kind: "running".to_owned(),
            status_text: "执行中...".to_owned(),
        });
    }
    {
        let mut last = state.last_run.lock().unwrap_or_else(|e| e.into_inner());
        *last = Some(run_args.clone());
    }

    let started = Instant::now();
    let mut executed_exit_code: Option<i32> = None;
    let execution: Result<(i32, String, bool, u64)> =
        if run_args.command.command_type.eq_ignore_ascii_case("py") {
            transforms::apply(&run_args.command.command, &run_args.input1)
                .map(|out| (0, out, false, started.elapsed().as_millis() as u64))
                .map_err(|msg| anyhow!("{ERR_NOT_FOUND}: {msg}"))
        } else {
            let mut executor = SshCommandExecutor::new(runner);
            if let Some(dur) = timeout {
                executor = executor.with_timeout(dur);
            }
            let sink = Arc::clone(&output_buf);
            let cb: OutputCallback = Arc::new(move |line: &str| {
                sink.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .append_ssh_line(line);
            });
            match executor
                .run(
                    &run_args.host,
                    &run_args.command.command,
                    &run_args.input1,
                    &run_args.input2,
                    Some(cb),
                    cancel.clone(),
                )
                .await
            {
                Ok(res) if res.exit_code == 0 => {
                    Ok((res.exit_code, res.output, res.truncated, res.duration_ms))
                }
                Ok(res) => {
                    executed_exit_code = Some(res.exit_code);
                    let summary = format!(
                        "{ERR_RUNTIME_UNAVAILABLE}: Remote command failed (exit code {}).",
                        res.exit_code
                    );
                    {
                        let mut guard = output_buf.lock().unwrap_or_else(|e| e.into_inner());
                        if guard.text().is_empty() && !res.output.is_empty() {
                            for line in res.output.split('\n') {
                                guard.append_ssh_line(line);
                            }
                        }
                        guard.append_ssh_line(&summary);
                    }
                    Err(anyhow!("{summary}\n{}", res.output))
                }
                Err(err) => Err(err),
            }
        };

    let duration_ms = started.elapsed().as_millis() as u64;
    let final_output: String;
    let mut final_exit_code = executed_exit_code;
    let mut final_status_kind = "error".to_owned();
    let mut final_status_text = "执行失败".to_owned();
    let mut error_code = "";
    let mut succeeded = false;

    match &execution {
        Ok((code, out, _, _)) => {
            succeeded = true;
            final_exit_code = Some(*code);
            final_output = out.clone();
            final_status_kind = "complete".to_owned();
            final_status_text = format!("已完成 {}", format_hms_utc(now_unix_secs()));
            let mut guard = output_buf.lock().unwrap_or_else(|e| e.into_inner());
            if guard.text().is_empty() && !out.is_empty() {
                for line in out.split('\n') {
                    guard.append_ssh_line(line);
                }
            }
        }
        Err(err) => {
            let msg = redact_secrets(&err.to_string());
            if let Some(code) = final_exit_code {
                error_code = ERR_RUNTIME_UNAVAILABLE;
                final_status_text = format!("执行失败（退出码 {code}）");
            } else if msg.contains(ERR_COMMAND_CANCELLED) {
                error_code = ERR_COMMAND_CANCELLED;
                final_status_text = "已取消".to_owned();
            } else if msg.contains(ERR_COMMAND_TIMEOUT) {
                error_code = ERR_COMMAND_TIMEOUT;
                final_status_text = "执行超时".to_owned();
            } else if msg.contains(ERR_NOT_FOUND) {
                error_code = ERR_NOT_FOUND;
                final_status_text = "执行失败".to_owned();
            } else {
                error_code = ERR_RUNTIME_UNAVAILABLE;
                final_status_text = "执行失败".to_owned();
            }
            let mut guard = output_buf.lock().unwrap_or_else(|e| e.into_inner());
            if final_exit_code.is_none() && !guard.text().contains(&msg) {
                for line in msg.lines() {
                    guard.append_ssh_line(line);
                }
            }
            final_output = guard.text().to_owned();
        }
    }

    {
        let mut active = state.active_run.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(run) = active.as_mut() {
            if run.job_id == job_id {
                run.finished = true;
                run.exit_code = final_exit_code;
                run.duration_ms = duration_ms;
                run.status_kind = final_status_kind.clone();
                run.status_text = final_status_text.clone();
            }
        }
    }

    // Match legacy RemoteCommandsViewModel.RunCoreAsync: only successful executions are added to
    // history.json (failed or cancelled runs release busy state without polluting success history).
    if succeeded {
        let item = RemoteCommandHistoryItem {
            timestamp: format_timestamp_utc(now_unix_secs()),
            label: run_args.command.label.clone(),
            command: run_args.command.command.clone(),
            command_type: run_args.command.command_type.clone(),
            host: run_args.host.clone(),
            input1: run_args.input1.clone(),
            input2: run_args.input2.clone(),
            second_input_enabled: run_args.second_input_enabled,
            output: final_output,
        };
        let _ = store.append_history(item, settings.history_retention).await;
    }
    let _ = store
        .append_module_history(
            &run_args.command.id,
            &run_args.command.command_type,
            succeeded,
            if succeeded {
                "succeeded"
            } else if error_code == ERR_COMMAND_CANCELLED {
                "cancelled"
            } else {
                "failed"
            },
            error_code,
        )
        .await;
    state.notify_changed();

    // Match legacy RemoteCommandsViewModel.RunCoreAsync: return full workspace snapshot with
    // updated activeRun/history/lastRun even on failure so UI displays the error output cleanly
    // while releasing busy state, unless caller explicitly inspects execution error.
    let mut snapshot = build_workspace_snapshot(store, state, ROUTE_WORKSPACE).await?;
    if let Err(err) = execution {
        if let Value::Object(ref mut map) = snapshot {
            map.insert(
                "runError".to_owned(),
                Value::String(redact_secrets(&err.to_string())),
            );
            map.insert("runSucceeded".to_owned(), Value::Bool(false));
        }
    } else if let Value::Object(ref mut map) = snapshot {
        map.insert("runSucceeded".to_owned(), Value::Bool(true));
    }
    Ok(snapshot)
}

async fn handle_module_run(
    store: &RemoteCommandsStore,
    state: &RootState,
    command_id: &str,
    args: &Map<String, Value>,
    runner: Arc<dyn ProcessRunner>,
) -> Result<Value> {
    let module_settings = store.load_module_settings().await;
    let catalog = store
        .load_module_catalog(module_settings.configured_catalog_path())
        .await;
    let command = catalog
        .commands
        .iter()
        .find(|cmd| cmd.id.eq_ignore_ascii_case(command_id))
        .cloned()
        .ok_or_else(|| {
            anyhow!(
                "{ERR_NOT_FOUND}: Powertool command '{command_id}' was not found in the imported catalog."
            )
        })?;

    if command.command_type.eq_ignore_ascii_case("py") {
        let input = read_str_ci(args, &["input", "text", "input1"]).unwrap_or("");
        let output = match transforms::apply(&command.command, input) {
            Ok(out) => out,
            Err(msg) => {
                let _ = store
                    .append_module_history(&command.id, &command.command_type, false, "failed", ERR_NOT_FOUND)
                    .await;
                state.notify_changed();
                return Err(anyhow!("{ERR_NOT_FOUND}: {msg}"));
            }
        };
        let _ = store
            .append_module_history(&command.id, &command.command_type, true, "succeeded", "")
            .await;
        state.notify_changed();
        return Ok(json!({
            "commandId": command.id,
            "tool": command.command,
            "mode": "rust-port",
            "inputLength": input.chars().count(),
            "output": output,
        }));
    }

    if !command.command_type.eq_ignore_ascii_case("shell") {
        let _ = store
            .append_module_history(
                &command.id,
                &command.command_type,
                false,
                "failed",
                ERR_VALIDATION_FAILED,
            )
            .await;
        state.notify_changed();
        return Err(anyhow!(
            "{ERR_VALIDATION_FAILED}: Unsupported powertool command type '{}'.",
            command.command_type
        ));
    }

    let execute_flag = read_bool_ci(args, &["execute", "approved"]).unwrap_or(false);
    if !execute_flag {
        let _ = store
            .append_module_history(&command.id, &command.command_type, true, "succeeded", "")
            .await;
        state.notify_changed();
        return Ok(json!({
            "commandId": command.id,
            "mode": "preview",
            "command": command.command,
            "message": "Pass execute=true to run this shell command through the module runtime.",
        }));
    }

    let timeout_ms = read_i64_ci(args, &["timeoutMs"])
        .map(|n| n.max(MIN_SHELL_TIMEOUT_MS as i64) as u64)
        .unwrap_or(DEFAULT_SHELL_TIMEOUT_MS);
    let requested_host = read_str_ci(args, &["host"]).unwrap_or("").trim();
    let mode = read_str_ci(args, &["mode"]).unwrap_or("").trim();
    let use_ssh = mode.eq_ignore_ascii_case("ssh")
        || !requested_host.is_empty()
        || !command.host.trim().is_empty();

    if use_ssh {
        let host = if !command.host.trim().is_empty() {
            command.host.trim().to_owned()
        } else {
            requested_host.to_owned()
        };
        if !is_valid_host(&host) {
            let _ = store
                .append_module_history(
                    &command.id,
                    &command.command_type,
                    false,
                    "failed",
                    ERR_VALIDATION_FAILED,
                )
                .await;
            state.notify_changed();
            return Err(anyhow!(
                "{ERR_VALIDATION_FAILED}: SSH host '{}' is invalid.",
                redact_secrets(&host)
            ));
        }
        let input1 = read_str_ci(args, &["input1", "input"]).unwrap_or("");
        let input2 = read_str_ci(args, &["input2"]).unwrap_or("");
        let executor = SshCommandExecutor::new(runner).with_timeout(Duration::from_millis(timeout_ms));
        let res = executor
            .run(&host, &command.command, input1, input2, None, CancellationToken::new())
            .await;
        match res {
            Ok(run) => {
                let ok = run.exit_code == 0;
                let _ = store
                    .append_module_history(
                        &command.id,
                        &command.command_type,
                        ok,
                        if ok { "succeeded" } else { "failed" },
                        if ok { "" } else { ERR_RUNTIME_UNAVAILABLE },
                    )
                    .await;
                state.notify_changed();
                let payload = json!({
                    "commandId": command.id,
                    "host": host,
                    "exitCode": run.exit_code,
                    "output": run.output,
                    "durationMs": run.duration_ms,
                    "truncated": run.truncated,
                });
                return if ok {
                    Ok(payload)
                } else {
                    Err(anyhow!(
                        "{ERR_RUNTIME_UNAVAILABLE}: SSH command exited with code {}. {}",
                        run.exit_code,
                        payload
                    ))
                };
            }
            Err(err) => {
                let _ = store
                    .append_module_history(
                        &command.id,
                        &command.command_type,
                        false,
                        "failed",
                        ERR_RUNTIME_UNAVAILABLE,
                    )
                    .await;
                state.notify_changed();
                return Err(err);
            }
        }
    }

    // Local shell execution parity with AndroidToolsRemoteCommandsModule.
    if cfg!(windows) && is_unix_absolute_command(&command.command) {
        let _ = store
            .append_module_history(
                &command.id,
                &command.command_type,
                false,
                "failed",
                ERR_RUNTIME_UNAVAILABLE,
            )
            .await;
        state.notify_changed();
        return Err(anyhow!(
            "{ERR_RUNTIME_UNAVAILABLE}: This imported shell command targets a Unix path and cannot run on the current Windows host."
        ));
    }

    let cancel = CancellationToken::new();
    let run = run_local_shell_command(&command.command, Duration::from_millis(timeout_ms), cancel).await;
    let payload = json!({
        "commandId": command.id,
        "exitCode": run.exit_code,
        "stdout": run.stdout,
        "stderr": run.stderr,
        "durationMs": run.duration_ms,
        "truncated": run.output_truncated,
        "stdoutBytes": run.stdout_bytes,
        "stderrBytes": run.stderr_bytes,
        "stdoutLines": run.stdout_lines,
        "stderrLines": run.stderr_lines,
        "maxOutputBytesPerStream": MAX_SHELL_OUTPUT_BYTES_PER_STREAM,
        "maxOutputLineBytes": MAX_SHELL_OUTPUT_LINE_BYTES,
    });
    let ok = run.exit_code == 0;
    let _ = store
        .append_module_history(
            &command.id,
            &command.command_type,
            ok,
            if ok { "succeeded" } else { "failed" },
            if ok { "" } else { ERR_RUNTIME_UNAVAILABLE },
        )
        .await;
    state.notify_changed();

    if ok {
        Ok(payload)
    } else {
        Err(anyhow!(
            "{ERR_RUNTIME_UNAVAILABLE}: Shell command exited with code {}. {}",
            run.exit_code,
            payload
        ))
    }
}

async fn handle_external_editor_open(
    store: &RemoteCommandsStore,
    _args: &Map<String, Value>,
    launcher: Arc<dyn EditorLauncher>,
) -> Result<Value> {
    let module_settings = store.load_module_settings().await;
    let (path, is_default_path) = resolve_commands_file_path(store, &module_settings)?;
    if !path.is_file() {
        if is_default_path {
            store.save_commands(yaml::DEFAULT_COMMANDS_YAML).await?;
        } else {
            return Err(anyhow!(
                "{ERR_NOT_FOUND}: Configured commands.yaml path '{}' was not found.",
                redact_secrets(&path.to_string_lossy())
            ));
        }
    }

    let (settings, _, _) = store.load_settings().await;
    let editor = settings.external_editor.trim();
    let configured_launch = parse_editor_command(editor).and_then(|(program, extra_args)| {
        let resolved_program =
            resolve_editor_path(&program).unwrap_or_else(|| PathBuf::from(&program));
        launcher.launch(&resolved_program, &extra_args, &path)
    });

    match configured_launch {
        Ok(()) => Ok(json!({
            "opened": true,
            "editor": editor,
            "fallback": false,
            "path": path.to_string_lossy(),
        })),
        Err(_) => {
            launcher.open_default(&path)?;
            Ok(json!({
                "opened": true,
                "editor": "system-default",
                "fallback": true,
                "path": path.to_string_lossy(),
            }))
        }
    }
}

fn resolve_commands_file_path(
    store: &RemoteCommandsStore,
    module_settings: &ModuleSettings,
) -> Result<(PathBuf, bool)> {
    if let Some(explicit) = module_settings.configured_catalog_path() {
        if explicit.chars().any(char::is_control) {
            return Err(anyhow!(
                "{ERR_VALIDATION_FAILED}: Configured commands.yaml path is invalid."
            ));
        }
        return Ok((PathBuf::from(explicit), false));
    }
    Ok((store.commands_path(), true))
}

pub(crate) fn parse_editor_command(raw: &str) -> Result<(String, Vec<String>)> {
    let pathext = std::env::var_os("PATHEXT");
    parse_editor_command_in(raw, pathext.as_deref())
}

fn parse_editor_command_in(
    raw: &str,
    pathext_var: Option<&std::ffi::OsStr>,
) -> Result<(String, Vec<String>)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') || trimmed.chars().any(char::is_control) {
        return Err(anyhow!(
            "{ERR_VALIDATION_FAILED}: Invalid external editor executable."
        ));
    }

    let has_path_sep = trimmed.contains('/') || trimmed.contains('\\');
    if has_path_sep {
        if let Some(resolved) = probe_executable_candidate(Path::new(trimmed), pathext_var) {
            return Ok((resolved.to_string_lossy().into_owned(), Vec::new()));
        }
    }

    let mut parts =
        split_command_line(trimmed).map_err(|msg| anyhow!("{ERR_VALIDATION_FAILED}: {msg}"))?;
    if parts.is_empty() {
        return Err(anyhow!(
            "{ERR_VALIDATION_FAILED}: Invalid external editor executable."
        ));
    }
    let program = parts.remove(0);
    if program.is_empty() || program.starts_with('-') || program.chars().any(char::is_control) {
        return Err(anyhow!(
            "{ERR_VALIDATION_FAILED}: Invalid external editor executable."
        ));
    }
    Ok((program, parts))
}

fn split_command_line(raw: &str) -> std::result::Result<Vec<String>, String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut chars = raw.chars().peekable();
    let mut quote: Option<char> = None;
    let mut in_token = false;

    while let Some(ch) = chars.next() {
        match quote {
            Some(q) => {
                if ch == q {
                    quote = None;
                } else if !cfg!(windows) && ch == '\\' && q == '"' {
                    if let Some(&next) = chars.peek() {
                        if next == '"' || next == '\\' {
                            current.push(next);
                            chars.next();
                            continue;
                        }
                    }
                    current.push(ch);
                } else {
                    current.push(ch);
                }
            }
            None => {
                if ch == '"' || ch == '\'' {
                    quote = Some(ch);
                    in_token = true;
                } else if ch.is_whitespace() {
                    if in_token {
                        args.push(std::mem::take(&mut current));
                        in_token = false;
                    }
                } else {
                    current.push(ch);
                    in_token = true;
                }
            }
        }
    }

    if quote.is_some() {
        return Err("External editor command has an unclosed quote.".to_owned());
    }
    if in_token {
        args.push(current);
    }
    Ok(args)
}

pub(crate) fn resolve_editor_path(program: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH");
    let pathext_var = std::env::var_os("PATHEXT");
    resolve_editor_path_in(program, path_var.as_deref(), pathext_var.as_deref())
}

fn resolve_editor_path_in(
    program: &str,
    path_var: Option<&std::ffi::OsStr>,
    pathext_var: Option<&std::ffi::OsStr>,
) -> Option<PathBuf> {
    let candidate = Path::new(program);
    let has_path_sep = program.contains('/') || program.contains('\\');
    if has_path_sep || candidate.is_absolute() {
        return probe_executable_candidate(candidate, pathext_var);
    }

    let path_val = path_var?;
    for dir in std::env::split_paths(path_val) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let joined = dir.join(program);
        if let Some(found) = probe_executable_candidate(&joined, pathext_var) {
            return Some(found);
        }
    }
    None
}

fn probe_executable_candidate(
    candidate: &Path,
    pathext_var: Option<&std::ffi::OsStr>,
) -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    if candidate.is_dir()
        && candidate
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("app"))
    {
        return Some(candidate.to_path_buf());
    }
    #[cfg(windows)]
    {
        // Prefer PATHEXT matches (e.g. code.cmd / code.exe) before an extensionless POSIX shim.
        if candidate.extension().is_none() {
            let exts: Vec<String> = match pathext_var {
                Some(raw) if !raw.is_empty() => raw
                    .to_string_lossy()
                    .split(';')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect(),
                _ => vec![
                    ".COM".to_owned(),
                    ".EXE".to_owned(),
                    ".BAT".to_owned(),
                    ".CMD".to_owned(),
                ],
            };
            let base = candidate.as_os_str().to_os_string();
            for ext in exts {
                let mut with_ext = base.clone();
                with_ext.push(&ext);
                let path = PathBuf::from(with_ext);
                if path.is_file() {
                    return Some(path);
                }
            }
        }
    }
    #[cfg(not(windows))]
    let _ = pathext_var;

    if is_launchable_file(candidate) {
        return Some(candidate.to_path_buf());
    }
    None
}

fn is_launchable_file(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        return std::fs::metadata(path)
            .map(|m| m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false);
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::BoxFuture;

    struct ScriptedRunner {
        upload_code: i32,
        exec_code: i32,
        calls: Arc<Mutex<Vec<Vec<String>>>>,
    }

    impl ProcessRunner for ScriptedRunner {
        fn run<'a>(
            &'a self,
            _program: &'a str,
            args: &'a [String],
            on_output: Option<OutputCallback>,
            cancel: CancellationToken,
        ) -> BoxFuture<'a, Result<i32>> {
            let owned = args.to_vec();
            let calls = Arc::clone(&self.calls);
            let upload_code = self.upload_code;
            let exec_code = self.exec_code;
            Box::pin(async move {
                calls.lock().unwrap().push(owned.clone());
                if owned.len() == 3 {
                    return Ok(upload_code);
                }
                if owned.len() == 2 && owned[1].starts_with("rm -f") {
                    assert!(!cancel.is_cancelled());
                    return Ok(0);
                }
                if let Some(cb) = on_output {
                    cb("ok from fake ssh");
                }
                Ok(exec_code)
            })
        }
    }

    fn temp_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("mpt-rc-svc-{tag}-{}", unique_token_hex()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[tokio::test]
    async fn catalog_open_seeds_default_commands_yaml_on_fresh_root() {
        let root = temp_root("open");
        let res = execute(&root, CMD_CATALOG_OPEN, json!({})).await.unwrap();
        assert_eq!(res["commands"].as_array().unwrap().len(), 11);
        assert_eq!(res["commandsYamlSource"], "mpt-shared-data");
        assert_eq!(res["commandsYamlExists"], true);
        assert!(root.join("commands.yaml").is_file());
        let _ = tokio::fs::remove_dir_all(&root).await;
    }

    #[tokio::test]
    async fn module_shell_command_previews_without_execute_flag() {
        let root = temp_root("preview");
        let _ = execute(
            &root,
            CMD_COMMANDS_SAVE,
            json!({ "yaml": yaml::DEFAULT_COMMANDS_YAML }),
        )
        .await
        .unwrap();
        let res = execute(
            &root,
            "android-tools.remote-commands.run.decode_stack",
            json!({}),
        )
        .await
        .unwrap();
        assert_eq!(res["mode"], "preview");
        let _ = tokio::fs::remove_dir_all(&root).await;
    }

    #[tokio::test]
    async fn workspace_ssh_runs_immediately_and_accepts_adhoc_valid_hosts() {
        let root = temp_root("guard");
        let runner = Arc::new(ScriptedRunner {
            upload_code: 0,
            exec_code: 0,
            calls: Arc::new(Mutex::new(Vec::new())),
        });
        let calls = Arc::clone(&runner.calls);

        // Runs immediately without approved flag, even on an ad-hoc valid host.
        let ok_res = execute_with_runner(
            &root,
            CMD_RUN,
            json!({ "commandId": "decode_stack", "host": "adhoc-host.example.com" }),
            runner.clone(),
        )
        .await
        .unwrap();
        assert_eq!(ok_res["runSucceeded"], true);
        assert!(!calls.lock().unwrap().is_empty());

        // Still rejects invalid host syntax (whitespace or leading '-').
        let calls_before = calls.lock().unwrap().len();
        let err_host = execute_with_runner(
            &root,
            CMD_RUN,
            json!({ "commandId": "decode_stack", "host": "-oProxyCommand=bad" }),
            runner,
        )
        .await
        .unwrap_err();
        assert!(err_host.to_string().contains(ERR_VALIDATION_FAILED));
        assert_eq!(calls.lock().unwrap().len(), calls_before);
        let _ = tokio::fs::remove_dir_all(&root).await;
    }

    #[tokio::test]
    async fn remote_failure_releases_busy_state_and_skips_success_history() {
        let root = temp_root("fail");
        let runner = Arc::new(ScriptedRunner {
            upload_code: 0,
            exec_code: 17,
            calls: Arc::new(Mutex::new(Vec::new())),
        });
        let snapshot = execute_with_runner(
            &root,
            CMD_RUN,
            json!({
                "commandId": "decode_stack",
                "host": "r743",
                "input1": "stack",
                "approved": true
            }),
            runner,
        )
        .await
        .unwrap();

        assert_eq!(snapshot["runSucceeded"], false);
        assert_eq!(snapshot["activeRun"]["running"], false);
        assert_eq!(snapshot["activeRun"]["statusKind"], "error");
        assert_eq!(snapshot["activeRun"]["exitCode"], 17);
        let output = snapshot["activeRun"]["output"].as_str().unwrap();
        assert!(output.contains("exit code 17"));
        assert_eq!(output.matches("ok from fake ssh").count(), 1);
        assert!(
            snapshot["runError"]
                .as_str()
                .unwrap()
                .contains("exit code 17")
        );
        assert!(snapshot["history"].as_array().unwrap().is_empty());
        let _ = tokio::fs::remove_dir_all(&root).await;
    }

    struct OutputTokenRunner {
        output_line: String,
        exec_exit_code: Option<i32>,
        exec_error: Option<String>,
    }

    impl ProcessRunner for OutputTokenRunner {
        fn run<'a>(
            &'a self,
            _program: &'a str,
            args: &'a [String],
            on_output: Option<OutputCallback>,
            cancel: CancellationToken,
        ) -> BoxFuture<'a, Result<i32>> {
            let owned = args.to_vec();
            let output_line = self.output_line.clone();
            let exec_exit_code = self.exec_exit_code;
            let exec_error = self.exec_error.clone();
            Box::pin(async move {
                if owned.len() == 3 {
                    return Ok(0);
                }
                if owned.len() == 2 && owned[1].starts_with("rm -f") {
                    assert!(!cancel.is_cancelled());
                    return Ok(0);
                }
                if let Some(cb) = on_output {
                    cb(&output_line);
                }
                match (exec_exit_code, exec_error) {
                    (Some(code), _) => Ok(code),
                    (None, Some(err)) => Err(anyhow!("{err}")),
                    (None, None) => Ok(0),
                }
            })
        }
    }

    #[tokio::test]
    async fn remote_exit_status_ignores_output_tokens() {
        for (exit_code, token) in [
            (17, ERR_COMMAND_CANCELLED),
            (23, ERR_COMMAND_TIMEOUT),
            (127, ERR_NOT_FOUND),
        ] {
            let root = temp_root(&format!("exit-token-{exit_code}"));
            let runner = Arc::new(OutputTokenRunner {
                output_line: format!("stdout emitted {token} literally"),
                exec_exit_code: Some(exit_code),
                exec_error: None,
            });
            let snapshot = execute_with_runner(
                &root,
                CMD_RUN,
                json!({
                    "commandId": "decode_stack",
                    "host": "r743",
                    "input1": "stack",
                    "approved": true
                }),
                runner,
            )
            .await
            .unwrap();

            assert_eq!(snapshot["runSucceeded"], false);
            assert_eq!(snapshot["activeRun"]["running"], false);
            assert_eq!(snapshot["activeRun"]["statusKind"], "error");
            assert_eq!(snapshot["activeRun"]["exitCode"], exit_code);
            assert_eq!(
                snapshot["activeRun"]["statusText"],
                format!("执行失败（退出码 {exit_code}）")
            );
            let output = snapshot["activeRun"]["output"].as_str().unwrap();
            assert!(output.contains(&format!("exit code {exit_code}")));
            assert!(output.contains(token));
            let run_error = snapshot["runError"].as_str().unwrap();
            assert!(run_error.contains(ERR_RUNTIME_UNAVAILABLE));
            assert!(run_error.contains(&format!("exit code {exit_code}")));
            assert!(snapshot["history"].as_array().unwrap().is_empty());

            let jsonl = tokio::fs::read_to_string(root.join("remote-command-history.jsonl"))
                .await
                .unwrap();
            let entry: Value = serde_json::from_str(jsonl.trim()).unwrap();
            assert_eq!(entry["success"], false);
            assert_eq!(entry["state"], "failed");
            assert_eq!(entry["errorCode"], ERR_RUNTIME_UNAVAILABLE);
            let _ = tokio::fs::remove_dir_all(&root).await;
        }

        // True structured errors without an exit code retain their original classification.
        for (tag, err_code, expected_status_text, expected_state) in [
            ("true-timeout", ERR_COMMAND_TIMEOUT, "执行超时", "failed"),
            ("true-not-found", ERR_NOT_FOUND, "执行失败", "failed"),
        ] {
            let root = temp_root(tag);
            let runner = Arc::new(OutputTokenRunner {
                output_line: "before failure".to_owned(),
                exec_exit_code: None,
                exec_error: Some(format!("{err_code}: {tag}")),
            });
            let snapshot = execute_with_runner(
                &root,
                CMD_RUN,
                json!({
                    "commandId": "decode_stack",
                    "host": "r743",
                    "input1": "stack",
                    "approved": true
                }),
                runner,
            )
            .await
            .unwrap();

            assert_eq!(snapshot["runSucceeded"], false);
            assert_eq!(snapshot["activeRun"]["running"], false);
            assert_eq!(snapshot["activeRun"]["statusKind"], "error");
            assert_eq!(snapshot["activeRun"]["exitCode"], Value::Null);
            assert_eq!(snapshot["activeRun"]["statusText"], expected_status_text);
            assert!(snapshot["history"].as_array().unwrap().is_empty());

            let jsonl = tokio::fs::read_to_string(root.join("remote-command-history.jsonl"))
                .await
                .unwrap();
            let entry: Value = serde_json::from_str(jsonl.trim()).unwrap();
            assert_eq!(entry["success"], false);
            assert_eq!(entry["state"], expected_state);
            assert_eq!(entry["errorCode"], err_code);
            let _ = tokio::fs::remove_dir_all(&root).await;
        }
    }

    #[tokio::test]
    async fn upload_failure_keeps_error_visible_after_streamed_prefix() {
        let root = temp_root("uploadfail");
        let runner = Arc::new(ScriptedRunner {
            upload_code: 9,
            exec_code: 0,
            calls: Arc::new(Mutex::new(Vec::new())),
        });
        let snapshot = execute_with_runner(
            &root,
            CMD_RUN,
            json!({
                "commandId": "decode_stack",
                "host": "r743",
                "input1": "stack",
                "approved": true
            }),
            runner,
        )
        .await
        .unwrap();

        assert_eq!(snapshot["runSucceeded"], false);
        assert_eq!(snapshot["activeRun"]["running"], false);
        assert_eq!(snapshot["activeRun"]["exitCode"], Value::Null);
        let output = snapshot["activeRun"]["output"].as_str().unwrap();
        assert!(output.contains("Uploading input files..."));
        assert!(output.contains("exit code 9"));
        assert!(snapshot["history"].as_array().unwrap().is_empty());
        let _ = tokio::fs::remove_dir_all(&root).await;
    }

    struct BlockingCancelRunner {
        started: Arc<Notify>,
    }

    impl ProcessRunner for BlockingCancelRunner {
        fn run<'a>(
            &'a self,
            _program: &'a str,
            args: &'a [String],
            on_output: Option<OutputCallback>,
            cancel: CancellationToken,
        ) -> BoxFuture<'a, Result<i32>> {
            let owned = args.to_vec();
            let started = Arc::clone(&self.started);
            Box::pin(async move {
                if owned.len() == 3 {
                    return Ok(0);
                }
                if owned.len() == 2 && owned[1].starts_with("rm -f") {
                    assert!(!cancel.is_cancelled());
                    return Ok(0);
                }
                if let Some(cb) = on_output {
                    cb("partial streamed line token=secret42");
                }
                started.notify_one();
                cancel.cancelled().await;
                Err(anyhow!("{ERR_COMMAND_CANCELLED}: Cancelled"))
            })
        }
    }

    #[tokio::test]
    async fn cancellation_preserves_partial_output_and_skips_success_history() {
        let root = temp_root("cancel");
        let started = Arc::new(Notify::new());
        let runner = Arc::new(BlockingCancelRunner {
            started: Arc::clone(&started),
        });
        let root_for_task = root.clone();
        let task = tokio::spawn(async move {
            execute_with_runner(
                &root_for_task,
                CMD_RUN,
                json!({
                    "jobId": "job-active",
                    "commandId": "decode_stack",
                    "host": "r743",
                    "input1": "stack",
                    "approved": true
                }),
                runner,
            )
            .await
            .unwrap()
        });

        started.notified().await;

        let poll = execute(&root, CMD_OUTPUT_POLL, json!({})).await.unwrap();
        assert_eq!(poll["running"], true);
        let polled_output = poll["output"].as_str().unwrap();
        assert!(polled_output.contains("partial streamed line token=secret42"));

        let wrong_cancel = execute(&root, CMD_CANCEL, json!({ "jobId": "wrong-job" }))
            .await
            .unwrap();
        assert_eq!(wrong_cancel["cancelled"], false);
        assert_eq!(wrong_cancel["activeRun"]["running"], true);

        let cancel_res = execute(&root, CMD_CANCEL, json!({})).await.unwrap();
        assert_eq!(cancel_res["cancelled"], true);
        assert_eq!(cancel_res["statusText"], "正在取消...");
        assert_eq!(cancel_res["activeRun"]["running"], true);

        let snapshot = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(snapshot["runSucceeded"], false);
        assert_eq!(snapshot["activeRun"]["running"], false);
        assert_eq!(snapshot["activeRun"]["statusKind"], "error");
        assert_eq!(snapshot["activeRun"]["statusText"], "已取消");
        let final_out = snapshot["activeRun"]["output"].as_str().unwrap();
        assert!(final_out.contains("partial streamed line token=secret42"));
        assert!(final_out.contains(ERR_COMMAND_CANCELLED));
        assert!(snapshot["history"].as_array().unwrap().is_empty());

        let jsonl = tokio::fs::read_to_string(root.join("remote-command-history.jsonl"))
            .await
            .unwrap();
        assert!(jsonl.contains("\"state\":\"cancelled\""));
        assert!(jsonl.contains(ERR_COMMAND_CANCELLED));
        let _ = tokio::fs::remove_dir_all(&root).await;
    }

    #[derive(Default)]
    struct FakeEditorLauncher {
        calls: Arc<Mutex<Vec<(PathBuf, Vec<String>, PathBuf)>>>,
        default_calls: Arc<Mutex<Vec<PathBuf>>>,
        fail_launch: Arc<Mutex<bool>>,
    }

    impl EditorLauncher for FakeEditorLauncher {
        fn launch(&self, program: &Path, extra_args: &[String], file_path: &Path) -> Result<()> {
            self.calls.lock().unwrap().push((
                program.to_path_buf(),
                extra_args.to_vec(),
                file_path.to_path_buf(),
            ));
            if *self.fail_launch.lock().unwrap() {
                return Err(anyhow!("simulated editor missing"));
            }
            Ok(())
        }

        fn open_default(&self, file_path: &Path) -> Result<()> {
            self.default_calls.lock().unwrap().push(file_path.to_path_buf());
            Ok(())
        }
    }

    #[test]
    fn parse_and_resolve_editor_command_handles_spaces_quotes_flags_and_pathext() {
        let (prog, args) =
            parse_editor_command(r#""/opt/My Editor/code" --reuse-window --wait"#).unwrap();
        assert_eq!(prog, "/opt/My Editor/code");
        assert_eq!(args, vec!["--reuse-window", "--wait"]);

        assert!(parse_editor_command("").is_err());
        assert!(parse_editor_command("--bad").is_err());
        assert!(parse_editor_command("\"--bad\"").is_err());
        assert!(parse_editor_command("\"unclosed").is_err());
        assert!(parse_editor_command("code\nrm").is_err());

        let dir = temp_root("editor-bin");
        let spaced_dir = dir.join("My Editor");
        std::fs::create_dir_all(&spaced_dir).unwrap();
        #[cfg(windows)]
        {
            let posix_shim = spaced_dir.join("code");
            std::fs::write(&posix_shim, "#!/bin/sh\n").unwrap();
            let cmd_shim = spaced_dir.join("code.cmd");
            std::fs::write(&cmd_shim, "@echo off\r\n").unwrap();

            let resolved = resolve_editor_path_in(
                "code",
                Some(spaced_dir.as_os_str()),
                Some(std::ffi::OsStr::new(".COM;.EXE;.BAT;.CMD")),
            )
            .unwrap();
            assert!(
                resolved
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .eq_ignore_ascii_case("code.cmd")
            );

            let (direct_prog, direct_args) =
                parse_editor_command_in(
                    &cmd_shim.to_string_lossy(),
                    Some(std::ffi::OsStr::new(".COM;.EXE;.BAT;.CMD")),
                )
                .unwrap();
            assert!(PathBuf::from(direct_prog).is_file());
            assert!(direct_args.is_empty());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let bin = spaced_dir.join("my-editor");
            std::fs::write(&bin, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();

            let resolved =
                resolve_editor_path_in("my-editor", Some(spaced_dir.as_os_str()), None).unwrap();
            assert_eq!(resolved, bin);

            let (direct_prog, direct_args) =
                parse_editor_command_in(&bin.to_string_lossy(), None).unwrap();
            assert_eq!(PathBuf::from(direct_prog), bin);
            assert!(direct_args.is_empty());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn external_editor_open_uses_configured_catalog_path_and_flags() {
        let root = temp_root("editor-open");
        let custom_dir = temp_root("editor-cfg");
        tokio::fs::create_dir_all(&custom_dir).await.unwrap();
        let custom_yaml = custom_dir.join("commands.yaml");
        tokio::fs::write(&custom_yaml, yaml::DEFAULT_COMMANDS_YAML)
            .await
            .unwrap();

        let _ = execute(
            &root,
            CMD_SETTINGS_SAVE,
            json!({
                "defaultHost": "r743",
                "knownHosts": "r743",
                "externalEditor": "\"/opt/Custom Editor/ed\" --reuse-window",
                "historyRetention": 100
            }),
        )
        .await
        .unwrap();

        let launcher = Arc::new(FakeEditorLauncher::default());
        let calls = Arc::clone(&launcher.calls);
        let default_calls = Arc::clone(&launcher.default_calls);
        let runner = Arc::new(ScriptedRunner {
            upload_code: 0,
            exec_code: 0,
            calls: Arc::new(Mutex::new(Vec::new())),
        });

        // Configured explicit path that does not exist returns ERR_NOT_FOUND without creating files.
        let missing_yaml = custom_dir.join("missing.yaml");
        let _ = execute(
            &root,
            CMD_MODULE_SETTINGS_APPLY,
            json!({ "values": { "commandsYamlPath": missing_yaml.to_string_lossy() } }),
        )
        .await
        .unwrap();
        let err_missing = execute_with_deps(
            &root,
            CMD_EXTERNAL_EDITOR_OPEN,
            json!({}),
            runner.clone(),
            launcher.clone(),
        )
        .await
        .unwrap_err();
        assert!(err_missing.to_string().contains(ERR_NOT_FOUND));
        assert!(!missing_yaml.exists());

        // Existing configured path opens immediately without requiring approved flag.
        let _ = execute(
            &root,
            CMD_MODULE_SETTINGS_APPLY,
            json!({ "values": { "commandsYamlPath": custom_yaml.to_string_lossy() } }),
        )
        .await
        .unwrap();
        let opened = execute_with_deps(
            &root,
            CMD_EXTERNAL_EDITOR_OPEN,
            json!({}),
            runner.clone(),
            launcher.clone(),
        )
        .await
        .unwrap();
        assert_eq!(opened["opened"], true);
        assert_eq!(opened["fallback"], false);
        assert_eq!(opened["path"], custom_yaml.to_string_lossy().as_ref());
        {
            let recorded = calls.lock().unwrap();
            assert_eq!(recorded.len(), 1);
            assert_eq!(recorded[0].0, PathBuf::from("/opt/Custom Editor/ed"));
            assert_eq!(recorded[0].1, vec!["--reuse-window"]);
            assert_eq!(recorded[0].2, custom_yaml);
        }

        // When configured editor fails/missing, falls back to OS default app.
        *launcher.fail_launch.lock().unwrap() = true;
        let fallback_opened = execute_with_deps(
            &root,
            CMD_EXTERNAL_EDITOR_OPEN,
            json!({}),
            runner.clone(),
            launcher.clone(),
        )
        .await
        .unwrap();
        assert_eq!(fallback_opened["opened"], true);
        assert_eq!(fallback_opened["fallback"], true);
        assert_eq!(default_calls.lock().unwrap().as_slice(), &[custom_yaml.clone()]);
        *launcher.fail_launch.lock().unwrap() = false;

        // Switching back to auto seeds default commands.yaml and opens it.
        let _ = execute(
            &root,
            CMD_MODULE_SETTINGS_APPLY,
            json!({ "values": { "commandsYamlPath": "auto" } }),
        )
        .await
        .unwrap();
        let opened_default = execute_with_deps(
            &root,
            CMD_EXTERNAL_EDITOR_OPEN,
            json!({}),
            runner,
            launcher,
        )
        .await
        .unwrap();
        assert_eq!(opened_default["opened"], true);
        assert!(root.join("commands.yaml").is_file());

        let _ = tokio::fs::remove_dir_all(&root).await;
        let _ = tokio::fs::remove_dir_all(&custom_dir).await;
    }

    #[tokio::test]
    async fn workspace_refresh_reflects_external_yaml_updates_on_demand() {
        let root = temp_root("refresh");
        let first = execute(&root, CMD_WORKSPACE_LOAD, json!({})).await.unwrap();
        assert_eq!(first["commands"].as_array().unwrap().len(), 11);
        assert!(root.join("commands.yaml").is_file());

        tokio::fs::create_dir_all(&root).await.unwrap();
        tokio::fs::write(
            root.join("commands.yaml"),
            "commands:\n  - id: custom_one\n    label: Custom One\n    command: /bin/echo\n    type: shell\n",
        )
        .await
        .unwrap();

        let refreshed = execute(&root, CMD_WORKSPACE_LOAD, json!({})).await.unwrap();
        let cmds = refreshed["commands"].as_array().unwrap();
        assert_eq!(cmds.len(), 1);
        assert_eq!(cmds[0]["id"], "custom_one");
        assert_eq!(refreshed["commandsYamlSource"], "mpt-shared-data");
        let _ = tokio::fs::remove_dir_all(&root).await;
    }

    #[tokio::test]
    async fn rerun_uses_snapshotted_arguments_for_local_transform() {
        let root = temp_root("rerun");
        let _ = execute(
            &root,
            CMD_SETTINGS_SAVE,
            json!({
                "defaultHost": "first-host",
                "knownHosts": "first-host\ndifferent-host",
                "historyRetention": 50
            }),
        )
        .await
        .unwrap();

        let first = execute(
            &root,
            CMD_RUN,
            json!({
                "commandId": "replace_host",
                "host": "first-host",
                "input1": "open /home/lixr/aosp_host_working_dir/out",
                "input2": "second input",
                "secondInputEnabled": true
            }),
        )
        .await
        .unwrap();
        let expected_out = first["activeRun"]["output"].as_str().unwrap().to_owned();
        assert!(expected_out.contains("http://r743.ipads-lab.se.sjtu.edu.cn:7112/out"));

        let second = execute(&root, CMD_RERUN, json!({})).await.unwrap();
        assert_eq!(second["activeRun"]["output"].as_str().unwrap(), expected_out);
        let history = second["history"].as_array().unwrap();
        assert_eq!(history.len(), 2);
        assert_eq!(history[0]["host"], "first-host");
        assert_eq!(history[0]["input2"], "second input");
        assert_eq!(history[0]["secondInputEnabled"], true);
        let _ = tokio::fs::remove_dir_all(&root).await;
    }

    #[tokio::test]
    async fn service_run_exits_cleanly_on_cancel_without_polling() {
        let root = temp_root("svc");
        let cancel = CancellationToken::new();
        let task_cancel = cancel.clone();
        let handle = tokio::spawn(run(root, MODULE_ID.to_owned(), task_cancel));
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!handle.is_finished());
        cancel.cancel();
        let res = tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .unwrap()
            .unwrap();
        assert!(res.is_ok());
    }
}
