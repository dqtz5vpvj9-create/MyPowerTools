//! Command dispatcher for `execute(root, command, args)` and idle unit `run(root, unit, cancel)`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::Utc;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::common::{DEFAULT_ADB_PATH, MODULE_ID, error_codes, is_required_check};
use crate::model::{
    AMAP_SECRET_NAME, FacadeSettings, Layout, ParsedStatus, RuntimeSettings, SMTP_SECRET_NAME,
    build_uri, check_raw_runtime_settings_json, read_bool, read_str, safe_uri_string,
    settings_schema_json, validate_facade_patch, validate_runtime_settings,
};
use crate::probe::{
    build_http_client, build_settings_test_summary, check_adb, check_energy_server,
    extract_embedded_history, get_service_json, limit_events, probe_http_check,
    status_telemetry_json, summarize_degraded, test_adb_serial, test_energy_handshake, test_tcp,
};
use crate::redaction::{redact_mpt, redact_path};
use crate::service::{
    apply_runtime_tasks, resolve_runtime_layout_status, restart_scheduled_task,
    run_energy_task_mode, start_scheduled_task,
};
use crate::state::{RootState, shared_state};
use crate::store::{
    append_module_log, build_logs_summary, ensure_facade_defaults, load_facade_settings,
    load_runtime_settings_state, read_secret, save_facade_settings, save_runtime_settings,
};

pub async fn execute(root: &Path, command: &str, args: Value) -> anyhow::Result<Value> {
    let layout = Layout::from_root(root);
    let state = shared_state(&layout.root);

    // Ensure local dirs/defaults exist without touching network or external paths.
    {
        let _guard = state.write_lock.lock().await;
        ensure_facade_defaults(&layout)?;
    }

    match command {
        "smartbird-thermostat.snapshot.get" => snapshot_get(&layout, &state).await,
        "smartbird-thermostat.overview.refresh" => {
            overview_refresh(&layout, &state, &args).await
        }
        "smartbird-thermostat.status.fetch" | "smartbird-thermostat.status.summary" => {
            status_summary(&layout, &state, &args).await
        }
        "smartbird-thermostat.events.list" => events_list(&layout, &state, &args).await,
        "smartbird-thermostat.logs.summary" => Ok(logs_summary(&layout, &args)),
        "smartbird-thermostat.config.get" => Ok(config_get(&layout, &args)),
        "smartbird-thermostat.config.save" => {
            require_not_unconfirmed(&args)?;
            let _guard = state.write_lock.lock().await;
            config_save(&layout, &state, &args)
        }
        "smartbird-thermostat.hardware.diagnostics" => {
            hardware_diagnostics(&layout, &state, &args).await
        }
        "smartbird-thermostat.self-test" => Ok(self_test(&layout, &state, &args)),
        "smartbird-thermostat.service.restart" => {
            require_not_unconfirmed(&args)?;
            service_restart(&layout, &state, &args).await
        }
        "smartbird-thermostat.service.start" => {
            require_not_unconfirmed(&args)?;
            service_start(&layout, &state, &args).await
        }
        "smartbird-thermostat.settings.schema" => Ok(json!({
            "moduleId": MODULE_ID,
            "schema": settings_schema_json()
        })),
        "smartbird-thermostat.settings.validate" => Ok(settings_validate(&args)),
        "smartbird-thermostat.settings.get" => settings_get(&layout),
        "smartbird-thermostat.settings.save" => {
            require_not_unconfirmed(&args)?;
            let _guard = state.write_lock.lock().await;
            settings_save(&layout, &state, &args)
        }
        "smartbird-thermostat.settings.apply" => {
            require_not_unconfirmed(&args)?;
            let _guard = state.write_lock.lock().await;
            settings_apply(&layout, &state, &args).await
        }
        "smartbird-thermostat.settings.test" => settings_test(&layout, &state, &args).await,
        "smartbird-thermostat.energy.start" => {
            require_not_unconfirmed(&args)?;
            energy_start(&layout).await
        }
        "smartbird-thermostat.energy.stop" => {
            require_not_unconfirmed(&args)?;
            energy_stop(&layout).await
        }
        "smartbird-thermostat.history.list" => Ok(json!({
            "moduleId": MODULE_ID,
            "history": state.history()
        })),
        "smartbird-thermostat.history.clear" => {
            require_not_unconfirmed(&args)?;
            state.clear_history();
            Ok(json!({
                "moduleId": MODULE_ID,
                "cleared": true,
                "history": []
            }))
        }
        _ => Err(anyhow::anyhow!(
            "{}: Command '{}' is not implemented by SmartBird Thermostat.",
            error_codes::NOT_FOUND,
            command
        )),
    }
}

pub async fn run(
    root: PathBuf,
    unit: String,
    cancel: CancellationToken,
) -> anyhow::Result<()> {
    let valid = unit.is_empty()
        || matches!(
            unit.as_str(),
            "smartbird-thermostat"
                | "smartbird-thermostat.service"
                | "smartbird-thermostat.events"
        );
    if !valid {
        return Err(anyhow::anyhow!(
            "{}: Unknown SmartBird service unit '{}'.",
            error_codes::NOT_FOUND,
            unit
        ));
    }

    let layout = Layout::from_root(&root);
    let state = shared_state(&layout.root);
    {
        let _guard = state.write_lock.lock().await;
        ensure_facade_defaults(&layout)?;
    }

    // Idle event-driven wait: zero polling, zero network activity when idle.
    cancel.cancelled().await;
    Ok(())
}

fn require_not_unconfirmed(args: &Value) -> anyhow::Result<()> {
    if let Some(obj) = args.as_object()
        && let Some(confirmed) = read_bool(obj, "confirmed")
        && !confirmed
    {
        return Err(anyhow::anyhow!(
            "{}: Operation was not confirmed.",
            error_codes::VALIDATION_FAILED
        ));
    }
    Ok(())
}

fn resolve_options(layout: &Layout, args: &Value) -> FacadeSettings {
    load_facade_settings(layout).apply_patch(args)
}

async fn snapshot_get(
    layout: &Layout,
    state: &crate::state::RootState,
) -> anyhow::Result<Value> {
    let facade = load_facade_settings(layout);
    let runtime = load_runtime_settings_state(layout)?;
    let logs = build_logs_summary(layout, &facade);
    let cached = state.snapshot();

    Ok(json!({
        "moduleId": MODULE_ID,
        "networkChecked": false,
        "dashboardUrl": runtime.settings.dashboard_base_url(),
        "localConfig": facade.to_json(),
        "sourceRuntime": source_runtime_json(layout, &facade),
        "runtime": runtime_status_json(layout, &facade),
        "settings": runtime.settings,
        "hasAmapKey": runtime.secrets.has_amap_key,
        "hasSmtpPassword": runtime.secrets.has_smtp_password,
        "settingsPath": runtime.settings_path,
        "notificationConfigPath": runtime.notification_config_path,
        "logs": logs,
        "status": cached.last_status,
        "events": cached.last_events,
        "diagnostics": cached.last_diagnostics,
        "selfTest": cached.last_self_test,
        "testResult": cached.last_test_result,
        "history": cached.history
    }))
}

async fn overview_refresh(
    layout: &Layout,
    state: &crate::state::RootState,
    args: &Value,
) -> anyhow::Result<Value> {
    let facade = resolve_options(layout, args);
    let runtime = load_runtime_settings_state(layout)?;
    let status = status_summary(layout, state, args).await?;
    let events = events_list(layout, state, args).await?;
    let logs = build_logs_summary(layout, &facade);
    let cached = state.snapshot();

    Ok(json!({
        "moduleId": MODULE_ID,
        "networkChecked": true,
        "dashboardUrl": runtime.settings.dashboard_base_url(),
        "localConfig": facade.to_json(),
        "sourceRuntime": source_runtime_json(layout, &facade),
        "runtime": runtime_status_json(layout, &facade),
        "settings": runtime.settings,
        "hasAmapKey": runtime.secrets.has_amap_key,
        "hasSmtpPassword": runtime.secrets.has_smtp_password,
        "settingsPath": runtime.settings_path,
        "notificationConfigPath": runtime.notification_config_path,
        "logs": logs,
        "status": status,
        "events": events,
        "diagnostics": cached.last_diagnostics,
        "selfTest": cached.last_self_test,
        "testResult": cached.last_test_result,
        "history": cached.history
    }))
}

async fn status_summary(
    layout: &Layout,
    state: &crate::state::RootState,
    args: &Value,
) -> anyhow::Result<Value> {
    let options = resolve_options(layout, args);
    let client = build_http_client()?;

    let (service_check, status_json) = probe_http_check(
        &client,
        &options.base_url,
        &options.status_path,
        "smartbird.status",
        "SmartBird HTTP status",
    )
    .await;
    let (energy_check, energy_online, energy_url) = check_energy_server(&client, &options).await;
    let mut adb_options = options.clone();
    adb_options.adb_path = resolve_effective_adb_path(layout, &options);
    let adb_check = check_adb(&adb_options).await;

    let checks = vec![service_check.clone(), energy_check.clone(), adb_check.clone()];
    let required_ok = checks
        .iter()
        .filter(|c| is_required_check(&c.id))
        .all(|c| c.ok);
    let checked_at = Utc::now();

    let parsed = if service_check.ok {
        status_json
            .as_ref()
            .and_then(ParsedStatus::from_status_json)
    } else {
        None
    };

    if service_check.ok {
        let embedded = extract_embedded_history(status_json.as_ref());
        if !embedded.is_empty() {
            state.record_points(embedded);
        }
        if let Some(ref p) = parsed {
            state.record_point(p.to_point(checked_at, energy_online));
        }
    }

    let summary = if required_ok {
        "SmartBird service and required dependencies are reachable.".to_string()
    } else {
        summarize_degraded(&checks)
    };

    let telemetry =
        status_telemetry_json(parsed.as_ref(), energy_online, energy_url.as_deref(), checked_at);
    let history = state.history();
    let payload = json!({
        "moduleId": MODULE_ID,
        "state": if required_ok { "running" } else { "degraded" },
        "summary": summary,
        "targetTemperatureC": options.target_temperature_c,
        "pollIntervalSeconds": options.poll_interval_seconds,
        "notifyOnAlarm": options.notify_on_alarm,
        "checks": checks.iter().map(|c| c.to_json()).collect::<Vec<_>>(),
        "service": service_check.to_json(),
        "dependencies": [energy_check.to_json(), adb_check.to_json()],
        "telemetry": telemetry,
        "runtime": runtime_status_json(layout, &options),
        "rawStatus": status_json,
        "history": history,
        "nextAction": if required_ok {
            ""
        } else {
            "当前处于离线状态：可先查看和保存温控计划与设置，连接本机服务后点击重试。"
        }
    });

    state.set_last_status(payload.clone());
    Ok(payload)
}

async fn events_list(
    layout: &Layout,
    state: &crate::state::RootState,
    args: &Value,
) -> anyhow::Result<Value> {
    let options = resolve_options(layout, args);
    let client = build_http_client()?;
    let response = get_service_json(
        &client,
        &options.base_url,
        &options.events_path,
        "events",
        Duration::from_millis(1200),
    )
    .await;
    let (events, total_events, truncated) = limit_events(response.json.as_ref(), options.event_limit);

    let payload = json!({
        "moduleId": MODULE_ID,
        "source": response.to_json(),
        "events": events,
        "totalEvents": total_events,
        "eventLimit": options.event_limit,
        "truncated": truncated,
        "state": if response.ok { "ready" } else { "degraded" },
        "nextAction": if response.ok {
            ""
        } else {
            "当前暂未读取到事件流：可先查看本地配置与状态，服务连接后点击刷新事件。"
        }
    });

    state.set_last_events(payload.clone());
    Ok(payload)
}

fn logs_summary(layout: &Layout, args: &Value) -> Value {
    let options = resolve_options(layout, args);
    build_logs_summary(layout, &options)
}

fn config_get(layout: &Layout, args: &Value) -> Value {
    let options = resolve_options(layout, args);
    json!({
        "moduleId": MODULE_ID,
        "localConfig": options.to_json(),
        "sourceRuntime": source_runtime_json(layout, &options),
        "runtime": runtime_status_json(layout, &options),
        "state": "ready",
        "nextAction": "使用原生控制界面或可选浏览器链接查看实时温控状态。"
    })
}

fn config_save(layout: &Layout, state: &RootState, args: &Value) -> anyhow::Result<Value> {
    let messages = validate_facade_patch(args);
    if !messages.is_empty() {
        return Err(anyhow::anyhow!(
            "{}: {}",
            error_codes::VALIDATION_FAILED,
            messages.join("; ")
        ));
    }

    let current = load_facade_settings(layout);
    let mut updated = current.apply_patch(args);
    updated.updated_at = Utc::now();
    save_facade_settings(layout, &updated)?;
    append_module_log(
        layout,
        &state.log_lock,
        &format!("config.save targetTemperatureC={}", updated.target_temperature_c),
    );
    Ok(json!({
        "moduleId": MODULE_ID,
        "saved": true,
        "config": updated.to_json()
    }))
}

async fn hardware_diagnostics(
    layout: &Layout,
    state: &crate::state::RootState,
    args: &Value,
) -> anyhow::Result<Value> {
    let options = resolve_options(layout, args);
    let client = build_http_client()?;
    let (energy_check, _, _) = check_energy_server(&client, &options).await;
    let mut adb_options = options.clone();
    adb_options.adb_path = resolve_effective_adb_path(layout, &options);
    let adb_check = check_adb(&adb_options).await;
    let deps = vec![energy_check, adb_check];
    let ready = deps
        .iter()
        .filter(|c| is_required_check(&c.id))
        .all(|c| c.ok);
    let payload = json!({
        "moduleId": MODULE_ID,
        "state": if ready { "ready" } else { "degraded" },
        "dependencies": deps.iter().map(|c| c.to_json()).collect::<Vec<_>>(),
        "nextAction": "使用原生诊断面板检查 Energy Server 与 ADB 设备状态。"
    });
    state.set_last_diagnostics(payload.clone());
    Ok(payload)
}

fn self_test(
    layout: &Layout,
    state: &crate::state::RootState,
    args: &Value,
) -> Value {
    let options = resolve_options(layout, args);
    let service_log_path = layout.resolve_service_log_path(&options.service_log_path);
    let payload = json!({
        "moduleId": MODULE_ID,
        "settingsSchema": "available",
        "dataDirectory": redact_path(&layout.data_dir.to_string_lossy()),
        "cacheDirectory": redact_path(&layout.cache_dir.to_string_lossy()),
        "logDirectory": redact_path(&layout.log_dir.to_string_lossy()),
        "redaction": redact_mpt("token=abc123 secret=hidden password=hunter2 authorization=Bearer sample"),
        "endpoints": {
            "dashboard": safe_uri_string(&options.base_url, "/"),
            "status": safe_uri_string(&options.base_url, &options.status_path),
            "events": safe_uri_string(&options.base_url, &options.events_path),
            "energyStatus": safe_uri_string(&options.base_url, &options.energy_status_path),
            "energyServer": options.energy_server_base_url
        },
        "scheduledTaskName": options.scheduled_task_name,
        "serviceLogPath": redact_path(&service_log_path.to_string_lossy()),
        "runtime": runtime_status_json(layout, &options),
        "hardware": {
            "adbPath": redact_path(&resolve_effective_adb_path(layout, &options))
        }
    });
    append_module_log(layout, &state.log_lock, "self-test completed");
    state.set_last_self_test(payload.clone());
    payload
}

async fn service_restart(
    layout: &Layout,
    state: &RootState,
    args: &Value,
) -> anyhow::Result<Value> {
    let options = resolve_options(layout, args);
    let reason = args
        .as_object()
        .and_then(|o| read_str(o, "reason"))
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "Restart SmartBird thermostat service after degraded diagnostics.".to_string());
    restart_scheduled_task(layout, &state.log_lock, &options, &reason).await
}

async fn service_start(
    layout: &Layout,
    state: &RootState,
    args: &Value,
) -> anyhow::Result<Value> {
    let options = resolve_options(layout, args);
    let status_path = options.status_path.clone();
    start_scheduled_task(layout, &state.log_lock, &options, &status_path).await
}

fn settings_validate(args: &Value) -> Value {
    let mut messages = Vec::new();
    let obj = args.as_object();
    let has_runtime_settings = obj.is_some_and(|o| o.contains_key("settings"));

    if has_runtime_settings {
        let raw = obj.and_then(|o| o.get("settings")).unwrap_or(&Value::Null);
        if let Err(m) = check_raw_runtime_settings_json(raw) {
            messages.push(m);
        } else {
            match serde_json::from_value::<RuntimeSettings>(raw.clone()) {
                Ok(parsed) => {
                    if let Err(m) = validate_runtime_settings(&parsed) {
                        messages.push(m);
                    }
                }
                Err(e) => messages.push(format!("Invalid runtime settings: {e}")),
            }
        }
    } else {
        messages.extend(validate_facade_patch(args));
    }

    json!({
        "moduleId": MODULE_ID,
        "ok": messages.is_empty(),
        "messages": messages
    })
}

fn settings_get(layout: &Layout) -> anyhow::Result<Value> {
    let state = load_runtime_settings_state(layout)?;
    let facade = load_facade_settings(layout);
    Ok(json!({
        "moduleId": MODULE_ID,
        "dashboardUrl": state.settings.dashboard_base_url(),
        "settings": state.settings,
        "hasAmapKey": state.secrets.has_amap_key,
        "hasSmtpPassword": state.secrets.has_smtp_password,
        "settingsPath": state.settings_path,
        "notificationConfigPath": state.notification_config_path,
        "localConfig": facade.to_json()
    }))
}

fn parse_runtime_save_args(args: &Value) -> anyhow::Result<(RuntimeSettings, Option<String>, Option<String>)> {
    let obj = args.as_object().ok_or_else(|| {
        anyhow::anyhow!(
            "{}: Settings payload must be a JSON object.",
            error_codes::VALIDATION_FAILED
        )
    })?;
    let raw_settings = obj.get("settings").unwrap_or(args);
    check_raw_runtime_settings_json(raw_settings)
        .map_err(|m| anyhow::anyhow!("{}: {m}", error_codes::VALIDATION_FAILED))?;
    let settings: RuntimeSettings = serde_json::from_value(raw_settings.clone()).map_err(|e| {
        anyhow::anyhow!("{}: Invalid runtime settings: {e}", error_codes::VALIDATION_FAILED)
    })?;
    validate_runtime_settings(&settings)
        .map_err(|m| anyhow::anyhow!("{}: {m}", error_codes::VALIDATION_FAILED))?;

    let amap_key = obj
        .get("amapKey")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let smtp_password = obj
        .get("smtpPassword")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    Ok((settings, amap_key, smtp_password))
}

fn settings_save(layout: &Layout, state: &RootState, args: &Value) -> anyhow::Result<Value> {
    let (settings, amap_key, smtp_password) = parse_runtime_save_args(args)?;
    let saved_state = save_runtime_settings(
        layout,
        &settings,
        amap_key.as_deref(),
        smtp_password.as_deref(),
    )?;
    append_module_log(layout, &state.log_lock, "settings.save completed");
    Ok(json!({
        "moduleId": MODULE_ID,
        "saved": true,
        "thermostatTaskRestarted": false,
        "dashboardUrl": saved_state.settings.dashboard_base_url(),
        "settings": saved_state.settings,
        "hasAmapKey": saved_state.secrets.has_amap_key,
        "hasSmtpPassword": saved_state.secrets.has_smtp_password,
        "settingsPath": saved_state.settings_path,
        "notificationConfigPath": saved_state.notification_config_path,
        "message": "配置已保存，服务未重启。需要立即应用时，点击“保存并重启服务”。"
    }))
}

async fn settings_apply(
    layout: &Layout,
    state: &RootState,
    args: &Value,
) -> anyhow::Result<Value> {
    let (settings, amap_key, smtp_password) = parse_runtime_save_args(args)?;
    let saved_state = save_runtime_settings(
        layout,
        &settings,
        amap_key.as_deref(),
        smtp_password.as_deref(),
    )?;
    let (restarted, energy_running, message) =
        apply_runtime_tasks(layout, settings.energy_server_enabled).await?;
    append_module_log(layout, &state.log_lock, "settings.apply completed");
    Ok(json!({
        "moduleId": MODULE_ID,
        "saved": true,
        "thermostatTaskRestarted": restarted,
        "energyTaskRunning": energy_running,
        "dashboardUrl": saved_state.settings.dashboard_base_url(),
        "settings": saved_state.settings,
        "hasAmapKey": saved_state.secrets.has_amap_key,
        "hasSmtpPassword": saved_state.secrets.has_smtp_password,
        "settingsPath": saved_state.settings_path,
        "notificationConfigPath": saved_state.notification_config_path,
        "message": message
    }))
}

async fn settings_test(
    layout: &Layout,
    state: &crate::state::RootState,
    args: &Value,
) -> anyhow::Result<Value> {
    let obj = args.as_object();
    let settings = if let Some(raw) = obj.and_then(|o| o.get("settings")) {
        check_raw_runtime_settings_json(raw)
            .map_err(|m| anyhow::anyhow!("{}: {m}", error_codes::VALIDATION_FAILED))?;
        let s: RuntimeSettings = serde_json::from_value(raw.clone()).map_err(|e| {
            anyhow::anyhow!("{}: Invalid runtime settings: {e}", error_codes::VALIDATION_FAILED)
        })?;
        validate_runtime_settings(&s)
            .map_err(|m| anyhow::anyhow!("{}: {m}", error_codes::VALIDATION_FAILED))?;
        s
    } else {
        load_runtime_settings_state(layout)?.settings
    };

    let connect_host = match settings.smart_bird_host.as_str() {
        "0.0.0.0" | "::" => "127.0.0.1",
        other => other,
    };
    let tcp_smartbird = test_tcp("SmartBird TCP", connect_host, settings.smart_bird_port).await;

    let serials: Vec<&str> = settings
        .adb_serials
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    let adb_summary = if serials.is_empty() {
        ("ADB".to_string(), false, "ADB：未配置设备".to_string())
    } else {
        let facade = load_facade_settings(layout);
        let adb_path = resolve_effective_adb_path(layout, &facade);
        let mut online = 0usize;
        for serial in &serials {
            if test_adb_serial(&adb_path, serial).await {
                online += 1;
            }
        }
        (
            "ADB".to_string(),
            online == serials.len(),
            format!("ADB：{online}/{} 台可达", serials.len()),
        )
    };

    let client = build_http_client()?;
    let energy_summary = if settings.energy_server_enabled {
        Some(test_energy_handshake(&client, &settings.energy_server_url).await)
    } else {
        None
    };

    let has_amap_key = obj
        .and_then(|o| o.get("amapKey"))
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
        || read_secret(layout, AMAP_SECRET_NAME).is_some();

    let has_smtp_password = obj
        .and_then(|o| o.get("smtpPassword"))
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
        || read_secret(layout, SMTP_SECRET_NAME).is_some();

    let smtp_summary = if settings.notifications_enabled && has_smtp_password {
        Some(test_tcp("SMTP", &settings.smtp_host, settings.smtp_port).await)
    } else {
        None
    };

    let payload = build_settings_test_summary(
        has_amap_key,
        has_smtp_password,
        &settings,
        tcp_smartbird,
        adb_summary,
        energy_summary,
        smtp_summary,
    );
    state.set_last_test_result(payload.clone());
    Ok(payload)
}

async fn energy_start(layout: &Layout) -> anyhow::Result<Value> {
    let mut settings = load_runtime_settings_state(layout)?.settings;
    settings.energy_server_enabled = true;
    validate_runtime_settings(&settings)
        .map_err(|m| anyhow::anyhow!("{}: {m}", error_codes::VALIDATION_FAILED))?;
    run_energy_task_mode(layout, "Start").await
}

async fn energy_stop(layout: &Layout) -> anyhow::Result<Value> {
    run_energy_task_mode(layout, "Stop").await
}

pub(crate) fn resolve_effective_adb_path(layout: &Layout, facade: &FacadeSettings) -> String {
    let configured = facade.adb_path.trim();
    if !configured.is_empty() && configured != DEFAULT_ADB_PATH {
        return configured.to_string();
    }
    if let Some(bundled) = resolve_runtime_layout_status(&layout.root).bundled_adb_path {
        return bundled.to_string_lossy().into_owned();
    }
    if configured.is_empty() {
        DEFAULT_ADB_PATH.to_string()
    } else {
        configured.to_string()
    }
}

fn runtime_status_json(layout: &Layout, facade: &FacadeSettings) -> Value {
    let discovery = resolve_runtime_layout_status(&layout.root);
    let ready = discovery.is_ready();
    let scripts_ready = discovery.scripts_ready();
    let adb_bundled = discovery.bundled_adb_path.is_some();
    let effective_adb = resolve_effective_adb_path(layout, facade);
    json!({
        "ready": ready,
        "smartBirdReady": discovery.smart_bird_root.is_some(),
        "pythonReady": discovery.python_path.is_some(),
        "scriptsReady": scripts_ready,
        "adbBundled": adb_bundled,
        "smartBirdPath": discovery
            .smart_bird_root
            .as_deref()
            .map(|p| redact_path(&p.to_string_lossy()))
            .unwrap_or_default(),
        "pythonPath": discovery
            .python_path
            .as_deref()
            .map(|p| redact_path(&p.to_string_lossy()))
            .unwrap_or_default(),
        "adbPath": redact_path(&effective_adb),
        "summary": discovery.summary()
    })
}

fn source_runtime_json(layout: &Layout, options: &FacadeSettings) -> Value {
    let dashboard = build_uri(&options.base_url, "/")
        .map(|u| u.to_string())
        .unwrap_or_else(|_| safe_uri_string(&options.base_url, "/"));
    json!({
        "dashboard": dashboard,
        "status": safe_uri_string(&options.base_url, &options.status_path),
        "events": safe_uri_string(&options.base_url, &options.events_path),
        "energyStatus": safe_uri_string(&options.base_url, &options.energy_status_path),
        "energyServer": options.energy_server_base_url,
        "scheduledTaskName": options.scheduled_task_name,
        "serviceLogPath": redact_path(
            &layout
                .resolve_service_log_path(&options.service_log_path)
                .to_string_lossy()
        )
    })
}
