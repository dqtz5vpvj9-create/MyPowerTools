use std::path::Path;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result};
use reqwest::Client;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::control::{
    ControlPlane, DEFAULT_MEM_CONTROL_PORT, MEM_SOURCE_ID, MEM_TRIGGER_ALIAS, MEM_TRIGGER_FILE,
    MEM_UNIT_ID, PublishOutcome,
};
use crate::settings::{ServiceSettingsReader, read_router_token_env};
use crate::time_util::{
    DEFAULT_MAX_BACKOFF, ascii_safe, compute_backoff_duration, format_iso_utc, redact_sensitive,
    sanitize_revision, truncate_chars, truncate_utf8_bytes, unix_secs, write_atomic,
};

pub const PANEL_KEY: &str = "mem";
pub const TTL_SECONDS: u64 = 300;
pub const PUBLISH_TIMEOUT: Duration = Duration::from_secs(8);
pub const WARN_COMMIT_RATIO: f64 = 0.85;
pub const LIMIT_COMMIT_RATIO: f64 = 0.95;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemorySample {
    pub total_phys_bytes: u64,
    pub avail_phys_bytes: u64,
    pub total_page_file_bytes: u64,
    pub avail_page_file_bytes: u64,
}

/// Builds the exact `quota.mem` `xbrd.source.snapshot.v1` payload matching `Xbrd.Mem.Service`.
pub fn build_mem_snapshot(sample: MemorySample, observed_at: SystemTime) -> Value {
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let physical_used_gb = clamp_bytes(
        sample.total_phys_bytes as f64 - sample.avail_phys_bytes as f64,
        GB,
    );
    let commit_used_gb = clamp_bytes(
        sample.total_page_file_bytes as f64 - sample.avail_page_file_bytes as f64,
        GB,
    );
    let commit_limit_gb = clamp_bytes(sample.total_page_file_bytes as f64, GB);

    let commit_ratio = if commit_limit_gb > 0.0 {
        commit_used_gb / commit_limit_gb
    } else {
        0.0
    };
    let quota_status = if commit_ratio >= LIMIT_COMMIT_RATIO {
        "L"
    } else if commit_ratio >= WARN_COMMIT_RATIO {
        "W"
    } else {
        "OK"
    };

    let physical_text = format!("{physical_used_gb:.1}");
    let committed_text = format!("{commit_used_gb:.1}");
    let limit_text = format!("{commit_limit_gb:.1}");
    let sanitized = sanitize_revision(&format!(
        "mem-{physical_text}-{committed_text}-{limit_text}-{quota_status}"
    ));
    let revision = if sanitized.is_empty() {
        format!("mem-{}", unix_secs(observed_at))
    } else {
        sanitized
    };

    json!({
        "schema": "xbrd.source.snapshot.v1",
        "schema_version": 1,
        "source_id": MEM_SOURCE_ID,
        "kind": "quota",
        "generated_at": format_iso_utc(observed_at),
        "ttl_s": TTL_SECONDS,
        "status": "ok",
        "error": "",
        "revision": revision,
        "changed_fields": [
            format!("quota.{PANEL_KEY}.left"),
            format!("quota.{PANEL_KEY}.aux"),
            format!("quota.{PANEL_KEY}.limit"),
            format!("quota.{PANEL_KEY}.status"),
        ],
        "panel_patch": {
            "quota": {
                PANEL_KEY: {
                    "label": "MEM",
                    "kind": "simple",
                    "left": physical_text,
                    "aux": committed_text,
                    "limit": limit_text,
                    "status": quota_status,
                }
            }
        }
    })
}

fn clamp_bytes(bytes: f64, divisor: f64) -> f64 {
    if bytes.is_nan() || bytes.is_infinite() || bytes < 0.0 {
        0.0
    } else {
        bytes / divisor
    }
}

pub fn mem_body_rejects_snapshot(body: &str) -> bool {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return false;
    }
    let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(trimmed) else {
        return false;
    };
    matches!(obj.get("accepted"), Some(Value::Bool(false)))
}

pub fn collect_system_memory() -> Result<MemorySample> {
    platform_collect_memory()
}

#[cfg(windows)]
fn platform_collect_memory() -> Result<MemorySample> {
    #[repr(C)]
    struct MemoryStatusEx {
        dw_length: u32,
        dw_memory_load: u32,
        ull_total_phys: u64,
        ull_avail_phys: u64,
        ull_total_page_file: u64,
        ull_avail_page_file: u64,
        ull_total_virtual: u64,
        ull_avail_virtual: u64,
        ull_avail_extended_virtual: u64,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GlobalMemoryStatusEx(lp_buffer: *mut MemoryStatusEx) -> i32;
    }

    let mut status = MemoryStatusEx {
        dw_length: std::mem::size_of::<MemoryStatusEx>() as u32,
        dw_memory_load: 0,
        ull_total_phys: 0,
        ull_avail_phys: 0,
        ull_total_page_file: 0,
        ull_avail_page_file: 0,
        ull_total_virtual: 0,
        ull_avail_virtual: 0,
        ull_avail_extended_virtual: 0,
    };

    if unsafe { GlobalMemoryStatusEx(&mut status) } == 0 {
        anyhow::bail!(
            "GlobalMemoryStatusEx failed: {}",
            std::io::Error::last_os_error()
        );
    }

    Ok(MemorySample {
        total_phys_bytes: status.ull_total_phys,
        avail_phys_bytes: status.ull_avail_phys,
        total_page_file_bytes: status.ull_total_page_file,
        avail_page_file_bytes: status.ull_avail_page_file,
    })
}

#[cfg(target_os = "macos")]
fn platform_collect_memory() -> Result<MemorySample> {
    use std::ffi::{CStr, c_char, c_int, c_void};
    use std::ptr;

    #[repr(C)]
    struct XswUsage {
        xsu_total: u64,
        xsu_avail: u64,
        xsu_used: u64,
        xsu_pagesize: u32,
        xsu_encrypted: i32,
    }

    #[repr(C)]
    struct VmStatistics64 {
        free_count: u32,
        active_count: u32,
        inactive_count: u32,
        wire_count: u32,
        zero_fill_count: u64,
        reactivations: u64,
        pageins: u64,
        pageouts: u64,
        faults: u64,
        cow_faults: u64,
        lookups: u64,
        hits: u64,
        purges: u64,
        purgeable_count: u32,
        speculative_count: u32,
        decompressions: u64,
        compressions: u64,
        swapins: u64,
        swapouts: u64,
        compressor_page_count: u32,
        throttled_count: u32,
        external_page_count: u32,
        internal_page_count: u32,
        total_uncompressed_pages_in_compressor: u64,
    }

    const HOST_VM_INFO64: c_int = 4;
    const HOST_VM_INFO64_COUNT: u32 =
        (std::mem::size_of::<VmStatistics64>() / std::mem::size_of::<u32>()) as u32;

    unsafe extern "C" {
        fn sysctlbyname(
            name: *const c_char,
            oldp: *mut c_void,
            oldlenp: *mut usize,
            newp: *mut c_void,
            newlen: usize,
        ) -> c_int;
        fn mach_host_self() -> u32;
        fn host_page_size(host: u32, page_size: *mut usize) -> c_int;
        fn host_statistics64(
            host: u32,
            flavor: c_int,
            host_info_out: *mut c_int,
            host_info_out_cnt: *mut u32,
        ) -> c_int;
    }

    let mut total_phys: u64 = 0;
    let mut len = std::mem::size_of::<u64>();
    let name = CStr::from_bytes_with_nul(b"hw.memsize\0").unwrap();
    if unsafe {
        sysctlbyname(
            name.as_ptr(),
            (&mut total_phys as *mut u64).cast(),
            &mut len,
            ptr::null_mut(),
            0,
        )
    } != 0
    {
        anyhow::bail!("sysctl hw.memsize failed");
    }

    let host = unsafe { mach_host_self() };
    let mut page_size: usize = 4096;
    let _ = unsafe { host_page_size(host, &mut page_size) };

    let mut vm: VmStatistics64 = unsafe { std::mem::zeroed() };
    let mut count = HOST_VM_INFO64_COUNT;
    let kr = unsafe {
        host_statistics64(
            host,
            HOST_VM_INFO64,
            (&mut vm as *mut VmStatistics64).cast(),
            &mut count,
        )
    };
    if kr != 0 {
        anyhow::bail!("host_statistics64 failed with kern_return {kr}");
    }

    let avail_pages = u64::from(vm.free_count) + u64::from(vm.inactive_count);
    let avail_phys = avail_pages.saturating_mul(page_size as u64).min(total_phys);

    let mut swap: XswUsage = unsafe { std::mem::zeroed() };
    let mut swap_len = std::mem::size_of::<XswUsage>();
    let swap_name = CStr::from_bytes_with_nul(b"vm.swapusage\0").unwrap();
    let swap_ok = unsafe {
        sysctlbyname(
            swap_name.as_ptr(),
            (&mut swap as *mut XswUsage).cast(),
            &mut swap_len,
            ptr::null_mut(),
            0,
        )
    } == 0;

    let total_commit = total_phys.saturating_add(if swap_ok { swap.xsu_total } else { 0 });
    let used_commit = total_phys
        .saturating_sub(avail_phys)
        .saturating_add(if swap_ok { swap.xsu_used } else { 0 });
    let avail_commit = total_commit.saturating_sub(used_commit);

    Ok(MemorySample {
        total_phys_bytes: total_phys,
        avail_phys_bytes: avail_phys,
        total_page_file_bytes: total_commit,
        avail_page_file_bytes: avail_commit,
    })
}

#[cfg(all(unix, not(target_os = "macos")))]
fn platform_collect_memory() -> Result<MemorySample> {
    let raw = std::fs::read_to_string("/proc/meminfo").context("Failed to read /proc/meminfo")?;
    let mut total_kb = 0u64;
    let mut avail_kb = 0u64;
    let mut swap_total_kb = 0u64;
    let mut swap_free_kb = 0u64;
    let mut commit_limit_kb = None;
    let mut committed_as_kb = None;
    for line in raw.lines() {
        let Some((key, rest)) = line.split_once(':') else {
            continue;
        };
        let Some(val) = rest
            .split_whitespace()
            .next()
            .and_then(|s| s.parse::<u64>().ok())
        else {
            continue;
        };
        match key {
            "MemTotal" => total_kb = val,
            "MemAvailable" => avail_kb = val,
            "SwapTotal" => swap_total_kb = val,
            "SwapFree" => swap_free_kb = val,
            "CommitLimit" => commit_limit_kb = Some(val),
            "Committed_AS" => committed_as_kb = Some(val),
            _ => {}
        }
    }
    let total_phys = total_kb * 1024;
    let avail_phys = avail_kb.min(total_kb) * 1024;
    let total_commit = commit_limit_kb.unwrap_or(total_kb + swap_total_kb) * 1024;
    let used_commit = committed_as_kb.unwrap_or(
        (total_kb - avail_kb.min(total_kb)) + (swap_total_kb - swap_free_kb.min(swap_total_kb)),
    ) * 1024;
    Ok(MemorySample {
        total_phys_bytes: total_phys,
        avail_phys_bytes: avail_phys,
        total_page_file_bytes: total_commit,
        avail_page_file_bytes: total_commit.saturating_sub(used_commit),
    })
}

#[cfg(not(any(windows, unix)))]
fn platform_collect_memory() -> Result<MemorySample> {
    anyhow::bail!("System memory collection is not supported on this platform.")
}

pub struct MemRunConfig {
    pub tool_data_root: std::path::PathBuf,
    pub platform_heartbeat_file: std::path::PathBuf,
    pub control_port: u16,
    pub once: bool,
    pub dry_run: bool,
    pub router_token: Option<String>,
    pub collector: Option<std::sync::Arc<dyn Fn() -> Result<Value> + Send + Sync>>,
}

pub async fn run_mem_service(
    settings_reader: ServiceSettingsReader,
    config: MemRunConfig,
    cancel: CancellationToken,
) -> Result<()> {
    run_mem_service_with_backoff(settings_reader, config, cancel, None, DEFAULT_MAX_BACKOFF).await
}

pub async fn run_mem_service_with_backoff(
    mut settings_reader: ServiceSettingsReader,
    config: MemRunConfig,
    cancel: CancellationToken,
    min_backoff: Option<Duration>,
    max_backoff: Duration,
) -> Result<()> {
    let settings = settings_reader.read();
    std::fs::create_dir_all(&config.tool_data_root).with_context(|| {
        format!(
            "Failed to create tool data root {}",
            config.tool_data_root.display()
        )
    })?;
    let heartbeat_file = config
        .tool_data_root
        .join(format!("{MEM_UNIT_ID}.heartbeat"));

    if config.dry_run {
        let snap = collect_mem_payload(&config.collector)?;
        println!("{snap}");
        return Ok(());
    }

    if !settings.enabled {
        println!(
            "{}",
            ascii_safe(&format!(
                "[{MEM_UNIT_ID}] source is disabled; staying resident without collecting or publishing"
            ))
        );
    }

    println!(
        "{}",
        ascii_safe(&format!(
            "[{MEM_UNIT_ID}] started pid={} publisher={} interval={}s dataRoot={} ttl={}s",
            std::process::id(),
            settings.publisher,
            settings.interval_seconds,
            config.tool_data_root.display(),
            TTL_SECONDS
        ))
    );

    let http = Client::builder()
        .use_rustls_tls()
        .build()
        .context("Failed to build HTTP client")?;
    let router_token = config.router_token.clone().or_else(read_router_token_env);

    let control = if config.once {
        None
    } else {
        let cp = ControlPlane::new(
            MEM_UNIT_ID,
            MEM_SOURCE_ID,
            config.control_port,
            &config.tool_data_root,
            MEM_TRIGGER_FILE,
            MEM_TRIGGER_ALIAS,
        );
        let _handle = cp.start().await;
        Some((cp, _handle))
    };

    let mut tick = 0u64;
    let mut consecutive_failures = 0u64;
    let mut last_good_revision = String::new();
    let mut failed_ticks = 0u64;

    while !cancel.is_cancelled() {
        let settings = settings_reader.read();
        let interval = Duration::from_secs(settings.interval_seconds);
        tick += 1;
        let observed_at = SystemTime::now();
        let started = Instant::now();
        let mut status: String;
        let mut revision = String::new();
        let mut error = String::new();
        let mut http_status: Option<u16> = None;

        if let Some((cp, _)) = &control {
            cp.begin_publish();
        }

        if !settings.enabled {
            status = "disabled".to_string();
            consecutive_failures = 0;
            if let Some((cp, _)) = &control {
                cp.set_retry_state(0, None);
            }
        } else {
            match publish_mem_once(
                &http,
                &settings.publisher,
                router_token.as_deref(),
                &config.collector,
                &cancel,
            )
            .await
            {
                Ok((rev, code)) => {
                    status = "ok".to_string();
                    revision = rev.clone();
                    last_good_revision = rev;
                    http_status = Some(code);
                    consecutive_failures = 0;
                    if let Some((cp, _)) = &control {
                        cp.set_retry_state(0, None);
                    }
                }
                Err(PublishError::Cancelled) => {
                    if let Some((cp, _)) = &control {
                        cp.end_publish(PublishOutcome::aborted());
                    }
                    break;
                }
                Err(PublishError::Failed { code, message }) => {
                    consecutive_failures += 1;
                    failed_ticks += 1;
                    status = "error".to_string();
                    http_status = code;
                    error = truncate_chars(
                        &redact_token(&message, router_token.as_deref()),
                        200,
                    );
                    revision = last_good_revision.clone();
                }
            }
        }

        let wait_delay = if consecutive_failures > 0 {
            let base = min_backoff.unwrap_or(interval);
            compute_backoff_duration(
                base,
                consecutive_failures.min(u32::MAX as u64) as u32,
                max_backoff,
            )
        } else {
            interval
        };
        let next_retry_time = if consecutive_failures > 0 {
            Some(SystemTime::now() + wait_delay)
        } else {
            None
        };
        let backoff_seconds = if consecutive_failures > 0 {
            wait_delay.as_secs()
        } else {
            0
        };
        let backoff_ms = if consecutive_failures > 0 {
            wait_delay.as_millis() as u64
        } else {
            0
        };
        let next_retry_at = next_retry_time.map(format_iso_utc).unwrap_or_default();
        if let Some((cp, _)) = &control {
            cp.set_retry_state(
                consecutive_failures.min(u32::MAX as u64) as u32,
                next_retry_time,
            );
        }

        let elapsed_ms = started.elapsed().as_millis() as u64;
        let control_mode = control
            .as_ref()
            .map(|(cp, _)| cp.mode())
            .unwrap_or_else(|| "off".to_string());

        let heartbeat = json!({
            "unit": MEM_UNIT_ID,
            "pid": std::process::id(),
            "observedAt": format_iso_utc(observed_at),
            "status": status,
            "httpStatus": http_status,
            "revision": revision,
            "lastGoodRevision": last_good_revision,
            "consecutiveFailures": consecutive_failures,
            "backoffSeconds": backoff_seconds,
            "backoffMs": backoff_ms,
            "nextRetryAt": next_retry_at,
            "error": error,
            "publisher": redact_token(&settings.publisher, router_token.as_deref()),
            "intervalSeconds": settings.interval_seconds,
            "control": control_mode,
        });

        if let Err(err) = write_atomic(&heartbeat_file, heartbeat.to_string().as_bytes()) {
            error = truncate_chars(&format!("heartbeat write failed: {err}"), 200);
        }

        let platform_line = format!(
            "{} {MEM_UNIT_ID} tick={tick} status={status} pid={}\n",
            format_iso_utc(observed_at),
            std::process::id()
        );
        write_platform_heartbeat(&config.platform_heartbeat_file, &platform_line);

        let http_text = http_status
            .map(|c| c.to_string())
            .unwrap_or_else(|| "-".to_string());
        let rev_text = if revision.is_empty() { "-" } else { &revision };
        let err_suffix = if error.is_empty() {
            String::new()
        } else {
            format!(" error={error}")
        };
        println!(
            "{}",
            ascii_safe(&format!(
                "[{MEM_UNIT_ID}] tick={tick} status={status} http={http_text} revision={rev_text} elapsed_ms={elapsed_ms}{err_suffix}"
            ))
        );

        let outcome = PublishOutcome::from_status(status, revision, http_status, elapsed_ms, error);
        if let Some((cp, _)) = &control {
            cp.end_publish(outcome);
        }

        if config.once {
            break;
        }

        if let Some((cp, _)) = &control {
            cp.wait(wait_delay, &cancel).await;
        } else {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = tokio::time::sleep(wait_delay) => {}
            }
        }
    }

    if let Some((cp, handle)) = control {
        cp.stop();
        if let Some(task) = handle {
            let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
        }
    }

    println!(
        "{}",
        ascii_safe(&format!(
            "[{MEM_UNIT_ID}] stopped ticks={tick} failed={failed_ticks}"
        ))
    );

    if config.once && failed_ticks > 0 {
        anyhow::bail!("xbrd.mem.service --once failed ({failed_ticks} failed tick(s)).");
    }
    Ok(())
}

fn collect_mem_payload(
    collector: &Option<std::sync::Arc<dyn Fn() -> Result<Value> + Send + Sync>>,
) -> Result<Value> {
    if let Some(f) = collector {
        f()
    } else {
        Ok(build_mem_snapshot(
            collect_system_memory()?,
            SystemTime::now(),
        ))
    }
}

enum PublishError {
    Cancelled,
    Failed { code: Option<u16>, message: String },
}

async fn publish_mem_once(
    http: &Client,
    publisher: &str,
    router_token: Option<&str>,
    collector: &Option<std::sync::Arc<dyn Fn() -> Result<Value> + Send + Sync>>,
    cancel: &CancellationToken,
) -> std::result::Result<(String, u16), PublishError> {
    let snapshot = collect_mem_payload(collector).map_err(|e| PublishError::Failed {
        code: None,
        message: e.to_string(),
    })?;
    let revision = snapshot
        .get("revision")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let url = format!(
        "{}/api/v1/sources/{MEM_SOURCE_ID}/snapshot",
        publisher.trim_end_matches('/')
    );
    let body_text = snapshot.to_string();

    let send = async {
        let mut req = http
            .post(&url)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body_text);
        if let Some(tok) = router_token.filter(|s| !s.is_empty()) {
            req = req.bearer_auth(tok);
        }
        let resp = req.send().await.map_err(|e| PublishError::Failed {
            code: None,
            message: redact_token(&e.to_string(), router_token),
        })?;
        let status = resp.status();
        let code = status.as_u16();
        let body = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(PublishError::Failed {
                code: Some(code),
                message: format!(
                    "publisher returned HTTP {code}: {}",
                    truncate_chars(&redact_token(&body, router_token), 200)
                ),
            });
        }
        if mem_body_rejects_snapshot(&body) {
            return Err(PublishError::Failed {
                code: Some(code),
                message: format!(
                    "publisher rejected the snapshot: {}",
                    truncate_chars(&redact_token(&body, router_token), 200)
                ),
            });
        }
        Ok((revision, code))
    };

    tokio::select! {
        _ = cancel.cancelled() => Err(PublishError::Cancelled),
        res = tokio::time::timeout(PUBLISH_TIMEOUT, send) => match res {
            Ok(inner) => inner,
            Err(_) => Err(PublishError::Failed {
                code: None,
                message: format!("publish timed out after {PUBLISH_TIMEOUT:?}"),
            }),
        }
    }
}

pub fn write_platform_heartbeat(path: &Path, line: &str) {
    if let Err(err) = write_atomic(path, line.as_bytes()) {
        eprintln!(
            "{}",
            ascii_safe(&format!(
                "[{MEM_UNIT_ID}] platform heartbeat write failed ({}): {err}",
                path.display()
            ))
        );
    }
}

pub fn default_mem_control_port() -> u16 {
    ControlPlane::read_port_from_env(DEFAULT_MEM_CONTROL_PORT, MEM_UNIT_ID)
}

fn redact_token(text: &str, token: Option<&str>) -> String {
    match token.filter(|s| !s.is_empty()) {
        Some(t) => redact_sensitive(text, &[t]),
        None => redact_sensitive(text, &[]),
    }
}

/// Strictly read-only local memory quota snapshot for user-initiated UI/API display.
/// Never publishes to the router and never writes heartbeats or state files.
pub fn read_mem_readonly_snapshot(
    collector: Option<&std::sync::Arc<dyn Fn() -> Result<Value> + Send + Sync>>,
) -> Value {
    let observed_at = format_iso_utc(SystemTime::now());
    let collected = match collector {
        Some(f) => f(),
        None => collect_system_memory().map(|s| build_mem_snapshot(s, SystemTime::now())),
    };
    match collected {
        Ok(snapshot) => {
            let mem = snapshot
                .pointer("/panel_patch/quota/mem")
                .and_then(Value::as_object);
            let left = mem
                .and_then(|m| m.get("left"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let aux = mem
                .and_then(|m| m.get("aux"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let limit = mem
                .and_then(|m| m.get("limit"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let quota_status = mem
                .and_then(|m| m.get("status"))
                .and_then(Value::as_str)
                .unwrap_or("OK");
            json!({
                "ok": true,
                "readOnly": true,
                "status": "ok",
                "label": "MEM",
                "kind": "simple",
                "left": left,
                "aux": aux,
                "limit": limit,
                "quotaStatus": quota_status,
                "revision": snapshot.get("revision").and_then(Value::as_str).unwrap_or(""),
                "observedAt": observed_at,
                "error": "",
            })
        }
        Err(err) => {
            let safe = truncate_utf8_bytes(&redact_sensitive(&err.to_string(), &[]), 127);
            json!({
                "ok": false,
                "readOnly": true,
                "status": "error",
                "label": "MEM",
                "kind": "simple",
                "left": Value::Null,
                "aux": Value::Null,
                "limit": Value::Null,
                "quotaStatus": "",
                "observedAt": observed_at,
                "error": safe,
            })
        }
    }
}
